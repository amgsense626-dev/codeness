//! Performance probes.
//!
//! The former monitoring tree (dashboard, alerting, diagnostic, storage,
//! metrics, system collector, examples) was deleted: it had no production
//! constructors and no callers outside its own tests. Its one live leaf —
//! the process working-set query — moved to
//! `crate::lifecycle::windows_process::get_process_memory`.
//!
//! What remains in the compiled module is the opt-in synthetic hot-path probe
//! module, compiled only for tests with the `hot-path-probes` feature. The
//! independent `perf/cli-baseline` package explicitly enables the binary test
//! target and also drives the real CLI for whole-process measurements.

#[cfg(all(test, feature = "hot-path-probes"))]
mod hot_paths;


              
