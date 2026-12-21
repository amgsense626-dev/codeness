from __future__ import annotations

import importlib.util
import json
from pathlib import Path
import unittest


ROOT = Path(__file__).resolve().parents[1]


def load_module(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"cannot load {path}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


archive_source = load_module("archive_source", ROOT / "scripts/archive-source.py")
export_source = load_module("export_source", ROOT / "scripts/export-source.py")


class StrictSourceJsonTests(unittest.TestCase):
    def test_nested_duplicate_asset_key_is_rejected(self) -> None:
        sections = '{"assets":{"source":"first","source":"second"}}'

        with self.assertRaisesRegex(ValueError, "duplicate JSON object key"):
            archive_source.strict_json_loads(sections)

    def test_valid_source_sections_control(self) -> None:
        sections = '{"assets":{"source":"prompt.txt","help":"help.txt"}}'

        self.assertEqual(
            archive_source.strict_json_loads(sections),
            {"assets": {"source": "prompt.txt", "help": "help.txt"}},
        )

    def test_duplicate_package_key_is_rejected(self) -> None:
        package = '{"name":"@codeness/cli","version":"0.2.0","version":"0.3.0","legacyVersion":"0.1.0-legacy"}'

        with self.assertRaisesRegex(ValueError, "duplicate JSON object key"):
            export_source.source_package(package)

    def test_valid_package_control(self) -> None:
        package = '{"name":"@codeness/cli","version":"0.2.0","legacyVersion":"0.1.0-legacy"}'

        transformed = export_source.source_package(package)

        self.assertEqual(json.loads(transformed)["version"], "0.2.0")
        self.assertEqual(json.loads(transformed)["legacyVersion"], "0.1.0-legacy")
        self.assertTrue(json.loads(transformed)["private"])


if __name__ == "__main__":
    unittest.main()
