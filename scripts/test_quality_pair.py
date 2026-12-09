#!/usr/bin/env python3
"""Offline unit and file-based CLI smoke tests; no model requests are made."""

import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch


MODULE_PATH = Path(__file__).with_name("quality_pair.py")
SPEC = importlib.util.spec_from_file_location("quality_pair", MODULE_PATH)
QUALITY = importlib.util.module_from_spec(SPEC)
assert SPEC.loader is not None
SPEC.loader.exec_module(QUALITY)


def digest(label):
    import hashlib

    return hashlib.sha256(label.encode()).hexdigest()


def run_record(*, candidate=False, kind="recorded_model_run"):
    return {
        "schema_version": 1,
        "run_id": "candidate-run" if candidate else "baseline-run",
        "provenance": {"kind": kind, "run_id": "candidate-prov" if candidate else "baseline-prov"},
        "metadata": {
            "model_deployment": "provider/model@deployment-v1",
            "api_format": "openai-chat",
            "prompt_sha256": digest("prompt"),
            "context_sha256": digest("context"),
            "tools_sha256": digest("tools"),
            "permissions_sha256": digest("permissions"),
            "effort": "high",
            "output_token_budget": 4096,
            "sampling": {"temperature": 0.2, "top_p": 1.0, "seed": 42},
        },
        "tasks": [
            {
                "id": "task-a",
                "acceptance": {
                    "command_sha256": digest("cargo test task-a"),
                    "exit_code": 0,
                    "duration_ms": 100.0 if not candidate else 120.0,
                    "tests_passed": 3,
                    "tests_total": 3,
                },
                "tool_errors": 0 if not candidate else 1,
                "model_errors": 0,
                "turns": 2,
                "output_tokens": 300,
            },
            {
                "id": "task-b",
                "acceptance": {
                    "command_sha256": digest("cargo test task-b"),
                    "exit_code": 1 if not candidate else 0,
                    "duration_ms": 200.0,
                },
                "tool_errors": 2 if not candidate else 0,
                "model_errors": 0,
                "turns": 4,
                "output_tokens": 500,
            },
        ],
    }


class QualityPairTests(unittest.TestCase):
    def test_run_validation_is_idempotent(self):
        record = run_record()
        normalized = QUALITY._validate_run(record)
        self.assertEqual(normalized["schema_version"], QUALITY.SCHEMA_VERSION)
        self.assertEqual(QUALITY._validate_run(normalized), normalized)

    def test_file_based_cli_writes_report_for_provider_default_sampling(self):
        with tempfile.TemporaryDirectory(dir=QUALITY.QUALITY_OUTPUT_ROOT) as temp_root:
            root = Path(temp_root)
            inputs = []
            for name, candidate in (("baseline", False), ("candidate", True)):
                record = run_record(candidate=candidate)
                record["metadata"]["sampling"] = {"temperature": None, "top_p": None, "seed": None}
                path = root / f"{name}.json"
                path.write_text(json.dumps(record), encoding="utf-8")
                inputs.append(path)
            output = root / "pair.json"
            result = subprocess.run(
                [sys.executable, str(MODULE_PATH), *(str(path) for path in inputs), "--report", str(output)],
                capture_output=True, text=True, timeout=10,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(result.stdout, "")
            report = json.loads(output.read_text(encoding="utf-8"))
            self.assertEqual(report["paired"]["both_accepted"], 1)
            self.assertEqual(report["paired"]["candidate_only"], 1)
            self.assertEqual(set(report["lock"]["provider_default_sampling"]), {"temperature", "top_p", "seed"})

    def test_pair_uses_acceptance_and_tool_metrics(self):
        report = QUALITY.compare_runs(run_record(), run_record(candidate=True))
        self.assertEqual(report["status"], "self_reported_pair")
        self.assertIn("self-reported", report["evidence"]["verification"])
        self.assertEqual(report["paired"]["both_accepted"], 1)
        self.assertEqual(report["paired"]["baseline_only"], 0)
        self.assertEqual(report["paired"]["candidate_only"], 1)
        self.assertEqual(report["paired"]["mean_duration_delta_ms"], 10.0)
        self.assertEqual(report["paired"]["median_duration_delta_ms"], 10.0)
        self.assertEqual(report["baseline"]["tool_errors"], 2)
        self.assertEqual(report["candidate"]["tool_errors"], 1)
        self.assertEqual(report["paired"]["tool_error_delta"], -1)
        self.assertNotIn("task-a", json.dumps(report))
        self.assertNotIn("run_ids", report)

    def test_missing_lock_fails_closed(self):
        record = run_record()
        del record["metadata"]["prompt_sha256"]
        with self.assertRaises(QUALITY.QualityInputError):
            QUALITY.compare_runs(record, run_record(candidate=True))

    def test_mismatched_sampling_fails_closed(self):
        candidate = run_record(candidate=True)
        candidate["metadata"]["sampling"]["seed"] = 43
        with self.assertRaises(QUALITY.QualityInputError):
            QUALITY.compare_runs(run_record(), candidate)

    def test_omitted_wire_sampling_matches_only_explicit_null_and_is_reported(self):
        baseline = run_record()
        candidate = run_record(candidate=True)
        for record in (baseline, candidate):
            record["metadata"]["sampling"] = {"temperature": None, "top_p": None, "seed": None}
        report = QUALITY.compare_runs(baseline, candidate)
        self.assertTrue(report["lock"]["matched"])
        self.assertEqual(set(report["lock"]["provider_default_sampling"]), {"temperature", "top_p", "seed"})
        self.assertIsNone(report["lock"]["sampling"]["temperature"])
        markdown = QUALITY.render_markdown(report)
        self.assertIn("temperature=provider default (omitted)", markdown)
        self.assertIn("top_p=provider default (omitted)", markdown)
        for field in ("temperature", "top_p"):
            with self.subTest(field=field):
                candidate["metadata"]["sampling"][field] = 1
                with self.assertRaises(QUALITY.QualityInputError):
                    QUALITY.compare_runs(baseline, candidate)
                candidate["metadata"]["sampling"][field] = None

    def test_null_sampling_still_requires_every_explicit_field(self):
        for missing in ("temperature", "top_p", "seed"):
            record = run_record()
            record["metadata"]["sampling"] = {"temperature": None, "top_p": None, "seed": None}
            del record["metadata"]["sampling"][missing]
            with self.subTest(missing=missing), self.assertRaises(QUALITY.QualityInputError):
                QUALITY.compare_runs(record, run_record(candidate=True))

    def test_numeric_sampling_keeps_finite_range_and_boolean_validation(self):
        for field, values in (("temperature", [True, "1", -0.1, 2.1, float("nan"), float("inf")]),
                              ("top_p", [False, "1", -0.1, 1.1, float("nan"), float("inf")])):
            for value in values:
                record = run_record()
                record["metadata"]["sampling"][field] = value
                with self.subTest(field=field, value=value), self.assertRaises(QUALITY.QualityInputError):
                    QUALITY.compare_runs(record, run_record(candidate=True))

    def test_code_revision_can_differ_when_request_lock_matches(self):
        baseline = run_record()
        candidate = run_record(candidate=True)
        baseline["metadata"]["commit"] = "before"
        candidate["metadata"]["commit"] = "after"
        report = QUALITY.compare_runs(baseline, candidate)
        self.assertTrue(report["lock"]["matched"])

    def test_raw_prompt_and_command_fields_are_rejected(self):
        record = run_record()
        record["metadata"]["prompt"] = "private prompt"
        with self.assertRaises(QUALITY.QualityInputError):
            QUALITY.compare_runs(record, run_record(candidate=True))
        record = run_record()
        record["tasks"][0]["acceptance"]["command"] = "cargo test"
        with self.assertRaises(QUALITY.QualityInputError):
            QUALITY.compare_runs(record, run_record(candidate=True))

    def test_simulated_provenance_is_rejected(self):
        with self.assertRaises(QUALITY.QualityInputError):
            QUALITY.compare_runs(
                run_record(kind="fixture"), run_record(candidate=True, kind="fixture")
            )

    def test_same_provenance_run_cannot_be_paired_with_itself(self):
        baseline = run_record()
        candidate = run_record(candidate=True)
        candidate["provenance"]["run_id"] = baseline["provenance"]["run_id"]
        with self.assertRaises(QUALITY.QualityInputError):
            QUALITY.compare_runs(baseline, candidate)

    def test_test_counts_must_be_reported_as_a_pair(self):
        record = run_record()
        del record["tasks"][0]["acceptance"]["tests_total"]
        with self.assertRaises(QUALITY.QualityInputError):
            QUALITY.compare_runs(record, run_record(candidate=True))

    def test_nested_input_and_duplicate_json_keys_are_rejected(self):
        nested = run_record()
        cursor = nested
        for index in range(QUALITY.MAX_JSON_DEPTH + 2):
            cursor["nested"] = {}
            cursor = cursor["nested"]
        with self.assertRaises(QUALITY.QualityInputError):
            QUALITY.compare_runs(nested, run_record(candidate=True))
        with self.assertRaises(QUALITY.QualityInputError):
            QUALITY._unique_keys([("run_id", "a"), ("run_id", "b")])

    def test_report_write_is_rooted_and_markdown_has_no_inputs(self):
        report = QUALITY.compare_runs(run_record(), run_record(candidate=True))
        markdown = QUALITY.render_markdown(report)
        self.assertIn("Acceptance rate", markdown)
        self.assertIn("self-reported", markdown)
        self.assertNotIn("private", markdown.casefold())
        with tempfile.TemporaryDirectory(dir=QUALITY.QUALITY_OUTPUT_ROOT) as temp_root:
            output = Path(temp_root) / "pair.json"
            QUALITY._write_report(output, json.dumps(report))
            self.assertTrue(output.exists())
            with self.assertRaises(QUALITY.QualityInputError):
                QUALITY._write_report(QUALITY.QUALITY_OUTPUT_ROOT.parent / "escape.json", "{}")
            with patch.object(
                os, "environ", dict(os.environ, CODENESS_QUALITY_ROOT=temp_root)
            ):
                with self.assertRaises(QUALITY.QualityInputError):
                    QUALITY._write_report(Path(r"C:\quality-root-override\pair.json"), "{}")


if __name__ == "__main__":
    unittest.main()
