"""Source-wiring checks only; Rust regressions exercise transaction behavior.

Passing these checks does not establish locking, callback execution, or on-disk
no-op/error semantics. Those require tests/config_transaction_regressions.rs.
"""

from pathlib import Path
import unittest


ROOT = Path(__file__).resolve().parents[1]


class TransactionContractWiringTests(unittest.TestCase):
    def test_persistence_harness_includes_the_production_leaf_and_its_regressions(self):
        harness = (ROOT / "tests/persistence/harness.rs").read_text(encoding="utf-8-sig")
        transaction = (ROOT / "rust/config_transaction.rs").read_text(encoding="utf-8-sig")
        self.assertIn(
            '#[path = "../../rust/config_transaction.rs"]\nmod config_transaction;',
            harness,
        )
        self.assertIn(
            '#[cfg(test)]\n#[path = "../tests/config_transaction_regressions.rs"]\nmod tests;',
            transaction,
        )

    def test_document_lock_delegates_to_the_production_lock_lifecycle(self):
        source = (ROOT / "rust/config.rs").read_text(encoding="utf-8-sig")
        begin = source.index("pub(crate) fn with_document_lock<T>(")
        body = source[begin:source.index("\n}", begin)]
        self.assertIn("config_transaction::run(file, action)", body)

    def test_global_updates_delegate_load_edit_commit_to_the_production_transaction(self):
        source = (ROOT / "rust/config.rs").read_text(encoding="utf-8-sig")
        begin = source.index("pub fn update_global_config<T>(")
        body = source[begin:source.index("\n}", begin)]
        recover = body.index("codeness_config::recover_pending_provider_transaction_if_present(file)?")
        lock = body.index("config_transaction::update(")
        guard = body.index("codeness_config::ensure_no_pending_provider_transaction_under_public_lock(target)?")
        load = body.index("config_transaction::read_object(target)?")
        edit = body.index("\n        update,")
        commit = body.index(
            "|target, config| save_global_config_unlocked(target, config, defaults, backup_dir)"
        )
        self.assertLess(recover, lock)
        self.assertLess(lock, guard)
        self.assertLess(guard, load)
        self.assertLess(load, edit)
        self.assertLess(edit, commit)
        self.assertNotIn("save_global_config(", body)

    def test_startup_recovers_before_lock_and_checks_journal_before_loading(self):
        source = (ROOT / "rust/config.rs").read_text(encoding="utf-8-sig")
        begin = source.index("fn initialize_startup_global_config_at(")
        body = source[begin:source.index("\n}", begin)]
        recover = body.index("codeness_config::recover_pending_provider_transaction_if_present(&file)?")
        lock = body.index("config_transaction::run_resolved_target(&file, |target| {")
        guard = body.index("codeness_config::ensure_no_pending_provider_transaction_under_public_lock(target)?")
        load = body.index("load_global_config(target,")
        strict_read = body.index("config_transaction::read_object(target)?")
        commit = body.index("save_global_config_unlocked(target,")
        self.assertLess(recover, lock)
        self.assertLess(lock, guard)
        self.assertLess(guard, load)
        self.assertLess(load, strict_read)
        self.assertLess(strict_read, commit)


if __name__ == "__main__":
    unittest.main()
