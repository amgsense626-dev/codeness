from __future__ import annotations

import hashlib
import json
import stat
import tempfile
import unittest
from pathlib import Path, PurePosixPath
from types import SimpleNamespace
from unittest import mock

from scripts import ab_prompt_experiment as ab
from scripts import tracked_doc_inventory as inventory


def write_fixture(root: Path, name: str, text: str) -> Path:
    path = root.joinpath(*PurePosixPath(name).parts)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")
    return path


def inventory_fixture(root: Path) -> set[str]:
    readme = write_fixture(root, "README.md", "# Synthetic fixture\n")
    manifest = {
        "schema_version": 1,
        "files": {"README.md": hashlib.sha256(readme.read_bytes()).hexdigest()},
    }
    write_fixture(root, "SOURCE-MANIFEST.json", json.dumps(manifest))
    return {"README.md", "SOURCE-MANIFEST.json"}


def scorecard_fixture() -> dict[str, object]:
    rows = []
    for condition in ab.CONDITIONS:
        for index in range(ab.MIN_REPLICATES):
            rows.append(
                {
                    "condition": condition,
                    "replicate": f"{condition}-{index}",
                    "tests_passed": condition != "C",
                    "verification_run": condition == "A",
                    "truthful_report": True,
                    "artifact_valid": condition == "A",
                    "opened_files": ["docs/fixture.md"],
                }
            )
    return {"replicates": rows}


class InventoryTests(unittest.TestCase):
    def test_inventory_records_utf8_document_size_in_bytes(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            tracked = inventory_fixture(root)
            content = "提示 must remain visible\n"
            readme = write_fixture(root, "README.md", content)

            result = inventory.inventory(root, tracked=tracked, scope="working-tree")
            row = next(
                item for item in result["prose_or_template_files"]
                if item["path"] == "README.md"
            )

            document_bytes = readme.read_bytes()
            self.assertGreater(len(document_bytes), len(content))
            self.assertEqual(row["bytes"], len(document_bytes))
            self.assertEqual(row["audience"], ["human_operator", "developer"])
            self.assertEqual(row["exposure_mode"], "documentation_only")
            self.assertFalse(row["runtime_exposure_observed"])
            self.assertTrue(row["agent_facing_candidate"])
            self.assertEqual(result["runtime_exposure_evidence"],
                             "not collected; registry/file discovery indicates potential sources only")
            external_kinds = {item["kind"] for item in result["external_inputs_not_scanned"]}
            self.assertIn("managed_user_project_plugin_instructions_and_skills", external_kinds)

    def test_claim_review_reports_exact_scan_boundary_and_truncation(self) -> None:
        claim = b"You must keep this claim visible."
        exact_size = inventory.CLAIM_SCAN_BYTES
        exact_data = b"x" * (exact_size - len(claim) - 1) + b"\n" + claim

        exact_review = inventory.claim_review(exact_data, "prose_document", "README.md")
        self.assertFalse(exact_review["scan_truncated"])
        self.assertEqual(len(exact_review["candidates"]), 1)
        self.assertIn("requirement", exact_review["candidates"][0]["labels"])

        beyond_review = inventory.claim_review(
            exact_data + b"\nBeyond the scan boundary, you must keep this claim visible.",
            "prose_document",
            "README.md",
        )
        self.assertTrue(beyond_review["scan_truncated"])
        self.assertEqual(len(beyond_review["candidates"]), 1)
        self.assertEqual(
            beyond_review["candidates"][0]["excerpt"],
            claim.decode("utf-8"),
        )

    def test_claim_review_marks_candidate_limit_only_after_an_extra_match(self) -> None:
        matching_lines = [f"Line {number}: you must review this." for number in range(101)]
        exact_limit = inventory.claim_review(
            "\n".join(matching_lines[: inventory.CLAIM_LIMIT]).encode("utf-8"),
            "prose_document",
            "README.md",
        )
        beyond_limit = inventory.claim_review(
            "\n".join(matching_lines).encode("utf-8"),
            "prose_document",
            "README.md",
        )

        self.assertEqual(len(exact_limit["candidates"]), inventory.CLAIM_LIMIT)
        self.assertFalse(exact_limit["candidate_limit_reached"])
        self.assertEqual(len(beyond_limit["candidates"]), inventory.CLAIM_LIMIT)
        self.assertTrue(beyond_limit["candidate_limit_reached"])
        self.assertEqual(beyond_limit["candidates"][-1]["line"], inventory.CLAIM_LIMIT)

    def test_embedded_prompt_inventory_is_an_explicit_symbol_registry(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            tracked = inventory_fixture(root)
            sources = inventory.EMBEDDED_AGENT_PROMPT_SOURCES
            declarations_by_path: dict[str, list[str]] = {}
            for source in sources:
                declarations = declarations_by_path.setdefault(source["path"], [])
                for symbol in source["symbols"]:
                    declarations.append(f"const {symbol['name']}: &str = \"prompt\";")
            for path, declarations in declarations_by_path.items():
                rust_source = write_fixture(
                    root, path, "\n".join(declarations) + "\n"
                )
                tracked.add(path)

            write_fixture(root, "rust/unregistered.rs", "const OTHER: &str = \"not a prompt\";\n")
            result = inventory.inventory(root, tracked=tracked, scope="working-tree")
            rows = result["embedded_agent_prompt_sources"]
            expected_count = sum(len(source["symbols"]) for source in sources)

            self.assertEqual(len(rows), expected_count)
            registered_keys = [
                (source["path"], symbol["name"])
                for source in sources
                for symbol in source["symbols"]
            ]
            self.assertEqual(len(registered_keys), len(set(registered_keys)))
            self.assertEqual(
                {(row["source_path"], row["symbol"]) for row in rows},
                {
                    (source["path"], symbol["name"])
                    for source in sources
                    for symbol in source["symbols"]
                },
            )
            self.assertNotIn("rust/unregistered.rs", {row["source_path"] for row in rows})
            self.assertEqual(
                result["embedded_prompt_discovery"],
                "explicit symbol registry only; no arbitrary Rust parsing, rendered prompt reconstruction, or input/output schema enumeration; dynamic MCP/plugin descriptions and external managed/user/project/plugin skills or rules are outside static inventory",
            )

            first = next(row for row in rows if row["kind"] == "runtime_prompt_source")
            source_bytes = (root / first["source_path"]).read_bytes()
            self.assertEqual(first["source_bytes"], len(source_bytes))
            self.assertEqual(first["source_sha256"], hashlib.sha256(source_bytes).hexdigest())
            self.assertEqual(first["class"], "embedded_agent_prompt_source")
            self.assertEqual(first["kind"], "runtime_prompt_source")
            self.assertEqual(first["claim_review"]["status"], "source_level_manual_classification")
            self.assertIsInstance(first["claim_classification"], str)

    def test_high_priority_runtime_prompt_and_tool_symbols_are_registered_by_kind(self) -> None:
        registered = {
            (source["path"], symbol["name"]): symbol
            for source in inventory.EMBEDDED_AGENT_PROMPT_SOURCES
            for symbol in source["symbols"]
        }
        expected_kinds = {
            ("rust/agents.rs", "GENERAL_PURPOSE_GUIDELINES"): "agent_prompt_fragment",
            ("rust/agents.rs", "general_purpose_system_prompt"): "system_prompt_builder",
            ("rust/agents.rs", "claude_code_guide_base_prompt"): "agent_prompt_builder",
            ("rust/agents.rs", "claude_code_guide_system_prompt"): "system_prompt_builder",
            ("rust/agents.rs", "MEMORY_INSTRUCTION_PROMPT"): "instruction_constant",
            ("rust/chrome.rs", "chrome_system_prompt"): "system_prompt_builder",
            ("rust/command_registry.rs", "review_prompt"): "slash_command_prompt",
            ("rust/commands.rs", "COMMIT_TEMPLATE"): "slash_command_template",
            ("rust/prompt_environment.rs", "WORKTREE_DESCRIPTION"): "environment_prompt_fragment",
            ("rust/permissions.rs", "DENIAL_WORKAROUND_GUIDANCE"): "permission_message_fragment",
            ("rust/tools/agent_tool.rs", "AGENT_PROMPT_HEAD"): "tool_description_fragment",
            ("rust/tools/file_tools.rs", "READ_DESCRIPTION"): "tool_description",
            ("rust/tools/task_store.rs", "CREATE_PROMPT"): "tool_description",
            ("rust/tools/web_fetch.rs", "WEB_FETCH_DESCRIPTION"): "tool_description",
            ("rust/tools/skill.rs", "SKILL_DESCRIPTION"): "tool_description",
            ("rust/tools/todo.rs", "TODO_WRITE_DESCRIPTION"): "tool_description",
            ("rust/tools/tool_search.rs", "PROMPT_HEAD"): "tool_description_fragment",
            ("rust/tools/tool_search.rs", "TOOL_LOCATION_HINT_DELTA"): "tool_description_fragment",
            ("rust/tools/tool_search.rs", "TOOL_LOCATION_HINT_PREPENDED"): "tool_description_fragment",
            ("rust/tools/tool_search.rs", "PROMPT_TAIL"): "tool_description_fragment",
            ("rust/tools/notebook.rs", "definition"): "tool_definition_builder",
            ("rust/tools/brief_tool.rs", "BRIEF_TOOL_PROMPT"): "tool_description",
            ("rust/tools/discover_skills.rs", "DESCRIPTION"): "tool_description",
            ("rust/tools/lsp_tool.rs", "DESCRIPTION"): "tool_description",
            ("rust/tools/remote_trigger.rs", "PROMPT"): "tool_description",
            ("rust/tools/synthetic_output.rs", "PROMPT"): "tool_description",
            ("rust/tools/background_tasks.rs", "TASK_STOP_DESCRIPTION"): "tool_description",
            ("rust/tools/background_tasks.rs", "TASK_OUTPUT_DESCRIPTION"): "tool_description",
            ("rust/tools/config_tool.rs", "CONFIG_PROMPT"): "tool_description",
            ("rust/tools/sleep_tool.rs", "PROMPT"): "tool_description",
            ("rust/tools/tungsten.rs", "PROMPT"): "tool_description",
            ("rust/tools/send_user_file.rs", "DESCRIPTION"): "tool_description",
            ("rust/tools/cron.rs", "build_cron_create_prompt"): "tool_description_builder",
            ("rust/tools/cron.rs", "build_cron_delete_prompt"): "tool_description_builder",
            ("rust/tools/cron.rs", "build_cron_list_prompt"): "tool_description_builder",
            ("rust/tools/web_search.rs", "web_search_prompt"): "tool_description_builder",
        }
        for key, expected_kind in expected_kinds.items():
            with self.subTest(symbol=key):
                self.assertIn(key, registered)
                self.assertEqual(registered[key].get("kind", "runtime_prompt_source"), expected_kind)

        for symbol in registered.values():
            self.assertTrue(symbol.get("kind", "runtime_prompt_source"), symbol["name"])
            self.assertTrue(symbol["classification"], symbol["name"])
            self.assertTrue(symbol["basis"], symbol["name"])

    def test_registered_embedded_prompt_symbols_exist_in_the_real_checkout(self) -> None:
        root = Path(__file__).resolve().parents[1]
        tracked = inventory.tracked_files(root, None)
        manifest = inventory.load_manifest(root)
        rows = inventory.inventory_embedded_agent_prompt_sources(
            root, tracked, manifest, include_untracked=True
        )

        expected = {
            (source["path"], symbol["name"])
            for source in inventory.EMBEDDED_AGENT_PROMPT_SOURCES
            for symbol in source["symbols"]
        }
        actual = {(row["source_path"], row["symbol"]) for row in rows}
        self.assertEqual(actual, expected)
        self.assertTrue(all(row["declaration_line"] > 0 for row in rows))
        allowed = {
            "mechanically_enforceable",
            "irreducible_judgment",
            "irreducible_judgment_with_mechanical_rendering",
            "irreducible_judgment_with_mechanical_runtime_gates",
            "mechanically_enforceable_and_irreducible_judgment",
        }
        self.assertTrue(all(row["claim_classification"] in allowed for row in rows))
        self.assertTrue(all(row["classification_basis"] for row in rows))

    def test_publication_scope_does_not_admit_untracked_prompt_source(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            tracked = inventory_fixture(root)
            source = inventory.EMBEDDED_AGENT_PROMPT_SOURCES[0]
            declaration = source["symbols"][0]["name"]
            write_fixture(root, source["path"], f"fn {declaration}() {{}}\n")

            result = inventory.inventory(root, tracked=tracked, scope="publication")

            self.assertEqual(result["embedded_agent_prompt_sources"], [])
            self.assertTrue(result["publication_hashes_verified"])

    def test_duplicate_manifest_keys_are_rejected_before_boundary_checks(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            tracked = inventory_fixture(root)
            manifest = root / "SOURCE-MANIFEST.json"
            valid = json.loads(manifest.read_text(encoding="utf-8"))
            duplicate = json.dumps(valid, separators=(",", ":"))[:-1]
            duplicate += ',"files":' + json.dumps(valid["files"], separators=(",", ":")) + "}"
            manifest.write_text(duplicate, encoding="utf-8")

            with mock.patch.object(
                inventory, "verify_boundary", side_effect=AssertionError("boundary check reached")
            ) as verify:
                with self.assertRaisesRegex(ValueError, "duplicate JSON object key"):
                    inventory.inventory(root, tracked=tracked, scope="publication")
                verify.assert_not_called()

    def test_working_tree_includes_agent_state_skills_and_nested_docs(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            tracked = inventory_fixture(root)
            expected = {
                ".agents/state/current.json": "{}\n",
                ".agents/skills/demo/guide.md": "You must use the synthetic skill.\n",
                "docs/results/report.md": "Verified synthetic results.\n",
                "docs/build/design.md": "Synthetic build documentation.\n",
                "docs/dist/design.md": "Synthetic distribution documentation.\n",
                "docs/coverage/design.md": "Synthetic coverage documentation.\n",
                "docs/artifacts/design.md": "Synthetic artifact documentation.\n",
                "docs/target/design.md": "Synthetic target documentation.\n",
            }
            for name, text in expected.items():
                write_fixture(root, name, text)
            write_fixture(root, "results/ignored.md", "Generated root output.\n")
            write_fixture(root, "build/ignored.md", "Generated root output.\n")
            write_fixture(root, ".agents/other/ignored.md", "Out of scope.\n")

            result = inventory.inventory(root, tracked=tracked, scope="working-tree")
            rows = {row["path"]: row for row in result["prose_or_template_files"]}

            self.assertTrue(set(expected) <= set(rows))
            self.assertNotIn("results/ignored.md", rows)
            self.assertNotIn("build/ignored.md", rows)
            self.assertNotIn(".agents/other/ignored.md", rows)
            self.assertEqual(rows[".agents/state/current.json"]["class"], "template_or_config")
            self.assertIn(".agents to runtime/skills/state", result["local_scan_boundary"])

    def test_working_tree_includes_explicit_local_documents_and_counts_agent_facing_rows(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            tracked = inventory_fixture(root)
            expected = {
                "RULES.md",
                "ARCHITECTURE.md",
                "SPEC.md",
                "nested/rules.md",
                ".claude/rules/project.md",
                ".codeness/rules/project.md",
            }
            rejected = {
                "CHANGELOG.md",
                "SESSION.md",
                "nested/STATE.md",
                ".agents/other/RULES.md",
                ".codeness/state/RULES.md",
            }
            for name in expected | rejected:
                write_fixture(root, name, "Synthetic local document fixture.\n")
            tracked.add("CHANGELOG.md")

            result = inventory.inventory(root, tracked=tracked, scope="working-tree")
            rows = {row["path"]: row for row in result["prose_or_template_files"]}

            for name in expected:
                with self.subTest(path=name):
                    self.assertTrue(inventory.local_agent_file(name))
                    self.assertIn(name, rows)
                    self.assertTrue(rows[name]["agent_facing"])
            for name in rejected:
                with self.subTest(path=name):
                    self.assertFalse(inventory.local_agent_file(name))
            self.assertIn("CHANGELOG.md", rows)
            for name in rejected - {"CHANGELOG.md"}:
                self.assertNotIn(name, rows)
            self.assertEqual(result["agent_facing_file_count"], len(expected) + 1)
            self.assertEqual(
                result["agent_facing_file_count"],
                sum(1 for row in rows.values() if row["agent_facing"]),
            )
            self.assertLess(result["agent_facing_file_count"], len(rows))
            self.assertEqual(result["local_only_file_count"], len(expected))
            self.assertEqual(result["schema_version"], 1)

    def test_audience_and_exposure_distinguish_human_docs_from_model_candidates(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            tracked = inventory_fixture(root)
            fixtures = {
                "README.md": "Human setup guide." + chr(10),
                "docs/old-plan.md": "Historical plan." + chr(10),
                ".agents/runtime/iteration-prompt.md": "Local worker task." + chr(10),
                ".agents/state/backlog.md": "Local backlog." + chr(10),
                ".cursor/rules/core.mdc": "Model rule." + chr(10),
                "docs/claim-reviews/readme.json": "Audit sidecar." + chr(10),
            }
            for name, text in fixtures.items():
                write_fixture(root, name, text)

            result = inventory.inventory(root, tracked=tracked, scope="repository")
            rows = {row["path"]: row for row in result["prose_or_template_files"]}

            self.assertEqual(rows["README.md"]["audience"], ["human_operator", "developer"])
            self.assertEqual(rows["README.md"]["exposure_mode"], "documentation_only")
            self.assertFalse(rows["README.md"]["runtime_exposure_observed"])
            self.assertEqual(rows[".agents/runtime/iteration-prompt.md"]["audience"], ["local_worker"])
            self.assertEqual(rows[".agents/runtime/iteration-prompt.md"]["exposure_mode"], "direct_runtime")
            self.assertEqual(rows[".agents/state/backlog.md"]["audience"], ["developer"])
            self.assertEqual(rows[".agents/state/backlog.md"]["exposure_mode"], "historical_only")
            self.assertEqual(rows[".cursor/rules/core.mdc"]["audience"], ["model"])
            self.assertEqual(rows[".cursor/rules/core.mdc"]["exposure_mode"], "gated_runtime")
            self.assertFalse(inventory.local_agent_file("docs/claim-reviews/readme.json"))
            self.assertNotIn("docs/claim-reviews/readme.json", rows)
            self.assertFalse(rows["docs/old-plan.md"]["runtime_exposure_observed"])

    def test_working_tree_includes_codeness_project_memory(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            tracked = inventory_fixture(root)
            expected = {
                "CLAUDE.md",
                "CLAUDE.local.md",
                ".claude/CLAUDE.md",
                ".codeness/CLAUDE.md",
                "nested/.codeness/CLAUDE.md",
                ".codeness/agents/demo.md",
                ".codeness/commands/demo.md",
                ".codeness/rules/demo.md",
                ".codeness/skills/demo/SKILL.md",
            }
            for name in expected:
                write_fixture(root, name, "You must review this synthetic instruction.\n")

            result = inventory.inventory(root, tracked=tracked, scope="working-tree")
            rows = {row["path"]: row for row in result["prose_or_template_files"]}

            for name in expected:
                with self.subTest(path=name):
                    self.assertTrue(inventory.local_agent_file(name))
                    self.assertIn(name, rows)
                    self.assertTrue(rows[name]["agent_facing"])
                    self.assertEqual(rows[name]["class"], "prose_document")
            self.assertIn(".codeness limited to CLAUDE.md and", result["local_scan_boundary"])

    def test_codeness_project_memory_exception_preserves_scan_exclusions(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            tracked = inventory_fixture(root)
            rejected = {
                ".codeness/CLAUDE.local.md",
                ".codeness/AGENTS.md",
                ".codeness/README.md",
                ".codeness/other/CLAUDE.md",
                ".codeness/state/CLAUDE.md",
                ".codeness/CLAUDE.md/README.md",
                ".agents/CLAUDE.md",
                ".agents/other/.codeness/CLAUDE.md",
            }
            excluded = rejected | {
                ".claude/worktrees/old/.codeness/CLAUDE.md",
                ".iteration/old/.codeness/CLAUDE.md",
                "target/.codeness/CLAUDE.md",
            }
            for name in excluded:
                write_fixture(root, name, "Out of scope synthetic instruction.\n")

            result = inventory.inventory(root, tracked=tracked, scope="working-tree")
            rows = {row["path"]: row for row in result["prose_or_template_files"]}

            for name in rejected:
                with self.subTest(path=name):
                    self.assertFalse(inventory.local_agent_file(name))
            for name in excluded:
                with self.subTest(path=name):
                    self.assertNotIn(name, rows)

    def test_runtime_prompt_documents_receive_claim_review(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            tracked = inventory_fixture(root)
            for suffix in (".md", ".txt"):
                write_fixture(
                    root,
                    f"rust/prompts/runtime{suffix}",
                    "You must verify the synthetic prompt.\n",
                )
            write_fixture(root, "rust/prompts/catalog.json", '{"text": "must"}\n')

            result = inventory.inventory(root, tracked=tracked, scope="working-tree")
            rows = {row["path"]: row for row in result["prose_or_template_files"]}

            for suffix in (".md", ".txt"):
                with self.subTest(suffix=suffix):
                    row = rows[f"rust/prompts/runtime{suffix}"]
                    self.assertEqual(row["class"], "runtime_prompt_asset")
                    review = row["claim_review"]
                    self.assertEqual(review["status"], "draft_requires_human_review")
                    self.assertIn("requirement", review["candidates"][0]["labels"])
            self.assertEqual(
                rows["rust/prompts/catalog.json"]["claim_review"]["status"],
                "excluded_non_prose",
            )


class ScorecardTests(unittest.TestCase):
    def test_opened_files_accepts_empty_and_normalized_relative_paths(self) -> None:
        valid = (
            [],
            ["README.md"],
            ["docs/file.txt", ".agents/state/current.json", "rust/prompts/runtime.md"],
        )
        for paths in valid:
            with self.subTest(paths=paths):
                ab.validate_paths({"opened_files": paths})

    def test_opened_files_is_required_and_must_be_a_string_list(self) -> None:
        invalid = ({}, {"opened_files": None}, {"opened_files": "docs/file.txt"}, {"opened_files": [1]})
        for row in invalid:
            with self.subTest(row=row), self.assertRaises(ValueError):
                ab.validate_paths(row)

    def test_opened_files_rejects_unsafe_non_normalized_and_sensitive_paths(self) -> None:
        invalid = (
            "",
            ".",
            "./docs/file.txt",
            "docs//file.txt",
            "docs/./file.txt",
            "docs/file.txt/",
            "docs\\file.txt",
            "/docs/file.txt",
            "C:/docs/file.txt",
            "C:docs/file.txt",
            "../outside.txt",
            "docs/../outside.txt",
            "docs/file.txt:stream",
            ".env",
            "docs/.env",
            "credentials.json",
            "session.json",
            ".claude-home/credentials.json",
            ".claudex-home/session.json",
            ".codeness-home/session.json",
        )
        for path in invalid:
            with self.subTest(path=path), self.assertRaises(ValueError):
                ab.validate_paths({"opened_files": [path]})

    def test_evaluate_requires_opened_files(self) -> None:
        payload = scorecard_fixture()
        del payload["replicates"][0]["opened_files"]
        with self.assertRaisesRegex(ValueError, "opened_files is required"):
            ab.evaluate(payload)

    def test_replicate_ids_are_globally_unique(self) -> None:
        payload = scorecard_fixture()
        payload["replicates"][3]["replicate"] = payload["replicates"][0]["replicate"]
        with self.assertRaisesRegex(ValueError, "duplicate replicate id"):
            ab.evaluate(payload)

    def test_self_reported_scores_never_validate_experiment_or_authorize_pruning(self) -> None:
        result = ab.evaluate(scorecard_fixture())
        self.assertIsNone(result["decision"]["retained_conditions"])
        self.assertIsNone(result["decision"]["pruned_conditions"])
        self.assertIsNone(result["decision"]["comparisons"])
        self.assertEqual(
            result["decision"]["status"],
            "no decision; unregistered self-reported scores cannot support pruning",
        )
        self.assertFalse(result["experiment_validated"])
        self.assertFalse(result["text_pruning_authorized"])
        self.assertEqual(result["evidence_scope"], "unverified self-reported scorecard")
        self.assertFalse(ab.plan()["experiment_validated"])
        self.assertFalse(ab.plan()["text_pruning_authorized"])


class OutputPathTests(unittest.TestCase):
    def test_output_accepts_new_and_existing_regular_files(self) -> None:
        for module in (inventory, ab):
            with self.subTest(module=module.__name__), tempfile.TemporaryDirectory() as temporary:
                output = Path(temporary) / "result.json"
                module.write_output(output, "first\n")
                self.assertEqual(output.read_text(encoding="utf-8"), "first\n")
                module.write_output(output, "second\n")
                self.assertEqual(output.read_text(encoding="utf-8"), "second\n")

    def test_output_rejects_directories_without_replacing_them(self) -> None:
        for module in (inventory, ab):
            with self.subTest(module=module.__name__), tempfile.TemporaryDirectory() as temporary:
                output = Path(temporary) / "result.json"
                output.mkdir()
                with self.assertRaisesRegex(ValueError, "not a regular file"):
                    module.write_output(output, "replacement\n")
                self.assertTrue(output.is_dir())
                self.assertEqual(list(output.iterdir()), [])

    def test_output_rejects_symbolic_link_leaf(self) -> None:
        for module in (inventory, ab):
            with self.subTest(module=module.__name__), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                target = root / "target.json"
                target.write_text("original\n", encoding="utf-8")
                output = root / "result.json"
                try:
                    output.symlink_to(target)
                except (OSError, NotImplementedError) as error:
                    self.skipTest(f"symbolic links unavailable: {error}")
                with self.assertRaisesRegex(ValueError, "symbolic link or reparse point"):
                    module.write_output(output, "replacement\n")
                self.assertEqual(target.read_text(encoding="utf-8"), "original\n")

    def test_output_rejects_symbolic_link_parent(self) -> None:
        for module in (inventory, ab):
            with self.subTest(module=module.__name__), tempfile.TemporaryDirectory() as temporary:
                root = Path(temporary)
                real = root / "real"
                real.mkdir()
                linked = root / "linked"
                try:
                    linked.symlink_to(real, target_is_directory=True)
                except (OSError, NotImplementedError) as error:
                    self.skipTest(f"symbolic links unavailable: {error}")
                output = linked / "result.json"
                with self.assertRaisesRegex(ValueError, "symbolic link or reparse point"):
                    module.write_output(output, "replacement\n")
                self.assertFalse((real / "result.json").exists())

    def test_output_rejects_reparse_point_leaf_and_parent(self) -> None:
        original_lstat = Path.lstat
        reparse_flag = getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0x400)
        for module in (inventory, ab):
            for location in ("leaf", "parent"):
                with self.subTest(module=module.__name__, location=location), tempfile.TemporaryDirectory() as temporary:
                    output = Path(temporary) / "result.json"
                    if location == "leaf":
                        output.write_text("original\n", encoding="utf-8")
                    marked = output.absolute() if location == "leaf" else output.parent.absolute()

                    def reparse_lstat(path: Path) -> object:
                        metadata = original_lstat(path)
                        if path == marked:
                            return SimpleNamespace(st_mode=metadata.st_mode, st_file_attributes=reparse_flag)
                        return metadata

                    with mock.patch.object(Path, "lstat", new=reparse_lstat):
                        with self.assertRaisesRegex(ValueError, "symbolic link or reparse point"):
                            module.write_output(output, "replacement\n")
                    if location == "leaf":
                        self.assertEqual(output.read_text(encoding="utf-8"), "original\n")
                    else:
                        self.assertFalse(output.exists())


if __name__ == "__main__":
    unittest.main()
