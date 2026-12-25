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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiffFile {
    pub path: String,
    pub source_path: Option<String>,
    pub added: i64,
    pub removed: i64,
    pub binary: bool,
    pub untracked: bool,
    pub large: bool,
    pub truncated: bool,
}

impl DiffFile {
    // Keep the exact destination for hunk lookups. A filename from `-z` can
    // contain controls (even a line break) that cannot go in a terminal row.
    fn display_path(&self) -> String {
        let label = match &self.source_path {
            Some(source) => format!("{source} => {}", self.path),
            None => self.path.clone(),
        };
        if label.contains(char::is_control) || label.contains(['\u{2028}', '\u{2029}']) {
            label.escape_debug().to_string()
        } else {
            label
        }
    }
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
        let Ok(probe) = git(
            cwd,
            &["rev-parse", "--is-inside-work-tree", "--revs-only", "HEAD"],
        ) else {
            return Ok(Self::empty());
        };
        let mut probe = probe.lines();
        if probe.next() != Some("true") {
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
            return Ok(Self::empty());
        }
        // Pin one revision for all three reads. On an unborn branch Git
        // reports no revision. Hashing empty stdin gives the repository's
        // empty tree ID (SHA-1 or SHA-256) without writing an object.
        let base = match probe.next() {
            Some(head) => head.to_owned(),
            None => git(cwd, &["hash-object", "-t", "tree", "--stdin"])?
                .trim_end()
                .to_owned(),
        };
        let shortstat = diff(cwd, &base, &["--shortstat"])?;
        let mut parsed = if let Some(stats) = git_diff::parse_shortstat(&shortstat)
            && stats.files_count > MAX_FILES_FOR_DETAILS
        {
            git_diff::NumstatResult {
                stats,
                ..Default::default()
            }
        } else {
            git_diff::parse_git_numstat(&diff(cwd, &base, &["--numstat", "-z"])?)
        };
        // Match diff's repository-relative paths even from a nested cwd.
        let untracked = git(
            cwd,
            &[
                "--no-optional-locks",
                "ls-files",
                "--others",
                "--exclude-standard",
                "--full-name",
                "-z",
                "--",
                ":/",
            ],
        )?;
        let untracked = untracked
            .split_terminator('\0')
            .filter(|path| !path.is_empty());
        parsed.stats.files_count = parsed
            .stats
            .files_count
            .saturating_add(untracked.clone().count());
        if parsed.stats.files_count > MAX_FILES_FOR_DETAILS {
            return Ok(Self {
                stats: parsed.stats,
                ..Self::empty()
            });
        }
        let raw = diff(cwd, &base, &["--src-prefix=a/", "--dst-prefix=b/"])?;
        let patch = git_diff::parse_git_diff_with_limits(&raw);
        let mut files = parsed
            .per_file_stats
            .into_entries()
            .into_iter()
            .map(|(path, stats)| DiffFile {
                large: patch.oversized.contains(&path),
                truncated: patch.truncated.contains(&path),
                path,
                source_path: stats.source_path,
                added: stats.added,
                removed: stats.removed,
                binary: stats.is_binary,
                untracked: stats.is_untracked.unwrap_or(false),
            })
            .collect::<Vec<_>>();
        // A staged deletion and an untracked working copy can share a name.
        let remaining = MAX_FILES.saturating_sub(files.len());
        files.extend(untracked.take(remaining).map(|path| DiffFile {
            path: path.to_owned(),
            untracked: true,
            ..DiffFile::default()
        }));
        files.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(Self {
            stats: parsed.stats,
            files,
            hunks: patch.hunks.into_entries(),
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

fn diff(cwd: &Path, base: &str, options: &[&str]) -> Result<String> {
    let mut args = vec![
        "--no-optional-locks",
        "diff",
        "--no-relative",
        "--no-ext-diff",
        "--no-color",
    ];
    args.extend_from_slice(options);
    args.extend([base, "--"]);
    git(cwd, &args)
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
            OverlayKey::Up if self.view == View::Detail => {
                self.focus = self.focus.saturating_sub(1);
            }
            OverlayKey::Down if self.view == View::Detail => {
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
                let display_path = truncate_start_to_width(&file.display_path(), path_room);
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
                truncate_start_to_width(&file.display_path(), header_room),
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
                let hint = if !file.path.starts_with('-')
                    && file
                        .path
                        .chars()
                        .all(|c| c.is_alphanumeric() || "-_./".contains(c))
                {
                    // ls-files --full-name returns root-relative paths even in a subdirectory.
                    format!("Run `git add -- :/{}` to see line counts.", file.path)
                } else {
                    "Stage this file to see line counts.".to_owned()
                };
                lines.push(Line::from(Span::styled(
                    super::truncate_to_width(&hint, content_width.max(1)),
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
            let full = "↑/↓ file · ← back · Esc close";
            if Span::raw(full).width() + 2 <= usize::from(width) {
                full
            } else {
                "↑↓ file · ← back · Esc"
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn dialog_with_files(count: usize) -> DiffDialogState {
        DiffDialogState::new(DiffData {
            stats: GitDiffStats {
                files_count: count,
                ..GitDiffStats::default()
            },
            files: (0..count)
                .map(|index| DiffFile {
                    path: format!("file-{index}.rs"),
                    added: 1,
                    ..DiffFile::default()
                })
                .collect(),
            hunks: Vec::new(),
        })
    }

    #[test]
    fn detail_view_arrows_navigate_files_and_clamp_at_both_ends() {
        let mut dialog = dialog_with_files(3);
        assert_eq!(dialog.apply(OverlayKey::Submit), DiffDialogOutcome::Redraw);
        assert_eq!(dialog.view, View::Detail);

        dialog.apply(OverlayKey::Down);
        assert_eq!(dialog.focus, 1);
        dialog.apply(OverlayKey::Down);
        dialog.apply(OverlayKey::Down);
        assert_eq!(dialog.focus, 2);

        dialog.apply(OverlayKey::Up);
        assert_eq!(dialog.focus, 1);
        dialog.apply(OverlayKey::Up);
        dialog.apply(OverlayKey::Up);
        assert_eq!(dialog.focus, 0);

        dialog.apply(OverlayKey::Left);
        assert_eq!(dialog.view, View::List);
        assert_eq!(dialog.focus, 0);
    }

    #[test]
    fn diff_dialog_rows_fit_narrow_unicode_widths() {
        let mut dialog = dialog_with_files(2);
        dialog.data.files[0].path = "src/界面/👩‍💻-変更.rs".to_owned();
        dialog.data.hunks = vec![(
            dialog.data.files[0].path.clone(),
            vec![PatchHunk {
                old_start: 1,
                old_lines: 1,
                new_start: 1,
                new_lines: 1,
                lines: vec!["-旧行".to_owned(), "+新しい行 👨‍👩‍👧‍👦".to_owned()],
            }],
        )];
        let theme = crate::tty::theme::Theme::default();
        for view in [View::List, View::Detail] {
            if view == View::Detail {
                dialog.apply(OverlayKey::Submit);
            }
            assert_eq!(dialog.view, view);
            for width in [12, 16, 24, 32, 35, 48] {
                let rendered = dialog.render(width, &theme);
                assert_eq!(rendered.buffer.area.width, width);
                // Wide graphemes occupy continuation cells that the terminal skips.
                let rows = ui::plain_rows(&rendered.buffer);
                for text in &rows {
                    assert!(
                        Span::raw(text.as_str()).width() <= usize::from(width),
                        "{view:?} width={width}: {text:?}"
                    );
                }
                let path = rows
                    .iter()
                    .find(|row| row.contains(".rs"))
                    .expect("file path");
                if view == View::List {
                    assert!(path.ends_with("+1"), "{rows:?}");
                }
                if width >= 24 {
                    assert!(path.contains("👩‍💻-変更.rs"), "{rows:?}");
                    if view == View::Detail {
                        assert!(rows.iter().any(|row| row.contains("新しい行")), "{rows:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn pure_rename_and_staged_deletion_keep_their_distinct_entries() -> Result<()> {
        let dir = crate::test_support::tempdir();
        let root = dir.path();
        git(root, &["init", "-q", "-b", "codex/test"])?;
        git(root, &["config", "diff.renames", "true"])?;
        fs::write(root.join("old name"), "content\n")?;
        fs::write(root.join("same"), "old\n")?;
        git(root, &["add", "--all"])?;
        // A tree is enough for diff and needs no commit or local identity.
        let tree = git(root, &["write-tree"])?;
        git(root, &["update-ref", "refs/fixture/base", tree.trim()])?;
        git(root, &["symbolic-ref", "HEAD", "refs/fixture/base"])?;
        git(root, &["mv", "--", "old name", "new name"])?;
        git(root, &["rm", "--cached", "--", "same"])?;

        let data = DiffData::load(root)?;
        assert_eq!(data.stats.files_count, 3);
        assert_eq!(data.files.len(), 3);
        assert_eq!(data.files[0].path, "new name");
        assert_eq!(data.files[0].display_path(), "old name => new name");
        assert!(!data.files[0].large);
        assert_eq!(data.files[1].removed, 1);
        assert_eq!(data.hunks("same")[0].lines, ["-old"]);
        assert!(data.files[2].untracked);
        Ok(())
    }

    #[test]
    fn nested_diff_loads_unborn_tracked_and_untracked_paths_without_collisions() -> Result<()> {
        let dir = crate::test_support::tempdir();
        let root = dir.path();
        git(root, &["init", "-q", "-b", "codex/test"])?;
        git(root, &["config", "core.quotePath", "true"])?;
        git(root, &["config", "diff.relative", "true"])?;
        assert_eq!(DiffData::load(root)?.stats.files_count, 0);

        let sub = root.join("a b");
        fs::create_dir(&sub)?;
        fs::write(root.join("中文 文件.txt"), "++added\n")?;
        fs::write(sub.join("file.txt"), "content\n")?;
        fs::write(root.join("empty.txt"), "")?;
        git(root, &["add", "--all"])?;
        fs::write(sub.join("中文 文件.txt"), "untracked\n")?;
        fs::write(root.join("other.txt"), "untracked\n")?;

        let data = DiffData::load(&sub)?;
        assert_eq!(data.stats.files_count, 5);
        assert_eq!(data.stats.lines_added, 2);
        assert_eq!(data.hunks("中文 文件.txt")[0].lines, ["+++added"]);
        assert_eq!(data.hunks("a b/file.txt")[0].lines, ["+content"]);
        assert!(data.files.iter().all(|file| !file.large && !file.truncated));
        assert_eq!(
            data.files
                .iter()
                .filter(|file| file.untracked)
                .map(|file| file.path.as_str())
                .collect::<Vec<_>>(),
            ["a b/中文 文件.txt", "other.txt"]
        );
        Ok(())
    }
}
