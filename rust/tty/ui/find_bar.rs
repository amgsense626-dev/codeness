use ratatui::{
    layout::Rect,
    style::Style,
    text::{Line, Span},
};

use super::{
    InteractiveState, TranscriptRow, dim_style, shortcut, transcript_footer, truncate_to_width,
};
use crate::tty::transcript_find::binding;

pub(super) fn footer(state: &InteractiveState, room: usize, available: bool) -> Line<'static> {
    if available {
        if let Some(query) = state.transcript_find.editing() {
            return Line::from(editing_text(query, room));
        }
        if let Some(result) = state.transcript_find.result() {
            return Line::from(result_text(
                room,
                result,
                state.transcript_find.hit().map(|hit| hit.start),
                binding(state, "transcript:findNext").as_deref(),
                binding(state, "transcript:findPrevious").as_deref(),
            ));
        }
    }
    let find = available
        .then(|| binding(state, "transcript:find"))
        .flatten();
    Line::styled(
        navigation_text(
            room,
            state.show_all_in_transcript,
            &shortcut(state, "app:toggleTranscript", "Global", "ctrl+o"),
            &shortcut(state, "transcript:toggleShowAll", "Transcript", "ctrl+e"),
            find.as_deref(),
        ),
        dim_style(state),
    )
}

fn width(text: &str) -> usize {
    Span::raw(text).width()
}

fn navigation_text(
    room: usize,
    show_all: bool,
    back: &str,
    expand: &str,
    find: Option<&str>,
) -> String {
    let full = transcript_footer(show_all, back, expand);
    let action = if show_all { "collapse" } else { "show all" };
    let compact = format!("{back} back · {expand} {action}");
    let back_hint = format!("{back} back");
    if let Some(key) = find {
        let label = format!("{key} find");
        let shortest = if width(&compact) <= room {
            &compact
        } else {
            &back_hint
        };
        for base in [&full, shortest] {
            let gap = room.saturating_sub(width(base) + width(&label));
            if gap > 0 {
                let separator = if gap >= 3 { " · " } else { " " };
                return format!("{base}{separator}{label}");
            }
        }
    }
    [full, compact, back_hint]
        .into_iter()
        .find(|base| width(base) <= room)
        .unwrap_or_else(|| truncate_to_width(back, room))
}

fn editing_text(query: &str, room: usize) -> String {
    const LABEL: &str = "Find: ";
    if room < LABEL.len() {
        return truncate_to_width(LABEL.trim_end(), room);
    }
    format!("{LABEL}{}", query_tail(query, room - LABEL.len()))
}

fn query_tail(query: &str, room: usize) -> String {
    let span = Span::raw(query);
    let glyphs: Vec<_> = span
        .styled_graphemes(Style::default())
        .map(|g| (g.symbol, width(g.symbol)))
        .filter(|&(_, cells)| cells != 0)
        .collect();
    let mut first = glyphs.len();
    let mut used = 0;
    while first > 0 && used + glyphs[first - 1].1 <= room {
        first -= 1;
        used += glyphs[first].1;
    }
    let mut text = String::new();
    if first != 0 && used < room {
        text.push('…');
    }
    for &(symbol, _) in &glyphs[first..] {
        text.push_str(symbol);
    }
    text
}

fn result_text(
    room: usize,
    (query, current, collected, more): (&str, usize, usize, bool),
    position: Option<(usize, usize)>,
    next: Option<&str>,
    previous: Option<&str>,
) -> String {
    let count = if collected == 0 {
        if room < "No matches".len() {
            "No match"
        } else {
            "No matches"
        }
        .to_owned()
    } else {
        format!("{current}/{collected}{}", if more { "+" } else { "" })
    };
    if count.len() >= room {
        return truncate_to_width(&count, room);
    }
    let rest = room - count.len();
    let hint_budget = rest.saturating_sub(1 + width(query).min(room / 2));
    let actions = [(next, "next", "↓"), (previous, "prev", "↑")];
    let mut hints = String::new();
    for (key, label, _) in actions {
        if let Some(key) = key {
            hints.push_str(&format!(" · {key} {label}"));
        }
    }
    if width(&hints) > hint_budget {
        hints.clear();
        for (key, _, arrow) in actions {
            if let Some(key) = key {
                let hint = format!(" {key}{arrow}");
                if width(&hints) + width(&hint) <= hint_budget {
                    hints.push_str(&hint);
                }
            }
        }
    }
    if let Some((row, col)) = position {
        let at = format!(" @{}:{}", row.saturating_add(1), col.saturating_add(1));
        if width(&hints) + at.len() <= hint_budget {
            hints.push_str(&at);
        }
    }
    let query = query_tail(query, rest.saturating_sub(width(&hints) + 1));
    if query.is_empty() {
        format!("{count}{hints}")
    } else {
        format!("{count} {query}{hints}")
    }
}

pub(super) fn hit_areas(
    window: &[TranscriptRow],
    first_row: usize,
    body_row: usize,
    width: u16,
    start: (usize, usize),
    end: (usize, usize),
) -> Vec<Rect> {
    let mut marks = Vec::new();
    for (index, row) in window.iter().enumerate() {
        let absolute = first_row + index;
        if !(start.0..=end.0).contains(&absolute) {
            continue;
        }
        let lo = if absolute == start.0 { start.1 } else { 0 }.max(row.copy.prefix);
        let hi = if absolute == end.0 { end.1 } else { usize::MAX }.min(usize::from(width));
        if lo >= hi {
            continue;
        }
        let mut column = 0;
        let mut left = None;
        for glyph in row.line.styled_graphemes(Style::default()) {
            let right = column + Span::raw(glyph.symbol).width();
            if column >= hi || right > usize::from(width) {
                break;
            }
            if column >= row.copy.prefix && column < right && lo < right {
                left.get_or_insert(column);
            }
            column = right;
        }
        if let Some(left) = left {
            marks.push(Rect::new(
                left as u16,
                (body_row + index) as u16,
                (column - left) as u16,
                1,
            ));
        }
    }
    marks
}
























































































































































































 
