//! CodeNess library target.
//!
//! # What is exposed here
//!
//! This crate has a single binary (`codeness`) whose entry point is
//! `rust/main.rs`.  This `lib.rs` establishes a companion library target
//! so that external crates (integration tests, tooling, future workspace
//! members) can link against stable, well-bounded modules without
//! depending on the binary's `main` function.
//!
//! Only **leaf modules** — modules that carry no `crate::` intra-crate
//! references, or only reference modules already listed here — are
//! re-exported.
//!
//! ## Cycle status
//!
//! The original three cycles have been partially resolved:
//!
//! ```text
//! api ↔ config   BROKEN — ApiFormat and ProviderKind extracted into
//!                          `provider_types`; both sides now import from
//!                          there.  `provider_types` is a true leaf and
//!                          is exposed in this lib target.
//!
//! tools ↔ permissions  OPEN — PlanModeState (permissions→tools) and
//!                              ToolCall (tools→permissions) are tightly
//!                              coupled to both modules' logic; extracting
//!                              them without risk requires a larger refactor.
//!                              Skipped per task constraints.
//!
//! session ← api + config + tools + permissions
//!                              Still blocked by tools↔permissions.
//! ```
//!
//! # Adding more modules
//!
//! To promote a module from the binary to this library target:
//!
//! 1. Verify the module contains no `crate::` references (or only
//!    references to modules already listed below).
//! 2. Add `pub mod <name>;` here.
//! 3. Run `cargo check` — both targets must stay green.

#[cfg(not(target_os = "windows"))]
compile_error!("CodeNess is Windows-only; macOS/Linux builds are unsupported.");

#[cfg(test)]
mod test_support;

// The pure production classifier's generated traces can run without compiling
// the large CLI test binary. The integration target remains available to CI.
#[cfg(test)]
#[path = "../tests/native_paste_properties.rs"]
mod native_paste_properties;

// Exercise the production VT decoder and terminal-mode ownership state without
// linking the complete CLI. The modules remain part of the actual TUI build.
#[cfg(test)]
#[allow(dead_code)]
#[path = "tty/native_vt.rs"]
mod native_vt;
#[cfg(test)]
#[allow(dead_code, unused_imports)]
#[path = "tty/terminal_input_mode.rs"]
mod terminal_input_mode;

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
