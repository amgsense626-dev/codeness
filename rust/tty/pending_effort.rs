use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::api::{EffortReport, RichOptions};
use crate::model_runtime::EffortEnv;

const LEVELS: [&str; 7] = ["none", "low", "medium", "high", "xhigh", "max", "auto"];
const USAGE: &str = "Usage: /effort none|low|medium|high|xhigh|max|auto|status (next request)";

#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct RequestEffort {
    pub(crate) level: Option<String>,
    pub(crate) thinking: Option<String>,
    pub(crate) budget: Option<u64>,
}

impl RequestEffort {
    fn apply(&self, options: &mut RichOptions) {
        options.reasoning_effort.clone_from(&self.level);
        options.thinking_mode.clone_from(&self.thinking);
        options.thinking_budget_tokens = self.budget;
    }
}

// The request triple the session last sent (or is about to send). `/btw`
// answers from the slash dispatcher, which has no `ToolRegistry`, so the
// busy-effort seam publishes the exact fields a normal turn uses here and the
// side-question runner reads them back. Thread-local because both ends run on
// the TUI/print loop's thread; it also keeps parallel unit tests from seeing
// each other's session.
thread_local! {
    static SESSION_EFFORT: std::cell::RefCell<Option<RequestEffort>> =
        const { std::cell::RefCell::new(None) };
}

pub(crate) fn publish_session_effort(fields: &RequestEffort) {
    SESSION_EFFORT.with(|slot| *slot.borrow_mut() = Some(fields.clone()));
}

pub(crate) fn session_request_effort() -> Option<RequestEffort> {
    SESSION_EFFORT.with(|slot| slot.borrow().clone())
}

#[derive(Debug, Default)]
pub(crate) struct EffortMirror {
    session: RequestEffort,
    env: Option<EffortEnv>,
    thinking_disabled: bool,
    reports: BTreeMap<RequestEffort, EffortReport>,
}

impl EffortMirror {
    pub(crate) fn capture(
        session: RequestEffort,
        report: impl Fn(&RichOptions) -> EffortReport,
        managed_effort: Option<EffortEnv>,
    ) -> Self {
        publish_session_effort(&session);
        Self::new(
            session,
            managed_effort,
            std::env::var("CLAUDE_CODE_DISABLE_THINKING")
                .is_ok_and(|v| crate::config::is_env_truthy(&v)),
            report,
        )
    }

    pub(super) fn new(
        session: RequestEffort,
        env: Option<EffortEnv>,
        thinking_disabled: bool,
        report: impl Fn(&RichOptions) -> EffortReport,
    ) -> Self {
        let mut mirror = Self {
            session,
            env,
            thinking_disabled,
            reports: BTreeMap::new(),
        };
        // The keyboard has no provider client. Preview its finite set of choices through the
        // actual adapter, including max clamping, switch-only gateways, budgets and custom bodies.
        //
        // The session's own level is part of that set. A numeric
        // `CLAUDE_CODE_EFFORT_LEVEL` (or an ant session value) is not one of the
        // named choices below, and without an entry `feedback`/`next_change` would
        // fall back to `Unavailable` for a level that is on the wire.
        let extra = mirror
            .session
            .level
            .clone()
            .filter(|level| !LEVELS.contains(&level.as_str()));
        let mut levels: Vec<Option<&str>> = std::iter::once(None).chain(LEVELS.map(Some)).collect();
        if let Some(level) = extra.as_deref() {
            levels.push(Some(level));
        }
        for level in levels {
            for enabled in [None, Some(false), Some(true)] {
                let fields = mirror.resolve(level, enabled);
                mirror.reports.entry(fields).or_insert_with_key(|fields| {
                    let mut options = RichOptions::default();
                    fields.apply(&mut options);
                    report(&options)
                });
            }
        }
        mirror
    }

    fn resolve(&self, edit: Option<&str>, enabled: Option<bool>) -> RequestEffort {
        let mut fields = self.session.clone();
        // The snapshot already contains the environment- and model-resolved level.
        // Reapplying the raw override here can turn a clamped high back into max for a child.
        if self.env.is_none()
            && let Some(level) = edit
        {
            fields.level = (level != "auto").then(|| level.to_owned());
        }
        if let Some(enabled) = enabled {
            let mode = if !enabled {
                "disabled"
            } else if fields.thinking.as_deref() == Some("adaptive") {
                "adaptive"
            } else if fields.budget.is_some() {
                "enabled"
            } else {
                "adaptive"
            };
            fields.thinking = Some(mode.into());
        }
        fields
    }
}

#[derive(Debug, Clone, Copy)]
struct EffortEdit {
    level: &'static str,
    persist: bool,
}

#[derive(Debug, Default)]
struct State {
    mirror: EffortMirror,
    levels: VecDeque<EffortEdit>,
    enabled: Option<bool>,
    sent: Option<EffortReport>,
    last_usage: crate::tokens::ReportedOutputUsage,
    prompt_usage: crate::tokens::PromptOutputUsage,
}

impl State {
    fn next(&self) -> RequestEffort {
        self.mirror
            .resolve(self.levels.back().map(|edit| edit.level), self.enabled)
    }

    fn feedback(&self) -> String {
        let fields = self.next();
        let report = self
            .mirror
            .reports
            .get(&fields)
            .unwrap_or(&EffortReport::Unavailable);
        let mut line = format!("Effort for next request: {}", report.label());
        if let Some(edit) = self.levels.back() {
            line.push_str(&format!(" (session setting: {})", edit.level));
        }
        if let Some(enabled) = self.enabled {
            line.push_str(if enabled {
                " · thinking switch on"
            } else {
                " · thinking switch off"
            });
        }
        if let Some(env) = &self.mirror.env {
            line.push_str(&format!(" · CLAUDE_CODE_EFFORT_LEVEL={}", env.label()));
        }
        if self.mirror.thinking_disabled {
            line.push_str(" · CLAUDE_CODE_DISABLE_THINKING");
        }
        line
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct PendingEffort(Arc<Mutex<State>>);

impl PendingEffort {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn record_usage(
        &self,
        usage: Option<&serde_json::Value>,
        prompt: crate::tokens::PromptOutputUsage,
    ) {
        let mut state = self.state();
        state.last_usage = crate::tokens::ReportedOutputUsage::from_usage(usage);
        state.prompt_usage = prompt;
    }

    pub(crate) fn refresh(&self, mirror: EffortMirror) {
        let mut state = self.state();
        state.sent = None;
        state.mirror = mirror;
    }

    pub(crate) fn command(&self, argument: &str) -> String {
        self.select(argument, true)
    }

    pub(super) fn select(&self, argument: &str, persist: bool) -> String {
        let mut state = self.state();
        let argument = argument.trim().to_ascii_lowercase();
        match argument.as_str() {
            "" | "current" | "status" => {
                let mut text = state.feedback();
                if let Some(sent) = &state.sent {
                    text.push_str(&format!(" · last sent at check: {}", sent.label()));
                }
                text.push('\n');
                text.push_str(&state.prompt_usage.status(state.last_usage));
                return text;
            }
            "unset" => state.levels.push_back(EffortEdit {
                level: "auto",
                persist,
            }),
            value => match LEVELS.into_iter().find(|level| *level == value) {
                Some(level) => state.levels.push_back(EffortEdit {
                    level,
                    persist: persist && level != "max",
                }),
                None => return USAGE.into(),
            },
        }
        state.feedback()
    }

    pub(super) fn toggle(&self) -> String {
        let mut state = self.state();
        if !state.mirror.thinking_disabled {
            state.enabled = Some(state.next().thinking.as_deref() == Some("disabled"));
        }
        state.feedback()
    }

    pub(crate) fn has_pending_edits(&self) -> bool {
        let state = self.state();
        !state.levels.is_empty() || state.enabled.is_some()
    }

    pub(super) fn next_change(&self) -> Option<String> {
        let state = self.state();
        let sent = state.sent.as_ref()?;
        if state.levels.is_empty() && state.enabled.is_none() {
            return None;
        }
        let next = state.mirror.reports.get(&state.next())?;
        (sent != next).then(|| next.label())
    }

    pub(super) fn snapshot(&self, mirror: EffortMirror, options: &mut RichOptions) -> EffortReport {
        let mut state = self.state();
        state.mirror = mirror;
        let fields = state.next();
        fields.apply(options);
        // Publish the resolved triple, including an edit queued while a turn
        // was busy: a `/btw` side question asked now must inherit exactly what
        // the next main request carries.
        publish_session_effort(&fields);
        let sent = state.mirror.reports[&fields].clone();
        state.sent = Some(sent.clone());
        sent
    }

    pub(crate) fn apply_to_new_child(&self, options: &mut RichOptions) -> bool {
        let state = self.state();
        state.next().apply(options);
        state.mirror.env.is_none() && !state.levels.is_empty()
    }

    pub(crate) fn begin_request(&self, mirror: EffortMirror, options: &mut RichOptions) {
        let sent = self.snapshot(mirror, options);
        // Never take the band lock while holding the effort lock (painting reads next_change).
        super::turn_chrome::publish_request_effort(self, &sent);
    }

    pub(crate) fn commit<E>(
        &self,
        mut apply: impl FnMut(Option<&str>, bool) -> Result<(), E>,
    ) -> Result<Option<String>, E> {
        let mut state = self.state();
        let mode = state.enabled.and_then(|_| state.next().thinking);
        // Preserve command order: a session-only max must leave an earlier saved level on disk.
        // Do not acknowledge a failed write; the next request and a later fold still see the edit.
        while let Some(&EffortEdit { level, persist }) = state.levels.front() {
            apply((level != "auto").then_some(level), persist)?;
            state.levels.pop_front();
        }
        state.enabled = None;
        Ok(mode)
    }
}

#[cfg(test)]
mod pending_effort_tests {
    use super::*;

    #[test]
    fn retry_keeps_only_uncommitted_edits_and_their_persistence_flags() {
        let pending = PendingEffort::default();
        pending.command("high");
        pending.select("low", false);
        pending.command("medium");
        pending.select("auto", false);
        let mut attempts = Vec::new();
        let first = pending.commit(|level, persist| {
            attempts.push((level.map(str::to_owned), persist));
            if level == Some("medium") {
                Err("write failed")
            } else {
                Ok(())
            }
        });
        assert_eq!(first, Err("write failed"));
        assert_eq!(
            attempts,
            [
                (Some("high".into()), true),
                (Some("low".into()), false),
                (Some("medium".into()), true)
            ]
        );
        attempts.clear();
        pending
            .commit(|level, persist| {
                attempts.push((level.map(str::to_owned), persist));
                Ok::<_, ()>(())
            })
            .unwrap();
        assert_eq!(attempts, [(Some("medium".into()), true), (None, false)]);
        assert!(!pending.apply_to_new_child(&mut RichOptions::default()));
    }

    #[test]
    fn explicit_auto_reaches_children_unless_managed() {
        for managed in [false, true] {
            let pending = PendingEffort::default();
            let session = RequestEffort {
                level: Some("medium".into()),
                ..Default::default()
            };
            let policy = managed.then(|| EffortEnv::Level("medium".into()));
            pending.refresh(EffortMirror::new(session, policy, false, |_| {
                EffortReport::Unavailable
            }));
            pending.select("auto", false);
            let mut child = RichOptions::default();
            assert_eq!(pending.apply_to_new_child(&mut child), !managed);
            assert_eq!(
                child.reasoning_effort.as_deref(),
                managed.then_some("medium")
            );
        }
    }
}
