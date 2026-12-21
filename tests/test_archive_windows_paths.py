from __future__ import annotations

import hashlib
import importlib.util
import json
import os
from pathlib import Path
import shutil
import unittest
from unittest.mock import patch
import uuid
import zipfile


ROOT = Path(__file__).resolve().parents[1]
SCRIPT = Path(os.environ.get("CODENESS_ARCHIVE_SCRIPT", ROOT / "scripts/archive-source.py")).resolve()
SPEC = importlib.util.spec_from_file_location("archive_windows_paths", SCRIPT)
if SPEC is None or SPEC.loader is None:
    raise RuntimeError("cannot load source archiver")
archiver = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(archiver)

FIXTURES = Path(r"E:\claudex\test\tmp\opencode")
PREFIXES = ("", "E:\\", "E:", "\\\\server\\share\\", "\\\\?\\E:\\",
            "\\\\.\\E:\\", "\\\\?\\UNC\\server\\share\\")
ADS_COMPONENTS = (
    "release-tree:release.zip",
    "archives:meta\\source.zip",
    "archives\\release.zip:meta.zip",
    "archives\\release.zip::$DATA",
    "archives::$INDEX_ALLOCATION\\source.zip",
)
INVALID_PATHS = tuple(prefix + name for prefix in PREFIXES for name in ADS_COMPONENTS) + (
    r"\rooted\release-tree:release.zip",
    r"\\server:meta\share\release.zip",
    r"\\server\share:meta\release.zip",
    r"\\?\UNC\server\share:meta\release.zip",
    "E::release.zip",
    "exports/archives:meta/source.zip",
    "1:release.zip",
)
VALID_PATHS = (
    "release.zip", "archives/release.zip", r"E:\archives\release.zip",
    "e:/archives/release.zip", "E:release.zip", r"\archives\release.zip",
    r"\\server\share\archives\release.zip", r"\\?\E:\archives\release.zip",
    r"\\.\E:\archives\release.zip", r"\\?\UNC\server\share\archives\release.zip",
    "archives/source\uff1arelease.zip",
)


class PreparationReached(RuntimeError):
    pass


class ArchiveProductionMemberTests(unittest.TestCase):
    def test_minimal_reviewed_readme_and_rust_members_are_allowed(self) -> None:
        allowed = archiver.load_production_members()
        names = {"README.md", "rust/lib.rs"}
        before = names.copy()
        # This decision must be pure: no manifest, source scan or payload reads.
        with patch.object(Path, "open", side_effect=AssertionError("file open reached")), \
             patch.object(Path, "read_bytes", side_effect=AssertionError("payload read reached")), \
             patch.object(Path, "resolve", side_effect=AssertionError("resolve reached")):
            archiver.validate_production_members(names, allowed)
        self.assertEqual(names, before)
        self.assertTrue({
            "Cargo.toml", "README.md", "scripts/archive-source.py",
            "rust/lib.rs", "rust/prompts/security_review.md",
        } <= allowed)

    def test_sensitive_and_unreviewed_members_are_rejected_before_scan_or_reads(self) -> None:
        bad_names = (
            ".env", "target/cache.bin", ".credentials.json", "credentials.json",
            "config/credentials.json", "rust/unreviewed.rs",
        )
        digest = hashlib.sha256(b"synthetic data only").hexdigest()
        for name in bad_names:
            with self.subTest(path=name):
                hashes = {"README.md": digest, name: digest}
                raw = json.dumps({"schema_version": 1, "files": hashes}).encode()
                # No real sensitive file, fixture directory or output is opened.
                with patch.object(Path, "absolute", lambda path: path), \
                     patch.object(Path, "resolve", lambda path: path), \
                     patch.object(Path, "is_dir", return_value=True), \
                     patch.object(archiver, "reject_links"), \
                     patch.object(archiver, "read_manifest", return_value=(hashes, raw)), \
                     patch.object(archiver, "source_files", side_effect=AssertionError("source scan reached")) as scan, \
                     patch.object(Path, "read_bytes", side_effect=AssertionError("payload read reached")) as reads, \
                     patch.object(Path, "mkdir", side_effect=AssertionError("mkdir reached")) as mkdir, \
                     patch.object(archiver.zipfile, "ZipFile", side_effect=AssertionError("ZIP open reached")) as output:
                    with self.assertRaisesRegex(archiver.ArchiveError, "non-production source member"):
                        archiver.archive_source(Path("synthetic-source"), Path("synthetic.zip"))
                    for operation in (scan, reads, mkdir, output):
                        operation.assert_not_called()

    def test_minimal_reviewed_payload_still_verifies_its_bytes(self) -> None:
        content = {"README.md": b"Synthetic README\n", "rust/lib.rs": b"pub fn synthetic() {}\n"}
        hashes = {name: hashlib.sha256(data).hexdigest() for name, data in content.items()}
        raw = json.dumps({"schema_version": 1, "files": hashes}).encode()
        source = Path("synthetic-source")
        actual = {name: source / name for name in (*content, archiver.MANIFEST_NAME)}

        def read_payload(path: Path) -> bytes:
            return content[path.relative_to(source).as_posix()]

        with patch.object(Path, "absolute", lambda path: path), \
             patch.object(Path, "resolve", lambda path: path), \
             patch.object(Path, "is_dir", return_value=True), \
             patch.object(archiver, "reject_links"), \
             patch.object(archiver, "read_manifest", return_value=(hashes, raw)), \
             patch.object(archiver, "load_production_members", return_value=frozenset(content)), \
             patch.object(archiver, "source_files", return_value=actual), \
             patch.object(Path, "read_bytes", read_payload):
            self.assertEqual(archiver.verified_payload(source), {**content, archiver.MANIFEST_NAME: raw})

    def test_manifest_and_tree_cannot_both_omit_a_production_member(self) -> None:
        content = {"README.md": b"Synthetic README\n", "rust/lib.rs": b"pub fn synthetic() {}\n"}
        hashes = {name: hashlib.sha256(data).hexdigest() for name, data in content.items()}
        raw = json.dumps({"schema_version": 1, "files": hashes}).encode()
        source = Path("synthetic-source")
        allowed = frozenset({*content, "rust/tools/worktree_safety.rs"})

        with patch.object(Path, "absolute", lambda path: path), \
             patch.object(Path, "resolve", lambda path: path), \
             patch.object(Path, "is_dir", return_value=True), \
             patch.object(archiver, "reject_links"), \
             patch.object(archiver, "read_manifest", return_value=(hashes, raw)), \
             patch.object(archiver, "load_production_members", return_value=allowed), \
             patch.object(archiver, "source_files", side_effect=AssertionError("source scan reached")) as scan:
            with self.assertRaisesRegex(
                archiver.ArchiveError,
                r"source manifest differs from production policy .*missing paths=\['rust/tools/worktree_safety\.rs'\]",
            ):
                archiver.verified_payload(source)
            scan.assert_not_called()

    def test_allowlist_is_read_only_from_the_archivers_sibling_exporter(self) -> None:
        text = (ROOT / "scripts/export-source.py").read_text(encoding="utf-8")
        with patch.object(archiver, "reject_links") as links, \
             patch.object(Path, "read_text", return_value=text) as read:
            allowed = archiver.load_production_members()
        expected = SCRIPT.with_name("export-source.py")
        links.assert_called_once_with(expected)
        read.assert_called_once_with(encoding="utf-8")
        self.assertEqual(allowed, archiver.production_members_from_exporter(text))

    def test_exporter_policy_is_parsed_without_executing_python(self) -> None:
        text = (ROOT / "scripts/export-source.py").read_text(encoding="utf-8")
        expected = archiver.production_members_from_exporter(text)
        hostile_statement = '\nraise AssertionError("exporter code must not execute")\n'
        with patch("builtins.exec", side_effect=AssertionError("exec reached")), \
             patch.object(Path, "open", side_effect=AssertionError("file open reached")):
            self.assertEqual(archiver.production_members_from_exporter(text + hostile_statement), expected)
            for suffix in (
                '\nROOT_INPUTS = frozenset({".env"})\n',
                '\nROOT_INPUTS = frozenset(__import__("os").listdir())\n',
            ):
                with self.subTest(policy=suffix), self.assertRaises(archiver.ArchiveError):
                    archiver.production_members_from_exporter(text + suffix)
            with self.assertRaises(archiver.ArchiveError):
                archiver.production_members_from_exporter(
                    text.replace('"Cargo.toml", "Cargo.lock",', '__import__("os").listdir(),', 1)
                )

    @staticmethod
    def policy_mutations():
        names = ("ROOT_INPUTS", "PUBLISHED_SCRIPTS", "ASSETS", "RUNTIME_RS", "PUBLICATION_INPUTS", "frozenset")
        templates = (
            "{name} -= frozenset({{'Cargo.toml'}})",
            "{name} |= frozenset({{'.env'}})",
            "{name}: object = frozenset()",
            "{name}: object",
            "{name}, scratch = (), ()",
            "[scratch, {name}] = [(), ()]",
            "*{name}, = []",
            "if True:\n    {name} = frozenset()",
            "if False:\n    {name} = frozenset()",
            "del {name}",
            "({name} := frozenset())",
            "for {name} in ():\n    pass",
            "[None for {name} in ()]",
            "with unopened_context() as {name}:\n    pass",
            "try:\n    pass\nexcept Exception as {name}:\n    pass",
            "import builtins as {name}",
            "from builtins import set as {name}",
            "def {name}():\n    pass",
            "class {name}:\n    pass",
            "def synthetic({name}):\n    pass",
            "lambda *, {name}: None",
            "def synthetic():\n    global {name}\n    {name} = frozenset()",
            "match None:\n    case {name}:\n        pass",
            "match []:\n    case [*{name}]:\n        pass",
            "match {{}}:\n    case {{**{name}}}:\n        pass",
        )
        return ((name, index, "\n" + template.format(name=name) + "\n")
                for name in names for index, template in enumerate(templates))

    def test_augmented_policy_narrowing_is_not_silently_ignored(self) -> None:
        text = (ROOT / "scripts/export-source.py").read_text(encoding="utf-8")
        self.assertIn("Cargo.toml", archiver.production_members_from_exporter(text))
        with self.assertRaisesRegex(archiver.ArchiveError, "unsupported exporter production policy"):
            archiver.production_members_from_exporter(text + "\nROOT_INPUTS -= frozenset({'Cargo.toml'})\n")

    def test_generated_policy_rebindings_fail_closed_without_execution(self) -> None:
        text = (ROOT / "scripts/export-source.py").read_text(encoding="utf-8")
        cases = 0
        with patch("builtins.exec", side_effect=AssertionError("exec reached")), \
             patch("builtins.eval", side_effect=AssertionError("eval reached")), \
             patch.object(Path, "open", side_effect=AssertionError("file open reached")):
            for name, shape, mutation in self.policy_mutations():
                with self.subTest(name=name, shape=shape), self.assertRaisesRegex(
                    archiver.ArchiveError, "unsupported exporter production policy"
                ):
                    archiver.production_members_from_exporter(text + mutation)
                cases += 1
        self.assertEqual(cases, 150)

    def test_changed_policy_is_rejected_before_source_scan_or_payload_reads(self) -> None:
        text = (ROOT / "scripts/export-source.py").read_text(encoding="utf-8")
        hashes = {"Cargo.toml": hashlib.sha256(b"synthetic only").hexdigest()}
        raw = json.dumps({"schema_version": 1, "files": hashes}).encode()
        for name, shape, mutation in self.policy_mutations():
            with self.subTest(name=name, shape=shape), \
                 patch.object(Path, "absolute", lambda path: path), \
                 patch.object(Path, "resolve", lambda path: path), \
                 patch.object(Path, "is_dir", return_value=True), \
                 patch.object(archiver, "reject_links"), \
                 patch.object(archiver, "read_manifest", return_value=(hashes, raw)), \
                 patch.object(Path, "read_text", return_value=text + mutation), \
                 patch.object(archiver, "source_files", side_effect=AssertionError("source scan reached")) as scan, \
                 patch.object(Path, "read_bytes", side_effect=AssertionError("payload read reached")) as reads, \
                 patch.object(Path, "open", side_effect=AssertionError("file open reached")) as opened:
                with self.assertRaisesRegex(archiver.ArchiveError, "unsupported exporter production policy"):
                    archiver.verified_payload(Path("synthetic-source"))
                for operation in (scan, reads, opened):
                    operation.assert_not_called()


class ArchiveManifestDuplicateTests(unittest.TestCase):
    @staticmethod
    def duplicate_manifests():
        digest = json.dumps(hashlib.sha256(b"synthetic only").hexdigest())
        member = '"README.md":' + digest
        files = '{' + member + '}'
        for first, second in ((files, files), ('{}', files), (files, '{}')):
            yield ('{"schema_version":1,"files":' + first + ',"files":' + second + '}').encode()
        for key in ('"README.md"', '"README\\u002emd"'):
            for other in (digest, '"' + '0' * 64 + '"'):
                yield ('{"schema_version":1,"files":{' + member + ',' + key + ':' + other + '}}').encode()
        for extra in (
            '"schema_version":1,',
            '"extra":{"key":1,"key":2},',
            '"extra":{"items":[{"key":1,"key":1}]},',
        ):
            yield ('{' + extra + '"schema_version":1,"files":' + files + '}').encode()

    def test_duplicate_json_keys_fail_before_policy_scan_or_payload_reads(self) -> None:
        source = Path("synthetic-source")
        manifest_path = source / archiver.MANIFEST_NAME
        cases = 0
        for raw in self.duplicate_manifests():
            def read_only_manifest(path: Path) -> bytes:
                self.assertEqual(path, manifest_path, "no payload may be read")
                return raw

            with self.subTest(raw=raw), \
                 patch.object(Path, "absolute", lambda path: path), \
                 patch.object(Path, "resolve", lambda path: path), \
                 patch.object(Path, "is_dir", return_value=True), \
                 patch.object(archiver, "reject_links"), \
                 patch.object(Path, "read_bytes", side_effect=read_only_manifest, autospec=True) as reads, \
                 patch.object(archiver, "load_production_members", side_effect=AssertionError("policy load reached")) as policy, \
                 patch.object(archiver, "source_files", side_effect=AssertionError("source scan reached")) as scan, \
                 patch.object(Path, "open", side_effect=AssertionError("file open reached")) as opened:
                with self.assertRaisesRegex(archiver.ArchiveError, "duplicate JSON object key"):
                    archiver.verified_payload(source)
                reads.assert_called_once_with(manifest_path)
                for operation in (policy, scan, opened):
                    operation.assert_not_called()
            cases += 1
        self.assertEqual(cases, 10)

    def test_valid_manifest_retains_raw_bytes_uppercase_hash_and_optional_fields(self) -> None:
        digest = hashlib.sha256(b"synthetic only").hexdigest()
        record = {
            "schema_version": 1,
            "files": {"README.md": digest.upper(), "rust/lib.rs": digest},
            "transformations": ["synthetic", {"first": 1, "second": [None, True]}],
            "extra": {"schema_version": 2, "files": {"note": "not a publication member"}},
        }
        raw = (json.dumps(record, indent=2) + "\r\n").encode()
        with patch.object(archiver, "reject_links"), patch.object(Path, "read_bytes", return_value=raw):
            hashes, original = archiver.read_manifest(Path("synthetic-source"))
        self.assertEqual(hashes, {"README.md": digest, "rust/lib.rs": digest})
        self.assertEqual(original, raw)


class ArchiveWindowsPathTests(unittest.TestCase):
    def probe(self, source: Path, destination: Path, *, rejected: bool) -> None:
        # No filesystem queries, fixture creation or ADS writes in this matrix.
        # Stop the real entry point at preparation; every output primitive is
        # independently guarded, so a false negative cannot create anything.
        with patch.object(Path, "absolute", lambda path: path), \
             patch.object(Path, "resolve", lambda path: path), \
             patch.object(archiver, "reject_links") as links, \
             patch.object(archiver, "verified_payload", side_effect=PreparationReached) as prepare, \
             patch.object(Path, "read_bytes", side_effect=AssertionError("payload read reached")) as reads, \
             patch.object(Path, "mkdir", side_effect=AssertionError("mkdir reached")) as mkdir, \
             patch.object(Path, "open", side_effect=AssertionError("file open reached")) as output, \
             patch.object(archiver.zipfile, "ZipFile", side_effect=AssertionError("ZIP open reached")) as archive:
            if rejected:
                with self.assertRaisesRegex(archiver.ArchiveError, "alternate-data-stream"):
                    archiver.archive_source(source, destination)
                prepare.assert_not_called()
                links.assert_not_called()
            else:
                with self.assertRaises(PreparationReached):
                    archiver.archive_source(source, destination)
                prepare.assert_called_once_with(source)
            for operation in (reads, mkdir, output, archive):
                operation.assert_not_called()

    def test_source_directory_ads_is_rejected_before_payload_or_output(self) -> None:
        self.probe(Path(r"E:\virtual\release-tree"),
                   Path(r"E:\virtual\release-tree:release.zip"), rejected=True)

    def test_ads_spelling_matrix_is_rejected_before_payload_or_output(self) -> None:
        for text in INVALID_PATHS:
            for role in ("source", "destination"):
                with self.subTest(path=text, role=role):
                    source = Path(text) if role == "source" else Path("source-tree")
                    destination = Path(text) if role == "destination" else Path("release.zip")
                    self.probe(source, destination, rejected=True)

    def test_regular_paths_can_reach_preparation(self) -> None:
        # Reaching preparation demonstrates only the colon guard's acceptance;
        # existing link/overlap/output checks still apply to real invocations.
        for text in VALID_PATHS:
            for role in ("source", "destination"):
                with self.subTest(path=text, role=role):
                    source = Path(text) if role == "source" else Path("source-tree")
                    destination = Path(text) if role == "destination" else Path("release.zip")
                    self.probe(source, destination, rejected=False)

    def test_verified_payload_direct_ads_matrix_is_rejected_before_filesystem(self) -> None:
        for text in INVALID_PATHS:
            with self.subTest(path=text):
                source = Path(text)
                with patch.object(Path, "absolute", side_effect=AssertionError("absolute reached")) as absolute, \
                     patch.object(Path, "resolve", side_effect=AssertionError("resolve reached")) as resolve, \
                     patch.object(Path, "lstat", side_effect=AssertionError("lstat reached")) as lstat, \
                     patch.object(Path, "is_dir", side_effect=AssertionError("is_dir reached")) as is_dir, \
                     patch.object(Path, "read_bytes", side_effect=AssertionError("payload read reached")) as reads, \
                     patch.object(archiver, "read_manifest", side_effect=AssertionError("manifest reached")) as manifest, \
                     patch.object(archiver, "source_files", side_effect=AssertionError("source_files reached")) as files:
                    with self.assertRaisesRegex(archiver.ArchiveError, "alternate-data-stream"):
                        archiver.verified_payload(source)
                    for operation in (absolute, resolve, lstat, is_dir, reads, manifest, files):
                        operation.assert_not_called()

    def test_verified_payload_direct_regular_paths_reach_manifest(self) -> None:
        for text in VALID_PATHS:
            with self.subTest(path=text):
                source = Path(text)
                with patch.object(Path, "absolute", lambda path: path), \
                     patch.object(Path, "resolve", lambda path: path), \
                     patch.object(Path, "is_dir", return_value=True), \
                     patch.object(archiver, "reject_links"), \
                     patch.object(archiver, "read_manifest", side_effect=PreparationReached) as manifest, \
                     patch.object(archiver, "source_files", side_effect=AssertionError("source_files reached")) as files, \
                     patch.object(Path, "read_bytes", side_effect=AssertionError("payload read reached")) as reads:
                    with self.assertRaises(PreparationReached):
                        archiver.verified_payload(source)
                    manifest.assert_called_once_with(source)
                    files.assert_not_called()
                    reads.assert_not_called()

    @unittest.skipUnless(os.name == "nt" and FIXTURES.is_dir(),
                         "approved Windows fixture directory required")
    def test_legitimate_local_drive_archive_in_exclusive_fixture(self) -> None:
        fixture = FIXTURES / f"archive-ads-test-{uuid.uuid4()}"
        fixture.mkdir()  # Exclusive mkdir; never adopt an existing/shared tree.

        def cleanup() -> None:
            self.assertEqual(fixture.parent, FIXTURES)
            self.assertEqual(str(uuid.UUID(fixture.name.removeprefix("archive-ads-test-"))),
                             fixture.name.removeprefix("archive-ads-test-"))
            shutil.rmtree(fixture)

        self.addCleanup(cleanup)
        source = fixture / "source"
        source.mkdir()
        content = b"exclusive archive path regression fixture\n"
        (source / "README.md").write_bytes(content)
        record = {"schema_version": 1, "files": {"README.md": hashlib.sha256(content).hexdigest()}}
        (source / archiver.MANIFEST_NAME).write_text(json.dumps(record), encoding="utf-8")
        destination = fixture / "archives/release.zip"

        with patch.object(archiver, "load_production_members", return_value=frozenset({"README.md"})):
            result = archiver.archive_source(source, destination)

        self.assertEqual(result["archive"], str(destination))
        self.assertEqual(result["files"], 2)
        self.assertEqual(result["sha256"], hashlib.sha256(destination.read_bytes()).hexdigest())
        with zipfile.ZipFile(destination, "r") as archive:
            self.assertEqual(set(archive.namelist()),
                             {"codeness-source/README.md", "codeness-source/SOURCE-MANIFEST.json"})
            self.assertEqual(archive.read("codeness-source/README.md"), content)


if __name__ == "__main__":
    unittest.main()
