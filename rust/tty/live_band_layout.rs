use ratatui::{
    style::Modifier,
    text::{Line, Span},
};

use super::{
    BandFrame, BandKind, LiveBand, keybindings,
    live_review::{Direction, Review},
    truncate_to_width,
};

fn session_document_rows(
    kind: BandKind,
    text: &str,
    theme: &super::theme::Theme,
) -> Vec<Line<'static>> {
    match kind {
        BandKind::Assistant => super::ui::session_canonical_assistant(text, theme),
        BandKind::Reasoning => {
            let rail_style = theme
                .style("permission")
                .unwrap_or_default()
                .remove_modifier(Modifier::ITALIC)
                .add_modifier(Modifier::BOLD);
            let body_style = theme
                .style("inactive")
                .unwrap_or_default()
                .remove_modifier(Modifier::ITALIC);
            text.split('\n')
                .map(|row| {
                    Line::from(vec![
                        Span::styled("  ┆ ", rail_style),
                        Span::styled(row.to_owned(), body_style),
                    ])
                })
                .collect()
        }
    }
}

fn composer_rule(row: &str) -> bool {
    let trimmed = row.trim();
    !trimmed.is_empty() && trimmed.chars().all(|c| c == '─')
}

struct Slots<'a> {
    live_room: usize,
    mode_below: bool,
    metrics: Vec<Line<'static>>,
    footer: &'a [String],
    draft: &'a [String],
    tail: &'a [String],
    prompt: Option<&'a String>,
    tail_prompt: Option<usize>,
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
        let free = budget.saturating_sub(self.draft.len());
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
    fn session_overlay_rows(&self) -> Option<Vec<Line<'static>>> {
        if !super::session_viewport::diagnostics().owned || self.session_text.is_empty() {
            return None;
        }
        Some(
            self.document_rows
                .get_or_init(|| session_document_rows(self.kind, &self.session_text, &self.theme))
                .clone(),
        )
    }

    fn slots(&self) -> Slots<'_> {
        let draft_rows = self.draft.len().min(self.budget);
        let prose_reserve =
            usize::from(draft_rows < self.budget && !self.text.raw().trim().is_empty());
        let draft = &self.draft[self.draft.len() - draft_rows..];
        // Locate the editor row the idle frame published in the tail. A live
        // draft replaces its prompt and keeps only the upper separator.
        let tail_prompt_at = self
            .tail
            .iter()
            .rposition(|row| row.starts_with(['❯', '>']))
            .or_else(|| {
                self.composer.as_ref()?;
                let end = self.tail.len().checked_sub(1)?;
                let at = if composer_rule(&self.tail[end]) {
                    end.checked_sub(1)?
                } else {
                    end
                };
                self.tail[at].is_empty().then_some(at)
            });
        let idle: &[String] = if self.draft.is_empty() {
            &self.tail
        } else {
            tail_prompt_at
                .and_then(|prompt| {
                    self.tail[..prompt]
                        .iter()
                        .rposition(|row| composer_rule(row))
                })
                .map_or(&[][..], |at| &self.tail[at..at + 1])
        };
        let mut mode_below = self.turn_chrome.as_ref().is_some_and(|c| {
            c.mode.is_some()
                || (!self.draft_multiline
                    && self.can_review()
                    && self.live_text().total > self.budget)
        }) && self.frame.is_some()
            && self.budget >= 5
            && self.budget - draft_rows - prose_reserve >= 3;
        let mut remaining = self.budget - draft_rows - prose_reserve - usize::from(mode_below);
        let metrics = self
            .turn_chrome
            .as_ref()
            .zip(self.frame.as_ref())
            .map_or_else(Vec::new, |(chrome, frame)| {
                // Keep space for the composer and in-flight status before spending
                // spare rows on telemetry. Multiline and review have their own footer.
                let budget = if self.draft_multiline || self.review.is_some() {
                    0
                } else {
                    remaining.saturating_sub(2).min(2)
                };
                chrome.footer.rows(
                    &chrome.effort,
                    frame.ticked_at,
                    self.width,
                    budget,
                    &self.theme,
                )
            });
        if mode_below
            && let Some(chrome) = self.turn_chrome.as_ref()
            && chrome.mode.as_ref().is_some_and(|mode| {
                mode.to_string().trim_start().starts_with("⏵⏵ bypass")
            })
            && super::ui::bypass_needs_separate_row(
                &chrome.controls(usize::from(self.width)),
                &metrics,
                self.width,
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
            .rposition(|row| row.starts_with(['❯', '>']))
            .or_else(|| {
                self.composer.as_ref()?;
                let end = idle.len().checked_sub(1)?;
                let at = if composer_rule(&idle[end]) {
                    end.checked_sub(1)?
                } else {
                    end
                };
                idle[at].is_empty().then_some(at)
            });
        // A live draft owns the editor row; its separator must never claim a
        // second prompt slot.
        let prompt_at = if self.draft.is_empty() {
            prompt_at
        } else {
            None
        };
        let reserve = usize::from(prompt_at.is_some() && chrome_room > 0 && self.budget > 1);
        let footer = &self.footer[..self.footer.len().min(chrome_room - reserve)];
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
                - metrics.len(),
            mode_below,
            metrics,
            footer,
            draft,
            tail,
            prompt: prompt_at.map(|at| &idle[at]),
            tail_prompt: prompt_at
                .filter(|at| (start..end).contains(at))
                .map(|at| at - start),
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
                    super::band_width(super::input_prefix(self.width, true)) as u16,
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
            if self.composer.is_some() && prompt && matches!(row.trim_end(), "" | "❯") {
                // The tail is a submit-time snapshot. Rebuild only its chrome at the current width.
                let marker = super::input_prefix(self.width, true).trim_end();
                Line::styled(
                    marker,
                    self.theme
                        .style("suggestion")
                        .unwrap_or_default()
                        .add_modifier(Modifier::BOLD),
                )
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
            let caret = self.composer_caret(draft_start, &slots, prompt_row);
            return BandFrame {
                answer_rows,
                rows,
                caret,
            };
        }
        let session_rows = self.session_overlay_rows();
        let full_session_document = session_rows.is_some();
        let mut rows = session_rows.unwrap_or_else(|| self.styled_text_rows(slots.live_room));
        if let Some(start) = self.turn_chrome.as_ref().and_then(|c| c.thinking)
            && self.kind == BandKind::Reasoning
            && (full_session_document || slots.live_room > 0)
        {
            if full_session_document {
                // This heading is part of the document, so keep it stable as
                // tokens arrive. Its elapsed state belongs to the dock below.
                let label = truncate_to_width("◇ REASONING", width);
                rows.insert(
                    0,
                    Line::styled(
                        label,
                        self.theme
                            .style("permission")
                            .unwrap_or_default()
                            .remove_modifier(Modifier::ITALIC)
                            .add_modifier(Modifier::BOLD),
                    ),
                );
            } else {
                rows = self.styled_text_rows(slots.live_room - 1);
                rows.insert(
                    0,
                    Line::from(truncate_to_width(
                        &format!("  Thinking for {}s…", start.elapsed().as_secs()),
                        width,
                    )),
                );
            }
        }
        let placeholder = rows.is_empty()
            && slots.live_room > 0
            && self.frame.is_some()
            && self.text.raw().trim().is_empty()
            && self.draft.is_empty();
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
        // Mark the last streamed row while the turn is live. The cursor only
        // paints in a free trailing cell, so a row that exactly fills the width
        // keeps its row count and the viewport does not jitter on each delta.
        if self.frame.is_some()
            && self.kind == BandKind::Assistant
            && !placeholder
            && let Some(last) = rows.last_mut()
        {
            super::ui::design::append_stream_cursor(last, usize::from(width), &self.theme);
        }
        let answer_rows = rows.len();
        let controls = if slots.mode_below {
            self.turn_chrome
                .as_ref()
                .map(|chrome| chrome.controls(width))
        } else {
            None
        };
        for (i, text) in slots.footer.iter().enumerate() {
            let line = match (&self.turn_chrome, &self.frame) {
                (Some(chrome), Some(f))
                    if full_session_document
                        && self.kind == BandKind::Reasoning
                        && i == 0
                        && f.show_status =>
                {
                    // One live phase row stays beside the editor; it does not
                    // become a changing first row in the reasoning document.
                    chrome.reasoning_status(f.ticked_at, width, &self.theme)
                }
                (Some(chrome), Some(f)) if i == 0 && f.show_status => {
                    chrome.status(f, f.ticked_at, width, &self.theme)
                }
                (Some(_), _) if text.starts_with("Tip:") => Line::styled(
                    truncate_to_width(&format!("  ⎿  {text}"), width),
                    self.theme.style("inactive").unwrap_or_default(),
                ),
                _ => Line::from(text.clone()),
            };
            rows.push(line);
        }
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
        let caret = self.composer_caret(
            draft_start,
            &slots,
            slots.tail_prompt.map(|at| tail_start + at),
        );
        let mut metrics = slots.metrics;
        if let Some(mut line) = controls {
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
                && let Some(joined) =
                    super::ui::join_compact_footer_status(line.clone(), &metrics[0], self.width)
            {
                rows.push(joined);
                metrics.clear();
            } else {
                rows.push(line);
            }
        }
        rows.extend(metrics);
        BandFrame {
            answer_rows,
            rows,
            caret,
        }
    }
}



























































































































































































































































































































































































































































































































































































































































































































































































































































































 
