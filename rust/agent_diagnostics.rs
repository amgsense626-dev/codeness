//! Agent diagnostics and reporting system
//!
//! Provides comprehensive diagnostic reports combining lifecycle state,
//! execution metrics, health status, and actionable recommendations.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::agent_execution::{
    AgentExecutionContext, AgentExecutor, ResourceLimits, limit_reached_many,
};
use crate::agent_health::{CompositeHealthCheck, HealthMonitor, HealthStatus};
use crate::agent_lifecycle::{AgentLifecycleManager, AgentLifecycleState};
use crate::agent_metrics::{AgentSystemSummary, MetricsCollector, MetricsSnapshot};

/// Export format for diagnostics
#[derive(Clone, Copy, Debug)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum ExportFormat {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Json,
    Prometheus,
    Text,
}

/// Complete diagnostic report for an agent
#[derive(Clone, Debug, Serialize)]
pub struct AgentDiagnostics {
    pub agent_id: String,
    pub agent_type: String,
    pub session_id: String,

    // State
    pub lifecycle_state: String,
    pub is_running: bool,
    pub uptime: u64, // seconds

    // Metrics
    pub metrics: MetricsSnapshot,

    // Health
    pub health_score: f64,
    pub health_issues: Vec<HealthIssue>,

    // Resource status
    pub resource_warnings: Vec<String>,
    pub resource_critical: Vec<String>,

    // Recommendations
    pub recommendations: Vec<String>,

    // Timestamp
    pub generated_at_unix_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HealthIssue {
    pub check_name: String,
    pub severity: String,
    pub message: String,
}

impl AgentDiagnostics {
    pub fn new(
        agent_id: String,
        agent_type: String,
        session_id: String,
        lifecycle_state: AgentLifecycleState,
        metrics: MetricsSnapshot,
        health: HealthStatus,
        context: Option<&AgentExecutionContext>,
    ) -> Self {
        let mut diagnostics = Self {
            agent_id: agent_id.clone(),
            agent_type,
            session_id,
            lifecycle_state: lifecycle_state.as_str().to_string(),
            is_running: lifecycle_state.is_active(),
            uptime: if metrics.is_running {
                metrics.start_time.elapsed().as_secs()
            } else {
                metrics.total_duration.as_secs()
            },
            metrics,
            health_score: health.overall_score,
            health_issues: health
                .checks
                .iter()
                .filter(|c| !c.passed)
                .map(|c| HealthIssue {
                    check_name: c.check_name.clone(),
                    severity: c.severity.as_str().to_string(),
                    message: c.message.clone(),
                })
                .collect(),
            resource_warnings: Vec::new(),
            resource_critical: Vec::new(),
            recommendations: Vec::new(),
            generated_at_unix_ms: unix_millis(),
        };

        // Analyze context if available
        if let Some(ctx) = context {
            let mut ctx = ctx.clone();
            if let Ok(limit_check) = ctx.check_limits() {
                for violation in &limit_check.critical_violations {
                    diagnostics.resource_critical.push(violation.message());
                }
                for warning in &limit_check.warnings {
                    // A warning is below the limit; render the "approaching"
                    // text so a diagnostic never reports a healthy run as
                    // "limit exceeded".
                    diagnostics
                        .resource_warnings
                        .push(warning.warning_message());
                }
            }
        }

        // Generate recommendations
        diagnostics.recommendations = diagnostics.generate_recommendations();

        diagnostics
    }

    fn generate_recommendations(&self) -> Vec<String> {
        let mut recs = Vec::new();

        // Health-based recommendations
        if self.health_score < 50.0 {
            recs.push(
                "Agent health is poor. Consider restarting or investigating errors.".to_string(),
            );
        } else if self.health_score < 80.0 {
            recs.push("Agent health is degraded. Monitor closely for further issues.".to_string());
        }

        // Metrics-based recommendations
        if self.metrics.turn_success_rate < 50.0 {
            recs.push(
                "Low turn success rate. Review recent failures and adjust strategy.".to_string(),
            );
        }

        if self.metrics.tool_success_rate < 70.0 {
            recs.push(
                "Tool execution failures are high. Check tool availability and permissions."
                    .to_string(),
            );
        }

        if self.metrics.recovery_rate < 50.0 && self.metrics.recovery_attempts > 0 {
            recs.push("Low recovery success rate. Review error handling strategy.".to_string());
        }

        // Resource-based recommendations
        if !self.resource_critical.is_empty() {
            recs.push(
                "Critical resource limits exceeded. Agent may be stopped automatically."
                    .to_string(),
            );
        } else if !self.resource_warnings.is_empty() {
            recs.push(
                "Approaching resource limits. Consider optimizing or increasing limits."
                    .to_string(),
            );
        }

        // Token usage recommendations
        let token_ratio = if self.metrics.input_tokens > 0 {
            self.metrics.output_tokens as f64 / self.metrics.input_tokens as f64
        } else {
            0.0
        };

        if token_ratio < 0.1 && self.metrics.total_turns > 5 {
            recs.push(
                "Low output/input token ratio. Agent may be over-thinking or stuck.".to_string(),
            );
        }

        // Error recommendations
        if self.metrics.error_count > 10 {
            recs.push(format!(
                "High error count ({}). Review error patterns and root causes.",
                self.metrics.error_count
            ));
        }

        // State-based recommendations
        if self.lifecycle_state == "paused" {
            recs.push("Agent is paused. Resume when ready to continue execution.".to_string());
        }

        if recs.is_empty() {
            recs.push("Agent is operating normally. Continue monitoring.".to_string());
        }

        recs
    }

    pub fn to_text(&self) -> String {
        let mut output = String::new();

        output.push_str(&format!("=== Agent Diagnostics: {} ===\n", self.agent_id));
        output.push_str(&format!("Type: {}\n", self.agent_type));
        output.push_str(&format!("Session: {}\n", self.session_id));
        output.push_str(&format!("State: {}\n", self.lifecycle_state));
        output.push_str(&format!("Uptime: {}s\n\n", self.uptime));

        output.push_str(&format!("Health Score: {:.1}/100\n", self.health_score));
        if !self.health_issues.is_empty() {
            output.push_str("Health Issues:\n");
            for issue in &self.health_issues {
                output.push_str(&format!(
                    "  [{}] {}: {}\n",
                    issue.severity, issue.check_name, issue.message
                ));
            }
            output.push('\n');
        }

        output.push_str("Execution Metrics:\n");
        output.push_str(&format!("  Requests: {}\n", self.metrics.total_requests));
        output.push_str(&format!(
            "  Turns: {} ({:.1}% success)\n",
            self.metrics.total_turns, self.metrics.turn_success_rate
        ));
        output.push_str(&format!(
            "  Tool Calls: {} ({:.1}% success)\n",
            self.metrics.total_tool_calls, self.metrics.tool_success_rate
        ));
        output.push_str(&format!(
            "  Tokens: {} ({}in/{}out)\n",
            self.metrics.total_tokens, self.metrics.input_tokens, self.metrics.output_tokens
        ));
        output.push_str(&format!(
            "  Errors: {} ({}% recovery)\n\n",
            self.metrics.error_count, self.metrics.recovery_rate
        ));

        if !self.resource_critical.is_empty() {
            output.push_str("CRITICAL Resource Issues:\n");
            for issue in &self.resource_critical {
                output.push_str(&format!("  - {}\n", issue));
            }
            output.push('\n');
        }

        if !self.resource_warnings.is_empty() {
            output.push_str("Resource Warnings:\n");
            for warning in &self.resource_warnings {
                output.push_str(&format!("  - {}\n", warning));
            }
            output.push('\n');
        }

        output.push_str("Recommendations:\n");
        for (i, rec) in self.recommendations.iter().enumerate() {
            output.push_str(&format!("  {}. {}\n", i + 1, rec));
        }

        output
    }

    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    pub fn to_prometheus(&self) -> String {
        let mut output = String::new();
        let agent_id = escape_prometheus_label(&self.agent_id);
        let agent_type = escape_prometheus_label(&self.agent_type);

        // Metrics in Prometheus format
        output.push_str(&format!(
            "# HELP agent_health_score Agent health score (0-100)\n\
             # TYPE agent_health_score gauge\n\
             agent_health_score{{agent_id=\"{}\",agent_type=\"{}\"}} {}\n\n",
            agent_id, agent_type, self.health_score
        ));

        output.push_str(&format!(
            "# HELP agent_turns_total Total number of turns\n\
             # TYPE agent_turns_total counter\n\
             agent_turns_total{{agent_id=\"{}\",agent_type=\"{}\"}} {}\n\n",
            agent_id, agent_type, self.metrics.total_turns
        ));

        output.push_str(&format!(
            "# HELP agent_tool_calls_total Total number of tool calls\n\
             # TYPE agent_tool_calls_total counter\n\
             agent_tool_calls_total{{agent_id=\"{}\",agent_type=\"{}\"}} {}\n\n",
            agent_id, agent_type, self.metrics.total_tool_calls
        ));

        output.push_str(&format!(
            "# HELP agent_tokens_total Total tokens used\n\
             # TYPE agent_tokens_total counter\n\
             agent_tokens_total{{agent_id=\"{}\",agent_type=\"{}\",direction=\"input\"}} {}\n\
             agent_tokens_total{{agent_id=\"{}\",agent_type=\"{}\",direction=\"output\"}} {}\n\n",
            agent_id,
            agent_type,
            self.metrics.input_tokens,
            agent_id,
            agent_type,
            self.metrics.output_tokens
        ));

        output.push_str(&format!(
            "# HELP agent_errors_total Total number of errors\n\
             # TYPE agent_errors_total counter\n\
             agent_errors_total{{agent_id=\"{}\",agent_type=\"{}\"}} {}\n\n",
            agent_id, agent_type, self.metrics.error_count
        ));

        output.push_str(&format!(
            "# HELP agent_success_rate Success rate percentage\n\
             # TYPE agent_success_rate gauge\n\
             agent_success_rate{{agent_id=\"{}\",agent_type=\"{}\",metric=\"turns\"}} {}\n\
             agent_success_rate{{agent_id=\"{}\",agent_type=\"{}\",metric=\"tools\"}} {}\n\n",
            agent_id,
            agent_type,
            self.metrics.turn_success_rate,
            agent_id,
            agent_type,
            self.metrics.tool_success_rate
        ));

        output
    }
}

fn escape_prometheus_label(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('"', "\\\"")
}

fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// Diagnostic reporter for the agent system
pub struct DiagnosticReporter {
    // Could hold references to lifecycle manager, metrics collector, etc.
}

impl DiagnosticReporter {
    pub fn new() -> Self {
        Self {}
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn generate_system_summary(&self, summary: &AgentSystemSummary) -> String {
        format!(
            "=== Agent System Summary ===\n\
             Total Agents: {}\n\
             Active: {}\n\
             Failed: {}\n\
             \n\
             Total Tool Calls: {}\n\
             Total Tokens: {}\n\
             Total Errors: {}\n\
             \n\
             Average Success Rate: {:.1}%\n\
             System Health Score: {}/100\n",
            summary.total_agents,
            summary.active_agents,
            summary.failed_agents,
            summary.total_tool_calls,
            summary.total_tokens,
            summary.total_errors,
            summary.avg_success_rate,
            summary.system_health_score()
        )
    }

    pub fn export(
        &self,
        diagnostics: &AgentDiagnostics,
        format: ExportFormat,
    ) -> Result<String, String> {
        match format {
            ExportFormat::Json => diagnostics.to_json().map_err(|e| e.to_string()),
            ExportFormat::Prometheus => Ok(diagnostics.to_prometheus()),
            ExportFormat::Text => Ok(diagnostics.to_text()),
        }
    }
}

impl Default for DiagnosticReporter {
    fn default() -> Self {
        Self::new()
    }
}

/// Terminal outcome used to settle one monitored agent run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentTerminalOutcome {
    Completed,
    Failed,
    Cancelled,
}

/// Result of settling a monitored run.
#[derive(Clone, Debug)]
pub struct AgentFinishReport {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub diagnostics: String,
    pub cleanup_error: Option<String>,
}

/// Shared lifecycle, resource, metrics, health and diagnostics state for the
/// production subagent runner.
///
/// The runner holds one of these for its whole lifetime. Individual calls get an
/// [`AgentRunMonitor`] that settles exactly one agent id and can therefore use a
/// drop guard for panic/early-return cleanup.
pub struct AgentRuntimeMonitor {
    lifecycle: AgentLifecycleManager,
    executor: AgentExecutor,
    metrics: MetricsCollector,
    health: BTreeMap<String, HealthMonitor>,
    diagnostics: BTreeMap<String, String>,
    /// Insertion order for bounded diagnostics retention.
    diagnostics_order: VecDeque<String>,
    resource_limits: ResourceLimits,
}

/// Keep the finished-report cache bounded on long-lived sessions. The live
/// lifecycle/executor/metrics/health entries are released when an agent
/// settles; only this text report survives for `last_diagnostics`.
const MAX_RETAINED_DIAGNOSTICS: usize = 256;

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl AgentRuntimeMonitor {
    pub fn new() -> Self {
        Self {
            lifecycle: AgentLifecycleManager::new(),
            executor: AgentExecutor::new(),
            metrics: MetricsCollector::new(),
            health: BTreeMap::new(),
            diagnostics: BTreeMap::new(),
            diagnostics_order: VecDeque::new(),
            resource_limits: ResourceLimits {
                max_turns: None,
                max_tool_calls: None,
                max_input_tokens: None,
                max_output_tokens: None,
                max_duration: None,
                max_memory_mb: None,
                tool_timeout: ResourceLimits::default().tool_timeout,
            },
        }
    }

    pub fn with_resource_limits(mut self, limits: ResourceLimits) -> Self {
        self.resource_limits = limits;
        self
    }

    pub fn start(
        runtime_handle: &Arc<Mutex<Self>>,
        request: &crate::agents::SubagentRequest,
    ) -> Result<AgentRunMonitor> {
        let agent_id = request.agent_id.clone();
        let mut runtime = runtime_handle
            .lock()
            .map_err(|_| anyhow::anyhow!("agent runtime monitor lock is poisoned"))?;
        let limits = runtime.resource_limits.clone();
        limits.validate()?;
        runtime.lifecycle.create_agent(agent_id.clone())?;
        if let Err(error) = runtime.start_inner(request, &limits) {
            if let Some(state) = runtime.lifecycle.get_state(&agent_id)
                && !state.is_terminal()
            {
                let _ = runtime
                    .lifecycle
                    .transition(&agent_id, AgentLifecycleState::Failed);
            }
            let _ = runtime.executor.remove(&agent_id);
            let _ = runtime.metrics.remove_agent(&agent_id);
            runtime.health.remove(&agent_id);
            // A start that never produced a monitor would otherwise leave a
            // terminal lifecycle entry behind forever, making the id look
            // "already exists" to the next attempt.
            if runtime
                .lifecycle
                .get_state(&agent_id)
                .is_some_and(AgentLifecycleState::is_terminal)
            {
                let _ = runtime.lifecycle.remove_agent(&agent_id);
            }
            return Err(error);
        }
        drop(runtime);
        Ok(AgentRunMonitor {
            runtime: Arc::clone(runtime_handle),
            agent_id,
            settled: Arc::new(AtomicBool::new(false)),
            owns_drop_guard: true,
        })
    }

    fn start_inner(
        &mut self,
        request: &crate::agents::SubagentRequest,
        limits: &ResourceLimits,
    ) -> Result<()> {
        self.lifecycle
            .transition(&request.agent_id, AgentLifecycleState::Starting)?;
        let context = self.executor.start(
            request.agent_id.clone(),
            request.agent_type.clone(),
            request.session_id.clone(),
            limits.clone(),
        )?;
        if let Some(duration) = limits.max_duration {
            context
                .lock()
                .map_err(|_| anyhow::anyhow!("agent execution context lock is poisoned"))?
                .set_timeout(duration);
        }
        self.metrics
            .start_agent(
                request.agent_id.clone(),
                request.agent_type.clone(),
                request.session_id.clone(),
            )
            .map_err(anyhow::Error::msg)?;
        self.health.insert(
            request.agent_id.clone(),
            HealthMonitor::new(CompositeHealthCheck::with_defaults()),
        );
        self.lifecycle
            .transition(&request.agent_id, AgentLifecycleState::Running)?;
        Ok(())
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn last_diagnostics(&self, agent_id: &str) -> Option<&str> {
        self.diagnostics.get(agent_id).map(String::as_str)
    }

    pub fn system_summary(&self) -> String {
        DiagnosticReporter::new().generate_system_summary(&self.metrics.summary())
    }

    /// Store a terminal report with a bounded retention window.
    fn retain_diagnostics(&mut self, agent_id: String, text: String) {
        if self.diagnostics.insert(agent_id.clone(), text).is_none() {
            self.diagnostics_order.push_back(agent_id);
        }
        while self.diagnostics_order.len() > MAX_RETAINED_DIAGNOSTICS {
            if let Some(oldest) = self.diagnostics_order.pop_front() {
                self.diagnostics.remove(&oldest);
            }
        }
    }

    /// Release the live bookkeeping for a settled agent. The id becomes
    /// reusable by an in-process resume; the terminal diagnostics report stays
    /// in [`Self::last_diagnostics`].
    fn release_agent(&mut self, agent_id: &str) {
        self.executor.remove(agent_id);
        self.metrics.remove_agent(agent_id);
        self.health.remove(agent_id);
        if self
            .lifecycle
            .get_state(agent_id)
            .is_some_and(|state| state.is_terminal())
        {
            let _ = self.lifecycle.remove_agent(agent_id);
        }
    }
}

impl Default for AgentRuntimeMonitor {
    fn default() -> Self {
        Self::new()
    }
}

/// One in-flight agent's handle into [`AgentRuntimeMonitor`].
pub struct AgentRunMonitor {
    runtime: Arc<Mutex<AgentRuntimeMonitor>>,
    agent_id: String,
    settled: Arc<AtomicBool>,
    owns_drop_guard: bool,
}

impl Clone for AgentRunMonitor {
    fn clone(&self) -> Self {
        Self {
            runtime: Arc::clone(&self.runtime),
            agent_id: self.agent_id.clone(),
            settled: Arc::clone(&self.settled),
            // Clones may live inside cancellation probes. Only the run's
            // original monitor owns fallback settlement.
            owns_drop_guard: false,
        }
    }
}

impl AgentRunMonitor {
    fn with_runtime<T>(
        &self,
        operation: impl FnOnce(&mut AgentRuntimeMonitor) -> Result<T>,
    ) -> Result<T> {
        let mut runtime = self
            .runtime
            .lock()
            .map_err(|_| anyhow::anyhow!("agent runtime monitor lock is poisoned"))?;
        operation(&mut runtime)
    }

    fn with_context<T>(
        &self,
        operation: impl FnOnce(&mut AgentExecutionContext) -> Result<T>,
    ) -> Result<T> {
        self.with_runtime(|runtime| {
            let context = runtime
                .executor
                .get(&self.agent_id)
                .with_context(|| format!("execution context for {} is missing", self.agent_id))?;
            let mut context = context
                .lock()
                .map_err(|_| anyhow::anyhow!("agent execution context lock is poisoned"))?;
            operation(&mut context)
        })
    }

    pub fn begin_turn(&self) -> Result<()> {
        self.with_context(AgentExecutionContext::begin_turn)
    }

    /// Complete a logical turn, including the cost of its final request.
    pub fn complete_turn(
        &self,
        tokens_in: u64,
        tokens_out: u64,
        duration: Duration,
        success: bool,
    ) -> Result<()> {
        self.complete_request(tokens_in, tokens_out, duration, Some(success))
    }

    /// Bill a response that requires bounded output/final-answer recovery.
    ///
    /// This does not authorize another logical turn or relax token, duration,
    /// memory or health limits. The caller must enforce its recovery bound;
    /// `begin_turn` still checks all run limits before the next request.
    pub fn complete_continuation_request(
        &self,
        tokens_in: u64,
        tokens_out: u64,
        duration: Duration,
    ) -> Result<()> {
        self.complete_request(tokens_in, tokens_out, duration, None)
    }

    fn complete_request(
        &self,
        tokens_in: u64,
        tokens_out: u64,
        duration: Duration,
        completed_turn: Option<bool>,
    ) -> Result<()> {
        self.with_runtime(|runtime| {
            let context = runtime
                .executor
                .get(&self.agent_id)
                .with_context(|| format!("execution context for {} is missing", self.agent_id))?;
            let mut context = context
                .lock()
                .map_err(|_| anyhow::anyhow!("agent execution context lock is poisoned"))?;
            if completed_turn.is_some() {
                context.record_turn_with_duration(tokens_in, tokens_out, duration);
            } else {
                context.record_continuation_request_with_duration(tokens_in, tokens_out, duration);
            }
            let metrics = runtime
                .metrics
                .get_metrics(&self.agent_id)
                .with_context(|| format!("metrics for {} are missing", self.agent_id))?;
            {
                let mut metrics = metrics
                    .lock()
                    .map_err(|_| anyhow::anyhow!("agent metrics lock is poisoned"))?;
                if let Some(success) = completed_turn {
                    metrics.record_turn(success, tokens_in, tokens_out);
                } else {
                    metrics.record_request(tokens_in, tokens_out);
                }
            }
            ensure_limits_and_health(runtime, &self.agent_id, &mut context)
        })
    }

    pub fn begin_tool_call(&self) -> Result<()> {
        self.with_context(AgentExecutionContext::begin_tool_call)
    }

    /// Calls that may still be dispatched by this run. Parallel batches must
    /// be capped before execution, since completion records each call later.
    pub fn remaining_tool_calls(&self) -> Result<Option<u32>> {
        self.with_context(|context| {
            Ok(context
                .limits
                .max_tool_calls
                .map(|limit| limit.saturating_sub(context.usage.tool_calls)))
        })
    }

    pub fn tool_timeout(&self) -> Duration {
        self.with_context(|context| Ok(context.limits.tool_timeout))
            .unwrap_or(Duration::from_secs(300))
    }

    /// Time left before this run's `max_duration` deadline, if one is set.
    ///
    /// A tool call must not be allowed to outlive the run deadline just
    /// because its per-tool timeout is longer.
    pub fn time_remaining(&self) -> Option<Duration> {
        self.with_context(|context| Ok(context.time_remaining()))
            .ok()
            .flatten()
    }

    pub fn complete_tool_call(
        &self,
        tool_name: &str,
        duration: Duration,
        success: bool,
        error: Option<String>,
    ) -> Result<()> {
        self.with_runtime(|runtime| {
            let context = runtime
                .executor
                .get(&self.agent_id)
                .with_context(|| format!("execution context for {} is missing", self.agent_id))?;
            let mut context = context
                .lock()
                .map_err(|_| anyhow::anyhow!("agent execution context lock is poisoned"))?;
            context.record_tool_call(success);
            runtime
                .metrics
                .get_metrics(&self.agent_id)
                .with_context(|| format!("metrics for {} are missing", self.agent_id))?
                .lock()
                .map_err(|_| anyhow::anyhow!("agent metrics lock is poisoned"))?
                .record_tool_call(tool_name, success, duration, error);
            ensure_limits_and_health(runtime, &self.agent_id, &mut context)
        })
    }

    pub fn record_error(&self, error_type: &str, message: &str) {
        let Ok(runtime) = self.runtime.lock() else {
            return;
        };
        let turn = runtime
            .executor
            .get(&self.agent_id)
            .and_then(|context| context.lock().ok().map(|context| context.usage.turns))
            .unwrap_or(0);
        if let Some(metrics) = runtime.metrics.get_metrics(&self.agent_id)
            && let Ok(mut metrics) = metrics.lock()
        {
            metrics.record_error(
                turn,
                error_type.to_owned(),
                message.to_owned(),
                BTreeMap::new(),
            );
        }
    }

    pub fn is_timed_out(&self) -> bool {
        self.with_context(|context| Ok(context.is_deadline_exceeded()))
            .unwrap_or(false)
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn is_cancelled(&self) -> bool {
        self.with_context(|context| Ok(context.is_cancelled()))
            .unwrap_or(true)
    }

    pub fn cancel(&self) {
        let _ = self.with_context(|context| {
            context.request_cancel();
            Ok(())
        });
    }

    pub fn finish(
        &self,
        outcome: AgentTerminalOutcome,
        error: Option<String>,
    ) -> Result<AgentFinishReport> {
        self.finish_once(outcome, error, false)
    }

    fn finish_once(
        &self,
        outcome: AgentTerminalOutcome,
        error: Option<String>,
        dropped: bool,
    ) -> Result<AgentFinishReport> {
        self.settled.store(true, Ordering::Release);
        self.with_runtime(|runtime| {
            let timed_out = runtime
                .executor
                .get(&self.agent_id)
                .and_then(|context| {
                    context
                        .lock()
                        .ok()
                        .map(|context| context.is_deadline_exceeded())
                })
                .unwrap_or(false);
            let effective_outcome = if timed_out {
                AgentTerminalOutcome::Failed
            } else {
                outcome
            };
            let error = if timed_out {
                Some("agent execution deadline exceeded".to_owned())
            } else if dropped && error.is_none() {
                Some("agent run exited without settling its lifecycle".to_owned())
            } else {
                error
            };
            if matches!(
                effective_outcome,
                AgentTerminalOutcome::Failed | AgentTerminalOutcome::Cancelled
            ) {
                let turn = runtime
                    .executor
                    .get(&self.agent_id)
                    .and_then(|context| context.lock().ok().map(|context| context.usage.turns))
                    .unwrap_or(0);
                if let Some(metrics) = runtime.metrics.get_metrics(&self.agent_id)
                    && let Ok(mut metrics) = metrics.lock()
                {
                    metrics.record_error(
                        turn,
                        if effective_outcome == AgentTerminalOutcome::Cancelled {
                            "cancelled"
                        } else {
                            "agent_failure"
                        }
                        .to_owned(),
                        error.clone().unwrap_or_else(|| "agent stopped".to_owned()),
                        BTreeMap::new(),
                    );
                }
            }

            if let Some(metrics) = runtime.metrics.get_metrics(&self.agent_id)
                && let Ok(mut metrics) = metrics.lock()
            {
                metrics.mark_complete();
            }

            let current = runtime
                .lifecycle
                .get_state(&self.agent_id)
                .unwrap_or(AgentLifecycleState::Failed);
            if !current.is_terminal()
                && current != AgentLifecycleState::Stopping
                && current != AgentLifecycleState::Created
            {
                let _ = runtime
                    .lifecycle
                    .transition(&self.agent_id, AgentLifecycleState::Stopping);
            }
            let terminal = match effective_outcome {
                AgentTerminalOutcome::Completed => AgentLifecycleState::Stopped,
                AgentTerminalOutcome::Failed => AgentLifecycleState::Failed,
                AgentTerminalOutcome::Cancelled => AgentLifecycleState::Cancelled,
            };
            let cleanup_result = runtime.lifecycle.transition(&self.agent_id, terminal);
            let cleanup_error = cleanup_result.err().map(|error| format!("{error:#}"));

            // Capture the report, but never let a capture failure strand the
            // agent's bookkeeping: the `?` that used to be here returned before
            // `release_agent`, leaving the execution context, metrics, health
            // monitor and a terminal lifecycle entry behind for the rest of the
            // process. That leak also poisoned the id — the next `start` (a
            // same-process `SendMessage` resume) failed with "Agent X already
            // exists in lifecycle manager".
            match capture_diagnostics(runtime, &self.agent_id) {
                Ok(diagnostics) => {
                    runtime.retain_diagnostics(self.agent_id.clone(), diagnostics.clone());
                    // The terminal report is now owned by the diagnostics cache.
                    // Release the live bookkeeping so a same-process resume can
                    // reuse the id and long sessions do not accumulate per-agent
                    // state forever.
                    runtime.release_agent(&self.agent_id);
                    Ok(AgentFinishReport {
                        diagnostics,
                        cleanup_error,
                    })
                }
                Err(error) => {
                    runtime.release_agent(&self.agent_id);
                    Err(error.context("agent settlement could not capture diagnostics"))
                }
            }
        })
    }
}

impl Drop for AgentRunMonitor {
    fn drop(&mut self) {
        if self.owns_drop_guard && !self.settled.swap(true, Ordering::AcqRel) {
            let _ = self.finish_once(
                AgentTerminalOutcome::Failed,
                Some("agent run exited without settling its lifecycle".to_owned()),
                true,
            );
        }
    }
}

fn ensure_limits_and_health(
    runtime: &mut AgentRuntimeMonitor,
    agent_id: &str,
    context: &mut AgentExecutionContext,
) -> Result<()> {
    let limits = context.check_limits()?;
    if !limits.critical_violations.is_empty() {
        return Err(limit_reached_many(&limits.critical_violations));
    }
    let Some(monitor) = runtime.health.get_mut(agent_id) else {
        bail!("health monitor for {agent_id} is missing");
    };
    let health = monitor.check(context);
    if health.has_critical_issues() {
        let messages = health
            .checks
            .iter()
            .filter(|check| !check.passed)
            .map(|check| check.message.clone())
            .collect::<Vec<_>>()
            .join("; ");
        bail!("agent health check failed: {messages}");
    }
    Ok(())
}

fn capture_diagnostics(runtime: &mut AgentRuntimeMonitor, agent_id: &str) -> Result<String> {
    let metrics = runtime
        .metrics
        .get_metrics(agent_id)
        .with_context(|| format!("metrics for {agent_id} are missing"))?
        .lock()
        .map_err(|_| anyhow::anyhow!("agent metrics lock is poisoned"))?
        .snapshot();
    let state = runtime
        .lifecycle
        .get_state(agent_id)
        .unwrap_or(AgentLifecycleState::Failed);
    let context = runtime
        .executor
        .get(agent_id)
        .with_context(|| format!("execution context for {agent_id} is missing"))?;
    let mut context = context
        .lock()
        .map_err(|_| anyhow::anyhow!("agent execution context lock is poisoned"))?;
    let health = runtime
        .health
        .get_mut(agent_id)
        .context("agent health monitor is missing")?
        .check(&mut context);
    let diagnostics = AgentDiagnostics::new(
        agent_id.to_owned(),
        metrics.agent_type.clone(),
        metrics.session_id.clone(),
        state,
        metrics,
        health,
        Some(&context),
    );
    DiagnosticReporter::new()
        .export(&diagnostics, ExportFormat::Text)
        .map_err(anyhow::Error::msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_health::HealthCheckResult;

    fn request(agent_id: &str) -> crate::agents::SubagentRequest {
        crate::agents::SubagentRequest {
            agent_id: agent_id.to_owned(),
            session_id: "session".to_owned(),
            parent_tool_use_id: None,
            agent_type: "general-purpose".to_owned(),
            system_prompt: String::new(),
            builtin_identity: None,
            model_from_agent_selector: false,
            prompt: "p".to_owned(),
            tools: Vec::new(),
            model: None,
            model_tier: None,
            effort: None,
            permission_mode: None,
            max_turns: None,
            cwd: std::env::temp_dir(),
            additional_contexts: Vec::new(),
            initial_user_message: None,
            is_async: false,
            background: false,
            parent_advertised_tools: None,
            critical_system_reminder: None,
        }
    }

    #[test]
    fn failed_start_releases_the_lifecycle_id_for_a_retry() {
        let runtime = Arc::new(Mutex::new(AgentRuntimeMonitor::new()));
        {
            let mut runtime = runtime.lock().unwrap();
            // Leave a stale execution context so `start_inner` fails after the
            // lifecycle has already moved to `Starting`.
            runtime
                .executor
                .start(
                    "agent-retry".to_owned(),
                    "general-purpose".to_owned(),
                    "session".to_owned(),
                    ResourceLimits::default(),
                )
                .unwrap();
        }

        let error = match AgentRuntimeMonitor::start(&runtime, &request("agent-retry")) {
            Ok(_) => panic!("a duplicate execution context must fail the start"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("already exists"), "{error}");

        let mut runtime = runtime.lock().unwrap();
        assert!(
            runtime.lifecycle.get_state("agent-retry").is_none(),
            "a failed start must not leave a terminal lifecycle entry behind"
        );
        runtime
            .lifecycle
            .create_agent("agent-retry".to_owned())
            .expect("the released id must be reusable");
    }

    #[test]
    fn monitor_reports_the_remaining_run_deadline() {
        let limits = ResourceLimits {
            max_duration: Some(Duration::from_secs(60)),
            ..ResourceLimits::default()
        };
        let runtime = Arc::new(Mutex::new(
            AgentRuntimeMonitor::new().with_resource_limits(limits),
        ));
        let monitor =
            AgentRuntimeMonitor::start(&runtime, &request("agent-deadline")).expect("start");
        let remaining = monitor.time_remaining().expect("deadline is configured");
        assert!(
            remaining <= Duration::from_secs(60),
            "remaining {remaining:?}"
        );
        monitor
            .finish(AgentTerminalOutcome::Completed, None)
            .expect("settle");
    }

    /// Regression for an explicitly configured 16 000-token response limit.
    ///
    /// Every `complete_turn` runs `ensure_limits_and_health`, which used to
    /// compare that bound against the run's CUMULATIVE output. A subagent that
    /// was working normally therefore died mid-run — "Maximum output tokens
    /// exceeded: 17000 > 16000" — and settled as `Failed`. The bound is a
    /// per-response one, so twenty 1 000-token turns must all be accepted.
    #[test]
    fn a_healthy_multi_turn_run_is_not_killed_by_its_cumulative_output() {
        let runtime = Arc::new(Mutex::new(AgentRuntimeMonitor::new().with_resource_limits(
            ResourceLimits {
                max_output_tokens: Some(16_000),
                ..ResourceLimits::default()
            },
        )));
        let monitor =
            AgentRuntimeMonitor::start(&runtime, &request("agent-budget")).expect("start");
        for _ in 0..20 {
            monitor.begin_turn().expect("the turn cap is far away");
            monitor
                .complete_turn(20_000, 1_000, Duration::from_millis(5), true)
                .expect("a per-response token bound must not end the run");
            monitor
                .begin_tool_call()
                .expect("the tool-call cap is far away");
            monitor
                .complete_tool_call("Read", Duration::from_millis(1), true, None)
                .expect("a healthy call must not trip the health checks");
        }
        let report = monitor
            .finish(AgentTerminalOutcome::Completed, None)
            .expect("settle");
        assert!(
            !report
                .diagnostics
                .contains("Maximum output tokens exceeded"),
            "{}",
            report.diagnostics
        );
    }

    /// A settlement that cannot build its text report must still release the
    /// agent's live bookkeeping.
    ///
    /// The `?` on `capture_diagnostics` used to return before `release_agent`,
    /// so one failed report stranded the execution context, metrics, health
    /// monitor and a terminal lifecycle entry for the rest of the process — and
    /// the next `start` for that id (an in-process `SendMessage` resume) failed
    /// with "Agent X already exists in lifecycle manager".
    #[test]
    fn a_settlement_that_cannot_capture_its_report_still_releases_the_id() {
        let runtime = Arc::new(Mutex::new(AgentRuntimeMonitor::new()));
        let monitor = AgentRuntimeMonitor::start(&runtime, &request("agent-leak")).expect("start");
        // Simulate the state a concurrent settle (or a poisoned lock) leaves
        // behind: the metrics the report is built from are gone.
        let _ = runtime.lock().unwrap().metrics.remove_agent("agent-leak");

        let error = monitor
            .finish(AgentTerminalOutcome::Failed, None)
            .expect_err("the report cannot be captured");
        assert!(
            format!("{error:#}").contains("capture diagnostics"),
            "{error:#}"
        );

        let mut runtime = runtime.lock().unwrap();
        assert!(runtime.executor.get("agent-leak").is_none());
        assert!(runtime.metrics.get_metrics("agent-leak").is_none());
        assert!(!runtime.health.contains_key("agent-leak"));
        runtime
            .lifecycle
            .create_agent("agent-leak".to_owned())
            .expect("the released id must be reusable");
    }

    #[test]
    fn test_diagnostics_creation() {
        let metrics = MetricsSnapshot::new(
            "agent1".to_string(),
            "general-purpose".to_string(),
            "session1".to_string(),
        );

        let health = HealthStatus::new(vec![HealthCheckResult::ok("check1", "ok")]);

        let diagnostics = AgentDiagnostics::new(
            "agent1".to_string(),
            "general-purpose".to_string(),
            "session1".to_string(),
            AgentLifecycleState::Running,
            metrics,
            health,
            None,
        );

        assert_eq!(diagnostics.agent_id, "agent1");
        assert!(diagnostics.is_running);
        assert!(!diagnostics.recommendations.is_empty());
    }

    /// A run at 90% of its turn budget is healthy, so the diagnostics list must
    /// describe it as approaching the limit rather than as an exceeded one.
    #[test]
    fn resource_warnings_do_not_report_a_healthy_run_as_exceeded() {
        let metrics = MetricsSnapshot::new(
            "agent1".to_string(),
            "general-purpose".to_string(),
            "session1".to_string(),
        );
        let health = HealthStatus::new(vec![HealthCheckResult::ok("check1", "ok")]);
        let mut context = AgentExecutionContext::new(
            "agent1".to_string(),
            "general-purpose".to_string(),
            "session1".to_string(),
            ResourceLimits {
                max_turns: Some(10),
                max_memory_mb: None,
                ..ResourceLimits::default()
            },
        );
        context.usage.turns = 9;

        let diagnostics = AgentDiagnostics::new(
            "agent1".to_string(),
            "general-purpose".to_string(),
            "session1".to_string(),
            AgentLifecycleState::Running,
            metrics,
            health,
            Some(&context),
        );
        assert!(!diagnostics.resource_warnings.is_empty());
        assert!(diagnostics.resource_critical.is_empty());
        for warning in &diagnostics.resource_warnings {
            assert!(!warning.contains("exceeded"), "{warning}");
        }
        assert!(
            diagnostics
                .resource_warnings
                .iter()
                .any(|warning| warning.contains("Approaching")),
            "{:?}",
            diagnostics.resource_warnings
        );
    }

    #[test]
    fn test_text_export() {
        let metrics = MetricsSnapshot::new(
            "agent1".to_string(),
            "general-purpose".to_string(),
            "session1".to_string(),
        );

        let health = HealthStatus::new(vec![]);

        let diagnostics = AgentDiagnostics::new(
            "agent1".to_string(),
            "general-purpose".to_string(),
            "session1".to_string(),
            AgentLifecycleState::Running,
            metrics,
            health,
            None,
        );

        let text = diagnostics.to_text();
        assert!(text.contains("Agent Diagnostics"));
        assert!(text.contains("agent1"));
    }

    #[test]
    fn test_json_export() {
        let metrics = MetricsSnapshot::new(
            "agent1".to_string(),
            "general-purpose".to_string(),
            "session1".to_string(),
        );

        let health = HealthStatus::new(vec![]);

        let diagnostics = AgentDiagnostics::new(
            "agent1".to_string(),
            "general-purpose".to_string(),
            "session1".to_string(),
            AgentLifecycleState::Running,
            metrics,
            health,
            None,
        );

        let json = diagnostics.to_json().unwrap();
        assert!(json.contains("agent_id"));
        assert!(json.contains("agent1"));
    }

    #[test]
    fn test_prometheus_export() {
        let metrics = MetricsSnapshot::new(
            "agent1".to_string(),
            "general-purpose".to_string(),
            "session1".to_string(),
        );

        let health = HealthStatus::new(vec![]);

        let diagnostics = AgentDiagnostics::new(
            "agent1".to_string(),
            "general-purpose".to_string(),
            "session1".to_string(),
            AgentLifecycleState::Running,
            metrics,
            health,
            None,
        );

        let prom = diagnostics.to_prometheus();
        assert!(prom.contains("agent_health_score"));
        assert!(prom.contains("agent_turns_total"));
    }

    #[test]
    fn terminal_release_frees_the_id_but_keeps_the_report() {
        let mut runtime = AgentRuntimeMonitor::new();
        let limits = ResourceLimits::default();
        runtime
            .lifecycle
            .create_agent("agent-1".to_owned())
            .unwrap();
        runtime
            .executor
            .start(
                "agent-1".to_owned(),
                "general-purpose".to_owned(),
                "session".to_owned(),
                limits.clone(),
            )
            .unwrap();
        runtime
            .metrics
            .start_agent(
                "agent-1".to_owned(),
                "general-purpose".to_owned(),
                "session".to_owned(),
            )
            .unwrap();
        runtime.health.insert(
            "agent-1".to_owned(),
            HealthMonitor::new(CompositeHealthCheck::with_defaults()),
        );
        runtime
            .lifecycle
            .transition("agent-1", AgentLifecycleState::Starting)
            .unwrap();
        runtime
            .lifecycle
            .transition("agent-1", AgentLifecycleState::Running)
            .unwrap();
        runtime
            .lifecycle
            .transition("agent-1", AgentLifecycleState::Stopping)
            .unwrap();
        runtime
            .lifecycle
            .transition("agent-1", AgentLifecycleState::Stopped)
            .unwrap();
        runtime.retain_diagnostics("agent-1".to_owned(), "report".to_owned());

        runtime.release_agent("agent-1");

        assert!(runtime.lifecycle.get_lifecycle("agent-1").is_none());
        assert!(runtime.executor.get("agent-1").is_none());
        assert!(runtime.metrics.get_metrics("agent-1").is_none());
        assert!(!runtime.health.contains_key("agent-1"));
        assert_eq!(runtime.last_diagnostics("agent-1"), Some("report"));

        // A reused id starts from a clean slate.
        runtime
            .lifecycle
            .create_agent("agent-1".to_owned())
            .expect("released id must be reusable");
    }

    #[test]
    fn retained_diagnostics_are_bounded() {
        let mut runtime = AgentRuntimeMonitor::new();
        for index in 0..(MAX_RETAINED_DIAGNOSTICS + 8) {
            runtime.retain_diagnostics(format!("agent-{index}"), "report".to_owned());
        }
        assert_eq!(runtime.diagnostics.len(), MAX_RETAINED_DIAGNOSTICS);
        assert!(runtime.last_diagnostics("agent-0").is_none());
        assert!(runtime.last_diagnostics("agent-7").is_none());
        assert!(
            runtime
                .last_diagnostics(&format!("agent-{}", MAX_RETAINED_DIAGNOSTICS + 7))
                .is_some()
        );
    }

    #[test]
    fn test_recommendations() {
        let mut metrics = MetricsSnapshot::new(
            "agent1".to_string(),
            "general-purpose".to_string(),
            "session1".to_string(),
        );

        // Set up poor metrics
        metrics.total_turns = 10;
        metrics.successful_turns = 2;
        metrics.turn_success_rate = 20.0;

        let health = HealthStatus::new(vec![HealthCheckResult::error("test", "test error")]);

        let diagnostics = AgentDiagnostics::new(
            "agent1".to_string(),
            "general-purpose".to_string(),
            "session1".to_string(),
            AgentLifecycleState::Running,
            metrics,
            health,
            None,
        );

        assert!(!diagnostics.recommendations.is_empty());
        assert!(
            diagnostics
                .recommendations
                .iter()
                .any(|r| r.contains("success rate"))
        );
    }
    #[test]
    fn continuation_request_is_billed_without_spending_a_logical_turn() {
        let runtime = Arc::new(Mutex::new(AgentRuntimeMonitor::new().with_resource_limits(
            ResourceLimits {
                max_turns: Some(1),
                max_input_tokens: Some(20),
                max_output_tokens: Some(12),
                max_memory_mb: None,
                ..ResourceLimits::default()
            },
        )));
        let monitor =
            AgentRuntimeMonitor::start(&runtime, &request("recovery-accounting")).unwrap();
        monitor.begin_turn().unwrap();
        monitor
            .complete_continuation_request(7, 12, Duration::from_millis(5))
            .unwrap();
        monitor
            .begin_turn()
            .expect("the same logical turn may continue");
        monitor
            .complete_turn(18, 2, Duration::from_millis(7), true)
            .unwrap();
        let error = monitor
            .begin_turn()
            .expect_err("a second logical turn is forbidden");
        assert_eq!(
            crate::agent_execution::limit_exceeded(&error)
                .unwrap()
                .limit(),
            &crate::agent_execution::ResourceLimitExceeded::MaxTurns { limit: 1, used: 1 }
        );
        let context = runtime
            .lock()
            .unwrap()
            .executor
            .get("recovery-accounting")
            .unwrap();
        let context = context.lock().unwrap();
        assert_eq!(context.usage.turns, 1);
        assert_eq!(context.usage.requests, 2);
        assert_eq!(context.usage.input_tokens, 25);
        assert_eq!(context.usage.output_tokens, 14);
        assert_eq!(context.usage.last_turn_input_tokens, 18);
        assert_eq!(context.usage.last_turn_output_tokens, 2);
        let latency = context.metrics.lock().unwrap();
        assert_eq!(latency.turns_completed, 1);
        assert_eq!(latency.requests_completed, 2);
        assert_eq!(latency.total_turn_duration, Duration::from_millis(12));
        assert_eq!(latency.last_turn_duration, Some(Duration::from_millis(7)));
        drop(latency);
        drop(context);
        let metrics = runtime
            .lock()
            .unwrap()
            .metrics
            .get_metrics("recovery-accounting")
            .unwrap();
        let snapshot = metrics.lock().unwrap().snapshot();
        assert_eq!(snapshot.total_requests, 2);
        assert_eq!(snapshot.total_turns, 1);
        assert_eq!(snapshot.successful_turns, 1);
        assert_eq!(snapshot.failed_turns, 0);
        assert!(
            !snapshot.has_errors,
            "a bounded continuation is not a failed turn"
        );
        assert_eq!(snapshot.input_tokens, 25);
        assert_eq!(snapshot.output_tokens, 14);
        monitor
            .finish(AgentTerminalOutcome::Completed, None)
            .unwrap();
    }

    #[test]
    fn continuation_request_enforces_input_and_output_bounds_before_another_request() {
        use crate::agent_execution::{ResourceLimitExceeded, limit_exceeded};
        for (max_input_tokens, max_output_tokens, expected) in [
            (
                Some(8),
                None,
                ResourceLimitExceeded::MaxInputTokens { limit: 8, used: 9 },
            ),
            (
                None,
                Some(6),
                ResourceLimitExceeded::MaxOutputTokens { limit: 6, used: 7 },
            ),
        ] {
            let runtime = Arc::new(Mutex::new(AgentRuntimeMonitor::new().with_resource_limits(
                ResourceLimits {
                    max_turns: Some(1),
                    max_input_tokens,
                    max_output_tokens,
                    max_memory_mb: None,
                    ..ResourceLimits::default()
                },
            )));
            let monitor =
                AgentRuntimeMonitor::start(&runtime, &request("recovery-token-cap")).unwrap();
            monitor.begin_turn().unwrap();
            let error = monitor
                .complete_continuation_request(9, 7, Duration::from_millis(2))
                .unwrap_err();
            assert_eq!(limit_exceeded(&error).unwrap().limit(), &expected);
            let next = monitor
                .begin_turn()
                .expect_err("a continuation cannot bypass its token bound");
            assert_eq!(limit_exceeded(&next).unwrap().limit(), &expected);
            monitor
                .with_context(|context| {
                    assert_eq!(context.usage.turns, 0);
                    assert_eq!(context.usage.requests, 1);
                    assert_eq!(context.usage.input_tokens, 9);
                    assert_eq!(context.usage.output_tokens, 7);
                    Ok(())
                })
                .unwrap();
            monitor
                .finish(AgentTerminalOutcome::Failed, Some(error.to_string()))
                .unwrap();
        }
    }

    #[test]
    fn continuation_request_keeps_cancellation_and_deadline_admission_checks() {
        for cancel in [true, false] {
            let runtime = Arc::new(Mutex::new(AgentRuntimeMonitor::new().with_resource_limits(
                ResourceLimits {
                    max_turns: Some(1),
                    max_memory_mb: None,
                    ..ResourceLimits::default()
                },
            )));
            let monitor =
                AgentRuntimeMonitor::start(&runtime, &request("recovery-admission")).unwrap();
            monitor.begin_turn().unwrap();
            monitor
                .complete_continuation_request(3, 4, Duration::from_millis(1))
                .unwrap();
            monitor
                .with_context(|context| {
                    if cancel {
                        context.request_cancel();
                    } else {
                        context.set_deadline(std::time::Instant::now() - Duration::from_secs(1));
                    }
                    Ok(())
                })
                .unwrap();
            let error = monitor
                .begin_turn()
                .expect_err("recovery must not skip admission checks");
            assert!(
                error.to_string().contains(if cancel {
                    "cancelled"
                } else {
                    "deadline exceeded"
                }),
                "{error:#}"
            );
            monitor
                .with_context(|context| {
                    assert_eq!(context.usage.requests, 1);
                    assert_eq!(context.usage.turns, 0);
                    Ok(())
                })
                .unwrap();
            monitor
                .finish(AgentTerminalOutcome::Failed, Some(error.to_string()))
                .unwrap();
        }
    }

    #[test]
    fn continuation_request_checks_wallclock_after_billing_its_response() {
        let runtime = Arc::new(Mutex::new(AgentRuntimeMonitor::new().with_resource_limits(
            ResourceLimits {
                max_turns: Some(1),
                max_duration: Some(Duration::from_secs(60)),
                max_memory_mb: None,
                ..ResourceLimits::default()
            },
        )));
        let monitor = AgentRuntimeMonitor::start(&runtime, &request("recovery-duration")).unwrap();
        monitor.begin_turn().unwrap();
        monitor
            .with_context(|context| {
                context.start_time = std::time::Instant::now() - Duration::from_secs(61);
                context.set_deadline(std::time::Instant::now() - Duration::from_secs(1));
                Ok(())
            })
            .unwrap();
        let error = monitor
            .complete_continuation_request(5, 6, Duration::from_secs(61))
            .unwrap_err();
        assert!(matches!(
            crate::agent_execution::limit_exceeded(&error)
                .unwrap()
                .limit(),
            crate::agent_execution::ResourceLimitExceeded::MaxDuration { .. }
        ));
        monitor
            .with_context(|context| {
                assert_eq!(context.usage.requests, 1);
                assert_eq!(context.usage.turns, 0);
                assert_eq!(context.usage.input_tokens, 5);
                assert_eq!(context.usage.output_tokens, 6);
                Ok(())
            })
            .unwrap();
        monitor
            .begin_turn()
            .expect_err("no continuation after the run deadline");
        monitor
            .finish(AgentTerminalOutcome::Failed, Some(error.to_string()))
            .unwrap();
    }

    #[test]
    fn continuation_request_keeps_memory_enforcement_after_billing() {
        let runtime = Arc::new(Mutex::new(AgentRuntimeMonitor::new().with_resource_limits(
            ResourceLimits {
                max_turns: Some(1),
                max_memory_mb: None,
                ..ResourceLimits::default()
            },
        )));
        let monitor = AgentRuntimeMonitor::start(&runtime, &request("recovery-memory")).unwrap();
        monitor.begin_turn().unwrap();
        monitor
            .with_context(|context| {
                // Inject a known peak, avoiding dependence on host memory or sleeps.
                context.limits.max_memory_mb = Some(1);
                context.usage.peak_memory_mb = 2;
                Ok(())
            })
            .unwrap();
        let error = monitor
            .complete_continuation_request(3, 4, Duration::from_millis(1))
            .unwrap_err();
        assert!(matches!(
            crate::agent_execution::limit_exceeded(&error).unwrap().limit(),
            crate::agent_execution::ResourceLimitExceeded::MaxMemory { limit: 1, used } if *used >= 2
        ));
        monitor
            .with_context(|context| {
                assert_eq!(context.usage.requests, 1);
                assert_eq!(context.usage.turns, 0);
                assert_eq!(context.usage.input_tokens, 3);
                assert_eq!(context.usage.output_tokens, 4);
                Ok(())
            })
            .unwrap();
        monitor
            .finish(AgentTerminalOutcome::Failed, Some(error.to_string()))
            .unwrap();
    }
}
