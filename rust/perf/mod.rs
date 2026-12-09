//! Performance monitoring system for codeness
//!
//! Provides real-time metrics collection, historical storage, visualization,
//! alerting, and diagnostic tools for identifying performance bottlenecks.
//!
//! # Architecture
//!
//! The monitoring system consists of:
//!
//! - **Metrics**: CPU, memory, response time, event counts (see `metrics` module)
//! - **Storage**: Time-series data storage with retention policies (see `storage` module)
//! - **Dashboard**: Unicode-based TUI dashboard (see `dashboard` module)
//! - **Alerting**: Threshold-based alerts with configurable rules (see `alerting` module)
//! - **Diagnostics**: Hotspot identification and memory analysis (see `diagnostic` module)
//!
//! # Usage
//!
//! ```rust,no_run
//! use codeness::perf::{MetricsCollector, Dashboard, AlertingConfig};
//!
//! let mut collector = MetricsCollector::new();
//! let dashboard = Dashboard::new();
//! let alerts = AlertingConfig::default();
//!
//! // Periodic collection
//! collector.collect().await;
//! dashboard.render(&collector);
//! alerts.check(&collector);
//! ```

pub mod alerting;
pub mod dashboard;
pub mod diagnostic;
mod examples;
// The probes use binary-crate modules, so they are opt-in: the standalone
// `tests/perf_diagnostics.rs` harness mounts this file under a different crate
// root where `crate::api` and friends do not exist.
#[cfg(all(test, feature = "hot-path-probes"))]
mod hot_paths;
pub mod metrics;
pub mod storage;
pub mod system_collector;

pub use alerting::{AlertingConfig, AlertingSystem};
pub use dashboard::Dashboard;
pub use diagnostic::DiagnosticEngine;
pub use metrics::{MetricsCollector, PerformanceMetrics};
pub use storage::{MetricsStore, StorageConfig};
pub use system_collector::SystemCollector;

use std::time::{SystemTime, UNIX_EPOCH};

/// Represents a snapshot of system performance at a point in time.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PerformanceSnapshot {
    pub timestamp: u64,
    pub metrics: PerformanceMetrics,
}

impl PerformanceSnapshot {
    /// Create a new snapshot with current timestamp
    pub fn now(metrics: PerformanceMetrics) -> Self {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        Self { timestamp, metrics }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_snapshot_creation() {
        let metrics = PerformanceMetrics::default();
        let snapshot = PerformanceSnapshot::now(metrics.clone());
        assert!(snapshot.timestamp > 0);
        assert_eq!(snapshot.metrics, metrics);
    }
}
