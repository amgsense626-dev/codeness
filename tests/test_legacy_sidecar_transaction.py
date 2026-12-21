"""Source-wiring checks only, not proof of Windows locking/DPAPI/I/O behavior.

The pure Rust regression harness loads the real production merge leaf. Neither
these checks nor the pure edit tests establish a cross-document transaction.
"""

import importlib.util
from pathlib import Path
import unittest


ROOT = Path(__file__).resolve().parents[1]


def source(path):
    return (ROOT / path).read_text(encoding="utf-8-sig")


class LegacySidecarTransactionWiringTests(unittest.TestCase):
    def test_sidecar_edits_only_the_locked_latest_private_document(self):
        text = source("rust/legacy_config.rs")
        begin = text.index("pub fn write_secure_sidecar(")
        body = text[begin:text.index("\n}", begin)]
        self.assertIn('native_home.join(".credentials.json")', body)
        self.assertIn(
            "crate::auth::update_private_credential_document(&path, |document| {\n"
            "        sidecar::replace_providers(document, secure_entries)\n"
            "    })", body,
        )
        self.assertEqual(body.count("update_private_credential_document("), 1)
        for forbidden in (
            "read_legacy_credentials(", "write_private_credential_file(",
            "update_global_config(", "save_global_config(", "backups",
            "std::fs::write(", "read_to_string(", "serde_json::to_",
            "secure_entries.is_empty()",
        ):
            self.assertNotIn(forbidden, body)

    def test_symlinks_are_rejected_before_private_read_including_no_op(self):
        text = source("rust/legacy_config.rs")
        begin = text.index("pub fn write_secure_sidecar(")
        body = text[begin:text.index("\n}", begin)]
        guard = body.index("std::fs::symlink_metadata(&path)")
        refusal = body.index("refusing to read provider credentials through symlink")
        update = body.index("update_private_credential_document(")
        self.assertLess(guard, refusal)
        self.assertLess(refusal, update)

    def test_existing_private_helper_decodes_under_lock_and_commits_only_changes(self):
        text = source("rust/auth.rs")
        begin = text.index("pub(crate) fn update_private_credential_document<T>(")
        body = text[begin:text.index("\n}", begin)]
        lock = body.index("crate::config::with_document_lock(path, || {")
        read = body.index("read_private_credential_file_zeroizing(")
        parse = body.index("credential_document::private_object(&bytes)?")
        before = body.index("let before = credential_document::ZeroizingJsonValue::new(document.clone());")
        edit = body.index("let result = update(&mut document)?;")
        changed = body.index("if *document != *before {")
        encode = body.index("credential_document::encode_bounded_credential_document(")
        commit = body.index("write_atomic_private_credential_file(path, &protected)?")
        self.assertEqual(sorted((lock, read, parse, before, edit, changed, encode, commit)),
                         [lock, read, parse, before, edit, changed, encode, commit])
        self.assertIn("MAX_DOCUMENT_BYTES: u64 = 1024 * 1024;", body)
        for forbidden in ("update_global_config", "save_global_config", "backup"):
            self.assertNotIn(forbidden, body)

    def test_bad_private_documents_are_not_substituted_with_defaults(self):
        text = source("rust/credential_document.rs")
        begin = text.index("pub(super) fn private_object(")
        parser = text[begin:text.index("\n}", begin)]
        self.assertIn("serde_json::from_slice(bytes)", parser)
        self.assertIn("if !value.is_object()", parser)
        self.assertIn("private credential document must be a JSON object", parser)
        self.assertNotIn("unwrap_or_else", parser)
        text = source("rust/auth.rs")
        begin = text.index("pub(crate) fn read_private_credential_file(")
        reader = text[begin:text.index("\n}", begin)]
        self.assertIn("read_private_credential_file_zeroizing(", reader)
        zero_begin = text.index("fn read_private_credential_file_zeroizing(")
        zero_reader = text[zero_begin:text.index("\n}", zero_begin)]
        self.assertIn("credential_document::decode_credential_document(", zero_reader)

    def test_harness_and_parent_load_the_same_pure_leaf(self):
        self.assertIn('#[path = "legacy_sidecar.rs"]\nmod sidecar;',
                      source("rust/legacy_config.rs"))
        self.assertIn('#[path = "../../rust/legacy_sidecar.rs"]\nmod legacy_sidecar;',
                      source("tests/legacy-sidecar/harness.rs"))
        self.assertIn('#[cfg(test)]\n#[path = "../tests/legacy_sidecar_regressions.rs"]\nmod tests;',
                      source("rust/legacy_sidecar.rs"))

    def test_export_contains_the_production_leaf_without_development_inputs(self):
        spec = importlib.util.spec_from_file_location("legacy_sidecar_export", ROOT / "scripts/export-source.py")
        if spec is None or spec.loader is None:
            raise RuntimeError("cannot load source exporter")
        exporter = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(exporter)
        name = "rust/legacy_sidecar.rs"
        self.assertIn(name, exporter.RUNTIME_RS)
        payload = exporter.prepare_payload(ROOT)
        self.assertEqual(payload[name], (ROOT / name).read_bytes())
        for development in (
            "tests/legacy-sidecar/Cargo.toml",
            "tests/legacy-sidecar/Cargo.lock",
            "tests/legacy-sidecar/harness.rs",
            "tests/legacy_sidecar_regressions.rs",
        ):
            with self.subTest(path=development):
                self.assertNotIn(development, payload)
        self.assertFalse(any(path.startswith("tests/legacy-sidecar/") for path in payload))


if __name__ == "__main__":
    unittest.main()
