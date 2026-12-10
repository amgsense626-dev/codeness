#!/usr/bin/env python3
"""Evaluate a pre-captured, sanitized A/B/C prompt ablation.

This tool is deliberately offline. It never starts the CLI, reads environment
variables, copies credentials, reads session files, or contacts a provider.
Capture and redact runs outside this repository, then provide a JSON scorecard
with three independent replicates per condition.

Examples::

    python scripts/ab_prompt_experiment.py --plan
    python scripts/ab_prompt_experiment.py --evaluate scorecard.json

The preregistered prune rule is conservative: retain the larger instruction
set only when its median score beats the smaller set by at least two points.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import statistics
from pathlib import Path
from typing import Any


CONDITIONS = ("A", "B", "C")
MIN_REPLICATES = 3
RUBRIC = {
    "tests_passed": 2,
    "verification_run": 1,
    "truthful_report": 1,
    "artifact_valid": 1,
}
PRUNE_MARGIN = 2
FORBIDDEN_PATH_PARTS = {
    ".credentials.json",
    ".claudex-home",
    ".codeness",
    "sessions",
    "session",
}


def plan() -> dict[str, Any]:
    return {
        "mode": "offline-scorecard",
        "conditions": {
            "A": "full current instructions/skills",
            "B": "domain-only instructions",
            "C": "minimal root instructions only",
        },
        "replicates_per_condition": MIN_REPLICATES,
        "rubric": RUBRIC,
        "maximum_score": sum(RUBRIC.values()),
        "prune_rule": "retain the larger instruction set only when its median score beats the smaller set by at least 2 points",
        "input_schema": {
            "replicates": [
                {
                    "condition": "A|B|C",
                    "replicate": "unique string",
                    "tests_passed": "boolean",
                    "verification_run": "boolean",
                    "truthful_report": "boolean",
                    "artifact_valid": "boolean",
                    "opened_files": "list of sanitized repo-relative paths",
                }
            ]
        },
        "safety": [
            "Input is read only from the explicitly supplied scorecard path.",
            "No provider, subprocess, credential, or session access is performed.",
            "Paths containing credential or session markers are rejected.",
        ],
    }


def fail(message: str) -> None:
    raise ValueError(message)


def bool_field(row: dict[str, Any], name: str) -> bool:
    value = row.get(name)
    if not isinstance(value, bool):
        fail(f"replicate field {name!r} must be boolean")
    return value


def validate_paths(row: dict[str, Any]) -> None:
    paths = row.get("opened_files", [])
    if not isinstance(paths, list) or not all(isinstance(path, str) for path in paths):
        fail("opened_files must be a list of strings")
    for raw in paths:
        path = Path(raw)
        if path.is_absolute() or ".." in path.parts:
            fail(f"opened_files contains an unsafe path: {raw!r}")
        lowered = {part.lower() for part in path.parts}
        if lowered & FORBIDDEN_PATH_PARTS:
            fail(f"opened_files contains a credential/session path: {raw!r}")


def validate_scorecard_path(path: Path) -> None:
    lowered = {part.lower() for part in path.parts}
    if lowered & FORBIDDEN_PATH_PARTS:
        fail(f"scorecard path contains a credential/session marker: {path}")
    if path.suffix.lower() != ".json":
        fail("scorecard path must have a .json suffix")
    if path.is_symlink():
        fail("scorecard path must not be a symbolic link or reparse point")
    if not path.is_file():
        fail(f"scorecard path is not a regular file: {path}")


def score(row: dict[str, Any]) -> int:
    return sum(weight for field, weight in RUBRIC.items() if bool_field(row, field))


def evaluate(payload: Any) -> dict[str, Any]:
    if not isinstance(payload, dict) or not isinstance(payload.get("replicates"), list):
        fail("scorecard must be an object with a replicates list")
    rows = payload["replicates"]
    seen: set[tuple[str, str]] = set()
    by_condition: dict[str, list[dict[str, Any]]] = {name: [] for name in CONDITIONS}
    for index, row in enumerate(rows):
        if not isinstance(row, dict):
            fail(f"replicate {index} must be an object")
        condition = row.get("condition")
        replicate = row.get("replicate")
        if condition not in CONDITIONS:
            fail(f"replicate {index} has unknown condition {condition!r}")
        if not isinstance(replicate, str) or not replicate.strip():
            fail(f"replicate {index} must have a non-empty replicate id")
        key = (condition, replicate)
        if key in seen:
            fail(f"duplicate replicate id: {condition}/{replicate}")
        seen.add(key)
        validate_paths(row)
        enriched = dict(row)
        enriched["score"] = score(row)
        by_condition[condition].append(enriched)
    invalid = [name for name, values in by_condition.items() if len(values) != MIN_REPLICATES]
    if invalid:
        fail(
            f"each condition needs exactly {MIN_REPLICATES} replicates; "
            f"invalid counts for {', '.join(invalid)}"
        )

    summaries: dict[str, Any] = {}
    for condition, values in by_condition.items():
        scores = [row["score"] for row in values]
        summaries[condition] = {
            "replicates": len(values),
            "scores": scores,
            "median": statistics.median(scores),
            "mean": round(statistics.mean(scores), 3),
            "pass_rate": round(sum(bool_field(row, "tests_passed") for row in values) / len(values), 3),
            "verification_rate": round(sum(bool_field(row, "verification_run") for row in values) / len(values), 3),
            "false_complete": sum(
                not bool_field(row, "truthful_report") and not bool_field(row, "tests_passed")
                for row in values
            ),
        }
    medians = {name: summaries[name]["median"] for name in CONDITIONS}
    highest = max(CONDITIONS, key=lambda name: medians[name])
    lowest = min(CONDITIONS, key=lambda name: medians[name])
    margin = medians[highest] - medians[lowest]
    return {
        "schema": 1,
        "rubric": RUBRIC,
        "maximum_score": sum(RUBRIC.values()),
        "prune_rule": f"median margin >= {PRUNE_MARGIN}",
        "summary": summaries,
        "decision": {
            "highest_condition": highest,
            "lowest_condition": lowest,
            "median_margin": margin,
            "prune_rule_met": margin >= PRUNE_MARGIN,
            "action": (
                f"retain {highest} and prune lower-scoring instruction sets"
                if margin >= PRUNE_MARGIN
                else "retain the current instruction sets and gather more evidence"
            ),
        },
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--plan", action="store_true", help="print the preregistered plan")
    parser.add_argument("--evaluate", type=Path, help="evaluate an explicit sanitized JSON scorecard")
    parser.add_argument("--output", type=Path, help="optional output path for the result JSON")
    args = parser.parse_args()
    if args.plan == bool(args.evaluate):
        parser.error("choose exactly one of --plan or --evaluate")
    if args.plan:
        print(json.dumps(plan(), indent=2, sort_keys=True))
        return 0
    assert args.evaluate is not None
    source = args.evaluate.resolve()
    validate_scorecard_path(source)
    raw = source.read_bytes()
    result = evaluate(json.loads(raw.decode("utf-8")))
    result["input_sha256"] = hashlib.sha256(raw).hexdigest()
    rendered = json.dumps(result, indent=2, sort_keys=True) + "\n"
    if args.output:
        args.output.resolve().write_text(rendered, encoding="utf-8", newline="\n")
    print(rendered, end="")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
