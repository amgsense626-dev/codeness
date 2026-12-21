"""Static consumer guards complement the pure native-ID isolation tests."""
from pathlib import Path
import re
import unittest


ROOT = Path(__file__).resolve().parents[1]


class NativeCredentialWiringTests(unittest.TestCase):
    def test_native_resolver_and_catalog_use_exact_identity_reader(self) -> None:
        source = (ROOT / "rust/config.rs").read_text(encoding="utf-8-sig")
        self.assertIn(
            "native_id.and_then(|id| codeness_config::read_native_stored_api_key(&config_dir, id))",
            source,
        )
        catalog_call = re.escape("codeness_config::read_native_stored_api_key(root, &entry.id)")
        self.assertRegex(
            source,
            rf"\.and_then\(\|root\|\s*(?:{catalog_call}|\{{\s*{catalog_call}\s*\}})\)",
        )
        self.assertNotIn("native_id.and_then(|id| codeness_config::read_stored_api_key", source)

    def test_editor_prefill_keeps_backend_identity_policies_separate(self) -> None:
        source = (ROOT / "rust/config.rs").read_text(encoding="utf-8-sig")
        start = source.index("pub(crate) fn stored_api_key(")
        body = source[start:source.index("\n    }", start)]
        native_call = re.escape("codeness_config::read_native_stored_api_key(&root, id)")
        self.assertRegex(
            body,
            rf"ProviderCatalogBackend::Native\s*=>\s*(?:{native_call},|\{{\s*{native_call}\s*\}})",
        )
        self.assertRegex(body, re.compile(
            r"ProviderCatalogBackend::Codeness\s*=>\s*codeness_config::read_stored_api_key\(&root, id\)"
        ))


if __name__ == "__main__":
    unittest.main()
