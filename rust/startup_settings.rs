//! Sequence the session snapshot after the workspace's trust/environment gate.
//!
//! The caller must invoke this before starting worker threads: applying the
//! environment may mutate process-global state. Headless callers have already
//! applied their environment and must not run the interactive gate again.

use anyhow::Result;

pub(crate) fn resolve_after_trust<T, S>(
    interactive: bool,
    trust: impl FnOnce() -> Result<T>,
    should_apply: impl FnOnce(&T) -> bool,
    apply_environment: impl FnOnce(),
    resolve_settings: impl FnOnce() -> Result<S>,
) -> Result<(Option<T>, S)> {
    let outcome = if interactive {
        let outcome = trust()?;
        if should_apply(&outcome) {
            apply_environment();
        }
        Some(outcome)
    } else {
        None
    };
    Ok((outcome, resolve_settings()?))
}

#[cfg(test)]
#[path = "../tests/startup_settings_regressions.rs"]
mod tests;
