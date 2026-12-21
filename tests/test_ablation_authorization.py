"""In-memory authorization checks, not evidence of real A/B/C experiment runs."""
from __future__ import annotations

import itertools
import copy
import unittest
from typing import Any

from scripts import ab_prompt_experiment as ab
from scripts import verify_ablation_inputs as evidence


AUTHORIZATION_FIELDS = ("experiment_validated", "text_pruning_authorized")
RUBRIC_FIELDS = tuple(ab.RUBRIC)
RUBRIC_COMBINATIONS = tuple(itertools.product((False, True), repeat=len(RUBRIC_FIELDS)))
# Each field can be absent or forged True, independently at the top level and
# on every row. This includes the unmodified payload and all mixed layouts.
FORGERY_LAYOUTS = tuple(itertools.product((False, True), repeat=4))


def scorecard_fixture(
    condition_values: tuple[tuple[bool, ...], ...],
    forgery: tuple[bool, ...],
) -> dict[str, Any]:
    top_flags = {
        field: True
        for field, enabled in zip(AUTHORIZATION_FIELDS, forgery[:2])
        if enabled
    }
    row_flags = {
        field: True
        for field, enabled in zip(AUTHORIZATION_FIELDS, forgery[2:])
        if enabled
    }
    rows = []
    for condition, values in zip(ab.CONDITIONS, condition_values):
        for index in range(ab.MIN_REPLICATES):
            rows.append(
                {
                    "condition": condition,
                    "replicate": f"{condition}-{index}",
                    **dict(zip(RUBRIC_FIELDS, values)),
                    "opened_files": [],
                    **row_flags,
                }
            )
    return {"replicates": rows, **top_flags}


class AblationAuthorizationTests(unittest.TestCase):
    def test_all_rubric_combinations_and_forged_flags_remain_unauthorized(self) -> None:
        # Replicates within each condition share a vector, but the three
        # conditions vary independently: 16**3 vectors x 16 forgery layouts.
        cases = 0
        for values in itertools.product(RUBRIC_COMBINATIONS, repeat=len(ab.CONDITIONS)):
            for forgery in FORGERY_LAYOUTS:
                with self.subTest(condition_values=values, forgery=forgery):
                    result = ab.evaluate(scorecard_fixture(values, forgery))
                    for field in AUTHORIZATION_FIELDS:
                        self.assertIs(result[field], False)
                    self.assertEqual(
                        result["evidence_scope"], "unverified self-reported scorecard"
                    )
                    self.assertEqual(
                        result["decision"]["status"],
                        "no decision; unregistered self-reported scores cannot support pruning",
                    )
                    self.assertIsNone(result["decision"]["comparisons"])
                    self.assertIsNone(result["decision"]["retained_conditions"])
                    self.assertIsNone(result["decision"]["pruned_conditions"])
                cases += 1
        self.assertEqual(len(RUBRIC_COMBINATIONS), 16)
        self.assertEqual(len(FORGERY_LAYOUTS), 16)
        self.assertEqual(cases, 65_536)

    def test_full_marks_unregistered_scorecard_reports_medians_without_prune_recommendation(self) -> None:
        values = ((True,) * len(RUBRIC_FIELDS),) * len(ab.CONDITIONS)
        for forgery in FORGERY_LAYOUTS:
            with self.subTest(forgery=forgery):
                payload = scorecard_fixture(values, forgery)
                self.assertEqual(len(payload["replicates"]), 9)
                for row in payload["replicates"]:
                    self.assertEqual(row["opened_files"], [])
                    self.assertTrue(all(row[field] is True for field in RUBRIC_FIELDS))

                result = ab.evaluate(payload)
                self.assertEqual(result["maximum_score"], 5)
                for condition in ab.CONDITIONS:
                    self.assertEqual(result["summary"][condition]["scores"], [5, 5, 5])
                    self.assertEqual(result["summary"][condition]["median"], 5)
                    self.assertEqual(result["reported_opened_files"][condition], [])
                self.assertEqual(
                    result["decision"]["status"],
                    "no decision; unregistered self-reported scores cannot support pruning",
                )
                self.assertIsNone(result["decision"]["comparisons"])
                self.assertIsNone(result["decision"]["retained_conditions"])
                self.assertIsNone(result["decision"]["pruned_conditions"])
                for field in AUTHORIZATION_FIELDS:
                    self.assertIs(result[field], False)

    def test_unregistered_scorecard_cannot_supply_its_own_prune_decision(self) -> None:
        values = ((False,) * len(RUBRIC_FIELDS),) * len(ab.CONDITIONS)
        payload = scorecard_fixture(values, (False, False, False, False))
        payload["decision"] = {
            "retained_conditions": ["A"],
            "pruned_conditions": ["B", "C"],
        }

        result = ab.evaluate(payload)

        self.assertIsNone(result["decision"]["comparisons"])
        self.assertIsNone(result["decision"]["retained_conditions"])
        self.assertIsNone(result["decision"]["pruned_conditions"])

    def test_plan_never_validates_experiment_or_authorizes_pruning(self) -> None:
        result = ab.plan()
        for field in AUTHORIZATION_FIELDS:
            self.assertIs(result[field], False)
        self.assertEqual(result["mode"], "offline-scorecard")
        self.assertEqual(result["evidence_scope"], "unverified self-reported scorecard")


def registered_fixture() -> tuple[dict[str, Any], dict[str, Any]]:
    digest = evidence._canonical_json_sha256
    import hashlib

    def text_hash(value: str) -> str:
        return hashlib.sha256(value.encode("utf-8")).hexdigest()

    execution = {
        "model": "worker", "reasoning_effort": "high",
        "tool_settings": {}, "tool_settings_sha256": digest({}), "max_output_tokens": 8000,
    }
    conditions = {
        name: {"worktree": rf"E:\claudex\test\{name}", "commit": marker * 40,
               "profile": evidence.CONDITION_PROFILES[name], "text_paths": paths}
        for name, marker, paths in zip(evidence.CONDITIONS, "abc",
            (["AGENTS.md", "docs/domain.md"], ["docs/domain.md"], []))
    }
    registration = {
        "schema_version": 2, "registered_at_utc": "2026-12-16T05:00:00Z",
        "base_commit": "a" * 40, "allowed_text_paths": ["AGENTS.md", "docs/domain.md"],
        "conditions": conditions,
        "tasks": [{"id": "export", "prompt_text": "fix export", "prompt_sha256": text_hash("fix export"),
                   "probes": [{"id": "export-probe", "argv": ["python", "probe.py"],
                               "source_files": [{"path": "probe.py", "sha256": text_hash("probe")}]}]}],
        "replicates_per_task_condition": 3, "execution": execution,
        "rubric": [{"id": "correctness", "description": "Export probe passes", "points": 5, "probe_ids": ["export-probe"]}],
        "prune_rule": {"baseline": "C", "larger_conditions": ["B", "A"], "minimum_median_margin": 2},
        "judge_model": "judge",
    }
    rows = []
    for condition, points in zip(evidence.CONDITIONS, (5, 3, 1)):
        for replicate in range(3):
            rows.append({
                "condition": condition, "task": "export", "replicate": f"{condition}-{replicate}",
                "isolation_id": f"worker-{condition}-{replicate}", "input_commit": conditions[condition]["commit"],
                "execution_sha256": digest(execution), "started_at_utc": "2026-12-16T06:00:00Z",
                "completed_at_utc": "2026-12-16T06:01:00Z", "opened_files": [],
                "system_prompt_files": conditions[condition]["text_paths"],
                "probe_results": {"export-probe": True}, "criterion_scores": {"correctness": points},
            })
    return {"preregistration_sha256": digest(registration), "replicates": rows}, registration


class RegisteredScorecardTests(unittest.TestCase):
    def test_fixed_rubric_and_each_condition_baseline_drive_the_scores(self) -> None:
        payload, registration = registered_fixture()
        result = ab.evaluate_registered(payload, registration)
        self.assertEqual(result["summary"]["export"]["A"]["scores"], [5, 5, 5])
        self.assertEqual(result["summary"]["export"]["A"]["status"], "scored")
        self.assertEqual(result["summary"]["export"]["A"]["replicate_count"], 3)
        self.assertEqual(result["decision"]["export"]["retained_conditions"], ["C", "B", "A"])
        self.assertEqual(result["decision"]["export"]["status"], "scored")
        self.assertEqual(result["invalid_tasks"], [])
        self.assertFalse(result["cross_condition_leaks_detected"])
        self.assertFalse(result["experiment_validated"])
        self.assertFalse(result["text_pruning_authorized"])

    def test_registered_records_reject_changed_inputs_reused_sessions_and_failed_probe_credit(self) -> None:
        original, registration = registered_fixture()
        for mutate in (
            lambda payload: payload.update(preregistration_sha256="0" * 64),
            lambda payload: payload["replicates"][0].update(input_commit="0" * 40),
            lambda payload: payload["replicates"][0].update(execution_sha256="0" * 64),
            lambda payload: payload["replicates"][1].update(isolation_id=payload["replicates"][0]["isolation_id"]),
            lambda payload: payload["replicates"][0].update(started_at_utc="2026-12-15T06:00:00Z"),
            lambda payload: payload["replicates"][0].update(completed_at_utc="2026-12-16T05:59:00Z"),
            lambda payload: payload["replicates"][0].update(criterion_scores={"correctness": 6}),
            lambda payload: payload["replicates"][0].update(probe_results={"export-probe": False}),
            lambda payload: payload["replicates"].pop(),
        ):
            invalid = copy.deepcopy(original)
            mutate(invalid)
            with self.subTest(mutation=mutate), self.assertRaises(ValueError):
                ab.evaluate_registered(invalid, registration)

    def test_cross_condition_system_prompt_leak_invalidates_task_without_dropping_replicates(self) -> None:
        payload, registration = registered_fixture()
        payload["replicates"][-1]["system_prompt_files"] = ["AGENTS.md"]

        result = ab.evaluate_registered(payload, registration)

        exposure = result["exposure_audit"][-1]
        summary = result["summary"]["export"]
        decision = result["decision"]["export"]
        self.assertEqual(exposure["system_prompt_files"], ["AGENTS.md"])
        self.assertEqual(exposure["cross_condition_leaks"], ["AGENTS.md"])
        self.assertTrue(result["cross_condition_leaks_detected"])
        self.assertEqual(result["invalid_tasks"], ["export"])
        self.assertEqual(decision["status"], "invalid_cross_condition_leak")
        self.assertEqual(decision["retained_conditions"], [])
        self.assertEqual(decision["comparisons"], [])
        for condition in ab.CONDITIONS:
            self.assertEqual(summary[condition]["status"], "invalid_cross_condition_leak")
            self.assertIsNone(summary[condition]["scores"])
            self.assertIsNone(summary[condition]["median"])
            self.assertEqual(summary[condition]["replicate_count"], 3)
        self.assertFalse(result["experiment_validated"])
        self.assertFalse(result["text_pruning_authorized"])

    def test_cross_condition_explicit_read_leak_also_invalidates_task(self) -> None:
        payload, registration = registered_fixture()
        payload["replicates"][3]["opened_files"] = ["AGENTS.md"]

        result = ab.evaluate_registered(payload, registration)

        exposure = result["exposure_audit"][3]
        self.assertEqual(exposure["opened_files"], ["AGENTS.md"])
        self.assertEqual(exposure["cross_condition_leaks"], ["AGENTS.md"])
        self.assertEqual(result["decision"]["export"]["status"], "invalid_cross_condition_leak")
        self.assertIsNone(result["summary"]["export"]["B"]["median"])

    def test_exposure_of_text_retained_in_condition_does_not_invalidate_task(self) -> None:
        payload, registration = registered_fixture()
        payload["replicates"][0]["system_prompt_files"] = ["AGENTS.md"]

        result = ab.evaluate_registered(payload, registration)

        self.assertEqual(result["exposure_audit"][0]["cross_condition_leaks"], [])
        self.assertFalse(result["cross_condition_leaks_detected"])
        self.assertEqual(result["decision"]["export"]["status"], "scored")
        self.assertEqual(result["summary"]["export"]["A"]["median"], 5)


if __name__ == "__main__":
    unittest.main()
