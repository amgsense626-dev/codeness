use std::{
    io::{self, Write},
    time::{Duration, Instant},
};

use ratatui::text::{Line, Span};

use super::{
    BandKind, LiveBand, TurnFrame, colour, theme::Theme, truncate_to_width, write_styled_line,
};

#[derive(Clone, Debug)]
pub(super) struct TurnChrome {
    pub mode: Option<Line<'static>>,
    pub cycle_shortcut: String,
    pub effort: crate::api::EffortReport,
    pub footer: super::request_footer::RequestFooter,
    live_effort: Option<super::pending_effort::PendingEffort>,
    pub started: Instant,
    pub thinking: Option<Instant>,
    pub duration_enabled: bool,
    prior_tokens: u64,
    prior_tokens_estimated: bool,
    request_tokens: Option<u64>,
    request_tokens_utf16_units: usize,
    streamed_utf16_units: usize,
}

pub(super) fn publish_request_effort(
    live: &super::pending_effort::PendingEffort,
    report: &crate::api::EffortReport,
) {
    if let Ok(mut slot) = super::band_slot().lock()
        && let Some(chrome) = slot.as_mut().and_then(|band| band.turn_chrome.as_mut())
    {
        chrome.request_effort(live, report);
    }
}

fn duration(d: Duration) -> String {
    let secs = d.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m {}s", secs / 60, secs % 60)
    }
}

fn completed_reasoning(elapsed: Duration) -> Option<String> {
    (elapsed >= Duration::from_secs(2)).then(|| format!("  Thought · {}", duration(elapsed)))
}

impl TurnChrome {
    pub fn new(state: &super::InteractiveState, now: Instant) -> Self {
        Self {
            mode: super::ui::permission_mode_segment(state),
            cycle_shortcut: super::ui::shortcut(state, "chat:cycleMode", "Chat", "shift+tab"),
            effort: state.identity.effort.clone(),
            footer: state.identity.request_footer().into_owned(),
            live_effort: None,
            started: now,
            thinking: None,
            prior_tokens: 0,
            prior_tokens_estimated: false,
            request_tokens: None,
            request_tokens_utf16_units: 0,
            streamed_utf16_units: 0,
            duration_enabled: crate::commands::config_value("showTurnDuration")
                .and_then(|v| v.as_bool())
                .unwrap_or(true),
        }
    }

    fn request_effort(
        &mut self,
        live: &super::pending_effort::PendingEffort,
        report: &crate::api::EffortReport,
    ) {
        self.effort = report.clone();
        self.live_effort = Some(live.clone());
    }

    pub fn next_request(&mut self, now: Instant) {
        self.footer.usage.begin_request(now);
        let (request_tokens, estimated) = self.current_output_tokens();
        self.prior_tokens = self.prior_tokens.saturating_add(request_tokens);
        self.prior_tokens_estimated |= estimated;
        self.request_tokens = None;
        self.request_tokens_utf16_units = 0;
        self.streamed_utf16_units = 0;
    }

    pub fn usage(&mut self, usage: &serde_json::Value, now: Instant) {
        self.footer.observe(usage, now);
        if let Some(n) = ["output_tokens", "completion_tokens", "candidatesTokenCount"]
            .into_iter()
            .find_map(|key| usage.get(key)?.as_u64().filter(|n| *n > 0))
        {
            self.request_tokens = Some(n);
            self.request_tokens_utf16_units = self.streamed_utf16_units;
        }
    }

    pub fn streamed_text(&mut self, delta: &str) {
        self.streamed_utf16_units = self
            .streamed_utf16_units
            .saturating_add(delta.encode_utf16().count());
    }

    fn current_output_tokens(&self) -> (u64, bool) {
        let new_units = self
            .streamed_utf16_units
            .saturating_sub(self.request_tokens_utf16_units);
        if new_units == 0 {
            return (self.request_tokens.unwrap_or(0), false);
        }
        let tokens = crate::compact::rough_token_count_utf16_units(new_units, 4).max(1) as u64;
        (
            self.request_tokens.unwrap_or(0).saturating_add(tokens),
            true,
        )
    }

    pub fn restart(&mut self, now: Instant) {
        self.started = now;
        self.thinking = None;
        self.prior_tokens = 0;
        self.prior_tokens_estimated = false;
        self.request_tokens = None;
        self.request_tokens_utf16_units = 0;
        self.streamed_utf16_units = 0;
    }

    pub fn status(
        &self,
        frame: &TurnFrame,
        now: Instant,
        width: usize,
        theme: &Theme,
    ) -> Line<'static> {
        self.phase_status(
            Span::styled(
                super::ui::busy_footer_text(frame.spinner, &frame.verb),
                theme.style("claude").unwrap_or_default(),
            ),
            now.saturating_duration_since(self.started),
            width,
            theme,
            !super::session_viewport::diagnostics().owned,
        )
    }

    pub(super) fn reasoning_status(
        &self,
        now: Instant,
        width: usize,
        theme: &Theme,
    ) -> Line<'static> {
        let elapsed = now.saturating_duration_since(self.thinking.unwrap_or(self.started));
        let frame = (elapsed.as_millis() / 200 % super::ui::SPINNER_FRAMES_LEN as u128) as usize;
        let glyph = super::ui::spinner(frame);
        self.phase_status(
            Span::styled(
                if width >= 34 {
                    format!("{glyph} Analyzing request")
                } else if width >= 22 {
                    format!("{glyph} Analyzing")
                } else {
                    glyph.to_owned()
                },
                theme
                    .style("permission")
                    .unwrap_or_default()
                    .remove_modifier(ratatui::style::Modifier::ITALIC),
            ),
            elapsed,
            width,
            theme,
            false,
        )
    }

    fn phase_status(
        &self,
        lead: Span<'static>,
        elapsed: Duration,
        width: usize,
        theme: &Theme,
        show_effort: bool,
    ) -> Line<'static> {
        let indent = if super::session_viewport::diagnostics().owned {
            " ".repeat(super::ui::design::conversation_rail_inset(
                u16::try_from(width).unwrap_or(u16::MAX),
            ))
        } else {
            String::new()
        };
        // Each fact has widest-to-narrowest forms. Sessions keep effort in the
        // identity footer; standalone output retains its existing effort chip.
        let (current_tokens, _) = self.current_output_tokens();
        let token_forms = (self.prior_tokens > 0 || current_tokens > 0).then(|| {
            let n = self.prior_tokens.saturating_add(current_tokens);
            let count = if n < 1000 {
                n.to_string()
            } else {
                format!("{:.1}k", n as f64 / 1000.0)
            };
            vec![format!("↓ {count} tokens"), format!("↓ {count}")]
        });
        let room = width.saturating_sub(super::band_width(&indent));
        let token_reserve = token_forms
            .as_ref()
            .and_then(|forms| forms.last())
            .map_or(0, |part| super::band_width(part) + 3);
        let token_reserve = if token_reserve + 5 <= room {
            token_reserve
        } else {
            0
        };
        let cancel = [" · Esc cancel", " · Esc stop", " · Esc", " Esc"]
            .into_iter()
            .find(|hint| super::band_width(hint) + token_reserve + 1 <= room);
        let lead_width = room
            .saturating_sub(cancel.map_or(0, super::band_width))
            .saturating_sub(token_reserve);
        let parts: Vec<Vec<String>> = vec![
            vec![duration(elapsed)],
            token_forms.unwrap_or_default(),
            if show_effort {
                vec![
                    super::identity::effort_compact(&self.effort),
                    super::identity::effort_badge(&self.effort).to_owned(),
                ]
            } else {
                Vec::new()
            },
            self.live_effort
                .as_ref()
                .and_then(|live| live.next_change())
                .map(|next| vec![format!("next request: {next}")])
                .unwrap_or_default(),
        ];
        let dim = theme.style("inactive").unwrap_or_default();
        let mut line = Line::from(Span::raw(indent));
        line.spans.push(Span::styled(
            truncate_to_width(&lead.content, lead_width),
            lead.style,
        ));
        let mut shown_any = false;
        if let Some(cancel) = cancel {
            line.spans.push(Span::styled(cancel, dim));
            shown_any = true;
        }
        for (index, forms) in parts.into_iter().enumerate() {
            let reserved = if index == 0 { token_reserve } else { 0 };
            let Some(part) = forms.iter().find(|part| {
                let separator = if shown_any { " · " } else { " (" };
                let suffix = super::band_width(separator)
                    + super::band_width(part)
                    + if shown_any { 0 } else { 1 };
                line.width() + suffix + reserved <= width
            }) else {
                continue;
            };
            let separator = if shown_any { " · " } else { " (" };
            let suffix = if shown_any {
                format!("{separator}{part}")
            } else {
                format!("{separator}{part})")
            };
            let style = if index == 2 && self.effort.requested_level() == Some("max") {
                super::ui::design::max_effort_style(theme)
            } else {
                dim
            };
            line.spans.push(Span::styled(suffix, style));
            shown_any = true;
        }
        line
    }

    pub(super) fn controls(&self, width: usize) -> Line<'static> {
        let Some(mode) = self
            .mode
            .as_ref()
            .filter(|mode| super::ui::permission_badge_label(&mode.to_string()).is_some())
        else {
            return Line::default();
        };
        super::ui::compact_permission_segment_for_width(mode.clone(), width)
    }

    pub fn duration_line(&self) -> Option<String> {
        let elapsed = self.started.elapsed();
        (self.duration_enabled && elapsed > Duration::from_secs(30))
            .then(|| format!("✻ Worked for {}", duration(elapsed)))
    }
}

impl LiveBand {
    pub(super) fn finish_thinking<W: Write>(&mut self, out: &mut W) -> io::Result<()> {
        let Some(start) = self.turn_chrome.as_mut().and_then(|c| c.thinking.take()) else {
            return Ok(());
        };
        let elapsed = start.elapsed();
        self.erase(out)?;
        self.printed = None;
        self.text.clear();
        self.session_text.clear();
        self.reasoning_summary.clear();
        self.document_rows.take();
        self.wrapped_rows.take();
        self.kind = BandKind::Assistant;
        let Some(text) = completed_reasoning(elapsed) else {
            return Ok(());
        };
        let text = truncate_to_width(&text, usize::from(self.width));
        if super::session_viewport::diagnostics().owned {
            return super::append_session_rows(
                out,
                vec![Line::styled(
                    text,
                    self.theme.style("inactive").unwrap_or_default(),
                )],
                colour::level(),
            )
            .map(|_| ());
        }
        write_styled_line(
            &Line::styled(text, self.theme.style("inactive").unwrap_or_default()),
            colour::level(),
            out,
        )?;
        out.write_all(b"\r\n")
    }
}

#[cfg(test)]
mod status_tests {
    use super::*;
    use crate::tty::{HistoryStore, InteractiveState};

    fn chrome(now: Instant) -> TurnChrome {
        let state = InteractiveState::with_history(
            HistoryStore::in_memory("turn-chrome-status", Some("turn-chrome-status".to_owned())),
            (100, 30),
        );
        TurnChrome::new(&state, now)
    }

    #[test]
    fn controls_never_uses_the_busy_status_as_a_permission_badge() {
        let mut chrome = chrome(Instant::now());
        chrome.mode = Some(Line::from("· Honking…"));
        assert_eq!(chrome.controls(80).to_string().trim(), "");

        chrome.mode = super::super::ui::mode_segment(
            crate::permissions::PermissionMode::BypassPermissions,
            "shift+tab",
            &super::super::theme::Theme::default(),
        );
        assert_eq!(chrome.controls(80).to_string(), "Bypass");
        assert_eq!(chrome.controls(4).to_string(), "Byp");
    }

    #[test]
    fn permission_mode_badges_use_plain_labels_for_every_non_default_mode() {
        let theme = super::super::theme::Theme::default();
        let cases = [
            (
                crate::permissions::PermissionMode::AcceptEdits,
                "accept edits",
                "Edits",
            ),
            (
                crate::permissions::PermissionMode::Plan,
                "plan mode",
                "Plan",
            ),
            (
                crate::permissions::PermissionMode::BypassPermissions,
                "bypass permissions",
                "Bypass",
            ),
            (crate::permissions::PermissionMode::DontAsk, "don't ask", "Don't ask"),
            (crate::permissions::PermissionMode::Auto, " default", "Auto"),
        ];

        for (mode, title, expected_badge) in cases {
            let line = super::super::ui::mode_segment(mode, "shift+tab", &theme)
                .expect("non-default modes have an indicator");
            let indicator = line.to_string();
            assert!(indicator.starts_with(title), "{indicator:?}");
            assert!(!indicator.contains('⏵'), "{indicator:?}");
            assert!(!indicator.contains('◉'), "{indicator:?}");
            assert!(!indicator.contains('⊘'), "{indicator:?}");
            assert!(!indicator.contains('⚙'), "{indicator:?}");
            assert_eq!(
                super::super::ui::compact_permission_segment(line).to_string(),
                expected_badge
            );
        }
    }

    #[test]
    fn output_count_keeps_moving_after_an_intermediate_usage_snapshot() {
        let now = Instant::now();
        let mut chrome = chrome(now);
        chrome.streamed_text("abcdefgh");
        chrome.usage(&serde_json::json!({"output_tokens": 0}), now);
        assert_eq!(chrome.current_output_tokens(), (2, true));

        chrome.usage(&serde_json::json!({"output_tokens": 10}), now);
        assert_eq!(chrome.current_output_tokens(), (10, false));
        chrome.streamed_text("ijkl");
        assert_eq!(chrome.current_output_tokens(), (11, true));

        chrome.usage(&serde_json::json!({"completion_tokens": 12}), now);
        assert_eq!(chrome.current_output_tokens(), (12, false));
        chrome.usage(&serde_json::json!({"output_tokens": 0}), now);
        assert_eq!(chrome.current_output_tokens(), (12, false));
    }

    #[test]
    fn request_totals_hide_estimate_markers_and_restart_cleanly() {
        let now = Instant::now();
        let theme = Theme::default();
        let mut chrome = chrome(now);
        chrome.usage(&serde_json::json!({"output_tokens": 12}), now);
        chrome.next_request(now);
        chrome.streamed_text("abcd");
        let estimated = chrome.phase_status(
            Span::raw("Working"),
            Duration::from_secs(3),
            100,
            &theme,
            false,
        );
        assert!(estimated.to_string().contains("↓ 13 tokens"));
        assert!(!estimated.to_string().contains('~'));

        chrome.usage(&serde_json::json!({"output_tokens": 3}), now);
        let exact = chrome.phase_status(
            Span::raw("Working"),
            Duration::from_secs(3),
            100,
            &theme,
            false,
        );
        assert!(exact.to_string().contains("↓ 15 tokens"));
        assert!(!exact.to_string().contains('~'));

        chrome.next_request(now);
        chrome.streamed_text("abcdefgh");
        chrome.next_request(now);
        assert_eq!(chrome.prior_tokens, 17);
        assert!(chrome.prior_tokens_estimated);

        chrome.restart(now);
        assert_eq!(chrome.current_output_tokens(), (0, false));
        assert_eq!(chrome.prior_tokens, 0);
        assert!(!chrome.prior_tokens_estimated);
    }

    #[test]
    fn long_activity_labels_cannot_hide_cancel_or_live_tokens() {
        let now = Instant::now();
        let theme = Theme::default();
        let mut chrome = chrome(now);
        chrome.streamed_text("abcdefgh");
        for width in [0, 1, 4, 8, 17, 18, 39, 40, 80, 100] {
            let line = chrome.phase_status(
                Span::raw("Working on a very long activity label ".repeat(20)),
                Duration::from_secs(12),
                width,
                &theme,
                false,
            );
            let rendered = line.to_string();
            assert!(line.width() <= width, "width={width}: {rendered:?}");
            if width >= 8 {
                assert!(rendered.contains("Esc"), "width={width}: {rendered:?}");
            }
            if width >= 17 {
                assert!(rendered.contains("↓ 2"), "width={width}: {rendered:?}");
            }
        }
    }
}
