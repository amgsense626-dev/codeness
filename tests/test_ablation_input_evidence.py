"""Schema and local Git-snapshot checks for prompt ablation preregistration."""
from __future__ import annotations
import copy
import hashlib
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from scripts import verify_ablation_inputs as evidence
MANAGED = Path(r"E:\claudex\test")
TEMP_ROOT = MANAGED / "tmp"
def sha256(value: str) -> str:
    return hashlib.sha256(value.encode("utf-8")).hexdigest()
def git(root: Path, *arguments: str) -> str:
    env = {
        **os.environ,
        "GIT_TERMINAL_PROMPT": "0",
        "GCM_INTERACTIVE": "never",
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_OPTIONAL_LOCKS": "0",
        "GIT_AUTHOR_DATE": "2026-12-16T05:00:00+00:00",
        "GIT_COMMITTER_DATE": "2026-12-16T05:00:00+00:00",
    }
    result = subprocess.run(["git", "-C", str(root), *arguments], stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=False, env=env)
    if result.returncode:
        raise AssertionError(result.stderr.decode("utf-8", errors="replace"))
    return result.stdout.decode("utf-8", errors="replace").strip()
def commit(root: Path, message: str) -> str:
    git(root, "add", "--", ".")
    git(root, "-c", "user.name=Ablation test", "-c", "user.email=ablation-test@example.invalid", "commit", "-m", "condition input")
    return git(root, "rev-parse", "HEAD")
def manifest(base: str, conditions: dict) -> dict:
    return {
        "schema_version": 1, "registered_at_utc": "2026-12-16T05:00:00Z", "base_commit": base,
        "allowed_text_paths": ["AGENTS.md", "docs/domain.md"], "conditions": conditions,
        "tasks": [{"id": "task", "prompt_text": "task prompt", "prompt_sha256": sha256("task prompt"), "probes": [{"id": "test", "argv": ["cargo", "test"], "source_files": [{"path": "main.rs", "sha256": sha256("fn main() {}\n")}]}]}],
        "replicates_per_task_condition": 3,
        "execution": {"model": "worker", "reasoning_effort": "high", "tool_settings": {"sandbox": "read-only", "shell": False}, "tool_settings_sha256": evidence._canonical_json_sha256({"sandbox": "read-only", "shell": False}), "max_output_tokens": 8000},
        "rubric": [{"id": "tests", "description": "The registered probe passes.", "points": 5, "probe_ids": ["test"]}],
        "prune_rule": {"baseline": "C", "larger_conditions": ["B", "A"], "minimum_median_margin": 2},
        "judge_model": "independent-judge",
    }
def fixture(root: Path, temp_root: Path) -> tuple[dict, Path]:
    root.mkdir()
    git(root, "init", "--quiet", "-b", "main")
    git(root, "config", "core.autocrlf", "false")
    (root / "AGENTS.md").write_text("base\n", encoding="utf-8")
    (root / "docs").mkdir()
    (root / "docs/domain.md").write_text("base domain\n", encoding="utf-8")
    (root / "main.rs").write_text("fn main() {}\n", encoding="utf-8")
    base = commit(root, "base")
    specs = {}
    profiles = {
        "A": {"profile": evidence.CONDITION_PROFILES["A"], "text_paths": ["AGENTS.md", "docs/domain.md"]},
        "B": {"profile": evidence.CONDITION_PROFILES["B"], "text_paths": ["docs/domain.md"]},
        "C": {"profile": evidence.CONDITION_PROFILES["C"], "text_paths": ["AGENTS.md"]},
    }
    for condition, text in zip(evidence.CONDITIONS, ("full", "domain", "minimal")):
        worktree = temp_root / condition
        git(root, "worktree", "add", "--quiet", "--detach", str(worktree), base)
        for path in profiles[condition]["text_paths"]:
            (worktree / path).write_text(f"{text} {path}\n", encoding="utf-8")
        git(worktree, "add", "--", *profiles[condition]["text_paths"])
        git(worktree, "-c", "user.name=Ablation test", "-c", "user.email=ablation-test@example.invalid", "commit", "-m", condition)
        specs[condition] = {"worktree": str(worktree), "commit": git(worktree, "rev-parse", "HEAD"), **profiles[condition]}
    payload = manifest(base, specs)
    source = subprocess.run(
        ["git", "-C", str(root), "show", f"{base}:main.rs"],
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        check=True,
    ).stdout
    payload["tasks"][0]["probes"][0]["source_files"][0]["sha256"] = hashlib.sha256(source).hexdigest()
    return payload, root
class PreregistrationTests(unittest.TestCase):
    def test_valid_schema_and_canonical_hash(self) -> None:
        conditions = {
            "A": {"worktree": r"E:\claudex\test\A", "commit": "b" * 40, "profile": evidence.CONDITION_PROFILES["A"], "text_paths": ["AGENTS.md", "docs/domain.md"]},
            "B": {"worktree": r"E:\claudex\test\B", "commit": "c" * 40, "profile": evidence.CONDITION_PROFILES["B"], "text_paths": ["docs/domain.md"]},
            "C": {"worktree": r"E:\claudex\test\C", "commit": "d" * 40, "profile": evidence.CONDITION_PROFILES["C"], "text_paths": ["AGENTS.md"]},
        }
        payload = manifest("a" * 40, conditions)
        evidence.validate_preregistration(payload)
        reordered = dict(reversed(list(payload.items())))
        self.assertEqual(evidence.canonical_sha256(payload), evidence.canonical_sha256(reordered))
    def test_schema_rejects_invalid_task_probe_rule_and_path(self) -> None:
        conditions = {
            name: {
                "worktree": rf"E:\claudex\test\{name}", "commit": marker * 40,
                "profile": evidence.CONDITION_PROFILES[name],
                "text_paths": paths,
            }
            for name, marker, paths in zip(
                evidence.CONDITIONS, "bcd",
                (["AGENTS.md", "docs/domain.md"], ["docs/domain.md"], ["AGENTS.md"]),
            )
        }
        payload = manifest("a" * 40, conditions)
        evidence.validate_preregistration(payload)
        for mutate in (
            lambda value: value["tasks"].clear(),
            lambda value: value["tasks"][0]["probes"].clear(),
            lambda value: value["prune_rule"].update(minimum_median_margin=1),
            lambda value: value.update(judge_model=value["execution"]["model"]),
            lambda value: value.update(allowed_text_paths=["../README.md"]),
            lambda value: value.update(allowed_text_paths=["rust/main.rs"]),
            lambda value: value["conditions"]["A"].update(commit=value["base_commit"]),
            lambda value: value.update(registered_at_utc="2026-12-16T06:00:00+08:00"),
            lambda value: value["conditions"]["B"].update(profile="full_current_instructions_and_skills"),
            lambda value: value["conditions"]["C"].update(text_paths=["docs/domain.md"]),
            lambda value: value["conditions"]["B"].update(text_paths=["AGENTS.md"]),
            lambda value: value["tasks"][0].update(prompt_sha256=sha256("different prompt")),
            lambda value: value["execution"].update(tool_settings={"shell": True}),
            lambda value: value["tasks"][0]["probes"][0]["source_files"][0].update(sha256="invalid"),
        ):
            invalid = copy.deepcopy(payload)
            mutate(invalid)
            with self.assertRaises(evidence.EvidenceError):
                evidence.validate_preregistration(invalid)

    def test_schema_two_allows_unchanged_full_condition_and_empty_minimal_text(self) -> None:
        conditions = {
            name: {"worktree": rf"E:\claudex\test\{name}", "commit": marker * 40,
                   "profile": evidence.CONDITION_PROFILES[name], "text_paths": paths}
            for name, marker, paths in zip(evidence.CONDITIONS, "abc",
                (["AGENTS.md", "docs/domain.md"], ["docs/domain.md"], []))
        }
        payload = manifest("a" * 40, conditions)
        payload["schema_version"] = 2
        payload["conditions"]["A"]["changed_text_paths"] = []
        evidence.validate_preregistration(payload)

class ConditionSnapshotTests(unittest.TestCase):
    def test_schema_two_verifies_retained_paths_and_an_empty_minimal_baseline(self) -> None:
        TEMP_ROOT.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(prefix="ablation-empty-", dir=TEMP_ROOT) as directory:
            payload, root = fixture(Path(directory) / "repo", Path(directory))
            payload["schema_version"] = 2
            for condition in evidence.CONDITIONS:
                worktree = Path(payload["conditions"][condition]["worktree"])
                git(worktree, "reset", "--hard", payload["base_commit"])
                removed = [] if condition == "A" else (["AGENTS.md"] if condition == "B" else payload["allowed_text_paths"])
                if removed:
                    git(worktree, "rm", "--", *removed)
                    commit(worktree, condition)
                payload["conditions"][condition]["commit"] = git(worktree, "rev-parse", "HEAD")
                payload["conditions"][condition]["text_paths"] = sorted(set(payload["allowed_text_paths"]) - set(removed))
                payload["conditions"][condition]["changed_text_paths"] = sorted(removed)
            result = evidence.verify_condition_snapshots(payload, Path(directory))
            self.assertEqual(result["conditions"]["A"]["changed_paths"], [])
            self.assertEqual(result["conditions"]["C"]["registered_text_bytes"], 0)
            self.assertEqual(result["conditions"]["C"]["registered_text_object_ids"], dict.fromkeys(payload["allowed_text_paths"]))
            invalid = copy.deepcopy(payload)
            invalid["conditions"]["C"]["text_paths"] = ["AGENTS.md"]
            with self.assertRaisesRegex(evidence.EvidenceError, "retained text paths"):
                evidence.verify_condition_snapshots(invalid, Path(directory))
            for condition in evidence.CONDITIONS:
                git(root, "worktree", "remove", "--force", payload["conditions"][condition]["worktree"])

    def test_clean_worktrees_with_only_registered_text_changes_verify(self) -> None:
        TEMP_ROOT.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(prefix="ablation-check-", dir=TEMP_ROOT) as directory:
            root = Path(directory) / "repo"
            root.parent.mkdir(parents=True, exist_ok=True)
            payload, _ = fixture(root, Path(directory))
            result = evidence.verify_condition_snapshots(payload, Path(directory))
            self.assertEqual(result["status"], "clean_condition_snapshots_verified")
            self.assertFalse(result["experiment_validated"])
            self.assertFalse(result["text_pruning_authorized"])
            for condition in evidence.CONDITIONS:
                self.assertEqual(result["conditions"][condition]["changed_paths"], payload["conditions"][condition]["text_paths"])
                git(root, "worktree", "remove", "--force", payload["conditions"][condition]["worktree"])
    def test_snapshot_verifier_rejects_unregistered_code_change(self) -> None:
        TEMP_ROOT.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(prefix="ablation-reject-", dir=TEMP_ROOT) as directory:
            root = Path(directory) / "repo"
            root.parent.mkdir(parents=True, exist_ok=True)
            payload, _ = fixture(root, Path(directory))
            worktree = Path(payload["conditions"]["B"]["worktree"])
            (worktree / "main.rs").write_text("fn main() { panic!() }\n", encoding="utf-8")
            git(worktree, "add", "--", "main.rs")
            git(worktree, "-c", "user.name=Ablation test", "-c", "user.email=ablation-test@example.invalid", "commit", "--amend", "--no-edit")
            payload["conditions"]["B"]["commit"] = git(worktree, "rev-parse", "HEAD")
            with self.assertRaisesRegex(evidence.EvidenceError, "outside allowed_text_paths"):
                evidence.verify_condition_snapshots(payload, Path(directory))
            for condition in evidence.CONDITIONS:
                git(root, "worktree", "remove", "--force", payload["conditions"][condition]["worktree"])
if __name__ == "__main__":
    unittest.main()
