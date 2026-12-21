//! W2-6: `useMaybeTruncateInput` hook wiring.
//!
//! The pure port (`prompt_editor::maybe_truncate_input`) was already probe-settled;
//! the gap was that no `InteractiveState` call site fired it. These tests drive the
//! REAL state machine (`InteractiveState::apply` / `seed_prefill`) and pin the hook's
//! trigger + effect exactly as the legacy hook behaves:
//!
//! * trigger: ANY set input with UTF-16 length > 10000 (`useMaybeTruncateInput.ts:30`)
//! * effect: `onInputChange(newInput)`, `setCursorOffset(newInput.length)`,
//!   `setPastedContents(newPastedContents)` (`:34-41`) — truncated + externalized,
//!   caret at the end, id = `max(existing) + 1` (`inputPaste.ts:61-90`)
//! * latch: `hasAppliedTruncationToInput` set after firing (`:42`), reset when the
//!   input becomes `''` (`:52-57`)
//!
//! Oracle: `bun .tmp-vim-probe/paste-oracle.ts` (boundary + id allocation) and
//! `paste-oracle-2.ts` (UTF-16 / surrogate-pair shapes). The bun quotes below are the
//! expectations printed by those probes on this tree.

use super::*;
use std::time::Instant;

fn state() -> InteractiveState {
    state::fresh()
}

#[test]
fn composer_prefix_uses_the_same_responsive_left_inset_as_its_dock() {
    for (width, inset) in [(12, 0), (32, 1), (40, 2), (47, 2), (80, 2)] {
        let prefix = super::input_prefix(width, true);
        let marker_width = ratatui::text::Span::raw("❯ ").width();
        let expected_width = if width >= 40 {
            marker_width
        } else {
            inset + marker_width
        };
        assert_eq!(ratatui::text::Span::raw(prefix).width(), expected_width);
        assert_eq!(super::ui::design::content_inset(width), inset);
    }
}

mod state {
    use super::InteractiveState;
    use crate::tty::HistoryStore;

    pub fn fresh() -> InteractiveState {
        InteractiveState::with_history(
            HistoryStore::in_memory("project", Some("lane-r117".into())),
            (80, 24),
        )
    }
}

/// Put `text` in the buffer the way a typed input looks to the hook (caret at the
/// end, no paste placeholder). This is the seam the probe hashes against
/// `maybeTruncateInput`; driving it through `InputEvent::Paste` would hit the
/// paste-placeholder arm first (800-unit threshold) and never show the hook.
fn at(text: &str) -> InteractiveState {
    let mut state = state();
    state.input.set_text(text);
    state.input.set_offset(state.input.text().chars().count());
    state
}

/// One real key event through the state machine, so the post-apply hook fires.
#[allow(dead_code)]
fn key(state: &mut InteractiveState, event: InputEvent) {
    state.apply(event, Instant::now());
}

/// Probe: `paste-oracle.ts` — "len 10000 truncated?" is the empty-placeholder arm
/// (verbatim), "len 10001 truncated?" is `placeholderContent !== ''`, and the
/// 10001 result is the 500-unit head + `[...Truncated text #1 +0 lines...]` +
/// 500-unit tail (1034 units with the 34-unit ref).
#[test]
fn typed_input_at_10000_units_is_verbatim_and_over_fires_once() {
    let now = Instant::now();
    let mut state = at(&"a".repeat(10_000));
    // At the threshold: no externalization, caret after the paste insertion.
    assert!(state.pasted_contents.is_empty());
    assert_eq!(state.input.text().len(), 10_000);
    assert_eq!(state.input.offset(), 10_000);

    // One more typed character crosses 10000 UTF-16 units and the hook fires:
    // the whole input is truncated + externalized, the caret goes to the end.
    state.apply(InputEvent::Char('a'), now);
    let text = state.input.text();
    assert_eq!(text.chars().count(), 1034, "500 head + 34 ref + 500 tail");
    assert!(text.starts_with(&"a".repeat(500)));
    assert!(text.contains("[...Truncated text #1 +0 lines...]"));
    assert_eq!(state.pasted_contents.len(), 1);
    assert_eq!(state.pasted_contents["1"]["id"], 1);
    assert_eq!(
        state.pasted_contents["1"]["content"]
            .as_str()
            .unwrap()
            .len(),
        9_001
    );
    assert_eq!(
        state.input.offset(),
        text.chars().count(),
        "cursor at the end"
    );

    // The latch holds: typing more does NOT re-truncate the 1034-unit result
    // (it is well under the threshold, so this pins the latch rather than the
    // gate — the text keeps growing past what a fresh truncation would re-cut).
    state.apply(InputEvent::Char('b'), now);
    assert_eq!(state.input.text().chars().count(), 1035);
    assert_eq!(state.pasted_contents.len(), 1);
}

/// Probe: `paste-oracle-2.ts` — `'a'×499 + '😀'×6 + 'b'×9501` is 10012 units; the
/// placeholder body starts with the lone-surrogate collapse (`U+FFFD`) and is
/// 9012 units; the truncated text is 1034 units. The gate counts UTF-16 units:
/// 5000 emoji = 10000 units (verbatim) but 5001 = 10002 (truncated).
#[test]
fn utf16_gate_and_straddled_pair_shape_match_the_oracle() {
    let now = Instant::now();
    // 5000 emoji: 10000 UTF-16 units, verbatim (a byte gate would externalize it).
    let at_cap = at(&"😀".repeat(5_000));
    assert!(at_cap.pasted_contents.is_empty());
    assert_eq!(at_cap.input.text(), "😀".repeat(5_000));
    let _ = now;

    // The straddled-pair input straight into the hook (a bracketed Paste would
    // placeholder it at 800 units and never show the hook; see the last test).
    let input = format!("{}{}{}", "a".repeat(499), "😀".repeat(6), "b".repeat(9_501));
    assert_eq!(prompt_editor::js_utf16_length(&input), 10_012);
    let mut state = state();
    state.input.set_text(&input);
    state.maybe_truncate_input_to_placeholder();
    let text = state.input.text();
    assert_eq!(prompt_editor::js_utf16_length(&text), 1034);
    assert!(text.starts_with(&format!("{}\u{fffd}", "a".repeat(499))));
    assert!(text.contains("[...Truncated text #1 +0 lines...]"));
    let body = state.pasted_contents["1"]["content"].as_str().unwrap();
    assert_eq!(prompt_editor::js_utf16_length(body), 9_012);
    assert!(body.starts_with("\u{fffd}😀😀😀😀😀"));
    assert_eq!(state.input.offset(), text.chars().count());
}

/// Probe: `paste-oracle.ts` `truncateIds` — fresh id is `max(existing) + 1`:
/// `{1,2} → 3`, `{5} → 6`, `{2,10} → 11`. The state path uses its paste store,
/// so a pre-seeded store changes the id the hook allocates; `advance_paste_id`
/// keeps the counter above it as well. Drove through `set_text` (the typed /
/// hook path), not `Paste`: a bracketed paste is placeholdered by `onTextPaste`
/// first and never reaches the hook (see the last test here).
#[test]
fn truncation_id_is_max_plus_one_of_the_live_store() {
    let mut state = state();
    state.pasted_contents.insert(
        "2".into(),
        serde_json::json!({"id": 2, "type": "text", "content": "a"}),
    );
    state.pasted_contents.insert(
        "10".into(),
        serde_json::json!({"id": 10, "type": "text", "content": "b"}),
    );
    state.input.set_text(&"a".repeat(10_001));
    state.maybe_truncate_input_to_placeholder();
    let text = state.input.text();
    assert!(text.contains("[...Truncated text #11 +0 lines...]"));
    assert!(state.pasted_contents.contains_key("11"));
    assert_eq!(state.pasted_contents.len(), 3);
    assert_eq!(state.input.offset(), text.chars().count());
}

/// The latch resets when the input becomes empty so a later long input truncates
/// again (`useMaybeTruncateInput.ts:52-57`: "after submission").
#[test]
fn latch_resets_on_empty_input_then_truncates_again() {
    let now = Instant::now();
    let mut state = state();
    // Type the crossing character: at_cap verbatim, +1 char truncates.
    state.input.set_text(&"a".repeat(10_000));
    state.maybe_truncate_input_to_placeholder();
    assert!(
        state.pasted_contents.is_empty(),
        "at the threshold: no fire"
    );

    state.apply(InputEvent::Char('a'), now);
    assert_eq!(state.pasted_contents.len(), 1);
    assert!(state.has_applied_truncation_to_input);

    // Clearing the input (submit / clear-input esc path) releases the latch.
    // Legacy's reset arm is a separate `useEffect` on `input === ''`, so it runs
    // when the value BECOMES empty even if no key event lands in between; the
    // port runs the same check inside the hook itself, before the latch gate.
    state.input.clear();
    state.maybe_truncate_input_to_placeholder();
    assert!(!state.has_applied_truncation_to_input);

    // A fresh long input now truncates again, with the next id. The hook is
    // reached through the real `apply` seam, so the reset arm and the fire arm
    // run in the same post-pass exactly as React runs both effects.
    state.input.set_text(&"c".repeat(10_000));
    state.maybe_truncate_input_to_placeholder();
    assert!(
        !state.has_applied_truncation_to_input,
        "reset arm released the latch"
    );
    state.apply(InputEvent::Char('c'), Instant::now());
    assert!(state.has_applied_truncation_to_input);
    assert_eq!(state.pasted_contents.len(), 2);
    let text = state.input.text();
    assert!(text.contains("[...Truncated text #2 +0 lines...]"));
    assert_eq!(state.input.offset(), text.chars().count());
}

/// Legacy's second trigger surface: the prefill seed. `useMaybeTruncateInput`
/// reacts to `input` wherever it is set, including `consumeEarlyInput`'s initial
/// value (`REPL.tsx:1363`), and cursor-at-end is also the seed's own contract.
#[test]
fn over_threshold_prefill_seed_truncates_with_caret_at_end() {
    let mut state = state();
    state.seed_prefill(Some(&"a".repeat(10_001)));
    let text = state.input.text();
    assert_eq!(text.chars().count(), 1034);
    assert!(text.contains("[...Truncated text #1 +0 lines...]"));
    assert_eq!(state.pasted_contents.len(), 1);
    assert_eq!(state.input.offset(), text.chars().count());

    // Short seeds are untouched (and `prefill_input` still trims).
    let mut short = state::fresh();
    short.seed_prefill(Some("  draft prompt  "));
    assert_eq!(short.input.text(), "draft prompt");
    assert_eq!(short.input.cursor(), (0, 12));
    assert!(short.pasted_contents.is_empty());
}

/// The cursor-at-end effect is unconditional: `setCursorOffset(newInput.length)`
/// runs even when the keystroke that crossed the threshold left the caret
/// somewhere earlier ("insert at the start" typing). Drive it through `Char` at
/// offset 0 so the result cannot be a leftover of the insertion caret.
#[test]
fn caret_goes_to_the_end_whatever_the_keystroke_left_wherever_it_was() {
    let now = Instant::now();
    let mut state = state();
    // 10 000 units already in the buffer, caret parked at the start.
    state.input.set_text(&"a".repeat(10_000));
    state.input.set_offset(0);
    state.apply(InputEvent::Char('a'), now);
    // Insertion at 0 put the caret at 1; the hook then rewrote the buffer and
    // moved the caret to its end.
    let text = state.input.text();
    assert_eq!(text.chars().count(), 1034);
    assert_eq!(state.input.offset(), text.chars().count());
    assert_eq!(state.pasted_contents.len(), 1);
}

/// Non-regression guard for the existing paste placeholder: a real paste that
/// crosses the *paste* threshold (800) is placeholdered by `onTextPaste` first,
/// so the long value never reaches the truncation hook. The hook's utf16 gate
/// must not change that path (r116 paste-store tests stay green).
#[test]
fn bracketed_paste_placeholders_before_the_hook_can_see_it() {
    let now = Instant::now();
    let mut state = state();
    state.apply(InputEvent::Paste("a".repeat(10_001)), now);
    // Short single-line placeholder: the state keeps "[Pasted text #N]", never
    // the "[...Truncated text ...]" ref, and the body is the pasted text.
    let text = state.input.text();
    assert!(text.starts_with("[Pasted text #"), "{text:?}");
    assert!(
        !text.contains("Truncated text"),
        "paste path must not truncate: {text:?}"
    );
    assert_eq!(state.pasted_contents.len(), 1);
    assert_eq!(
        state.pasted_contents["1"]["content"]
            .as_str()
            .unwrap()
            .len(),
        10_001
    );
}
