//! Multi-agent teammate spawning: `src/tools/shared/spawnMultiAgent.ts` (982).
//!
//! Three spawn handlers and the mode decision that picks between them:
//!
//! * [`handle_spawn`] — the entry point (`spawnTeammate`), which consults
//!   [`is_in_process_enabled`] and the pane-backend pre-flight
//!   (`spawnMultiAgent.ts:1040-1078`).
//! * [`handle_spawn_in_process`] — registers the teammate and returns the runner
//!   config in [`SpawnOutcome::runner_config`]; starting the turn loop is the
//!   caller's responsibility. No terminal is involved.
//! * [`handle_spawn_splitpane`] / [`handle_spawn_separate_window`] — the two
//!   tmux/iTerm2 shapes, which build the *exact* command line legacy pastes into
//!   a pane and then ask a [`PaneBackend`] to run it.
//!
//! ## Why a backend trait instead of porting `backends/`
//!
//! `src/utils/swarm/backends/` shells out to `tmux` / `it2` to create real
//! panes. Running that from a migration test would pop terminals on the
//! operator's machine, which the runbook forbids (hard rule 6). So every pane
//! operation is a trait method, and [`RecordingBackend`] captures the argv and
//! the command string the spawn *would* send. The behaviour under test —
//! ordering, naming, the team-file mutation, the mailbox prompt, the output
//! shape, and which error fires when — is the ported code's own, not a stub's.

use super::runner::{RunnerConfig, TeammateRuntime};
use super::state::{Clock, MailboxEntry, SwarmStore, TeamMember, iso_from_millis, wall_clock};
use super::teammate::{
    ColorPool, SpawnInheritance, build_pane_spawn_command, build_spawn_inherited_cli_flags,
    build_teammate_identity_args, clear_teammate_colors, get_assigned_teammate_color,
    resolve_teammate_model, teammate_window_name,
};
use super::{SWARM_SESSION_NAME, TEAM_LEAD_NAME, shell_quote_arg};
use anyhow::Result;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

// ---------------------------------------------------------------------------
// input / output
// ---------------------------------------------------------------------------

/// `SpawnInput` (`spawnMultiAgent.ts:139-150`) — the shape the Teammate tool's
/// `spawn` operation and `AgentTool` both funnel into
/// `spawnTeammate(config, context)`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SpawnInput {
    pub name: String,
    pub prompt: String,
    pub team_name: Option<String>,
    pub cwd: Option<String>,
    /// `use_splitpane`. Legacy tests `input.use_splitpane !== false`, so an
    /// absent value means split-pane.
    pub use_splitpane: Option<bool>,
    pub plan_mode_required: Option<bool>,
    /// The requested model, or the literal `"inherit"`.
    pub model: Option<String>,
    pub agent_type: Option<String>,
    pub description: Option<String>,
    /// `invokingRequestId` — for `tengu_api_*` lineage.
    pub invoking_request_id: Option<String>,
}

/// `SpawnOutput` (`spawnMultiAgent.ts:107-120`). Every key of the legacy
/// literal is representable; `None` fields are dropped when the output is
/// serialized because `JSON.stringify` drops `undefined`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SpawnOutput {
    pub teammate_id: String,
    pub agent_id: String,
    pub agent_type: Option<String>,
    pub model: Option<String>,
    pub name: String,
    pub color: Option<String>,
    pub tmux_session_name: String,
    pub tmux_window_name: String,
    pub tmux_pane_id: String,
    pub team_name: Option<String>,
    pub is_splitpane: Option<bool>,
    pub plan_mode_required: Option<bool>,
}

impl SpawnOutput {
    /// `mapToolResultToToolResultBlockParam` JSON-stringifies this object, so
    /// key order is the literal's order at `spawnMultiAgent.ts:523-538`.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn to_json(&self) -> super::Json {
        let mut object = super::Object::new()
            .set("teammate_id", self.teammate_id.as_str())
            .set("agent_id", self.agent_id.as_str());
        object = object.set_some("agent_type", self.agent_type.as_deref());
        object = object.set_some("model", self.model.as_deref());
        object = object.set("name", self.name.as_str());
        object = object.set_some("color", self.color.as_deref());
        object = object.set("tmux_session_name", self.tmux_session_name.as_str());
        object = object.set("tmux_window_name", self.tmux_window_name.as_str());
        object = object.set("tmux_pane_id", self.tmux_pane_id.as_str());
        object = object.set_some("team_name", self.team_name.as_deref());
        object = object.set_some("is_splitpane", self.is_splitpane);
        object = object.set_some("plan_mode_required", self.plan_mode_required);
        object.finish()
    }
}

// ---------------------------------------------------------------------------
// in-memory team context — AppState.teamContext
// ---------------------------------------------------------------------------

/// One `teamContext.teammates[id]` entry
/// (`spawnMultiAgent.ts:459-470`, `:971-983`).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct TeammateRecord {
    pub name: String,
    pub agent_type: Option<String>,
    pub color: String,
    pub tmux_session_name: String,
    pub tmux_pane_id: String,
    pub cwd: String,
    pub spawned_at: u64,
}

/// The part of `AppState` these handlers mutate. `team_name`/`lead_agent_id`/
/// `team_file_path` are the fields the three handlers preserve with `??`
/// fallbacks, so they must be optional and not reset by a spawn.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct TeamContextState {
    pub team_name: Option<String>,
    pub team_file_path: Option<String>,
    pub lead_agent_id: Option<String>,
    pub teammates: BTreeMap<String, TeammateRecord>,
}

// ---------------------------------------------------------------------------
// the pane backend seam
// ---------------------------------------------------------------------------

/// `CreatePaneResult` (`backends/types.ts:29-37`).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct CreatePaneResult {
    pub pane_id: String,
    pub is_first_teammate: bool,
}

/// A recorded command line, so a test can assert what would have run.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct RecordedCall {
    /// Program name, e.g. `tmux`.
    pub program: String,
    pub args: Vec<String>,
}

/// `PaneBackend` (`backends/types.ts:45+`), narrowed to the operations the spawn
/// path performs. Object-safe so callers hold `Arc<dyn PaneBackend>`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait PaneBackend: Send + Sync {
    /// `backend.type` — `'tmux'` or `'iterm2'`.
    fn backend_type(&self) -> String;

    /// `isInsideTmux()` (`teammateLayoutManager.ts:57-60`).
    fn is_inside_tmux(&self) -> bool;

    /// `createTeammatePaneInSwarmView(name, color)`.
    fn create_teammate_pane_in_swarm_view(
        &self,
        name: &str,
        color: &str,
    ) -> Result<CreatePaneResult>;

    /// `sendCommandToPane(paneId, command, useSwarmSocket)`.
    fn send_command_to_pane(
        &self,
        pane_id: &str,
        command: &str,
        use_swarm_socket: bool,
    ) -> Result<()>;

    /// `enablePaneBorderStatus(windowTarget?, useSwarmSocket)`.
    fn enable_pane_border_status(
        &self,
        window_target: Option<&str>,
        use_swarm_socket: bool,
    ) -> Result<()>;

    /// `killPane(paneId, useExternalSession)` — used by the abort path of
    /// `registerOutOfProcessTeammateTask` (`spawnMultiAgent.ts:825-833`).
    fn kill_pane(&self, pane_id: &str, use_external_session: bool) -> bool;

    /// `has-session -t <name>` (`spawnMultiAgent.ts:159-166`).
    fn has_session(&self, session_name: &str) -> Result<bool>;

    /// `new-session -d -s <name>` (`spawnMultiAgent.ts:171-186`). The error text
    /// for a failure carries the program's stderr, so this returns it.
    fn new_session(&self, session_name: &str) -> Result<std::result::Result<(), String>>;

    /// `new-window -t <session> -n <name> -P -F '#{pane_id}'`
    /// (`spawnMultiAgent.ts:587-604`). Yields `(pane_id, stderr_on_failure)`.
    fn new_window(
        &self,
        session_name: &str,
        window_name: &str,
    ) -> Result<std::result::Result<String, String>>;

    /// `send-keys -t <session>:<window> <command> Enter`
    /// (`spawnMultiAgent.ts:650-656`).
    fn send_keys(&self, target: &str, command: &str) -> Result<std::result::Result<(), String>>;

    /// Everything captured, oldest first.
    fn calls(&self) -> Vec<RecordedCall>;
}

/// The [`PaneBackend`] every test in this lane uses: records each call and hands
/// out deterministic pane ids.
#[derive(Debug, Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct RecordingBackend {
    backend: String,
    inside_tmux: bool,
    calls: Mutex<Vec<RecordedCall>>,
    panes: Mutex<usize>,
    /// `Some(Err(..))` to make a step fail, e.g. "no such server" for has-session.
    fail_new_session: Mutex<Option<String>>,
    fail_new_window: Mutex<Option<String>>,
    fail_send_keys: Mutex<Option<String>>,
}

/// Lock a stub backend's bookkeeping, recovering from a poisoned guard. A
/// panic in one recorded call must not make every later capture panic.
fn lock_or_recover<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl RecordingBackend {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(backend: &str, inside_tmux: bool) -> Self {
        Self {
            backend: backend.to_owned(),
            inside_tmux,
            ..Default::default()
        }
    }

    pub fn with_failures(
        backend: &str,
        inside_tmux: bool,
        new_session: Option<&str>,
        new_window: Option<&str>,
        send_keys: Option<&str>,
    ) -> Self {
        Self {
            backend: backend.to_owned(),
            inside_tmux,
            fail_new_session: Mutex::new(new_session.map(str::to_owned)),
            fail_new_window: Mutex::new(new_window.map(str::to_owned)),
            fail_send_keys: Mutex::new(send_keys.map(str::to_owned)),
            ..Default::default()
        }
    }

    fn record(&self, program: &str, args: &[&str]) {
        lock_or_recover(&self.calls).push(RecordedCall {
            program: program.to_owned(),
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        });
    }

    fn next_pane(&self) -> String {
        let mut counter = lock_or_recover(&self.panes);
        *counter += 1;
        format!("%{counter}")
    }
}

impl PaneBackend for RecordingBackend {
    fn backend_type(&self) -> String {
        if self.backend.is_empty() {
            "tmux".to_owned()
        } else {
            self.backend.clone()
        }
    }

    fn is_inside_tmux(&self) -> bool {
        self.inside_tmux
    }

    fn create_teammate_pane_in_swarm_view(
        &self,
        name: &str,
        color: &str,
    ) -> Result<CreatePaneResult> {
        let first = {
            let counter = lock_or_recover(&self.panes);
            *counter == 0
        };
        self.record(
            "tmux",
            &[
                "split-window",
                "-h",
                "-t",
                "{last}",
                "-P",
                "-F",
                "%pane_id%",
                name,
                color,
            ],
        );
        Ok(CreatePaneResult {
            pane_id: self.next_pane(),
            is_first_teammate: first,
        })
    }

    fn send_command_to_pane(
        &self,
        pane_id: &str,
        command: &str,
        use_swarm_socket: bool,
    ) -> Result<()> {
        let socket = if use_swarm_socket {
            vec!["-L", "claude-swarm-PID"]
        } else {
            Vec::new()
        };
        let mut args = socket;
        args.extend(["send-keys", "-t", pane_id, command, "Enter"]);
        self.record("tmux", &args);
        Ok(())
    }

    fn enable_pane_border_status(
        &self,
        window_target: Option<&str>,
        use_swarm_socket: bool,
    ) -> Result<()> {
        let target = window_target.unwrap_or("{active}");
        self.record(
            "tmux",
            &[
                "set-option",
                "-t",
                target,
                "pane-border-status",
                if use_swarm_socket { "top" } else { "off" },
            ],
        );
        Ok(())
    }

    fn kill_pane(&self, pane_id: &str, use_external_session: bool) -> bool {
        let mut args: Vec<&str> = Vec::new();
        if use_external_session {
            args.extend(["-L", "claude-swarm-PID"]);
        }
        args.extend(["kill-pane", "-t", pane_id]);
        self.record("tmux", &args);
        true
    }

    fn has_session(&self, session_name: &str) -> Result<bool> {
        self.record("tmux", &["has-session", "-t", session_name]);
        // A fresh server has no sessions, which is what makes `ensureSession`
        // create one; a recorded `new-session` means it exists.
        Ok(lock_or_recover(&self.calls).iter().any(|call| {
            call.args.first().map(String::as_str) == Some("new-session")
                && call.args.last().map(String::as_str) == Some(session_name)
        }))
    }

    fn new_session(&self, session_name: &str) -> Result<std::result::Result<(), String>> {
        self.record("tmux", &["new-session", "-d", "-s", session_name]);
        Ok(match lock_or_recover(&self.fail_new_session).take() {
            Some(stderr) => Err(stderr),
            None => Ok(()),
        })
    }

    fn new_window(
        &self,
        session_name: &str,
        window_name: &str,
    ) -> Result<std::result::Result<String, String>> {
        self.record(
            "tmux",
            &[
                "new-window",
                "-t",
                session_name,
                "-n",
                window_name,
                "-P",
                "-F",
                "#{pane_id}",
            ],
        );
        Ok(match lock_or_recover(&self.fail_new_window).take() {
            Some(stderr) => Err(stderr),
            None => Ok(self.next_pane()),
        })
    }

    fn send_keys(&self, target: &str, command: &str) -> Result<std::result::Result<(), String>> {
        self.record("tmux", &["send-keys", "-t", target, command, "Enter"]);
        Ok(match lock_or_recover(&self.fail_send_keys).take() {
            Some(stderr) => Err(stderr),
            None => Ok(()),
        })
    }

    fn calls(&self) -> Vec<RecordedCall> {
        lock_or_recover(&self.calls).clone()
    }
}

// ---------------------------------------------------------------------------
// everything a handler needs from the session
// ---------------------------------------------------------------------------

/// The `ToolUseContext` slice these handlers read: identity, environment, the
/// team context, and the injected backend. Kept as one struct so the three
/// handlers are pure functions of `(input, context)`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SpawnContext {
    pub store: SwarmStore,
    pub backend: Arc<dyn PaneBackend>,
    /// `getSessionId()`.
    pub session_id: String,
    /// `getCwd()`.
    pub cwd: String,
    /// Effective deployment of the leader that requested this spawn.
    pub leader_model: Option<String>,
    /// `getGlobalConfig().teammateDefaultModel`.
    pub teammate_default_model: super::teammate::TeammateDefaultModel,
    /// CLI/session state the inherited flags are built from.
    pub inheritance: SpawnInheritance,
    /// `context.options.agentDefinitions.activeAgents` filtered to a custom
    /// agent's tool list; `None` means "no definition found / general-purpose".
    pub agent_tools: Option<Vec<String>>,
    /// The `teammateColorAssignments`/`colorIndex` pair this session hands
    /// colours out of. Production passes [`ColorPool::global`] — legacy keeps
    /// those two at module scope (`teammateLayoutManager.ts:8-9`), so one
    /// process must share one pool. A test builds its own with
    /// [`ColorPool::new`] and therefore asserts against a round-robin nobody
    /// else has advanced.
    pub colors: ColorPool,
    /// The millisecond clock `spawnedAt`/`joinedAt` and mailbox `timestamp` are
    /// read from. Production passes [`wall_clock`]; legacy's `Date.now()` is
    /// exactly that. Injecting it means a test that wants to pin a *whole* spawn
    /// payload byte-for-byte (key order included) has one instant to name
    /// instead of racing the wall clock between the code under test and its own
    /// expectation.
    ///
    /// [`wall_clock`]: super::state::wall_clock
    pub clock: Clock,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SpawnContext {
    /// The context production uses: the process-global colour pool. See
    /// [`SpawnContext::with_colors`] to own one.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(
        store: SwarmStore,
        backend: Arc<dyn PaneBackend>,
        session_id: &str,
        cwd: &str,
    ) -> Self {
        Self::with_colors(store, backend, session_id, cwd, ColorPool::global())
    }

    /// The same, with an injected [`ColorPool`] and the real wall clock. See
    /// [`SpawnContext::with_colors_and_clock`] to pin the clock too.
    pub fn with_colors(
        store: SwarmStore,
        backend: Arc<dyn PaneBackend>,
        session_id: &str,
        cwd: &str,
        colors: ColorPool,
    ) -> Self {
        Self::with_colors_and_clock(store, backend, session_id, cwd, colors, wall_clock())
    }

    /// The fully-injected form: everything a spawn handler derives — the colour
    /// it hands out and the instant it stamps — comes from the context.
    pub fn with_colors_and_clock(
        store: SwarmStore,
        backend: Arc<dyn PaneBackend>,
        session_id: &str,
        cwd: &str,
        colors: ColorPool,
        clock: Clock,
    ) -> Self {
        Self {
            store,
            backend,
            session_id: session_id.to_owned(),
            cwd: cwd.to_owned(),
            leader_model: None,
            teammate_default_model: super::teammate::TeammateDefaultModel::Unset,
            inheritance: SpawnInheritance::default(),
            agent_tools: None,
            colors,
            clock,
        }
    }

    /// The current millisecond reading from this context's clock. Named so a
    /// call site reads as an instant, not as `((context.clock)())`.
    pub fn clock_millis(&self) -> u64 {
        (self.clock)()
    }

    /// The colour this context's pool already gave `teammate_id`, if it gave one.
    ///
    /// This, not the free [`teammate_color`], is what a caller holding a context
    /// should read: [`teammate_color`] is hard-wired to the global pool, so it
    /// reports nothing about a spawn that drew from an injected one.
    pub fn assigned_color(&self, teammate_id: &str) -> Option<String> {
        self.colors.get(teammate_id)
    }

    /// A copy of every input field. `SpawnContext` is pure input — no counter,
    /// no cache, nothing a spawn mutates — so calling a clone "stateless" is the
    /// point: reusing it for a second spawn is safe. The store comes along
    /// (it is a path handle, `Clone` by value); a caller that swapped in a
    /// different home overwrites the `store` field.
    ///
    /// The colour pool is the one exception, and it is deliberate: cloning shares
    /// the pool (`Arc` clone, not a fresh one) because that is legacy's
    /// module-scope pair — two spawns from one context must keep drawing
    /// different colours. A test wanting isolation calls [`ColorPool::new`] on a
    /// fresh context, not this.
    ///
    /// [`ColorPool::new`]: super::teammate::ColorPool::new
    pub fn clone_stateless(&self) -> Self {
        Self {
            store: self.store.clone(),
            backend: Arc::clone(&self.backend),
            session_id: self.session_id.clone(),
            cwd: self.cwd.clone(),
            leader_model: self.leader_model.clone(),
            teammate_default_model: self.teammate_default_model.clone(),
            inheritance: self.inheritance.clone(),
            agent_tools: self.agent_tools.clone(),
            colors: self.colors.clone(),
            clock: Arc::clone(&self.clock),
        }
    }
}

/// `handleSpawn`'s mode decision inputs, resolved by the caller from
/// `backends/registry.ts` (which is not ported — see the module doc).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct BackendAvailability {
    /// `getIsNonInteractiveSession()`.
    pub is_non_interactive: bool,
    /// `getTeammateModeFromSnapshot()`: `auto` | `tmux` | `in-process`.
    pub teammate_mode: String,
    /// `isInsideTmuxSync()`.
    pub inside_tmux: bool,
    /// `isInITerm2()`.
    pub in_iterm2: bool,
    /// `inProcessFallbackActive` (`registry.ts:52`).
    pub in_process_fallback_active: bool,
    /// Whether `detectAndGetBackend()` would find a usable pane backend.
    pub pane_backend_available: bool,
    /// The type `detectAndGetBackend()` resolves to, when it can.
    pub pane_backend_type: Option<String>,
}

/// `isInProcessEnabled()` (`registry.ts:351-389`), as a pure function of the
/// environment facts the real one reads.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_in_process_enabled(availability: &BackendAvailability) -> bool {
    if availability.is_non_interactive {
        return true;
    }
    match availability.teammate_mode.as_str() {
        "in-process" => true,
        "tmux" => false,
        // 'auto' (and anything else — legacy's `else` branch).
        _ => {
            if availability.in_process_fallback_active {
                return true;
            }
            !availability.inside_tmux && !availability.in_iterm2
        }
    }
}

/// `getResolvedTeammateMode()` (`registry.ts:396-398`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_resolved_teammate_mode(availability: &BackendAvailability) -> &'static str {
    if is_in_process_enabled(availability) {
        "in-process"
    } else {
        "tmux"
    }
}

/// `detectAndGetBackend()`'s decision as far as the spawn path depends on it
/// (`registry.ts:136-260`): which backend, whether it2 setup must be prompted,
/// and the one hard error. `Err` carries legacy's message verbatim.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn detect_backend(
    availability: &BackendAvailability,
    prefer_tmux_over_iterm2: bool,
) -> Result<DetectionResult, String> {
    if availability.inside_tmux {
        return Ok(DetectionResult {
            backend_type: "tmux".to_owned(),
            is_native: true,
            needs_it2_setup: false,
        });
    }
    if availability.in_iterm2 {
        if prefer_tmux_over_iterm2 {
            // Only reachable through the `getPreferTmuxOverIterm2()` branch,
            // which falls through to tmux and does NOT re-prompt.
            return Ok(DetectionResult {
                backend_type: "tmux".to_owned(),
                is_native: false,
                needs_it2_setup: false,
            });
        }
        if availability.pane_backend_available
            && availability.pane_backend_type.as_deref() == Some("iterm2")
        {
            return Ok(DetectionResult {
                backend_type: "iterm2".to_owned(),
                is_native: true,
                needs_it2_setup: false,
            });
        }
        if availability.pane_backend_available {
            return Ok(DetectionResult {
                backend_type: "tmux".to_owned(),
                is_native: false,
                needs_it2_setup: true,
            });
        }
        return Err(
            "iTerm2 detected but it2 CLI not installed. Install it2 with: pip install it2"
                .to_owned(),
        );
    }
    if availability.pane_backend_available {
        return Ok(DetectionResult {
            backend_type: availability
                .pane_backend_type
                .clone()
                .unwrap_or_else(|| "tmux".to_owned()),
            is_native: false,
            needs_it2_setup: false,
        });
    }
    // `getTmuxInstallInstructions()` path: no message pinned here because the
    // caller only needs "no backend" to decide on the in-process fallback.
    Err("No pane backend available. Install tmux to run teammates in split panes, or set teammateMode to \"in-process\".".to_owned())
}

/// `BackendDetectionResult` (`backends/types.ts`), narrowed.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct DetectionResult {
    pub backend_type: String,
    pub is_native: bool,
    pub needs_it2_setup: bool,
}

// ---------------------------------------------------------------------------
// name generation
// ---------------------------------------------------------------------------

/// `generateUniqueTeammateName` (`spawnMultiAgent.ts:267-294`): a duplicate gets
/// `-2`, then `-3`, … compared case-insensitively against the team's members.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn generate_unique_teammate_name(
    base_name: &str,
    team_name: Option<&str>,
    store: &SwarmStore,
) -> String {
    let Some(team_name) = team_name else {
        return base_name.to_owned();
    };
    let Some(team_file) = store.read_team_file(team_name) else {
        return base_name.to_owned();
    };
    let existing: Vec<String> = team_file
        .members
        .iter()
        .map(|member| member.name.to_lowercase())
        .collect();
    if !existing.contains(&base_name.to_lowercase()) {
        return base_name.to_owned();
    }
    let mut suffix = 2u32;
    while existing.contains(&format!("{base_name}-{suffix}").to_lowercase()) {
        suffix += 1;
    }
    format!("{base_name}-{suffix}")
}

// ---------------------------------------------------------------------------
// the three handlers
// ---------------------------------------------------------------------------

/// Errors the spawn path produces, with legacy's message text.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SpawnError(pub String);

impl std::fmt::Display for SpawnError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(&self.0)
    }
}

impl std::error::Error for SpawnError {}

/// What a successful spawn returns to the caller: the tool output plus the
/// updated in-memory team context plus (for the in-process mode) the runner
/// config that must be started.
#[derive(Debug)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SpawnOutcome {
    pub output: SpawnOutput,
    pub context: TeamContextState,
    /// `Some` only for the in-process handler, for [`super::runner::run_in_process_teammate`].
    pub runner_config: Option<RunnerConfig>,
    /// The task-registration side effect for a pane teammate
    /// (`registerOutOfProcessTeammateTask`). `Some` only for the pane handlers.
    pub registered_task: Option<TeammateRuntime>,
}

/// `spawnMultiAgent.ts:321-328` / `:561-568` / `:856-862` — the three handlers
/// share this shape exactly: `const teamName = input.team_name ||
/// appState.teamContext?.teamName`, then throw when it is falsy.
///
/// The caller resolves that `||` before calling, so `team_name` here already *is*
/// legacy's `teamName`. There is deliberately no third fallback: legacy has none,
/// and a "store knows the current team" lookup would let a spawn silently join a
/// team the leader's app state never named.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn validate_common(input: &SpawnInput, team_name: Option<String>) -> Result<String, SpawnError> {
    if input.name.is_empty() || input.prompt.is_empty() {
        // `spawnMultiAgent.ts:315-317`, checked AFTER model resolution.
        return Err(SpawnError(
            "name and prompt are required for spawn operation".to_owned(),
        ));
    }
    match team_name {
        Some(team_name) if !team_name.is_empty() => Ok(team_name),
        _ => Err(SpawnError(
            "team_name is required for spawn operation. Either provide team_name in input or call spawnTeam first to establish team context."
                .to_owned(),
        )),
    }
}

/// Rolls back a teammate registration when a later step of the spawn fails.
///
/// A pane is already a live process at the point the team-file and mailbox
/// writes run, and an in-process runtime is already in the task registry. An
/// error there used to return to the model with both still present: the pane
/// kept running with no team membership, and `TaskOutput`/the tasks pill showed
/// a teammate that could never start.
struct PendingTeammateSpawn<'a> {
    store: &'a SwarmStore,
    team_name: String,
    agent_id: String,
    task_id: Option<String>,
    pane: Option<(&'a dyn PaneBackend, String, bool)>,
    armed: bool,
}

impl<'a> PendingTeammateSpawn<'a> {
    fn new(store: &'a SwarmStore, team_name: &str, agent_id: &str) -> Self {
        Self {
            store,
            team_name: team_name.to_owned(),
            agent_id: agent_id.to_owned(),
            task_id: None,
            pane: None,
            armed: true,
        }
    }

    fn with_pane(
        mut self,
        backend: &'a dyn PaneBackend,
        pane_id: String,
        use_external_session: bool,
    ) -> Self {
        self.pane = Some((backend, pane_id, use_external_session));
        self
    }

    fn set_task_id(&mut self, task_id: &str) {
        self.task_id = Some(task_id.to_owned());
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingTeammateSpawn<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(task_id) = self.task_id.take() {
            super::runner::unregister_task(&task_id);
        }
        let _ = self
            .store
            .remove_member_by_agent_id(&self.team_name, &self.agent_id);
        if let Some((backend, pane_id, use_external_session)) = self.pane.take() {
            // A failed spawn must not leave a live pane behind. This is the
            // same kill the out-of-process abort listener records.
            let _ = backend.kill_pane(&pane_id, use_external_session);
        }
    }
}

/// `handleSpawnSplitPane` (`spawnMultiAgent.ts:305-539`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn handle_spawn_splitpane(
    input: &SpawnInput,
    context: &SpawnContext,
    state: &TeamContextState,
) -> Result<SpawnOutcome, SpawnError> {
    // 1. model (313) — before any validation.
    let model = resolve_teammate_model(
        input.model.as_deref(),
        context.leader_model.as_deref(),
        &context.teammate_default_model,
    );
    // 2. name/prompt (315) and team name (320-327).
    let team_name = validate_common(
        input,
        input.team_name.clone().or_else(|| state.team_name.clone()),
    )?;
    // 3. unique + sanitized name, deterministic id (330-336).
    let unique_name = generate_unique_teammate_name(&input.name, Some(&team_name), &context.store);
    let sanitized_name = super::state::sanitize_agent_name(&unique_name);
    let teammate_id = super::state::format_agent_id(&sanitized_name, &team_name);
    let working_dir = input.cwd.clone().unwrap_or_else(|| context.cwd.clone());

    // 4. backend detection already happened in handleSpawn; `detectionResult`
    //    here supplies `backend.type` for the member record and task entry.
    let backend_type = context.backend.backend_type();

    // 5. inside-tmux + colour (379-382).
    let inside_tmux = context.backend.is_inside_tmux();
    let teammate_color = context.colors.assign(&teammate_id);

    // 6. create the pane (388-392).
    let pane = context
        .backend
        .create_teammate_pane_in_swarm_view(&sanitized_name, &teammate_color)
        .map_err(|error| SpawnError(error.to_string()))?;
    let mut pending = PendingTeammateSpawn::new(&context.store, &team_name, &teammate_id)
        .with_pane(context.backend.as_ref(), pane.pane_id.clone(), !inside_tmux);

    // 7. border status on the first teammate, inside tmux only (395-397).
    if pane.is_first_teammate && inside_tmux {
        let _ = context.backend.enable_pane_border_status(None, false);
    }

    // 8. the spawn command (401-440).
    let command = build_teammate_command(
        input,
        context,
        &teammate_id,
        &sanitized_name,
        &team_name,
        &teammate_color,
        &working_dir,
        model.as_deref(),
        state.permission_mode(),
    );

    // 9. send it (444). Outside tmux the external swarm socket is used.
    if let Err(error) = context
        .backend
        .send_command_to_pane(&pane.pane_id, &command, !inside_tmux)
    {
        return Err(SpawnError(error.to_string()));
    }

    // 10. session/window names for the output (447-448).
    let session_name = if inside_tmux {
        "current"
    } else {
        SWARM_SESSION_NAME
    };
    let window_name = if inside_tmux { "current" } else { "swarm-view" };

    // 11. AppState teamContext (452-472).
    let mut next_state = state.clone();
    if next_state.team_name.is_none() {
        next_state.team_name = Some(team_name.clone());
    }
    if next_state.team_file_path.is_none() {
        next_state.team_file_path = Some(String::new());
    }
    if next_state.lead_agent_id.is_none() {
        next_state.lead_agent_id = Some(String::new());
    }
    next_state.teammates.insert(
        teammate_id.clone(),
        TeammateRecord {
            name: sanitized_name.clone(),
            agent_type: input.agent_type.clone(),
            color: teammate_color.clone(),
            tmux_session_name: session_name.to_owned(),
            tmux_pane_id: pane.pane_id.clone(),
            cwd: working_dir.clone(),
            spawned_at: context.clock_millis(),
        },
    );

    // 12. background-task entry so the teammate shows in the tasks pill (475-486).
    let registered = TeammateRuntime::register_out_of_process(
        &teammate_id,
        &sanitized_name,
        &team_name,
        &teammate_color,
        &input.prompt,
        input.plan_mode_required.unwrap_or(false),
        &pane.pane_id,
        inside_tmux,
        &backend_type,
        &context.session_id,
    );
    pending.set_task_id(&registered.task_id);

    // 13. team-file registration AFTER the pane work (489-509) — legacy really
    //     does send the command before checking the team exists.
    let member = build_member(
        input,
        model.as_deref(),
        &teammate_id,
        &sanitized_name,
        &teammate_color,
        &pane.pane_id,
        &working_dir,
        &backend_type,
        context.clock_millis(),
    );
    context
        .store
        .push_member(&team_name, &member)
        .map_err(|error| SpawnError(error.to_string()))?;

    // 14. initial prompt via mailbox (513-521).
    let entry = MailboxEntry {
        from: TEAM_LEAD_NAME.to_owned(),
        text: input.prompt.clone(),
        timestamp: iso_from_millis(context.clock_millis()),
        read: false,
        color: None,
        summary: None,
    };
    context
        .store
        .write_to_mailbox(&sanitized_name, &entry, &team_name)
        .map_err(|error| SpawnError(error.to_string()))?;

    pending.disarm();
    Ok(SpawnOutcome {
        output: SpawnOutput {
            teammate_id: teammate_id.clone(),
            agent_id: teammate_id,
            agent_type: input.agent_type.clone(),
            model,
            name: sanitized_name,
            color: Some(teammate_color),
            tmux_session_name: session_name.to_owned(),
            tmux_window_name: window_name.to_owned(),
            tmux_pane_id: pane.pane_id,
            team_name: Some(team_name),
            is_splitpane: Some(true),
            plan_mode_required: input.plan_mode_required,
        },
        context: next_state,
        runner_config: None,
        registered_task: Some(registered),
    })
}

/// Command shared by split-pane and separate-window launches.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn build_teammate_command(
    input: &SpawnInput,
    context: &SpawnContext,
    teammate_id: &str,
    sanitized_name: &str,
    team_name: &str,
    color: &str,
    working_dir: &str,
    model: Option<&str>,
    permission_mode: Option<String>,
) -> String {
    let binary = super::teammate::get_teammate_command(
        std::env::var(super::TEAMMATE_COMMAND_ENV_VAR)
            .ok()
            .as_deref(),
        false,
        &std::env::current_exe()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "codeness".to_owned()),
        Some("codeness"),
    );
    let identity = build_teammate_identity_args(
        teammate_id,
        sanitized_name,
        team_name,
        color,
        &context.session_id,
        input.plan_mode_required.unwrap_or(false),
        input.agent_type.as_deref(),
    );
    let inheritance = SpawnInheritance {
        plan_mode_required: input.plan_mode_required.unwrap_or(false),
        permission_mode,
        ..context.inheritance.clone()
    };
    let flags = build_spawn_inherited_cli_flags(&inheritance, model);
    let env_str = super::teammate::build_inherited_env_vars();
    build_pane_spawn_command(working_dir, &env_str, &binary, &identity, &flags)
}

impl TeamContextState {
    /// `appState.toolPermissionContext.mode`, which the pane handlers propagate.
    /// The Rust session keeps that in `permissions.rs`, not here, so the value
    /// rides in `inheritance.permission_mode` — see [`SpawnInheritance`].
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn permission_mode(&self) -> Option<String> {
        None
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn build_member(
    input: &SpawnInput,
    model: Option<&str>,
    teammate_id: &str,
    sanitized_name: &str,
    color: &str,
    pane_id: &str,
    working_dir: &str,
    backend_type: &str,
    joined_at: u64,
) -> TeamMember {
    TeamMember {
        agent_id: teammate_id.to_owned(),
        name: sanitized_name.to_owned(),
        agent_type: input.agent_type.clone(),
        model: model.map(str::to_owned),
        prompt: Some(input.prompt.clone()),
        color: Some(color.to_owned()),
        plan_mode_required: input.plan_mode_required,
        joined_at,
        tmux_pane_id: pane_id.to_owned(),
        cwd: working_dir.to_owned(),
        worktree_path: None,
        session_id: None,
        subscriptions: Vec::new(),
        backend_type: Some(backend_type.to_owned()),
        is_active: None,
        mode: None,
    }
}

/// `handleSpawnSeparateWindow` (`spawnMultiAgent.ts:545-753`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn handle_spawn_separate_window(
    input: &SpawnInput,
    context: &SpawnContext,
    state: &TeamContextState,
) -> Result<SpawnOutcome, SpawnError> {
    let model = resolve_teammate_model(
        input.model.as_deref(),
        context.leader_model.as_deref(),
        &context.teammate_default_model,
    );
    let team_name = validate_common(
        input,
        input.team_name.clone().or_else(|| state.team_name.clone()),
    )?;
    let unique_name = generate_unique_teammate_name(&input.name, Some(&team_name), &context.store);
    let sanitized_name = super::state::sanitize_agent_name(&unique_name);
    let teammate_id = super::state::format_agent_id(&sanitized_name, &team_name);
    let window_name = teammate_window_name(&sanitized_name);
    let working_dir = input.cwd.clone().unwrap_or_else(|| context.cwd.clone());

    // ensureSession(SWARM_SESSION_NAME) (`:581`, `:171-186`).
    ensure_session(context, SWARM_SESSION_NAME)?;

    let color = context.colors.assign(&teammate_id);

    // new-window -P -F '#{pane_id}' (`:587-604`).
    let pane_id = context
        .backend
        .new_window(SWARM_SESSION_NAME, &window_name)
        .map_err(|error| SpawnError(error.to_string()))?
        .map_err(|stderr| SpawnError(format!("Failed to create tmux window: {stderr}")))?;
    // Separate-window spawns always use the external swarm session
    // (`spawnMultiAgent.ts:688-700`), so rollback kills through that socket.
    let mut pending = PendingTeammateSpawn::new(&context.store, &team_name, &teammate_id)
        .with_pane(context.backend.as_ref(), pane_id.clone(), true);

    let command = build_teammate_command(
        input,
        context,
        &teammate_id,
        &sanitized_name,
        &team_name,
        &color,
        &working_dir,
        model.as_deref(),
        context.inheritance.permission_mode.clone(),
    );

    // send-keys -t <session>:<window> ... Enter (`:650-662`).
    let target = format!("{SWARM_SESSION_NAME}:{window_name}");
    context
        .backend
        .send_keys(&target, &command)
        .map_err(|error| SpawnError(error.to_string()))?
        .map_err(|stderr| SpawnError(format!("Failed to send command to tmux window: {stderr}")))?;

    let mut next_state = state.clone();
    if next_state.team_name.is_none() {
        next_state.team_name = Some(team_name.clone());
    }
    if next_state.team_file_path.is_none() {
        next_state.team_file_path = Some(String::new());
    }
    if next_state.lead_agent_id.is_none() {
        next_state.lead_agent_id = Some(String::new());
    }
    next_state.teammates.insert(
        teammate_id.clone(),
        TeammateRecord {
            name: sanitized_name.clone(),
            agent_type: input.agent_type.clone(),
            color: color.clone(),
            tmux_session_name: SWARM_SESSION_NAME.to_owned(),
            tmux_pane_id: pane_id.clone(),
            cwd: working_dir.clone(),
            spawned_at: context.clock_millis(),
        },
    );

    // "Separate window spawns are always outside tmux" (`:688-700`).
    let registered = TeammateRuntime::register_out_of_process(
        &teammate_id,
        &sanitized_name,
        &team_name,
        &color,
        &input.prompt,
        input.plan_mode_required.unwrap_or(false),
        &pane_id,
        false,
        "tmux",
        &context.session_id,
    );
    pending.set_task_id(&registered.task_id);

    let member = build_member(
        input,
        model.as_deref(),
        &teammate_id,
        &sanitized_name,
        &color,
        &pane_id,
        &working_dir,
        "tmux",
        context.clock_millis(),
    );
    context
        .store
        .push_member(&team_name, &member)
        .map_err(|error| SpawnError(error.to_string()))?;

    let entry = MailboxEntry {
        from: TEAM_LEAD_NAME.to_owned(),
        text: input.prompt.clone(),
        timestamp: iso_from_millis(context.clock_millis()),
        read: false,
        color: None,
        summary: None,
    };
    context
        .store
        .write_to_mailbox(&sanitized_name, &entry, &team_name)
        .map_err(|error| SpawnError(error.to_string()))?;

    pending.disarm();
    Ok(SpawnOutcome {
        output: SpawnOutput {
            teammate_id: teammate_id.clone(),
            agent_id: teammate_id,
            agent_type: input.agent_type.clone(),
            model,
            name: sanitized_name,
            color: Some(color),
            tmux_session_name: SWARM_SESSION_NAME.to_owned(),
            tmux_window_name: window_name,
            tmux_pane_id: pane_id,
            team_name: Some(team_name),
            is_splitpane: Some(false),
            plan_mode_required: input.plan_mode_required,
        },
        context: next_state,
        runner_config: None,
        registered_task: Some(registered),
    })
}

/// `ensureSession` (`spawnMultiAgent.ts:171-186`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn ensure_session(context: &SpawnContext, session_name: &str) -> Result<(), SpawnError> {
    if context
        .backend
        .has_session(session_name)
        .map_err(|error| SpawnError(error.to_string()))?
    {
        return Ok(());
    }
    context
        .backend
        .new_session(session_name)
        .map_err(|error| SpawnError(error.to_string()))?
        .map_err(|stderr| {
            SpawnError(format!(
                "Failed to create tmux session '{session_name}': {}",
                if stderr.is_empty() {
                    "Unknown error".to_owned()
                } else {
                    stderr
                }
            ))
        })
}

/// `handleSpawnInProcess` (`spawnMultiAgent.ts:840-1032`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn handle_spawn_in_process(
    input: &SpawnInput,
    context: &SpawnContext,
    state: &TeamContextState,
) -> Result<SpawnOutcome, SpawnError> {
    let model = resolve_teammate_model(
        input.model.as_deref(),
        context.leader_model.as_deref(),
        &context.teammate_default_model,
    );
    let team_name = validate_common(
        input,
        input.team_name.clone().or_else(|| state.team_name.clone()),
    )?;
    let unique_name = generate_unique_teammate_name(&input.name, Some(&team_name), &context.store);
    let sanitized_name = super::state::sanitize_agent_name(&unique_name);
    let teammate_id = super::state::format_agent_id(&sanitized_name, &team_name);
    let color = context.colors.assign(&teammate_id);

    // spawnInProcessTeammate creates the identity, task state and controllers.
    let runtime = TeammateRuntime::spawn_in_process(
        &sanitized_name,
        &team_name,
        &input.prompt,
        Some(&color),
        input.plan_mode_required.unwrap_or(false),
        model.as_deref(),
        &context.session_id,
        None,
    )?;
    let mut pending = PendingTeammateSpawn::new(&context.store, &team_name, &teammate_id);
    pending.set_task_id(&runtime.task_id);

    // startInProcessTeammate (`:912-937`). Legacy only starts it when taskId,
    // teammateContext and abortController all exist, which they do on success.
    let runner_config = RunnerConfig {
        identity: runtime.identity.clone(),
        task_id: runtime.task_id.clone(),
        prompt: input.prompt.clone(),
        description: input.description.clone(),
        model: model.clone(),
        agent_tools: context.agent_tools.clone(),
        // `agentDefinition` is narrowed at the boundary to what the loop reads:
        // `tools` (`inProcessRunner.ts:982`), `getSystemPrompt()` (`:941-945`),
        // `memory` (`:948`) and `model` (`:1000`). This context carries only the
        // tool list, so the other three are `None` = "no custom definition",
        // which is exactly legacy's `agentDefinition === undefined` branch.
        agent_prompt: None,
        agent_memory: None,
        agent_type: input.agent_type.clone(),
        agent_model: None,
        teammate_context: runtime.context(),
        abort: runtime.abort.clone(),
        invoking_request_id: input.invoking_request_id.clone(),
        allow_permission_prompts: None,
        allowed_tools: None,
        system_prompt: None,
        system_prompt_mode: None,
    };

    // Auto-register the leader when spawning without a prior spawnTeam
    // (`:942-986`).
    let needs_leader_setup = state.lead_agent_id.as_deref().unwrap_or("").is_empty();
    let lead_agent_id = if needs_leader_setup {
        super::state::format_agent_id(TEAM_LEAD_NAME, &team_name)
    } else {
        state
            .lead_agent_id
            .clone()
            .expect("non-empty by the check above")
    };
    let mut next_state = state.clone();
    next_state.lead_agent_id = Some(lead_agent_id.clone());
    if next_state.team_name.is_none() {
        next_state.team_name = Some(team_name.clone());
    }
    if next_state.team_file_path.is_none() {
        next_state.team_file_path = Some(String::new());
    }
    if needs_leader_setup {
        next_state.teammates.insert(
            lead_agent_id.clone(),
            TeammateRecord {
                name: TEAM_LEAD_NAME.to_owned(),
                agent_type: Some(TEAM_LEAD_NAME.to_owned()),
                color: context.colors.assign(&lead_agent_id),
                tmux_session_name: "in-process".to_owned(),
                tmux_pane_id: "leader".to_owned(),
                cwd: context.cwd.clone(),
                spawned_at: context.clock_millis(),
            },
        );
    }
    next_state.teammates.insert(
        teammate_id.clone(),
        TeammateRecord {
            name: sanitized_name.clone(),
            agent_type: input.agent_type.clone(),
            color: color.clone(),
            tmux_session_name: "in-process".to_owned(),
            tmux_pane_id: "in-process".to_owned(),
            cwd: context.cwd.clone(),
            spawned_at: context.clock_millis(),
        },
    );

    let member = build_member(
        input,
        model.as_deref(),
        &teammate_id,
        &sanitized_name,
        &color,
        "in-process",
        &context.cwd,
        "in-process",
        context.clock_millis(),
    );
    context
        .store
        .push_member(&team_name, &member)
        .map_err(|error| SpawnError(error.to_string()))?;

    // `:1011-1014` — deliberately NOT written to the mailbox: the in-process
    // runner receives the prompt directly, and doing both duplicates the intro.
    pending.disarm();
    Ok(SpawnOutcome {
        output: SpawnOutput {
            teammate_id: teammate_id.clone(),
            agent_id: teammate_id,
            agent_type: input.agent_type.clone(),
            model,
            name: sanitized_name,
            color: Some(color),
            tmux_session_name: "in-process".to_owned(),
            tmux_window_name: "in-process".to_owned(),
            tmux_pane_id: "in-process".to_owned(),
            team_name: Some(team_name),
            is_splitpane: Some(false),
            plan_mode_required: input.plan_mode_required,
        },
        context: next_state,
        runner_config: Some(runner_config),
        registered_task: Some(runtime),
    })
}

/// `handleSpawn` (`spawnMultiAgent.ts:1040-1078`) — the dispatcher, including
/// the auto-mode in-process fallback and the "explicit tmux mode lets the error
/// propagate" rule.
///
/// `it2_choice` stands in for `It2SetupPrompt`'s user decision (a React dialog,
/// not ported): `None` behaves like "no UI available" — legacy only prompts when
/// `context.setToolJSX` exists (`:343`), so the spawn proceeds on the detected
/// backend. `Some('cancelled')` reproduces the cancellation error.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn handle_spawn(
    input: &SpawnInput,
    context: &SpawnContext,
    state: &TeamContextState,
    availability: &BackendAvailability,
    it2_choice: Option<It2Choice>,
) -> Result<SpawnOutcome, SpawnError> {
    if is_in_process_enabled(availability) {
        return handle_spawn_in_process(input, context, state);
    }

    // Pre-flight: no pane backend at all.
    let detection = match detect_backend(availability, false) {
        Ok(detection) => detection,
        Err(error) => {
            // Only fall back silently in auto mode; an explicit tmux setting
            // must surface the install instructions (`:1059-1061`).
            if availability.teammate_mode != "auto" {
                return Err(SpawnError(error));
            }
            return handle_spawn_in_process(input, context, state);
        }
    };

    let _detection = if detection.needs_it2_setup {
        if let Some(choice) = it2_choice {
            match choice {
                It2Choice::Cancelled => {
                    return Err(SpawnError(
                        "Teammate spawn cancelled - iTerm2 setup required".to_owned(),
                    ));
                }
                // 'installed' and 'use-tmux' both re-detect so the local result
                // matches the backend that will actually spawn (`:372-375`).
                It2Choice::Installed | It2Choice::UseTmux => {
                    let re = BackendAvailability {
                        in_process_fallback_active: false,
                        ..availability.clone()
                    };
                    detect_backend(&re, choice == It2Choice::UseTmux).map_err(SpawnError)?
                }
            }
        } else {
            detection
        }
    } else {
        detection
    };

    if input.use_splitpane.unwrap_or(true) {
        handle_spawn_splitpane(input, context, state)
    } else {
        handle_spawn_separate_window(input, context, state)
    }
}

/// `It2SetupPrompt`'s three outcomes (`spawnMultiAgent.ts:347-349`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum It2Choice {
    Installed,
    UseTmux,
    Cancelled,
}

/// `spawnTeammate` (`spawnMultiAgent.ts:1088-1093`) — the shared entry point for
/// the Teammate tool and AgentTool.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn spawn_teammate(
    input: &SpawnInput,
    context: &SpawnContext,
    state: &TeamContextState,
    availability: &BackendAvailability,
) -> Result<SpawnOutcome, SpawnError> {
    handle_spawn(input, context, state, availability, None)
}

// ---------------------------------------------------------------------------
// the product entry point — what `AgentTool`'s teammate branch calls
// ---------------------------------------------------------------------------
//
// Everything above is the port of `spawnMultiAgent.ts` and is reachable, but
// until this section existed nothing in the binary called it: `AgentTool`'s
// `name` + team branch answered a refusal (`AgentRefusal::
// TeammateSpawnNeedsTeamDomain`) instead of spawning, so the whole subsystem was
// code-with-tests-and-no-caller. This section is the seam that makes the branch
// real, in the order the tool needs it:
//
// 1. [`is_teammate_spawn`] — `AgentTool.tsx:284`'s routing condition, so the
//    "ordinary subagent" path is provably untouched.
// 2. [`AgentTeammateSpawnRequest`] — the config `AgentTool.tsx:290-300` builds.
// 3. [`availability_from_facts`] / [`availability_from_env`] — the environment
//    facts `isInProcessEnabled()` / `detectAndGetBackend()` read, collected in
//    one place instead of being scattered through the tool.
// 4. [`spawn_teammate_for_agent_tool`] — the call itself, returning legacy's
//    `teammate_spawned` output shape.
// 5. [`TeammateSpawner`] / [`SpawnerHandle`] / [`SessionTeammateSpawner`] — the
//    object-safe form the tool layer holds, so `rust/tools/` needs one field and
//    one call rather than owning a backend, a store and a colour pool.
// 6. [`UnavailablePaneBackend`] — the `PaneBackend` a build with no ported
//    tmux/iTerm2 implementation holds, on which auto mode falls back to
//    in-process exactly as legacy's `detectAndGetBackend()` miss does.

/// `AgentTool.tsx:263` — the plan gate's refusal, byte for byte.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const TEAMS_NOT_AVAILABLE: &str = "Agent Teams is not yet available on your plan.";

/// Refusal for a name that is non-empty but entirely whitespace.
///
/// A Rust-side boundary, not legacy text: `spawnMultiAgent.ts:315` only rejects
/// a falsy `name`, so `"   "` reaches `formatAgentId` and produces the id
/// `"   @alpha"`. That id is unusable in the two places a teammate name is
/// actually consumed — `SendMessage({to: name})` addressing and
/// `teammate_window_name` (whose `sanitizeName` maps every character of it to
/// `-`) — and it is not something the model can produce deliberately. Refusing
/// it costs no legacy behaviour and stops a spawn that no one could address.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const INVALID_TEAMMATE_NAME: &str =
    "invalid teammate name: it must contain at least one non-whitespace character";

/// `AgentTool.tsx:284` — `teamName && name` is a teammate spawn; anything else
/// runs the ordinary subagent path.
///
/// `team_name` here is the value [`crate::tools::agent_tool::resolve_team_name`]
/// produced, i.e. already `undefined` when swarms are off, so the two arguments
/// are exactly the two `&&` operands in legacy.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_teammate_spawn(team_name: Option<&str>, name: Option<&str>) -> bool {
    team_name.is_some_and(|team| !team.is_empty()) && name.is_some_and(|name| !name.is_empty())
}

/// The config `AgentTool.call()` hands `spawnTeammate` (`AgentTool.tsx:290-300`),
/// plus the runtime gate the tool has already evaluated.
///
/// Legacy passes `use_splitpane: true` unconditionally and derives
/// `plan_mode_required` from `spawnMode === 'plan'`; both are reproduced in
/// [`AgentTeammateSpawnRequest::to_spawn_input`] rather than being fields, so a
/// caller cannot hand this entry point a shape the tool could not produce.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct AgentTeammateSpawnRequest {
    pub name: String,
    pub prompt: String,
    /// `resolveTeamName({team_name}, appState)` — already resolved, never the
    /// raw argument.
    pub team_name: Option<String>,
    pub description: Option<String>,
    pub agent_type: Option<String>,
    /// `model ?? agentDef?.model`.
    pub model: Option<String>,
    /// `spawnMode` (`permissionModeSchema()`); `Some("plan")` is the plan mode.
    pub mode: Option<String>,
    pub cwd: Option<String>,
    pub invoking_request_id: Option<String>,
    /// `isAgentSwarmsEnabled()`. Re-checked here so a caller that skipped the
    /// `:262` guard cannot spawn a teammate anyway.
    pub swarms_enabled: bool,
}

impl AgentTeammateSpawnRequest {
    /// `AgentTool.tsx:290-300`'s literal, as a [`SpawnInput`].
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn to_spawn_input(&self) -> SpawnInput {
        SpawnInput {
            name: self.name.clone(),
            prompt: self.prompt.clone(),
            team_name: self.team_name.clone(),
            cwd: self.cwd.clone(),
            // `use_splitpane: true` — hard-coded at the one AgentTool call site.
            use_splitpane: Some(true),
            // `plan_mode_required: spawnMode === 'plan'` — always a boolean.
            plan_mode_required: Some(self.mode.as_deref() == Some("plan")),
            model: self.model.clone(),
            agent_type: self.agent_type.clone(),
            description: self.description.clone(),
            invoking_request_id: self.invoking_request_id.clone(),
        }
    }
}

/// `TeammateSpawnedOutput` (`AgentTool.tsx:161-176`): the `spawnTeammate` data
/// with the status tag and the prompt spread in front of it (`:306-310`).
///
/// Deliberately not part of any exported output schema — legacy keeps it out of
/// `Output` for dead-code elimination too — so it lives here rather than in the
/// tool's result model.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct TeammateSpawnedOutput {
    pub prompt: String,
    pub spawn: SpawnOutput,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl TeammateSpawnedOutput {
    /// `status: 'teammate_spawned'`.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub const STATUS: &'static str = "teammate_spawned";

    /// `{status: 'teammate_spawned', prompt, ...result.data}` — key order is the
    /// literal's, because this object is JSON-stringified into the SDK stream.
    pub fn to_json(&self) -> super::Json {
        let mut object = super::Object::new()
            .set("status", Self::STATUS)
            .set("prompt", self.prompt.as_str())
            .set("teammate_id", self.spawn.teammate_id.as_str())
            .set("agent_id", self.spawn.agent_id.as_str());
        object = object.set_some("agent_type", self.spawn.agent_type.as_deref());
        object = object.set_some("model", self.spawn.model.as_deref());
        object = object.set("name", self.spawn.name.as_str());
        object = object.set_some("color", self.spawn.color.as_deref());
        object = object.set("tmux_session_name", self.spawn.tmux_session_name.as_str());
        object = object.set("tmux_window_name", self.spawn.tmux_window_name.as_str());
        object = object.set("tmux_pane_id", self.spawn.tmux_pane_id.as_str());
        object = object.set_some("team_name", self.spawn.team_name.as_deref());
        object = object.set_some("is_splitpane", self.spawn.is_splitpane);
        object = object.set_some("plan_mode_required", self.spawn.plan_mode_required);
        object.finish()
    }

    /// `mapToolResultToToolResultBlockParam`'s `teammate_spawned` arm
    /// (`AgentTool.tsx:1301-1314`) — the text the model actually reads.
    pub fn to_text(&self) -> String {
        format!(
            "Spawned successfully.\nagent_id: {}\nname: {}\nteam_name: {}\nThe agent is now running and will receive instructions via mailbox.",
            self.spawn.teammate_id,
            self.spawn.name,
            // Legacy interpolates the value directly, so an absent team prints
            // `undefined` rather than an empty string.
            self.spawn.team_name.as_deref().unwrap_or("undefined"),
        )
    }
}

/// What a successful Agent-tool spawn hands back: the model-facing output plus
/// everything the caller must fold into its own state, in one place so the tool
/// cannot persist half of it and drop the rest.
#[derive(Debug)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct AgentTeammateSpawn {
    pub output: TeammateSpawnedOutput,
    /// `setAppState(prev => ({...prev, teamContext: …}))` — the tool writes this
    /// back. `spawn/teammate.rs`'s colour pool is process-global, so a caller
    /// that keeps its own context map loses only the record, not the colour.
    pub context: TeamContextState,
    /// `Some` for the in-process mode: the config `startInProcessTeammate` is
    /// called with. Nothing starts it here — see the note on
    /// [`SpawnOutcome::runner_config`].
    pub runner_config: Option<RunnerConfig>,
    /// The background-task entry (`registerOutOfProcessTeammateTask` /
    /// `spawnInProcessTeammate`) that was registered in the process-global
    /// registry, so the tasks pill sees the teammate.
    pub registered_task: Option<TeammateRuntime>,
}

/// `getIsNonInteractiveSession()`, `getTeammateModeFromSnapshot()`,
/// `isInsideTmuxSync()`, `isInITerm2()` and the pane-backend probe, as a pure
/// function of the facts those read.
///
/// Split from [`availability_from_env`] so the decision is testable without
/// writing process-global environment variables — the same reason
/// [`is_in_process_enabled`] takes a struct instead of reading the process.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn availability_from_facts(
    teammate_mode: Option<&str>,
    is_non_interactive: bool,
    tmux_env: Option<&str>,
    term_program: Option<&str>,
    iterm_session_id: Option<&str>,
    pane_backend_type: Option<&str>,
) -> BackendAvailability {
    BackendAvailability {
        is_non_interactive,
        // `teammateMode ?? 'auto'` (`teammateModeSnapshot.ts:64,86`).
        teammate_mode: teammate_mode
            .filter(|mode| !mode.is_empty())
            .unwrap_or("auto")
            .to_owned(),
        inside_tmux: tmux_env.is_some_and(|value| !value.is_empty()),
        in_iterm2: term_program == Some("iTerm.app")
            || iterm_session_id.is_some_and(|value| !value.is_empty()),
        in_process_fallback_active: false,
        pane_backend_available: pane_backend_type.is_some(),
        pane_backend_type: pane_backend_type.map(str::to_owned),
    }
}

/// [`availability_from_facts`] over the real process environment
/// (`detection.ts:36-104`).
///
/// `pane_backend_type` stays a caller argument: `detectAndGetBackend()` probes
/// for a `tmux` binary, and this lane has no pane backend to probe for. A caller
/// with none passes `None`, which is exactly the state `detect_backend` already
/// models — auto mode then falls back to in-process, explicit `tmux` mode
/// surfaces the install instructions.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn availability_from_env(
    teammate_mode: Option<&str>,
    is_non_interactive: bool,
    pane_backend_type: Option<&str>,
) -> BackendAvailability {
    let tmux = std::env::var("TMUX").ok();
    let term_program = std::env::var("TERM_PROGRAM").ok();
    let iterm_session_id = std::env::var("ITERM_SESSION_ID").ok();
    availability_from_facts(
        teammate_mode,
        is_non_interactive,
        tmux.as_deref(),
        term_program.as_deref(),
        iterm_session_id.as_deref(),
        pane_backend_type,
    )
}

/// `AgentTool`'s teammate branch (`AgentTool.tsx:284-316`), start to finish.
///
/// This is `spawnTeammate(config, context)` reachable from the tool: the backend,
/// store, clock and colour pool all arrive through `context`, so nothing here
/// touches a real terminal. The dispatcher it delegates to is [`handle_spawn`],
/// which keeps the `isInProcessEnabled` → pane-preflight → split/separate order.
///
/// Errors are legacy's own strings ([`SpawnError`]); the caller reports them as
/// the tool result, exactly as legacy's `throw` becomes one.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn spawn_teammate_for_agent_tool(
    request: &AgentTeammateSpawnRequest,
    context: &SpawnContext,
    state: &TeamContextState,
    availability: &BackendAvailability,
) -> Result<AgentTeammateSpawn, SpawnError> {
    // `AgentTool.tsx:262` again, in case the caller skipped it. The message is
    // the same literal, from one place.
    if !request.swarms_enabled {
        return Err(SpawnError(TEAMS_NOT_AVAILABLE.to_owned()));
    }
    // See [`INVALID_TEAMMATE_NAME`]. Checked before any I/O so a bad name cannot
    // leave a pane or a team-file member behind.
    if request.name.trim().is_empty() && !request.name.is_empty() {
        return Err(SpawnError(INVALID_TEAMMATE_NAME.to_owned()));
    }
    let input = request.to_spawn_input();
    let outcome = spawn_teammate(&input, context, state, availability)?;
    Ok(AgentTeammateSpawn {
        output: TeammateSpawnedOutput {
            prompt: request.prompt.clone(),
            spawn: outcome.output,
        },
        context: outcome.context,
        runner_config: outcome.runner_config,
        registered_task: outcome.registered_task,
    })
}

/// Where an [`AgentTeammateSpawnRequest`] comes from for the tool, without the
/// tool having to own a [`PaneBackend`], a [`SwarmStore`] or a colour pool.
///
/// This exists so `rust/tools/agent_tool.rs` needs one field and one call to
/// become a real teammate spawn instead of a refusal: the tool layer depends on
/// this trait, and the session layer decides what backs it. Object-safe and
/// `Sync` because a forked tool executor holds it in an `Arc`, the same way
/// [`crate::agents::SubagentRunner`] is held.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait TeammateSpawner: Send + Sync {
    /// `spawnTeammate(config, context)` (`spawnMultiAgent.ts:1088-1093`).
    ///
    /// `state` is `AppState.teamContext` as the caller currently sees it; the
    /// returned [`AgentTeammateSpawn::context`] is what the caller stores back.
    fn spawn(
        &self,
        request: &AgentTeammateSpawnRequest,
        state: &TeamContextState,
    ) -> Result<AgentTeammateSpawn, SpawnError>;

    /// `getResolvedTeammateMode()` for this session, exposed so the tool can
    /// report which mode a spawn used without re-deriving the environment.
    fn resolved_mode(&self) -> &'static str {
        "auto"
    }
}

/// The production [`TeammateSpawner`]: every input a spawn needs, resolved once
/// at session start and held.
///
/// Not wired by this lane — the orchestrator owns the startup call — but it is
/// the value the mount passes to
/// `LocalTools::set_teammate_spawner`. Nothing in it launches a terminal: the
/// backend is whatever the session detected, and with no ported pane backend
/// that is [`UnavailablePaneBackend`], on which auto mode falls back to
/// in-process exactly as legacy's `detectAndGetBackend()` miss does.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SessionTeammateSpawner {
    pub store: SwarmStore,
    pub backend: Arc<dyn PaneBackend>,
    pub session_id: String,
    pub cwd: String,
    pub leader_model: Option<String>,
    pub teammate_default_model: super::teammate::TeammateDefaultModel,
    pub inheritance: SpawnInheritance,
    /// `getTeammateModeFromSnapshot()`.
    pub teammate_mode: String,
    /// `getIsNonInteractiveSession()`.
    pub is_non_interactive: bool,
    /// `isInsideTmuxSync()` — `detection.ts:36-38`, i.e. `!!ORIGINAL_USER_TMUX`.
    ///
    /// Stored rather than probed per spawn so a session pins the fact once, and
    /// so a test can state it instead of inheriting the host's `$TMUX`.
    pub inside_tmux: bool,
    /// `isInITerm2()` — `detection.ts:90-104`.
    pub in_iterm2: bool,
    /// `detectAndGetBackend()`'s backend type, `None` when it finds none.
    pub pane_backend_type: Option<String>,
}

impl SessionTeammateSpawner {
    /// The [`SpawnContext`] a spawn is run against. Built per call rather than
    /// stored: `SpawnContext` is pure input (see [`SpawnContext::clone_stateless`]),
    /// so a fresh one costs nothing and cannot be mutated by a caller. The colour
    /// pool is the process-global one on purpose — legacy keeps
    /// `teammateColorAssignments` at module scope, and two spawns from one
    /// session must keep drawing different colours.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn spawn_context(&self) -> SpawnContext {
        SpawnContext {
            store: self.store.clone(),
            backend: Arc::clone(&self.backend),
            session_id: self.session_id.clone(),
            cwd: self.cwd.clone(),
            leader_model: self.leader_model.clone(),
            teammate_default_model: self.teammate_default_model.clone(),
            inheritance: SpawnInheritance {
                teammate_mode: Some(self.teammate_mode.clone()),
                ..self.inheritance.clone()
            },
            agent_tools: None,
            colors: crate::swarm::teammate::ColorPool::global(),
            clock: super::state::wall_clock(),
        }
    }

    /// [`availability_from_facts`] over this session's pinned facts.
    ///
    /// Deliberately not [`availability_from_env`]: a spawn's mode decision must
    /// be a property of the session (which captured `TMUX` once at startup,
    /// `detection.ts:36-38`), not of whatever environment the current thread
    /// inherits.
    pub fn availability(&self) -> BackendAvailability {
        availability_from_facts(
            Some(self.teammate_mode.as_str()),
            self.is_non_interactive,
            self.inside_tmux.then_some("tmux"),
            self.in_iterm2.then_some("iTerm.app"),
            None,
            self.pane_backend_type.as_deref(),
        )
    }
}

impl TeammateSpawner for SessionTeammateSpawner {
    fn spawn(
        &self,
        request: &AgentTeammateSpawnRequest,
        state: &TeamContextState,
    ) -> Result<AgentTeammateSpawn, SpawnError> {
        spawn_teammate_for_agent_tool(request, &self.spawn_context(), state, &self.availability())
    }

    fn resolved_mode(&self) -> &'static str {
        get_resolved_teammate_mode(&self.availability())
    }
}

/// `Arc<dyn TeammateSpawner>` in a newtype that keeps the derives on the
/// structs it is embedded in working.
///
/// `rust/tools/agent_tool.rs` stores this in `AgentRunContext`, which derives
/// `Clone, Debug, Default, PartialEq, Eq` — and `Arc<dyn Trait>` has none of
/// those. Rather than weaken those derives (they are what lets the tool's tests
/// compare contexts), the wrapper supplies them: `Debug` names the pointer so a
/// failing assertion is still readable, and equality is pointer identity, which
/// is the only meaningful comparison for an installed service.
#[derive(Clone, Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SpawnerHandle(Option<Arc<dyn TeammateSpawner>>);

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SpawnerHandle {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(spawner: Arc<dyn TeammateSpawner>) -> Self {
        Self(Some(spawner))
    }

    /// `None` — no spawner installed, so a teammate spawn must refuse rather
    /// than report a run that never happened.
    pub fn none() -> Self {
        Self(None)
    }

    pub fn get(&self) -> Option<&dyn TeammateSpawner> {
        self.0.as_deref()
    }

    pub fn is_installed(&self) -> bool {
        self.0.is_some()
    }
}

impl std::fmt::Debug for SpawnerHandle {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            Some(spawner) => write!(
                out,
                "SpawnerHandle({:p}, mode={})",
                Arc::as_ptr(spawner) as *const (),
                spawner.resolved_mode()
            ),
            None => out.write_str("SpawnerHandle(none)"),
        }
    }
}

impl PartialEq for SpawnerHandle {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (None, None) => true,
            (Some(left), Some(right)) => Arc::ptr_eq(left, right),
            _ => false,
        }
    }
}

impl Eq for SpawnerHandle {}

/// The [`PaneBackend`] a session holds when this build has no tmux / iTerm2
/// implementation ported (`src/utils/swarm/backends/`, see the module note).
///
/// Every pane operation fails with the reason it was constructed with, and
/// `has_session` fails rather than reporting "no such session" — a `false` there
/// would let `ensure_session` proceed to `new_session` and turn a missing
/// backend into a confusing creation error. The in-process path never calls any
/// of these, so a session can hold this value and still spawn teammates: that is
/// exactly what legacy's auto mode does when `detectAndGetBackend()` finds
/// nothing.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct UnavailablePaneBackend {
    reason: String,
}

impl UnavailablePaneBackend {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl PaneBackend for UnavailablePaneBackend {
    fn backend_type(&self) -> String {
        // The member record still needs a value; "tmux" is what legacy writes
        // when no concrete backend was detected, and no pane ever exists here so
        // nothing can act on it.
        "tmux".to_owned()
    }

    fn is_inside_tmux(&self) -> bool {
        false
    }

    fn create_teammate_pane_in_swarm_view(
        &self,
        _name: &str,
        _color: &str,
    ) -> Result<CreatePaneResult> {
        anyhow::bail!("{}", self.reason)
    }

    fn send_command_to_pane(
        &self,
        _pane_id: &str,
        _command: &str,
        _use_swarm_socket: bool,
    ) -> Result<()> {
        anyhow::bail!("{}", self.reason)
    }

    fn enable_pane_border_status(
        &self,
        _window_target: Option<&str>,
        _use_swarm_socket: bool,
    ) -> Result<()> {
        anyhow::bail!("{}", self.reason)
    }

    fn kill_pane(&self, _pane_id: &str, _use_external_session: bool) -> bool {
        // Nothing was created, so nothing is killed. `false` is the honest
        // answer and is what the caller's cleanup path treats as "already gone".
        false
    }

    fn has_session(&self, _session_name: &str) -> Result<bool> {
        anyhow::bail!("{}", self.reason)
    }

    fn new_session(&self, _session_name: &str) -> Result<std::result::Result<(), String>> {
        anyhow::bail!("{}", self.reason)
    }

    fn new_window(
        &self,
        _session_name: &str,
        _window_name: &str,
    ) -> Result<std::result::Result<String, String>> {
        anyhow::bail!("{}", self.reason)
    }

    fn send_keys(&self, _target: &str, _command: &str) -> Result<std::result::Result<(), String>> {
        anyhow::bail!("{}", self.reason)
    }

    fn calls(&self) -> Vec<RecordedCall> {
        Vec::new()
    }
}

/// The colour the leader assigned a teammate, if any — exposed so the runner can
/// re-read what `assign_teammate_color` chose without re-assigning.
///
/// Reads the **global** pool, i.e. the one `SpawnContext::new` wires up. A caller
/// holding a context whose pool was injected (a test) must use
/// [`SpawnContext::assigned_color`] instead, or it will read a pool the spawn
/// never wrote to.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn teammate_color(teammate_id: &str) -> Option<String> {
    get_assigned_teammate_color(teammate_id)
}

/// `resetBackendDetection()`'s colour half, used by team teardown paths.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn reset_spawn_state() {
    clear_teammate_colors()
}

/// `buildInheritedEnvVars` re-exported where a caller assembling a command
/// needs it, so `shell_quote_arg` does not leak as the only way to reach it.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn inherited_env_vars() -> String {
    super::teammate::build_inherited_env_vars()
}

/// The identity-args builder, public for the orchestrator's own spawn wiring.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn identity_args(
    teammate_id: &str,
    name: &str,
    team_name: &str,
    color: &str,
    parent_session_id: &str,
    plan_mode_required: bool,
    agent_type: Option<&str>,
) -> String {
    build_teammate_identity_args(
        teammate_id,
        name,
        team_name,
        color,
        parent_session_id,
        plan_mode_required,
        agent_type,
    )
}

/// `quote([value])`, re-exported for command assembly at the call site.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn quote_arg(value: &str) -> String {
    shell_quote_arg(value)
}

/// Kept for the `Arc` in the struct fields above; also used by the runner.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub type SharedBackend = Arc<Mutex<dyn PaneBackend>>;




























































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































 
