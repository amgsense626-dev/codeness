"""Explicitly authorized breaking rebrand: static source contracts, not runtime proof.

No product invocation, credential access, environment mutation, socket or fixture.
Old passes/PermissionDenied results remain historical evidence, not rejudged here.
"""
from __future__ import annotations

import json
from pathlib import Path
import re
import unittest


ROOT = Path(__file__).resolve().parents[1]
OLD_BRANDS = {"doge", "claudex"}


def source(relative: str) -> str:
    return (ROOT / relative).read_text(encoding="utf-8-sig")


def function(text: str, name: str) -> str:
    # Focused top-level source-shape guard, not a Rust lexer/type checker.
    start = re.search(rf"(?m)^(?:pub(?:\([^)]*\))? )?(?:async )?fn {re.escape(name)}\(", text)
    if start is None:
        raise AssertionError(f"missing top-level function: {name}")
    end = re.search(r"(?m)^}", text[start.end():])
    if end is None:
        raise AssertionError(f"missing function terminator: {name}")
    return text[start.start():start.end() + end.end()]


def old_brand_tokens(text: str) -> list[str]:
    found = []
    for match in re.finditer(r"[A-Za-z]+", text):
        token = match.group()
        # Split common Pascal/camel/acronym spellings without matching the
        # unrelated lower-to-upper dogE seam in DatadogEvent/WatchdogEnabled.
        words = re.sub(r"([A-Z]+)([A-Z][a-z])", r"\1 \2", token)
        words = re.sub(r"([a-z])([A-Z])", r"\1 \2", words).split()
        if (token.casefold() in OLD_BRANDS
                or any(word.casefold() in OLD_BRANDS for word in words)
                or re.search(r"[Cc]laudeX(?=[A-Z]|$)", token)):
            found.append(token)
    return found


class CodenessRebrandTests(unittest.TestCase):
    def test_brand_scanner_distinguishes_names_from_unrelated_substrings(self) -> None:
        for spelling in ("doge", "Doge", "DOGE", "dOgE", "doge_config", "getDogeConfigDir",
                         "DOGE_API_KEY", ".claudex", "CLAUDEX_API_KEY", "claudexCredential",
                         "ClaudexHome", "getClaudeXConfig", "claudeXHome"):
            with self.subTest(spelling=spelling):
                self.assertTrue(old_brand_tokens(spelling))
        for spelling in ("trackDatadogEvent", "streamWatchdogEnabled", "watchdog", "Datadog",
                         "CODENESS_API_KEY", "Codeness", "codeness_config"):
            with self.subTest(spelling=spelling):
                self.assertEqual(old_brand_tokens(spelling), [])

    def test_all_rust_tree_text_and_relative_paths_have_no_removed_brand(self) -> None:
        violations = []
        files = sorted(path for path in (ROOT / "rust").rglob("*") if path.is_file())
        self.assertTrue(files)
        for path in files:
            relative = path.relative_to(ROOT).as_posix()
            if old_brand_tokens(relative):
                violations.append(f"{relative}: removed brand in path")
            # Cover comments, tests, raw strings and prompt JSON/Markdown/text,
            # not just executable identifiers or .rs suffixes. Never silently
            # skip a file that cannot be decoded as the tree's UTF-8 source.
            for line, text in enumerate(path.read_text(encoding="utf-8-sig").splitlines(), 1):
                tokens = old_brand_tokens(text)
                if tokens:
                    violations.append(f"{relative}:{line}: {', '.join(tokens)}")
        self.assertFalse(violations, "\n".join(violations[:30]))

    def test_unrelated_datadog_and_watchdog_symbols_remain_unchanged(self) -> None:
        for path, names in (
            ("rust/analytics.rs", ("build_datadog_record", "should_track_datadog")),
            ("rust/api.rs", ("stream_watchdog_enabled", "stream_watchdog_enabled_from")),
        ):
            for name in names:
                with self.subTest(path=path, name=name):
                    function(source(path), name)

    def test_removed_bridge_module_and_startup_entry_are_absent(self) -> None:
        self.assertFalse((ROOT / "rust/legacy_compat.rs").exists())
        main = source("rust/main.rs")
        self.assertNotRegex(main, r"\bmod\s+legacy_compat\s*;")
        self.assertNotIn("legacy_compat::", main)
        for removed_entry in ("bridge_environment(", "adopt_legacy_home(", "modern_env_name("):
            self.assertNotRegex(main, rf"\b{re.escape(removed_entry)}")
        self.assertIn("register_bridge_environment(&config)", main)
        self.assertNotIn("rust/legacy_compat.rs\n", source("scripts/export-source.py"))

    def test_codeness_module_backend_and_key_editor_bridge_are_wired(self) -> None:
        self.assertTrue((ROOT / "rust/codeness_config.rs").is_file())
        self.assertFalse((ROOT / "rust/doge_config.rs").exists())
        config = source("rust/config.rs")
        self.assertIn('#[path = "codeness_config.rs"]\nmod codeness_config;', config)
        self.assertIn("pub(crate) use codeness_config::update_provider_api_key as update_codeness_provider_api_key;", config)
        self.assertRegex(config, r"(?s)enum ProviderCatalogBackend\s*\{[^}]*\bCodeness\b")
        editor = function(source("rust/main.rs"), "persist_provider_api_key")
        self.assertIn("catalog.backend == config::ProviderCatalogBackend::Codeness", editor)
        self.assertIn("return config::update_codeness_provider_api_key(&root, provider_id, api_key);", editor)
        self.assertIn('#[path = "../../rust/codeness_config.rs"]\nmod codeness_config;',
                      source("tests/codeness-transaction/harness.rs"))
        self.assertTrue((ROOT / "tests/codeness_transaction_regressions.rs").is_file())
        self.assertIn('#[path = "../tests/codeness_transaction_regressions.rs"]\nmod transaction_regressions;',
                      source("rust/codeness_config.rs"))

    def test_active_transaction_suite_uses_codeness_name(self) -> None:
        suite = ROOT / "tests" / "codeness-transaction"
        self.assertTrue((suite / "Cargo.toml").is_file())
        self.assertFalse((ROOT / "tests" / "doge-transaction").exists())
        self.assertIn('name = "codeness-transaction-pure-regressions"',
                      source("tests/codeness-transaction/Cargo.toml"))
        for name in (
            "tests/run-regressions.ps1",
            "tests/test_regression_runner.py",
            "tests/README.md",
        ):
            text = source(name)
            self.assertIn("codeness-transaction", text)
            self.assertNotIn("doge-transaction", text)

    def test_api_key_reads_and_source_labels_use_one_branded_env_per_branch(self) -> None:
        text = source("rust/auth.rs")
        body = function(text, "anthropic_api_key_with_source")
        bare_end = body.index("let homespace =")
        bare, nonbare = body[:bare_end], body[bare_end:]
        for branch in (bare, nonbare):
            self.assertEqual(branch.count('js_truthy_env("CODENESS_API_KEY")'), 1)
            self.assertIn('source: "CODENESS_API_KEY"', branch)
        self.assertNotIn("native_api_key_env", body)
        self.assertNotIn(".or(native_api_key_env.clone())", body)
        self.assertIn('custom_api_key_from_store(&paths.legacy_home)', nonbare)
        table = re.search(r"(?s)const ENV_NAMES:\s*&\[&str\]\s*=\s*&\[(.*?)\];", text)
        self.assertIsNotNone(table)
        names = re.findall(r'"([A-Z][A-Z0-9_]*)"', table[1])
        self.assertEqual(len(names), len(set(names)), "isolation env table must not contain duplicate aliases")
        self.assertEqual(names.count("CODENESS_API_KEY"), 1)

    def test_credentials_have_only_current_entropy_and_no_removed_fallback(self) -> None:
        text = source("rust/credential_document.rs")
        self.assertIn('const CREDENTIAL_ENVELOPE_FIELD: &str = "codenessCredential";', text)
        self.assertIn('const DPAPI_CREDENTIAL_ENTROPY: &[u8] = b"codeness.credential.v1";', text)
        for removed in ("LEGACY_CREDENTIAL_ENVELOPE_FIELD", "LEGACY_DPAPI_CREDENTIAL_ENTROPY",
                        "unprotect_legacy", "claudexCredential", "claudex.credential.v1"):
            self.assertNotIn(removed, text)
        decode = function(text, "decode_credential_document")
        self.assertIn("value.get(CREDENTIAL_ENVELOPE_FIELD)", decode)
        self.assertEqual(decode.count("unprotect_credential_payload(&encrypted)"), 1)
        self.assertNotIn(".or_else(", decode)
        missing_current = decode.index("let Some(envelope_value) = envelope_value else {")
        unsupported = decode.index('field.ends_with("Credential")')
        refusal = decode.index("unsupported protected-credential envelope")
        plaintext_return = decode.index("return Ok(ZeroizingBytes::new(document.to_vec()));")
        self.assertLess(missing_current, unsupported)
        self.assertLess(unsupported, refusal)
        self.assertLess(refusal, plaintext_return)
        self.assertRegex(decode[missing_current:plaintext_return], r"\bvalue\s*\.as_object\(\)\s*\.is_some_and\b")
        self.assertIn("#[serde(deny_unknown_fields)]", text)
        self.assertIn("envelope.version != CREDENTIAL_ENVELOPE_VERSION", decode)
        self.assertIn("envelope.protection != DPAPI_CURRENT_USER_PROTECTION", decode)
        self.assertIn("plaintext.len() as u64 > max_bytes", decode)
        managed = function(text, "decode_managed_key")
        self.assertIn("value.get(CREDENTIAL_ENVELOPE_FIELD).is_none()", managed)
        self.assertIn("decode_credential_document(", managed)

    def test_import_rejects_same_root_before_any_source_read_or_destination_write(self) -> None:
        text = source("rust/legacy_config.rs")
        helper = function(text, "ensure_distinct_import_roots")
        same = helper.index("let same_root = legacy_root == native_home")
        guard = re.search(r'if same_root\s*\{\s*bail!\("source and destination config homes must differ; pass --from <source-dir>"\);\s*}', helper)
        self.assertIsNotNone(guard)
        condition = helper[same:guard.start()]
        self.assertIn("|| match (", condition)
        self.assertIn("std::fs::canonicalize(legacy_root)", condition)
        self.assertIn("std::fs::canonicalize(native_home)", condition)
        self.assertIn("(Ok(source), Ok(destination)) => source == destination", condition)
        # Lexical equality is the first short-circuit term, so the equal-path
        # rejection does not depend on the roots existing/canonicalizing.
        self.assertLess(condition.index("legacy_root == native_home"), condition.index("canonicalize"))
        body = function(text, "run_import_legacy_providers")
        call = "ensure_distinct_import_roots(legacy_root, native_home)?;"
        self.assertIn(call, body)
        for operation in ("std::fs::read(", "read_legacy_documents_checked(",
                          "write_settings_document(", "write_secure_sidecar("):
            self.assertNotIn(operation, helper)
            self.assertGreater(body.index(operation), body.index(call), operation)

    def test_cli_import_rejects_same_root_before_preview_or_confirmation(self) -> None:
        body = function(source("rust/main.rs"), "run_import_legacy_providers_flag")
        guard = "legacy_config::ensure_distinct_import_roots(&legacy_root, &native_home)?;"
        self.assertIn(guard, body)
        self.assertLess(body.index("let native_home ="), body.index(guard))
        for operation in ("legacy_config::read_legacy_documents(",
                          "legacy_config::import_legacy_providers(",
                          '"Importing {} provider{} from {} into {}"',
                          "if !yes {", "stdin.lock().read_line(",
                          "legacy_config::run_import_legacy_providers("):
            self.assertLess(body.index(guard), body.index(operation), operation)

    def test_memory_prompt_markers_match_the_codeness_rust_constants(self) -> None:
        text = source("rust/prompt_memory.rs")
        markers = dict(re.findall(r'const ([A-Z_]+DIRECTORY_PLACEHOLDER): &str = "([^"\n]+)";', text))
        self.assertEqual(set(markers), {"AUTO_DIRECTORY_PLACEHOLDER", "TEAM_DIRECTORY_PLACEHOLDER"})
        decoded = {name: value.replace(r"\u{0}", "\0") for name, value in markers.items()}
        expected = {"\0__CODENESS_MEMORY_AUTO_DIRECTORY__\0", "\0__CODENESS_MEMORY_TEAM_DIRECTORY__\0"}
        self.assertEqual(set(decoded.values()), expected)
        sections = json.loads(source("rust/prompts/team_memory_sections.json"))

        def strings(value):
            if isinstance(value, str):
                yield value
            elif isinstance(value, list):
                for entry in value:
                    yield from strings(entry)
            elif isinstance(value, dict):
                for entry in value.values():
                    yield from strings(entry)

        asset_markers = {match for line in strings(sections)
                         for match in re.findall("\0__[A-Z0-9_]+__\0", line)}
        self.assertEqual(asset_markers, expected)
        substitute = function(text, "substitute_memory_directories")
        for name in decoded:
            self.assertIn(f"rest.find({name})", substitute)
        self.assertIn("substitute_memory_directories(&line, auto_dir, team_dir)",
                      function(text, "build_combined_memory_prompt"))

    def test_active_memory_sections_have_required_headings_and_placeholders(self) -> None:
        sections = json.loads(source("rust/prompts/memory_sections.json"))
        self.assertEqual(set(sections), {"default_lines", "skip_index_how_to_save"})
        default_lines = sections["default_lines"]
        skip_lines = sections["skip_index_how_to_save"]
        self.assertTrue(all(isinstance(line, str) for line in default_lines + skip_lines))

        save_heading = "## How to save memories"
        access_heading = "## When to access memories"
        self.assertEqual(default_lines.count(save_heading), 1)
        self.assertEqual(default_lines.count(access_heading), 1)
        self.assertLess(default_lines.index(save_heading), default_lines.index(access_heading))
        self.assertEqual(skip_lines.count(save_heading), 1)
        self.assertNotIn(access_heading, skip_lines)

        marker_counts = {
            "__CODENESS_MEMORY_DISPLAY_NAME__": sum(line.count("__CODENESS_MEMORY_DISPLAY_NAME__") for line in default_lines),
            "__CODENESS_MEMORY_DIRECTORY__": sum(line.count("__CODENESS_MEMORY_DIRECTORY__") for line in default_lines),
            "__CODENESS_MEMORY_EXTRA_GUIDELINES__": default_lines.count("__CODENESS_MEMORY_EXTRA_GUIDELINES__"),
        }
        self.assertEqual(marker_counts, {
            "__CODENESS_MEMORY_DISPLAY_NAME__": 1,
            "__CODENESS_MEMORY_DIRECTORY__": 1,
            "__CODENESS_MEMORY_EXTRA_GUIDELINES__": 1,
        })

    def test_active_memory_builder_resolves_every_asset_placeholder(self) -> None:
        asset = json.loads(source("rust/prompts/memory_sections.json"))
        rust = source("rust/prompt_memory.rs")
        builder = function(rust, "build_memory_lines")
        constants = dict(re.findall(r'const ([A-Z_]+): &str = "([^"\n]+)";', rust))

        required_resolutions = {
            "__CODENESS_MEMORY_DISPLAY_NAME__": "display_name",
            "__CODENESS_MEMORY_DIRECTORY__": "memory_directory",
            "__CODENESS_MEMORY_EXTRA_GUIDELINES__": "extra_guidelines",
        }
        asset_text = "\n".join(asset["default_lines"] + asset["skip_index_how_to_save"])
        for marker, replacement in required_resolutions.items():
            with self.subTest(marker=marker):
                if marker == "__CODENESS_MEMORY_EXTRA_GUIDELINES__":
                    self.assertIn("EXTRA_GUIDELINES_MARKER", constants)
                    self.assertIn("if line == EXTRA_GUIDELINES_MARKER", builder)
                    self.assertIn("extra_guidelines.to_vec()", builder)
                else:
                    self.assertIn(marker, asset_text)
                    self.assertIn(f'.replace("{marker}", {replacement})', builder)
        self.assertIn("if skip_index", builder)
        self.assertIn("SECTIONS.skip_index_how_to_save.clone()", builder)

    def test_canonical_key_is_not_cleared_by_persisted_provider_reset(self) -> None:
        text = source("rust/config.rs")
        table = re.search(r'const PERSISTED_PROVIDER_ENV_VARS:\s*\[&str;\s*2\]\s*=\s*\[(.*?)\];', text, re.S)
        self.assertIsNotNone(table)
        names = re.findall(r'"([A-Z_]+)"', table[1])
        self.assertEqual(names, ["ANTHROPIC_BASE_URL", "ANTHROPIC_MODEL"])
        reset = function(text, "reset_persisted_provider_env")
        self.assertIn("for name in PERSISTED_PROVIDER_ENV_VARS", reset)
        self.assertNotIn('"CODENESS_API_KEY"', reset)

    def test_coincident_settings_paths_keep_config_before_settings(self) -> None:
        text = source("rust/config.rs")
        start = text.index("pub fn files_for_source(")
        end = text.index("/// `getSettingsRootPathForSource`", start)
        body = text[start:end]
        self.assertIn("if legacy != canonical {", body)
        self.assertIn("for candidate in [native_config, canonical]", body)
        self.assertIn("if !files.contains(&candidate)", body)
        self.assertLess(body.index("if legacy != canonical"), body.index("for candidate in [native_config, canonical]"))

    def test_scratchpad_prompt_uses_the_same_canonical_placeholder(self) -> None:
        marker = "__CODENESS_SCRATCHPAD_PATH__"
        sections = json.loads(source("rust/prompts/source_sections.json"))
        self.assertIn(marker, sections["assets"]["scratchpad"])
        self.assertIn(f'.replace("{marker}", directory)',
                      function(source("rust/system_prompt.rs"), "get_scratchpad_instructions"))

    def test_system_prompt_assets_match_builder_references_and_gate_variants(self) -> None:
        catalog = json.loads(source("rust/prompts/source_sections.json"))
        self.assertEqual(set(catalog), {"assets"})
        assets = catalog["assets"]
        self.assertIsInstance(assets, dict)

        builder = source("rust/system_prompt.rs")
        static_references = set(re.findall(r'\btext\(\"([a-z][a-z0-9_]*)\"\)', builder))
        static_references.update(re.findall(r'\btext\(\s*\n\s*\"([a-z][a-z0-9_]*)\"', builder))

        tool_variants = {
            f"tools_{embedded}_{repl}_{task}"
            for embedded in range(2)
            for repl in range(2)
            for task in ("none", "TaskCreate", "TodoWrite")
        }
        session_variants = {
            f"session_{kind}_{mode}"
            for kind in ("search", "explore")
            for mode in range(2)
        }
        conditional_references = {
            "intro", "intro_style",
            "doing", "doing_ant",
            "tone", "tone_ant",
            "efficiency", "efficiency_ant",
            "session_agent", "session_fork",
        }
        expected = static_references | tool_variants | session_variants | conditional_references
        self.assertEqual(set(assets), expected)

        empty_assets = {"tools_0_1_none", "tools_1_1_none"}
        for name, value in assets.items():
            with self.subTest(asset=name):
                self.assertIsInstance(value, str)
                if name in empty_assets:
                    self.assertEqual(value, "")
                else:
                    self.assertTrue(value.strip())

        tool_section = function(builder, "using_your_tools_section")
        self.assertIn("input.embedded_search", tool_section)
        self.assertIn("input.repl", tool_section)
        self.assertIn('directly_available(\"TaskCreate\")', tool_section)
        self.assertIn('directly_available(\"TodoWrite\")', tool_section)
        session_section = function(builder, "session_specific_guidance_section")
        self.assertIn('input.tools.contains(\"AskUserQuestion\")', session_section)
        self.assertIn("input.interactive", session_section)
        self.assertIn("input.explore && !input.fork", session_section)
        self.assertIn("input.has_skills && input.tools.contains(\"Skill\")", session_section)

    def test_tool_prompt_assets_cover_the_complete_prompt_input_gate_matrix(self) -> None:
        assets = json.loads(source("rust/prompts/source_sections.json"))["assets"]
        builder = source("rust/system_prompt.rs")
        section = function(builder, "using_your_tools_section")

        # The builder selects 2 embedded-search modes x 2 REPL modes x 3 task
        # tool states. Keeping a complete asset matrix prevents a PromptInput
        # gate change from silently selecting a missing/fallback JSON value.
        expected = {
            f"tools_{embedded}_{repl}_{task}"
            for embedded in range(2)
            for repl in range(2)
            for task in ("none", "TaskCreate", "TodoWrite")
        }
        self.assertIn('"tools_{}_{}_{task}"', section)
        self.assertIn("u8::from(input.embedded_search)", section)
        self.assertIn("u8::from(input.repl)", section)
        self.assertIn("let task = if directly_available(\"TaskCreate\")", section)
        self.assertIn("else if directly_available(\"TodoWrite\")", section)
        self.assertIn("input.deferred_tools.contains(name)", section)
        self.assertEqual({name for name in assets if name.startswith("tools_")}, expected)


if __name__ == "__main__":
    unittest.main()
