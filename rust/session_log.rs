//! Session ingress ingestion assembly.
//!
//! The four network entry points — `appendSessionLog`, `getSessionLogs`,
//! `getSessionLogsViaOAuth` and `getTeleportEvents` — are owned by
//! [`crate::api`] behind its `SessionIngressTransport` seam. This module owns
//! the `sessionStorage.ts` half that consumes them: the v1-ingress persistence
//! gate and `hydrateRemoteSession`'s transcript materialization.

use serde_json::Value;

/// `sessionStorage.ts:1373-1382`: the v1 Session Ingress append path runs only
/// when `ENABLE_SESSION_PERSISTENCE` is truthy and `hydrateRemoteSession` has
/// set a non-empty ingress URL.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn should_persist_session_log(
    enable_session_persistence: bool,
    remote_ingress_url: Option<&str>,
) -> bool {
    enable_session_persistence && remote_ingress_url.is_some_and(|url| !url.is_empty())
}

/// `hydrateRemoteSession` (`sessionStorage.ts:1657-1663`): one compact JSON
/// object per line, with a trailing newline after every entry including the
/// last. An empty log list produces an empty body, which truncates the file.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn transcript_log_jsonl(entries: &[Value]) -> String {
    let mut jsonl = String::new();
    for entry in entries {
        let Ok(line) = serde_json::to_string(entry) else {
            continue;
        };
        jsonl.push_str(&line);
        jsonl.push('\n');
    }
    jsonl
}

/// The observable result of `hydrateRemoteSession`: the transcript file body
/// plus legacy's `remoteLogs.length > 0` return (`sessionStorage.ts:1677`).
/// A failed fetch (`None`) is legacy's `|| []`, not a failure signal.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct HydratedRemoteSession {
    pub content: String,
    pub hydrated: bool,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn hydrate_remote_session(logs: Option<&[Value]>) -> HydratedRemoteSession {
    let entries = logs.unwrap_or_default();
    HydratedRemoteSession {
        content: transcript_log_jsonl(entries),
        hydrated: !entries.is_empty(),
    }
}




































































































































































































































































 
