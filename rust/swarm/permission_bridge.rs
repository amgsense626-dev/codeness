//! Swarm permission coordination: `src/utils/swarm/permissionSync.ts` (833),
//! `leaderPermissionBridge.ts` (44) and `reconnection.ts` (105).
//!
//! Four collaborating pieces:
//!
//! 1. **The file-based request queue** (`permissions/pending` +
//!    `permissions/resolved` under the team directory). Workers write a request,
//!    the leader resolves it. Ported verbatim, including the schema validation
//!    that makes an unparsable request file invisible to the leader.
//! 2. **The mailbox-based transport** (the one legacy actually uses now): the
//!    request/response JSON payloads `teammateMailbox.ts` defines, plus
//!    `sendPermissionRequestViaMailbox` / `sendPermissionResponseViaMailbox` and
//!    their sandbox variants.
//! 3. **The request/response round trip** — [`request_permission_round_trip`]
//!    (worker: send, then poll its own inbox) and
//!    [`respond_to_next_permission_request`] (leader: read its inbox, resolve,
//!    answer). Every step is recorded as [`PermissionTraffic`], and the wait is
//!    bounded by [`PermissionWaitOptions::timeout`].
//! 4. **The leader bridge** — process-global setters the REPL registers so an
//!    in-process teammate can push a `ToolUseConfirm` onto the leader's queue
//!    instead of falling back to the mailbox.
//!
//! ## `permissionSuggestions` / `permissionUpdates` are `Vec<Json>`
//!
//! Legacy types them `z.unknown()` / `PermissionUpdate[]` and never inspects
//! them (`permissionSync.ts:70,82`); they are stored and relayed. Keeping the
//! ordered [`Json`] shape means a rule the TypeScript leader wrote survives a
//! Rust round-trip byte-for-byte instead of being re-sorted by `serde_json::Map`.

use super::runner::AbortHandle;
use super::state::{
    MailboxEntry, SwarmStore, TeamFile, iso_from_millis, iso_timestamp, now_millis,
};
use super::{Json, Object, to_pretty_string};
use anyhow::Result;
use std::{
    fs,
    io::{self, Read},
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
    thread,
    time::{Duration, Instant},
};

/// `LOCK_OPTIONS` budget, as in [`super::state`] (10 retries, 5-100 ms).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const PERMISSION_LOCK_BUDGET: Duration = Duration::from_millis(1_000);

/// Permission request documents can contain tool input, but should not need
/// to consume an unbounded allocation while being enumerated or resolved.
const MAX_PERMISSION_DOCUMENT_BYTES: u64 = 4 * 1024 * 1024;

fn read_permission_document(path: &std::path::Path) -> io::Result<String> {
    let file = fs::File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "permission document is not a regular file",
        ));
    }
    read_permission_document_from_reader(file, metadata.len(), MAX_PERMISSION_DOCUMENT_BYTES)
}

fn read_permission_document_from_reader(
    mut reader: impl Read,
    initial_len: u64,
    max_bytes: u64,
) -> io::Result<String> {
    if initial_len > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "permission document exceeds its size limit",
        ));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(initial_len).unwrap_or(0));
    reader
        .by_ref()
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "permission document grew past its size limit",
        ));
    }
    String::from_utf8(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn write_permission_document(path: &std::path::Path, json: &Json) -> io::Result<()> {
    let contents = to_pretty_string(json);
    if contents.len() as u64 > MAX_PERMISSION_DOCUMENT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "permission document exceeds its size limit",
        ));
    }
    fs::write(path, contents)
}

#[cfg(test)]
mod bounded_permission_document_tests {
    use super::{
        MAX_PERMISSION_DOCUMENT_BYTES, read_permission_document_from_reader,
        write_permission_document,
    };
    use crate::tools::ordered_json::Object;
    use std::io::{self, Cursor, Read};

    struct CountingReader {
        bytes: Vec<u8>,
        offset: usize,
        consumed: usize,
    }

    impl Read for CountingReader {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            let count = (self.bytes.len() - self.offset).min(output.len());
            output[..count].copy_from_slice(&self.bytes[self.offset..self.offset + count]);
            self.offset += count;
            self.consumed += count;
            Ok(count)
        }
    }

    #[test]
    fn permission_reader_accepts_exact_cap_and_rejects_one_over() {
        assert_eq!(
            read_permission_document_from_reader(Cursor::new(b"1234"), 4, 4).unwrap(),
            "1234"
        );
        assert!(read_permission_document_from_reader(Cursor::new(b"12345"), 4, 4).is_err());
        assert!(read_permission_document_from_reader(Cursor::new(b"12345"), 5, 4).is_err());
    }

    #[test]
    fn permission_reader_stops_at_cap_plus_one_on_growth() {
        let mut reader = CountingReader {
            bytes: vec![b'x'; 128],
            offset: 0,
            consumed: 0,
        };
        assert!(read_permission_document_from_reader(&mut reader, 1, 32).is_err());
        assert_eq!(reader.consumed, 33);
    }

    #[test]
    fn permission_writer_refuses_documents_over_the_read_cap() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("permission.json");
        std::fs::write(&path, b"old").unwrap();
        let json = Object::new()
            .set("large", "x".repeat(MAX_PERMISSION_DOCUMENT_BYTES as usize))
            .finish();
        assert!(write_permission_document(&path, &json).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
    }
}

// ---------------------------------------------------------------------------
// SwarmPermissionRequest
// ---------------------------------------------------------------------------

/// Who resolved a request (`permissionSync.ts:74`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum ResolvedBy {
    Worker,
    Leader,
}

impl ResolvedBy {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Worker => "worker",
            Self::Leader => "leader",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "worker" => Some(Self::Worker),
            "leader" => Some(Self::Leader),
            _ => None,
        }
    }
}

/// `SwarmPermissionRequestSchema` (`permissionSync.ts:49-86`).
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SwarmPermissionRequest {
    pub id: String,
    /// Worker's `CLAUDE_CODE_AGENT_ID`.
    pub worker_id: String,
    /// Worker's `CLAUDE_CODE_AGENT_NAME`.
    pub worker_name: String,
    pub worker_color: Option<String>,
    pub team_name: String,
    pub tool_name: String,
    /// Original `toolUseID` from the worker's context.
    pub tool_use_id: String,
    pub description: String,
    /// Serialized tool input.
    pub input: Json,
    pub permission_suggestions: Vec<Json>,
    pub status: String,
    pub resolved_by: Option<ResolvedBy>,
    pub resolved_at: Option<u64>,
    pub feedback: Option<String>,
    pub updated_input: Option<Json>,
    pub permission_updates: Option<Vec<Json>>,
    pub created_at: u64,
}

impl SwarmPermissionRequest {
    /// Key order is `createPermissionRequest`'s literal
    /// (`permissionSync.ts:193-206`); a *resolved* request is that object with
    /// `status` overwritten in place and the resolution fields appended, because
    /// `resolvePermission` spreads `...request` first
    /// (`permissionSync.ts:409-417`) and `JSON.stringify` drops `undefined`.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn to_json(&self) -> Json {
        let mut object = Object::new()
            .set("id", self.id.as_str())
            .set("workerId", self.worker_id.as_str())
            .set("workerName", self.worker_name.as_str());
        if let Some(color) = &self.worker_color {
            object = object.set("workerColor", color.as_str());
        }
        object = object
            .set("teamName", self.team_name.as_str())
            .set("toolName", self.tool_name.as_str())
            .set("toolUseId", self.tool_use_id.as_str())
            .set("description", self.description.as_str())
            .set("input", self.input.clone())
            .set(
                "permissionSuggestions",
                Json::Array(self.permission_suggestions.clone()),
            )
            .set("status", self.status.as_str())
            .set("createdAt", self.created_at);
        if let Some(resolved_by) = self.resolved_by {
            object = object.set("resolvedBy", resolved_by.as_str());
        }
        object = object.set_some("resolvedAt", self.resolved_at);
        object = object.set_some("feedback", self.feedback.as_deref());
        object = object.set_some("updatedInput", self.updated_input.clone());
        object = object.set_some(
            "permissionUpdates",
            self.permission_updates.clone().map(Json::Array),
        );
        object.finish()
    }

    /// The `safeParse` of `SwarmPermissionRequestSchema`: `None` for anything
    /// malformed, which every caller turns into "skip this file" (see
    /// `readPendingPermissions`, `permissionSync.ts:287-296`).
    pub fn from_json(json: &Json) -> Option<Self> {
        let string_field = |name: &str| json.get(name).and_then(Json::as_str).map(str::to_owned);
        let id = string_field("id")?;
        let worker_id = string_field("workerId")?;
        let worker_name = string_field("workerName")?;
        let team_name = string_field("teamName")?;
        let tool_name = string_field("toolName")?;
        let tool_use_id = string_field("toolUseId")?;
        let description = string_field("description")?;
        let input = json.get("input")?;
        if !matches!(input, Json::Object(_)) {
            return None;
        }
        let suggestions = json.get("permissionSuggestions")?.as_array()?;
        let status = string_field("status")?;
        if !matches!(status.as_str(), "pending" | "approved" | "rejected") {
            return None;
        }
        let created_at = json.get("createdAt").and_then(Json::as_u64)?;
        if let Some(resolved_by) = string_field("resolvedBy").as_deref() {
            ResolvedBy::parse(resolved_by)?;
        }
        if let Some(updates) = json.get("permissionUpdates") {
            updates.as_array()?;
        }
        if let Some(updated) = json.get("updatedInput") {
            if !matches!(updated, Json::Object(_)) {
                return None;
            }
        }
        Some(Self {
            id,
            worker_id,
            worker_name,
            worker_color: string_field("workerColor"),
            team_name,
            tool_name,
            tool_use_id,
            description,
            input: input.clone(),
            permission_suggestions: suggestions.to_vec(),
            status,
            resolved_by: string_field("resolvedBy")
                .as_deref()
                .and_then(ResolvedBy::parse),
            resolved_at: json.get("resolvedAt").and_then(Json::as_u64),
            feedback: string_field("feedback"),
            updated_input: json
                .get("updatedInput")
                .filter(|value| matches!(value, Json::Object(_)))
                .cloned(),
            permission_updates: json
                .get("permissionUpdates")
                .and_then(Json::as_array)
                .map(<[Json]>::to_vec),
            created_at,
        })
    }
}

/// `PermissionResolution` (`permissionSync.ts:95-106`).
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PermissionResolution {
    pub decision: ResolutionDecision,
    pub resolved_by: ResolvedBy,
    pub feedback: Option<String>,
    pub updated_input: Option<Json>,
    pub permission_updates: Option<Vec<Json>>,
}

/// `resolution.decision` (`permissionSync.ts:97`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum ResolutionDecision {
    Approved,
    Rejected,
}

/// `PermissionResponse` (`permissionSync.ts:523-536`) — the legacy worker-side
/// shape `pollForResponse` converts a resolved request into. Note `denied`, not
/// `rejected`: the enum differs from the request's on purpose.
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PermissionResponse {
    pub request_id: String,
    pub decision: String,
    pub timestamp: String,
    pub feedback: Option<String>,
    pub updated_input: Option<Json>,
    pub permission_updates: Option<Vec<Json>>,
}

// `new Date(ms).toISOString()` for this module's call sites is
// `super::state::iso_from_millis`, imported above. It used to be a second private
// copy of the same chrono arithmetic here, which meant a clock-seam change had to
// be made in two places (`permissionSync.ts:557-559`).

// ---------------------------------------------------------------------------
// paths
// ---------------------------------------------------------------------------

/// `getPermissionDir` (`permissionSync.ts:112-114`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_permission_dir(store: &SwarmStore, team_name: &str) -> PathBuf {
    store.team_dir(team_name).join("permissions")
}

/// `getPendingDir` (`permissionSync.ts:119-121`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_pending_dir(store: &SwarmStore, team_name: &str) -> PathBuf {
    get_permission_dir(store, team_name).join("pending")
}

/// `getResolvedDir` (`permissionSync.ts:126-128`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_resolved_dir(store: &SwarmStore, team_name: &str) -> PathBuf {
    get_permission_dir(store, team_name).join("resolved")
}

/// `getPendingRequestPath` / `getResolvedRequestPath` (`permissionSync.ts:146-155`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn request_path(dir: PathBuf, request_id: &str) -> PathBuf {
    dir.join(format!("{request_id}.json"))
}

/// `ensurePermissionDirsAsync` (`permissionSync.ts:133-141`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn ensure_permission_dirs(store: &SwarmStore, team_name: &str) -> Result<()> {
    for dir in [
        get_permission_dir(store, team_name),
        get_pending_dir(store, team_name),
        get_resolved_dir(store, team_name),
    ] {
        fs::create_dir_all(&dir)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// ids
// ---------------------------------------------------------------------------

/// `Math.random().toString(36).substring(2, 9)` — seven base-36 digits.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn random_base36(len: usize) -> String {
    const ALPHABET: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut bytes = vec![0u8; len];
    if getrandom::fill(&mut bytes).is_err() {
        let mixed = now_millis() ^ ((std::process::id() as u64) << 21);
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = (mixed >> (index * 6)) as u8;
        }
    }
    bytes
        .iter()
        .map(|byte| ALPHABET[usize::from(*byte) % ALPHABET.len()] as char)
        .collect()
}

/// `generateRequestId` (`permissionSync.ts:160-162`):
/// `perm-${Date.now()}-${7 base36 chars}`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn generate_request_id() -> String {
    format!("perm-{}-{}", now_millis(), random_base36(7))
}

/// `generateSandboxRequestId` (`permissionSync.ts:792-794`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn generate_sandbox_request_id() -> String {
    format!("sandbox-{}-{}", now_millis(), random_base36(7))
}

// ---------------------------------------------------------------------------
// create / write / read / resolve
// ---------------------------------------------------------------------------

/// Inputs of `createPermissionRequest` (`permissionSync.ts:167-207`). Identity
/// fields fall back to the process identity the way legacy's `getTeamName()` /
/// `getAgentId()` / `getAgentName()` / `getTeammateColor()` do — those readers
/// live in [`super::teammate`].
#[derive(Clone, Debug)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PermissionRequestParams {
    pub tool_name: String,
    pub tool_use_id: String,
    pub input: Json,
    pub description: String,
    pub permission_suggestions: Vec<Json>,
    pub team_name: Option<String>,
    pub worker_id: Option<String>,
    pub worker_name: Option<String>,
    pub worker_color: Option<String>,
}

/// Written by hand rather than derived: the ordered [`Json`] model has no
/// `Default` (an unset document is not the same thing as `null`), so the
/// tool-input field picks `Json::Null` explicitly.
impl Default for PermissionRequestParams {
    fn default() -> Self {
        Self {
            tool_name: String::new(),
            tool_use_id: String::new(),
            input: Json::Null,
            description: String::new(),
            permission_suggestions: Vec::new(),
            team_name: None,
            worker_id: None,
            worker_name: None,
            worker_color: None,
        }
    }
}

/// The three throws of `createPermissionRequest` (`permissionSync.ts:183-191`),
/// verbatim.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct CreateRequestError(pub String);

impl std::fmt::Display for CreateRequestError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(&self.0)
    }
}

impl std::error::Error for CreateRequestError {}

/// `createPermissionRequest`. `Err` carries legacy's `Error` message text,
/// in legacy's check order.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn create_permission_request(
    params: PermissionRequestParams,
) -> Result<SwarmPermissionRequest, CreateRequestError> {
    if params.team_name.as_deref().unwrap_or("").is_empty() {
        return Err(CreateRequestError(
            "Team name is required for permission requests".to_owned(),
        ));
    }
    let worker_id = params.worker_id.unwrap_or_default();
    if worker_id.is_empty() {
        return Err(CreateRequestError(
            "Worker ID is required for permission requests".to_owned(),
        ));
    }
    let worker_name = params.worker_name.unwrap_or_default();
    if worker_name.is_empty() {
        return Err(CreateRequestError(
            "Worker name is required for permission requests".to_owned(),
        ));
    }
    let team_name = params.team_name.expect("checked non-empty above");
    Ok(SwarmPermissionRequest {
        id: generate_request_id(),
        worker_id,
        worker_color: params.worker_color.filter(|color| !color.is_empty()),
        team_name,
        tool_name: params.tool_name,
        tool_use_id: params.tool_use_id,
        description: params.description,
        input: params.input,
        permission_suggestions: params.permission_suggestions,
        status: "pending".to_owned(),
        resolved_by: None,
        resolved_at: None,
        feedback: None,
        updated_input: None,
        permission_updates: None,
        worker_name,
        created_at: now_millis(),
    })
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct PermissionLock {
    path: PathBuf,
    /// The exclusive-creation target. `proper-lockfile`'s `lock(file)` puts its
    /// own `.lock` beside the path it is handed, and legacy hands it
    /// `<pendingDir>/.lock` (`permissionSync.ts:224-229`), so the real lock is
    /// `<pendingDir>/.lock.lock`.
    lock_dir: PathBuf,
}

impl PermissionLock {
    /// `lockfile.lock(lockFilePath)` with the retry budget, plus legacy's habit
    /// of touching the lock file first (`permissionSync.ts:224-229`).
    ///
    /// The touch and the lock are two different paths on purpose. Legacy writes
    /// `<dir>/.lock` and *then* asks `proper-lockfile` to lock that same file,
    /// which it does by creating `<dir>/.lock.lock` — a `mkdir`, atomic and
    /// EEXIST-on-collision. Porting that as "create `<dir>/.lock` exclusively"
    /// after having just written it can never succeed: the file always exists,
    /// so every acquire burns the whole 1 s budget and fails "stale lock", which
    /// means no worker could ever submit a permission request.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn acquire(path: PathBuf) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        // `writeFile(lockFilePath, '', 'utf-8')` (`:225`) — an ordinary write.
        fs::write(&path, "")?;
        let lock_dir = PathBuf::from(format!("{}.lock", path.display()));
        let deadline = Instant::now() + PERMISSION_LOCK_BUDGET;
        loop {
            match fs::create_dir(&lock_dir) {
                Ok(()) => return Ok(Self { path, lock_dir }),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    if Instant::now() >= deadline {
                        return Err(error).map_err(|_| {
                            anyhow::anyhow!(
                                "could not lock permissions (stale lock): {}",
                                path.display()
                            )
                        });
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
}

impl Drop for PermissionLock {
    fn drop(&mut self) {
        // Legacy releases the lock rather than deleting the file it touched;
        // proper-lockfile removes its own `.lock` directory, so unlinking here
        // keeps the pending dir clean.
        let _ = fs::remove_dir_all(&self.lock_dir);
        let _ = fs::remove_file(&self.path);
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn lock_file_in(dir: PathBuf) -> PathBuf {
    dir.join(".lock")
}

/// `writePermissionRequest` (`permissionSync.ts:215-250`) — and its alias
/// `submitPermissionRequest` (`:641`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn write_permission_request(
    store: &SwarmStore,
    request: &SwarmPermissionRequest,
) -> Result<SwarmPermissionRequest> {
    ensure_permission_dirs(store, &request.team_name)?;
    let pending_dir = get_pending_dir(store, &request.team_name);
    let path = request_path(pending_dir.clone(), &request.id);
    let _lock = PermissionLock::acquire(lock_file_in(pending_dir))?;
    write_permission_document(&path, &request.to_json())?;
    Ok(request.clone())
}

/// `readPendingPermissions` (`permissionSync.ts:256-312`): every parsable
/// `.json` except `.lock`, oldest `createdAt` first. A missing directory is an
/// empty list, not an error.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn read_pending_permissions(
    store: &SwarmStore,
    team_name: &str,
) -> Vec<SwarmPermissionRequest> {
    read_request_dir(&get_pending_dir(store, team_name))
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn read_request_dir(dir: &PathBuf) -> Vec<SwarmPermissionRequest> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut requests: Vec<SwarmPermissionRequest> = entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".json") || name == ".lock" {
                return None;
            }
            let content = read_permission_document(&entry.path()).ok()?;
            Json::parse(&content)
                .ok()
                .and_then(|json| SwarmPermissionRequest::from_json(&json))
        })
        .collect();
    requests.sort_by_key(|request| request.created_at);
    requests
}

/// `readResolvedPermission` (`permissionSync.ts:320-352`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn read_resolved_permission(
    store: &SwarmStore,
    request_id: &str,
    team_name: &str,
) -> Option<SwarmPermissionRequest> {
    let path = request_path(get_resolved_dir(store, team_name), request_id);
    let content = read_permission_document(&path).ok()?;
    SwarmPermissionRequest::from_json(&Json::parse(&content).ok()?)
}

/// `resolvePermission` (`permissionSync.ts:360-443`): read from `pending/`,
/// write the merged object to `resolved/`, unlink the pending file. `false` when
/// the request is missing or malformed — both are logged-and-swallowed in
/// legacy, so the caller cannot tell those apart either.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn resolve_permission(
    store: &SwarmStore,
    request_id: &str,
    resolution: &PermissionResolution,
    team_name: &str,
) -> bool {
    let pending_dir = get_pending_dir(store, team_name);
    let resolved_dir = get_resolved_dir(store, team_name);
    if ensure_permission_dirs(store, team_name).is_err() {
        return false;
    }
    let pending_path = request_path(pending_dir.clone(), request_id);
    let Ok(_lock) = PermissionLock::acquire(lock_file_in(pending_dir)) else {
        return false;
    };
    let Ok(content) = read_permission_document(&pending_path) else {
        return false;
    };
    let Some(request) = Json::parse(&content)
        .ok()
        .and_then(|json| SwarmPermissionRequest::from_json(&json))
    else {
        return false;
    };
    let mut resolved = request;
    resolved.status = match resolution.decision {
        ResolutionDecision::Approved => "approved".to_owned(),
        ResolutionDecision::Rejected => "rejected".to_owned(),
    };
    resolved.resolved_by = Some(resolution.resolved_by);
    resolved.resolved_at = Some(now_millis());
    resolved.feedback = resolution.feedback.clone();
    resolved.updated_input = resolution.updated_input.clone();
    resolved.permission_updates = resolution.permission_updates.clone();
    if write_permission_document(&request_path(resolved_dir, request_id), &resolved.to_json())
        .is_err()
    {
        return false;
    }
    let _ = fs::remove_file(&pending_path);
    true
}

/// `cleanupOldResolutions` (`permissionSync.ts:452-517`): delete resolved files
/// older than `max_age_ms`, and delete anything unparsable. Returns the count.
///
/// `now_ms` is a parameter rather than `Date.now()` so the default-one-hour
/// window is testable without sleeping; the default is the legacy
/// `maxAgeMs = 3600000`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn cleanup_old_resolutions(
    store: &SwarmStore,
    team_name: &str,
    max_age_ms: u64,
    now_ms: u64,
) -> usize {
    let dir = get_resolved_dir(store, team_name);
    let Ok(entries) = fs::read_dir(&dir) else {
        return 0;
    };
    let mut cleaned = 0usize;
    for entry in entries.filter_map(|entry| entry.ok()) {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".json") {
            continue;
        }
        let path = entry.path();
        let keep = match read_permission_document(&path)
            .ok()
            .and_then(|content| Json::parse(&content).ok())
        {
            // `request.resolvedAt || request.createdAt`, then `>=` so a
            // maxAgeMs of 0 cleans everything (the source comment calls that
            // out at :487).
            Some(json) => {
                let stamp = json
                    .get("resolvedAt")
                    .and_then(Json::as_u64)
                    .or_else(|| json.get("createdAt").and_then(Json::as_u64))
                    .unwrap_or(0);
                now_ms.saturating_sub(stamp) < max_age_ms
            }
            None => false,
        };
        if !keep && fs::remove_file(&path).is_ok() {
            cleaned += 1;
        }
    }
    cleaned
}

/// `pollForResponse` (`permissionSync.ts:544-564`). `_agentName` is unused in
/// legacy and stays unmodelled.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn poll_for_response(
    store: &SwarmStore,
    request_id: &str,
    team_name: &str,
) -> Option<PermissionResponse> {
    let resolved = read_resolved_permission(store, request_id, team_name)?;
    Some(PermissionResponse {
        request_id: resolved.id.clone(),
        decision: if resolved.status == "approved" {
            "approved".to_owned()
        } else {
            "denied".to_owned()
        },
        timestamp: iso_from_millis(resolved.resolved_at.unwrap_or(resolved.created_at)),
        feedback: resolved.feedback,
        updated_input: resolved.updated_input,
        permission_updates: resolved.permission_updates,
    })
}

/// `deleteResolvedPermission` (`permissionSync.ts:607-635`) and the alias
/// `removeWorkerResponse` (`:570-576`) — legacy keeps them separate, both
/// delete the same file.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn delete_resolved_permission(store: &SwarmStore, request_id: &str, team_name: &str) -> bool {
    let path = request_path(get_resolved_dir(store, team_name), request_id);
    match fs::remove_file(&path) {
        Ok(()) => true,
        Err(error) => {
            let _ = error;
            false
        }
    }
}

/// `removeWorkerResponse` — an alias in legacy (`permissionSync.ts:570-576`),
/// kept so call sites read like the source.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn remove_worker_response(store: &SwarmStore, request_id: &str, team_name: &str) {
    delete_resolved_permission(store, request_id, team_name);
}

// ---------------------------------------------------------------------------
// identity predicates — permissionSync.ts:581-601
// ---------------------------------------------------------------------------

/// `isTeamLeader(teamName)` (`permissionSync.ts:581-591`): a team, and either no
/// agent id or the literal `team-lead`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_team_leader(identity: &super::teammate::TeammateContext) -> bool {
    if identity.team_name.is_empty() {
        return false;
    }
    identity.agent_id.is_empty() || identity.agent_id == super::TEAM_LEAD_NAME
}

/// `isSwarmWorker()` (`permissionSync.ts:596-601`): team + agent id, and not the
/// leader.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_swarm_worker(identity: &super::teammate::TeammateContext) -> bool {
    !identity.team_name.is_empty() && !identity.agent_id.is_empty() && !is_team_leader(identity)
}

// ---------------------------------------------------------------------------
// mailbox-based transport
// ---------------------------------------------------------------------------

/// `createPermissionRequestMessage` (`teammateMailbox.ts:488-507`). Field order
/// is the literal's: `type, request_id, agent_id, tool_name, tool_use_id,
/// description, input, permission_suggestions`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn create_permission_request_message(
    request_id: &str,
    agent_id: &str,
    tool_name: &str,
    tool_use_id: &str,
    description: &str,
    input: &Json,
    permission_suggestions: &[Json],
) -> Json {
    Object::new()
        .set("type", "permission_request")
        .set("request_id", request_id)
        .set("agent_id", agent_id)
        .set("tool_name", tool_name)
        .set("tool_use_id", tool_use_id)
        .set("description", description)
        .set("input", input.clone())
        .set(
            "permission_suggestions",
            Json::Array(permission_suggestions.to_vec()),
        )
        .finish()
}

/// `createPermissionResponseMessage` (`teammateMailbox.ts:512-536`). The `error`
/// variant takes `params.error || 'Permission denied'`, so an empty feedback
/// becomes that default; the `success` variant always writes a `response` object
/// whose members drop when undefined.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn create_permission_response_message(
    request_id: &str,
    approved: bool,
    error: Option<&str>,
    updated_input: Option<Json>,
    permission_updates: Option<Vec<Json>>,
) -> Json {
    if !approved {
        let error = error
            .filter(|text| !text.is_empty())
            .unwrap_or("Permission denied");
        return Object::new()
            .set("type", "permission_response")
            .set("request_id", request_id)
            .set("subtype", "error")
            .set("error", error)
            .finish();
    }
    let response = Object::new()
        .set_some("updated_input", updated_input)
        .set_some("permission_updates", permission_updates.map(Json::Array))
        .finish();
    Object::new()
        .set("type", "permission_response")
        .set("request_id", request_id)
        .set("subtype", "success")
        .set("response", response)
        .finish()
}

/// `isPermissionRequest` / `isPermissionResponse` / `isIdleNotification` /
/// `isShutdownRequest` all parse the text and compare `type`. Legacy is
/// *unvalidated* for these four (`teammateMailbox.ts:541-570`): it accepts any
/// object whose `type` matches, so this returns the parsed [`Json`] and callers
/// pull the fields they need.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn parse_typed_message(message_text: &str, expected_type: &str) -> Option<Json> {
    let json = Json::parse(message_text).ok()?;
    if !matches!(json, Json::Object(_)) {
        return None;
    }
    (json.get("type")?.as_str()? == expected_type).then_some(json)
}

/// `isPermissionRequest` (`teammateMailbox.ts:541-553`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_permission_request(message_text: &str) -> Option<Json> {
    parse_typed_message(message_text, "permission_request")
}

/// `isPermissionResponse` (`teammateMailbox.ts:558-570`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_permission_response(message_text: &str) -> Option<Json> {
    parse_typed_message(message_text, "permission_response")
}

/// `isIdleNotification` (`teammateMailbox.ts:435-447`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_idle_notification(message_text: &str) -> Option<Json> {
    parse_typed_message(message_text, "idle_notification")
}

/// `isSandboxPermissionRequest` (`teammateMailbox.ts:650-662`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_sandbox_permission_request(message_text: &str) -> Option<Json> {
    parse_typed_message(message_text, "sandbox_permission_request")
}

/// `isSandboxPermissionResponse` (`teammateMailbox.ts:667-679`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_sandbox_permission_response(message_text: &str) -> Option<Json> {
    parse_typed_message(message_text, "sandbox_permission_response")
}

/// `isPermissionRelatedResponse` (`src/utils/inProcessTeammateHelpers.ts:97`–`:102`):
/// either a tool permission response or a sandbox (network host) response. The
/// `!!` in legacy makes both parsers' truthiness collapse to one bool; the
/// payload is not used by this caller.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_permission_related_response(message_text: &str) -> bool {
    is_permission_response(message_text).is_some()
        || is_sandbox_permission_response(message_text).is_some()
}

/// `getLeaderName` (`permissionSync.ts:651-667`): the member whose `agentId` is
/// `leadAgentId`, else the literal `team-lead`. `None` only when the team file is
/// unreadable.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_leader_name(store: &SwarmStore, team_name: &str) -> Option<String> {
    let team_file = store.read_team_file(team_name)?;
    Some(team_file.leader_name())
}

/// `sendPermissionRequestViaMailbox` (`permissionSync.ts:676-722`). `false` when
/// the leader cannot be resolved or the mailbox write fails; `true` after the
/// message lands in the leader's inbox.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn send_permission_request_via_mailbox(
    store: &SwarmStore,
    request: &SwarmPermissionRequest,
) -> bool {
    let Some(leader_name) = get_leader_name(store, &request.team_name) else {
        return false;
    };
    let message = create_permission_request_message(
        &request.id,
        &request.worker_name,
        &request.tool_name,
        &request.tool_use_id,
        &request.description,
        &request.input,
        &request.permission_suggestions,
    );
    let entry = MailboxEntry {
        from: request.worker_name.clone(),
        text: to_pretty_string_for_message(&message),
        timestamp: iso_timestamp(),
        read: false,
        color: request.worker_color.clone(),
        summary: None,
    };
    store
        .write_to_mailbox(&leader_name, &entry, &request.team_name)
        .is_ok()
}

/// `jsonStringify(message)` with no indentation — every mailbox payload is the
/// compact form (`permissionSync.ts:704`), while the *envelope* is pretty.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn to_pretty_string_for_message(message: &Json) -> String {
    message.to_string_indent(0)
}

/// `sendPermissionResponseViaMailbox` (`permissionSync.ts:734-783`). The sender
/// is `getAgentName() || 'team-lead'`, and unlike the request path the envelope
/// carries no color.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn send_permission_response_via_mailbox(
    store: &SwarmStore,
    worker_name: &str,
    resolution: &PermissionResolution,
    request_id: &str,
    team_name: &str,
    leader_name_override: Option<&str>,
) -> bool {
    if team_name.is_empty() {
        return false;
    }
    let message = create_permission_response_message(
        request_id,
        resolution.decision == ResolutionDecision::Approved,
        resolution.feedback.as_deref(),
        resolution.updated_input.clone(),
        resolution.permission_updates.clone(),
    );
    let sender_name = leader_name_override
        .filter(|name| !name.is_empty())
        .unwrap_or(super::TEAM_LEAD_NAME)
        .to_owned();
    let entry = MailboxEntry {
        from: sender_name,
        text: to_pretty_string_for_message(&message),
        timestamp: iso_timestamp(),
        read: false,
        color: None,
        summary: None,
    };
    store
        .write_to_mailbox(worker_name, &entry, team_name)
        .is_ok()
}

/// `createSandboxPermissionRequestMessage`
/// (`teammateMailbox.ts:612-628`): note `hostPattern: { host }` and `createdAt`
/// as a number, while the response uses a string `timestamp`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn create_sandbox_permission_request_message(
    request_id: &str,
    worker_id: &str,
    worker_name: &str,
    worker_color: Option<&str>,
    host: &str,
) -> Json {
    Object::new()
        .set("type", "sandbox_permission_request")
        .set("requestId", request_id)
        .set("workerId", worker_id)
        .set("workerName", worker_name)
        .set_some("workerColor", worker_color)
        .set("hostPattern", Object::new().set("host", host).finish())
        .set("createdAt", now_millis())
        .finish()
}

/// `createSandboxPermissionResponseMessage` (`teammateMailbox.ts:633-645`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn create_sandbox_permission_response_message(
    request_id: &str,
    host: &str,
    allow: bool,
) -> Json {
    Object::new()
        .set("type", "sandbox_permission_response")
        .set("requestId", request_id)
        .set("host", host)
        .set("allow", allow)
        .set("timestamp", iso_timestamp())
        .finish()
}

/// `sendSandboxPermissionRequestViaMailbox` (`permissionSync.ts:805-869`). All
/// four preconditions must hold — team, leader, worker id and worker name — and
/// each failure returns false rather than throwing.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn send_sandbox_permission_request_via_mailbox(
    store: &SwarmStore,
    identity: &super::teammate::TeammateContext,
    host: &str,
    request_id: &str,
    team_name: &str,
) -> bool {
    if team_name.is_empty() {
        return false;
    }
    let Some(leader_name) = get_leader_name(store, team_name) else {
        return false;
    };
    if identity.agent_id.is_empty() || identity.agent_name.is_empty() {
        return false;
    }
    let message = create_sandbox_permission_request_message(
        request_id,
        &identity.agent_id,
        &identity.agent_name,
        (!identity.color.is_empty()).then_some(identity.color.as_str()),
        host,
    );
    let entry = MailboxEntry {
        from: identity.agent_name.clone(),
        text: to_pretty_string_for_message(&message),
        timestamp: iso_timestamp(),
        read: false,
        color: (!identity.color.is_empty()).then(|| identity.color.clone()),
        summary: None,
    };
    store
        .write_to_mailbox(&leader_name, &entry, team_name)
        .is_ok()
}

/// `sendSandboxPermissionResponseViaMailbox` (`permissionSync.ts:882-928`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn send_sandbox_permission_response_via_mailbox(
    store: &SwarmStore,
    worker_name: &str,
    request_id: &str,
    host: &str,
    allow: bool,
    team_name: &str,
    leader_name_override: Option<&str>,
) -> bool {
    if team_name.is_empty() {
        return false;
    }
    let message = create_sandbox_permission_response_message(request_id, host, allow);
    let sender_name = leader_name_override
        .filter(|name| !name.is_empty())
        .unwrap_or(super::TEAM_LEAD_NAME)
        .to_owned();
    let entry = MailboxEntry {
        from: sender_name,
        text: to_pretty_string_for_message(&message),
        timestamp: iso_timestamp(),
        read: false,
        color: None,
        summary: None,
    };
    store
        .write_to_mailbox(worker_name, &entry, team_name)
        .is_ok()
}

// ---------------------------------------------------------------------------
// request/response round trip — inProcessRunner.ts:337-449
// ---------------------------------------------------------------------------

/// One recorded step of the two-sided permission traffic, in order. The
/// recorder is a `Vec` the caller owns; production logs it, tests assert on it
/// instead of sleeping on the 500 ms mailbox poll.
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum PermissionTraffic {
    /// Worker -> leader (`sendPermissionRequestViaMailbox`, `:676-722`).
    RequestSent {
        request_id: String,
        from: String,
        to: String,
        tool_name: String,
    },
    /// Leader -> worker (`sendPermissionResponseViaMailbox`, `:734-783`).
    ResponseSent {
        request_id: String,
        from: String,
        to: String,
        decision: String,
    },
    /// The worker consumed the matching response from its own inbox.
    ResponseReceived {
        request_id: String,
        decision: String,
    },
    /// No response arrived before the deadline.
    TimedOut { request_id: String },
    /// The lifecycle controller fired while the worker was waiting.
    Aborted { request_id: String },
}

/// How the mailbox fallback of `createInProcessCanUseTool`
/// (`inProcessRunner.ts:337-449`) resolves.
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum PermissionWaitOutcome {
    Approved {
        updated_input: Option<Json>,
        permission_updates: Vec<Json>,
    },
    Rejected {
        feedback: Option<String>,
    },
    TimedOut,
    Aborted,
}

/// `PERMISSION_POLL_INTERVAL_MS` (`inProcessRunner.ts:114`) plus the one
/// addition: a deadline, so a lost response cannot leave a teammate polling
/// forever.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PermissionWaitOptions {
    pub poll_interval: Duration,
    pub timeout: Duration,
}

impl Default for PermissionWaitOptions {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_millis(500),
            timeout: Duration::from_secs(60),
        }
    }
}

/// `params.teamName || getTeamName()` and the other three identity fallbacks
/// (`permissionSync.ts:178-181`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn fill_identity_defaults(
    params: PermissionRequestParams,
    identity: &super::teammate::TeammateContext,
) -> PermissionRequestParams {
    fn first_non_empty(primary: Option<String>, fallback: &str) -> Option<String> {
        primary
            .filter(|value| !value.is_empty())
            .or_else(|| (!fallback.is_empty()).then(|| fallback.to_owned()))
    }
    PermissionRequestParams {
        team_name: first_non_empty(params.team_name, &identity.team_name),
        worker_id: first_non_empty(params.worker_id, &identity.agent_id),
        worker_name: first_non_empty(params.worker_name, &identity.agent_name),
        worker_color: first_non_empty(params.worker_color, &identity.color),
        ..params
    }
}

/// Worker side of the mailbox round trip: create the request, send it to the
/// leader's inbox, then poll the worker's own inbox until the matching
/// response arrives, the lifecycle aborts, or the deadline passes.
///
/// `Err` is `createPermissionRequest`'s three throws (`permissionSync.ts:183-191`);
/// a request that cannot be delivered is reported as [`PermissionWaitOutcome::TimedOut`]
/// without burning the deadline, because no response can arrive.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn request_permission_round_trip(
    store: &SwarmStore,
    identity: &super::teammate::TeammateContext,
    params: PermissionRequestParams,
    abort: &AbortHandle,
    options: &PermissionWaitOptions,
    recorder: &mut Vec<PermissionTraffic>,
) -> Result<PermissionWaitOutcome, CreateRequestError> {
    let request = create_permission_request(fill_identity_defaults(params, identity))?;
    let Some(leader_name) = get_leader_name(store, &request.team_name) else {
        recorder.push(PermissionTraffic::TimedOut {
            request_id: request.id.clone(),
        });
        return Ok(PermissionWaitOutcome::TimedOut);
    };
    if !send_permission_request_via_mailbox(store, &request) {
        recorder.push(PermissionTraffic::TimedOut {
            request_id: request.id.clone(),
        });
        return Ok(PermissionWaitOutcome::TimedOut);
    }
    recorder.push(PermissionTraffic::RequestSent {
        request_id: request.id.clone(),
        from: request.worker_name.clone(),
        to: leader_name,
        tool_name: request.tool_name.clone(),
    });
    Ok(await_permission_response(
        store,
        identity,
        &request.id,
        abort,
        options,
        recorder,
    ))
}

/// The worker's poll loop (`inProcessRunner.ts:385-448`): an unread
/// `permission_response` with the matching `request_id` is marked read and
/// turned into a decision.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn await_permission_response(
    store: &SwarmStore,
    identity: &super::teammate::TeammateContext,
    request_id: &str,
    abort: &AbortHandle,
    options: &PermissionWaitOptions,
    recorder: &mut Vec<PermissionTraffic>,
) -> PermissionWaitOutcome {
    let deadline = Instant::now() + options.timeout;
    loop {
        if abort.is_aborted() {
            recorder.push(PermissionTraffic::Aborted {
                request_id: request_id.to_owned(),
            });
            return PermissionWaitOutcome::Aborted;
        }

        let messages = store.read_mailbox(&identity.agent_name, &identity.team_name);
        for (index, entry) in messages.iter().enumerate() {
            if entry.read {
                continue;
            }
            let Some(parsed) = is_permission_response(&entry.text) else {
                continue;
            };
            if parsed.get("request_id").and_then(Json::as_str) != Some(request_id) {
                continue;
            }
            let _ = store.mark_message_as_read_by_index(
                &identity.agent_name,
                &identity.team_name,
                index,
            );
            let approved = parsed.get("subtype").and_then(Json::as_str) == Some("success");
            recorder.push(PermissionTraffic::ResponseReceived {
                request_id: request_id.to_owned(),
                decision: if approved { "approved" } else { "rejected" }.to_owned(),
            });
            if !approved {
                return PermissionWaitOutcome::Rejected {
                    feedback: parsed
                        .get("error")
                        .and_then(Json::as_str)
                        .map(str::to_owned),
                };
            }
            let response = parsed.get("response");
            return PermissionWaitOutcome::Approved {
                updated_input: response
                    .and_then(|response| response.get("updated_input"))
                    .cloned(),
                permission_updates: response
                    .and_then(|response| response.get("permission_updates"))
                    .and_then(Json::as_array)
                    .map(<[Json]>::to_vec)
                    .unwrap_or_default(),
            };
        }

        let now = Instant::now();
        if now >= deadline {
            recorder.push(PermissionTraffic::TimedOut {
                request_id: request_id.to_owned(),
            });
            return PermissionWaitOutcome::TimedOut;
        }
        thread::sleep(
            options
                .poll_interval
                .min(deadline.saturating_duration_since(now)),
        );
    }
}

/// Leader side of the round trip: the next unread `permission_request` in
/// `leader_name`'s inbox is marked read, resolved with `resolution`, and the
/// matching response is sent to the requesting worker. Returns the request id
/// it handled, or `None` when the inbox holds no request.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn respond_to_next_permission_request(
    store: &SwarmStore,
    leader_name: &str,
    team_name: &str,
    resolution: &PermissionResolution,
    recorder: &mut Vec<PermissionTraffic>,
) -> Option<String> {
    let messages = store.read_mailbox(leader_name, team_name);
    let (index, payload) = messages.iter().enumerate().find_map(|(index, entry)| {
        if entry.read {
            return None;
        }
        Some((index, is_permission_request(&entry.text)?))
    })?;
    let request_id = payload.get("request_id").and_then(Json::as_str)?.to_owned();
    let worker_name = payload
        .get("agent_id")
        .and_then(Json::as_str)
        .unwrap_or_default()
        .to_owned();
    let _ = store.mark_message_as_read_by_index(leader_name, team_name, index);
    if worker_name.is_empty() {
        return Some(request_id);
    }
    if send_permission_response_via_mailbox(
        store,
        &worker_name,
        resolution,
        &request_id,
        team_name,
        Some(leader_name),
    ) {
        recorder.push(PermissionTraffic::ResponseSent {
            request_id: request_id.clone(),
            from: leader_name.to_owned(),
            to: worker_name,
            decision: match resolution.decision {
                ResolutionDecision::Approved => "approved",
                ResolutionDecision::Rejected => "rejected",
            }
            .to_owned(),
        });
    }
    Some(request_id)
}

// ---------------------------------------------------------------------------
// leaderPermissionBridge.ts
// ---------------------------------------------------------------------------

/// One entry on the leader's `ToolUseConfirm` queue. Legacy stores the whole
/// React-side object (`leaderPermissionBridge.ts:16-18` passes an
/// `updater: (prev: ToolUseConfirm[]) => ToolUseConfirm[]`); the runner only ever
/// *appends* one item and filters by `toolUseID`, so the append form is enough
/// for the leader side and keeps this module free of UI types. The payload each
/// field carries is documented at the construction site in
/// [`super::teammate::create_in_process_can_use_tool`].
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ToolUseConfirmItem {
    pub tool_use_id: String,
    pub tool_name: String,
    pub description: String,
    pub input: Json,
    /// `workerBadge`: `Some((name, color))` only when the teammate has a color
    /// (`inProcessRunner.ts:234-236`).
    pub worker_badge: Option<(String, String)>,
    /// Millisecond timestamp the prompt started, so the leader can subtract the
    /// wait from elapsed time (`inProcessRunner.ts:233`).
    pub permission_prompt_start_ms: u64,
}

/// A queue updater — `(prev: ToolUseConfirm[]) => ToolUseConfirm[]`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub type ConfirmQueueUpdater =
    Arc<dyn Fn(Vec<ToolUseConfirmItem>) -> Vec<ToolUseConfirmItem> + Send + Sync>;

/// The `setToolUseConfirmQueue` the REPL registers.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub type SetToolUseConfirmQueue = Arc<dyn Fn(ConfirmQueueUpdater) + Send + Sync>;

/// The `setToolPermissionContext` the REPL registers, with `preserveMode`
/// (`leaderPermissionBridge.ts:20-23`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub type SetToolPermissionContext = Arc<dyn Fn(Json, bool) + Send + Sync>;

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn bridge() -> &'static Mutex<BridgeState> {
    static BRIDGE: OnceLock<Mutex<BridgeState>> = OnceLock::new();
    BRIDGE.get_or_init(|| Mutex::new(BridgeState::default()))
}

#[derive(Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct BridgeState {
    confirm_queue: Option<SetToolUseConfirmQueue>,
    permission_context: Option<SetToolPermissionContext>,
}

/// Lock the process-global bridge, recovering from a poisoned guard.
///
/// These setters run in the REPL thread and are read from teammate threads. A
/// panic while the bridge was held used to make every later register/read
/// panic; the state is a pair of replace-whole-value closures, so the last
/// complete state is still meaningful for both the reader and the writer.
fn bridge_lock() -> std::sync::MutexGuard<'static, BridgeState> {
    bridge()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `registerLeaderToolUseConfirmQueue` (`leaderPermissionBridge.ts:28-32`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn register_leader_tool_use_confirm_queue(setter: SetToolUseConfirmQueue) {
    bridge_lock().confirm_queue = Some(setter);
}

/// `getLeaderToolUseConfirmQueue` (`:34-36`). `None` means the mailbox fallback
/// must be used — the exact branch `createInProcessCanUseTool` tests at
/// `inProcessRunner.ts:195-198`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_leader_tool_use_confirm_queue() -> Option<SetToolUseConfirmQueue> {
    bridge_lock().confirm_queue.clone()
}

/// `unregisterLeaderToolUseConfirmQueue` (`:38-40`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn unregister_leader_tool_use_confirm_queue() {
    bridge_lock().confirm_queue = None;
}

/// `registerLeaderSetToolPermissionContext` (`:42-46`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn register_leader_set_tool_permission_context(setter: SetToolPermissionContext) {
    bridge_lock().permission_context = Some(setter);
}

/// `getLeaderSetToolPermissionContext` (`:48-50`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_leader_set_tool_permission_context() -> Option<SetToolPermissionContext> {
    bridge_lock().permission_context.clone()
}

/// `unregisterLeaderSetToolPermissionContext` (`:52-54`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn unregister_leader_set_tool_permission_context() {
    bridge_lock().permission_context = None;
}

/// Both at once — a convenience for the REPL teardown path.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn unregister_leader_bridge() {
    unregister_leader_tool_use_confirm_queue();
    unregister_leader_set_tool_permission_context();
}

// ---------------------------------------------------------------------------
// reconnection.ts
// ---------------------------------------------------------------------------

/// `AppState['teamContext']` as `reconnection.ts` returns it. `teammates: {}` is
/// the literal, and `isLeader` is `!agentId`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct InitialTeamContext {
    pub team_name: String,
    pub team_file_path: String,
    pub lead_agent_id: String,
    pub self_agent_id: String,
    pub self_agent_name: String,
    pub is_leader: bool,
}

/// `computeInitialTeamContext` (`reconnection.ts:23-66`): `None` when there is no
/// teammate context (both name and id required), and also when the team file
/// cannot be read — legacy logs an error naming the team and returns undefined.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn compute_initial_team_context(
    store: &SwarmStore,
    context: Option<&super::teammate::DynamicTeamContext>,
) -> Option<InitialTeamContext> {
    let context = context?;
    if context.team_name.is_empty() || context.agent_name.is_empty() {
        return None;
    }
    let team_file: TeamFile = store.read_team_file(&context.team_name)?;
    Some(InitialTeamContext {
        team_name: context.team_name.clone(),
        team_file_path: store.team_file_path_string(&context.team_name),
        lead_agent_id: team_file.lead_agent_id,
        self_agent_id: context.agent_id.clone(),
        self_agent_name: context.agent_name.clone(),
        is_leader: context.agent_id.is_empty(),
    })
}

/// The outcome of `initializeTeammateContextFromSession` (`reconnection.ts:75-119`).
/// Legacy returns void and mutates AppState; the caller applies this to its own
/// state, so the two early-return paths are distinguishable here as `None`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn teammate_context_from_session(
    store: &SwarmStore,
    team_name: &str,
    agent_name: &str,
) -> Option<InitialTeamContext> {
    let team_file = store.read_team_file(team_name)?;
    // A member that has been removed leaves `agentId` undefined; legacy stores
    // `member?.agentId` and carries on, so `self_agent_id` becomes "".
    let agent_id = team_file
        .members
        .iter()
        .find(|member| member.name == agent_name)
        .map(|member| member.agent_id.clone())
        .unwrap_or_default();
    Some(InitialTeamContext {
        team_name: team_name.to_owned(),
        team_file_path: store.team_file_path_string(team_name),
        lead_agent_id: team_file.lead_agent_id,
        self_agent_id: agent_id,
        self_agent_name: agent_name.to_owned(),
        is_leader: false,
    })
}
