"""Magpie/CodeNess smoke with disposable state and loopback-only HTTP."""
from __future__ import annotations

import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import threading

PLUGIN = Path(__file__).resolve().parent


class Fixture(BaseHTTPRequestHandler):
    requests: list[dict] = []

    def log_message(self, *_args):
        pass

    def reply(self, status, value):
        body = json.dumps(value).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path.rstrip("/") == "/v1/models":
            self.reply(200, {"data": [
                {"id": name, "context_window": 32768, "max_output_tokens": 4096}
                for name in ("fixture/model-one", "fixture/model-two")
            ]})
        else:
            self.reply(404, {"error": {"message": "unknown synthetic fixture path"}})

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        if not 0 <= length <= 4 * 1024 * 1024:
            self.reply(413, {"error": {"message": "synthetic fixture body limit"}})
            return
        body = json.loads(self.rfile.read(length))
        if self.path.endswith("/count_tokens"):
            self.reply(200, {"input_tokens": 8})
            return
        if self.path.split("?", 1)[0] != "/v1/messages":
            self.reply(404, {"error": {"message": f"unknown synthetic fixture path: {self.path}"}})
            return
        self.requests.append({"path": self.path, "model": body.get("model"),
                              "key": self.headers.get("x-api-key"),
                              "authorization": self.headers.get("Authorization"),
                              "native_header": self.headers.get("X-Native-Sentinel")})
        message = {"id": "msg_fixture", "type": "message", "role": "assistant",
                   "model": body["model"], "content": [{"type": "text", "text": "fixture-ok"}],
                   "stop_reason": "end_turn", "usage": {"input_tokens": 8, "output_tokens": 3}}
        if not body.get("stream"):
            self.reply(200, message)
            return
        start = {**message, "content": [], "stop_reason": None}
        events = [
            ("message_start", {"type": "message_start", "message": start}),
            ("content_block_start", {"type": "content_block_start", "index": 0,
                                     "content_block": {"type": "text", "text": ""}}),
            ("content_block_delta", {"type": "content_block_delta", "index": 0,
                                     "delta": {"type": "text_delta", "text": "fixture-ok"}}),
            ("content_block_stop", {"type": "content_block_stop", "index": 0}),
            ("message_delta", {"type": "message_delta", "delta": {"stop_reason": "end_turn"},
                               "usage": {"output_tokens": 3}}),
            ("message_stop", {"type": "message_stop"}),
        ]
        data = "".join(f"event: {event}\ndata: {json.dumps(value)}\n\n" for event, value in events).encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def run(magpie: Path, codeness: Path, scratch: Path):
    with tempfile.TemporaryDirectory(prefix="magpie-codeness-", dir=scratch) as temporary:
        root = Path(temporary)
        host = root / "host"
        home = root / "home"
        workspace = root / "workspace with spaces"
        tmp = root / "tmp"
        for directory in (host, home, workspace, tmp):
            directory.mkdir()
        executable = host / "magpie.exe"
        shutil.copyfile(magpie, executable)
        tested_codeness = host / "codeness.exe"
        shutil.copyfile(codeness, tested_codeness)
        (host / ".portable").write_text("", encoding="utf-8")
        env = {name: value for name, value in os.environ.items()
               if name.upper() in {"PATH", "SYSTEMROOT", "WINDIR", "COMSPEC", "PATHEXT", "OS",
                                   "PROGRAMFILES", "PROGRAMFILES(X86)", "PROGRAMW6432",
                                   "NUMBER_OF_PROCESSORS", "PROCESSOR_ARCHITECTURE"}}
        env.update(HOME=str(home), USERPROFILE=str(home), APPDATA=str(home / "appdata"),
                   LOCALAPPDATA=str(home / "local"), XDG_CONFIG_HOME=str(home / "config"),
                   XDG_CACHE_HOME=str(home / "cache"), XDG_STATE_HOME=str(home / "state"),
                   TEMP=str(tmp), TMP=str(tmp), TMPDIR=str(tmp), CODENESS_CONFIG_DIR=str(home / ".codeness"),
                   CLAUDE_CONFIG_DIR=str(home / "legacy-read-only"), NO_PROXY="*", no_proxy="*",
                   MAGPIE_NO_ACCOUNTS="1", MAGPIE_NO_KEYCHAIN="1", DO_NOT_TRACK="1", MAGPIE_NO_STATS="1")
        env["PATH"] = str(host) + os.pathsep + env.get("PATH", "")
        native = home / ".codeness/config.json"
        native.parent.mkdir()
        native.write_text(json.dumps({"env": {
            "codeness_api_key": "synthetic-native-env-key",
            "anthropic_model": "native-old-model",
            "anthropic_custom_headers": "X-Native-Sentinel: native-env-only",
            "claude_code_use_bedrock": "1"
        }, "current_provider_id": "own", "providers": [{
            "id": "own", "api_format": "openai", "provider": "openai", "model": "native-old-model",
            "base_url": "http://127.0.0.1:9/v1", "api_key_env": "NATIVE_FIXTURE_KEY",
            "headers": {"X-Native-Sentinel": "native-only"}}]}), encoding="utf-8")
        route = native.with_name("magpie.json")
        original_route = {"unknown": {"keep": True}, "model": "old/model", "env": {"KEEP": "old"}}
        route.write_text(json.dumps(original_route), encoding="utf-8")
        Fixture.requests = []
        server = ThreadingHTTPServer(("127.0.0.1", 0), Fixture)
        server.daemon_threads = True
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        env["MAGPIE_ADDR"] = f"127.0.0.1:{server.server_port}"

        def command(*args):
            result = subprocess.run([str(executable), *args], cwd=workspace, env=env,
                                    capture_output=True, text=True, encoding="utf-8", timeout=75,
                                    stdin=subprocess.DEVNULL)
            if result.returncode:
                raise AssertionError(f"{args[:3]}: exit {result.returncode}\n{result.stdout}\n{result.stderr}")
            return result

        try:
            command("plugin", "add", str(PLUGIN))
            assert "magpie codeness run" in command("codeness", "--help").stdout
            command("provider", "add", "Synthetic CodeNess", "id=fixture", "list=off",
                    "anthropic=http://127.0.0.1:9", "key=synthetic-upstream-key", "models=model-one,model-two")
            for model in ("fixture/model-one", "fixture/model-two"):
                command("codeness", model)
                generated = json.loads(route.read_text(encoding="utf-8"))
                assert generated["model"] == model
                assert generated["env"]["CODENESS_MODEL"] == model
                assert generated["env"]["CLAUDE_CODE_MAX_OUTPUT_TOKENS"] == "128000"
                assert generated["base_url"] == f"http://127.0.0.1:{server.server_port}"
                result = command("codeness", "run", "-p", "Return fixture-ok.", "--tools=",
                                 "--max-turns", "1", "--output-format", "json", "--no-session-persistence")
                assert "fixture-ok" in result.stdout
                request = Fixture.requests[-1]
                assert request["model"] == model
                assert request["key"] == generated["env"]["CODENESS_API_KEY"]
                assert not request["authorization"]
                assert not request["native_header"]
            command("codeness", "disconnect")
            assert json.loads(route.read_text(encoding="utf-8")) == original_route
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=10)
    print("Magpie CodeNess smoke passed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--magpie", type=Path, required=True)
    parser.add_argument("--codeness", type=Path, required=True)
    parser.add_argument("--scratch-root", type=Path, required=True)
    args = parser.parse_args()
    run(args.magpie.resolve(), args.codeness.resolve(), args.scratch_root.resolve())
