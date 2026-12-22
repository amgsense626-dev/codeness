//! Interactive `/context` renderer.
//!
//! Legacy has two `/context` commands: the non-interactive Markdown table
//! (`context-noninteractive.ts`) used by `-p`, and the TUI visualization
//! (`ContextVisualization.tsx`) used by the REPL. The Rust data model in
//! [`crate::context_breakdown`] already computes both the per-category totals
//! and `grid_rows`; this module is the missing TUI half.

use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};

use crate::context_breakdown::{
    ContextCategory, ContextData, FREE_SPACE_CATEGORY_NAME, GridSquare, RESERVED_CATEGORY_NAME,
};
use crate::tty::theme::Theme;
use crate::tty::ui;

/// Render `/context` as the colored grid + legend + detail blocks.
pub fn render(data: &ContextData, width: u16, theme: &Theme) -> ui::Rendered {
    rendered(panel_lines(data, width, theme), width)
}

/// One-shot ANSI text form for the interactive `/context` command.
///
/// `main.rs` prints this into the REPL transcript; the non-interactive
/// Markdown table remains the `-p` path.
pub fn render_ansi(data: &ContextData, width: u16, theme: &Theme) -> String {
    let inner_width = width.saturating_sub(5).max(1);
    let rendered = render(data, inner_width, theme);
    let rows = ui::lines(&rendered.buffer);
    let mut out = String::new();
    for (index, row) in rows.iter().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        out.push_str(if index == 0 { "  ⎿  " } else { "     " });
        out.push_str(row);
    }
    out
}

fn rendered(lines: Vec<Line<'static>>, width: u16) -> ui::Rendered {
    let height = lines.len().max(1) as u16;
    let area = Rect::new(0, 0, width.max(1), height);
    let mut buffer = Buffer::empty(area);
    Paragraph::new(lines).render(area, &mut buffer);
    ui::Rendered::new(buffer, None)
}

fn panel_lines(data: &ContextData, width: u16, theme: &Theme) -> Vec<Line<'static>> {
    let width = usize::from(width.max(1));
    let dim = dim_style(theme);
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let mut lines = vec![Line::from(Span::styled("Context Usage".to_owned(), bold))];

    let grid_cols = data.grid_rows.iter().map(Vec::len).max().unwrap_or(0);
    let grid_cells = grid_cols.saturating_mul(2);
    let legend = legend_lines(data, width, theme);
    let legend_width = legend.iter().map(|line| line.width()).max().unwrap_or(0);
    let side_by_side = grid_cells > 0 && width >= grid_cells + 2 + legend_width && legend_width > 0;

    if data.grid_rows.is_empty() {
        lines.push(Line::default());
        lines.extend(legend);
    } else if side_by_side {
        // codeness's Ink grid occupies one row per square row plus one blank row
        // between rows. The legend is a separate column starting at the same
        // top row, so its lines overlay the grid block row-for-row.
        let grid_block = data.grid_rows.len().saturating_mul(2);
        let rows = grid_block.max(legend.len());
        for index in 0..rows {
            let mut spans = if index % 2 == 0 {
                data.grid_rows
                    .get(index / 2)
                    .map(|row| grid_spans(row, theme))
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            let used: usize = spans.iter().map(|span| span.width()).sum();
            if used < grid_cells {
                spans.push(Span::raw(" ".repeat(grid_cells - used)));
            }
            if let Some(line) = legend.get(index) {
                spans.push(Span::raw("  "));
                spans.extend(line.spans.clone());
            }
            lines.push(Line::from(spans));
        }
    } else {
        for row in &data.grid_rows {
            lines.push(Line::from(grid_spans(row, theme)));
            lines.push(Line::default());
        }
        lines.extend(legend);
    }
    let mut first_detail = true;
    let leading_blank = data.grid_rows.is_empty();

    if !data.mcp_tools.is_empty() {
        let deferred = data
            .categories
            .iter()
            .any(|category| category.is_deferred && category.name.contains("MCP"));
        if first_detail && leading_blank {
            lines.push(Line::default());
        }
        first_detail = false;
        lines.push(Line::from(vec![
            Span::styled("MCP tools".to_owned(), bold),
            Span::styled(
                format!(
                    " · /mcp{}",
                    if deferred { " (loaded on-demand)" } else { "" }
                ),
                dim,
            ),
        ]));
        let loaded: Vec<_> = data
            .mcp_tools
            .iter()
            .filter(|tool| tool.is_loaded)
            .collect();
        let available: Vec<_> = data
            .mcp_tools
            .iter()
            .filter(|tool| !tool.is_loaded)
            .collect();
        if deferred {
            if !loaded.is_empty() {
                lines.push(Line::default());
                lines.push(Line::from(Span::styled("Loaded".to_owned(), dim)));
                for tool in loaded {
                    lines.push(detail_row(
                        &tool.name,
                        Some(tool.tokens.max(0) as u64),
                        width,
                        theme,
                    ));
                }
            }
            if !available.is_empty() {
                lines.push(Line::default());
                lines.push(Line::from(Span::styled("Available".to_owned(), dim)));
                for tool in available {
                    lines.push(detail_row(&tool.name, None, width, theme));
                }
            }
        } else {
            for tool in &data.mcp_tools {
                lines.push(detail_row(
                    &tool.name,
                    Some(tool.tokens.max(0) as u64),
                    width,
                    theme,
                ));
            }
        }
        lines.push(Line::default());
    }

    if data.user_type_ant {
        if let Some(tools) = &data.system_tools {
            if !tools.is_empty() {
                if first_detail && leading_blank {
                    lines.push(Line::default());
                }
                first_detail = false;
                lines.push(Line::from(Span::styled(
                    "[ANT-ONLY] System tools".to_owned(),
                    bold,
                )));
                for tool in tools {
                    lines.push(detail_row(
                        &tool.name,
                        Some(tool.tokens as u64),
                        width,
                        theme,
                    ));
                }
                lines.push(Line::default());
            }
        }
    }

    if !data.memory_files.is_empty() {
        if first_detail && leading_blank {
            lines.push(Line::default());
        }
        first_detail = false;
        lines.push(Line::from(vec![
            Span::styled("Memory files".to_owned(), bold),
            Span::styled(" · /memory".to_owned(), dim),
        ]));
        let cwd = std::env::current_dir().unwrap_or_default();
        for file in &data.memory_files {
            let display = display_memory_path(&file.path, &cwd);
            lines.push(Line::from(Span::styled(
                truncate(
                    &format!("└ {display}: {} tokens", format_tokens(file.tokens)),
                    width,
                ),
                dim,
            )));
        }
        lines.push(Line::default());
    }

    if !data.agents.is_empty() {
        if first_detail && leading_blank {
            lines.push(Line::default());
        }
        first_detail = false;
        lines.push(Line::from(vec![
            Span::styled("Custom agents".to_owned(), bold),
            Span::styled(" · /agents".to_owned(), dim),
        ]));
        for (source, indices) in grouped_indices(
            &data.agents,
            |agent| agent.source.as_str(),
            |agent| agent.tokens,
        ) {
            // `_temp22` gives every source group `marginTop={1}`, so the
            // group label sits one blank line below the section header.
            lines.push(Line::default());
            lines.push(Line::from(Span::styled(source, dim)));
            for index in indices {
                let agent = &data.agents[index];
                lines.push(detail_row(
                    &agent.agent_type,
                    Some(agent.tokens as u64),
                    width,
                    theme,
                ));
            }
        }
        lines.push(Line::default());
    }

    if let Some(skills) = &data.skills {
        if skills.tokens > 0 {
            if first_detail && leading_blank {
                lines.push(Line::default());
            }
            #[allow(unused_assignments)]
            {
                first_detail = false;
            }
            lines.push(Line::from(vec![
                Span::styled("Skills".to_owned(), bold),
                Span::styled(" · /skills".to_owned(), dim),
            ]));
            let rows: Vec<_> = skills
                .skill_frontmatter
                .iter()
                .filter(|skill| {
                    let source = skill.source.trim();
                    !source.is_empty()
                        && !source.eq_ignore_ascii_case("undefined")
                        && !source.eq_ignore_ascii_case("built-in")
                })
                .collect();
            for (source, indices) in
                grouped_indices(&rows, |skill| skill.source.as_str(), |skill| skill.tokens)
            {
                // `_temp25`'s `marginTop={1}` puts a blank line between the
                // `Skills · /skills` header and the first source group.
                lines.push(Line::default());
                lines.push(Line::from(Span::styled(source, dim)));
                for index in indices {
                    let skill = rows[index];
                    lines.push(detail_row(
                        &skill.name,
                        Some(skill.tokens as u64),
                        width,
                        theme,
                    ));
                }
            }
            lines.push(Line::default());
        }
    }

    lines
}

fn grid_spans(row: &[GridSquare], theme: &Theme) -> Vec<Span<'static>> {
    let mut spans = Vec::with_capacity(row.len());
    for square in row {
        if square.category_name == FREE_SPACE_CATEGORY_NAME {
            spans.push(Span::styled("⛶ ".to_owned(), dim_style(theme)));
        } else if square.category_name == RESERVED_CATEGORY_NAME {
            spans.push(Span::styled(
                "⛝ ".to_owned(),
                category_style(theme, &square.color),
            ));
        } else {
            let symbol = if square.square_fullness >= 0.7 {
                "⛁ "
            } else {
                "⛀ "
            };
            spans.push(Span::styled(
                symbol.to_owned(),
                category_style(theme, &square.color),
            ));
        }
    }
    spans
}

const SOURCE_ORDER: [&str; 5] = ["Project", "User", "Managed", "Plugin", "Built-in"];

fn grouped_indices<T>(
    items: &[T],
    source: impl for<'a> Fn(&'a T) -> &'a str,
    tokens: impl Fn(&T) -> i64,
) -> Vec<(String, Vec<usize>)> {
    let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let name = source(item).to_owned();
        match groups.iter_mut().find(|(existing, _)| *existing == name) {
            Some((_, indices)) => indices.push(index),
            None => groups.push((name, vec![index])),
        }
    }
    groups.sort_by_key(|(name, _)| {
        SOURCE_ORDER
            .iter()
            .position(|source| *source == name.as_str())
            .unwrap_or(SOURCE_ORDER.len())
    });
    for (_, indices) in &mut groups {
        indices.sort_by_key(|index| std::cmp::Reverse(tokens(&items[*index])));
    }
    groups
}

fn detail_row(name: &str, tokens: Option<u64>, width: usize, theme: &Theme) -> Line<'static> {
    let text = match tokens {
        Some(tokens) => format!("└ {name}: {} tokens", format_tokens(tokens as i64)),
        None => format!("└ {name}"),
    };
    Line::from(Span::styled(truncate(&text, width), dim_style(theme)))
}

/// `getDisplayPath`'s relative half, preserving the on-disk case.
///
/// `attachments::display_path` lowercases Windows components, which turns
/// `CLAUDE.md` into `claude.md`; the context block prints the user's actual
/// filename, so compare components case-insensitively but keep the original
/// spelling.
fn display_memory_path(path: &str, cwd: &std::path::Path) -> String {
    let path = std::path::Path::new(path);
    if path.is_relative() {
        return path.to_string_lossy().into_owned();
    }
    let cwd_parts: Vec<String> = cwd
        .components()
        .map(|component| component.as_os_str().to_string_lossy().to_ascii_lowercase())
        .collect();
    let path_parts: Vec<_> = path.components().collect();
    if path_parts.len() >= cwd_parts.len()
        && path_parts
            .iter()
            .zip(&cwd_parts)
            .all(|(component, expected)| {
                component.as_os_str().to_string_lossy().to_ascii_lowercase() == *expected
            })
    {
        let relative: Vec<String> = path_parts[cwd_parts.len()..]
            .iter()
            .map(|component| component.as_os_str().to_string_lossy().into_owned())
            .collect();
        if relative.is_empty() {
            return ".".to_owned();
        }
        return relative.join(&std::path::MAIN_SEPARATOR.to_string());
    }
    let shared = path_parts
        .iter()
        .zip(&cwd_parts)
        .take_while(|(component, expected)| {
            component.as_os_str().to_string_lossy().to_ascii_lowercase() == **expected
        })
        .count();
    if shared >= 2 && path_parts.len() >= shared {
        let mut relative: Vec<String> =
            std::iter::repeat_n("..".to_owned(), cwd_parts.len().saturating_sub(shared)).collect();
        relative.extend(
            path_parts[shared..]
                .iter()
                .map(|component| component.as_os_str().to_string_lossy().into_owned()),
        );
        if !relative.is_empty() {
            return relative.join(&std::path::MAIN_SEPARATOR.to_string());
        }
    }
    crate::attachments::display_path(cwd, path, cfg!(windows))
}

fn legend_lines(data: &ContextData, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let dim = dim_style(theme);
    let mut lines = vec![
        Line::from(Span::styled(
            truncate(
                &format!(
                    "{} · {}",
                    data.model,
                    data.raw_max_tokens.map_or_else(
                        || format!(
                            "{} estimated tokens · capacity unknown",
                            format_tokens(data.total_tokens)
                        ),
                        |capacity| format!(
                            "{}/{} tokens ({}%)",
                            format_tokens(data.total_tokens),
                            format_tokens(capacity),
                            data.percentage
                        ),
                    )
                ),
                width,
            ),
            dim,
        )),
        Line::default(),
        Line::from(Span::styled(
            "Estimated usage by category".to_owned(),
            dim.add_modifier(Modifier::ITALIC),
        )),
    ];
    let raw_max = data.raw_max_tokens.unwrap_or(1).max(1);
    for category in data.categories.iter().filter(|category| {
        data.raw_max_tokens.is_some() && {
            category.tokens > 0
                && category.name != FREE_SPACE_CATEGORY_NAME
                && category.name != RESERVED_CATEGORY_NAME
                && !category.is_deferred
        }
    }) {
        lines.push(legend_line(category, raw_max, width, theme));
    }
    if let Some(free) = data.categories.iter().find(|category| {
        data.raw_max_tokens.is_some()
            && category.name == FREE_SPACE_CATEGORY_NAME
            && category.tokens > 0
    }) {
        lines.push(Line::from(vec![
            Span::styled("⛶".to_owned(), dim),
            Span::styled(
                truncate(
                    &format!(
                        " Free space: {} ({:.1}%)",
                        format_tokens(free.tokens),
                        free.tokens as f64 / raw_max as f64 * 100.0
                    ),
                    width.saturating_sub(1),
                ),
                Style::default(),
            ),
        ]));
    }
    if let Some(reserved) = data.categories.iter().find(|category| {
        data.raw_max_tokens.is_some()
            && category.name == RESERVED_CATEGORY_NAME
            && category.tokens > 0
    }) {
        lines.push(Line::from(vec![
            Span::styled("⛝".to_owned(), category_style(theme, &reserved.color)),
            Span::styled(
                truncate(
                    &format!(
                        " {}: {} tokens ({:.1}%)",
                        reserved.name,
                        format_tokens(reserved.tokens),
                        reserved.tokens as f64 / raw_max as f64 * 100.0
                    ),
                    width.saturating_sub(1),
                ),
                dim,
            ),
        ]));
    }
    lines
}

fn legend_line(
    category: &ContextCategory,
    raw_max: i64,
    width: usize,
    theme: &Theme,
) -> Line<'static> {
    let symbol = if category.is_deferred { " " } else { "⛁" };
    let percent = if category.is_deferred {
        "N/A".to_owned()
    } else {
        format!("{:.1}%", category.tokens as f64 / raw_max as f64 * 100.0)
    };
    // The category name can be a multi-column or multi-byte label, so measure
    // it as terminal cells instead of bytes. `name.len()` gave a CJK category
    // three times the room it painted in, pushing the row past the panel.
    let reserved = Span::raw(category.name.as_str()).width() + 3;
    Line::from(vec![
        Span::styled(symbol.to_owned(), category_style(theme, &category.color)),
        Span::raw(" ".to_owned()),
        Span::styled(format!("{}:", category.name), Style::default()),
        Span::styled(
            truncate(
                &format!(" {} tokens ({})", format_tokens(category.tokens), percent),
                width.saturating_sub(reserved),
            ),
            dim_style(theme),
        ),
    ])
}

fn category_style(theme: &Theme, token: &str) -> Style {
    theme
        .style(token)
        .unwrap_or_else(|| Style::default().fg(Color::Reset))
}

fn dim_style(theme: &Theme) -> Style {
    theme.style("inactive").unwrap_or_default()
}

fn truncate(text: &str, width: usize) -> String {
    crate::tty::truncate_to_width(text, width.max(1))
}

fn format_tokens(tokens: i64) -> String {
    let value = tokens.max(0) as f64;
    if value >= 1_000_000.0 {
        let scaled = value / 1_000_000.0;
        if (scaled - scaled.round()).abs() < f64::EPSILON {
            format!("{scaled:.0}M")
        } else {
            format!("{scaled:.1}M")
        }
    } else if value >= 1_000.0 {
        let scaled = value / 1_000.0;
        if (scaled - scaled.round()).abs() < f64::EPSILON {
            format!("{scaled:.0}k")
        } else {
            format!("{scaled:.1}k")
        }
    } else {
        format!("{}", tokens.max(0))
    }
}

#[cfg(test)]
mod responsive_layout_tests {
    use super::*;
    use crate::context_breakdown::MessageBreakdown;

    const CATEGORY_NAME: &str = "界面类别说明";

    fn data() -> ContextData {
        ContextData {
            categories: vec![ContextCategory {
                name: CATEGORY_NAME.to_owned(),
                tokens: 50_000,
                color: "prompt".to_owned(),
                is_deferred: false,
            }],
            total_tokens: 50_000,
            max_tokens: Some(100_000),
            raw_max_tokens: Some(100_000),
            percentage: 50,
            grid_rows: vec![vec![
                GridSquare {
                    color: "prompt".to_owned(),
                    is_filled: true,
                    category_name: CATEGORY_NAME.to_owned(),
                    tokens: 25_000,
                    percentage: 25,
                    square_fullness: 1.0,
                },
                GridSquare {
                    color: "prompt".to_owned(),
                    is_filled: true,
                    category_name: CATEGORY_NAME.to_owned(),
                    tokens: 25_000,
                    percentage: 25,
                    square_fullness: 1.0,
                },
            ]],
            model: "context-layout-model".to_owned(),
            memory_files: Vec::new(),
            mcp_tools: Vec::new(),
            deferred_builtin_tools: None,
            system_tools: None,
            system_prompt_sections: None,
            agents: Vec::new(),
            slash_commands: None,
            skills: None,
            auto_compact_threshold: None,
            is_auto_compact_enabled: false,
            message_breakdown: MessageBreakdown::default(),
            api_usage: None,
            user_type_ant: false,
        }
    }

    #[test]
    fn grid_and_legend_switch_at_the_exact_cell_width_threshold() {
        let data = data();
        let theme = Theme::default();
        let untruncated_legend_width = legend_lines(&data, 512, &theme)
            .iter()
            .map(Line::width)
            .max()
            .unwrap_or(0);
        let threshold = u16::try_from(2 * 2 + 2 + untruncated_legend_width)
            .expect("synthetic legend fits a test terminal");
        let side_by_side_at = |width: u16| {
            let lines = panel_lines(&data, width, &theme);
            let grid_line = lines
                .iter()
                .position(|line| line.to_string().contains("⛁"))
                .expect("synthetic grid row");
            let model_line = lines
                .iter()
                .position(|line| line.to_string().contains("context-layout-model"))
                .expect("model legend row");
            grid_line == model_line
        };
        assert!(side_by_side_at(threshold));
        assert!(!side_by_side_at(threshold - 1));

        for (width, expect_side_by_side) in [
            (threshold - 1, false),
            (threshold, true),
            (threshold + 1, true),
        ] {
            let lines = panel_lines(&data, width, &theme);
            assert!(
                lines.iter().all(|line| line.width() <= usize::from(width)),
                "panel row exceeded {width} cells: {lines:?}"
            );
            let grid_line = lines
                .iter()
                .position(|line| line.to_string().contains("⛁"))
                .expect("synthetic grid row");
            let category_line = lines
                .iter()
                .position(|line| line.to_string().contains(CATEGORY_NAME))
                .expect("CJK category legend row");
            assert_eq!(
                grid_line
                    == lines
                        .iter()
                        .position(|line| line.to_string().contains("context-layout-model"))
                        .expect("model legend row"),
                expect_side_by_side,
                "unexpected responsive layout at width {width}: {lines:?}"
            );
            assert!(lines[category_line].width() <= usize::from(width));
        }
    }
}
