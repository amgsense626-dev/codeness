use std::{
    sync::{Arc, Mutex},
    time::Instant,
};

use ratatui::text::{Line, Span};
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

#[derive(Clone, Debug)]
pub(super) struct RequestFooter {
    model: String,
    deployment_origin: Option<String>,
    wire: ProviderKind,
    pub(super) capacity: Option<String>,
    pub(super) usage: RequestUsage,
}

/// Keep the exact request identity on screen, excluding terminal controls.
pub(super) fn footer_model_label(model: &str) -> String {
    model.chars().filter(|c| !c.is_control()).collect()
}

impl RequestFooter {
    fn capacity_for_model(model: &str, origin: Option<&str>) -> Option<String> {
        let local = crate::compact::model_context_window_for_deployment(model, origin)?;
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
            Some(local.to_string())
        } else if let Some(tokens) = crate::model_tiers::context_suffix_tokens(model) {
            // The marker is the user's own number and stays authoritative even
            // when `CLAUDE_CODE_DISABLE_1M_CONTEXT` suppresses the beta gate.
            Some(tokens.to_string())
        } else if local > 0 {
            // `model_context_window` already applied deployment discovery,
            // router-qualified ids and the catalog. Re-reading the descriptor
            // here made the footer disagree with the panel and auto-compact
            // for gateway overrides and router-prefixed ids. The `~` marker
            // survives for ids neither the table nor a deployment knows.
            let known = crate::model_catalog::catalog()
                .lookup_any_known(model)
                .is_some()
                || crate::deployment_limits::context_window_for(origin, model).is_some();
            if known {
                Some(local.to_string())
            } else {
                Some(format!("~{local}"))
            }
        } else {
            None
        }
    }

    pub(super) fn new(model: &str, wire: ProviderKind) -> Self {
        Self::for_deployment(model, wire, None)
    }

    pub(super) fn for_deployment(model: &str, wire: ProviderKind, origin: Option<&str>) -> Self {
        Self {
            model: model.to_owned(),
            deployment_origin: origin.map(str::to_owned),
            wire,
            capacity: Self::capacity_for_model(model, origin),
            usage: RequestUsage::default(),
        }
    }

    pub(super) fn set_model(&mut self, model: &str, wire: ProviderKind) {
        self.set_deployment(model, wire, None);
    }

    pub(super) fn set_deployment(&mut self, model: &str, wire: ProviderKind, origin: Option<&str>) {
        if self.model != model || self.wire != wire || self.deployment_origin.as_deref() != origin {
            let mut next = Self::for_deployment(model, wire, origin);
            next.usage = self.usage.clone();
            next.usage.begin_request(Instant::now());
            next.usage.restore(None, wire);
            *self = next;
        } else {
            // Discovery or cache refresh can change a deployment's window
            // without changing its id. Refresh only the capacity: a same-model
            // identity update must not discard usage or restart rate timing.
            self.capacity = Self::capacity_for_model(model, origin);
        }
    }

    pub(super) fn deployment_origin(&self) -> Option<&str> {
        self.deployment_origin.as_deref()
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

    /// Build the optional single-line metadata fragment for a shared status
    /// dock. The caller owns placement/alignment; this line is bounded by
    /// `width` and never contains a readiness label or provider name.
    pub(super) fn compact_line(
        &self,
        effort: &EffortReport,
        now: Instant,
        width: u16,
        theme: &Theme,
    ) -> Option<Line<'static>> {
        let room = usize::from(width);
        if room == 0 {
            return None;
        }

        let model = footer_model_label(&self.model);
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
        let max_effort = effort.eq_ignore_ascii_case("max");
        let effort_width = band_width(&effort);
        let context = self
            .context_text(now)
            .filter(|_| !super::ui::design::is_compact_width(width));
        let context_width = context.as_ref().map_or(0, |text| band_width(text) + 2);
        let (shown_model, shown_effort) = if effort_width >= room.saturating_sub(context_width) {
            (String::new(), truncate_to_width(&effort, room))
        } else {
            let model_room = room.saturating_sub(context_width + effort_width + 1);
            (truncate_to_width(&model, model_room), effort)
        };
        let context = context.filter(|_| {
            band_width(&shown_model) + context_width + band_width(&shown_effort) + 1 <= room
        });
        let effort_style = if max_effort {
            super::ui::design::max_effort_style(theme)
        } else {
            theme.style("inactive").unwrap_or_default()
        };
        let mut spans = Vec::with_capacity(6);
        if let Some(context) = context {
            spans.push(Span::styled(
                context,
                theme.style("inactive").unwrap_or_default(),
            ));
            spans.push(Span::raw("  "));
        }
        if !shown_model.is_empty() {
            spans.push(Span::styled(
                shown_model,
                theme.style("text").unwrap_or_default(),
            ));
            spans.push(Span::raw(" "));
        }
        spans.push(Span::styled(shown_effort, effort_style));
        Some(Line::from(spans))
    }

    fn context_text(&self, now: Instant) -> Option<String> {
        let capacity_label = self.capacity.as_deref()?;
        let (used, _) = self.usage.snapshot(now);
        let capacity = capacity_label.trim_start_matches('~').parse::<u64>().ok()?;
        if capacity == 0 {
            return None;
        }
        let capacity_label = compact_capacity(capacity_label);
        let used = used.unwrap_or(0);
        let percentage = (u128::from(used) * 100 + u128::from(capacity) / 2) / u128::from(capacity);
        if used == 0 {
            return Some(capacity_label);
        }
        Some(format!("{}% {}", percentage.max(1), capacity_label,))
    }

    pub(super) fn context_line(
        &self,
        now: Instant,
        width: u16,
        inset: usize,
        theme: &Theme,
    ) -> Option<Line<'static>> {
        let Some(text) = self.context_text(now) else {
            return None;
        };
        if width == 0 {
            return None;
        }
        let terminal_width = usize::from(width);
        let right_edge = terminal_width.saturating_sub(inset);
        let room = right_edge.saturating_sub(inset);
        if band_width(&text) > room {
            return None;
        }
        let text = truncate_to_width(&text, room);
        let padding = room.saturating_sub(band_width(&text));
        Some(Line::from(vec![
            Span::raw(" ".repeat(inset + padding)),
            Span::styled(text, theme.style("inactive").unwrap_or_default()),
            Span::raw(" ".repeat(inset)),
        ]))
    }

    pub(super) fn rows(
        &self,
        effort: &EffortReport,
        now: Instant,
        width: u16,
        budget: usize,
        theme: &Theme,
    ) -> Vec<Line<'static>> {
        self.rows_with_context(effort, now, width, budget, theme, true)
    }

    pub(super) fn rows_without_context(
        &self,
        effort: &EffortReport,
        now: Instant,
        width: u16,
        budget: usize,
        theme: &Theme,
    ) -> Vec<Line<'static>> {
        self.rows_with_context(effort, now, width, budget, theme, false)
    }

    fn rows_with_context(
        &self,
        effort: &EffortReport,
        now: Instant,
        width: u16,
        budget: usize,
        theme: &Theme,
        include_context: bool,
    ) -> Vec<Line<'static>> {
        if budget == 0 || width == 0 {
            return Vec::new();
        }
        let inset = super::ui::design::content_inset(width);
        let indent = " ".repeat(inset);
        let room = usize::from(width).saturating_sub(inset.saturating_mul(2));
        let (used, _) = self.usage.snapshot(now);
        let model = footer_model_label(&self.model);
        let capacity = self
            .capacity
            .as_deref()
            .map(compact_capacity)
            .unwrap_or_else(|| "unknown".to_owned());
        let percentage = used
            .zip(
                self.capacity
                    .as_deref()
                    .and_then(|capacity| capacity.trim_start_matches('~').parse::<u64>().ok()),
            )
            .filter(|(_, capacity)| *capacity > 0)
            .map_or_else(
                || "—%".to_owned(),
                |(used, capacity)| {
                    let capacity = u128::from(capacity);
                    let percent = (u128::from(used) * 100 + capacity / 2) / capacity;
                    format!("{}%", if used == 0 { 0 } else { percent.max(1) })
                },
            );
        let context = self
            .capacity
            .as_ref()
            .map(|_| format!("{percentage} {capacity}"));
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
                "{}{text}{}",
                " ".repeat(room.saturating_sub(band_width(&text))),
                " ".repeat(inset)
            )
        };
        let full_identity = format!("{model} {effort}");
        // A Compact terminal keeps only what the operator needs to type and act:
        // the deployment id and its effort. The context reading is telemetry,
        // not a control, so it is hidden here rather than given a row of its
        // own — that row used to push the composer down on the narrowest window
        // a user can actually work in.
        let hide_context =
            !include_context || super::ui::design::is_compact_width(width) || context.is_none();
        // The cells the context group occupies ahead of the identity. Zero when
        // it is hidden, so every width below resolves through the same rules
        // with the identity alone.
        let lead = if hide_context {
            0
        } else {
            context
                .as_ref()
                .map_or(0, |context| band_width(context) + 2)
        };
        let group = |right: &str| {
            if hide_context {
                right.to_owned()
            } else {
                format!("{}  {right}", context.as_deref().unwrap_or_default())
            }
        };
        let rows = if lead + band_width(&full_identity) <= room {
            vec![right_aligned(group(&full_identity))]
        } else if !hide_context && budget >= 2 && band_width(&full_identity) <= room {
            vec![
                right_aligned(truncate_to_width(
                    context.as_deref().unwrap_or_default(),
                    room,
                )),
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
                vec![right_aligned(truncate_to_width(
                    context.as_deref().unwrap_or_default(),
                    room,
                ))]
            }
        };
        rows.into_iter()
            .map(|text| {
                let visible = text.trim_end();
                let mut spans = vec![Span::styled(
                    indent.clone(),
                    theme.style("inactive").unwrap_or_default(),
                )];
                let mut rest = visible.trim_start();
                if !hide_context && let Some((context, identity)) = rest.split_once("  ") {
                    spans.push(Span::styled(
                        context.to_owned(),
                        theme.style("inactive").unwrap_or_default(),
                    ));
                    spans.push(Span::raw("  "));
                    rest = identity;
                }
                if rest == "max" || rest.ends_with(" max") {
                    let split = rest.len() - " max".len();
                    if rest == "max" {
                        spans.push(Span::styled(
                            "max",
                            super::ui::design::max_effort_style(theme),
                        ));
                        return Line::from(spans);
                    }
                    spans.push(Span::styled(
                        rest[..split].to_owned(),
                        theme.style("text").unwrap_or_default(),
                    ));
                    spans.push(Span::raw(" "));
                    spans.push(Span::styled(
                        "max",
                        super::ui::design::max_effort_style(theme),
                    ));
                } else {
                    spans.push(Span::styled(
                        rest.to_owned(),
                        theme.style("text").unwrap_or_default(),
                    ));
                }
                let used = spans.iter().map(Span::width).sum::<usize>();
                let padding = usize::from(width).saturating_sub(used);
                if padding > 0 {
                    spans.push(Span::raw(" ".repeat(padding)));
                }
                Line::from(spans)
            })
            .collect()
    }
}

#[cfg(test)]
mod compact_line_tests {
    use super::*;

    fn footer_with_one_million_window() -> RequestFooter {
        let model = format!("provider/footer-model-{}", std::process::id());
        crate::deployment_limits::register(
            &format!("gateway-request-footer-{}", std::process::id()),
            &model,
            crate::deployment_limits::DeploymentLimits {
                context_window: Some(1_000_000),
                max_output: Some(128_000),
            },
        );
        RequestFooter::new(&model, ProviderKind::Anthropic)
    }

    fn footer(model: &str) -> RequestFooter {
        RequestFooter::new(model, ProviderKind::Anthropic)
    }

    #[test]
    fn compact_line_keeps_only_identity_at_sixty_columns() {
        let footer = footer_with_one_million_window();
        let line = footer
            .compact_line(
                &EffortReport::Requested("max".into()),
                Instant::now(),
                60,
                &Theme::from_name("dark"),
            )
            .unwrap();

        assert_eq!(line.to_string(), format!("1M  {} max", footer.model()));
    }

    #[test]
    fn compact_line_keeps_context_beside_the_model_identity() {
        let footer = footer_with_one_million_window();
        let model = footer.model().to_owned();
        footer.usage.observe(
            &serde_json::json!({"input_tokens": 3, "output_tokens": 12}),
            ProviderKind::Anthropic,
            Instant::now(),
        );
        let line = footer
            .compact_line(
                &EffortReport::Requested("max".into()),
                Instant::now(),
                80,
                &Theme::from_name("dark"),
            )
            .unwrap();
        let text = line.to_string();

        assert!(text.contains(&format!("{model} max")), "{text:?}");
        assert_eq!(footer.capacity.as_deref(), Some("1000000"));
        assert!(text.contains("1% 1M"), "{text:?}");
        assert!(!text.contains("unknown"), "{text:?}");
        assert!(!text.starts_with("  "));
        assert!(line.width() <= 80);
        assert_eq!(text.matches("provider/").count(), 1);
    }

    #[test]
    fn compact_line_shows_known_capacity_before_usage_exists() {
        let footer = footer_with_one_million_window();
        let line = footer
            .compact_line(
                &EffortReport::Requested("max".into()),
                Instant::now(),
                80,
                &Theme::from_name("dark"),
            )
            .unwrap();
        let text = line.to_string();
        assert_eq!(text, format!("1M  {} max", footer.model()));
        assert!(!text.contains("200k"));
    }

    #[test]
    fn unknown_model_capacity_is_not_displayed_or_used_for_percentages() {
        let footer = footer(&format!("unknown-model-{}", std::process::id()));
        footer.usage.observe(
            &serde_json::json!({"input_tokens": 20_000, "output_tokens": 500}),
            ProviderKind::Anthropic,
            Instant::now(),
        );

        assert_eq!(footer.capacity, None);
        let compact = footer
            .compact_line(
                &EffortReport::Requested("max".into()),
                Instant::now(),
                100,
                &Theme::from_name("dark"),
            )
            .unwrap()
            .to_string();
        assert!(!compact.contains("200k"), "{compact:?}");
        assert!(!compact.contains('%'), "{compact:?}");

        let rows = footer.rows(
            &EffortReport::Requested("max".into()),
            Instant::now(),
            100,
            2,
            &Theme::from_name("dark"),
        );
        let text = rows
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!text.contains("200k"), "{text:?}");
        assert!(!text.contains("20%"), "{text:?}");
    }

    #[test]
    fn context_line_shows_known_capacity_before_usage() {
        let theme = Theme::from_name("dark");
        let footer = footer_with_one_million_window();
        assert!(footer.context_line(Instant::now(), 80, 2, &theme).is_some());

        footer.usage.observe(
            &serde_json::json!({"input_tokens": 1200, "output_tokens": 800}),
            ProviderKind::Anthropic,
            Instant::now(),
        );
        let line = footer.context_line(Instant::now(), 80, 2, &theme).unwrap();
        assert_eq!(line.to_string().trim(), "1% 1M");
        assert_eq!(line.width(), 80);
        assert!(line.to_string().ends_with("  "));
    }

    #[test]
    fn rows_show_known_capacity_before_usage_exists() {
        let footer = footer_with_one_million_window();
        let rows = footer.rows(
            &EffortReport::Requested("max".into()),
            Instant::now(),
            80,
            2,
            &Theme::from_name("dark"),
        );
        let text = rows
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("1M"), "{text:?}");
        assert!(!text.contains("200k"), "{text:?}");
        assert!(
            text.contains(&format!("{} max", footer.model())),
            "{text:?}"
        );
    }

    #[test]
    fn rows_style_only_the_max_effort_label_blue() {
        let theme = Theme::from_name("dark");
        let footer = footer("provider/model-x");
        let row = footer
            .rows(
                &EffortReport::Requested("max".into()),
                Instant::now(),
                80,
                1,
                &theme,
            )
            .remove(0);
        let max = row
            .spans
            .iter()
            .find(|span| span.content.as_ref() == "max")
            .expect("max effort span");
        let model = row
            .spans
            .iter()
            .find(|span| span.content.contains("provider/model-x"))
            .expect("model span");
        assert_eq!(
            max.style.fg,
            super::super::ui::design::max_effort_style(&theme).fg
        );
        assert_ne!(model.style.fg, max.style.fg);
    }

    #[test]
    fn rows_keep_max_blue_when_only_the_label_fits() {
        let theme = Theme::from_name("dark");
        let footer = footer("provider/model-x");
        let row = footer
            .rows(
                &EffortReport::Requested("max".into()),
                Instant::now(),
                5,
                1,
                &theme,
            )
            .remove(0);
        let max = row
            .spans
            .iter()
            .find(|span| span.content.as_ref() == "max")
            .expect("max effort label");
        assert_eq!(
            max.style.fg,
            crate::tty::ui::design::max_effort_style(&theme).fg
        );
        assert_eq!(row.width(), 5);
    }

    #[test]
    fn compact_line_truncates_model_before_effort() {
        let footer = footer("provider/very-long-model-name");
        let line = footer
            .compact_line(
                &EffortReport::Requested("max".into()),
                Instant::now(),
                12,
                &Theme::from_name("dark"),
            )
            .unwrap();

        assert!(line.to_string().ends_with(" max"));
        assert!(line.width() <= 12);
    }

    #[test]
    fn compact_line_never_exceeds_terminal_width_at_narrow_breakpoints() {
        let theme = Theme::from_name("dark");
        for model in [
            "provider/a-very-long-router-qualified-model-id",
            "提供方/超长模型名称",
        ] {
            let footer = footer(model);
            footer.usage.observe(
                &serde_json::json!({"input_tokens": 12, "output_tokens": 34}),
                ProviderKind::Anthropic,
                Instant::now(),
            );
            for width in 1..=96 {
                let line = footer
                    .compact_line(
                        &EffortReport::Requested("max".into()),
                        Instant::now(),
                        width,
                        &theme,
                    )
                    .expect("nonzero width has a compact footer");
                assert!(
                    line.width() <= usize::from(width),
                    "model={model:?} width={width} line={:?} rendered_width={}",
                    line.to_string(),
                    line.width()
                );
                if width >= 3 {
                    assert!(line.to_string().ends_with("max"));
                }
            }
        }
    }
}
