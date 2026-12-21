//! Candidate Files API POST-success metadata policy, not a binary-download cap.
//!
//! 1 MiB is an explicit client-policy candidate, NOT a verified service maximum.
//! This leaf is not wired into the frozen workspace FilesAPI caller. Its exact
//! published-anchor caller patch is retained separately in iteration evidence.
use reqwest::blocking::RequestBuilder;
use serde_json::Value;
use std::{
    io::Read,
    time::{Duration, Instant},
};

pub(crate) const MAX_METADATA_BYTES: usize = 1024 * 1024;
const TOO_LARGE: &str = "Upload metadata response exceeds the 1048576-byte client limit";
const DEADLINE_EXCEEDED: &str = "Upload metadata response deadline exceeded";
const SCRATCH_BYTES: usize = 8192;

#[derive(Debug)]
pub(crate) struct MetadataResponse {
    pub(crate) status: u16,
    /// None for unused statuses or invalid whole-body UTF-8/JSON. The caller
    /// retains its existing Value.get("id").as_str() and missing-id retry text.
    pub(crate) metadata: Option<Value>,
}

/// Start one attempt budget BEFORE synchronous client/request preparation.
/// The uploader supplies its unchanged 120-second per-attempt budget. Retries
/// start fresh attempts; this is not a whole-operation/idempotency guarantee.
pub(crate) fn deadline_after(budget: Duration) -> Result<Instant, String> {
    Instant::now()
        .checked_add(budget)
        .ok_or_else(|| DEADLINE_EXCEEDED.to_owned())
}

fn remaining(deadline: Instant) -> Result<Duration, String> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|duration| !duration.is_zero())
        .ok_or_else(|| DEADLINE_EXCEEDED.to_owned())
}

/// Send a prepared POST and collect only status 200/201 metadata. A fixed
/// request-level timer is essential: reqwest's blocking Read wrapper alone
/// refreshes its wait per read. The actual RequestBuilder timeout overrides
/// that client default and covers connect, upload, headers AND response body.
pub(crate) fn send(request: RequestBuilder, deadline: Instant) -> Result<MetadataResponse, String> {
    let timeout = remaining(deadline)?;
    let result = request.timeout(timeout).send();
    remaining(deadline)?;
    let mut response = result.map_err(|error| error.to_string())?;
    let status = response.status().as_u16();
    if status != 200 && status != 201 {
        // Do not read or drain an unused status body, even with bad framing.
        return Ok(MetadataResponse {
            status,
            metadata: None,
        });
    }
    let declared = response.content_length();
    let bytes = collect(&mut response, declared, MAX_METADATA_BYTES, deadline)?;
    let metadata = decode(&bytes, deadline)?;
    remaining(deadline)?;
    Ok(MetadataResponse { status, metadata })
}

fn collect<R: Read>(
    reader: &mut R,
    declared: Option<u64>,
    limit: usize,
    deadline: Instant,
) -> Result<Vec<u8>, String> {
    remaining(deadline)?;
    if declared.is_some_and(|length| length > limit as u64) {
        // Never reserve based on an untrusted Content-Length or echo a body.
        return Err(TOO_LARGE.to_owned());
    }
    let mut bytes = Vec::new();
    let mut scratch = [0_u8; SCRATCH_BYTES];
    loop {
        remaining(deadline)?;
        let allowance = limit.checked_sub(bytes.len()).expect("bounded accumulator");
        // At exact limit, require one final EOF/overflow probe. An overflow
        // sentinel stays in scratch, never in the returned accumulator.
        let read_len = allowance
            .checked_add(1)
            .unwrap_or(usize::MAX)
            .min(scratch.len());
        let result = reader.read(&mut scratch[..read_len]);
        remaining(deadline)?;
        let count = result.map_err(|error| error.to_string())?;
        if count == 0 {
            return Ok(bytes); // full successful EOF, not just an early JSON id
        }
        if count > allowance {
            return Err(TOO_LARGE.to_owned());
        }
        bytes.extend_from_slice(&scratch[..count]);
    }
}

fn decode(bytes: &[u8], deadline: Instant) -> Result<Option<Value>, String> {
    remaining(deadline)?;
    // The old caller already used strict serde_json::from_slice, not a lossy
    // decoder. Keep complete-document Value semantics (including duplicate
    // keys/unknown fields); invalid encoding/JSON still uses its old None path.
    let metadata = std::str::from_utf8(bytes)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(text).ok());
    // A network timer cannot preempt synchronous parsing/allocation. Reject a
    // late result after that work rather than accepting success past deadline.
    remaining(deadline)?;
    Ok(metadata)
}

#[cfg(test)]
#[path = "../tests/files_metadata_response_regressions.rs"]
mod regressions;
