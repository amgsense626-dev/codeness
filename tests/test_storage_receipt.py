from __future__ import annotations

import contextlib
import copy
import io
import json
from pathlib import Path
import stat
import tempfile
from types import SimpleNamespace
import unittest
from unittest import mock

from scripts import check_storage_receipt as checker


ROOT = r"E:\claudex\test"
PATH_KEYS = ("CARGO_TARGET_DIR", "CARGO_BUILD_BUILD_DIR", "CARGO_HOME", "SCCACHE_DIR",
             "TEMP", "TMP", "TMPDIR")
FLOOR = 20 * 1024**3


def receipt() -> dict:
    return {"storage_environment": {
        "CARGO_TARGET_DIR": ROOT + r"\cargo-target-codeness",
        "CARGO_BUILD_BUILD_DIR": ROOT + r"\cargo-target-codeness",
        "CARGO_HOME": ROOT + r"\cargo-home", "CARGO_INCREMENTAL": "1",
        "SCCACHE_DIR": ROOT + r"\sccache", "TEMP": ROOT + r"\tmp",
        "TMP": ROOT + r"\tmp", "TMPDIR": ROOT + r"\tmp\opencode",
    }, "free_bytes_at_admission": FLOOR}


def path_with_units(total: int, *, emoji: bool) -> str:
    """Generate strings only; no path object or long filesystem entry is made."""
    remaining = total - len(ROOT)
    components = []
    while remaining > 201:
        components.append("🙂" * 100 if emoji else "a" * 200)
        remaining -= 201  # One separator plus 200 UTF-16 units.
    if remaining == 1:
        # Leave room for a nonempty final component, not a trailing separator.
        previous = components.pop()
        components.append(previous[:-1] + ("a" if emoji else ""))
        remaining += 1
    payload = remaining - 1
    components.append("🙂" * (payload // 2) + "a" * (payload % 2) if emoji else "a" * payload)
    return ROOT + "\\" + "\\".join(components)


class StorageReceiptTests(unittest.TestCase):
    def check(self, value: object) -> dict:
        before = copy.deepcopy(value)
        report = checker.validate_receipt(value)
        self.assertEqual(value, before, "pure validation must not change its input")
        self.assertIs(report["release_authorized"], False)
        self.assertIs(report["authenticated"], False)
        self.assertIs(report["filesystem_verified"], False)
        self.assertIs(report["self_reported"], True)
        self.assertEqual(report["consistent"], not report["findings"])
        return report

    def codes(self, value: object) -> set[str]:
        return {finding["code"] for finding in self.check(value)["findings"]}

    def assert_rejected_paths(self, values: list[str]) -> None:
        for path in values:
            for key in PATH_KEYS:
                with self.subTest(path=path, key=key):
                    value = receipt()
                    value["storage_environment"][key] = path
                    report = self.check(value)
                    self.assertEqual(report["findings"], [{
                        "code": "unsafe_storage_path", "field": "storage_environment." + key,
                        "detail": "expected an ordinary absolute child path below the fixed storage root",
                    }])

    def test_baseline_and_self_report_scope(self) -> None:
        report = self.check(receipt())
        self.assertTrue(report["consistent"])
        self.assertEqual(report["minimum_free_bytes"], FLOOR)
        self.assertEqual(report["storage_root"], ROOT)
        self.assertEqual(report["unchecked_fields"], [])
        self.assertTrue(any("junction" in text for text in report["limitations"]))
        self.assertTrue(any("locks" in text for text in report["limitations"]))
        self.assertTrue(any("mapped network drive" in text for text in report["limitations"]))

    def test_generated_normal_spellings_and_descendants(self) -> None:
        children = ("cache", "cache with spaces", "缓存\\编译", "tmp\\.private", "many.dots\\leaf")
        roots = (ROOT, ROOT.lower(), ROOT.upper(), "e:/claudex/test", "E:\\claudex\\.\\test")
        for root in roots:
            for separator in ("\\", "/", "\\\\", "//"):
                for child in children:
                    for trailing in ("", "\\", "/"):
                        path = root + separator + child + trailing
                        with self.subTest(path=path):
                            value = receipt()
                            for key in PATH_KEYS:
                                value["storage_environment"][key] = path
                            self.assertTrue(self.check(value)["consistent"])

    def test_target_equality_is_normalized_but_not_merely_contained(self) -> None:
        for path in ("e:/CLAUDEX/test/cargo-target-codeness/",
                     ROOT + r"\cargo-target-codeness\.",
                     ROOT + r"\\cargo-target-codeness"):
            with self.subTest(path=path):
                value = receipt()
                value["storage_environment"]["CARGO_BUILD_BUILD_DIR"] = path
                self.assertTrue(self.check(value)["consistent"])
        value["storage_environment"]["CARGO_BUILD_BUILD_DIR"] = ROOT + r"\other-target"
        self.assertEqual(self.codes(value), {"target_mismatch"})

    def test_generated_root_boundary_and_relative_counterexamples(self) -> None:
        variants = ["", "cache", "E:claudex\\test\\cache", r"\claudex\test\cache",
                    r"C:\claudex\test\cache", r"E:\claudex\cargo-target-codeness",
                    "https://invalid.example/claudex/test/cache"]
        for root in (ROOT, ROOT.lower(), ROOT.replace("\\", "/")):
            variants.extend((root, root + "\\", root + "/.", root + "\\..\\cache"))
            for suffix in ("ing", "-other", "_other", "2", " ", ".", "..", " . ", "\u00a0"):
                variants.append(root + suffix + r"\cache")
        self.assert_rejected_paths(variants)

    def test_generated_parent_components_are_unsupported_even_without_escape(self) -> None:
        variants = []
        for separator in ("\\", "/"):
            for middle in ("..", "tmp" + separator + "..", "tmp" + separator + ".." + separator + ".."):
                variants.append(ROOT + separator + middle + separator + "cache")
        self.assert_rejected_paths(variants)

    def test_generated_unc_device_and_verbatim_spellings(self) -> None:
        variants = [r"\\server\share\claudex\test\cache", "//server/share/claudex/test/cache",
                    r"\\?\UNC\server\share\cache", r"\??\E:\claudex\test\cache"]
        for prefix in ("\\\\?\\", "\\\\.\\", "//?/", "//./", "\\??\\", "\\\\??\\"):
            for tail in (ROOT + r"\cache", ROOT.replace("\\", "/") + "/cache"):
                variants.append(prefix + tail)
        self.assert_rejected_paths(variants)

    def test_generated_ads_and_ambiguous_components(self) -> None:
        variants = []
        for component in ("cache:stream", "cache::$DATA", "cache::$INDEX_ALLOCATION",
                          "cache.", "cache ", "cache..", "cache. . "):
            for tail in ("", r"\leaf"):
                variants.append(ROOT + "\\" + component + tail)
        for invalid in '<>:"|?*\x00\n\r\t\x1f\x7f':
            variants.append(ROOT + "\\ca" + invalid + "che\\leaf")
        self.assert_rejected_paths(variants)

    def test_generated_reserved_device_names_with_extensions(self) -> None:
        names = ["CON", "PRN", "AUX", "NUL", "CLOCK$", "CONIN$", "CONOUT$"]
        names.extend(prefix + digit for prefix in ("COM", "LPT") for digit in "123456789¹²³")
        variants = []
        for name in names:
            for suffix in ("", ".txt", " .txt"):
                variants.append(ROOT + "\\" + name.lower() + suffix + r"\leaf")
        self.assert_rejected_paths(variants)
        for name in ("COM0", "LPT0", "COM10", "LPT10", "CONsole", "NULled"):
            value = receipt()
            value["storage_environment"]["TEMP"] = ROOT + "\\" + name
            self.assertTrue(self.check(value)["consistent"], name)

    def test_generated_nonstring_paths_and_incremental_types(self) -> None:
        wrong_types = (None, True, False, 1, 0, 1.0, [], {}, ["path"])
        for key in PATH_KEYS:
            for other in wrong_types:
                with self.subTest(key=key, value=other):
                    value = receipt()
                    value["storage_environment"][key] = other
                    self.assertEqual(self.codes(value), {"unsafe_storage_path"})
        for other in (*wrong_types, "", "0", "true", "01", " 1", "1 ", "1\n", ROOT + r"\1"):
            with self.subTest(incremental=other):
                value = receipt()
                value["storage_environment"]["CARGO_INCREMENTAL"] = other
                self.assertEqual(self.codes(value), {"incremental_disabled"})

    def test_generated_utf16_total_length_boundaries_without_filesystem_access(self) -> None:
        for emoji in (False, True):
            for units in (32766, 32767, 32768):
                path = path_with_units(units, emoji=emoji)
                self.assertEqual(len(path.encode("utf-16-le")) // 2, units)
                self.assertTrue(all(len(part.encode("utf-16-le")) // 2 <= 255
                                    for part in path.split("\\")))
                for key in PATH_KEYS:
                    with self.subTest(emoji=emoji, units=units, key=key):
                        value = receipt()
                        value["storage_environment"][key] = path
                        if key in ("CARGO_TARGET_DIR", "CARGO_BUILD_BUILD_DIR"):
                            value["storage_environment"]["CARGO_TARGET_DIR"] = path
                            value["storage_environment"]["CARGO_BUILD_BUILD_DIR"] = path
                        with mock.patch("builtins.open", side_effect=AssertionError("open reached")), \
                                mock.patch("os.stat", side_effect=AssertionError("stat reached")), \
                                mock.patch("os.lstat", side_effect=AssertionError("lstat reached")):
                            self.assertEqual(self.codes(value), set() if units <= 32767
                                             else {"unsafe_storage_path"})

    def test_generated_ascii_and_emoji_component_boundaries(self) -> None:
        for component, accepted in (("a" * 254, True), ("a" * 255, True), ("a" * 256, False),
                                    ("🙂" * 127, True), ("🙂" * 127 + "a", True),
                                    ("🙂" * 128, False), ("🙂" * 128 + "a", False)):
            for suffix in ("", r"\leaf"):
                path = ROOT + "\\" + component + suffix
                for key in PATH_KEYS:
                    with self.subTest(units=len(component.encode("utf-16-le")) // 2,
                                      suffix=suffix, key=key):
                        value = receipt()
                        value["storage_environment"][key] = path
                        if key in ("CARGO_TARGET_DIR", "CARGO_BUILD_BUILD_DIR"):
                            value["storage_environment"]["CARGO_TARGET_DIR"] = path
                            value["storage_environment"]["CARGO_BUILD_BUILD_DIR"] = path
                        self.assertEqual(self.codes(value), set() if accepted else {"unsafe_storage_path"})

    def test_independent_164_component_emoji_counterexample_is_rejected(self) -> None:
        path = ROOT + "\\" + "\\".join(["🙂" * 100] * 164)
        self.assertEqual(len(path), 16579)
        self.assertEqual(len(path.encode("utf-16-le")) // 2, 32979)
        value = receipt()
        value["storage_environment"]["TEMP"] = path
        self.assertLess(len(json.dumps(value).encode("utf-8")), checker.MAX_RECEIPT_BYTES)
        self.assertEqual(self.codes(value), {"unsafe_storage_path"})

    def test_generated_surrogates_are_findings_not_encoding_exceptions(self) -> None:
        # Every surrogate scalar is rejected before normalization/encoding.
        for code in range(0xD800, 0xE000):
            value = receipt()
            value["storage_environment"]["TEMP"] = ROOT + "\\a" + chr(code) + "b"
            with self.subTest(code=hex(code)):
                self.assertEqual(self.codes(value), {"unsafe_storage_path"})
        self.assert_rejected_paths([ROOT + "\\" + surrogate for surrogate in (
            "\ud800", "\udbff", "\udc00", "\udfff", "\ud800\udc00", "\udfff\ud800")])

    def test_generated_integer_space_floor_boundaries(self) -> None:
        for free in (-(2**63), -1, 0, 1, FLOOR - 1024, FLOOR - 1, FLOOR, FLOOR + 1, 2**100):
            with self.subTest(free=free):
                value = receipt()
                value["free_bytes_at_admission"] = free
                self.assertEqual(self.codes(value), set() if free >= FLOOR else {"insufficient_free_space"})
        for free in (None, True, False, float(FLOOR), float("inf"), "21474836480", [], {}):
            with self.subTest(noninteger=free):
                value = receipt()
                value["free_bytes_at_admission"] = free
                self.assertEqual(self.codes(value), {"invalid_free_bytes"})

    def test_schema_requires_all_eight_keys_and_both_receipt_fields(self) -> None:
        for other in (None, True, [], "receipt", 1, {1: "wrong-key-type"}):
            with self.subTest(root=other):
                self.assertEqual(self.codes(other), {"unsupported_schema"})
        for key in ("storage_environment", "free_bytes_at_admission"):
            value = receipt()
            del value[key]
            self.assertEqual(self.codes(value), {"missing_field"})
        for key in (*PATH_KEYS, "CARGO_INCREMENTAL"):
            value = receipt()
            del value["storage_environment"][key]
            self.assertEqual(self.codes(value), {"unsupported_schema"})
        for other in (None, [], "environment", True, {"TEMP": ROOT + r"\tmp"}):
            value = receipt()
            value["storage_environment"] = other
            self.assertEqual(self.codes(value), {"unsupported_schema"})
        value = receipt()
        value["storage_environment"]["UNKNOWN_PATH"] = ROOT + r"\other"
        self.assertEqual(self.codes(value), {"unsupported_schema"})

    def test_validation_never_opens_queries_or_expands_recorded_paths(self) -> None:
        value = receipt()
        value.update(release_authorized=True, command=["never-run"],
                     source="https://invalid.example/do-not-fetch",
                     rust_input_hashes={r"C:\do-not-open.env": "unverified"})
        value["storage_environment"]["TEMP"] = ROOT + r"\%DO_NOT_EXPAND%\$HOME"
        with contextlib.ExitStack() as stack:
            for target in ("builtins.open", "io.open", "os.stat", "os.lstat", "os.scandir",
                           "os.listdir", "os.chdir", "os.getenv", "os.path.expandvars",
                           "socket.socket", "subprocess.Popen", "pathlib.Path.resolve"):
                stack.enter_context(mock.patch(target, side_effect=AssertionError(target + " reached")))
            report = self.check(value)
        self.assertTrue(report["consistent"])
        self.assertEqual(report["unchecked_fields"], ["command", "release_authorized", "rust_input_hashes", "source"])

    def test_reports_do_not_echo_arbitrary_environment_values(self) -> None:
        value = receipt()
        value["storage_environment"]["TEMP"] = "private-value-that-must-not-be-echoed"
        rendered = json.dumps(self.check(value))
        self.assertNotIn(value["storage_environment"]["TEMP"], rendered)


class StorageReceiptInputTests(unittest.TestCase):
    def setUp(self) -> None:
        # The authorized invocation supplies TEMP/TMP/TMPDIR under the test root.
        self.temp = tempfile.TemporaryDirectory(prefix="storage-receipt-")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.path = self.root / "explicit-receipt.json"

    def write(self, value: dict) -> None:
        self.path.write_text(json.dumps(value), encoding="utf-8")

    def test_cli_reads_only_selected_json_and_does_not_modify_it(self) -> None:
        self.write(receipt())
        before = self.path.read_bytes()
        original_open = Path.open
        opened = []

        def guarded_open(path: Path, *args, **kwargs):
            self.assertEqual(path, self.path)
            self.assertEqual(args, ("rb",))
            opened.append(path)
            return original_open(path, *args, **kwargs)

        output = io.StringIO()
        with mock.patch.object(Path, "open", new=guarded_open), contextlib.redirect_stdout(output):
            self.assertEqual(checker.main(["--receipt", str(self.path)]), 0)
        report = json.loads(output.getvalue())
        self.assertEqual(opened, [self.path])
        self.assertTrue(report["self_reported"])
        self.assertFalse(report["release_authorized"])
        self.assertEqual(self.path.read_bytes(), before)
        self.assertEqual(list(self.root.iterdir()), [self.path])
        value = receipt()
        value["free_bytes_at_admission"] = FLOOR - 1
        self.write(value)
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(checker.main(["--receipt", str(self.path)]), 1)

    def test_generated_duplicate_nonfinite_malformed_and_nonobject_json(self) -> None:
        raw_values = ["{", "[]", "null", "true", "1", '"text"',
                      '{"free_bytes_at_admission":1,"free_bytes_at_admission":2}',
                      '{"storage_environment":{"TEMP":"a","TEMP":"b"}}',
                      "[" * 1200 + "]" * 1200]
        for constant in ("NaN", "Infinity", "-Infinity", "1e9999", "-1e9999"):
            raw_values.append('{"free_bytes_at_admission":' + constant + "}")
        for raw in raw_values:
            with self.subTest(raw=raw[:100]):
                self.path.write_text(raw, encoding="utf-8")
                report = checker.check_receipt(self.path)
                self.assertFalse(report["consistent"])
                self.assertEqual({item["code"] for item in report["findings"]}, {"unsupported_schema"})
                self.assertFalse(report["release_authorized"])

    def test_bom_is_supported_but_invalid_encoding_and_oversize_are_rejected(self) -> None:
        self.path.write_bytes(b"\xef\xbb\xbf" + json.dumps(receipt()).encode("utf-8"))
        self.assertTrue(checker.check_receipt(self.path)["consistent"])
        for data, code in ((b"\xff", "unsupported_schema"),
                           (b" " * (checker.MAX_RECEIPT_BYTES + 1), "unreadable_receipt")):
            self.path.write_bytes(data)
            report = checker.check_receipt(self.path)
            self.assertEqual({item["code"] for item in report["findings"]}, {code})

    def test_escaped_lone_surrogates_in_json_return_findings_not_exceptions(self) -> None:
        for surrogate in ("\ud800", "\udbff", "\udc00", "\udfff", "\udfff\ud800"):
            value = receipt()
            value["storage_environment"]["TEMP"] = ROOT + "\\" + surrogate
            # Only this ordinary, short receipt filename is opened. The invalid
            # recorded value is JSON-escaped data, never a filesystem argument.
            self.write(value)
            report = checker.check_receipt(self.path)
            self.assertEqual({item["code"] for item in report["findings"]}, {"unsafe_storage_path"})
            self.assertFalse(report["release_authorized"])

    def test_missing_nonregular_and_linked_explicit_inputs_are_rejected(self) -> None:
        self.assertFalse(checker.check_receipt(self.path)["consistent"])
        self.assertFalse(checker.check_receipt(self.root)["consistent"])
        self.write(receipt())
        for info in (SimpleNamespace(st_mode=stat.S_IFLNK, st_file_attributes=0),
                     SimpleNamespace(st_mode=stat.S_IFDIR, st_file_attributes=0x400)):
            with self.subTest(info=info), mock.patch.object(Path, "lstat", return_value=info), \
                    mock.patch.object(Path, "open") as opened:
                report = checker.check_receipt(self.path)
                self.assertEqual({item["code"] for item in report["findings"]}, {"unreadable_receipt"})
                opened.assert_not_called()

    def test_explicit_unc_device_inputs_are_rejected_before_filesystem_queries(self) -> None:
        for spelling in (r"\\server\share\receipt.json", "//server/share/receipt.json",
                         r"\\?\E:\receipt.json", r"\\.\E:\receipt.json", r"\??\E:\receipt.json"):
            with self.subTest(path=spelling), contextlib.ExitStack() as stack:
                for method in ("absolute", "lstat", "open"):
                    stack.enter_context(mock.patch.object(Path, method,
                        side_effect=AssertionError(method + " reached")))
                report = checker.check_receipt(Path(spelling))
                self.assertEqual({item["code"] for item in report["findings"]}, {"unreadable_receipt"})


if __name__ == "__main__":
    unittest.main()
