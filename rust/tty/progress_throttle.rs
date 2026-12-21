//! Per-tool SDK progress throttling shared by the viewport and live reporters.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// SDK forwarding interval from legacy `utils/queryHelpers.ts`.
const TOOL_PROGRESS_THROTTLE_MS: u64 = 30_000;
const MAX_TOOL_PROGRESS_ENTRIES: usize = 100;

#[derive(Clone, Debug, Default)]
pub struct ProgressThrottle {
    emitted: VecDeque<(String, Instant)>,
}

impl ProgressThrottle {
    /// Only emitted frames refresh the window and eviction order.
    pub fn should_emit(&mut self, key: &str, now: Instant) -> bool {
        if let Some((_, last)) = self.emitted.iter().find(|(tracked, _)| tracked == key)
            && now.saturating_duration_since(*last)
                < Duration::from_millis(TOOL_PROGRESS_THROTTLE_MS)
        {
            return false;
        }
        self.emitted.retain(|(tracked, _)| tracked != key);
        if self.tracked_keys() >= MAX_TOOL_PROGRESS_ENTRIES {
            self.emitted.pop_front();
        }
        self.emitted.push_back((key.to_owned(), now));
        true
    }

    pub fn tracked_keys(&self) -> usize {
        self.emitted.len()
    }
}
