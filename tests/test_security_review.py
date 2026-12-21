from __future__ import annotations

from pathlib import Path
import unittest

from scripts.check_security_review import lint_prompt


ROOT = Path(__file__).resolve().parents[1]
PROMPT_PATH = ROOT / "rust" / "prompts" / "security_review.md"
VALID_SYNTHETIC_PROMPT = """---
allowed-tools: Bash(git diff:*), Bash(git status:*), Bash(git log:*), Bash(git show:*), Bash(git remote show:*), Read, Glob, Grep, LS, Task
description: Synthetic security review
---

```
!`git status`
```
```
!`git diff --name-only origin/HEAD...`
```
```
!`git log --no-decorate origin/HEAD...`
```
```
!`git diff origin/HEAD...`
```

During initialization only, Bash may be used solely for the read-only git commands listed in `allowed-tools`: `git diff`, `git status`, `git log`, `git show`, and `git remote show`. After initialization, all analysis (including sub-tasks) is read-only: use the repository exploration tools, do not use Bash, and do not write to any files.

Only flag issues where confidence in actual exploitability is at least 0.8 (equivalently, confidence >= 8/10).
- Secrets or credentials stored on disk if they are otherwise secured; hardcoded secrets in code, insecure secret storage, and secret logging remain in scope
- Hardcoded API keys, passwords, or tokens

REQUIRED OUTPUT FORMAT:
The markdown output should contain the file, line number, severity, category, description, exploit scenario, and fix recommendation.

SEVERITY GUIDELINES:
- **HIGH**: Directly exploitable vulnerabilities
- **MEDIUM**: Conditional vulnerabilities with significant impact

CONFIDENCE SCORING:
- Confidence below 0.8: Don't report
- Report only findings where confidence >= 0.8 (equivalently, confidence >= 8/10).

FINAL REMINDER:
Report only HIGH and MEDIUM findings. Do not report LOW findings.

FALSE POSITIVE FILTERING:
> After initialization, do not use the bash tool or write to any files.
> HARD EXCLUSIONS -
> 1. Denial of Service.
> 2. Secrets or credentials stored on disk if they are otherwise secured.
>
> PRECEDENTS -
> 1. Logging high value secrets in plaintext is a vulnerability.

3. Filter out any vulnerabilities where the sub-task reported confidence less than 8/10 (equivalently, confidence below 0.8).
"""


class SecurityReviewLintTests(unittest.TestCase):
    def assert_has_error(self, text: str, expected: str) -> None:
        errors = lint_prompt(text)
        self.assertTrue(
            any(expected in error for error in errors),
            msg=f"expected error containing {expected!r}, got {errors}",
        )

    def test_repository_prompt_passes(self) -> None:
        self.assertEqual(lint_prompt(PROMPT_PATH.read_text(encoding="utf-8")), [])

    def test_valid_synthetic_prompt_passes(self) -> None:
        self.assertEqual(lint_prompt(VALID_SYNTHETIC_PROMPT), [])

    def test_invalid_synthetic_prompts_fail(self) -> None:
        cases = (
            (
                "frontmatter tool whitelist",
                "Read, Glob",
                "Read, Write, Glob",
                "unexpected allowed-tools",
            ),
            (
                "four git blocks",
                "!`git status`",
                "!`git status --short`",
                "git blocks",
            ),
            (
                "output fields",
                "severity, category, description",
                "severity, description",
                "required output field is missing: category",
            ),
            (
                "unique exclusion numbers",
                "> 2. Secrets",
                "> 1. Secrets",
                "duplicate exclusion numbers: [1]",
            ),
            (
                "consecutive exclusion numbers",
                "> 2. Secrets",
                "> 4. Secrets",
                "must be consecutive from 1",
            ),
            (
                "severity guidelines scope",
                "- **MEDIUM**: Conditional vulnerabilities with significant impact",
                "- **LOW**: Conditional vulnerabilities with significant impact",
                "severity guidelines must define HIGH and MEDIUM only",
            ),
            (
                "final reminder severity scope",
                "Report only HIGH and MEDIUM findings.",
                "Report only HIGH findings.",
                "final reminder must restrict reports",
            ),
            (
                "inclusive confidence boundary",
                "confidence in actual exploitability is at least 0.8",
                "confidence in actual exploitability is > 0.8",
                "inclusive 0.8 boundary",
            ),
            (
                "consistent confidence value",
                "confidence >= 0.8 (equivalently",
                "confidence >= 0.9 (equivalently",
                "must be 0.8 or 8/10",
            ),
            (
                "legacy strict percentage boundary",
                "confidence in actual exploitability is at least 0.8",
                "you're >80% confident of actual exploitability",
                "inclusive 0.8 boundary",
            ),
            (
                "initialization Bash scope",
                "During initialization only",
                "During initialization",
                "initialization Bash rule",
            ),
            (
                "read-only analysis",
                "After initialization, all analysis (including sub-tasks) is read-only",
                "After initialization, all analysis (including sub-tasks) may write files",
                "read-only analysis rule",
            ),
            (
                "qualified Bash prohibition",
                "After initialization, do not use the bash tool",
                "Do not use the bash tool",
                "post-initialization Bash",
            ),
            (
                "secured disk secret exclusion",
                "if they are otherwise secured",
                "",
                "disk-secret exclusions",
            ),
            (
                "hardcoded secret scope",
                "hardcoded secrets in code, insecure secret storage, and secret logging remain in scope",
                "all secrets stored on disk are excluded",
                "secret scope",
            ),
        )
        for name, old, new, expected_error in cases:
            with self.subTest(name=name):
                mutated = VALID_SYNTHETIC_PROMPT.replace(old, new)
                self.assertNotEqual(mutated, VALID_SYNTHETIC_PROMPT)
                self.assert_has_error(mutated, expected_error)


if __name__ == "__main__":
    unittest.main()
