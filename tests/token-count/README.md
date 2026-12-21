# Token-count transport regressions

This standalone Cargo package compiles **the production module**
`rust/token_count.rs` directly. It does not duplicate the implementation, enable
all of the source-only package's disabled test targets, or require the rest of
the Windows CLI. Run from the repository root:

Use the storage wrapper so Cargo home, target artifacts, intermediate build
artifacts, sccache, and temporary files stay under `E:\claudex\test`. The
wrapper also checks the free-space floor and serializes access to the shared
target. Add `--offline` when the locked dependencies are already cached.

```powershell
& .\scripts\disk.ps1 -StorageRoot E:\claudex\test -RunCargo @('test', '--locked', '--manifest-path', 'tests/token-count/Cargo.toml') -Confirm:$false
```

The lockfile uses the same dependency versions and checksums as the root
lockfile; there are no new production dependencies.

The tests use real HTTP over random loopback ports, bypass host proxies, use
only synthetic credentials, bound server/client waits, and join server threads.
They cover:

- the supplied client, request body and headers remain in use;
- explicit proxy routing and the supplied client timeout remain in effect;
- small fixed-length and chunked replies succeed;
- exactly 1 MiB is accepted, larger declared/chunked/EOF-delimited bodies fail;
- truncated bodies and invalid JSON return unavailable, not zero;
- the supplied no-redirect policy is honored;
- retry decisions and delays are delegated, requests are rebuilt, and the hard
  one-retry budget cannot be extended by the policy;
- body errors and request-construction errors do not trigger retries;
- numeric parsing keeps the existing count semantics.

This is a focused regression entry point, **not** coverage of the entire agent.
It does not exercise `ApiClient`'s provider selection, environment parsing,
enterprise TLS/mTLS handshakes, or the main retry policy's classification rules.
The main client now passes its own configured transport and existing policy into
this leaf; validate that integration separately with:

```powershell
& .\scripts\disk.ps1 -StorageRoot E:\claudex\test -RunCargo @('check', '--locked', '--all-features', '--lib', '--bins') -Confirm:$false
```

The development harness is intentionally omitted from the production source
payload; `rust/token_count.rs` is in the reviewed runtime export allowlist.
