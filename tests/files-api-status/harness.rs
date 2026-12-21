#![cfg(test)]
#![allow(dead_code)]

// Compile the actual production module, including its status regression tests.
// No HTTP, retry, metadata or file-I/O implementation is copied or stubbed.
// Run only in debug with NO_PROXY=* set before starting the test process:
//   $env:NO_PROXY = '*'
//   cargo test --locked --offline --manifest-path tests/files-api-status/Cargo.toml
// Tests fail before making requests if the no-proxy guard is absent. They use
// synthetic credentials/files and 127.0.0.1 only. Successful download bodies
// remain uncapped by design; this suite does not claim to fix that separate risk.
#[path = "../../rust/files_api.rs"]
mod files_api;
