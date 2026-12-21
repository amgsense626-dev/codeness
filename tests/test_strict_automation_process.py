"""Process probes for startup policy, with synthetic local extension fixtures.

Run against an explicit candidate with --binary and --output-root. Unittest
discovery exercises the fixture protocols without requiring a built CLI.
"""
from __future__ import annotations

import argparse
from contextlib import contextmanager
from datetime import datetime, timezone
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shlex
import subprocess
import sys
import tempfile
from threading import Thread
import time
import unittest
from urllib.request import Request, urlopen


ROOT = Path(__file__).resolve().parents[1]
MANAGED = Path("E:/claudex/test")
SCRIPT = Path(__file__).resolve()
READ_MARKER = "STRICT_PROCESS_READ_OK"
FINAL_MARKER = "STRICT_PROCESS_COMPLETE"
PRIVATE_NAME = "STRICT_PROCESS_PRIVATE_TOKEN"
PRIVATE_VALUE = "synthetic-private-token"
OPERATOR_MODEL = "synthetic-operator-model"
PROJECT_MODEL = "synthetic-project-model"
CASES = (
    {"name": "compatible_untrusted", "extensions": True, "hooks": True},
    {"name": "default_shared_config_home_auto_memory", "trusted": True,
     "extensions": True, "hooks": True, "default_shared_home": True,
     "expected_model": PROJECT_MODEL, "lsp": False, "skip_extension_assertions": True},
    {"name": "same_config_home_auto_memory", "trusted": True,
     "extensions": True, "hooks": True, "same_config_home": True, "lsp": False},
    {"name": "strict_untrusted_flag", "flags": ["--strict-automation"]},
    {"name": "strict_untrusted_environment", "environment": {"CODENESS_STRICT_AUTOMATION": "yes"}},
    {"name": "strict_trusted", "flags": ["--strict-automation"], "trusted": True,
     "extensions": True, "hooks": True},
    {"name": "strict_allowlisted_inheritance", "flags": ["--strict-automation"],
     "environment": {"CODENESS_SUBPROCESS_ENV_ALLOWLIST": PRIVATE_NAME}, "private_inherited": True},
    {"name": "strict_headless_trusted", "flags": ["--strict-headless"], "trusted": True},
    {"name": "strict_mcp_config_sources", "flags": ["--strict-mcp-config"],
     "trusted": True, "extensions": True, "strict_mcp_config": True},
    {"name": "invalid_strict_environment",
     "environment": {"CODENESS_STRICT_AUTOMATION": "invalid"}, "error": "configuration_error"},
    {"name": "invalid_subprocess_allowlist", "flags": ["--strict-automation"],
     "environment": {"CODENESS_SUBPROCESS_ENV_ALLOWLIST": "bad-name"},
     "error": "invalid subprocess environment allowlist"},
    {"name": "required_value_cannot_consume_strict_switch",
     "arguments": ["--model", "--strict-automation", "--help"],
     "error": "option argument missing before '--strict-automation'"},
    {"name": "strict_headless_rejects_subcommands",
     "arguments": ["--strict-headless", "provider", "info"],
     "error": "--strict-headless is only available for a session"},
)


def digest(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def write_json(path: Path, value: object) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")


def isolated_environment(runtime: Path) -> dict[str, str]:
    environment = os.environ.copy()
    for name in tuple(environment):
        upper = name.upper()
        if (upper.startswith(("CODENESS_", "CLAUDE_", "ANTHROPIC_", "OPENAI_", "ENABLE_"))
                or upper.endswith(("_KEY", "_TOKEN", "_SECRET"))
                or upper in {"HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "USER_TYPE",
                             "PYTHONHOME", "PYTHONPATH", "NODE_OPTIONS"}):
            environment.pop(name, None)
    directories = {
        "HOME": runtime / "home", "USERPROFILE": runtime / "home",
        "APPDATA": runtime / "home/AppData/Roaming",
        "LOCALAPPDATA": runtime / "home/AppData/Local",
        "CODENESS_CONFIG_DIR": runtime / "config",
        "CLAUDE_CONFIG_DIR": runtime / "legacy-config",
        "CLAUDE_CODE_MANAGED_SETTINGS_PATH": runtime / "managed",
        "XDG_CONFIG_HOME": runtime / "xdg/config",
        "XDG_STATE_HOME": runtime / "xdg/state",
        "XDG_CACHE_HOME": runtime / "xdg/cache",
        "XDG_DATA_HOME": runtime / "xdg/data",
        "TEMP": runtime / "tmp", "TMP": runtime / "tmp", "TMPDIR": runtime / "tmp",
    }
    for name, directory in directories.items():
        directory.mkdir(parents=True, exist_ok=True)
        environment[name] = str(directory)
    environment.update({
        "USER_TYPE": "ant", "CODENESS_API_KEY": "synthetic-local-key",
        "OPENAI_API_KEY": "synthetic-local-key", "ENABLE_LSP_TOOL": "1",
        "ENABLE_TOOL_SEARCH": "false", "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
        "CLAUDE_CODE_EXIT_AFTER_FIRST_RENDER": "1", "NO_PROXY": "127.0.0.1,localhost",
        "no_proxy": "127.0.0.1,localhost", PRIVATE_NAME: PRIVATE_VALUE,
        "STRICT_PROCESS_SAFE_MARKER": "synthetic-safe-marker",
    })
    return environment


def fixture_command(kind: str, marker: Path) -> list[str]:
    return [sys.executable, "-B", str(SCRIPT), kind, str(marker)]


def hook_command(marker: Path) -> str:
    arguments = fixture_command("--hook-child", marker)
    if os.name == "nt":
        return "cmd.exe /C " + subprocess.list2cmdline(arguments)
    return shlex.join(arguments)


def hook_settings(marker: Path) -> dict:
    return {"SessionStart": [{"hooks": [{"type": "command", "command": hook_command(marker),
            "shell": "powershell" if os.name == "nt" else "bash", "timeout": 10}]}]}


def rpc_result(request: dict) -> object:
    method = request.get("method")
    if method == "initialize":
        return {"protocolVersion": request.get("params", {}).get("protocolVersion", "2025-03-26"),
                "capabilities": {"tools": {}, "documentSymbolProvider": True},
                "serverInfo": {"name": "strict-process-fixture", "version": "1"}}
    if method == "tools/list":
        return {"tools": []}
    if method == "resources/list":
        return {"resources": []}
    if method == "prompts/list":
        return {"prompts": []}
    if method == "textDocument/documentSymbol":
        return []
    return None


def child_process(kind: str, marker: Path) -> int:
    write_json(marker, {"private_inherited": os.environ.get(PRIVATE_NAME) == PRIVATE_VALUE,
                        "safe_inherited": os.environ.get("STRICT_PROCESS_SAFE_MARKER") == "synthetic-safe-marker"})
    if kind == "--hook-child":
        print("{}")
        return 0
    if kind == "--headers-child":
        print(json.dumps({"X-Strict-Process": "synthetic-header"}))
        return 0
    reader, writer = sys.stdin.buffer, sys.stdout.buffer
    while True:
        if kind == "--mcp-child":
            raw = reader.readline()
        else:
            headers = {}
            while line := reader.readline():
                if line in (b"\r\n", b"\n"):
                    break
                name, value = line.decode("ascii").split(":", 1)
                headers[name.lower()] = value.strip()
            raw = reader.read(int(headers.get("content-length", "0")))
        if not raw:
            return 0
        request = json.loads(raw)
        if request.get("method") == "exit":
            return 0
        if "id" not in request:
            continue
        response = json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": rpc_result(request)}).encode()
        frame = (response + b"\n") if kind == "--mcp-child" else (
            f"Content-Length: {len(response)}\r\n\r\n".encode() + response)
        writer.write(frame)
        writer.flush()


@contextmanager
def local_backend(fixture: Path, record: dict):
    class Handler(BaseHTTPRequestHandler):
        def send_json(self, status: int, value: object) -> None:
            encoded = json.dumps(value).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(encoded)))
            self.end_headers()
            self.wfile.write(encoded)

        def do_POST(self) -> None:
            request = json.loads(self.rfile.read(int(self.headers.get("Content-Length", "0"))))
            if self.path == "/mcp":
                record["http_mcp"].append({"method": request.get("method"),
                    "dynamic_header": self.headers.get("X-Strict-Process") == "synthetic-header"})
                if "id" in request:
                    self.send_json(200, {"jsonrpc": "2.0", "id": request["id"], "result": rpc_result(request)})
                else:
                    self.send_response(202)
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                return
            if self.path != "/v1/chat/completions":
                self.send_json(404, {"error": "unexpected synthetic endpoint"})
                return
            names = [tool.get("function", {}).get("name") for tool in request.get("tools", [])]
            receipts = record["model_requests"]
            receipts.append({"path": self.path, "model": request.get("model"), "tool_names": names,
                "read_result": any(READ_MARKER in json.dumps(message.get("content"))
                    for message in request.get("messages", []) if message.get("role") == "tool")})
            if len(receipts) == 1:
                calls = [{"id": "call-read-fixture", "type": "function", "function": {"name": "Read",
                    "arguments": json.dumps({"file_path": str(fixture)})}}]
                if "LSP" in names:
                    calls.append({"id": "call-lsp-fixture", "type": "function", "function": {"name": "LSP",
                        "arguments": json.dumps({"operation": "documentSymbol", "filePath": str(fixture),
                                                "line": 1, "character": 1})}})
                message = {"role": "assistant", "content": None, "tool_calls": calls}
                finish = "tool_calls"
            else:
                message, finish = {"role": "assistant", "content": FINAL_MARKER}, "stop"
            self.send_json(200, {"id": "chatcmpl-strict-process", "object": "chat.completion",
                "created": 1, "model": request.get("model"),
                "choices": [{"index": 0, "message": message, "finish_reason": finish}],
                "usage": {"prompt_tokens": 8, "completion_tokens": 1, "total_tokens": 9}})

        def do_GET(self) -> None:
            self.send_json(405, {"error": "synthetic server uses POST"})

        def log_message(self, _format: str, *_arguments: object) -> None:
            pass

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield f"http://127.0.0.1:{server.server_port}"
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)


def prepare_fixtures(root: Path, environment: dict[str, str], endpoint: str, case: dict) -> tuple[Path, list[str]]:
    workspace = root / "workspace"
    workspace.mkdir()
    markers = root / "markers"
    markers.mkdir()
    fixture = workspace / "fixture.txt"
    fixture.write_text(READ_MARKER + "\n", encoding="utf-8")
    config = Path(environment.get("CODENESS_CONFIG_DIR", Path(environment["USERPROFILE"]) / ".codeness"))
    write_json(config / "config.json", {"projects": {workspace.as_posix(): {
        "hasTrustDialogAccepted": case.get("trusted", False)}}})
    write_json(config / "settings.json", {"model": OPERATOR_MODEL, "enableAllProjectMcpServers": True,
                                          "hooks": hook_settings(markers / "user-hook.json")})
    write_json(workspace / ".claude/settings.json", {"model": PROJECT_MODEL,
        "hooks": hook_settings(markers / "project-hook.json")})
    stdio = fixture_command("--mcp-child", markers / "project-mcp.json")
    helper = fixture_command("--headers-child", markers / "headers-helper.json")
    write_json(workspace / ".mcp.json", {"mcpServers": {
        "project-stdio": {"command": stdio[0], "args": stdio[1:]},
        "project-http": {"type": "http", "url": endpoint + "/mcp",
                         "headersHelper": subprocess.list2cmdline(helper)},
    }})
    plugin = root / "plugin"
    lsp = fixture_command("--lsp-child", markers / "lsp.json")
    write_json(plugin / ".claude-plugin/plugin.json", {"name": "strict-process-plugin", "version": "1.0.0"})
    write_json(plugin / ".lsp.json", {"fixture": {"command": lsp[0], "args": lsp[1:],
            "extensionToLanguage": {".txt": "plaintext"}, "transport": "stdio",
            "startupTimeout": 3000, "shutdownTimeout": 1000}})
    write_json(plugin / "hooks/hooks.json", {"hooks": hook_settings(markers / "plugin-hook.json")})
    manual = fixture_command("--mcp-child", markers / "explicit-mcp.json")
    explicit = root / "operator-mcp.json"
    write_json(explicit, {"mcpServers": {"operator-stdio": {"command": manual[0], "args": manual[1:]}}})
    arguments = ["-p", "Read the fixture and inspect its symbols using the available local tools.",
        "--no-session-persistence", "--max-turns", "3", "--output-format", "text",
        "--provider", "openai", "--api-format", "openai", "--base-url", endpoint + "/v1",
        "--setting-sources=user,project,local", "--plugin-dir", str(plugin), "--mcp-config", str(explicit)]
    return fixture, arguments


def check_case(case: dict, record: dict, root: Path) -> None:
    output = record["process"]
    markers = root / "markers"
    if "error" in case:
        assert output["exit_code"] != 0, "expected startup refusal"
        assert case["error"] in output["stderr"], output["stderr"]
        assert not record["model_requests"], "refused startup reached the provider"
        assert not record["http_mcp"], "refused startup reached HTTP MCP"
        assert not list(markers.iterdir()), "refused startup executed an extension"
        return
    assert output["exit_code"] == 0, output["stderr"]
    assert FINAL_MARKER in output["stdout"], "local task did not finish"
    assert "--no-session-persistence" in output["arguments"], "fixture must exercise non-persisting mode"
    runtime = root / "runtime"
    if case.get("default_shared_home"):
        data_root = Path(record["default_home"]) / ".codeness" / "data"
        memory_root = Path(record["default_home"]) / ".codeness" / "projects"
        assert any(path.name == "memory" and path.is_dir()
                   for path in memory_root.glob("*/memory")), "default auto-memory directory was not initialized"
    else:
        data_root = runtime / "config/data"
    persisted_sessions = []
    for directory in (
        data_root / "sessions",
        data_root / "projects",
        runtime / "legacy-config/projects",
    ):
        if directory.is_dir():
            persisted_sessions.extend(directory.rglob("*.json"))
            persisted_sessions.extend(directory.rglob("*.jsonl"))
    assert not persisted_sessions, f"--no-session-persistence wrote session records: {persisted_sessions}"
    requests = record["model_requests"]
    assert len(requests) == 2, f"expected two model requests, got {len(requests)}"
    extensions = case.get("extensions", False)
    expected_model = case.get("expected_model", PROJECT_MODEL if extensions else OPERATOR_MODEL)
    assert all(request["model"] == expected_model for request in requests), "settings source selection differs"
    if not case.get("skip_extension_assertions", False):
        assert "Read" in requests[0]["tool_names"] and requests[1]["read_result"], "built-in Read did not complete"
        assert ("LSP" in requests[0]["tool_names"]) == case.get("lsp", extensions), "LSP advertising gate differs"
        project_mcp = case.get("project_mcp", not case.get("strict_mcp_config", False) and extensions)
        for name in ("project-hook", "plugin-hook"):
            assert (markers / f"{name}.json").is_file() == extensions, f"{name} execution differs"
        assert (markers / "lsp.json").is_file() == case.get("lsp", extensions), "lsp execution differs"
        for name in ("project-mcp", "headers-helper"):
            assert (markers / f"{name}.json").is_file() == project_mcp, f"{name} execution differs"
        user_hooks = case.get("hooks", not case.get("trusted", False))
        assert (markers / "user-hook.json").is_file() == user_hooks, "operator hook policy differs"
        explicit = json.loads((markers / "explicit-mcp.json").read_text(encoding="utf-8"))
        assert explicit["safe_inherited"], "safe subprocess environment was lost"
        assert explicit["private_inherited"] == case.get("private_inherited", False), "subprocess secret policy differs"
        assert bool(record["http_mcp"]) == project_mcp, "project HTTP MCP discovery differs"
        assert all(item["dynamic_header"] for item in record["http_mcp"]), "headers helper result was not sent"
        if case.get("strict_mcp_config"):
            assert not (markers / "project-mcp.json").exists(), "strict MCP config loaded auto-discovered project MCP"
            assert (markers / "explicit-mcp.json").is_file(), "strict MCP config dropped the explicit --mcp-config server"


def run_matrix(binary: Path, output_root: Path, selected: set[str], expected_revision: str | None, expected_dirty: str | None) -> dict:
    binary = binary.resolve(strict=True)
    output_root.mkdir(parents=True, exist_ok=False)
    receipt = {"schema_version": 1, "started_utc": datetime.now(timezone.utc).isoformat(),
        "binary": str(binary), "binary_sha256": digest(binary), "harness_sha256": digest(SCRIPT),
        "expected_revision": expected_revision, "expected_dirty": expected_dirty,
        "source_hashes": {name: digest(ROOT / name) for name in ("rust/main.rs", "rust/headless_policy.rs",
             "rust/startup_environment.rs", "rust/hooks.rs", "rust/mcp/legacy.rs", "rust/plugins.rs")},
        "cases": [], "status": "failed"}
    if expected_revision is not None:
        info = subprocess.run([str(binary), "--build-info"], capture_output=True, text=True, encoding="utf-8",
                              timeout=15, check=False, env=isolated_environment(output_root / "metadata-runtime"))
        receipt["build_info"] = {"exit_code": info.returncode, "stdout": info.stdout, "stderr": info.stderr}
        assert info.returncode == 0 and f"Source revision: {expected_revision}" in info.stdout, "binary revision differs"
        if expected_dirty is not None:
            assert f"Working tree at build: {expected_dirty}" in info.stdout, "binary dirty metadata differs"
    for case in CASES:
        if selected and case["name"] not in selected:
            continue
        root = output_root / case["name"]
        environment = isolated_environment(root / "runtime")
        if case.get("default_shared_home"):
            default_home = root / "runtime/default-home"
            default_home.mkdir(parents=True, exist_ok=True)
            environment["USERPROFILE"] = str(default_home)
            environment["HOME"] = str(default_home)
            environment.pop("CODENESS_CONFIG_DIR", None)
            environment.pop("CLAUDE_CONFIG_DIR", None)
        environment.update(case.get("environment", {}))
        if case.get("same_config_home"):
            environment["CLAUDE_CONFIG_DIR"] = environment["CODENESS_CONFIG_DIR"]
        record = {"name": case["name"], "model_requests": [], "http_mcp": [], "status": "failed"}
        if case.get("default_shared_home"):
            record["default_home"] = str(default_home)
        with local_backend(root / "workspace/fixture.txt", record) as endpoint:
            _fixture, arguments = prepare_fixtures(root, environment, endpoint, case)
            arguments = case.get("arguments", arguments + case.get("flags", []))
            started = time.perf_counter()
            try:
                result = subprocess.run([str(binary), *arguments], cwd=root / "workspace", env=environment,
                    stdin=subprocess.DEVNULL, capture_output=True, text=True, encoding="utf-8", errors="replace",
                    timeout=75, check=False)
                record["process"] = {"arguments": arguments, "exit_code": result.returncode,
                    "stdout": result.stdout, "stderr": result.stderr,
                    "elapsed_ms": round((time.perf_counter() - started) * 1000, 3)}
                check_case(case, record, root)
                record["status"] = "passed"
            except (AssertionError, OSError, subprocess.TimeoutExpired) as error:
                record["error"] = f"{type(error).__name__}: {error}"
        write_json(root / "receipt.json", record)
        receipt["cases"].append(record)
        write_json(output_root / "receipt.json", receipt)
    assert digest(binary) == receipt["binary_sha256"], "binary changed during process probes"
    receipt["finished_utc"] = datetime.now(timezone.utc).isoformat()
    receipt["status"] = "passed" if receipt["cases"] and all(case["status"] == "passed" for case in receipt["cases"]) else "failed"
    write_json(output_root / "receipt.json", receipt)
    return receipt


class StrictAutomationFixtureTests(unittest.TestCase):
    def setUp(self):
        MANAGED.mkdir(parents=True, exist_ok=True)
        self.temporary = tempfile.TemporaryDirectory(prefix="strict-process-fixture-", dir=MANAGED)
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)

    def test_child_protocols_respond_to_initialize_and_symbol_queries(self):
        messages = [{"jsonrpc": "2.0", "id": 1, "method": "initialize",
                     "params": {"protocolVersion": "2025-03-26"}},
                    {"jsonrpc": "2.0", "id": 2, "method": "textDocument/documentSymbol"}]
        for kind in ("--mcp-child", "--lsp-child"):
            with self.subTest(kind=kind):
                frames = []
                for message in messages:
                    raw = json.dumps(message).encode()
                    frames.append(raw + b"\n" if kind == "--mcp-child" else
                                  f"Content-Length: {len(raw)}\r\n\r\n".encode() + raw)
                marker = self.root / (kind + ".json")
                result = subprocess.run(fixture_command(kind, marker), input=b"".join(frames),
                                        capture_output=True, timeout=10, check=False)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn(b'"id": 1', result.stdout)
                self.assertIn(b'"id": 2, "result": []', result.stdout)
                self.assertTrue(marker.is_file())

    def test_local_backend_drives_read_and_lsp_only_when_advertised(self):
        record = {"model_requests": [], "http_mcp": []}
        with local_backend(self.root / "fixture.txt", record) as endpoint:
            payload = {"model": OPERATOR_MODEL, "messages": [],
                       "tools": [{"function": {"name": name}} for name in ("Read", "LSP")]}
            request = Request(endpoint + "/v1/chat/completions", json.dumps(payload).encode(),
                              {"Content-Type": "application/json"})
            with urlopen(request, timeout=5) as response:
                result = json.load(response)
        names = [call["function"]["name"] for call in result["choices"][0]["message"]["tool_calls"]]
        self.assertEqual(names, ["Read", "LSP"])
        self.assertEqual(record["model_requests"][0]["model"], OPERATOR_MODEL)

    def test_environment_and_settings_fixtures_stay_in_the_managed_root(self):
        environment = isolated_environment(self.root / "runtime")
        fixture, arguments = prepare_fixtures(self.root, environment, "http://127.0.0.1:1", CASES[0])
        self.assertEqual(fixture.read_text(), READ_MARKER + "\n")
        self.assertIn("--plugin-dir", arguments)
        for name in ("HOME", "USERPROFILE", "CODENESS_CONFIG_DIR", "TEMP", "TMP", "TMPDIR"):
            self.assertTrue(Path(environment[name]).is_relative_to(self.root))
        project = json.loads((self.root / "workspace/.claude/settings.json").read_text())
        self.assertEqual(project["model"], PROJECT_MODEL)


def main() -> int:
    if len(sys.argv) == 3 and sys.argv[1] in {"--mcp-child", "--lsp-child", "--hook-child", "--headers-child"}:
        return child_process(sys.argv[1], Path(sys.argv[2]))
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--output-root", required=True, type=Path)
    parser.add_argument("--expected-revision")
    parser.add_argument("--expected-dirty", choices=("true", "false"))
    parser.add_argument("--cases", default="", help="Comma-separated subset of the registered case names")
    args = parser.parse_args()
    selected = set(filter(None, args.cases.split(",")))
    unknown = selected - {case["name"] for case in CASES}
    if unknown:
        parser.error(f"unknown case names: {sorted(unknown)}")
    receipt = run_matrix(args.binary, args.output_root.resolve(), selected, args.expected_revision, args.expected_dirty)
    print(json.dumps({"status": receipt["status"], "binary_sha256": receipt["binary_sha256"],
                      "passed": sum(case["status"] == "passed" for case in receipt["cases"]),
                      "total": len(receipt["cases"]), "receipt": str(args.output_root / "receipt.json")}))
    return 0 if receipt["status"] == "passed" else 1


if __name__ == "__main__":
    raise SystemExit(main())
