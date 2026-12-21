"""Source-wiring guards, complementary to the executable Rust regressions.

These assertions check integration placement; they do not execute the TUI or
pretend to prove provider resolution or trust-dialog behavior end to end.
"""
from pathlib import Path
import re
import unittest

ROOT = Path(__file__).resolve().parents[1]


class StartupWiringTests(unittest.TestCase):
    def test_startup_path_resolution_failure_is_reported_without_echoing_path(self):
        main = (ROOT / "rust/main.rs").read_text(encoding="utf-8-sig")
        begin = main.index("match config::SettingsPaths::resolve_with_settings(")
        end = main.index("if let Some(command) = &options.command", begin)
        startup = main[begin:end]
        self.assertIn("Err(_) => {", startup)
        branch_start = startup.index("Err(_) => {")
        branch_end = startup.index("\n        }\n    }", branch_start)
        error_branch = startup[branch_start:branch_end]
        self.assertIn(
            "could not resolve startup settings paths; global config initialization skipped",
            error_branch,
        )
        self.assertNotIn("{error", error_branch)

    def test_startup_global_config_validates_existing_document_before_write(self):
        config = (ROOT / "rust/config.rs").read_text(encoding="utf-8-sig")
        begin = config.index("fn initialize_startup_global_config_at(")
        end = config.index("/// `recordFirstStartTime`", begin)
        body = config[begin:end]

        # Keep the tolerant read first so corrupt-file notices/backups still run,
        # but never let its defaults become a write source for an existing file.
        tolerant_read = body.index("load_global_config(")
        notification = body.index("eprintln!(\"codeness: {message}\")")
        lock = body.index("config_transaction::run_resolved_target(&file, |target|")
        strict_read = body.index("config_transaction::read_object(target)?.is_some()")
        backup = body.index("backup_config_file(")
        save = body.index("save_global_config_unlocked(target,")
        self.assertLess(lock, tolerant_read)
        self.assertLess(tolerant_read, notification)
        self.assertLess(notification, strict_read)
        self.assertLess(strict_read, backup)
        self.assertLess(backup, save)
        self.assertIn("backup_config_file(\n                target,", body)
        self.assertIn("MAX_BACKUPS,\n            )?;", body)

    def test_session_snapshot_is_only_resolved_inside_the_post_trust_sequence(self):
        main = (ROOT / "rust/main.rs").read_text(encoding="utf-8-sig")
        sequence = main.index("let (trust, (mut settings, model_catalog)) = startup_settings::resolve_after_trust(")
        load = main.index("Settings::load_for_session(&options, interactive_flow)")
        registry = main.index("let mut registry = ToolRegistry::open_with_policy(", sequence)
        self.assertLess(sequence, load)
        self.assertLess(load, registry)
        self.assertEqual(main.count("Settings::load_for_session(&options, interactive_flow)"), 1)
        self.assertIn("resolve_workspace_trust_at_startup,", main[sequence:registry])
        self.assertIn("post_dialog_env_should_apply,", main[sequence:registry])
        self.assertIn("|| apply_full_settings_env(&options, &startup_environment),", main[sequence:registry])

    def test_tip_writes_use_locked_field_edits_not_cached_snapshots(self):
        tips = (ROOT / "rust/tty/spinner_tips.rs").read_text(encoding="utf-8-sig")
        begin = tips.index("fn persist(&self, tip_id: &str)")
        end = tips.index("/// What a tip needs", begin)
        persistence = tips[begin:end]
        self.assertIn("update_global_config", persistence)
        self.assertIn("persistence::record(config, tip_id, self.num_startups)", persistence)
        self.assertIn("persistence::advance", persistence)
        self.assertNotIn("save_global_config(", persistence)
        self.assertNotIn("load_global_config(", persistence)
        self.assertNotIn("self.history", persistence)

    def test_onboarding_and_key_editor_use_protected_private_store_updates(self):
        for file, start, end in (
            ("rust/tty.rs", "fn merge_credentials_document(", "fn run_tui("),
            ("rust/main.rs", "fn persist_provider_api_key(", "fn apply_provider_manager_action("),
        ):
            source = (ROOT / file).read_text(encoding="utf-8-sig")
            begin = source.index(start)
            body = source[begin:source.index(end, begin)]
            self.assertIn("update_private_credential_document", body)
            self.assertNotIn("std::fs::write(", body)
            self.assertNotIn("std::fs::read_to_string(", body)

    def test_private_store_helper_is_locked_and_decodes_before_editing(self):
        source = (ROOT / "rust/auth.rs").read_text(encoding="utf-8-sig")
        begin = source.index("pub(crate) fn update_private_credential_document<T>(")
        body = source[begin:source.index("fn write_atomic_private_credential_file(", begin)]
        self.assertIn("with_document_lock", body)
        self.assertIn("read_private_credential_file", body)
        self.assertIn("credential_document::private_object", body)
        self.assertIn("encode_bounded_credential_document", body)
        self.assertIn("write_atomic_private_credential_file", body)
        self.assertNotIn("update_global_config", body)

    def test_mcp_stdio_scrubs_inherited_credentials_before_proxy_and_server_env(self):
        mcp = (ROOT / "rust/mcp/legacy.rs").read_text(encoding="utf-8-sig")
        stdio = mcp.split("impl StdioMcpClient {", 1)[1].split(
            "impl McpClient for StdioMcpClient", 1
        )[0]
        connect = stdio[stdio.index("pub fn connect("):]
        scrub = connect.index("scrub_mcp_child_environment(&mut command)")
        proxy = connect.index("let proxy_env = crate::upstream_proxy::get_upstream_proxy_env()")
        explicit = connect.index("command.envs(&config.transport.env)")
        self.assertLess(scrub, proxy)
        self.assertLess(proxy, explicit)

        policy = mcp.split("const MCP_CHILD_SECRET_ENV_VARS:", 1)[1].split("];", 1)[0]
        names = set(re.findall(r'"([A-Z][A-Z0-9_]*)"', policy))
        for name in (
            "CODENESS_API_KEY", "ANTHROPIC_API_KEY", "OPENAI_API_KEY",
            "AWS_SECRET_ACCESS_KEY", "AWS_PROFILE", "AWS_SHARED_CREDENTIALS_FILE",
            "GOOGLE_APPLICATION_CREDENTIALS", "AZURE_CLIENT_SECRET", "GITHUB_TOKEN",
        ):
            self.assertIn(name, names)

        proxy_source = (ROOT / "rust/upstream_proxy.rs").read_text(encoding="utf-8-sig")
        proxy_keys = proxy_source.split("const PROXY_ENV_KEYS:", 1)[1].split("];", 1)[0]
        for name in re.findall(r'"([A-Za-z_][A-Za-z0-9_]*)"', proxy_keys):
            self.assertNotIn(name.upper(), names)
        self.assertNotIn("HTTP_PROXY", names)
        self.assertIn('strip_prefix("INPUT_")', mcp)
        self.assertIn('"API", "KEY"', mcp)

    def test_strict_headless_headers_helper_is_blocked_before_process_spawn(self):
        main = (ROOT / "rust/main.rs").read_text(encoding="utf-8-sig")
        start = main.index("let headers_helper = if strict_headless || !startup_policy.mcp_headers_helper.is_approved() {")
        end = main.index("let mut registry = ToolRegistry::open_with_policy(", start)
        startup_context = main[start:end]
        self.assertIn(
            "if strict_headless || !startup_policy.mcp_headers_helper.is_approved() {\n        mcp::HeadersHelperContext::untrusted()",
            startup_context,
        )
        registry_start = end
        registry_end = main.index(")?;", registry_start)
        self.assertIn("headers_helper,", main[registry_start:registry_end])

        mcp = (ROOT / "rust/mcp/legacy.rs").read_text(encoding="utf-8-sig")
        begin = mcp.index("pub fn headers_from_helper(")
        helper = mcp[begin:mcp.index("/// Static headers plus dynamic", begin)]
        trust_gate = helper.index("if !context.allows(scope) {")
        refused = helper.index("return None;", trust_gate)
        spawn = helper.index("run_headers_helper(helper, server_name, url)?")
        self.assertLess(refused, spawn)
        self.assertIn("Some(scope) if scope.is_project_or_local() => self.trusted,", mcp)

    def test_leaf_modules_are_in_the_source_export_allowlist(self):
        exporter = (ROOT / "scripts/export-source.py").read_text(encoding="utf-8")
        self.assertIn("rust/startup_settings.rs\n", exporter)
        self.assertIn("rust/tip_persistence.rs\n", exporter)

    def test_development_harness_compiles_the_production_leaves(self):
        harness = (ROOT / "tests/persistence/harness.rs").read_text(encoding="utf-8")
        for module in ("startup_settings", "tip_persistence", "config_transaction", "credential_document"):
            self.assertIn(f'#[path = "../../rust/{module}.rs"]', harness)


if __name__ == "__main__":
    unittest.main()
