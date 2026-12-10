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
    request_tokens: Option<u64>,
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
            request_tokens: None,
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
        self.prior_tokens = self
            .prior_tokens
            .saturating_add(self.request_tokens.take().unwrap_or(0));
    }

    pub fn usage(&mut self, usage: &serde_json::Value, now: Instant) {
        self.footer.observe(usage, now);
        if let Some(n) = ["output_tokens", "completion_tokens", "candidatesTokenCount"]
            .into_iter()
            .find_map(|key| usage.get(key)?.as_u64())
        {
            self.request_tokens = Some(n);
        }
    }

    pub fn restart(&mut self, now: Instant) {
        self.started = now;
        self.thinking = None;
        self.prior_tokens = 0;
        self.request_tokens = None;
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
                if width >= 22 {
                    format!("  {glyph} Thinking")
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
        let lead = Span::styled(truncate_to_width(&lead.content, width), lead.style);
        // Each fact has widest-to-narrowest forms. Sessions keep effort in the
        // identity footer; standalone output retains its existing effort chip.
        let token_part = (self.request_tokens.is_some() || self.prior_tokens > 0).then(|| {
            let n = self
                .prior_tokens
                .saturating_add(self.request_tokens.unwrap_or(0));
            if n < 1000 {
                format!("↓ {n} tokens")
            } else {
                format!("↓ {:.1}k tokens", n as f64 / 1000.0)
            }
        });
        let parts: Vec<Vec<String>> = vec![
            vec![duration(elapsed)],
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
            token_part.map(|part| vec![part]).unwrap_or_default(),
        ];
        let dim = theme.style("inactive").unwrap_or_default();
        let mut line = Line::from(lead);
        let room = width.saturating_sub(line.width());
        let mut shown = String::new();
        let mut used = 3; // space and parentheses
        for forms in parts {
            let Some(part) = forms.iter().find(|part| {
                let separator = if shown.is_empty() { "" } else { " · " };
                used + super::band_width(part) + super::band_width(separator) <= room
            }) else {
                continue;
            };
            let separator = if shown.is_empty() { "" } else { " · " };
            used += super::band_width(part) + super::band_width(separator);
            shown.push_str(separator);
            shown.push_str(part);
        }
        if !shown.is_empty() {
            line.spans.push(Span::styled(format!(" ({shown})"), dim));
        }
        line
    }

    pub(super) fn controls(&self, width: usize) -> Line<'static> {
        let indent = " ".repeat(super::ui::design::content_inset(
            u16::try_from(width).unwrap_or(u16::MAX),
        ));
        let room = width.saturating_sub(indent.len());
        let mut line = super::ui::compact_permission_segment(self.mode.clone().unwrap_or_default());
        if line.width() > room {
            let label = line.to_string();
            let short = label.split(" (").next().unwrap_or(&label);
            let short = if super::band_width(short) <= room {
                short
            } else {
                short.trim_start_matches(|c: char| !c.is_alphabetic())
            };
            line = Line::styled(truncate_to_width(short, room), line.spans[0].style);
        }
        line.spans.insert(0, Span::raw(indent));
        line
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













































































































































































 
