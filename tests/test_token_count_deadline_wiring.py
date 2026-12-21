"""Narrow source-wiring guards; Rust loopback tests exercise the real sender.

These assertions do not compile ApiClient or claim TLS/proxy end-to-end coverage.
They connect the standalone production-leaf tests to its captured timeout input.
"""
from pathlib import Path
import re
import unittest


ROOT = Path(__file__).resolve().parents[1]


def code(source: str) -> str:
    # The guarded spans use line comments only. Do not let documentation satisfy
    # a wiring assertion in place of the executable expression.
    return re.sub(r"//[^\n]*", "", source)


class TokenCountDeadlineWiringTests(unittest.TestCase):
    def test_api_passes_captured_timeout_and_existing_decorated_builder(self):
        api = (ROOT / "rust/api.rs").read_text(encoding="utf-8-sig")
        begin = api.index("pub fn count_messages_tokens_with_api(")
        end = api.index("fn count_tokens_request(", begin)
        counting = code(api[begin:end])
        self.assertRegex(
            counting,
            r"token_count::send\(\s*self\.timeout,\s*"
            r"\|\| self\.count_tokens_request\(&endpoint, &body, &credential, &betas\),",
        )
        request = code(api[end:api.index("fn count_tokens_endpoint(", end)])
        self.assertRegex(
            request,
            r"self\.authorize_payload\(\s*self\.http\.post\(endpoint\.clone\(\)\),\s*endpoint,\s*payload\.as_bytes\(\),\s*credential,\s*\)\?",
        )
        self.assertIn("Ok(self.decorate(request))", request)
        self.assertNotIn("Client::", request)

    def test_shared_sender_applies_timeout_before_each_send(self):
        leaf = (ROOT / "rust/token_count.rs").read_text(encoding="utf-8")
        begin = leaf.index("pub(super) fn send(")
        end = leaf.index("fn send_with_wait(", begin)
        sender = code(leaf[begin:end])
        self.assertIn(
            "send_with_wait(timeout, request, retry_delay, std::thread::sleep)",
            sender,
        )
        retry_loop = code(leaf[end:leaf.index("fn read_count(", end)])
        self.assertRegex(
            retry_loop,
            r"for attempt in 0\.\.=MAX_RETRIES\s*\{\s*"
            r"let response = match request\(\)\.ok\(\)\?\.timeout\(timeout\)\.send\(\)",
        )
        self.assertIn("return read_count(response);", retry_loop)


if __name__ == "__main__":
    unittest.main()
