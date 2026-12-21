from __future__ import annotations

import os
from pathlib import Path
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]


class BuildMetadataTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        temporary = tempfile.TemporaryDirectory(prefix="codeness-build-metadata-")
        cls.addClassCleanup(temporary.cleanup)
        cls.directory = Path(temporary.name)
        cls.binary = cls.directory / ("build-script.exe" if os.name == "nt" else "build-script")
        subprocess.run(
            ["rustc", "--edition=2024", str(ROOT / "build.rs"), "-o", str(cls.binary)],
            cwd=ROOT, check=True, capture_output=True, text=True,
        )
        cls.environment = {
            key: value for key, value in os.environ.items() if not key.startswith("GIT_")
        }
        cls.environment.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull)

    def git(self, repository: Path, *arguments: str) -> str:
        result = subprocess.run(
            ["git", "-C", str(repository), *arguments],
            env=self.environment, check=True, capture_output=True, text=True,
        )
        return result.stdout.strip()

    def repository(self) -> Path:
        repository = self.directory / self._testMethodName
        repository.mkdir()
        self.git(repository, "init", "--quiet", "--initial-branch=main")
        self.git(repository, "config", "user.name", "Build metadata test")
        self.git(repository, "config", "user.email", "test@example.invalid")
        (repository / "build.rs").write_text("fn main() {}\n", encoding="utf-8")
        self.git(repository, "add", ".")
        self.git(repository, "commit", "--quiet", "-m", "fixture")
        return repository

    def triggers(self, repository: Path, working_directory: Path | None = None) -> set[Path]:
        environment = dict(self.environment)
        environment["CARGO_MANIFEST_DIR"] = str(repository)
        for name in ("CODENESS_SOURCE_REVISION", "CODENESS_SOURCE_DIRTY", "GITHUB_SHA"):
            environment.pop(name, None)
        result = subprocess.run(
            [str(self.binary)], cwd=working_directory or repository, env=environment,
            check=True, capture_output=True, text=True, encoding="utf-8",
        )
        prefix = "cargo:rerun-if-changed="
        paths = {
            (repository / line[len(prefix):]).resolve()
            for line in result.stdout.splitlines() if line.startswith(prefix)
        }
        self.assertEqual([str(path) for path in paths if not path.exists()], [])
        if (repository / ".git").is_dir():
            self.assertNotIn((repository / ".git").resolve(), paths)
        revision = self.git(repository, "rev-parse", "HEAD")
        self.assertIn(f"cargo:rustc-env=CODENESS_SOURCE_REVISION={revision}", result.stdout)
        self.assertIn("cargo:rustc-env=CODENESS_SOURCE_DIRTY=false", result.stdout)
        return paths

    def test_loose_reference_is_watched(self) -> None:
        repository = self.repository()
        self.assertIn((repository / ".git/refs/heads/main").resolve(), self.triggers(repository))

    def test_source_metadata_uses_manifest_directory_instead_of_process_directory(self) -> None:
        repository = self.repository()
        other_repository = self.directory / "other-process-directory"
        self.git(repository, "clone", "--quiet", str(repository), str(other_repository))
        self.git(other_repository, "config", "user.name", "Other build metadata test")
        self.git(other_repository, "config", "user.email", "other@example.invalid")
        self.git(other_repository, "commit", "--quiet", "--allow-empty", "-m", "other history")
        (other_repository / "untracked.txt").write_text("dirty process cwd\n", encoding="utf-8")

        self.triggers(repository, working_directory=other_repository)

    def test_packed_reference_watches_existing_parent_and_future_loose_ref(self) -> None:
        repository = self.repository()
        self.git(repository, "pack-refs", "--all")
        reference = (repository / ".git/refs/heads/main").resolve()
        self.assertFalse(reference.exists())
        paths = self.triggers(repository)
        self.assertIn(reference.parent, paths)
        self.assertIn((repository / ".git/packed-refs").resolve(), paths)
        self.git(repository, "commit", "--quiet", "--allow-empty", "-m", "new ref")
        self.assertTrue(reference.exists())
        self.assertIn(reference, self.triggers(repository))

    def test_nested_packed_reference_uses_existing_ancestor(self) -> None:
        repository = self.repository()
        self.git(repository, "checkout", "--quiet", "-b", "topic/nested")
        self.git(repository, "pack-refs", "--all")
        self.assertIn((repository / ".git/refs/heads").resolve(), self.triggers(repository))

    def test_detached_head_is_watched(self) -> None:
        repository = self.repository()
        self.git(repository, "checkout", "--quiet", "--detach")
        self.assertIn((repository / ".git/HEAD").resolve(), self.triggers(repository))

    def test_linked_worktree_uses_shared_and_private_reference_directories(self) -> None:
        repository = self.repository()
        linked = self.directory / "linked"
        self.git(repository, "worktree", "add", "--quiet", "-b", "linked", str(linked))
        paths = self.triggers(linked)
        self.assertIn((linked / ".git").resolve(), paths)
        self.assertIn((repository / ".git/refs/heads/linked").resolve(), paths)
        self.git(repository, "pack-refs", "--all")
        self.assertIn((repository / ".git/packed-refs").resolve(), self.triggers(linked))
        revision = self.git(linked, "rev-parse", "HEAD")
        self.git(linked, "update-ref", "refs/worktree/private", revision)
        self.git(linked, "symbolic-ref", "HEAD", "refs/worktree/private")
        private_reference = Path(self.git(linked, "rev-parse", "--git-path", "refs/worktree/private"))
        self.assertIn((linked / private_reference).resolve(), self.triggers(linked))


if __name__ == "__main__":
    unittest.main()
