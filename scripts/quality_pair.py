#!/usr/bin/env python3
"""Compare two completed Agent coding-task runs without executing commands.

The inputs are deliberately sanitized run records.  They must contain an
explicit lock for deployment, API format, prompt/context/tool/permission
digests, effort, output budget, and sampling.  Each task contains only an
acceptance command digest, its exit code and measured counters; this tool never
executes an acceptance command, a manifest, or a model request. Explicit null
temperature/top_p values mean those fields were omitted on the provider wire;
they preserve provider defaults rather than inventing fixed sampling values.

Example::

    python scripts/quality_pair.py baseline.json candidate.json \
        --report E:\\claudex\\quality-results\\pair.json

The report contains paired pass/fail and timing/error aggregates only.  It does
not copy prompts, contexts, commands, keys, tokens, or task identifiers.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import re
import statistics
import sys
from pathlib import Path
from typing import Any, Mapping, NoReturn


SCHEMA_VERSION = 1
QUALITY_OUTPUT_ROOT = Path(r"E:\claudex").resolve()
MAX_JSON_DEPTH = 64
LOCK_FIELDS = (
    "model_deployment",
    "api_format",
    "prompt_sha256",
    "context_sha256",
    "tools_sha256",
    "permissions_sha256",
    "effort",
    "output_token_budget",
    "sampling",
)
OPTIONAL_METADATA_FIELDS = frozenset({"cli_version", "commit"})
PROVENANCE_KINDS = frozenset({"live_model_run", "recorded_model_run"})
DIGEST_RE = re.compile(r"^[0-9a-fA-F]{64}$")
SAFE_TEXT_RE = re.compile(r"^[^\x00-\x1f\x7f]+$")
FORBIDDEN_KEYS = frozenset(
    {
        "api_key",
        "apikey",
        "access_token",
        "authorization",
        "command",
        "command_text",
        "context",
        "context_text",
        "password",
        "private_prompt",
        "prompt",
        "prompt_text",
        "secret",
        "token",
    }
)


class QualityInputError(ValueError):
    """Raised when a run record is incomplete or contains unsafe data."""


def _fail(message: str) -> NoReturn:
    raise QualityInputError(message)


def _check_keys(value: Any, location: str = "root", depth: int = 0) -> None:
    """Reject obvious secret/raw-content fields before schema processing."""

    if depth > MAX_JSON_DEPTH:
        _fail("run record exceeds the maximum nesting depth")
    if isinstance(value, Mapping):
        for key, child in value.items():
            if not isinstance(key, str):
                _fail(f"{location} contains a non-string key")
            normalized = key.casefold().replace("-", "_")
            if normalized in FORBIDDEN_KEYS:
                _fail(f"{location} contains forbidden field {key!r}")
            _check_keys(child, f"{location}.{key}", depth + 1)
    elif isinstance(value, list):
        for index, child in enumerate(value):
            _check_keys(child, f"{location}[{index}]", depth + 1)


def _object(value: Any, location: str) -> dict[str, Any]:
    if not isinstance(value, dict):
        _fail(f"{location} must be an object")
    return value


def _exact_keys(value: Mapping[str, Any], allowed: set[str], location: str) -> None:
    unknown = sorted(set(value) - allowed)
    if unknown:
        _fail(f"{location} has unsupported fields")


def _text(value: Any, location: str, *, max_length: int = 256) -> str:
    if not isinstance(value, str) or not value or len(value) > max_length:
        _fail(f"{location} must be a short non-empty string")
    if SAFE_TEXT_RE.fullmatch(value) is None:
        _fail(f"{location} contains control characters")
    return value


def _nonnegative_int(value: Any, location: str) -> int:
    if isinstance(value, bool) or not isinstance(value, int) or value < 0:
        _fail(f"{location} must be a non-negative integer")
    return value


def _finite_number(value: Any, location: str, *, minimum: float, maximum: float) -> float:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        _fail(f"{location} must be a number")
    number = float(value)
    if not math.isfinite(number) or number < minimum or number > maximum:
        _fail(f"{location} is outside its allowed range")
    return number


def _digest(value: Any, location: str) -> str:
    if not isinstance(value, str) or DIGEST_RE.fullmatch(value) is None:
        _fail(f"{location} must be a SHA-256 hex digest")
    return value.casefold()


def _validate_sampling(value: Any) -> dict[str, Any]:
    sampling = _object(value, "metadata.sampling")
    _exact_keys(sampling, {"temperature", "top_p", "seed"}, "metadata.sampling")
    if set(sampling) != {"temperature", "top_p", "seed"}:
        _fail("metadata.sampling must explicitly lock temperature, top_p, and seed")
    temperature = None if sampling["temperature"] is None else _finite_number(
        sampling["temperature"], "metadata.sampling.temperature", minimum=0, maximum=2
    )
    top_p = None if sampling["top_p"] is None else _finite_number(
        sampling["top_p"], "metadata.sampling.top_p", minimum=0, maximum=1
    )
    seed = sampling["seed"]
    if seed is not None and (isinstance(seed, bool) or not isinstance(seed, int)):
        _fail("metadata.sampling.seed must be an integer or null")
    return {"temperature": temperature, "top_p": top_p, "seed": seed}


def _validate_metadata(value: Any) -> dict[str, Any]:
    metadata = _object(value, "metadata")
    _exact_keys(metadata, set(LOCK_FIELDS) | OPTIONAL_METADATA_FIELDS, "metadata")
    missing = [field for field in LOCK_FIELDS if field not in metadata]
    if missing:
        _fail("metadata is missing required lock fields")
    deployment = _text(metadata["model_deployment"], "metadata.model_deployment")
    lowered_deployment = deployment.casefold()
    if "://" in deployment or any(marker in lowered_deployment for marker in ("api_key", "token=", "secret=")):
        _fail("metadata.model_deployment must not contain a URL or credential")
    api_format = _text(metadata["api_format"], "metadata.api_format", max_length=64)
    effort = _text(metadata["effort"], "metadata.effort", max_length=64)
    output_budget = metadata["output_token_budget"]
    if isinstance(output_budget, bool) or not isinstance(output_budget, int) or output_budget <= 0:
        _fail("metadata.output_token_budget must be a positive integer")
    result: dict[str, Any] = {
        "model_deployment": deployment,
        "api_format": api_format,
        "prompt_sha256": _digest(metadata["prompt_sha256"], "metadata.prompt_sha256"),
        "context_sha256": _digest(metadata["context_sha256"], "metadata.context_sha256"),
        "tools_sha256": _digest(metadata["tools_sha256"], "metadata.tools_sha256"),
        "permissions_sha256": _digest(
            metadata["permissions_sha256"], "metadata.permissions_sha256"
        ),
        "effort": effort,
        "output_token_budget": output_budget,
        "sampling": _validate_sampling(metadata["sampling"]),
    }
    for field in OPTIONAL_METADATA_FIELDS:
        if field in metadata:
            result[field] = _text(metadata[field], f"metadata.{field}", max_length=160)
    return result


def _validate_task(value: Any, index: int) -> dict[str, Any]:
    location = f"tasks[{index}]"
    task = _object(value, location)
    allowed = {"id", "acceptance", "tool_errors", "model_errors", "turns", "output_tokens"}
    _exact_keys(task, allowed, location)
    for field in ("id", "acceptance", "tool_errors", "model_errors", "turns", "output_tokens"):
        if field not in task:
            _fail(f"{location} is missing {field}")
    task_id = _text(task["id"], f"{location}.id", max_length=128)
    acceptance = _object(task["acceptance"], f"{location}.acceptance")
    _exact_keys(
        acceptance,
        {"command_sha256", "exit_code", "duration_ms", "tests_passed", "tests_total"},
        f"{location}.acceptance",
    )
    for field in ("command_sha256", "exit_code", "duration_ms"):
        if field not in acceptance:
            _fail(f"{location}.acceptance is missing {field}")
    exit_code = acceptance["exit_code"]
    if isinstance(exit_code, bool) or not isinstance(exit_code, int):
        _fail(f"{location}.acceptance.exit_code must be an integer")
    duration = _finite_number(
        acceptance["duration_ms"], f"{location}.acceptance.duration_ms", minimum=0, maximum=10**12
    )
    result: dict[str, Any] = {
        "id": task_id,
        "acceptance": {
            "command_sha256": _digest(
                acceptance["command_sha256"], f"{location}.acceptance.command_sha256"
            ),
            "exit_code": exit_code,
            "duration_ms": duration,
        },
    }
    for field in ("tests_passed", "tests_total"):
        if field in acceptance:
            result["acceptance"][field] = _nonnegative_int(
                acceptance[field], f"{location}.acceptance.{field}"
            )
    if ("tests_passed" in result["acceptance"]) != ("tests_total" in result["acceptance"]):
        _fail(f"{location}.acceptance must provide tests_passed and tests_total together")
    if "tests_passed" in result["acceptance"] and "tests_total" in result["acceptance"]:
        if result["acceptance"]["tests_passed"] > result["acceptance"]["tests_total"]:
            _fail(f"{location}.acceptance.tests_passed exceeds tests_total")
    for field in ("tool_errors", "model_errors", "turns", "output_tokens"):
        result[field] = _nonnegative_int(task[field], f"{location}.{field}")
    return result


def _validate_run(value: Any) -> dict[str, Any]:
    _check_keys(value)
    root = _object(value, "run")
    _exact_keys(root, {"schema_version", "run_id", "provenance", "metadata", "tasks"}, "run")
    if root.get("schema_version") != SCHEMA_VERSION:
        _fail(f"run.schema_version must be {SCHEMA_VERSION}")
    run_id = _text(root.get("run_id"), "run.run_id", max_length=160)
    provenance = _object(root.get("provenance"), "run.provenance")
    _exact_keys(provenance, {"kind", "run_id"}, "run.provenance")
    kind = provenance.get("kind")
    if kind not in PROVENANCE_KINDS:
        _fail("run.provenance.kind must identify a recorded or live model run")
    provenance_id = _text(provenance.get("run_id"), "run.provenance.run_id", max_length=160)
    metadata = _validate_metadata(root.get("metadata"))
    tasks = root.get("tasks")
    if not isinstance(tasks, list) or not tasks:
        _fail("run.tasks must be a non-empty array")
    validated_tasks = [_validate_task(task, index) for index, task in enumerate(tasks)]
    ids = [task["id"] for task in validated_tasks]
    if len(set(ids)) != len(ids):
        _fail("run.tasks contains duplicate task ids")
    return {
        "schema_version": SCHEMA_VERSION,
        "run_id": run_id,
        "provenance": {"kind": kind, "run_id": provenance_id},
        "metadata": metadata,
        "tasks": validated_tasks,
    }


def _load_json(path: Path) -> dict[str, Any]:
    try:
        if path.stat().st_size > 20 * 1024 * 1024:
            _fail("input run record exceeds 20 MiB")
        return _validate_run(json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=_unique_keys))
    except QualityInputError:
        raise
    except (OSError, UnicodeError, json.JSONDecodeError, RecursionError) as error:
        _fail(f"could not read JSON run record: {type(error).__name__}")


def _unique_keys(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    result: dict[str, Any] = {}
    for key, value in pairs:
        if key in result:
            _fail("run record contains a duplicate JSON object key")
        result[key] = value
    return result


def _fingerprint(value: Any) -> str:
    encoded = json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=True).encode()
    return hashlib.sha256(encoded).hexdigest()


def _lock_values(metadata: Mapping[str, Any]) -> dict[str, Any]:
    return {field: metadata[field] for field in LOCK_FIELDS}


def _summary(tasks: list[dict[str, Any]]) -> dict[str, Any]:
    durations = [task["acceptance"]["duration_ms"] for task in tasks]
    passed = sum(task["acceptance"]["exit_code"] == 0 for task in tasks)
    tests_passed = sum(task["acceptance"].get("tests_passed", 0) for task in tasks)
    tests_total = sum(task["acceptance"].get("tests_total", 0) for task in tasks)
    return {
        "tasks": len(tasks),
        "accepted": passed,
        "acceptance_rate": round(passed / len(tasks), 6),
        "mean_duration_ms": round(statistics.mean(durations), 3),
        "median_duration_ms": round(statistics.median(durations), 3),
        "tool_errors": sum(task["tool_errors"] for task in tasks),
        "model_errors": sum(task["model_errors"] for task in tasks),
        "turns": sum(task["turns"] for task in tasks),
        "output_tokens": sum(task["output_tokens"] for task in tasks),
        "tests_passed": tests_passed,
        "tests_total": tests_total,
    }


def compare_runs(baseline: Mapping[str, Any], candidate: Mapping[str, Any]) -> dict[str, Any]:
    """Validate and compare two already-completed, sanitized run records."""

    left = _validate_run(baseline)
    right = _validate_run(candidate)
    if left["provenance"]["kind"] != right["provenance"]["kind"]:
        _fail("baseline and candidate provenance kinds differ")
    if left["provenance"]["run_id"] == right["provenance"]["run_id"]:
        _fail("baseline and candidate must reference distinct recorded runs")
    if _lock_values(left["metadata"]) != _lock_values(right["metadata"]):
        _fail("baseline and candidate lock metadata differ")
    left_tasks = {task["id"]: task for task in left["tasks"]}
    right_tasks = {task["id"]: task for task in right["tasks"]}
    if set(left_tasks) != set(right_tasks):
        _fail("baseline and candidate task sets differ")
    for task_id in sorted(left_tasks):
        if left_tasks[task_id]["acceptance"]["command_sha256"] != right_tasks[task_id]["acceptance"]["command_sha256"]:
            _fail("baseline and candidate acceptance command locks differ")
    ordered_left = [left_tasks[task_id] for task_id in sorted(left_tasks)]
    ordered_right = [right_tasks[task_id] for task_id in sorted(right_tasks)]
    pair_counts = {"both_accepted": 0, "both_failed": 0, "baseline_only": 0, "candidate_only": 0}
    for before, after in zip(ordered_left, ordered_right):
        before_ok = before["acceptance"]["exit_code"] == 0
        after_ok = after["acceptance"]["exit_code"] == 0
        if before_ok and after_ok:
            pair_counts["both_accepted"] += 1
        elif not before_ok and not after_ok:
            pair_counts["both_failed"] += 1
        elif before_ok:
            pair_counts["baseline_only"] += 1
        else:
            pair_counts["candidate_only"] += 1
    duration_deltas = [
        after["acceptance"]["duration_ms"] - before["acceptance"]["duration_ms"]
        for before, after in zip(ordered_left, ordered_right)
    ]
    baseline_summary = _summary(ordered_left)
    candidate_summary = _summary(ordered_right)
    return {
        "schema_version": SCHEMA_VERSION,
        "tool": "codeness-quality-pair/1",
        "status": "self_reported_pair",
        "evidence": {
            "kind": left["provenance"]["kind"],
            "verification": "self-reported; not independently verified",
        },
        "lock": {
            "matched": True,
            "fields": list(LOCK_FIELDS),
            "fingerprint_sha256": _fingerprint(_lock_values(left["metadata"])),
            "sampling": left["metadata"]["sampling"],
            "provider_default_sampling": [
                name for name, value in left["metadata"]["sampling"].items() if value is None
            ],
        },
        "baseline": baseline_summary,
        "candidate": candidate_summary,
        "paired": {
            **pair_counts,
            "acceptance_rate_delta": round(
                candidate_summary["acceptance_rate"] - baseline_summary["acceptance_rate"], 6
            ),
            "mean_duration_delta_ms": round(statistics.mean(duration_deltas), 3),
            "median_duration_delta_ms": round(statistics.median(duration_deltas), 3),
            "tool_error_delta": candidate_summary["tool_errors"] - baseline_summary["tool_errors"],
            "model_error_delta": candidate_summary["model_errors"] - baseline_summary["model_errors"],
        },
    }


def render_markdown(report: Mapping[str, Any]) -> str:
    paired = report["paired"]
    sampling = ", ".join(
        f"{name}=provider default (omitted)" if value is None else f"{name}={value}"
        for name, value in report["lock"]["sampling"].items()
    )
    lines = [
        "# CodeNess Paired Quality Measurement",
        "",
        "This report aggregates completed run records; provenance is self-reported and is not independently verified.",
        "",
        f"- Evidence kind: `{report['evidence']['kind']}`",
        f"- Lock fingerprint: `{report['lock']['fingerprint_sha256']}`",
        f"- Sampling: `{sampling}`",
        f"- Tasks: `{report['baseline']['tasks']}` paired",
        "",
        "| Measure | Baseline | Candidate | Delta |",
        "| --- | ---: | ---: | ---: |",
        f"| Acceptance rate | {report['baseline']['acceptance_rate']:.3f} | {report['candidate']['acceptance_rate']:.3f} | {paired['acceptance_rate_delta']:+.3f} |",
        f"| Mean duration (ms) | {report['baseline']['mean_duration_ms']:.3f} | {report['candidate']['mean_duration_ms']:.3f} | {paired['mean_duration_delta_ms']:+.3f} |",
        f"| Tool errors | {report['baseline']['tool_errors']} | {report['candidate']['tool_errors']} | {paired['tool_error_delta']:+d} |",
        f"| Model errors | {report['baseline']['model_errors']} | {report['candidate']['model_errors']} | {paired['model_error_delta']:+d} |",
        "",
        f"Paired outcomes: both accepted `{paired['both_accepted']}`, both failed `{paired['both_failed']}`, baseline-only `{paired['baseline_only']}`, candidate-only `{paired['candidate_only']}`.",
    ]
    return "\n".join(lines) + "\n"


def _write_report(path: Path, content: str, *, root: Path = QUALITY_OUTPUT_ROOT) -> None:
    root = root.resolve()
    destination = path.resolve()
    try:
        if os.path.commonpath((str(root), str(destination))) != str(root):
            _fail("report path must remain under CODENESS_QUALITY_ROOT")
    except ValueError:
        _fail("report path is on a different volume from CODENESS_QUALITY_ROOT")
    destination.parent.mkdir(parents=True, exist_ok=True)
    destination.write_text(content, encoding="utf-8", newline="\n")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("--report", type=Path, help="write JSON or Markdown under E:\\claudex")
    parser.add_argument("--markdown", action="store_true", help="write a short Markdown report")
    args = parser.parse_args(argv)
    try:
        report = compare_runs(_load_json(args.baseline), _load_json(args.candidate))
        content = render_markdown(report) if args.markdown else json.dumps(report, indent=2, sort_keys=True) + "\n"
        if args.report:
            _write_report(args.report, content)
        else:
            print(content, end="")
        return 0
    except (OSError, QualityInputError) as error:
        print(f"Quality comparison failed: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
