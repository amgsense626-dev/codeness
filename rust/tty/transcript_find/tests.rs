use std::time::Instant;

use super::*;
use crate::tty::{HistoryStore, TranscriptEntry};

fn state(width: u16, height: u16) -> InteractiveState {
    InteractiveState::with_history(HistoryStore::in_memory("fixture", None), (width, height))
}

fn apply(s: &mut InteractiveState, event: InputEvent) -> InteractiveOutcome {
    s.apply(event, Instant::now())
}

fn key(s: &mut InteractiveState, code: KeyCode) -> InteractiveOutcome {
    let event = s.map_key(&KeyEvent::new(code, KeyModifiers::NONE));
    apply(s, event)
}

fn enter(s: &mut InteractiveState, query: &str) {
    key(s, KeyCode::Char('/'));
    assert_eq!(s.transcript_find.editing(), Some(""));
    apply(s, InputEvent::Paste(query.into()));
    assert_eq!(key(s, KeyCode::Enter), InteractiveOutcome::Redraw);
    s.apply_follow_scroll();
}

#[test]
fn search_is_scoped_to_session_and_visible_chrome() {
    let mut s = state(60, 12);
    s.history.push("older project-wide history").unwrap();
    s.input.set_text("pending draft");
    apply(&mut s, InputEvent::ToggleTranscript);
    assert_eq!(key(&mut s, KeyCode::Char('/')), InteractiveOutcome::Ignore);
    s.push_transcript(TranscriptEntry::assistant("this session"));
    enter(&mut s, "older project-wide history");
    assert_eq!(
        s.transcript_find.result(),
        Some(("older project-wide history", 0, 0, false))
    );

    key(&mut s, KeyCode::Char('/'));
    assert!(s.transcript_find.editing().is_some());
    s.resize(40, 2);
    s.apply_follow_scroll();
    assert!(!s.transcript_find.active());
    for (width, height) in [(60, 3), (7, 10)] {
        s.resize(width, height);
        assert_eq!(key(&mut s, KeyCode::Char('/')), InteractiveOutcome::Ignore);
    }
    s.resize(60, 12);
    enter(&mut s, "session");
    assert_eq!(s.transcript_find.result(), Some(("session", 1, 1, false)));
    s.session_id = Some("different session".into());
    s.apply_follow_scroll();
    assert!(!s.transcript_find.active());
    assert_eq!(s.input.text(), "pending draft");
}

#[test]
fn editing_handles_literal_keys_unicode_and_cancel_without_changing_the_prompt() {
    let mut s = state(56, 9);
    s.push_transcript(TranscriptEntry::assistant("read qv? / here"));
    s.input.set_text("do not send");
    s.input.set_offset(3);
    let draft = s.input_snapshot();
    apply(&mut s, InputEvent::ToggleTranscript);
    key(&mut s, KeyCode::Char('/'));
    for c in "qv? /".chars() {
        key(&mut s, KeyCode::Char(c));
    }
    apply(&mut s, InputEvent::Paste("\x1b[1m👩‍💻\x1b[0m".into()));
    assert_eq!(s.transcript_find.editing(), Some("qv? /👩‍💻"));
    key(&mut s, KeyCode::Backspace);
    assert_eq!(s.transcript_find.editing(), Some("qv? /"));
    key(&mut s, KeyCode::Enter);
    s.apply_follow_scroll();
    assert_eq!(s.transcript_find.result(), Some(("qv? /", 1, 1, false)));
    key(&mut s, KeyCode::Char('/'));
    apply(&mut s, InputEvent::Paste("x".repeat(2400)));
    assert_eq!(s.transcript_find.editing().unwrap().len(), 2400);
    key(&mut s, KeyCode::Esc);
    assert_eq!(s.screen, Screen::Transcript);
    assert_eq!(s.transcript_find.result(), Some(("qv? /", 1, 1, false)));
    assert_eq!(s.input_snapshot(), draft);
    assert!(s.history.is_empty());
    assert_eq!(s.queue.len(), 0);
    key(&mut s, KeyCode::Esc);
    assert_eq!(s.screen, Screen::Prompt);
    assert!(!s.transcript_find.active());
}

#[test]
fn pasted_queries_are_bounded_before_the_matcher_sees_them() {
    let mut s = state(56, 9);
    s.push_transcript(TranscriptEntry::assistant("find me"));
    apply(&mut s, InputEvent::ToggleTranscript);
    key(&mut s, KeyCode::Char('/'));
    apply(&mut s, InputEvent::Paste("needle ".repeat(10_000)));
    let draft = s.transcript_find.editing().expect("draft");
    assert_eq!(draft.chars().count(), MAX_TRANSCRIPT_FIND_QUERY_CHARS);
    assert!(key(&mut s, KeyCode::Enter) == InteractiveOutcome::Redraw);
    assert_eq!(s.transcript_find.result().map(|result| result.1), Some(0));
}

#[test]
fn bidi_controls_are_stripped_from_the_find_draft() {
    let mut s = state(56, 9);
    s.push_transcript(TranscriptEntry::assistant("find me"));
    apply(&mut s, InputEvent::ToggleTranscript);
    key(&mut s, KeyCode::Char('/'));
    apply(
        &mut s,
        InputEvent::Paste("safe \u{202e}override\u{202c} \u{2066}isolate\u{2069}".into()),
    );
    assert_eq!(s.transcript_find.editing(), Some("safe override isolate"));
}

#[test]
fn resize_and_append_relocate_a_hit_without_stealing_manual_scroll() {
    let mut s = state(32, 6);
    for i in 0..24 {
        let body = if i == 16 {
            "a long line containing the needle - 尾".into()
        } else {
            format!("row {i}")
        };
        s.push_transcript(TranscriptEntry::assistant(body));
    }
    apply(&mut s, InputEvent::ToggleTranscript);
    s.apply_follow_scroll();
    enter(&mut s, "needle");
    let before = s.transcript_find.hit().unwrap();
    assert!(s.transcript_find.holds_position());
    s.resize(15, 5);
    s.apply_follow_scroll();
    let hit = s.transcript_find.hit().unwrap();
    assert_eq!(hit.anchor, before.anchor);
    let visible = crate::tty::transcript_body_rows(5);
    assert!((s.scroll_offset..s.scroll_offset + visible).contains(&hit.start.0));
    apply(&mut s, InputEvent::ScrollToTop);
    s.apply_follow_scroll();
    s.push_transcript(TranscriptEntry::assistant("another needle"));
    s.apply_follow_scroll();
    assert_eq!(s.scroll_offset, 0);
    assert_eq!(s.transcript_find.result(), Some(("needle", 1, 2, false)));
    key(&mut s, KeyCode::Char('n'));
    s.apply_follow_scroll();
    assert_eq!(s.transcript_find.result(), Some(("needle", 2, 2, false)));
    let parked = s.scroll_offset;
    for i in 0..5 {
        s.push_transcript(TranscriptEntry::user(format!("append {i}")));
    }
    s.apply_follow_scroll();
    assert_eq!(
        s.scroll_offset, parked,
        "a match on the last page must not resume automatic follow"
    );
    apply(&mut s, InputEvent::ScrollToBottom);
    s.apply_follow_scroll();
    let end = s.scroll_offset;
    s.push_transcript(TranscriptEntry::assistant("latest"));
    s.apply_follow_scroll();
    assert!(s.scroll_offset > end);
}

#[test]
fn folded_and_expanded_views_do_not_mix_results_or_rescan_idle_rows() {
    let mut s = state(48, 10);
    s.push_transcript(TranscriptEntry::assistant("common"));
    s.push_transcript(TranscriptEntry::tool_result(
        "visible summary\nonly-expanded",
    ));
    apply(&mut s, InputEvent::ToggleTranscript);
    enter(&mut s, "only-expanded");
    assert!(s.transcript_find.hit().is_none());
    apply(&mut s, InputEvent::ToggleShowAll);
    s.apply_follow_scroll();
    assert_eq!(
        s.transcript_find.result(),
        Some(("only-expanded", 1, 1, false))
    );
    let storage = s.transcript_find.matches.hits.as_ptr();
    for _ in 0..4 {
        s.apply_follow_scroll();
    }
    assert_eq!(s.transcript_find.matches.hits.as_ptr(), storage);
    apply(&mut s, InputEvent::ToggleShowAll);
    s.apply_follow_scroll();
    assert_eq!(
        s.transcript_find.result(),
        Some(("only-expanded", 0, 0, false))
    );
}

#[test]
fn find_shortcuts_use_effective_bindings_and_the_prompt_keeps_its_keys() {
    let mut s = state(44, 8);
    s.push_transcript(TranscriptEntry::assistant("qv"));
    let config = r#"{"bindings":[{"context":"Transcript","bindings":{"/":null,"f4":"transcript:find","n":"transcript:findPrevious","shift+n":null,"ctrl+c":"transcript:find"}}]}"#;
    let loaded =
        keybindings::load_keybindings(Some(config), true, keybindings::DisplayPlatform::Windows);
    s.user_bindings = loaded.user_bindings;
    s.bindings = loaded.bindings;
    assert_eq!(binding(&s, "transcript:find").as_deref(), Some("F4"));
    assert_eq!(binding(&s, "transcript:findPrevious").as_deref(), Some("n"));
    assert_eq!(binding(&s, "transcript:findNext"), None);
    assert_eq!(
        s.map_key(&KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE)),
        InputEvent::Char('/')
    );
    apply(&mut s, InputEvent::ToggleTranscript);
    assert_eq!(key(&mut s, KeyCode::Char('/')), InteractiveOutcome::Ignore);
    assert_eq!(
        s.map_key(&KeyEvent::new(KeyCode::Char('N'), KeyModifiers::NONE)),
        InputEvent::Unhandled
    );
    key(&mut s, KeyCode::F(4));
    key(&mut s, KeyCode::Char('q'));
    assert_eq!(s.transcript_find.editing(), Some("q"));
    key(&mut s, KeyCode::Esc);
    assert_eq!(s.screen, Screen::Transcript);
}

#[test]
fn a_failed_query_preserves_the_page_and_the_existing_manual_follow_choice() {
    let mut s = state(40, 6);
    for n in 0..12 {
        s.push_transcript(TranscriptEntry::assistant(format!("entry {n:02}")));
    }
    apply(&mut s, InputEvent::ToggleTranscript);
    s.apply_follow_scroll();
    enter(&mut s, "entry 11");
    let before = s.scroll_offset;
    enter(&mut s, "not a match");
    assert_eq!(s.scroll_offset, before);
    assert_eq!(
        s.transcript_find.result(),
        Some(("not a match", 0, 0, false))
    );
    s.push_transcript(TranscriptEntry::assistant("new row"));
    s.apply_follow_scroll();
    assert_eq!(s.scroll_offset, before);
}
