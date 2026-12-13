//! Interactive `/stats` panel.
//!
//! Legacy's `/stats` is a JSX command (`src/commands/stats/stats.tsx`) that
//! mounts `<Stats>` with Overview/Models tabs, a GitHub-style activity heatmap,
//! and a date-range selector. The Rust command previously fell back to the
//! plain `stats_text` summary; this module restores the interactive surface.

use std::collections::HashMap;
use std::path::Path;

use chrono::{Datelike, Duration, NaiveDate, Utc};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};

use crate::stats_aggregate::{
    ClaudeCodeStats, DailyActivity, DailyModelTokens, StatsDateRange, SystemClock,
    aggregate_claude_code_stats_for_range,
};
use crate::tty::theme::Theme;
use crate::tty::ui;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StatsTab {
    #[default]
    Overview,
    Models,
}

impl StatsTab {
    pub fn title(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Models => "Models",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Overview => Self::Models,
            Self::Models => Self::Overview,
        }
    }
}

mod report;
mod sources;
use sources::{NativeStats, Sources};

/// The interactive state `/stats` owns while the TUI pane is mounted.
#[derive(Clone, Debug)]
pub struct StatsDialogState {
    stats: ClaudeCodeStats,
    all_time: ClaudeCodeStats,
    sources: Option<Sources>,
    showing_native: bool,
    copy_requested: bool,
    tab: StatsTab,
    range: StatsDateRange,
    model_scroll: usize,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl StatsDialogState {
    pub fn new(stats: ClaudeCodeStats) -> Self {
        Self {
            all_time: stats.clone(),
            sources: None,
            showing_native: false,
            copy_requested: false,
            stats,
            tab: StatsTab::Overview,
            range: StatsDateRange::All,
            model_scroll: 0,
        }
    }

    pub fn open() -> Self {
        let store = crate::bootstrap::LifecyclePaths::resolve()
            .ok()
            .and_then(|p| crate::session::SessionStore::new(p.data_dir).ok());
        Self::from_sources(Sources::load(
            store.as_ref(),
            crate::session::legacy_config_home().ok(),
        ))
    }

    fn from_sources(sources: Sources) -> Self {
        let mut state = Self::new(sources.legacy(StatsDateRange::All));
        state.showing_native = sources.native(StatsDateRange::All).sessions > 0;
        state.sources = Some(sources);
        state
    }

    pub fn toggle_source(&mut self) {
        if self.sources.is_some() {
            self.showing_native = !self.showing_native;
            self.model_scroll = 0;
            self.copy_requested = false;
        }
    }

    pub fn tab(&self) -> StatsTab {
        self.tab
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn range(&self) -> StatsDateRange {
        self.range
    }

    pub fn range_label(&self) -> &'static str {
        range_label(self.range)
    }

    pub fn stats(&self) -> &ClaudeCodeStats {
        &self.stats
    }

    pub fn set_stats(&mut self, stats: ClaudeCodeStats) {
        self.all_time = stats.clone();
        self.stats = stats;
    }

    pub fn set_range(&mut self, range: StatsDateRange) {
        self.copy_requested = false;
        self.range = range;
        if let Some(sources) = &self.sources {
            self.stats = if range == StatsDateRange::All {
                self.all_time.clone()
            } else {
                sources.legacy(range)
            };
        }
        self.model_scroll = 0;
    }

    pub fn next_tab(&mut self) {
        self.set_tab(self.tab.next());
    }

    pub fn prev_tab(&mut self) {
        self.next_tab();
    }

    pub fn set_tab(&mut self, tab: StatsTab) {
        self.copy_requested = false;
        self.tab = tab;
        self.model_scroll = 0;
    }

    /// ModelsTab's `useInput` (`Stats.tsx:716-745`): down advances by two,
    /// up retreats by two, and the offset clamps to the four-row window.
    pub fn scroll_models(&mut self, delta: isize) {
        let count = if self.showing_native
            && let Some(sources) = &self.sources
        {
            sources.native(self.range).usage.len()
        } else {
            visible_model_count(&self.stats)
        };
        let max = count.saturating_sub(4);
        self.model_scroll = if delta < 0 {
            self.model_scroll.saturating_sub(delta.unsigned_abs())
        } else {
            (self.model_scroll + delta as usize).min(max)
        };
        self.model_scroll = self.model_scroll.min(max);
    }

    pub fn model_scroll(&self) -> usize {
        self.model_scroll
    }

    /// Advance `All time -> Last 7 days -> Last 30 days -> All time` and reload
    /// the aggregate for the new range.
    pub fn cycle_range(&mut self) {
        self.set_range(next_range(self.range));
    }

    pub fn render(&self, width: u16, theme: &Theme) -> ui::Rendered {
        let mut lines = Vec::new();
        if let Some(sources) = &self.sources {
            let heading = Line::from(Span::styled(
                format!("{} · {}", self.source_name(), self.range_label()),
                theme
                    .style("claude")
                    .unwrap_or_default()
                    .add_modifier(Modifier::BOLD),
            ));
            lines.extend(ui::wrap_dialog_lines(heading, width));
            if sources.native_unavailable {
                lines.extend(ui::wrap_dialog_lines(
                    Line::from("Rust session store unavailable"),
                    width,
                ));
            }
        }
        if self.showing_native
            && let Some(sources) = &self.sources
        {
            for line in native_lines(
                sources.native(self.range),
                self.tab,
                self.model_scroll,
                theme,
            ) {
                lines.extend(ui::wrap_dialog_lines(line, width));
            }
        } else {
            lines.extend(panel_lines(
                &self.stats,
                &self.all_time,
                self.tab,
                self.range_label(),
                self.model_scroll,
                width,
                theme,
            ));
        }
        if self.copy_requested {
            lines.extend(ui::wrap_dialog_lines(
                Line::from(Span::styled("Copy requested", dim_style(theme))),
                width,
            ));
        }
        lines.extend(control_lines(width, self.sources.is_some(), theme));
        rendered(lines, width)
    }
}

fn native_lines(
    stats: &NativeStats,
    tab: StatsTab,
    offset: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let mut lines = vec![tabs_line(tab, theme), Line::default()];
    if stats.sessions == 0 {
        lines.push(Line::from("  No Rust sessions started in this range."));
    } else if tab == StatsTab::Overview {
        lines.extend([
            Line::from(format!("  Sessions: {}", stats.sessions)),
            Line::from(format!("  Messages: {}", stats.messages)),
            Line::from(format!("  Checkpoints: {}", stats.checkpoints)),
        ]);
        lines.push(Line::from(format!("  {}", stats.token_line())));
    } else if stats.usage.is_empty() {
        lines.push(Line::from("  No recorded per-model usage"));
    } else {
        for (model, usage) in stats.usage.iter().skip(offset).take(4) {
            lines.push(Line::from(format!(
                "  {}",
                report::model_line(model, usage)
            )));
        }
        if stats.usage.len() > 4 {
            lines.push(Line::from(format!(
                "  {}–{} of {} models (↑↓ to scroll)",
                offset + 1,
                (offset + 4).min(stats.usage.len()),
                stats.usage.len()
            )));
        }
    }
    if let Some(note) = stats.missing_totals() {
        lines.push(Line::from(format!("  {note}")));
    }
    lines.push(Line::from(Span::styled(
        "All projects · By session start date",
        dim_style(theme),
    )));
    lines
}

fn range_label(range: StatsDateRange) -> &'static str {
    match range {
        StatsDateRange::All => "All time",
        StatsDateRange::SevenDays => "Last 7 days",
        StatsDateRange::ThirtyDays => "Last 30 days",
    }
}

fn next_range(range: StatsDateRange) -> StatsDateRange {
    match range {
        StatsDateRange::All => StatsDateRange::SevenDays,
        StatsDateRange::SevenDays => StatsDateRange::ThirtyDays,
        StatsDateRange::ThirtyDays => StatsDateRange::All,
    }
}

/// Aggregate the legacy-shaped `~/.codeness` (or `CLAUDE_CONFIG_DIR`) projects tree.
///
/// The stats cache lives next to `projects/`, matching
/// `src/utils/statsCache.ts:77-78`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn load_legacy_stats(range: StatsDateRange) -> ClaudeCodeStats {
    let Ok(home) = crate::session::legacy_config_home() else {
        return ClaudeCodeStats::default();
    };
    load_legacy_stats_from(
        &home.join("projects"),
        &home.join("stats-cache.json"),
        range,
    )
}

/// Path-injected form used by tests and by a caller that already resolved the
/// legacy home.
pub fn load_legacy_stats_from(
    projects_dir: &Path,
    cache_path: &Path,
    range: StatsDateRange,
) -> ClaudeCodeStats {
    aggregate_claude_code_stats_for_range(projects_dir, cache_path, range, &SystemClock)
}

/// Render `/stats` for a tab and date-range label.
///
/// The caller owns date-range aggregation; this renderer draws the stats it is
/// given. `date_range` is one of `All time`, `Last 7 days`, `Last 30 days`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn render(
    stats: &ClaudeCodeStats,
    tab: StatsTab,
    date_range: &str,
    width: u16,
    theme: &Theme,
) -> ui::Rendered {
    render_with_all_time(stats, stats, tab, date_range, 0, width, theme)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn render_with_all_time(
    stats: &ClaudeCodeStats,
    all_time: &ClaudeCodeStats,
    tab: StatsTab,
    date_range: &str,
    model_scroll: usize,
    width: u16,
    theme: &Theme,
) -> ui::Rendered {
    let mut lines = panel_lines(stats, all_time, tab, date_range, model_scroll, width, theme);
    lines.extend(control_lines(width, false, theme));
    rendered(lines, width)
}

fn rendered(lines: Vec<Line<'static>>, width: u16) -> ui::Rendered {
    let height = lines.len().max(1) as u16;
    let area = Rect::new(0, 0, width.max(1), height);
    let mut buffer = Buffer::empty(area);
    Paragraph::new(lines).render(area, &mut buffer);
    ui::Rendered::new(buffer, None)
}

fn panel_lines(
    stats: &ClaudeCodeStats,
    all_time: &ClaudeCodeStats,
    tab: StatsTab,
    date_range: &str,
    model_scroll: usize,
    width: u16,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let width = usize::from(width.max(1));
    let dim = dim_style(theme);
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let claude = theme
        .style("claude")
        .unwrap_or_else(|| Style::default().fg(Color::Red));
    if stats.total_sessions == 0 {
        return vec![
            Line::default(),
            Line::from(Span::styled(
                "  No stats available yet. Start using Claude Code!".to_owned(),
                theme
                    .style("warning")
                    .unwrap_or_else(|| Style::default().fg(Color::Yellow)),
            )),
            Line::default(),
        ];
    }

    let mut lines = vec![tabs_line(tab, theme)];
    match tab {
        StatsTab::Overview => {
            lines.push(Line::default());
            lines.push(Line::default());
            overview_lines(
                &mut lines, stats, all_time, date_range, width, theme, claude, dim, bold,
            );
        }
        StatsTab::Models => models_lines(
            &mut lines,
            stats,
            date_range,
            model_scroll,
            width,
            theme,
            claude,
            dim,
            bold,
        ),
    }
    lines.push(Line::default());
    lines
}

fn control_lines(width: u16, can_switch_source: bool, theme: &Theme) -> Vec<Line<'static>> {
    let room = usize::from(width.max(1));
    let actions = [
        ("Tab", "Tab to switch view", "Tab view"),
        ("r", "r to cycle dates", "r dates"),
        ("s", "s to switch source", "s source"),
        ("Ctrl+S", "Ctrl+S to copy", "Ctrl+S copy"),
        ("Esc", "Esc to cancel", "Esc back"),
    ];
    let actions = actions
        .iter()
        .filter(|(key, _, _)| *key != "s" || can_switch_source);
    let full = actions
        .clone()
        .map(|(_, label, _)| *label)
        .collect::<Vec<_>>()
        .join(" · ");
    let style = dim_style(theme).add_modifier(Modifier::ITALIC);
    if Span::raw(full.as_str()).width() <= room {
        return vec![Line::from(Span::styled(full, style))];
    }
    let mut lines = Vec::new();
    let mut row = String::new();
    for &(key, _, compact) in actions {
        // Measure in cells, matching every other width decision here. The
        // labels are ASCII today, so this is not a visible change, but wiring a
        // localized label through this loop must not let it overrun the pane.
        let label = if Span::raw(compact).width() <= room {
            compact
        } else {
            key
        };
        let label_width = Span::raw(label).width();
        if label_width > room {
            continue;
        }
        if !row.is_empty() {
            if Span::raw(row.as_str()).width() + 3 + label_width <= room {
                row.push_str(" · ");
            } else {
                lines.push(Line::from(Span::styled(std::mem::take(&mut row), style)));
            }
        }
        row.push_str(label);
    }
    if !row.is_empty() {
        lines.push(Line::from(Span::styled(row, style)));
    }
    lines
}

fn tabs_line(active: StatsTab, theme: &Theme) -> Line<'static> {
    let active_style = theme
        .style("claude")
        .unwrap_or_default()
        .add_modifier(Modifier::BOLD);
    let inactive = dim_style(theme);
    let mut spans = vec![Span::raw("    ")];
    for (index, tab) in [StatsTab::Overview, StatsTab::Models].iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled("   ".to_owned(), inactive));
        }
        spans.push(Span::styled(
            tab.title().to_owned(),
            if *tab == active {
                active_style
            } else {
                inactive
            },
        ));
    }
    Line::from(spans)
}

fn date_range_line(active: &str, theme: &Theme) -> Line<'static> {
    let active_style = theme
        .style("claude")
        .unwrap_or_default()
        .add_modifier(Modifier::BOLD);
    let dim = dim_style(theme);
    let mut spans = vec![Span::raw("  ")];
    for (index, label) in ["All time", "Last 7 days", "Last 30 days"]
        .iter()
        .enumerate()
    {
        if index > 0 {
            spans.push(Span::styled(" · ".to_owned(), dim));
        }
        spans.push(Span::styled(
            (*label).to_owned(),
            if *label == active { active_style } else { dim },
        ));
    }
    Line::from(spans)
}

fn overview_lines(
    lines: &mut Vec<Line<'static>>,
    stats: &ClaudeCodeStats,
    all_time: &ClaudeCodeStats,
    date_range: &str,
    width: usize,
    theme: &Theme,
    claude: Style,
    dim: Style,
    bold: Style,
) {
    let _ = bold;
    let _ = width;
    if !all_time.daily_activity.is_empty() {
        lines.extend(heatmap_lines(
            &all_time.daily_activity,
            width,
            Utc::now().date_naive(),
            theme,
        ));
    }
    lines.push(Line::default());
    lines.push(date_range_line(date_range, theme));
    lines.push(Line::default());

    let total_tokens = report::total_tokens(&stats.model_usage);
    let favorite = stats
        .model_usage
        .iter()
        .filter(|(_, usage)| usage.input_tokens.saturating_add(usage.output_tokens) > 0)
        .max_by_key(|(_, usage)| usage.input_tokens.saturating_add(usage.output_tokens))
        .map(|(model, _)| crate::api::render_model_name(model));

    lines.extend(two_column(
        favorite.as_deref().map(|model| ("Favorite model:", model)),
        ("Total tokens:", format_compact(total_tokens).as_str()),
        width,
        claude,
        dim,
    ));
    lines.push(Line::default());
    let sessions = format_number(stats.total_sessions);
    let longest_session = stats
        .longest_session
        .as_ref()
        .map(|session| format_duration_ms(session.duration))
        .unwrap_or_else(|| "—".to_owned());
    lines.extend(two_column(
        Some(("Sessions:", sessions.as_str())),
        ("Longest session:", longest_session.as_str()),
        width,
        claude,
        dim,
    ));
    let range_days = match date_range {
        "Last 7 days" => 7,
        "Last 30 days" => 30,
        _ => stats.total_days,
    };
    let active_days = if range_days > 0 {
        format!("{}/{}", stats.active_days, range_days)
    } else {
        format_number(stats.active_days)
    };
    let longest_streak = plural(stats.streaks.longest_streak, "day", "days");
    lines.extend(two_column(
        Some(("Active days:", active_days.as_str())),
        ("Longest streak:", longest_streak.as_str()),
        width,
        claude,
        dim,
    ));
    let peak_day = stats
        .peak_activity_day
        .as_deref()
        .map(format_peak_day)
        .unwrap_or_else(|| "—".to_owned());
    let current_streak = plural(all_time.streaks.current_streak, "day", "days");
    lines.extend(two_column(
        Some(("Most active day:", peak_day.as_str())),
        ("Current streak:", current_streak.as_str()),
        width,
        claude,
        dim,
    ));
}

fn models_lines(
    lines: &mut Vec<Line<'static>>,
    stats: &ClaudeCodeStats,
    date_range: &str,
    scroll: usize,
    width: usize,
    theme: &Theme,
    claude: Style,
    dim: Style,
    bold: Style,
) {
    let mut models: Vec<_> = stats
        .model_usage
        .iter()
        .filter(|(_, usage)| usage.input_tokens.saturating_add(usage.output_tokens) > 0)
        .collect();
    if models.is_empty() {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            "  No model usage data available".to_owned(),
            dim,
        )));
        return;
    }
    lines.push(Line::default());
    lines.push(Line::default());
    models.sort_by(|a, b| {
        let a_total = a.1.input_tokens.saturating_add(a.1.output_tokens);
        let b_total = b.1.input_tokens.saturating_add(b.1.output_tokens);
        b_total.cmp(&a_total)
    });
    token_chart_lines(lines, stats, &models, width, theme, bold);
    lines.push(date_range_line(date_range, theme));
    lines.push(Line::default());
    let total_tokens = report::total_tokens(&stats.model_usage);
    let scroll = scroll.min(models.len().saturating_sub(4));
    let visible = models.len().saturating_sub(scroll).min(4);
    let entries: Vec<_> = models[scroll..scroll + visible]
        .iter()
        .map(|(model, usage)| model_entry_lines(model, usage, total_tokens, claude, dim))
        .collect();
    let (left, right) = entries.split_at(visible.div_ceil(2));
    let widest = |entries: &[[Line<'static>; 2]]| {
        entries.iter().flatten().map(Line::width).max().unwrap_or(0)
    };
    let left_width = widest(left).max(36);
    if !right.is_empty() && 2 + left_width + 4 + widest(right) <= width {
        for (index, entry) in left.iter().enumerate() {
            for (row, line) in entry.iter().enumerate() {
                let mut spans = vec![Span::raw("  ")];
                spans.extend(line.spans.iter().cloned());
                if let Some(other) = right.get(index) {
                    spans.push(Span::raw(" ".repeat(left_width - line.width() + 4)));
                    spans.extend(other[row].spans.iter().cloned());
                }
                lines.push(Line::from(spans));
            }
        }
    } else {
        for mut line in entries.into_iter().flatten() {
            line.spans.insert(0, Span::raw("  "));
            lines.extend(ui::wrap_dialog_lines(line, width as u16));
        }
    }
    if models.len() > 4 {
        lines.push(Line::default());
        let can_scroll_up = scroll > 0;
        let can_scroll_down = scroll + 4 < models.len();
        lines.push(Line::from(Span::styled(
            format!(
                "  {} {} {}-{} of {} models (↑↓ to scroll)",
                if can_scroll_up { "↑" } else { " " },
                if can_scroll_down { "↓" } else { " " },
                scroll + 1,
                (scroll + 4).min(models.len()),
                models.len()
            ),
            dim,
        )));
    }
}

const CHART_Y_AXIS_WIDTH: usize = 7;
const CHART_LABEL_WIDTH: usize = 6;
const CHART_DATA_START: usize = CHART_LABEL_WIDTH + 2;
const CHART_HEIGHT: f64 = 8.0;

/// Port of `generateTokenChart` (`Stats.tsx:940-1017`). Legacy draws at most
/// three model series over an 8-row `asciichart` plot, resamples the day list
/// to the width, and follows it with date labels and a coloured legend.
fn token_chart_lines(
    lines: &mut Vec<Line<'static>>,
    stats: &ClaudeCodeStats,
    models: &[(&String, &crate::stats_aggregate::ModelUsage)],
    width: usize,
    theme: &Theme,
    bold: Style,
) {
    if stats.daily_model_tokens.len() < 2 || models.is_empty() {
        return;
    }

    let chart_width = chart_data_width(width);
    let recent_data = resample_daily_tokens(&stats.daily_model_tokens, chart_width);
    let colors = [
        theme
            .style("suggestion")
            .unwrap_or_else(|| Style::default().fg(Color::Cyan)),
        theme
            .style("success")
            .unwrap_or_else(|| Style::default().fg(Color::Green)),
        theme
            .style("warning")
            .unwrap_or_else(|| Style::default().fg(Color::Yellow)),
    ];

    let mut series = Vec::new();
    let mut legend = Vec::new();
    for (index, (model, _)) in models.iter().take(3).enumerate() {
        let data: Vec<f64> = recent_data
            .iter()
            .map(|day| {
                day.tokens_by_model
                    .get(model.as_str())
                    .copied()
                    .unwrap_or(0) as f64
            })
            .collect();
        if data.iter().any(|value| *value > 0.0) {
            series.push(ChartSeries {
                data,
                color: colors[index % colors.len()],
            });
            legend.push((
                crate::api::render_model_name(model),
                colors[index % colors.len()],
            ));
        }
    }
    if series.is_empty() {
        return;
    }

    lines.push(Line::from(vec![
        Span::raw("  "),
        Span::styled("Tokens per Day".to_owned(), bold),
    ]));
    lines.extend(ascii_chart_lines(&series, width));
    let x_axis = generate_x_axis_labels(&recent_data, CHART_Y_AXIS_WIDTH);
    lines.push(Line::from(Span::styled(
        format!("  {}", truncate(&x_axis, width.saturating_sub(2))),
        dim_style(theme),
    )));

    let mut legend_spans = vec![Span::raw("  ")];
    for (index, (model, style)) in legend.into_iter().enumerate() {
        if index > 0 {
            legend_spans.push(Span::raw(" · ".to_owned()));
        }
        legend_spans.push(Span::styled("●".to_owned(), style));
        legend_spans.push(Span::raw(format!(" {model}")));
    }
    lines.push(Line::from(legend_spans));
    lines.push(Line::default());
}

fn chart_data_width(terminal_width: usize) -> usize {
    terminal_width
        .saturating_sub(CHART_Y_AXIS_WIDTH)
        .clamp(20, 52)
}

fn resample_daily_tokens(daily: &[DailyModelTokens], chart_width: usize) -> Vec<&DailyModelTokens> {
    if daily.len() >= chart_width {
        return daily[daily.len() - chart_width..].iter().collect();
    }
    let repeat_count = chart_width / daily.len().max(1);
    let mut recent = Vec::with_capacity(daily.len().saturating_mul(repeat_count));
    for day in daily {
        for _ in 0..repeat_count {
            recent.push(day);
        }
    }
    recent
}

struct ChartSeries {
    data: Vec<f64>,
    color: Style,
}

#[derive(Clone, Copy)]
struct ChartCell {
    character: char,
    style: Style,
}

impl Default for ChartCell {
    fn default() -> Self {
        Self {
            character: ' ',
            style: Style::default(),
        }
    }
}

/// Rust port of the relevant `asciichart.plot` path (`asciichart@1.5.25`).
///
/// The JS library writes each y-axis label as one array entry, which is one
/// character wider than a normal grid cell after `join('')`. Keeping that
/// quirk is important: the chart body starts at column 8, exactly where the
/// legacy renderer puts its first plot cell, while the x-axis labels start at
/// column 7.
fn ascii_chart_lines(series: &[ChartSeries], terminal_width: usize) -> Vec<Line<'static>> {
    let Some(first) = series.first().and_then(|series| series.data.first()) else {
        return Vec::new();
    };
    let mut min = *first;
    let mut max = *first;
    for item in series {
        for value in &item.data {
            min = min.min(*value);
            max = max.max(*value);
        }
    }

    let range = (max - min).abs();
    let ratio = if range != 0.0 {
        CHART_HEIGHT / range
    } else {
        1.0
    };
    let min2 = (min * ratio).round() as i32;
    let max2 = (max * ratio).round() as i32;
    let rows = (max2 - min2).unsigned_abs() as usize;
    let data_len = series
        .iter()
        .map(|series| series.data.len())
        .max()
        .unwrap_or(0);
    let full_width = data_len.saturating_add(CHART_DATA_START);
    let max_width = terminal_width.saturating_sub(2).max(CHART_DATA_START);
    let chart_char_width = full_width.min(max_width);
    let mut grid = vec![vec![ChartCell::default(); chart_char_width]; rows + 1];

    for (row_index, row) in grid.iter_mut().enumerate() {
        let y = min2 + row_index as i32;
        let value = if rows > 0 {
            max - row_index as f64 * range / rows as f64
        } else {
            y as f64
        };
        let label = format_axis_label(value);
        let label_chars: Vec<char> = label.chars().collect();
        let label_start = CHART_LABEL_WIDTH.saturating_sub(label_chars.len());
        for (offset, character) in label_chars.iter().enumerate() {
            if let Some(cell) = row.get_mut(label_start + offset) {
                cell.character = *character;
            }
        }
        if let Some(cell) = row.get_mut(CHART_LABEL_WIDTH + 1) {
            cell.character = if y == 0 { '┼' } else { '┤' };
        }
    }

    let normalized = |value: f64| (value * ratio).round() as i32 - min2;
    for item in series {
        let Some(&first_value) = item.data.first() else {
            continue;
        };
        let y = normalized(first_value);
        if let Some(cell) = grid
            .get_mut(rows.saturating_sub(y.max(0) as usize))
            .and_then(|row| row.get_mut(CHART_LABEL_WIDTH + 1))
        {
            cell.character = '┼';
            cell.style = item.color;
        }
        for x in 0..item.data.len().saturating_sub(1) {
            let y0 = normalized(item.data[x]);
            let y1 = normalized(item.data[x + 1]);
            let column = CHART_DATA_START + x;
            if column >= chart_char_width {
                break;
            }
            if y0 == y1 {
                set_chart_cell(&mut grid, rows, y0, column, '─', item.color);
                continue;
            }
            let (y1_char, y0_char) = if y0 > y1 {
                ('╰', '╮')
            } else {
                ('╭', '╯')
            };
            set_chart_cell(&mut grid, rows, y1, column, y1_char, item.color);
            set_chart_cell(&mut grid, rows, y0, column, y0_char, item.color);
            for y in (y0.min(y1) + 1)..y0.max(y1) {
                set_chart_cell(&mut grid, rows, y, column, '│', item.color);
            }
        }
    }

    grid.into_iter()
        .map(|row| {
            let last = row
                .iter()
                .rposition(|cell| cell.character != ' ')
                .map_or(0, |index| index + 1);
            let mut spans = vec![Span::raw("  ")];
            let mut start = 0;
            while start < last {
                let style = row[start].style;
                let mut end = start + 1;
                while end < last && row[end].style == style {
                    end += 1;
                }
                let text: String = row[start..end].iter().map(|cell| cell.character).collect();
                spans.push(Span::styled(text, style));
                start = end;
            }
            Line::from(spans)
        })
        .collect()
}

fn set_chart_cell(
    grid: &mut [Vec<ChartCell>],
    rows: usize,
    y: i32,
    column: usize,
    character: char,
    style: Style,
) {
    let row = rows.saturating_sub(y.max(0) as usize);
    if let Some(cell) = grid.get_mut(row).and_then(|row| row.get_mut(column)) {
        cell.character = character;
        cell.style = style;
    }
}

fn format_axis_label(value: f64) -> String {
    let label = if value >= 1_000_000.0 {
        format!("{}M", js_to_fixed(value / 1_000_000.0, 1))
    } else if value >= 1_000.0 {
        format!("{}k", js_to_fixed(value / 1_000.0, 0))
    } else {
        js_to_fixed(value, 0)
    };
    format!("{label:>CHART_LABEL_WIDTH$}")
}

fn js_to_fixed(value: f64, decimals: u32) -> String {
    let factor = 10_f64.powi(decimals as i32);
    let scaled = value * factor;
    let rounded = if scaled >= 0.0 {
        (scaled + 0.5).floor()
    } else {
        (scaled - 0.5).ceil()
    } / factor;
    if decimals == 0 {
        format!("{rounded:.0}")
    } else {
        format!("{rounded:.1}")
    }
}

fn generate_x_axis_labels(data: &[&DailyModelTokens], y_axis_offset: usize) -> String {
    if data.is_empty() {
        return String::new();
    }
    let num_labels = (data.len() / 8).clamp(2, 4);
    let usable_length = data.len().saturating_sub(6);
    let step = if num_labels > 1 {
        usable_length / (num_labels - 1)
    } else {
        1
    }
    .max(1);

    let mut result = " ".repeat(y_axis_offset);
    let mut current_position = 0usize;
    for index in 0..num_labels {
        let data_index = (index * step).min(data.len() - 1);
        let label = NaiveDate::parse_from_str(&data[data_index].date, "%Y-%m-%d")
            .map(|date| date.format("%b %-d").to_string())
            .unwrap_or_else(|_| data[data_index].date.clone());
        let spaces = data_index.saturating_sub(current_position).max(1);
        result.push_str(&" ".repeat(spaces));
        result.push_str(&label);
        current_position = data_index + label.chars().count();
    }
    result
}

fn visible_model_count(stats: &ClaudeCodeStats) -> usize {
    stats
        .model_usage
        .values()
        .filter(|usage| usage.input_tokens.saturating_add(usage.output_tokens) > 0)
        .count()
}

fn model_entry_lines(
    model: &str,
    usage: &crate::stats_aggregate::ModelUsage,
    total_tokens: u64,
    claude: Style,
    dim: Style,
) -> [Line<'static>; 2] {
    let model_tokens = usage.input_tokens.saturating_add(usage.output_tokens);
    let percentage = if total_tokens > 0 {
        model_tokens as f64 / total_tokens as f64 * 100.0
    } else {
        0.0
    };
    let name = crate::api::render_model_name(model);
    [
        Line::from(vec![
            Span::styled("● ".to_owned(), claude),
            Span::styled(
                format!("{name} "),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("({percentage:.1}%)"), dim),
        ]),
        Line::from(Span::styled(
            format!(
                "  In: {} · Out: {}",
                format_compact(usage.input_tokens),
                format_compact(usage.output_tokens)
            ),
            dim,
        )),
    ]
}

fn two_column(
    left: Option<(&str, &str)>,
    right: (&str, &str),
    width: usize,
    value_style: Style,
    dim: Style,
) -> Vec<Line<'static>> {
    let item = |label: &str, value: &str| {
        Line::from(vec![
            Span::raw("  "),
            Span::raw(label.to_owned()),
            Span::raw(" "),
            Span::styled(value.to_owned(), value_style),
        ])
    };
    // The wide layout reserves a 34-cell left column. A long favorite-model
    // id (a router-qualified or 1M-suffixed id is easily 30+ cells) pushes
    // `used` past that reservation, so the right-hand pair no longer starts at
    // a fixed column and can run past `width`, where the dialog's Paragraph
    // clips it. Fit the whole row first and fall back to the stacked form —
    // the same layout used below 64 columns — instead of hiding a value.
    let left_used = left.map_or(2, |(label, value)| {
        2 + Span::raw(label).width() + 1 + Span::raw(value).width()
    });
    let right_used = Span::raw(right.0).width() + 1 + Span::raw(right.1).width();
    // The right pair starts at 34, or one cell past a longer left value so
    // the two columns can never be glued together.
    let right_start = (left_used + 1).max(34);
    if width >= 64 && right_start + right_used <= width {
        let mut spans = Vec::new();
        let mut used = 2usize;
        match left {
            Some((label, value)) => {
                spans.push(Span::raw("  "));
                spans.push(Span::raw(label.to_owned()));
                spans.push(Span::raw(" "));
                spans.push(Span::styled(value.to_owned(), value_style));
                // Cells, not chars: a CJK model name (the value) paints two
                // columns per character, and counting characters here shifted
                // the right-hand pair left of the column every other row uses.
                used += Span::raw(label).width() + 1 + Span::raw(value).width();
            }
            None => spans.push(Span::raw("  ")),
        }
        spans.push(Span::raw(" ".repeat(right_start.saturating_sub(used))));
        spans.push(Span::raw(right.0.to_owned()));
        spans.push(Span::raw(" "));
        spans.push(Span::styled(right.1.to_owned(), value_style));
        let _ = dim;
        vec![Line::from(spans)]
    } else {
        let mut lines = Vec::new();
        if let Some((label, value)) = left {
            lines.push(item(label, value));
        }
        lines.push(item(right.0, right.1));
        lines
    }
}

fn heatmap_lines(
    daily: &[DailyActivity],
    width: usize,
    today: NaiveDate,
    theme: &Theme,
) -> Vec<Line<'static>> {
    // Every day row is `"  "` + a four-column day label + one column per week
    // (the month line and the legend reserve the same six-column gutter), so
    // the grid must budget SIX cells for that gutter. Reserving four made the
    // row two cells wider than the pane at 14–56 columns, and the dialog's
    // Paragraph silently clipped the newest two weeks off the right edge.
    let weeks = width.saturating_sub(6).min(52);
    if weeks == 0 {
        return Vec::new();
    }
    let start = today
        - Duration::days(
            i64::from(today.weekday().num_days_from_sunday()) + (weeks as i64 - 1) * 7,
        );
    let activity: HashMap<&str, u64> = daily
        .iter()
        .map(|activity| (activity.date.as_str(), activity.message_count))
        .collect();
    let thresholds = percentiles(daily);
    let mut grid = vec![vec![' '; weeks]; 7];
    let mut months = Vec::new();
    let mut last_month = None;

    for week in 0..weeks {
        for day in 0..7 {
            let date = start + Duration::days((week * 7 + day) as i64);
            if date > today {
                continue;
            }
            if day == 0 {
                let month = date.month();
                if last_month != Some(month) {
                    months.push(month);
                    last_month = Some(month);
                }
            }
            let date_string = date.format("%Y-%m-%d").to_string();
            let count = activity.get(date_string.as_str()).copied().unwrap_or(0);
            grid[day][week] = heatmap_char(intensity(count, thresholds.as_ref()));
        }
    }

    let dim = dim_style(theme);
    let claude = theme
        .style("claude")
        .unwrap_or_else(|| Style::default().fg(Color::Red));
    let mut lines = Vec::new();
    if weeks >= 20 && !months.is_empty() {
        let label_width = (weeks / months.len()).max(3);
        let labels = months
            .iter()
            .map(|month| format!("{:<width$}", month_abbrev(*month), width = label_width))
            .collect::<String>();
        lines.push(Line::from(vec![
            Span::raw("      "),
            Span::styled(truncate(&labels, weeks), dim),
        ]));
    }
    let day_labels = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    for (day, label) in day_labels.iter().enumerate() {
        let mut spans = vec![
            Span::raw("  "),
            Span::styled(
                if matches!(day, 1 | 3 | 5) {
                    format!("{label} ")
                } else {
                    "    ".to_owned()
                },
                dim,
            ),
        ];
        for week in 0..weeks {
            let character = grid[day][week];
            spans.push(Span::styled(
                character.to_string(),
                if character == '·' || character == ' ' {
                    dim
                } else {
                    claude
                },
            ));
        }
        lines.push(Line::from(spans));
    }
    lines.push(Line::default());
    // The legend is 23 cells; below that it would overrun the pane.
    if width >= 23 {
        lines.push(Line::from(vec![
            Span::raw("      Less "),
            Span::styled("░".to_owned(), claude),
            Span::raw(" "),
            Span::styled("▒".to_owned(), claude),
            Span::raw(" "),
            Span::styled("▓".to_owned(), claude),
            Span::raw(" "),
            Span::styled("█".to_owned(), claude),
            Span::raw(" More"),
        ]));
    }
    lines
}

#[derive(Clone, Copy)]
struct Percentiles {
    p25: u64,
    p50: u64,
    p75: u64,
}

fn percentiles(daily: &[DailyActivity]) -> Option<Percentiles> {
    let mut counts: Vec<u64> = daily
        .iter()
        .map(|activity| activity.message_count)
        .filter(|count| *count > 0)
        .collect();
    if counts.is_empty() {
        return None;
    }
    counts.sort_unstable();
    Some(Percentiles {
        p25: counts[counts.len() / 4],
        p50: counts[counts.len() / 2],
        p75: counts[(counts.len() * 3) / 4],
    })
}

fn intensity(count: u64, thresholds: Option<&Percentiles>) -> u8 {
    let Some(thresholds) = thresholds else {
        return 0;
    };
    if count == 0 {
        0
    } else if count >= thresholds.p75 {
        4
    } else if count >= thresholds.p50 {
        3
    } else if count >= thresholds.p25 {
        2
    } else {
        1
    }
}

fn heatmap_char(intensity: u8) -> char {
    match intensity {
        0 => '·',
        1 => '░',
        2 => '▒',
        3 => '▓',
        _ => '█',
    }
}

fn month_abbrev(month: u32) -> &'static str {
    match month {
        1 => "Jan",
        2 => "Feb",
        3 => "Mar",
        4 => "Apr",
        5 => "May",
        6 => "Jun",
        7 => "Jul",
        8 => "Aug",
        9 => "Sep",
        10 => "Oct",
        11 => "Nov",
        _ => "Dec",
    }
}

fn format_peak_day(date: &str) -> String {
    NaiveDate::parse_from_str(date, "%Y-%m-%d")
        .map(|date| date.format("%b %-d").to_string())
        .unwrap_or_else(|_| date.to_owned())
}

fn format_duration_ms(duration_ms: i64) -> String {
    let seconds = duration_ms.max(0) as u64 / 1000;
    crate::commands::format_duration_seconds(seconds)
}

fn format_number(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    for (index, character) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(character);
    }
    out
}

fn format_compact(value: u64) -> String {
    if value >= 1_000_000 {
        format!("{:.1}M", value as f64 / 1_000_000.0)
    } else if value >= 1_000 {
        format!("{:.1}k", value as f64 / 1_000.0)
    } else {
        value.to_string()
    }
}

fn plural(value: u64, singular: &'static str, plural: &'static str) -> String {
    format!("{value} {}", if value == 1 { singular } else { plural })
}

fn dim_style(theme: &Theme) -> Style {
    theme.style("inactive").unwrap_or_default()
}

fn truncate(text: &str, width: usize) -> String {
    crate::tty::truncate_to_width(text, width.max(1))
}
























































































































































































































































































































































































































































































































































































































 
