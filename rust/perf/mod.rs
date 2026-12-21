//! Performance probes.
//!
//! The former monitoring tree (dashboard, alerting, diagnostic, storage,
//! metrics, system collector, examples) was deleted: it had no production
//! constructors and no callers outside its own tests. Its one live leaf —
//! the process working-set query — moved to
//! `crate::lifecycle::windows_process::get_process_memory`.
//!
//! The opt-in synthetic hot-path probes compile for tests with the
//! `hot-path-probes` feature.

#[cfg(all(test, feature = "hot-path-probes"))]
mod hot_paths;
