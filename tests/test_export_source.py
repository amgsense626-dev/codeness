"""Tests for the source boundary and release display-version contract; no Cargo."""

import importlib.util
import json
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys
import tempfile
import tomllib
import unittest
from unittest.mock import patch


ROOT = Path(__file__).resolve().parents[1]


def load_script(name, filename):
    spec = importlib.util.spec_from_file_location(name, ROOT / "scripts" / filename)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


exporter = load_script("source_exporter", "export-source.py")
release = load_script("release_verifier", "verify-release.py")

MANIFEST = '''[package]
name = "codeness"
version = "0.2.0"
edition = "2024"
[lib]
path = "rust/lib.rs"
[[bin]]
name = "codeness"
path = "rust/main.rs"
[dependencies]
anyhow = "1"
[target.'cfg(windows)'.dependencies]
tempfile = "3"
[dev-dependencies]
criterion = "0.5"
[[bench]]
name = "old"
harness = false
'''
LOCK = '''version = 4

[[package]]
name = "codeness"
version = "0.2.0"
dependencies = [
 "anyhow",
 "criterion",
 "tempfile",
]

[[package]]
name = "anyhow"
version = "1.0.0"

[[package]]
name = "criterion"
version = "0.5.0"
dependencies = ["anyhow"]

[[package]]
name = "tempfile"
version = "3.0.0"
dependencies = ["anyhow"]
'''


class SourceExportTests(unittest.TestCase):
    def setUp(self):
        scratch = Path(os.environ.get("CODENESS_TEST_STORAGE_ROOT", r"E:\claudex\autonomous-tmp"))
        scratch.mkdir(parents=True, exist_ok=True)
        self.temp = tempfile.TemporaryDirectory(prefix="source-export-test-", dir=scratch)
        self.addCleanup(self.temp.cleanup)
        self.base = Path(self.temp.name)
        self.source = self.base / "source"
        self.source.mkdir()
        self.destination = self.base / "exports" / "native"
        self.runtime = frozenset({"rust/main.rs", "rust/lib.rs", "rust/perf/mod.rs"})
        self.patchers = [patch.object(exporter, "STORAGE_ROOT", self.base), patch.object(exporter, "RUNTIME_RS", self.runtime)]
        for patcher in self.patchers:
            patcher.start()
            self.addCleanup(patcher.stop)
        for name in exporter.ROOT_INPUTS | exporter.ASSETS | self.runtime:
            path = self.source / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("input\n", encoding="utf-8")
        (self.source / "Cargo.toml").write_text(MANIFEST, encoding="utf-8")
        (self.source / "Cargo.lock").write_text(LOCK, encoding="utf-8")
        (self.source / "rust/perf/mod.rs").write_text('#[cfg(feature = "hot-path-probes")]\nmod hot_paths;\n')

    def test_exact_payload_retains_embeds_excludes_arbitrary_rust_and_tests(self):
        for name in ("tests/secret.json", "rust/not-reviewed.rs", "target/private.exe", ".iteration/report.md"):
            path = self.source / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("must not ship")
        exporter.export_source(self.source, self.destination)
        paths = {p.relative_to(self.destination).as_posix() for p in self.destination.rglob("*") if p.is_file()}
        expected = exporter.ROOT_INPUTS | exporter.ASSETS | self.runtime | exporter.GENERATED | {"SOURCE-MANIFEST.json"}
        self.assertEqual(paths, expected)
        record = json.loads((self.destination / "SOURCE-MANIFEST.json").read_text())
        self.assertEqual(set(record["files"]), expected - {"SOURCE-MANIFEST.json"})
        import hashlib
        for name, digest in record["files"].items():
            self.assertEqual(hashlib.sha256((self.destination / name).read_bytes()).hexdigest(), digest)

    def test_manifest_and_lock_remove_development_targets_without_dropping_shared_deps(self):
        exporter.export_source(self.source, self.destination)
        manifest = tomllib.loads((self.destination / "Cargo.toml").read_text())
        self.assertNotIn("bench", manifest)
        self.assertNotIn("dev-dependencies", manifest)
        self.assertFalse(manifest["package"]["autotests"])
        self.assertFalse(manifest["lib"]["test"])
        self.assertFalse(manifest["lib"]["doctest"])
        self.assertEqual(manifest["lib"]["path"], "rust/lib.rs")
        self.assertEqual(len(manifest["bin"]), 1)
        self.assertEqual(manifest["bin"][0]["name"], "codeness")
        self.assertEqual(manifest["bin"][0]["path"], "rust/main.rs")
        self.assertFalse(manifest["bin"][0]["test"])
        lock = tomllib.loads((self.destination / "Cargo.lock").read_text())
        self.assertEqual({p["name"] for p in lock["package"]}, {"codeness", "anyhow", "tempfile"})
        self.assertIn('all(test, feature = "hot-path-probes")', (self.destination / "rust/perf/mod.rs").read_text())

    def test_production_target_policy_overrides_existing_flags_without_dropping_build_inputs(self):
        source = MANIFEST.replace('[lib]\n', '[lib]\ntest = true\ndoctest = true\n').replace(
            '[[bin]]\n', '[[bin]]\ntest = true\n'
        ) + '\n[[bin]]\nname = "helper"\npath = "rust/helper.rs"\ntest = true\nrequired-features = ["helper"]\n'
        transformed = exporter.source_manifest(source)
        manifest = tomllib.loads(transformed)
        self.assertFalse(manifest["lib"]["test"])
        self.assertFalse(manifest["lib"]["doctest"])
        self.assertTrue(all(target["test"] is False for target in manifest["bin"]))
        self.assertEqual(manifest["bin"][1]["path"], "rust/helper.rs")
        self.assertEqual(manifest["bin"][1]["required-features"], ["helper"])
        self.assertEqual(exporter.source_manifest(transformed), transformed)

    def test_source_manifest_cannot_succeed_by_removing_the_production_binary(self):
        for source in (
            MANIFEST.replace('name = "codeness"\npath = "rust/main.rs"', 'name = "other"\npath = "rust/main.rs"'),
            MANIFEST.replace('path = "rust/main.rs"', 'path = "rust/missing.rs"'),
        ):
            with self.subTest(source=source), self.assertRaisesRegex(exporter.ExportError, "production codeness binary"):
                exporter.source_manifest(source)

    def test_generated_ci_manifest_gate_rejects_modified_missing_and_extra_committed_inputs(self):
        exporter.export_source(self.source, self.destination)
        for arguments in (("init", "--quiet"), ("add", "--all")):
            subprocess.run(["git", "-C", str(self.destination), *arguments], check=True, capture_output=True)

        def verify():
            return subprocess.run(
                [sys.executable, "-c", exporter.SOURCE_VERIFY_SCRIPT], cwd=self.destination,
                capture_output=True, text=True, encoding="utf-8", check=False,
            )

        self.assertEqual(verify().returncode, 0)
        source = self.destination / "rust/main.rs"
        original = source.read_bytes()
        source.write_bytes(original + b"changed\n")
        changed = verify()
        self.assertNotEqual(changed.returncode, 0)
        self.assertIn("source hash mismatch: rust/main.rs", changed.stderr)
        source.unlink()
        missing = verify()
        self.assertNotEqual(missing.returncode, 0)
        self.assertIn("missing or linked source input: rust/main.rs", missing.stderr)
        source.write_bytes(original)
        extra = self.destination / "tests/not-for-publication.txt"
        extra.parent.mkdir()
        extra.write_text("unreviewed fixture", encoding="utf-8")
        subprocess.run(["git", "-C", str(self.destination), "add", "--all"], check=True, capture_output=True)
        added = verify()
        self.assertNotEqual(added.returncode, 0)
        self.assertIn("tracked source files differ from the manifest", added.stderr)

    def test_manifest_hashes_survive_git_windows_line_ending_normalization(self):
        import hashlib
        import subprocess

        (self.source / "build.rs").write_bytes(b"fn main() {}\r\n")
        exporter.export_source(self.source, self.destination)
        subprocess.run(["git", "init", "--quiet", str(self.destination)], check=True, capture_output=True)
        subprocess.run(["git", "-C", str(self.destination), "-c", "core.autocrlf=true", "add", "--all"], check=True, capture_output=True)
        manifest = json.loads((self.destination / "SOURCE-MANIFEST.json").read_text())
        for name, digest in manifest["files"].items():
            indexed = subprocess.run(["git", "-C", str(self.destination), "show", f":{name}"], check=True, capture_output=True).stdout
            self.assertEqual(hashlib.sha256(indexed).hexdigest(), digest, name)

    def test_export_accepts_an_explicit_storage_root_for_ephemeral_release_runners(self):
        result = exporter.export_source(self.source, self.destination, self.base)
        self.assertEqual(result["destination"], str(self.destination))
        self.assertTrue((self.destination / "SOURCE-MANIFEST.json").is_file())

    def test_cli_storage_root_option_exports_the_reviewed_current_source(self):
        destination = self.base / "cli-export"
        completed = subprocess.run(
            [
                sys.executable,
                str(ROOT / "scripts" / "export-source.py"),
                str(destination),
                "--root",
                str(ROOT),
                "--storage-root",
                str(self.base),
            ],
            check=False,
            capture_output=True,
            text=True,
        )
        self.assertEqual(completed.returncode, 0, completed.stderr)
        record = json.loads((destination / "SOURCE-MANIFEST.json").read_text(encoding="utf-8"))
        self.assertIn("rust/tty/native_paste.rs", record["files"])
        self.assertIn("rust/tty/right_click.rs", record["files"])
        self.assertIn("rust/responses_reasoning.rs", record["files"])

    def test_existing_outside_cache_and_overlapping_destinations_are_rejected(self):
        bad = [self.base.parent / "outside", self.source / "export", self.base / "target" / "export", self.base, self.base / "exports" / ".." / ".." / "escape"]
        for destination in bad:
            with self.subTest(destination=destination), self.assertRaises(exporter.ExportError):
                exporter.export_source(self.source, destination)
        self.destination.mkdir(parents=True)
        with self.assertRaises(exporter.ExportError):
            exporter.export_source(self.source, self.destination)

    def test_missing_embed_fails_before_output_directory_is_created(self):
        (self.source / "rust/prompts/source_sections.json").unlink()
        with self.assertRaises(exporter.ExportError):
            exporter.export_source(self.source, self.destination)
        self.assertFalse(self.destination.exists())

    def test_symlink_input_and_destination_ancestor_are_rejected(self):
        path = self.source / "build.rs"
        path.unlink()
        target = self.base / "external-build.rs"
        target.write_text("outside")
        try:
            path.symlink_to(target)
        except OSError as error:
            self.skipTest(f"symlink creation unavailable: {error}")
        with self.assertRaises(exporter.ExportError):
            exporter.export_source(self.source, self.destination)
        path.unlink()
        path.write_text("build")
        link = self.base / "linked-output"
        link.symlink_to(self.source, target_is_directory=True)
        with self.assertRaises(exporter.ExportError):
            exporter.export_source(self.source, link / "export")

    def test_allowlist_contains_production_palette_but_no_separate_fixtures(self):
        original = load_script("actual_source_exporter", "export-source.py")
        self.assertIn("rust/tty/theme_corpus.rs", original.RUNTIME_RS)
        self.assertIn("rust/tty/session_viewport.rs", original.RUNTIME_RS)
        self.assertNotIn("rust/test_support.rs", original.RUNTIME_RS)
        self.assertNotIn("rust/perf/hot_paths.rs", original.RUNTIME_RS)
        self.assertFalse(any("/tests/" in p or p.endswith("/tests.rs") for p in original.RUNTIME_RS))

    def test_allowlist_contains_the_owned_right_click_runtime_module(self):
        original = load_script("owned_right_click_source_exporter", "export-source.py")
        self.assertIn("rust/tty/right_click.rs", original.RUNTIME_RS)

    def test_standalone_tests_suffix_is_not_allowlisted(self):
        original = load_script("actual_source_exporter", "export-source.py")
        self.assertNotIn("rust/tools/lsp_tool/discovery_tests.rs", original.RUNTIME_RS)
        self.assertEqual(
            sorted(path for path in original.RUNTIME_RS if Path(path).name.endswith("_tests.rs")),
            [],
            "standalone *_tests.rs fixtures are outside the native source payload",
        )
        self.assertIn("rust/tty/theme_corpus.rs", original.RUNTIME_RS)


class ReleaseVersionTests(unittest.TestCase):
    def test_cli_version_prefers_legacy_and_falls_back_only_for_missing_or_null(self):
        self.assertEqual(release.expected_cli_version({"version": "0.2.0", "legacyVersion": "0.1.0-legacy"}), "0.1.0-legacy")
        for package in ({"version": "0.2.0"}, {"version": "0.2.0", "legacyVersion": None}):
            self.assertEqual(release.expected_cli_version(package), "0.2.0")
        for bad in (False, "", "bad\nversion"):
            with self.subTest(value=bad), self.assertRaises(SystemExit):
                release.expected_cli_version({"version": "0.2.0", "legacyVersion": bad})

    def test_exact_cli_version_and_nonzero_timeout_reject_broken_binary(self):
        package = {"version": "0.2.0", "legacyVersion": "0.1.0-legacy"}
        for output, code, passed in (("0.1.0-legacy (CodeNess Legacy)\n", 0, True), ("0.2.0\n", 0, False), ("junk 0.1.0-legacy (CodeNess Legacy)\n", 0, False), ("0.1.0-legacy (CodeNess Legacy)\n", 1, False)):
            with self.subTest(output=output, code=code), patch.object(release.subprocess, "run", return_value=subprocess.CompletedProcess([], code, output, "")):
                if passed:
                    release.verify_binary_version(Path("candidate.exe"), package)
                else:
                    with self.assertRaises(SystemExit):
                        release.verify_binary_version(Path("candidate.exe"), package)
        with patch.object(release.subprocess, "run", side_effect=subprocess.TimeoutExpired("candidate", 30)), self.assertRaises(SystemExit):
            release.verify_binary_version(Path("candidate.exe"), package)


class GeneratedSourceSmokeTests(unittest.TestCase):
    def setUp(self):
        scratch = Path(os.environ.get("CODENESS_TEST_STORAGE_ROOT", r"E:\claudex\autonomous-tmp"))
        scratch.mkdir(parents=True, exist_ok=True)
        self.temp = tempfile.TemporaryDirectory(prefix="source-smoke-test-", dir=scratch)
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)

    def smoke(self, package, replies):
        (self.root / "package.json").write_text(json.dumps(package), encoding="utf-8")
        with patch("pathlib.Path.cwd", return_value=self.root), patch("subprocess.run", side_effect=replies) as run:
            exec(exporter.SOURCE_SMOKE_SCRIPT, {"__name__": "__main__"})
            return run.call_args_list

    def test_generated_ci_executes_the_reviewed_inline_checks_before_and_after_build(self):
        from textwrap import indent

        self.assertIn(indent(exporter.SOURCE_VERIFY_SCRIPT, "          "), exporter.SOURCE_CI)
        self.assertIn(indent(exporter.SOURCE_SMOKE_SCRIPT, "          "), exporter.SOURCE_CI)
        self.assertLess(exporter.SOURCE_CI.index("Verify committed source inputs"), exporter.SOURCE_CI.index("cargo check --locked"))
        self.assertLess(exporter.SOURCE_CI.index("cargo build --locked"), exporter.SOURCE_CI.index("Smoke-test the built source binary"))
        self.assertNotIn("cargo test", exporter.SOURCE_CI)
        self.assertIn("zero-test Cargo invocation is not", exporter.SOURCE_README)

    def test_source_smoke_checks_help_and_exact_metadata_version_with_the_real_cli_label(self):
        for package, version in (
            ({"version": "0.2.0", "legacyVersion": "0.1.0-legacy"}, "0.1.0-legacy"),
            ({"version": "0.2.0"}, "0.2.0"),
            ({"version": "0.2.0", "legacyVersion": None}, "0.2.0"),
        ):
            with self.subTest(package=package):
                calls = self.smoke(package, [
                    subprocess.CompletedProcess([], 0, "Usage: codeness [options]\n", ""),
                    subprocess.CompletedProcess([], 0, f"{version} (CodeNess Legacy)\r\n", ""),
                ])
                self.assertEqual([call.args[0][-1] for call in calls], ["--help", "--version"])
                self.assertTrue(all(call.args[0][0] == str(self.root / "target/release/codeness.exe") for call in calls))

    def test_source_smoke_rejects_wrong_output_failed_commands_and_invalid_metadata(self):
        package = {"version": "0.2.0", "legacyVersion": "0.1.0-legacy"}
        good_help = subprocess.CompletedProcess([], 0, "Usage: codeness\n", "")
        for replies in (
            [subprocess.CompletedProcess([], 1, "Usage: codeness\n", "")],
            [subprocess.CompletedProcess([], 0, "", "")],
            [good_help, subprocess.CompletedProcess([], 0, "0.2.0 (CodeNess Legacy)\n", "")],
            [good_help, subprocess.CompletedProcess([], 0, "junk 0.1.0-legacy (CodeNess Legacy)\n", "")],
            [good_help, subprocess.CompletedProcess([], 1, "0.1.0-legacy (CodeNess Legacy)\n", "")],
        ):
            with self.subTest(replies=replies), self.assertRaises(SystemExit):
                self.smoke(package, replies)
        for version in (False, "", "bad\nversion"):
            with self.subTest(version=version), self.assertRaisesRegex(SystemExit, "invalid CLI display version"):
                self.smoke({"version": "0.2.0", "legacyVersion": version}, [])
        with self.assertRaises(subprocess.TimeoutExpired):
            self.smoke(package, [subprocess.TimeoutExpired("candidate", 30)])


class ReleaseSourceGateTests(unittest.TestCase):
    def setUp(self):
        self.workflow = (ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")

    def job(self, name):
        matched = re.search(
            rf"(?ms)^  {re.escape(name)}:\n(.*?)(?=^  [A-Za-z_][A-Za-z0-9_-]*:\n|\Z)",
            self.workflow,
        )
        self.assertIsNotNone(matched, f"missing release job: {name}")
        return matched.group(1)

    def test_windows_gate_builds_and_smokes_the_extracted_archive_without_a_target_cache(self):
        source = self.job("source")
        self.assertIn("runs-on: windows-latest", source)
        self.assertIn("Expand-Archive -LiteralPath $archive -DestinationPath $extracted", source)
        self.assertIn("working-directory: ${{ env.SOURCE_ROOT }}", source)
        self.assertIn("cargo build --locked --release --all-features --bin codeness", source)
        self.assertIn("& $binary --help", source)
        self.assertIn("--binary $binary", source)
        self.assertIn("Join-Path $env:RUNNER_TEMP 'codeness-source-target'", source)
        self.assertLess(source.index("Expand-Archive"), source.index("cargo build --locked"))
        self.assertLess(source.index("cargo build --locked"), source.index("& $binary --help"))
        self.assertNotIn("~/.cargo/git\n            target", source)

    def test_publisher_downloads_the_gate_artifact_instead_of_recreating_source(self):
        source = self.job("source")
        package = self.job("package")
        self.assertIn("needs: [verify, build, test, source]", package)
        self.assertIn("uses: actions/upload-artifact@v4", source)
        self.assertIn("uses: actions/download-artifact@v4", package)
        for job in (source, package):
            self.assertIn("name: codeness-verified-source", job)
            self.assertIn("SOURCE_ASSET: codeness-source-${{ needs.verify.outputs.version }}.zip", job)
        self.assertIn('"artifacts/$SOURCE_ASSET" "artifacts/$SOURCE_ASSET.sha256"', package)
        self.assertNotIn("scripts/export-source.py", package)
        self.assertNotIn("scripts/archive-source.py", package)
        self.assertEqual(self.workflow.count("python scripts/export-source.py"), 1)
        self.assertEqual(self.workflow.count("python scripts/archive-source.py"), 1)

    def test_archive_digest_is_bound_before_build_and_checked_before_publish(self):
        source = self.job("source")
        package = self.job("package")
        self.assertLess(source.index("SOURCE_ARCHIVE_SHA256=$digest"), source.index("Expand-Archive"))
        self.assertLess(source.index("& $binary --help"), source.index("$digest -ne $env:SOURCE_ARCHIVE_SHA256"))
        self.assertLess(source.index("$digest -ne $env:SOURCE_ARCHIVE_SHA256"), source.index("uses: actions/upload-artifact@v4"))
        self.assertIn('sha256sum --check "$SOURCE_ASSET.sha256"', package)
        self.assertLess(package.index('sha256sum --check "$SOURCE_ASSET.sha256"'), package.index("gh release create"))
        self.assertNotIn('> "$SOURCE_ASSET.sha256"', package)

    def test_publisher_attaches_only_the_verified_source_archive_and_digest(self):
        package = self.job("package")
        start = package.index('gh release create "$TAG"')
        end = package.index("\n      - name:", start)
        command = package[start:end].replace("\\\n", " ")
        arguments = shlex.split(command)
        assets = [argument for argument in arguments if argument.startswith("artifacts/")]
        self.assertEqual(assets, ["artifacts/$SOURCE_ASSET", "artifacts/$SOURCE_ASSET.sha256"])
        self.assertNotIn("name: codeness-x86_64-pc-windows-msvc", package)
        self.assertNotIn("$ASSET", package)
        self.assertNotIn("actions/upload-artifact@", self.job("build"))
        self.assertEqual(self.workflow.count("uses: actions/upload-artifact@"), 1)


if __name__ == "__main__":
    unittest.main()
