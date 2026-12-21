from __future__ import annotations

import importlib.util
from pathlib import Path
import unittest


ROOT = Path(__file__).resolve().parents[1]
SPEC = importlib.util.spec_from_file_location("bootstrap_export", ROOT / "scripts/export-source.py")
if SPEC is None or SPEC.loader is None:
    raise RuntimeError("cannot load source exporter")
exporter = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(exporter)


class BootstrapExportTests(unittest.TestCase):
    def test_bounded_response_reader_is_a_production_input(self) -> None:
        name = "rust/bootstrap_response.rs"
        self.assertIn(name, exporter.RUNTIME_RS)
        payload = exporter.prepare_payload(ROOT)
        self.assertEqual(payload[name], (ROOT / name).read_bytes())

    def test_response_regressions_are_not_shipped(self) -> None:
        payload = exporter.prepare_payload(ROOT)
        self.assertNotIn("tests/bootstrap_response_regressions.rs", payload)
        self.assertFalse(any(name.startswith("tests/") for name in payload))


if __name__ == "__main__":
    unittest.main()
