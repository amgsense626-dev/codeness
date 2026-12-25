from __future__ import annotations

import argparse
from collections import Counter
from pathlib import Path
import re
import sys


ROOT = Path(__file__).resolve().parents[1]
DEFAULT_PROMPT = ROOT / "rust" / "prompts" / "security_review.md"
EXPECTED_TOOLS = (
    "Bash(git diff:*)",
    "Bash(git status:*)",
    "Bash(git log:*)",
    "Bash(git show:*)",
    "Bash(git remote show:*)",
    "Read",
    "Glob",
    "Grep",
    "LS",
    "Task",
)
EXPECTED_GIT_BLOCKS = (
    "git status",
    "git diff --name-only origin/HEAD...",
    "git log --no-decorate origin/HEAD...",
    "git diff origin/HEAD...",
)
OUTPUT_FIELDS = (
    "file",
    "line number",
    "severity",
    "category",
    "description",
    "exploit scenario",
    "fix recommendation",
)
INITIALIZATION_RULE = (
    "During initialization only, Bash may be used solely for the read-only git commands "
    "listed in `allowed-tools`"
)
READ_ONLY_RULE = "After initialization, all analysis (including sub-tasks) is read-only"
POST_INITIALIZATION_BASH_RULE = (
    "After initialization, do not use the bash tool or write to any files"
)
SECRET_EXCLUSION = "Secrets or credentials stored on disk if they are otherwise secured"
SECRET_SCOPE = (
    "hardcoded secrets in code, insecure secret storage, and secret logging remain in scope"
)
HARDCODED_SECRET_CHECK = "Hardcoded API keys, passwords, or tokens"
INCLUDE_OPERATORS = frozenset({">=", "at least"})
EXCLUDE_OPERATORS = frozenset({"<", "less than", "below"})
CONFIDENCE_COMPARISON = re.compile(
    r"\bconfidence\b(?P<context>[^\n]{0,100}?)"
    r"(?P<operator>>=|<=|>|<|at least|less than|below)\s*"
    r"(?P<value>\d+(?:\.\d+)?)\s*(?P<scale>/\s*10|%)?",
    re.IGNORECASE,
)
PERCENT_CONFIDENCE_COMPARISON = re.compile(
    r"(?P<operator>>=|<=|>|<|at least|less than|below)\s*"
    r"(?P<value>\d+(?:\.\d+)?)\s*(?P<scale>%)\s*confident",
    re.IGNORECASE,
)


def _section(text: str, start: str, end: str) -> str:
    start_index = text.find(start)
    if start_index < 0:
        return ""
    end_index = text.find(end, start_index + len(start))
    if end_index < 0:
        return ""
    return text[start_index:end_index]


def _check_frontmatter(text: str, errors: list[str]) -> None:
    lines = text.splitlines()
    if not lines or lines[0] != "---":
        errors.append("frontmatter must start on the first line")
        return
    try:
        end = lines.index("---", 1)
    except ValueError:
        errors.append("frontmatter must have a closing --- line")
        return
    allowed_lines = [
        line for line in lines[1:end] if line.startswith("allowed-tools:")
    ]
    if len(allowed_lines) != 1:
        errors.append("frontmatter must contain exactly one allowed-tools entry")
        return
    tools = [
        tool.strip()
        for tool in allowed_lines[0].partition(":")[2].split(",")
        if tool.strip()
    ]
    counts = Counter(tools)
    duplicates = sorted(tool for tool, count in counts.items() if count > 1)
    missing = sorted(set(EXPECTED_TOOLS) - set(tools))
    unexpected = sorted(set(tools) - set(EXPECTED_TOOLS))
    if duplicates:
        errors.append(f"duplicate allowed-tools entries: {duplicates}")
    if missing:
        errors.append(f"missing allowed-tools entries: {missing}")
    if unexpected:
        errors.append(f"unexpected allowed-tools entries: {unexpected}")


def _check_git_blocks(text: str, errors: list[str]) -> None:
    blocks = tuple(
        re.findall(r"^```\n!`([^`\n]+)`\n```[ \t]*$", text, re.MULTILINE)
    )
    if blocks != EXPECTED_GIT_BLOCKS:
        errors.append(
            "git blocks must contain exactly the four expected read-only commands "
            f"in order; expected {list(EXPECTED_GIT_BLOCKS)}, found {list(blocks)}"
        )


def _check_output_fields(text: str, errors: list[str]) -> None:
    section = _section(text, "REQUIRED OUTPUT FORMAT:", "SEVERITY GUIDELINES:")
    if not section:
        errors.append("required output format section is missing or incomplete")
        return
    for field in OUTPUT_FIELDS:
        if not re.search(rf"\b{re.escape(field)}\b", section, re.IGNORECASE):
            errors.append(f"required output field is missing: {field}")


def _check_exclusion_numbers(text: str, errors: list[str]) -> None:
    section = _section(text, "HARD EXCLUSIONS", "PRECEDENTS")
    if not section:
        errors.append("hard exclusions section is missing or incomplete")
        return
    numbers = [
        int(value)
        for value in re.findall(r"^\s*>\s*(\d+)\.\s+", section, re.MULTILINE)
    ]
    if not numbers:
        errors.append("hard exclusions must contain numbered entries")
        return
    counts = Counter(numbers)
    duplicates = sorted(number for number, count in counts.items() if count > 1)
    if duplicates:
        errors.append(f"duplicate exclusion numbers: {duplicates}")
    expected = list(range(1, len(numbers) + 1))
    if numbers != expected:
        errors.append(
            "hard exclusion numbers must be consecutive from 1; "
            f"found {numbers}"
        )


def _check_severity_scope(text: str, errors: list[str]) -> None:
    section = _section(text, "SEVERITY GUIDELINES:", "CONFIDENCE SCORING:")
    labels = re.findall(
        r"^\s*-\s+\*\*(HIGH|MEDIUM|LOW)\*\*:",
        section,
        re.MULTILINE,
    )
    if labels != ["HIGH", "MEDIUM"]:
        errors.append(
            "severity guidelines must define HIGH and MEDIUM only, in order; "
            f"found {labels}"
        )
    reminder = _section(text, "FINAL REMINDER:", "FALSE POSITIVE FILTERING:")
    if (
        "Report only HIGH and MEDIUM findings." not in reminder
        or "Do not report LOW findings." not in reminder
    ):
        errors.append(
            "final reminder must restrict reports to HIGH and MEDIUM findings"
        )


def _check_secret_scope(text: str, errors: list[str]) -> None:
    folded = text.casefold()
    if folded.count(SECRET_EXCLUSION.casefold()) < 2:
        errors.append(
            "both exclusion lists must limit disk-secret exclusions to otherwise secured secrets"
        )
    if SECRET_SCOPE.casefold() not in folded:
        errors.append(
            "secret scope must retain hardcoded secrets, insecure storage, and secret logging"
        )
    if HARDCODED_SECRET_CHECK.casefold() not in folded:
        errors.append("hardcoded API keys, passwords, or tokens must remain in scope")


def _normalized_threshold(value: str, scale: str | None) -> float:
    number = float(value)
    if scale == "%":
        return number / 100
    if scale and scale.replace(" ", "") == "/10":
        return number / 10
    if number == 8:
        return 0.8
    return number


def _check_confidence_thresholds(text: str, errors: list[str]) -> None:
    matches = list(CONFIDENCE_COMPARISON.finditer(text))
    matches.extend(PERCENT_CONFIDENCE_COMPARISON.finditer(text))
    has_reporting_threshold = False
    has_filter_threshold = False
    for match in matches:
        operator = match.group("operator").lower()
        threshold = _normalized_threshold(
            match.group("value"), match.groupdict().get("scale")
        )
        if threshold != 0.8:
            errors.append(
                "confidence threshold must be 0.8 or 8/10; "
                f"found {match.group(0)!r}"
            )
            continue
        if operator in INCLUDE_OPERATORS:
            has_reporting_threshold = True
        elif operator in EXCLUDE_OPERATORS:
            has_filter_threshold = True
        else:
            errors.append(
                "confidence threshold operator must preserve the inclusive 0.8 boundary; "
                f"found {match.group(0)!r}"
            )
    if not has_reporting_threshold:
        errors.append("missing inclusive reporting threshold: confidence >= 0.8 or >= 8/10")
    if not has_filter_threshold:
        errors.append("missing filtering threshold: confidence below 0.8 or less than 8/10")


def _check_bash_rules(text: str, errors: list[str]) -> None:
    if INITIALIZATION_RULE not in text:
        errors.append("initialization Bash rule must name the read-only git allowlist")
    if READ_ONLY_RULE not in text:
        errors.append("post-initialization read-only analysis rule is missing")
    if POST_INITIALIZATION_BASH_RULE not in text:
        errors.append("post-initialization Bash and file-write prohibition is missing")
    for line_number, line in enumerate(text.splitlines(), start=1):
        if re.search(r"\bdo not use (?:the )?bash(?: tool)?\b", line, re.IGNORECASE):
            if "after initialization" not in line.lower():
                errors.append(
                    f"line {line_number}: Bash prohibition must be scoped to after initialization"
                )


def lint_prompt(text: str) -> list[str]:
    text = text.replace("\r\n", "\n").replace("\r", "\n")
    errors: list[str] = []
    _check_frontmatter(text, errors)
    _check_git_blocks(text, errors)
    _check_output_fields(text, errors)
    _check_exclusion_numbers(text, errors)
    _check_severity_scope(text, errors)
    _check_secret_scope(text, errors)
    _check_confidence_thresholds(text, errors)
    _check_bash_rules(text, errors)
    return errors


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Lint the security-review prompt")
    parser.add_argument("prompt", nargs="?", type=Path, default=DEFAULT_PROMPT)
    args = parser.parse_args(argv)
    try:
        text = args.prompt.read_text(encoding="utf-8")
    except (OSError, UnicodeError) as error:
        print(f"{args.prompt}: {error}", file=sys.stderr)
        return 2
    errors = lint_prompt(text)
    if errors:
        for error in errors:
            print(f"{args.prompt}: {error}", file=sys.stderr)
        return 1
    print(f"{args.prompt}: OK")
    return 0


if __name__ == "__main__":
    sys.exit(main())
