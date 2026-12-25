//! Team-file state: `src/utils/swarm/teamHelpers.ts` (619 lines).
//!
//! This is the whole of legacy's team-config surface — read/write the team file,
//! add/remove members and hidden panes, set member mode/active flags, apply the
//! team-wide allowed paths, and clean up a team's directories — plus the
//! session-cleanup registry.
//!
//! ## Relationship to `rust/tools/team.rs`
//!
//! `tools/team.rs` carries the storage primitives for the same legacy file (the
//! paths, the mailbox lock and the `TeamCreate`/`TeamDelete`/`SendMessage` tool
//! surface). This lane does not reimplement them: [`SwarmStore`] holds a
//! `crate::tools::TeamStore` and every read-modify-write goes through its
//! `read_team_file_json` / `write_team_file` pair, so there is exactly ONE
//! writer of `teams/<name>/config.json` bytes in the crate.
//!
//! That delegation is the point, not a style preference. Two writers own one
//! file: `tools/team.rs` patches the ordered `Json` it read and therefore
//! preserves any key it does not model, while an earlier shape of this module
//! round-tripped the whole document through the typed [`TeamFile`] and so ERASED
//! unmodelled top-level keys, dropped unmodelled member fields and deleted
//! members outright. A teammate spawn through this lane could destroy state the
//! team-create path had written. [`TeamFile`] is now a READ VIEW only; no mutator
//! serialises it back.
//!
//! Both modules still compute the same paths from the same legacy formulas
//! (`getTeamDir`/`getTeamFilePath`/`getInboxPath`); this module's tests pin the
//! strings independently so a drift in either one shows up as a red test.

use super::{Json, Object, string_array, to_pretty_string};
use anyhow::{Context, Result, bail};
use std::{
    fs::{self, OpenOptions},
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    thread,
    time::{Duration, Instant},
};

const MAX_SWARM_MAILBOX_BYTES: u64 = 4 * 1024 * 1024;
const MAX_SWARM_GIT_POINTER_BYTES: u64 = 4 * 1024;
const TEAM_LIFECYCLE_LOCK_WAIT: Duration = Duration::from_secs(10);

fn read_bounded_text_file(path: &Path, max_bytes: u64) -> io::Result<String> {
    let file = fs::File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "swarm text file is not a regular file",
        ));
    }
    read_bounded_text_from_reader(file, metadata.len(), max_bytes)
}

fn read_bounded_text_from_reader(
    mut reader: impl Read,
    initial_len: u64,
    max_bytes: u64,
) -> io::Result<String> {
    if initial_len > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "swarm text file exceeds its size limit",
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
            "swarm text file grew past its size limit",
        ));
    }
    String::from_utf8(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn write_bounded_swarm_json(path: &Path, value: &Json, max_bytes: u64) -> io::Result<()> {
    let content = to_pretty_string(value);
    if content.len() as u64 > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "swarm JSON file exceeds its size limit",
        ));
    }
    fs::write(path, content)
}

/// `TEAMMATE_MESSAGES_UI_CAP`
/// (`src/tasks/InProcessTeammateTask/types.ts:101`). The AppState mirror of a
/// teammate's transcript is capped at this many entries — 500 turns otherwise
/// means 500+ messages and 10-50 MB (the reason is spelled out at
/// `inProcessRunner.ts:1118-1120`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const TEAMMATE_MESSAGES_UI_CAP: usize = 50;

/// `STOPPED_DISPLAY_MS` (`src/utils/task/framework.ts:25`): how long a killed
/// teammate stays visible before the task is evicted from AppState.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const STOPPED_DISPLAY_MS: u64 = 3_000;

// Tool names the swarm paths reference by string. `tools/team.rs` and
// `tools/task_store.rs` own the identical constants for the tool surface; these
/// exist so this lane can build a teammate's tool list without reaching into
/// another lane's module (the literals are pinned by
/// `tool_names_match_the_tools_lane`).
//
// Source: `src/tools/{SendMessage,TeamCreate,TeamDelete}Tool/constants.ts` and
// `src/tools/Task{Create,Get,List,Update}Tool/constants.ts`, as collected at
// `inProcessRunner.ts:51-57`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SEND_MESSAGE_TOOL_NAME: &str = "SendMessage";
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const TEAM_CREATE_TOOL_NAME: &str = "TeamCreate";
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const TEAM_DELETE_TOOL_NAME: &str = "TeamDelete";
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const TASK_CREATE_TOOL_NAME: &str = "TaskCreate";
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const TASK_GET_TOOL_NAME: &str = "TaskGet";
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const TASK_LIST_TOOL_NAME: &str = "TaskList";
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const TASK_UPDATE_TOOL_NAME: &str = "TaskUpdate";

/// `TEAM_ALLOWED_PATHS` entry (`teamHelpers.ts:57-62`).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct TeamAllowedPath {
    /// Directory path (absolute) the rule applies to.
    pub path: String,
    /// Tool name the rule applies to (e.g. `Edit`, `Write`).
    pub tool_name: String,
    /// Agent name that added the rule.
    pub added_by: String,
    /// Millisecond timestamp when it was added.
    pub added_at: u64,
}

/// One `teamFile.members` entry (`teamHelpers.ts:72-89`). Every optional legacy
/// field is `Option`; absent means the key is not written at all, which is what
/// `JSON.stringify` does with `undefined`.
///
/// `Default` exists because a caller that only cares about one or two fields
/// (a test seeding a leader entry, `spawnMultiAgent.ts`'s partial lead record)
/// writes `TeamMember { name, agent_id, ..Default::default() }`; the legacy
/// writer simply omits the unset optional keys, which [`TeamMember::to_json`]
/// reproduces.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct TeamMember {
    pub agent_id: String,
    pub name: String,
    pub agent_type: Option<String>,
    pub model: Option<String>,
    pub prompt: Option<String>,
    pub color: Option<String>,
    pub plan_mode_required: Option<bool>,
    pub joined_at: u64,
    pub tmux_pane_id: String,
    pub cwd: String,
    pub worktree_path: Option<String>,
    pub session_id: Option<String>,
    pub subscriptions: Vec<String>,
    pub backend_type: Option<String>,
    /// `false` when idle; `None` (unset) or `Some(true)` when active.
    pub is_active: Option<bool>,
    pub mode: Option<String>,
}

impl TeamMember {
    /// Field order is the order of the object literal in
    /// `spawnMultiAgent.ts:495-508` (`handleSpawnSplitPane`), which is the only
    /// writer of a full member. Legacy's `TeamCreate` writes a shorter lead
    /// entry; both round-trip through this type because unset optional fields
    /// are skipped.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn to_json(&self) -> Json {
        Object::new()
            .set("agentId", self.agent_id.as_str())
            .set("name", self.name.as_str())
            .set_some("agentType", self.agent_type.as_deref())
            .set_some("model", self.model.as_deref())
            .set_some("prompt", self.prompt.as_deref())
            .set_some("color", self.color.as_deref())
            .set_some("planModeRequired", self.plan_mode_required)
            .set("joinedAt", self.joined_at)
            .set("tmuxPaneId", self.tmux_pane_id.as_str())
            .set("cwd", self.cwd.as_str())
            .set_some("worktreePath", self.worktree_path.as_deref())
            .set_some("sessionId", self.session_id.as_deref())
            .set("subscriptions", string_array(&self.subscriptions))
            .set_some("backendType", self.backend_type.as_deref())
            .set_some("isActive", self.is_active)
            .set_some("mode", self.mode.as_deref())
            .finish()
    }

    /// Lenient parse — a file written by the TypeScript tree may omit fields.
    ///
    /// Total, not partial: legacy's `readTeamFile` is a bare `jsonParse` cast
    /// (`teamHelpers.ts:131-142`) with no validation step, so a member object
    /// missing `agentId` is a real, living record there. This used to `?`-return
    /// on the two required keys, which dropped such a member from the view and —
    /// while [`TeamFile`] was the write model — from the file itself. Only a
    /// non-object yields `None` now. Callers that must distinguish "absent" from
    /// "empty" read the raw document ([`SwarmStore::read_team_file_json`]),
    /// which is what every mutator in this module does.
    pub fn from_json(json: &Json) -> Option<Self> {
        if json.as_object().is_none() {
            return None;
        }
        Some(Self {
            agent_id: json
                .get("agentId")
                .and_then(Json::as_str)
                .unwrap_or_default()
                .to_owned(),
            name: json
                .get("name")
                .and_then(Json::as_str)
                .unwrap_or_default()
                .to_owned(),
            agent_type: json
                .get("agentType")
                .and_then(Json::as_str)
                .map(str::to_owned),
            model: json.get("model").and_then(Json::as_str).map(str::to_owned),
            prompt: json.get("prompt").and_then(Json::as_str).map(str::to_owned),
            color: json.get("color").and_then(Json::as_str).map(str::to_owned),
            plan_mode_required: json.get("planModeRequired").and_then(Json::as_bool),
            joined_at: json.get("joinedAt").and_then(Json::as_u64).unwrap_or(0),
            tmux_pane_id: json
                .get("tmuxPaneId")
                .and_then(Json::as_str)
                .unwrap_or_default()
                .to_owned(),
            cwd: json
                .get("cwd")
                .and_then(Json::as_str)
                .unwrap_or_default()
                .to_owned(),
            worktree_path: json
                .get("worktreePath")
                .and_then(Json::as_str)
                .map(str::to_owned),
            session_id: json
                .get("sessionId")
                .and_then(Json::as_str)
                .map(str::to_owned),
            subscriptions: json
                .get("subscriptions")
                .and_then(Json::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.as_str())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
            backend_type: json
                .get("backendType")
                .and_then(Json::as_str)
                .map(str::to_owned),
            is_active: json.get("isActive").and_then(Json::as_bool),
            mode: json.get("mode").and_then(Json::as_str).map(str::to_owned),
        })
    }
}

/// `TeamFile` (`teamHelpers.ts:64-90`).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct TeamFile {
    pub name: String,
    pub description: Option<String>,
    pub created_at: u64,
    pub lead_agent_id: String,
    pub lead_session_id: Option<String>,
    pub hidden_pane_ids: Option<Vec<String>>,
    pub team_allowed_paths: Option<Vec<TeamAllowedPath>>,
    pub members: Vec<TeamMember>,
}

impl TeamFile {
    /// Key order is `teamHelpers.ts`'s `TeamFile` type order, which is also the
    /// order `TeamCreateTool.call`'s object literal produces (see the same
    /// sequence asserted in `tools/team.rs::team_file_lands_at_the_legacy_path_and_shape`).
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn to_json(&self) -> Json {
        Object::new()
            .set("name", self.name.as_str())
            .set_some("description", self.description.as_deref())
            .set("createdAt", self.created_at)
            .set("leadAgentId", self.lead_agent_id.as_str())
            .set_some("leadSessionId", self.lead_session_id.as_deref())
            .set_some(
                "hiddenPaneIds",
                self.hidden_pane_ids.as_ref().map(|ids| string_array(ids)),
            )
            .set_some(
                "teamAllowedPaths",
                self.team_allowed_paths.as_ref().map(|paths| {
                    Json::Array(
                        paths
                            .iter()
                            .map(|entry| {
                                Object::new()
                                    .set("path", entry.path.as_str())
                                    .set("toolName", entry.tool_name.as_str())
                                    .set("addedBy", entry.added_by.as_str())
                                    .set("addedAt", entry.added_at)
                                    .finish()
                            })
                            .collect(),
                    )
                }),
            )
            .set(
                "members",
                Json::Array(self.members.iter().map(TeamMember::to_json).collect()),
            )
            .finish()
    }

    pub fn from_json(json: &Json) -> Option<Self> {
        Some(Self {
            name: json.get("name")?.as_str()?.to_owned(),
            description: json
                .get("description")
                .and_then(Json::as_str)
                .map(str::to_owned),
            created_at: json.get("createdAt").and_then(Json::as_u64).unwrap_or(0),
            lead_agent_id: json
                .get("leadAgentId")
                .and_then(Json::as_str)
                .unwrap_or_default()
                .to_owned(),
            lead_session_id: json
                .get("leadSessionId")
                .and_then(Json::as_str)
                .map(str::to_owned),
            hidden_pane_ids: json
                .get("hiddenPaneIds")
                .and_then(Json::as_array)
                .map(|ids| {
                    ids.iter()
                        .filter_map(|item| item.as_str())
                        .map(str::to_owned)
                        .collect()
                }),
            team_allowed_paths: json.get("teamAllowedPaths").and_then(Json::as_array).map(
                |paths| {
                    paths
                        .iter()
                        .filter_map(|entry| {
                            Some(TeamAllowedPath {
                                path: entry.get("path")?.as_str()?.to_owned(),
                                tool_name: entry.get("toolName")?.as_str()?.to_owned(),
                                added_by: entry.get("addedBy")?.as_str()?.to_owned(),
                                added_at: entry.get("addedAt").and_then(Json::as_u64).unwrap_or(0),
                            })
                        })
                        .collect()
                },
            ),
            members: json
                .get("members")
                .and_then(Json::as_array)
                .map(|members| members.iter().filter_map(TeamMember::from_json).collect())
                .unwrap_or_default(),
        })
    }

    /// `getLeaderName`'s lookup (`permissionSync.ts:663-666`): the member whose
    /// `agentId` equals `leadAgentId`, else the literal `team-lead`.
    pub fn leader_name(&self) -> String {
        self.members
            .iter()
            .find(|member| member.agent_id == self.lead_agent_id)
            .map(|member| member.name.clone())
            .unwrap_or_else(|| super::TEAM_LEAD_NAME.to_owned())
    }
}

// ---------------------------------------------------------------------------
// sanitizers — `teamHelpers.ts:100-110`, `src/utils/tasks.ts` sanitizePathComponent
// ---------------------------------------------------------------------------

/// `sanitizeName` (`teamHelpers.ts:100-102`): every non-alphanumeric character
/// becomes `-`, then the whole thing is lowercased. Used for tmux window names,
/// worktree paths and the team directory.
pub fn sanitize_name(name: &str) -> String {
    name.chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect::<String>()
        .to_ascii_lowercase()
}

/// `sanitizeAgentName` (`teamHelpers.ts:108-110`): `@` becomes `-` so the
/// `agentName@teamName` id format stays unambiguous.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn sanitize_agent_name(name: &str) -> String {
    name.replace('@', "-")
}

/// `sanitizePathComponent` (`src/utils/tasks.ts`, the import at
/// `teamHelpers.ts:28`/`teammateMailbox.ts:28`): case preserved, only
/// characters that are unsafe in a path component replaced.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn sanitize_path_component(input: &str) -> String {
    input
        .chars()
        .map(|ch| match ch {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' => ch,
            _ => '-',
        })
        .collect()
}

/// `nowMillis()`, the `Date.now()` these files store.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or_default()
}

/// `Date.now()` for an explicit instant: `new Date(ms).toISOString()`, the same
/// shape as [`iso_timestamp`] but for a caller-supplied clock reading instead of
/// the wall clock. Shared by the mailbox stamps and `permissionSync.ts:557-559`'s
/// `resolvedAt` conversion, so a test that pins the clock pins one function.
///
/// A `millis` outside chrono's range has no legacy equivalent (`new Date(x)`
/// yields the string `"Invalid Date"`, and `.toISOString()` on it throws), so the
/// fallback keeps the behaviour this tree already had: stamp the wall clock
/// rather than panic. It reads chrono's clock directly instead of recursing into
/// [`iso_timestamp`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn iso_from_millis(millis: u64) -> String {
    let secs = (millis / 1000) as i64;
    let rem = (millis % 1000) as u32;
    chrono::DateTime::<chrono::Utc>::from_timestamp(secs, rem * 1_000_000)
        .map(|when| when.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .unwrap_or_else(|| chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

/// The injectable clock type this module threads: a millisecond-epoch reading,
/// which [`iso_from_millis`] renders in legacy's `toISOString()` form.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub type Clock = std::sync::Arc<dyn Fn() -> u64 + Send + Sync>;

/// The real wall clock — what every production caller passes.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn wall_clock() -> Clock {
    std::sync::Arc::new(now_millis)
}

/// `new Date().toISOString()` — UTC with millisecond precision and a trailing
/// `Z`, which is what every mailbox `timestamp` and `createdAt` string holds.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn iso_timestamp() -> String {
    iso_from_millis(now_millis())
}

/// `formatAgentId` (`src/utils/agentId.ts`): `agentName@teamName`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn format_agent_id(agent_name: &str, team_name: &str) -> String {
    format!("{agent_name}@{team_name}")
}

/// `parseAgentId` (`agentId.ts`): splits at the FIRST `@`, and returns `None`
/// when there is none.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn parse_agent_id(agent_id: &str) -> Option<(String, String)> {
    let at = agent_id.find('@')?;
    Some((agent_id[..at].to_owned(), agent_id[at + 1..].to_owned()))
}

/// `generateRequestId` (`agentId.ts`): `{requestType}-{Date.now()}@{agentId}`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn generate_request_id(request_type: &str, agent_id: &str) -> String {
    format!("{request_type}-{}@{agent_id}", now_millis())
}

/// `parseRequestId` (`agentId.ts`): splits the type from the timestamp at the
/// LAST `-` before the first `@`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn parse_request_id(request_id: &str) -> Option<(String, u64, String)> {
    let at = request_id.find('@')?;
    let prefix = &request_id[..at];
    let agent_id = request_id[at + 1..].to_owned();
    let dash = prefix.rfind('-')?;
    let timestamp: u64 = prefix[dash + 1..].parse().ok()?;
    Some((prefix[..dash].to_owned(), timestamp, agent_id))
}

// ---------------------------------------------------------------------------
// store
// ---------------------------------------------------------------------------

/// `LOCK_OPTIONS` in `teammateMailbox.ts:35-41` — 10 retries at 5-100 ms. The
/// same budget as a wall-clock deadline, as `tools/team.rs` models it.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const MAILBOX_LOCK_BUDGET: Duration = Duration::from_millis(1_000);

/// Outcome a [`SwarmStore::mutate`] closure reports back.
///
/// Legacy's mutators carry *two* independent answers and they are not the same
/// question: "was the record I was looking for there?" and "does the file need
/// rewriting?". `addHiddenPaneId` / `removeHiddenPaneId`
/// (`teamHelpers.ts:235-276`) return `true` for any existing team even when
/// they write nothing, while `removeMemberFromTeam` / `removeMemberByAgentId`
/// (`:285-348`) return `false` on a `findIndex` of `-1`. Collapsing the two into
/// one flag made `mutate()` report success for a no-op member removal, so the
/// kill path could release the same teammate twice.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
enum Mutation {
    /// The team existed and the subject was found (or the operation is one
    /// where "not changing anything" is still success). `changed` says whether
    /// the file must be written back.
    Applied { changed: bool },
    /// The subject was absent: legacy's `if (memberIndex === -1) return false`.
    /// Nothing is written and the caller gets `false`.
    NotFound,
}

/// Everything `teamHelpers.ts` does to the on-disk team state, plus the inbox
/// file helpers `teammateMailbox.ts` shares with it.
///
/// `home` is `<config home>` (legacy: `getClaudeConfigHomeDir()`), so
/// `<home>/teams/<name>/config.json` and `<home>/tasks/<name>` stay siblings.
///
/// The team file itself is not stored here: it is read and written through
/// [`crate::tools::TeamStore`], the one key-preserving team-file writer in the
/// crate (see the module header for why sharing it is load-bearing).
#[derive(Clone, Debug)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SwarmStore {
    teams: crate::tools::TeamStore,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SwarmStore {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(home: impl Into<PathBuf>) -> Self {
        Self {
            teams: crate::tools::TeamStore::new(home),
        }
    }

    pub fn home(&self) -> &Path {
        self.teams.home()
    }

    /// `getTeamsDir()` (`src/utils/envUtils.ts:16-18`).
    pub fn teams_dir(&self) -> PathBuf {
        self.home().join("teams")
    }

    /// `getTeamDir` (`teamHelpers.ts:115-117`).
    pub fn team_dir(&self, team_name: &str) -> PathBuf {
        self.teams.team_dir(team_name)
    }

    /// `getTeamFilePath` (`teamHelpers.ts:122-124`).
    pub fn team_file_path(&self, team_name: &str) -> PathBuf {
        self.teams.team_file(team_name)
    }

    /// `getInboxPath` (`teammateMailbox.ts:56-66`). Note the *different*
    /// sanitizer from `getTeamDir`: case and `_` survive here.
    pub fn inbox_path(&self, agent_name: &str, team_name: &str) -> PathBuf {
        self.teams.inbox_path(agent_name, team_name)
    }

    /// `getTasksDir(sanitizeName(teamName))` — the task list a team shares
    /// (`teamHelpers.ts:673`).
    pub fn team_tasks_dir(&self, team_name: &str) -> PathBuf {
        self.home()
            .join("tasks")
            .join(sanitize_path_component(&sanitize_name(team_name)))
    }

    /// `readTeamFile` (`teamHelpers.ts:131-142`): the raw ordered document, which
    /// is what every mutator works on. ENOENT and any parse failure both yield
    /// `None` — legacy logs and returns null; there is no debug sink in this
    /// build, so the error is swallowed exactly as legacy's caller expects
    /// (`if (!teamFile) return`).
    pub fn read_team_file_json(&self, team_name: &str) -> Option<Json> {
        self.teams.read_team_file_json(team_name)
    }

    /// `readTeamFile` projected onto the typed [`TeamFile`] read view. Kept for
    /// the callers that want to inspect members (`leader_name`, the kill-path
    /// scans); nothing that writes uses it, because a typed view cannot carry
    /// the keys it does not model.
    pub fn read_team_file(&self, team_name: &str) -> Option<TeamFile> {
        TeamFile::from_json(&self.read_team_file_json(team_name)?)
    }

    /// `writeTeamFile` / `writeTeamFileAsync` (`teamHelpers.ts:166-182`):
    /// mkdir -p, then `JSON.stringify(teamFile, null, 2)`. This is the byte
    /// writer; [`SwarmStore::mutate`] is the normal caller.
    fn write_team_file_json(&self, team_name: &str, team_file: &Json) -> Result<()> {
        self.teams.write_team_file(team_name, team_file)
    }

    /// Create-or-replace the whole team document from the typed view. This is the
    /// only place [`TeamFile`] is serialised, and it is a *whole-document* write:
    /// anything the view does not model is not carried through it, so no mutator
    /// uses it (they go through [`SwarmStore::mutate`] on the raw `Json`).
    /// Callers that are changing one field of an existing team must use a
    /// mutator, not this.
    pub fn write_team_file(&self, team_name: &str, team_file: &TeamFile) -> Result<()> {
        self.write_team_file_json(team_name, &team_file.to_json())
    }

    /// `getTeamFilePath`'s string form, which is what the tools report back to
    /// the model and what `teamContext.teamFilePath` stores.
    pub fn team_file_path_string(&self, team_name: &str) -> String {
        self.team_file_path(team_name)
            .to_string_lossy()
            .into_owned()
    }

    // -- member/pane/mode operations ---------------------------------------

    /// Load-mutate-save over the **raw ordered document**, which is what every
    /// `teamHelpers.ts` mutator does: legacy holds the `JSON.parse` result and
    /// assigns into it, so keys the model does not know about ride straight
    /// through the write. Returns `false` (without writing) when the team file is
    /// missing, which is legacy's `if (!teamFile) return false` in six separate
    /// functions. Beyond that the closure decides the return value through
    /// [`Mutation`], and the team file is rewritten only when it says `changed`.
    fn mutate<F: FnOnce(&mut Json) -> Mutation>(&self, team_name: &str, f: F) -> Result<bool> {
        self.teams
            .update_team_file_json(team_name, |team_file| match f(team_file) {
                Mutation::Applied { changed } => Some(changed),
                Mutation::NotFound => None,
            })
    }

    /// The `members` array of a team document as a mutable slice, `None` when the
    /// key is absent or not an array. Legacy would operate on `undefined` and
    /// throw; a missing `members` here is treated as "no member matched", which
    /// is the closest total reading and never invents the key.
    fn members_mut<'a>(team_file: &'a mut Json) -> Option<&'a mut Vec<Json>> {
        team_file.get_mut("members")?.as_array_mut()
    }

    /// `removeTeammateFromTeamFile` (`teamHelpers.ts:188-227`). Matches on
    /// `agentId` OR `name` — either identifier removes the member. With no
    /// identifier at all legacy returns false before touching the file.
    pub fn remove_teammate_from_team_file(
        &self,
        team_name: &str,
        agent_id: Option<&str>,
        name: Option<&str>,
    ) -> Result<bool> {
        if agent_id.is_none() && name.is_none() {
            return Ok(false);
        }
        self.mutate(team_name, |team_file| {
            let Some(members) = Self::members_mut(team_file) else {
                return Mutation::NotFound;
            };
            let before = members.len();
            members.retain(|member| {
                if agent_id
                    .is_some_and(|id| member.get("agentId").and_then(Json::as_str) == Some(id))
                {
                    return false;
                }
                if name.is_some_and(|n| member.get("name").and_then(Json::as_str) == Some(n)) {
                    return false;
                }
                true
            });
            if members.len() == before {
                // Legacy reassigns `teamFile.members` to the (unchanged) filtered
                // array and returns false without writing.
                return Mutation::NotFound;
            }
            Mutation::Applied { changed: true }
        })
    }

    /// `addHiddenPaneId` (`teamHelpers.ts:235-251`). `true` when the team
    /// exists — even when the pane was already hidden (legacy returns true
    /// without writing in that case).
    pub fn add_hidden_pane_id(&self, team_name: &str, pane_id: &str) -> Result<bool> {
        self.mutate(team_name, |team_file| {
            let already_present = match team_file.get("hiddenPaneIds") {
                Some(Json::Array(ids)) => ids
                    .iter()
                    .any(|existing| existing.as_str() == Some(pane_id)),
                // Legacy's `?? []`: an absent or non-array value behaves as an
                // empty list, so the id is appended and the key becomes an array.
                _ => false,
            };
            if already_present {
                return Mutation::Applied { changed: false };
            }
            let mut ids = match team_file.get("hiddenPaneIds") {
                Some(Json::Array(existing)) => existing.clone(),
                _ => Vec::new(),
            };
            ids.push(Json::String(pane_id.to_owned()));
            team_file.set("hiddenPaneIds", Json::Array(ids));
            Mutation::Applied { changed: true }
        })
    }

    /// `removeHiddenPaneId` (`teamHelpers.ts:259-276`): removes the FIRST
    /// occurrence only (`indexOf` + `splice`).
    pub fn remove_hidden_pane_id(&self, team_name: &str, pane_id: &str) -> Result<bool> {
        self.mutate(team_name, |team_file| {
            let index = match team_file.get("hiddenPaneIds") {
                Some(Json::Array(ids)) => ids
                    .iter()
                    .position(|existing| existing.as_str() == Some(pane_id)),
                // Legacy's `?? []` finds nothing and returns true without writing.
                _ => None,
            };
            match index {
                Some(index) => {
                    let mut ids = match team_file.get("hiddenPaneIds") {
                        Some(Json::Array(existing)) => existing.clone(),
                        _ => Vec::new(),
                    };
                    ids.remove(index);
                    team_file.set("hiddenPaneIds", Json::Array(ids));
                    Mutation::Applied { changed: true }
                }
                None => Mutation::Applied { changed: false },
            }
        })
    }

    /// `removeMemberFromTeam` (`teamHelpers.ts:285-317`): drops the first member
    /// with that pane id and also clears the id from `hiddenPaneIds`. Returns
    /// `false` when no member carries that pane id (`:297-299`).
    pub fn remove_member_from_team(&self, team_name: &str, pane_id: &str) -> Result<bool> {
        self.mutate(team_name, |team_file| {
            let index = Self::members_mut(team_file).and_then(|members| {
                members.iter().position(|member| {
                    member.get("tmuxPaneId").and_then(Json::as_str) == Some(pane_id)
                })
            });
            let Some(index) = index else {
                return Mutation::NotFound;
            };
            // `findIndex` gives the position; the splice must not touch any other
            // member's bytes, so it happens on the raw array.
            if let Some(members) = Self::members_mut(team_file) {
                members.remove(index);
            }
            let hidden = match team_file.get("hiddenPaneIds") {
                Some(Json::Array(ids)) => ids
                    .iter()
                    .position(|existing| existing.as_str() == Some(pane_id)),
                _ => None,
            };
            if let Some(hidden) = hidden {
                let mut ids = match team_file.get("hiddenPaneIds") {
                    Some(Json::Array(existing)) => existing.clone(),
                    _ => Vec::new(),
                };
                ids.remove(hidden);
                team_file.set("hiddenPaneIds", Json::Array(ids));
            }
            Mutation::Applied { changed: true }
        })
    }

    /// `removeMemberByAgentId` (`teamHelpers.ts:326-348`) — the in-process
    /// variant, since in-process teammates all share one pane id. Returns
    /// `false` when no member carries that agent id (`:336-338`), which the
    /// kill path relies on to stop after the first release.
    pub fn remove_member_by_agent_id(&self, team_name: &str, agent_id: &str) -> Result<bool> {
        self.mutate(team_name, |team_file| {
            match Self::members_mut(team_file).and_then(|members| {
                members.iter().position(|member| {
                    member.get("agentId").and_then(Json::as_str) == Some(agent_id)
                })
            }) {
                Some(index) => {
                    if let Some(members) = Self::members_mut(team_file) {
                        members.remove(index);
                    }
                    Mutation::Applied { changed: true }
                }
                None => Mutation::NotFound,
            }
        })
    }

    /// `setMemberMode` (`teamHelpers.ts:357-389`). Returns `false` only when the
    /// member is missing; an unchanged mode is not an error and skips the write
    /// (`if (member.mode === mode) return true`). Legacy spreads the member
    /// (`{...m, mode}`), which keeps its key order and appends `mode` only when
    /// the member had none — `Json::set` does the same.
    pub fn set_member_mode(&self, team_name: &str, member_name: &str, mode: &str) -> Result<bool> {
        self.mutate(team_name, |team_file| {
            let Some(members) = Self::members_mut(team_file) else {
                return Mutation::NotFound;
            };
            let Some(member) = members
                .iter_mut()
                .find(|member| member.get("name").and_then(Json::as_str) == Some(member_name))
            else {
                return Mutation::NotFound;
            };
            if member.get("mode").and_then(Json::as_str) == Some(mode) {
                return Mutation::Applied { changed: false };
            }
            member.set("mode", Json::String(mode.to_owned()));
            Mutation::Applied { changed: true }
        })
    }

    /// `setMultipleMemberModes` (`teamHelpers.ts:415-445`): one read-modify-write
    /// for many mode changes, so a bulk update cannot interleave with itself.
    /// `true` when the team exists; the write is skipped when nothing changed.
    pub fn set_multiple_member_modes(
        &self,
        team_name: &str,
        updates: &[(&str, &str)],
    ) -> Result<bool> {
        self.mutate(team_name, |team_file| {
            let mut changed = false;
            if let Some(members) = Self::members_mut(team_file) {
                for member in members.iter_mut() {
                    let Some(name) = member.get("name").and_then(Json::as_str) else {
                        continue;
                    };
                    let Some((_, mode)) = updates.iter().find(|(n, _)| *n == name) else {
                        continue;
                    };
                    if member.get("mode").and_then(Json::as_str) != Some(*mode) {
                        changed = true;
                        member.set("mode", Json::String((*mode).to_owned()));
                    }
                }
            }
            Mutation::Applied { changed }
        })
    }

    /// `setMemberActive` (`teamHelpers.ts:454-485`). Void in legacy; the
    /// `Result` here only carries I/O failure on the write path.
    pub fn set_member_active(
        &self,
        team_name: &str,
        member_name: &str,
        is_active: bool,
    ) -> Result<()> {
        self.mutate(team_name, |team_file| {
            let Some(members) = Self::members_mut(team_file) else {
                return Mutation::NotFound;
            };
            let Some(member) = members
                .iter_mut()
                .find(|member| member.get("name").and_then(Json::as_str) == Some(member_name))
            else {
                return Mutation::NotFound;
            };
            let current = match member.get("isActive") {
                Some(Json::Bool(value)) => Some(*value),
                // Legacy compares `member.isActive === isActive` against an
                // absent key (`undefined`), which is never equal to a boolean.
                _ => None,
            };
            if current == Some(is_active) {
                return Mutation::Applied { changed: false };
            }
            member.set("isActive", Json::Bool(is_active));
            Mutation::Applied { changed: true }
        })
        .map(|_| ())
    }

    /// Append a member the way `handleSpawnSplitPane` does
    /// (`spawnMultiAgent.ts:495-509`): read, push, write. Returns an error
    /// instead of pushing when the team file is gone, which is legacy's
    /// `Team "x" does not exist. Call spawnTeam first to create the team.`
    ///
    /// The document is patched, not rebuilt: everything the typed view cannot
    /// name (unmodelled member fields, unmodelled top-level keys, member entries
    /// lacking `agentId`) survives the append byte-for-byte.
    pub fn push_member(&self, team_name: &str, member: &TeamMember) -> Result<()> {
        let updated = self.teams.update_team_file_json(team_name, |team_file| {
            match Self::members_mut(team_file) {
                Some(members) => members.push(member.to_json()),
                None => {
                    // A file with no usable `members` array: legacy's `push` on
                    // `undefined` throws. Creating the key keeps the caller's
                    // intent without touching any other key.
                    team_file.set("members", Json::Array(vec![member.to_json()]));
                }
            }
            Some(true)
        })?;
        if !updated {
            bail!("Team \"{team_name}\" does not exist. Call spawnTeam first to create the team.");
        }
        Ok(())
    }

    // -- mailbox ------------------------------------------------------------

    /// `readMailbox` (`teammateMailbox.ts:84-108`): `[]` for a missing or
    /// unparsable inbox.
    pub fn read_mailbox(&self, agent_name: &str, team_name: &str) -> Vec<MailboxEntry> {
        let Ok(content) = read_bounded_text_file(
            &self.inbox_path(agent_name, team_name),
            MAX_SWARM_MAILBOX_BYTES,
        ) else {
            return Vec::new();
        };
        match Json::parse(&content) {
            Ok(Json::Array(items)) => items.iter().filter_map(MailboxEntry::from_json).collect(),
            _ => Vec::new(),
        }
    }

    /// `writeToMailbox` (`teammateMailbox.ts:134-192`): ensure the inbox dir,
    /// create the file as `[]` if absent, take the sidecar lock, re-read, push,
    /// rewrite with `null, 2`.
    pub fn write_to_mailbox(
        &self,
        recipient: &str,
        message: &MailboxEntry,
        team_name: &str,
    ) -> Result<()> {
        let path = self.inbox_path(recipient, team_name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!("could not create inbox directory {}", parent.display())
            })?;
        }
        if !path.exists() {
            // Legacy writes `[]` with flag `wx` and swallows EEXIST.
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut file) => {
                    use std::io::Write;
                    let _ = file.write_all(b"[]");
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("could not create inbox {}", path.display()));
                }
            }
        }
        let _lock = MailboxLock::acquire(lock_path(&path))?;
        let mut messages = self.read_mailbox(recipient, team_name);
        messages.push(message.clone());
        let json = Json::Array(messages.iter().map(MailboxEntry::to_json).collect());
        write_bounded_swarm_json(&path, &json, MAX_SWARM_MAILBOX_BYTES)
            .with_context(|| format!("could not write inbox {}", path.display()))
    }

    /// `markMessageAsReadByIndex` (`teammateMailbox.ts:201-271`): locked
    /// re-read, set `read: true` at the index, rewrite. Out-of-range and
    /// already-read are silent no-ops.
    pub fn mark_message_as_read_by_index(
        &self,
        agent_name: &str,
        team_name: &str,
        index: usize,
    ) -> Result<()> {
        let path = self.inbox_path(agent_name, team_name);
        if !path.exists() {
            return Ok(());
        }
        let _lock = MailboxLock::acquire(lock_path(&path))?;
        let mut messages = self.read_mailbox(agent_name, team_name);
        let Some(entry) = messages.get_mut(index) else {
            return Ok(());
        };
        if entry.read {
            return Ok(());
        }
        entry.read = true;
        let json = Json::Array(messages.iter().map(MailboxEntry::to_json).collect());
        write_bounded_swarm_json(&path, &json, MAX_SWARM_MAILBOX_BYTES)
            .with_context(|| format!("could not write inbox {}", path.display()))
    }

    /// `markMessagesAsRead` (`teammateMailbox.ts:279-342`).
    pub fn mark_messages_as_read(&self, agent_name: &str, team_name: &str) -> Result<()> {
        let path = self.inbox_path(agent_name, team_name);
        if !path.exists() {
            return Ok(());
        }
        let _lock = MailboxLock::acquire(lock_path(&path))?;
        let mut messages = self.read_mailbox(agent_name, team_name);
        if messages.is_empty() {
            return Ok(());
        }
        for entry in &mut messages {
            entry.read = true;
        }
        let json = Json::Array(messages.iter().map(MailboxEntry::to_json).collect());
        write_bounded_swarm_json(&path, &json, MAX_SWARM_MAILBOX_BYTES)
            .with_context(|| format!("could not write inbox {}", path.display()))
    }

    /// `clearMailbox` (`teammateMailbox.ts:349-368`): truncate to `[]` with flag
    /// `r+`, so a missing inbox is NOT created.
    pub fn clear_mailbox(&self, agent_name: &str, team_name: &str) -> Result<()> {
        let path = self.inbox_path(agent_name, team_name);
        if !path.exists() {
            return Ok(());
        }
        fs::write(&path, "[]").with_context(|| format!("could not clear inbox {}", path.display()))
    }

    // -- cleanup ------------------------------------------------------------

    /// `cleanupTeamDirectories` (`teamHelpers.ts:641-683`): destroy member
    /// worktrees first, then remove the team directory, then the team's task
    /// directory. Every step swallows its own error (legacy wraps each in
    /// try/catch + a debug line), so this is best-effort by contract.
    ///
    /// `git` is injected rather than shelled out to, so a test can assert the
    /// worktree removal that *would* happen without running anything
    /// (runbook rule 6). `destroy_worktree` (`teamHelpers.ts:492-551`) reads the
    /// worktree's `.git` file to find the main repo and calls
    /// `git worktree remove --force <path>` there; on `not a working tree` it
    /// treats the worktree as already gone, and on any other failure it falls
    /// back to removing the directory.
    pub fn cleanup_team_directories_with(
        &self,
        team_name: &str,
        worktree_removals: &mut Vec<String>,
    ) -> bool {
        // Match TeamStore's persistent sidecar and lock protocol. Keep the
        // reservation through the read and both removals.
        let Ok(_reservation) = self.reserve_team_lifecycle_for_cleanup(team_name) else {
            return false;
        };
        let team_file = self.read_team_file(team_name);
        let worktree_paths: Vec<String> = team_file
            .map(|file| {
                file.members
                    .iter()
                    .filter_map(|member| member.worktree_path.clone())
                    .collect()
            })
            .unwrap_or_default();

        for path in worktree_paths {
            if let Some(removed) = destroy_worktree(&path) {
                worktree_removals.push(removed);
            }
        }

        let team_dir = self.team_dir(team_name);
        if team_dir.exists() {
            let _ = fs::remove_dir_all(&team_dir);
        }
        let tasks_dir = self.team_tasks_dir(team_name);
        if tasks_dir.exists() {
            let _ = fs::remove_dir_all(&tasks_dir);
        }
        true
    }

    fn reserve_team_lifecycle_for_cleanup(&self, team_name: &str) -> Result<fs::File> {
        let name = sanitize_name(team_name);
        if name.is_empty() {
            bail!("team name is required");
        }
        let root = self.teams_dir();
        fs::create_dir_all(&root)?;
        let path = root.join(format!(".{name}.lock"));
        let reservation = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("could not open team lock for {team_name}"))?;
        let started = Instant::now();
        loop {
            match fs4::FileExt::try_lock(&reservation) {
                Ok(()) => return Ok(reservation),
                Err(fs4::TryLockError::WouldBlock)
                    if started.elapsed() < TEAM_LIFECYCLE_LOCK_WAIT =>
                {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(fs4::TryLockError::WouldBlock) => {
                    bail!("timed out reserving team cleanup {team_name}");
                }
                Err(fs4::TryLockError::Error(error)) => {
                    return Err(error)
                        .with_context(|| format!("could not reserve team cleanup {team_name}"));
                }
            }
        }
    }

    /// `cleanupTeamDirectories` with the production worktree handling: `git
    /// worktree remove --force` is reported, not executed, because this build
    /// never shells out to git from a swarm path (`git` is not guaranteed on
    /// PATH — see docs/MIGRATION-LOOP.md "Verification"), and the directory
    /// fallback would delete a live worktree the leader does not own.
    pub fn cleanup_team_directories(&self, team_name: &str) -> Result<Vec<String>> {
        let mut removed = Vec::new();
        if !self.cleanup_team_directories_with(team_name, &mut removed) {
            bail!("could not reserve team cleanup {team_name}");
        }
        Ok(removed)
    }
}

/// `<inbox>.json.lock`, the sidecar `writeToMailbox` passes as `lockfilePath`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn lock_path(inbox: &Path) -> PathBuf {
    inbox.with_extension("json.lock")
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct MailboxLock {
    path: PathBuf,
}

impl MailboxLock {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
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

/// `destroyWorktree`'s discovery step, plus its `git worktree remove` decision,
/// returned as the command that would run. `None` when there is nothing to do
/// (no `.git` pointer file) and the caller should just drop the directory.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn destroy_worktree(worktree_path: &str) -> Option<String> {
    let pointer = Path::new(worktree_path).join(".git");
    let content = read_bounded_text_file(&pointer, MAX_SWARM_GIT_POINTER_BYTES).ok()?;
    let gitdir = parse_gitdir_pointer(content.trim())?;
    // `.git/worktrees/<name>` -> up two -> `.git` -> up one -> repo root.
    let main_git_dir = Path::new(&gitdir).parent()?.parent()?;
    let main_repo = main_git_dir.parent()?;
    Some(format!(
        "git worktree remove --force {} (cwd {})",
        worktree_path,
        main_repo.display()
    ))
}

/// `gitFileContent.match(/^gitdir:\s*(.+)$/)` (`teamHelpers.ts:500`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn parse_gitdir_pointer(content: &str) -> Option<String> {
    let rest = content.strip_prefix("gitdir:")?;
    let dir = rest.trim_start();
    if dir.is_empty() {
        return None;
    }
    Some(dir.to_owned())
}

#[cfg(test)]
mod bounded_swarm_text_tests {
    use super::{MAX_SWARM_MAILBOX_BYTES, read_bounded_text_from_reader, write_bounded_swarm_json};
    use crate::tools::json_ordered::Json;
    use std::io::{self, Cursor, Read};

    struct CountingReader {
        remaining: usize,
        consumed: usize,
    }

    impl Read for CountingReader {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            let count = self.remaining.min(output.len());
            output[..count].fill(b'x');
            self.remaining -= count;
            self.consumed += count;
            Ok(count)
        }
    }

    #[test]
    fn swarm_text_reader_accepts_exact_cap_and_rejects_one_over() {
        assert_eq!(
            read_bounded_text_from_reader(Cursor::new(b"okay"), 4, 4).unwrap(),
            "okay"
        );
        assert!(read_bounded_text_from_reader(Cursor::new(b"large"), 4, 4).is_err());
        assert!(read_bounded_text_from_reader(Cursor::new(b"large"), 5, 4).is_err());
    }

    #[test]
    fn swarm_text_reader_stops_at_cap_plus_one_when_file_grows() {
        let mut reader = CountingReader {
            remaining: 1_000,
            consumed: 0,
        };
        assert!(read_bounded_text_from_reader(&mut reader, 1, 32).is_err());
        assert_eq!(reader.consumed, 33);
    }

    #[test]
    fn swarm_mailbox_writer_keeps_the_old_file_when_over_cap() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("mailbox.json");
        std::fs::write(&path, b"old").unwrap();
        let value = Json::Object(vec![(
            "large".to_owned(),
            Json::String("x".repeat(MAX_SWARM_MAILBOX_BYTES as usize)),
        )]);
        assert!(write_bounded_swarm_json(&path, &value, MAX_SWARM_MAILBOX_BYTES).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
    }
}

#[cfg(test)]
mod team_cleanup_lifecycle_tests {
    use super::SwarmStore;
    use crate::tools::{TeamStore, json_ordered::Json, ordered_json::Object};
    use std::{sync::mpsc, time::Duration};

    #[test]
    fn cleanup_waits_for_the_team_lifecycle_reservation() {
        let home = tempfile::tempdir().expect("swarm cleanup home");
        let store = SwarmStore::new(home.path());
        let team_store = TeamStore::new(home.path());
        let team_dir = store.team_dir("workers");
        std::fs::create_dir_all(&team_dir).expect("team directory");
        let initial = Object::new()
            .set("name", "workers")
            .set("members", Json::Array(Vec::new()))
            .finish();
        team_store
            .write_team_file("workers", &initial)
            .expect("team config");
        let tasks_dir = store.team_tasks_dir("workers");
        std::fs::create_dir_all(&tasks_dir).expect("team tasks directory");

        let update_store = TeamStore::new(home.path());
        let (edit_started_tx, edit_started_rx) = mpsc::channel();
        let (continue_edit_tx, continue_edit_rx) = mpsc::channel();
        let updater = std::thread::spawn(move || {
            update_store
                .update_team_file_json("workers", |document| {
                    edit_started_tx.send(()).expect("signal update edit start");
                    continue_edit_rx.recv().expect("wait to finish update edit");
                    document.set("version", Json::Number("2".to_owned()));
                    Some(true)
                })
                .expect("update team document")
        });
        edit_started_rx
            .recv()
            .expect("team update entered its lock");

        let worker_store = store.clone();
        let (finished_tx, finished_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let mut removed = Vec::new();
            assert!(worker_store.cleanup_team_directories_with("workers", &mut removed));
            finished_tx.send(()).expect("signal cleanup completion");
        });

        assert!(
            finished_rx
                .recv_timeout(Duration::from_millis(100))
                .is_err(),
            "cleanup must wait while a team document update holds the reservation"
        );
        assert!(
            team_dir.exists(),
            "cleanup must not remove an updating team"
        );

        continue_edit_tx.send(()).expect("release team update");
        assert!(updater.join().expect("join team updater"));
        finished_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("cleanup proceeds after the reservation is released");
        worker.join().expect("join cleanup worker");
        assert!(!team_dir.exists(), "team directory is removed after unlock");
        assert!(
            !tasks_dir.exists(),
            "team task directory is removed after unlock"
        );
    }
}

/// `TeammateMessage` (`teammateMailbox.ts:43-50`). `read` is part of the stored
/// entry; senders build it without `read` and the store adds `false`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct MailboxEntry {
    pub from: String,
    pub text: String,
    pub timestamp: String,
    pub read: bool,
    pub color: Option<String>,
    pub summary: Option<String>,
}

impl MailboxEntry {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(from: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            from: from.into(),
            text: text.into(),
            timestamp: iso_timestamp(),
            read: false,
            color: None,
            summary: None,
        }
    }

    /// Key order is the spread order legacy produces: the caller's literal comes
    /// first and `read` is appended by `{...message, read: false}`. Callers in
    /// this lane build `(from, text, timestamp, [color])` —
    /// `sendPermissionRequestViaMailbox` (`permissionSync.ts:700-709`),
    /// `sendMessageToLeader` (`inProcessRunner.ts:553-562`) and
    /// `sendShutdownRequestToMailbox` (`teammateMailbox.ts:851-860`) — so that is
    /// the order emitted; `summary` sits last because only `SendMessage` sets it
    /// and that tool has its own writer in `tools/team.rs`.
    pub fn to_json(&self) -> Json {
        Object::new()
            .set("from", self.from.as_str())
            .set("text", self.text.as_str())
            .set("timestamp", self.timestamp.as_str())
            .set_some("color", self.color.as_deref())
            .set("read", self.read)
            .set_some("summary", self.summary.as_deref())
            .finish()
    }

    pub fn from_json(json: &Json) -> Option<Self> {
        Some(Self {
            from: json.get("from")?.as_str()?.to_owned(),
            text: json.get("text")?.as_str()?.to_owned(),
            timestamp: json
                .get("timestamp")
                .and_then(Json::as_str)
                .unwrap_or_default()
                .to_owned(),
            read: json.get("read").and_then(Json::as_bool).unwrap_or(false),
            color: json.get("color").and_then(Json::as_str).map(str::to_owned),
            summary: json
                .get("summary")
                .and_then(Json::as_str)
                .map(str::to_owned),
        })
    }
}

// ---------------------------------------------------------------------------
// session cleanup registry — `teamHelpers.ts:560-590`
// ---------------------------------------------------------------------------

/// `getSessionCreatedTeams()` — the module-level `Set` in
/// `src/bootstrap/state.ts` that `registerTeamForSessionCleanup` adds to and
/// `cleanupSessionTeams` drains. Process-global so a spawn deep in a tool call
/// and the shutdown hook agree without threading state through every layer.
fn session_created_teams() -> &'static Mutex<Vec<String>> {
    static TEAMS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    TEAMS.get_or_init(|| Mutex::new(Vec::new()))
}

/// `registerTeamForSessionCleanup` (`teamHelpers.ts:560-562`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn register_team_for_session_cleanup(team_name: &str) {
    let mut teams = session_created_teams()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !teams.iter().any(|existing| existing == team_name) {
        teams.push(team_name.to_owned());
    }
}

/// `unregisterTeamForSessionCleanup` (`teamHelpers.ts:568-570`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn unregister_team_for_session_cleanup(team_name: &str) {
    let mut teams = session_created_teams()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    teams.retain(|existing| existing != team_name);
}

/// The registry's contents, in insertion order.
pub fn session_created_teams_list() -> Vec<String> {
    session_created_teams()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// `cleanupSessionTeams` (`teamHelpers.ts:576-590`): for every team created this
/// session that was never explicitly deleted, kill the orphaned pane-backed
/// teammates first, then remove the directories, then clear the registry.
///
/// The pane kill goes through the same [`super::spawn::PaneBackend`] seam the
/// spawn path uses, injected here so shutdown never launches a terminal itself;
/// `kill_pane` is called only for members that are not the lead, have a pane id
/// AND a pane backend type (`teamHelpers.ts:602-608`'s filter).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn cleanup_session_teams<F>(store: &SwarmStore, kill_pane: F) -> Vec<String>
where
    F: FnMut(&str, &str, &str, &str),
{
    let teams = session_created_teams()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    let mut cleaned = Vec::new();
    let mut killer = kill_pane;
    for team_name in &teams {
        if let Some(team_file) = store.read_team_file(team_name) {
            for member in &team_file.members {
                if member.name == super::TEAM_LEAD_NAME {
                    continue;
                }
                if member.tmux_pane_id.is_empty() {
                    continue;
                }
                let Some(backend) = member.backend_type.as_deref() else {
                    continue;
                };
                if !is_pane_backend(backend) {
                    continue;
                }
                killer(team_name, &member.name, backend, &member.tmux_pane_id);
            }
        }
        let mut removed = Vec::new();
        if store.cleanup_team_directories_with(team_name, &mut removed) {
            cleaned.push(team_name.clone());
        }
    }
    let mut registry = session_created_teams()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    registry.retain(|team_name| !cleaned.iter().any(|cleaned| cleaned == team_name));
    cleaned
}

/// `isPaneBackend` (`src/utils/swarm/backends/types.ts`): only `tmux` and
/// `iterm2` manage panes; `in-process` does not.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_pane_backend(backend: &str) -> bool {
    matches!(backend, "tmux" | "iterm2")
}

// ---------------------------------------------------------------------------
// task output directory — `src/utils/task/diskOutput.ts:49-60`
// ---------------------------------------------------------------------------

/// Legacy memoizes the directory once (`_taskOutputDir = join(getProjectTempDir(),
/// getSessionId(), 'tasks')`, `diskOutput.ts:50-55`) and deliberately does NOT
/// re-read it, because `/clear` regenerates the session id and existing task
/// output files must stay reachable (inc-4586 spelled out at `:42-47`).
///
/// The project temp dir and session id belong to the session lane, so this lane
/// mirrors only the memoized result: the caller sets it once at startup, and
/// [`task_output_dir_override`] reads it back. `None` means "nobody has set it",
/// which the runner renders as the bare `tasks/` relative form rather than
/// inventing a home path — an unset override is a wiring bug the caller can see
/// in the recorded `output_file`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn task_output_dir() -> &'static Mutex<Option<String>> {
    static DIR: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    DIR.get_or_init(|| Mutex::new(None))
}

/// `_resetTaskOutputDirForTest` (`diskOutput.ts:58-60`), plus the setter a real
/// caller needs: install the directory `getTaskOutputPath` should join against.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn set_task_output_dir_override(dir: Option<String>) {
    let mut guard = task_output_dir()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = dir;
}

/// `getTaskOutputDir()`'s memoized value, or `None` when the session lane has
/// not installed one.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn task_output_dir_override() -> Option<String> {
    task_output_dir()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}
