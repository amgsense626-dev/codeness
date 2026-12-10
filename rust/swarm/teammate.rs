//! Teammate identity, model resolution, spawn-inheritance builders and the
//! initialization addendum: `src/utils/swarm/teammateModel.ts` (9),
//! `teammateLayoutManager.ts` (96), `teammateInit.ts` (116), `spawnUtils.ts`
//! (132) and `src/utils/teammate.ts` / `teammateContext.ts` as they are needed
//! by the spawn and runner paths.
//!
//! ## Two look-alike flag builders, deliberately
//!
//! Legacy has *two* `buildInheritedCliFlags` with different bodies:
//!
//! * `spawnUtils.ts:38-89` — pushes `--teammate-mode <mode>`, has no `auto`
//!   permission-mode branch.
//! * `spawnMultiAgent.ts:208-260` — has the `auto` branch (`:226-231`), does
//!   **not** push `--teammate-mode`.
//!
//! `handleSpawnSplitPane`/`handleSpawnSeparateWindow` call the local one
//! (`spawnMultiAgent.ts:418`, `:625`), so a teammate spawned through the pane
//! path gets `--permission-mode auto` but no `--teammate-mode`. Both are ported
//! as separate functions; collapsing them would change what a spawned teammate
//! inherits.

use super::state::{Clock, MailboxEntry, SwarmStore, TeamFile, iso_from_millis, wall_clock};
use super::{Json, is_env_truthy, shell_quote_arg};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
};

// ---------------------------------------------------------------------------
// identity — src/utils/teammate.ts + teammateContext.ts
// ---------------------------------------------------------------------------

/// `TeammateContext` (`src/utils/teammateContext.ts`), the record
/// `createTeammateContext` builds and `runWithTeammateContext` puts in
/// AsyncLocalStorage.
///
/// Rust has no per-async-frame storage in this build, so an *in-process*
/// teammate's identity is carried explicitly on the runner config
/// ([`crate::swarm::runner::RunnerIdentity`]) and this module's process-global
/// stands in for the "one teammate per process" case a tmux-spawned teammate
/// actually is. Every reader below follows legacy's priority order:
/// in-process context, then the CLI-arg context, then the environment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TeammateContext {
    pub agent_id: String,
    pub agent_name: String,
    pub team_name: String,
    pub color: String,
    pub plan_mode_required: bool,
    pub parent_session_id: String,
}

/// `dynamicTeamContext` (`teammate.ts:44-51`), set from CLI args in `main.tsx`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DynamicTeamContext {
    pub agent_id: String,
    pub agent_name: String,
    pub team_name: String,
    pub color: String,
    pub plan_mode_required: bool,
    pub parent_session_id: String,
}

fn dynamic_context() -> &'static Mutex<Option<DynamicTeamContext>> {
    static CTX: OnceLock<Mutex<Option<DynamicTeamContext>>> = OnceLock::new();
    CTX.get_or_init(|| Mutex::new(None))
}

fn in_process_context() -> &'static Mutex<Option<TeammateContext>> {
    static CTX: OnceLock<Mutex<Option<TeammateContext>>> = OnceLock::new();
    CTX.get_or_init(|| Mutex::new(None))
}

fn snapshot<T: Clone>(slot: &Mutex<Option<T>>) -> Option<T> {
    // A poisoned identity lock must not panic a reader: the stored value is
    // still the last complete context, and every writer below replaces the
    // whole Option under this same lock. Recover the guard instead.
    slot.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// `setDynamicTeamContext` (`teammate.ts:56-67`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn set_dynamic_team_context(context: Option<DynamicTeamContext>) {
    let mut guard = dynamic_context()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = context;
}

/// `clearDynamicTeamContext` (`teammate.ts:72-74`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn clear_dynamic_team_context() {
    set_dynamic_team_context(None);
}

/// `getDynamicTeamContext` (`teammate.ts:79-81`).
pub fn get_dynamic_team_context() -> Option<DynamicTeamContext> {
    snapshot(dynamic_context())
}

/// `createTeammateContext` + the AsyncLocalStorage store
/// (`teammateContext.ts`); the runner installs it around a teammate's turn and
/// clears it after.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn set_in_process_teammate_context(context: Option<TeammateContext>) {
    let mut guard = in_process_context()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = context;
}

/// `getTeammateContext()` (`teammateContext.ts`).
pub fn get_in_process_teammate_context() -> Option<TeammateContext> {
    snapshot(in_process_context())
}

/// `isInProcessTeammate()` (`teammateContext.ts`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_in_process_teammate() -> bool {
    get_in_process_teammate_context().is_some()
}

/// Environment reader shared by the fallbacks below. Legacy treats an empty
/// string as absent for `process.env[X]` truthiness checks but not for
/// `getTeamName()`; the identity types in this tree
/// (`tools/team.rs::TeamIdentity::from_env`) trim and drop empties, so this
/// matches them.
fn env_or_empty(name: &str) -> String {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_default()
}

/// `getAgentId()` (`teammate.ts:88-92`) with the environment fallback a
/// process-based teammate gets when the orchestrator has not yet installed the
/// CLI-arg context.
pub fn get_agent_id() -> String {
    if let Some(context) = get_in_process_teammate_context() {
        return context.agent_id;
    }
    if let Some(context) = get_dynamic_team_context() {
        return context.agent_id;
    }
    env_or_empty(super::AGENT_ID_ENV_VAR)
}

/// `getAgentName()` (`teammate.ts:98-102`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_agent_name() -> String {
    if let Some(context) = get_in_process_teammate_context() {
        return context.agent_name;
    }
    if let Some(context) = get_dynamic_team_context() {
        return context.agent_name;
    }
    env_or_empty(super::AGENT_NAME_ENV_VAR)
}

/// `getTeamName(teamContext?)` (`teammate.ts:111-118`). `fallback` is
/// `AppState.teamContext.teamName`, the last priority.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_team_name(fallback: Option<&str>) -> String {
    if let Some(context) = get_in_process_teammate_context() {
        return context.team_name;
    }
    if let Some(context) = get_dynamic_team_context() {
        if !context.team_name.is_empty() {
            return context.team_name;
        }
    }
    if let Some(fallback) = fallback {
        return fallback.to_owned();
    }
    env_or_empty(super::TEAM_NAME_ENV_VAR)
}

/// `getTeammateColor()` (`teammate.ts:138-142`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_teammate_color() -> String {
    if let Some(context) = get_in_process_teammate_context() {
        return context.color;
    }
    if let Some(context) = get_dynamic_team_context() {
        return context.color;
    }
    env_or_empty(super::TEAMMATE_COLOR_ENV_VAR)
}

/// `getParentSessionId()` (`teammate.ts:34-38`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_parent_session_id() -> String {
    if let Some(context) = get_in_process_teammate_context() {
        return context.parent_session_id;
    }
    get_dynamic_team_context()
        .map(|context| context.parent_session_id)
        .unwrap_or_default()
}

/// `isTeammate()` (`teammate.ts:125-131`): an in-process context, or BOTH an
/// agent id and a team name.
///
/// The two readers are used rather than just the dynamic context because a
/// pane-spawned (out-of-process) teammate has no in-process/dynamic context at
/// all: its identity arrives as `CLAUDE_CODE_AGENT_ID` /
/// `CLAUDE_CODE_TEAM_NAME` (`spawnUtils.ts`'s identity flags become the env
/// pair), and [`get_agent_id`]/[`get_team_name`] are what see it. Checking the
/// context alone reported every process-based teammate as a non-teammate.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_teammate() -> bool {
    if is_in_process_teammate() {
        return true;
    }
    !get_agent_id().is_empty() && !get_team_name(None).is_empty()
}

/// `isPlanModeRequired()` (`teammate.ts:149-156`), whose last resort is
/// `isEnvTruthy(process.env.CLAUDE_CODE_PLAN_MODE_REQUIRED)`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_plan_mode_required() -> bool {
    if let Some(context) = get_in_process_teammate_context() {
        return context.plan_mode_required;
    }
    if let Some(context) = get_dynamic_team_context() {
        return context.plan_mode_required;
    }
    is_env_truthy(
        std::env::var(super::PLAN_MODE_REQUIRED_ENV_VAR)
            .ok()
            .as_deref(),
    )
}

/// `isTeamLead(teamContext)` (`teammate.ts:171-198`).
pub fn is_team_lead(lead_agent_id: Option<&str>) -> bool {
    let Some(lead_agent_id) = lead_agent_id.filter(|id| !id.is_empty()) else {
        return false;
    };
    let my_agent_id = get_agent_id();
    if my_agent_id == lead_agent_id {
        return true;
    }
    // Backwards compat: no agent id at all means this is the session that
    // created the team.
    my_agent_id.is_empty()
}

/// The whole identity, resolved once — what the spawn and permission paths pass
/// around instead of calling five readers.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn current_identity() -> TeammateContext {
    TeammateContext {
        agent_id: get_agent_id(),
        agent_name: get_agent_name(),
        team_name: get_team_name(None),
        color: get_teammate_color(),
        plan_mode_required: is_plan_mode_required(),
        parent_session_id: get_parent_session_id(),
    }
}

// ---------------------------------------------------------------------------
// teammateLayoutManager.ts — colour assignment
// ---------------------------------------------------------------------------

/// `teammateColorAssignments` + `colorIndex` (`teammateLayoutManager.ts:8-9`).
///
/// Legacy holds these at module scope, so a *process* has exactly one pair and
/// production must keep that: two teammates spawned by the same session have to
/// get different colours, and a respawn of the same id has to get its old one
/// (`:22-26`'s early return). That singleton is [`ColorPool::global`].
///
/// The pair is nevertheless mutable state, which is why it is behind a cloneable
/// handle instead of only behind free functions: [`super::spawn::SpawnContext`]
/// carries one, exactly as it carries an `Arc<dyn PaneBackend>`, so a test owns
/// its own round-robin rather than racing the process singleton for slot 0.
#[derive(Clone)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ColorPool {
    state: Arc<Mutex<ColorState>>,
}

impl Default for ColorPool {
    /// A fresh pool, not the process singleton — `Default` must never silently
    /// reach across threads. Production names [`ColorPool::global`] explicitly.
    fn default() -> Self {
        Self::new()
    }
}

impl ColorPool {
    /// An empty, private round-robin.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(ColorState::default())),
        }
    }

    /// Legacy's module-level pair: the pool every production caller shares.
    pub fn global() -> Self {
        static POOL: OnceLock<ColorPool> = OnceLock::new();
        POOL.get_or_init(|| ColorPool {
            state: color_state_lock(),
        })
        .clone()
    }

    /// `assignTeammateColor` (`teammateLayoutManager.ts:22-33`): first call for
    /// an id wins; later calls return the stored colour, so a respawn of the
    /// same teammate keeps its pane title.
    pub fn assign(&self, teammate_id: &str) -> String {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = state.assignments.get(teammate_id) {
            return existing.clone();
        }
        let color = super::AGENT_COLORS[state.index % super::AGENT_COLORS.len()].to_owned();
        state
            .assignments
            .insert(teammate_id.to_owned(), color.clone());
        state.index += 1;
        color
    }

    /// `getTeammateColor(teammateId)` (`teammateLayoutManager.ts:38-42`).
    pub fn get(&self, teammate_id: &str) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .assignments
            .get(teammate_id)
            .cloned()
    }

    /// `clearTeammateColors` (`teammateLayoutManager.ts:48-51`).
    pub fn clear(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.assignments.clear();
        state.index = 0;
    }
}

/// The one shared `ColorState`; [`ColorPool::global`] wraps this, and the
/// free functions below read and write it for callers with no context to pass.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn color_state_lock() -> Arc<Mutex<ColorState>> {
    static STATE: OnceLock<Arc<Mutex<ColorState>>> = OnceLock::new();
    STATE
        .get_or_init(|| Arc::new(Mutex::new(ColorState::default())))
        .clone()
}

#[derive(Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct ColorState {
    assignments: HashMap<String, String>,
    index: usize,
}

/// `assignTeammateColor` against the process-global pool. A caller that holds a
/// [`super::spawn::SpawnContext`] uses [`ColorPool::assign`] on its
/// `colors` field instead, so the assignment is scoped to that session.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn assign_teammate_color(teammate_id: &str) -> String {
    ColorPool::global().assign(teammate_id)
}

/// `getTeammateColor(teammateId)` (`teammateLayoutManager.ts:38-42`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_assigned_teammate_color(teammate_id: &str) -> Option<String> {
    ColorPool::global().get(teammate_id)
}

/// `clearTeammateColors` (`teammateLayoutManager.ts:48-51`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn clear_teammate_colors() {
    ColorPool::global().clear()
}




















 

// ---------------------------------------------------------------------------
// teammateModel.ts + spawnMultiAgent.ts model resolution
// ---------------------------------------------------------------------------

/// Stored forms of `teammateDefaultModel`. Missing and null both inherit.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum TeammateDefaultModel {
    Unset,
    FollowLeader,
    Configured(String),
}

/// `inherit` refers to the leader's resolved deployment, not its CLI selection.
/// All other explicit deployment IDs are opaque to the team subsystem.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn resolve_teammate_model(
    input_model: Option<&str>,
    leader_model: Option<&str>,
    configured: &TeammateDefaultModel,
) -> Option<String> {
    let selection = input_model
        .filter(|id| !id.trim().is_empty())
        .or_else(|| match configured {
            TeammateDefaultModel::Configured(id) if !id.trim().is_empty() => Some(id.as_str()),
            _ => None,
        });
    match selection {
        None | Some("inherit") => leader_model.filter(|id| !id.trim().is_empty()),
        id => id,
    }
    .map(str::to_owned)
}

// ---------------------------------------------------------------------------
// spawnUtils.ts — command and inherited-flag/env builders
// ---------------------------------------------------------------------------

/// Session state `buildInheritedCliFlags` reads out of
/// `src/bootstrap/state.ts`. Injected as a struct so the builders are pure and
/// testable, and so the orchestrator's single source of truth (parsed CLI args)
/// is explicit at the call site.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SpawnInheritance {
    /// `getSessionBypassPermissionsMode()`.
    pub session_bypass_permissions: bool,
    /// `getFlagSettingsPath()` — `--settings`.
    pub settings_path: Option<String>,
    /// `getInlinePlugins()` — every `--plugin-dir`.
    pub inline_plugins: Vec<String>,
    /// `getChromeFlagOverride()`: `Some(true)` `--chrome`, `Some(false)`
    /// `--no-chrome`, `None` nothing.
    pub chrome_override: Option<bool>,
    /// `getTeammateModeFromSnapshot()` — `auto` | `tmux` | `in-process`.
    pub teammate_mode: Option<String>,
    /// The leader's current permission mode (`appState.toolPermissionContext.mode`).
    pub permission_mode: Option<String>,
    /// `options.planModeRequired`.
    pub plan_mode_required: bool,
}

impl Default for SpawnInheritance {
    /// Legacy's default for an unset teammate mode is `'auto'`
    /// (`teammateModeSnapshot.ts:86`).
    fn default() -> Self {
        Self {
            session_bypass_permissions: false,
            settings_path: None,
            inline_plugins: Vec::new(),
            chrome_override: None,
            teammate_mode: Some("auto".to_owned()),
            permission_mode: None,
            plan_mode_required: false,
        }
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn push_permission_mode_flags(flags: &mut Vec<String>, inheritance: &SpawnInheritance, auto: bool) {
    // `spawnUtils.ts:47-56` / `spawnMultiAgent.ts:216-231`. Plan mode wins:
    // with it set, no bypass inheritance happens at all.
    if inheritance.plan_mode_required {
        return;
    }
    let mode = inheritance.permission_mode.as_deref().unwrap_or("");
    if mode == "bypassPermissions" || inheritance.session_bypass_permissions {
        flags.push("--dangerously-skip-permissions".to_owned());
    } else if mode == "acceptEdits" {
        flags.push("--permission-mode acceptEdits".to_owned());
    } else if auto && mode == "auto" {
        // Only the spawnMultiAgent copy has this branch.
        flags.push("--permission-mode auto".to_owned());
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn push_model_flag(flags: &mut Vec<String>, model: Option<&str>) {
    if let Some(id) = model.filter(|id| !id.trim().is_empty()) {
        flags.push(format!("--model {}", shell_quote_arg(id)));
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn push_common_flags(flags: &mut Vec<String>, inheritance: &SpawnInheritance) {
    if let Some(path) = inheritance.settings_path.as_deref() {
        flags.push(format!("--settings {}", shell_quote_arg(path)));
    }
    for plugin in &inheritance.inline_plugins {
        flags.push(format!("--plugin-dir {}", shell_quote_arg(plugin)));
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn push_chrome_flag(flags: &mut Vec<String>, inheritance: &SpawnInheritance) {
    match inheritance.chrome_override {
        Some(true) => flags.push("--chrome".to_owned()),
        Some(false) => flags.push("--no-chrome".to_owned()),
        None => {}
    }
}

/// `buildInheritedCliFlags` from `spawnUtils.ts:38-89`: includes
/// `--teammate-mode`, excludes the `auto` permission branch.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn build_inherited_cli_flags(inheritance: &SpawnInheritance, model: Option<&str>) -> String {
    let mut flags = Vec::new();
    push_permission_mode_flags(&mut flags, inheritance, false);
    push_model_flag(&mut flags, model);
    push_common_flags(&mut flags, inheritance);
    // `:76-78` — unconditional, unlike every other flag here.
    flags.push(format!(
        "--teammate-mode {}",
        inheritance
            .teammate_mode
            .as_deref()
            .filter(|mode| !mode.is_empty())
            .unwrap_or("auto")
    ));
    push_chrome_flag(&mut flags, inheritance);
    flags.join(" ")
}

/// `buildInheritedCliFlags` from `spawnMultiAgent.ts:208-260`: includes the
/// `auto` permission branch, excludes `--teammate-mode`. This is the one the
/// pane spawn handlers use.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn build_spawn_inherited_cli_flags(
    inheritance: &SpawnInheritance,
    model: Option<&str>,
) -> String {
    let mut flags = Vec::new();
    push_permission_mode_flags(&mut flags, inheritance, true);
    push_common_flags(&mut flags, inheritance);
    push_chrome_flag(&mut flags, inheritance);
    push_model_flag(&mut flags, model);
    flags.join(" ")
}

/// `TEAMMATE_ENV_VARS` (`spawnUtils.ts:96-128`), in source order. Tmux may start
/// a login shell that does not inherit the parent's environment, so these are
/// forwarded explicitly. The order is load-bearing: the generated `env A=1 B=2`
/// prefix is compared in tests and appears verbatim in the pane command.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const TEAMMATE_ENV_VARS: [&str; 19] = [
    // The pane passes identity on the CLI, but a nested child inherits these.
    "CLAUDE_CODE_AGENT_ID",
    "CLAUDE_CODE_TEAM_NAME",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "ANTHROPIC_BASE_URL",
    "CLAUDE_CONFIG_DIR",
    "CLAUDE_CODE_REMOTE",
    "CLAUDE_CODE_REMOTE_MEMORY_DIR",
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "NO_PROXY",
    "no_proxy",
    "SSL_CERT_FILE",
    "NODE_EXTRA_CA_CERTS",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
];

/// `buildInheritedEnvVars` (`spawnUtils.ts:135-146`), with the environment
/// injected rather than read, so the always-on pair and the filtered remainder
/// are both assertable without mutating `std::env`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn build_inherited_env_vars_with(env: &HashMap<String, String>) -> String {
    let mut vars = vec![
        "CLAUDECODE=1".to_owned(),
        "CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS=1".to_owned(),
    ];
    for key in TEAMMATE_ENV_VARS {
        if let Some(value) = env.get(key) {
            // `value !== undefined && value !== ''`.
            if !value.is_empty() {
                vars.push(format!("{key}={}", shell_quote_arg(value)));
            }
        }
    }
    vars.join(" ")
}

/// [`build_inherited_env_vars_with`] against the real process environment.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn build_inherited_env_vars() -> String {
    let env: HashMap<String, String> = std::env::vars().collect();
    build_inherited_env_vars_with(&env)
}

/// `getTeammateCommand()` (`spawnUtils.ts:23-28` and the identical local copy at
/// `spawnMultiAgent.ts:193-198`), with the process facts injected.
///
/// * `env_override` — `CLAUDE_CODE_TEAMMATE_COMMAND`.
/// * `is_bundled` — `isInBundledMode()`.
/// * `exec_path` — `process.execPath`.
/// * `argv1` — `process.argv[1]` (the script path when not bundled).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_teammate_command(
    env_override: Option<&str>,
    is_bundled: bool,
    exec_path: &str,
    argv1: Option<&str>,
) -> String {
    if let Some(command) = env_override.filter(|value| !value.is_empty()) {
        return command.to_owned();
    }
    if is_bundled {
        return exec_path.to_owned();
    }
    argv1.unwrap_or(exec_path).to_owned()
}

/// `handleSpawnSeparateWindow`'s window name (`spawnMultiAgent.ts:577`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn teammate_window_name(sanitized_name: &str) -> String {
    format!("teammate-{}", super::state::sanitize_name(sanitized_name))
}

/// The teammate-identity CLI args `handleSpawnSplitPane` builds
/// (`spawnMultiAgent.ts:404-414`). Empty entries are dropped by legacy's
/// `.filter(Boolean)`, which is why `plan_mode_required` and `agent_type` are
/// conditional.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn build_teammate_identity_args(
    teammate_id: &str,
    sanitized_name: &str,
    team_name: &str,
    color: &str,
    parent_session_id: &str,
    plan_mode_required: bool,
    agent_type: Option<&str>,
) -> String {
    let parts: Vec<Option<String>> = vec![
        Some(format!("--agent-id {}", shell_quote_arg(teammate_id))),
        Some(format!("--agent-name {}", shell_quote_arg(sanitized_name))),
        Some(format!("--team-name {}", shell_quote_arg(team_name))),
        Some(format!("--agent-color {}", shell_quote_arg(color))),
        Some(format!(
            "--parent-session-id {}",
            shell_quote_arg(parent_session_id)
        )),
        plan_mode_required.then(|| "--plan-mode-required".to_owned()),
        agent_type
            .filter(|value| !value.is_empty())
            .map(|value| format!("--agent-type {}", shell_quote_arg(value))),
    ];
    parts.into_iter().flatten().collect::<Vec<_>>().join(" ")
}

/// `handleSpawn*`'s `cd <dir> && env <vars> <binary> <args><flags>` command line
/// (`spawnMultiAgent.ts:440`, `:647`).
#[allow(clippy::too_many_arguments)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn build_pane_spawn_command(
    working_dir: &str,
    env_vars: &str,
    binary_path: &str,
    identity_args: &str,
    inherited_flags: &str,
) -> String {
    let flags = if inherited_flags.is_empty() {
        String::new()
    } else {
        format!(" {inherited_flags}")
    };
    format!(
        "cd {} && env {} {} {}{}",
        shell_quote_arg(working_dir),
        env_vars,
        shell_quote_arg(binary_path),
        identity_args,
        flags
    )
}

// ---------------------------------------------------------------------------
// inProcessRunner.ts — the team-essential tool injection
// ---------------------------------------------------------------------------

/// The tool names `inProcessRunner.ts:982-995` always adds to a teammate's tool
/// list, in that order: `SendMessage`, `TeamCreate`, `TeamDelete`, `TaskCreate`,
/// `TaskGet`, `TaskList`, `TaskUpdate`.
///
/// So a teammate can always answer a shutdown request, message the team and move
/// tasks, even when spawned with an explicit agent tool list.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const TEAM_ESSENTIAL_TOOLS: [&str; 7] = [
    super::state::SEND_MESSAGE_TOOL_NAME,
    super::state::TEAM_CREATE_TOOL_NAME,
    super::state::TEAM_DELETE_TOOL_NAME,
    super::state::TASK_CREATE_TOOL_NAME,
    super::state::TASK_GET_TOOL_NAME,
    super::state::TASK_LIST_TOOL_NAME,
    super::state::TASK_UPDATE_TOOL_NAME,
];

/// `['*']` — the tool list a teammate gets when it has no agent definition.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const ALL_TOOLS_WILDCARD: &str = "*";

/// `agentDefinition?.tools ? [...new Set([...tools, ...essential])] : ['*']`
/// (`inProcessRunner.ts:982-995`). `Set` keeps the FIRST occurrence, so an
/// agent that already lists `TaskUpdate` does not gain a duplicate, and the
/// essential names never displace the agent's own order.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn build_teammate_tools(agent_tools: Option<&[String]>) -> Vec<String> {
    let Some(agent_tools) = agent_tools else {
        return vec![ALL_TOOLS_WILDCARD.to_owned()];
    };
    let mut out: Vec<String> = Vec::with_capacity(agent_tools.len() + TEAM_ESSENTIAL_TOOLS.len());
    for name in agent_tools
        .iter()
        .map(|name| name.as_str())
        .chain(TEAM_ESSENTIAL_TOOLS.iter().copied())
    {
        if !out.iter().any(|existing| existing == name) {
            out.push(name.to_owned());
        }
    }
    out
}

// ---------------------------------------------------------------------------
// teammateInit.ts
// ---------------------------------------------------------------------------

/// The rule content `teammateInit.ts:53-55` builds for a team-wide allowed path.
///
/// Absolute paths get an EXTRA leading slash (`/${path}/**` for
/// `path = "/repo"` yields `"//repo/**"`). That is what the source says and what
/// the permission matcher sees, so it is reproduced rather than tidied.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn team_allowed_path_rule(path: &str) -> String {
    if path.starts_with('/') {
        format!("/{path}/**")
    } else {
        format!("{path}/**")
    }
}

/// An `applyPermissionUpdate` of the shape `teammateInit.ts:63-76` feeds in:
/// `addRules`, behaviour `allow`, destination `session`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn team_allowed_path_permission_update(entry: &super::state::TeamAllowedPath) -> Json {
    // The rule must outlive the `&str` the slice borrows, so build it first.
    let rule = team_allowed_path_rule(&entry.path);
    Json::parse(
        &object_with_rules(
            "addRules",
            &[(entry.tool_name.as_str(), Some(rule.as_str()))],
            "allow",
            "session",
        )
        .to_string_indent(0),
    )
    .expect("constructed json")
}

/// What `initializeTeammateHooks` (`teammateInit.ts:28-129`) decides, without
/// touching a hook registry (that is `hooks.rs`, another lane).
///
/// `PartialEq` only, never `Eq`: `updates` is a `Vec<Json>` and the ordered model
/// compares floats with `partial_cmp` semantics (JS `===` on numbers), so a total
/// equality would be a lie the tests could exploit.
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum TeammateInit {
    /// `readTeamFile` found nothing: log and return (`:37-40`).
    TeamFileMissing,
    /// This agent IS the lead: apply the team-wide paths but skip the Stop hook
    /// (`:86-91`).
    Leader {
        updates: Vec<Json>,
        lead_agent_name: String,
    },
    /// A teammate: apply the team-wide paths and register the Stop hook.
    Teammate {
        updates: Vec<Json>,
        lead_agent_name: String,
        agent_name: String,
        team_name: String,
        /// `addFunctionHook`'s failure message (`:124`).
        failure_message: String,
        /// `addFunctionHook`'s options (`:126`).
        timeout_ms: u64,
    },
}

/// `initializeTeammateHooks`' decision. `agent_id` is compared against
/// `teamFile.leadAgentId` exactly as legacy does.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn plan_teammate_init(
    team_file: Option<&TeamFile>,
    agent_id: &str,
    agent_name: &str,
    team_name: &str,
) -> TeammateInit {
    let Some(team_file) = team_file else {
        return TeammateInit::TeamFileMissing;
    };
    let updates: Vec<Json> = team_file
        .team_allowed_paths
        .iter()
        .flatten()
        .map(team_allowed_path_permission_update)
        .collect();
    let lead_agent_name = team_file.leader_name();
    if agent_id == team_file.lead_agent_id {
        return TeammateInit::Leader {
            updates,
            lead_agent_name,
        };
    }
    TeammateInit::Teammate {
        updates,
        lead_agent_name,
        agent_name: agent_name.to_owned(),
        team_name: team_name.to_owned(),
        failure_message: STOP_HOOK_FAILURE_MESSAGE.to_owned(),
        timeout_ms: STOP_HOOK_TIMEOUT_MS,
    }
}

/// `addFunctionHook`'s error text (`teammateInit.ts:124`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const STOP_HOOK_FAILURE_MESSAGE: &str = "Failed to send idle notification to team leader";

/// `addFunctionHook`'s `{ timeout: 10000 }` (`teammateInit.ts:126`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const STOP_HOOK_TIMEOUT_MS: u64 = 10_000;

/// The body of that Stop hook (`teammateInit.ts:103-123`): mark self idle in the
/// team file, then write the idle notification into the leader's inbox. The
/// summary is `getLastPeerDmSummary(messages)`, computed by the caller because it
/// needs the transcript. Returns `false` only if the mailbox write failed —
/// legacy's hook returns `true` (do not block the Stop) regardless, which is the
/// caller's job to preserve.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn run_teammate_stop_hook(
    store: &SwarmStore,
    team_name: &str,
    agent_name: &str,
    lead_agent_name: &str,
    color: Option<&str>,
    summary: Option<&str>,
) -> bool {
    run_teammate_stop_hook_at(
        &wall_clock(),
        store,
        team_name,
        agent_name,
        lead_agent_name,
        color,
        summary,
    )
}

/// The clock-injected form. Both stamps in the written entry — the payload's
/// `timestamp` and the mailbox entry's — come from the *same* reading of one
/// clock, so a test that pins it can compare the whole inbox byte-for-byte
/// instead of only field-by-field.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn run_teammate_stop_hook_at(
    clock: &Clock,
    store: &SwarmStore,
    team_name: &str,
    agent_name: &str,
    lead_agent_name: &str,
    color: Option<&str>,
    summary: Option<&str>,
) -> bool {
    // `void setMemberActive(teamName, agentName, false)` — fire and forget.
    let _ = store.set_member_active(team_name, agent_name, false);
    let millis = clock();
    let notification = crate::swarm::runner::create_idle_notification_at(
        clock,
        agent_name,
        Some("available"),
        summary,
        None,
        None,
        None,
    );
    let entry = MailboxEntry {
        from: agent_name.to_owned(),
        text: notification.to_string_indent(0),
        timestamp: iso_from_millis(millis),
        read: false,
        color: color.filter(|value| !value.is_empty()).map(str::to_owned),
        summary: None,
    };
    store
        .write_to_mailbox(lead_agent_name, &entry, team_name)
        .is_ok()
}

/// `to_pretty_string` for a compact payload — mailbox *text* is compact, the
/// inbox *file* is pretty. Named so the two are never confused at a call site.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn compact(message: &Json) -> String {
    message.to_string_indent(0)
}

/// Builds an `applyPermissionUpdate`-shaped `{type:'addRules', rules, behavior,
/// destination}` object. Shared with [`crate::swarm::runner`], which applies the
/// leader's "always allow" rules back to the leader's own context
/// (`inProcessRunner.ts:263-281`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn object_with_rules(
    kind: &str,
    rules: &[(&str, Option<&str>)],
    behavior: &str,
    destination: &str,
) -> Json {
    let rules = Json::Array(
        rules
            .iter()
            .map(|(tool_name, content)| {
                super::Object::new()
                    .set("toolName", *tool_name)
                    .set_some("ruleContent", *content)
                    .finish()
            })
            .collect(),
    );
    super::Object::new()
        .set("type", kind)
        .set("rules", rules)
        .set("behavior", behavior)
        .set("destination", destination)
        .finish()
}

































































































































































































































































































































































































































































































































































































































































































































































 
