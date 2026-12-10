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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tty::{
        TranscriptEntry, TurnEvent, TurnFrame, band_width, colour, theme,
        write_interactive_answer_at,
    };
    use std::time::Instant;

    #[test]
    fn session_reasoning_is_an_open_rail_and_keeps_the_whole_document() {
        let theme = super::super::theme::Theme::from_name("dark");
        let source = (1..=40)
            .map(|line| format!("reasoning line {line:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        let rows = session_document_rows(BandKind::Reasoning, &source, &theme);
        assert_eq!(rows.len(), 40);
        assert!(
            rows.first()
                .unwrap()
                .to_string()
                .contains("reasoning line 01")
        );
        assert!(
            rows.last()
                .unwrap()
                .to_string()
                .contains("reasoning line 40")
        );
        assert!(rows.iter().all(|row| row.to_string().starts_with("  ┆ ")));
        assert!(!rows[0].style.add_modifier.contains(Modifier::ITALIC));
        assert!(rows.iter().flat_map(|row| &row.spans).all(|span| {
            !span.style.add_modifier.contains(Modifier::ITALIC)
                && span.style.sub_modifier.contains(Modifier::ITALIC)
        }));
    }

    #[test]
    fn session_assistant_document_is_not_reduced_to_the_live_tail_budget() {
        let theme = super::super::theme::Theme::from_name("dark");
        let source = (1..=40)
            .map(|line| format!("answer line {line:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        let rows = session_document_rows(BandKind::Assistant, &source, &theme);
        assert!(rows.len() > crate::tty::STREAM_BAND_ROWS);
        assert!(rows.first().unwrap().to_string().contains("answer line 01"));
        assert!(rows.last().unwrap().to_string().contains("answer line 40"));
    }

    fn fixture(width: u16, budget: usize) -> LiveBand {
        let mut band = LiveBand::with_rows(width, budget);
        band.theme = theme::Theme::from_name("dark");
        let now = Instant::now();
        band.set_frame(TurnFrame {
            show_status: true,
            tip: None,
            spinner: 0,
            verb: "Writing".into(),
            started_at: now,
            ticked_at: now,
        });
        band.set_tail(
            &mut Vec::new(),
            vec!["─".repeat(30), "❯ ".into(), "─".repeat(30)],
        )
        .unwrap();
        let text = (1..=24)
            .map(|i| format!("line {i:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        band.apply(&mut Vec::new(), &TurnEvent::AssistantText(text))
            .unwrap();
        band
    }

    fn with_composer(width: u16, budget: usize) -> LiveBand {
        use crate::tty::{HistoryStore, InteractiveState, turn_chrome::TurnChrome, ui};
        let mut band = fixture(width, budget);
        let mut state =
            InteractiveState::with_history(HistoryStore::in_memory("layout", None), (width, 16));
        state.chrome = true;
        let now = Instant::now();
        let frame = ui::render(&state, width, now);
        let mut tail = ui::plain_rows(&frame.buffer);
        let end = usize::from(frame.caret.unwrap().1) + 1;
        tail.truncate(end + usize::from(tail.get(end).is_some_and(|row| row.starts_with('─'))));
        band.composer = Some((band.frame.clone().unwrap(), tail.clone()));
        band.turn_chrome = Some(TurnChrome::new(&state, now));
        band.set_tail(&mut Vec::new(), tail).unwrap();
        band
    }

    #[test]
    fn busy_permission_and_request_metadata_share_a_row_when_the_group_fits() {
        use crate::{api::EffortReport, permissions::PermissionMode};
        let mut band = with_composer(125, 12);
        let theme = band.theme.clone();
        let chrome = band.turn_chrome.as_mut().unwrap();
        chrome.mode =
            crate::tty::ui::mode_segment(PermissionMode::BypassPermissions, "shift+tab", &theme);
        chrome.footer = crate::tty::request_footer::RequestFooter::new(
            "部署[1m]",
            crate::api::ProviderKind::OpenAiChat,
        );
        chrome.effort = EffortReport::Requested("max".into());
        let group = "—% 1M  部署[1m] max";
        let just_fit = (chrome.controls(125).width() + band_width(group) + 2) as u16;
        for width in [125, just_fit, 64, 32, 125] {
            band.resize_for(&mut Vec::new(), width, 24).unwrap();
            let painted = band.block_parts();
            let rows: Vec<_> = painted.rows.iter().map(ToString::to_string).collect();
            let compact = super::super::ui::design::is_compact_width(width);
            let at = rows
                .iter()
                .position(|row| {
                    if compact {
                        row.ends_with("max") && !row.contains('%')
                    } else {
                        row.contains("—% 1M") && row.ends_with("max")
                    }
                })
                .unwrap();
            let permission = rows.iter().position(|row| row.contains("bypass"));
            assert!(painted.rows.len() <= band.budget);
            assert!(painted.rows.iter().all(|row| row.width() <= width as usize));
            assert_eq!(painted.rows[at].width(), usize::from(width));
            assert_eq!(
                rows.iter().filter(|row| row.contains("—% 1M")).count(),
                usize::from(!compact),
                "{width}: {rows:?}"
            );
            if compact {
                // A Compact terminal hides the context reading, so the metadata
                // row carries the identity alone and the permission badge cannot
                // share it — the layout drops the badge instead of adding a row.
                assert!(
                    permission.is_none() || permission == Some(at),
                    "{width}: {rows:?}"
                );
                assert!(rows[at].ends_with("部署[1m] max"), "{width}: {rows:?}");
            } else if width >= just_fit {
                assert_eq!(permission, Some(at), "{width}: {rows:?}");
                assert!(rows[at].ends_with(group));
            } else {
                assert!(
                    permission.is_none() || permission == Some(at),
                    "{width}: {rows:?}"
                );
            }
            if width == just_fit {
                assert!(!rows[at].contains("PgUp to review"), "{rows:?}");
            }
            let (_, caret_row) = painted.caret.unwrap();
            assert!(caret_row >= painted.answer_rows && caret_row < at);
        }
    }

    #[test]
    fn narrow_first_token_placeholder_erases_cleanly_after_a_tool_finishes() {
        let now = Instant::now();
        let width = 8;
        let mut band = LiveBand::with_rows(width, 4);
        band.theme = theme::Theme::from_name("dark");
        band.set_frame(TurnFrame {
            show_status: true,
            tip: None,
            spinner: 0,
            verb: "Working".into(),
            started_at: now,
            ticked_at: now,
        });
        band.begin_tool("tool0", "Bash", now);
        band.finish_tool("tool0");
        band.refresh_footer(now);

        let mut output = Vec::new();
        band.repaint_at(&mut output, colour::LEVEL_NONE).unwrap();
        let rows = band.block_rows();
        assert_eq!(
            rows.first().map(String::as_str),
            Some("● waiti…"),
            "{rows:?}"
        );
        assert!(
            rows.iter().all(|row| band_width(row) <= usize::from(width)),
            "the placeholder must occupy one terminal row: {rows:?}"
        );
        assert_eq!(band.visible_rows(), rows.len());

        output.clear();
        band.apply(&mut output, &TurnEvent::TurnFinished).unwrap();
        let erase = String::from_utf8(output).unwrap();
        assert!(
            erase.contains("\u{1b}[J"),
            "the finish must clear the placeholder viewport: {erase:?}"
        );
        assert_eq!(band.visible_rows(), 0);
        assert!(band.block_rows().is_empty());
    }

    #[test]
    fn composer_frame_uses_the_painted_slot_even_when_a_narrow_prompt_has_no_marker() {
        for original in [2, 48] {
            let mut band = with_composer(original, 8);
            for width in [24, 4, 1, 80] {
                band.resize_for(&mut Vec::new(), width, 16).unwrap();
                // The answer contains a prompt-like glyph too. Only the editor owns the caret.
                band.apply(&mut Vec::new(), &TurnEvent::AssistantText("\n❯".into()))
                    .unwrap();
                let painted = band.block_parts();
                let (x, y) = painted.caret.expect("the mounted editor has a visible row");
                let prefix = crate::tty::input_prefix(width, true);
                assert!(x < width && y >= painted.answer_rows && y < painted.rows.len());
                assert_eq!(x as usize, band_width(prefix));
                assert_eq!(painted.rows[y].to_string(), prefix.trim_end());
                assert!(painted.rows.iter().all(|row| row.width() <= width as usize));
                assert_eq!(band.visible_rows(), painted.rows.len());
            }
        }
    }

    #[test]
    fn a_streaming_answer_keeps_a_cursor_without_growing_its_rows() {
        let mut band = fixture(40, 8);
        let painted = band.block_parts();
        let answer_rows = painted.rows[..painted.answer_rows].to_vec();
        assert!(
            answer_rows
                .last()
                .is_some_and(|row| row.to_string().ends_with('\u{258c}')),
            "the last streamed row carries the live cursor: {answer_rows:?}"
        );
        // The assistant gutter consumes two cells, so 38 body cells is the
        // first row that exactly fills this 40-column band.
        let full = "x".repeat(38);
        band.apply(
            &mut Vec::new(),
            &TurnEvent::AssistantText(format!("\n{full}")),
        )
        .unwrap();
        let painted = band.block_parts();
        let last = painted.rows[painted.answer_rows - 1].to_string();
        assert_eq!(band_width(&last), 40, "{last:?}");
        assert!(
            !last.ends_with('\u{258c}'),
            "a row that fills the width must not reflow for the cursor"
        );
    }

    #[test]
    fn composer_frame_only_advertises_actions_that_own_the_keyboard() {
        let mut band = with_composer(80, 8);
        let text = |b: &LiveBand| b.block_rows().join("\n");
        assert_eq!(text(&band).contains("PgUp to review"), cfg!(windows));
        band.review_enabled = false;
        assert!(!text(&band).contains("PgUp"));
        band.review_enabled = true;
        assert!(band.page(Direction::Older));
        let held = text(&band);
        assert!(held.contains("Review ") && held.contains("PgDn newer"));
        assert!(!held.contains("to interrupt"));
        band.set_editor(
            &mut Vec::new(),
            vec!["Multiline · Esc".into(), "> 界".into()],
            true,
            Some((4, 1)),
        )
        .unwrap();
        assert!(!text(&band).contains("to interrupt") && !text(&band).contains("PgUp"));
        let painted = band.block_parts();
        let (x, y) = painted.caret.unwrap();
        assert_eq!((x, painted.rows[y].to_string()), (4, "> 界".to_owned()));

        band.set_editor(&mut Vec::new(), vec![], false, None)
            .unwrap();
        band.frame.as_mut().unwrap().verb = "long custom spinner verb".repeat(3);
        band.resize_for(&mut Vec::new(), 14, 4).unwrap();
        let mut bytes = Vec::new();
        band.repaint_at(&mut bytes, colour::LEVEL_NONE).unwrap();
        let plain = String::from_utf8(bytes).unwrap();
        // With a 4-row band and a live answer present, telemetry now yields to
        // a prose floor, so the streamed body can outrank the spinner verb.
        // The invariant this test owns is that the interrupt/advertised-action
        // hints never crowd the keyboard owner out; a short verb alone proves
        // the prose was not truncated away.
        assert!(
            plain.contains("line 2") && !plain.contains("to interrupt"),
            "{plain}"
        );
        assert!(band.block_rows().iter().all(|row| band_width(row) <= 14));
        assert_eq!(band.visible_rows(), 3);
    }

    #[test]
    fn a_streaming_answer_keeps_a_usable_prose_view_on_a_tall_band() {
        // Regression: on a tall terminal the band still capped at six rows, so
        // the streamed answer was pinned to a single ticking line while
        // telemetry, the busy status and the composer box took the rest. The
        // runtime budget now scales with the terminal (see
        // `STREAM_BAND_ROWS`), so a 12-row band must show several answer rows.
        let mut band = with_composer(80, 12);
        let frame = band.block_parts();
        assert!(
            frame.answer_rows >= 3,
            "answer rows on a 12-row band: {} ({:?})",
            frame.answer_rows,
            frame.rows
        );
        // The composer's prompt must still be on screen.
        let rows = band.block_rows();
        assert!(
            rows.iter().any(|row| row.contains('❯')),
            "the prompt must stay visible: {rows:?}"
        );
    }

    #[test]
    fn paging_a_tall_draft_on_a_short_band_does_not_underflow() {
        // Regression: `review_space` used the full draft length against the
        // clamped budget, so a 3-row draft on a 2-row band underflowed —
        // a debug build panicked on PgUp during a live turn.
        let mut band = with_composer(40, 2);
        band.set_editor(
            &mut Vec::new(),
            vec!["> a".into(), "> b".into(), "> c".into()],
            false,
            None,
        )
        .unwrap();
        // Must not panic; the return value is irrelevant.
        let _ = band.page(Direction::Older);
        let _ = band.page(Direction::Newer);
        let _ = band.block_parts();
    }

    #[test]
    fn a_live_draft_keeps_one_separator_above_its_caret() {
        let mut band = with_composer(40, 8);
        band.set_editor(
            &mut Vec::new(),
            vec!["draft under the turn".into()],
            false,
            Some((2, 0)),
        )
        .unwrap();
        let rows = band.block_rows();
        let draft_row = rows
            .iter()
            .position(|row| row == "draft under the turn")
            .expect("the live draft is painted");
        assert!(
            rows[..draft_row].iter().any(|row| composer_rule(row)),
            "a live draft must keep the upper separator: {rows:?}"
        );
        assert!(
            !rows[draft_row + 1..].iter().any(|row| composer_rule(row)),
            "{rows:?}"
        );
        let frame = band.block_parts();
        assert_eq!(frame.caret, Some((2, draft_row)));
        // The erase count has to stay exactly the painted rows, or the next
        // repaint corrupts scrollback.
        assert_eq!(band.visible_rows(), rows.len());
    }

    #[test]
    fn live_review_leaves_room_for_the_draft_and_does_not_repaint_for_incoming_text() {
        let mut band = fixture(72, 6);
        assert!(band.review.is_none());
        band.set_draft(&mut Vec::new(), vec!["> draft".into()])
            .unwrap();
        assert!(band.page(Direction::Older));
        let mut out = Vec::new();
        band.repaint_at(&mut out, colour::LEVEL_NONE).unwrap();
        let held = band.block_rows();
        assert_eq!(held.last().unwrap(), "> draft");
        assert!(held.iter().any(|r| r.contains("Review")));
        assert!(!held.iter().any(|r| r.contains("line 24")));
        out.clear();
        band.push(BandKind::Assistant, &"\nnewest".repeat(1800))
            .unwrap();
        band.repaint_at(&mut out, colour::LEVEL_NONE).unwrap();
        assert!(out.is_empty());
        assert_eq!(band.block_rows(), held);
        assert!(
            band.wrapped_rows.get().is_none(),
            "new deltas should not parse unseen live Markdown while reading"
        );
        for _ in 0..25 {
            band.page(Direction::Newer);
        }
        assert!(band.review.is_none());
        assert!(band.block_rows().iter().any(|r| r.contains("newest")));
        let rows = band.block_rows();
        assert!(rows.iter().any(|row| row == "> draft"));
        let draft = rows.iter().position(|row| row == "> draft").unwrap();
        assert!(
            rows[..draft].iter().any(|row| composer_rule(row)),
            "{rows:?}"
        );
    }

    #[test]
    fn live_review_never_commits_the_held_page_and_resets_at_boundaries() {
        let mut band = fixture(80, 6);
        assert!(band.page(Direction::Older));
        band.push(BandKind::Assistant, &"\nlatest".repeat(30))
            .unwrap();
        let mut out = Vec::new();
        band.commit_rows_at(
            &mut out,
            Some((crate::tty::TranscriptKind::ToolUse, "Read(file)")),
            colour::LEVEL_NONE,
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("latest") && text.contains("Read(file)"));
        assert!(!text.contains("line ") && !text.contains("Review"));
        assert!(band.review.is_none() && band.text.raw().is_empty());
        for event in [
            TurnEvent::ProviderRequestStarted,
            TurnEvent::ReasoningText("thinking".into()),
            TurnEvent::TurnFinished,
        ] {
            let mut band = fixture(48, 5);
            assert!(band.page(Direction::Older));
            band.apply(&mut Vec::new(), &event).unwrap();
            assert!(band.review.is_none());
            assert!(!band.page(Direction::Older));
        }
    }

    #[test]
    fn live_review_handles_resize_multiline_and_tiny_budgets() {
        for budget in 0..=6 {
            let mut band = fixture(40, budget);
            let mut out = Vec::new();
            if !band.page(Direction::Older) {
                assert_eq!(budget, 0);
                continue;
            }
            band.repaint_at(&mut out, colour::LEVEL_NONE).unwrap();
            assert!(band.visible_rows() <= budget);
            band.resize_for(&mut out, 10, 5).unwrap();
            band.repaint_at(&mut out, colour::LEVEL_NONE).unwrap();
            assert!(band.block_rows().iter().all(|r| band_width(r) <= 10));
            assert!(band.visible_rows() <= budget.min(4));
            band.set_draft_mode(&mut out, vec!["> 中文".into()], true)
                .unwrap();
            assert!(band.review.is_none());
            let rows = band.block_rows();
            assert!(rows.iter().any(|row| row == "> 中文"), "{rows:?}");
            assert!(
                rows.last()
                    .is_some_and(|row| { row == "> 中文" || row.starts_with('─') }),
                "the caret must stay in the final draft row: {rows:?}"
            );
            assert!(!band.page(Direction::Older));
            band.set_draft_mode(&mut out, Vec::new(), false).unwrap();
            assert!(band.page(Direction::Older));
        }
    }

    #[test]
    fn live_preview_keeps_a_bounded_utf8_suffix_even_for_one_large_delta() {
        use crate::tty::STREAM_BAND_MAX_BYTES as LIMIT;
        let mut band = LiveBand::with_rows(80, 6);
        let mut full = String::new();
        let parts = [
            "first".into(),
            "界".repeat(400_000),
            "尾".repeat(800),
            "x".repeat(LIMIT),
            "😀end".into(),
        ];
        for delta in parts {
            full.push_str(&delta);
            band.push(BandKind::Assistant, &delta).unwrap();
            let expected = full.ceil_char_boundary(full.len().saturating_sub(LIMIT));
            assert_eq!(band.text.raw(), &full[expected..]);
            assert!(band.text.capacity() <= LIMIT * 2);
        }
    }

    #[test]
    fn live_review_requires_overflow_and_both_page_keys() {
        let mut band = fixture(88, 6);
        assert!(!page_keys_available(&[keybindings::Binding {
            context: Some("Chat".into()),
            chord: keybindings::parse_chord("pagedown"),
            action: None
        }]));
        assert!(page_keys_available(&[keybindings::Binding {
            context: Some("Transcript".into()),
            chord: keybindings::parse_chord("pageup"),
            action: None
        }]));
        band.review_enabled = false;
        let live_frame = band.block_rows();
        assert!(!band.page(Direction::Older));
        assert_eq!(band.block_rows(), live_frame);
        band.review_enabled = true;
        band.apply(&mut Vec::new(), &TurnEvent::ProviderRequestStarted)
            .unwrap();
        band.apply(&mut Vec::new(), &TurnEvent::AssistantText("fits".into()))
            .unwrap();
        assert!(!band.page(Direction::Older));
        assert!(band.review.is_none());
    }

    /// A minimal terminal grid, so a handoff test can assert on the FACE of
    /// the screen instead of on row counts or raw escape bytes. The band's
    /// sequences are a small subset of CSI: cursor moves, erase-down/line, SGR.
    struct FakeScreen {
        width: usize,
        cells: Vec<Vec<char>>,
        row: usize,
        col: usize,
    }

    impl FakeScreen {
        fn new(width: usize, height: usize) -> Self {
            Self {
                width,
                cells: vec![vec![' '; width]; height],
                row: 0,
                col: 0,
            }
        }

        fn feed(&mut self, bytes: &[u8]) {
            let text = String::from_utf8_lossy(bytes);
            let chars: Vec<char> = text.chars().collect();
            let mut i = 0;
            while i < chars.len() {
                let ch = chars[i];
                if ch == '\u{1b}' {
                    match chars.get(i + 1) {
                        Some('[') => {
                            let mut j = i + 2;
                            while j < chars.len() && !('@'..='~').contains(&chars[j]) {
                                j += 1;
                            }
                            if j >= chars.len() {
                                break;
                            }
                            let body: String = chars[i + 2..j].iter().collect();
                            let final_byte = chars[j];
                            i = j + 1;
                            self.csi(&body, final_byte);
                        }
                        Some(']') => {
                            let mut j = i + 2;
                            while j < chars.len() {
                                if chars[j] == '\u{7}' {
                                    j += 1;
                                    break;
                                }
                                if chars[j] == '\u{1b}' && chars.get(j + 1) == Some(&'\\') {
                                    j += 2;
                                    break;
                                }
                                j += 1;
                            }
                            i = j;
                        }
                        _ => i += 2,
                    }
                    continue;
                }
                match ch {
                    '\r' => self.col = 0,
                    '\n' => self.newline(),
                    '\u{8}' => self.col = self.col.saturating_sub(1),
                    ch if ch.is_control() => {}
                    ch => {
                        let cell = ch.to_string();
                        let width = band_width(&cell).max(1);
                        if self.col + width > self.width {
                            self.col = 0;
                            self.newline();
                        }
                        self.cells[self.row][self.col] = ch;
                        for offset in 1..width {
                            if self.col + offset < self.width {
                                self.cells[self.row][self.col + offset] = '\0';
                            }
                        }
                        self.col += width;
                    }
                }
                i += 1;
            }
        }

        fn csi(&mut self, body: &str, final_byte: char) {
            let params: Vec<usize> = body
                .trim_start_matches('?')
                .split(';')
                .map(|part| part.parse().unwrap_or(0))
                .collect();
            let first = |index: usize, default: usize| {
                params
                    .get(index)
                    .copied()
                    .filter(|value| *value > 0)
                    .unwrap_or(default)
            };
            match final_byte {
                'A' => self.row = self.row.saturating_sub(first(0, 1)),
                'B' => self.row = (self.row + first(0, 1)).min(self.cells.len() - 1),
                'C' => self.col = (self.col + first(0, 1)).min(self.width - 1),
                'D' => self.col = self.col.saturating_sub(first(0, 1)),
                'G' => self.col = (first(0, 1) - 1).min(self.width - 1),
                'H' | 'f' => {
                    self.row = (first(0, 1) - 1).min(self.cells.len() - 1);
                    self.col = (first(1, 1) - 1).min(self.width - 1);
                }
                'K' => match params.first().copied().unwrap_or(0) {
                    1 => self.cells[self.row][..=self.col.min(self.width - 1)].fill(' '),
                    2 => self.cells[self.row].fill(' '),
                    _ => self.cells[self.row][self.col.min(self.width - 1)..].fill(' '),
                },
                'J' => match params.first().copied().unwrap_or(0) {
                    1 => {
                        for row in &mut self.cells[..self.row] {
                            row.fill(' ');
                        }
                        self.cells[self.row][..=self.col.min(self.width - 1)].fill(' ');
                    }
                    2 => {
                        for row in &mut self.cells {
                            row.fill(' ');
                        }
                    }
                    _ => {
                        self.cells[self.row][self.col.min(self.width - 1)..].fill(' ');
                        for row in &mut self.cells[self.row + 1..] {
                            row.fill(' ');
                        }
                    }
                },
                _ => {}
            }
        }

        fn newline(&mut self) {
            if self.row + 1 >= self.cells.len() {
                self.cells.remove(0);
                self.cells.push(vec![' '; self.width]);
            } else {
                self.row += 1;
            }
        }

        fn text(&self) -> String {
            let mut lines: Vec<String> = self
                .cells
                .iter()
                .map(|row| {
                    row.iter()
                        .filter(|c| **c != '\0')
                        .collect::<String>()
                        .trim_end()
                        .to_owned()
                })
                .collect();
            while lines.last().is_some_and(|line| line.is_empty()) {
                lines.pop();
            }
            lines.join("\n")
        }
    }

    fn offline_collapse_env() -> crate::collapse_read_search::FrameCollapseEnv {
        crate::collapse_read_search::FrameCollapseEnv {
            fullscreen: crate::collapse_read_search::Fullscreen(false),
            ..Default::default()
        }
    }

    /// Fill the band's pending run with one collapsible Read call + result.
    fn hold_one_read(band: &mut LiveBand) {
        let env = offline_collapse_env();
        let call = TranscriptEntry::tool_call("Read", &serde_json::json!({"file_path": "/x/a.ts"}))
            .with_id("call-a");
        let result = TranscriptEntry::tool_result("contents").with_id("call-a");
        for entry in [&call, &result] {
            assert_eq!(
                band.note_collapse_entry_with(entry, &env, env.fullscreen),
                crate::tty::CollapseStep::Hold
            );
        }
    }

    #[test]
    fn a_request_boundary_commits_the_pre_tool_prose_with_its_badge() {
        // Regression: the run was held until release, and the next request's
        // `ProviderRequestStarted` cleared the prose first. The badge therefore
        // reached scrollback without the assistant text that introduced the
        // tool calls, and after any answer that followed them.
        let mut band = fixture(80, 10);
        band.apply(
            &mut Vec::new(),
            &TurnEvent::AssistantText("I will read the file first.".into()),
        )
        .unwrap();
        hold_one_read(&mut band);
        assert!(band.collapse_pending());

        let mut out = Vec::new();
        band.apply(&mut out, &TurnEvent::ProviderRequestStarted)
            .unwrap();
        let printed = crate::tty::strip_ansi_sequences(&String::from_utf8_lossy(&out));
        let prose = printed
            .find("I will read the file first.")
            .unwrap_or_else(|| panic!("the pre-tool prose was dropped: {printed:?}"));
        let badge = printed
            .find("Read 1 file")
            .unwrap_or_else(|| panic!("the badge was not committed: {printed:?}"));
        assert!(prose < badge, "prose must precede its badge: {printed:?}");
        assert_eq!(
            printed.matches("I will read the file first.").count(),
            1,
            "{printed:?}"
        );
        assert!(!band.collapse_pending(), "the boundary must drain the run");
    }

    #[test]
    fn turn_finished_commits_a_held_run_and_leaves_no_status_or_prompt_rows() {
        // The screenshot defect class: the live answer/footer/prompt stayed in
        // scrollback and the committed answer was painted under them. Commit
        // the held run while the prose is still live, erase the rest, and only
        // then let the host write the answer.
        let mut band = fixture(80, 12);
        band.apply(
            &mut Vec::new(),
            &TurnEvent::AssistantText("I will read the file first.".into()),
        )
        .unwrap();
        hold_one_read(&mut band);

        let mut out = Vec::new();
        band.apply(&mut out, &TurnEvent::TurnFinished).unwrap();
        write_interactive_answer_at("The final answer.", 80, colour::LEVEL_NONE, &mut out).unwrap();

        let mut screen = FakeScreen::new(80, 30);
        screen.feed(&out);
        let text = screen.text();
        let prose = text
            .find("I will read the file first.")
            .unwrap_or_else(|| panic!("the pre-tool prose was dropped: {text:?}"));
        let badge = text
            .find("Read 1 file")
            .unwrap_or_else(|| panic!("the tool badge was dropped: {text:?}"));
        let answer = text
            .find("The final answer.")
            .unwrap_or_else(|| panic!("the committed answer was dropped: {text:?}"));
        assert!(
            prose < badge && badge < answer,
            "committed order must be prose, badge, answer: {text:?}"
        );
        assert_eq!(text.matches("I will read the file first.").count(), 1);
        assert_eq!(text.matches("Read 1 file").count(), 1);
        assert_eq!(text.matches("The final answer.").count(), 1);
        assert!(
            !text.contains("Working"),
            "the busy footer was committed into scrollback: {text:?}"
        );
        assert!(
            !text.contains('\u{276f}') && !text.contains('\u{2500}'),
            "the composer tail was committed into scrollback: {text:?}"
        );
        assert!(band.block_rows().is_empty(), "{:?}", band.block_rows());
        assert_eq!(band.visible_rows(), 0);
    }

    #[test]
    fn turn_finished_erases_status_and_tail_without_a_held_run() {
        // Priority-2 pin: even with nothing to flush, the final paint must not
        // leave the busy/status/footer or the pinned composer in scrollback.
        let mut band = fixture(80, 10);
        band.apply(
            &mut Vec::new(),
            &TurnEvent::AssistantText("streamed answer".into()),
        )
        .unwrap();
        band.refresh_footer(Instant::now());
        let mut out = Vec::new();
        band.apply(&mut out, &TurnEvent::TurnFinished).unwrap();
        write_interactive_answer_at("streamed answer", 80, colour::LEVEL_NONE, &mut out).unwrap();

        let mut screen = FakeScreen::new(80, 30);
        screen.feed(&out);
        let text = screen.text();
        assert_eq!(text.matches("streamed answer").count(), 1, "{text:?}");
        assert!(!text.contains("Working"), "{text:?}");
        assert!(!text.contains('\u{276f}'), "{text:?}");
        assert!(!text.contains('\u{2500}'), "{text:?}");
    }

    #[test]
    fn a_resize_during_streaming_keeps_the_finish_erase_aligned_with_the_screen() {
        // Priority-4 pin at the unit seam: the erase count must follow every
        // reflow, and the handoff must still end with exactly one answer row.
        let mut band = fixture(80, 12);
        let first = (1..=18)
            .map(|i| format!("stream row {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        band.apply(&mut Vec::new(), &TurnEvent::AssistantText(first.clone()))
            .unwrap();
        let mut resized = Vec::new();
        band.resize_for(&mut resized, 40, 24).unwrap();
        assert_eq!(band.visible_rows(), 0, "a resize restarts the erase count");
        band.apply(
            &mut Vec::new(),
            &TurnEvent::AssistantText(format!("\n{first}\nlast chunk")),
        )
        .unwrap();
        band.resize_for(&mut resized, 120, 30).unwrap();
        band.apply(
            &mut Vec::new(),
            &TurnEvent::AssistantText("\nfinal chunk".into()),
        )
        .unwrap();
        let rows = band.block_rows();
        assert_eq!(band.visible_rows(), rows.len());
        assert!(rows.iter().all(|row| band_width(row) <= 120));

        let mut out = Vec::new();
        band.apply(&mut out, &TurnEvent::TurnFinished).unwrap();
        write_interactive_answer_at(
            &format!("{first}\nlast chunk\nfinal chunk"),
            120,
            colour::LEVEL_NONE,
            &mut out,
        )
        .unwrap();
        let mut screen = FakeScreen::new(120, 40);
        screen.feed(&out);
        let text = screen.text();
        // `stream row 1` is a substring of `stream row 10`..`stream row 18`.
        // Count the exact logical row, not the prefix.
        assert_eq!(
            text.lines()
                .filter(|line| line.ends_with("stream row 1"))
                .count(),
            1,
            "{text:?}"
        );
        assert_eq!(text.matches("last chunk").count(), 1, "{text:?}");
        assert_eq!(text.matches("final chunk").count(), 1, "{text:?}");
        assert!(!text.contains('\u{276f}'), "prompt tail survived: {text:?}");
    }
}
