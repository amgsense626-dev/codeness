use super::*;
use crate::tty::selection::{self, Point, SelectionState};
use ratatui::style::Modifier;

fn copy_all(rows: &[MessageRow]) -> String {
    let text: Vec<_> = rows.iter().map(|row| row.line.to_string()).collect();
    let layouts: Vec<_> = rows.iter().map(|row| row.copy).collect();
    let mut state = SelectionState::default();
    state.anchor = Some(Point { col: 0, row: 0 });
    state.focus = Some(Point {
        col: i32::MAX,
        row: rows.len().saturating_sub(1) as i32,
    });
    selection::selected_text_with_layout(&state, &text, &layouts).unwrap_or_default()
}

#[test]
fn user_cards_use_the_theme_surface_and_copy_without_decoration() {
    let text =
        "You 和 CodeNess 都只是正文，不是额外角色标签。复制不能带上左侧装饰。\nsecond logical line";
    let entry = TranscriptEntry::user(text);
    let theme = Theme::default();
    let expected_background = theme.color("userMessageBackground");
    for width in [12, 32, 48, 80, 120] {
        let rows = plain_copy_rows(&entry, &theme, width, true);
        assert!(
            rows.iter()
                .all(|row| row.line.width() <= width.min(design::CONVERSATION_COLUMNS))
        );
        assert!(
            rows.iter()
                .all(|row| row.line.to_string().starts_with(design::USER_MARKER))
        );
        assert!(rows.iter().all(|row| {
            row.line.spans[1..]
                .iter()
                .all(|span| !span.style.add_modifier.contains(Modifier::BOLD))
        }));
        if let Some(background) = expected_background {
            assert!(rows.iter().all(|row| {
                row.line
                    .spans
                    .iter()
                    .all(|span| span.style.bg == Some(background))
            }));
        }
        let copied = copy_all(&rows);
        assert!(copied.contains("You") && copied.contains("CodeNess"));
        assert_eq!(copied, text, "width={width}");
    }
}

#[test]
fn assistant_uses_one_quiet_start_and_a_readable_measure() {
    let text = "Clear replies keep the answer easy to scan. ".repeat(16);
    let rows = assistant_themed_rows(text.trim_end(), 160, &Theme::default());
    assert!(rows.len() > 1);
    assert!(
        rows[0]
            .line
            .to_string()
            .starts_with(design::ASSISTANT_MARKER)
    );
    assert!(
        rows[0].line.spans[0]
            .style
            .add_modifier
            .contains(Modifier::BOLD)
    );
    assert!(rows.iter().all(|row| {
        let text = row.line.to_string();
        !text.contains("You") && !text.contains("CodeNess")
    }));
    assert!(
        rows[1..]
            .iter()
            .all(|row| !row.line.to_string().starts_with(design::ASSISTANT_MARKER))
    );
    assert!(
        rows.iter()
            .all(|row| row.line.width() <= design::CONVERSATION_COLUMNS)
    );
    assert_eq!(copy_all(&rows), text.trim_end());
}

#[test]
fn headings_use_weight_and_subtle_theme_accents() {
    let theme = Theme::from_name("dark");
    let rows = assistant_themed_rows("# 检查结果\n\n## Details\n\n正文", 80, &theme);
    let headings = rows
        .iter()
        .flat_map(|row| row.line.spans.iter())
        .filter(|span| span.content.contains("检查结果") || span.content.contains("Details"))
        .collect::<Vec<_>>();
    assert_eq!(headings.len(), 2);
    assert!(
        headings
            .iter()
            .all(|heading| heading.style.add_modifier.contains(Modifier::BOLD))
    );
    assert!(headings.iter().all(|heading| {
        !heading
            .style
            .add_modifier
            .intersects(Modifier::ITALIC | Modifier::UNDERLINED)
    }));
    assert_eq!(headings[0].style.fg, theme.color("success"));
    assert_eq!(headings[1].style.fg, theme.color("suggestion"));
}

#[test]
fn code_rails_repeat_on_wrap_and_never_enter_copied_source() {
    let source = "    let label = \"长行 code with preserved whitespace\";";
    let rows = assistant_themed_rows(&format!("```rust\n{source}\n```"), 22, &Theme::default());
    let code: Vec<_> = rows
        .into_iter()
        .filter(|row| row.line.style.bg.is_some())
        .collect();
    assert!(code.len() > 1);
    let code_rail = format!(
        "{}│ ",
        " ".repeat(ratatui::text::Span::raw(design::ASSISTANT_MARKER).width())
    );
    assert!(
        code.iter()
            .all(|row| row.line.to_string().starts_with(&code_rail))
    );
    assert_eq!(copy_all(&code), source);
}

#[test]
fn tiny_frames_keep_body_cells_instead_of_decoration() {
    for width in 1..=8 {
        let theme = Theme::default();
        let rows = assistant_themed_rows("中 English", width, &theme);
        assert!(
            rows.iter()
                .all(|row| row.line.width() <= usize::from(width))
        );
        let user = plain_copy_rows(
            &TranscriptEntry::user("中 English"),
            &theme,
            usize::from(width),
            true,
        );
        assert!(
            user.iter()
                .all(|row| row.line.width() <= usize::from(width))
        );
        let tool = tool_activity::Call::new(&TranscriptEntry::tool_use("Read", "source.rs"));
        assert!(
            tool.rows(width, &theme, 0, Some(false))
                .iter()
                .all(|line| line.width() <= usize::from(width))
        );
    }
}

#[test]
fn canonical_rows_stay_unwrapped_and_match_the_live_renderer() {
    let theme = Theme::default();
    let text = "Stable streaming text. ".repeat(20);
    let canonical = session_canonical_assistant(&text, &theme);
    assert_eq!(canonical.len(), 1);
    assert!(canonical[0].width() > design::CONVERSATION_COLUMNS);
    for width in [24, 48, 80, 120] {
        let live = assistant_tail_rows(&text, width, &theme, Lead::default());
        let finished = assistant_themed_rows(&text, width, &theme);
        assert_eq!(live, finished);
    }
}

#[test]
fn tool_preview_is_quiet_but_expanded_commands_and_results_are_complete() {
    let theme = Theme::default();
    let command = format!("echo {}\nsecond command\nlast command", "long ".repeat(50));
    let mut entry = TranscriptEntry::tool_use("Bash", "short summary");
    entry.input = Some(serde_json::json!({"command": command}));
    let preview = tool_activity::Call::new(&entry).rows(80, &theme, 0, Some(false));
    assert_eq!(preview.len(), 1);
    assert!(preview[0].to_string().starts_with("  ✓ Bash"));
    assert!(preview[0].width() <= 80);
    assert!(preview[0].to_string().ends_with('…'));
    assert!(
        preview[0].spans[1]
            .style
            .add_modifier
            .contains(Modifier::BOLD)
    );
    let expanded = tool_activity::expanded_call_rows(&entry, 40, &theme, Some(false));
    assert_eq!(copy_all(&expanded), format!("Bash  {command}"));
    let result = TranscriptEntry::tool_result(
        (1..=8)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n"),
    );
    let compact = tool_activity::result_copy_rows(&result, 80, &theme, false);
    assert_eq!(compact.len(), 2);
    assert!(compact[0].line.to_string().contains("line 1"));
    assert!(
        compact
            .last()
            .unwrap()
            .line
            .to_string()
            .contains("+7 lines")
    );
    let full = tool_activity::result_copy_rows(&result, 80, &theme, true);
    assert_eq!(copy_all(&full), result.text);
}

#[test]
fn session_tool_result_is_one_line_and_expansion_keeps_the_complete_output() {
    let theme = Theme::default();
    let result = TranscriptEntry::tool_result(format!(
        "{}\n{}\nsecond line",
        "minified内容".repeat(400),
        "stdout".repeat(80)
    ));

    for width in [24, 40, 80, 120] {
        let rows = tool_activity::session_result_rows(&result, width, &theme);
        assert_eq!(rows.len(), 1, "width={width}");
        assert!(rows[0].width() <= design::conversation_width(usize::from(width)));
        assert!(rows[0].to_string().contains("Ctrl+O"));
    }

    let expanded = tool_activity::result_copy_rows(&result, 80, &theme, true);
    assert_eq!(copy_all(&expanded), result.text);
}

#[test]
fn tool_timeline_is_one_physical_row_and_prefers_file_paths() {
    let theme = Theme::default();
    let mut entry = TranscriptEntry::tool_use("Read", "a summary that should not win");
    entry.input = Some(serde_json::json!({
        "file_path": "src/组件/handler.rs",
        "offset": 12
    }));
    let call = tool_activity::Call::new(&entry);
    for width in [24, 32, 80] {
        let rows = call.rows(width, &theme, 0, Some(false));
        assert_eq!(rows.len(), 1, "width={width}");
        assert!(rows[0].width() <= usize::from(width), "width={width}");
        assert!(rows[0].to_string().contains("src/"), "width={width}");
        assert!(!rows[0].to_string().contains('\n'));
        assert_eq!(
            rows[0].spans[0].style,
            theme.style("success").unwrap_or_default()
        );
    }
}

#[test]
fn argument_cell_clips_at_grapheme_width_without_wrapping() {
    let argument = tool_activity::ArgumentCell::new("路径/非常长的文件名.rs", 12);
    assert!(ratatui::text::Span::raw(argument.as_str()).width() <= 12);
    assert!(argument.as_str().starts_with("路径/"));
    assert!(argument.as_str().ends_with('…'));
    assert!(tool_activity::ArgumentCell::new("内容", 0).is_empty());
}

#[test]
fn expanded_non_shell_input_and_created_file_content_are_not_truncated() {
    let theme = Theme::default();
    let mut read = TranscriptEntry::tool_use("Read", "src/lib.rs");
    read.input = Some(serde_json::json!({
        "file_path": "src/lib.rs",
        "limit": 5000,
        "offset": 1
    }));
    let expanded = tool_activity::expanded_call_rows(&read, 24, &theme, None);
    assert_eq!(
        copy_all(&expanded),
        format!(
            "Read\n{}",
            serde_json::to_string_pretty(read.input.as_ref().unwrap()).unwrap()
        )
    );

    let source = "first line\nsecond line\nthird line\nfourth line\nfifth line";
    let mut created = TranscriptEntry::tool_result("");
    created.created_file = Some(tool_activity::CreatedFile::new("src/新文件.rs", source));
    let preview = tool_activity::result_copy_rows(&created, 80, &theme, false);
    let preview_text = preview
        .iter()
        .map(|row| row.line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(preview_text.contains("src/新文件.rs"));
    assert!(preview_text.contains("+4 lines"));
    assert!(!preview_text.contains("fifth line"));
    let full = tool_activity::result_copy_rows(&created, 80, &theme, true);
    assert!(copy_all(&full).ends_with(source));
}

#[test]
fn failed_tool_result_is_identifiable_without_colour() {
    let entry = TranscriptEntry::tool_result_error("Compilation failed\ncheck source.rs:8");
    let theme = Theme::default();
    let rows = tool_activity::result_copy_rows(&entry, 80, &theme, false);
    assert!(rows[0].line.to_string().starts_with("  ! "));
    assert!(rows[0].line.to_string().contains("Compilation failed"));
    let expanded = tool_activity::result_copy_rows(&entry, 80, &theme, true);
    assert_eq!(copy_all(&expanded), entry.text);
    for width in 1..=8 {
        let rows = tool_activity::result_copy_rows(&entry, width, &theme, false);
        assert!(
            rows.iter()
                .all(|row| row.line.width() <= usize::from(width))
        );
    }

    let failed_call = tool_activity::Call::new(&TranscriptEntry::tool_use_error("Bash", "false"));
    let failed = failed_call.rows(24, &theme, 0, Some(true));
    assert_eq!(failed.len(), 1);
    assert_eq!(
        failed[0].spans[0].style,
        theme.style("error").unwrap_or_default()
    );
    assert!(
        failed[0].spans[1]
            .style
            .add_modifier
            .contains(Modifier::BOLD)
    );
}
