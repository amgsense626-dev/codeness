use std::{
    sync::{Arc, Mutex},
    time::Instant,
};

use ratatui::text::Line;
use serde_json::Value;

use super::{band_width, theme::Theme, truncate_to_width};
use crate::api::{EffortReport, ProviderKind};

#[derive(Debug, Default)]
struct Usage {
    used: Option<u64>,
    input: Option<u64>,
    output: Option<u64>,
    request_started: Option<Instant>,
    /// When the provider last reported output tokens. The rate is measured to
    /// this instant, not to the render/turn-end clock: time spent after the
    /// stream (tool execution, UI work) is not generation time, and repainting
    /// between usages must not make the shown rate decay.
    last_output_observed: Option<Instant>,
    observed_output: bool,
    final_rate: Option<f64>,
}

#[derive(Clone, Debug, Default)]
pub(super) struct RequestUsage(Arc<Mutex<Usage>>);

fn counts(report: &Value, wire: ProviderKind) -> (Option<u64>, Option<u64>) {
    let mut input = ["input_tokens", "prompt_tokens", "promptTokenCount"]
        .into_iter()
        .find_map(|key| report[key].as_u64());
    // Messages excludes cache reads/writes from input_tokens. OpenAI prompt
    // tokens already include cached input. Gemini rich usage is normalized.
    if matches!(
        wire,
        ProviderKind::Anthropic | ProviderKind::Bedrock | ProviderKind::Vertex
    ) {
        for key in ["cache_read_input_tokens", "cache_creation_input_tokens"] {
            if let Some(cached) = report[key].as_u64() {
                input = Some(input.unwrap_or(0).saturating_add(cached));
            }
        }
    }
    let output = ["output_tokens", "completion_tokens", "candidatesTokenCount"]
        .into_iter()
        .find_map(|key| report[key].as_u64());
    (input, output)
}

/// Compact token capacity for the footer row: `1000000` -> `1M`,
/// `128000` -> `128k`, `~200000` -> `~200k`. A short window stays exact; a
/// non-numeric capacity passes through unchanged.
fn compact_capacity(raw: &str) -> String {
    let (prefix, digits) = raw.strip_prefix('~').map_or(("", raw), |rest| ("~", rest));
    let Ok(count) = digits.parse::<u64>() else {
        return raw.to_owned();
    };
    if count >= 1_000_000 {
        return if count % 1_000_000 == 0 {
            format!("{prefix}{}M", count / 1_000_000)
        } else {
            // One decimal, rounded: 1_500_000 -> `1.5M`, 1_999_999 -> `2.0M`.
            let tenths = count.saturating_add(50_000) / 100_000;
            format!("{prefix}{}.{}M", tenths / 10, tenths % 10)
        };
    }
    if count >= 1_000 {
        return if count % 1_000 == 0 {
            format!("{prefix}{}k", count / 1_000)
        } else {
            format!("{prefix}{}k", count.saturating_add(500) / 1_000)
        };
    }
    raw.to_owned()
}

impl RequestUsage {
    /// Restore the last measured context without counting it as new traffic.
    pub(super) fn restore(&self, report: Option<&Value>, wire: ProviderKind) {
        let mut usage = self.0.lock().unwrap_or_else(|p| p.into_inner());
        usage.used = report.and_then(|report| {
            let (input, output) = counts(report, wire);
            input.map(|n| n.saturating_add(output.unwrap_or(0)))
        });
    }

    pub(super) fn begin_request(&self, now: Instant) {
        let mut usage = self.0.lock().unwrap_or_else(|p| p.into_inner());
        usage.input = None;
        usage.output = None;
        usage.request_started = Some(now);
        usage.last_output_observed = None;
        usage.observed_output = false;
        usage.final_rate = None;
    }

    pub(super) fn observe(&self, report: &Value, wire: ProviderKind, now: Instant) {
        let (input, output) = counts(report, wire);
        let mut usage = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(input) = input {
            usage.input = Some(usage.input.unwrap_or(0).max(input));
        }
        if let Some(output) = output {
            usage.output = Some(usage.output.unwrap_or(0).max(output));
            usage.observed_output = true;
            usage.last_output_observed = Some(now);
        }
        if let Some(input) = usage.input {
            usage.used = Some(input.saturating_add(usage.output.unwrap_or(0)));
        }
    }

    fn snapshot(&self, now: Instant) -> (Option<u64>, Option<f64>) {
        let usage = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let rate = if let Some(rate) = usage.final_rate {
            Some(rate)
        } else if usage.observed_output {
            match (usage.request_started, usage.output) {
                (Some(started), Some(output)) => {
                    let measured_to = usage.last_output_observed.unwrap_or(now);
                    let elapsed = measured_to.saturating_duration_since(started);
                    (elapsed.as_secs_f64() >= 0.1).then_some(output as f64 / elapsed.as_secs_f64())
                }
                _ => None,
            }
        } else {
            None
        };
        (usage.used, rate)
    }

    pub(super) fn finish(&self, now: Instant) {
        let (_, rate) = self.snapshot(now);
        if let Some(rate) = rate {
            let mut usage = self.0.lock().unwrap_or_else(|p| p.into_inner());
            usage.final_rate = Some(rate);
        }
    }

    /// Carry another tracker's measured context and output rate into this one.
    ///
    /// The band's chrome owns a *clone* of the idle footer, so the turn's
    /// `Usage` events land there; `restore` alone only knows the context (it
    /// has no timing) and would leave the idle `Output avg` at `—`. `finish`
    /// pins the turn's rate first, then this copies the pair across.
    pub(super) fn commit(&self, from: &Self, now: Instant) {
        let (used, rate) = from.snapshot(now);
        let mut usage = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if used.is_some() {
            usage.used = used;
        }
        if let Some(rate) = rate {
            usage.final_rate = Some(rate);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn output_rate_uses_generation_time_not_prompt_size() {
        let usage = RequestUsage::default();
        let wire = ProviderKind::Anthropic;
        let start = Instant::now();
        assert_eq!(usage.snapshot(start), (None, None));
        usage.restore(Some(&json!({"input_tokens":30,"output_tokens":6})), wire);
        assert_eq!(usage.snapshot(start), (Some(36), None));
        usage.begin_request(start);
        usage.observe(
            &json!({
                "input_tokens":1_000_000,
                "cache_read_input_tokens":30,
                "output_tokens":20
            }),
            wire,
            start,
        );
        let first_second = start + std::time::Duration::from_secs(1);
        usage.observe(
            &json!({
                "input_tokens":1_000_000,
                "cache_read_input_tokens":30,
                "output_tokens":20
            }),
            wire,
            first_second,
        );
        assert_eq!(usage.snapshot(first_second), (Some(1_000_050), Some(20.0)));

        let second = start + std::time::Duration::from_secs(2);
        usage.observe(
            &json!({
                "input_tokens":1_000_000,
                "cache_read_input_tokens":30,
                "output_tokens":40
            }),
            wire,
            second,
        );
        assert_eq!(usage.snapshot(second), (Some(1_000_070), Some(20.0)));

        usage.begin_request(second);
        let third = second + std::time::Duration::from_secs(3);
        usage.observe(
            &json!({
                "prompt_tokens":30,
                "completion_tokens":12,
                "prompt_tokens_details":{"cached_tokens":10}
            }),
            ProviderKind::OpenAiChat,
            third,
        );
        assert_eq!(usage.snapshot(third), (Some(42), Some(4.0)));
        usage.finish(third);
        assert_eq!(
            usage.snapshot(second + std::time::Duration::from_secs(13)),
            (Some(42), Some(4.0))
        );
    }

    /// A new request must clear the previous turn's pinned rate and observation
    /// state, or the footer keeps showing the old speed for the new turn.
    #[test]
    fn begin_request_clears_a_pinned_rate_and_restarts_the_window() {
        let usage = RequestUsage::default();
        let start = Instant::now();
        usage.begin_request(start);
        let end = start + std::time::Duration::from_secs(1);
        usage.observe(&json!({"output_tokens":10}), ProviderKind::Anthropic, end);
        usage.finish(end);
        assert_eq!(usage.snapshot(end).1, Some(10.0));
        usage.begin_request(end);
        assert_eq!(
            usage.snapshot(end).1,
            None,
            "the pinned rate belongs to the previous request"
        );
    }

    #[test]
    fn a_finished_turn_commits_its_rate_and_context_into_the_idle_footer() {
        // The idle footer the prompt reads, and the band's clone of it.
        let mut identity = crate::tty::identity::Identity::default();
        let band = RequestFooter::new("Balance", ProviderKind::Anthropic);
        let start = Instant::now();
        band.usage.begin_request(start);
        let finished = start + std::time::Duration::from_secs(2);
        band.usage.observe(
            &json!({"input_tokens":7,"output_tokens":6}),
            ProviderKind::Anthropic,
            finished,
        );
        band.usage.finish(finished);

        let theme = Theme::from_name("dark");
        let effort = EffortReport::Auto;
        let before = identity
            .request_footer()
            .rows(&effort, finished, 80, 4, &theme)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(before.contains("—%"), "{before}");

        identity.commit_turn_usage(&band, finished);
        let after = identity
            .request_footer()
            .rows(&effort, finished, 80, 4, &theme)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(after.contains("1%"), "{after}");
        assert!(!after.contains("Output avg"), "{after}");
        assert_eq!(
            identity.request_footer().usage.snapshot(finished),
            (Some(13), Some(3.0))
        );
    }

    /// The capacity line reports the deployment's real window: the catalog's
    /// per-model value for a known id, the marker for a suffixed one (even with
    /// the 1M beta disabled, which only strips beta HEADERS from the wire), and
    /// the conservative default for an unknown id.
    #[test]
    fn capacity_reports_the_real_window_not_a_shared_default() {
        // `EnvGuard` already takes the process-wide test-env lock internally;
        // holding `process_env_guard()` as well would deadlock (the mutex is
        // not reentrant).
        let enabled = crate::env_guard::EnvGuard::set_multiple(&[
            // Clear the host-injected default so an unknown id can still show
            // the `~` conservative marker.
            ("CLAUDE_CODE_MAX_CONTEXT_TOKENS", ""),
            ("CLAUDE_CODE_DISABLE_1M_CONTEXT", "0"),
        ]);
        for (model, wire, expected) in [
            ("gpt-4.1", ProviderKind::OpenAiChat, "1000000"),
            ("o3", ProviderKind::OpenAiChat, "1000000"),
            ("gpt-5", ProviderKind::OpenAiChat, "400000"),
            ("gpt-4o", ProviderKind::OpenAiChat, "128000"),
            ("claude-opus-4-6", ProviderKind::Anthropic, "1000000"),
            ("claude-sonnet-4-6", ProviderKind::Anthropic, "1000000"),
            ("claude-opus-4-6[1m]", ProviderKind::Anthropic, "1000000"),
            ("totally-unknown", ProviderKind::Anthropic, "~200000"),
        ] {
            assert_eq!(
                RequestFooter::new(model, wire).capacity,
                expected,
                "{model} {wire:?}"
            );
        }
        drop(enabled);
        let _disabled = crate::env_guard::EnvGuard::set("CLAUDE_CODE_DISABLE_1M_CONTEXT", "1");
        assert_eq!(
            RequestFooter::new("claude-opus-4-6[1m]", ProviderKind::Anthropic).capacity,
            "1000000",
            "the beta switch must not hide a 1M deployment's capacity"
        );
    }

    #[test]
    fn capacity_honours_max_context_tokens_without_ant_gate() {
        // `EnvGuard`'s test-env mutex is not reentrant: two nested guards on one
        // thread deadlock the whole test binary (and every other test that needs the
        // env lock). Set both variables through one combined guard.
        let _env = crate::env_guard::EnvGuard::set_multiple(&[
            ("CLAUDE_CODE_MAX_CONTEXT_TOKENS", "1000000"),
            ("USER_TYPE", "not-ant"),
        ]);
        assert_eq!(
            RequestFooter::new("totally-unknown", ProviderKind::Anthropic).capacity,
            "1000000"
        );
    }

    #[test]
    fn same_model_refreshes_a_discovered_window_without_restarting_usage() {
        let _env = crate::env_guard::EnvGuard::set_multiple(&[
            ("CLAUDE_CODE_MAX_CONTEXT_TOKENS", ""),
            ("CLAUDE_CODE_DISABLE_1M_CONTEXT", "0"),
            ("CLAUDE_CODE_AUTO_COMPACT_WINDOW", ""),
            ("CLAUDE_AUTOCOMPACT_PCT_OVERRIDE", ""),
            ("CLAUDE_CODE_MAX_OUTPUT_TOKENS", ""),
        ]);
        let model = "footer/same-model-discovered-window";
        let origin = "https://footer-refresh.example/v1\0openai";
        let publish = |window| {
            crate::deployment_limits::register(
                origin,
                model,
                crate::deployment_limits::DeploymentLimits {
                    context_window: Some(window),
                    max_output: Some(128_000),
                },
            );
        };
        publish(200_000);
        let mut footer = RequestFooter::new(model, ProviderKind::OpenAiChat);
        let usage = footer.usage.clone();
        let started = Instant::now();
        let observed = started + std::time::Duration::from_secs(2);
        footer.usage.begin_request(started);
        footer.observe(
            &json!({"prompt_tokens":199_980,"completion_tokens":20}),
            observed,
        );
        footer.usage.finish(observed);
        let before_usage = footer.usage.snapshot(observed);
        let theme = Theme::from_name("dark");
        let rendered = |footer: &RequestFooter| {
            footer.rows(&EffortReport::Auto, observed, 100, 1, &theme)[0].to_string()
        };
        assert_eq!(footer.capacity, "200000");
        assert!(rendered(&footer).contains("100% 200k"));

        // Metadata can be refreshed without changing the model id or wire.
        // The denominator must follow that fact while request timing survives.
        publish(1_000_000);
        footer.set_model(model, ProviderKind::OpenAiChat);
        assert_eq!(footer.capacity, "1000000");
        let text = rendered(&footer);
        assert!(text.contains("20% 1M"), "{text}");
        assert!(!text.contains("200k"), "{text}");
        assert!(Arc::ptr_eq(&usage.0, &footer.usage.0));
        assert_eq!(footer.usage.snapshot(observed), before_usage);
        assert_eq!(before_usage, (Some(200_000), Some(10.0)));
        let state = footer.usage.0.lock().unwrap();
        assert_eq!(state.request_started, Some(started));
        assert_eq!(state.last_output_observed, Some(observed));
        drop(state);
        assert_eq!(crate::compact::model_context_window(model), 1_000_000);
        assert_eq!(
            crate::compact::auto_compact_threshold_for_process(model),
            1_000_000 - 20_000 - 13_000,
            "compaction and the refreshed footer must use the same window"
        );
    }

    #[test]
    fn a_standard_width_keeps_the_context_and_a_compact_one_hides_it() {
        let now = Instant::now();
        let theme = Theme::from_name("dark");
        let footer = RequestFooter::new("部署[128k]", ProviderKind::OpenAiResponses);
        let effort = EffortReport::Requested("max".into());
        footer.usage.begin_request(now);
        let observed = now + std::time::Duration::from_secs(2);
        footer.observe(&json!({"input_tokens":7,"output_tokens":6}), observed);
        for (width, budget) in [(125, 1), (48, 2), (24, 2), (23, 2)] {
            let rows = footer.rows(&effort, observed, width, budget, &theme);
            let text = rows
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(rows.len() <= budget && rows.iter().all(|row| row.width() <= width as usize));
            assert!(text.contains("max"), "max missing at {width}: {text}");
            if super::super::ui::design::is_compact_width(width) {
                // A Compact terminal keeps only what is needed to type and act:
                // the context reading is telemetry and must not claim a row.
                assert!(
                    !text.contains('%'),
                    "the context reading must be hidden at {width}: {text}"
                );
            } else {
                assert!(
                    text.contains("1% 128k"),
                    "context missing at {width}: {text}"
                );
            }
            for obsolete in [
                "Model ",
                "Context ",
                "Output avg",
                "Effort ",
                "requested",
                "13/",
                "上下文",
                " · ",
            ] {
                assert!(!text.contains(obsolete), "{obsolete}: {text}");
            }
            let inset = super::super::ui::design::content_inset(width);
            let compact = super::super::ui::design::is_compact_width(width);
            let fits = inset + band_width("1% 128k") + 2 + band_width("部署[128k] max")
                <= usize::from(width);
            let identity = rows.last().unwrap();
            assert!(identity.to_string().ends_with(" max"), "{text}");
            assert!(text.contains("部署[128k] max"), "{text}");
            assert_eq!(identity.width(), usize::from(width), "{text}");
            if compact {
                // Only the identity remains, so it never needs a second row.
                assert_eq!(rows.len(), 1, "{width}: {text}");
            } else {
                assert_eq!(rows.len(), if fits { 1 } else { 2 });
                assert!(rows[0].to_string().trim_start().starts_with("1% 128k"));
            }
        }
    }

    #[test]
    fn footer_preserves_raw_model_ids_and_context_suffixes() {
        for model in [
            "raccoon/sn-deepseek-v4-1-flash-1017",
            "raccoon/sn-qwen4-max",
            "anthropic/claude-sonnet-4-5-20250929",
            "openai/gpt-4.1-mini",
            "openai/gpt-5[1m]",
            "my-router/my-production-model-1017",
            "my-router/gpt-5-custom",
            "部署[128k]",
        ] {
            assert_eq!(footer_model_label(model), model);
            let footer = RequestFooter::new(model, ProviderKind::OpenAiChat);
            assert_eq!(footer.model(), model);
            let rows = footer.rows(
                &EffortReport::Requested("max".into()),
                Instant::now(),
                120,
                2,
                &Theme::from_name("dark"),
            );
            assert_eq!(rows.len(), 1);
            assert!(rows[0].to_string().ends_with(&format!("{model} max")));
        }
        assert_eq!(
            footer_model_label("router/模型\r\n[1m]\t"),
            "router/模型[1m]"
        );
    }

    #[test]
    fn raw_model_footer_is_bounded_and_keeps_full_identity_at_normal_widths() {
        let footer = RequestFooter::new(
            "raccoon/sn-deepseek-v4-1-flash-1017",
            ProviderKind::OpenAiChat,
        );
        let theme = Theme::from_name("dark");
        for width in 0..100 {
            for budget in 0..3 {
                let rows = footer.rows(
                    &EffortReport::Requested("max".into()),
                    Instant::now(),
                    width,
                    budget,
                    &theme,
                );
                assert_eq!(rows.is_empty(), width == 0 || budget == 0);
                assert!(rows.len() <= budget);
                assert!(rows.iter().all(|row| row.width() <= usize::from(width)));
                if width >= 18 && budget > 0 {
                    let text = rows
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join("\n");
                    assert!(text.contains("max"), "{width}: {text}");
                    if super::super::ui::design::is_compact_width(width) {
                        assert!(!text.contains('%'), "{width}: {text}");
                    } else {
                        assert!(text.contains("—%"), "{width}: {text}");
                    }
                }
            }
        }
        for width in [70, 100, 140] {
            let capacity = footer.capacity.clone();
            let rows = footer.rows(
                &EffortReport::Requested("max".into()),
                Instant::now(),
                width,
                2,
                &theme,
            );
            assert_eq!(rows.len(), 1);
            assert!(
                rows[0]
                    .to_string()
                    .ends_with("raccoon/sn-deepseek-v4-1-flash-1017 max")
            );
            assert_eq!(footer.model(), "raccoon/sn-deepseek-v4-1-flash-1017");
            assert_eq!(footer.capacity, capacity);
        }
    }

    #[test]
    fn a_long_identity_wraps_without_ellipsis_when_the_row_budget_can_hold_it() {
        let footer = RequestFooter::new(
            "raccoon/sn-deepseek-v4-1-flash-1017",
            ProviderKind::OpenAiChat,
        );
        let rows = footer.rows(
            &EffortReport::Requested("max".into()),
            Instant::now(),
            24,
            3,
            &Theme::from_name("dark"),
        );
        assert!(rows.len() <= 3);
        assert!(rows.iter().all(|row| row.width() <= 24));
        let text = rows
            .iter()
            .map(|row| row.to_string().trim_start().to_owned())
            .collect::<String>();
        assert!(
            text.contains("raccoon/sn-deepseek-v4-1-flash-1017"),
            "{text}"
        );
        assert!(text.ends_with(" max"), "{text}");
        assert!(!text.contains('…'), "{text}");
        assert!(
            !text.contains('%'),
            "a compact width hides the context: {text}"
        );
    }

    #[test]
    fn compact_footer_keeps_identity_at_the_right_edge_across_resizes() {
        let now = Instant::now();
        let theme = Theme::from_name("dark");
        let footer = RequestFooter::new("scnet/SCNet-Max[1m]", ProviderKind::OpenAiChat);
        let effort = EffortReport::Requested("max".into());
        for width in [125, 48, 32, 18, 12, 32, 48, 125] {
            for budget in [1, 2] {
                let rows = footer.rows(&effort, now, width, budget, &theme);
                assert!(rows.len() <= budget);
                assert!(rows.iter().all(|row| row.width() <= usize::from(width)));
                let last = rows.last().unwrap();
                let text = rows
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(text.contains("max"), "{width}: {rows:?}");
                assert_eq!(last.width(), usize::from(width), "{width}: {rows:?}");
                if super::super::ui::design::is_compact_width(width) {
                    assert!(!text.contains('%'), "{width}: {rows:?}");
                } else {
                    assert!(rows[0].to_string().trim_start().starts_with("—% 1M"));
                    assert!(last.to_string().ends_with("scnet/SCNet-Max[1m] max"));
                }
            }
        }
    }

    #[test]
    fn compact_footer_keeps_context_and_identity_together_at_the_right_edge() {
        let now = Instant::now();
        let theme = Theme::from_name("dark");
        let footer = RequestFooter::new("部署[1m]", ProviderKind::OpenAiChat);
        let effort = EffortReport::Requested("max".into());
        let group = "—% 1M  部署[1m] max";
        let identity = "部署[1m] max";
        for width in [125, 80, 40, 24, 40, 125] {
            let rows = footer.rows(&effort, now, width, 2, &theme);
            assert_eq!(rows.len(), 1, "{width}: {rows:?}");
            let text = rows[0].to_string();
            assert_eq!(rows[0].width(), usize::from(width));
            if super::super::ui::design::is_compact_width(width) {
                // A Compact terminal keeps the identity alone.
                assert_eq!(text.trim_start(), identity, "{width}: {text:?}");
            } else {
                assert_eq!(text.trim_start(), group, "{width}: {text:?}");
                assert_eq!(
                    band_width(text.split_once('—').unwrap().0),
                    usize::from(width) - band_width(group),
                    "capacity must move with the right-hand group"
                );
            }
        }
    }

    #[test]
    fn capacity_compacts_millions_and_thousands_readably() {
        for (raw, expected) in [
            ("1000000", "1M"),
            ("1500000", "1.5M"),
            ("128000", "128k"),
            ("200000", "200k"),
            ("~200000", "~200k"),
            ("999", "999"),
            ("—", "—"),
        ] {
            assert_eq!(compact_capacity(raw), expected, "{raw}");
        }
    }

    #[test]
    fn a_million_token_window_is_known_and_a_compact_one_row_budget_hides_the_context() {
        let now = Instant::now();
        let theme = Theme::from_name("dark");
        // The catalog gives this deployment a 1M window; no env override is
        // needed, so the test documents the catalog path the header now uses.
        let footer = RequestFooter::new("claude-sonnet-4-6", ProviderKind::Anthropic);
        assert_eq!(footer.capacity, "1000000");
        footer.usage.begin_request(now);
        footer.observe(&json!({"input_tokens":999_000,"output_tokens":1000}), now);
        let observed = now + std::time::Duration::from_secs(2);
        let effort = EffortReport::Requested("max".into());
        for width in [20u16, 24, 40, 60] {
            let rows = footer.rows(&effort, observed, width, 1, &theme);
            assert_eq!(rows.len(), 1);
            let text = rows[0].to_string();
            assert!(
                rows.iter().all(|row| row.width() <= usize::from(width)),
                "{width}: {text:?}"
            );
            if super::super::ui::design::is_compact_width(width) {
                assert!(!text.contains('%'), "{width}: {text:?}");
            } else {
                assert!(text.contains("100% 1M"), "{width}: {text:?}");
                assert!(text.contains("max"), "{width}: {text:?}");
            }
        }
    }

    #[test]
    fn a_cjk_model_id_is_clipped_by_display_width_and_a_compact_width_hides_the_context() {
        let now = Instant::now();
        let theme = Theme::from_name("dark");
        let footer = RequestFooter::new("模型部署名称很长[128k]", ProviderKind::OpenAiResponses);
        let observed = now;
        let effort = EffortReport::Auto;
        for width in [12u16, 16, 20, 32, 60] {
            let rows = footer.rows(&effort, observed, width, 1, &theme);
            assert!(
                rows.iter().all(|row| row.width() <= usize::from(width)),
                "{width}: {rows:?}"
            );
            let text = rows[0].to_string();
            if super::super::ui::design::is_compact_width(width) {
                assert!(!text.contains('%'), "{width}: {text:?}");
            } else {
                assert!(
                    text.contains("…") || text.contains("—% 128k"),
                    "{width}: {text:?}"
                );
            }
        }
    }

    #[test]
    fn compact_context_percentage_handles_unknown_empty_and_overflow_usage() {
        let now = Instant::now();
        let theme = Theme::from_name("dark");
        let mut footer = RequestFooter::new("deployment", ProviderKind::OpenAiChat);
        footer.capacity = "1000000".into();
        for (used, expected) in [
            (None, "—%"),
            (Some(0), "0%"),
            (Some(355), "1%"),
            (Some(10_000), "1%"),
            (Some(10_001), "1%"),
            (Some(1_000_001), "100%"),
            (Some(u64::MAX), "1844674407370955%"),
        ] {
            footer.usage.0.lock().unwrap().used = used;
            let rows = footer.rows(&EffortReport::Auto, now, 100, 1, &theme);
            let text = rows[0].to_string();
            assert!(
                text.trim_start().starts_with(&format!("{expected} 1M  ")),
                "{text}"
            );
            assert!(text.ends_with("deployment auto"), "{text}");
            assert_eq!(rows[0].width(), 100);
        }
        for capacity in ["0", "—", "not-a-number"] {
            footer.capacity = capacity.into();
            let rows = footer.rows(&EffortReport::Auto, now, 100, 1, &theme);
            assert!(rows[0].to_string().contains("—%"), "{rows:?}");
        }
    }

    #[test]
    fn compact_footer_preserves_unknown_thinking_states_and_display_width() {
        let now = Instant::now();
        let theme = Theme::from_name("dark");
        let mut footer = RequestFooter::new("模型\n部署[1m]", ProviderKind::OpenAiChat);
        footer.capacity = "1000000".into();
        for (effort, expected) in [
            (EffortReport::Auto, "auto"),
            (EffortReport::Off, "off"),
            (EffortReport::Requested("max".into()), "max"),
            (
                EffortReport::RequestedWithBudget {
                    level: "high".into(),
                    tokens: 32_000,
                },
                "high",
            ),
            (EffortReport::Budget(32_000), "32k tokens"),
            (EffortReport::SwitchOnly, "on"),
            (EffortReport::CustomBody, "custom"),
            (EffortReport::Unavailable, "unavailable"),
        ] {
            let rows = footer.rows(&effort, now, 100, 2, &theme);
            let text = rows[0].to_string();
            assert!(text.trim_start().starts_with("—% 1M  "), "{text}");
            assert!(
                text.ends_with(&format!("模型部署[1m] {expected}")),
                "{text}"
            );
            assert_eq!(rows[0].width(), 100);
            for width in 0..=80 {
                for budget in 0..=2 {
                    let rows = footer.rows(&effort, now, width, budget, &theme);
                    assert!(rows.len() <= budget, "{rows:?}");
                    assert!(
                        rows.iter().all(|row| row.width() <= usize::from(width)),
                        "{width}: {rows:?}"
                    );
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct RequestFooter {
    model: String,
    wire: ProviderKind,
    pub(super) capacity: String,
    pub(super) usage: RequestUsage,
}

/// Keep the exact request identity on screen, excluding terminal controls.
pub(super) fn footer_model_label(model: &str) -> String {
    model.chars().filter(|c| !c.is_control()).collect()
}

impl RequestFooter {
    fn capacity_for_model(model: &str) -> String {
        let local = crate::compact::model_context_window(model).max(0) as u64;
        // An explicit `[<n>k]`/`[<n>m]` suffix is the user's own number and wins
        // over the table. It is read from the marker itself, NOT from
        // `model_context_window`: that helper keeps legacy's
        // `CLAUDE_CODE_DISABLE_1M_CONTEXT` gate for the auto-compact decision,
        // but the switch only removes the 1M BETA from the wire (the request
        // still carries the whole window), and the capacity line reports what
        // the deployment can hold, not which beta headers are sent. Reading the
        // gated helper here showed a 1M deployment as 200k whenever the beta was
        // off.
        // `CLAUDE_CODE_MAX_CONTEXT_TOKENS` is the user's explicit declaration
        // of the real window and is honoured for every user (legacy's
        // `USER_TYPE=ant` gate left 1M gateway/custom models reading as the
        // 200k default here while the panel already showed more).
        // `model_context_window` puts it ahead of the suffix and the catalog,
        // so the capacity line agrees with the panel and the compact budget.
        let has_override = std::env::var("CLAUDE_CODE_MAX_CONTEXT_TOKENS")
            .ok()
            .and_then(|s| crate::compact::js_parse_int_radix10(&s))
            .is_some_and(|n| n > 0);
        if has_override {
            local.to_string()
        } else if let Some(tokens) = crate::model_tiers::context_suffix_tokens(model) {
            // The marker is the user's own number and stays authoritative even
            // when `CLAUDE_CODE_DISABLE_1M_CONTEXT` suppresses the beta gate.
            tokens.to_string()
        } else if local > 0 {
            // `model_context_window` already applied deployment discovery,
            // router-qualified ids and the catalog. Re-reading the descriptor
            // here made the footer disagree with the panel and auto-compact
            // for gateway overrides and router-prefixed ids. The `~` marker
            // survives for ids neither the table nor a deployment knows.
            let known = crate::model_catalog::catalog()
                .lookup_any_known(model)
                .is_some()
                || crate::deployment_limits::context_window_for(None, model).is_some();
            if known {
                local.to_string()
            } else {
                format!("~{local}")
            }
        } else {
            format!("~{local}")
        }
    }

    pub(super) fn new(model: &str, wire: ProviderKind) -> Self {
        Self {
            model: model.to_owned(),
            wire,
            capacity: Self::capacity_for_model(model),
            usage: RequestUsage::default(),
        }
    }

    pub(super) fn set_model(&mut self, model: &str, wire: ProviderKind) {
        if self.model != model || self.wire != wire {
            let mut next = Self::new(model, wire);
            next.usage = self.usage.clone();
            next.usage.begin_request(Instant::now());
            next.usage.restore(None, wire);
            *self = next;
        } else {
            // Discovery or cache refresh can change a deployment's window
            // without changing its id. Refresh only the capacity: a same-model
            // identity update must not discard usage or restart rate timing.
            self.capacity = Self::capacity_for_model(model);
        }
    }

    pub(super) fn observe(&self, report: &Value, now: Instant) {
        self.usage.observe(report, self.wire, now);
    }

    pub(super) fn wire(&self) -> ProviderKind {
        self.wire
    }

    pub(super) fn model(&self) -> &str {
        &self.model
    }

    pub(super) fn rows(
        &self,
        effort: &EffortReport,
        now: Instant,
        width: u16,
        budget: usize,
        theme: &Theme,
    ) -> Vec<Line<'static>> {
        if budget == 0 || width == 0 {
            return Vec::new();
        }
        let inset = super::ui::design::content_inset(width);
        let indent = " ".repeat(inset);
        let room = usize::from(width).saturating_sub(inset);
        let (used, _) = self.usage.snapshot(now);
        let model = footer_model_label(&self.model);
        let capacity = compact_capacity(&self.capacity);
        let percentage = used
            .zip(self.capacity.trim_start_matches('~').parse::<u64>().ok())
            .filter(|(_, capacity)| *capacity > 0)
            .map_or_else(
                || "—%".into(),
                |(used, capacity)| {
                    let capacity = u128::from(capacity);
                    let percent = (u128::from(used) * 100 + capacity / 2) / capacity;
                    format!("{}%", if used == 0 { 0 } else { percent.max(1) })
                },
            );
        let context = format!("{percentage} {capacity}");
        let effort = match effort {
            EffortReport::Requested(level) | EffortReport::RequestedWithBudget { level, .. } => {
                level.clone()
            }
            EffortReport::Budget(tokens) => {
                format!("{} tokens", compact_capacity(&tokens.to_string()))
            }
            EffortReport::SwitchOnly => "on".into(),
            EffortReport::CustomBody => "custom".into(),
            other => other.label(),
        };
        let effort: String = effort.chars().filter(|c| !c.is_control()).collect();
        let identity = |available: usize| {
            let model_room = available.saturating_sub(band_width(&effort) + 1);
            if model_room == 0 {
                truncate_to_width(&effort, available)
            } else {
                format!("{} {effort}", truncate_to_width(&model, model_room))
            }
        };
        let right_aligned = |text: String| {
            format!(
                "{}{text}",
                " ".repeat(room.saturating_sub(band_width(&text)))
            )
        };
        let full_identity = format!("{model} {effort}");
        // A Compact terminal keeps only what the operator needs to type and act:
        // the deployment id and its effort. The context reading is telemetry,
        // not a control, so it is hidden here rather than given a row of its
        // own — that row used to push the composer down on the narrowest window
        // a user can actually work in.
        let hide_context = super::ui::design::is_compact_width(width);
        // The cells the context group occupies ahead of the identity. Zero when
        // it is hidden, so every width below resolves through the same rules
        // with the identity alone.
        let lead = if hide_context {
            0
        } else {
            band_width(&context) + 2
        };
        let group = |right: &str| {
            if hide_context {
                right.to_owned()
            } else {
                format!("{context}  {right}")
            }
        };
        let rows = if lead + band_width(&full_identity) <= room {
            vec![right_aligned(group(&full_identity))]
        } else if !hide_context && budget >= 2 && band_width(&full_identity) <= room {
            vec![
                right_aligned(truncate_to_width(&context, room)),
                right_aligned(full_identity),
            ]
        } else if budget >= 2 {
            // Wrap the complete raw identity when the available rows can hold
            // it, rather than replacing a router-qualified id with a nickname.
            let complete = group(&full_identity);
            let mut wrapped = Vec::new();
            let mut row = String::new();
            let mut used = 0;
            for glyph in ratatui::text::Span::raw(&complete)
                .styled_graphemes(ratatui::style::Style::default())
            {
                let cells = band_width(glyph.symbol);
                if used + cells > room && !row.is_empty() {
                    wrapped.push(std::mem::take(&mut row));
                    used = 0;
                }
                let symbol = if cells > room { "…" } else { glyph.symbol };
                row.push_str(symbol);
                used += cells.min(room);
            }
            if !row.is_empty() {
                wrapped.push(row);
            }
            if wrapped.len() <= budget {
                wrapped.into_iter().map(right_aligned).collect()
            } else {
                // A tiny terminal can have fewer cells than the identity.
                // Keep the leading facts and use the remaining rows for the id.
                let facts = group(&effort);
                let mut rows = vec![right_aligned(truncate_to_width(&facts, room))];
                let model_room = room.saturating_mul(budget - 1);
                let visible = truncate_to_width(&model, model_room);
                let mut rest = visible.as_str();
                while rows.len() < budget && !rest.is_empty() {
                    let mut end = 0;
                    let mut cells = 0;
                    for glyph in ratatui::text::Span::raw(rest)
                        .styled_graphemes(ratatui::style::Style::default())
                    {
                        let width = band_width(glyph.symbol);
                        if cells + width > room {
                            break;
                        }
                        cells += width;
                        end += glyph.symbol.len();
                    }
                    if end == 0 {
                        rows.push(right_aligned("…".to_owned()));
                        break;
                    }
                    rows.push(right_aligned(rest[..end].to_owned()));
                    rest = &rest[end..];
                }
                rows
            }
        } else {
            let available = room.saturating_sub(lead);
            if available > 0 && available >= band_width(&effort) {
                vec![right_aligned(group(&identity(available)))]
            } else if hide_context {
                vec![right_aligned(truncate_to_width(&effort, room))]
            } else {
                vec![right_aligned(truncate_to_width(&context, room))]
            }
        };
        rows.into_iter()
            .map(|text| {
                Line::styled(
                    format!("{indent}{text}"),
                    theme.style("inactive").unwrap_or_default(),
                )
            })
            .collect()
    }
}
