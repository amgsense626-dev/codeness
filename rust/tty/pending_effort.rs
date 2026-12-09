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
    ) -> Self {
        publish_session_effort(&session);
        Self::new(
            session,
            EffortEnv::from_env(),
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

#[derive(Debug, Default)]
struct State {
    mirror: EffortMirror,
    levels: VecDeque<&'static str>,
    enabled: Option<bool>,
    sent: Option<EffortReport>,
    last_usage: crate::tokens::ReportedOutputUsage,
    prompt_usage: crate::tokens::PromptOutputUsage,
}

impl State {
    fn next(&self) -> RequestEffort {
        self.mirror
            .resolve(self.levels.back().copied(), self.enabled)
    }

    fn feedback(&self) -> String {
        let fields = self.next();
        let report = self
            .mirror
            .reports
            .get(&fields)
            .unwrap_or(&EffortReport::Unavailable);
        let mut line = format!("Effort for next request: {}", report.label());
        if let Some(setting) = self.levels.back() {
            line.push_str(&format!(" (session setting: {setting})"));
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
            "unset" => state.levels.push_back("auto"),
            value => match LEVELS.into_iter().find(|level| *level == value) {
                Some(level) => state.levels.push_back(level),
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

    pub(crate) fn apply_to_new_child(&self, options: &mut RichOptions) {
        self.state().next().apply(options);
    }

    pub(crate) fn begin_request(&self, mirror: EffortMirror, options: &mut RichOptions) {
        let sent = self.snapshot(mirror, options);
        // Never take the band lock while holding the effort lock (painting reads next_change).
        super::turn_chrome::publish_request_effort(self, &sent);
    }

    pub(crate) fn commit<E>(
        &self,
        mut persist: impl FnMut(Option<&str>) -> Result<(), E>,
    ) -> Result<Option<String>, E> {
        let mut state = self.state();
        let mode = state.enabled.and_then(|_| state.next().thinking);
        // Preserve command order: a session-only max must leave an earlier saved level on disk.
        // Do not acknowledge a failed write; the next request and a later fold still see the edit.
        while let Some(&level) = state.levels.front() {
            persist((level != "auto").then_some(level))?;
            state.levels.pop_front();
        }
        state.enabled = None;
        Ok(mode)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mirror(mode: &str, env: Option<&str>, disabled: bool) -> EffortMirror {
        let env = env.and_then(EffortEnv::parse);
        let session = RequestEffort {
            level: EffortEnv::resolve(env.as_ref(), Some("medium")).map(str::to_owned),
            thinking: Some(mode.into()),
            budget: Some(2048),
        };
        EffortMirror::new(session, env, disabled, |opt| {
            if disabled
                || opt.thinking_mode.as_deref() == Some("disabled")
                || opt.reasoning_effort.as_deref() == Some("none")
            {
                EffortReport::Off
            } else {
                opt.reasoning_effort
                    .clone()
                    .map_or(EffortReport::Auto, EffortReport::Requested)
            }
        })
    }

    #[test]
    fn busy_effort_snapshots_do_not_consume_edits_or_relabel_a_sent_request() {
        let keyboard = PendingEffort::default();
        let host = keyboard.clone();
        let mut sent = RichOptions::default();
        host.snapshot(mirror("enabled", None, false), &mut sent);
        assert!(
            keyboard
                .command("low")
                .contains("next request: low requested")
        );
        assert_eq!(sent.reasoning_effort.as_deref(), Some("medium"));
        assert_eq!(host.next_change().as_deref(), Some("low requested"));
        for _ in 0..2 {
            let mut next = RichOptions {
                tool_choice: Some("required".into()),
                ..Default::default()
            };
            host.snapshot(mirror("enabled", None, false), &mut next);
            assert_eq!(next.reasoning_effort.as_deref(), Some("low"));
            assert_eq!(next.thinking_mode.as_deref(), Some("enabled"));
            assert_eq!(next.thinking_budget_tokens, Some(2048));
            assert_eq!(next.tool_choice.as_deref(), Some("required"));
            assert!(host.next_change().is_none());
        }
        assert!(keyboard.toggle().contains("next request: off"));
        keyboard.command("high");
        let mut next = RichOptions::default();
        host.snapshot(mirror("enabled", None, false), &mut next);
        assert_eq!(next.thinking_mode.as_deref(), Some("disabled"));
        assert!(keyboard.toggle().contains("high requested"));
        host.snapshot(mirror("enabled", None, false), &mut next);
        assert_eq!(next.thinking_mode.as_deref(), Some("enabled"));
        assert_eq!(next.thinking_budget_tokens, Some(2048));
        assert_eq!(sent.reasoning_effort.as_deref(), Some("medium"));
    }

    #[test]
    fn busy_effort_accepts_xhigh_and_preserves_it_for_the_next_request_and_child() {
        let host = PendingEffort::default();
        host.refresh(mirror("adaptive", None, false));
        assert!(
            host.command(" XHIGH ")
                .contains("next request: xhigh requested")
        );
        let mut next = RichOptions::default();
        host.snapshot(mirror("adaptive", None, false), &mut next);
        assert_eq!(next.reasoning_effort.as_deref(), Some("xhigh"));
        let mut child = RichOptions::default();
        host.apply_to_new_child(&mut child);
        assert_eq!(child.reasoning_effort.as_deref(), Some("xhigh"));
    }

    #[test]
    fn busy_effort_honors_env_overrides_and_independent_disable() {
        for (raw, expected) in [
            (" LOW ", Some("low")),
            (" XHIGH ", Some("xhigh")),
            (" +00120 ", Some("120")),
            (" AuTo ", None),
            (" UnSeT ", None),
            ("bogus", Some("high")),
        ] {
            let host = PendingEffort::default();
            host.refresh(mirror("disabled", Some(raw), false));
            let feedback = host.command("high");
            assert!(feedback.contains("next request: off"), "{feedback}");
            assert_eq!(
                feedback.contains("CLAUDE_CODE_EFFORT_LEVEL"),
                raw != "bogus"
            );
            let mut next = RichOptions::default();
            host.snapshot(mirror("disabled", Some(raw), false), &mut next);
            assert_eq!(next.reasoning_effort.as_deref(), expected);
            assert_eq!(next.thinking_mode.as_deref(), Some("disabled"));
            assert_eq!(next.thinking_budget_tokens, Some(2048));
        }
        let hard_off = PendingEffort::default();
        hard_off.refresh(mirror("disabled", None, true));
        for _ in 0..2 {
            let feedback = hard_off.toggle();
            assert!(
                feedback.contains("next request: off")
                    && feedback.contains("CLAUDE_CODE_DISABLE_THINKING")
            );
        }
        assert_eq!(hard_off.commit::<()>(|_| unreachable!()), Ok(None));
    }

    #[test]
    fn busy_effort_env_max_preserves_the_request_level_for_a_new_child() {
        let mirror = EffortMirror::new(
            RequestEffort {
                level: Some("max".into()),
                ..Default::default()
            },
            EffortEnv::parse(" MAX "),
            false,
            |opt| EffortReport::Requested(opt.reasoning_effort.clone().unwrap()),
        );
        let host = PendingEffort::default();
        host.refresh(mirror);
        let feedback = host.command("none");
        assert!(feedback.contains("next request: max requested (session setting: none)"));
        assert!(feedback.contains("CLAUDE_CODE_EFFORT_LEVEL=max"));
        let mut child = RichOptions::default();
        host.apply_to_new_child(&mut child);
        assert_eq!(child.reasoning_effort.as_deref(), Some("max"));
    }

    #[test]
    fn busy_effort_status_reports_only_the_latest_available_usage() {
        let host = PendingEffort::default();
        host.refresh(mirror("enabled", None, false));
        host.record_usage(
            Some(&serde_json::json!({
                "completion_tokens":11,"completion_tokens_details":{"reasoning_tokens":7}
            })),
            Default::default(),
        );
        assert!(
            host.command("status")
                .contains("7 reasoning tokens out of 11 output tokens")
        );
        host.record_usage(None, Default::default());
        assert!(
            host.command("status")
                .contains("No provider-reported output or reasoning usage")
        );
        assert!(!host.command("low").contains("usage"));
    }

    #[test]
    fn busy_effort_report_labels_a_numeric_session_level() {
        // `CLAUDE_CODE_EFFORT_LEVEL=87` (or an ant session value) resolves to a
        // numeric level that is not one of the six previewed names. The status
        // line must describe what the adapter will send, not fall back to
        // "unavailable".
        let mirror = EffortMirror::new(
            RequestEffort {
                level: Some("87".into()),
                thinking: Some("adaptive".into()),
                budget: None,
            },
            None,
            false,
            |options| {
                options
                    .reasoning_effort
                    .clone()
                    .map_or(EffortReport::Auto, EffortReport::Requested)
            },
        );
        let host = PendingEffort::default();
        host.refresh(mirror);
        let feedback = host.command("status");
        assert!(
            feedback.contains("next request: 87 requested"),
            "{feedback}"
        );
        assert!(!feedback.contains("unavailable"), "{feedback}");
        assert!(
            host.command("low").contains("next request: low requested"),
            "an explicit command still replaces the numeric level"
        );
    }

    #[test]
    fn busy_effort_toggle_preserves_adaptive_mode_when_a_budget_is_present() {
        let host = PendingEffort::default();
        host.refresh(mirror_with_adaptive_budget());
        assert!(host.toggle().contains("next request: off"));
        assert!(host.toggle().contains("next request: medium requested"));
        let mut next = RichOptions::default();
        host.snapshot(mirror_with_adaptive_budget(), &mut next);
        assert_eq!(next.thinking_mode.as_deref(), Some("adaptive"));
        assert_eq!(next.thinking_budget_tokens, Some(2048));
    }

    fn mirror_with_adaptive_budget() -> EffortMirror {
        EffortMirror::new(
            RequestEffort {
                level: Some("medium".into()),
                thinking: Some("adaptive".into()),
                budget: Some(2048),
            },
            None,
            false,
            |options| {
                if options.thinking_mode.as_deref() == Some("disabled") {
                    EffortReport::Off
                } else {
                    options
                        .reasoning_effort
                        .clone()
                        .map_or(EffortReport::Auto, EffortReport::Requested)
                }
            },
        )
    }

    #[test]
    fn busy_effort_retries_only_uncommitted_writes_and_keeps_toggle_session_local() {
        let host = PendingEffort::default();
        host.refresh(mirror("adaptive", None, false));
        host.command("low");
        host.command("auto");
        host.command("max");
        host.toggle();
        let mut saved = Vec::new();
        assert_eq!(
            host.commit(|level| {
                if level.is_none() {
                    return Err("disk");
                }
                saved.push(level.map(str::to_owned));
                Ok(())
            }),
            Err("disk")
        );
        assert_eq!(saved, [Some("low".into())]);
        assert!(host.command("status").contains("setting: max"));
        assert_eq!(
            host.commit(|level| {
                saved.push(level.map(str::to_owned));
                Ok::<_, ()>(())
            }),
            Ok(Some("disabled".into()))
        );
        assert_eq!(saved, [Some("low".into()), None, Some("max".into())]);
        assert_eq!(host.commit::<()>(|_| unreachable!()), Ok(None));
    }
}
