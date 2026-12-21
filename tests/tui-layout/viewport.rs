use super::*;
use crate::tty::{TranscriptEntry, theme::Theme, ui};

#[test]
fn retained_user_continuations_keep_the_same_reading_rail() {
    let text = "Readable conversation with 中国文字 and stable wrapping. ".repeat(12);
    let logical = ui::session_canonical_prompt(&TranscriptEntry::user(&text), &Theme::default());
    assert_eq!(logical.len(), 1);
    for width in [24, 48, 80, 120, 180] {
        let mut rows = Vec::new();
        wrap_document_line(&logical[0], 0, width, 0, &mut rows);
        assert!(rows.len() > 1);
        let inset = ui::design::conversation_rail_inset(width);
        let first_prefix = format!("{}{}", " ".repeat(inset), ui::design::USER_MARKER);
        let theme = Theme::default();
        let surface = theme.color("userMessageBackground").unwrap();
        let continuation_prefix = format!(
            "{}{}",
            " ".repeat(inset),
            " ".repeat(ratatui::text::Span::raw(ui::design::USER_MARKER).width())
        );
        for (index, row) in rows.iter().enumerate() {
            assert_eq!(row.line.width(), usize::from(width));
            assert!(
                row.line
                    .spans
                    .iter()
                    .all(|span| span.style.bg == Some(surface))
            );
            let prefix = if index == 0 {
                &first_prefix
            } else {
                &continuation_prefix
            };
            assert!(row.line.to_string().starts_with(prefix));
            assert_eq!(row.source.line, 0);
        }
        assert!(rows.windows(2).all(|pair| pair[0].source < pair[1].source));
    }
}

#[test]
fn retained_code_rail_repeats_without_replacing_source_characters() {
    let text = "abcdefghijklmnopqrstuvwxyz0123456789".repeat(4);
    let logical =
        ui::session_canonical_assistant(&format!("```rust\n{text}\n```"), &Theme::default());
    let code = logical.iter().find(|row| row.style.bg.is_some()).unwrap();
    let mut rows = Vec::new();
    wrap_document_line(code, 2, 40, 0, &mut rows);
    assert!(rows.len() > 1);
    let rebuilt: String = rows
        .iter()
        .map(|row| {
            let painted = row.line.to_string();
            let (_, source) = painted.split_once("│ ").expect("code rail");
            assert!(row.line.width() <= 40);
            source.to_owned()
        })
        .collect();
    assert_eq!(rebuilt, text);
}

#[test]
fn retained_assistant_uses_the_same_measure_after_a_resize() {
    let logical = ui::session_canonical_assistant(&"body ".repeat(100), &Theme::default());
    for width in [12, 48, 80, 140] {
        let mut rows = Vec::new();
        wrap_document_line(&logical[0], 0, width, 0, &mut rows);
        let inset = ui::design::conversation_rail_inset(width);
        let measure = ui::design::conversation_width(usize::from(width).saturating_sub(inset));
        assert!(rows.iter().all(|row| row.line.width() <= measure + inset));
        assert!(
            rows.iter()
                .all(|row| row.line.width() <= usize::from(width))
        );
        assert_eq!(
            rows.iter()
                .filter(|row| row.line.to_string().contains(ui::design::ASSISTANT_MARKER))
                .count(),
            1
        );
        assert!(rows[0].line.to_string().starts_with(&" ".repeat(inset)));
    }
}

#[test]
fn retained_tool_label_keeps_the_shared_body_inset() {
    let logical = Line::from(vec![Span::raw("Tool: "), Span::raw("Listed 1 directory")]);
    for width in [40, 80, 120] {
        let mut rows = Vec::new();
        wrap_document_line(&logical, 0, width, 0, &mut rows);
        let inset = ui::design::conversation_rail_inset(width);
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].line.to_string(),
            format!("{}Tool: Listed 1 directory", " ".repeat(inset))
        );
    }
}

#[test]
fn unchanged_viewport_frame_emits_no_bytes() {
    let mut view = Viewport::new(1, 80, 12);
    view.document_flow = true;
    let rows = vec![
        Line::from("status above the input"),
        Line::from("╭────────────────╮"),
        Line::from("│ ❯              │"),
        Line::from("╰────────────────╯"),
        Line::from("2% 1M provider/model max"),
    ];
    let mut output = Vec::new();
    view.set_document(rows.clone(), 1, 0, Some((4, 2)), 80, 12, 0);
    view.repaint(&mut output).unwrap();
    output.clear();
    view.set_document(rows, 1, 0, Some((4, 2)), 80, 12, 0);
    view.repaint(&mut output).unwrap();
    assert!(output.is_empty());
}

#[test]
fn retained_reasoning_continuations_stay_in_the_body_column() {
    let text = "reasoning detail with enough words to wrap onto multiple rows ".repeat(8);
    let logical = Line::from(vec![Span::raw("∴ "), Span::raw(text)]);
    for width in [24, 39, 48, 80] {
        let mut rows = Vec::new();
        wrap_document_line(&logical, 0, width, 0, &mut rows);
        assert!(rows.len() > 1, "width={width}");
        let inset = ui::design::conversation_rail_inset(width);
        let marker_width = Span::raw("∴ ").width();
        let first = format!("{}∴ ", " ".repeat(inset));
        let continuation = " ".repeat(inset + marker_width);
        assert!(
            rows[0].line.to_string().starts_with(&first),
            "width={width}"
        );
        assert!(
            rows[1].line.to_string().starts_with(&continuation),
            "width={width}: {:?}",
            rows[1].line
        );
        assert!(
            rows.iter()
                .all(|row| row.line.width() <= usize::from(width))
        );
    }
}

#[test]
fn short_conversation_keeps_the_composer_close_to_latest_content() {
    let mut view = Viewport::new(1, 80, 12);
    view.document_flow = true;
    view.session_header = vec![Line::from("CodeNess v0.2.0 · model")];
    let body = vec![
        Line::from(format!("{}hi", ui::design::USER_MARKER)),
        Line::from(format!("{}hello", ui::design::ASSISTANT_MARKER)),
        Line::from("────────────"),
        Line::from("❯ "),
        Line::from("Ready · shortcuts"),
    ];
    view.set_document(body, 2, 0, Some((2, 3)), 80, 12, 0);
    view.ensure_wrapped();

    let (rows, caret) = view.document_visible_rows();

    assert_eq!(rows[0].unwrap().line.to_string(), "CodeNess v0.2.0 · model");
    let rail = " ".repeat(ui::design::conversation_rail_inset(80));
    assert_eq!(rows[1].unwrap().line.to_string(), format!("{rail}❯ hi"));
    assert_eq!(rows[2].unwrap().line.to_string(), format!("{rail}✦ hello"));
    assert!(rows[3..9].iter().all(Option::is_none));
    assert_eq!(rows[9].unwrap().line.to_string(), "────────────");
    assert_eq!(rows[10].unwrap().line.to_string(), "❯ ");
    assert_eq!(rows[11].unwrap().line.to_string(), "Ready · shortcuts");
    assert_eq!(caret, Some((2, 10)));
    assert_eq!(view.overlay_origin(), Some(9));
    assert_eq!(view.page_step(), 8);
    assert_eq!(view.permanent.len(), 0);

    view.review = Some(SourcePosition::default());
    let (review_rows, _) = view.document_visible_rows();
    assert_eq!(
        review_rows[0].unwrap().line.to_string(),
        "CodeNess v0.2.0 · model"
    );
    assert_eq!(
        review_rows[1].unwrap().line.to_string(),
        format!("{rail}❯ hi")
    );
}

#[test]
fn composer_returns_to_the_bottom_when_the_conversation_fills_the_view() {
    let mut view = Viewport::new(2, 80, 12);
    view.document_flow = true;
    view.session_header = vec![Line::from("CodeNess v0.2.0 · model")];
    let mut rows: Vec<_> = (0..10)
        .map(|index| Line::from(format!("message {index}")))
        .collect();
    rows.extend([
        Line::from("────────────"),
        Line::from("❯ "),
        Line::from("Ready · shortcuts"),
    ]);
    view.set_document(rows, 10, 0, Some((2, 11)), 80, 12, 0);
    view.ensure_wrapped();

    let (visible, caret) = view.document_visible_rows();

    assert_eq!(visible.len(), 12);
    assert_eq!(
        visible[0].unwrap().line.to_string(),
        "CodeNess v0.2.0 · model"
    );
    let rail = " ".repeat(ui::design::conversation_rail_inset(80));
    assert_eq!(
        visible[1].unwrap().line.to_string(),
        format!("{rail}message 2")
    );
    assert_eq!(
        visible[8].unwrap().line.to_string(),
        format!("{rail}message 9")
    );
    assert_eq!(visible[9].unwrap().line.to_string(), "────────────");
    assert_eq!(visible[10].unwrap().line.to_string(), "❯ ");
    assert_eq!(visible[11].unwrap().line.to_string(), "Ready · shortcuts");
    assert_eq!(caret, Some((2, 10)));
    assert_eq!(view.page_step(), 8);
}

#[test]
fn session_header_and_review_anchor_survive_resize() {
    let mut view = Viewport::new(3, 80, 16);
    view.document_flow = true;
    view.session_header = vec![Line::from("  CodeNess · project")];
    let mut rows: Vec<_> = (0..12)
        .map(|index| Line::from(format!("message {index} with a readable conversation body")))
        .collect();
    rows.extend([Line::from("────────────"), Line::from("❯ ")]);
    view.set_document(rows, 12, 0, Some((2, 13)), 80, 16, 0);
    view.ensure_wrapped();
    view.review = Some(SourcePosition {
        line: 5,
        grapheme: 0,
    });

    for (width, height) in [(48, 12), (120, 18), (24, 10)] {
        view.width = width;
        view.height = height;
        view.ensure_wrapped();
        let (visible, _) = view.document_visible_rows();
        assert!(visible[0].unwrap().line.to_string().contains("CodeNess"));
        let expected = view.review_top();
        let content = &visible[view.header_height()..];
        let first_message = content
            .iter()
            .find_map(|row| row.map(|row| row.source.line));
        assert_eq!(first_message, Some(expected));
        assert_eq!(
            view.review,
            Some(SourcePosition {
                line: 5,
                grapheme: 0
            })
        );
    }
}

#[test]
fn independent_panel_replaces_the_screen_without_becoming_chat() {
    let mut view = Viewport::new(4, 80, 12);
    view.document_flow = true;
    view.session_header = vec![Line::from("CodeNess · project")];
    view.set_document(
        vec![Line::from("conversation"), Line::from("❯ ")],
        1,
        0,
        Some((2, 1)),
        80,
        12,
        0,
    );
    view.ensure_wrapped();
    let journal_len = view.permanent.len();
    view.set_panel(
        vec![Line::from("Select model"), Line::from("  Model A")],
        Some((4, 1)),
        80,
        12,
        0,
    );
    view.ensure_wrapped();

    let (panel, caret) = view.visible_rows();
    assert_eq!(panel[0].unwrap().line.to_string(), "Select model");
    assert_eq!(panel[1].unwrap().line.to_string(), "  Model A");
    assert!(panel[2..].iter().all(Option::is_none));
    assert_eq!(caret, Some((4, 1)));
    assert_eq!(view.overlay_origin(), Some(0));
    assert_eq!(view.permanent.len(), journal_len);

    view.set_document(
        vec![Line::from("conversation"), Line::from("❯ ")],
        1,
        0,
        Some((2, 1)),
        80,
        12,
        0,
    );
    view.ensure_wrapped();
    assert!(view.panel.is_none());
    let (restored, _) = view.visible_rows();
    assert!(restored[0].unwrap().line.to_string().contains("CodeNess"));
}

#[test]
fn idle_live_and_completed_documents_keep_one_bottom_dock_after_resize() {
    let mut view = Viewport::new(6, 80, 12);
    view.document_flow = true;
    view.session_header = vec![Line::from("CodeNess"), Line::from("in project")];
    view.append(vec![Line::from("previous turn")], 0);
    let dock = vec![
        Line::from("────────────"),
        Line::from("❯ "),
        Line::from("╰────────────"),
        Line::from("model max"),
    ];
    view.set_document(dock.clone(), 0, 0, Some((2, 1)), 80, 12, 0);
    view.ensure_wrapped();
    assert_eq!(view.overlay_origin(), Some(8));
    assert_eq!(view.document_visible_rows().1, Some((2, 9)));

    let live = vec![Line::from("live answer"), Line::from("second answer line")];
    let mut overlay = live.clone();
    overlay.extend(dock.clone());
    view.set_document(overlay, live.len(), 0, Some((2, 3)), 80, 12, 0);
    view.ensure_wrapped();
    let (visible, caret) = view.document_visible_rows();
    assert_eq!(visible.len(), 12);
    assert_eq!(
        visible[2].unwrap().line.to_string(),
        format!(
            "{}previous turn",
            " ".repeat(ui::design::conversation_rail_inset(80))
        )
    );
    assert_eq!(
        visible[3].unwrap().line.to_string(),
        format!(
            "{}live answer",
            " ".repeat(ui::design::conversation_rail_inset(80))
        )
    );
    assert_eq!(view.overlay_origin(), Some(8));
    assert_eq!(caret, Some((2, 9)));

    view.finish_document("live answer\nsecond answer line");
    view.append(live, 0);
    view.set_document(dock, 0, 0, Some((2, 1)), 40, 16, 0);
    view.ensure_wrapped();
    let (visible, caret) = view.document_visible_rows();
    assert_eq!(visible.len(), 16);
    assert_eq!(view.overlay_origin(), Some(12));
    assert_eq!(caret, Some((2, 13)));
    assert_eq!(view.page_step(), 10);
    assert_eq!(
        visible
            .iter()
            .filter(|row| row.is_some_and(|row| row.line.to_string() == "❯ "))
            .count(),
        1,
    );
    assert_eq!(visible[12].unwrap().line.to_string(), "────────────");
    assert_eq!(visible[13].unwrap().line.to_string(), "❯ ");
    assert_eq!(visible[15].unwrap().line.to_string(), "model max");
}

#[test]
fn idle_and_busy_docks_keep_the_caret_above_the_final_identity_row() {
    let height = 12;
    let width = 80;
    let mut view = Viewport::new(7, width, height);
    view.document_flow = true;
    view.session_header = vec![Line::from("CodeNess")];
    view.append(vec![Line::from("previous turn")], 0);

    let dock = vec![
        Line::from("────────────"),
        Line::from("❯ "),
        Line::from("╰────────────"),
        Line::from("model max"),
    ];
    let mut idle = vec![Line::from("assistant answer")];
    idle.extend(dock.clone());
    view.set_document(idle, 1, 0, Some((2, 2)), width, height, 0);
    view.ensure_wrapped();
    let (idle_rows, idle_caret) = view.document_visible_rows();
    assert_eq!(idle_rows.len(), height as usize);
    assert_eq!(idle_caret, Some((2, height as usize - 3)));
    assert_eq!(
        idle_rows
            .last()
            .and_then(Option::as_ref)
            .map(|row| row.line.to_string()),
        Some("model max".to_owned())
    );

    let mut busy = vec![
        Line::from("assistant answer"),
        Line::from("* Analyzing request"),
    ];
    busy.extend(dock);
    view.set_document(busy, 1, 1, Some((2, 3)), width, height, 0);
    view.ensure_wrapped();
    let (busy_rows, busy_caret) = view.document_visible_rows();
    assert_eq!(busy_rows.len(), height as usize);
    assert_eq!(busy_caret, idle_caret);
    let busy_text = busy_rows
        .iter()
        .filter_map(|row| row.map(|row| row.line.to_string()))
        .collect::<Vec<_>>();
    let status = busy_text
        .iter()
        .position(|row| row.contains("Analyzing request"))
        .expect("busy status above the composer");
    let prompt = busy_text
        .iter()
        .position(|row| row == "❯ ")
        .expect("composer below busy status");
    assert!(status < prompt, "{busy_text:?}");
    assert_eq!(
        busy_rows
            .last()
            .and_then(Option::as_ref)
            .map(|row| row.line.to_string()),
        Some("model max".to_owned())
    );
}

#[test]
fn busy_context_metadata_stays_one_right_aligned_dock_row() {
    let width = 120;
    let height = 14;
    let context = format!("{}2% 1M  ", " ".repeat(113));
    assert_eq!(context.chars().count(), usize::from(width));

    let mut view = Viewport::new(8, width, height);
    view.document_flow = true;
    let mut rows = vec![
        Line::from("assistant body"),
        Line::from("* Analyzing request"),
    ];
    rows.extend([
        Line::from("╭──────────────────────────────────────────────────────────────────────────────────────────────────────────────────────╮"),
        Line::from("❯ "),
        Line::from("╰──────────────────────────────────────────────────────────────────────────────────────────────────────────────────────╯"),
        Line::from(context.clone()),
    ]);
    view.set_document(rows, 3, 0, Some((2, 4)), width, height, 0);
    view.ensure_wrapped();

    let (visible, caret) = view.document_visible_rows();
    let visible_text = visible
        .iter()
        .filter_map(|row| row.map(|row| row.line.to_string()))
        .collect::<Vec<_>>();
    let context_rows = visible_text
        .iter()
        .filter(|row| row.contains("2% 1M"))
        .collect::<Vec<_>>();
    assert_eq!(context_rows.len(), 1, "{visible_text:?}");
    assert_eq!(context_rows[0].as_str(), context);
    assert_eq!(
        visible_text.last().map(String::as_str),
        Some(context.as_str())
    );
    assert_eq!(caret, Some((2, usize::from(height) - 2)));
}
