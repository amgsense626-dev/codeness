//! The small document edits used by spinner-tip persistence.
//!
//! Run these inside update_global_config, not against a previously read cache.

use anyhow::{Context, Result};
use serde_json::{Value, json};

pub(super) fn advance(config: &mut Value) -> Result<u64> {
    let current = config
        .get("numStartups")
        .and_then(Value::as_u64)
        .context("numStartups must be a non-negative integer")?;
    let bumped = current.saturating_add(1);
    config["numStartups"] = json!(bumped);
    Ok(bumped)
}

pub(super) fn record(config: &mut Value, tip_id: &str, num_startups: u64) {
    if !config.get("tipsHistory").is_some_and(Value::is_object) {
        config["tipsHistory"] = json!({});
    }
    let current = config["tipsHistory"].get(tip_id).and_then(Value::as_u64);
    if current.is_none_or(|at| at < num_startups) {
        config["tipsHistory"][tip_id] = json!(num_startups);
    }
}

#[cfg(test)]
#[path = "../tests/tip_persistence_regressions.rs"]
mod tests;
