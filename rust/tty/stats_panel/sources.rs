use super::*;
use crate::session::{Session, SessionStore};
use crate::stats_aggregate::{
    ModelUsage, ProcessOptions, StatsClock, get_all_session_files, process_session_files,
    processed_stats_to_claude_code_stats,
};
use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
};

/// Date filters select sessions by start day, never by the date of their last response.
#[derive(Clone, Debug, Default)]
pub(super) struct NativeStats {
    pub sessions: u64,
    pub messages: u64,
    pub checkpoints: u64,
    pub unmetered: u64,
    pub usage: BTreeMap<String, ModelUsage>,
}

impl NativeStats {
    fn add(&mut self, session: &Session) {
        self.sessions += 1;
        self.messages += session.messages.len() as u64;
        self.checkpoints += session.checkpoints.len() as u64;
        // Forks inherit the parent's accounting snapshot; it is not independent usage.
        let buckets = session
            .metadata
            .cost_state
            .as_ref()
            .map(|cost| &cost.model_usage);
        if session.forked_from.is_some() || buckets.is_none_or(|b| b.is_empty()) {
            if session.forked_from.is_some()
                || session.metadata.last_usage.is_some()
                || session
                    .metadata
                    .cost_state
                    .as_ref()
                    .is_some_and(|s| !s.is_empty())
                || !session.messages.is_empty()
                || session.rich_history.iter().any(|m| m.role == "assistant")
            {
                self.unmetered += 1;
            }
            return;
        }
        for (name, model) in buckets.into_iter().flatten() {
            let key = if name.trim().is_empty() {
                "(unattributed)"
            } else {
                name
            };
            let entry = self.usage.entry(key.to_owned()).or_default();
            entry.input_tokens = entry.input_tokens.saturating_add(model.input_tokens);
            entry.output_tokens = entry.output_tokens.saturating_add(model.output_tokens);
            entry.cache_read_input_tokens = entry
                .cache_read_input_tokens
                .saturating_add(model.cache_read_input_tokens);
            entry.cache_creation_input_tokens = entry
                .cache_creation_input_tokens
                .saturating_add(model.cache_creation_input_tokens);
            entry.cost_usd += model.cost_usd;
        }
    }

    pub fn total_tokens(&self) -> u64 {
        super::report::total_tokens(&self.usage)
    }
}

#[derive(Clone, Debug)]
pub(super) struct Sources {
    native: [NativeStats; 3],
    legacy_home: Option<PathBuf>,
    // A persisted legacy cache may contain the mirrors too. When exclusions are
    // needed, aggregate the remaining originals instead of subtracting estimates.
    originals: Option<Vec<PathBuf>>,
    pub native_unavailable: bool,
}

fn index(range: StatsDateRange) -> usize {
    match range {
        StatsDateRange::All => 0,
        StatsDateRange::SevenDays => 1,
        StatsDateRange::ThirtyDays => 2,
    }
}

impl Sources {
    pub fn load(store: Option<&SessionStore>, legacy_home: Option<PathBuf>) -> Self {
        let mut native: [NativeStats; 3] = Default::default();
        let from7 = SystemClock.range_start_date(7);
        let from30 = SystemClock.range_start_date(30);
        let mut ids = HashSet::new();
        let native_unavailable = store.is_none_or(|store| {
            store
                .visit_for_stats(|session| {
                    // Imports are projections of an authoritative JSONL, not extra Rust sessions.
                    if session.metadata.migration_source.is_some() {
                        return;
                    }
                    let Some(time) = i64::try_from(session.created_at)
                        .ok()
                        .and_then(chrono::DateTime::from_timestamp_millis)
                    else {
                        return;
                    };
                    let day = crate::stats_aggregate::to_date_string(&time);
                    native[0].add(&session);
                    if day >= from7 {
                        native[1].add(&session);
                    }
                    if day >= from30 {
                        native[2].add(&session);
                    }
                    ids.insert(session.id);
                })
                .is_err()
        });
        let originals = legacy_home
            .as_ref()
            .filter(|_| !ids.is_empty())
            .and_then(|home| {
                let mut files = get_all_session_files(&home.join("projects"));
                let count = files.len();
                files.retain(|f| {
                    f.parent()
                        .and_then(Path::file_name)
                        .is_some_and(|p| p == "subagents")
                        || !f
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .is_some_and(|id| ids.contains(id))
                });
                (files.len() != count).then_some(files)
            });
        Self {
            native,
            legacy_home,
            originals,
            native_unavailable,
        }
    }

    pub fn native(&self, range: StatsDateRange) -> &NativeStats {
        &self.native[index(range)]
    }

    pub fn legacy(&self, range: StatsDateRange) -> ClaudeCodeStats {
        if let Some(files) = &self.originals {
            let from_date = match range {
                StatsDateRange::All => None,
                StatsDateRange::SevenDays => Some(SystemClock.range_start_date(7)),
                StatsDateRange::ThirtyDays => Some(SystemClock.range_start_date(30)),
            };
            return processed_stats_to_claude_code_stats(
                &process_session_files(
                    files,
                    &ProcessOptions {
                        from_date,
                        to_date: None,
                    },
                    &SystemClock,
                ),
                &SystemClock,
            );
        }
        self.legacy_home
            .as_ref()
            .map(|home| {
                load_legacy_stats_from(
                    &home.join("projects"),
                    &home.join("stats-cache.json"),
                    range,
                )
            })
            .unwrap_or_default()
    }
}

















































































































































 
