//! The emacs-style kill ring behind the readline editing keys.
//!
//! Port of `src/utils/Cursor.ts:9-111`. Legacy keeps the ring in module
//! scope ("global state that shares one kill ring across all input fields",
//! `:11-13`); this port hangs it off [`super::InteractiveState`], which is the
//! single owner of the prompt buffer, so it is still one ring per session.
//!
//! Semantics, each pinned to the legacy line it came from:
//!
//! * **Bounded**: `KILL_RING_MAX_SIZE = 10` (`:14`). A new entry is
//!   `unshift`ed to the front and `pop()`ped off the back past ten (`:41-45`),
//!   so index 0 is the most recent kill.
//! * **Consecutive kills coalesce** (`:33-40`): while `lastActionWasKill` is
//!   set and the ring is non-empty, `pushToKillRing` folds the new text into
//!   `killRing[0]` instead of adding an entry — `'prepend'` gives
//!   `text + killRing[0]`, `'append'` gives `killRing[0] + text`. The
//!   directions are what makes `ctrl+u`/`ctrl+w` (kills behind the caret)
//!   accumulate in front of the earlier text while `ctrl+k` accumulates after.
//! * **The flag is a keystroke-class flag, not a text flag**
//!   (`src/hooks/useTextInput.ts:461-465`): legacy clears it before
//!   `mapKey` for every keystroke that is not a kill key (`isKillKey`,
//!   `:412-421` — ctrl+k/u/w and meta+backspace/delete). So `ctrl+w ctrl+w`
//!   is ONE entry while `ctrl+w`, a typed character, `ctrl+w` is two. That
//!   reset is the caller's job ([`KillRing::reset_accumulation`]); this type
//!   only implements the coalescing half, exactly as `Cursor.ts` does.
//! * **An empty kill is a no-op** (`:29` `if (text.length > 0)`): it adds no
//!   entry AND leaves `lastActionWasKill` alone, so a kill that removed
//!   nothing does not break a coalescing run.
//! * **`yank-pop` rotates** (`:91-103`): `killRingIndex` advances modulo the
//!   ring length and the *rotation* is the state, so repeated alt+y walks the
//!   ring. It returns the previous yank's `{start, length}` so the caller can
//!   splice the new text over the old one, then [`KillRing::update_yank_length`]
//!   records the new width. It declines unless the last action was a yank and
//!   there is more than one entry (`:86-97`).

/// `KILL_RING_MAX_SIZE` (`src/utils/Cursor.ts:14`).
pub const KILL_RING_MAX_SIZE: usize = 10;

/// Which end of `killRing[0]` a kill folds into (`Cursor.ts:28`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KillDirection {
    /// `killRing[0] = text + killRing[0]` — `ctrl+u` / `ctrl+w`
    /// (`useTextInput.ts:186-196` pass `'prepend'`).
    Prepend,
    /// `killRing[0] = killRing[0] + text` — `ctrl+k` (`useTextInput.ts:180-184`
    /// passes `'append'`).
    Append,
}

/// The result of [`KillRing::yank_pop`]: the text to insert and the span of the
/// PREVIOUS yank it replaces (`Cursor.ts:91-103`, consumed by
/// `useTextInput.ts:212-223`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct YankPop {
    pub text: String,
    pub start: usize,
    pub length: usize,
}

/// The kill ring and the two pieces of yank bookkeeping that live beside it.
///
/// All offsets are character offsets into the prompt buffer, matching the rest
/// of [`super::MultiLineInput`]; legacy counts UTF-16 code units because its
/// buffer is a JS string. The two only disagree above the BMP, and the port's
/// editor is character-indexed throughout.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KillRing {
    /// `killRing` (`Cursor.ts:15`), newest first.
    entries: Vec<String>,
    /// `killRingIndex` (`:16`) — the rotation cursor `yank-pop` advances.
    index: usize,
    /// `lastActionWasKill` (`:17`).
    last_action_was_kill: bool,
    /// `lastYankStart` (`:22`).
    yank_start: usize,
    /// `lastYankLength` (`:23`).
    yank_length: usize,
    /// `lastActionWasYank` (`:24`).
    last_action_was_yank: bool,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl KillRing {
    pub fn new() -> Self {
        Self::default()
    }

    /// `pushToKillRing` (`Cursor.ts:26-49`).
    ///
    /// Folds into the newest entry when the previous action was a kill,
    /// otherwise pushes a new one and evicts the oldest past
    /// [`KILL_RING_MAX_SIZE`]. Empty text is a no-op, including the flags.
    pub fn push(&mut self, text: &str, direction: KillDirection) {
        if text.is_empty() {
            // `Cursor.ts:29` — the whole body is inside `if (text.length > 0)`.
            return;
        }
        if self.last_action_was_kill && !self.entries.is_empty() {
            // `Cursor.ts:33-40`: accumulate with the most recent kill.
            let newest = &mut self.entries[0];
            match direction {
                KillDirection::Prepend => {
                    let combined = format!("{text}{newest}");
                    *newest = combined;
                }
                KillDirection::Append => newest.push_str(text),
            }
        } else {
            self.entries.insert(0, text.to_owned());
            if self.entries.len() > KILL_RING_MAX_SIZE {
                self.entries.pop();
            }
        }
        self.last_action_was_kill = true;
        // `Cursor.ts:46-47`: killing new text breaks the yank-pop chain.
        self.last_action_was_yank = false;
    }

    /// `getLastKill` (`Cursor.ts:51-53`): `killRing[0] ?? ''`.
    pub fn last_kill(&self) -> &str {
        self.entries.first().map(String::as_str).unwrap_or("")
    }

    /// `getKillRingItem` (`Cursor.ts:55-61`), normalised modulo the length.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn item(&self, index: usize) -> &str {
        if self.entries.is_empty() {
            return "";
        }
        self.entries
            .get(index % self.entries.len())
            .map(String::as_str)
            .unwrap_or("")
    }

    /// `getKillRingSize` (`Cursor.ts:63-65`).
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// `clearKillRing` (`Cursor.ts:67-73`) — resets the ring and both flags.
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// `resetKillAccumulation` (`Cursor.ts:75-77`): clears ONLY the coalescing
    /// flag, leaving the ring intact. Legacy calls it before every keystroke
    /// that is not a kill key (`useTextInput.ts:461-465`).
    pub fn reset_accumulation(&mut self) {
        self.last_action_was_kill = false;
    }

    /// `recordYank` (`Cursor.ts:79-85`): remembers where the yanked text went
    /// and re-arms `yank-pop` at the head of the ring.
    pub fn record_yank(&mut self, start: usize, length: usize) {
        self.yank_start = start;
        self.yank_length = length;
        self.last_action_was_yank = true;
        self.index = 0;
    }

    /// `canYankPop` (`Cursor.ts:86-88`).
    ///
    /// Kept although [`Self::yank_pop`] inlines the same gate: the
    /// only callers are tests — this module's yank-pop chain tests and the
    /// orchestrator's `a_non_yank_keystroke_breaks_the_yank_pop_chain`
    /// (`rust/tty.rs:32053`). Removing it needs that test rewired first.
    pub fn can_yank_pop(&self) -> bool {
        self.last_action_was_yank && self.entries.len() > 1
    }

    /// `yankPop` (`Cursor.ts:90-103`).
    ///
    /// Advances the rotation first, then reports the new text together with
    /// the span of the yank it replaces. Returns `None` unless the previous
    /// action was a yank and the ring holds more than one entry.
    pub fn yank_pop(&mut self) -> Option<YankPop> {
        if !self.last_action_was_yank || self.entries.len() <= 1 {
            return None;
        }
        self.index = (self.index + 1) % self.entries.len();
        let text = self.entries[self.index].clone();
        Some(YankPop {
            text,
            start: self.yank_start,
            length: self.yank_length,
        })
    }

    /// `updateYankLength` (`Cursor.ts:105-107`) — the replacement is a
    /// different width, so the next `yank-pop` must splice the right span.
    pub fn update_yank_length(&mut self, length: usize) {
        self.yank_length = length;
    }

    /// `resetYankState` (`Cursor.ts:109-111`): breaks the yank-pop chain
    /// without touching the ring. Legacy calls it for every non-yank
    /// keystroke (`useTextInput.ts:467-470`).
    pub fn reset_yank_state(&mut self) {
        self.last_action_was_yank = false;
    }

    /// Test/diagnostics view of the whole ring, newest first.
    pub fn entries(&self) -> &[String] {
        &self.entries
    }
}

/// The character class a double-click selection run belongs to.
///
/// Direct port of `charClass` (`src/ink/selection.ts:151-155`): class 0 is
/// a space (or the empty spacer/gap cell), class 1 is a WORD_CHAR — legacy's
/// iTerm2 word set (`src/ink/selection.ts:147-149` —
/// `/[\p{L}\p{N}_/.\-+~\\]/u`), which treats `/`, `.`, `-`, `+`, `~`, `\`
/// and `_` as word-part so a path like `/usr/bin/bash` or
/// `~/.codeness/config.json` double-clicks as one run — and class 2 is every
/// other character (punctuation, tabs, marks). A class change is a word
/// boundary, so double-clicking `foo` selects `foo`, `->` selects `->`,
/// and spaces select the whitespace run (`:145-149`).
///
/// `c` is the cell's character as a single `char` (the Rust screen is
/// `char`-indexed, so a grapheme cluster arrives as its first scalar —
///
/// the port's editor is character-indexed throughout, matching
/// [`KillRing`]'s offset convention); legacy tested the whole grapheme
/// string against the regex, which only matches single-scalar graphemes,
/// so the two agree on every input that matters here. The combining-mark
/// probe (`U+0301` combining acute — class 2, not 1) pins the
/// `\p{L}\p{N}` range: Rust's `is_alphanumeric` is `L | N`, and a
/// combining mark is category `Mn`, so it must NOT be class 1.
///
/// This is the selection-side twin of the vim word sets
/// ([`super::vim`]'s `is_vim_word_char` is `[\p{L}\p{N}\p{M}_]` and
/// deliberately different): selection word-char includes `/`, `.`, `-`,
/// `+`, `~` and `\` but NOT the `\p{M}` marks vim's has.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn char_class(c: char) -> u8 {
    if c == ' ' {
        // `c === ' ' || c === ''` (`selection.ts:152`): the empty string
        // is the spacer/gap cell, which has no `char` in the port.
        return 0;
    }
    if is_selection_word_char(c) { 1 } else { 2 }
}

/// WORD_CHAR (`src/ink/selection.ts`, probed byte-for-byte under bun at
/// `.tmp-vim-probe/cc-probe.mjs`): `[\p{L}\p{N}_/.\-+~\\]`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn is_selection_word_char(c: char) -> bool {
    // `\p{L}\p{N}` — Rust's `is_alphanumeric` is exactly `L | N`.
    c.is_alphanumeric()
        // The literal set ` _ / . - + ~ \`.
        || matches!(c, '_' | '/' | '.' | '-' | '+' | '~' | '\\')
}


































































































































































































 
