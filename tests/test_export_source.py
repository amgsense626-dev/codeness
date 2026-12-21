from __future__ import annotations

import ast
import hashlib
import importlib.util
import json
import os
from pathlib import Path, PurePosixPath
import re
import subprocess
import tempfile
import tomllib
import unittest
import zipfile


ROOT = Path(__file__).resolve().parents[1]
MODULE_PATH = ROOT / "scripts" / "export-source.py"
SPEC = importlib.util.spec_from_file_location("export_source", MODULE_PATH)
if SPEC is None or SPEC.loader is None:
    raise RuntimeError(f"cannot load {MODULE_PATH}")
export_source = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(export_source)

ARCHIVE_MODULE_PATH = ROOT / "scripts" / "archive-source.py"
ARCHIVE_SPEC = importlib.util.spec_from_file_location("archive_source", ARCHIVE_MODULE_PATH)
if ARCHIVE_SPEC is None or ARCHIVE_SPEC.loader is None:
    raise RuntimeError(f"cannot load {ARCHIVE_MODULE_PATH}")
archive_source = importlib.util.module_from_spec(ARCHIVE_SPEC)
ARCHIVE_SPEC.loader.exec_module(archive_source)

EFFORT_PICKER = "rust/tty/effort_picker.rs"
DEVELOPMENT_ONLY_INPUTS = frozenset({
    ".github/workflows/development.yml",
    "integrations/magpie/package.json",
    "integrations/magpie/codeness.agent.js",
    "integrations/magpie/codeness.agent.test.js",
    "integrations/magpie/smoke.py",
    "integrations/magpie/README.md",
    "docs/agent-facing-text-audit-2026-12-13.md",
    "docs/codeness-24h-upgrade.md",
    "docs/improvement-batch-1-2026-12-12.md",
    "docs/improvement-batch-2-2026-12-12.md",
    "docs/improvement-batch-3-2026-12-12.md",
    "docs/improvement-upgrade-plan-2026-12-13.md",
    "docs/project-weaknesses-audit-2026-12-12.md",
    "docs/rust-project-weaknesses-audit-2026-12-09.md",
    "scripts/ab_prompt_experiment.py",
    "scripts/check_iteration_state.py",
    "scripts/check_storage_receipt.py",
    "scripts/verify_ablation_inputs.py",
    "rust/attachments_corpus.rs",
    "rust/tty/busy_command_tests.rs",
    "rust/bridge_api/tests.rs",
    "rust/command_history/tests.rs",
    "rust/computer_use/golden.rs",
    "rust/files_metadata_response.rs",
    "rust/i18n/tests.rs",
    "rust/perf/README.md",
    "rust/perf/hot_paths.rs",
    "rust/session_runner/tests.rs",
    "rust/team_secret_scanner_corpus.rs",
    "rust/test_support.rs",
    "rust/themes/tests.rs",
    "rust/token_count_response.rs",
    "rust/tools/bash_security_corpus.rs",
    "rust/tools/lsp_tool/discovery_tests.rs",
    "rust/tools/lsp_tool/tests.rs",
    "rust/tools/powershell_ast_fixtures.json",
    "rust/tools/powershell_readonly_corpus.rs",
    "rust/tools/readonly_corpus.rs",
    "rust/tty/lane_r117_tests.rs",
    "rust/tty/lane_r80_tests.rs",
    "rust/tty/transcript_find/tests.rs",
    "rust/voice/tests.rs",
})
UNREFERENCED_PROMPTS = frozenset({
    "rust/prompts/team_memory_prompt_default.txt",
    "rust/prompts/team_memory_prompt_extra_guidelines.txt",
    "rust/prompts/team_memory_prompt_marker_directory.txt",
    "rust/prompts/team_memory_prompt_skip_index.txt",
    "rust/prompts/team_memory_prompt_unusual_directories.txt",
})
CACHE_DIRECTORIES = frozenset({
    "__pycache__",
    ".cache",
    ".git",
    ".pytest_cache",
    "cargo-home",
    "cargo-target-codeness",
    "node_modules",
    "sccache",
    "target",
    "tmp",
    "workspace-control",
})


class ExportPayloadTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.payload = export_source.prepare_payload(ROOT)
        cls.temporary_directory = tempfile.TemporaryDirectory(prefix="export-source-tests-")
        cls.addClassCleanup(cls.temporary_directory.cleanup)
        cls.storage = Path(cls.temporary_directory.name) / "storage"
        cls.destination = cls.storage / "payload"
        cls.result = export_source.export_source(ROOT, cls.destination, cls.storage)
        cls.record = json.loads((cls.destination / "SOURCE-MANIFEST.json").read_text(encoding="utf-8"))

    def test_default_storage_root_is_managed_test_directory(self) -> None:
        self.assertEqual(export_source.STORAGE_ROOT, Path(r"E:\claudex\test"))

    def test_readme_version_claims_match_package_metadata(self) -> None:
        cargo_manifest = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
        package_metadata = json.loads((ROOT / "package.json").read_text(encoding="utf-8"))
        readme = (ROOT / "README.md").read_text(encoding="utf-8")
        version_claim = re.search(
            r"均为 `([^`]+)`。单独执行 `codeness --version` "
            r"输出 `([^`]+)`；协议字段、指纹和 User-Agent 继续使用 .*? `legacyVersion`"
            r"（当前为 `([^`]+)`）",
            readme,
        )

        self.assertIsNotNone(version_claim, "README must retain its explicit package and legacy version claim")
        assert version_claim is not None
        package_version = package_metadata["version"]
        self.assertEqual(cargo_manifest["package"]["version"], package_version)
        self.assertEqual(
            version_claim.groups(),
            (package_version, f"{package_version} (CodeNess Legacy)", package_metadata["legacyVersion"]),
        )

    def test_readme_rust_toolchain_claim_matches_toolchain_pin(self) -> None:
        toolchain = tomllib.loads((ROOT / "rust-toolchain.toml").read_text(encoding="utf-8"))
        readme = (ROOT / "README.md").read_text(encoding="utf-8")
        toolchain_claim = re.search(
            r"仓库通过 `rust-toolchain\.toml` 固定 Rust \*\*([^*]+)\*\*",
            readme,
        )

        self.assertIsNotNone(toolchain_claim, "README must identify the pinned Rust toolchain")
        assert toolchain_claim is not None
        self.assertEqual(toolchain_claim.group(1), toolchain["toolchain"]["channel"])

    def test_developer_documentation_links_are_in_payload(self) -> None:
        for name in ("CONTRIBUTING.md", "docs/developer-architecture.md"):
            self.assertIn(name, self.payload)
            text = self.payload[name].decode("utf-8")
            for target in re.findall(r"\[[^]]+\]\(([^)]+)\)", text):
                if target.startswith(("https://", "#")):
                    continue
                linked = (ROOT / name).parent / target.split("#", 1)[0]
                self.assertTrue(linked.is_file(), f"{name} has a broken link: {target}")

    def test_license_metadata_points_to_checked_in_file_without_selecting_spdx(self) -> None:
        cargo_manifest = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
        package_metadata = json.loads((ROOT / "package.json").read_text(encoding="utf-8"))
        readme = (ROOT / "README.md").read_text(encoding="utf-8")

        license_file = PurePosixPath(cargo_manifest["package"]["license-file"])
        self.assertTrue((ROOT.joinpath(*license_file.parts)).is_file())
        package_license = re.fullmatch(r"SEE LICENSE IN (.+)", package_metadata["license"])
        readme_license_link = re.search(r"\[LICENSE\]\(([^)]+)\)", readme)

        self.assertIsNotNone(package_license, "package metadata must refer to the custom license file")
        self.assertIsNotNone(readme_license_link, "README must link to the checked-in license file")
        assert package_license is not None
        assert readme_license_link is not None
        self.assertEqual(PurePosixPath(package_license.group(1)), license_file)
        self.assertEqual(PurePosixPath(readme_license_link.group(1)), license_file)
        self.assertIn("标准许可证尚未由项目所有者选定", readme)
        self.assertEqual(self.payload[license_file.as_posix()],
                         (ROOT.joinpath(*license_file.parts)).read_bytes())

    def test_effort_picker_is_in_payload_and_manifest(self) -> None:
        self.assertIn(EFFORT_PICKER, self.payload)
        self.assertIn(EFFORT_PICKER, self.record["files"])
        self.assertEqual(
            self.record["files"][EFFORT_PICKER],
            hashlib.sha256(self.payload[EFFORT_PICKER]).hexdigest(),
        )
        self.assertEqual(
            (self.destination / EFFORT_PICKER).read_bytes(),
            self.payload[EFFORT_PICKER],
        )

    def test_worktree_session_and_its_safety_module_are_exported_together(self) -> None:
        for name in ("rust/tools/worktree_session.rs", "rust/tools/worktree_safety.rs"):
            with self.subTest(name=name):
                self.assertEqual(self.record["files"].get(name), hashlib.sha256(self.payload[name]).hexdigest())
                self.assertEqual((self.destination / name).read_bytes(), self.payload[name])

    def test_tools_mod_and_call_scheduling_are_exported_together(self) -> None:
        for name in ("rust/tools/mod.rs", "rust/tools/call_scheduling.rs"):
            with self.subTest(name=name):
                self.assertIn(name, export_source.RUNTIME_RS)
                self.assertEqual(self.record["files"].get(name), hashlib.sha256(self.payload[name]).hexdigest())
                self.assertEqual((self.destination / name).read_bytes(), self.payload[name])

    def test_command_completion_and_tty_hyperlinks_are_exported_with_their_parents(self) -> None:
        for name in (
            "rust/commands.rs",
            "rust/commands_completion.rs",
            "rust/tty.rs",
            "rust/tty/hyperlinks.rs",
            "rust/tty/progress_throttle.rs",
        ):
            with self.subTest(name=name):
                self.assertIn(name, export_source.RUNTIME_RS)
                self.assertEqual(self.record["files"].get(name), hashlib.sha256(self.payload[name]).hexdigest())
                self.assertEqual((self.destination / name).read_bytes(), self.payload[name])

    def test_incomplete_export_reports_missing_module_and_unexpected_path(self) -> None:
        with tempfile.TemporaryDirectory(dir=self.storage) as temporary:
            destination = Path(temporary) / "incomplete"
            export_source.export_source(ROOT, destination, self.storage)
            module = "rust/tools/worktree_safety.rs"
            (destination / module).rename(destination / "unexpected.rs")
            with self.assertRaises(archive_source.ArchiveError) as caught:
                archive_source.verified_payload(destination)
            message = str(caught.exception)
            self.assertIn("missing=1, extra=1", message)
            self.assertIn(f"missing paths=['{module}']", message)
            self.assertIn("extra paths=['unexpected.rs']", message)

    def test_development_and_published_cargo_manifests_keep_distinct_test_policy(self) -> None:
        development = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
        published = tomllib.loads(self.payload["Cargo.toml"].decode("utf-8"))
        self.assertTrue(development["bin"][0]["test"])
        self.assertFalse(published["bin"][0]["test"])
        self.assertEqual(development["lib"]["test"], published["lib"]["test"])
        self.assertEqual(development["lib"]["doctest"], published["lib"]["doctest"])

    def test_root_manifest_hashes_are_hashes_of_prepare_payload_bytes(self) -> None:
        root_record = json.loads((ROOT / "SOURCE-MANIFEST.json").read_text(encoding="utf-8"))
        self.assertEqual(set(root_record["files"]), set(self.payload))
        for name, data in self.payload.items():
            with self.subTest(name=name):
                self.assertEqual(root_record["files"][name], hashlib.sha256(data).hexdigest())

    def test_git_index_release_closure_allows_staging_reviewed_production_inputs(self) -> None:
        staged = subprocess.check_output(
            ["git", "ls-files", "--cached", "-z"], cwd=ROOT
        )
        indexed_paths = set(staged.decode("utf-8").rstrip("\0").split("\0"))
        development_paths = DEVELOPMENT_ONLY_INPUTS | UNREFERENCED_PROMPTS
        production_index = {
            path
            for path in indexed_paths
            if path not in development_paths and not path.startswith("tests/")
        }
        expected_production = set(self.record["files"]) | {"SOURCE-MANIFEST.json"}
        reviewed_pending_inputs = {
            "CONTRIBUTING.md",
            "docs/developer-architecture.md",
            "rust/commands_completion.rs",
            "rust/commands_sandbox.rs",
            "rust/mcp/elicitation_validation.rs",
            "rust/tools/call_scheduling.rs",
            "rust/tty/hyperlinks.rs",
            "rust/tty/mouse_gate.rs",
            "rust/tty/progress_throttle.rs",
        }
        # New paths in reviewed remote 30c35ca8 relative to d56c0c55. Keep this
        # closed set so another unindexed production input remains a failure.
        reviewed_remote_additions = {
            "docs/licensing-options.md",
            "docs/product-capabilities.md",
            "rust/headless_policy.rs",
            "rust/jsonc.rs",
            "rust/mtls.rs",
            "rust/permission_mode.rs",
            "rust/permission_rules.rs",
            "rust/plan_mode_state.rs",
            "rust/proxy_bypass.rs",
            "rust/skill_source.rs",
            "rust/startup_dispatch.rs",
            "rust/startup_environment.rs",
            "rust/subprocess_env.rs",
            "rust/transport_deadline.rs",
            "rust/worktree_git.rs",
        }

        self.assertEqual(production_index - expected_production, set())
        missing_inputs = expected_production - production_index
        self.assertLessEqual(missing_inputs, reviewed_pending_inputs | reviewed_remote_additions)
        self.assertTrue(all((ROOT / path).is_file() for path in missing_inputs))

    def test_git_index_release_closure_accepts_complete_index_and_rejects_new_gaps(self) -> None:
        expected_production = set(self.record["files"]) | {"SOURCE-MANIFEST.json"}
        development_paths = DEVELOPMENT_ONLY_INPUTS | UNREFERENCED_PROMPTS
        cases = (
            ("complete", expected_production, None),
            ("missing", expected_production - {EFFORT_PICKER}, "missing=1, extra=0"),
            ("extra", expected_production | {"rust/unreviewed.rs"}, "missing=0, extra=1"),
        )
        for name, production_paths, expected_error in cases:
            with self.subTest(name=name), tempfile.TemporaryDirectory(dir=self.storage) as temporary:
                environment = os.environ.copy()
                environment["GIT_INDEX_FILE"] = str(Path(temporary) / "index")
                fixture_paths = production_paths | development_paths | {"tests/synthetic.rs"}
                entries = b"".join(
                    f"100644 e69de29bb2d1d6434b8b29ae775ad8c2e48c5391 0\t{path}\0".encode("utf-8")
                    for path in sorted(fixture_paths)
                )
                subprocess.run(
                    ["git", "update-index", "-z", "--index-info"],
                    cwd=ROOT, env=environment, input=entries, check=True, capture_output=True,
                )
                staged = subprocess.check_output(
                    ["git", "ls-files", "--cached", "-z"], cwd=ROOT, env=environment
                )
                indexed_paths = set(staged.decode("utf-8").rstrip("\0").split("\0"))
                production_index = {
                    path
                    for path in indexed_paths
                    if path not in development_paths and not path.startswith("tests/")
                }
                if expected_error is None:
                    archive_source.validate_file_set(
                        production_index, expected_production, "production index closure"
                    )
                else:
                    with self.assertRaisesRegex(archive_source.ArchiveError, expected_error):
                        archive_source.validate_file_set(
                            production_index, expected_production, "production index closure"
                        )

    def test_manifest_file_set_rejects_every_single_path_omission_and_extra(self) -> None:
        allowed_paths = set(self.payload)
        manifest_paths = set(self.record["files"])
        self.assertEqual(manifest_paths, allowed_paths)

        for name in sorted(allowed_paths):
            with self.subTest(omitted=name):
                with self.assertRaisesRegex(archive_source.ArchiveError, "missing=1, extra=0"):
                    archive_source.validate_file_set(
                        manifest_paths - {name},
                        allowed_paths,
                        "synthetic manifest/allowlist mismatch",
                    )

            unexpected = f"synthetic/unreviewed-{hashlib.sha256(name.encode()).hexdigest()[:12]}.rs"
            with self.subTest(extra=unexpected):
                with self.assertRaisesRegex(archive_source.ArchiveError, "missing=0, extra=1"):
                    archive_source.validate_file_set(
                        manifest_paths | {unexpected},
                        allowed_paths,
                        "synthetic manifest/allowlist mismatch",
                    )

    def test_codeness_config_replaces_the_old_runtime_module_without_shipping_tests(self) -> None:
        current = "rust/codeness_config.rs"
        previous = "rust/doge_config.rs"
        self.assertIn(current, export_source.RUNTIME_RS)
        self.assertNotIn(previous, export_source.RUNTIME_RS)
        self.assertIn(current, self.payload)
        self.assertIn(current, self.record["files"])
        self.assertNotIn(previous, self.payload)
        self.assertNotIn(previous, self.record["files"])
        self.assertNotIn("rust/legacy_compat.rs", export_source.RUNTIME_RS)
        self.assertNotIn("rust/legacy_compat.rs", self.payload)
        self.assertNotIn("rust/legacy_compat.rs", self.record["files"])
        self.assertEqual((self.destination / current).read_bytes(), self.payload[current])
        self.assertFalse(any(name.startswith("tests/") for name in self.payload))
        self.assertNotIn(".github/workflows/development.yml", self.payload)

    def test_export_contains_exactly_the_manifested_files(self) -> None:
        expected = set(self.record["files"]) | {"SOURCE-MANIFEST.json"}
        actual = {
            path.relative_to(self.destination).as_posix()
            for path in self.destination.rglob("*")
            if path.is_file()
        }
        self.assertEqual(actual, expected)
        self.assertEqual(self.result["files"], len(expected))
        for name, expected_hash in self.record["files"].items():
            with self.subTest(name=name):
                self.assertEqual(
                    hashlib.sha256((self.destination / name).read_bytes()).hexdigest(),
                    expected_hash,
                )

    def test_export_archive_roundtrip_preserves_exact_members_and_hashes(self) -> None:
        payload = archive_source.verified_payload(self.destination)
        archive_path = self.storage / "payload.zip"

        result = archive_source.archive_source(self.destination, archive_path)

        self.assertEqual(result["files"], len(payload))
        self.assertEqual(
            result["sha256"],
            hashlib.sha256(archive_path.read_bytes()).hexdigest(),
        )
        with zipfile.ZipFile(archive_path, "r") as archive:
            expected_members = {
                f"{archive_source.ARCHIVE_ROOT}/{name}" for name in payload
            }
            member_names = archive.namelist()
            self.assertEqual(len(member_names), len(set(member_names)))
            self.assertEqual(set(member_names), expected_members)
            for name, expected_bytes in payload.items():
                with self.subTest(name=name):
                    archived_bytes = archive.read(f"{archive_source.ARCHIVE_ROOT}/{name}")
                    self.assertEqual(
                        hashlib.sha256(archived_bytes).hexdigest(),
                        hashlib.sha256(expected_bytes).hexdigest(),
                    )

    def test_development_sources_and_unreferenced_prompts_are_excluded(self) -> None:
        for name in sorted(DEVELOPMENT_ONLY_INPUTS | UNREFERENCED_PROMPTS):
            with self.subTest(name=name):
                self.assertNotIn(name, self.payload)
                self.assertNotIn(name, self.record["files"])
                self.assertFalse((self.destination / name).exists())

    def test_cache_directories_are_excluded(self) -> None:
        for name in self.payload:
            with self.subTest(name=name):
                self.assertFalse(CACHE_DIRECTORIES.intersection(PurePosixPath(name).parts))

    def test_existing_destination_is_never_overwritten(self) -> None:
        sentinel = self.destination / "overwrite-sentinel"
        sentinel.write_text("preserve this file\n", encoding="utf-8")
        self.addCleanup(sentinel.unlink, missing_ok=True)
        manifest_before = (self.destination / "SOURCE-MANIFEST.json").read_bytes()
        effort_before = (self.destination / EFFORT_PICKER).read_bytes()

        with self.assertRaisesRegex(export_source.ExportError, "never overwritten"):
            export_source.export_source(ROOT, self.destination, self.storage)

        self.assertEqual(sentinel.read_text(encoding="utf-8"), "preserve this file\n")
        self.assertEqual((self.destination / "SOURCE-MANIFEST.json").read_bytes(), manifest_before)
        self.assertEqual((self.destination / EFFORT_PICKER).read_bytes(), effort_before)


class WorkflowStaticTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.development = (ROOT / ".github/workflows/development.yml").read_text(encoding="utf-8")
        cls.source = (ROOT / ".github/workflows/source.yml").read_text(encoding="utf-8")

    def test_development_uses_a_pinned_clean_workspace_checkout(self) -> None:
        for snippet in (
            "ref: ${{ github.sha }}",
            "clean: true",
            "persist-credentials: false",
            "git rev-parse HEAD",
            "git status --porcelain=v1 --untracked-files=all",
            "runs-on: windows-latest",
            "timeout-minutes: 120",
            "subst.exe E: $managedDisk",
            "Get-PSDrive -Name E",
            "rustup toolchain install 1.100.1",
            "-CheckInputsOnly -StorageRoot E:\\claudex\\test",
            r".\tests\run-regressions.ps1 @parameters",
            "if ($env:DEVELOPMENT_OFFLINE -eq 'true') { $parameters.Offline = $true }",
        ):
            with self.subTest(snippet=snippet):
                self.assertIn(snippet, self.development)
        self.assertIn("pull_request:", self.development)
        self.assertIn("push:\n    branches: [main]", self.development)
        self.assertIn("permissions:\n  contents: read", self.development)
        self.assertNotRegex(self.development, r"\$\{\{\s*secrets\.")
        self.assertNotIn("SkipRootCheck", self.development)
        self.assertNotIn("DEVELOPMENT_CHECKOUT", self.development)

    def test_development_removes_external_script_overrides(self) -> None:
        for name in ("CODENESS_DISK_SCRIPT", "CODENESS_DISK_REVIEW_SCRIPT", "CODENESS_ARCHIVE_SCRIPT"):
            with self.subTest(name=name):
                self.assertIn(f"'{name}'", self.development)
        self.assertEqual(self.development.count('Remove-Item -LiteralPath "Env:$name"'), 2)

    def test_security_review_prompt_lint_and_mutation_tests_are_wired_into_ci(self) -> None:
        runner = (ROOT / "tests/run-regressions.ps1").read_text(encoding="utf-8")
        mutation_tests = ROOT / "tests/test_security_review.py"

        self.assertTrue(mutation_tests.is_file())
        self.assertIn(
            'subprocess.run([sys.executable, "scripts/check_security_review.py"], check=True)',
            self.source,
        )
        self.assertIn("unittest.defaultTestLoader.discover('tests', pattern='test_*.py')", runner)

    def test_source_workflow_uses_prepared_payload_for_policy_hashes_and_staging(self) -> None:
        for snippet in (
            'payload = exporter.prepare_payload(root)',
            'cargo = tomllib.loads(payload["Cargo.toml"].decode("utf-8"))',
            'hashlib.sha256(payload[name]).hexdigest()',
            'if repeated_payload != payload:',
            'if hashlib.sha256(data).hexdigest() != files[name]:',
            'staged = archive.verified_payload(destination)',
            'if staged != expected:',
            'exporter.reject_links(storage)',
            'if staging_parent.exists():',
            'staging_parent.mkdir(exist_ok=False)',
            'exporter.reject_links(output.parent)',
            'with output.open("xb") as stream:',
        ):
            with self.subTest(snippet=snippet):
                self.assertIn(snippet, self.source)
        self.assertNotIn('data = (root / name).read_bytes()', self.source)
        self.assertNotIn('hashlib.sha256(path.read_bytes()).hexdigest()', self.source)

    def test_source_excludes_only_the_closed_development_set_and_tests(self) -> None:
        match = re.search(r"(?ms)^\s+development_inputs\s*=\s*(\{.*?^\s+\})\s*$", self.source)
        if match is None:
            self.fail("source workflow has no literal development input set")
        self.assertEqual(
            ast.literal_eval(match.group(1)),
            set(DEVELOPMENT_ONLY_INPUTS | UNREFERENCED_PROMPTS),
        )
        self.assertRegex(
            self.source,
            r"(?s)production_tracked\s*=\s*\{\s*name\s+for\s+name\s+in\s+tracked\s+"
            r"if\s+name\s+not\s+in\s+development_inputs\s+and\s+not\s+name\.startswith\(\"tests/\"\)\s+and\s+name\s*!=\s*\"SOURCE-MANIFEST\.json\"\s*\}",
        )
        self.assertRegex(
            self.source,
            r"archive\.validate_file_set\(\s*production_tracked\s*,\s*set\(files\)\s*\|\s*"
            r"\{\s*\"SOURCE-MANIFEST\.json\"\s*\}",
        )
        self.assertNotRegex(self.source, r"archive\.validate_file_set\(\s*tracked\s*,")

    def test_source_workflow_does_not_persist_checkout_credentials(self) -> None:
        source_checkout = re.search(
            r"(?s)- uses: actions/checkout@v4\n(.*?)(?=\n      - |\n      - uses:|\Z)",
            self.source,
        )
        self.assertIsNotNone(source_checkout, "source workflow must check out the submitted revision")
        self.assertRegex(source_checkout.group(1), r"(?m)^\s+persist-credentials:\s*false\s*$")
    def test_source_smoke_checks_isolated_install_transactions(self) -> None:
        for snippet in (
            'env["CODENESS_INSTALL_DIR"] = str(install_dir)',
            'run_install(["install"])',
            'installed.write_bytes(b"old-codeness-binary")',
            'run_install(["install", "--force"])',
            'run_install(["install"], 1)',
            'installed.read_bytes() != binary.read_bytes()',
            'subprocess.run([str(installed), "--version"]',
        ):
            with self.subTest(snippet=snippet):
                self.assertIn(snippet, self.source)

    def test_source_build_info_target_resolution_avoids_readonly_host_variable(self) -> None:
        self.assertNotRegex(self.source, r"(?im)^\s*\$host\s*=")
        for snippet in (
            "$rustcInfo = & rustc -vV",
            "CODENESS_EXPECTED_TARGET=$targetHost",
            'build_info = subprocess.run([str(binary), "--build-info"]',
        ):
            with self.subTest(snippet=snippet):
                self.assertIn(snippet, self.source)


class LinkProtectionTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary_directory = tempfile.TemporaryDirectory(prefix="export-source-links-")
        self.addCleanup(self.temporary_directory.cleanup)
        self.base = Path(self.temporary_directory.name)

    def make_directory_link(self, link: Path, target: Path) -> None:
        if os.name == "nt":
            completed = subprocess.run(
                ["cmd.exe", "/d", "/c", "mklink", "/J", str(link), str(target)],
                capture_output=True,
                text=True,
                check=False,
            )
            if completed.returncode != 0:
                self.skipTest(f"cannot create a test junction: {completed.stdout}{completed.stderr}")
        else:
            try:
                link.symlink_to(target, target_is_directory=True)
            except OSError as error:
                self.skipTest(f"cannot create a test symlink: {error}")

    def make_file_link(self, link: Path, target: Path) -> None:
        if os.name == "nt":
            completed = subprocess.run(
                ["cmd.exe", "/d", "/c", "mklink", str(link), str(target)],
                capture_output=True,
                text=True,
                check=False,
            )
            if completed.returncode != 0:
                self.skipTest(f"cannot create a test symlink: {completed.stdout}{completed.stderr}")
        else:
            try:
                link.symlink_to(target)
            except OSError as error:
                self.skipTest(f"cannot create a test symlink: {error}")

    def test_symlinked_source_file_is_rejected(self) -> None:
        root = self.base / "checkout"
        target = self.base / "actual-input.rs"
        root.mkdir()
        target.write_text("fn production() {}\n", encoding="utf-8")
        link = root / "input.rs"
        self.make_file_link(link, target)
        self.assertEqual(link.read_text(encoding="utf-8"), "fn production() {}\n")

        with self.assertRaisesRegex(export_source.ExportError, "symlink/reparse-point"):
            export_source.read_input(root, "input.rs")

    def test_source_input_below_link_or_reparse_point_is_rejected(self) -> None:
        root = self.base / "checkout"
        target = self.base / "actual-inputs"
        root.mkdir()
        target.mkdir()
        (target / "input.rs").write_text("fn production() {}\n", encoding="utf-8")
        link = root / "linked"
        self.make_directory_link(link, target)
        self.assertEqual((link / "input.rs").read_text(encoding="utf-8"), "fn production() {}\n")

        with self.assertRaisesRegex(export_source.ExportError, "symlink/reparse-point"):
            export_source.read_input(root, "linked/input.rs")

    def test_destination_below_link_or_reparse_point_is_rejected(self) -> None:
        storage = self.base / "storage"
        outside = self.base / "outside"
        storage.mkdir()
        outside.mkdir()
        link = storage / "linked"
        self.make_directory_link(link, outside)
        destination = link / "export"

        with self.assertRaisesRegex(export_source.ExportError, "symlink/reparse-point"):
            export_source.export_source(ROOT, destination, storage)

        self.assertFalse((outside / "export").exists())


if __name__ == "__main__":
    unittest.main()
