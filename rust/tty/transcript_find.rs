use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{style::Style, text::Span};

use super::{
    InputEvent, InteractiveOutcome, InteractiveState, Screen, keybindings, ui::TranscriptRow,
};

pub(super) mod matcher;
#[cfg(test)]
mod tests;

          
use matcher::{Hit, Matches};

const MAX_TRANSCRIPT_FIND_QUERY_CHARS: usize = 4096;

pub(super) fn has_bar((width, height): (u16, u16)) -> bool {
    width >= 8 && super::transcript_has_chrome(super::transcript_frame_height(height))
}

pub(super) fn binding(state: &InteractiveState, action: &str) -> Option<String> {
    let contexts = ["Global", "Transcript"];
    for row in state.bindings.iter().rev() {
        if row.action.as_deref() != Some(action)
            || !row
                .context
                .as_deref()
                .is_some_and(|c| contexts.contains(&c))
        {
            continue;
        }
        let [key] = row.chord.as_slice() else {
            continue;
        };
        let display = keybindings::chord_to_string(&row.chord);
        let works = match keybindings::resolve_key(key, &contexts, &state.user_bindings) {
            keybindings::ResolveResult::Match(found) => found == action,
            keybindings::ResolveResult::Unbound => false,
            keybindings::ResolveResult::None => matches!(
                (action, display.as_str()),
                ("transcript:find", "/")
                    | ("transcript:findNext", "n")
                    | ("transcript:findPrevious", "shift+n")
            ),
        };
        if works {
            return Some(if display == "shift+n" {
                "N".into()
            } else {
                display
            });
        }
    }
    None
}

pub(super) fn edit_key(key: &KeyEvent) -> Option<InputEvent> {
    if !(key.modifiers - KeyModifiers::SHIFT).is_empty() {
        return None;
    }
    Some(match key.code {
        KeyCode::Char(c) if !c.is_control() => InputEvent::Char(c),
        KeyCode::Backspace => InputEvent::Backspace,
        KeyCode::Enter => InputEvent::Submit,
        KeyCode::Esc => InputEvent::Cancel,
        _ => InputEvent::Unhandled,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Layout {
    revision: u64,
    group_revision: u64,
    width: u16,
    expanded: bool,
}

#[derive(Default)]
pub(super) struct FindState {
    draft: Option<String>,
    query: String,
    session: Option<String>,
    layout: Option<Layout>,
    matches: Matches,
    index: usize,
    steps: isize,
    visible_rows: usize,
    track_hit: bool,
    hold: bool,
}

impl FindState {
    pub(super) fn editing(&self) -> Option<&str> {
        self.draft.as_deref()
    }

    pub(super) fn result(&self) -> Option<(&str, usize, usize, bool)> {
        let n = self.matches.hits.len();
        (!self.query.is_empty()).then_some((
            self.query.as_str(),
            if n == 0 { 0 } else { self.index + 1 },
            n,
            self.matches.limited,
        ))
    }

    pub(super) fn hit(&self) -> Option<Hit> {
        self.matches.hits.get(self.index).copied()
    }

    fn active(&self) -> bool {
        self.draft.is_some() || !self.query.is_empty()
    }

    pub(super) fn release_follow(&mut self) {
        self.hold = false;
        self.track_hit = false;
    }

    pub(super) fn manual_scroll(&mut self) {
        self.track_hit = false;
    }

    pub(super) fn holds_position(&self) -> bool {
        self.hold
    }

    fn begin(&mut self, session: Option<&str>) {
        if self.session.as_deref() != session {
            *self = Self::default();
        }
        self.session = session.map(str::to_owned);
        self.draft = Some(String::new());
    }

    fn edit(&mut self, event: &InputEvent) -> bool {
        let Some(draft) = self.draft.as_mut() else {
            return false;
        };
        match event {
            InputEvent::Char(c) if !c.is_control() => append_query(draft, &c.to_string()),
            InputEvent::Paste(text) => append_query(draft, &super::search_query_paste(text)),
            InputEvent::Backspace | InputEvent::BackspaceToken => {
                let bytes = Span::raw(draft.as_str())
                    .styled_graphemes(Style::default())
                    .last()
                    .map_or(0, |g| g.symbol.len());
                draft.truncate(draft.len() - bytes);
            }
            InputEvent::KillToStart => draft.clear(),
            InputEvent::ExitTranscript | InputEvent::Cancel | InputEvent::Interrupt => {
                self.draft = None
            }
            InputEvent::Submit => {
                self.query = self.draft.take().unwrap_or_default();
                self.layout = None;
                self.matches = Matches::default();
                self.index = 0;
                self.steps = 0;
                self.track_hit = !self.query.is_empty();
                if self.query.is_empty() {
                    self.hold = false;
                }
            }
            InputEvent::ToggleTranscript
            | InputEvent::ReverseSearch
            | InputEvent::GlobalSearch
            | InputEvent::Redraw
            | InputEvent::CopySelection
            | InputEvent::ExtendSelection(_)
            | InputEvent::Tick
            | InputEvent::Resize(..) => return false,
            _ => {}
        }
        true
    }

    fn prepare(
        &mut self,
        rows: &[TranscriptRow],
        layout: Layout,
        offset: usize,
        visible: usize,
    ) -> Option<Hit> {
        if self.query.is_empty() {
            return None;
        }
        let resized = std::mem::replace(&mut self.visible_rows, visible) != visible;
        let changed = self.layout != Some(layout);
        let moved = self.steps != 0;
        if changed {
            let old = self.hit();
            let same_view = self
                .layout
                .is_some_and(|prior| prior.expanded == layout.expanded);
            let matches = matcher::find_hits(rows, usize::from(layout.width), &self.query);
            let restored = old.filter(|_| same_view).and_then(|hit| {
                matches
                    .hits
                    .binary_search_by_key(&hit.anchor, |h| h.anchor)
                    .ok()
            });
            self.index = restored.unwrap_or_else(|| {
                let i = matches.hits.partition_point(|hit| hit.end.0 < offset);
                if i == matches.hits.len() { 0 } else { i }
            });
            self.matches = matches;
            self.layout = Some(layout);
        }
        let n = self.matches.hits.len();
        if n != 0 && moved {
            self.index =
                ((self.index as isize + self.steps.rem_euclid(n as isize)) % n as isize) as usize;
        }
        self.steps = 0;
        let hit = self.hit()?;
        if moved || ((changed || resized) && self.track_hit) {
            self.track_hit = true;
            self.hold = true;
            Some(hit)
        } else {
            None
        }
    }
}

fn append_query(draft: &mut String, text: &str) {
    let remaining = MAX_TRANSCRIPT_FIND_QUERY_CHARS.saturating_sub(draft.chars().count());
    if remaining == 0 {
        return;
    }
    draft.extend(
        text.chars()
            .filter(|ch| !is_bidi_control(*ch))
            .take(remaining),
    );
}

fn is_bidi_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{206f}'
    )
}

impl InteractiveState {
    pub(super) fn edit_transcript_find(&mut self, event: &InputEvent) -> bool {
        self.screen == Screen::Transcript && self.transcript_find.edit(event)
    }

    pub(super) fn find_action(&mut self, event: &InputEvent) -> InteractiveOutcome {
        if self.screen != Screen::Transcript || self.transcript.is_empty() || !has_bar(self.size) {
            return InteractiveOutcome::Ignore;
        }
        match event {
            InputEvent::TranscriptFind => self.transcript_find.begin(self.session_id.as_deref()),
            InputEvent::TranscriptFindNext | InputEvent::TranscriptFindPrevious
                if !self.transcript_find.query.is_empty() =>
            {
                let step = if *event == InputEvent::TranscriptFindNext {
                    1
                } else {
                    -1
                };
                self.transcript_find.steps = self.transcript_find.steps.saturating_add(step);
            }
            _ => return InteractiveOutcome::Ignore,
        }
        InteractiveOutcome::Redraw
    }

    pub(super) fn find_in_frame(&mut self, rows: &[TranscriptRow], group_revision: u64) {
        if !self.transcript_find.active() {
            return;
        }
        if self.screen != Screen::Transcript
            || !has_bar(self.size)
            || self.transcript.is_empty()
            || self.transcript_find.session.as_deref() != self.session_id.as_deref()
        {
            self.transcript_find = FindState::default();
            return;
        }
        let layout = Layout {
            revision: self.transcript_revision,
            group_revision: if self.show_all_in_transcript {
                0
            } else {
                group_revision
            },
            width: self.size.0,
            expanded: self.show_all_in_transcript,
        };
        let visible = super::transcript_body_rows(self.size.1);
        let max = rows.len().saturating_sub(visible);
        let before = self.scroll_offset.min(max);
        let Some(hit) = self.transcript_find.prepare(rows, layout, before, visible) else {
            return;
        };
        self.follow.clear_pending();
        self.follow.unpin();
        if hit.start.0 < before || hit.end.0 >= before + visible {
            let hit_rows = hit.end.0.saturating_sub(hit.start.0) + 1;
            let context = (visible / 3).min(visible.saturating_sub(hit_rows));
            self.scroll_offset = hit.start.0.saturating_sub(context).min(max);
            if let Some(viewport) = self.selection_viewport() {
                self.shift_selection_with_rows(before, rows, viewport);
            }
        }
    }
}
