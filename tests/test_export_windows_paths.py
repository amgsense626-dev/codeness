from __future__ import annotations

import importlib.util
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch


ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("export_windows_paths", ROOT / "scripts/export-source.py")
if SPEC is None or SPEC.loader is None:
    raise RuntimeError("cannot load source exporter")
exporter = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(exporter)

MANAGED_NAMES = (
    "target", ".git", "cargo-home", "cargo-target-codeness", "sccache", "tmp",
    "workspace-control", "node_modules",
)


class ManagedWindowsPathTests(unittest.TestCase):
    def test_managed_aliases_are_rejected_before_payload_or_writes(self) -> None:
        with tempfile.TemporaryDirectory(prefix="export-win-paths-") as temporary:
            storage = Path(temporary)
            for name in MANAGED_NAMES:
                for spelling in (name, name.upper(), name + ".", name + " ", name + "..", name + ". . "):
                    for tail in ((), ("source",)):
                        with self.subTest(spelling=spelling, tail=tail):
                            destination = storage.joinpath("not-created", spelling, *tail)
                            with patch.object(exporter, "prepare_payload", side_effect=AssertionError("payload reached")), \
                                 patch.object(Path, "mkdir", side_effect=AssertionError("write reached")):
                                with self.assertRaisesRegex(exporter.ExportError, "build/cache/runtime"):
                                    exporter.export_source(ROOT, destination, storage)
            self.assertEqual(list(storage.iterdir()), [])

    def test_similar_non_managed_names_are_not_rejected(self) -> None:
        with tempfile.TemporaryDirectory(prefix="export-win-controls-") as temporary:
            storage = Path(temporary)
            for name in MANAGED_NAMES:
                for spelling in (name + "-source", "source-" + name, name + ".bak", name + "..bak", name + " .bak", " " + name, name + "\u00a0"):
                    with self.subTest(spelling=spelling):
                        destination = storage / "not-created" / spelling
                        with patch.object(exporter, "prepare_payload", side_effect=RuntimeError("valid destination")), \
                             patch.object(Path, "mkdir", side_effect=AssertionError("write reached")):
                            with self.assertRaisesRegex(RuntimeError, "valid destination"):
                                exporter.export_source(ROOT, destination, storage)
            self.assertEqual(list(storage.iterdir()), [])


if __name__ == "__main__":
    unittest.main()
