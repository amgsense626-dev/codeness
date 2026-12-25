//! Team and mailbox state for `TeamCreate`, `TeamDelete` and `SendMessage`.
//!
//! Ported from `src/utils/swarm/teamHelpers.ts`, `src/utils/teammateMailbox.ts`
//! and the two team tools. On-disk layout is the legacy layout, because a team
//! is shared between processes (a leader plus tmux/in-process teammates):
//!
//! * team file: `<config home>/teams/<sanitizeName(teamName)>/config.json`
//!   (pretty-printed JSON, 2-space indent)
//! * inbox file:
//!   `<config home>/teams/<sanitizePathComponent(teamName)>/inboxes/<sanitizePathComponent(agentName)>.json`
//!   — an array of `{from, text, timestamp, read, color?, summary?}`, created as
//!   `[]`, appended under an `<path>.lock` sidecar
//!
//! Ordinary team-document read/modify/write operations also take the stable
//! `.teams/.<sanitizeName(teamName)>.lock` lifecycle sidecar across reread,
//! edit, size validation and atomic replacement. This serializes cooperating
//! Rust processes and avoids exposing a truncated JSON file to lock-free
//! readers. The legacy TypeScript implementation does not currently take this
//! advisory lock, so cross-implementation concurrent team-file writes are not
//! fully coordinated.
//!
//! Note the two different sanitizers: `getTeamFilePath` uses `sanitizeName`
//! (lowercased, alnum only) while `getInboxPath` uses `sanitizePathComponent`
//! (case preserved, `-`/`_` allowed). Both are reproduced exactly, and the
//! unmodified team name is what the tools report back — legacy keeps the raw
//! name in `AppState.teamContext` and only sanitizes for the path.
use super::json_ordered::Json;
use super::ordered_json::{Object, array, to_pretty_string};
use super::task_store::{now_millis, sanitize_name, sanitize_path_component};
use crate::fs_atomic::{WriteOptions, write_atomic};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    io::{self, Read},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

pub const TEAM_CREATE_TOOL_NAME: &str = "TeamCreate";
pub const TEAM_DELETE_TOOL_NAME: &str = "TeamDelete";
pub const SEND_MESSAGE_TOOL_NAME: &str = "SendMessage";

/// `TEAM_LEAD_NAME` in `src/utils/swarm/constants.ts`.
pub const TEAM_LEAD_NAME: &str = "team-lead";

/// `LOCK_OPTIONS.retries` in `teammateMailbox.ts` is 10 at 5-100 ms; the same
/// budget expressed as a wall-clock deadline.
const MAILBOX_LOCK_BUDGET: Duration = Duration::from_millis(1_000);
const MAX_TEAM_DOCUMENT_BYTES: u64 = 4 * 1024 * 1024;
const MAX_MAILBOX_DOCUMENT_BYTES: u64 = 4 * 1024 * 1024;
const TEAM_UPDATE_LOCK_BUDGET: Duration = Duration::from_secs(10);

fn read_bounded_team_file(path: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
    let file = fs::File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "team document is not a regular file",
        ));
    }
    let initial_len = metadata.len();
    if initial_len > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "team document exceeds size limit",
        ));
    }
    read_bounded_team_reader(file, initial_len, max_bytes)
}

fn read_bounded_team_reader(
    mut reader: impl Read,
    initial_len: u64,
    max_bytes: u64,
) -> io::Result<Vec<u8>> {
    if initial_len > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "team document exceeds size limit",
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
            "team document exceeds size limit",
        ));
    }
    Ok(bytes)
}

fn serialize_bounded_team_document(document: &Json) -> Result<Vec<u8>> {
    if json_pretty_size_with_limit(document, 0, MAX_TEAM_DOCUMENT_BYTES as usize).is_none() {
        bail!("team document exceeds the {MAX_TEAM_DOCUMENT_BYTES}-byte size limit");
    }
    let serialized = to_pretty_string(document).into_bytes();
    debug_assert!(serialized.len() as u64 <= MAX_TEAM_DOCUMENT_BYTES);
    Ok(serialized)
}

/// Return the exact byte length of `Json::to_string_indent(2)` while stopping
/// once the configured cap would be exceeded. This prevents an oversized team
/// document from first allocating an equally oversized serialized buffer.
fn json_pretty_size_with_limit(value: &Json, depth: usize, limit: usize) -> Option<usize> {
    fn add(total: &mut usize, amount: usize, limit: usize) -> Option<()> {
        *total = total.checked_add(amount)?;
        (*total <= limit).then_some(())
    }

    fn string_size(value: &str) -> Option<usize> {
        let mut size = 2usize; // surrounding quotes
        for character in value.chars() {
            let encoded = match character {
                '"' | '\\' | '\u{8}' | '\u{c}' | '\n' | '\r' | '\t' => 2,
                character if (character as u32) < 0x20 => 6,
                character => character.len_utf8(),
            };
            size = size.checked_add(encoded)?;
        }
        Some(size)
    }

    fn indentation(depth: usize) -> Option<usize> {
        depth.checked_mul(2)
    }

    let mut size = 0usize;
    match value {
        Json::Null => add(&mut size, 4, limit)?,
        Json::Bool(true) => add(&mut size, 4, limit)?,
        Json::Bool(false) => add(&mut size, 5, limit)?,
        Json::Number(raw) => add(&mut size, raw.len(), limit)?,
        Json::String(text) => add(&mut size, string_size(text)?, limit)?,
        Json::Array(items) => {
            add(&mut size, 1, limit)?; // '['
            if !items.is_empty() {
                let child_depth = depth.checked_add(1)?;
                for (index, item) in items.iter().enumerate() {
                    if index != 0 {
                        add(&mut size, 1, limit)?; // ','
                    }
                    add(&mut size, 1, limit)?; // newline
                    add(&mut size, indentation(child_depth)?, limit)?;
                    let child_limit = limit.saturating_sub(size);
                    let child_size = json_pretty_size_with_limit(item, child_depth, child_limit)?;
                    add(&mut size, child_size, limit)?;
                }
                add(&mut size, 1, limit)?; // newline
                add(&mut size, indentation(depth)?, limit)?;
            }
            add(&mut size, 1, limit)?; // ']'
        }
        Json::Object(entries) => {
            add(&mut size, 1, limit)?; // '{'
            if !entries.is_empty() {
                let child_depth = depth.checked_add(1)?;
                for (index, (key, value)) in entries.iter().enumerate() {
                    if index != 0 {
                        add(&mut size, 1, limit)?; // ','
                    }
                    add(&mut size, 1, limit)?; // newline
                    add(&mut size, indentation(child_depth)?, limit)?;
                    add(&mut size, string_size(key)?, limit)?;
                    add(&mut size, 2, limit)?; // ':' plus one space
                    let child_limit = limit.saturating_sub(size);
                    let child_size = json_pretty_size_with_limit(value, child_depth, child_limit)?;
                    add(&mut size, child_size, limit)?;
                }
                add(&mut size, 1, limit)?; // newline
                add(&mut size, indentation(depth)?, limit)?;
            }
            add(&mut size, 1, limit)?; // '}'
        }
    }
    Some(size)
}

#[cfg(test)]
mod team_document_bounds_tests {
    use super::read_bounded_team_reader;
    use std::io::{self, Read};

    struct CountingReader {
        bytes: Vec<u8>,
        pos: usize,
    }
    impl Read for CountingReader {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let end = (self.pos + out.len()).min(self.bytes.len());
            let n = end - self.pos;
            out[..n].copy_from_slice(&self.bytes[self.pos..end]);
            self.pos = end;
            Ok(n)
        }
    }

    #[test]
    fn team_reader_accepts_exact_limit_and_rejects_one_over() {
        assert_eq!(
            read_bounded_team_reader(std::io::Cursor::new(b"1234"), 4, 4).unwrap(),
            b"1234"
        );
        assert!(read_bounded_team_reader(std::io::Cursor::new(b"12345"), 5, 4).is_err());
    }

    #[test]
    fn oversized_team_metadata_is_rejected_before_reading() {
        struct NoRead;
        impl Read for NoRead {
            fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
                panic!("oversized metadata must reject before reading");
            }
        }

        assert!(read_bounded_team_reader(NoRead, 5, 4).is_err());
    }

    #[test]
    fn team_serializer_rejects_documents_over_the_read_limit() {
        use super::serialize_bounded_team_document;
        use crate::tools::ordered_json::Object;

        let document = Object::new()
            .set("large", "x".repeat(4 * 1024 * 1024))
            .finish();
        assert!(serialize_bounded_team_document(&document).is_err());
    }

    #[test]
    fn team_serializer_accepts_document_at_exact_limit() {
        use super::{MAX_TEAM_DOCUMENT_BYTES, serialize_bounded_team_document};
        use crate::tools::json_ordered::Json;
        let expected = MAX_TEAM_DOCUMENT_BYTES as usize;

        let document = Json::String("x".repeat(expected - 2));
        let bytes = serialize_bounded_team_document(&document).unwrap();
        assert_eq!(bytes.len() as u64, MAX_TEAM_DOCUMENT_BYTES);
    }

    #[test]
    fn mailbox_reader_growth_consumes_only_cap_plus_one() {
        let mut reader = CountingReader {
            bytes: vec![b'x'; 9],
            pos: 0,
        };
        assert!(read_bounded_team_reader(&mut reader, 1, 4).is_err());
        assert_eq!(reader.pos, 5);
    }
}

#[cfg(test)]
mod team_transaction_tests {
    use super::{TeamStore, read_bounded_team_file};
    use crate::tools::ordered_json::Object;
    use std::sync::{Arc, Barrier};

    #[test]
    fn independent_team_stores_preserve_concurrent_field_updates() {
        let directory = tempfile::tempdir().expect("team transaction directory");
        let initial = Object::new()
            .set(
                "members",
                crate::tools::json_ordered::Json::Array(Vec::new()),
            )
            .finish();
        let store = TeamStore::new(directory.path());
        store.write_team_file("workers", &initial).unwrap();

        let start = Arc::new(Barrier::new(3));
        let mut workers = Vec::new();
        for field in ["left", "right"] {
            let worker_store = TeamStore::new(directory.path());
            let worker_start = Arc::clone(&start);
            workers.push(std::thread::spawn(move || {
                worker_start.wait();
                for value in 1..=12 {
                    worker_store
                        .update_team_file_json("workers", |document| {
                            document.set(
                                field,
                                crate::tools::json_ordered::Json::Number(value.to_string()),
                            );
                            Some(true)
                        })
                        .expect("commit update");
                }
            }));
        }
        start.wait();
        for worker in workers {
            worker.join().expect("join team update worker");
        }
        let path = store.team_file("workers");
        let bytes = read_bounded_team_file(&path, 4 * 1024 * 1024).unwrap();
        let text = String::from_utf8(bytes).unwrap();
        let json = crate::tools::json_ordered::Json::parse(&text).unwrap();
        assert_eq!(
            json.get("left")
                .and_then(crate::tools::json_ordered::Json::as_u64),
            Some(12)
        );
        assert_eq!(
            json.get("right")
                .and_then(crate::tools::json_ordered::Json::as_u64),
            Some(12)
        );
        assert!(json.get("members").is_some(), "unmodified data is retained");
    }

    #[test]
    fn rejected_oversized_team_write_keeps_existing_document() {
        let directory = tempfile::tempdir().expect("team transaction directory");
        let store = TeamStore::new(directory.path());
        let path = store.team_file("workers");
        let old = Object::new().set("name", "workers").finish();
        store.write_team_file("workers", &old).unwrap();
        let before = std::fs::read(&path).unwrap();

        let oversized = Object::new()
            .set("large", "x".repeat(4 * 1024 * 1024))
            .finish();
        assert!(store.write_team_file("workers", &oversized).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn oversized_transaction_edit_keeps_existing_document() {
        let directory = tempfile::tempdir().expect("team transaction directory");
        let store = TeamStore::new(directory.path());
        let path = store.team_file("workers");
        let old = Object::new().set("name", "workers").finish();
        store.write_team_file("workers", &old).unwrap();
        let before = std::fs::read(&path).unwrap();

        assert!(
            store
                .update_team_file_json("workers", |document| {
                    document.set(
                        "large",
                        crate::tools::json_ordered::Json::String("x".repeat(4 * 1024 * 1024)),
                    );
                    Some(true)
                })
                .is_err()
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
}

/// Identity of this process within a team, mirroring `src/utils/teammate.ts`:
/// `CLAUDE_CODE_AGENT_NAME` / `CLAUDE_CODE_TEAM_NAME` /
/// `CLAUDE_CODE_AGENT_COLOR`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TeamIdentity {
    pub agent_name: Option<String>,
    pub agent_id: Option<String>,
    pub team_name: Option<String>,
    pub color: Option<String>,
}

impl TeamIdentity {
    /// `getAgentName()` / `getTeamName()` / `getTeammateColor()` /
    /// `getAgentId()`, read from the environment legacy reads.
    pub fn from_env() -> Self {
        let env = |name: &str| {
            std::env::var(name)
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        };
        Self {
            agent_name: env("CLAUDE_CODE_AGENT_NAME"),
            agent_id: env("CLAUDE_CODE_AGENT_ID"),
            team_name: env("CLAUDE_CODE_TEAM_NAME"),
            color: env("CLAUDE_CODE_AGENT_COLOR"),
        }
    }

    /// The sender name `handleMessage`/`handleBroadcast` compute: the agent
    /// name, else `teammate` when this process is a teammate, else `team-lead`.
    pub fn sender_name(&self) -> String {
        if let Some(name) = &self.agent_name {
            return name.clone();
        }
        if self.is_teammate() {
            return "teammate".to_owned();
        }
        TEAM_LEAD_NAME.to_owned()
    }

    /// `isTeammate()` for the env-driven case: an agent id (or name) means this
    /// process was spawned as a teammate rather than leading the session.
    pub fn is_teammate(&self) -> bool {
        self.agent_id.is_some() || self.agent_name.is_some()
    }
}

/// Where team and task state lives. Same home directory as the task store, so
/// `<home>/teams/...` and `<home>/tasks/...` stay siblings as the legacy TeamCreate
/// prompt describes.
#[derive(Clone, Debug)]
pub struct TeamStore {
    home: PathBuf,
}

impl TeamStore {
    fn resolve_team_target(&self, path: &Path) -> Result<PathBuf> {
        let original_parent = path.parent().context("team file has no parent directory")?;
        let expected_parent = fs::canonicalize(original_parent).with_context(|| {
            format!(
                "could not resolve team directory {}",
                original_parent.display()
            )
        })?;
        let resolved = crate::config_transaction::resolve_symlink_chain(path)?;
        let team_root = fs::canonicalize(self.home.join("teams")).with_context(|| {
            format!("could not resolve team root under {}", self.home.display())
        })?;
        let resolved_parent = resolved.parent().with_context(|| {
            format!("team file has no parent directory: {}", resolved.display())
        })?;
        let canonical_parent = fs::canonicalize(resolved_parent).with_context(|| {
            format!(
                "could not resolve team file parent {}",
                resolved_parent.display()
            )
        })?;
        if !canonical_parent.starts_with(&team_root) || canonical_parent != expected_parent {
            bail!(
                "team file target escapes the teams directory: {}",
                resolved.display()
            );
        }
        let leaf = resolved
            .file_name()
            .context("team file target has no name")?;
        Ok(canonical_parent.join(leaf))
    }

    pub(crate) fn resolved_team_file(&self, team_name: &str) -> Result<PathBuf> {
        self.resolve_team_target(&self.team_file(team_name))
    }

    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self { home: home.into() }
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    /// `getTeamDir`.
    pub fn team_dir(&self, team_name: &str) -> PathBuf {
        self.home.join("teams").join(sanitize_name(team_name))
    }

    /// `getTeamFilePath`.
    pub fn team_file(&self, team_name: &str) -> PathBuf {
        self.team_dir(team_name).join("config.json")
    }

    /// `getInboxPath`.
    pub fn inbox_path(&self, agent_name: &str, team_name: &str) -> PathBuf {
        self.home
            .join("teams")
            .join(sanitize_path_component(team_name))
            .join("inboxes")
            .join(format!("{}.json", sanitize_path_component(agent_name)))
    }

    /// `readTeamFile` for callers that inspect values (TeamDelete's member scan).
    /// [`TeamStore::read_team_file_json`] is the round-trip-safe variant.
    pub fn read_team_file(&self, team_name: &str) -> Option<Value> {
        let content = String::from_utf8(
            read_bounded_team_file(&self.team_file(team_name), MAX_TEAM_DOCUMENT_BYTES).ok()?,
        )
        .ok()?;
        serde_json::from_str(&content).ok()
    }

    /// `readTeamFile` through the ordered model, so a read-modify-write keeps the
    /// key order it read (Node's `JSON.parse` preserves object key order, and
    /// these files are shared with the TypeScript tree).
    pub fn read_team_file_json(&self, team_name: &str) -> Option<Json> {
        let content = String::from_utf8(
            read_bounded_team_file(&self.team_file(team_name), MAX_TEAM_DOCUMENT_BYTES).ok()?,
        )
        .ok()?;
        Json::parse(&content).ok()
    }

    pub fn team_exists(&self, team_name: &str) -> bool {
        self.team_file(team_name).is_file()
    }

    /// `writeTeamFileAsync` — mkdir -p then `JSON.stringify(teamFile, null, 2)`.
    pub fn write_team_file(&self, team_name: &str, team_file: &Json) -> Result<()> {
        let _reservation = self.reserve_team_update(team_name)?;
        self.write_team_file_under_reservation(team_name, team_file)
    }

    /// Update the current ordered document under the same stable lifecycle
    /// reservation used by create/delete. The closure and commit both run only
    /// after rereading the latest file, so cooperating processes cannot lose
    /// updates based on stale snapshots. `None` keeps the legacy missing/bad
    /// document no-op result.
    pub fn update_team_file_json(
        &self,
        team_name: &str,
        edit: impl FnOnce(&mut Json) -> Option<bool>,
    ) -> Result<bool> {
        let _reservation = self.reserve_team_update(team_name)?;
        let path = self.team_file(team_name);
        let Some(contents) = read_bounded_team_file(&path, MAX_TEAM_DOCUMENT_BYTES)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .and_then(|text| Json::parse(&text).ok())
        else {
            return Ok(false);
        };
        let mut document = contents;
        let Some(changed) = edit(&mut document) else {
            return Ok(false);
        };
        if changed {
            self.write_team_file_under_reservation(team_name, &document)?;
        }
        Ok(true)
    }

    fn write_team_file_under_reservation(&self, team_name: &str, team_file: &Json) -> Result<()> {
        let path = self.team_file(team_name);
        let parent = path.parent().context("team file has no parent directory")?;
        fs::create_dir_all(parent)
            .with_context(|| format!("could not create team directory {}", parent.display()))?;
        let bytes = serialize_bounded_team_document(team_file)?;
        let target = self.resolve_team_target(&path)?;
        write_atomic(&target, &bytes, &WriteOptions::default())
            .with_context(|| format!("could not write team file {}", path.display()))
    }

    /// Hold the stable lifecycle sidecar across an ordinary team document
    /// transaction. Create/delete use the same sidecar with try_lock and fail
    /// fast; mutations wait for them to finish, then reread the current file.
    fn reserve_team_update(&self, team_name: &str) -> Result<fs::File> {
        use fs4::FileExt as _;

        let name = sanitize_name(team_name);
        if name.is_empty() {
            bail!("team name is required");
        }
        let root = self.home.join("teams");
        fs::create_dir_all(&root)?;
        let reservation = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(root.join(format!(".{name}.lock")))
            .with_context(|| format!("could not open team lock for {team_name}"))?;
        let deadline = Instant::now() + TEAM_UPDATE_LOCK_BUDGET;
        loop {
            match fs4::FileExt::try_lock(&reservation) {
                Ok(()) => return Ok(reservation),
                Err(fs4::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(fs4::TryLockError::WouldBlock) => {
                    bail!("timed out reserving team document {team_name}");
                }
                Err(fs4::TryLockError::Error(error)) => {
                    return Err(error)
                        .with_context(|| format!("could not reserve team document {team_name}"));
                }
            }
        }
    }

    fn reserve_lifecycle(&self, team_name: &str) -> Result<fs::File> {
        let name = sanitize_name(team_name);
        if name.is_empty() {
            bail!("team name is required");
        }
        let root = self.home.join("teams");
        fs::create_dir_all(&root)?;
        let reservation = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(root.join(format!(".{name}.lock")))
            .with_context(|| format!("could not open team lock for {team_name}"))?;
        reservation
            .try_lock()
            .with_context(|| format!("could not reserve team name {team_name}; retry later"))?;
        Ok(reservation)
    }

    fn initialize_team(
        &self,
        team_name: &str,
        team_file: &Json,
        team_tasks: &super::task_store::TaskStore,
    ) -> Result<[u8; 16]> {
        use std::io::Write;

        let _reservation = self.reserve_lifecycle(team_name)?;
        let dir = self.team_dir(team_name);
        fs::create_dir_all(&dir)
            .with_context(|| format!("could not create team directory {}", dir.display()))?;
        let path = crate::fs_atomic::persist_destination(&self.team_file(team_name))?;
        let parent = path.parent().context("team file has no parent")?;
        match fs::symlink_metadata(&path) {
            Ok(_) => bail!("team file already exists: {}", path.display()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("could not inspect team file {}", path.display()));
            }
        }

        let bytes = serialize_bounded_team_document(team_file)?;
        let mut staged = tempfile::NamedTempFile::new_in(parent)
            .with_context(|| format!("could not stage team file {}", path.display()))?;
        staged
            .write_all(&bytes)
            .and_then(|()| staged.as_file().sync_all())
            .with_context(|| format!("could not write team file {}", path.display()))?;
        let mut generation = [0; 16];
        getrandom::fill(&mut generation)
            .map_err(|error| anyhow::anyhow!("could not generate team identity: {error}"))?;
        crate::fs_atomic::write_atomic(&dir.join(".generation"), &generation, &Default::default())?;
        team_tasks.reset_then(|| {
            staged
                .persist_noclobber(&path)
                .map_err(|error| error.error)
                .with_context(|| format!("could not publish team file {}", path.display()))?;
            Ok(generation)
        })
    }

    /// `cleanupTeamDirectories` for the parts this tree owns: remove the team
    /// directory and the team's task directory.
    ///
    /// Member worktrees belong to `EnterWorktree`/`ExitWorktree`; legacy only
    /// destroys a member worktree when the member recorded a `worktreePath`,
    /// which the Rust team file never writes.
    fn cleanup_team_directories(&self, team_name: &str) {
        remove_tree(&self.team_dir(team_name));
        // `getTasksDir(sanitizeName(teamName))` — sanitizePathComponent is a
        // no-op on an already-sanitized name.
        remove_tree(
            &self
                .home
                .join("tasks")
                .join(sanitize_path_component(&sanitize_name(team_name))),
        );
    }

    /// `readMailbox` — `[]` for a missing or unparsable inbox. Parsed through the
    /// ordered model so entries written by another process keep their key order
    /// when this one rewrites the file.
    pub fn read_mailbox(&self, agent_name: &str, team_name: &str) -> Vec<Json> {
        let Ok(bytes) = read_bounded_team_file(
            &self.inbox_path(agent_name, team_name),
            MAX_MAILBOX_DOCUMENT_BYTES,
        ) else {
            return Vec::new();
        };
        let Ok(content) = String::from_utf8(bytes) else {
            return Vec::new();
        };
        match Json::parse(&content) {
            Ok(Json::Array(items)) => items,
            _ => Vec::new(),
        }
    }

    /// `writeToMailbox`: create the inbox as `[]` when absent, take the sidecar
    /// lock, re-read, append, rewrite.
    ///
    /// Legacy's failure discipline is asymmetric and load-bearing while a
    /// `TeamDelete` removes the same tree: `ensureInboxDir` runs *outside* the
    /// try block, so a directory failure propagates, while every later step
    /// (inbox creation other than `EEXIST`, lock acquisition, read, write) is
    /// caught, logged, and returns normally. `handleMessage` then still reports
    /// `Message sent to <name>'s inbox`. Reproduce exactly that: only the
    /// directory mkdir is an error here.
    pub fn write_to_mailbox(
        &self,
        recipient: &str,
        message: &MailboxMessage,
        team_name: &str,
    ) -> Result<()> {
        let path = self.inbox_path(recipient, team_name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!("could not create inbox directory {}", parent.display())
            })?;
        }
        if !path.exists() {
            // Legacy writes `[]` with flag `wx`, swallows EEXIST, and logs and
            // returns on anything else.
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut file) => {
                    use std::io::Write;
                    let _ = file.write_all(b"[]");
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(_) => return Ok(()),
            }
        }
        // A concurrent removal can delete the inbox (and therefore the lock
        // path) between the mkdir above and this call; legacy logs that and
        // keeps the caller's success result.
        let Ok(_lock) = MailboxLock::acquire(lock_path(&path)) else {
            return Ok(());
        };
        let mut messages = self.read_mailbox(recipient, team_name);
        messages.push(message.to_json());
        let _ = fs::write(&path, to_pretty_string(&Json::Array(messages)));
        Ok(())
    }

    pub(crate) fn write_task_assignment_once(
        &self,
        recipient: &str,
        message: &MailboxMessage,
        team_name: &str,
        delivery_id: &str,
    ) -> Result<()> {
        let path = self.inbox_path(recipient, team_name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!("could not create inbox directory {}", parent.display())
            })?;
        }
        let _lock = MailboxLock::acquire(lock_path(&path))?;
        let mut messages = match read_bounded_team_file(&path, MAX_MAILBOX_DOCUMENT_BYTES) {
            Ok(bytes) => {
                let text = String::from_utf8(bytes).context("mailbox is not valid UTF-8")?;
                Json::parse(&text).context("mailbox is not valid JSON")?
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Json::Array(Vec::new()),
            Err(error) => return Err(error).context("could not read mailbox"),
        };
        let entries = messages
            .as_array_mut()
            .context("mailbox document must be an array")?;
        if entries
            .iter()
            .any(|entry| entry.get("deliveryId").and_then(Json::as_str) == Some(delivery_id))
        {
            return Ok(());
        }
        let mut entry = message.to_json();
        entry.set("deliveryId", Json::String(delivery_id.to_owned()));
        entries.push(entry);
        if json_pretty_size_with_limit(&messages, 0, MAX_MAILBOX_DOCUMENT_BYTES as usize).is_none()
        {
            bail!("mailbox exceeds the {MAX_MAILBOX_DOCUMENT_BYTES}-byte size limit");
        }
        write_atomic(
            &path,
            to_pretty_string(&messages).as_bytes(),
            &WriteOptions::default(),
        )
        .with_context(|| format!("could not write mailbox {}", path.display()))
    }
}

/// `rm -rf` as `cleanupTeamDirectories` performs it: an absent target is
/// success, and any other failure is logged-and-continued in legacy rather
/// than turned into a tool error. Called with the already-gone directory a
/// concurrent `TeamDelete` leaves behind, this must stay a no-op.
fn remove_tree(path: &Path) {
    let _ = fs::remove_dir_all(path);
}

/// `<inbox>.json.lock` — the sidecar `writeToMailbox` passes as `lockfilePath`.
fn lock_path(inbox: &Path) -> PathBuf {
    inbox.with_extension("json.lock")
}

/// A single inbox entry (`TeammateMessage` minus `read`, which the store adds).
#[derive(Clone, Debug, PartialEq)]
pub struct MailboxMessage {
    pub from: String,
    pub text: String,
    pub timestamp: String,
    pub color: Option<String>,
    pub summary: Option<String>,
}

impl MailboxMessage {
    pub fn new(from: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            from: from.into(),
            text: text.into(),
            timestamp: super::task_store::iso_timestamp(),
            color: None,
            summary: None,
        }
    }

    /// `writeToMailbox` does `{...message, read: false}`, so `read` is always the
    /// last key and the preceding order is the caller's literal. Every legacy
    /// caller builds `message` as (from, text, [summary], timestamp, [color]),
    /// which this reproduces because absent optional keys are skipped:
    ///
    /// * DM/broadcast (`handleMessage`, `handleBroadcast`): from, text, summary,
    ///   timestamp, color, read
    /// * shutdown request: from, text, timestamp, color, read
    /// * plan approval response: from, text, timestamp, read
    pub fn to_json(&self) -> Json {
        Object::new()
            .set("from", self.from.as_str())
            .set("text", self.text.as_str())
            .set_some("summary", self.summary.as_deref())
            .set("timestamp", self.timestamp.as_str())
            .set_some("color", self.color.as_deref())
            .set("read", false)
            .finish()
    }
}

struct MailboxLock {
    path: PathBuf,
}

impl MailboxLock {
    fn acquire(path: PathBuf) -> Result<Self> {
        let deadline = Instant::now() + MAILBOX_LOCK_BUDGET;
        loop {
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(_) => return Ok(Self { path }),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    if Instant::now() >= deadline {
                        bail!(
                            "could not lock the mailbox (stale lock): {}",
                            path.display()
                        );
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("could not lock {}", path.display()));
                }
            }
        }
    }
}

impl Drop for MailboxLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// `formatAgentId(name, team)` — `agentName@teamName`.
pub fn format_agent_id(agent_name: &str, team_name: &str) -> String {
    format!("{agent_name}@{team_name}")
}

/// `generateRequestId(type, agentId)` — `{type}-{Date.now()}@{agentId}`.
///
/// Used by [`send_structured_message`] to give a `shutdown_request` the id its
/// responder must echo (`swarm/runner.rs::is_shutdown_request` reads
/// `requestId`).
pub fn generate_request_id(request_type: &str, agent_id: &str) -> String {
    format!("{request_type}-{}@{agent_id}", now_millis())
}

/// `generateUniqueTeamName`'s collision path: `generateWordSlug()` =
/// `adjective-verb-noun` (`src/utils/words.ts:785`).
///
/// This used to carry its own three 16-entry word lists, which was not a smaller
/// version of legacy but a different feature: 16^3 = 4,096 possible names where
/// legacy has 219 x 109 x 409 = 9,763,239, so two concurrent sessions collided
/// about 2,400 times more often. It now defers to `crate::words`, which is the
/// verbatim port and is pinned index-by-index against the real legacy functions.
///
/// Draws are folded the legacy way, in `words`: one big-endian uint32 per word,
/// reduced `% len` (`src/utils/words.ts:767`), so a 4-byte draw is consumed whole
/// rather than one byte per slot. Twelve random bytes equal three `randomBytes(4)`
/// calls in distribution, so they are taken in one go and folded per slot; the
/// per-slot fallback only substitutes for a draw the OS could not provide.
fn generate_word_slug() -> String {
    let mut bytes = [0u8; 12];
    let random = getrandom::fill(&mut bytes).is_ok();
    let mut draws = [0u32; 3];
    for (index, draw) in draws.iter_mut().enumerate() {
        let slot = index * 4;
        *draw = if random {
            u32::from_be_bytes([
                bytes[slot],
                bytes[slot + 1],
                bytes[slot + 2],
                bytes[slot + 3],
            ])
        } else {
            // Deterministic stand-in for an OS entropy failure; legacy has no such
            // branch because Node's crypto does not fail here. Salted per slot so a
            // fallback still yields three distinct words.
            let mixed = (now_millis() as u32) ^ ((std::process::id() as u32) << 8) ^ (index as u32);
            mixed
        };
    }
    let mut rng = crate::words::ScriptedRng::new(&draws);
    crate::words::generate_word_slug(&mut rng)
}

/// The session state `TeamCreate`/`TeamDelete` mutate, so a later `TaskCreate`
/// lands in the team's task list and `SendMessage` resolves a team. This is the
/// Rust stand-in for `AppState.teamContext` plus the module-level
/// `leaderTeamName` in `src/utils/tasks.ts`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TeamContext {
    /// Raw (unsanitized) team name, as legacy stores it.
    pub team_name: Option<String>,
    pub team_file_path: Option<String>,
    pub lead_agent_id: Option<String>,
    /// `setLeaderTeamName`: the task list id (`sanitizeName(teamName)`) the
    /// leader writes tasks to.
    pub leader_task_list_id: Option<String>,
    pub(crate) generation: Option<[u8; 16]>,
}

impl TeamContext {
    /// `getTaskListId()` for a process that is not an in-process teammate:
    /// `CLAUDE_CODE_TASK_LIST_ID` > teammate env team > leader team name >
    /// the caller's session id.
    pub fn resolve_task_list_id(&self, identity: &TeamIdentity, fallback: &str) -> String {
        if let Ok(value) = std::env::var("CLAUDE_CODE_TASK_LIST_ID") {
            if !value.trim().is_empty() {
                return value;
            }
        }
        identity
            .team_name
            .clone()
            .or_else(|| self.leader_task_list_id.clone())
            .unwrap_or_else(|| fallback.to_owned())
    }

    pub fn clear(&mut self) {
        *self = TeamContext::default();
    }
}

/// Node's spelling of a path on this platform: no Windows verbatim `\\?\`
/// prefix, and native separators. Legacy gets both from `path.join`/`getCwd()`,
/// which never canonicalize; the team file path and the member `cwd` are
/// persisted and reported through this so a Rust-created team diffs clean
/// against a TS-created one.
fn legacy_path_string(path: &Path) -> String {
    let text = path.to_string_lossy().into_owned();
    #[cfg(windows)]
    {
        // `starts_with` keeps no borrow, so `text` can still be moved in the
        // fall-through arm (`match`/`if let` on `strip_prefix` would hold the
        // borrow across every branch).
        const UNC: &str = r"\\?\UNC\";
        const VERBATIM: &str = r"\\?\";
        let stripped = if text.starts_with(UNC) {
            format!(r"\\{}", &text[UNC.len()..])
        } else if text.starts_with(VERBATIM) {
            text[VERBATIM.len()..].to_owned()
        } else {
            text
        };
        stripped.replace('/', "\\")
    }
    #[cfg(not(windows))]
    {
        text
    }
}

fn create_team_with_model(
    store: &TeamStore,
    context: &TeamContext,
    tasks: &super::task_store::TaskStore,
    input: &Value,
    session_id: &str,
    cwd: &Path,
    lead_model: Option<&str>,
) -> Result<TeamCreateOutcome> {
    use super::workspace::Workspace;
    let map = Workspace::validate_input(input, &["team_name"], &["description", "agent_type"])?;
    let team_name = map
        .get("team_name")
        .and_then(Value::as_str)
        .context("tool requires string team_name")?;
    if team_name.trim().is_empty() {
        // `validateInput` errorCode 9.
        bail!("team_name is required for TeamCreate");
    }
    if let Some(existing) = &context.team_name {
        bail!(
            "Already leading team \"{existing}\". A leader can only manage one team at a time. Use TeamDelete to end the current team before creating a new one."
        );
    }
    let description = map
        .get("description")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let agent_type = map
        .get("agent_type")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned);

    // `generateUniqueTeamName`: an existing team means a fresh slug, not an error.
    let final_team_name = if store.team_exists(team_name) {
        generate_word_slug()
    } else {
        team_name.to_owned()
    };
    let lead_agent_id = format_agent_id(TEAM_LEAD_NAME, &final_team_name);
    let lead_agent_type = agent_type.unwrap_or_else(|| TEAM_LEAD_NAME.to_owned());
    let team_file_path = store.team_file(&final_team_name);
    let now = now_millis();

    // Key order is the object literal's order in `TeamCreateTool.call`.
    let cwd_text = legacy_path_string(cwd);
    let lead = Object::new()
        .set("agentId", lead_agent_id.as_str())
        .set("name", TEAM_LEAD_NAME)
        .set("agentType", lead_agent_type.as_str())
        .set_some("model", lead_model.filter(|id| !id.trim().is_empty()))
        .set("joinedAt", now)
        .set("tmuxPaneId", "")
        .set("cwd", cwd_text.as_str())
        .set("subscriptions", Json::Array(Vec::new()));
    let team_file = Object::new()
        .set("name", final_team_name.as_str())
        .set_some("description", description.as_deref())
        .set("createdAt", now)
        .set("leadAgentId", lead_agent_id.as_str())
        .set("leadSessionId", session_id)
        .set("members", array([lead.finish()]));
    let task_list_id = sanitize_name(&final_team_name);
    let active = sanitize_path_component(tasks.list_id());
    if active == task_list_id || (cfg!(windows) && active.eq_ignore_ascii_case(&task_list_id)) {
        bail!("Team name conflicts with the active task list; choose another team name");
    }
    let mut team_tasks = tasks.clone();
    team_tasks.set_list_id(&task_list_id);
    let generation = store.initialize_team(&final_team_name, &team_file.finish(), &team_tasks)?;

    let reported_path = legacy_path_string(&team_file_path);
    Ok(TeamCreateOutcome {
        team_name: final_team_name.clone(),
        lead_agent_id: lead_agent_id.clone(),
        team_file_path: reported_path.clone(),
        task_list_id: task_list_id.clone(),
        context: TeamContext {
            team_name: Some(final_team_name.clone()),
            team_file_path: Some(reported_path.clone()),
            lead_agent_id: Some(lead_agent_id.clone()),
            leader_task_list_id: Some(task_list_id),
            generation: Some(generation),
        },
        // `mapToolResultToToolResultBlockParam` JSON-stringifies the output
        // object, whose key order is the `data` literal's.
        message: Object::new()
            .set("team_name", final_team_name.as_str())
            .set("team_file_path", reported_path.as_str())
            .set("lead_agent_id", lead_agent_id.as_str())
            .to_compact_string(),
    })
}

#[derive(Clone, Debug, PartialEq)]
pub struct TeamCreateOutcome {
    pub team_name: String,
    pub team_file_path: String,
    pub lead_agent_id: String,
    /// Task list id (`sanitizeName(teamName)`) ready for the caller to adopt.
    pub task_list_id: String,
    pub context: TeamContext,
    /// The `tool_result` text (a JSON string, as legacy emits).
    pub message: String,
}

/// `TeamDelete.call`. Members whose `isActive !== false` (excluding the lead)
/// block cleanup, exactly as legacy's "use requestShutdown first" gate does.
pub fn delete_team(store: &TeamStore, context: &TeamContext) -> Result<TeamDeleteOutcome> {
    let Some(team_name) = context.team_name.clone() else {
        // Legacy still clears the context and reports "nothing to clean up".
        return Ok(TeamDeleteOutcome {
            success: true,
            message: "No team name found, nothing to clean up".to_owned(),
            team_name: None,
            cleared: false,
        });
    };
    let _reservation = store.reserve_lifecycle(&team_name)?;
    let already_absent = |team_name: String| TeamDeleteOutcome {
        success: true,
        message: format!("Team \"{team_name}\" is already absent; released binding"),
        team_name: Some(team_name),
        cleared: true,
    };
    // A completed delete removes the parent that resolved_team_file canonicalizes.
    // Check the directory entry itself so dangling links still go through validation.
    if let Err(error) = fs::symlink_metadata(store.team_dir(&team_name)) {
        if error.kind() == io::ErrorKind::NotFound {
            return Ok(already_absent(team_name));
        }
        return Err(error).context("could not inspect team directory");
    }
    let path = store.resolved_team_file(&team_name)?;
    let team_file: Value = match read_bounded_team_file(&path, MAX_TEAM_DOCUMENT_BYTES) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .with_context(|| format!("invalid team file {}", path.display()))?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(already_absent(team_name));
        }
        Err(error) => {
            return Err(error).with_context(|| format!("could not read {}", path.display()));
        }
    };
    let generation = context.generation.context("missing team identity")?;
    if team_file["name"].as_str() != Some(team_name.as_str())
        || read_bounded_team_file(&store.team_dir(&team_name).join(".generation"), 64)?
            != generation
    {
        bail!("Team \"{team_name}\" changed since creation; refusing to delete it");
    }
    let members = team_file["members"]
        .as_array()
        .context("invalid team members")?;
    let mut active = Vec::new();
    for member in members {
        let name = member["name"]
            .as_str()
            .context("invalid team member name")?;
        if name != TEAM_LEAD_NAME && member["isActive"] != false {
            active.push(name);
        }
    }
    if !active.is_empty() {
        return Ok(TeamDeleteOutcome {
            success: false,
            message: format!(
                "Cannot cleanup team with {} active member(s): {}. Use requestShutdown to gracefully terminate teammates first.",
                active.len(),
                active.join(", ")
            ),
            team_name: Some(team_name),
            cleared: false,
        });
    }
    store.cleanup_team_directories(&team_name);
    Ok(TeamDeleteOutcome {
        success: true,
        message: format!("Cleaned up directories and worktrees for team \"{team_name}\""),
        team_name: Some(team_name),
        cleared: true,
    })
}

#[derive(Clone, Debug, PartialEq)]
pub struct TeamDeleteOutcome {
    pub success: bool,
    pub message: String,
    pub team_name: Option<String>,
    /// True when directories were removed, so the caller drops the team context
    /// and unbinds the leader task list.
    pub cleared: bool,
}

/// The output object `TeamDelete`'s `mapToolResultToToolResultBlockParam`
/// serialises: `{success, message, team_name?}`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn delete_team_output(outcome: &TeamDeleteOutcome) -> Value {
    serde_json::from_str(&delete_team_message(outcome)).unwrap_or(Value::Null)
}

/// The `tool_result` text itself: `JSON.stringify(data)` in the literal's key
/// order, with `team_name` dropped when absent.
pub fn delete_team_message(outcome: &TeamDeleteOutcome) -> String {
    Object::new()
        .set("success", outcome.success)
        .set("message", outcome.message.as_str())
        .set_some("team_name", outcome.team_name.as_deref())
        .to_compact_string()
}

/// The three definitions, schemas byte-copied from
/// `zodToJsonSchema(tool.inputSchema)` of each module.
///
/// `SendMessage` is `z.object` (not `strictObject`), so it accepts and keeps
/// extra keys; the two team tools are strict, so `TaskList`-style empty objects
/// carry `additionalProperties: false` and no `required` key.
pub fn definitions() -> Vec<super::ToolDefinition> {
    use super::ToolDefinition;
    // `shouldDefer: true` on all three legacy tools
    // (`TeamCreateTool.ts:78`, `TeamDeleteTool.ts:36`,
    // `SendMessageTool.ts:533`). Carried as `defer_loading` so
    // `LocalTools::execute_tool_search` puts them in the deferred pool.
    let mut team_create = ToolDefinition::new(
        TEAM_CREATE_TOOL_NAME,
        DESCRIPTION_CREATE,
        json!({
            "type": "object",
            "properties": {
                "team_name": {"type": "string", "description": "Name for the new team to create."},
                "description": {"type": "string", "description": "Team description/purpose."},
                "agent_type": {"type": "string", "description": "Type/role of the team lead (e.g., \"researcher\", \"test-runner\"). Used for team file and inter-agent coordination."}
            },
            "required": ["team_name"],
            "additionalProperties": false
        }),
    );
    team_create.defer_loading = true;
    let mut team_delete = ToolDefinition::new(
        TEAM_DELETE_TOOL_NAME,
        DESCRIPTION_DELETE,
        json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        }),
    );
    team_delete.defer_loading = true;
    let mut send_message = ToolDefinition::new(
        SEND_MESSAGE_TOOL_NAME,
        DESCRIPTION_SEND_MESSAGE,
        json!({
            "type": "object",
            "properties": {
                "to": {"type": "string", "description": "Recipient: teammate name, or \"*\" for broadcast to all teammates"},
                "summary": {"type": "string", "description": "A 5-10 word summary shown as a preview in the UI (required when message is a string)"},
                "message": {"anyOf": [
                    {"type": "string", "description": "Plain text message content"},
                    {"oneOf": [
                        {"type": "object", "properties": {"type": {"type": "string", "const": "shutdown_request"}, "reason": {"type": "string"}}, "required": ["type"], "additionalProperties": false},
                        {"type": "object", "properties": {"type": {"type": "string", "const": "shutdown_response"}, "request_id": {"type": "string"}, "approve": {"type": "boolean"}, "reason": {"type": "string"}}, "required": ["type", "request_id", "approve"], "additionalProperties": false},
                        {"type": "object", "properties": {"type": {"type": "string", "const": "plan_approval_response"}, "request_id": {"type": "string"}, "approve": {"type": "boolean"}, "feedback": {"type": "string"}}, "required": ["type", "request_id", "approve"], "additionalProperties": false}
                    ]}
                ]}
            },
            "required": ["to", "message"],
            "additionalProperties": false
        }),
    );
    send_message.defer_loading = true;
    vec![team_create, team_delete, send_message]
}

/// `DESCRIPTION` of each tool module. `TeamCreate`/`TeamDelete` report `''` as
/// their user-facing name and a plain sentence as their description.
pub const DESCRIPTION_CREATE: &str = r#"# TeamCreate

## When to Use

Use this tool proactively whenever:
- The user explicitly asks to use a team, swarm, or group of agents
- The user mentions wanting agents to work together, coordinate, or collaborate
- A task is complex enough that it would benefit from parallel work by multiple agents (e.g., building a full-stack feature with frontend and backend work, refactoring a codebase while keeping tests passing, implementing a multi-step project with research, planning, and coding phases)

When in doubt about whether a task warrants a team, prefer spawning a team.

## Choosing Agent Types for Teammates

When spawning teammates via the Agent tool, choose the `subagent_type` based on what tools the agent needs for its task. Each agent type has a different set of available tools — match the agent to the work:

- **Read-only agents** (e.g., Explore, Plan) cannot edit or write files. Only assign them research, search, or planning tasks. Never assign them implementation work.
- **Full-capability agents** (e.g., general-purpose) have access to all tools including file editing, writing, and bash. Use these for tasks that require making changes.
- **Custom agents** defined in `.codeness/agents/` may have their own tool restrictions. Check their descriptions to understand what they can and cannot do.

Always review the agent type descriptions and their available tools listed in the Agent tool prompt before selecting a `subagent_type` for a teammate.

Create a new team to coordinate multiple agents working on a project. Teams have a 1:1 correspondence with task lists (Team = TaskList).

```
{
  "team_name": "my-project",
  "description": "Working on feature X"
}
```

This creates:
- A team file at `~/.codeness/teams/{team-name}/config.json`
- A corresponding task list directory at `~/.codeness/tasks/{team-name}/`

## Team Workflow

1. **Create a team** with TeamCreate - this creates both the team and its task list
2. **Create tasks** using the Task tools (TaskCreate, TaskList, etc.) - they automatically use the team's task list
3. **Spawn teammates** using the Agent tool with `team_name` and `name` parameters to create teammates that join the team
4. **Assign tasks** using TaskUpdate with `owner` to give tasks to idle teammates
5. **Teammates work on assigned tasks** and mark them completed via TaskUpdate
6. **Teammates go idle between turns** - after each turn, teammates automatically go idle and send a notification. IMPORTANT: Be patient with idle teammates! Don't comment on their idleness until it actually impacts your work.
7. **Shutdown your team** - when the task is completed, gracefully shut down your teammates via SendMessage with `message: {type: "shutdown_request"}`.

## Task Ownership

Tasks are assigned using TaskUpdate with the `owner` parameter. Any agent can set or change task ownership via TaskUpdate.

## Automatic Message Delivery

**IMPORTANT**: Messages from teammates are automatically delivered to you. You do NOT need to manually check your inbox.

When you spawn teammates:
- They will send you messages when they complete tasks or need help
- These messages appear automatically as new conversation turns (like user messages)
- If you're busy (mid-turn), messages are queued and delivered when your turn ends
- The UI shows a brief notification with the sender's name when messages are waiting

Messages will be delivered automatically.

When reporting on teammate messages, you do NOT need to quote the original message—it's already rendered to the user.

## Teammate Idle State

Teammates go idle after every turn—this is completely normal and expected. A teammate going idle immediately after sending you a message does NOT mean they are done or unavailable. Idle simply means they are waiting for input.

- **Idle teammates can receive messages.** Sending a message to an idle teammate wakes them up and they will process it normally.
- **Idle notifications are automatic.** The system sends an idle notification whenever a teammate's turn ends. You do not need to react to idle notifications unless you want to assign new work or send a follow-up message.
- **Do not treat idle as an error.** A teammate sending a message and then going idle is the normal flow—they sent their message and are now waiting for a response.
- **Peer DM visibility.** When a teammate sends a DM to another teammate, a brief summary is included in their idle notification. This gives you visibility into peer collaboration without the full message content. You do not need to respond to these summaries — they are informational.

## Discovering Team Members

Teammates can read the team config file to discover other team members:
- **Team config location**: `~/.codeness/teams/{team-name}/config.json`

The config file contains a `members` array with each teammate's:
- `name`: Human-readable name (**always use this** for messaging and task assignment)
- `agentId`: Unique identifier (for reference only - do not use for communication)
- `agentType`: Role/type of the agent

**IMPORTANT**: Always refer to teammates by their NAME (e.g., "team-lead", "researcher", "tester"). Names are used for:
- `to` when sending messages
- Identifying task owners

Example of reading team config:
```
Use the Read tool to read ~/.codeness/teams/{team-name}/config.json
```

## Task List Coordination

Teams share a task list that all teammates can access at `~/.codeness/tasks/{team-name}/`.

Teammates should:
1. Check TaskList periodically, **especially after completing each task**, to find available work or see newly unblocked tasks
2. Claim unassigned, unblocked tasks with TaskUpdate (set `owner` to your name). **Prefer tasks in ID order** (lowest ID first) when multiple tasks are available, as earlier tasks often set up context for later ones
3. Create new tasks with `TaskCreate` when identifying additional work
4. Mark tasks as completed with `TaskUpdate` when done, then check TaskList for next work
5. Coordinate with other teammates by reading the task list status
6. If all available tasks are blocked, notify the team lead or help resolve blocking tasks

**IMPORTANT notes for communication with your team**:
- Do not use terminal tools to view your team's activity; always send a message to your teammates (and remember, refer to them by name).
- Your team cannot hear you if you do not use the SendMessage tool. Always send a message to your teammates if you are responding to them.
- Do NOT send structured JSON status messages like `{"type":"idle",...}` or `{"type":"task_completed",...}`. Just communicate in plain text when you need to message teammates.
- Use TaskUpdate to mark tasks completed.
- If you are an agent in the team, the system will automatically send idle notifications to the team lead when you stop."#;
pub const DESCRIPTION_DELETE: &str = r"# TeamDelete

Remove team and task directories when the swarm work is complete.

This operation:
- Removes the team directory (`~/.codeness/teams/{team-name}/`)
- Removes the task directory (`~/.codeness/tasks/{team-name}/`)
- Clears team context from the current session

**IMPORTANT**: TeamDelete will fail if the team still has active members. Gracefully terminate teammates first, then call TeamDelete after all teammates have shut down.

Use this when all teammates have finished their work and you want to clean up the team resources. The team name is automatically determined from the current session's team context.";
pub const DESCRIPTION_SEND_MESSAGE: &str = r#"# SendMessage

Send a message to another agent.

```json
{"to": "researcher", "summary": "assign task 1", "message": "start on task #1"}
```

| `to` | |
|---|---|
| `"researcher"` | Teammate by name |
| `"*"` | Broadcast to all teammates — expensive (linear in team size), use only when everyone genuinely needs it |

Your plain text output is NOT visible to other agents — to communicate, you MUST call this tool. Messages from teammates are delivered automatically; you don't check an inbox. Refer to teammates by name, never by UUID. When relaying, don't quote the original — it's already rendered to the user.

## Protocol responses (legacy)

If you receive a JSON message with `type: "shutdown_request"` or `type: "plan_approval_request"`, respond with the matching `_response` type — echo the `request_id`, set `approve` true/false:

```json
{"to": "team-lead", "message": {"type": "shutdown_response", "request_id": "...", "approve": true}}
{"to": "researcher", "message": {"type": "plan_approval_response", "request_id": "...", "approve": false, "feedback": "add error handling"}}
```

Approving shutdown terminates your process. Rejecting plan sends the teammate back to revise. Don't originate `shutdown_request` unless asked. Don't send structured JSON status messages — use TaskUpdate."#;

pub fn input_fields(name: &str) -> Option<(&'static [&'static str], &'static [&'static str])> {
    Some(match name {
        TEAM_CREATE_TOOL_NAME => (&["team_name"], &["description", "agent_type"]),
        TEAM_DELETE_TOOL_NAME => (&[], &[]),
        SEND_MESSAGE_TOOL_NAME => (&["to", "message"], &["summary"]),
        _ => return None,
    })
}

/// Publish the team only after the task reset succeeds, so a failed reset
/// leaves the session bindings unchanged and the same name available for retry.
pub fn create(
    store: &TeamStore,
    context: &mut TeamContext,
    tasks: &mut super::task_store::TaskStore,
    input: &Value,
    session_id: &str,
    cwd: &Path,
    lead_model: Option<&str>,
) -> Result<String> {
    let outcome =
        create_team_with_model(store, context, tasks, input, session_id, cwd, lead_model)?;
    *context = outcome.context;
    tasks.set_list_id(outcome.task_list_id);
    Ok(outcome.message)
}

/// `TeamDeleteTool`'s execution: clean the directories, then (only on success)
/// drop the team context and the leader task-list binding.
pub fn delete(
    store: &TeamStore,
    context: &mut TeamContext,
    tasks: &mut super::task_store::TaskStore,
    session_id: &str,
) -> Result<String> {
    let outcome = delete_team(store, context)?;
    let message = delete_team_message(&outcome);
    if outcome.cleared {
        context.clear();
        // `clearLeaderTeamName()` sends the leader back to its session list.
        tasks.set_list_id(session_id);
    }
    Ok(message)
}

/// `SendMessageTool.validateInput`, up to the checks this tree can perform. The
/// `uds:`/`bridge:` cross-session addresses belong to a transport that is not
/// ported, so those addresses are refused rather than silently accepted.
///
/// Error strings are legacy's verbatim, with `errorCode: 9` throughout.
fn validate_send_message(input: &Value) -> Result<String> {
    let to = input
        .get("to")
        .and_then(Value::as_str)
        .context("tool requires string to")?;
    if to.trim().is_empty() {
        bail!("to must not be empty");
    }
    if let Some(rest) = to.strip_prefix("bridge:").or(to.strip_prefix("uds:")) {
        if rest.trim().is_empty() {
            bail!("address target must not be empty");
        }
        bail!(
            "cross-session addresses are not available in this build: {}",
            to
        );
    }
    if to.contains('@') {
        bail!("to must be a bare teammate name or \"*\" — there is only one team per session");
    }
    let message = input.get("message").context("tool requires message")?;
    if message.is_string() {
        let summary = input.get("summary").and_then(Value::as_str);
        if summary.is_none_or(|summary| summary.trim().is_empty()) {
            bail!("summary is required when message is a string");
        }
        return Ok(to.to_owned());
    }
    if to == "*" {
        bail!("structured messages cannot be broadcast (to: \"*\")");
    }
    let structured = message
        .as_object()
        .filter(|object| object.get("type").and_then(Value::as_str).is_some())
        .with_context(|| {
            "message must be a string or one of shutdown_request, shutdown_response, plan_approval_response"
        })?;
    match structured.get("type").and_then(Value::as_str) {
        Some("shutdown_response") => {
            if to != TEAM_LEAD_NAME {
                bail!("shutdown_response must be sent to \"{TEAM_LEAD_NAME}\"");
            }
            // The advertised schema marks both fields required; the responder
            // has to echo the request id the lead generated.
            structured
                .get("request_id")
                .and_then(Value::as_str)
                .context("request_id is required for shutdown_response")?;
            let approve = structured
                .get("approve")
                .map(|value| match value {
                    Value::Bool(value) => Ok(*value),
                    // `semanticBoolean()`.
                    Value::String(text) => match text.as_str() {
                        "true" => Ok(true),
                        "false" => Ok(false),
                        other => bail!("approve must be a boolean (got {other:?})"),
                    },
                    _ => bail!("approve must be a boolean"),
                })
                .transpose()?
                .context("approve is required for shutdown_response")?;
            if !approve {
                let reason = structured.get("reason").and_then(Value::as_str);
                if reason.is_none_or(|reason| reason.trim().is_empty()) {
                    bail!("reason is required when rejecting a shutdown request");
                }
            }
        }
        Some("plan_approval_response") => {
            structured
                .get("request_id")
                .and_then(Value::as_str)
                .context("request_id is required for plan_approval_response")?;
            // The schema requires a boolean; the previous presence-only check
            // delivered `"approve": "no"` as a success.
            match structured.get("approve") {
                Some(Value::Bool(_)) => {}
                Some(Value::String(text)) if matches!(text.as_str(), "true" | "false") => {}
                Some(_) => bail!("approve must be a boolean"),
                None => bail!("approve is required for plan_approval_response"),
            }
        }
        Some("shutdown_request") => {
            // Accepted as-is: `send_structured_message` mints `requestId` and
            // stamps `from`; the advertised schema requires only `type`.
            // Without this arm the catch-all rejected every shutdown request
            // before it could reach the sender.
        }
        Some(_) | None => {
            // `call()` only reaches the structured arm for the three protocol
            // types; anything else is legacy's type error, not a message that
            // silently becomes a no-op (the previous `{}` arm accepted it and
            // then failed later with the unrelated string-message error).
            bail!(
                "message must be a string or one of shutdown_request, shutdown_response, plan_approval_response"
            );
        }
    }
    Ok(to.to_owned())
}

/// Deliver one structured protocol message (`SendMessageTool.call`'s
/// shutdown/plan-approval arm).
///
/// The mailbox stores the message's JSON as its `text`, exactly as the
/// receiving side reads it: `swarm/runner.rs::is_shutdown_request` parses
/// `text` for `type == "shutdown_request"` and reads `from`/`requestId`, while
/// a lead or teammate model receives the same JSON wrapped in the usual
/// teammate-message envelope. Before this function existed, `send_message`
/// unconditionally required `message` to be a string, so every protocol
/// response the description tells the model to send failed with
/// "tool requires string message".
///
/// The request earns a generated `requestId` (`generateRequestId("shutdown",
/// "<name>@<team>")`) because the advertised `shutdown_request` schema has no
/// id field of its own — the responder has to echo an id created here. The
/// responses carry the caller's `request_id` through as `requestId`, the
/// camelCase spelling the protocol JSON uses.
fn send_structured_message(
    store: &TeamStore,
    to: &str,
    team_name: &str,
    sender_name: &str,
    identity: &TeamIdentity,
    message: &Value,
) -> Result<String> {
    let mut value = message.clone();
    let (kind, color) = {
        let object = value
            .as_object_mut()
            .context("structured message must be an object")?;
        let kind = object
            .get("type")
            .and_then(Value::as_str)
            .context("structured message requires a string type")?
            .to_owned();
        let color = match kind.as_str() {
            "shutdown_request" => {
                object.insert(
                    "requestId".into(),
                    json!(generate_request_id(
                        "shutdown",
                        &format_agent_id(to, team_name)
                    )),
                );
                object.insert("from".into(), json!(sender_name));
                // `MailboxMessage::to_json` documents the shutdown-request
                // entry as carrying the sender's color.
                identity.color.clone()
            }
            "shutdown_response" | "plan_approval_response" => {
                if let Some(request_id) = object.remove("request_id") {
                    object.insert("requestId".into(), request_id);
                }
                object.insert("from".into(), json!(sender_name));
                None
            }
            other => bail!(
                "message must be a string or one of shutdown_request, shutdown_response, plan_approval_response (got {other:?})"
            ),
        };
        (kind, color)
    };
    let mailbox = MailboxMessage {
        from: sender_name.to_owned(),
        text: value.to_string(),
        timestamp: super::task_store::iso_timestamp(),
        color,
        // Protocol messages are one machine-readable sentence; a summary
        // preview would be a second, redundant line.
        summary: None,
    };
    store.write_to_mailbox(to, &mailbox, team_name)?;
    let label = match kind.as_str() {
        "shutdown_request" => "Shutdown request",
        "shutdown_response" => "Shutdown response",
        _ => "Plan approval response",
    };
    Ok(Object::new()
        .set("success", true)
        .set("message", format!("{label} sent to {to}"))
        .to_compact_string())
}

/// `SendMessageTool`'s text-message routes: a direct message to one teammate's
/// inbox, or a broadcast to every other member of the team.
///
/// The in-process-subagent routing branch (`queuePendingMessage` /
/// `resumeAgentBackground`) and the cross-session transports belong to the
/// subagent layer, so a plain name here always means "write to the mailbox",
/// which is what legacy does for a teammate that is not a local agent task.
pub fn send_message(
    store: &TeamStore,
    context: &TeamContext,
    identity: &TeamIdentity,
    input: &Value,
) -> Result<String> {
    // `Workspace::validate_input` is not used: `SendMessage`'s schema is a plain
    // `z.object`, and `backfillObservableInput` tolerates the extra keys the
    // legacy UI writes, so unknown keys are ignored rather than rejected.
    let to = validate_send_message(input)?;
    let team_name = resolve_team_name(context, identity);
    let sender_name = identity.sender_name();
    let message = input.get("message").context("tool requires message")?;
    // `validate_send_message` has already accepted the three protocol objects
    // and the caller-to-lead/response constraints. A non-string message is
    // therefore one of them: write its JSON to the recipient's mailbox. The
    // old code fell straight through to `as_str()` and reported "tool requires
    // string message", so shutdown/plan-approval replies could never be sent.
    let Some(content) = message.as_str() else {
        return send_structured_message(store, &to, &team_name, &sender_name, identity, message);
    };
    let summary = input
        .get("summary")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if to == "*" {
        return broadcast(
            store,
            &team_name,
            &sender_name,
            identity,
            content,
            summary.as_deref(),
        );
    }
    let message = MailboxMessage {
        from: sender_name.clone(),
        text: content.to_owned(),
        timestamp: super::task_store::iso_timestamp(),
        color: identity.color.clone(),
        summary: summary.clone(),
    };
    store.write_to_mailbox(&to, &message, &team_name)?;
    // `handleMessage`'s output, JSON-stringified by
    // `mapToolResultToToolResultBlockParam`.
    Ok(Object::new()
        .set("success", true)
        .set("message", format!("Message sent to {to}'s inbox"))
        .set(
            "routing",
            Object::new()
                .set("sender", sender_name.as_str())
                .set_some("senderColor", identity.color.as_deref())
                .set("target", format!("@{to}"))
                .set_some("summary", summary.as_deref())
                .set("content", content)
                .finish(),
        )
        .to_compact_string())
}

/// The team a message belongs to. Legacy reads
/// `getTeamName(appState.teamContext)`, which prefers the teammate env var and
/// falls back to the leader's context; `getInboxPath` then defaults to
/// `"default"` when there is none at all.
fn resolve_team_name(context: &TeamContext, identity: &TeamIdentity) -> String {
    identity
        .team_name
        .clone()
        .or_else(|| context.team_name.clone())
        .unwrap_or_else(|| "default".to_owned())
}

/// `handleBroadcast`: every member except the sender, in team-file order.
fn broadcast(
    store: &TeamStore,
    team_name: &str,
    sender_name: &str,
    identity: &TeamIdentity,
    content: &str,
    summary: Option<&str>,
) -> Result<String> {
    if !store.team_exists(team_name) {
        // Legacy checks the team context first, then the file.
        bail!(
            "Not in a team context. Create a team with Teammate spawnTeam first, or set CLAUDE_CODE_TEAM_NAME."
        );
    }
    let team_file = store
        .read_team_file_json(team_name)
        .with_context(|| format!("Team \"{team_name}\" does not exist"))?;
    let members: Vec<String> = team_file
        .get("members")
        .and_then(Json::as_array)
        .map(|members| {
            members
                .iter()
                .filter_map(|member| member.get("name").and_then(Json::as_str))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let recipients: Vec<String> = members
        .into_iter()
        .filter(|name| !name.eq_ignore_ascii_case(sender_name))
        .collect();
    if recipients.is_empty() {
        return Ok(Object::new()
            .set("success", true)
            .set(
                "message",
                "No teammates to broadcast to (you are the only team member)",
            )
            .set("recipients", Json::Array(Vec::new()))
            .to_compact_string());
    }
    for recipient in &recipients {
        let message = MailboxMessage {
            from: sender_name.to_owned(),
            text: content.to_owned(),
            timestamp: super::task_store::iso_timestamp(),
            color: identity.color.clone(),
            summary: summary.map(str::to_owned),
        };
        store.write_to_mailbox(recipient, &message, team_name)?;
    }
    Ok(Object::new()
        .set("success", true)
        .set(
            "message",
            format!(
                "Message broadcast to {} teammate(s): {}",
                recipients.len(),
                recipients.join(", ")
            ),
        )
        .set(
            "recipients",
            Json::Array(
                recipients
                    .iter()
                    .map(|name| Json::String(name.clone()))
                    .collect(),
            ),
        )
        .set(
            "routing",
            Object::new()
                .set("sender", sender_name)
                .set_some("senderColor", identity.color.as_deref())
                .set("target", "@team")
                .set_some("summary", summary)
                .set("content", content)
                .finish(),
        )
        .to_compact_string())
}

// ─── Team-memory secret guard (`src/services/teamMemorySync/teamMemSecretGuard.ts`) ───
//
// The decision half of the guard, composed from the scanner port in
// `rust/team_secret_scanner.rs`. No pattern lives here on purpose: the 36-rule
// table and its labels are machine-generated over there and replayed against
// the real TypeScript, so a second table would be the duplicate-with-drift
// failure this wave has already hit twice.
//
// Parity contract, from the two legacy call sites — both are a *refusal before
// the write*, never a redact-and-continue and never a warning:
//
//   src/tools/FileWriteTool/FileWriteTool.ts:157
//     const secretError = checkTeamMemSecrets(fullFilePath, content)
//     if (secretError) { return { result: false, message: secretError, errorCode: 0 } }
//   src/tools/FileEditTool/FileEditTool.ts:144
//     const secretError = checkTeamMemSecrets(fullFilePath, new_string)   // same shape
//
// Two properties the wiring has to preserve, both from
// `src/services/teamMemorySync/teamMemSecretGuard.ts:19-33`:
//
// * the scan is *conditional* on the target being a team-memory path
//   (`if (!isTeamMemPath(filePath)) return null`). Scanning every write would
//   invent false positives on ordinary files, which legacy deliberately avoids.
// * the scanned text is the *incoming* content, not the file after the edit:
//   FileEditTool passes `new_string`, not the merged document. So an edit that
//   merely leaves an already-stored secret in place is not refused — only
//   introducing one is. Matching that is more faithful than scanning harder.
//
// The unresolved difference is the gate itself. `isTeamMemPath` needs
// `getTeamMemPath()`, i.e. `<auto-memory dir>/team`, and the auto-memory dir
// resolver lives in `rust/prompt_memory.rs` — a file this lane does not own.
// Rather than copy that resolver (drift) or scan nothing, the root is injected:
// `CODENESS_TEAM_MEMORY_DIR` selects it explicitly and doubles as this port's
// stand-in for the bundle-time `feature('TEAMMEM')` flag, the same device
// `CODENESS_CRON_ENABLED` is for `feature('AGENT_TRIGGERS')` in
// `rust/tools/cron.rs:117`. Unset ⇒ the guard is inert, which is the *measured*
// behaviour of legacy in this tree: TEAMMEM is a `bun:bundle` flag and this
// checkout compiles it false, so `checkTeamMemSecrets` returns null even on a
// team-memory path (`.tmp-vim-probe/teammem-gate-probe.ts` prints
// `TEAMMEM=off` / `{"inertEvenOnTeamMemPath":null}`; captured output is beside
// it as `teammem-gate-off.json`, and `teammem-gate-on.json` is the
// `bun run --feature=TEAMMEM` control that shows the guard firing under the
// forced flag). An error-free Rust
// default is therefore parity today; the wiring is what the flag would enable.

/// `CODENESS_TEAM_MEMORY_DIR` — the directory whose contents sync to every
/// repository collaborator. Mirrors `getTeamMemPath()`
/// (`src/memdir/teamMemPaths.ts:84-86`, i.e. `join(getAutoMemPath(), 'team')`).
/// Presence of a non-empty value is the opt-in; see the gate note above.
pub const TEAM_MEMORY_DIR_ENV: &str = "CODENESS_TEAM_MEMORY_DIR";

/// `checkTeamMemSecrets(filePath, content)`
/// (`src/services/teamMemorySync/teamMemSecretGuard.ts:15-44`).
///
/// Returns the exact refusal text legacy returns, or `None` when legacy returns
/// `null`. `content` is the text about to be written (`content` for Write,
/// `new_string` for Edit). `team_mem_root` is the resolved team-memory
/// directory; `None` stands for the build-time flag being off, which makes the
/// whole check inert exactly as the `feature('TEAMMEM')` guard does.
pub fn check_team_mem_secrets(
    file_path: &Path,
    content: &str,
    team_mem_root: Option<&Path>,
) -> Option<String> {
    let root = team_mem_root?;
    if !is_team_mem_path(file_path, root) {
        return None;
    }
    let matches = crate::team_secret_scanner::scan_for_secrets(content);
    if matches.is_empty() {
        return None;
    }
    // `teamMemSecretGuard.ts:37-41`, byte-for-byte, labels and all; that module
    // owns the string so the refusal and the scanner cannot drift apart.
    Some(crate::team_secret_scanner::team_mem_secret_error(&matches))
}

/// The gate read from the environment, for callers that have no config object to
/// consult.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn team_mem_root_from_env() -> Option<PathBuf> {
    team_mem_root_from_raw(std::env::var(TEAM_MEMORY_DIR_ENV).ok())
}

/// [`team_mem_root_from_env`]'s predicate over a named value, so the trimming
/// rule is testable without mutating the process environment — every other test
/// in this binary reads it concurrently. Empty or whitespace-only counts as
/// unset, matching how [`TeamIdentity::from_env`] treats its variables.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn team_mem_root_from_raw(raw: Option<String>) -> Option<PathBuf> {
    raw.map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Legacy `isTeamMemorySearch` (`src/utils/teamMemoryOps.ts:10`): a search tool
/// targets team memory when its `path` input sits inside the team directory.
/// `team_mem_root` is the resolved opt-in; `None` keeps the flag-off behavior.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_team_memory_search_payload(input: &Value, team_mem_root: Option<&Path>) -> bool {
    let Some(root) = team_mem_root else {
        return false;
    };
    input
        .get("path")
        .and_then(Value::as_str)
        .is_some_and(|path| is_team_mem_path(Path::new(path), root))
}

/// Legacy `isTeamMemoryWriteOrEdit` (`src/utils/teamMemoryOps.ts:26`): only the
/// Write and Edit tools can write team memory, and the path comes from
/// `file_path` with `path` as the fallback.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_team_memory_write_or_edit(
    tool_name: &str,
    input: &Value,
    team_mem_root: Option<&Path>,
) -> bool {
    if tool_name != crate::agents::FILE_WRITE_TOOL_NAME
        && tool_name != crate::agents::FILE_EDIT_TOOL_NAME
    {
        return false;
    }
    let Some(root) = team_mem_root else {
        return false;
    };
    input
        .get("file_path")
        .and_then(Value::as_str)
        .or_else(|| input.get("path").and_then(Value::as_str))
        .is_some_and(|path| is_team_mem_path(Path::new(path), root))
}

/// The counters `getSearchReadSummaryText` hands to
/// `appendTeamMemorySummaryParts` (`src/utils/collapseReadSearch.ts:1018`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct TeamMemoryCounts {
    pub read: usize,
    pub search: usize,
    pub write: usize,
}

/// Legacy `appendTeamMemorySummaryParts` (`src/utils/teamMemoryOps.ts:42`): the
/// verb is capitalized only when it opens the summary, and each count appends
/// one part with legacy's singular/plural noun.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn append_team_memory_summary_parts(
    parts: &mut Vec<String>,
    counts: TeamMemoryCounts,
    is_active: bool,
) {
    let verb = |parts: &[String],
                active: &'static str,
                past: &'static str,
                opening_active: &'static str,
                opening_past: &'static str|
     -> &'static str {
        if is_active {
            if parts.is_empty() {
                opening_active
            } else {
                active
            }
        } else if parts.is_empty() {
            opening_past
        } else {
            past
        }
    };
    if counts.read > 0 {
        let verb = verb(parts, "recalling", "recalled", "Recalling", "Recalled");
        parts.push(format!(
            "{verb} {} team {}",
            counts.read,
            if counts.read == 1 {
                "memory"
            } else {
                "memories"
            }
        ));
    }
    if counts.search > 0 {
        let verb = verb(parts, "searching", "searched", "Searching", "Searched");
        parts.push(format!("{verb} team memories"));
    }
    if counts.write > 0 {
        let verb = verb(parts, "writing", "wrote", "Writing", "Wrote");
        parts.push(format!(
            "{verb} {} team {}",
            counts.write,
            if counts.write == 1 {
                "memory"
            } else {
                "memories"
            }
        ));
    }
}

/// `isTeamMemPath(filePath)` (`src/memdir/teamMemPaths.ts:214-220`): resolve the
/// candidate lexically and require it to sit inside the team directory.
///
/// Two deliberate differences from the TypeScript:
///
/// * Comparison is per-component and, on Windows, case-insensitive. Legacy's
///   `resolvedPath.startsWith(teamDir)` is a raw string prefix compared with
///   case sensitivity, which on this platform would miss `C:\Users\X` vs
///   `c:\users\x` and silently disable the guard.
/// * The containment is strict (`…/team/x.md` yes, `…/team` itself no) and the
///   prefix must end at a component boundary, so `…/team-evil/x.md` cannot pass
///   as `…/team`. That reproduces legacy exactly: `getTeamMemPath()` returns the
///   directory *with* a trailing separator (`teamMemPaths.ts:85`), and
///   `resolve()` strips a trailing separator from the candidate — which is both
///   what makes the prefix safe and what makes the directory itself not match.
///
/// No symlink resolution, matching `resolve()` — the comment at
/// `teamMemPaths.ts:102-107` records that as a known limit of this predicate
/// (`validateTeamMemWritePath` is the symlink-aware sibling). A caller that
/// hands this an already-canonicalized path (the file tools do:
/// `Workspace::resolve_file` canonicalizes the parent and rejects an escape)
/// closes the gap from its side, which is the fail-safe direction: over-refuse,
/// never leak.
fn is_team_mem_path(file_path: &Path, team_mem_root: &Path) -> bool {
    let candidate = lexical_resolve(file_path);
    let root = lexical_resolve(team_mem_root);
    let mine: Vec<_> = candidate
        .components()
        .filter(|c| *c != std::path::Component::CurDir)
        .collect();
    let want: Vec<_> = root
        .components()
        .filter(|c| *c != std::path::Component::CurDir)
        .collect();
    // Strictly beneath: every root component must match, and the candidate must
    // have at least one more of its own.
    mine.len() > want.len()
        && want
            .iter()
            .zip(mine.iter())
            .all(|(a, b)| component_eq(*a, *b))
}

fn component_eq(a: std::path::Component<'_>, b: std::path::Component<'_>) -> bool {
    if a == b {
        return true;
    }
    // Windows path comparison is case-insensitive; a raw `Component` compare is
    // not, and a case mismatch here would disable the guard rather than widen it.
    if !cfg!(windows) {
        return false;
    }
    match (
        a.as_os_str().to_string_lossy(),
        b.as_os_str().to_string_lossy(),
    ) {
        (x, y) => x.to_lowercase() == y.to_lowercase(),
    }
}

/// The `path.resolve()` half of `isTeamMemPath`: make the path absolute against
/// the process cwd and drop `.`/`..` segments, without touching the filesystem
/// (the target usually does not exist yet — that is the point of the check).
///
/// No symlink resolution, matching `resolve()`; see [`is_team_mem_path`] for
/// why that gap is closed from the caller's side instead.
fn lexical_resolve(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    // Drop the Windows verbatim prefix so a `\\?\` canonical form still compares
    // against an ordinary config-home path (`\\?\C:\x` -> `C:\x`,
    // `\\?\UNC\host\share` -> `\\host\share`).
    let text = absolute.to_string_lossy();
    let stripped: std::borrow::Cow<'_, str> = match text.strip_prefix(r"\\?\UNC\") {
        Some(rest) => std::borrow::Cow::Owned(format!(r"\\{rest}")),
        None => match text.strip_prefix(r"\\?\") {
            Some(rest) => std::borrow::Cow::Owned(rest.to_owned()),
            None => std::borrow::Cow::Borrowed(&*text),
        },
    };
    // `PathBuf::pop` is deliberately NOT used: on `C:\` it drops the root
    // directory and leaves the bare drive prefix, so `/../../x` and `C:\..\..\x`
    // would resolve to a string that no longer shares an anchor with the team
    // root. Node's `path.resolve` clamps at the root instead (`/etc/passwd`,
    // `C:\`), which is what this reproduces: the anchor (drive prefix and/or
    // root) is kept whole, and `..` only pops normal segments.
    let mut anchor: Vec<std::path::Component<'_>> = Vec::new();
    let mut segments: Vec<std::ffi::OsString> = Vec::new();
    for component in Path::new(stripped.as_ref()).components() {
        match component {
            std::path::Component::Prefix(_) | std::path::Component::RootDir => {
                anchor.push(component)
            }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                segments.pop();
            }
            std::path::Component::Normal(name) => segments.push(name.to_os_string()),
        }
    }
    let mut out = PathBuf::new();
    for component in anchor {
        out.push(component.as_os_str());
    }
    for segment in segments {
        out.push(segment);
    }
    out
}
