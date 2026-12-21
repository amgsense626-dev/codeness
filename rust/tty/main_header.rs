//! The session identity shown above the first prompt: version, model and working directory.

const MODEL_PREFIX: &str = "Model   ";
const PROJECT_PREFIX: &str = "Project ";
const LABELLED_WIDTH: u16 = 40;

pub(super) fn title(version: &str) -> String {
    if version.is_empty() {
        "CodeNess".to_owned()
    } else {
        format!("CodeNess v{version}")
    }
}

pub fn text_width(columns: u16) -> usize {
    if columns >= LABELLED_WIDTH {
        usize::from(columns) - MODEL_PREFIX.len()
    } else {
        usize::from(columns)
    }
}

/// Port of `logoV2Utils.ts`'s `truncatePath`: preserve the first and last `/`
/// components, then retain as many right-hand middle components as fit.
pub fn truncate_path(path: &str, max_length: usize) -> String {
    use ratatui::text::Span;
    if Span::raw(path).width() <= max_length {
        return path.to_owned();
    }
    if max_length < 3 {
        return super::truncate_to_width(path, max_length);
    }
    let separator = if path.contains('\\') { '\\' } else { '/' };
    let parts = path.split(['/', '\\']).collect::<Vec<_>>();
    let first = parts.first().copied().unwrap_or_default();
    let last = parts.last().copied().unwrap_or_default();
    let first_width = Span::raw(first).width();
    let last_width = Span::raw(last).width();
    if parts.len() == 1 {
        return super::truncate_to_width(path, max_length);
    }
    if first.is_empty() && last_width + 2 >= max_length {
        return format!(
            "{separator}{}",
            super::truncate_to_width(last, max_length - 1)
        );
    }
    if !first.is_empty() && last_width + 3 >= max_length {
        return format!(
            "…{separator}{}",
            super::truncate_to_width(last, max_length - 2)
        );
    }
    if parts.len() == 2 {
        let available = max_length.saturating_sub(last_width + 2);
        return format!("{}…{separator}{last}", truncate_prefix(first, available));
    }
    let mut available = max_length as isize - first_width as isize - last_width as isize - 3;
    if available <= 0 {
        let room = max_length.saturating_sub(last_width + 3);
        return format!(
            "{}{separator}…{separator}{last}",
            truncate_prefix(first, room)
        );
    }
    let mut middle = Vec::new();
    for part in parts[1..parts.len() - 1].iter().rev() {
        let width = Span::raw(*part).width();
        if !part.is_empty() && width + 1 <= available as usize {
            middle.insert(0, *part);
            available -= (width + 1) as isize;
        } else {
            break;
        }
    }
    if middle.is_empty() {
        format!("{first}{separator}…{separator}{last}")
    } else {
        format!(
            "{first}{separator}…{separator}{}{separator}{last}",
            middle.join(&separator.to_string())
        )
    }
}

/// Keep both ends of an identifier that does not fit, because a model id's
/// deployment suffix is what distinguishes it from its siblings, while the
/// provider prefix still says where the id came from.
///
/// The right half gets half the available cells (rounded up), so a one-cell
/// width still renders `…` and a two-cell width renders `…c` rather than a
/// clipped prefix that hides every distinguishing character.
pub(super) fn elide_middle(text: &str, max_width: usize) -> String {
    use ratatui::style::Style;
    use ratatui::text::Span;
    if max_width == 0 {
        return String::new();
    }
    let span = Span::raw(text);
    if span.width() <= max_width {
        return text.to_owned();
    }
    if max_width == 1 {
        return "\u{2026}".to_owned();
    }
    let glyphs: Vec<&str> = span
        .styled_graphemes(Style::default())
        .map(|glyph| glyph.symbol)
        .collect();
    let available = max_width - 1;
    let mut right_width = available.div_ceil(2);
    let mut right_start = glyphs.len();
    let mut used = 0;
    while right_start > 0 {
        let glyph_width = Span::raw(glyphs[right_start - 1]).width();
        if used + glyph_width > right_width {
            break;
        }
        used += glyph_width;
        right_start -= 1;
    }
    right_width = used;
    let left_room = available - right_width;
    let mut left = String::new();
    let mut left_used = 0;
    for glyph in &glyphs[..right_start] {
        let glyph_width = Span::raw(*glyph).width();
        if left_used + glyph_width > left_room {
            break;
        }
        left.push_str(glyph);
        left_used += glyph_width;
    }
    let right = glyphs[right_start..].concat();
    format!("{left}\u{2026}{right}")
}

/// The identity cell's priority order: the model id first, the provider or
/// subscription label second. A narrow terminal drops the label whole, then
/// middle-elides the id so its prefix *and* deployment suffix survive.
fn session_line(model_and_billing: &str, width: usize) -> String {
    use ratatui::text::Span;
    if Span::raw(model_and_billing).width() <= width {
        return model_and_billing.to_owned();
    }
    let model = model_and_billing
        .split_once(" · ")
        .map_or(model_and_billing, |(model, _)| model);
    if Span::raw(model).width() <= width {
        model.to_owned()
    } else {
        elide_middle(model, width)
    }
}

fn truncate_prefix(text: &str, max_width: usize) -> String {
    if ratatui::text::Span::raw(text).width() <= max_width {
        return text.to_owned();
    }
    let mut result = String::new();
    let mut width = 0;
    for grapheme in
        ratatui::text::Span::raw(text).styled_graphemes(ratatui::style::Style::default())
    {
        let next = ratatui::text::Span::raw(grapheme.symbol).width();
        if width + next > max_width {
            break;
        }
        result.push_str(grapheme.symbol);
        width += next;
    }
    result
}

/// The git status appended to the project row: `main ±3` when there are
/// modified files, the branch name alone when the tree is clean, `None` when
/// the session is not in a repository. A narrow terminal drops the `±n`
/// count before it drops the branch (see [`project_line`]).
pub(super) fn git_badge(branch: &str, modified: usize) -> String {
    if modified == 0 {
        branch.to_owned()
    } else {
        format!("{branch} ±{modified}")
    }
}

pub(super) fn project_line(
    cwd: &str,
    agent: Option<&str>,
    git: Option<&str>,
    width: usize,
) -> String {
    use ratatui::text::Span;
    let project = cwd.rsplit(['/', '\\']).next().unwrap_or(cwd);
    let path_room = Span::raw(project).width().saturating_add(3);
    let agent_room = (width / 2).min(width.saturating_sub(path_room + 3));
    let prefix = agent
        .filter(|name| !name.is_empty() && agent_room >= 4)
        .map(|name| {
            format!(
                "{} · ",
                super::truncate_to_width(&format!("@{name}"), agent_room)
            )
        })
        .unwrap_or_default();
    let room = width.saturating_sub(Span::raw(&prefix).width());
    let path = truncate_path(cwd, room);
    let path_width = Span::raw(&path).width();
    let git_suffix = match git.filter(|badge| !badge.is_empty()) {
        Some(badge) => {
            const SEP: &str = " · ";
            const SEP_W: usize = 3;
            let available = room.saturating_sub(path_width + SEP_W);
            if Span::raw(badge).width() <= available {
                format!("{SEP}{badge}")
            } else {
                // Narrow terminal: keep the branch name, drop the `±n` count.
                let branch = badge.split(" ±").next().unwrap_or(badge);
                if Span::raw(branch).width() <= available {
                    format!("{SEP}{branch}")
                } else if available > SEP_W {
                    // Tighter still: clip the branch to what fits instead of
                    // dropping the badge whole, so a narrow row still says
                    // which branch, and the count is always the first to go.
                    format!(
                        "{SEP}{}",
                        super::truncate_to_width(branch, available - SEP_W)
                    )
                } else {
                    String::new()
                }
            }
        }
        None => String::new(),
    };
    format!("{prefix}{path}{git_suffix}")
}

/// A long model or provider gets its own full row instead of losing identity
/// to a fixed column. Short values share a content-sized label/value grid.
pub(super) fn model_column(identity: &str, width: usize) -> Option<usize> {
    let actual = ratatui::text::Span::raw(identity).width();
    let limit = width.saturating_sub(4) * 3 / 8;
    (actual.max(18) <= limit).then_some(actual.max(18))
}

/// The three deterministic text rows. Version/model/cwd are supplied by the
/// live state; no machine-specific value is baked into the renderer.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn rows(version: &str, model_and_billing: &str, cwd: &str, columns: u16) -> [String; 3] {
    rows_with(version, model_and_billing, cwd, None, None, columns)
}

/// [`rows`] with the optional `@agent` cwd prefix legacy prints
/// (`CondensedLogo.tsx:80-114`), and optional git status badge.
pub fn rows_with(
    version: &str,
    model_and_billing: &str,
    cwd: &str,
    agent: Option<&str>,
    git: Option<&str>,
    columns: u16,
) -> [String; 3] {
    let (model, project) = if columns >= LABELLED_WIDTH {
        (MODEL_PREFIX, PROJECT_PREFIX)
    } else {
        ("", "")
    };
    let room = text_width(columns);
    [
        super::truncate_to_width(&title(version), usize::from(columns)),
        format!("{model}{}", session_line(model_and_billing, room)),
        format!("{project}{}", project_line(cwd, agent, git, room)),
    ]
}

/// Build the persistent, two-row session header. Both rows share a fixed
/// two-cell left rail so the identity and working directory align with the
/// transcript without printing role labels beside every message.
pub(crate) fn session_header_rows(
    version: &str,
    model: &str,
    provider: Option<&str>,
    cwd: &str,
    width: u16,
    theme: &crate::tty::theme::Theme,
) -> Vec<ratatui::text::Line<'static>> {
    use ratatui::text::{Line, Span};

    let gutter_width = super::ui::design::conversation_rail_inset(width);
    let width = usize::from(width);
    let content_width = width.saturating_sub(gutter_width);
    let gutter = Span::raw(" ".repeat(gutter_width));
    let brand_style = theme.style("suggestion").unwrap_or_default();
    let text_style = theme.style("text").unwrap_or_default();
    let subtle_style = theme.style("subtle").unwrap_or_default();

    let wanted_brand = if width < 30 || version.trim().is_empty() {
        "CodeNess".to_owned()
    } else {
        title(version)
    };
    let min_model_width = if model.is_empty() {
        0
    } else {
        8.min(content_width)
    };
    let brand_budget = content_width.saturating_sub(3 + min_model_width);
    let brand = super::truncate_to_width(&wanted_brand, brand_budget);
    let brand_width = Span::raw(&brand).width();
    let identity_budget = content_width.saturating_sub(brand_width);
    let (model_text, provider_text) =
        identity_parts(model, provider, identity_budget.saturating_sub(3));

    let mut identity = vec![gutter.clone()];
    let mut has_identity = false;
    if !brand.is_empty() {
        identity.push(Span::styled(brand, brand_style));
        has_identity = true;
    }
    if !model_text.is_empty() {
        if has_identity {
            identity.push(Span::styled(" · ", subtle_style));
        }
        identity.push(Span::styled(model_text, text_style));
        has_identity = true;
    }
    if !provider_text.is_empty() {
        if has_identity {
            identity.push(Span::styled(" · ", subtle_style));
        }
        identity.push(Span::styled(provider_text, subtle_style));
    }

    let path_prefix = "in ";
    let path_width = content_width.saturating_sub(Span::raw(path_prefix).width());
    let path = fit_path(cwd, path_width);
    let location = Line::from(vec![
        gutter,
        Span::styled(path_prefix.to_owned(), subtle_style),
        Span::styled(path, text_style),
    ]);

    vec![Line::from(identity), location]
}

fn identity_parts(model: &str, provider: Option<&str>, width: usize) -> (String, String) {
    use ratatui::text::Span;
    if width == 0 {
        return (String::new(), String::new());
    }
    let provider = provider.map(str::trim).filter(|label| !label.is_empty());
    if model.is_empty() {
        let Some(provider) = provider else {
            return (String::new(), String::new());
        };
        let provider_label = format!("via {provider}");
        return (
            String::new(),
            if Span::raw(&provider_label).width() > width {
                elide_middle(&provider_label, width)
            } else {
                provider_label
            },
        );
    }
    let model_width = Span::raw(model).width();
    if model_width > width {
        return (elide_middle(model, width), String::new());
    }
    let Some(provider) = provider else {
        return (model.to_owned(), String::new());
    };
    let remaining = width.saturating_sub(model_width + 3);
    if remaining < 4 {
        return (model.to_owned(), String::new());
    }
    let provider_label = format!("via {provider}");
    let provider_text = if Span::raw(&provider_label).width() > remaining {
        elide_middle(&provider_label, remaining)
    } else {
        provider_label
    };
    (model.to_owned(), provider_text)
}

fn fit_path(path: &str, max_width: usize) -> String {
    use ratatui::text::Span;
    if Span::raw(path).width() <= max_width {
        return path.to_owned();
    }
    if max_width == 0 {
        return String::new();
    }
    if max_width == 1 {
        return "…".to_owned();
    }

    let separator = if path.contains('\\') { '\\' } else { '/' };
    let basename = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let basename_width = Span::raw(basename).width();
    let ellipsis_prefix = format!("…{separator}");
    if Span::raw(&ellipsis_prefix).width() + basename_width <= max_width {
        return format!("{ellipsis_prefix}{basename}");
    }
    if basename_width + 1 <= max_width {
        return format!("…{basename}");
    }
    format!("…{}", tail_to_width(basename, max_width - 1))
}

fn tail_to_width(text: &str, max_width: usize) -> String {
    use ratatui::{style::Style, text::Span};
    let source = Span::raw(text);
    let glyphs: Vec<&str> = source
        .styled_graphemes(Style::default())
        .map(|glyph| glyph.symbol)
        .collect();
    let mut result = String::new();
    let mut used = 0;
    for glyph in glyphs.iter().rev() {
        let glyph_width = Span::raw(*glyph).width();
        if used + glyph_width > max_width {
            break;
        }
        result.insert_str(0, glyph);
        used += glyph_width;
    }
    result
}

#[cfg(test)]
mod session_header_tests {
    use super::session_header_rows;
    use ratatui::text::Span;

    fn line_width(line: &ratatui::text::Line<'_>) -> usize {
        line.spans
            .iter()
            .map(|span| Span::raw(span.content.as_ref()).width())
            .sum()
    }

    #[test]
    fn session_header_stays_in_bounds_and_keeps_a_shared_left_rail() {
        let theme = crate::tty::theme::Theme::from_name("dark");
        let cwd = r"E:\Users\dev\projects\codeness-rust-main";
        let model = "racoon/sn-deepseek-v4-1-flash-1017";

        for width in [16, 17, 18, 39, 40, 80, 120] {
            let rows = session_header_rows("0.2.0", model, Some("Magpie"), cwd, width, &theme);
            assert_eq!(rows.len(), 2, "width={width}");
            for row in &rows {
                assert!(
                    line_width(row) <= usize::from(width),
                    "width={width}: {row:?}"
                );
                let rendered = row.to_string();
                let gutter_width = rendered
                    .chars()
                    .take_while(|character| *character == ' ')
                    .count();
                assert_eq!(
                    gutter_width,
                    crate::tty::ui::design::conversation_rail_inset(width),
                    "width={width}: {row:?}"
                );
            }
            assert!(rows[0].spans.iter().any(|span| !span.content.is_empty()));
            assert!(rows[1].spans.iter().any(|span| !span.content.is_empty()));
            if width >= 24 {
                assert!(
                    rows[0]
                        .spans
                        .iter()
                        .any(|span| span.content.contains("CodeNess"))
                );
                assert!(
                    rows[1]
                        .spans
                        .iter()
                        .any(|span| span.content.contains("codeness-rust-main"))
                );
            }
        }
    }

    #[test]
    fn narrow_model_elision_keeps_the_deployment_suffix() {
        let theme = crate::tty::theme::Theme::from_name("dark");
        let rows = session_header_rows(
            "0.2.0",
            "racoon/sn-deepseek-v4-1-flash-1017",
            None,
            r"E:\test",
            24,
            &theme,
        );
        let model_line = rows[0]
            .spans
            .iter()
            .map(|span| span.content.as_ref().to_owned())
            .collect::<String>();
        assert!(model_line.contains("1017"), "{model_line}");
    }
}
