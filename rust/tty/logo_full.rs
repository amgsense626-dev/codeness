//! First-run welcome panel with the active model, working directory and project tips.

use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use std::path::Path;

use super::{main_header, theme::Theme};
use crate::tty::truncate_to_width;

const MIN_HORIZONTAL_WIDTH: u16 = 70;
const INIT_TIP: &str = "/init · Add project instructions to CLAUDE.md";
const EMPTY_PROJECT_TIP: &str = "Create a project or clone a repository";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FullLogoData {
    pub version: String,
    pub welcome: String,
    pub model: String,
    pub billing: String,
    pub cwd: String,
    pub agent: Option<String>,
    /// Git branch name, `None` when not in a repository or detached HEAD.
    pub git_branch: Option<String>,
    /// Number of modified files in the working tree; `0` means clean.
    pub git_modified_count: usize,
    pub tips: Vec<String>,
    pub recent: Vec<String>,
    pub submit_key: Option<String>,
}

impl FullLogoData {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(version: impl Into<String>, cwd: impl Into<String>) -> Self {
        Self {
            version: version.into(),
            welcome: "Welcome back!".to_owned(),
            cwd: cwd.into(),
            ..Self::default()
        }
    }
}

pub fn is_horizontal(columns: u16) -> bool {
    columns >= MIN_HORIZONTAL_WIDTH
}

pub fn should_show_full_logo(force: bool, onboarding_complete: bool, onboarding_seen: u64) -> bool {
    force || (!onboarding_complete && onboarding_seen < 4)
}

pub fn onboarding_steps(cwd: &Path) -> Vec<(bool, String)> {
    let empty = match std::fs::read_dir(cwd) {
        Ok(mut entries) => entries.next().is_none(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    };
    if empty {
        vec![(false, EMPTY_PROJECT_TIP.to_owned())]
    } else {
        vec![(cwd.join("CLAUDE.md").exists(), INIT_TIP.to_owned())]
    }
}

pub fn project_onboarding_complete(cwd: &Path) -> bool {
    onboarding_steps(cwd)
        .into_iter()
        .all(|(complete, _)| complete)
}

pub fn onboarding_tips(cwd: &Path) -> Vec<String> {
    onboarding_steps(cwd)
        .into_iter()
        .filter_map(|(complete, text)| (!complete).then_some(text))
        .collect()
}

pub(super) fn rows(
    data: &FullLogoData,
    columns: u16,
    budget: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    if columns == 0 || budget == 0 {
        return Vec::new();
    }
    let width = usize::from(columns);
    let primary = theme
        .style("text")
        .unwrap_or_default()
        .add_modifier(Modifier::BOLD);
    let text = theme.style("text").unwrap_or_default();
    let dim = theme.style("inactive").unwrap_or_default();
    let accent = theme.style("suggestion").unwrap_or_default();
    let clean = |s: &str| super::clean_multiline_text(s).replace(['\n', '\t'], " ");
    let model = clean(&data.model);
    let billing = clean(&data.billing);
    let session = super::identity::model_and_source(&model, &billing);
    let cwd = clean(&data.cwd);
    let agent = data.agent.as_deref().map(clean);
    let git = data
        .git_branch
        .as_deref()
        .map(|branch| main_header::git_badge(branch, data.git_modified_count));
    let [title, model_row, project_row] = main_header::rows_with(
        &clean(&data.version),
        &session,
        &cwd,
        agent.as_deref(),
        git.as_deref(),
        columns,
    );
    let mut lines = Vec::with_capacity(budget.min(4));
    if budget <= 2 {
        if budget == 1 {
            let leaf = cwd
                .trim_end_matches(['/', '\\'])
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or("");
            let combined = format!("{} · {leaf}", model.trim());
            if !leaf.is_empty() && Span::raw(&combined).width() <= width {
                return vec![Line::from(vec![
                    Span::styled(model.trim().to_owned(), primary),
                    Span::styled(" · ", dim),
                    Span::styled(leaf.to_owned(), text),
                ])];
            }
        }
        lines.push(Line::styled(model_row, primary));
        if budget == 2 {
            lines.push(Line::styled(project_row, text));
        }
        return lines;
    }
    let mut heading = Line::from(Span::styled(
        title,
        theme
            .style("claude")
            .unwrap_or_default()
            .add_modifier(Modifier::BOLD),
    ));
    if !data.welcome.is_empty() {
        let greeting = format!(" · {}", clean(data.welcome.trim()));
        if heading.width() + Span::raw(&greeting).width() <= width {
            heading.spans.push(Span::styled(greeting, dim));
        }
    }
    lines.push(heading);
    if is_horizontal(columns)
        && let Some(left) = main_header::model_column(&session, width)
    {
        let gap = "    ";
        let project = main_header::project_line(
            &cwd,
            agent.as_deref(),
            git.as_deref(),
            width - left - gap.len(),
        );
        lines.push(Line::from(vec![
            Span::styled("Model", dim),
            Span::raw(" ".repeat(left - 5 + gap.len())),
            Span::styled("Project", dim),
        ]));
        let mut values = vec![Span::styled(model.trim().to_owned(), primary)];
        if !billing.trim().is_empty() && !model.trim().is_empty() {
            values.push(Span::styled(" · ", dim));
        }
        values.push(Span::styled(billing.trim().to_owned(), text));
        values.push(Span::raw(
            " ".repeat(left - Span::raw(&session).width() + gap.len()),
        ));
        values.push(Span::styled(project, text));
        lines.push(Line::from(values));
    } else {
        lines.push(Line::styled(model_row, primary));
        lines.push(Line::styled(project_row, text));
    }
    if budget >= 4 && columns >= 20 {
        let tip = data.tips.iter().map(|s| s.trim()).find(|s| !s.is_empty());
        let recent = data.recent.iter().map(|s| s.trim()).find(|s| !s.is_empty());
        let (label, value) = match (tip, recent) {
            (Some(tip), _) => ("Getting started", clean(tip)),
            (None, Some(recent)) => ("Recent activity", clean(recent)),
            _ => ("Start", "Type a question".to_owned()),
        };
        let mut action = if Span::raw(label).width() + 3 + Span::raw(&value).width() <= width {
            Line::from(vec![
                Span::styled(label, accent),
                Span::styled(" · ", dim),
                Span::styled(value, text),
            ])
        } else {
            Line::from(Span::styled(truncate_to_width(&value, width), text))
        };
        if tip.is_none()
            && recent.is_none()
            && let Some(key) = &data.submit_key
        {
            let hint = format!(" · {} to send", clean(key));
            if action.width() + Span::raw(&hint).width() <= width {
                action.spans.push(Span::styled(hint, dim));
            }
        }
        lines.push(action);
    }
    lines
}


























































































































 
