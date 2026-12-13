//! Performance probes.
//!
//! The former monitoring tree (dashboard, alerting, diagnostic, storage,
//! metrics, system collector, examples) was deleted: it had no production
//! constructors and no callers outside its own tests. Its one live leaf —
//! the process working-set query — moved to
//! `crate::lifecycle::windows_process::get_process_memory`.
//!
//! What remains is the opt-in synthetic hot-path probe module, compiled
//! only for tests with the `hot-path-probes` feature (the probes use
//! binary-crate modules, so they cannot build in the standalone
//! `tests/perf_diagnostics.rs` harness either).

#[cfg(all(test, feature = "hot-path-probes"))]
mod hot_paths;


              
