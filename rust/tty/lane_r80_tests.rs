//! LANE-TUI r80: keyboard / editing parity tests.
//!
//! Each test here drives the REAL editor state machine
//! ([`super::InteractiveState`]) through [`super::InteractiveState::apply`] and
//! asserts the resulting buffer text plus the caret offset. Nothing is
//! asserted against pixels: this repo has no PTY dev-dependency, so the claim
//! under test is the state-machine contract, not a terminal screenshot.
//!
//! Legacy references are to `src/hooks/useTextInput.ts` and
//! `src/utils/Cursor.ts` in the retained TypeScript tree, which is the
//! behavioural oracle.

use super::*;
use std::time::Instant;

fn state() -> InteractiveState {
    InteractiveState::with_history(
        HistoryStore::in_memory("project", Some("lane-r80".into())),
        (80, 24),
    )
}

fn control(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::CONTROL)
}

fn alt(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::ALT)
}

fn plain(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn at(text: &str, offset: usize) -> InteractiveState {
    let mut state = state();
    state.apply(InputEvent::Paste(text.into()), Instant::now());
    state.input.set_offset(offset);
    state
}

// ---------------------------------------------------------------------------
// Modified arrows are WORD motion, not character motion
// (`useTextInput.ts:319-322`)
// ---------------------------------------------------------------------------

/// Legacy's two top-most arrow arms:
/// ```
/// case key.leftArrow && (key.ctrl || key.meta || key.fn):
///   return () => cursor.prevWord()
/// case key.rightArrow && (key.ctrl || key.meta || key.fn):
///   return () => cursor.nextWord()
/// ```
/// They precede the plain `key.leftArrow`/`key.rightArrow` cases, so a
/// modified arrow never reaches the one-character move. Before this lane the
/// port mapped every arrow to `Left`/`Right` and the modifier was dropped, so
/// alt+left moved one character - the exact chord most terminals emit for word
/// motion.
#[test]
fn ctrl_and_alt_arrows_move_by_word_not_by_character() {
    let now = Instant::now();
    let mut state = at("alpha beta gamma", 0);

    // ctrl+right from the buffer start lands on the second word's start.
    assert_eq!(
        state.map_key(&control(KeyCode::Right)),
        InputEvent::WordRight
    );
    state.apply(InputEvent::WordRight, now);
    assert_eq!(state.input.offset(), 6);
    state.apply(InputEvent::WordRight, now);
    assert_eq!(state.input.offset(), 11);
    // At the last word start, one more ctrl+right goes to the buffer end
    // (`Cursor.ts:561-579`: no further word start -> `text.length`).
    state.apply(InputEvent::WordRight, now);
    assert_eq!(state.input.offset(), 16);

    // alt+left mirrors it back, and stops at 0 rather than underflowing.
    assert_eq!(state.map_key(&alt(KeyCode::Left)), InputEvent::WordLeft);
    state.apply(InputEvent::WordLeft, now);
    assert_eq!(state.input.offset(), 11);
    state.apply(InputEvent::WordLeft, now);
    assert_eq!(state.input.offset(), 6);
    state.apply(InputEvent::WordLeft, now);
    assert_eq!(state.input.offset(), 0);
    state.apply(InputEvent::WordLeft, now);
    assert_eq!(state.input.offset(), 0, "prevWord at the start stays put");
    assert_eq!(state.input.text(), "alpha beta gamma", "motion never edits");
}

/// The other half of the same guard: a BARE arrow is still one character, and
/// shift+arrow is NOT word motion because legacy's guard is exactly
/// `ctrl || meta || fn` - shift alone falls through to `cursor.left()`.
#[test]
fn bare_arrows_stay_character_moves_and_shift_alone_is_not_word_motion() {
    let now = Instant::now();
    let mut state = at("alpha beta", 6);

    assert_eq!(state.map_key(&plain(KeyCode::Left)), InputEvent::Left);
    state.apply(InputEvent::Left, now);
    assert_eq!(state.input.offset(), 5, "one character, not one word");

    assert_eq!(state.map_key(&plain(KeyCode::Right)), InputEvent::Right);
    state.apply(InputEvent::Right, now);
    assert_eq!(state.input.offset(), 6);

    // shift+arrow: legacy has no such binding and its guard excludes shift,
    // so this stays a character move.
    let shift_left = KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT);
    assert_eq!(state.map_key(&shift_left), InputEvent::Left);
    state.apply(InputEvent::Left, now);
    assert_eq!(state.input.offset(), 5);
}

/// ctrl+left/right in legacy are the SAME word motion (`key.ctrl` is in the
/// guard); a terminal that has no alt modifier still gets word motion.
#[test]
fn ctrl_arrow_is_word_motion_too() {
    let now = Instant::now();
    let mut state = at("one two", 0);
    state.apply(InputEvent::WordRight, now);
    assert_eq!(state.input.offset(), 4);
    state.apply(InputEvent::WordLeft, now);
    assert_eq!(state.input.offset(), 0);
}

// ---------------------------------------------------------------------------
// Plain backspace takes the token path before the character delete
// (`useTextInput.ts:322-326`)
// ---------------------------------------------------------------------------

/// `case key.backspace: return key.meta || key.ctrl ? killWordBefore
///   : () => cursor.deleteTokenBefore() ?? cursor.backspace()`
///
/// The unmodified key is the same cascade as ctrl+h. The port used to run a
/// bare `backspace()` here, so a pasted-text chip had to be removed with
/// ctrl+h while the key every terminal actually sends ate it character by
/// character.
#[test]
fn plain_backspace_removes_a_chip_whole_and_falls_back_to_one_character() {
    let now = Instant::now();
    let mut state = state();
    state.apply(InputEvent::Paste("abc".into()), now);
    state.apply(InputEvent::Backspace, now);
    assert_eq!(state.input.text(), "ab", "no token: one character");
    assert_eq!(state.input.offset(), 2);

    // A `[Pasted text #N]` reference ending at the caret goes whole, and only
    // the reference: the space before the bracket is the required `(^|\s)`
    // boundary in `Cursor.deleteTokenBefore` (`Cursor.ts:958-961`), not part
    // of the token.
    state.apply(InputEvent::Paste(" [Pasted text #7]".into()), now);
    assert_eq!(state.input.text(), "ab [Pasted text #7]");
    state.apply(InputEvent::Backspace, now);
    assert_eq!(state.input.text(), "ab ");
    assert_eq!(state.input.offset(), 3);
}

/// `Cursor.deleteTokenBefore` only fires at a word boundary: a mid-word
/// backspace must stay a plain character delete. The caret sits just before
/// the closing `]`, so the character AFTER it is not whitespace and the token
/// branch declines (`Cursor.ts:944-947`).
#[test]
fn plain_backspace_mid_word_is_a_character_delete() {
    let now = Instant::now();
    let text = "ab [Pasted text #7]";
    assert_eq!(text.chars().count(), 19);
    let mut state = at(text, 18);
    state.apply(InputEvent::Backspace, now);
    assert_eq!(
        state.input.text(),
        "ab [Pasted text #]",
        "one character, not the reference"
    );
    assert_eq!(state.input.offset(), 17);
}

// ---------------------------------------------------------------------------
// ctrl+h is NOT a kill key for kill-ring accumulation
// (`isKillKey`, `useTextInput.ts:412-421`)
// ---------------------------------------------------------------------------

/// `isKillKey` is exactly `ctrl+k`, `ctrl+u`, `ctrl+w` and
/// meta+backspace/delete. ctrl+h removes a token or a character but is not in
/// that list, so legacy's `onInput` resets `lastActionWasKill` before it runs:
/// `ctrl+w`, `ctrl+h`, `ctrl+w` is TWO ring entries, not one.
///
/// The port used to exempt `BackspaceToken` and merged them.
#[test]
fn ctrl_h_breaks_the_kill_accumulation_run() {
    let now = Instant::now();
    let mut state = state();
    state.apply(InputEvent::Paste("alpha beta gamma".into()), now);
    let ctrl_w = control(KeyCode::Char('w'));
    let ctrl_h = control(KeyCode::Char('h'));
    assert_eq!(state.map_key(&ctrl_w), InputEvent::KillWordBefore);
    assert_eq!(state.map_key(&ctrl_h), InputEvent::BackspaceToken);

    state.apply(InputEvent::KillWordBefore, now); // kills "gamma"
    assert_eq!(state.input.text(), "alpha beta ");
    state.apply(InputEvent::BackspaceToken, now); // kills the space char
    assert_eq!(state.input.text(), "alpha beta");
    state.apply(InputEvent::KillWordBefore, now); // kills "beta"
    assert_eq!(state.input.text(), "alpha ");

    assert_eq!(
        state.kill_ring.len(),
        2,
        "ctrl+h is not a kill key, so it starts a new entry"
    );
    assert_eq!(state.kill_ring.last_kill(), "beta");
    assert_eq!(state.kill_ring.item(1), "gamma");
}

/// The contrast that proves the rule is key-class, not text-class: two ctrl+w
/// in a row with NOTHING between them still coalesce.
#[test]
fn consecutive_ctrl_w_still_coalesces_into_one_entry() {
    let now = Instant::now();
    let mut state = state();
    state.apply(InputEvent::Paste("alpha beta".into()), now);
    state.apply(InputEvent::KillWordBefore, now);
    state.apply(InputEvent::KillWordBefore, now);
    assert_eq!(state.input.text(), "");
    assert_eq!(state.kill_ring.len(), 1);
    assert_eq!(state.kill_ring.last_kill(), "alpha beta");
}

// ---------------------------------------------------------------------------
// Word-character rules the kills and motions share
// ---------------------------------------------------------------------------

/// The word segmenter is `Intl.Segmenter`-shaped, not ASCII: `well-known` is
/// two words (the hyphen is WB999), `don't` is one (the apostrophe is
/// MidNumLet), and `a:b` is one (the colon is MidLetter). ctrl+w must agree
/// with alt+b, because legacy routes both through the same `prevWord()`.
#[test]
fn word_motion_and_kill_agree_on_the_segmenter_boundaries() {
    for (text, offset, expected) in [
        ("well-known", 10usize, 5usize),
        ("don't", 5, 0),
        ("a:b", 3, 0),
        ("foo_bar", 7, 0),
        ("one two", 7, 4),
    ] {
        let now = Instant::now();
        let mut state = at(text, offset);
        state.apply(InputEvent::WordLeft, now);
        assert_eq!(
            state.input.offset(),
            expected,
            "alt+b on {text:?} from {offset}"
        );

        let mut killed = at(text, offset);
        let removed = killed.input.kill_word_before();
        assert_eq!(
            killed.input.offset(),
            expected,
            "ctrl+w on {text:?} from {offset} agrees with alt+b"
        );
        assert_eq!(
            removed,
            text[expected..offset].to_string(),
            "the kill returns exactly the span it removed on {text:?}"
        );
    }
}

/// `deleteWordAfter` (`Cursor.ts:971-978`) uses the same `nextWord()`, and
/// alt+d deliberately does NOT push to the kill ring - legacy's `handleMeta`
/// calls it bare (`useTextInput.ts:240-244`), unlike the ctrl kills.
#[test]
fn alt_d_deletes_forward_without_touching_the_kill_ring() {
    let now = Instant::now();
    let mut state = at("alpha beta gamma", 6);
    assert_eq!(
        state.map_key(&alt(KeyCode::Char('d'))),
        InputEvent::DeleteWordAfter
    );
    state.apply(InputEvent::DeleteWordAfter, now);
    assert_eq!(state.input.text(), "alpha gamma", "removes `beta `");
    assert_eq!(state.input.offset(), 6);
    assert!(
        state.kill_ring.is_empty(),
        "alt+d is not a kill key and never pushes"
    );

    // At the end of the buffer it is a no-op, not a panic or an underflow.
    state.input.set_offset(state.input.text().chars().count());
    state.apply(InputEvent::DeleteWordAfter, now);
    assert_eq!(state.input.text(), "alpha gamma");
}

// ---------------------------------------------------------------------------
// ctrl+y / alt+y ride on the ring the kills above fill
// ---------------------------------------------------------------------------

/// The full readline cycle end to end: kill with ctrl+w, yank it back with
/// ctrl+y, then rotate to an older kill with alt+y. Asserts text AND caret
/// because `recordYank`/`updateYankLength` drive where the next pop splices.
#[test]
fn ctrl_y_restores_a_ctrl_w_kill_and_alt_y_rotates_in_place() {
    let now = Instant::now();
    let mut state = at("alpha beta", 10);

    // Two separate kills: "beta", then (after a breaking keystroke) "alpha ".
    state.apply(InputEvent::KillWordBefore, now); // -> "alpha "
    state.apply(InputEvent::Char('X'), now); // breaks accumulation
    state.apply(InputEvent::KillWordBefore, now); // -> "alpha "
    assert_eq!(state.input.text(), "alpha ");
    assert_eq!(state.kill_ring.len(), 2);

    state.apply(InputEvent::Yank, now);
    assert_eq!(state.input.text(), "alpha X");
    assert_eq!(state.input.offset(), 7, "caret after the yank");

    state.apply(InputEvent::YankPop, now);
    assert_eq!(
        state.input.text(),
        "alpha beta",
        "the previous yank is replaced, not appended"
    );
    assert_eq!(state.input.offset(), 10);

    // Rotating again wraps back to the newest entry over the SAME span.
    state.apply(InputEvent::YankPop, now);
    assert_eq!(state.input.text(), "alpha X");
    assert_eq!(state.input.offset(), 7);
}

/// An empty ring makes ctrl+y a no-op rather than inserting nothing and
/// clearing the suggestion row (`Cursor.ts:198-207` returns `cursor`).
#[test]
fn ctrl_y_on_an_empty_ring_changes_nothing() {
    let now = Instant::now();
    let mut state = at("keep", 4);
    assert!(state.kill_ring.is_empty());
    state.apply(InputEvent::Yank, now);
    assert_eq!(state.input.text(), "keep");
    assert_eq!(state.input.offset(), 4);
}

/// A yank typed at a mid-buffer caret splices at that caret, not at the end.
#[test]
fn ctrl_y_inserts_at_the_caret_not_at_the_end() {
    let now = Instant::now();
    let mut state = at("[]", 1);
    state.input.set_text("beta");
    state.input.set_offset(4);
    state.apply(InputEvent::KillWordBefore, now);
    assert_eq!(state.input.text(), "");
    assert_eq!(state.kill_ring.last_kill(), "beta");

    state.input.set_text("[]");
    state.input.set_offset(1);
    state.apply(InputEvent::Yank, now);
    assert_eq!(state.input.text(), "[beta]");
    assert_eq!(state.input.offset(), 5);
}
