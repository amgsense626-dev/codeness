//! Agent health monitoring system
//!
//! Provides health checks, status monitoring, and degradation detection
//! for running agents. Enables proactive issue detection and intervention.

use std::time::{Duration, Instant};

use crate::agent_execution::AgentExecutionContext;

/// Severity level for health issues
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Info,
    Warning,
    Error,
    Critical,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
            Self::Critical => "critical",
        }
    }
}

/// Result of a single health check
#[derive(Clone, Debug)]
pub struct HealthCheckResult {
    pub check_name: String,
    pub passed: bool,
    pub message: String,
    pub severity: Severity,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub timestamp: Instant,
    pub metadata: std::collections::BTreeMap<String, String>,
}

impl HealthCheckResult {
    pub fn ok(name: &str, message: &str) -> Self {
        Self {
            check_name: name.to_string(),
            passed: true,
            message: message.to_string(),
            severity: Severity::Info,
            timestamp: Instant::now(),
            metadata: std::collections::BTreeMap::new(),
        }
    }

    pub fn warning(name: &str, message: &str) -> Self {
        Self {
            check_name: name.to_string(),
            passed: false,
            message: message.to_string(),
            severity: Severity::Warning,
            timestamp: Instant::now(),
            metadata: std::collections::BTreeMap::new(),
        }
    }

    pub fn error(name: &str, message: &str) -> Self {
        Self {
            check_name: name.to_string(),
            passed: false,
            message: message.to_string(),
            severity: Severity::Error,
            timestamp: Instant::now(),
            metadata: std::collections::BTreeMap::new(),
        }
    }

    pub fn critical(name: &str, message: &str) -> Self {
        Self {
            check_name: name.to_string(),
            passed: false,
            message: message.to_string(),
            severity: Severity::Critical,
            timestamp: Instant::now(),
            metadata: std::collections::BTreeMap::new(),
        }
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn with_metadata(mut self, key: &str, value: &str) -> Self {
        self.metadata.insert(key.to_string(), value.to_string());
        self
    }
}

/// Overall health status
#[derive(Clone, Debug)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct HealthStatus {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub healthy: bool,
    pub checks: Vec<HealthCheckResult>,
    pub overall_score: f64, // 0-100
    pub timestamp: Instant,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl HealthStatus {
    pub fn new(checks: Vec<HealthCheckResult>) -> Self {
        let healthy = checks.iter().all(|c| c.passed);
        let score = Self::calculate_score(&checks);

        Self {
            healthy,
            checks,
            overall_score: score,
            timestamp: Instant::now(),
        }
    }

    fn calculate_score(checks: &[HealthCheckResult]) -> f64 {
        if checks.is_empty() {
            return 100.0;
        }

        let mut score: f64 = 100.0;
        for check in checks {
            if !check.passed {
                let deduction = match check.severity {
                    Severity::Info => 0.0,
                    Severity::Warning => 10.0,
                    Severity::Error => 25.0,
                    Severity::Critical => 50.0,
                };
                score -= deduction;
            }
        }

        score.max(0.0)
    }

    pub fn has_critical_issues(&self) -> bool {
        self.checks
            .iter()
            .any(|c| !c.passed && c.severity == Severity::Critical)
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn has_errors(&self) -> bool {
        self.checks
            .iter()
            .any(|c| !c.passed && c.severity >= Severity::Error)
    }

    pub fn has_warnings(&self) -> bool {
        self.checks
            .iter()
            .any(|c| !c.passed && c.severity == Severity::Warning)
    }

    pub fn issue_summary(&self) -> String {
        let mut counts = std::collections::BTreeMap::new();
        for check in &self.checks {
            if !check.passed {
                *counts.entry(check.severity).or_insert(0) += 1;
            }
        }

        let parts: Vec<String> = counts
            .iter()
            .map(|(sev, count)| format!("{} {}", count, sev.as_str()))
            .collect();

        if parts.is_empty() {
            "All checks passed".to_string()
        } else {
            parts.join(", ")
        }
    }
}

/// Health check trait
pub trait HealthCheck: Send + Sync {
    fn check(&mut self, context: &mut AgentExecutionContext) -> HealthCheckResult;
    fn name(&self) -> &str;
}

/// Check resource usage against limits
pub struct ResourceHealthCheck;

impl HealthCheck for ResourceHealthCheck {
    fn name(&self) -> &str {
        "resource_usage"
    }

    fn check(&mut self, context: &mut AgentExecutionContext) -> HealthCheckResult {
        let limit_check = match context.check_limits() {
            Ok(check) => check,
            Err(e) => {
                return HealthCheckResult::error(
                    self.name(),
                    &format!("Limit check failed: {}", e),
                );
            }
        };

        if !limit_check.critical_violations.is_empty() {
            let msg = limit_check
                .critical_violations
                .iter()
                .map(|v| v.message())
                .collect::<Vec<_>>()
                .join("; ");
            return HealthCheckResult::critical(self.name(), &msg);
        }

        if !limit_check.warnings.is_empty() {
            let msg = limit_check
                .warnings
                .iter()
                .map(|v| v.warning_message())
                .collect::<Vec<_>>()
                .join("; ");
            return HealthCheckResult::warning(self.name(), &msg);
        }

        HealthCheckResult::ok(self.name(), "Resource usage within limits")
    }
}

/// Check if agent is approaching timeout
pub struct TimeoutHealthCheck {
    warning_threshold: f64, // percentage of time remaining to trigger warning
}

impl TimeoutHealthCheck {
    pub fn new(warning_threshold_pct: f64) -> Self {
        Self {
            warning_threshold: warning_threshold_pct,
        }
    }
}

impl Default for TimeoutHealthCheck {
    fn default() -> Self {
        Self::new(20.0) // Warn when 20% time remaining
    }
}

impl HealthCheck for TimeoutHealthCheck {
    fn name(&self) -> &str {
        "timeout"
    }

    fn check(&mut self, context: &mut AgentExecutionContext) -> HealthCheckResult {
        if context.is_deadline_exceeded() {
            return HealthCheckResult::critical(self.name(), "Deadline exceeded");
        }

        if let Some(limit) = context.limits.max_duration {
            if limit.is_zero() {
                return HealthCheckResult::critical(
                    self.name(),
                    "Configured duration limit is zero",
                );
            }
            let remaining = context
                .time_remaining()
                .unwrap_or_else(|| limit.saturating_sub(context.start_time.elapsed()));
            let remaining_pct = (remaining.as_secs_f64() / limit.as_secs_f64()) * 100.0;

            if remaining_pct < self.warning_threshold {
                return HealthCheckResult::warning(
                    self.name(),
                    &format!("Approaching timeout: {:.1}% time remaining", remaining_pct),
                );
            }

            return HealthCheckResult::ok(
                self.name(),
                &format!("{:.1}% time remaining", remaining_pct),
            );
        }

        HealthCheckResult::ok(self.name(), "No timeout configured")
    }
}

/// Check error rate
pub struct ErrorRateHealthCheck {
    error_threshold: f64,    // percentage
    critical_threshold: f64, // percentage
}

impl ErrorRateHealthCheck {
    pub fn new(error_threshold: f64, critical_threshold: f64) -> Self {
        Self {
            error_threshold,
            critical_threshold,
        }
    }
}

impl Default for ErrorRateHealthCheck {
    fn default() -> Self {
        Self::new(20.0, 50.0) // Warn at 20%, critical at 50%
    }
}

impl HealthCheck for ErrorRateHealthCheck {
    fn name(&self) -> &str {
        "error_rate"
    }

    fn check(&mut self, context: &mut AgentExecutionContext) -> HealthCheckResult {
        let metrics = match context.metrics.lock() {
            Ok(m) => m,
            Err(_) => return HealthCheckResult::error(self.name(), "Failed to lock metrics"),
        };

        let total_ops = metrics.turns_completed + metrics.tool_calls_attempted;
        if total_ops == 0 {
            return HealthCheckResult::ok(self.name(), "No operations yet");
        }

        let error_rate = (metrics.errors_encountered as f64 / total_ops as f64) * 100.0;

        if error_rate >= self.critical_threshold {
            return HealthCheckResult::critical(
                self.name(),
                &format!("Critical error rate: {:.1}%", error_rate),
            );
        }

        if error_rate >= self.error_threshold {
            return HealthCheckResult::warning(
                self.name(),
                &format!("High error rate: {:.1}%", error_rate),
            );
        }

        HealthCheckResult::ok(self.name(), &format!("Error rate: {:.1}%", error_rate))
    }
}

/// Check response time degradation
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ResponseTimeHealthCheck {
    baseline: Option<Duration>,
    degradation_threshold: f64, // multiplier
}

impl ResponseTimeHealthCheck {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(degradation_threshold: f64) -> Self {
        Self {
            baseline: None,
            degradation_threshold,
        }
    }
}

impl Default for ResponseTimeHealthCheck {
    fn default() -> Self {
        Self::new(2.0) // Warn if response time 2x baseline
    }
}

impl HealthCheck for ResponseTimeHealthCheck {
    fn name(&self) -> &str {
        "response_time"
    }

    fn check(&mut self, context: &mut AgentExecutionContext) -> HealthCheckResult {
        let metrics = match context.metrics.lock() {
            Ok(metrics) => metrics,
            Err(_) => return HealthCheckResult::error(self.name(), "Failed to lock metrics"),
        };
        let Some(last) = metrics.last_turn_duration else {
            return HealthCheckResult::ok(self.name(), "No completed turns yet");
        };
        let baseline = *self.baseline.get_or_insert(last);
        if baseline.is_zero() {
            return HealthCheckResult::ok(self.name(), &format!("Last response: {:?}", last));
        }
        let ratio = last.as_secs_f64() / baseline.as_secs_f64();
        if ratio >= self.degradation_threshold {
            return HealthCheckResult::warning(
                self.name(),
                &format!(
                    "Response time degraded {:.1}x from {:?} to {:?}",
                    ratio, baseline, last
                ),
            );
        }
        HealthCheckResult::ok(self.name(), &format!("Last response: {:?}", last))
    }
}

/// Check memory usage
pub struct MemoryHealthCheck {
    warning_threshold: f64,  // percentage of limit
    critical_threshold: f64, // percentage of limit
}

impl MemoryHealthCheck {
    pub fn new(warning_threshold: f64, critical_threshold: f64) -> Self {
        Self {
            warning_threshold,
            critical_threshold,
        }
    }
}

impl Default for MemoryHealthCheck {
    fn default() -> Self {
        Self::new(80.0, 95.0)
    }
}

impl HealthCheck for MemoryHealthCheck {
    fn name(&self) -> &str {
        "memory"
    }

    fn check(&mut self, context: &mut AgentExecutionContext) -> HealthCheckResult {
        if let Some(limit) = context.limits.max_memory_mb {
            // A zero limit cannot be evaluated: the division below would be
            // NaN (0/0) or infinite and every comparison would silently fall
            // through to the "ok" arm. Report the misconfiguration instead of
            // rendering "Memory usage: NaN%".
            if limit == 0 {
                return HealthCheckResult::critical(self.name(), "Configured memory limit is zero");
            }
            let used = context.usage.peak_memory_mb;
            let usage_pct = (used as f64 / limit as f64) * 100.0;

            if usage_pct >= self.critical_threshold {
                return HealthCheckResult::critical(
                    self.name(),
                    &format!(
                        "Critical memory usage: {:.1}% ({}MB/{}MB)",
                        usage_pct, used, limit
                    ),
                );
            }

            if usage_pct >= self.warning_threshold {
                return HealthCheckResult::warning(
                    self.name(),
                    &format!(
                        "High memory usage: {:.1}% ({}MB/{}MB)",
                        usage_pct, used, limit
                    ),
                );
            }

            return HealthCheckResult::ok(
                self.name(),
                &format!("Memory usage: {:.1}% ({}MB/{}MB)", usage_pct, used, limit),
            );
        }

        HealthCheckResult::ok(self.name(), "No memory limit configured")
    }
}

/// Composite health check that runs multiple checks
pub struct CompositeHealthCheck {
    checks: Vec<Box<dyn HealthCheck>>,
}

impl CompositeHealthCheck {
    pub fn new() -> Self {
        Self { checks: Vec::new() }
    }

    pub fn add_check(mut self, check: Box<dyn HealthCheck>) -> Self {
        self.checks.push(check);
        self
    }

    pub fn with_defaults() -> Self {
        Self::new()
            .add_check(Box::new(ResourceHealthCheck))
            .add_check(Box::new(TimeoutHealthCheck::default()))
            .add_check(Box::new(ErrorRateHealthCheck::default()))
            .add_check(Box::new(MemoryHealthCheck::default()))
    }

    pub fn check_all(&mut self, context: &mut AgentExecutionContext) -> HealthStatus {
        let results: Vec<HealthCheckResult> = self
            .checks
            .iter_mut()
            .map(|check| check.check(context))
            .collect();

        HealthStatus::new(results)
    }
}

impl Default for CompositeHealthCheck {
    fn default() -> Self {
        Self::with_defaults()
    }
}

/// Health monitor that tracks status over time
pub struct HealthMonitor {
    checker: CompositeHealthCheck,
    history: Vec<HealthStatus>,
    max_history: usize,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl HealthMonitor {
    pub fn new(checker: CompositeHealthCheck) -> Self {
        Self {
            checker,
            history: Vec::new(),
            max_history: 100,
        }
    }

    pub fn check(&mut self, context: &mut AgentExecutionContext) -> HealthStatus {
        let status = self.checker.check_all(context);

        self.history.push(status.clone());

        // Trim history
        if self.history.len() > self.max_history {
            let excess = self.history.len() - self.max_history;
            self.history.drain(0..excess);
        }

        status
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn latest_status(&self) -> Option<&HealthStatus> {
        self.history.last()
    }

    pub fn is_degrading(&self) -> bool {
        if self.history.len() < 3 {
            return false;
        }

        let recent: Vec<f64> = self
            .history
            .iter()
            .rev()
            .take(3)
            .map(|s| s.overall_score)
            .collect();

        // Check if score is consistently decreasing
        recent.windows(2).all(|w| w[0] < w[1])
    }

    pub fn average_score(&self) -> f64 {
        if self.history.is_empty() {
            return 100.0;
        }

        let sum: f64 = self.history.iter().map(|s| s.overall_score).sum();
        sum / self.history.len() as f64
    }

    pub fn health_trend(&self) -> &str {
        if self.history.len() < 2 {
            return "stable";
        }

        let recent_count = self.history.len().min(5);
        let recent_avg = self
            .history
            .iter()
            .rev()
            .take(recent_count)
            .map(|s| s.overall_score)
            .sum::<f64>()
            / recent_count as f64;

        let overall_avg = self.average_score();

        if recent_avg > overall_avg + 10.0 {
            "improving"
        } else if recent_avg < overall_avg - 10.0 {
            "degrading"
        } else {
            "stable"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{HealthCheckResult, HealthStatus, Severity};

    #[test]
    fn empty_and_all_passed_checks_have_full_health_score() {
        let empty = HealthStatus::new(Vec::new());
        assert!(empty.healthy);
        assert_eq!(empty.overall_score, 100.0);

        let passed = HealthStatus::new(vec![
            HealthCheckResult::ok("resource", "ok"),
            HealthCheckResult {
                check_name: "configured-warning".to_string(),
                passed: true,
                message: "the check passed despite its severity label".to_string(),
                severity: Severity::Critical,
                timestamp: std::time::Instant::now(),
                metadata: Default::default(),
            },
        ]);
        assert!(passed.healthy);
        assert_eq!(passed.overall_score, 100.0);
    }

    #[test]
    fn failed_checks_deduct_only_their_severity_weight() {
        let cases = [
            (Severity::Info, 100.0),
            (Severity::Warning, 90.0),
            (Severity::Error, 75.0),
            (Severity::Critical, 50.0),
        ];

        for (severity, expected_score) in cases {
            let score = HealthStatus::new(vec![HealthCheckResult {
                check_name: "generated-check".to_string(),
                passed: false,
                message: "failed".to_string(),
                severity,
                timestamp: std::time::Instant::now(),
                metadata: Default::default(),
            }]);
            assert!(!score.healthy, "{severity:?}");
            assert_eq!(score.overall_score, expected_score, "{severity:?}");
            assert!((0.0..=100.0).contains(&score.overall_score));
        }

        let mixed = HealthStatus::new(vec![
            HealthCheckResult::warning("warning", "failed"),
            HealthCheckResult::error("error", "failed"),
            HealthCheckResult::critical("critical", "failed"),
            HealthCheckResult {
                check_name: "ignored-passed".to_string(),
                passed: true,
                message: "passed despite warning severity".to_string(),
                severity: Severity::Warning,
                timestamp: std::time::Instant::now(),
                metadata: Default::default(),
            },
        ]);
        assert_eq!(mixed.overall_score, 15.0);
        assert!((0.0..=100.0).contains(&mixed.overall_score));
    }

    #[test]
    fn repeated_critical_failures_clamp_score_at_zero() {
        let checks = (0..7)
            .map(|index| HealthCheckResult::critical("critical", &format!("failure {index}")))
            .collect();
        let status = HealthStatus::new(checks);

        assert!(!status.healthy);
        assert_eq!(status.overall_score, 0.0);
        assert!((0.0..=100.0).contains(&status.overall_score));
    }
}
