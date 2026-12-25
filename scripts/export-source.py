#!/usr/bin/env python3
"""Export the reviewed native CLI source payload; never build, push, or overwrite."""

from __future__ import annotations

import argparse
import hashlib
import importlib.util
import json
import re
import stat
import tomllib
from pathlib import Path


STORAGE_ROOT = Path(r"E:\codeness\test")
ROOT_INPUTS = frozenset({"Cargo.toml", "Cargo.lock", "build.rs", "package.json", "rust-toolchain.toml", "LICENSE"})
PUBLISHED_SCRIPTS = frozenset({
    "scripts/archive-source.py", "scripts/disk.ps1", "scripts/export-source.py",
    "scripts/tracked_doc_inventory.py", "scripts/check_security_review.py",
})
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
rust/async_host.rs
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
rust/bootstrap_response.rs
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
rust/codeness_config.rs
rust/collapse_read_search.rs
rust/command_history/database.rs
rust/command_history/export.rs
rust/command_history/fuzzy_search.rs
rust/command_history/mod.rs
rust/command_history/statistics.rs
rust/command_queue.rs
rust/command_registry.rs
rust/commands.rs
rust/commands_completion.rs
rust/commands_sandbox.rs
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
rust/config_transaction.rs
rust/context.rs
rust/context_analysis.rs
rust/context_breakdown.rs
rust/credential_document.rs
rust/custom_api_storage.rs
rust/deep_link.rs
rust/deployment_limits.rs
rust/diagnostics.rs
rust/direct_connect.rs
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
rust/headless_policy.rs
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
rust/jsonc.rs
rust/legacy_config.rs
rust/legacy_sidecar.rs
rust/lib.rs
rust/lifecycle.rs
rust/list_sessions.rs
rust/logging.rs
rust/lsp_diagnostics.rs
rust/main.rs
rust/markdown_config.rs
rust/mcp/elicitation_validation.rs
rust/mcp/legacy.rs
rust/mcp/mod.rs
rust/mcp_claudeai.rs
rust/mcp_claudeai_response.rs
rust/mcp_registry.rs
rust/memory_file_detection.rs
rust/messages.rs
rust/model_catalog.rs
rust/model_runtime.rs
rust/model_tiers.rs
rust/model_tiers/routes.rs
rust/mtls.rs
rust/native_installer.rs
rust/output.rs
rust/output_styles.rs
rust/perf/mod.rs
rust/permission_mode.rs
rust/permission_prompt.rs
rust/permission_rules.rs
rust/permission_updates.rs
rust/permissions.rs
rust/plan_file.rs
rust/plan_mode_state.rs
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
rust/proxy_bypass.rs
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
rust/skill_source.rs
rust/skills.rs
rust/slash.rs
rust/startup_settings.rs
rust/startup_environment.rs
rust/startup_dispatch.rs
rust/stats_aggregate.rs
rust/streaming_tool_executor.rs
rust/structured_io.rs
rust/subagent_runner.rs
rust/subprocess_env.rs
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
rust/tip_persistence.rs
rust/token_budget.rs
rust/token_count.rs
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
rust/tools/call_scheduling.rs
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
rust/tools/worktree_safety.rs
rust/tools/worktree_session.rs
rust/transport_deadline.rs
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
rust/tty/effort_picker.rs
rust/tty/export_dialog.rs
rust/tty/feedback_dialog.rs
rust/tty/file_suggestions.rs
rust/tty/global_search.rs
rust/tty/hooks_dialog.rs
rust/tty/hyperlinks.rs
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
rust/tty/mouse_gate.rs
rust/tty/multiline.rs
rust/tty/pending_effort.rs
rust/tty/permissions_dialog.rs
rust/tty/plugin_manager.rs
rust/tty/preview_display.rs
rust/tty/preview_text.rs
rust/tty/progress_throttle.rs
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
rust/turn_preferences.rs
rust/update_command.rs
rust/upstream_proxy.rs
rust/validation.rs
rust/verification.rs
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
rust/worktree_git.rs
rust/workspace_trust.rs
rust/workspaces.rs
""".split())
# These reviewed files are the single source of publication prose/config.
# Copy their current bytes rather than maintaining a second embedded workflow
# or README that can silently overwrite a reviewed change on the next export.
PUBLICATION_INPUTS = frozenset({
    "README.md", ".gitignore", ".gitattributes", ".github/workflows/source.yml",
    "CONTRIBUTING.md", "docs/licensing-options.md", "docs/product-capabilities.md",
    "docs/developer-architecture.md",
})


class ExportError(ValueError):
    pass


def strict_json_loads(value: str | bytes):
    """Use the reviewed archiver's shared duplicate-key-rejecting JSON loader."""
    archive_path = Path(__file__).with_name("archive-source.py")
    reject_links(archive_path)
    spec = importlib.util.spec_from_file_location("source_archive_json", archive_path)
    if spec is None or spec.loader is None:
        raise ExportError("cannot load strict JSON parser from archive-source.py")
    archive = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(archive)
    return archive.strict_json_loads(value)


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
        missing_flags = []
        for flag in flags:
            section, count = re.subn(rf"(?m)^([ \t]*){flag}[ \t]*=[^\n]*", rf"\g<1>{flag} = false", section)
            if count == 0:
                missing_flags.append(flag)
        if missing_flags:
            section = section.replace(
                header + "\n", header + "\n" + "".join(f"{flag} = false\n" for flag in missing_flags), 1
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
    package = strict_json_loads(text)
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
        if key in {"name", "version", "legacyVersion", "description", "private", "author", "repository", "bugs", "license", "os"}
    }
    kept["private"] = True
    kept["description"] = "Windows-only CodeNess native Rust CLI source metadata."
    if kept == package:
        return text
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
    allowed = ROOT_INPUTS | ASSETS | RUNTIME_RS | PUBLISHED_SCRIPTS | PUBLICATION_INPUTS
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
    if set(payload) != allowed:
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
    managed = {"target", ".git", "cargo-home", "cargo-target-codeness", "sccache", "tmp", "workspace-control", "node_modules"}
    if any(part.rstrip(" .").lower() in managed for part in destination.relative_to(storage).parts):
        raise ExportError("destination must not be a build/cache/runtime directory")
    if destination.exists():
        raise ExportError("destination already exists; source exports are never overwritten")
    payload = prepare_payload(root)
    record = {
        "schema_version": 1,
        "files": {name: hashlib.sha256(data).hexdigest() for name, data in sorted(payload.items())},
        "transformations": ["production-only Cargo targets/dependency graph", "test-only hot-path feature declaration",
                            "reviewed publication docs/config/scripts copied without embedded templates"],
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
