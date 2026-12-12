//! The `/skills` dialog, following codeness's `SkillsMenu.tsx`.
//!
//! The data and grouping come from [`crate::skills::collect_skill_panel_rows`],
//! the same core that owns the legacy admission filter, source buckets,
//! frontmatter token estimate and within-group ordering.

use std::path::{Path, PathBuf};

use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};

use super::{OverlayKey, picker_frame, picker_styles, ui};
use crate::{
    skills::{SkillPanelGroup, collect_skill_panel_rows},
    tty::theme::Theme,
};

pub const TITLE: &str = "Skills";
pub const EMPTY_MESSAGE: &str = "No skills found";
pub const EMPTY_CREATE_HINT: &str = "Create skills in .codeness/skills/ or ~/.codeness/skills/";
pub const CLOSE_HINT: &str = "Esc to close";
pub const DISMISS_MESSAGE: &str = "Skills dialog dismissed";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SkillsDialogOutcome {
    Redraw,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Select(String),
    Close,
}

#[derive(Clone, Debug, Default)]
pub struct SkillsDialogState {
    groups: Vec<SkillPanelGroup>,
    project: PathBuf,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SkillsDialogState {
    pub fn load(project: &Path, plugin_dirs: &[PathBuf]) -> Self {
        Self {
            groups: collect_skill_panel_rows(project, plugin_dirs),
            project: project.to_path_buf(),
        }
    }

    /// `SkillsMenu` is a read-only list with only Esc bound. The retained
    /// outcome enum matches the host seam, but selection keys are inert.
    pub fn apply(&mut self, key: OverlayKey) -> SkillsDialogOutcome {
        match key {
            OverlayKey::Cancel => SkillsDialogOutcome::Close,
            _ => SkillsDialogOutcome::Redraw,
        }
    }

    pub fn len(&self) -> usize {
        self.groups.iter().map(|group| group.skills.len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn selected_index(&self) -> Option<usize> {
        None
    }

    pub fn selected_name(&self) -> Option<&str> {
        None
    }

    pub fn render(&self, width: u16, theme: &Theme) -> ui::Rendered {
        let (subtle, highlight, _selected) = picker_styles(theme);
        // `picker_frame` wraps every row it is given, and a wrapped skill row is
        // indistinguishable from a second skill (the continuation carries no
        // marker of its own), while the extra row comes out of the dialog's
        // fixed budget. Clip each dynamic row to the pane instead.
        let room = usize::from(width.max(1));
        let mut lines = vec![Line::from(Span::styled(
            TITLE.to_owned(),
            highlight.add_modifier(Modifier::BOLD),
        ))];

        if self.is_empty() {
            lines.push(Line::from(Span::styled(EMPTY_MESSAGE.to_owned(), subtle)));
            lines.push(Line::default());
            lines.push(Line::from(Span::styled(
                EMPTY_CREATE_HINT.to_owned(),
                subtle,
            )));
            lines.push(Line::default());
            lines.push(Line::from(Span::styled(
                CLOSE_HINT.to_owned(),
                subtle.add_modifier(Modifier::ITALIC),
            )));
            return picker_frame(lines, width);
        }

        let total = self.len();
        lines.push(Line::from(Span::styled(
            format!("{total} {}", if total == 1 { "skill" } else { "skills" }),
            subtle,
        )));

        for group in &self.groups {
            lines.push(Line::default());
            let subtitle = self.group_subtitle(group);
            let heading = match subtitle {
                Some(subtitle) => format!("{} ({subtitle})", group.title),
                None => group.title.clone(),
            };
            lines.push(Line::from(Span::styled(
                super::truncate_to_width(&heading, room),
                Style::default().add_modifier(Modifier::BOLD | Modifier::DIM),
            )));
            for row in &group.skills {
                let mut text = row.name.clone();
                if let Some(plugin) = &row.plugin_name {
                    text.push_str(&format!(" \u{b7} {plugin}"));
                }
                text.push_str(&format!(
                    " \u{b7} ~{} description tokens",
                    format_tokens(row.description_tokens)
                ));
                lines.push(Line::from(Span::styled(
                    super::truncate_to_width(&text, room),
                    subtle,
                )));
            }
        }

        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            CLOSE_HINT.to_owned(),
            subtle.add_modifier(Modifier::ITALIC),
        )));
        picker_frame(lines, width)
    }

    fn group_subtitle(&self, group: &SkillPanelGroup) -> Option<String> {
        if group.subtitle_roots.is_empty() {
            return None;
        }
        Some(
            group
                .subtitle_roots
                .iter()
                .map(|root| display_path(&self.project, root))
                .collect::<Vec<_>>()
                .join(", "),
        )
    }
}

fn display_path(project: &Path, path: &Path) -> String {
    if let Ok(relative) = path.strip_prefix(project) {
        let text = relative.display().to_string();
        return if cfg!(windows) {
            text.replace('/', "\\")
        } else {
            text
        };
    }
    if let Some(home) = dirs::home_dir()
        && let Ok(relative) = path.strip_prefix(&home)
    {
        return format!("~/{}", relative.display());
    }
    path.display().to_string()
}

fn format_tokens(tokens: i64) -> String {
    if tokens < 1_000 {
        return tokens.to_string();
    }
    let value = tokens as f64 / 1_000.0;
    let text = if value >= 10.0 {
        format!("{value:.0}")
    } else {
        format!("{value:.1}").trim_end_matches(".0").to_owned()
    };
    format!("{text}k")
}















































































































































































 
