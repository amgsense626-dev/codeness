//! Agent metrics collection and analysis system
//!
//! Tracks execution metrics, performance indicators, and health signals
//! for monitoring and diagnostics during and after agent runs.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

const MAX_TOOL_ERROR_MESSAGES: usize = 20;

/// Metrics for a single tool execution
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolCallMetrics {
    pub tool_name: String,
    pub call_count: u32,
    pub success_count: u32,
    pub failure_count: u32,
    pub total_duration: Duration,
    pub min_duration: Option<Duration>,
    pub max_duration: Option<Duration>,
    pub avg_duration: Duration,
    pub error_messages: Vec<String>,
}

impl ToolCallMetrics {
    pub fn new(tool_name: String) -> Self {
        Self {
            tool_name,
            call_count: 0,
            success_count: 0,
            failure_count: 0,
            total_duration: Duration::ZERO,
            min_duration: None,
            max_duration: None,
            avg_duration: Duration::ZERO,
            error_messages: Vec::new(),
        }
    }

    pub fn record_call(&mut self, success: bool, duration: Duration, error: Option<String>) {
        self.call_count = self.call_count.saturating_add(1);

        if success {
            self.success_count = self.success_count.saturating_add(1);
        } else {
            self.failure_count = self.failure_count.saturating_add(1);
            if let Some(err) = error {
                // `>=`, not `==`: a record restored from a corrupt/hand-built
                // state can already be past the cap, and `==` would then push
                // forever.
                if self.error_messages.len() >= MAX_TOOL_ERROR_MESSAGES {
                    // Trim back to the cap even if the record was restored
                    // already over it, then append the new message below.
                    let excess = self.error_messages.len() + 1 - MAX_TOOL_ERROR_MESSAGES;
                    self.error_messages.drain(0..excess);
                }
                self.error_messages.push(err);
            }
        }

        self.total_duration = self.total_duration.saturating_add(duration);
        self.min_duration = Some(match self.min_duration {
            None => duration,
            Some(d) => d.min(duration),
        });
        self.max_duration = Some(match self.max_duration {
            None => duration,
            Some(d) => d.max(duration),
        });

        if self.call_count > 0 {
            self.avg_duration = self.total_duration / self.call_count as u32;
        }
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn success_rate(&self) -> f64 {
        if self.call_count == 0 {
            0.0
        } else {
            (self.success_count as f64 / self.call_count as f64) * 100.0
        }
    }
}

/// Record of an error that occurred during execution
#[derive(Clone, Debug, Serialize)]
pub struct ErrorRecord {
    pub turn: u32,
    pub timestamp_unix_ms: u64,
    pub error_type: String,
    pub message: String,
    pub recovery_attempted: bool,
    pub recovery_succeeded: bool,
    pub context: BTreeMap<String, String>,
}

/// Snapshot of metrics at a point in time
#[derive(Clone, Debug, Serialize)]
pub struct MetricsSnapshot {
    pub agent_id: String,
    pub agent_type: String,
    pub session_id: String,

    // Timing
    #[serde(skip)]
    pub start_time: Instant,
    #[serde(skip)]
    pub end_time: Option<Instant>,
    pub started_at_unix_ms: u64,
    pub ended_at_unix_ms: Option<u64>,
    pub total_duration: Duration,

    // Execution progress
    /// Response-bearing provider requests, including bounded continuations.
    pub total_requests: u32,
    /// Completed logical turns; continuations do not affect success/failure.
    pub total_turns: u32,
    pub successful_turns: u32,
    pub failed_turns: u32,
    pub turn_success_rate: f64,

    // Tool execution
    pub total_tool_calls: u32,
    pub successful_tool_calls: u32,
    pub failed_tool_calls: u32,
    pub tool_success_rate: f64,
    pub tool_metrics: BTreeMap<String, ToolCallMetrics>,

    // Token usage
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub total_tokens: u64,

    // Resource usage
    pub peak_memory_mb: u64,

    // Errors
    pub error_count: u32,
    pub recovery_attempts: u32,
    pub successful_recoveries: u32,
    pub recovery_rate: f64,
    pub recent_errors: Vec<ErrorRecord>,

    // Health indicators
    pub is_running: bool,
    pub has_errors: bool,
    pub has_warnings: bool,
}

impl MetricsSnapshot {
    pub fn new(agent_id: String, agent_type: String, session_id: String) -> Self {
        Self {
            agent_id,
            agent_type,
            session_id,
            start_time: Instant::now(),
            end_time: None,
            started_at_unix_ms: unix_millis(),
            ended_at_unix_ms: None,
            total_duration: Duration::ZERO,
            total_requests: 0,
            total_turns: 0,
            successful_turns: 0,
            failed_turns: 0,
            turn_success_rate: 0.0,
            total_tool_calls: 0,
            successful_tool_calls: 0,
            failed_tool_calls: 0,
            tool_success_rate: 0.0,
            tool_metrics: BTreeMap::new(),
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            total_tokens: 0,
            peak_memory_mb: 0,
            error_count: 0,
            recovery_attempts: 0,
            successful_recoveries: 0,
            recovery_rate: 0.0,
            recent_errors: Vec::new(),
            is_running: true,
            has_errors: false,
            has_warnings: false,
        }
    }
}

/// Main metrics collector
pub struct AgentMetrics {
    snapshot: MetricsSnapshot,
    all_errors: Vec<ErrorRecord>,
    max_error_history: usize,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl AgentMetrics {
    pub fn new(agent_id: String, agent_type: String, session_id: String) -> Self {
        Self {
            snapshot: MetricsSnapshot::new(agent_id, agent_type, session_id),
            all_errors: Vec::new(),
            max_error_history: 1000,
        }
    }

    /// Record a completed turn
    pub fn record_turn(&mut self, success: bool, tokens_in: u64, tokens_out: u64) {
        self.snapshot.total_turns = self.snapshot.total_turns.saturating_add(1);

        if success {
            self.snapshot.successful_turns = self.snapshot.successful_turns.saturating_add(1);
        } else {
            self.snapshot.failed_turns = self.snapshot.failed_turns.saturating_add(1);
            self.snapshot.has_errors = true;
        }

        self.record_request(tokens_in, tokens_out);

        // Update success rate
        self.snapshot.turn_success_rate = if self.snapshot.total_turns > 0 {
            (self.snapshot.successful_turns as f64 / self.snapshot.total_turns as f64) * 100.0
        } else {
            0.0
        };
    }

    /// Record a response's cost without classifying a logical turn as failed
    /// merely because the model needs a bounded continuation.
    pub fn record_request(&mut self, tokens_in: u64, tokens_out: u64) {
        self.snapshot.total_requests = self.snapshot.total_requests.saturating_add(1);
        // Token counts come from provider usage and are summed for the whole
        // run; saturate instead of panicking on overflow (u64::MAX is reachable
        // in a debug build only in theory, but a corrupt resume seed can supply
        // a huge value).
        self.snapshot.input_tokens = self.snapshot.input_tokens.saturating_add(tokens_in);
        self.snapshot.output_tokens = self.snapshot.output_tokens.saturating_add(tokens_out);
        self.snapshot.total_tokens = self
            .snapshot
            .input_tokens
            .saturating_add(self.snapshot.output_tokens);
    }

    /// Record a tool call
    pub fn record_tool_call(
        &mut self,
        tool_name: &str,
        success: bool,
        duration: Duration,
        error: Option<String>,
    ) {
        self.snapshot.total_tool_calls = self.snapshot.total_tool_calls.saturating_add(1);

        if success {
            self.snapshot.successful_tool_calls =
                self.snapshot.successful_tool_calls.saturating_add(1);
        } else {
            self.snapshot.failed_tool_calls = self.snapshot.failed_tool_calls.saturating_add(1);
            self.snapshot.has_errors = true;
        }

        // Update tool metrics
        let metrics = self
            .snapshot
            .tool_metrics
            .entry(tool_name.to_string())
            .or_insert_with(|| ToolCallMetrics::new(tool_name.to_string()));

        metrics.record_call(success, duration, error);

        // Update tool success rate
        self.snapshot.tool_success_rate = if self.snapshot.total_tool_calls > 0 {
            (self.snapshot.successful_tool_calls as f64 / self.snapshot.total_tool_calls as f64)
                * 100.0
        } else {
            0.0
        };
    }

    /// Record an error
    pub fn record_error(
        &mut self,
        turn: u32,
        error_type: String,
        message: String,
        context: BTreeMap<String, String>,
    ) {
        self.snapshot.error_count = self.snapshot.error_count.saturating_add(1);
        self.snapshot.has_errors = true;

        let record = ErrorRecord {
            turn,
            timestamp_unix_ms: unix_millis(),
            error_type,
            message,
            recovery_attempted: false,
            recovery_succeeded: false,
            context,
        };

        self.all_errors.push(record.clone());

        // Trim error history if needed
        if self.all_errors.len() > self.max_error_history {
            let excess = self.all_errors.len() - self.max_error_history;
            self.all_errors.drain(0..excess);
        }

        // Update recent errors in snapshot
        self.snapshot.recent_errors = self.all_errors.iter().rev().take(10).cloned().collect();
        self.snapshot.recent_errors.reverse(); // Restore chronological order
    }

    /// Record recovery attempt
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn record_recovery_attempt(&mut self, success: bool) {
        self.snapshot.recovery_attempts = self.snapshot.recovery_attempts.saturating_add(1);

        if success {
            self.snapshot.successful_recoveries =
                self.snapshot.successful_recoveries.saturating_add(1);
        }

        // Update recovery rate
        self.snapshot.recovery_rate = if self.snapshot.recovery_attempts > 0 {
            (self.snapshot.successful_recoveries as f64 / self.snapshot.recovery_attempts as f64)
                * 100.0
        } else {
            0.0
        };
    }

    /// Mark execution as complete
    pub fn mark_complete(&mut self) {
        if !self.snapshot.is_running {
            return;
        }
        self.snapshot.end_time = Some(Instant::now());
        self.snapshot.ended_at_unix_ms = Some(unix_millis());
        self.snapshot.total_duration = self.snapshot.start_time.elapsed();
        self.snapshot.is_running = false;
    }

    /// Update memory usage
    pub fn update_memory(&mut self, memory_mb: u64) {
        self.snapshot.peak_memory_mb = self.snapshot.peak_memory_mb.max(memory_mb);
    }

    /// Update cached tokens
    pub fn update_cached_tokens(&mut self, cached: u64) {
        self.snapshot.cached_tokens = cached;
    }

    /// Get current snapshot
    pub fn snapshot(&self) -> MetricsSnapshot {
        self.snapshot.clone()
    }

    /// Get overall success rate
    pub fn overall_success_rate(&self) -> f64 {
        let total = self.snapshot.total_turns + self.snapshot.total_tool_calls;
        if total == 0 {
            0.0
        } else {
            let successful = self.snapshot.successful_turns + self.snapshot.successful_tool_calls;
            (successful as f64 / total as f64) * 100.0
        }
    }

    /// Get efficiency score (0-100)
    pub fn efficiency_score(&self) -> u32 {
        let success = self.overall_success_rate() as u32;
        let recovery = if self.snapshot.recovery_attempts == 0 {
            100
        } else {
            self.snapshot.recovery_rate as u32
        };
        let error_impact = if self.snapshot.error_count > 0 {
            100 - (self.snapshot.error_count.min(100) as u32)
        } else {
            100
        };

        ((success as u32 + recovery as u32 + error_impact as u32) / 3).min(100)
    }

    /// Get detailed report
    pub fn detailed_report(&self) -> String {
        format!(
            "Agent Metrics Report: {}\n\
             =====================\n\
             \n\
             Execution Summary:\n\
               Duration: {:?}\n\
               Status: {}\n\
             \n\
             Turn Metrics:\n\
               Total: {}\n\
               Successful: {} ({:.1}%)\n\
               Failed: {}\n\
             \n\
             Tool Execution:\n\
               Total Calls: {}\n\
               Successful: {} ({:.1}%)\n\
               Failed: {}\n\
             \n\
             Token Usage:\n\
               Input: {}\n\
               Output: {}\n\
               Cached: {}\n\
               Total: {}\n\
             \n\
             Resource Usage:\n\
               Peak Memory: {}MB\n\
             \n\
             Error Recovery:\n\
               Errors: {}\n\
               Recovery Attempts: {}\n\
               Successful Recoveries: {} ({:.1}%)\n\
             \n\
             Overall Efficiency Score: {}/100",
            self.snapshot.agent_id,
            self.snapshot.total_duration,
            if self.snapshot.is_running {
                "Running"
            } else {
                "Complete"
            },
            self.snapshot.total_turns,
            self.snapshot.successful_turns,
            self.snapshot.turn_success_rate,
            self.snapshot.failed_turns,
            self.snapshot.total_tool_calls,
            self.snapshot.successful_tool_calls,
            self.snapshot.tool_success_rate,
            self.snapshot.failed_tool_calls,
            self.snapshot.input_tokens,
            self.snapshot.output_tokens,
            self.snapshot.cached_tokens,
            self.snapshot.total_tokens,
            self.snapshot.peak_memory_mb,
            self.snapshot.error_count,
            self.snapshot.recovery_attempts,
            self.snapshot.successful_recoveries,
            self.snapshot.recovery_rate,
            self.efficiency_score()
        )
    }

    /// Export as JSON
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(&self.snapshot)
    }
}

/// Per-agent metrics tracker for the system
pub struct MetricsCollector {
    agents: BTreeMap<String, Arc<std::sync::Mutex<AgentMetrics>>>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl MetricsCollector {
    pub fn new() -> Self {
        Self {
            agents: BTreeMap::new(),
        }
    }

    /// Start tracking an agent
    pub fn start_agent(
        &mut self,
        agent_id: String,
        agent_type: String,
        session_id: String,
    ) -> Result<Arc<std::sync::Mutex<AgentMetrics>>, String> {
        if self.agents.contains_key(&agent_id) {
            return Err(format!("agent metrics already exist for {agent_id}"));
        }
        let metrics = Arc::new(std::sync::Mutex::new(AgentMetrics::new(
            agent_id.clone(),
            agent_type,
            session_id,
        )));

        self.agents.insert(agent_id, Arc::clone(&metrics));
        Ok(metrics)
    }

    /// Get metrics for agent
    pub fn get_metrics(&self, agent_id: &str) -> Option<Arc<std::sync::Mutex<AgentMetrics>>> {
        self.agents.get(agent_id).cloned()
    }

    /// Remove agent (after completion)
    pub fn remove_agent(&mut self, agent_id: &str) -> Option<Arc<std::sync::Mutex<AgentMetrics>>> {
        self.agents.remove(agent_id)
    }

    /// Get all active agents
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn active_agents(&self) -> Vec<String> {
        self.agents.keys().cloned().collect()
    }

    /// Get summary of all agents
    pub fn summary(&self) -> AgentSystemSummary {
        let mut summary = AgentSystemSummary::default();
        let mut agents_with_operations = 0usize;

        for metrics in self.agents.values() {
            // A poisoned per-agent lock must not make that agent disappear from
            // the system summary (the old `if let Ok` skipped it, so totals
            // silently under-counted while the agent was still running).
            let m = metrics
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            summary.total_agents += 1;
            if m.snapshot.is_running {
                summary.active_agents += 1;
            }
            if m.snapshot.has_errors {
                summary.failed_agents += 1;
            }

            summary.total_tool_calls = summary
                .total_tool_calls
                .saturating_add(m.snapshot.total_tool_calls as u64);
            summary.total_tokens = summary.total_tokens.saturating_add(m.snapshot.total_tokens);
            summary.total_errors = summary
                .total_errors
                .saturating_add(m.snapshot.error_count as u64);

            // Calculate average success rate
            let total_success = m
                .snapshot
                .successful_turns
                .saturating_add(m.snapshot.successful_tool_calls);
            let total_ops = m
                .snapshot
                .total_turns
                .saturating_add(m.snapshot.total_tool_calls);
            if total_ops > 0 {
                agents_with_operations += 1;
                summary.cumulative_success_rate +=
                    (total_success as f64 / total_ops as f64) * 100.0;
            }
        }

        if agents_with_operations > 0 {
            summary.avg_success_rate =
                summary.cumulative_success_rate / agents_with_operations as f64;
        }

        summary
    }
}

impl Default for MetricsCollector {
    fn default() -> Self {
        Self::new()
    }
}

fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// Summary of system-wide agent metrics
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct AgentSystemSummary {
    pub total_agents: usize,
    pub active_agents: usize,
    pub failed_agents: usize,
    pub total_tool_calls: u64,
    pub total_tokens: u64,
    pub total_errors: u64,
    pub avg_success_rate: f64,
    pub cumulative_success_rate: f64,
}

impl AgentSystemSummary {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn system_health_score(&self) -> u32 {
        if self.total_agents == 0 {
            return 100;
        }
        let success = self.avg_success_rate as u32;
        let error_factor = if self.total_errors > 0 {
            100 - (self.total_errors.min(100) as u32)
        } else {
            100
        };

        ((success + error_factor) / 2).min(100)
    }
}





















































































































































































































 
