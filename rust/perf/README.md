# Synthetic hot-path probes

`perf` contains only opt-in, network-free synthetic probes. The former metrics,
storage, dashboard, alerting, diagnostics, and system collector modules were
removed, along with their APIs and module-specific benchmarks. The probes below
measure selected synthetic hot paths and do not replace those removed benchmarks.

Run the probes in a development checkout with test targets enabled:

```bash
cargo test --locked --bin codeness --features hot-path-probes perf::hot_paths -- --nocapture
```

For post-iteration release-mode measurements (recommended when evaluating
hot-path optimizations during final acceptance):

```bash
cargo test --locked --release --bin codeness --features hot-path-probes perf::hot_paths -- --nocapture
```

Probe output is a local measurement of the named path (build mode, iteration count,
and `p50`/`p95`/`min`/`max` timings) with its semantic assertion. It is not a
whole-agent throughput ratio or a production benchmark.
