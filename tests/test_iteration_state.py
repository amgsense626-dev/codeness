from __future__ import annotations

import contextlib
import hashlib
import io
import json
from pathlib import Path
import stat
import sys
import tempfile
from types import SimpleNamespace
import unittest
from unittest import mock

from scripts import check_iteration_state
from scripts.check_iteration_state import main, validate_state


ROOT = Path(__file__).resolve().parents[1]
OWNED = Path(r"E:\claudex\test\tmp\opencode\iteration-state-tests")
COMMIT = "6031d2747c2db6ec297c681b3ed8fa74ec7db649"
OTHER_COMMIT = "7b78e57b474285aff4ad6b6fe374bb2232db8ea8"
RUN = 48967810686
RUN_PATH = f"/fixture/project/actions/runs/{RUN}"
URL = "https://github.com" + RUN_PATH
PREFIX = "ci-" + COMMIT[:7]


class IterationStateTests(unittest.TestCase):
    def setUp(self) -> None:
        # All fixture writes stay in this agent's owned directory, including on
        # Windows hosts where the generic temporary directory may be restricted.
        OWNED.mkdir(parents=True, exist_ok=True)
        self.temp = tempfile.TemporaryDirectory(prefix="fixture-", dir=OWNED)
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.evidence = self.root / "evidence"
        self.evidence.mkdir()
        self.state_path = self.root / "explicit-state.json"
        self.state = {"schema_version": 1}

    def write_json(self, name: str, value: dict) -> None:
        (self.evidence / name).write_text(json.dumps(value), encoding="utf-8")

    def check(self) -> dict:
        self.state_path.write_text(json.dumps(self.state), encoding="utf-8")
        return validate_state(self.state_path, self.evidence, COMMIT)

    def codes(self, report: dict) -> set[str]:
        self.assertIs(report["release_authorized"], False)
        return {finding["code"] for finding in report["findings"]}

    def ci_fixture(self, commit: str = COMMIT, markup: str | None = None) -> dict:
        self.state["remote_ci"] = {"commit": COMMIT, "run_id": RUN, "url": URL,
                                   "first_observed": "in_progress"}
        if markup is None:
            markup = (
                f'<div data-url="{RUN_PATH}/header_partial">'
                '<svg class="octicon octicon-check-circle-fill" '
                'aria-label="completed successfully: "></svg></div>'
                f'<div data-url="{RUN_PATH}/summary_partial">'
                f'<a href="/fixture/project/commit/{commit}">commit</a>'
                '<span>Status</span><span>Success</span></div>'
            )
        data = markup.encode("utf-8")
        (self.evidence / f"{PREFIX}-terminal-observation.html").write_bytes(data)
        receipt = {"utc": "2026-12-12T11:29:30+00:00", "url": URL, "status": 200,
                   "final_url": URL, "html_sha256": hashlib.sha256(data).hexdigest(),
                   "full_commit_link_present": True, "conclusion": "success",
                   "exact_commit_verified": True, "source": "saved public workflow run HTML",
                   "not_a_product_local_test_pass": True}
        self.write_json(f"{PREFIX}-verified-success.json", receipt)
        return receipt

    def native_fixture(self, field: str = "root_check") -> dict:
        root_check = field == "root_check"
        name = "root-check-native" if root_check else "token-count-native"
        log = (b"    Finished `dev` profile [unoptimized + debuginfo] target(s) in 1.0s\n"
               if root_check else b"test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n")
        command = (["cargo", "check", "--locked", "--offline", "--all-features", "--lib", "--bins"]
                   if root_check else ["cargo", "test", "--locked", "--offline", "--manifest-path",
                                       "tests/token-count/Cargo.toml"])
        receipt = {"started_utc": "2026-12-12T11:00:00+00:00", "command": command,
                   "cwd": "not-opened", "status": "passed", "free_bytes_at_admission": 1,
                   "storage_environment": {"TEMP": "not-opened"},
                   "rust_input_hashes": {"rust\\fixture.rs": "a" * 64},
                   "exit_code": 0, "finished_utc": "2026-12-12T11:00:01+00:00",
                   "elapsed_seconds": 1, "log_sha256": hashlib.sha256(log).hexdigest(),
                   "source_hashes_unchanged": True}
        (self.evidence / (name + ".log")).write_bytes(log)
        self.write_json(name + "-receipt.json", receipt)
        self.state[field] = {"status": "passed", "exit_code": 0, "evidence": name + "-receipt.json"}
        return receipt

    def test_bound_ci_and_historical_first_observed_are_consistent_not_release_authority(self) -> None:
        self.ci_fixture()
        report = self.check()
        self.assertEqual(self.codes(report), set())
        self.assertTrue(report["consistent"])
        self.assertEqual(report["observations"], [{"scope": "remote_ci", "terminal": "success",
                                                  "commit_bound": True, "authenticated": False}])
        self.assertIn("remote_ci.first_observed", report["unchecked_state_fields"])

    def test_complete_saved_evidence_does_not_authorize_release_or_claim_live_state(self) -> None:
        self.ci_fixture()
        self.native_fixture("root_check")
        self.native_fixture("token_count_repeat")

        report = self.check()

        self.assertTrue(report["consistent"])
        self.assertIs(report["release_authorized"], False)
        self.assertTrue(report["observations"])
        self.assertTrue(all(observation["authenticated"] is False
                            for observation in report["observations"]))
        self.assertTrue(any(observation["commit_bound"] is True
                            for observation in report["observations"]))
        self.assertTrue(any(observation["commit_bound"] is False
                            for observation in report["observations"]))
        self.assertIn("No live process table, scheduler, Git worktree, or GitHub status is queried.",
                      report["limitations"])

    def test_global_and_current_ci_running_markers_are_stale(self) -> None:
        self.ci_fixture()
        for flag in ("global", "current"):
            with self.subTest(flag=flag):
                self.state.pop("status", None)
                self.state["remote_ci"].pop("status", None)
                if flag == "global":
                    self.state["status"] = "maintenance_published_main_exact_ci_in_progress_followup_active"
                else:
                    self.state["remote_ci"]["status"] = "in_progress"
                self.assertEqual(self.codes(self.check()), {"stale_running"})

    def test_wrong_full_commit_is_rejected_even_with_true_booleans(self) -> None:
        self.ci_fixture(commit=OTHER_COMMIT)
        self.assertIn("wrong_commit", self.codes(self.check()))

    def test_external_expected_commit_cannot_be_replaced_by_state(self) -> None:
        self.ci_fixture()
        self.state["remote_ci"]["commit"] = OTHER_COMMIT
        self.assertIn("wrong_commit", self.codes(self.check()))
        self.state["remote_ci"]["commit"] = COMMIT[:7]
        self.assertIn("wrong_commit", self.codes(self.check()))

    def test_missing_malformed_and_mismatched_ci_hashes(self) -> None:
        for digest in (None, "short", "0" * 64):
            with self.subTest(digest=digest):
                receipt = self.ci_fixture()
                receipt["html_sha256"] = digest
                self.write_json(f"{PREFIX}-verified-success.json", receipt)
                self.assertIn("hash_mismatch" if digest == "0" * 64 else "missing_hash", self.codes(self.check()))
        receipt.pop("html_sha256")
        self.write_json(f"{PREFIX}-verified-success.json", receipt)
        self.assertIn("unsupported_schema", self.codes(self.check()))

    def test_missing_html_cannot_support_selfreported_success(self) -> None:
        self.ci_fixture()
        (self.evidence / f"{PREFIX}-terminal-observation.html").unlink()
        report = self.check()
        self.assertIn("missing_evidence", self.codes(report))
        self.assertEqual(report["observations"], [])

    def test_rehashed_generic_success_text_is_not_terminal_run_proof(self) -> None:
        variants = (
            f'<!-- success {COMMIT} --><span>Success</span>',
            f'<a href="/fixture/project/commit/{COMMIT}">commit</a><span>Status</span><span>Success</span>',
            f'<div data-url="{RUN_PATH}/summary_partial"><a href="/fixture/project/commit/{COMMIT}">x</a>'
            '<span>Status</span><span>Failure</span></div>',
        )
        for markup in variants:
            with self.subTest(markup=markup):
                self.ci_fixture(markup=markup)
                self.assertIn("unverified_self_report", self.codes(self.check()))

    def test_wrong_run_markup_and_receipt_urls_do_not_bind(self) -> None:
        receipt = self.ci_fixture()
        path = self.evidence / f"{PREFIX}-terminal-observation.html"
        changed = path.read_bytes().replace(str(RUN).encode(), b"12345")
        self.ci_fixture(markup=changed.decode())
        self.assertIn("unverified_self_report", self.codes(self.check()))
        receipt["final_url"] = URL + "/different"
        self.write_json(f"{PREFIX}-verified-success.json", receipt)
        self.assertIn("ci_run_mismatch", self.codes(self.check()))

    def test_success_claim_requires_receipt_but_running_ci_may_have_none(self) -> None:
        self.state["remote_ci"] = {"commit": COMMIT, "run_id": RUN, "url": URL, "status": "in_progress"}
        self.state["status"] = "exact_ci_in_progress"
        self.assertEqual(self.codes(self.check()), set())
        self.state["remote_ci"].update(status="completed", conclusion="success")
        self.assertIn("missing_evidence", self.codes(self.check()))

    def test_coordinator_verified_conclusion_alias_requires_same_receipt(self) -> None:
        self.ci_fixture()
        self.state["remote_ci"].update(verified_conclusion="success", receipt=f"{PREFIX}-verified-success.json")
        self.assertEqual(self.codes(self.check()), set())
        (self.evidence / f"{PREFIX}-verified-success.json").unlink()
        self.assertIn("missing_evidence", self.codes(self.check()))
        self.state["remote_ci"]["receipt"] = "../do-not-open.env"
        self.assertIn("unsupported_schema", self.codes(self.check()))
        self.ci_fixture()
        self.state["remote_ci"]["verified_conclusion"] = "failure"
        self.assertIn("terminal_mismatch", self.codes(self.check()))

    def test_supported_native_logs_never_establish_commit_or_authenticity(self) -> None:
        self.native_fixture()
        self.native_fixture("token_count_repeat")
        report = self.check()
        self.assertEqual(self.codes(report), set())
        self.assertEqual(len(report["observations"]), 2)
        for observation in report["observations"]:
            self.assertFalse(observation["commit_bound"])
            self.assertFalse(observation["authenticated"])

    def test_missing_and_mismatched_native_hashes(self) -> None:
        for change in ({"log_sha256": None}, {"log_sha256": "0" * 64}, {"rust_input_hashes": {}},
                       {"rust_input_hashes": {"rust\\x.rs": "invalid"}}):
            with self.subTest(change=change):
                receipt = self.native_fixture()
                receipt.update(change)
                self.write_json("root-check-native-receipt.json", receipt)
                self.assertTrue(self.codes(self.check()) & {"missing_hash", "hash_mismatch"})

    def test_native_selfreport_without_terminal_log_is_rejected_even_rehashed(self) -> None:
        receipt = self.native_fixture()
        log = b"launching cargo check; status passed (self report)\n"
        (self.evidence / "root-check-native.log").write_bytes(log)
        receipt["log_sha256"] = hashlib.sha256(log).hexdigest()
        self.write_json("root-check-native-receipt.json", receipt)
        self.assertIn("unverified_self_report", self.codes(self.check()))

    def test_native_exit_and_timestamp_contradictions_are_detected(self) -> None:
        for change in ({"exit_code": 101}, {"exit_code": False}, {"finished_utc": "2026-12-12T10:00:00+00:00"}):
            with self.subTest(change=change):
                receipt = self.native_fixture()
                receipt.update(change)
                self.write_json("root-check-native-receipt.json", receipt)
                self.assertTrue(self.codes(self.check()) & {"terminal_mismatch", "unsupported_schema"})

    def test_same_native_run_running_marker_is_stale_but_newer_run_is_not(self) -> None:
        self.native_fixture()
        self.state["active_root_check"] = "shell;root-check-native.log;started"
        self.assertEqual(self.codes(self.check()), {"stale_running"})
        self.state["active_root_check"] = "shell;newer-check.log;started"
        self.assertEqual(self.codes(self.check()), set())
        self.state["root_check"].pop("exit_code")
        self.state["root_check"]["status"] = "in_progress"
        self.assertEqual(self.codes(self.check()), {"stale_running"})

    def test_python_terminal_success_and_failure_contradict_same_active_marker(self) -> None:
        self.state["active_python_tests"] = "shell;python-regressions-final.log;started"
        for ending in ("OK", "OK (skipped=1)", "FAILED (failures=2)"):
            with self.subTest(ending=ending):
                log = f"test_fixture ... ok\r\n\r\n------\r\nRan 2 tests in 0.01s\r\n\r\n{ending}\r\n"
                (self.evidence / "python-regressions-final.log").write_bytes(log.encode())
                self.assertEqual(self.codes(self.check()), {"stale_running"})

    def test_partial_logs_and_older_failed_python_observation_are_not_relabelled(self) -> None:
        self.state["python_suite_observation"] = {"passed": 48, "failed": 2, "evidence": "python-regressions.log"}
        self.state["active_python_tests"] = "shell;python-regressions-final.log;started"
        (self.evidence / "python-regressions.log").write_bytes(b"-----\nRan 50 tests in 1.0s\n\nFAILED (failures=2)\n")
        for log in (b"", b"test_fixture ... ", b"-----\nRan 50 tests in 1.0s\n", b"success (self report)\n"):
            with self.subTest(log=log):
                (self.evidence / "python-regressions-final.log").write_bytes(log)
                report = self.check()
                self.assertEqual(self.codes(report), set())
                self.assertIn("python_suite_observation", report["unchecked_state_fields"])

    def test_native_running_intent_and_absent_receipt_are_legitimate_partial_states(self) -> None:
        self.state["root_check"] = {"status": "in_progress", "evidence": "root-check-native-receipt.json"}
        self.assertEqual(self.codes(self.check()), set())
        self.write_json("root-check-native-receipt.json", {"status": "launch_intent",
                        "started_utc": "2026-12-12T11:00:00+00:00",
                        "command": ["cargo", "check", "--locked", "--offline", "--all-features", "--lib", "--bins"]})
        self.assertEqual(self.codes(self.check()), set())
        self.state["root_check"]["status"] = "passed"
        self.assertIn("unverified_self_report", self.codes(self.check()))

    def test_unknown_receipt_fields_and_other_receipt_schema_are_not_accepted(self) -> None:
        for extra in ({"schema_version": 2}, {"release_authorized": True}):
            with self.subTest(extra=extra):
                receipt = self.ci_fixture()
                receipt.update(extra)
                self.write_json(f"{PREFIX}-verified-success.json", receipt)
                self.assertIn("unsupported_schema", self.codes(self.check()))
                receipt = self.native_fixture()
                receipt.update(extra)
                self.write_json("root-check-native-receipt.json", receipt)
                report = self.check()
                self.assertIn("unsupported_schema", self.codes(report))
                self.assertEqual(report["observations"], [])

    def test_unknown_state_fields_are_disclosed_and_different_schema_rejected(self) -> None:
        self.state["release_authorized"] = True
        report = self.check()
        self.assertEqual(self.codes(report), set())
        self.assertIn("release_authorized", report["unchecked_state_fields"])
        for version in (2, True, "1", None):
            with self.subTest(version=version):
                self.state["schema_version"] = version
                self.assertIn("unsupported_schema", self.codes(self.check()))

    def test_malformed_json_duplicate_keys_nonfinite_and_invalid_types_fail_closed(self) -> None:
        for raw in ('[]', '{', '{"schema_version":1,"schema_version":2}', '{"schema_version":1,"x":NaN}'):
            with self.subTest(raw=raw):
                self.state_path.write_text(raw, encoding="utf-8")
                self.assertIn("unsupported_schema", self.codes(validate_state(self.state_path, self.evidence, COMMIT)))
        self.ci_fixture()
        for status in ([], {}, True):
            with self.subTest(status=status):
                self.state["remote_ci"]["status"] = status
                self.assertIn("unsupported_schema", self.codes(self.check()))

    def test_arbitrary_paths_urls_and_storage_values_are_never_opened(self) -> None:
        receipt = self.native_fixture()
        receipt["rust_input_hashes"] = {"..\\do-not-open.env": "a" * 64}
        receipt["storage_environment"] = {"TEMP": "https://invalid.example/credentials"}
        self.write_json("root-check-native-receipt.json", receipt)
        with mock.patch("scripts.check_iteration_state._read", wraps=check_iteration_state._read) as reader:
            self.assertEqual(self.codes(self.check()), set())
            self.assertEqual({call.args[0].name for call in reader.call_args_list},
                             {"explicit-state.json", "root-check-native-receipt.json", "root-check-native.log"})
        self.state["root_check"]["evidence"] = "../do-not-open.env"
        self.state["active_python_tests"] = "shell;../../do-not-open.env;started"
        self.assertEqual(self.codes(self.check()), {"unsupported_schema"})

    def test_overflowing_json_numbers_are_rejected_in_state_and_receipts(self) -> None:
        for number in ("1e9999", "-1e9999"):
            with self.subTest(number=number, input="state"):
                self.state_path.write_text('{"schema_version":1,"unchecked":' + number + '}',
                                           encoding="utf-8")
                report = validate_state(self.state_path, self.evidence, COMMIT)
                self.assertEqual(self.codes(report), {"unsupported_schema"})
            with self.subTest(number=number, input="receipt"):
                self.native_fixture()
                self.write_json("root-check-native-receipt.json", {"status": "pending",
                                "started_utc": "2026-12-12T11:00:00+00:00",
                                "command": check_iteration_state.COMMANDS["root_check"]})
                path = self.evidence / "root-check-native-receipt.json"
                raw = path.read_text(encoding="utf-8")
                path.write_text(raw[:-1] + ',"elapsed_seconds":' + number + '}', encoding="utf-8")
                self.assertEqual(self.codes(self.check()), {"unsupported_schema"})

    def test_decoder_recursion_error_is_a_finding_not_an_uncaught_exception(self) -> None:
        self.state_path.write_text('{"schema_version":1}', encoding="utf-8")
        with mock.patch.object(check_iteration_state.json, "loads", side_effect=RecursionError):
            report = validate_state(self.state_path, self.evidence, COMMIT)
        self.assertEqual(self.codes(report), {"unsupported_schema"})

    def test_nonregular_evidence_is_rejected_before_open(self) -> None:
        for mode in (stat.S_IFDIR, stat.S_IFIFO, stat.S_IFCHR):
            info = SimpleNamespace(st_mode=mode, st_file_attributes=0)
            with self.subTest(mode=mode), mock.patch.object(Path, "lstat", return_value=info), \
                    mock.patch.object(Path, "open") as opened:
                report = validate_state(self.state_path, self.evidence, COMMIT)
                self.assertEqual(self.codes(report), {"unreadable_evidence"})
                opened.assert_not_called()

    def test_linked_ancestor_is_rejected_before_querying_its_child(self) -> None:
        ancestor = self.root.parent
        queried = []

        def metadata(path: Path):
            queried.append(path)
            if path == ancestor:
                return SimpleNamespace(st_mode=stat.S_IFLNK, st_file_attributes=0)
            self.assertNotIn(ancestor, path.parents, "queried through a linked ancestor")
            return SimpleNamespace(st_mode=stat.S_IFDIR, st_file_attributes=0)

        with mock.patch.object(Path, "lstat", new=metadata), mock.patch.object(Path, "open") as opened:
            report = validate_state(self.state_path, self.evidence, COMMIT)
            self.assertEqual(self.codes(report), {"unreadable_evidence"})
            self.assertEqual(queried[-1], ancestor)
            opened.assert_not_called()

    def test_links_and_windows_reparse_inputs_are_rejected_before_open(self) -> None:
        self.state_path.write_text('{"schema_version":1}', encoding="utf-8")
        for info in (SimpleNamespace(st_mode=stat.S_IFLNK, st_file_attributes=0),
                     SimpleNamespace(st_mode=stat.S_IFREG, st_file_attributes=0x400)):
            with self.subTest(info=info), mock.patch.object(Path, "lstat", return_value=info), mock.patch.object(Path, "open") as opened:
                self.assertIn("unreadable_evidence", self.codes(validate_state(self.state_path, self.evidence, COMMIT)))
                opened.assert_not_called()

    def test_cli_has_explicit_inputs_json_output_and_no_file_writes(self) -> None:
        self.ci_fixture()
        self.check()
        before = {path: path.read_bytes() for path in self.root.rglob("*") if path.is_file()}
        output = io.StringIO()
        args = ["--state", str(self.state_path), "--evidence-dir", str(self.evidence), "--expected-commit", COMMIT]
        with contextlib.redirect_stdout(output):
            self.assertEqual(main(args), 0)
        self.assertFalse(json.loads(output.getvalue())["release_authorized"])
        self.assertEqual(before, {path: path.read_bytes() for path in self.root.rglob("*") if path.is_file()})
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(main(args[:-1] + [COMMIT[:7]]), 1)
        self.state["status"] = "ci_in_progress"
        self.check()
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(main(args), 1)


if __name__ == "__main__":
    unittest.main()


class WorktreeReceiptTests(unittest.TestCase):
    def setUp(self) -> None:
        OWNED.mkdir(parents=True, exist_ok=True)
        self.temp = tempfile.TemporaryDirectory(prefix="worktree-receipt-", dir=OWNED)
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name) / "checkout"
        self.root.mkdir()
        self.receipt = self.root / "worktree-receipt.json"
        self.args = [
            "--emit-receipt", str(self.receipt), "--workspace-root", str(self.root),
            "--head", COMMIT, "--branch", "main", "--origin-left-right", "0 7",
            "--uncommitted", " M rust/main.rs\n M Cargo.toml",
            "--untracked", "docs/new.md\nrust/new.rs",
        ]

    def source_hashes(self) -> dict[str, str]:
        return {name: hashlib.sha256(data).hexdigest()
                for name, data in (("Cargo.toml", b"published cargo"),
                                   ("rust/main.rs", b"fn main() {}"))}

    def payload(self) -> dict[str, bytes]:
        return {"Cargo.toml": b"published cargo", "rust/main.rs": b"fn main() {}"}

    def install_payload(self, payload: dict | None = None) -> None:
        (self.root / "scripts").mkdir(exist_ok=True)
        selected = self.payload() if payload is None else payload
        (self.root / "scripts" / "export-source.py").write_text(
            f"def prepare_payload(root):\n    return {selected!r}\n")
        (self.root / "rust-toolchain.toml").write_text('[toolchain]\nchannel = "1.100.1"\n')
        self.write_manifest(self.source_hashes())

    def write_manifest(self, files: dict) -> None:
        (self.root / "SOURCE-MANIFEST.json").write_text(json.dumps({"schema_version": 1, "files": files}))

    def generate(self, payload: dict | None = None) -> tuple[int, dict]:
        self.install_payload(payload)
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            status = main(self.args)
        return status, json.loads(output.getvalue())

    def test_receipt_contains_external_git_source_fingerprint_and_toolchain(self) -> None:
        status, report = self.generate()
        self.assertEqual(status, 0)
        receipt = json.loads(self.receipt.read_text())
        self.assertEqual(receipt["schema_version"], 1)
        self.assertEqual(receipt["worktree"]["commit"], COMMIT)
        self.assertEqual(receipt["worktree"]["origin_main_left_right"], {"left": 0, "right": 7})
        self.assertEqual(receipt["worktree"]["uncommitted"]["git_status_porcelain_v1"],
                         [" M rust/main.rs", " M Cargo.toml"])
        self.assertEqual(receipt["worktree"]["untracked_files"], ["docs/new.md", "rust/new.rs"])
        self.assertEqual(receipt["source_inputs"]["file_hashes"], self.source_hashes())
        self.assertEqual(receipt["source_inputs"]["file_count"], 2)
        self.assertEqual(receipt["source_inputs"]["source_manifest"]["matches_prepared_payload"], True)
        self.assertEqual(receipt["toolchain"]["rust_toolchain_channel"], "1.100.1")
        self.assertEqual(receipt["toolchain"]["python_version"], sys.version.split()[0])
        self.assertIs(report["release_authorized"], False)

    def test_receipt_never_overwrites_and_uses_exclusive_creation(self) -> None:
        self.receipt.write_text("existing")
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr), mock.patch.object(Path, "open") as opened:
            with self.assertRaises(SystemExit) as raised:
                main(self.args)
        self.assertEqual(raised.exception.code, 1)
        self.assertIn("never overwritten", stderr.getvalue())
        opened.assert_not_called()
        self.assertEqual(self.receipt.read_text(), "existing")

    def test_unsafe_git_and_untracked_observations_fail_before_reading_source(self) -> None:
        for index, value in ((self.args.index("--head"), COMMIT[:7]),
                             (self.args.index("--origin-left-right"), "-1 2"),
                             (self.args.index("--branch"), "bad branch"),
                             (self.args.index("--untracked"), "../credentials"),
                             (self.args.index("--untracked"), "docs/file\0name")):
            with self.subTest(value=value):
                args = self.args.copy()
                args[index + 1] = value
                with mock.patch("scripts.check_iteration_state._source_fingerprint") as fingerprint:
                    with self.assertRaises(SystemExit):
                        main(args)
                fingerprint.assert_not_called()
        self.assertFalse(self.receipt.exists())

    def test_receipt_output_must_be_a_new_json_in_an_existing_regular_parent(self) -> None:
        variants = (self.root / "not-json.txt", self.root / "missing" / "receipt.json",
                    self.root / "SOURCE-MANIFEST.json")
        for output in variants:
            with self.subTest(output=output):
                args = self.args.copy()
                args[args.index("--emit-receipt") + 1] = str(output)
                with mock.patch("scripts.check_iteration_state._source_fingerprint") as fingerprint:
                    with self.assertRaises(SystemExit):
                        main(args)
                fingerprint.assert_not_called()
        self.root.mkdir(exist_ok=True)

    def test_receipt_output_link_and_reparse_are_rejected_before_open(self) -> None:
        for info in (SimpleNamespace(st_mode=stat.S_IFLNK, st_file_attributes=0),
                     SimpleNamespace(st_mode=stat.S_IFREG, st_file_attributes=0x400)):
            with self.subTest(info=info), mock.patch.object(Path, "lstat", return_value=info), \
                    mock.patch("os.open") as opened:
                with self.assertRaises(SystemExit):
                    main(self.args)
                opened.assert_not_called()

    def test_default_validation_still_neither_reads_source_nor_writes(self) -> None:
        self.receipt.parent.mkdir(exist_ok=True)
        self.args = ["--state", "state.json", "--evidence-dir", "evidence", "--expected-commit", COMMIT]
        with mock.patch("scripts.check_iteration_state.validate_state") as validator, \
                mock.patch("scripts.check_iteration_state.emit_worktree_receipt") as emitter:
            validator.return_value = {"consistent": False}
            with contextlib.redirect_stdout(io.StringIO()):
                self.assertEqual(main(self.args), 1)
        emitter.assert_not_called()

    def test_modes_and_all_required_observations_are_explicit(self) -> None:
        for args in ([], self.args + ["--state", "state.json"],
                     ["--state", "state.json", "--evidence-dir", "e", "--expected-commit", COMMIT,
                      "--head", COMMIT]):
            with self.subTest(args=args), self.assertRaises(SystemExit):
                main(args)

    def test_git_status_preserves_columns_and_rename_paths(self) -> None:
        status, _ = self.generate()
        self.assertEqual(status, 0)
        receipt = json.loads(self.receipt.read_text())
        self.assertEqual(receipt["worktree"]["uncommitted"]["git_status_porcelain_v1"],
                         [" M rust/main.rs", " M Cargo.toml"])
        self.receipt.unlink()
        self.args[self.args.index("--uncommitted") + 1] = "R  old name.rs -> new name.rs"
        status, _ = self.generate()
        self.assertEqual(status, 0)
        receipt = json.loads(self.receipt.read_text())
        self.assertEqual(receipt["worktree"]["uncommitted"]["git_status_porcelain_v1"],
                         ["R  old name.rs -> new name.rs"])

    def test_manifest_mismatch_is_recorded_not_claimed_as_current_release(self) -> None:
        status, _ = self.generate()
        self.assertEqual(status, 0)
        receipt = json.loads(self.receipt.read_text())
        self.assertTrue(receipt["source_inputs"]["source_manifest"]["matches_prepared_payload"])
        self.write_manifest({"rust/main.rs": "0" * 64})
        self.receipt.unlink()
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            status = main(self.args)
        self.assertEqual(status, 0)
        receipt = json.loads(self.receipt.read_text())
        self.assertFalse(receipt["source_inputs"]["source_manifest"]["matches_prepared_payload"])

    def test_receipt_validation_detects_schema_and_current_snapshot_drift(self) -> None:
        status, _ = self.generate()
        self.assertEqual(status, 0)
        receipt_path = self.receipt
        with mock.patch("scripts.check_iteration_state._source_fingerprint") as current, \
                mock.patch("scripts.check_iteration_state._toolchain") as toolchain:
            current.return_value = {"file_hashes": self.source_hashes()}
            toolchain.return_value = json.loads(receipt_path.read_text())["toolchain"]
            report = check_iteration_state.validate_worktree_receipt(receipt_path, self.root)
            self.assertTrue(report["consistent"])
            self.assertIs(report["source_changed"], False)
        original = json.loads(receipt_path.read_text())
        original["source_inputs"]["file_count"] = 99
        receipt_path.write_text(json.dumps(original))
        report = check_iteration_state.validate_worktree_receipt(receipt_path, self.root)
        self.assertIn("unsupported_schema", {item["code"] for item in report["findings"]})
        self.assertIs(report["release_authorized"], False)

    def test_receipt_validation_detects_changed_payload(self) -> None:
        status, _ = self.generate()
        self.assertEqual(status, 0)
        receipt = json.loads(self.receipt.read_text())
        changed = self.payload()
        changed["rust/main.rs"] = b"fn main() { changed(); }"
        with mock.patch("scripts.check_iteration_state._source_fingerprint") as current, \
                mock.patch("scripts.check_iteration_state._toolchain") as toolchain:
            current.return_value = {"file_hashes": {
                name: hashlib.sha256(data).hexdigest() for name, data in changed.items()}}
            toolchain.return_value = receipt["toolchain"]
            report = check_iteration_state.validate_worktree_receipt(self.receipt, self.root)
        self.assertTrue(report["source_changed"])
        self.assertFalse(report["consistent"])
        self.assertIn("stale_worktree_receipt", {item["code"] for item in report["findings"]})
