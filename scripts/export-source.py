#!/usr/bin/env python3
"""Export the reviewed native CLI source payload; never build, push, or overwrite."""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import stat
import tomllib
from pathlib import Path
from textwrap import indent


STORAGE_ROOT = Path(r"E:\claudex")
ROOT_INPUTS = frozenset({"Cargo.toml", "Cargo.lock", "build.rs", "package.json", "rust-toolchain.toml", "LICENSE"})
PUBLISHED_SCRIPTS = frozenset({"scripts/tracked_doc_inventory.py"})
ASSETS = frozenset(
    "rust/prompts/" + name
    for name in (
        "memory_sections.json", "output_styles.json", "source_sections.json",
        "team_memory_sections.json", "security_review.md", "top_level_help.txt",
        "top_level_print_help.txt", "ultraplan.txt",
    )
)
# This is a reviewed file allowlist, not a recursive copy of a dirty checkout.
# Adding a production module requires reviewing its source/export dependencies.
RUNTIME_RS = frozenset("""
rust/agent_diagnostics.rs
rust/agent_execution.rs
rust/agent_health.rs
rust/agent_lifecycle.rs
rust/agent_metrics.rs
rust/agent_summary.rs
rust/agents.rs
rust/agents_file.rs
rust/analytics.rs
rust/api.rs
rust/api_errors.rs
rust/api_key_helper_gate.rs
rust/attachments.rs
rust/attribution.rs
rust/auth.rs
rust/auto_dream.rs
rust/auto_mode.rs
rust/bootstrap.rs
rust/bootstrap_api.rs
rust/bridge_api.rs
rust/bridge_init.rs
rust/bridge_main.rs
rust/bridge_repl.rs
rust/bridge_ui.rs
rust/ccr_client.rs
rust/chat_effort.rs
rust/child_mcp.rs
rust/chrome.rs
rust/cli_args.rs
rust/collapse_read_search.rs
rust/command_history/database.rs
rust/command_history/export.rs
rust/command_history/fuzzy_search.rs
rust/command_history/mod.rs
rust/command_history/statistics.rs
rust/command_queue.rs
rust/command_registry.rs
rust/commands.rs
rust/commit_attribution.rs
rust/compact.rs
rust/computer_use/app_names.rs
rust/computer_use/cleanup.rs
rust/computer_use/common.rs
rust/computer_use/dispatch.rs
rust/computer_use/drain.rs
rust/computer_use/esc_hotkey.rs
rust/computer_use/executor.rs
rust/computer_use/gates.rs
rust/computer_use/image_resize.rs
rust/computer_use/input_loader.rs
rust/computer_use/lock.rs
rust/computer_use/mcp_server.rs
rust/computer_use/mod.rs
rust/computer_use/platforms.rs
rust/computer_use/seams.rs
rust/computer_use/setup.rs
rust/computer_use/tool_definitions.rs
rust/computer_use/win32.rs
rust/computer_use/wrapper.rs
rust/concurrency_utils.rs
rust/config.rs
rust/context.rs
rust/context_analysis.rs
rust/context_breakdown.rs
rust/custom_api_storage.rs
rust/deep_link.rs
rust/deployment_limits.rs
rust/diagnostics.rs
rust/direct_connect.rs
rust/doge_config.rs
rust/embedded_search.rs
rust/env_guard.rs
rust/error_log.rs
rust/event_stream.rs
rust/extract_memories.rs
rust/file_history.rs
rust/files_api.rs
rust/format.rs
rust/fs_atomic.rs
rust/fs_operations.rs
rust/git_diff.rs
rust/git_operation.rs
rust/git_state.rs
rust/github_oauth.rs
rust/hooks.rs
rust/i18n/config.rs
rust/i18n/formatter.rs
rust/i18n/loader.rs
rust/i18n/locale.rs
rust/i18n/mod.rs
rust/i18n/ui.rs
rust/ide.rs
rust/image_paste.rs
rust/image_resizer.rs
rust/insights.rs
rust/insights_facets.rs
rust/insights_html.rs
rust/insights_narrative.rs
rust/install_github_app.rs
rust/instruction_context.rs
rust/iteration.rs
rust/json.rs
rust/legacy_compat.rs
rust/legacy_config.rs
rust/lib.rs
rust/lifecycle.rs
rust/list_sessions.rs
rust/logging.rs
rust/lsp_diagnostics.rs
rust/main.rs
rust/markdown_config.rs
rust/mcp/legacy.rs
rust/mcp/mod.rs
rust/mcp_claudeai.rs
rust/mcp_registry.rs
rust/memory_file_detection.rs
rust/messages.rs
rust/model_catalog.rs
rust/model_runtime.rs
rust/model_tiers.rs
rust/model_tiers/routes.rs
rust/native_installer.rs
rust/output.rs
rust/output_styles.rs
rust/perf/mod.rs
rust/permission_prompt.rs
rust/permission_updates.rs
rust/permissions.rs
rust/plan_file.rs
rust/plans.rs
rust/platform.rs
rust/plugin_grammar.rs
rust/plugins.rs
rust/policy_limits.rs
rust/print_io.rs
rust/prompt_environment.rs
rust/prompt_memory.rs
rust/prompt_shell.rs
rust/prompt_suggestion.rs
rust/provider_types.rs
rust/providers.rs
rust/pty.rs
rust/qr.rs
rust/query_helpers.rs
rust/remote_session.rs
rust/remote_settings_sync.rs
rust/remote_transport.rs
rust/responses_reasoning.rs
rust/retry.rs
rust/ripgrep.rs
rust/runtime.rs
rust/sandbox.rs
rust/security.rs
rust/session.rs
rust/session_jsonl.rs
rust/session_log.rs
rust/session_memory.rs
rust/session_runner.rs
rust/settings_sync.rs
rust/skills.rs
rust/slash.rs
rust/stats_aggregate.rs
rust/streaming_tool_executor.rs
rust/structured_io.rs
rust/subagent_runner.rs
rust/swarm/mod.rs
rust/swarm/permission_bridge.rs
rust/swarm/runner.rs
rust/swarm/spawn.rs
rust/swarm/state.rs
rust/swarm/teammate.rs
rust/system_prompt.rs
rust/team_memory_sync.rs
rust/team_secret_scanner.rs
rust/telemetry.rs
rust/teleport.rs
rust/theme_commands.rs
rust/theme_ui.rs
rust/themes/config.rs
rust/themes/default_colors.rs
rust/themes/mod.rs
rust/themes/palettes.rs
rust/themes/switcher.rs
rust/timestamps.rs
rust/tips.rs
rust/token_budget.rs
rust/tokens.rs
rust/tool_discovery.rs
rust/tool_loop.rs
rust/tool_pairing.rs
rust/tool_use_summary.rs
rust/tools/agent_tool.rs
rust/tools/ask_user.rs
rust/tools/background_tasks.rs
rust/tools/bash_prompt.rs
rust/tools/bash_sandbox_gate.rs
rust/tools/bash_security.rs
rust/tools/bash_semantics.rs
rust/tools/brief_tool.rs
rust/tools/config_tool.rs
rust/tools/cron.rs
rust/tools/discover_skills.rs
rust/tools/file_tools.rs
rust/tools/html.rs
rust/tools/json_ordered.rs
rust/tools/lsp_tool.rs
rust/tools/lsp_tool/formatters.rs
rust/tools/mod.rs
rust/tools/notebook.rs
rust/tools/ordered_json.rs
rust/tools/path_validation.rs
rust/tools/plan_mode.rs
rust/tools/powershell_ast.rs
rust/tools/powershell_clm_types.rs
rust/tools/powershell_common_parameters.rs
rust/tools/powershell_destructive_warning.rs
rust/tools/powershell_mode_validation.rs
rust/tools/powershell_path_validation.rs
rust/tools/powershell_readonly_validation.rs
rust/tools/powershell_security.rs
rust/tools/powershell_shared_commands.rs
rust/tools/progress.rs
rust/tools/readonly_validation.rs
rust/tools/remote_trigger.rs
rust/tools/search_tools.rs
rust/tools/send_user_file.rs
rust/tools/shell_config.rs
rust/tools/shell_mutations.rs
rust/tools/shell_tools.rs
rust/tools/skill.rs
rust/tools/sleep_tool.rs
rust/tools/synthetic_output.rs
rust/tools/task_store.rs
rust/tools/team.rs
rust/tools/todo.rs
rust/tools/tool_result_budget.rs
rust/tools/tool_result_offload.rs
rust/tools/tool_search.rs
rust/tools/tungsten.rs
rust/tools/web_fetch.rs
rust/tools/web_search.rs
rust/tools/workspace.rs
rust/tools/worktree_session.rs
rust/trusted_device.rs
rust/tty.rs
rust/tty/add_dir.rs
rust/tty/busy_turn.rs
rust/tty/clipboard.rs
rust/tty/colour.rs
rust/tty/console_oauth_flow.rs
rust/tty/constants.rs
rust/tty/context_panel.rs
rust/tty/copy_layout.rs
rust/tty/composer_input.rs
rust/tty/cost_threshold_dialog.rs
rust/tty/cursor.rs
rust/tty/diff.rs
rust/tty/diff_dialog.rs
rust/tty/doctor_dialog.rs
rust/tty/elicitation_dialog.rs
rust/tty/encoding.rs
rust/tty/export_dialog.rs
rust/tty/feedback_dialog.rs
rust/tty/file_suggestions.rs
rust/tty/global_search.rs
rust/tty/hooks_dialog.rs
rust/tty/identity.rs
rust/tty/ink.rs
rust/tty/input_mode.rs
rust/tty/keybindings.rs
rust/tty/keybindings_commands.rs
rust/tty/keybindings_help.rs
rust/tty/keybindings_presets.rs
rust/tty/keybindings_watch.rs
rust/tty/kill_ring.rs
rust/tty/live_band_layout.rs
rust/tty/live_controls.rs
rust/tty/live_review.rs
rust/tty/log_selector.rs
rust/tty/log_viewer.rs
rust/tty/logo_full.rs
rust/tty/main_header.rs
rust/tty/markdown.rs
rust/tty/markdown/code_ink.rs
rust/tty/markdown/stream_fence.rs
rust/tty/markdown/table_cell.rs
rust/tty/mcp_dialog.rs
rust/tty/mcp_multiselect_dialog.rs
rust/tty/memory_dialog.rs
rust/tty/message_selector.rs
rust/tty/model_picker.rs
rust/tty/model_tier.rs
rust/tty/multiline.rs
rust/tty/pending_effort.rs
rust/tty/permissions_dialog.rs
rust/tty/plugin_manager.rs
rust/tty/preview_display.rs
rust/tty/preview_text.rs
rust/tty/prompt_editor.rs
rust/tty/prompt_suggestion.rs
rust/tty/provider_manager.rs
rust/tty/question_dialog.rs
rust/tty/request_footer.rs
rust/tty/resume_preview.rs
rust/tty/resume_task.rs
rust/tty/right_click.rs
rust/tty/saved_transcript.rs
rust/tty/selection.rs
rust/tty/session_viewport.rs
rust/tty/native_paste.rs
rust/tty/native_vt.rs
rust/tty/skills_dialog.rs
rust/tty/spinner_tips.rs
rust/tty/spinner_verbs.rs
rust/tty/stats_panel.rs
rust/tty/stats_panel/report.rs
rust/tty/stats_panel/sources.rs
rust/tty/submit.rs
rust/tty/theme.rs
rust/tty/theme_corpus.rs
rust/tty/theme_extended.rs
rust/tty/theme_picker.rs
rust/tty/transcript_find.rs
rust/tty/transcript_find/matcher.rs
rust/tty/trust_dialog.rs
rust/tty/terminal_input_mode.rs
rust/tty/turn_chrome.rs
rust/tty/ui.rs
rust/tty/ui/design.rs
rust/tty/ui/find_bar.rs
rust/tty/ui/messages.rs
rust/tty/ui/messages/tool_activity.rs
rust/tty/ui/transcript_cache.rs
rust/tty/usage.rs
rust/tty/vim.rs
rust/tty/wheel.rs
rust/tty/word_breaks.rs
rust/tty/wrap.rs
rust/update_command.rs
rust/upstream_proxy.rs
rust/validation.rs
rust/voice/capture.rs
rust/voice/gates.rs
rust/voice/keyterms.rs
rust/voice/language.rs
rust/voice/mod.rs
rust/voice/protocol.rs
rust/voice/session.rs
rust/voice/stt.rs
rust/web_setup.rs
rust/windows_process.rs
rust/words.rs
rust/workspace_trust.rs
rust/workspaces.rs
""".split())
SOURCE_VERIFY_SCRIPT = '''import hashlib
import json
import re
import stat
import subprocess
import tomllib
from pathlib import Path, PurePosixPath

root = Path.cwd()
manifest = json.loads((root / "SOURCE-MANIFEST.json").read_text(encoding="utf-8"))
if manifest.get("schema_version") != 1 or not isinstance(manifest.get("files"), dict) or not manifest["files"]:
    raise SystemExit("invalid source manifest")
files = manifest["files"]
toolchain = tomllib.loads((root / "rust-toolchain.toml").read_text(encoding="utf-8"))["toolchain"]["channel"]
if toolchain != "1.100.1":
    raise SystemExit("source workflow and rust-toolchain.toml must pin Rust 1.100.1 together")
tracked = set(filter(None, subprocess.check_output(["git", "ls-files", "-z"]).decode("utf-8").split("\\0")))
if tracked != set(files) | {"SOURCE-MANIFEST.json"}:
    raise SystemExit("tracked source files differ from the manifest")
root_inputs = {
    ".gitattributes", ".gitignore", ".github/workflows/source.yml",
    "Cargo.toml", "Cargo.lock", "build.rs", "package.json",
    "rust-toolchain.toml", "LICENSE", "README.md",
}
embedded_assets = {
    "rust/prompts/" + name for name in (
        "memory_sections.json", "output_styles.json", "security_review.md",
        "source_sections.json", "team_memory_sections.json",
        "top_level_help.txt", "top_level_print_help.txt", "ultraplan.txt",
    )
}
maintenance_scripts = {
    "scripts/archive-source.py",
    "scripts/disk.ps1", "scripts/export-source.py",
    "scripts/tracked_doc_inventory.py",
}
for name in files:
    if not isinstance(name, str):
        raise SystemExit("source paths must be strings")
    relative = PurePosixPath(name)
    runtime_rs = relative.parts[0] == "rust" and relative.suffix == ".rs" if relative.parts else False
    development_part = any(part.lower() in {"test", "tests", "fixture", "fixtures", "bench", "benches", "examples", "target", "node_modules", "__pycache__"} for part in relative.parts)
    development_name = re.search(r"(?:^|_)(?:tests?|fixtures?|benches?|probes?|corpus|golden)(?:_|$)", relative.stem, re.IGNORECASE)
    if name == "rust/perf/hot_paths.rs":
        development_name = True
    if name == "rust/tty/theme_corpus.rs":
        development_name = None  # Runtime theme palette data.
    if name not in root_inputs | embedded_assets | maintenance_scripts and not (runtime_rs and not development_part and not development_name):
        raise SystemExit(f"non-production source input: {name}")
cargo = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))
if any(cargo["package"].get(flag) is not False for flag in ("autotests", "autobenches", "autoexamples")):
    raise SystemExit("published source must disable automatic development targets")
if cargo.get("test") or cargo.get("bench") or cargo.get("example") or cargo.get("dev-dependencies") or any(target.get("dev-dependencies") for target in cargo.get("target", {}).values()):
    raise SystemExit("published source must omit development targets and dependencies")
if "lib" in cargo and any(cargo["lib"].get(flag) is not False for flag in ("test", "doctest")):
    raise SystemExit("published source must disable library test targets")
if any(target.get("test") is not False for target in cargo.get("bin", [])):
    raise SystemExit("published source must disable binary test targets")
for name, digest in files.items():
    if not isinstance(name, str) or not isinstance(digest, str) or not re.fullmatch(r"[0-9a-f]{64}", digest):
        raise SystemExit("invalid source manifest entry")
    relative = PurePosixPath(name)
    if not relative.parts or relative.is_absolute() or relative.as_posix() != name or ".." in relative.parts or "\\\\" in name or ":" in name or name == "SOURCE-MANIFEST.json":
        raise SystemExit(f"unsafe source path: {name}")
    path = root / name
    linked = any(stat.S_ISLNK(p.lstat().st_mode) or getattr(p.lstat(), "st_file_attributes", 0) & getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0x400) for p in (path, *path.parents))
    if not path.resolve().is_relative_to(root.resolve()) or linked or not path.is_file():
        raise SystemExit(f"missing or linked source input: {name}")
    if hashlib.sha256(path.read_bytes()).hexdigest() != digest:
        raise SystemExit(f"source hash mismatch: {name}")
sections = json.loads((root / "rust/prompts/source_sections.json").read_text(encoding="utf-8"))
if not isinstance(sections, dict) or set(sections) != {"assets"} or not isinstance(sections["assets"], dict):
    raise SystemExit("published source_sections.json must contain only an assets object")
print(f"Verified {len(files)} source inputs and their SHA-256 hashes")
'''
SOURCE_STAGE_SCRIPT = '''import hashlib
import json
import os
from pathlib import Path

root = Path.cwd()
files = json.loads((root / "SOURCE-MANIFEST.json").read_text(encoding="utf-8"))["files"]
destination = Path(os.environ["RUNNER_TEMP"]) / "codeness-source"
destination.mkdir(exist_ok=False)
for name, digest in files.items():
    data = (root / name).read_bytes()
    if hashlib.sha256(data).hexdigest() != digest:
        raise SystemExit(f"source input changed before staging: {name}")
    output = destination / name
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_bytes(data)
(destination / "SOURCE-MANIFEST.json").write_bytes((root / "SOURCE-MANIFEST.json").read_bytes())
actual = {path.relative_to(destination).as_posix() for path in destination.rglob("*") if path.is_file()}
if actual != set(files) | {"SOURCE-MANIFEST.json"}:
    raise SystemExit("isolated source tree has unexpected files")
for name, digest in files.items():
    if hashlib.sha256((destination / name).read_bytes()).hexdigest() != digest:
        raise SystemExit(f"staged source hash mismatch: {name}")
print(f"Staged and verified {len(files)} source inputs in {destination}")
'''
SOURCE_SMOKE_SCRIPT = '''import json
import subprocess
from pathlib import Path

root = Path.cwd()
package = json.loads((root / "package.json").read_text(encoding="utf-8"))
version = package.get("legacyVersion")
if version is None:
    version = package.get("version")
if not isinstance(version, str) or not version.strip() or any(ord(char) < 32 or ord(char) == 127 for char in version):
    raise SystemExit("invalid CLI display version in package.json")
metadata = json.loads(subprocess.check_output(["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"], text=True, encoding="utf-8"))
binary = Path(metadata["target_directory"]) / "release/codeness.exe"
help_result = subprocess.run([str(binary), "--help"], capture_output=True, text=True, encoding="utf-8", timeout=30, check=False)
if help_result.returncode != 0 or not help_result.stdout.strip():
    raise SystemExit(f"source binary --help failed: {help_result.returncode}")
result = subprocess.run([str(binary), "--version"], capture_output=True, text=True, encoding="utf-8", timeout=30, check=False)
expected = f"{version} (CodeNess Legacy)"
if result.returncode != 0 or result.stdout.rstrip("\\r\\n") != expected:
    raise SystemExit(f"source binary --version mismatch: expected {expected!r}, got {result.stdout!r}, exit {result.returncode}")
print(f"Verified source binary help and exact display version: {expected}")
'''
SOURCE_CI = f"""name: Native source build
on: [push, pull_request, workflow_dispatch]
permissions:
  contents: read
jobs:
  build:
    runs-on: windows-latest
    timeout-minutes: 30
    steps:
      - uses: actions/checkout@v4
      - uses: actions/setup-python@v5
        with:
          python-version: '3.12'
      - name: Verify committed source inputs
        shell: python
        run: |
{indent(SOURCE_VERIFY_SCRIPT, '          ')}
      - name: Inventory tracked docs and templates
        shell: python
        run: |
          import os
          import subprocess
          import sys
          from pathlib import Path

          output = Path(os.environ["RUNNER_TEMP"]) / "tracked-doc-inventory.json"
          subprocess.run([
              sys.executable,
              "scripts/tracked_doc_inventory.py",
              "--root", ".",
              "--output", str(output),
          ], check=True)
          print(output.read_text(encoding="utf-8"), end="")
      - name: Stage an isolated verified source tree
        shell: python
        run: |
{indent(SOURCE_STAGE_SCRIPT, '          ')}
      - uses: dtolnay/rust-toolchain@1.100.1
      - name: Check isolated source tree
        working-directory: ${{{{ runner.temp }}}}/codeness-source
        env:
          CARGO_TARGET_DIR: ${{{{ runner.temp }}}}/codeness-source-target
        run: cargo check --locked --all-features --lib --bins
      - name: Build isolated source tree
        working-directory: ${{{{ runner.temp }}}}/codeness-source
        env:
          CARGO_TARGET_DIR: ${{{{ runner.temp }}}}/codeness-source-target
        run: cargo build --locked --release --all-features --bins
      - name: Smoke-test the built source binary
        working-directory: ${{{{ runner.temp }}}}/codeness-source
        env:
          CARGO_TARGET_DIR: ${{{{ runner.temp }}}}/codeness-source-target
        shell: python
        run: |
{indent(SOURCE_SMOKE_SCRIPT, '          ')}
""".rstrip() + "\n"
SOURCE_README = """# CodeNess native CLI source

This directory contains the reviewed Windows native CLI source and its build
inputs. Builds use the pinned Rust 1.100.1 toolchain and the Windows MSVC build
tools. Rust 1.98 is the declared minimum, but this CI verifies the pinned version.

```powershell
cargo check --locked --all-features --lib --bins
cargo build --locked --release --all-features --bins
$targetDir = (cargo metadata --locked --no-deps --format-version 1 | ConvertFrom-Json).target_directory
& (Join-Path $targetDir 'release/codeness.exe') --help
& (Join-Path $targetDir 'release/codeness.exe') --version
```

Grep/Glob require ripgrep on PATH, or CODENESS_RIPGREP_PATH pointing to rg.exe.
Runtime configuration and credentials belong in the user's config directory.
The CLI display version follows package.json legacyVersion when present; the
release version is Cargo.toml package.version. SOURCE-MANIFEST.json records the
exported files and their SHA256 hashes. It excludes its own hash.
package.json contains embedded version metadata; this source payload has no npm
launcher or npm publishing entry point, and it does not require Node.js to build.

This production-only payload omits development fixtures and benchmark targets.
Library/binary unit tests and library doctests are disabled; full regression
tests belong to the development checkout. A zero-test Cargo invocation is not
acceptance evidence. Development tests, property tests, and their fixtures must
be run from the separate development checkout before publication.

CI checks the committed file set and hashes, stages those exact files into an
isolated source tree, checks and builds that tree with the pinned toolchain, and
verifies help and the exact display version. This proves the source payload
builds and starts; it does not replace behavioral, provider, or TUI testing.
The workflow does not upload build caches, test materials, or executables.
"""
GENERATED = frozenset({"README.md", ".gitignore", ".gitattributes", ".github/workflows/source.yml"})


class ExportError(ValueError):
    pass


def reject_links(path: Path) -> None:
    """Check the unresolved path and every ancestor, including Windows junctions."""
    for entry in (path, *path.parents):
        try:
            info = entry.lstat()
        except FileNotFoundError:
            continue
        if stat.S_ISLNK(info.st_mode) or (
            getattr(info, "st_file_attributes", 0)
            & getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0x400)
        ):
            raise ExportError(f"symlink/reparse-point paths are not allowed: {entry}")


def read_input(root: Path, relative: str) -> bytes:
    path = root / relative
    reject_links(path)
    if not path.is_file():
        raise ExportError(f"missing regular source input: {relative}")
    return path.read_bytes()


def source_manifest(text: str) -> str:
    # Cargo's section headers in this reviewed manifest occupy their own line.
    sections = re.split(r"(?m)(?=^\[)", text)
    kept = []
    for section in sections:
        header = section.splitlines()[0].strip() if section.splitlines() else ""
        if header == "[dev-dependencies]" or header == "[[bench]]":
            continue
        if "dev-dependencies" in header or header in {"[[test]]", "[[example]]"}:
            raise ExportError(f"unreviewed manifest section: {header}")
        flags = {
            "[package]": ("autotests", "autobenches", "autoexamples"),
            "[lib]": ("test", "doctest"),
            "[[bin]]": ("test",),
        }.get(header, ())
        for flag in flags:
            section = re.sub(rf"(?m)^[ \t]*{flag}[ \t]*=.*(?:\n|$)", "", section)
        if flags:
            section = section.replace(
                header + "\n", header + "\n" + "".join(f"{flag} = false\n" for flag in flags), 1
            )
        kept.append(section)
    result = "".join(kept)
    parsed = tomllib.loads(result)
    if parsed.get("bench") or parsed.get("dev-dependencies"):
        raise ExportError("source manifest retained development targets")
    for key in ("autotests", "autobenches", "autoexamples"):
        if parsed["package"].get(key) is not False:
            raise ExportError(f"source manifest must disable {key}")
    if "lib" in parsed and any(parsed["lib"].get(key) is not False for key in ("test", "doctest")):
        raise ExportError("source manifest must disable library unit tests and doctests")
    if any(target.get("test") is not False for target in parsed.get("bin", [])):
        raise ExportError("source manifest must disable binary unit tests")
    if not any(target.get("name") == "codeness" and target.get("path") == "rust/main.rs" for target in parsed.get("bin", [])):
        raise ExportError("source manifest must retain the production codeness binary")
    return result


def runtime_dependency_names(manifest: dict) -> set[str]:
    tables = [manifest.get("dependencies", {}), manifest.get("build-dependencies", {})]
    for target in manifest.get("target", {}).values():
        tables.extend([target.get("dependencies", {}), target.get("build-dependencies", {})])
    return {
        value.get("package", name) if isinstance(value, dict) else name
        for table in tables for name, value in table.items()
    }


def source_package(text: str) -> str:
    """Retain embedded version metadata without advertising an npm launcher."""
    package = json.loads(text)
    if not isinstance(package, dict):
        raise ExportError("package.json must contain a metadata object")
    for field in ("version", "legacyVersion"):
        value = package.get(field)
        if value is None and field == "legacyVersion":
            continue
        if not isinstance(value, str) or not value.strip() or any(ord(char) < 32 or ord(char) == 127 for char in value):
            raise ExportError(f"package.json needs a valid {field} string")
    kept = {
        key: value for key, value in package.items()
        if key in {"name", "version", "legacyVersion", "author", "repository", "bugs", "license", "os"}
    }
    kept["private"] = True
    kept["description"] = "Windows-only CodeNess native Rust CLI source metadata."
    return json.dumps(kept, indent=2, ensure_ascii=False) + "\n"


def source_lock(text: str, manifest: dict) -> str:
    """Keep pinned runtime dependency graph and strip development-only packages."""
    parts = re.split(r"(?m)(?=^\[\[package\]\])", text)
    packages = [tomllib.loads(part)["package"][0] for part in parts[1:]]
    identity = manifest["package"]
    roots = [i for i, pkg in enumerate(packages) if pkg["name"] == identity["name"] and pkg["version"] == identity["version"] and "source" not in pkg]
    if len(roots) != 1:
        raise ExportError("lockfile must identify exactly one local CLI package")
    root_index = roots[0]
    runtime_names = runtime_dependency_names(manifest)
    root_deps = [dep for dep in packages[root_index].get("dependencies", []) if dep.split()[0] in runtime_names]
    if {dep.split()[0] for dep in root_deps} != runtime_names:
        raise ExportError("lockfile does not cover the source manifest runtime dependencies")
    packages[root_index]["dependencies"] = root_deps
    root_text = parts[root_index + 1]
    replacement = "dependencies = [\n" + "".join(f" {json.dumps(dep)},\n" for dep in root_deps) + "]"
    root_text, count = re.subn(r"(?ms)^dependencies = \[.*?^\]", lambda _: replacement, root_text, count=1)
    if count != 1:
        raise ExportError("unsupported CLI lockfile dependency layout")
    parts[root_index + 1] = root_text
    by_name: dict[str, list[int]] = {}
    for i, package in enumerate(packages):
        by_name.setdefault(package["name"], []).append(i)
    pending, selected = [root_index], set()
    while pending:
        index = pending.pop()
        if index in selected:
            continue
        selected.add(index)
        for dependency in packages[index].get("dependencies", []):
            fields = dependency.split()
            candidates = by_name.get(fields[0], [])
            if len(fields) > 1:
                candidates = [i for i in candidates if packages[i]["version"] == fields[1]]
            if len(fields) > 2:
                source = " ".join(fields[2:]).strip("()")
                candidates = [i for i in candidates if packages[i].get("source") == source]
            if len(candidates) != 1:
                raise ExportError(f"ambiguous or missing locked dependency: {dependency}")
            pending.append(candidates[0])
    result = parts[0] + "".join(part for i, part in enumerate(parts[1:]) if i in selected)
    tomllib.loads(result)
    return result


def prepare_payload(root: Path) -> dict[str, bytes]:
    allowed = ROOT_INPUTS | ASSETS | RUNTIME_RS | PUBLISHED_SCRIPTS
    # The publication checkout pins text to LF. Hash those same bytes so a
    # Windows source checkout cannot invalidate the published manifest.
    payload = {
        name: read_input(root, name).decode("utf-8").replace("\r\n", "\n").encode("utf-8")
        for name in sorted(allowed)
    }
    manifest = source_manifest(payload["Cargo.toml"].decode("utf-8").replace("\r\n", "\n"))
    payload["Cargo.toml"] = manifest.encode()
    payload["Cargo.lock"] = source_lock(payload["Cargo.lock"].decode("utf-8"), tomllib.loads(manifest)).encode()
    payload["package.json"] = source_package(payload["package.json"].decode("utf-8")).encode()
    if tomllib.loads(payload["rust-toolchain.toml"].decode("utf-8"))["toolchain"]["channel"] != "1.100.1":
        raise ExportError("source export and CI must pin Rust 1.100.1 together")
    # Synthetic feature probes are test-only; no development fixture is shipped.
    perf_path = "rust/perf/mod.rs"
    if perf_path in payload:
        perf = payload[perf_path].decode("utf-8")
        old = '#[cfg(feature = "hot-path-probes")]'
        guarded = '#[cfg(all(test, feature = "hot-path-probes"))]'
        if perf.count(old) == 1 and guarded not in perf:
            perf = perf.replace(old, guarded)
        elif old in perf or perf.count(guarded) > 1:
            raise ExportError("hot-path test declaration changed; review source export")
        elif guarded not in perf and (
            "hot_paths" in perf
            or any(line.strip() and not line.lstrip().startswith("//!") for line in perf.splitlines())
        ):
            raise ExportError("unexpected code in production-only performance module")
        payload[perf_path] = perf.encode()
    payload.update({
        "README.md": SOURCE_README.encode(),
        ".gitignore": b"/target/\n*.exe\n*.pdb\n*.log\n",
        ".gitattributes": b"* text eol=lf\n",
        ".github/workflows/source.yml": SOURCE_CI.encode(),
    })
    if set(payload) != allowed | GENERATED:
        raise ExportError("unexpected source payload entry")
    return payload


def export_source(root: Path, destination: Path, storage_root: Path | None = None) -> dict:
    root, destination = root.absolute(), destination.absolute()
    storage_root = (STORAGE_ROOT if storage_root is None else storage_root).absolute()
    reject_links(root)
    reject_links(destination)
    reject_links(storage_root)
    root, destination, storage = root.resolve(), destination.resolve(), storage_root.resolve()
    if not destination.is_relative_to(storage) or destination == storage:
        raise ExportError(f"destination must be a new directory below {storage}")
    if destination.is_relative_to(root) or root.is_relative_to(destination):
        raise ExportError("source export must not overlap the development checkout")
    if any(part.lower() in {"target", ".git", "cargo-home", "node_modules"} for part in destination.relative_to(storage).parts):
        raise ExportError("destination must not be a build/cache/runtime directory")
    if destination.exists():
        raise ExportError("destination already exists; source exports are never overwritten")
    payload = prepare_payload(root)
    record = {
        "schema_version": 1,
        "files": {name: hashlib.sha256(data).hexdigest() for name, data in sorted(payload.items())},
        "transformations": ["production-only Cargo targets/dependency graph", "test-only hot-path feature declaration"],
    }
    destination.mkdir(parents=True, exist_ok=False)
    for name, data in payload.items():
        path = destination / name
        path.parent.mkdir(parents=True, exist_ok=True)
        with path.open("xb") as output:
            output.write(data)
    with (destination / "SOURCE-MANIFEST.json").open("x", encoding="utf-8", newline="\n") as output:
        json.dump(record, output, indent=2, sort_keys=True)
        output.write("\n")
    return {"destination": str(destination), "files": len(payload) + 1}


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("destination", type=Path)
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parent.parent)
    parser.add_argument("--storage-root", type=Path, default=STORAGE_ROOT)
    args = parser.parse_args()
    try:
        print(json.dumps(export_source(args.root, args.destination, args.storage_root), sort_keys=True))
    except (ExportError, OSError, ValueError) as error:
        parser.exit(1, f"export-source: {error}\n")


if __name__ == "__main__":
    main()
