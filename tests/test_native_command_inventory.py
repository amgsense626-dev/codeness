from __future__ import annotations

import hashlib
import json
import tempfile
import unittest
from pathlib import Path

from scripts import tracked_doc_inventory as inventory


FIXTURE_PARENT = Path(r"E:\claudex\test\tmp\opencode")
COMMAND_PATHS = {
    f"{directory}/commands/{command}"
    for directory in (".claude", ".codeness")
    for command in ("review.md", "team/nested/audit.md")
}
EXCLUDED_PATHS = {
    f"{directory}/{subdirectory}/{name}"
    for directory in (".claude", ".codeness")
    for subdirectory in ("config", "sessions")
    for name in ("private.md", "settings.json", "commands/hidden.md")
} | {
    f".codeness/{subdirectory}/{name}"
    for subdirectory in ("config", "sessions")
    for name in ("README.md", "AGENTS.md", "nested/CLAUDE.md")
}


class NativeCommandInventoryTests(unittest.TestCase):
    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory(prefix="native-command-inventory-", dir=FIXTURE_PARENT)
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.write_fixture("README.md", "# Synthetic publication fixture\n")
        manifest = {
            "schema_version": 1,
            "files": {
                "README.md": hashlib.sha256(
                    (self.root / "README.md").read_bytes().replace(b"\r\n", b"\n")
                ).hexdigest(),
            },
        }
        self.write_fixture(inventory.MANIFEST, json.dumps(manifest))
        self.tracked = {"README.md", inventory.MANIFEST}

    def write_fixture(self, name: str, text: str = "You must review this synthetic fixture.\n") -> None:
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")

    def write_commands(self) -> None:
        for name in COMMAND_PATHS:
            self.write_fixture(name)

    def test_native_and_nested_command_paths_are_agent_facing(self) -> None:
        for name in sorted(COMMAND_PATHS):
            with self.subTest(path=name):
                self.assertTrue(inventory.local_agent_file(name))

    def test_scan_discovers_native_and_nested_commands(self) -> None:
        self.write_commands()

        found, skipped = inventory.local_agent_files(self.root)

        self.assertEqual(found, {"README.md"} | COMMAND_PATHS)
        self.assertEqual(skipped, [])

    def test_working_tree_marks_local_commands_as_agent_facing(self) -> None:
        self.write_commands()

        result = inventory.inventory(self.root, tracked=self.tracked, scope="working-tree")
        rows = {row["path"]: row for row in result["prose_or_template_files"]}

        self.assertEqual(set(rows), {"README.md"} | COMMAND_PATHS)
        self.assertEqual(result["local_only_file_count"], len(COMMAND_PATHS))
        for name in sorted(COMMAND_PATHS):
            with self.subTest(path=name):
                self.assertTrue(rows[name]["agent_facing"])
                self.assertFalse(rows[name]["tracked"])
                self.assertFalse(rows[name]["publication_member"])
                self.assertIsNone(rows[name]["manifest_hash_matches"])

    def test_config_and_sessions_remain_excluded(self) -> None:
        for name in EXCLUDED_PATHS:
            self.write_fixture(name)
            with self.subTest(path=name):
                self.assertFalse(inventory.local_agent_file(name))

        found, skipped = inventory.local_agent_files(self.root)
        result = inventory.inventory(self.root, tracked=self.tracked, scope="working-tree")

        self.assertEqual(found, {"README.md"})
        self.assertEqual(skipped, [])
        self.assertEqual([row["path"] for row in result["prose_or_template_files"]], ["README.md"])
        self.assertEqual(result["local_only_file_count"], 0)

    def test_command_discovery_does_not_change_publication_membership(self) -> None:
        before = inventory.inventory(self.root, tracked=self.tracked)
        self.write_commands()

        after = inventory.inventory(self.root, tracked=self.tracked)
        working = inventory.inventory(self.root, tracked=self.tracked, scope="working-tree")

        self.assertEqual(after, before)
        self.assertTrue(after["publication_hashes_verified"])
        self.assertTrue(working["tracked_boundary_matches_manifest"])
        self.assertEqual(
            {row["path"] for row in working["prose_or_template_files"] if row["publication_member"]},
            {"README.md"},
        )

        tracked_commands = self.tracked | COMMAND_PATHS
        working = inventory.inventory(self.root, tracked=tracked_commands, scope="working-tree")
        rows = {row["path"]: row for row in working["prose_or_template_files"]}
        self.assertEqual(working["tracked_files_outside_manifest"], sorted(COMMAND_PATHS))
        self.assertFalse(working["tracked_boundary_matches_manifest"])
        for name in sorted(COMMAND_PATHS):
            with self.subTest(path=name):
                self.assertTrue(rows[name]["tracked"])
                self.assertFalse(rows[name]["publication_member"])
        with self.assertRaisesRegex(ValueError, "tracked source boundary differs from manifest"):
            inventory.inventory(self.root, tracked=tracked_commands)

    def test_boundary_description_includes_native_commands(self) -> None:
        result = inventory.inventory(self.root, tracked=self.tracked, scope="working-tree")

        self.assertIn(".codeness limited to CLAUDE.md and agents/commands/rules/skills",
                      result["local_scan_boundary"])
        self.assertTrue(inventory.local_agent_file(".codeness/CLAUDE.md"))
        self.assertFalse(inventory.local_agent_file(".codeness/sessions/CLAUDE.md"))


if __name__ == "__main__":
    unittest.main()
