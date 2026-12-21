# Development regression suites

This directory contains development-only regression inputs. The unified entry
point is `tests/run-regressions.ps1`; it fails closed if a registered suite,
lockfile, production module, or harness wiring is missing. It also runs the
root `codeness` binary's 77 focused filters, covering permissions and dispatch,
provider recovery and transactions, CLI parsing, OAuth endpoint and expiry policy,
API key helper snapshots and caching, file history failure consistency, session
revision tracking and imports, post-tool settlement, transport deadlines,
MCP request parsing, prompt assembly,
filesystem and symlink behavior, command history, LSP, git operation caching,
hook and MCP execution policy, host permission updates, worktree guards, subprocess environment policy,
TTY boundaries and other targeted invariants. The disabled library test
target and focused binary target cover separate acceptance scopes.

## Storage and low-space protection

The runner defaults to storage root `E:\claudex\test`,
shared Cargo target `E:\claudex\test\cargo-target-codeness`, Cargo home,
rustup home, sccache, temporary files, Python bytecode cache, and regression
logs below that root. It enforces a 20 GiB minimum free-space floor.

Initialize and check the selected root before a full run:

```powershell
$storageRoot = 'E:\claudex\test'
.\scripts\disk.ps1 -StorageRoot $storageRoot -Initialize -CheckOnly -MinFreeGB 20
.\tests\run-regressions.ps1 -Offline -StorageRoot $storageRoot -MinFreeGB 20
```

Use `-StorageRoot` to select another named local-drive directory. If
`-CacheRoot` is omitted, the shared Cargo target is derived as
`<StorageRoot>\cargo-target-codeness`; an explicit `-CacheRoot` must remain
inside the selected storage root. `-MinFreeGB` configures the free-space floor.
The runner calls `scripts/disk.ps1 -CheckOnly` before each Cargo command and
before the Python regression suite. A below-floor result stops the run before
the next native command; the runner does not silently relocate the cache or
clean user data. Some Python checks retain their own fixed fixture paths; the
runner's `-StorageRoot` does not rewrite those test-level paths.

Each full run records per-suite Cargo output, Python output, test counts, status,
per-command timing and exit diagnostics (`commands`), timeout metadata
(`command_timeout_seconds`, `timed_out_command`, `failure_reason`), explicitly
excluded opt-in/deferred suites (`excluded_suites`), and the current source
revision in a unique directory under `<StorageRoot>\logs\regressions`
(`summary.json` plus numbered per-command `.log` files). Environment variables
for CARGO_HOME, CARGO_TARGET_DIR, CARGO_BUILD_BUILD_DIR, RUSTUP_HOME,
SCCACHE_DIR, TEMP, TMP, TMPDIR, PYTHONPYCACHEPREFIX, and the log directory are
restored when the runner exits, including failure and timeout paths.

`-CommandTimeoutSeconds` (default `1800`, range `1..86400`) enforces a
per-command wall-clock limit on each native Cargo or Python command. The runner
prints command start, 60-second heartbeat, and completion/timeout diagnostics.
When a command exceeds the limit, the runner terminates its process tree
(`taskkill /T /F`), flushes partial stdout/stderr into that command's `.log`
file, records `status: "timed_out"` and `timed_out_command` in `summary.json`,
and fails closed without continuing to later commands.

## Automated Windows workflow

`.github/workflows/development.yml` runs for pull requests, pushes to `main`,
and manual dispatch. It checks out and verifies the event's exact `github.sha`,
requires a clean checkout, and uses a fresh GitHub-hosted Windows VM. The VM
maps an isolated directory under `RUNNER_TEMP` to `E:` so the runner's fixed
Python fixture paths work. It receives no repository secrets, checks out with
persisted credentials disabled, and does not restore or publish build caches
or test artifacts. Test and build files remain on the temporary E: mapping and
are discarded when the VM is removed.

The workflow labels the input check as a preflight because it executes no
behavior tests. The following step runs every registered Cargo suite, the root
binary's 77 focused regression filters, including permission, provider-recovery,
provider-transaction, prompt, filesystem, CLI, OAuth, MCP, TTY and API-error invariants, the optional root
all-features check, and the discovered Python suite. The workflow sets
`CODENESS_RUNNER_TESTS=1` so the Windows PowerShell orchestration probes in
`test_regression_runner.py` execute as part of the unified gate. A run writes a
summary and logs to its managed storage directory, including passed, failed,
ignored, and skipped test counts. The runner stops at the first failed native
command and does not substitute an input check or successful build for a test
pass.

For focused local static checks, omit `CODENESS_RUNNER_TESTS` and run the
workflow and runner contract tests directly:

```powershell
python -m unittest tests.test_export_source tests.test_regression_runner.RegressionContractTests
```

The full runner command still treats an unapproved Python test skip as a
failure, so the workflow opt-in does not turn off the orchestration probes.

`-CheckInputsOnly` checks registrations, required development inputs, and
production-to-harness wiring without invoking Cargo or Python. It is an input
preflight, not behavioral test evidence. Every full run executes the root
`codeness` binary's 77 focused regression filters before the optional root
all-features CLI check, followed by the discovered Python regressions. The exact
filters are listed below and checked against `EXPECTED_RUST_CALLS` by the
runner contract tests.
`-SkipRootCheck` omits only the all-features CLI check.

## Registered Rust suites

All registered packages below run in the listed order with `--locked`. The
`Command` column records the Cargo arguments used by the unified runner. It is a
runner record, not a copy/paste shell command, because the runner establishes
the storage root, shared target, cache, temporary paths, lease, and free-space
checks before invoking Cargo. For an individual local suite, use the storage
wrapper as shown here, replacing the manifest path with the desired suite.
Omit `--offline` when locked dependencies are not cached. A suite contributes
evidence only for its stated acceptance scope; the unified runner's completion
does not expand a leaf or candidate test into untested CLI/service behavior.

```powershell
& .\scripts\disk.ps1 -StorageRoot E:\claudex\test -RunCargo @('test', '--locked', '--offline', '--manifest-path', 'tests/token-count/Cargo.toml') -Confirm:$false
```

| Suite | Purpose | Runner arguments | Acceptance scope |
| --- | --- | --- | --- |
| `token-count` | Exercises production `rust/token_count.rs`: request/transport forwarding, bounded bodies, retry budget, and count parsing. | `test --locked --offline --manifest-path tests/token-count/Cargo.toml` | Focused blocking token-count transport evidence; provider selection and full CLI integration are outside this suite. |
| `persistence` | Exercises production credential/config transactions, atomic writes, startup settings, tip persistence, Windows DPAPI and locking, and `JobHandle::spawn_helper` in `rust/windows_process.rs`. | `test --locked --offline --manifest-path tests/persistence/Cargo.toml` | Windows persistence, transactions, and helper process behavior. |
| `streaming-progress` | Exercises the production streaming executor's progress queues, channel draining, completions, cancellation, update ordering, and per-tool SDK progress throttling. | `test --locked --offline --manifest-path tests/streaming-progress/Cargo.toml` | Uses the production TTY throttle. Frame serialization and real tool execution are outside the harness. |
| `mcp-response` | Exercises the production Claude.ai MCP metadata-response leaf using in-memory readers and loopback HTTP, with size and deadline cases. | `test --locked --offline --manifest-path tests/mcp-response/Cargo.toml` | Response-leaf and loopback transport evidence; parent eligibility and policy filtering are outside the suite. |
| `files-api-status` | Exercises production Files API download/upload status handling, retry classification, response bodies, and success paths. | `test --locked --offline --manifest-path tests/files-api-status/Cargo.toml` | Files API status/retry evidence; not all session or remote-service behavior. |
| `legacy-sidecar` | Exercises production legacy-sidecar import projection and source wiring with synthetic JSON. | `test --locked --offline --manifest-path tests/legacy-sidecar/Cargo.toml` | Pure import evidence; encrypted I/O, DPAPI, runtime locking, ACLs, and multi-document atomicity are outside scope. |
| `codeness-transaction` | Exercises pure selection, provider projection, validation, and rollback choices in the production Codeness transaction module. | `test --locked --offline --manifest-path tests/codeness-transaction/Cargo.toml` | Pure transaction evidence only; filesystem locks, credentials, DPAPI, writes, and concurrency are not covered. |
| `jq-readonly` | Exercises production command classification, parsing, path validation, and the composed read-only gate. | `test --locked --offline --manifest-path tests/jq-readonly/Cargo.toml` | Static classifier/security evidence; it does not run Bash, jq, scripts, or repository probes. |
| `task-store` | Exercises production task storage and team creation, including dependency repair, reset, file-lock contention, and retry behavior. | `test --locked --offline --manifest-path tests/task-store/Cargo.toml` | Windows task-store/team regression evidence; not a complete CLI/TUI end-to-end run. |
| `token-count-response` | Exercises the production async token-count response leaf for strict JSON, body bounds, status handling, and request/body deadline behavior. | `test --locked --offline --manifest-path tests/token-count-response/Cargo.toml` | Async response-leaf evidence; the root CLI check and source wiring cover a separate integration boundary. |
| `files-metadata-response` | Exercises the candidate Files API metadata leaf for bounded response collection, strict decoding, statuses, and deadlines. | `test --locked --offline --manifest-path tests/files-metadata-response/Cargo.toml` | Candidate-leaf evidence only: this leaf is not wired into the frozen Files API caller and is not production CLI acceptance. |

## Opt-in and deferred Rust packages (excluded from default runs)

Every `tests/*/Cargo.toml` directory must be either registered above or
explicitly classified in `$excludedSuites` in `tests/run-regressions.ps1`; any
unclassified manifest fails closed before any command executes. Excluded
packages are recorded in `summary.json` under `excluded_suites` and are not
executed automatically by `tests/run-regressions.ps1`.

| Package | Classification | Reason | Runner command record |
| --- | --- | --- | --- |
| `permission-dispatch` | Covered by root binary | Duplicate standalone root-tree manifest; the root `codeness` binary runs the `tool_loop::permission_dispatch_regressions::` filter in every default run, avoiding a second full-tree build. | `test --locked --manifest-path tests/permission-dispatch/Cargo.toml` (runner record only) |
| `windows-clipboard` | Opt-in | Exercises native Win32 `CF_UNICODETEXT` clipboard write/read round-trips only when `CODENESS_RUN_NATIVE_CLIPBOARD=1` so automated runs never mutate the interactive clipboard. | `test --locked --manifest-path tests/windows-clipboard/Cargo.toml` (runner record only) |

## Root binary focused regression filters

After all registered package suites, every full runner invocation executes
these 77 root binary filters, including when the optional root check is skipped.
`summary.json` records the command-to-log mapping and per-command timeouts.
The block records Cargo argument vectors used by the runner, not standalone shell
commands. For a direct local invocation, wrap one filter with `scripts/disk.ps1`
as shown below.

```powershell
test --locked --offline --bin codeness permissions::
test --locked --offline --bin codeness tool_loop::permission_dispatch_regressions::
test --locked --offline --bin codeness config::startup_global_config_tests::
test --locked --offline --bin codeness config::codeness_config::transaction_regressions::
test --locked --offline --bin codeness api_error_invariant_regressions::
test --locked --offline --bin codeness config_validation_property_tests::
test --locked --offline --bin codeness agents::access_mode_tests::
test --locked --offline --bin codeness subagent_runner::access_mode_tests::
test --locked --offline --bin codeness system_prompt::tests::
test --locked --offline --bin codeness prompt_memory::tests::
test --locked --offline --bin codeness tools::skill::tests::
test --locked --offline --bin codeness fs_operations::bounded_read_regressions::
test --locked --offline --bin codeness format::focused_property_tests::
test --locked --offline --bin codeness agents_file::tests::
test --locked --offline --bin codeness agent_health::tests::
test --locked --offline --bin codeness agent_summary::incomplete_tool_call_tests::
test --locked --offline --bin codeness deployment_limits::tests::
test --locked --offline --bin codeness slash::prompt_command_tests::
test --locked --offline --bin codeness mcp::legacy::tests::invalid_elicitation_request_uses_invalid_params_code
test --locked --offline --bin codeness tools::powershell_readonly_corpus_tests::
test --locked --offline --bin codeness cli_args::help_request_prefix_tests::commander_help_and_version_scan_order_is_preserved
test --locked --offline --bin codeness auth::auth_http_and_secret_hardening_tests::
test --locked --offline --bin codeness file_history::tests::
test --locked --offline --bin codeness mcp::legacy::tests::parse_serve_line_classifies_json_rpc_envelopes
test --locked --offline --bin codeness tty::ui::design::stream_cursor_tests::
test --locked --offline --bin codeness validation::eager_setting_sources_tests::
test --locked --offline --bin codeness tty::terminal_input_mode::tests::nested_paste_owners_only_enable_once_and_disable_after_final_release
test --locked --offline --bin codeness tty::terminal_input_mode::tests::failed_final_paste_restore_is_retried_before_new_owner_enables
test --locked --offline --bin codeness output_styles::builtin_style_tests::
test --locked --offline --bin codeness config::readme_provider_example_tests::
test --locked --offline --bin codeness tools::workspace::read_dedup_metadata_tests::
test --locked --offline --bin codeness tty::terminal_input_mode::tests::failed_initial_paste_enable_retries_failed_unwind_before_acquiring
test --locked --offline --bin codeness tty::terminal_input_mode::tests::paste_guard_suspend_and_resume_leave_lease_count_for_final_drop
test --locked --offline --bin codeness command_history::tests::
test --locked --offline --bin codeness tools::lsp_tool::
test --locked --offline --bin codeness git_operation::cached_command_pattern_tests::
test --locked --offline --bin codeness api::providers::provider_error_envelope_tests::
test --locked --offline --bin codeness auth::api_key_helper_snapshot_tests::
test --locked --offline --bin codeness permission_updates::tests::
test --locked --offline --bin codeness api::subagent_runner::post_tool_settlement_tests::
test --locked --offline --bin codeness session::session_store_revision_tests::
test --locked --offline --bin codeness tools::workspace::dangling_symlink_resolution_tests::
test --locked --offline --bin codeness tools::file_tools::dangling_symlink_write_tests::
test --locked --offline --bin codeness remote_transport::tests::
test --locked --offline --bin codeness upstream_proxy::tests::
test --locked --offline --bin codeness session_jsonl::import_regressions::
test --locked --offline --bin codeness permission_rules::compiled_regex_cache_tests::
test --locked --offline --bin codeness worktree_git::tests::
test --locked --offline --bin codeness tools::workspace::read_snapshot_existence_tests::
test --locked --offline --bin codeness lifecycle::windows_process::subprocess_env::inheritance_tests::
test --locked --offline --bin codeness hooks::tests::execution_policy_filters_provenance_before_command_deduplication
test --locked --offline --bin codeness mcp::legacy::tests::stdio_scope_uses_attached_provenance_and_source_kind
test --locked --offline --bin codeness api::sse_overload_frame_tests::
test --locked --offline --bin codeness auth::stored_oauth_base_url_tests::
test --locked --offline --bin codeness config::oauth_file_limit_tests::
test --locked --offline --bin codeness host_permission_update_tests::
test --locked --offline --bin codeness session_jsonl::tests::unknown_entry_kinds_round_trip_deterministic_generated_strings
test --locked --offline --bin codeness mcp::legacy::tests::negotiated_protocol_version_accepts_only_supported_strings
test --locked --offline --bin codeness permission_rules::parsing_tests::
test --locked --offline --bin codeness startup_environment::tests::guard_restores_captured_environment_values
test --locked --offline --bin codeness remote_transport::retry_contract_tests::
test --locked --offline --bin codeness computer_use::executor::failure_cleanup_tests::
test --locked --offline --bin codeness tty::clipboard::tests::
test --locked --offline --bin codeness tools::worktree_session::prompt_contract_tests::
test --locked --offline --bin codeness tools::schema_description_inventory_tests::advertised_tool_schema_descriptions_have_stable_inventory_keys
test --locked --offline --bin codeness command_registry::review_prompt_tests::security_review_prompt_expands_local_git_evidence
test --locked --offline --bin codeness auth::oauth_persistence_size_tests::bounded_credential_reader_
test --locked --offline --bin codeness image_paste::tests::dib_layout_property_matches_u128_oracle
test --locked --offline --bin codeness security::tests::generated_credential_markers_are_case_and_separator_insensitive
test --locked --offline --bin codeness prompt_memory::tests::
test --locked --offline --bin codeness config::corrupted_config_backup_regressions::
test --locked --offline --bin codeness auth::historical_credential_backup_regressions::
test --locked --offline --bin codeness auth::protected_custom_credential_read_regressions::
test --locked --offline --bin codeness async_host::tests::
test --locked --offline --bin codeness interactive_worker_context_tests::
test --locked --offline --bin codeness tty::busy_command_tests::
test --locked --offline --bin codeness tty::live_band_layout::reasoning_layout_tests::
```

The corrupted-config and historical/protected-credential cases compile in the
root host, rather than the small persistence harness. The default filters also
cover worker ticket failure handling and context installation, busy slash/model
commands, and the live-band footer boundary.

## Opt-in real ConPTY TUI probe

The real terminal probe is not a package suite and never runs by default. It
uses the current user's CodeNess configuration and may issue a real model
request. Run it only when that configuration and service use are intended;
do not point it at another user's credentials. The command below exercises the
final deployed executable, not an old launcher target:

```powershell
$env:CODENESS_TUI_PROBE_EXE = 'E:\claudex\bin\codeness.exe'
.\tests\run-regressions.ps1 -Offline -RunTuiProbe -StorageRoot E:\claudex\test
```

`-RunTuiProbe` requires an existing executable and gives the Cargo command a
90-second timeout, independently of the default 1800-second command timeout.
The probe drives real keystrokes for busy `/effort`, `/status`, and `/model`,
asserts that model confirmation returns `Set model to`, and verifies a later
command still executes. ANSI output is supporting evidence, not the assertion.

```powershell
& .\scripts\disk.ps1 -StorageRoot E:\claudex\test -RunCargo @('test', '--locked', '--offline', '--bin', 'codeness', 'permissions::') -Confirm:$false
```

The runner omits `--offline` unless `-Offline` is selected. These commands
reuse the same compiled `codeness` test binary and require a recognized Cargo
test-result summary with at least one executed test. Their acceptance scope is
the named root test modules and filters; they do not claim full CLI behavior.
`summary.json` records the command-to-log mapping and current log names for
each run.

## Input-only preflight

```powershell
.\scripts\disk.ps1 -StorageRoot E:\claudex\test -Initialize -CheckOnly -MinFreeGB 20
.\tests\run-regressions.ps1 -CheckInputsOnly -StorageRoot E:\claudex\test
```

The preflight confirms that suite registrations, required development
inputs, and checked harness wiring are present. It runs no Cargo, Python tests,
or product executable, and must not be recorded as a behavioral pass.
