//! Command execution statistics and analytics.

use serde::{Deserialize, Serialize};

/// Statistics for a command pattern.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct CommandStats {
    pub command_pattern: String,
    pub total_runs: i64,
    pub success_runs: i64,
    pub failed_runs: i64,
    pub avg_duration_ms: Option<i64>,
    pub last_run: i64,
    pub first_run: i64,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl CommandStats {
    /// Percentage of known exit codes that were zero; 0.0 if none were recorded.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn success_rate(&self) -> f64 {
        let known_outcomes = self.success_runs + self.failed_runs;
        if known_outcomes == 0 {
            0.0
        } else {
            (self.success_runs as f64 / known_outcomes as f64) * 100.0
        }
    }

    /// Format duration for display.
    pub fn format_duration(&self) -> String {
        match self.avg_duration_ms {
            Some(ms) if ms < 1000 => format!("{}ms", ms),
            Some(ms) if ms < 60000 => format!("{:.1}s", ms as f64 / 1000.0),
            Some(ms) => format!("{:.1}m", ms as f64 / 60000.0),
            None => "N/A".to_string(),
        }
    }

    /// Format timestamp for display.
    pub fn format_last_run(&self) -> String {
        use chrono::{DateTime, Local, Utc};
        let dt = DateTime::<Utc>::from_timestamp_millis(self.last_run).unwrap_or_default();
        let local: DateTime<Local> = dt.into();
        local.format("%Y-%m-%d %H:%M").to_string()
    }
}

/// Get top commands sorted by frequency.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_top_commands(stats: Vec<CommandStats>, limit: usize) -> Vec<CommandStats> {
    let mut sorted = stats;
    sorted.sort_by(|a, b| {
        b.total_runs
            .cmp(&a.total_runs)
            .then_with(|| b.last_run.cmp(&a.last_run))
    });
    sorted.truncate(limit);
    sorted
}













































 
