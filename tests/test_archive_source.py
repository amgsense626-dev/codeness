"""Tests for building a verified, source-only ZIP from an exported tree."""

import hashlib
import importlib.util
import json
import os
from pathlib import Path
import tempfile
import unittest
import zipfile


ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("source_archiver", ROOT / "scripts" / "archive-source.py")
archiver = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(archiver)


class SourceArchiveTests(unittest.TestCase):
    def setUp(self):
        scratch = Path(os.environ.get("CODENESS_TEST_STORAGE_ROOT", r"E:\claudex\autonomous-tmp"))
        scratch.mkdir(parents=True, exist_ok=True)
        self.temp = tempfile.TemporaryDirectory(prefix="source-archive-test-", dir=scratch)
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.source = self.root / "source"
        self.source.mkdir()
        self.destination = self.root / "artifacts" / "codeness-source.zip"
        self.files = {
            "Cargo.toml": b"[package]\nname='codeness'\n",
            "rust/main.rs": b"fn main() {}\n",
        }
        for name, data in self.files.items():
            path = self.source / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
        self.write_manifest()

    def write_manifest(self):
        hashes = {name: hashlib.sha256(data).hexdigest() for name, data in self.files.items()}
        (self.source / archiver.MANIFEST_NAME).write_text(
            json.dumps({"schema_version": 1, "files": hashes}, sort_keys=True) + "\n",
            encoding="utf-8",
        )

    def test_archive_has_exact_manifest_entries_and_is_deterministic(self):
        first = archiver.archive_source(self.source, self.destination)
        with zipfile.ZipFile(self.destination) as archive:
            self.assertEqual(
                set(archive.namelist()),
                {"codeness-source/SOURCE-MANIFEST.json", "codeness-source/Cargo.toml", "codeness-source/rust/main.rs"},
            )
            for name, data in self.files.items():
                self.assertEqual(archive.read(f"codeness-source/{name}"), data)
        self.destination.unlink()
        second = archiver.archive_source(self.source, self.destination)
        self.assertEqual(first["sha256"], second["sha256"])

    def test_changed_unlisted_and_manifest_listed_files_are_rejected(self):
        (self.source / "rust/main.rs").write_bytes(b"changed\n")
        with self.assertRaises(archiver.ArchiveError):
            archiver.archive_source(self.source, self.destination)
        self.assertFalse(self.destination.exists())

        (self.source / "rust/main.rs").write_bytes(self.files["rust/main.rs"])
        (self.source / "tests").mkdir()
        (self.source / "tests/fixture.json").write_text("must not ship", encoding="utf-8")
        with self.assertRaises(archiver.ArchiveError):
            archiver.archive_source(self.source, self.destination)
        self.assertFalse(self.destination.exists())

    def test_existing_archive_is_never_overwritten(self):
        self.destination.parent.mkdir()
        self.destination.write_bytes(b"keep")
        with self.assertRaises(archiver.ArchiveError):
            archiver.archive_source(self.source, self.destination)
        self.assertEqual(self.destination.read_bytes(), b"keep")


if __name__ == "__main__":
    unittest.main()
