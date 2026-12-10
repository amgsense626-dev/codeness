//! Agent lifecycle management system
//!
//! Provides state machine, transition management, and lifecycle event tracking
//! for agent execution. Ensures proper cleanup and state consistency.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context, Result, bail};

/// Lifecycle state of an agent during execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AgentLifecycleState {
    /// Definition loaded, not yet started
    Created,
    /// Initialization in progress
    Starting,
    /// Active execution
    Running,
    /// Suspended, can resume
    Paused,
    /// Blocked waiting for user/external input
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    WaitingForInput,
    /// Shutdown initiated
    Stopping,
    /// Clean termination
    Stopped,
    /// Error termination
    Failed,
    /// User-requested cancellation
    Cancelled,
}

impl AgentLifecycleState {
    /// Whether this is a terminal state
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Stopped | Self::Failed | Self::Cancelled)
    }

    /// Whether this is an active state
    pub fn is_active(self) -> bool {
        matches!(self, Self::Running | Self::WaitingForInput)
    }

    /// Whether the agent can be resumed from this state
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn is_resumable(self) -> bool {
        matches!(self, Self::Paused | Self::WaitingForInput)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::WaitingForInput => "waiting_for_input",
            Self::Stopping => "stopping",
            Self::Stopped => "stopped",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Lifecycle event record
#[derive(Clone, Debug)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct LifecycleEvent {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub agent_id: String,
    pub timestamp: Instant,
    pub from_state: Option<AgentLifecycleState>,
    pub to_state: AgentLifecycleState,
    pub metadata: BTreeMap<String, String>,
}

/// Token required to resume a paused agent
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PauseToken {
    agent_id: String,
    paused_at: Instant,
    state_before_pause: AgentLifecycleState,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl PauseToken {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn new(agent_id: String, state: AgentLifecycleState) -> Self {
        Self {
            agent_id,
            paused_at: Instant::now(),
            state_before_pause: state,
        }
    }

    pub fn agent_id(&self) -> &str {
        &self.agent_id
    }

    pub fn paused_duration(&self) -> std::time::Duration {
        self.paused_at.elapsed()
    }
}

/// Cleanup handler called during state transitions
pub trait CleanupHandler: Send + Sync {
    fn cleanup(&self, agent_id: &str, final_state: AgentLifecycleState) -> Result<()>;
    fn name(&self) -> &str;
}

/// Tracks lifecycle state and history for a single agent
pub struct AgentLifecycle {
    agent_id: String,
    state: AgentLifecycleState,
    state_history: Vec<(AgentLifecycleState, Instant)>,
    pause_token: Option<PauseToken>,
    cleanup_handlers: Vec<Box<dyn CleanupHandler>>,
    cleanup_completed: Vec<bool>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl AgentLifecycle {
    pub fn new(agent_id: String) -> Self {
        let now = Instant::now();
        Self {
            agent_id: agent_id.clone(),
            state: AgentLifecycleState::Created,
            state_history: vec![(AgentLifecycleState::Created, now)],
            pause_token: None,
            cleanup_handlers: Vec::new(),
            cleanup_completed: Vec::new(),
        }
    }

    pub fn state(&self) -> AgentLifecycleState {
        self.state
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn agent_id(&self) -> &str {
        &self.agent_id
    }

    /// Total time since creation
    pub fn uptime(&self) -> std::time::Duration {
        self.state_history
            .first()
            .map(|(_, timestamp)| timestamp.elapsed())
            .unwrap_or_default()
    }

    /// Time in current state
    pub fn time_in_state(&self) -> std::time::Duration {
        self.state_history
            .last()
            .map(|(_, timestamp)| timestamp.elapsed())
            .unwrap_or_default()
    }

    /// Whether transition is valid
    fn can_transition(&self, to: AgentLifecycleState) -> bool {
        use AgentLifecycleState::*;

        match (self.state, to) {
            // Can't transition to same state
            (a, b) if a == b => false,

            // Terminal states can't transition
            (Failed, _) | (Stopped, _) | (Cancelled, _) => false,

            // Cancellation and startup failure are terminal outcomes even if a
            // worker never reached Running.
            (Created, Starting)
            | (Created, Stopping)
            | (Created, Failed)
            | (Created, Cancelled) => true,

            // Startup may finish, be interrupted, or fail.
            (Starting, Running)
            | (Starting, Stopping)
            | (Starting, Failed)
            | (Starting, Cancelled) => true,

            // Running -> anything except Created/Starting
            (Running, Paused)
            | (Running, WaitingForInput)
            | (Running, Stopping)
            | (Running, Failed)
            | (Running, Cancelled) => true,

            // Paused -> Running, Stopping, Failed, Cancelled
            (Paused, Running) | (Paused, Stopping) | (Paused, Failed) | (Paused, Cancelled) => true,

            // WaitingForInput -> Running, Stopping, Failed, Cancelled
            (WaitingForInput, Running)
            | (WaitingForInput, Stopping)
            | (WaitingForInput, Failed)
            | (WaitingForInput, Cancelled) => true,

            // Cleanup can finish normally or report a failure/cancellation
            // without pretending the run is still active.
            (Stopping, Stopped) | (Stopping, Failed) | (Stopping, Cancelled) => true,

            _ => false,
        }
    }

    /// Transition to new state
    pub fn transition(&mut self, to: AgentLifecycleState) -> Result<LifecycleEvent> {
        if !self.can_transition(to) {
            bail!(
                "Invalid state transition for agent {}: {} -> {}",
                self.agent_id,
                self.state.as_str(),
                to.as_str()
            );
        }

        let from = self.state;
        self.state = to;
        let now = Instant::now();
        self.state_history.push((to, now));

        // Clear pause token if transitioning away from paused
        if from == AgentLifecycleState::Paused && to != AgentLifecycleState::Paused {
            self.pause_token = None;
        }

        Ok(LifecycleEvent {
            agent_id: self.agent_id.clone(),
            timestamp: now,
            from_state: Some(from),
            to_state: to,
            metadata: BTreeMap::new(),
        })
    }

    /// Pause the agent, returning a token required to resume
    pub fn pause(&mut self) -> Result<PauseToken> {
        if self.state != AgentLifecycleState::Running {
            bail!(
                "Cannot pause agent {} in state {}",
                self.agent_id,
                self.state.as_str()
            );
        }

        let token = PauseToken::new(self.agent_id.clone(), self.state);
        self.transition(AgentLifecycleState::Paused)?;
        self.pause_token = Some(token.clone());
        Ok(token)
    }

    /// Resume from paused state using token
    pub fn resume(&mut self, token: &PauseToken) -> Result<()> {
        if self.state != AgentLifecycleState::Paused {
            bail!(
                "Cannot resume agent {} in state {}",
                self.agent_id,
                self.state.as_str()
            );
        }

        if let Some(stored_token) = &self.pause_token {
            if stored_token != token {
                bail!("Invalid pause token for agent {}", self.agent_id);
            }
        } else {
            bail!("No pause token stored for agent {}", self.agent_id);
        }

        self.transition(AgentLifecycleState::Running)?;
        Ok(())
    }

    /// Register cleanup handler
    pub fn register_cleanup(&mut self, handler: Box<dyn CleanupHandler>) {
        self.cleanup_handlers.push(handler);
        self.cleanup_completed.push(false);
    }

    /// Execute every cleanup handler that has not already succeeded.
    ///
    /// A failing handler must not prevent later resources from being released.
    /// Successful handlers are marked complete so a retry after a partial
    /// failure only runs the remaining work.
    pub fn cleanup(&mut self) -> Result<()> {
        let mut failures = Vec::new();
        for (index, handler) in self.cleanup_handlers.iter().enumerate() {
            if self.cleanup_completed[index] {
                continue;
            }
            match handler.cleanup(&self.agent_id, self.state) {
                Ok(()) => self.cleanup_completed[index] = true,
                Err(error) => failures.push(format!(
                    "Cleanup handler '{}' failed: {error:#}",
                    handler.name()
                )),
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            bail!("{}", failures.join("; "))
        }
    }

    /// Get state history
    pub fn history(&self) -> &[(AgentLifecycleState, Instant)] {
        &self.state_history
    }
}

/// Manages lifecycle for all agents in the system
pub struct AgentLifecycleManager {
    agents: BTreeMap<String, AgentLifecycle>,
    /// Ring of recent events, oldest first. A `VecDeque` because this log is
    /// kept at exactly [`Self::max_event_log_size`] entries for the whole
    /// process lifetime: with a `Vec`, every `push` past the cap shifted the
    /// entire tail down one slot (`drain(0..excess)`), so appending N events cost
    /// O(N × cap) memmoves — quadratic in a long session with many agents.
    event_log: VecDeque<LifecycleEvent>,
    max_event_log_size: usize,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl AgentLifecycleManager {
    pub fn new() -> Self {
        Self {
            agents: BTreeMap::new(),
            event_log: VecDeque::new(),
            max_event_log_size: 10_000,
        }
    }

    /// Create new agent lifecycle
    pub fn create_agent(&mut self, agent_id: String) -> Result<()> {
        if self.agents.contains_key(&agent_id) {
            bail!("Agent {} already exists in lifecycle manager", agent_id);
        }

        let lifecycle = AgentLifecycle::new(agent_id.clone());
        let event = LifecycleEvent {
            agent_id: agent_id.clone(),
            timestamp: Instant::now(),
            from_state: None,
            to_state: AgentLifecycleState::Created,
            metadata: BTreeMap::new(),
        };

        self.agents.insert(agent_id, lifecycle);
        self.log_event(event);
        Ok(())
    }

    /// Transition agent to new state
    pub fn transition(&mut self, agent_id: &str, to: AgentLifecycleState) -> Result<()> {
        let (mut event, cleanup_result) = {
            let lifecycle = self
                .agents
                .get_mut(agent_id)
                .with_context(|| format!("Agent {} not found in lifecycle manager", agent_id))?;
            let event = lifecycle.transition(to)?;
            let cleanup_result = if to.is_terminal() {
                lifecycle.cleanup()
            } else {
                Ok(())
            };
            (event, cleanup_result)
        };
        if let Err(error) = &cleanup_result {
            event
                .metadata
                .insert("cleanup_error".to_owned(), format!("{error:#}"));
        }
        self.log_event(event);
        cleanup_result
    }

    /// Pause agent execution
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn pause_agent(&mut self, agent_id: &str) -> Result<PauseToken> {
        let lifecycle = self
            .agents
            .get_mut(agent_id)
            .with_context(|| format!("Agent {} not found", agent_id))?;

        let token = lifecycle.pause()?;

        self.log_event(LifecycleEvent {
            agent_id: agent_id.to_string(),
            timestamp: Instant::now(),
            from_state: Some(AgentLifecycleState::Running),
            to_state: AgentLifecycleState::Paused,
            metadata: BTreeMap::new(),
        });

        Ok(token)
    }

    /// Resume paused agent
    pub fn resume_agent(&mut self, agent_id: &str, token: PauseToken) -> Result<()> {
        let lifecycle = self
            .agents
            .get_mut(agent_id)
            .with_context(|| format!("Agent {} not found", agent_id))?;

        lifecycle.resume(&token)?;

        self.log_event(LifecycleEvent {
            agent_id: agent_id.to_string(),
            timestamp: Instant::now(),
            from_state: Some(AgentLifecycleState::Paused),
            to_state: AgentLifecycleState::Running,
            metadata: BTreeMap::new(),
        });

        Ok(())
    }

    /// Register cleanup handler for agent
    pub fn register_cleanup(
        &mut self,
        agent_id: &str,
        handler: Box<dyn CleanupHandler>,
    ) -> Result<()> {
        let lifecycle = self
            .agents
            .get_mut(agent_id)
            .with_context(|| format!("Agent {} not found", agent_id))?;

        lifecycle.register_cleanup(handler);
        Ok(())
    }

    /// Get current state
    pub fn get_state(&self, agent_id: &str) -> Option<AgentLifecycleState> {
        self.agents.get(agent_id).map(|l| l.state())
    }

    /// Get agent uptime
    pub fn get_uptime(&self, agent_id: &str) -> Option<std::time::Duration> {
        self.agents.get(agent_id).map(|l| l.uptime())
    }

    /// Get time in current state
    pub fn get_time_in_state(&self, agent_id: &str) -> Option<std::time::Duration> {
        self.agents.get(agent_id).map(|l| l.time_in_state())
    }

    /// Get all agents in a specific state
    pub fn agents_in_state(&self, state: AgentLifecycleState) -> Vec<&str> {
        self.agents
            .iter()
            .filter(|(_, lifecycle)| lifecycle.state() == state)
            .map(|(id, _)| id.as_str())
            .collect()
    }

    /// Get agent lifecycle
    pub fn get_lifecycle(&self, agent_id: &str) -> Option<&AgentLifecycle> {
        self.agents.get(agent_id)
    }

    /// Remove agent from manager (after terminal state)
    pub fn remove_agent(&mut self, agent_id: &str) -> Result<AgentLifecycle> {
        let lifecycle = self
            .agents
            .get(agent_id)
            .with_context(|| format!("Agent {} not found", agent_id))?;

        if !lifecycle.state().is_terminal() {
            bail!(
                "Cannot remove agent {} in non-terminal state {}",
                agent_id,
                lifecycle.state().as_str()
            );
        }

        self.agents
            .remove(agent_id)
            .with_context(|| format!("Agent {} disappeared during removal", agent_id))
    }

    /// Log lifecycle event
    fn log_event(&mut self, event: LifecycleEvent) {
        self.event_log.push_back(event);

        // Trim event log if too large. `pop_front` on the ring is O(1); the
        // previous `Vec::drain(0..excess)` moved every retained event.
        while self.event_log.len() > self.max_event_log_size {
            self.event_log.pop_front();
        }
    }

    /// Get recent events for agent
    pub fn get_events(&self, agent_id: &str, limit: usize) -> Vec<&LifecycleEvent> {
        self.event_log
            .iter()
            .rev()
            .filter(|e| e.agent_id == agent_id)
            .take(limit)
            .collect()
    }

    /// Get all recent events
    pub fn get_all_events(&self, limit: usize) -> Vec<&LifecycleEvent> {
        self.event_log.iter().rev().take(limit).collect()
    }

    /// Count agents by state
    pub fn count_by_state(&self) -> BTreeMap<AgentLifecycleState, usize> {
        let mut counts = BTreeMap::new();
        for lifecycle in self.agents.values() {
            *counts.entry(lifecycle.state()).or_insert(0) += 1;
        }
        counts
    }

    /// Total active agents
    pub fn active_count(&self) -> usize {
        self.agents
            .values()
            .filter(|l| l.state().is_active())
            .count()
    }
}

impl Default for AgentLifecycleManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Thread-safe lifecycle manager
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub type SharedLifecycleManager = Arc<Mutex<AgentLifecycleManager>>;

/// Create a shared lifecycle manager
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn create_shared_manager() -> SharedLifecycleManager {
    Arc::new(Mutex::new(AgentLifecycleManager::new()))
}
































































































































































 
