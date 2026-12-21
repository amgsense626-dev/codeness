use super::*;
use crate::tty::{HistoryStore, theme::Theme};
use ratatui::text::Line;

fn state(width: u16) -> InteractiveState {
    let mut state = InteractiveState::with_history(
        HistoryStore::in_memory("layout-fixture", Some("dialogue-layout".into())),
        (width, 36),
    );
    state.theme = Theme::default();
    state.chrome = true;
    state.push_transcript(TranscriptEntry::user(
        "检查对话回复的布局，不要让工具输出淹没正文。",
    ));
    state.push_transcript(
        TranscriptEntry::tool_use("Bash", "cargo check --offline").with_id("check"),
    );
    state.push_transcript(TranscriptEntry::tool_result("Finished dev profile").with_id("check"));
    state.push_transcript(TranscriptEntry::assistant("## 检查结果\n\n正文保持清晰的阅读顺序。\n\n- 回复优先\n- 工具过程放在次级层\n\n```rust\nlet reply = \"ready\";\n```"));
    state
}

fn empty_prompt(width: u16) -> InteractiveState {
    let mut state = InteractiveState::with_history(
        HistoryStore::in_memory("composer-layout", Some(format!("composer-{width}"))),
        (width, 24),
    );
    state.theme = Theme::default();
    state.chrome = true;
    state.show_welcome = false;
    state
}

#[test]
fn transcript_shares_role_and_tool_layout_with_normal_conversation() {
    for width in [12, 24, 48, 80, 120] {
        let state = state(width);
        let rows = transcript_rows_tagged(&state, width, false);
        assert!(
            rows.iter()
                .all(|row| row.line.width() <= usize::from(width)),
            "width={width}"
        );
        let text = rows
            .iter()
            .map(|row| row.line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains(design::USER_MARKER));
        assert!(text.contains(design::ASSISTANT_MARKER));
        assert!(text.contains("✓ Bash"));
        assert!(!text.contains("Tool:"));
        assert!(text.contains("⎿"), "{text:?}");
        if width >= 48 {
            assert!(text.contains("⎿  Finished dev profile"), "{text:?}");
        }
    }
}

#[test]
fn role_names_are_not_added_to_messages_or_removed_from_their_bodies() {
    let mut state = empty_prompt(80);
    state.push_transcript(TranscriptEntry::user("You asked me to review this layout."));
    state.push_transcript(TranscriptEntry::assistant(
        "CodeNess keeps this text unchanged.",
    ));

    let rows = transcript_rows_tagged(&state, 80, false);
    let text = rows
        .iter()
        .map(|row| row.line.to_string())
        .collect::<Vec<_>>()
        .join("\n");

    let user_line = text
        .lines()
        .find(|line| line.contains("You asked me"))
        .unwrap();
    let assistant_line = text
        .lines()
        .find(|line| line.contains("CodeNess keeps"))
        .unwrap();
    assert!(user_line.starts_with(design::USER_MARKER));
    assert!(assistant_line.starts_with(design::ASSISTANT_MARKER));
}

#[test]
fn user_card_has_no_timestamp_and_copy_contains_only_the_message() {
    let mut state = empty_prompt(100);
    let timestamp = 1_735_689_600_000;
    state.push_transcript(
        TranscriptEntry::user("Please review this change").with_timestamp(timestamp),
    );
    let rows = transcript_rows_tagged(&state, 100, true);
    let card = rows
        .iter()
        .find(|row| row.line.to_string().contains("Please review this change"))
        .expect("user card");
    let text = card.line.to_string();
    assert!(!text.contains("AM") && !text.contains("PM"), "{text:?}");
    assert!(text.starts_with(design::USER_MARKER));
    let row_strings = rows
        .iter()
        .map(|row| row.line.to_string())
        .collect::<Vec<_>>();
    let layouts = rows.iter().map(|row| row.copy).collect::<Vec<_>>();
    let row_index = rows.iter().position(|row| row.line == card.line).unwrap();
    let mut selection = crate::tty::selection::SelectionState::default();
    selection.anchor = Some(crate::tty::selection::Point {
        col: 0,
        row: row_index as i32,
    });
    selection.focus = Some(crate::tty::selection::Point {
        col: i32::MAX,
        row: row_index as i32,
    });
    let copied =
        crate::tty::selection::selected_text_with_layout(&selection, &row_strings, &layouts);
    assert_eq!(copied.as_deref(), Some("Please review this change"));
}

#[test]
fn transient_transcript_preview_uses_the_same_glyph_roles() {
    let mut state = empty_prompt(80);
    state.push_transcript(TranscriptEntry::user("You asked for the new layout."));
    state.push_transcript(TranscriptEntry::assistant(
        "CodeNess keeps the answer readable.",
    ));

    let rows = transcript_preview_source_rows(&state, 80);
    let text = rows
        .iter()
        .map(|row| row.line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    let user_line = text
        .lines()
        .find(|line| line.contains("You asked"))
        .unwrap();
    let assistant_line = text
        .lines()
        .find(|line| line.contains("CodeNess keeps"))
        .unwrap();
    assert!(user_line.starts_with(design::USER_MARKER));
    assert!(assistant_line.starts_with(design::ASSISTANT_MARKER));
}

#[test]
fn expanded_transcript_preserves_full_tool_arguments_and_results() {
    let mut state = state(80);
    let command = format!("first {}\nsecond line\nlast line", "argument ".repeat(30));
    let mut call = TranscriptEntry::tool_use("Bash", "short").with_id("long");
    call.input = Some(serde_json::json!({"command": command}));
    state.push_transcript(call);
    state.push_transcript(TranscriptEntry::tool_result("complete output").with_id("long"));
    let rows = transcript_rows_tagged(&state, 80, true);
    let text = rows
        .iter()
        .map(|row| row.line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("last line"));
    assert!(text.contains("complete output"));
    assert!(!text.contains("… +"));
}

#[test]
fn tools_and_replies_have_a_gap_but_results_stay_with_their_calls() {
    assert!(design::needs_block_gap(
        TranscriptKind::ToolUse,
        TranscriptKind::Assistant
    ));
    assert!(design::needs_block_gap(
        TranscriptKind::ToolResult,
        TranscriptKind::Assistant
    ));
    assert!(!design::needs_block_gap(
        TranscriptKind::ToolUse,
        TranscriptKind::ToolResult
    ));
    let state = state(80);
    let rows = transcript_rows_tagged(&state, 80, false);
    let answer = rows
        .iter()
        .position(|row| row.line.to_string().starts_with(design::ASSISTANT_MARKER))
        .unwrap();
    assert!(answer > 0 && rows[answer - 1].line.width() == 0);
}

#[test]
fn code_surface_does_not_paint_the_unused_right_side_of_wide_terminals() {
    for palette in ["dark", "light", "dark-ansi", "light-ansi"] {
        let mut state = state(140);
        state.theme = Theme::from_name(palette);
        state.screen = Screen::Transcript;
        state.show_all_in_transcript = true;
        let rendered = render(&state, 140, Instant::now());
        for y in 1..rendered.buffer.area.height.saturating_sub(1) {
            for x in design::CONVERSATION_COLUMNS as u16..140 {
                assert_eq!(
                    rendered.buffer[(x, y)].bg,
                    ratatui::style::Color::Reset,
                    "palette={palette}, cell=({x},{y})"
                );
            }
        }
    }
}

#[test]
fn reasoning_is_one_clipped_line_by_default_and_expands_on_request() {
    let content = format!(
        "{}\nsecond reasoning paragraph must stay hidden\nlast reasoning detail",
        "先分析这个任务的结构、边界条件与实现步骤。".repeat(12)
    );
    let mut state = InteractiveState::with_history(
        HistoryStore::in_memory("reasoning-layout", Some("reasoning-layout".into())),
        (80, 24),
    );
    state.theme = Theme::default();
    state.chrome = true;
    state.push_transcript(TranscriptEntry::thinking(content.clone()));

    for width in [12, 24, 80, 120] {
        let collapsed = transcript_rows_tagged(&state, width, false);
        assert_eq!(collapsed.len(), 1, "width={width}");
        assert!(collapsed[0].line.width() <= usize::from(width));
        assert!(collapsed[0].line.to_string().ends_with('…'));
        assert!(!collapsed[0].line.to_string().contains("second reasoning"));

        let mut prompt = InteractiveState::with_history(
            HistoryStore::in_memory(
                "reasoning-layout-prompt",
                Some("reasoning-layout-prompt".into()),
            ),
            (width, 24),
        );
        prompt.theme = Theme::default();
        prompt.chrome = true;
        prompt.push_transcript(TranscriptEntry::thinking(content.clone()));
        prompt.screen = Screen::Prompt;
        let preview = transcript_preview_source_rows(&prompt, width);
        assert_eq!(preview.len(), 1, "prompt width={width}");
        assert!(preview[0].line.width() <= usize::from(width));
    }

    let expanded = transcript_rows_tagged(&state, 80, true);
    let text = expanded
        .iter()
        .map(|row| row.line.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(expanded.len() > 1);
    assert!(text.contains("second reasoning paragraph"));
    assert!(text.contains("last reasoning detail"));
}

#[test]
fn owned_session_header_keeps_brand_and_project_without_repeating_model() {
    let mut state = empty_prompt(120);
    state.project = "E:\\work\\codeness".into();
    state.git_branch = Some("feature/tui".into());
    state.git_modified_count = 3;
    state.identity.model = "provider/model-that-belongs-in-the-footer".into();

    let rows = session_header_rows(&state, 120);
    let text = rows
        .iter()
        .map(Line::to_string)
        .collect::<Vec<_>>()
        .join("\n");

    assert_eq!(rows.len(), 2);
    assert!(text.contains("CodeNess"));
    assert!(text.contains("E:\\work\\codeness"));
    assert!(text.contains("feature/tui ±3"));
    assert!(!text.contains("provider/model-that-belongs-in-the-footer"));
    assert!(rows.iter().all(|row| row.width() <= 120));
}

#[test]
fn empty_composer_is_left_aligned_without_a_placeholder() {
    for width in [16, 18, 39, 40, 80, 120] {
        let mut state = empty_prompt(width);
        state
            .input
            .set_columns(crate::tty::input_body_columns_for(width, true));
        let rendered = render(&state, width, Instant::now());
        let prefix = composer_input_prefix(width, true);
        let prefix_width = ratatui::text::Span::raw(prefix.as_str()).width();
        let caret_column = prefix_width + crate::tty::ui::design::composer_frame_offset(width);
        let first_input_row = plain_rows(&rendered.buffer)
            .into_iter()
            .find(|line| line.contains('❯'))
            .unwrap_or_else(|| {
                plain_rows(&rendered.buffer)
                    .last()
                    .cloned()
                    .unwrap_or_default()
            });

        assert_eq!(rendered.buffer.area.width, width, "width={width}");
        assert!(
            !first_input_row.contains("Message or /command"),
            "width={width}: {first_input_row:?}"
        );
        assert_eq!(
            rendered.caret.map(|(column, _)| usize::from(column)),
            Some(caret_column)
        );
        assert!(rendered.buffer.area.height <= state.size.1);
    }
}

#[test]
fn wide_composer_has_a_continuous_box_around_input() {
    for width in [40, 80, 120] {
        let state = empty_prompt(width);
        let rendered = render(&state, width, Instant::now());
        let rows = plain_rows(&rendered.buffer);
        let top = rows
            .iter()
            .position(|row| row.trim_start().starts_with('╭'))
            .expect("composer top border");
        let bottom = rows
            .iter()
            .position(|row| row.trim_start().starts_with('╰'))
            .expect("composer bottom border");
        assert!(bottom > top + 1, "width={width}: {rows:?}");
        assert_eq!(rows[top].trim_start().chars().next(), Some('╭'));
        assert_eq!(rows[top].trim_end().chars().last(), Some('╮'));
        assert_eq!(rows[bottom].trim_start().chars().next(), Some('╰'));
        assert_eq!(rows[bottom].trim_end().chars().last(), Some('╯'));
        for row in &rows[top + 1..bottom] {
            assert!(row.trim_start().starts_with('│'), "width={width}: {row:?}");
            assert!(row.trim_end().ends_with('│'), "width={width}: {row:?}");
        }
    }
}

#[test]
fn command_suggestions_keep_the_composer_frame_in_short_windows() {
    let _serial = super::super::session_viewport::render_test_lock();
    for width in [40, 80, 120] {
        for height in [6, 8, 12, 24] {
            let mut state = empty_prompt(width);
            state.size.1 = height;
            state.input.set_text("/");
            state.suggestions = (0..32)
                .map(|index| {
                    crate::tty::Suggestion::command(format!("command-{index}"), "Choose a command")
                })
                .collect();
            state.selected_suggestion = Some(0);

            let rendered = render(&state, width, Instant::now());
            let rows = plain_rows(&rendered.buffer);
            let top = rows
                .iter()
                .position(|row| row.trim_start().starts_with('╭'))
                .unwrap();
            let bottom = rows
                .iter()
                .position(|row| row.trim_start().starts_with('╰'))
                .unwrap();
            let (_, caret_row) = rendered.caret.expect("input caret");

            assert!(top < usize::from(caret_row));
            assert!(usize::from(caret_row) < bottom);
            assert_eq!(rows[top].trim_end().chars().last(), Some('╮'));
            assert_eq!(rows[bottom].trim_end().chars().last(), Some('╯'));
            assert!(rendered.buffer.area.height <= height);
        }
    }
}

#[test]
fn long_command_argument_hints_keep_the_right_border_and_input_caret() {
    for width in [40, 80, 120] {
        let mut state = empty_prompt(width);
        state.input.set_text("/review ");
        state.command_argument_hints.insert(
            "review".to_owned(),
            Some("[a deliberately long argument description with 中文字符 and complete option names that should stay inside the composer across different terminal widths]"),
        );

        let rendered = render(&state, width, Instant::now());
        let rows = plain_rows(&rendered.buffer);
        let input = rows.iter().find(|row| row.contains("/review ")).unwrap();

        assert!(input.trim_start().starts_with('│'));
        assert!(input.trim_end().ends_with('│'));
        assert_eq!(Span::raw(input.as_str()).width(), usize::from(width));
        assert_eq!(
            rendered.caret.map(|(column, _)| usize::from(column)),
            Some(
                Span::raw(composer_input_prefix(width, true)).width()
                    + crate::tty::ui::design::composer_frame_offset(width)
                    + "/review ".len(),
            )
        );
    }
}

#[test]
fn multiline_and_bash_composer_rows_share_the_input_rail() {
    for width in [18, 39, 40, 80] {
        let mut state = empty_prompt(width);
        state
            .input
            .set_columns(crate::tty::input_body_columns_for(width, true));
        state.input.set_text("第一行内容\n第二行内容");
        let multiline = render(&state, width, Instant::now());
        let rows = plain_rows(&multiline.buffer);
        assert!(
            rows.iter().any(|row| row.contains("第一行内容")),
            "width={width}"
        );
        assert!(
            rows.iter().any(|row| row.contains("第二行内容")),
            "width={width}"
        );
        assert!(
            rows.iter()
                .all(|row| ratatui::text::Span::raw(row.as_str()).width() <= usize::from(width))
        );

        state.input.set_text("! echo hi");
        let bash = render(&state, width, Instant::now());
        let bash_row = plain_rows(&bash.buffer)
            .into_iter()
            .find(|row| row.contains("!"))
            .expect("bash marker should be visible");
        let inset = crate::tty::ui::design::content_inset(width);
        let expected_start = if width >= 40 {
            "│  ! ".to_owned()
        } else {
            format!("{}!", " ".repeat(inset))
        };
        assert!(
            bash_row.starts_with(&expected_start),
            "width={width}: {bash_row:?}"
        );
    }
}

#[test]
fn short_identity_status_can_share_one_compact_footer_row() {
    let joined = join_compact_footer_status(
        Line::from("  ? for shortcuts"),
        &Line::from("model max"),
        60,
    )
    .expect("compact status and model should fit together");
    assert!(joined.width() <= 60);
    assert!(joined.to_string().contains("? for shortcuts model max"));
}

#[test]
fn owned_permission_status_keeps_model_metadata_on_the_right_edge() {
    for width in [80, 172] {
        let metadata = Line::from("2% 1M  raccoon/sn-deepseek-v4-1-flash-1017 max");
        let joined = join_owned_footer_status(Line::from("● Bypass"), &metadata, width)
            .expect("Bypass and model should share the owned footer row");
        let text = joined.to_string();
        let right_edge = usize::from(width) - 1;
        let expected_metadata = metadata.to_string();
        let expected_metadata = expected_metadata.trim();

        assert!(joined.width() <= right_edge, "width={width}: {text:?}");
        let rail = " ".repeat(crate::tty::ui::design::conversation_rail_inset(width));
        assert!(
            text.starts_with(&format!("{rail}● Bypass")),
            "width={width}: {text:?}"
        );
        assert!(text.ends_with(expected_metadata), "width={width}: {text:?}");
        assert_eq!(
            ratatui::text::Span::raw(text.as_str()).width(),
            right_edge,
            "width={width}: {text:?}"
        );
    }
}

#[test]
fn owned_permission_status_falls_back_cleanly_when_metadata_cannot_fit() {
    let metadata = Line::from("provider/a-long-router-qualified-model max");
    assert!(join_owned_footer_status(Line::from("● Bypass"), &metadata, 28).is_none());
}

#[test]
fn bypass_fallback_uses_the_same_inset_budget_as_the_owned_join() {
    let width = 64;
    let controls = Line::from("  ● Bypass");
    let model = format!("p/{} max", "x".repeat(39));
    let metadata = Line::from(format!("2% 1M  {model}"));
    assert!(join_compact_footer_status(controls.clone(), &metadata, width).is_some());
    assert!(bypass_needs_separate_row(
        &controls,
        &[metadata],
        width,
        true
    ));
}

#[test]
fn standalone_model_metadata_is_right_aligned_in_owned_sessions() {
    let mut line = Line::from("922k  fuli-gpt/gpt-6.3-astra max");
    align_metadata_right(&mut line, 80, &Theme::default());
    let rendered = line.to_string();
    assert_eq!(ratatui::text::Span::raw(rendered.as_str()).width(), 80);
    assert!(rendered.contains("922k  fuli-gpt/gpt-6.3-astra max"));
    assert_eq!(
        rendered.find('9'),
        Some(80 - "922k  fuli-gpt/gpt-6.3-astra max".len())
    );
    assert_eq!(ratatui::text::Span::raw(rendered.as_str()).width(), 80);
}

#[test]
fn owned_permission_footer_shares_the_composer_left_rail() {
    let _serial = super::super::session_viewport::render_test_lock();
    let mut output = Vec::new();
    let _viewport =
        super::super::session_viewport::Guard::enter(&mut output, 100, 35).expect("owned session");
    let mut state = empty_prompt(100);
    state.permission_mode = crate::permissions::PermissionMode::Plan;
    let rendered = render(&state, 100, Instant::now());
    let rows = plain_rows(&rendered.buffer);
    let footer = rows.iter().find(|row| row.contains("Plan")).unwrap();
    assert_eq!(
        footer
            .chars()
            .take_while(|character| *character == ' ')
            .count(),
        crate::tty::ui::design::conversation_rail_inset(100),
        "{rows:?}"
    );
    assert!(footer.contains("◷ Plan"), "{rows:?}");
    assert!(footer.trim_end().ends_with("auto"), "{footer:?}");
}

#[test]
fn composer_marker_aligns_with_owned_permission_icons_at_wide_width() {
    use crate::permissions::PermissionMode as Mode;

    let _serial = super::super::session_viewport::render_test_lock();
    let mut output = Vec::new();
    let _viewport =
        super::super::session_viewport::Guard::enter(&mut output, 100, 35).expect("owned session");
    for (mode, icon, title) in [
        (Mode::BypassPermissions, "⚡", "Bypass"),
        (Mode::AcceptEdits, "✎", "Edits"),
        (Mode::Plan, "◷", "Plan"),
    ] {
        let mut state = empty_prompt(100);
        state.permission_mode = mode;
        let rows = plain_rows(&render(&state, 100, Instant::now()).buffer);
        let input = rows
            .iter()
            .find(|row| row.contains('❯'))
            .expect("composer row");
        let badge = rows
            .iter()
            .find(|row| row.contains(title))
            .expect("permission badge");
        let marker_byte = input.find('❯').expect("prompt marker");
        let icon_byte = badge.find(icon).expect("permission icon");
        let marker_column = ratatui::text::Span::raw(&input[..marker_byte]).width();
        let icon_column = ratatui::text::Span::raw(&badge[..icon_byte]).width();
        assert_eq!(marker_column, icon_column, "mode={mode:?} rows={rows:?}");
        assert_eq!(marker_column, 1, "mode={mode:?} rows={rows:?}");
    }
}

#[test]
fn compact_permission_badges_cover_every_shift_tab_mode() {
    use crate::permissions::PermissionMode as Mode;

    let theme = Theme::default();
    let cases = [
        (Mode::AcceptEdits, "✎ Edits"),
        (Mode::Plan, "◷ Plan"),
        (Mode::BypassPermissions, "⚡ Bypass"),
        (Mode::DontAsk, "⊘ Don't ask"),
    ];
    for (mode, expected) in cases {
        let line = mode_segment(mode, "shift+tab", &theme).expect("mode badge");
        let badge = compact_permission_segment(line);
        assert_eq!(badge.to_string(), expected);
        assert!(!badge.to_string().starts_with('•'));
    }
    let bypass_with_footer_inset = compact_permission_segment(Line::from(
        "  ⏵⏵ bypass permissions on (shift+tab to cycle)",
    ));
    assert_eq!(bypass_with_footer_inset.to_string(), "⚡ Bypass");
}

#[test]
fn compact_permission_badges_use_short_fallbacks_without_overflow() {
    use crate::permissions::PermissionMode as Mode;

    let theme = Theme::default();
    for mode in [
        Mode::AcceptEdits,
        Mode::Plan,
        Mode::BypassPermissions,
        Mode::DontAsk,
    ] {
        let line = mode_segment(mode, "shift+tab", &theme).expect("mode badge");
        for width in 1..=16 {
            let badge = compact_permission_segment_for_width(line.clone(), width);
            assert!(
                badge.width() <= width,
                "mode={mode:?} width={width}: {badge:?}"
            );
        }
    }
    let dont_ask = compact_permission_segment_for_width(
        mode_segment(Mode::DontAsk, "shift+tab", &theme).unwrap(),
        8,
    );
    assert_eq!(dont_ask.to_string(), "⊘ No ask");
}

#[test]
fn owned_session_row_budget_uses_full_height_while_inline_reserves_handoff() {
    assert_eq!(crate::tty::ui::surface_row_limit_for(24, true), 24);
    assert_eq!(crate::tty::ui::surface_row_limit_for(24, false), 23);
}
