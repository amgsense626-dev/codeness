#![cfg(test)]
#![allow(dead_code)]

// Directly load the candidate metadata-response leaf without relabeling the
// separate FilesAPI status suite. No local-file fixture or real config is used.
// The unified regression runner executes this suite with loopback-only NO_PROXY.
// A pass covers this helper only, not upload_file, CLI integration, server
// maximums, download memory bounds, or release readiness. The 6-pass /
// 5-PermissionDenied note below records a prior execution snapshot.
#[path = "../../rust/files_metadata_response.rs"]
mod files_metadata_response;
