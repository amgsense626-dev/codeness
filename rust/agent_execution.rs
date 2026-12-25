//! Agent execution management system
//!
//! Manages execution context, resource limits, timeouts, and cancellation
//! for agent runs. Provides enforcement and monitoring of resource usage.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

/// Resource usage limits for an agent
#[derive(Clone, Debug)]
pub struct ResourceLimits {
    /// Maximum number of logical turns. Bounded output/final-answer recovery
    /// requests continue the current turn and do not consume another one.
    pub max_turns: Option<u32>,
    /// Maximum number of tool calls
    pub max_tool_calls: Option<u32>,
    /// Maximum input tokens
    pub max_input_tokens: Option<u64>,
    /// Maximum output tokens
    pub max_output_tokens: Option<u64>,
    /// Maximum total execution time
    pub max_duration: Option<Duration>,
    /// Maximum memory usage in MB (process-global limit).
    ///
    /// **Important**: This measures the entire process working set via the system
    /// collector, NOT per-agent memory. When multiple agents run concurrently
    /// within the same process, they all observe the same total process memory.
    /// Set thresholds high enough to accommodate concurrent execution.
    pub max_memory_mb: Option<u64>,
    /// Timeout for individual tool calls
    pub tool_timeout: Duration,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl ResourceLimits {
    pub fn default() -> Self {
        Self {
            max_turns: Some(100),
            max_tool_calls: Some(500),
            // The model's context window supplies its own input ceiling, and
            // auto-compaction is the mechanism that keeps a run under it. A
            // fixed 400k cap here was below a 1M deployment's real window, so
            // an OpenAI-compatible gateway (which reports the WHOLE prompt as
            // `input_tokens`) failed a healthy child on its first request past
            // 400k — "Maximum input tokens exceeded" — instead of letting it
            // use the window it was given. Callers can still set an explicit
            // cap.
            max_input_tokens: None,
            // The selected model request supplies its own output ceiling.
            // A second fixed limit here can discard a valid high-effort reply
            // before its tool calls run. Callers can still set an explicit cap.
            max_output_tokens: None,
            max_duration: Some(Duration::from_secs(3600)), // 1 hour
            max_memory_mb: Some(8192),                     // Raised for concurrent agent execution
            tool_timeout: Duration::from_secs(300),        // 5 minutes
        }
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn unlimited() -> Self {
        Self {
            max_turns: None,
            max_tool_calls: None,
            max_input_tokens: None,
            max_output_tokens: None,
            max_duration: None,
            max_memory_mb: None,
            tool_timeout: Duration::from_secs(600),
        }
    }

    pub fn strict() -> Self {
        Self {
            max_turns: Some(10),
            max_tool_calls: Some(50),
            max_input_tokens: Some(100_000),
            max_output_tokens: Some(4_000),
            max_duration: Some(Duration::from_secs(300)),
            max_memory_mb: Some(2048), // Raised for concurrent agent execution
            tool_timeout: Duration::from_secs(60),
        }
    }

    /// Reject limits that cannot be evaluated safely.
    pub fn validate(&self) -> Result<()> {
        if self.max_turns == Some(0) {
            // Mirrors `subagent_runner::resolve_max_turns`: the runner refuses a
            // zero cap before a provider call, so the resource context must not
            // accept one and then fail on the first `begin_turn`.
            bail!("maximum agent turns must be greater than zero");
        }
        if self.max_duration == Some(Duration::ZERO) {
            bail!("maximum agent duration must be greater than zero");
        }
        if self.tool_timeout == Duration::ZERO {
            bail!("agent tool timeout must be greater than zero");
        }
        Ok(())
    }
}

/// Current resource usage
///
/// The two `input_tokens`/`output_tokens` totals are CUMULATIVE run spend, kept
/// for metrics and diagnostics. The `max_input_tokens`/`max_output_tokens`
/// limits are NOT compared against them: a token limit is a per-request bound
/// (the provider's own `max_tokens` for the response, and the context window for
/// the prompt), so it is evaluated against [`Self::last_turn_input_tokens`] and
/// [`Self::last_turn_output_tokens`]. Comparing a limit against the run total
/// made a 16 000-output-token cap abort a perfectly healthy multi-turn subagent
/// once its *cumulative* output crossed it
/// ("Maximum output tokens exceeded: 20000 > 16000"). Run-level budgets are
/// `turns`, `tool_calls` and `elapsed`, which are cumulative by definition.
#[derive(Clone, Debug, Default)]
pub struct ResourceUsage {
    /// Completed logical turns, including terminal failures.
    pub turns: u32,
    /// Provider responses accounted for, including continuation requests.
    pub requests: u32,
    pub tool_calls: u32,
    /// Cumulative input tokens billed by this run (reporting only).
    pub input_tokens: u64,
    /// Cumulative output tokens billed by this run (reporting only).
    pub output_tokens: u64,
    /// Input tokens of the most recent turn — what `max_input_tokens` bounds.
    pub last_turn_input_tokens: u64,
    /// Output tokens of the most recent turn — what `max_output_tokens` bounds.
    pub last_turn_output_tokens: u64,
    pub elapsed: Duration,
    pub peak_memory_mb: u64,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl ResourceUsage {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens + self.output_tokens
    }

    pub fn total_turns_and_calls(&self) -> u32 {
        self.turns + self.tool_calls
    }
}

/// Resource limit that was exceeded
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResourceLimitExceeded {
    MaxTurns { limit: u32, used: u32 },
    MaxToolCalls { limit: u32, used: u32 },
    MaxInputTokens { limit: u64, used: u64 },
    MaxOutputTokens { limit: u64, used: u64 },
    MaxDuration { limit: Duration, used: Duration },
    MaxMemory { limit: u64, used: u64 },
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl ResourceLimitExceeded {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn is_critical(&self) -> bool {
        matches!(self, Self::MaxDuration { .. } | Self::MaxMemory { .. })
    }

    pub fn message(&self) -> String {
        match self {
            Self::MaxTurns { limit, used } => {
                format!(
                    "Agent resource limit exceeded: turns (used {} of {} allowed)",
                    used, limit
                )
            }
            Self::MaxToolCalls { limit, used } => {
                format!(
                    "Agent resource limit exceeded: tool calls (used {} of {} allowed)",
                    used, limit
                )
            }
            Self::MaxInputTokens { limit, used } => {
                format!(
                    "Agent resource limit exceeded: input tokens (used {} of {} allowed)",
                    used, limit
                )
            }
            Self::MaxOutputTokens { limit, used } => {
                format!(
                    "Agent resource limit exceeded: output tokens (used {} of {} allowed)",
                    used, limit
                )
            }
            Self::MaxDuration { limit, used } => {
                format!(
                    "Agent resource limit exceeded: duration (used {:.1}s of {:.1}s allowed)",
                    used.as_secs_f64(),
                    limit.as_secs_f64()
                )
            }
            Self::MaxMemory { limit, used } => {
                format!(
                    "Agent resource limit exceeded: memory (used {}MB of {}MB allowed)",
                    used, limit
                )
            }
        }
    }

    /// Text for a *warning* on the same axis.
    ///
    /// Warnings are emitted when a run is approaching a ceiling (over 80% used
    /// by [`AgentExecutionContext::check_limits`]), not when it has crossed it.
    /// Rendering a warning with [`Self::message`] said "exceeded", which made a
    /// healthy run at 81% look like a hard stop in the health check and the
    /// diagnostics recommendation list.
    pub fn warning_message(&self) -> String {
        match self {
            Self::MaxTurns { limit, used } => {
                format!("Approaching agent turn limit (used {used} of {limit} allowed)")
            }
            Self::MaxToolCalls { limit, used } => {
                format!("Approaching agent tool-call limit (used {used} of {limit} allowed)")
            }
            Self::MaxInputTokens { limit, used } => {
                format!("Approaching agent input-token limit (used {used} of {limit} allowed)")
            }
            Self::MaxOutputTokens { limit, used } => {
                format!("Approaching agent output-token limit (used {used} of {limit} allowed)")
            }
            Self::MaxDuration { limit, used } => format!(
                "Approaching agent duration limit (used {:.1}s of {:.1}s allowed)",
                used.as_secs_f64(),
                limit.as_secs_f64()
            ),
            Self::MaxMemory { limit, used } => {
                format!("Approaching agent memory limit (used {used}MB of {limit}MB allowed)")
            }
        }
    }

    /// Percentage of limit used (0-100)
    pub fn usage_percent(&self) -> u32 {
        match self {
            Self::MaxTurns { limit, used } => percentage(*used as u64, *limit as u64),
            Self::MaxToolCalls { limit, used } => percentage(*used as u64, *limit as u64),
            Self::MaxInputTokens { limit, used } => percentage(*used, *limit),
            Self::MaxOutputTokens { limit, used } => percentage(*used, *limit),
            Self::MaxDuration { limit, used } => {
                if limit.is_zero() {
                    u32::MAX
                } else {
                    ((used.as_secs_f64() / limit.as_secs_f64()) * 100.0).clamp(0.0, u32::MAX as f64)
                        as u32
                }
            }
            Self::MaxMemory { limit, used } => percentage(*used, *limit),
        }
    }
}

/// A hard resource limit that stopped a run, as a typed cause.
///
/// The limit stops used to surface only as formatted strings
/// (`bail!("{message}")`), so a caller could not tell "the run's tool-call
/// budget was reached" from "the tool failed" without sniffing text. The
/// [`std::fmt::Display`] output is the limit's own human-readable message
/// (limit name plus used/allowed counts), so a string-based consumer still gets
/// an actionable line; [`limit_exceeded`] is the typed read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentLimitExceeded {
    limit: ResourceLimitExceeded,
}

impl AgentLimitExceeded {
    pub fn new(limit: ResourceLimitExceeded) -> Self {
        Self { limit }
    }

    pub fn limit(&self) -> &ResourceLimitExceeded {
        &self.limit
    }
}

impl std::fmt::Display for AgentLimitExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.limit.message())
    }
}

impl std::error::Error for AgentLimitExceeded {}

/// The resource limit carried by this error chain, when the failure was a limit
/// stop rather than an execution/provider error.
pub fn limit_exceeded(error: &anyhow::Error) -> Option<&AgentLimitExceeded> {
    error.downcast_ref::<AgentLimitExceeded>().or_else(|| {
        error
            .chain()
            .find_map(|cause| cause.downcast_ref::<AgentLimitExceeded>())
    })
}

/// One limit stop. The Display text is the limit's own message.
pub fn limit_reached(limit: ResourceLimitExceeded) -> anyhow::Error {
    anyhow::Error::new(AgentLimitExceeded::new(limit))
}

/// A limit stop carrying several violations keeps the joined message as the
/// outer context while the FIRST violation stays typed (the limit is what the
/// caller classifies on; the text keeps every violated bound visible).
pub fn limit_reached_many(violations: &[ResourceLimitExceeded]) -> anyhow::Error {
    // Unreachable from both callers (they only call this with a non-empty
    // `critical_violations`), but a defensive arm must not invent a limit.
    let Some(first) = violations.first() else {
        return anyhow::anyhow!("resource limit reached");
    };
    if violations.len() == 1 {
        return limit_reached(first.clone());
    }
    let message = violations
        .iter()
        .map(ResourceLimitExceeded::message)
        .collect::<Vec<_>>()
        .join("; ");
    anyhow::Error::new(AgentLimitExceeded::new(first.clone())).context(message)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn percentage(used: u64, limit: u64) -> u32 {
    if limit == 0 {
        u32::MAX
    } else {
        ((used as f64 / limit as f64) * 100.0).clamp(0.0, u32::MAX as f64) as u32
    }
}

fn usage_percent_u64(used: u64, limit: u64) -> f64 {
    if limit == 0 {
        if used == 0 { 0.0 } else { f64::INFINITY }
    } else {
        (used as f64 / limit as f64) * 100.0
    }
}

fn remaining_percent(used: f64) -> u32 {
    if used.is_finite() {
        (100.0 - used).clamp(0.0, 100.0) as u32
    } else {
        0
    }
}

/// Resource limit check result
#[derive(Clone, Debug)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct LimitCheck {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub passed: bool,
    pub critical_violations: Vec<ResourceLimitExceeded>,
    pub warnings: Vec<ResourceLimitExceeded>,
    pub headroom: BTreeMap<String, u32>, // percentage of limit remaining
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl LimitCheck {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn is_ok(&self) -> bool {
        self.passed && self.critical_violations.is_empty()
    }

    pub fn has_warnings(&self) -> bool {
        !self.warnings.is_empty()
    }

    pub fn should_stop(&self) -> bool {
        !self.critical_violations.is_empty()
    }
}

/// Tool execution strategy
#[derive(Clone, Debug)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum ToolExecutionStrategy {
    /// Execute tools sequentially
    Sequential,
    /// Execute up to N tools in parallel
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Parallel { max_concurrent: usize },
    /// Priority queue-based execution
    Priority { queue_size: usize },
}

impl Default for ToolExecutionStrategy {
    fn default() -> Self {
        // Enable parallel execution with reasonable concurrency for I/O-bound tool operations
        Self::Parallel { max_concurrent: 20 }
    }
}

/// Execution context for an agent run
pub struct AgentExecutionContext {
    pub agent_id: String,
    pub agent_type: String,
    pub session_id: String,

    // Resource management
    pub limits: ResourceLimits,
    pub usage: ResourceUsage,
    pub start_time: Instant,

    // Execution control
    pub cancelled: Arc<std::sync::atomic::AtomicBool>,
    pub deadline: Option<Instant>,

    // Monitoring
    pub metrics: Arc<std::sync::Mutex<ExecutionMetrics>>,

    // Tool execution
    pub tool_strategy: ToolExecutionStrategy,
}

/// Metrics tracked during execution
#[derive(Clone, Debug, Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ExecutionMetrics {
    pub turns_completed: u32,
    pub requests_completed: u32,
    // Latency includes every response-bearing request, including continuations.
    // Keep these existing field names for health-check compatibility.
    pub total_turn_duration: Duration,
    pub last_turn_duration: Option<Duration>,
    pub tool_calls_attempted: u32,
    pub tool_calls_succeeded: u32,
    pub tool_calls_failed: u32,
    pub errors_encountered: u32,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub recoveries_attempted: u32,
    pub recoveries_succeeded: u32,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl AgentExecutionContext {
    pub fn new(
        agent_id: String,
        agent_type: String,
        session_id: String,
        limits: ResourceLimits,
    ) -> Self {
        Self {
            agent_id,
            agent_type,
            session_id,
            limits,
            usage: ResourceUsage::default(),
            start_time: Instant::now(),
            cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            deadline: None,
            metrics: Arc::new(std::sync::Mutex::new(ExecutionMetrics::default())),
            tool_strategy: ToolExecutionStrategy::default(),
        }
    }

    /// Check if execution has been cancelled
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Request cancellation
    pub fn request_cancel(&self) {
        self.cancelled
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Check if deadline has passed
    pub fn is_deadline_exceeded(&self) -> bool {
        self.deadline.map(|d| Instant::now() >= d).unwrap_or(false)
    }

    /// Set execution deadline
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn set_deadline(&mut self, deadline: Instant) {
        self.deadline = Some(deadline);
    }

    /// Use the same start as the elapsed-time limit, including monitor setup.
    pub fn set_timeout(&mut self, duration: Duration) {
        self.deadline = Some(self.start_time + duration);
    }

    /// Time remaining until deadline
    pub fn time_remaining(&self) -> Option<Duration> {
        self.deadline
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
    }

    fn refresh_runtime_usage(&mut self) {
        self.usage.elapsed = self.start_time.elapsed();
        self.usage.peak_memory_mb = self.usage.peak_memory_mb.max(get_current_memory_mb());
    }

    /// Refuse a provider turn before it can push the run past its turn cap.
    pub fn begin_turn(&mut self) -> Result<()> {
        if self.is_cancelled() {
            bail!("agent execution cancelled");
        }
        if self.is_deadline_exceeded() {
            bail!("agent execution deadline exceeded");
        }
        self.refresh_runtime_usage();
        if let Some(limit) = self.limits.max_turns
            && self.usage.turns >= limit
        {
            return Err(limit_reached(ResourceLimitExceeded::MaxTurns {
                limit,
                used: self.usage.turns,
            }));
        }
        self.ensure_no_critical_limits()
    }

    /// Refuse a tool call before it can push the run past its tool-call cap.
    pub fn begin_tool_call(&mut self) -> Result<()> {
        if self.is_cancelled() {
            bail!("agent execution cancelled");
        }
        if self.is_deadline_exceeded() {
            bail!("agent execution deadline exceeded");
        }
        // The runner treats MaxToolCalls as a graceful truncation. Check for
        // hard failures first, even when the last allowed call just finished.
        self.ensure_no_critical_limits()?;
        if let Some(limit) = self.limits.max_tool_calls
            && self.usage.tool_calls >= limit
        {
            return Err(limit_reached(ResourceLimitExceeded::MaxToolCalls {
                limit,
                used: self.usage.tool_calls,
            }));
        }
        Ok(())
    }

    fn ensure_no_critical_limits(&mut self) -> Result<()> {
        let check = self.check_limits()?;
        if check.critical_violations.is_empty() {
            Ok(())
        } else {
            Err(limit_reached_many(&check.critical_violations))
        }
    }

    /// Check resource limits
    pub fn check_limits(&mut self) -> Result<LimitCheck> {
        let mut critical = Vec::new();
        let mut warnings = Vec::new();
        let mut headroom = BTreeMap::new();
        self.refresh_runtime_usage();

        // Check turns
        if let Some(limit) = self.limits.max_turns {
            if self.usage.turns > limit {
                critical.push(ResourceLimitExceeded::MaxTurns {
                    limit,
                    used: self.usage.turns,
                });
            } else {
                let used_pct = usage_percent_u64(self.usage.turns as u64, limit as u64);
                headroom.insert("turns".to_string(), remaining_percent(used_pct));
                if used_pct > 80.0 {
                    warnings.push(ResourceLimitExceeded::MaxTurns {
                        limit,
                        used: self.usage.turns,
                    });
                }
            }
        }

        // Check tool calls
        if let Some(limit) = self.limits.max_tool_calls {
            if self.usage.tool_calls > limit {
                critical.push(ResourceLimitExceeded::MaxToolCalls {
                    limit,
                    used: self.usage.tool_calls,
                });
            } else {
                let used_pct = usage_percent_u64(self.usage.tool_calls as u64, limit as u64);
                headroom.insert("tool_calls".to_string(), remaining_percent(used_pct));
                if used_pct > 80.0 {
                    warnings.push(ResourceLimitExceeded::MaxToolCalls {
                        limit,
                        used: self.usage.tool_calls,
                    });
                }
            }
        }

        // Check input tokens. Bounded per request, not per run: the limit is the
        // prompt/context bound, so the most recent turn's usage is what it can
        // meaningfully bound (see [`ResourceUsage`]).
        if let Some(limit) = self.limits.max_input_tokens {
            let used = self.usage.last_turn_input_tokens;
            if used > limit {
                critical.push(ResourceLimitExceeded::MaxInputTokens { limit, used });
            } else {
                let used_pct = usage_percent_u64(used, limit);
                headroom.insert("input_tokens".to_string(), remaining_percent(used_pct));
                if used_pct > 80.0 {
                    warnings.push(ResourceLimitExceeded::MaxInputTokens { limit, used });
                }
            }
        }

        // Check output tokens. Same rule: `max_output_tokens` is the
        // response bound, so it is evaluated against the last turn's output
        // rather than the run's cumulative spend.
        if let Some(limit) = self.limits.max_output_tokens {
            let used = self.usage.last_turn_output_tokens;
            if used > limit {
                critical.push(ResourceLimitExceeded::MaxOutputTokens { limit, used });
            } else {
                let used_pct = usage_percent_u64(used, limit);
                headroom.insert("output_tokens".to_string(), remaining_percent(used_pct));
                if used_pct > 80.0 {
                    warnings.push(ResourceLimitExceeded::MaxOutputTokens { limit, used });
                }
            }
        }

        // Check duration
        if let Some(limit) = self.limits.max_duration {
            if self.usage.elapsed > limit {
                critical.push(ResourceLimitExceeded::MaxDuration {
                    limit,
                    used: self.usage.elapsed,
                });
            } else {
                let remaining_ms = (limit.as_secs_f64() - self.usage.elapsed.as_secs_f64())
                    / limit.as_secs_f64()
                    * 100.0;
                headroom.insert("duration".to_string(), remaining_ms as u32);
                if remaining_ms < 20.0 {
                    warnings.push(ResourceLimitExceeded::MaxDuration {
                        limit,
                        used: self.usage.elapsed,
                    });
                }
            }
        }

        // Check memory
        if let Some(limit) = self.limits.max_memory_mb {
            if self.usage.peak_memory_mb > limit {
                critical.push(ResourceLimitExceeded::MaxMemory {
                    limit,
                    used: self.usage.peak_memory_mb,
                });
            } else {
                let used_pct = usage_percent_u64(self.usage.peak_memory_mb, limit);
                headroom.insert("memory".to_string(), remaining_percent(used_pct));
                if used_pct > 80.0 {
                    warnings.push(ResourceLimitExceeded::MaxMemory {
                        limit,
                        used: self.usage.peak_memory_mb,
                    });
                }
            }
        }

        Ok(LimitCheck {
            passed: critical.is_empty(),
            critical_violations: critical,
            warnings,
            headroom,
        })
    }

    /// Record a completed turn
    pub fn record_turn(&mut self, tokens_in: u64, tokens_out: u64) {
        self.record_turn_with_duration(tokens_in, tokens_out, Duration::ZERO);
    }

    /// Record a completed logical turn and its final response's cost.
    pub fn record_turn_with_duration(
        &mut self,
        tokens_in: u64,
        tokens_out: u64,
        duration: Duration,
    ) {
        self.record_request_with_duration(tokens_in, tokens_out, duration, true);
    }

    /// Account for a bounded continuation without completing its logical turn.
    pub fn record_continuation_request_with_duration(
        &mut self,
        tokens_in: u64,
        tokens_out: u64,
        duration: Duration,
    ) {
        self.record_request_with_duration(tokens_in, tokens_out, duration, false);
    }

    fn record_request_with_duration(
        &mut self,
        tokens_in: u64,
        tokens_out: u64,
        duration: Duration,
        completes_turn: bool,
    ) {
        if completes_turn {
            self.usage.turns = self.usage.turns.saturating_add(1);
        }
        self.usage.requests = self.usage.requests.saturating_add(1);
        self.usage.input_tokens = self.usage.input_tokens.saturating_add(tokens_in);
        self.usage.output_tokens = self.usage.output_tokens.saturating_add(tokens_out);
        // Every request updates the per-request token-limit view, even when it
        // only continues the current turn. Cumulative totals are reporting-only.
        self.usage.last_turn_input_tokens = tokens_in;
        self.usage.last_turn_output_tokens = tokens_out;

        if let Ok(mut metrics) = self.metrics.lock() {
            if completes_turn {
                metrics.turns_completed = metrics.turns_completed.saturating_add(1);
            }
            metrics.requests_completed = metrics.requests_completed.saturating_add(1);
            metrics.total_turn_duration = metrics.total_turn_duration.saturating_add(duration);
            metrics.last_turn_duration = Some(duration);
        }
    }

    /// Record a tool call attempt
    pub fn record_tool_call(&mut self, success: bool) {
        self.usage.tool_calls += 1;

        if let Ok(mut metrics) = self.metrics.lock() {
            metrics.tool_calls_attempted += 1;
            if success {
                metrics.tool_calls_succeeded += 1;
            } else {
                metrics.tool_calls_failed += 1;
            }
        }
    }

    /// Record an error
    pub fn record_error(&self) {
        if let Ok(mut metrics) = self.metrics.lock() {
            metrics.errors_encountered += 1;
        }
    }

    /// Record recovery attempt
    pub fn record_recovery_attempt(&self, success: bool) {
        if let Ok(mut metrics) = self.metrics.lock() {
            metrics.recoveries_attempted += 1;
            if success {
                metrics.recoveries_succeeded += 1;
            }
        }
    }
}

/// Get current process memory usage in MB.
///
/// **Important**: Returns the total process working set via system collector.
/// This is a process-global measurement, NOT per-agent. All concurrent agents
/// within the same process will observe the same value.
fn get_current_memory_mb() -> u64 {
    #[cfg(windows)]
    {
        return crate::lifecycle::windows_process::get_process_memory()
            .map(|bytes| bytes / (1024 * 1024))
            .unwrap_or(0);
    }
    #[cfg(not(windows))]
    0
}

/// Executor for agent runs with resource management
pub struct AgentExecutor {
    contexts: BTreeMap<String, Arc<Mutex<AgentExecutionContext>>>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl AgentExecutor {
    pub fn new() -> Self {
        Self {
            contexts: BTreeMap::new(),
        }
    }

    /// Start new execution context
    pub fn start(
        &mut self,
        agent_id: String,
        agent_type: String,
        session_id: String,
        limits: ResourceLimits,
    ) -> Result<Arc<Mutex<AgentExecutionContext>>> {
        if self.contexts.contains_key(&agent_id) {
            bail!("Execution context already exists for agent {}", agent_id);
        }
        limits.validate()?;

        let context = Arc::new(Mutex::new(AgentExecutionContext::new(
            agent_id.clone(),
            agent_type,
            session_id,
            limits,
        )));

        self.contexts.insert(agent_id, Arc::clone(&context));
        Ok(context)
    }

    /// Get execution context
    pub fn get(&self, agent_id: &str) -> Option<Arc<Mutex<AgentExecutionContext>>> {
        self.contexts.get(agent_id).cloned()
    }

    /// Remove context
    pub fn remove(&mut self, agent_id: &str) -> Option<Arc<Mutex<AgentExecutionContext>>> {
        self.contexts.remove(agent_id)
    }

    /// Cancel agent execution
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn cancel(&self, agent_id: &str) -> Result<()> {
        let context = self
            .contexts
            .get(agent_id)
            .with_context(|| format!("Agent {} not found", agent_id))?;

        context
            .lock()
            .map_err(|_| anyhow::anyhow!("execution context for {agent_id} is poisoned"))?
            .request_cancel();
        Ok(())
    }

    /// Get all active contexts
    pub fn active_contexts(&self) -> Vec<String> {
        self.contexts.keys().cloned().collect()
    }

    /// Count of active contexts
    pub fn active_count(&self) -> usize {
        self.contexts.len()
    }
}

impl Clone for AgentExecutionContext {
    fn clone(&self) -> Self {
        Self {
            agent_id: self.agent_id.clone(),
            agent_type: self.agent_type.clone(),
            session_id: self.session_id.clone(),
            limits: self.limits.clone(),
            usage: self.usage.clone(),
            start_time: self.start_time,
            cancelled: Arc::clone(&self.cancelled),
            deadline: self.deadline,
            metrics: Arc::clone(&self.metrics),
            tool_strategy: self.tool_strategy.clone(),
        }
    }
}

impl Default for AgentExecutor {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(limits: ResourceLimits) -> AgentExecutionContext {
        AgentExecutionContext::new("agent".into(), "test".into(), "session".into(), limits)
    }

    #[test]
    fn exhausted_tool_budget_preserves_memory_failure() {
        let mut context = context(ResourceLimits {
            max_tool_calls: Some(1),
            max_memory_mb: Some(8192),
            ..ResourceLimits::unlimited()
        });
        context.record_tool_call(true);
        context.usage.peak_memory_mb = 8193;
        let error = context.begin_tool_call().unwrap_err();
        assert!(matches!(
            limit_exceeded(&error).unwrap().limit(),
            ResourceLimitExceeded::MaxMemory { limit: 8192, .. }
        ));

        context.limits.max_memory_mb = None;
        let error = context.begin_tool_call().unwrap_err();
        assert_eq!(
            limit_exceeded(&error).unwrap().limit(),
            &ResourceLimitExceeded::MaxToolCalls { limit: 1, used: 1 }
        );
    }

    #[test]
    fn delayed_timeout_setup_counts_elapsed_run_time() {
        let timeout = Duration::from_secs(1);
        let mut context = context(ResourceLimits {
            max_duration: Some(timeout),
            ..ResourceLimits::unlimited()
        });
        context.start_time -= Duration::from_secs(2);
        context.set_timeout(timeout);
        assert!(context.is_deadline_exceeded());
        assert_eq!(context.time_remaining(), Some(Duration::ZERO));
    }
}
