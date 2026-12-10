use std::path::Path;

use anyhow::{Context, Result, bail};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};

use super::{OverlayKey, picker_frame, picker_styles, ui};
use crate::{
    attachments::PatchHunk,
    git_diff::{self, GitDiffStats, MAX_FILES, MAX_FILES_FOR_DETAILS},
};

const MAX_VISIBLE_FILES: usize = 5;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffFile {
    pub path: String,
    pub added: i64,
    pub removed: i64,
    pub binary: bool,
    pub untracked: bool,
    pub large: bool,
    pub truncated: bool,
}

#[derive(Clone, Debug)]
pub struct DiffData {
    pub stats: GitDiffStats,
    pub files: Vec<DiffFile>,
    pub hunks: Vec<(String, Vec<PatchHunk>)>,
}

impl DiffData {
    pub fn load(cwd: &Path) -> Result<Self> {
        // `useDiffData` treats a failed probe as an empty result, which lets
        // `DiffDialog` render its ordinary "Working tree is clean" state. The
        // port used to propagate the git error, so `/diff` outside a checkout
        // printed one stray stderr line and never mounted the dialog.
        let Ok(inside) = git(cwd, &["rev-parse", "--is-inside-work-tree"]) else {
            return Ok(Self::empty());
        };
        if inside.trim() != "true" {
            return Ok(Self::empty());
        }
        let git_dir = git(cwd, &["rev-parse", "--git-dir"])?;
        let git_dir = cwd.join(git_dir.trim());
        if [
            "MERGE_HEAD",
            "REBASE_HEAD",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
        ]
        .iter()
        .any(|name| git_dir.join(name).exists())
        {
            return Ok(Self {
                stats: GitDiffStats::default(),
                files: Vec::new(),
                hunks: Vec::new(),
            });
        }
        if let Some(stats) = git(cwd, &["--no-optional-locks", "diff", "HEAD", "--shortstat"])
            .ok()
            .and_then(|text| git_diff::parse_shortstat(&text))
            && stats.files_count > MAX_FILES_FOR_DETAILS
        {
            return Ok(Self {
                stats,
                files: Vec::new(),
                hunks: Vec::new(),
            });
        }

        let numstat = git(cwd, &["--no-optional-locks", "diff", "HEAD", "--numstat"])?;
        let mut parsed = git_diff::parse_git_numstat(&numstat);
        let remaining = MAX_FILES.saturating_sub(parsed.per_file_stats.len());
        if remaining > 0
            && let Ok(untracked) = git(
                cwd,
                &[
                    "--no-optional-locks",
                    "ls-files",
                    "--others",
                    "--exclude-standard",
                ],
            )
        {
            for path in untracked
                .lines()
                .filter(|line| !line.is_empty())
                .take(remaining)
            {
                parsed.stats.files_count += 1;
                parsed.per_file_stats.insert(
                    path,
                    git_diff::PerFileStats {
                        added: 0,
                        removed: 0,
                        is_binary: false,
                        is_untracked: Some(true),
                    },
                );
            }
        }
        let raw = git(
            cwd,
            &[
                "--no-optional-locks",
                "diff",
                "--no-ext-diff",
                "--no-color",
                "HEAD",
                "--",
            ],
        )?;
        let parsed_hunks = git_diff::parse_git_diff(&raw);
        let hunks = parsed_hunks
            .iter()
            .map(|(path, rows)| (path.to_owned(), rows.clone()))
            .collect::<Vec<_>>();
        let mut files = parsed
            .per_file_stats
            .iter()
            .map(|(path, stats)| {
                let untracked = stats.is_untracked.unwrap_or(false);
                let file_hunks = parsed_hunks.get(path);
                DiffFile {
                    path: path.to_owned(),
                    added: stats.added,
                    removed: stats.removed,
                    binary: stats.is_binary,
                    untracked,
                    large: !stats.is_binary && !untracked && file_hunks.is_none(),
                    truncated: !stats.is_binary
                        && file_hunks.is_some()
                        && stats.added + stats.removed > git_diff::MAX_LINES_PER_FILE as i64,
                }
            })
            .collect::<Vec<_>>();
        files.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(Self {
            stats: parsed.stats,
            files,
            hunks,
        })
    }

    fn empty() -> Self {
        Self {
            stats: GitDiffStats::default(),
            files: Vec::new(),
            hunks: Vec::new(),
        }
    }

    fn hunks(&self, path: &str) -> &[PatchHunk] {
        self.hunks
            .iter()
            .find(|(candidate, _)| candidate == path)
            .map(|(_, hunks)| hunks.as_slice())
            .unwrap_or(&[])
    }
}

fn git(cwd: &Path, args: &[&str]) -> Result<String> {
    let output = std::process::Command::new("git")
        .current_dir(cwd)
        .args(args)
        .env("GIT_PAGER", "cat")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .context("git diff unavailable: could not execute git")?;
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr);
        bail!("git command failed ({}): {}", output.status, error.trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn truncate_start_to_width(text: &str, max_width: usize) -> String {
    if Span::raw(text).width() <= max_width {
        return text.to_owned();
    }
    if max_width <= 1 {
        return "\u{2026}".to_owned();
    }
    // Per grapheme cluster: scalars would split a ZWJ/VS emoji in the kept
    // tail, leaving a dangling joiner and a run measured wider than the
    // budget (the row then clips at the pane edge instead of ending on `…`).
    let span = Span::raw(text);
    let glyphs: Vec<_> = span.styled_graphemes(Style::default()).collect();
    let mut kept: Vec<&str> = Vec::new();
    let mut width = 0;
    for glyph in glyphs.iter().rev() {
        let glyph_width = Span::raw(glyph.symbol).width();
        if width + glyph_width > max_width - 1 {
            break;
        }
        kept.push(glyph.symbol);
        width += glyph_width;
    }
    let tail: String = kept.into_iter().rev().collect();
    format!("\u{2026}{tail}")
}

fn file_stats(
    file: &DiffFile,
    selected: bool,
    subtle: Style,
    theme: &crate::tty::theme::Theme,
) -> Vec<Span<'static>> {
    let note = if selected {
        Style::default().add_modifier(Modifier::ITALIC)
    } else {
        subtle.add_modifier(Modifier::ITALIC)
    };
    if file.untracked {
        return vec![Span::styled("untracked", note)];
    }
    if file.binary {
        return vec![Span::styled("Binary file", note)];
    }
    if file.large {
        return vec![Span::styled("Large file modified", note)];
    }
    let mut spans = Vec::new();
    if file.added > 0 {
        let style = theme.style("diffAddedWord").unwrap_or_default();
        spans.push(Span::styled(
            format!("+{}", file.added),
            if selected {
                style.add_modifier(Modifier::BOLD)
            } else {
                style
            },
        ));
    }
    if file.added > 0 && file.removed > 0 {
        spans.push(Span::raw(" "));
    }
    if file.removed > 0 {
        let style = theme.style("diffRemovedWord").unwrap_or_default();
        spans.push(Span::styled(
            format!("-{}", file.removed),
            if selected {
                style.add_modifier(Modifier::BOLD)
            } else {
                style
            },
        ));
    }
    if file.truncated {
        spans.push(Span::styled(
            " (truncated)",
            if selected { Style::default() } else { subtle },
        ));
    }
    spans
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum View {
    List,
    Detail,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffDialogOutcome {
    Redraw,
    Close,
}

#[derive(Clone, Debug)]
pub struct DiffDialogState {
    data: DiffData,
    view: View,
    focus: usize,
}

impl DiffDialogState {
    pub fn new(data: DiffData) -> Self {
        Self {
            data,
            view: View::List,
            focus: 0,
        }
    }

    pub fn apply(&mut self, key: OverlayKey) -> DiffDialogOutcome {
        match key {
            OverlayKey::Cancel | OverlayKey::Left if self.view == View::Detail => {
                self.view = View::List;
            }
            OverlayKey::Cancel => return DiffDialogOutcome::Close,
            OverlayKey::Up if self.view == View::List => {
                self.focus = self.focus.saturating_sub(1);
            }
            OverlayKey::Down if self.view == View::List => {
                self.focus = self
                    .focus
                    .saturating_add(1)
                    .min(self.data.files.len().saturating_sub(1));
            }
            OverlayKey::Submit if self.view == View::List && !self.data.files.is_empty() => {
                self.view = View::Detail;
            }
            _ => {}
        }
        DiffDialogOutcome::Redraw
    }

    pub fn render(&self, width: u16, theme: &crate::tty::theme::Theme) -> ui::Rendered {
        let (subtle, highlight, selected) = picker_styles(theme);
        let stats = &self.data.stats;
        let mut lines = vec![Line::from(vec![
            Span::styled(
                "Uncommitted changes",
                highlight.add_modifier(Modifier::BOLD),
            ),
            Span::styled(" (git diff HEAD)", subtle),
        ])];
        // `DiffDialog.tsx` leaves `subtitle` undefined when the stats object is
        // absent. The clean, non-git state therefore has no `0 files changed`
        // row at all (the old port always printed it).
        if stats.files_count > 0 || stats.lines_added > 0 || stats.lines_removed > 0 {
            let mut spans = vec![Span::styled(
                format!(
                    "{} {} changed",
                    stats.files_count,
                    if stats.files_count == 1 {
                        "file"
                    } else {
                        "files"
                    }
                ),
                subtle,
            )];
            if stats.lines_added > 0 {
                spans.push(Span::styled(
                    format!(" +{}", stats.lines_added),
                    theme.style("diffAddedWord").unwrap_or_default(),
                ));
            }
            if stats.lines_removed > 0 {
                spans.push(Span::styled(
                    format!(" -{}", stats.lines_removed),
                    theme.style("diffRemovedWord").unwrap_or_default(),
                ));
            }
            lines.push(Line::from(spans));
        }
        // Dialog's `gap={1}` plus the content's `marginTop={1}`.
        lines.push(Line::default());
        lines.push(Line::default());
        if self.data.files.is_empty() {
            let message = if stats.files_count > 0 {
                "Too many files to display details"
            } else {
                "Working tree is clean"
            };
            lines.push(Line::from(Span::styled(message, subtle)));
        } else if self.view == View::List {
            let content_width = usize::from(width.saturating_sub(4));
            // The path column keeps the legacy proportion when there is room for
            // it, and yields to the `+n -n` column when there is not.
            let max_path_width = usize::from(width).saturating_sub(16 + 3 + 4).max(20);
            let needs_pagination = self.data.files.len() > MAX_VISIBLE_FILES;
            let start = self
                .focus
                .saturating_sub(2)
                .min(self.data.files.len().saturating_sub(MAX_VISIBLE_FILES));
            let end = (start + MAX_VISIBLE_FILES).min(self.data.files.len());
            if needs_pagination {
                lines.push(Line::from(Span::styled(
                    if start > 0 {
                        format!(
                            " ↑ {start} more {}",
                            if start == 1 { "file" } else { "files" }
                        )
                    } else {
                        " ".to_owned()
                    },
                    subtle,
                )));
            }
            for (index, file) in self.data.files[start..end].iter().enumerate() {
                let index = start + index;
                let focused = index == self.focus;
                let stats = file_stats(file, focused, subtle, theme);
                let stats_width = stats.iter().map(Span::width).sum::<usize>();
                // Legacy's row is a flex row: the stats column keeps its width and
                // the path yields. The old `.max(20)` floor let the path keep
                // twenty cells plus the marker and the stats, so at 24–40 columns
                // the row was wider than the pane and `dialog_frame` wrapped it
                // onto an extra row — the stats dropped to a line of their own and
                // the list body lost a row. Cap the path by what is actually left
                // after the marker and the stats.
                let marker_width = 2; // "❯ " / "  "
                let path_room = max_path_width.min(
                    content_width
                        .saturating_sub(marker_width + stats_width)
                        .max(4),
                );
                let display_path = truncate_start_to_width(&file.path, path_room);
                let path = Span::styled(
                    format!("{} {}", if focused { "❯" } else { " " }, display_path),
                    if focused {
                        selected.add_modifier(Modifier::BOLD | Modifier::REVERSED)
                    } else {
                        Style::default()
                    },
                );
                let path_width = path.width();
                let spacer = content_width.saturating_sub(path_width + stats_width);
                let mut spans = vec![path, Span::raw(" ".repeat(spacer))];
                spans.extend(stats);
                lines.push(Line::from(spans));
            }
            if needs_pagination {
                let remaining = self.data.files.len() - end;
                lines.push(Line::from(Span::styled(
                    if remaining > 0 {
                        format!(
                            " ↓ {remaining} more {}",
                            if remaining == 1 { "file" } else { "files" }
                        )
                    } else {
                        " ".to_owned()
                    },
                    subtle,
                )));
            }
        } else if let Some(file) = self.data.files.get(self.focus) {
            let content_width = usize::from(width.saturating_sub(4));
            // The header is one row: the file name gets whatever the status
            // suffixes leave, cut from its start so the basename survives. An
            // unclipped path here wrapped the header onto a second row at narrow
            // widths, which then pushed the whole diff body down a row.
            let mut suffix_width = 0;
            if file.untracked {
                suffix_width += Span::raw(" (untracked)").width();
            }
            if file.truncated {
                suffix_width += Span::raw(" (truncated)").width();
            }
            let header_room = content_width.saturating_sub(suffix_width).max(4);
            let mut header = vec![Span::styled(
                truncate_start_to_width(&file.path, header_room),
                highlight,
            )];
            if file.untracked {
                header.push(Span::styled(" (untracked)", subtle));
            }
            if file.truncated {
                header.push(Span::styled(" (truncated)", subtle));
            }
            lines.push(Line::from(header));
            lines.push(Line::from(Span::styled(
                "─".repeat(content_width.max(1)),
                subtle,
            )));
            if file.untracked {
                let note = subtle.add_modifier(Modifier::ITALIC);
                lines.push(Line::from(Span::styled("New file not yet staged.", note)));
                lines.push(Line::from(Span::styled(
                    super::truncate_to_width(
                        &format!("Run `git add {}` to see line counts.", file.path),
                        content_width.max(1),
                    ),
                    note,
                )));
            } else if file.binary {
                lines.push(Line::from(Span::styled(
                    "Binary file - cannot display diff",
                    subtle.add_modifier(Modifier::ITALIC),
                )));
            } else if file.large {
                lines.push(Line::from(Span::styled(
                    "Large file - diff exceeds 1 MB limit",
                    subtle.add_modifier(Modifier::ITALIC),
                )));
            } else {
                let hunks = self.data.hunks(&file.path);
                if hunks.is_empty() {
                    lines.push(Line::from(Span::styled("No diff content", subtle)));
                } else {
                    // Styled at the ratatui layer: added/removed rows carry the theme's
                    // `diffAdded`/`diffRemoved` background, context rows `subtle`, and the
                    // `...` separator a dim `subtle`. No ANSI is embedded in the row text, so
                    // level 0 still prints plain bytes and copy/selection stays clean.
                    lines.extend(super::diff::render_hunks_styled(
                        hunks,
                        content_width.max(1),
                        theme,
                    ));
                }
                if file.truncated {
                    lines.push(Line::from(Span::styled(
                        super::diff::DIFF_TRUNCATED_NOTICE,
                        subtle.add_modifier(Modifier::ITALIC),
                    )));
                }
            }
        }
        lines.push(Line::default());
        let footer = if self.view == View::List {
            let full = "↑/↓ select · Enter view · Esc close";
            if Span::raw(full).width() + 2 <= usize::from(width) {
                full
            } else {
                "↑↓ · Enter · Esc"
            }
        } else {
            "← back · Esc close"
        };
        lines.push(Line::from(Span::styled(
            footer,
            subtle.add_modifier(Modifier::ITALIC),
        )));
        let indented = lines
            .into_iter()
            .map(|mut line| {
                line.spans.insert(0, Span::raw("  "));
                line
            })
            .collect();
        picker_frame(indented, width)
    }
}


















































































































































































































































 
