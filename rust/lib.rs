//! Shared modules for the CodeNess CLI and external callers.

#[cfg(not(target_os = "windows"))]
compile_error!("CodeNess is Windows-only; macOS/Linux builds are unsupported.");


                 

// The pure production classifier's generated traces can run without compiling
// the large CLI test binary. The integration target remains available to CI.


                            

// Exercise the production VT decoder and terminal-mode ownership state without
// linking the complete CLI. The modules remain part of the actual TUI build.



              



                        

// ── Leaf modules (no intra-crate `crate::` references) ───────────────────────

/// Attributed text helpers (commit/PR authorship lines, header rendering).
pub mod attribution;

/// Provider error parsers used by live request recovery and external tests.
pub mod api_errors;

/// Lock-free and parking-lot-based concurrency primitives shared across
/// the codebase.
pub mod concurrency_utils;

/// Custom API provider storage (credential and endpoint persistence).
pub mod custom_api_storage;

/// Text formatting utilities (truncation, padding, ANSI-safe widths).
pub mod format;

/// Atomic file-write helpers (`WriteOptions`, `write_atomic`).
pub mod fs_atomic;

/// Headless startup and workspace-trust policy.
pub mod headless_policy;

/// Security utilities (constant-time comparison, credential hygiene).
pub mod security;

/// Timestamp formatting and parsing helpers.
pub mod timestamps;

/// Shared provider and format types (`ApiFormat`, `ProviderKind`).
///
/// Extracted from the api ↔ config cycle; both modules now import from here
/// instead of from each other.
pub mod provider_types;

/// QR code generation for URLs and payloads.
pub mod qr;

/// Lightweight runtime state and task tracking.
pub mod runtime;

/// Durable bookkeeping for explicitly managed iteration runs.
pub mod iteration;

/// Word list utilities (random word generation, dictionaries).
pub mod words;
