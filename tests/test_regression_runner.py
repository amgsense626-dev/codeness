from __future__ import annotations

import concurrent.futures
import json
import os
import queue
import re
from datetime import datetime
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import unittest


ROOT = Path(__file__).resolve().parents[1]
MANAGED = Path(r"E:\claudex\test")
FIXTURES = MANAGED / "tmp/opencode"
POWERSHELL = shutil.which("powershell.exe")
RUNNER_TESTS_ENABLED = os.environ.get("CODENESS_RUNNER_TESTS") == "1"
VARIABLES = (
    "CARGO_TARGET_DIR", "CARGO_BUILD_BUILD_DIR", "CARGO_HOME", "CARGO_INCREMENTAL",
    "RUSTUP_HOME", "SCCACHE_DIR", "TEMP", "TMP", "TMPDIR", "PYTHONPYCACHEPREFIX",
    "CODENESS_TEST_LOG_DIR", "CODENESS_RUNNER_TESTS", "NO_PROXY",
    "CODENESS_TUI_PROBE_EXE",
)
PYTHON_TESTS = (
    "import sys, unittest; suite = unittest.defaultTestLoader.discover('tests', pattern='test_*.py'); "
    "suite.countTestCases() or sys.exit('No development Python tests discovered.'); "
    'result = unittest.TextTestRunner(verbosity=2).run(suite); '
    "optional_symlink_skips = {"
    "'test_agent_text_tools.OutputPathTests.test_output_rejects_symbolic_link_leaf', "
    "'test_agent_text_tools.OutputPathTests.test_output_rejects_symbolic_link_parent', "
    "'test_export_source.LinkProtectionTests.test_symlinked_source_file_is_rejected', "
    "'test_export_source.LinkProtectionTests.test_source_input_below_link_or_reparse_point_is_rejected', "
    "'test_export_source.LinkProtectionTests.test_destination_below_link_or_reparse_point_is_rejected'}; "
    "link_skip_reasons = ('symbolic links unavailable:', 'cannot create a test symlink:', "
    "'cannot create a test junction:'); "
    'unexpected_skips = [test.id() for test, reason in result.skipped '
    'if test.id() not in optional_symlink_skips or not reason.startswith(link_skip_reasons)]; '
    "unexpected_skips and print('Unexpected Python test skips:', unexpected_skips, file=sys.stderr); "
    'skipped = len(result.skipped); failures = len(result.failures); errors = len(result.errors); '
    'passed = result.testsRun - skipped - failures - errors; '
    "print(f'CODENESS_PYTHON_RESULT tests={result.testsRun} passed={passed} failures={failures} errors={errors} skipped={skipped} executed={result.testsRun - skipped}'); "
    'sys.exit(0 if result.wasSuccessful() and result.testsRun > skipped '
    'and not unexpected_skips else 1)'
)
SUITES = ("token-count", "persistence", "streaming-progress", "mcp-response", "files-api-status",
          "legacy-sidecar", "codeness-transaction", "jq-readonly", "task-store", "token-count-response",
          "files-metadata-response")
EXCLUDED_SUITES = ("permission-dispatch", "windows-clipboard")
EXPECTED_SUITE_CALLS = [
    ("cargo", ["test", "--locked", "--offline", "--manifest-path", f"tests/{suite}/Cargo.toml"])
    for suite in SUITES
]
PERMISSION_CALL = ("cargo", ["test", "--locked", "--offline", "--bin", "codeness", "permissions::"])
PERMISSION_DISPATCH_CALL = (
    "cargo",
    ["test", "--locked", "--offline", "--bin", "codeness", "tool_loop::permission_dispatch_regressions::"],
)
PROVIDER_RECOVERY_CALL = (
    "cargo",
    ["test", "--locked", "--offline", "--bin", "codeness", "config::startup_global_config_tests::"],
)
PROVIDER_RECOVERY_TEST_COUNT = 8
PROVIDER_TRANSACTION_CALL = (
    "cargo",
    ["test", "--locked", "--offline", "--bin", "codeness", "config::codeness_config::transaction_regressions::"],
)
PROVIDER_TRANSACTION_TEST_COUNT = 39
API_ERROR_INVARIANT_CALL = (
    "cargo",
    ["test", "--locked", "--offline", "--bin", "codeness", "api_error_invariant_regressions::"],
)
API_ERROR_INVARIANT_TEST_COUNT = 2
FOCUSED_ROOT_FILTERS = (
    "config_validation_property_tests::",
    "agents::access_mode_tests::",
    "subagent_runner::access_mode_tests::",
    "system_prompt::tests::",
    "prompt_memory::tests::",
    "tools::skill::tests::",
    "fs_operations::bounded_read_regressions::",
    "format::focused_property_tests::",
    "agents_file::tests::",
    "agent_health::tests::",
    "agent_summary::incomplete_tool_call_tests::",
    "deployment_limits::tests::",
    "slash::prompt_command_tests::",
    "mcp::legacy::tests::invalid_elicitation_request_uses_invalid_params_code",
    "tools::powershell_readonly_corpus_tests::",
    "cli_args::help_request_prefix_tests::commander_help_and_version_scan_order_is_preserved",
    "auth::auth_http_and_secret_hardening_tests::",
    "file_history::tests::",
    "mcp::legacy::tests::parse_serve_line_classifies_json_rpc_envelopes",
    "tty::ui::design::stream_cursor_tests::",
    "validation::eager_setting_sources_tests::",
    "tty::terminal_input_mode::tests::nested_paste_owners_only_enable_once_and_disable_after_final_release",
    "tty::terminal_input_mode::tests::failed_final_paste_restore_is_retried_before_new_owner_enables",
    "output_styles::builtin_style_tests::",
    "config::readme_provider_example_tests::",
    "tools::workspace::read_dedup_metadata_tests::",
    "tty::terminal_input_mode::tests::failed_initial_paste_enable_retries_failed_unwind_before_acquiring",
    "tty::terminal_input_mode::tests::paste_guard_suspend_and_resume_leave_lease_count_for_final_drop",
    "command_history::tests::",
    "tools::lsp_tool::",
    "git_operation::cached_command_pattern_tests::",
    "api::providers::provider_error_envelope_tests::",
    "auth::api_key_helper_snapshot_tests::",
    "permission_updates::tests::",
    "api::subagent_runner::post_tool_settlement_tests::",
    "session::session_store_revision_tests::",
    "tools::workspace::dangling_symlink_resolution_tests::",
    "tools::file_tools::dangling_symlink_write_tests::",
    "remote_transport::tests::",
    "upstream_proxy::tests::",
    "session_jsonl::import_regressions::",
    "permission_rules::compiled_regex_cache_tests::",
    "worktree_git::tests::",
    "tools::workspace::read_snapshot_existence_tests::",
    "lifecycle::windows_process::subprocess_env::inheritance_tests::",
    "hooks::tests::execution_policy_filters_provenance_before_command_deduplication",
    "mcp::legacy::tests::stdio_scope_uses_attached_provenance_and_source_kind",
    "api::sse_overload_frame_tests::",
    "auth::stored_oauth_base_url_tests::",
    "config::oauth_file_limit_tests::",
    "host_permission_update_tests::",
    "session_jsonl::tests::unknown_entry_kinds_round_trip_deterministic_generated_strings",
    "mcp::legacy::tests::negotiated_protocol_version_accepts_only_supported_strings",
    "permission_rules::parsing_tests::",
    "startup_environment::tests::guard_restores_captured_environment_values",
    "remote_transport::retry_contract_tests::",
    "computer_use::executor::failure_cleanup_tests::",
    "tty::clipboard::tests::",
    "tools::worktree_session::prompt_contract_tests::",
    "tools::schema_description_inventory_tests::advertised_tool_schema_descriptions_have_stable_inventory_keys",
    "command_registry::review_prompt_tests::security_review_prompt_expands_local_git_evidence",
    "auth::oauth_persistence_size_tests::bounded_credential_reader_",
    "image_paste::tests::dib_layout_property_matches_u128_oracle",
    "security::tests::generated_credential_markers_are_case_and_separator_insensitive",
    "prompt_memory::tests::",
    "config::corrupted_config_backup_regressions::",
    "auth::historical_credential_backup_regressions::",
    "auth::protected_custom_credential_read_regressions::",
    "async_host::tests::",
    "interactive_worker_context_tests::",
    "tty::busy_command_tests::",
    "tty::live_band_layout::reasoning_layout_tests::",

)
FOCUSED_ROOT_LOGS = (
    "17-config-validation.log",
    "18-agent-access-mode.log",
    "19-subagent-access-mode.log",
    "20-system-prompt.log",
    "21-prompt-memory.log",
    "22-skill-loader.log",
    "23-filesystem-operations.log",
    "24-format-property.log",
    "25-agent-file-boundaries.log",
    "26-agent-health.log",
    "27-agent-summary.log",
    "28-deployment-limits.log",
    "29-slash-prompt.log",
    "30-mcp-elicitation-error.log",
    "31-powershell-readonly-corpus.log",
    "32-cli-args-help-prefix.log",
    "33-auth-http-secret-hardening.log",
    "34-file-history.log",
    "35-mcp-serve-parser.log",
    "36-tty-stream-cursor.log",
    "37-validation-setting-sources.log",
    "38-tty-paste-lease.log",
    "39-tty-paste-restore.log",
    "40-output-style-schema.log",
    "41-readme-provider-example.log",
    "42-workspace-read-dedup.log",
    "43-tty-paste-unwind.log",
    "44-tty-paste-guard.log",
    "45-command-history.log",
    "46-lsp-tool.log",
    "47-git-operation-pattern-cache.log",
    "48-provider-error-envelope.log",
    "49-auth-helper-snapshot.log",
    "50-permission-updates.log",
    "51-post-tool-settlement.log",
    "52-session-store-revision.log",
    "53-workspace-dangling-symlink.log",
    "54-write-dangling-symlink.log",
    "55-remote-transport.log",
    "56-upstream-proxy-deadline.log",
    "57-session-import.log",
    "58-permission-rule-cache.log",
    "59-worktree-git.log",
    "60-workspace-read-snapshot.log",
    "61-subprocess-inheritance.log",
    "62-hook-execution-policy.log",
    "63-mcp-stdio-scope.log",
    "64-sse-overload-frame.log",
    "65-stored-oauth-base-url.log",
    "66-oauth-file-limit.log",
    "67-host-permission-updates.log",
    "68-session-entry-kind.log",
    "69-mcp-protocol-version.log",
    "70-permission-rule-parsing.log",
    "71-startup-environment-guard.log",
    "72-remote-retry-contract.log",
    "73-computer-use-cleanup.log",
    "74-tty-clipboard-sequence.log",
    "75-worktree-prompt-contract.log",
    "76-tool-schema-description-inventory.log",
    "77-security-review-git-expansion.log",
    "78-auth-bounded-credential-reader.log",
    "79-image-paste-dib-layout-property.log",
    "80-security-credential-marker-property.log",
    "81-prompt-memory-write-root.log",
    "82-corrupted-config-backup.log",
    "83-historical-credential-backup.log",
    "84-protected-custom-credential.log",
    "85-async-host.log",
    "86-worker-context.log",
    "87-busy-commands.log",
    "88-live-band-layout.log",
)
FOCUSED_ROOT_CALLS = [
    ("cargo", ["test", "--locked", "--offline", "--bin", "codeness", test_filter])
    for test_filter in FOCUSED_ROOT_FILTERS
]
EXPECTED_RUST_CALLS = [
    *EXPECTED_SUITE_CALLS,
    PERMISSION_CALL,
    PERMISSION_DISPATCH_CALL,
    PROVIDER_RECOVERY_CALL,
    PROVIDER_TRANSACTION_CALL,
    API_ERROR_INVARIANT_CALL,
    *FOCUSED_ROOT_CALLS,
]
ROOT_CHECK_CALL = ("cargo", ["check", "--locked", "--offline", "--all-features", "--lib", "--bins"])
TUI_PROBE_CALL = ("cargo", ["test", "--locked", "--offline", "--bin", "codeness", "pty::tests::manual_tui_probe", "--", "--nocapture", "--test-threads=1"])
PYTHON_CALL = ("python", ["-c", PYTHON_TESTS])
EXPECTED_CALLS = [*EXPECTED_RUST_CALLS, ROOT_CHECK_CALL, PYTHON_CALL]
TUI_PROBE_LOG = f"{len(EXPECTED_RUST_CALLS) + 1:02d}-manual-tui-probe.log"
EXPECTED_LOGS = [
    *(f"{index:02d}-{suite}.log" for index, suite in enumerate(SUITES, start=1)),
    "12-permissions.log",
    "13-permission-dispatch.log",
    "14-provider-recovery.log",
    "15-provider-transactions.log",
    "16-api-error-invariants.log",
    *FOCUSED_ROOT_LOGS,
    f"{len(EXPECTED_RUST_CALLS) + 1:02d}-root-cargo-check.log",
    f"{len(EXPECTED_RUST_CALLS) + 2:02d}-python-regressions.log",
]
EXPECTED_TUI_LOGS = [
    *EXPECTED_LOGS[:-2],
    TUI_PROBE_LOG,
    f"{len(EXPECTED_RUST_CALLS) + 2:02d}-root-cargo-check.log",
    f"{len(EXPECTED_RUST_CALLS) + 3:02d}-python-regressions.log",
]
# Identify the optional command by meaning, not by a suite-count-dependent index.
EXPECTED_WITHOUT_ROOT_CHECK = [call for call in EXPECTED_CALLS if call != ROOT_CHECK_CALL]
LOOPBACK_CALLS = [EXPECTED_SUITE_CALLS[SUITES.index(suite)]
                  for suite in ("files-api-status", "files-metadata-response")]
EXPECTED_WIRING = frozenset({
    ("tests/token-count/harness.rs", "../../rust/token_count.rs", "token_count"),
    ("tests/token-count/harness.rs", "../../rust/bootstrap_response.rs", "bootstrap_response"),
    ("rust/token_count.rs", "../tests/token_count_regressions.rs", "tests"),
    ("rust/bootstrap_response.rs", "../tests/bootstrap_response_regressions.rs", "tests"),
    ("tests/persistence/harness.rs", "../../rust/config_transaction.rs", "config_transaction"),
    ("rust/config_transaction.rs", "../tests/config_transaction_regressions.rs", "tests"),
    ("tests/persistence/harness.rs", "../../rust/credential_document.rs", "credential_document"),
    ("tests/persistence/harness.rs", "../../rust/jsonc.rs", "jsonc"),
    ("rust/credential_document.rs", "../tests/credential_document_regressions.rs", "tests"),
    ("tests/persistence/harness.rs", "../../rust/fs_atomic.rs", "fs_atomic"),
    ("rust/fs_atomic.rs", "../tests/atomic_write_regressions.rs", "tests"),
    ("tests/persistence/harness.rs", "../../rust/security.rs", "security"),
    ("tests/persistence/harness.rs", "../../rust/startup_settings.rs", "startup_settings"),
    ("rust/startup_settings.rs", "../tests/startup_settings_regressions.rs", "tests"),
    ("tests/persistence/harness.rs", "../../rust/tip_persistence.rs", "tip_persistence"),
    ("rust/tip_persistence.rs", "../tests/tip_persistence_regressions.rs", "tests"),
    ("tests/persistence/harness.rs", "../../rust/native_installer.rs", "native_installer"),
    ("rust/native_installer.rs", "../tests/native_installer_update_regressions.rs", "update_regressions"),
    ("tests/persistence/harness.rs", "../../rust/windows_process.rs", "windows_process"),
    ("rust/windows_process.rs", "../tests/windows_process_regressions.rs", "tests"),
    ("rust/windows_process.rs", "subprocess_env.rs", "subprocess_env"),
    ("tests/persistence/harness.rs", "../../rust/pty.rs", "pty"),
    ("tests/persistence/harness.rs", "pty_regressions.rs", "pty_regressions"),
    ("rust/config.rs", "../tests/corrupted_config_backup_regressions.rs", "corrupted_config_backup_regressions"),
    ("rust/auth.rs", "../tests/historical_credential_backup_regressions.rs", "historical_credential_backup_regressions"),
    ("rust/auth.rs", "../tests/protected_custom_credential_read_regressions.rs", "protected_custom_credential_read_regressions"),
    ("rust/tty/busy_command_tests.rs", "automatic", "busy_command_tests"),
    ("tests/streaming-progress/harness.rs", "../../rust/tty/progress_throttle.rs", "progress_throttle"),
    ("tests/streaming-progress/harness.rs", "../../rust/streaming_tool_executor.rs", "streaming_tool_executor"),
    ("rust/streaming_tool_executor.rs", "../tests/streaming_progress_regressions.rs", "streaming_progress_regressions"),
    ("tests/mcp-response/harness.rs", "../../rust/mcp_claudeai_response.rs", "mcp_claudeai_response"),
    ("tests/mcp-response/harness.rs", "../../rust/mcp/elicitation_validation.rs", "elicitation_validation"),
    ("rust/mcp_claudeai_response.rs", "../tests/mcp_response_regressions.rs", "tests"),
    ("tests/files-api-status/harness.rs", "../../rust/files_api.rs", "files_api"),
    ("rust/files_api.rs", "../tests/files_api_status_regressions.rs", "status_regressions"),
    ("tests/files-metadata-response/harness.rs", "../../rust/files_metadata_response.rs", "files_metadata_response"),
    ("rust/files_metadata_response.rs", "../tests/files_metadata_response_regressions.rs", "regressions"),
    ("tests/token-count-response/harness.rs", "../../rust/token_count_response.rs", "token_count_response"),
    ("rust/token_count_response.rs", "../tests/token_count_response_regressions.rs", "tests"),
    ("tests/task-store/harness.rs", "../../rust/tools/task_store.rs", "task_store"),
    ("tests/task-store/harness.rs", "../../rust/tools/team.rs", "team"),
    ("tests/task-store/harness.rs", "../../rust/words.rs", "words"),
    ("tests/task-store/harness.rs", "../../rust/fs_atomic.rs", "fs_atomic"),
    ("tests/task-store/harness.rs", "../../rust/tools/json_ordered.rs", "json_ordered"),
    ("tests/task-store/harness.rs", "../../rust/tools/ordered_json.rs", "ordered_json"),
    ("tests/task-store/harness.rs", "team_create.rs", "team_create"),
    ("tests/legacy-sidecar/harness.rs", "../../rust/legacy_sidecar.rs", "legacy_sidecar"),
    ("rust/legacy_sidecar.rs", "../tests/legacy_sidecar_regressions.rs", "tests"),
    ("tests/codeness-transaction/harness.rs", "../../rust/codeness_config.rs", "codeness_config"),
    ("tests/codeness-transaction/harness.rs", "../../rust/custom_api_storage.rs", "custom_api_storage"),
    ("tests/codeness-transaction/harness.rs", "../../rust/provider_types.rs", "provider_types"),
    ("rust/legacy_config.rs", "legacy_sidecar.rs", "sidecar"),
    ("rust/codeness_config.rs", "../tests/codeness_transaction_regressions.rs", "transaction_regressions"),
    ("tests/codeness-transaction/harness.rs", "../../rust/legacy_config.rs", "legacy_config"),
    ("tests/codeness-transaction/harness.rs", "../legacy_config_import_regressions.rs", "legacy_config_import_regressions"),
    ("tests/jq-readonly/harness.rs", "../../rust/tools/bash_security.rs", "bash_security"),
    ("rust/tools/bash_security.rs", "bash_security_corpus.rs", "corpus"),
    ("tests/jq-readonly/harness.rs", "../../rust/tools/bash_semantics.rs", "bash_semantics"),
    ("tests/jq-readonly/harness.rs", "../../rust/tools/path_validation.rs", "path_validation"),
    ("tests/jq-readonly/harness.rs", "../../rust/tools/readonly_validation.rs", "readonly_validation"),
    ("tests/jq-readonly/harness.rs", "../../rust/permission_mode.rs", "permission_mode"),
    ("tests/jq-readonly/harness.rs", "../../../rust/tools/powershell_mode_validation.rs", "powershell_mode_validation"),
    ("tests/jq-readonly/harness.rs", "../../../rust/tools/powershell_path_validation.rs", "powershell_path_validation"),
    ("tests/jq-readonly/harness.rs", "regressions.rs", "regressions"),
    ("tests/jq-readonly/harness.rs", "powershell_permission_regressions.rs", "powershell_permission_regressions"),
    ("rust/tool_loop.rs", "../tests/permission-dispatch/regressions.rs", "permission_dispatch_regressions"),
    ("rust/tools/lsp_tool.rs", "lsp_tool/formatters.rs", "formatters"),
    ("rust/tools/lsp_tool.rs", "lsp_tool/discovery_tests.rs", "discovery_tests"),
    ("rust/tools/lsp_tool.rs", "lsp_tool/tests.rs", "tests"),
    ("rust/remote_transport.rs", "../tests/remote_transport_regressions.rs", "tests"),
    ("tests/remote_transport_regressions.rs", "../rust/mtls.rs", "mtls"),
    ("rust/upstream_proxy.rs", "../tests/upstream_proxy_deadline_regressions.rs", "tests"),
    ("rust/session_jsonl.rs", "../tests/session-import/regressions.rs", "import_regressions"),
    ("tests/worktree-session/harness.rs", "../../rust/worktree_git.rs", "worktree_git"),
    ("tests/worktree-session/harness.rs", "../../rust/tools/worktree_safety.rs", "worktree_safety"),
})


class RegressionContractTests(unittest.TestCase):
    def test_wiring_matches_test_bearing_path_declarations(self) -> None:
        script = (ROOT / "tests/run-regressions.ps1").read_text(encoding="utf-8")
        wiring = re.findall(r"@\{Path='([^']+)'; Target='([^']+)'; Module='([^']+)'\}", script)
        self.assertEqual(len(set(wiring)), len(wiring), "Duplicate regression wiring entries")

        pending = [
            *(ROOT / "tests" / suite / "harness.rs" for suite in SUITES),
            ROOT / "rust/tool_loop.rs",
            ROOT / "rust/tools/lsp_tool.rs",
            ROOT / "rust/remote_transport.rs",
            ROOT / "rust/upstream_proxy.rs",
            ROOT / "rust/session_jsonl.rs",
            ROOT / "rust/config.rs",
            ROOT / "rust/auth.rs",
            ROOT / "rust/tty.rs",
            ROOT / "tests/worktree-session/harness.rs",
        ]
        visited = set()
        reachable = set()
        automatic_modules = {entry for entry in wiring if entry[1] == "automatic"}
        while pending:
            path = pending.pop().resolve()
            if path in visited:
                continue
            visited.add(path)
            text = path.read_text(encoding="utf-8-sig")
            declarations = re.findall(
                r'#\[path\s*=\s*"([^"]+)"\]\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z0-9_]+)\s*;',
                text,
            )
            for target, module in declarations:
                source_path = path.relative_to(ROOT).as_posix()
                # Rust resolves #[path] inside this inline module relative to
                # its logical module directory, even though it has no .rs file.
                inline_directory = {
                    ("tests/jq-readonly/harness.rs", "powershell_mode_validation"): "tools",
                    ("tests/jq-readonly/harness.rs", "powershell_path_validation"): "tools",
                }.get((source_path, module), "")
                child = (path.parent / inline_directory / target).resolve()
                reachable.add((source_path, target, module))
                if child.is_relative_to(ROOT) and child.suffix == ".rs":
                    pending.append(child)

        self.assertSetEqual(set(wiring), EXPECTED_WIRING)
        self.assertTrue(EXPECTED_WIRING - automatic_modules <= reachable)
        self.assertSetEqual(
            automatic_modules,
            {("rust/tty/busy_command_tests.rs", "automatic", "busy_command_tests")},
        )
        for path, target, module in sorted(EXPECTED_WIRING):
            with self.subTest(path=path, target=target):
                if target == "automatic":
                    continue
                declaration = (
                    r'#\[path\s*=\s*"' + re.escape(target)
                    + r'"\]\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+' + re.escape(module) + r'\s*;'
                )
                self.assertRegex((ROOT / path).read_text(encoding="utf-8"), declaration)

    def test_python_test_command_is_synchronized(self) -> None:
        script = (ROOT / "tests/run-regressions.ps1").read_text(encoding="utf-8")
        match = re.search(r'(?m)^\s*\$pythonTests = "([^"]+)"$', script)
        self.assertIsNotNone(match)
        assert match is not None
        self.assertEqual(match.group(1), PYTHON_TESTS)

    def test_python_runner_fixture_flag_is_scoped_and_restored(self) -> None:
        script = (ROOT / "tests/run-regressions.ps1").read_text(encoding="utf-8")
        variables = re.search(r"(?m)^\$variables = @\(([^)]*)\)$", script)
        self.assertIsNotNone(variables)
        assert variables is not None
        self.assertIn("'CODENESS_RUNNER_TESTS'", variables.group(1))
        self.assertIn("$saved[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')", script)
        self.assertIn("[Environment]::SetEnvironmentVariable($name, $value, 'Process')", script)

        enable = "$env:CODENESS_RUNNER_TESTS = '1'"
        python_run = "Invoke-PythonRegressions $pythonPath $pythonTests $pythonLog"
        self.assertEqual(script.count(enable), 1)
        self.assertLess(script.index(enable), script.index(python_run))

    def test_permission_binary_target_and_runner_call_are_synchronized(self) -> None:
        cargo_toml = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
        self.assertRegex(
            cargo_toml,
            r'(?ms)^\[\[bin\]\]\s*^test = true\s*^name = "codeness"\s*^path = "rust/main\.rs"',
        )
        script = (ROOT / "tests/run-regressions.ps1").read_text(encoding="utf-8")
        self.assertRegex(
            script,
            r"(?m)^\s*\$permissionLog = Join-Path \$logRoot '12-permissions\.log'\s*$",
        )
        self.assertRegex(
            script,
            r"(?m)^\s*Invoke-Cargo \(@\('test'\) \+ \$flags \+ @\('--bin', 'codeness', 'permissions::'\)\) -LogPath \$permissionLog\s*$",
        )
        self.assertRegex(
            script,
            r"(?m)^\s*\$permissionDispatchLog = Join-Path \$logRoot '13-permission-dispatch\.log'\s*$",
        )
        self.assertRegex(
            script,
            r"(?m)^\s*Invoke-Cargo \(@\('test'\) \+ \$flags \+ @\('--bin', 'codeness', 'tool_loop::permission_dispatch_regressions::'\)\) -LogPath \$permissionDispatchLog\s*$",
        )
        permission_call = "Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'permissions::')) -LogPath $permissionLog"
        permission_dispatch_call = "Invoke-Cargo (@('test') + $flags + @('--bin', 'codeness', 'tool_loop::permission_dispatch_regressions::')) -LogPath $permissionDispatchLog"
        self.assertIn(permission_call, script)
        self.assertIn(permission_dispatch_call, script)
        self.assertLess(script.index(permission_call), script.index(permission_dispatch_call))
        self.assertLess(script.index(permission_dispatch_call), script.index("if (-not $SkipRootCheck)"))
        self.assertIn("$flags = @('--locked')", script)
        self.assertIn("if ($Offline) { $flags += '--offline' }", script)
        for log in EXPECTED_LOGS[-2:]:
            self.assertIn(log.split("-", 1)[1], script)
        self.assertRegex(
            script,
            r"(?m)^\s*\$apiErrorLog = Join-Path \$logRoot '16-api-error-invariants\.log'\s*$",
        )
        self.assertRegex(
            script,
            r"(?m)^\s*Invoke-Cargo \(@\('test'\) \+ \$flags \+ @\('--bin', 'codeness', 'api_error_invariant_regressions::'\)\) -LogPath \$apiErrorLog\s*$",
        )

    def test_static_required_inputs_are_present_in_probe_fixtures(self) -> None:
        script = (ROOT / "tests/run-regressions.ps1").read_text(encoding="utf-8")
        start_marker = "    $required = @("
        end_marker = "    foreach ($suite in $suites) {"
        start = script.index(start_marker) + len(start_marker)
        end = script.index(end_marker, start)
        static_required = set(re.findall(r"'([^']+)'", script[start:end]))
        self.assertTrue(static_required)
        self.assertLessEqual(static_required, set(REQUIRED_PROBE_FILES))

    def test_readme_documents_every_root_binary_filter(self) -> None:
        readme = (ROOT / "tests/README.md").read_text(encoding="utf-8")
        root_filters = [
            arguments[arguments.index("--bin") + 2]
            for _program, arguments in EXPECTED_RUST_CALLS
            if "--bin" in arguments and arguments[arguments.index("--bin") + 1] == "codeness"
        ]

        script = (ROOT / "tests/run-regressions.ps1").read_text(encoding="utf-8")
        runner_filters = re.findall(
            r"Invoke-Cargo \(@\('test'\) \+ \$flags \+ @\('--bin', 'codeness', '([^']+)'\)\)",
            script,
        )
        self.assertEqual(runner_filters, root_filters)
        self.assertEqual(len(FOCUSED_ROOT_FILTERS), len(FOCUSED_ROOT_LOGS))
        self.assertIn(f"{len(root_filters)} focused filters", readme)
        self.assertNotIn("five focused filters", readme)
        filter_section = readme.split("## Root binary focused regression filters", 1)[1]
        self.assertIn(f"these {len(root_filters)} root binary filters", filter_section)
        filter_block = re.search(r"```powershell\r?\n(.*?)```", filter_section, re.DOTALL)
        self.assertIsNotNone(filter_block)
        assert filter_block is not None
        documented_filters = re.findall(
            r"(?m)^test --locked --offline --bin codeness (\S+)$",
            filter_block.group(1),
        )
        self.assertEqual(documented_filters, root_filters)

        self.assertIn("summary.json` records the command-to-log mapping", readme)
        self.assertNotIn("14-root-cargo-check.log", readme)
        self.assertNotIn("15-python-regressions.log", readme)

    def test_development_workflow_uses_supported_runner_inputs(self) -> None:
        workflow = (ROOT / ".github/workflows/development.yml").read_text(encoding="utf-8")
        script = (ROOT / "tests/run-regressions.ps1").read_text(encoding="utf-8")
        parameter_block = re.search(r"(?ms)^param\((.*?)^\)", script)
        self.assertIsNotNone(parameter_block)
        assert parameter_block is not None
        supported = set(re.findall(r"\$(\w+)", parameter_block.group(1)))

        preflight = re.search(
            r"(?m)^\s*\.\\tests\\run-regressions\.ps1\s+([^\r\n]+)$",
            workflow,
        )
        self.assertIsNotNone(preflight)
        assert preflight is not None
        self.assertTrue(preflight.group(1).startswith("-CheckInputsOnly"))
        self.assertTrue(set(re.findall(r"-(\w+)", preflight.group(1))) <= supported)

        parameters = re.search(r"(?ms)^\s*\$parameters\s*=\s*@\{(.*?)^\s*\}", workflow)
        self.assertIsNotNone(parameters)
        assert parameters is not None
        keys = set(re.findall(r"(?m)^\s*(\w+)\s*=", parameters.group(1)))
        if re.search(r"\$parameters\.(\w+)\s*=", workflow):
            keys.update(re.findall(r"\$parameters\.(\w+)\s*=", workflow))
        self.assertTrue(keys <= supported)
        self.assertEqual(workflow.count("EXPECTED_SHA: ${{ github.sha }}"), 3)
        self.assertEqual(workflow.count("git rev-parse HEAD"), 3)
        self.assertEqual(workflow.count("git status --porcelain=v1 --untracked-files=all"), 1)
        self.assertIn("CODENESS_RUNNER_TESTS: '1'", workflow)
        self.assertIn("$inventoryPath = Join-Path $env:RUNNER_TEMP 'repository-doc-inventory.json'", workflow)
        self.assertIn("python scripts/tracked_doc_inventory.py --root . --scope repository --output $inventoryPath", workflow)
        self.assertNotIn("--include-archives", workflow)

    def test_suite_classification_accounts_for_all_test_manifests(self) -> None:
        script = (ROOT / "tests/run-regressions.ps1").read_text(encoding="utf-8")
        suites_block = re.search(r"(?ms)^\s*\$suites\s*=\s*@\((.*?)\)", script)
        self.assertIsNotNone(suites_block)
        assert suites_block is not None
        registered = re.findall(r"'([^']+)'", suites_block.group(1))
        self.assertEqual(registered, list(SUITES))

        excluded_block = re.search(r"(?ms)^\$excludedSuites\s*=\s*\[ordered\]@\{(.*?)^\}", script)
        self.assertIsNotNone(excluded_block)
        assert excluded_block is not None
        excluded = re.findall(r"(?m)^\s*'([^']+)'\s*=", excluded_block.group(1))
        self.assertEqual(excluded, list(EXCLUDED_SUITES))
        self.assertTrue(set(registered).isdisjoint(excluded))

        manifests = sorted(
            path.parent.name
            for path in (ROOT / "tests").glob("*/Cargo.toml")
            if path.is_file()
        )
        self.assertEqual(set(manifests), set(registered) | set(excluded))

        readme = (ROOT / "tests/README.md").read_text(encoding="utf-8")
        for name in EXCLUDED_SUITES:
            self.assertIn(f"`{name}`", readme)

    def test_timeout_and_summary_contract_is_declared(self) -> None:
        script = (ROOT / "tests/run-regressions.ps1").read_text(encoding="utf-8")
        self.assertRegex(
            script,
            r"(?m)^\s*\[ValidateRange\(1,\s*86400\)\]\[int\]\$CommandTimeoutSeconds\s*=\s*1800,\s*$",
        )
        self.assertIn("$commandResults = [Collections.ArrayList]::new()", script)
        self.assertIn("[Console]::Error.WriteLine($line)", script)
        for field in (
            "command_timeout_seconds = $CommandTimeoutSeconds",
            "timed_out_command = $timedOutCommand",
            "failure_reason = $runError",
            "excluded_suites = $excludedSuites",
            "commands = @($commandResults.ToArray())",
        ):
            self.assertIn(field, script)


def _required_probe_files() -> tuple[str, ...]:
    required = [
        "tests/run-regressions.ps1", "tests/test_regression_runner.py",
        "scripts/disk.ps1", "scripts/ab_prompt_experiment.py", "Cargo.toml", "Cargo.lock",
        "rust/streaming_tool_executor.rs", "tests/streaming_progress_regressions.rs",
        "rust/tty/progress_throttle.rs",
        "rust/mcp_claudeai_response.rs", "tests/mcp_response_regressions.rs",
        "rust/mcp/elicitation_validation.rs",
        "rust/files_api.rs", "tests/files_api_status_regressions.rs",
        "rust/files_metadata_response.rs", "tests/files_metadata_response_regressions.rs",
        "rust/token_count_response.rs", "tests/token_count_response_regressions.rs",
        "rust/tools/task_store.rs", "rust/tools/json_ordered.rs", "rust/tools/ordered_json.rs",
        "rust/tools/team.rs", "rust/words.rs", "tests/task-store/team_create.rs",
        "rust/legacy_sidecar.rs", "tests/legacy_sidecar_regressions.rs",
        "rust/codeness_config.rs", "tests/codeness_transaction_regressions.rs",
        "rust/legacy_config.rs", "tests/legacy_config_import_regressions.rs",
        "rust/native_installer.rs", "tests/native_installer_update_regressions.rs",
        "rust/windows_process.rs", "tests/windows_process_regressions.rs",
        "rust/pty.rs", "tests/persistence/pty_regressions.rs",
        "rust/async_host.rs", "rust/tty.rs", "rust/tty/busy_command_tests.rs",
        "rust/tty/live_band_layout.rs", "tests/corrupted_config_backup_regressions.rs",
        "tests/historical_credential_backup_regressions.rs",
        "tests/protected_custom_credential_read_regressions.rs",
        "rust/provider_types.rs", "rust/custom_api_storage.rs",
        "rust/tools/bash_security.rs", "rust/tools/bash_security_corpus.rs",
        "rust/tools/bash_semantics.rs",
        "rust/permission_mode.rs",
        "rust/tools/powershell_mode_validation.rs", "rust/tools/powershell_path_validation.rs",
        "rust/tools/path_validation.rs", "rust/tools/readonly_validation.rs",
        "rust/main.rs", "rust/permissions.rs", "rust/workspace_trust.rs",
        "rust/config.rs", "rust/output_styles.rs", "rust/tools/workspace.rs",
        "rust/cli_args.rs", "rust/auth.rs", "rust/file_history.rs", "rust/validation.rs",
        "rust/permission_updates.rs", "rust/subagent_runner.rs", "rust/session.rs",
        "rust/tty/live_controls.rs",
        "rust/tools/file_tools.rs",
        "rust/remote_transport.rs", "tests/remote_transport_regressions.rs",
        "rust/upstream_proxy.rs", "tests/upstream_proxy_deadline_regressions.rs",
        "rust/session_jsonl.rs", "tests/session-import/regressions.rs",
        "rust/api.rs", "rust/transport_deadline.rs", "rust/proxy_bypass.rs", "rust/mtls.rs",
        "rust/permission_rules.rs", "rust/subprocess_env.rs", "rust/security.rs", "rust/hooks.rs",
        "rust/worktree_git.rs", "rust/tools/worktree_safety.rs", "tests/worktree-session/harness.rs",
        "rust/mcp/legacy.rs", "rust/tty/ui/design.rs", "rust/tty/terminal_input_mode.rs",
        "rust/command_history/mod.rs", "rust/command_history/tests.rs",
        "rust/git_operation.rs", "rust/providers.rs",
        "rust/tools/lsp_tool.rs", "rust/tools/lsp_tool/formatters.rs",
        "rust/tools/lsp_tool/discovery_tests.rs", "rust/tools/lsp_tool/tests.rs",
        "rust/tool_loop.rs", "tests/permission-dispatch/regressions.rs",
        "tests/jq-readonly/regressions.rs", "tests/jq-readonly/powershell_permission_regressions.rs",
        "tests/jq-readonly/README.md",
    ]
    for suite in SUITES:
        required.extend(f"tests/{suite}/{file}" for file in ("Cargo.toml", "Cargo.lock", "harness.rs"))
    for module in (
        "token_count", "bootstrap_response", "config_transaction", "credential_document",
        "fs_atomic", "startup_settings", "tip_persistence",
    ):
        required.append(f"rust/{module}.rs")
        test = "atomic_write" if module == "fs_atomic" else module
        required.append(f"tests/{test}_regressions.rs")
    return tuple(required)


REQUIRED_PROBE_FILES = _required_probe_files()
REQUIRED_PROBE_DIRS = tuple(sorted({
    Path(file).parent.as_posix()
    for file in REQUIRED_PROBE_FILES
    if Path(file).parent != Path(".")
}))
CMD_UNSAFE_CHARS = frozenset('&|<>^%\t"\r\n')
PROBE_WORKERS = min(4, max(1, os.cpu_count() or 1))


def _link_or_copy(source: Path, destination: Path) -> None:
    try:
        os.link(source, destination)
    except OSError:
        shutil.copy2(source, destination)


def _build_probe_tool_source() -> str:
    return (
        "import json, os, sys\n"
        "from pathlib import Path\n"
        "path = Path(os.environ['PROBE_CALLS'])\n"
        "count = len(path.read_text().splitlines()) if path.exists() else 0\n"
        f"names = {VARIABLES!r}\n"
        "if sys.argv[1] == 'cargo' and sys.argv[2:3] == ['test']:\n"
        "    zero_tests = os.environ['PROBE_ZERO_TESTS'] == '1' or (\n"
        "        os.environ['PROBE_ZERO_PERMISSION_TESTS'] == '1' and 'permissions::' in sys.argv) or (\n"
        "        os.environ['PROBE_ZERO_PERMISSION_DISPATCH_TESTS'] == '1' and 'tool_loop::permission_dispatch_regressions::' in sys.argv)\n"
        "    if zero_tests:\n"
        "        print('test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out')\n"
        "    elif 'config::startup_global_config_tests::' in sys.argv:\n"
        "        print('test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out')\n"
        "    else:\n"
        "        print('test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out')\n"
        "if sys.argv[1] == 'python':\n"
        "    print('CODENESS_PYTHON_RESULT tests=2 passed=2 failures=0 errors=0 skipped=0 executed=2')\n"
        "with path.open('a', encoding='utf-8') as stream:\n"
        "    stream.write(json.dumps({'tool': sys.argv[1], 'arguments': sys.argv[2:], "
        "'environment': {name: os.environ.get(name) for name in names}}) + '\\n')\n"
        "if count + 1 == int(os.environ['PROBE_HANG_ON']):\n"
        "    print('probe-partial-output-before-timeout', flush=True)\n"
        "    print('probe-partial-stderr-before-timeout', file=sys.stderr, flush=True)\n"
        "    import time\n"
        "    time.sleep(30)\n"
        "sys.exit(37 if count + 1 == int(os.environ['PROBE_FAILURE']) else 0)\n"
    )


def _build_fast_cargo_cmd_source() -> str:
    lines = [
        "@echo off",
        "setlocal",
        'set "COUNT=0"',
        'if exist "%PROBE_COUNT_FILE%" set /p COUNT=<"%PROBE_COUNT_FILE%"',
        "set /a COUNT+=1",
        '>"%PROBE_COUNT_FILE%" echo %COUNT%',
        'if /i "%~1"=="test" goto :do_test',
        "goto :record",
        ":do_test",
        'if "%PROBE_ZERO_TESTS%"=="1" goto :zero_tests',
        'if "%PROBE_ZERO_PERMISSION_TESTS%"=="1" goto :check_zero_perm',
        "goto :check_zero_dispatch_guard",
        ":check_zero_perm",
        'for %%A in (%*) do if "%%~A"=="permissions::" goto :zero_tests',
        ":check_zero_dispatch_guard",
        'if "%PROBE_ZERO_PERMISSION_DISPATCH_TESTS%"=="1" goto :check_zero_dispatch',
        "goto :check_provider_recovery",
        ":check_zero_dispatch",
        'for %%A in (%*) do if "%%~A"=="tool_loop::permission_dispatch_regressions::" goto :zero_tests',
        ":check_provider_recovery",
        'for %%A in (%*) do if "%%~A"=="config::codeness_config::transaction_regressions::" goto :thirty_nine_tests',
        'for %%A in (%*) do if "%%~A"=="config::startup_global_config_tests::" goto :eight_tests',
        ":two_tests",
        "echo test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out",
        "goto :record",
        ":eight_tests",
        "echo test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out",
        "goto :record",
        ":thirty_nine_tests",
        "echo test result: ok. 39 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out",
        "goto :record",
        ":zero_tests",
        "echo test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out",
        ":record",
    ]
    for name in VARIABLES:
        lines.append(f'set "V_{name}=__UNSET__"')
        lines.append(f'if defined {name} set "V_{name}=%{name}%"')
    value_fields = "\t".join(f"%V_{name}%" for name in VARIABLES)
    lines.append(f'>>"%PROBE_CALLS%" echo CMD\tcargo\t%*\t{value_fields}')
    lines.append('if "%COUNT%"=="%PROBE_FAILURE%" exit /b 37')
    lines.append("exit /b 0")
    return "\r\n".join(lines) + "\r\n"


def _parse_probe_calls(calls: Path) -> list[dict]:
    if not calls.exists():
        return []
    records: list[dict] = []
    for line in calls.read_text(encoding="utf-8").splitlines():
        if line.startswith("{"):
            records.append(json.loads(line))
        elif line.startswith("CMD\t"):
            parts = line.split("\t")
            arguments = parts[2].split() if parts[2].strip() else []
            environment = {
                name: (None if value == "__UNSET__" else value)
                for name, value in zip(VARIABLES, parts[3:])
            }
            records.append({"tool": parts[1], "arguments": arguments, "environment": environment})
        else:
            raise AssertionError(f"Unexpected probe call line: {line!r}")
    return records


_WORKER_SCRIPT = r"""
$ErrorActionPreference = 'Stop'
$names = @('CARGO_TARGET_DIR', 'CARGO_BUILD_BUILD_DIR', 'CARGO_HOME', 'CARGO_INCREMENTAL', 'RUSTUP_HOME', 'SCCACHE_DIR', 'TEMP', 'TMP', 'TMPDIR', 'PYTHONPYCACHEPREFIX', 'CODENESS_TEST_LOG_DIR', 'CODENESS_RUNNER_TESTS', 'NO_PROXY', 'CODENESS_TUI_PROBE_EXE')
$baselineLocation = (Get-Location).Path
$baselineEnv = @{}
foreach ($entry in [Environment]::GetEnvironmentVariables('Process').GetEnumerator()) {
    $baselineEnv[[string]$entry.Key] = [string]$entry.Value
}
function Get-ProbeEnvironment {
    $snapshot = @{}
    foreach ($name in $names) { $snapshot[$name] = [Environment]::GetEnvironmentVariable($name, 'Process') }
    return $snapshot
}
while ($null -ne ($requestLine = [Console]::In.ReadLine())) {
    if ($requestLine -eq 'EXIT') { break }
    $request = $requestLine | ConvertFrom-Json
    $probeId = [string]$request.id
    $sentinel = "__PROBE_DONE__$probeId"
    $touchedKeys = [Collections.Generic.List[string]]::new()
    try {
        foreach ($prop in $request.env.PSObject.Properties) {
            $key = [string]$prop.Name
            [void]$touchedKeys.Add($key)
            if ($null -eq $prop.Value) {
                [Environment]::SetEnvironmentVariable($key, [NullString]::Value, 'Process')
            } else {
                [Environment]::SetEnvironmentVariable($key, [string]$prop.Value, 'Process')
            }
        }
        foreach ($name in $names) { [Environment]::SetEnvironmentVariable($name, ('C:\outside\' + $name), 'Process') }
        if ($env:PROBE_TUI_EXE) {
            [Environment]::SetEnvironmentVariable('CODENESS_TUI_PROBE_EXE', $env:PROBE_TUI_EXE, 'Process')
        }
        if ($env:PROBE_TUI_MISSING -eq '1') {
            [Environment]::SetEnvironmentVariable('CODENESS_TUI_PROBE_EXE', $null, 'Process')
        }
        # Restoration must preserve absent variables too.
        [Environment]::SetEnvironmentVariable('TMPDIR', $null, 'Process')
        if ($env:PROBE_NO_PROXY_ABSENT -eq '1') {
            [Environment]::SetEnvironmentVariable('NO_PROXY', $null, 'Process')
        }
        if ($env:PROBE_ABSENT -eq '1') {
            foreach ($name in $names) { [Environment]::SetEnvironmentVariable($name, $null, 'Process') }
        }
        $before = Get-ProbeEnvironment
        # Function mocks must never count as running the native test processes. Seed a
        # stale nonzero code too: each native command must report its own exit status.
        function global:cargo { throw 'PowerShell Cargo mock must not satisfy the gate.' }
        function global:python { throw 'PowerShell Python mock must not satisfy the gate.' }
        $global:LASTEXITCODE = 37
        $locationBefore = (Get-Location).Path
        $parameters = @{Offline=$true; StorageRoot=$env:PROBE_STORAGE}
        if ($env:PROBE_MIN_FREE -ne '20') { $parameters.MinFreeGB = [int]$env:PROBE_MIN_FREE }
        if ($env:PROBE_CACHE) { $parameters.CacheRoot = $env:PROBE_CACHE }
        if ($env:PROBE_SKIP_ROOT -eq '1') { $parameters.SkipRootCheck = $true }
        if ($env:PROBE_INPUTS_ONLY -eq '1') { $parameters.CheckInputsOnly = $true }
        if ($env:PROBE_TIMEOUT) { $parameters.CommandTimeoutSeconds = [int]$env:PROBE_TIMEOUT }
        if ($env:PROBE_TUI -eq '1') { $parameters.RunTuiProbe = $true }
        $success = $false
        $message = $null
        try { & (Join-Path $env:PROBE_ROOT 'tests/run-regressions.ps1') @parameters; $success = $true }
        catch { $message = $_.Exception.Message }
        @{success=$success; message=$message; before=$before; after=(Get-ProbeEnvironment);
            locationBefore=$locationBefore; locationAfter=(Get-Location).Path} |
            ConvertTo-Json -Depth 8 | Set-Content -LiteralPath $env:PROBE_OUTPUT -Encoding UTF8
    }
    finally {
        Set-Location -LiteralPath $baselineLocation
        foreach ($key in $touchedKeys) {
            if ($baselineEnv.ContainsKey($key)) {
                [Environment]::SetEnvironmentVariable($key, $baselineEnv[$key], 'Process')
            } else {
                [Environment]::SetEnvironmentVariable($key, [NullString]::Value, 'Process')
            }
        }
        foreach ($name in $names) {
            if ($baselineEnv.ContainsKey($name)) {
                [Environment]::SetEnvironmentVariable($name, $baselineEnv[$name], 'Process')
            } else {
                [Environment]::SetEnvironmentVariable($name, [NullString]::Value, 'Process')
            }
        }
        [Console]::Out.WriteLine($sentinel)
        [Console]::Out.Flush()
        [Console]::Error.WriteLine($sentinel)
        [Console]::Error.Flush()
    }
}
"""


class _PowerShellWorker:
    def __init__(self, script_path: Path) -> None:
        self._proc = subprocess.Popen(
            [POWERSHELL, "-NoProfile", "-NonInteractive", "-File", str(script_path)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        self._stdout_queue: queue.Queue[str | None] = queue.Queue()
        self._stderr_queue: queue.Queue[str | None] = queue.Queue()
        self._seq = 0
        self._stdout_thread = threading.Thread(
            target=self._pump, args=(self._proc.stdout, self._stdout_queue), daemon=True
        )
        self._stderr_thread = threading.Thread(
            target=self._pump, args=(self._proc.stderr, self._stderr_queue), daemon=True
        )
        self._stdout_thread.start()
        self._stderr_thread.start()

    @staticmethod
    def _pump(stream, target: queue.Queue[str | None]) -> None:
        try:
            for line in stream:
                target.put(line)
        finally:
            target.put(None)

    def _read_until(self, source: queue.Queue[str | None], sentinel: str, deadline: float) -> str:
        lines: list[str] = []
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError(f"PowerShell worker timed out waiting for {sentinel}")
            try:
                item = source.get(timeout=remaining)
            except queue.Empty as exc:
                raise TimeoutError(f"PowerShell worker timed out waiting for {sentinel}") from exc
            if item is None:
                raise RuntimeError(
                    f"PowerShell worker exited prematurely (returncode={self._proc.poll()}); "
                    f"partial output: {''.join(lines)}"
                )
            if item.rstrip("\r\n") == sentinel:
                return "".join(lines)
            lines.append(item)

    def run(self, env_updates: dict[str, str | None], timeout: float = 30.0) -> tuple[str, str]:
        assert self._proc.stdin is not None
        self._seq += 1
        probe_id = str(self._seq)
        sentinel = f"__PROBE_DONE__{probe_id}"
        self._proc.stdin.write(json.dumps({"id": probe_id, "env": env_updates}) + "\n")
        self._proc.stdin.flush()
        deadline = time.monotonic() + timeout
        stdout = self._read_until(self._stdout_queue, sentinel, deadline)
        stderr = self._read_until(self._stderr_queue, sentinel, deadline)
        return stdout, stderr

    def close(self) -> None:
        try:
            if self._proc.poll() is None and self._proc.stdin is not None:
                try:
                    self._proc.stdin.write("EXIT\n")
                    self._proc.stdin.flush()
                except OSError:
                    pass
                try:
                    self._proc.stdin.close()
                except OSError:
                    pass
                try:
                    self._proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    self._proc.kill()
                    self._proc.wait(timeout=5)
        finally:
            if self._proc.stdout is not None:
                self._proc.stdout.close()
            if self._proc.stderr is not None:
                self._proc.stderr.close()


@unittest.skipUnless(
    RUNNER_TESTS_ENABLED and os.name == "nt" and POWERSHELL and FIXTURES.is_dir(),
    "set CODENESS_RUNNER_TESTS=1 with Windows PowerShell and the approved fixture directory",
)
class RegressionRunnerTests(unittest.TestCase):
    _template_dir: tempfile.TemporaryDirectory[str] | None = None
    _template_checkout: Path | None = None
    _probe_tool: Path | None = None
    _fast_cargo_cmd: Path | None = None
    _python_probe_cmd: Path | None = None
    _cargo_probe_cmd: Path | None = None
    _worker_script: Path | None = None
    _worker_pool: queue.LifoQueue[_PowerShellWorker] | None = None
    _executor: concurrent.futures.ThreadPoolExecutor | None = None
    _init_lock = threading.Lock()

    @classmethod
    def setUpClass(cls) -> None:
        super().setUpClass()
        cls._init_template()

    @classmethod
    def tearDownClass(cls) -> None:
        try:
            if cls._executor is not None:
                cls._executor.shutdown(wait=True)
                cls._executor = None
            if cls._worker_pool is not None:
                while True:
                    try:
                        worker = cls._worker_pool.get_nowait()
                    except queue.Empty:
                        break
                    worker.close()
                cls._worker_pool = None
        finally:
            if cls._template_dir is not None:
                cls._template_dir.cleanup()
                cls._template_dir = None
            cls._template_checkout = None
            cls._probe_tool = None
            cls._fast_cargo_cmd = None
            cls._python_probe_cmd = None
            cls._cargo_probe_cmd = None
            cls._worker_script = None
            super().tearDownClass()

    @classmethod
    def _init_template(cls) -> None:
        if cls._template_dir is not None:
            return
        with cls._init_lock:
            if cls._template_dir is not None:
                return
            template_dir = tempfile.TemporaryDirectory(prefix="regression-runner-template-", dir=FIXTURES)
            base = Path(template_dir.name)
            checkout = base / "checkout"
            helpers = base / "helpers"
            helpers.mkdir()
            for rel_dir in REQUIRED_PROBE_DIRS:
                (checkout / rel_dir).mkdir(parents=True, exist_ok=True)
            for rel_file in REQUIRED_PROBE_FILES:
                shutil.copy2(ROOT / rel_file, checkout / rel_file)
            probe_tool = helpers / "probe-tool.py"
            probe_tool.write_text(_build_probe_tool_source(), encoding="utf-8")
            fast_cargo_cmd = helpers / "cargo-fast.cmd"
            fast_cargo_cmd.write_text(_build_fast_cargo_cmd_source(), encoding="utf-8")
            cargo_probe_cmd = helpers / "cargo-probe.cmd"
            cargo_probe_cmd.write_text(
                f'@echo off\n"{sys.executable}" -I "{probe_tool}" cargo %*\nexit /b %errorlevel%\n',
                encoding="utf-8",
            )
            python_probe_cmd = helpers / "python-probe.cmd"
            python_probe_cmd.write_text(
                f'@echo off\n"{sys.executable}" -I "{probe_tool}" python %*\nexit /b %errorlevel%\n',
                encoding="utf-8",
            )
            worker_script = helpers / "worker.ps1"
            worker_script.write_text(_WORKER_SCRIPT, encoding="utf-8")
            cls._template_checkout = checkout
            cls._probe_tool = probe_tool
            cls._fast_cargo_cmd = fast_cargo_cmd
            cls._cargo_probe_cmd = cargo_probe_cmd
            cls._python_probe_cmd = python_probe_cmd
            cls._worker_script = worker_script
            cls._worker_pool = queue.LifoQueue()
            cls._executor = concurrent.futures.ThreadPoolExecutor(max_workers=PROBE_WORKERS)
            cls._template_dir = template_dir

    @classmethod
    def _run_in_worker(cls, probe_env: dict[str, str | None], timeout: float = 60.0) -> tuple[str, str]:
        cls._init_template()
        assert cls._worker_script is not None
        assert cls._worker_pool is not None
        try:
            worker = cls._worker_pool.get_nowait()
        except queue.Empty:
            worker = _PowerShellWorker(cls._worker_script)
        try:
            result = worker.run(probe_env, timeout=timeout)
        except Exception:
            worker.close()
            raise
        cls._worker_pool.put(worker)
        return result

    def _submit_probes(self, specs: list[tuple[tuple, dict]]) -> list[tuple[tuple, concurrent.futures.Future[dict]]]:
        self._init_template()
        assert self._executor is not None
        return [(key, self._executor.submit(self.run_probe, **kwargs)) for key, kwargs in specs]

    def run_probe(self, *, failure: int = 0, cache: str | None = None,
                  skip_root: bool = False, min_free: int = 20, absent: bool = False,
                  missing: str | None = None, inputs_only: bool = False,
                  unwired: tuple[str, str] | None = None,
                  no_proxy_absent: bool = False, no_proxy_empty: bool = False, unregistered: bool = False,
                  excluded_manifests: tuple[str, ...] = (),
                  zero_tests: bool = False, zero_permission_tests: bool = False,
                  zero_permission_dispatch_tests: bool = False,
                  direct: bool = False, python_fixture: str | None = None,
                  python_fixture_name: str = "test_regression_runner.py",
                  timeout_seconds: int | None = None, hang_on: int = 0,
                  tui_probe: str | None = None, tui_missing: bool = False) -> dict:
        # These probes test orchestration, not Rust behavior. Only native .cmd
        # stubs are on PATH; no real Cargo command is permitted in this suite.
        self._init_template()
        assert self._template_checkout is not None
        assert self._fast_cargo_cmd is not None
        assert self._cargo_probe_cmd is not None
        assert self._python_probe_cmd is not None
        template_checkout = self._template_checkout
        with tempfile.TemporaryDirectory(prefix="regression-runner-", dir=FIXTURES) as temporary:
            root = Path(temporary)
            for rel_dir in REQUIRED_PROBE_DIRS:
                (root / rel_dir).mkdir(parents=True, exist_ok=True)
            skip_link: set[str] = set()
            if missing:
                skip_link.add(Path(missing).as_posix())
            if unwired:
                skip_link.add(Path(unwired[0]).as_posix())
            if python_fixture is not None:
                skip_link.add("tests/test_regression_runner.py")
                skip_link.add(f"tests/{python_fixture_name}")
            for file in REQUIRED_PROBE_FILES:
                if file in skip_link:
                    continue
                _link_or_copy(template_checkout / file, root / file)
            if unregistered:
                manifest = root / "tests/new-suite/Cargo.toml"
                manifest.parent.mkdir()
                _link_or_copy(template_checkout / "tests/task-store/Cargo.toml", manifest)
            for suite_name in excluded_manifests:
                manifest = root / "tests" / suite_name / "Cargo.toml"
                manifest.parent.mkdir(parents=True, exist_ok=True)
                _link_or_copy(template_checkout / "tests/task-store/Cargo.toml", manifest)
            if unwired:
                file, declaration = unwired
                source = (template_checkout / file).read_text(encoding="utf-8")
                self.assertIn(declaration, source, "Wiring negative control must remove a real declaration")
                (root / file).write_text(source.replace(declaration, "", 1), encoding="utf-8")
            if python_fixture is not None:
                original = root / "tests/test_regression_runner.py"
                destination = root / "tests" / python_fixture_name
                if destination != original:
                    original.write_text("", encoding="utf-8")
                destination.write_text(python_fixture, encoding="utf-8")
            calls = root / "calls.jsonl"
            count_file = root / "calls.count"
            native = root / "native tools"
            native.mkdir()
            env_no_proxy = os.environ.get("NO_PROXY")
            direct_no_proxy_safe = (
                not direct
                or env_no_proxy is None
                or (env_no_proxy != "" and not any(ch in CMD_UNSAFE_CHARS for ch in env_no_proxy))
            )
            use_fast_cargo = hang_on == 0 and not no_proxy_empty and direct_no_proxy_safe
            _link_or_copy(
                self._fast_cargo_cmd if use_fast_cargo else self._cargo_probe_cmd,
                native / "cargo.cmd",
            )
            if python_fixture is None:
                _link_or_copy(self._python_probe_cmd, native / "python.cmd")
            output = root / "probe.json"
            storage = root / "managed storage"
            # Do not leave the real Cargo/rustup directory reachable if command
            # resolution regresses. Only the stubs, Python and Windows tools are
            # available; the isolated Python-fixture cases need the real Python.
            probe_path = os.pathsep.join((
                str(native), str(Path(sys.executable).parent),
                str(Path(os.environ["SystemRoot"]) / "System32"),
            ))
            probe_env: dict[str, str | None] = {
                "PROBE_ROOT": str(root),
                "PROBE_OUTPUT": str(output),
                "PROBE_STORAGE": str(storage),
                "LOCALAPPDATA": str(root),
                "PATH": probe_path,
                "PROBE_CALLS": str(calls),
                "PROBE_COUNT_FILE": str(count_file),
                "PROBE_FAILURE": str(failure),
                "PROBE_HANG_ON": str(hang_on),
                "PROBE_TIMEOUT": "" if timeout_seconds is None else str(timeout_seconds),
                "PROBE_ZERO_TESTS": "1" if zero_tests else "0",
                "PROBE_ZERO_PERMISSION_TESTS": "1" if zero_permission_tests else "0",
                "PROBE_ZERO_PERMISSION_DISPATCH_TESTS": "1" if zero_permission_dispatch_tests else "0",
                "PROBE_CACHE": str(storage / "shared target") if cache == "fixture" else cache or "",
                "PROBE_ABSENT": "1" if absent else "0",
                "PROBE_SKIP_ROOT": "1" if skip_root else "0",
                "PROBE_MIN_FREE": str(min_free),
                "PROBE_INPUTS_ONLY": "1" if inputs_only else "0",
                "PROBE_NO_PROXY_ABSENT": "1" if no_proxy_absent else "0",
                "PROBE_TUI": "1" if tui_probe is not None or tui_missing else "0",
                "PROBE_TUI_MISSING": "1" if tui_missing else "0",
            }
            if tui_probe:
                executable = root / "synthetic-probe.exe"
                executable.write_bytes(b"synthetic test fixture; not executed by the Cargo stub")
                probe_env["PROBE_TUI_EXE"] = str(executable)
            if direct:
                env = os.environ.copy()
                env.update({k: v for k, v in probe_env.items() if v is not None})
                if no_proxy_absent:
                    env.pop("NO_PROXY", None)
                elif no_proxy_empty:
                    env["NO_PROXY"] = ""
                command = [
                    POWERSHELL, "-NoProfile", "-NonInteractive",
                    "-File", str(root / "tests/run-regressions.ps1"),
                    "-Offline", "-StorageRoot", str(storage),
                ]
                if skip_root:
                    command.append("-SkipRootCheck")
                if timeout_seconds is not None:
                    command += ["-CommandTimeoutSeconds", str(timeout_seconds)]
                if tui_probe is not None:
                    command.append("-RunTuiProbe")
                completed = subprocess.run(
                    command,
                    env=env, capture_output=True, text=True, timeout=60,
                )
                result = {
                    "exit": completed.returncode,
                    "success": completed.returncode == 0,
                    "stdout": completed.stdout,
                    "stderr": completed.stderr,
                }
                original_no_proxy = env.get("NO_PROXY")
            else:
                stdout, stderr = self._run_in_worker(probe_env, timeout=60.0)
                self.assertTrue(output.exists(), f"Probe did not write output JSON.\n{stdout}{stderr}")
                result = json.loads(output.read_text(encoding="utf-8-sig"))
                result.update(stdout=stdout, stderr=stderr)
                original_no_proxy = result["before"]["NO_PROXY"]
            result["calls"] = _parse_probe_calls(calls)
            result["storage"] = str(storage)
            if result["calls"]:
                log_dir = Path(result["calls"][0]["environment"]["CODENESS_TEST_LOG_DIR"])
                self.assertEqual(log_dir.parent, storage / "logs" / "regressions")
                result["logs"] = [path.name for path in log_dir.glob("*.log")]
                result["log_contents"] = {
                    path.name: path.read_text(encoding="utf-8-sig")
                    for path in log_dir.glob("*.log")
                }
                result["summary"] = json.loads((log_dir / "summary.json").read_text(encoding="utf-8-sig"))
            result["original_no_proxy"] = original_no_proxy
            return result

    def assert_restored(self, result: dict) -> None:
        self.assertEqual(result["before"], result["after"])
        self.assertEqual(result["locationBefore"], result["locationAfter"])

    def assert_calls(self, result: dict, expected: list) -> None:
        self.assertEqual([(call["tool"], call["arguments"]) for call in result["calls"]], expected)
        for call in result["calls"]:
            with self.subTest(tool=call["tool"], arguments=call["arguments"], environment="NO_PROXY"):
                expected_no_proxy = "*" if (call["tool"], call["arguments"]) in LOOPBACK_CALLS else result["original_no_proxy"]
                self.assertEqual(call["environment"]["NO_PROXY"], expected_no_proxy)

    def test_default_shares_target_and_routes_all_caches_and_temp(self) -> None:
        result = self.run_probe()
        self.assertTrue(result["success"], result["message"])
        self.assert_restored(result)
        self.assert_calls(result, EXPECTED_CALLS)
        storage_root = Path(result["storage"])
        self.assertTrue(storage_root.is_relative_to(MANAGED))
        target = str(storage_root / "cargo-target-codeness")
        for call in result["calls"]:
            with self.subTest(tool=call["tool"], arguments=call["arguments"]):
                values = call["environment"]
                self.assertEqual(values["CARGO_INCREMENTAL"], "1")
                self.assertEqual(values["CARGO_TARGET_DIR"], target)
                self.assertEqual(values["CARGO_BUILD_BUILD_DIR"], target)
                self.assertEqual(values["CARGO_HOME"], str(storage_root / "cargo-home"))
                self.assertEqual(values["RUSTUP_HOME"], str(storage_root / "rustup-home"))
                self.assertEqual(values["SCCACHE_DIR"], str(storage_root / "sccache"))
                self.assertEqual(Path(values["CODENESS_TEST_LOG_DIR"]).parents[1], storage_root / "logs")
                self.assertEqual(values["PYTHONPYCACHEPREFIX"], str(storage_root / "tmp" / "pycache"))
                for name in ("TEMP", "TMP", "TMPDIR"):
                    self.assertEqual(values[name], str(storage_root / "tmp" / "opencode"))
                expected_runner_tests = (
                    "1" if call["tool"] == "python"
                    else r"C:\outside\CODENESS_RUNNER_TESTS"
                )
                self.assertEqual(values["CODENESS_RUNNER_TESTS"], expected_runner_tests)
                if call["tool"] == "cargo":
                    self.assertIn("--offline", call["arguments"])
                    self.assertIn("--locked", call["arguments"])
                    self.assertNotIn("--release", call["arguments"])
        log_dir = Path(result["calls"][0]["environment"]["CODENESS_TEST_LOG_DIR"])
        self.assertEqual(sorted(result["logs"]), EXPECTED_LOGS)
        summary = result["summary"]
        self.assertEqual(summary["status"], "passed")
        rust_suites = len(EXPECTED_RUST_CALLS)
        expected_rust_tests = (
            (rust_suites - 3) * 2
            + PROVIDER_RECOVERY_TEST_COUNT
            + PROVIDER_TRANSACTION_TEST_COUNT
            + API_ERROR_INVARIANT_TEST_COUNT
        )
        self.assertEqual(summary["rust"], {"suites": rust_suites, "tests": expected_rust_tests,
                                           "executed": expected_rust_tests,
                                           "passed": expected_rust_tests, "failed": 0, "skipped": 0})
        self.assertEqual(summary["python"]["tests"], 2)
        self.assertEqual(summary["python"]["executed"], 2)
        self.assertEqual(summary["log_directory"], str(log_dir))
        self.assertEqual(summary["schema_version"], 1)
        self.assertEqual(summary["run_id"], log_dir.name)
        self.assertRegex(summary["run_id"], r"^\d{8}-\d{6}-\d{3}$")
        started_at = datetime.fromisoformat(summary["started_at"])
        completed_at = datetime.fromisoformat(summary["completed_at"])
        self.assertIsNotNone(started_at.tzinfo)
        self.assertIsNotNone(completed_at.tzinfo)
        self.assertLessEqual(started_at, completed_at)
        commit = summary["commit"]
        self.assertTrue(
            commit is None
            or (isinstance(commit, str) and re.fullmatch(r"[0-9a-f]{40}", commit))
        )
        self.assertEqual(summary["command_timeout_seconds"], 1800)
        self.assertIsNone(summary["timed_out_command"])
        self.assertIsNone(summary["failure_reason"])
        self.assertIsInstance(summary["elapsed_seconds"], (int, float))
        self.assertEqual(set(summary["excluded_suites"].keys()), set(EXCLUDED_SUITES))
        self.assertIsInstance(summary["commands"], list)
        self.assertEqual(len(summary["commands"]), len(EXPECTED_CALLS))
        expected_names = [Path(log).stem.split("-", 1)[1] for log in EXPECTED_LOGS]
        self.assertEqual(len(expected_names), len(EXPECTED_CALLS))
        for index, (record, call, log_name, expected_name) in enumerate(
            zip(summary["commands"], EXPECTED_CALLS, EXPECTED_LOGS, expected_names, strict=True)
        ):
            with self.subTest(command_index=index, log_name=log_name):
                self.assertEqual(record["name"], expected_name)
                self.assertEqual(Path(record["log"]), log_dir / log_name)
                program, arguments = call
                expected_command = f"{program} {' '.join(arguments)}"
                if program == "python":
                    self.assertTrue(record["command"].startswith("python -c "))
                else:
                    self.assertEqual(record["command"], expected_command)
            self.assertEqual(record["status"], "passed")
            self.assertEqual(record["exit_code"], 0)
            self.assertEqual(record["timeout_seconds"], 1800)
            self.assertIsNone(record["error"])
            self.assertIsInstance(record["elapsed_seconds"], (int, float))
            self.assertTrue(record["name"])
            self.assertTrue(record["started_at"])
            self.assertTrue(record["completed_at"])

    def test_permission_binary_test_must_execute_at_least_one_test(self) -> None:
        result = self.run_probe(zero_permission_tests=True)
        self.assertFalse(result["success"])
        self.assertIn("executed zero tests", result["message"])
        self.assert_calls(result, [*EXPECTED_SUITE_CALLS, PERMISSION_CALL])
        self.assertEqual(result["summary"]["status"], "failed")
        self.assertEqual(result["summary"]["rust"]["suites"], len(SUITES))
        self.assertEqual(sorted(result["logs"]), EXPECTED_LOGS[:len(SUITES) + 1])
        self.assert_restored(result)

    def test_permission_dispatch_binary_test_must_execute_at_least_one_test(self) -> None:
        result = self.run_probe(zero_permission_dispatch_tests=True)
        self.assertFalse(result["success"])
        self.assertIn("executed zero tests", result["message"])
        self.assert_calls(result, EXPECTED_RUST_CALLS[:len(SUITES) + 2])
        self.assertEqual(result["summary"]["status"], "failed")
        self.assertEqual(result["summary"]["rust"]["suites"], len(SUITES) + 1)
        self.assertEqual(sorted(result["logs"]), EXPECTED_LOGS[:len(SUITES) + 2])
        self.assert_restored(result)

    def test_permission_dispatch_requires_production_module_and_regressions(self) -> None:
        unwired = self.run_probe(
            inputs_only=True,
            unwired=("rust/tool_loop.rs", '#[path = "../tests/permission-dispatch/regressions.rs"]'),
        )
        self.assertFalse(unwired["success"])
        self.assertIn("Development regression wiring missing:", unwired["message"])
        self.assertIn("../tests/permission-dispatch/regressions.rs", unwired["message"])
        self.assertEqual(unwired["calls"], [])
        self.assert_restored(unwired)

        for missing in ("rust/tool_loop.rs", "tests/permission-dispatch/regressions.rs"):
            with self.subTest(missing=missing):
                result = self.run_probe(inputs_only=True, missing=missing)
                self.assertFalse(result["success"])
                self.assertIn(missing, result["message"])
                self.assertEqual(result["calls"], [])
                self.assert_restored(result)

    def test_every_command_failure_stops_and_restores_environment(self) -> None:
        specs = [
            ((skip_root, expected, failure), {"failure": failure, "skip_root": skip_root})
            for skip_root, expected in ((False, EXPECTED_CALLS), (True, EXPECTED_WITHOUT_ROOT_CHECK))
            for failure in range(1, len(expected) + 1)
        ]
        for (skip_root, expected, failure), future in self._submit_probes(specs):
            with self.subTest(skip_root=skip_root, failure=failure):
                result = future.result()
                self.assertFalse(result["success"])
                self.assertIn("37", result["message"])
                self.assert_calls(result, expected[:failure])
                self.assertNotIn("All requested development regressions passed.", result["stdout"])
                self.assert_restored(result)
                self.assertEqual(result["summary"]["status"], "failed")
                self.assertEqual(len(result["logs"]), failure)

    def test_skip_root_does_not_skip_any_suite_or_python(self) -> None:
        result = self.run_probe(skip_root=True)
        self.assertTrue(result["success"], result["message"])
        self.assert_calls(result, EXPECTED_WITHOUT_ROOT_CHECK)
        self.assert_restored(result)

    def test_absent_environment_is_restored_on_success_and_failure(self) -> None:
        specs = [
            ((failure,), {"absent": True, "failure": failure})
            for failure in range(len(EXPECTED_CALLS) + 1)
        ]
        for (failure,), future in self._submit_probes(specs):
            with self.subTest(failure=failure):
                result = future.result()
                self.assertEqual(result["success"], failure == 0)
                self.assertEqual(set(result["before"].values()), {None})
                self.assert_restored(result)
                self.assert_calls(result, EXPECTED_CALLS[:failure] if failure else EXPECTED_CALLS)

    def test_custom_owned_cache_with_spaces_is_shared(self) -> None:
        result = self.run_probe(cache="fixture")
        self.assertTrue(result["success"], result["message"])
        self.assert_calls(result, EXPECTED_CALLS)
        targets = {call["environment"]["CARGO_TARGET_DIR"] for call in result["calls"]}
        self.assertEqual(len(targets), 1)
        target = Path(targets.pop())
        self.assertTrue(target.is_relative_to(MANAGED))
        self.assertEqual(target.name, "shared target")
        self.assert_restored(result)

    def test_outside_cache_is_rejected_before_any_commands(self) -> None:
        specs = [
            ((cache,), {"cache": cache})
            for cache in (r"C:\outside\target", r"E:\claudex-other\target", r"E:\claudex\..\outside\target",
                          r"E:\claudex\cargo-target-codeness", r"E:\claudex\test-other\target",
                          r"E:\claudex\test\..\target")
        ]
        for (cache,), future in self._submit_probes(specs):
            with self.subTest(cache=cache):
                result = future.result()
                self.assertFalse(result["success"])
                self.assertIn("must remain under", result["message"])
                self.assertEqual(result["calls"], [])
                self.assert_restored(result)

    def test_space_floor_blocks_all_commands(self) -> None:
        result = self.run_probe(min_free=1048576)
        self.assertFalse(result["success"])
        self.assertIn("below", result["message"])
        self.assertEqual(result["calls"], [])
        self.assert_restored(result)

    def test_missing_development_inputs_fail_before_any_commands(self) -> None:
        specs = [
            ((missing,), {"missing": missing})
            for missing in ("Cargo.toml", "Cargo.lock", "rust/main.rs", "rust/permissions.rs",
                            "rust/workspace_trust.rs", "tests/token-count/Cargo.toml", "tests/persistence/Cargo.lock",
                            "tests/persistence/harness.rs", "tests/test_regression_runner.py",
                            "tests/atomic_write_regressions.rs", "scripts/ab_prompt_experiment.py",
                            "tests/legacy-sidecar/Cargo.toml", "tests/codeness-transaction/harness.rs")
        ]
        for (missing,), future in self._submit_probes(specs):
            with self.subTest(missing=missing):
                result = future.result()
                self.assertFalse(result["success"])
                self.assertIn(missing, result["message"])
                self.assertIn("Source-only", result["message"])
                self.assertEqual(result["calls"], [])
                self.assert_restored(result)

    def test_inputs_only_validates_without_claiming_a_test_pass(self) -> None:
        result = self.run_probe(inputs_only=True)
        self.assertTrue(result["success"], result["message"])
        self.assertEqual(result["calls"], [])
        self.assertIn("Development inputs present; no tests were run.", result["stdout"])
        self.assertNotIn("All requested development regressions passed.", result["stdout"])
        self.assert_restored(result)
        missing = self.run_probe(inputs_only=True, missing="tests/token-count/Cargo.lock")
        self.assertFalse(missing["success"])
        self.assertEqual(missing["calls"], [])
        self.assert_restored(missing)

    def test_skip_root_still_requires_binary_test_manifest(self) -> None:
        result = self.run_probe(skip_root=True, missing="Cargo.toml")
        self.assertFalse(result["success"])
        self.assertIn("Cargo.toml", result["message"])
        self.assertEqual(result["calls"], [])
        self.assert_restored(result)

    def test_team_creation_requires_production_modules_and_regressions(self) -> None:
        specs = [
            ((target,), {"unwired": ("tests/task-store/harness.rs", f'#[path = "{target}"]'), "inputs_only": True})
            for target in ("../../rust/tools/team.rs", "../../rust/words.rs", "team_create.rs")
        ]
        for (target,), future in self._submit_probes(specs):
            with self.subTest(target=target):
                result = future.result()
                self.assertFalse(result["success"])
                self.assertIn("Development regression wiring missing:", result["message"])
                self.assertIn(target, result["message"])
                self.assertEqual(result["calls"], [])
                self.assert_restored(result)

    def test_windows_process_requires_production_module_and_regressions(self) -> None:
        unwired_specs = [
            ((file, target), {"inputs_only": True, "unwired": (file, f'#[path = "{target}"]')})
            for file, target in (("tests/persistence/harness.rs", "../../rust/windows_process.rs"),
                                 ("rust/windows_process.rs", "../tests/windows_process_regressions.rs"))
        ]
        missing_specs = [
            ((missing,), {"inputs_only": True, "missing": missing})
            for missing in ("rust/windows_process.rs", "tests/windows_process_regressions.rs")
        ]
        unwired_futures = self._submit_probes(unwired_specs)
        missing_futures = self._submit_probes(missing_specs)
        for (file, target), future in unwired_futures:
            with self.subTest(file=file, target=target):
                result = future.result()
                self.assertFalse(result["success"])
                self.assertIn("Development regression wiring missing:", result["message"])
                self.assertIn(target, result["message"])
                self.assertEqual(result["calls"], [])
                self.assert_restored(result)
        for (missing,), future in missing_futures:
            with self.subTest(missing=missing):
                result = future.result()
                self.assertFalse(result["success"])
                self.assertIn(missing, result["message"])
                self.assertEqual(result["calls"], [])
                self.assert_restored(result)

    def test_missing_streaming_and_bootstrap_inputs_fail_closed(self) -> None:
        specs = [
            ((missing, inputs_only), {"missing": missing, "inputs_only": inputs_only, "skip_root": True})
            for missing in ("tests/streaming-progress/Cargo.toml", "tests/streaming-progress/Cargo.lock",
                            "tests/streaming-progress/harness.rs", "rust/streaming_tool_executor.rs",
                            "rust/tty/progress_throttle.rs",
                            "tests/streaming_progress_regressions.rs", "rust/bootstrap_response.rs",
                            "tests/bootstrap_response_regressions.rs", "tests/token-count/harness.rs")
            for inputs_only in (False, True)
        ]
        for (missing, inputs_only), future in self._submit_probes(specs):
            with self.subTest(missing=missing, inputs_only=inputs_only):
                result = future.result()
                self.assertFalse(result["success"])
                self.assertIn(missing, result["message"])
                self.assertIn("No tests passed.", result["message"])
                self.assertEqual(result["calls"], [])
                self.assertNotIn("All requested development regressions passed.", result["stdout"])
                self.assert_restored(result)

    def test_unwired_streaming_and_bootstrap_inputs_fail_before_commands(self) -> None:
        specs = [
            ((file, target, inputs_only), {
                "unwired": (file, f'#[path = "{target}"]'),
                "inputs_only": inputs_only,
                "skip_root": True,
            })
            for file, target in (("tests/token-count/harness.rs", "../../rust/bootstrap_response.rs"),
                                 ("rust/bootstrap_response.rs", "../tests/bootstrap_response_regressions.rs"),
                                 ("tests/streaming-progress/harness.rs", "../../rust/tty/progress_throttle.rs"),
                                 ("tests/streaming-progress/harness.rs", "../../rust/streaming_tool_executor.rs"),
                                 ("rust/streaming_tool_executor.rs", "../tests/streaming_progress_regressions.rs"))
            for inputs_only in (False, True)
        ]
        for (file, target, inputs_only), future in self._submit_probes(specs):
            with self.subTest(file=file, inputs_only=inputs_only):
                result = future.result()
                self.assertFalse(result["success"])
                self.assertIn("Development regression wiring missing:", result["message"])
                self.assertIn(file, result["message"])
                self.assertIn(target, result["message"])
                self.assertEqual(result["calls"], [])
                self.assert_restored(result)

    def test_missing_mcp_inputs_fail_before_commands(self) -> None:
        specs = [
            ((missing, inputs_only), {"missing": missing, "inputs_only": inputs_only, "skip_root": True})
            for missing in ("tests/mcp-response/Cargo.toml", "tests/mcp-response/Cargo.lock",
                            "tests/mcp-response/harness.rs", "rust/mcp_claudeai_response.rs",
                            "tests/mcp_response_regressions.rs")
            for inputs_only in (False, True)
        ]
        for (missing, inputs_only), future in self._submit_probes(specs):
            with self.subTest(missing=missing, inputs_only=inputs_only):
                result = future.result()
                self.assertFalse(result["success"])
                self.assertIn(missing, result["message"])
                self.assertIn("No tests passed.", result["message"])
                self.assertEqual(result["calls"], [])
                self.assertNotIn("All requested development regressions passed.", result["stdout"])
                self.assert_restored(result)

    def test_unwired_protocol_inputs_fail_before_commands(self) -> None:
        specs = [
            ((file, target, inputs_only), {
                "unwired": (file, f'#[path = "{target}"]'),
                "inputs_only": inputs_only,
                "skip_root": True,
            })
            for file, target in (("tests/mcp-response/harness.rs", "../../rust/mcp_claudeai_response.rs"),
                                 ("rust/mcp_claudeai_response.rs", "../tests/mcp_response_regressions.rs"),
                                 ("rust/tools/lsp_tool.rs", "lsp_tool/formatters.rs"),
                                 ("rust/tools/lsp_tool.rs", "lsp_tool/discovery_tests.rs"),
                                 ("rust/tools/lsp_tool.rs", "lsp_tool/tests.rs"))
            for inputs_only in (False, True)
        ]
        for (file, target, inputs_only), future in self._submit_probes(specs):
            with self.subTest(file=file, inputs_only=inputs_only):
                result = future.result()
                self.assertFalse(result["success"])
                self.assertIn("Development regression wiring missing:", result["message"])
                self.assertIn(file, result["message"])
                self.assertIn(target, result["message"])
                self.assertEqual(result["calls"], [])
                self.assert_restored(result)

    def test_python_native_failure_makes_file_entrypoint_fail(self) -> None:
        result = self.run_probe(direct=True, failure=EXPECTED_CALLS.index(PYTHON_CALL) + 1)
        self.assertNotEqual(result["exit"], 0)
        self.assertIn("Python regressions failed with exit code 37", result["stderr"])
        self.assertNotIn("All requested development regressions passed.", result["stdout"])
        self.assert_calls(result, EXPECTED_CALLS)

    def test_file_entrypoint_preserves_explicitly_empty_no_proxy(self) -> None:
        result = self.run_probe(direct=True, no_proxy_empty=True)
        self.assertTrue(result["success"], result["stderr"])
        self.assertEqual(result["original_no_proxy"], "")
        self.assert_calls(result, EXPECTED_CALLS)

    def test_missing_files_api_inputs_fail_before_commands(self) -> None:
        specs = [
            ((missing, inputs_only), {"missing": missing, "inputs_only": inputs_only, "skip_root": True})
            for missing in ("tests/files-api-status/Cargo.toml", "tests/files-api-status/Cargo.lock",
                            "tests/files-api-status/harness.rs", "rust/files_api.rs",
                            "tests/files_api_status_regressions.rs")
            for inputs_only in (False, True)
        ]
        for (missing, inputs_only), future in self._submit_probes(specs):
            with self.subTest(missing=missing, inputs_only=inputs_only):
                result = future.result()
                self.assertFalse(result["success"])
                self.assertIn(missing, result["message"])
                self.assertIn("No tests passed.", result["message"])
                self.assertEqual(result["calls"], [])
                self.assertNotIn("All requested development regressions passed.", result["stdout"])
                self.assert_restored(result)

    def test_unwired_files_api_inputs_fail_before_commands(self) -> None:
        specs = [
            ((file, target, inputs_only), {
                "unwired": (file, f'#[path = "{target}"]'),
                "inputs_only": inputs_only,
                "skip_root": True,
            })
            for file, target in (("tests/files-api-status/harness.rs", "../../rust/files_api.rs"),
                                 ("rust/files_api.rs", "../tests/files_api_status_regressions.rs"))
            for inputs_only in (False, True)
        ]
        for (file, target, inputs_only), future in self._submit_probes(specs):
            with self.subTest(file=file, inputs_only=inputs_only):
                result = future.result()
                self.assertFalse(result["success"])
                self.assertIn("Development regression wiring missing:", result["message"])
                self.assertIn(file, result["message"])
                self.assertIn(target, result["message"])
                self.assertEqual(result["calls"], [])
                self.assert_restored(result)

    def test_unregistered_manifest_fails_before_commands(self) -> None:
        specs = [
            ((inputs_only,), {"unregistered": True, "inputs_only": inputs_only})
            for inputs_only in (False, True)
        ]
        for (inputs_only,), future in self._submit_probes(specs):
            with self.subTest(inputs_only=inputs_only):
                result = future.result()
                self.assertFalse(result["success"])
                self.assertIn("Unregistered Rust regression suites: new-suite", result["message"])
                self.assertEqual(result["calls"], [])
                self.assert_restored(result)

    def test_excluded_suites_are_allowed_without_executing(self) -> None:
        preflight = self.run_probe(excluded_manifests=EXCLUDED_SUITES, inputs_only=True)
        self.assertTrue(preflight["success"], preflight["message"])
        self.assertEqual(preflight["calls"], [])
        self.assert_restored(preflight)

        full = self.run_probe(excluded_manifests=EXCLUDED_SUITES, skip_root=True)
        self.assertTrue(full["success"], full["message"])
        self.assert_calls(full, EXPECTED_WITHOUT_ROOT_CHECK)
        self.assertEqual(set(full["summary"]["excluded_suites"].keys()), set(EXCLUDED_SUITES))
        self.assert_restored(full)

    def test_real_tui_probe_is_explicitly_opt_in_and_bounded(self) -> None:
        self.assertNotIn(TUI_PROBE_CALL, EXPECTED_RUST_CALLS)
        missing = self.run_probe(tui_missing=True)
        self.assertFalse(missing["success"])
        self.assertIn("requires CODENESS_TUI_PROBE_EXE", missing["message"])
        self.assert_calls(missing, EXPECTED_RUST_CALLS)

        result = self.run_probe(tui_probe="fixture")
        self.assertTrue(result["success"], result["message"])
        self.assert_calls(
            result,
            [*EXPECTED_RUST_CALLS, TUI_PROBE_CALL, ROOT_CHECK_CALL, PYTHON_CALL],
        )
        self.assertEqual(sorted(result["logs"]), EXPECTED_TUI_LOGS)
        command = next(
            entry for entry in result["summary"]["commands"]
            if entry["name"] == "manual-tui-probe"
        )
        self.assertEqual(command["timeout_seconds"], 90)
        self.assertEqual(result["summary"]["command_timeout_seconds"], 1800)
        self.assert_restored(result)

    def test_command_timeout_terminates_process_and_records_diagnostics(self) -> None:
        result = self.run_probe(timeout_seconds=1, hang_on=1, skip_root=True)
        self.assertFalse(result["success"])
        self.assertIn("token-count timed out", result["message"])
        self.assertIn("limit 1s", result["message"])
        self.assertIn("Partial output:", result["message"])
        self.assertNotIn("All requested development regressions passed.", result["stdout"])
        self.assertEqual(len(result["calls"]), 1)
        self.assertEqual(result["logs"], ["01-token-count.log"])
        self.assertIn("probe-partial-output-before-timeout", result["log_contents"]["01-token-count.log"])
        self.assertIn("probe-partial-stderr-before-timeout", result["log_contents"]["01-token-count.log"])
        self.assertIn("probe-partial-stderr-before-timeout", result["stderr"])
        summary = result["summary"]
        self.assertEqual(summary["status"], "timed_out")
        self.assertEqual(summary["timed_out_command"], "token-count")
        self.assertEqual(summary["command_timeout_seconds"], 1)
        self.assertIn("token-count timed out", summary["failure_reason"])
        self.assertIsInstance(summary["commands"], list)
        self.assertEqual(len(summary["commands"]), 1)
        record = summary["commands"][0]
        self.assertEqual(record["name"], "token-count")
        self.assertEqual(record["status"], "timed_out")
        self.assertEqual(record["timeout_seconds"], 1)
        self.assertIn("exceeded 1 seconds", record["error"])
        self.assert_restored(result)

    def test_files_api_no_proxy_is_scoped_on_success_and_native_failure(self) -> None:
        failures = [EXPECTED_WITHOUT_ROOT_CHECK.index(call) + 1 for call in LOOPBACK_CALLS]
        specs = [
            ((no_proxy_absent, failure), {"skip_root": True, "no_proxy_absent": no_proxy_absent, "failure": failure})
            for no_proxy_absent in (False, True)
            for failure in (0, *failures)
        ]
        for (no_proxy_absent, failure), future in self._submit_probes(specs):
            with self.subTest(no_proxy_absent=no_proxy_absent, failure=failure):
                result = future.result()
                self.assertEqual(result["success"], failure == 0, result["message"])
                self.assertEqual(result["before"]["NO_PROXY"], None if no_proxy_absent else r"C:\outside\NO_PROXY")
                expected = EXPECTED_WITHOUT_ROOT_CHECK[:failure] if failure else EXPECTED_WITHOUT_ROOT_CHECK
                self.assert_calls(result, expected)
                self.assert_restored(result)
                if failure:
                    self.assertIn("Cargo failed with exit code 37", result["message"])
                    self.assertNotIn("All requested development regressions passed.", result["stdout"])

    def test_real_python_discovery_enforces_skip_policy(self) -> None:
        fixtures = {
            "pass": "import unittest\nclass Probe(unittest.TestCase):\n    def test_probe(self): self.assertTrue(True)\n",
            "fail": "import unittest\nclass Probe(unittest.TestCase):\n    def test_probe(self): self.fail('injected Python failure')\n",
            "empty": "# No test methods: unittest's default CLI would exit zero.\n",
            "skipped": "import unittest\n@unittest.skip('injected skip')\nclass Probe(unittest.TestCase):\n    def test_probe(self): pass\n",
            "mixed": (
                "import unittest\nclass Probe(unittest.TestCase):\n"
                "    def test_pass(self): pass\n"
                "    @unittest.skip('injected skip')\n"
                "    def test_skip(self): pass\n"
            ),
            "optional_symlink_skip": (
                "import unittest\nclass OutputPathTests(unittest.TestCase):\n"
                "    def test_output_rejects_symbolic_link_leaf(self):\n"
                "        self.skipTest('symbolic links unavailable: injected')\n"
                "class Probe(unittest.TestCase):\n"
                "    def test_pass(self): pass\n"
            ),
            "all_optional_symlink_skipped": (
                "import unittest\nclass OutputPathTests(unittest.TestCase):\n"
                "    def test_output_rejects_symbolic_link_leaf(self):\n"
                "        self.skipTest('symbolic links unavailable: injected')\n"
            ),
        }
        specs = [
            ((name,), {
                "direct": True,
                "skip_root": True,
                "python_fixture": fixture,
                "python_fixture_name": (
                    "test_agent_text_tools.py"
                    if name in {"optional_symlink_skip", "all_optional_symlink_skipped"}
                    else "test_regression_runner.py"
                ),
            })
            for name, fixture in fixtures.items()
        ]
        for (name,), future in self._submit_probes(specs):
            with self.subTest(name=name):
                result = future.result()
                self.assertEqual(
                    result["success"], name in {"pass", "optional_symlink_skip"},
                    result["stdout"] + result["stderr"],
                )
                self.assert_calls(result, EXPECTED_RUST_CALLS)
                if name not in {"pass", "optional_symlink_skip"}:
                    self.assertNotIn("All requested development regressions passed.", result["stdout"])
                if name == "empty":
                    self.assertIn("No development Python tests discovered.", result["stderr"])
                if name in {"mixed", "skipped"}:
                    self.assertIn("Unexpected Python test skips:", result["stderr"])


if __name__ == "__main__":
    unittest.main()
