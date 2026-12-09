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

    /// Set execution timeout
    pub fn set_timeout(&mut self, duration: Duration) {
        self.deadline = Some(Instant::now() + duration);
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
        self.refresh_runtime_usage();
        if let Some(limit) = self.limits.max_tool_calls
            && self.usage.tool_calls >= limit
        {
            return Err(limit_reached(ResourceLimitExceeded::MaxToolCalls {
                limit,
                used: self.usage.tool_calls,
            }));
        }
        self.ensure_no_critical_limits()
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
        return crate::perf::system_collector::windows::get_process_memory()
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

    #[test]
    fn test_resource_limits_presets() {
        let default = ResourceLimits::default();
        assert!(default.max_turns.is_some());
        assert!(default.max_duration.is_some());

        let unlimited = ResourceLimits::unlimited();
        assert!(unlimited.max_turns.is_none());
        assert!(unlimited.max_duration.is_none());

        let strict = ResourceLimits::strict();
        assert!(strict.max_turns.is_some());
        assert!(strict.max_turns.unwrap() < default.max_turns.unwrap());
    }

    /// The production default must not cap a request below the model's own
    /// context window.
    ///
    /// A fixed 400k input cap killed a healthy child on a 1M-window deployment:
    /// an OpenAI-compatible wire reports the whole prompt as `input_tokens`, so
    /// the first turn past 400k became "Maximum input tokens exceeded" instead
    /// of a normal turn. The model window (plus auto-compaction) is the real
    /// bound; callers that want a per-request cap still set one explicitly.
    #[test]
    fn the_default_limits_do_not_cap_a_large_context_request() {
        assert_eq!(ResourceLimits::default().max_input_tokens, None);
        // An explicit cap is still enforced, so the limit itself is untouched.
        assert_eq!(ResourceLimits::strict().max_input_tokens, Some(100_000));

        let mut context = AgentExecutionContext::new(
            "agent-big".to_string(),
            "general-purpose".to_string(),
            "session-big".to_string(),
            ResourceLimits::default(),
        );
        context.record_turn(800_000, 1_000);
        let check = context.check_limits().unwrap();
        assert!(
            !check
                .critical_violations
                .iter()
                .any(|violation| matches!(violation, ResourceLimitExceeded::MaxInputTokens { .. })),
            "an 800k-token turn must not be a critical violation: {:?}",
            check.critical_violations
        );
    }

    #[test]
    fn validate_rejects_a_zero_turn_cap_before_the_first_turn() {
        let limits = ResourceLimits {
            max_turns: Some(0),
            ..ResourceLimits::default()
        };
        let error = limits.validate().unwrap_err();
        assert!(
            error
                .to_string()
                .contains("maximum agent turns must be greater than zero"),
            "{error}"
        );
        // `None` remains the unbounded arm.
        assert!(
            ResourceLimits {
                max_turns: None,
                ..limits
            }
            .validate()
            .is_ok()
        );
    }

    #[test]
    fn test_resource_usage() {
        let usage = ResourceUsage {
            input_tokens: 100,
            output_tokens: 50,
            ..Default::default()
        };

        assert_eq!(usage.total_tokens(), 150);
    }

    #[test]
    fn test_limit_exceeded_messages() {
        let exceeded = ResourceLimitExceeded::MaxTurns {
            limit: 10,
            used: 15,
        };
        let msg = exceeded.message();
        assert!(msg.contains("15"));
        assert!(msg.contains("10"));
    }

    /// A warning is emitted before the limit is crossed, so it must not use the
    /// "exceeded" wording the hard stop uses. Both strings still name the limit
    /// and its counts.
    #[test]
    fn warning_message_never_claims_the_limit_was_exceeded() {
        let warning = ResourceLimitExceeded::MaxToolCalls {
            limit: 100,
            used: 81,
        };
        let message = warning.warning_message();
        assert!(message.contains("Approaching"), "{message}");
        assert!(!message.contains("exceeded"), "{message}");
        assert!(message.contains("81"), "{message}");
        assert!(message.contains("100"), "{message}");

        for warning in [
            ResourceLimitExceeded::MaxTurns { limit: 10, used: 9 },
            ResourceLimitExceeded::MaxInputTokens {
                limit: 1000,
                used: 900,
            },
            ResourceLimitExceeded::MaxOutputTokens {
                limit: 1000,
                used: 900,
            },
            ResourceLimitExceeded::MaxDuration {
                limit: Duration::from_secs(10),
                used: Duration::from_secs(9),
            },
            ResourceLimitExceeded::MaxMemory {
                limit: 100,
                used: 90,
            },
        ] {
            let message = warning.warning_message();
            assert!(message.starts_with("Approaching"), "{message}");
            assert!(!message.contains("exceeded"), "{message}");
        }
    }

    #[test]
    fn test_execution_context_creation() {
        let ctx = AgentExecutionContext::new(
            "agent1".to_string(),
            "general-purpose".to_string(),
            "session1".to_string(),
            ResourceLimits::default(),
        );

        assert_eq!(ctx.agent_id, "agent1");
        assert!(!ctx.is_cancelled());
        assert!(!ctx.is_deadline_exceeded());
    }

    #[test]
    fn test_cancellation() {
        let ctx = AgentExecutionContext::new(
            "agent1".to_string(),
            "general-purpose".to_string(),
            "session1".to_string(),
            ResourceLimits::default(),
        );

        assert!(!ctx.is_cancelled());
        ctx.request_cancel();
        assert!(ctx.is_cancelled());
    }

    #[test]
    fn test_timeout() {
        let mut ctx = AgentExecutionContext::new(
            "agent1".to_string(),
            "general-purpose".to_string(),
            "session1".to_string(),
            ResourceLimits::default(),
        );

        ctx.set_timeout(Duration::from_secs(5));
        assert!(ctx.deadline.is_some());
        assert!(!ctx.is_deadline_exceeded());
    }

    #[test]
    fn test_limit_check() {
        let mut ctx = AgentExecutionContext::new(
            "agent1".to_string(),
            "general-purpose".to_string(),
            "session1".to_string(),
            ResourceLimits {
                max_turns: Some(10),
                ..ResourceLimits::default()
            },
        );

        ctx.usage.turns = 5;
        let check = ctx.check_limits().unwrap();
        assert!(check.is_ok());

        ctx.usage.turns = 15;
        let check = ctx.check_limits().unwrap();
        assert!(!check.is_ok());
        assert!(!check.critical_violations.is_empty());
    }

    #[test]
    fn test_executor() {
        let mut executor = AgentExecutor::new();

        let ctx = executor
            .start(
                "agent1".to_string(),
                "general-purpose".to_string(),
                "session1".to_string(),
                ResourceLimits::default(),
            )
            .unwrap();

        assert_eq!(executor.active_count(), 1);
        assert_eq!(executor.active_contexts(), vec!["agent1"]);

        executor.cancel("agent1").unwrap();
        assert!(ctx.lock().unwrap().is_cancelled());

        executor.remove("agent1");
        assert_eq!(executor.active_count(), 0);
    }

    /// Comparing an explicit output bound against the run's cumulative output
    /// killed a healthy multi-turn subagent
    /// once its total crossed 16k ("Maximum output tokens exceeded"). The bound
    /// is per response — the same axis as the provider's own `max_tokens` — so
    /// seventeen 1k-output turns must not trip it, while one oversized response
    /// must.
    #[test]
    fn token_limits_bound_a_single_response_not_the_run_total() {
        let mut ctx = AgentExecutionContext::new(
            "agent1".to_string(),
            "general-purpose".to_string(),
            "session1".to_string(),
            ResourceLimits {
                max_output_tokens: Some(16_000),
                max_turns: None,
                max_duration: None,
                max_memory_mb: None,
                ..ResourceLimits::default()
            },
        );

        for _ in 0..17 {
            ctx.record_turn(10_000, 1_000);
            ctx.begin_turn()
                .expect("a per-response token bound must not end the run");
            let check = ctx.check_limits().unwrap();
            assert!(
                check.critical_violations.is_empty(),
                "cumulative spend {}in/{}out must not violate the per-response bound",
                ctx.usage.input_tokens,
                ctx.usage.output_tokens
            );
        }
        assert!(
            ctx.usage.output_tokens > 16_000,
            "the totals really accumulated past the per-response bound"
        );

        // One oversized response IS the violation, and it stays typed.
        ctx.record_turn(0, 20_000);
        let error = ctx.begin_turn().unwrap_err();
        let limit = limit_exceeded(&error).expect("a limit stop must stay typed");
        assert_eq!(
            limit.limit(),
            &ResourceLimitExceeded::MaxOutputTokens {
                limit: 16_000,
                used: 20_000
            }
        );
        // The Display text names the limit and shows used/allowed counts.
        assert_eq!(
            error.to_string(),
            "Agent resource limit exceeded: output tokens (used 20000 of 16000 allowed)"
        );

        // Same rule for the prompt side. The default carries NO input cap —
        // the model's context window is the real bound, and a fixed 400k cap
        // sits below a 1M deployment's window — so the per-response rule is
        // exercised through an explicit bound here.
        let mut ctx = AgentExecutionContext::new(
            "agent2".to_string(),
            "general-purpose".to_string(),
            "session1".to_string(),
            ResourceLimits {
                max_turns: None,
                max_duration: None,
                max_memory_mb: None,
                ..ResourceLimits::default()
            },
        );
        assert_eq!(ctx.limits.max_input_tokens, None);
        for _ in 0..5 {
            ctx.record_turn(30_000, 10);
        }
        assert!(ctx.usage.input_tokens > 100_000);
        assert!(ctx.check_limits().unwrap().critical_violations.is_empty());
        ctx.record_turn(400_001, 10);
        assert!(
            ctx.check_limits().unwrap().critical_violations.is_empty(),
            "the default must not cap the prompt below the model window"
        );
        ctx.limits.max_input_tokens = Some(400_000);
        assert!(
            ctx.check_limits()
                .unwrap()
                .critical_violations
                .iter()
                .any(|violation| matches!(violation, ResourceLimitExceeded::MaxInputTokens { .. })),
            "an explicit input cap still bounds one response"
        );
    }

    #[test]
    fn default_output_limit_accepts_the_model_reply_and_explicit_limits_still_apply() {
        let mut context = AgentExecutionContext::new(
            "large-output".into(),
            "general-purpose".into(),
            "session".into(),
            ResourceLimits {
                max_memory_mb: None,
                ..ResourceLimits::default()
            },
        );
        context.record_turn(30, 64_000);
        assert!(
            context
                .check_limits()
                .unwrap()
                .critical_violations
                .is_empty()
        );

        context.limits.max_output_tokens = Some(16_000);
        context.record_turn(30, 20_000);
        let error = context.begin_tool_call().unwrap_err();
        assert_eq!(
            limit_exceeded(&error).unwrap().limit(),
            &ResourceLimitExceeded::MaxOutputTokens {
                limit: 16_000,
                used: 20_000,
            }
        );
        context.record_turn(30, 16_000);
        assert!(context.begin_tool_call().is_ok());
        assert_eq!(ResourceLimits::strict().max_output_tokens, Some(4_000));
    }

    /// A turn/tool-call stop stays available as a typed cause so the subagent
    /// loop can answer the rest of a batch instead of failing the run.
    #[test]
    fn a_tool_call_cap_stop_is_typed() {
        let mut ctx = AgentExecutionContext::new(
            "agent1".to_string(),
            "general-purpose".to_string(),
            "session1".to_string(),
            ResourceLimits {
                max_tool_calls: Some(1),
                ..ResourceLimits::default()
            },
        );
        ctx.begin_tool_call()
            .expect("the first call is inside the cap");
        ctx.record_tool_call(true);
        let error = ctx.begin_tool_call().unwrap_err();
        let limit = limit_exceeded(&error).expect("typed");
        assert_eq!(
            limit.limit(),
            &ResourceLimitExceeded::MaxToolCalls { limit: 1, used: 1 }
        );
        assert!(
            error
                .to_string()
                .contains("Agent resource limit exceeded: tool calls"),
            "{error}"
        );
    }

    /// The cap is inclusive: `begin_turn` refuses the (limit + 1)-th turn and
    /// the refusal is typed, not a bare string.
    #[test]
    fn the_turn_cap_is_typed_and_refuses_the_turn_after_the_last() {
        let mut ctx = AgentExecutionContext::new(
            "agent1".to_string(),
            "general-purpose".to_string(),
            "session1".to_string(),
            ResourceLimits {
                max_turns: Some(2),
                max_duration: None,
                max_memory_mb: None,
                ..ResourceLimits::default()
            },
        );
        for _ in 0..2 {
            ctx.begin_turn().unwrap();
            ctx.record_turn(1, 1);
        }
        let error = ctx.begin_turn().unwrap_err();
        let limit = limit_exceeded(&error).expect("typed");
        assert_eq!(
            limit.limit(),
            &ResourceLimitExceeded::MaxTurns { limit: 2, used: 2 }
        );
    }
}
