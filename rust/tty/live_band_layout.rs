use ratatui::{
    style::Modifier,
    text::{Line, Span},
};

use super::{
    BandFrame, BandKind, BandRows, LiveBand, SharedDocument, keybindings,
    live_review::{Direction, Review},
    theme::Theme,
    truncate_to_width,
};

fn composer_rule(row: &str) -> bool {
    let trimmed = row.trim();
    (!trimmed.is_empty() && trimmed.chars().all(|c| c == '─'))
        || trimmed.starts_with('╭')
        || trimmed.starts_with('╰')
}

fn composer_top_rule(row: &str) -> bool {
    row.trim_start().starts_with('╭')
}

fn composer_bottom_rule(row: &str) -> bool {
    row.trim_start().starts_with('╰')
}

fn composer_prompt(row: &str) -> bool {
    let trimmed = row.trim_start();
    trimmed.starts_with(['❯', '>'])
        || trimmed
            .strip_prefix('│')
            .is_some_and(|content| content.trim_start().starts_with(['❯', '>']))
}

fn reasoning_summary_preview(text: &str) -> Option<String> {
    let summary = super::display_multiline_text(text)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .last()
        .map(str::to_owned)?;
    Some(summary)
}

fn reasoning_text_preview(
    text: &str,
    marker: &'static str,
    width: u16,
    theme: &Theme,
) -> Vec<Line<'static>> {
    const PREVIEW_ROWS: usize = 3;
    let inset = super::ui::design::conversation_rail_inset(width);
    let conversation_width =
        super::ui::design::conversation_width(usize::from(width).saturating_sub(inset));
    let body_width = conversation_width
        .saturating_sub(super::band_width(marker))
        .max(1);
    let clean = super::display_multiline_text(text);
    let lines = super::wrap_band_text(&clean, body_width as u16)
        .into_iter()
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>();
    let style = theme
        .style("inactive")
        .unwrap_or_default()
        .add_modifier(ratatui::style::Modifier::ITALIC);
    lines
        .iter()
        .skip(lines.len().saturating_sub(PREVIEW_ROWS))
        .enumerate()
        .map(|(index, line)| {
            Line::from(vec![
                Span::styled(if index == 0 { marker } else { "  " }, style),
                Span::styled(truncate_to_width(line, body_width), style),
            ])
        })
        .collect()
}

struct Slots<'a> {
    live_room: usize,
    mode_below: bool,
    controls: Option<Line<'static>>,
    metrics: Vec<Line<'static>>,
    footer: &'a [String],
    draft: &'a [String],
    tail: &'a [String],
    prompt: Option<&'a String>,
    tail_prompt: Option<usize>,
    bottom_rule: bool,
}

impl Slots<'_> {
    fn review_space(&self, budget: usize) -> (usize, bool, bool) {
        // `slots()` clamps `draft_rows` to the budget, but `self.draft` here is
        // the FULL draft snapshot, which `busy_turn::DraftSnapshot` can render
        // to up to 3 rows even in ordinary mode. On a short terminal (budget
        // 1–2) `budget - draft.len()` underflowed: a debug build panicked on
        // PgUp during a live turn, and release wrapped to a huge `room`. Use a
        // saturating subtraction and only offer status/prompt rows when they
        // actually fit.
        let free = budget
            .saturating_sub(self.draft.len())
            .saturating_sub(usize::from(self.bottom_rule));
        let status = free >= 2;
        let prompt = self.prompt.is_some() && free >= 3;
        (
            free.saturating_sub(usize::from(status))
                .saturating_sub(usize::from(prompt)),
            status,
            prompt,
        )
    }
}

pub(super) fn page_keys_available(bindings: &[keybindings::Binding]) -> bool {
    ["pageup", "pagedown"].iter().all(|key| {
        matches!(
            keybindings::resolve_key(
                &keybindings::parse_keystroke(key),
                &["Global", "Chat"],
                bindings
            ),
            keybindings::ResolveResult::None
        )
    })
}

impl LiveBand {
    /// The alternate-screen viewport owns a document, not a fixed preview
    /// window. Keep the complete in-flight segment in the overlay and let
    /// `session_viewport` choose the visible page. The inline fallback still
    /// uses the bounded `LiveTextRows` path below, so its erase accounting and
    /// scrollback behaviour remain unchanged.
    fn session_overlay_rows(&self) -> Option<SharedDocument> {
        if self.kind == BandKind::Reasoning
            || !super::session_viewport::diagnostics().owned
            || self.session_text.is_empty()
        {
            return None;
        }
        Some(
            self.document_rows
                .get_or_init(|| {
                    SharedDocument::new(super::ui::session_canonical_assistant(
                        &self.session_text,
                        &self.theme,
                    ))
                })
                .clone(),
        )
    }

    fn slots(&self) -> Slots<'_> {
        let draft_rows = self.draft.len().min(self.budget);
        let owned = super::session_viewport::diagnostics().owned;
        let owned_status = owned && self.frame.as_ref().is_some_and(|frame| frame.show_status);
        // An empty editor takes its prompt from the tail. Keep that row even
        // when the terminal has room for only the caret.
        let prompt_reserve = usize::from(owned && self.composer.is_some() && self.draft.is_empty());
        let live_reserve = usize::from(
            draft_rows + prompt_reserve < self.budget
                && (owned_status || !self.text.raw().trim().is_empty()),
        );
        let draft = &self.draft[self.draft.len() - draft_rows..];
        // Locate the editor row the idle frame published in the tail. A live
        // draft replaces its prompt and keeps only the upper separator.
        let tail_prompt_at = self
            .tail
            .iter()
            .rposition(|row| composer_prompt(row))
            .or_else(|| {
                self.composer.as_ref()?;
                let end = self.tail.len().checked_sub(1)?;
                let at = if composer_rule(&self.tail[end]) {
                    end.checked_sub(1)?
                } else {
                    end
                };
                self.tail[at].trim().is_empty().then_some(at)
            });
        let tail_end = self
            .tail
            .iter()
            .rposition(|row| !row.trim().is_empty())
            .map_or(0, |index| index + 1);
        let idle: &[String] = if self.draft.is_empty() {
            let mut end = tail_end;
            if end > 0
                && self.tail[end - 1].trim_start().starts_with('╰')
                && self
                    .tail
                    .get(tail_prompt_at.unwrap_or_default())
                    .is_some_and(|row| !row.trim().is_empty())
            {
                while end > 0 && self.tail[end - 1].trim().is_empty() {
                    end -= 1;
                }
            }
            &self.tail[..end]
        } else {
            tail_prompt_at
                .and_then(|prompt| {
                    self.tail[..prompt]
                        .iter()
                        .rposition(|row| composer_rule(row))
                })
                .map_or(&[][..], |at| &self.tail[at..at + 1])
        };
        let available = self.budget - draft_rows - live_reserve;
        let compact = super::ui::design::is_compact_width(self.width);
        let current_mode = super::busy_turn::current_mode();
        let mut mode_below = !compact
            && (current_mode.is_some()
                || self.turn_chrome.as_ref().is_some_and(|c| {
                    c.mode.is_some()
                        || (!self.draft_multiline
                            && self.can_review()
                            && self.live_text().total > self.budget)
                }))
            && self.frame.is_some()
            && self.budget >= 5
            && available >= 3;
        let bottom_rule = !self.draft.is_empty()
            && self.composer.is_some()
            && self.tail.iter().any(|row| composer_bottom_rule(row))
            && available > usize::from(mode_below);
        let mut remaining = available - usize::from(mode_below) - usize::from(bottom_rule);
        // Resolve the live mode once so a mid-turn switch is measured and
        // painted with the same label, even when only the metadata row fits.
        let controls = if owned || mode_below || compact {
            self.turn_chrome.as_ref().map(|chrome| {
                let width = usize::from(self.width);
                if let Some(mode) = current_mode {
                    super::ui::mode_segment(mode, &chrome.cycle_shortcut, &self.theme)
                        .map(|line| super::ui::compact_permission_segment_for_width(line, width))
                        .unwrap_or_default()
                } else {
                    chrome.controls(width)
                }
            })
        } else {
            None
        };
        let metrics = self
            .turn_chrome
            .as_ref()
            .zip(self.frame.as_ref())
            .map_or_else(Vec::new, |(chrome, frame)| {
                // Keep space for the composer and in-flight status before spending
                // spare rows on telemetry. Multiline and review have their own footer.
                if owned {
                    if remaining <= prompt_reserve {
                        return Vec::new();
                    }
                    let metadata_width =
                        super::ui::owned_metadata_width(self.width, controls.as_ref());
                    chrome
                        .footer
                        .compact_line(&chrome.effort, frame.ticked_at, metadata_width, &self.theme)
                        .into_iter()
                        .collect()
                } else if self.draft_multiline || self.review.is_some() {
                    Vec::new()
                } else {
                    let budget = remaining.saturating_sub(2).min(2);
                    chrome.footer.rows_without_context(
                        &chrome.effort,
                        frame.ticked_at,
                        self.width,
                        budget,
                        &self.theme,
                    )
                }
            });
        if mode_below
            && let Some(chrome) = self.turn_chrome.as_ref()
            && chrome.mode.as_ref().is_some_and(|mode| {
                super::ui::permission_badge_label(&mode.to_string()) == Some("Bypass")
            })
            && !owned
            && super::ui::bypass_needs_separate_row(
                &chrome.controls(usize::from(self.width)),
                &metrics,
                self.width,
                false,
            )
        {
            mode_below = false;
            remaining += 1;
        }
        let chrome_room = remaining - metrics.len();
        // The published tail ends at the editor. At <5 columns the prompt has
        // no marker, so its plain row is empty. Accept an older tail's lower
        // rule too, since queued turns can retain a submit-time snapshot.
        let prompt_at = idle
            .iter()
            .rposition(|row| composer_prompt(row))
            .or_else(|| {
                self.composer.as_ref()?;
                let end = idle.len().checked_sub(1)?;
                let at = if composer_rule(&idle[end]) {
                    end.checked_sub(1)?
                } else {
                    end
                };
                idle[at].trim().is_empty().then_some(at)
            });
        // A live draft owns the editor row; its separator must never claim a
        // second prompt slot.
        let prompt_at = if self.draft.is_empty() {
            prompt_at
        } else {
            None
        };
        let composer_rows = if prompt_at.is_some() {
            if idle.iter().any(|row| composer_bottom_rule(row)) {
                3
            } else if idle.iter().any(|row| composer_top_rule(row)) {
                2
            } else {
                1
            }
        } else {
            0
        };
        let reserve = composer_rows.min(chrome_room).min(self.budget);
        let footer_len = self
            .footer
            .iter()
            .rposition(|row| !row.trim().is_empty())
            .map_or(0, |index| index + 1);
        let footer_end = footer_len.min(self.footer.len());
        let footer_start = usize::from(owned_status && footer_end > 0);
        let footer = &self.footer[footer_start..footer_end];
        let footer = &footer[..footer.len().min(chrome_room - reserve)];
        let idle = if footer.is_empty() && self.draft.is_empty() {
            let mut end = idle.len();
            while end > 0 && idle[end - 1].trim().is_empty() {
                end -= 1;
            }
            &idle[..end]
        } else {
            idle
        };
        let tail_room = chrome_room - footer.len();
        let start = prompt_at.map_or(0, |at| (at + 1).saturating_sub(tail_room));
        let end = (start + tail_room).min(idle.len());
        let tail = &idle[start..end];
        Slots {
            live_room: self.budget
                - draft_rows
                - footer.len()
                - tail.len()
                - usize::from(mode_below)
                - metrics.len()
                - usize::from(bottom_rule),
            mode_below,
            controls,
            metrics,
            footer,
            draft,
            tail,
            prompt: prompt_at.map(|at| &idle[at]),
            tail_prompt: prompt_at
                .filter(|at| (start..end).contains(at))
                .map(|at| at - start),
            bottom_rule,
        }
    }

    fn can_review(&self) -> bool {
        self.frame.is_some()
            && self.review_enabled
            && !self.draft_multiline
            && self.kind == BandKind::Assistant
    }

    pub(super) fn page(&mut self, direction: Direction) -> bool {
        if !self.can_review() {
            return false;
        }
        let slots = self.slots();
        let live = slots.live_room;
        let (room, _, _) = slots.review_space(self.budget);
        if let Some(review) = &mut self.review {
            if (room == 0 && direction == Direction::Newer)
                || (room != 0 && !review.page(direction, live, room))
            {
                self.review = None;
            }
            return true;
        }
        if direction == Direction::Newer
            || room == 0
            || live == 0
            || self.text.raw().is_empty()
            || self.live_text().total <= live
        {
            return false;
        }
        self.review = Review::open(&self.text, self.width, &self.theme, live, room);
        self.review.is_some()
    }

    fn composer_caret(
        &self,
        draft_start: usize,
        slots: &Slots<'_>,
        prompt_row: Option<usize>,
    ) -> Option<(u16, usize)> {
        if let Some((x, y)) = self.draft_caret {
            let shown = y.checked_sub(self.draft.len() - slots.draft.len())?;
            return (shown < slots.draft.len())
                .then(|| (x.min(self.width.saturating_sub(1)), draft_start + shown));
        }
        if self.composer.is_some() && self.draft.is_empty() {
            return prompt_row.map(|row| {
                (
                    (super::band_width(&super::ui::composer_input_prefix(self.width, true))
                        + super::ui::design::composer_frame_offset(self.width))
                        as u16,
                    row,
                )
            });
        }
        None
    }

    pub(super) fn block_parts(&self) -> BandFrame {
        let slots = self.slots();
        let width = usize::from(self.width);
        let fit_draft = |row: &String| Line::from(truncate_to_width(row, width));
        let fit_tail = |row: &String, prompt: bool| {
            if self.composer.is_some() && prompt && (composer_prompt(row) || row.trim().is_empty())
            {
                // The tail is a submit-time snapshot. Rebuild only its chrome at the current width.
                let marker = super::ui::composer_input_prefix(self.width, true);
                let line = Line::styled(
                    marker,
                    self.theme
                        .style("suggestion")
                        .unwrap_or_default()
                        .add_modifier(Modifier::BOLD),
                );
                if self.width >= 40 {
                    super::ui::composer_frame_input(line, self.width, &self.theme)
                } else {
                    line
                }
            } else if self.composer.is_some() && composer_top_rule(row) {
                super::ui::composer_separator(self.width, &self.theme)
            } else if self.composer.is_some() && composer_bottom_rule(row) {
                super::ui::composer_bottom_rule(self.width, &self.theme)
            } else if self.composer.is_some() && composer_rule(row) {
                super::ui::composer_separator(self.width, &self.theme)
            } else {
                fit_draft(row)
            }
        };
        if let Some(review) = &self.review {
            let (room, show_status, show_prompt) = slots.review_space(self.budget);
            let mut rows: Vec<_> = review.rows(room).iter().map(|r| r.line.clone()).collect();
            let answer_rows = rows.len();
            if show_status {
                let (from, to, total) = review.range(room);
                let range = format!("Review {from}-{to}/{total}");
                let mut status = Line::from(Span::styled(
                    truncate_to_width(&range, width),
                    self.theme.style("suggestion").unwrap_or_default(),
                ));
                for hint in [" · PgUp older · PgDn newer", " · PgDn newer"] {
                    if status.width() + super::band_width(hint) <= width {
                        status.spans.push(Span::styled(
                            hint,
                            self.theme.style("inactive").unwrap_or_default(),
                        ));
                        break;
                    }
                }
                rows.push(status);
            }
            let prompt_row = slots.prompt.filter(|_| show_prompt).map(|p| {
                rows.push(fit_tail(p, true));
                rows.len() - 1
            });
            let draft_start = rows.len();
            rows.extend(slots.draft.iter().map(fit_draft));
            if slots.bottom_rule {
                rows.push(super::ui::composer_bottom_rule(self.width, &self.theme));
            }
            let caret = self.composer_caret(draft_start, &slots, prompt_row);
            let document_body_rows = rows.len();
            return BandFrame {
                answer_rows,
                document_body_rows,
                status_rows: 0,
                rows: rows.into(),
                caret,
            };
        }
        // Lay out the mutable suffix in its own coordinates. Translate the
        // document boundary and caret once, when publishing the whole frame.
        let document = self.session_overlay_rows();
        let offset = document.as_ref().map_or(0, |lines| lines.len());
        let mut rows = if document.is_some() || self.kind == BandKind::Reasoning {
            Vec::new()
        } else {
            self.styled_text_rows(slots.live_room)
        };
        let reasoning_preview = if self.kind == BandKind::Reasoning && slots.live_room > 0 {
            if let Some(summary) = reasoning_summary_preview(&self.reasoning_summary) {
                reasoning_text_preview(&summary, "◇ ", self.width, &self.theme)
            } else {
                let text = self.text.visible();
                reasoning_text_preview(text.as_ref(), "∴ ", self.width, &self.theme)
            }
        } else {
            Vec::new()
        };
        let reasoning_preview_len = reasoning_preview.len();
        let reasoning_preview_empty = reasoning_preview_len == 0;
        if !reasoning_preview_empty {
            rows.extend(reasoning_preview.into_iter().take(slots.live_room));
        }
        let placeholder = offset == 0
            && rows.is_empty()
            && self.kind == BandKind::Assistant
            && slots.live_room > 0
            && self.frame.is_some()
            && self.text.raw().trim().is_empty()
            && self.draft.is_empty()
            && self.footer.is_empty();
        if placeholder {
            // `truncate_to_width` is also required for the first-token
            // placeholder. Unlike streamed Markdown it bypasses the normal
            // wrapped-row layout, so a narrow terminal could soft-wrap this
            // single logical row while `visible` still counted one. TurnFinished
            // would then erase one row too few and leave the wrapped tail in
            // scrollback.
            let placeholder = super::ui::design::streaming_placeholder(&self.theme);
            let mut remaining = width;
            let mut spans = Vec::new();
            for span in placeholder.spans {
                if remaining == 0 {
                    break;
                }
                let source = span.content.as_ref();
                let source_width = super::band_width(source);
                let text = if source_width > remaining {
                    truncate_to_width(source, remaining)
                } else {
                    source.to_owned()
                };
                let used = super::band_width(&text);
                if !text.is_empty() {
                    spans.push(Span::styled(text, span.style));
                }
                remaining = remaining.saturating_sub(used);
                if used < source_width {
                    break;
                }
            }
            rows.push(Line::from(spans));
        }
        // Avoid a decorative live cursor at the end of streamed prose: it
        // changes wrapping at tight terminal breakpoints and jitters the dock.
        let answer_rows = if self.kind == BandKind::Reasoning {
            reasoning_preview_len
        } else {
            rows.len()
        };
        for (i, text) in slots.footer.iter().enumerate() {
            let line = match (&self.turn_chrome, &self.frame) {
                (Some(chrome), Some(f))
                    if i == 0 && f.show_status && !super::session_viewport::diagnostics().owned =>
                {
                    if self.kind == BandKind::Reasoning {
                        chrome.reasoning_status(f.ticked_at, width, &self.theme)
                    } else {
                        chrome.status(f, f.ticked_at, width, &self.theme)
                    }
                }
                (Some(_), _) if text.starts_with("Tip:") => Line::styled(
                    truncate_to_width(&format!("  ⎿  {text}"), width),
                    self.theme.style("inactive").unwrap_or_default(),
                ),
                _ => Line::from(text.clone()),
            };
            rows.push(line);
        }
        let document_body_rows = rows.len();
        if super::session_viewport::diagnostics().owned
            && let (Some(chrome), Some(frame)) = (&self.turn_chrome, &self.frame)
            && frame.show_status
        {
            let status = if self.kind == BandKind::Reasoning {
                chrome.reasoning_status(frame.ticked_at, width, &self.theme)
            } else {
                chrome.status(frame, frame.ticked_at, width, &self.theme)
            };
            rows.push(status);
        }
        let status_rows = rows.len() - document_body_rows;
        let tail_start = rows.len();
        rows.extend(
            slots
                .tail
                .iter()
                .enumerate()
                .map(|(i, row)| fit_tail(row, slots.tail_prompt == Some(i))),
        );
        let draft_start = rows.len();
        rows.extend(slots.draft.iter().map(fit_draft));
        if slots.bottom_rule {
            rows.push(super::ui::composer_bottom_rule(self.width, &self.theme));
        }
        let caret = self.composer_caret(
            draft_start,
            &slots,
            slots.tail_prompt.map(|at| tail_start + at),
        );
        let mut metrics = slots.metrics;
        if !slots.mode_below {
            // A narrow dock has only its metadata slot. Never reinterpret a
            // draft, suggestion or editor border as the model identity.
            if metrics.len() == 1
                && let Some(line) = slots.controls
                && line.width() > 0
                && let Some(metadata) = metrics.first_mut()
                && let Some(joined) =
                    super::ui::join_owned_footer_status(line, metadata, self.width)
            {
                rows.push(joined);
                metrics.clear();
            }
        } else if let Some(mut line) = slots.controls {
            let metadata_reserve = if metrics.len() == 1 {
                let text = metrics[0].to_string();
                let reserved = Span::raw(text.trim_start()).width() + 2;
                if line.width() + reserved <= width {
                    reserved
                } else {
                    0
                }
            } else {
                0
            };
            let hint = if line.to_string().trim().is_empty() {
                "PgUp to review"
            } else {
                " · PgUp to review"
            };
            if cfg!(windows)
                && self.can_review()
                && slots.live_room != 0
                && line.width() + super::band_width(hint) <= width - metadata_reserve
                && self
                    .wrapped_rows
                    .get()
                    .is_some_and(|r| r.total > slots.live_room)
            {
                line.spans.push(Span::styled(
                    hint,
                    self.theme.style("inactive").unwrap_or_default(),
                ));
            }
            if metrics.len() == 1
                && let Some(joined) = if super::session_viewport::diagnostics().owned {
                    super::ui::join_owned_footer_status(line.clone(), &metrics[0], self.width)
                } else {
                    super::ui::join_compact_footer_status(line.clone(), &metrics[0], self.width)
                }
            {
                rows.push(joined);
                metrics.clear();
            } else {
                if super::session_viewport::diagnostics().owned {
                    line.spans.insert(
                        0,
                        Span::raw(
                            " ".repeat(super::ui::design::conversation_rail_inset(self.width)),
                        ),
                    );
                }
                rows.push(line);
            }
        }
        if super::session_viewport::diagnostics().owned {
            for line in &mut metrics {
                super::ui::align_metadata_right(line, self.width, &self.theme);
            }
        }
        rows.extend(metrics);
        let has_metadata = rows.len() > document_body_rows;
        if super::session_viewport::diagnostics().owned {
            for line in rows.iter_mut().skip(document_body_rows) {
                if line.width() < usize::from(self.width) {
                    line.spans.push(ratatui::text::Span::raw(
                        " ".repeat(usize::from(self.width) - line.width()),
                    ));
                }
            }
        }
        if super::session_viewport::diagnostics().owned
            && has_metadata
            && let Some(last) = rows.last_mut()
        {
            let right_padding = width.saturating_sub(1).saturating_sub(last.width());
            last.spans.push(Span::raw(" ".repeat(right_padding)));
        }
        BandFrame {
            answer_rows: offset + answer_rows,
            document_body_rows: offset + document_body_rows,
            status_rows,
            rows: BandRows {
                document,
                tail: rows,
            },
            caret: caret.map(|(x, y)| (x, offset + y)),
        }
    }
}

#[cfg(test)]
mod reasoning_layout_tests {
    use super::*;
    use crate::tty::{HistoryStore, InteractiveState};

    #[test]
    fn live_reasoning_preview_shows_provider_text_without_fabricating_a_summary() {
        // Inline frames also read the shared viewport while choosing their status row.
        let _serial = super::super::session_viewport::render_test_lock();
        let now = std::time::Instant::now();
        let state = InteractiveState::with_history(
            HistoryStore::in_memory("live-reasoning-layout", Some("live-reasoning".into())),
            (80, 24),
        );
        let text = (0..32)
            .map(|index| format!("reasoning step {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut band = LiveBand::with_rows(80, 20);
        let mut chrome = super::super::turn_chrome::TurnChrome::new(&state, now);
        chrome.mode = None;
        chrome.thinking = Some(now);
        band.turn_chrome = Some(chrome);
        band.frame = Some(super::super::TurnFrame {
            show_status: true,
            tip: None,
            spinner: 0,
            verb: "Thinking".to_owned(),
            started_at: now,
            ticked_at: now,
        });
        band.kind = BandKind::Reasoning;
        band.push(BandKind::Reasoning, &text).unwrap();
        band.refresh_footer(now);

        let frame = band.block_parts();
        let output = frame
            .rows
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(frame.rows.len() <= 5, "rows={:?}", frame.rows);
        assert!(output.contains("reasoning step"), "{output:?}");
        assert!(output.contains("Analyzing request"), "{output:?}");
        assert!(!output.contains("Thinking"), "{output:?}");
        assert!(!output.contains("Waiting"), "{output:?}");
        assert_eq!(output.matches("Analyzing request").count(), 1, "{output:?}");
        assert_eq!(output.matches("Esc cancel").count(), 1, "{output:?}");
    }

    #[test]
    fn reasoning_preview_uses_the_shared_conversation_measure() {
        let text = "Thought details should keep their continuation indent. ".repeat(24);
        let theme = super::super::theme::Theme::default();
        for width in [80, 120, 172] {
            let rows = reasoning_text_preview(&text, "∴ ", width, &theme);
            let inset = super::super::ui::design::conversation_rail_inset(width);
            let room = super::super::ui::design::conversation_width(
                usize::from(width).saturating_sub(inset),
            );
            assert!(!rows.is_empty(), "width={width}");
            assert!(rows.iter().all(|row| row.width() <= room));
            assert!(rows[0].to_string().starts_with("∴ "));
            if rows.len() > 1 {
                assert!(rows[1].to_string().starts_with("  "));
            }
        }
    }

    #[test]
    fn reasoning_previews_align_after_retained_viewport_wrapping() {
        let text = "Reasoning detail wraps at the same canonical conversation measure. ".repeat(12);
        let theme = super::super::theme::Theme::default();
        for marker in ["∴ ", "◇ "] {
            for width in [18, 39, 40, 64, 80, 120, 172] {
                let preview = reasoning_text_preview(&text, marker, width, &theme);
                let mut physical = Vec::new();
                for (source, line) in preview.iter().enumerate() {
                    super::super::session_viewport::wrap_document_line(
                        line,
                        source,
                        width,
                        0,
                        &mut physical,
                    );
                }
                let inset = super::super::ui::design::conversation_rail_inset(width);
                let first_prefix = format!("{}{}", " ".repeat(inset), marker);
                let continuation = " ".repeat(inset + Span::raw(marker).width());
                let measure = super::super::ui::design::conversation_width(
                    usize::from(width).saturating_sub(inset),
                );
                assert!(
                    physical.len() >= preview.len(),
                    "width={width} marker={marker}"
                );
                assert!(physical[0].line.to_string().starts_with(&first_prefix));
                assert!(
                    physical
                        .iter()
                        .skip(1)
                        .any(|row| row.line.to_string().starts_with(&continuation)),
                    "width={width} marker={marker}"
                );
                assert!(
                    physical
                        .iter()
                        .all(|row| row.line.width() <= usize::from(width))
                );
            }
        }
    }

    #[test]
    fn live_reasoning_shows_streamed_content_and_prefers_provider_summary() {
        let _serial = super::super::session_viewport::render_test_lock();
        let now = std::time::Instant::now();
        let state = InteractiveState::with_history(
            HistoryStore::in_memory("live-reasoning-summary", Some("live-summary".into())),
            (100, 24),
        );
        let mut band = LiveBand::with_rows(100, 20);
        let mut chrome = super::super::turn_chrome::TurnChrome::new(&state, now);
        chrome.mode = None;
        band.turn_chrome = Some(chrome);
        band.frame = Some(super::super::TurnFrame {
            show_status: true,
            tip: None,
            spinner: 0,
            verb: "Thinking".to_owned(),
            started_at: now,
            ticked_at: now,
        });

        let mut output = Vec::new();
        band.apply(
            &mut output,
            &super::super::TurnEvent::Usage(serde_json::json!({"output_tokens": 0})),
        )
        .unwrap();
        band.apply(
            &mut output,
            &super::super::TurnEvent::ReasoningText(
                "The model is checking project files before editing.".to_owned(),
            ),
        )
        .unwrap();
        band.apply(
            &mut output,
            &super::super::TurnEvent::ReasoningSummary(
                "Comparing the request with the available model and project context.".to_owned(),
            ),
        )
        .unwrap();

        let rendered = band
            .block_parts()
            .rows
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("Comparing the request"), "{rendered:?}");
        assert!(!rendered.contains("checking project files"), "{rendered:?}");
        assert_eq!(
            rendered.matches("Analyzing request").count(),
            1,
            "{rendered:?}"
        );
        assert_eq!(rendered.matches("Esc cancel").count(), 1, "{rendered:?}");
        let token_status = rendered
            .lines()
            .find(|row| row.contains("Esc cancel"))
            .unwrap_or_default();
        assert!(token_status.contains("↓ 30 tokens"), "{rendered:?}");
        assert!(!token_status.contains('~'), "{rendered:?}");
        assert!(!token_status.contains("↓ 0 tokens"), "{rendered:?}");
        assert_eq!(
            reasoning_summary_preview("正在比较请求和项目内容。"),
            Some("正在比较请求和项目内容。".to_owned())
        );

        band.apply(
            &mut output,
            &super::super::TurnEvent::Usage(serde_json::json!({"output_tokens": 42})),
        )
        .unwrap();
        let rendered = band
            .block_parts()
            .rows
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("42 tokens"), "{rendered:?}");
        assert!(!rendered.contains("~42 tokens"), "{rendered:?}");
    }

    #[test]
    fn owned_busy_dock_keeps_the_caret_when_metadata_does_not_fit() {
        use crate::tty::{turn_chrome::TurnChrome, turn_frame_for, ui};

        let width = 96;
        let _viewport = super::super::session_viewport::test_viewport(width, 24);
        let state = InteractiveState::with_history(
            HistoryStore::in_memory("short-busy", Some("model".into())),
            (width, 24),
        );
        let now = std::time::Instant::now();
        let (mut frame, _) = turn_frame_for(&state, now);
        frame.show_status = true;
        let mut band = LiveBand::with_rows(width, 24);
        band.turn_chrome = Some(TurnChrome::new(&state, now));
        band.set_frame(frame.clone());
        band.composer = Some((frame, Vec::new()));
        band.tail = vec![
            ui::composer_separator(width, &band.theme).to_string(),
            ui::composer_input_prefix(width, true),
            ui::composer_bottom_rule(width, &band.theme).to_string(),
        ];
        for delta in ["", "answer"] {
            band.push(BandKind::Assistant, delta).unwrap();
            for draft_rows in 0..=3 {
                band.draft = vec!["│  草稿│".to_owned(); draft_rows];
                band.draft_caret = draft_rows.checked_sub(1).map(|row| (7, row));
                for height in [8, 5, 4, 3, 2, 1, 8] {
                    band.budget = height;
                    band.refresh_footer(now);
                    let rendered = band.block_parts();
                    let (x, y) = rendered.caret.expect("busy editor stays on screen");
                    let row = rendered.rows[y].to_string();
                    if draft_rows == 0 {
                        assert!(row.contains('❯'));
                        assert_eq!(x, 3);
                    } else {
                        assert!(row.contains("草稿"));
                        assert_eq!(x, 7);
                    }
                    let dock = rendered.rows.len() - rendered.document_body_rows;
                    assert!(dock - rendered.status_rows <= height);
                    if height == 8 {
                        assert_eq!(band.slots().metrics.len(), 1);
                    }
                }
            }
        }
    }

    #[test]
    fn busy_context_shares_the_footer_below_the_composer() {
        let _viewport = super::super::session_viewport::test_viewport(80, 12);
        let now = std::time::Instant::now();
        let model = format!("provider/busy-context-model-{}", std::process::id());
        crate::deployment_limits::register(
            &format!("gateway-busy-context-{}", std::process::id()),
            &model,
            crate::deployment_limits::DeploymentLimits {
                context_window: Some(1_000_000),
                max_output: Some(128_000),
            },
        );
        let mut state = InteractiveState::with_history(
            HistoryStore::in_memory("busy-context-position", Some(model)),
            (80, 24),
        );
        let model = format!("provider/busy-context-model-{}", std::process::id());
        state.identity.apply_client(super::super::ClientIdentity {
            model: "Busy gateway model".into(),
            model_id: model.clone(),
            deployment_origin: None,
            usage: None,
            wire: crate::api::ProviderKind::Anthropic,
            profile: None,
            credential: super::super::CredentialStatus::ApiKey,
            account_route: false,
            effort: crate::api::EffortReport::Auto,
        });
        let theme = super::super::theme::Theme::default();
        let terminal_height = 12usize;
        let mut band = LiveBand::with_rows(80, terminal_height);
        let mut chrome = super::super::turn_chrome::TurnChrome::new(&state, now);
        chrome.mode = None;
        band.turn_chrome = Some(chrome);
        let frame = super::super::TurnFrame {
            show_status: true,
            tip: None,
            spinner: 0,
            verb: "Thinking".to_owned(),
            started_at: now,
            ticked_at: now,
        };
        band.frame = Some(frame.clone());
        band.composer = Some((frame, Vec::new()));
        let top = super::super::ui::composer_separator(80, &theme).to_string();
        let prompt = super::super::ui::composer_frame_input(
            Line::from(super::super::ui::composer_input_prefix(80, true)),
            80,
            &theme,
        )
        .to_string();
        let bottom = super::super::ui::composer_bottom_rule(80, &theme).to_string();
        band.tail = vec![top, prompt, bottom.clone(), "  ".to_owned()];

        let before_usage = band
            .block_parts()
            .rows
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(
            before_usage.matches("1M").count(),
            1,
            "known capacity is shown once before the first response: {before_usage:?}"
        );
        assert!(
            !before_usage.contains('%'),
            "usage percentage requires a provider usage observation: {before_usage:?}"
        );
        let compact_rows = band.block_parts().rows;
        let identity = compact_rows
            .iter()
            .find(|row| row.to_string().contains(&format!("{model} auto")))
            .map(Line::to_string);
        assert_eq!(compact_rows.last().map(Line::to_string), identity);
        let idle_rows = band.block_parts().rows;
        let idle_caret_row = band.block_parts().caret.unwrap().1;
        let idle_composer_top = idle_rows
            .iter()
            .position(|row| composer_top_rule(&row.to_string()))
            .unwrap();
        let idle_identity_row = idle_rows
            .iter()
            .position(|row| row.to_string().contains(&format!("{model} auto")))
            .unwrap();

        band.apply(
            &mut Vec::new(),
            &super::super::TurnEvent::Usage(serde_json::json!({
                "input_tokens": 2000,
                "output_tokens": 0
            })),
        )
        .unwrap();
        band.refresh_footer(now);
        let rows = band.block_parts().rows;
        let rendered = rows.iter().map(Line::to_string).collect::<Vec<_>>();
        assert_eq!(
            rendered.iter().filter(|row| row.contains("% 1M")).count(),
            1,
            "{rendered:?}"
        );
        let context_row = rows
            .iter()
            .position(|row| row.to_string().contains("% 1M"))
            .expect("context usage row");
        let composer_row = rows
            .iter()
            .position(|row| composer_top_rule(&row.to_string()))
            .expect("composer top border");
        assert!(composer_row < context_row, "{rendered:?}");
        assert_eq!(context_row + 1, rows.len(), "{rendered:?}");
        let identity_row = rows
            .iter()
            .position(|row| row.to_string().contains(&format!("{model} auto")))
            .unwrap();
        assert_eq!(
            rows.last().map(Line::to_string),
            rows.get(identity_row).map(Line::to_string)
        );
        assert!(rows.len() <= terminal_height);
        let busy_frame = band.block_parts();
        let busy_caret_row = busy_frame.caret.unwrap().1;
        let busy_composer_top = busy_frame
            .rows
            .iter()
            .position(|row| composer_top_rule(&row.to_string()))
            .unwrap();
        let busy_identity_row = busy_frame
            .rows
            .iter()
            .position(|row| row.to_string().contains(&format!("{model} auto")))
            .unwrap();
        assert_eq!(
            busy_caret_row - busy_composer_top,
            idle_caret_row - idle_composer_top,
            "busy status/context must not change caret position inside the dock"
        );
        assert_eq!(
            busy_identity_row - busy_composer_top,
            idle_identity_row - idle_composer_top,
            "busy status/context must not change model footer position inside the dock"
        );
        assert_eq!(
            busy_frame.rows.last().map(Line::to_string),
            rows.last().map(Line::to_string)
        );
        assert_eq!(rows[context_row].width(), 80);
        assert_eq!(rows[context_row].to_string().trim_end().len(), 80);
        let body_rows = band.block_parts().document_body_rows;
        assert!(body_rows <= composer_row);
        assert!(
            rows.last()
                .is_some_and(|row| !row.to_string().trim().is_empty())
        );
    }

    #[test]
    fn busy_prompt_detection_keeps_shared_prefix_and_caret_at_narrow_breakpoints() {
        let _serial = super::super::session_viewport::render_test_lock();
        for width in [17, 18, 39, 40, 88, 104] {
            let mut band = LiveBand::with_rows(width, 8);
            let now = std::time::Instant::now();
            let marker = super::super::ui::composer_input_prefix(width, true);
            let frame = super::super::TurnFrame {
                show_status: false,
                tip: None,
                spinner: 0,
                verb: "Thinking".to_owned(),
                started_at: now,
                ticked_at: now,
            };
            band.composer = Some((frame, Vec::new()));
            let prompt = if width >= 40 {
                super::super::ui::composer_frame_input(
                    Line::from(marker.clone()),
                    width,
                    &band.theme,
                )
                .to_string()
            } else {
                marker.clone()
            };
            band.tail = vec![prompt];

            let rendered = band.block_parts();
            let prompt_row = rendered
                .rows
                .iter()
                .position(|row| composer_prompt(&row.to_string()))
                .expect("the submit-time prompt should be rebuilt at the current width");
            assert_eq!(
                rendered.caret,
                Some((
                    (super::super::band_width(&marker)
                        + super::super::ui::design::composer_frame_offset(width))
                        as u16,
                    prompt_row
                )),
                "width={width}"
            );
        }
    }

    #[test]
    fn boxed_busy_composer_keeps_borders_and_caret_when_editing() {
        let _serial = super::super::session_viewport::render_test_lock();
        for width in [40, 80, 120] {
            let now = std::time::Instant::now();
            let mut band = LiveBand::with_rows(width, 12);
            let marker = super::super::ui::composer_input_prefix(width, true);
            let theme = &band.theme;
            let prompt = super::super::ui::composer_frame_input(
                Line::styled(
                    marker.clone(),
                    theme
                        .style("suggestion")
                        .unwrap_or_default()
                        .add_modifier(Modifier::BOLD),
                ),
                width,
                theme,
            )
            .to_string();
            band.composer = Some((
                super::super::TurnFrame {
                    show_status: false,
                    tip: None,
                    spinner: 0,
                    verb: "Thinking".to_owned(),
                    started_at: now,
                    ticked_at: now,
                },
                Vec::new(),
            ));
            band.tail = vec![
                super::super::ui::composer_separator(width, theme).to_string(),
                prompt.clone(),
                super::super::ui::composer_bottom_rule(width, theme).to_string(),
            ];

            let idle = band.block_parts();
            let prompt_row = idle
                .rows
                .iter()
                .position(|row| row.to_string() == prompt)
                .unwrap();
            assert!(
                idle.rows
                    .iter()
                    .any(|row| composer_top_rule(&row.to_string()))
            );
            assert!(
                idle.rows
                    .iter()
                    .any(|row| composer_bottom_rule(&row.to_string()))
            );
            assert_eq!(
                idle.caret,
                Some((
                    (super::super::band_width(&marker)
                        + super::super::ui::design::composer_frame_offset(width))
                        as u16,
                    prompt_row
                ))
            );

            band.draft = vec![
                super::super::ui::composer_frame_input(
                    Line::from(format!("{marker}draft")),
                    width,
                    theme,
                )
                .to_string(),
            ];
            band.draft_caret = Some((9, 0));
            let editing = band.block_parts();
            assert_eq!(
                editing
                    .rows
                    .iter()
                    .filter(|row| composer_top_rule(&row.to_string()))
                    .count(),
                1
            );
            assert_eq!(
                editing
                    .rows
                    .iter()
                    .filter(|row| composer_bottom_rule(&row.to_string()))
                    .count(),
                1
            );
            assert!(editing.rows.iter().any(|row| {
                let row = row.to_string();
                row.starts_with('│') && row.ends_with('│') && row.contains("draft")
            }));
            assert_eq!(editing.caret, Some((9, editing.rows.len() - 2)));
        }
    }

    #[test]
    fn waiting_status_replaces_the_duplicate_first_token_placeholder() {
        let _serial = super::super::session_viewport::render_test_lock();
        let now = std::time::Instant::now();
        let state = InteractiveState::with_history(
            HistoryStore::in_memory("busy-wait-placeholder", Some("busy-wait".into())),
            (80, 24),
        );
        let mut band = LiveBand::with_rows(80, 16);
        let mut chrome = super::super::turn_chrome::TurnChrome::new(&state, now);
        chrome.mode = None;
        band.turn_chrome = Some(chrome);
        band.frame = Some(super::super::TurnFrame {
            show_status: true,
            tip: None,
            spinner: 0,
            verb: "Thinking".to_owned(),
            started_at: now,
            ticked_at: now,
        });
        band.refresh_footer(now);

        let output = band
            .block_parts()
            .rows
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!output.contains("waiting for first token"), "{output:?}");
        assert!(output.contains("Esc cancel"), "{output:?}");
    }

    #[test]
    fn busy_status_keeps_a_cancel_hint_and_respects_the_shared_inset() {
        let now = std::time::Instant::now();
        let state = InteractiveState::with_history(
            HistoryStore::in_memory("busy-status-layout", Some("busy-status".into())),
            (80, 24),
        );
        let chrome = super::super::turn_chrome::TurnChrome::new(&state, now);
        let frame = super::super::TurnFrame {
            show_status: true,
            tip: None,
            spinner: 0,
            verb: "Thinking".to_owned(),
            started_at: now,
            ticked_at: now,
        };

        for width in [17, 18, 39, 40, 88, 104] {
            let line = chrome.status(&frame, now, width, &state.theme);
            let text = line.to_string();
            let inset = super::super::ui::design::composer_outer_inset(width as u16);

            assert!(text.contains("Esc"), "width={width}, {text:?}");
            assert!(line.width() <= width, "width={width}, {text:?}");
            assert!(
                text.starts_with(&" ".repeat(inset)),
                "width={width}, {text:?}"
            );
        }
    }

    #[test]
    fn bypass_and_long_model_share_one_footer_row() {
        let _serial = super::super::session_viewport::render_test_lock();
        let now = std::time::Instant::now();
        let mut state = InteractiveState::with_history(
            HistoryStore::in_memory("busy-bypass-footer", Some("busy-bypass".into())),
            (80, 24),
        );
        state.permission_mode = crate::permissions::PermissionMode::BypassPermissions;
        state.identity.model = "raccoon/a-very-long-model-name-for-footer-layout".to_owned();
        state.identity.effort = crate::api::EffortReport::Requested("max".to_owned());
        let mut band = LiveBand::with_rows(80, 12);
        band.turn_chrome = Some(super::super::turn_chrome::TurnChrome::new(&state, now));
        band.frame = Some(super::super::TurnFrame {
            show_status: true,
            tip: None,
            spinner: 0,
            verb: "Thinking".to_owned(),
            started_at: now,
            ticked_at: now,
        });
        band.refresh_footer(now);
        let rows = band.block_parts().rows;
        let footer = rows.last().expect("model footer").to_string();
        assert!(footer.trim_start().starts_with("Bypass"), "{footer:?}");
        assert!(footer.contains("max"), "{footer:?}");
        assert!(footer.contains("raccoon/"), "{footer:?}");
        assert!(rows.iter().all(|row| !row.to_string().trim().is_empty()));
    }

    #[test]
    fn busy_status_stays_above_the_composer_and_never_shares_bypass_row() {
        let _viewport = super::super::session_viewport::test_viewport(80, 12);
        let now = std::time::Instant::now();
        let mut state = InteractiveState::with_history(
            HistoryStore::in_memory("busy-status-placement", Some("busy-status".into())),
            (80, 24),
        );
        state.permission_mode = crate::permissions::PermissionMode::BypassPermissions;
        state.identity.model = "raccoon/sn-deepseek-v4-1-flash-1017".into();
        let mut band = LiveBand::with_rows(80, 12);
        band.turn_chrome = Some(super::super::turn_chrome::TurnChrome::new(&state, now));
        band.composer = Some((
            super::super::TurnFrame {
                show_status: true,
                tip: None,
                spinner: 0,
                verb: "Honking".into(),
                started_at: now,
                ticked_at: now,
            },
            Vec::new(),
        ));
        band.tail = vec!["│ ❯              │".into()];
        band.set_frame(super::super::TurnFrame {
            show_status: true,
            tip: None,
            spinner: 0,
            verb: "Honking".into(),
            started_at: now,
            ticked_at: now,
        });
        band.refresh_footer(now);
        let rows = band.block_parts().rows;
        let text = rows.iter().map(Line::to_string).collect::<Vec<_>>();
        let status = text.iter().position(|row| row.contains("Honking")).unwrap();
        let composer = text.iter().position(|row| row.contains("❯")).unwrap();
        let bypass = text.iter().position(|row| row.contains("Bypass")).unwrap();
        assert!(status < composer, "{text:?}");
        assert!(composer < bypass, "{text:?}");
        assert_eq!(text.iter().filter(|row| row.contains("Honking")).count(), 1);
        assert!(!text[bypass].contains("Honking"), "{text:?}");
        assert!(text.last().is_some_and(|row| row.contains("raccoon/")));
    }

    #[test]
    fn busy_permission_footer_keeps_plain_labels_beside_long_models() {
        use crate::permissions::PermissionMode as Mode;

        let now = std::time::Instant::now();
        for width in [35, 48] {
            let _viewport = super::super::session_viewport::test_viewport(width, 12);
            let rail = " ".repeat(super::super::ui::design::conversation_rail_inset(width));
            let mut state = InteractiveState::with_history(
                HistoryStore::in_memory("busy-permissions", Some("busy-permissions".into())),
                (width, 24),
            );
            state.identity.model = "router/布局-终端-Café-模型-long-provider-model".into();
            state.identity.effort = crate::api::EffortReport::Requested("max".into());
            for (mode, label) in [
                (Mode::BypassPermissions, "Bypass"),
                (Mode::AcceptEdits, "Edits"),
                (Mode::Plan, "Plan"),
            ] {
                state.permission_mode = mode;
                let mut band = LiveBand::with_rows(width, 12);
                band.turn_chrome = Some(super::super::turn_chrome::TurnChrome::new(&state, now));
                band.set_frame(super::super::TurnFrame {
                    show_status: true,
                    tip: None,
                    spinner: 0,
                    verb: "Thinking".into(),
                    started_at: now,
                    ticked_at: now,
                });
                band.refresh_footer(now);
                let rows = band.block_parts().rows;
                let footer = rows.last().expect("model footer").to_string();
                assert!(
                    footer.starts_with(&format!("{rail}{label}  ")),
                    "{footer:?}"
                );
                assert!(footer.contains("router/"), "{footer:?}");
                assert!(footer.trim_end().ends_with("max"), "{footer:?}");
                assert!(Span::raw(footer.as_str()).width() <= usize::from(width));
            }
        }
    }

    #[test]
    fn busy_mode_fallback_aligns_with_composer_when_metadata_does_not_fit() {
        let width = 48;
        let _viewport = super::super::session_viewport::test_viewport(width, 12);
        let now = std::time::Instant::now();
        let mut state = InteractiveState::with_history(
            HistoryStore::in_memory("busy-mode-fallback", Some("busy-mode-fallback".into())),
            (width, 24),
        );
        state.permission_mode = crate::permissions::PermissionMode::Plan;
        state.identity.model = format!("provider/{}", "long-model-name".repeat(8));
        state.identity.effort = crate::api::EffortReport::Requested("max".to_owned());

        let mut band = LiveBand::with_rows(width, 12);
        band.turn_chrome = Some(super::super::turn_chrome::TurnChrome::new(&state, now));
        let frame = super::super::TurnFrame {
            show_status: true,
            tip: None,
            spinner: 0,
            verb: "Thinking".to_owned(),
            started_at: now,
            ticked_at: now,
        };
        band.composer = Some((frame.clone(), Vec::new()));
        band.tail = vec![
            super::super::ui::composer_separator(width, &band.theme).to_string(),
            super::super::ui::composer_frame_input(
                Line::from(super::super::ui::composer_input_prefix(width, true)),
                width,
                &band.theme,
            )
            .to_string(),
            super::super::ui::composer_bottom_rule(width, &band.theme).to_string(),
        ];
        band.set_frame(frame);
        band.refresh_footer(now);

        let rows = band.block_parts().rows;
        let text = rows.iter().map(Line::to_string).collect::<Vec<_>>();
        let input = text
            .iter()
            .find(|row| row.contains('❯'))
            .expect("busy composer");
        let mode = text
            .iter()
            .find(|row| row.contains("Plan"))
            .expect("busy mode badge");
        let rail = super::super::ui::design::conversation_rail_inset(width);
        assert_eq!(
            super::super::band_width(&input[..input.find('❯').unwrap()]),
            rail,
            "{text:?}"
        );
        assert_eq!(
            super::super::band_width(&mode[..mode.find("Plan").unwrap()]),
            rail,
            "{text:?}"
        );
        assert!(mode.contains("Plan"), "{text:?}");
    }
}
