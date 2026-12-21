# Claude.ai MCP metadata response regressions

This development-only crate loads two production leaves directly:
`rust/mcp_claudeai_response.rs` for metadata response collection and
`rust/mcp/elicitation_validation.rs` for primitive elicitation input validation.
The metadata tests use in-memory readers and loopback HTTP. The elicitation tests
exercise schema/value validation, including JavaScript-compatible UTF-16 string
lengths. They do not load credentials, auth/config/registry modules, or real
endpoints.

The harness supplies a small `json::stringify_js` shim backed by `serde_json`
for the validator's unsupported-schema error formatting path. The validation
logic itself comes from the production module. This harness does not exercise
`rust/mcp/legacy.rs` request parsing or the full MCP server dispatch path.

The 4 MiB limit is a local resource policy for the one-page, 1000-row metadata
request: roughly 4 KiB per requested row plus envelope headroom. It is **not** a
protocol maximum, row-count validation, or a limit on MCP tool/resource results.
Unknown members and business schema remain the parent module's responsibility.
Errors still become the existing empty-map result at the existing fetch/cache
boundary; eligibility, enterprise lock and later policy filtering are untouched.

The request builder explicitly sets a five-second **total** deadline across
headers and body. This is intentionally stricter than the previous separate
five-second headers/body waits. A byte cap alone would not stop a slow drip from
resetting the blocking `Read` timeout.

The standalone harness uses the locked `reqwest`, `serde`, and `serde_json`
dependencies and does not depend on the root monolith.

## Running the suite

Run from the repository root through the managed storage wrapper. It keeps Cargo
cache, target and temporary files under `E:\claudex\test`:

```powershell
& .\scripts\disk.ps1 -StorageRoot E:\claudex\test -RunCargo @('test', '--locked', '--offline', '--manifest-path', 'tests/mcp-response/Cargo.toml') -Confirm:$false
```

The loopback slow-drip test intentionally takes about five seconds. The root
source integration check is available through the regression runner.
