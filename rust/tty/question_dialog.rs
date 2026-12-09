//! The interactive `AskUserQuestion` prompt.
//!
//! Ported from `src/components/permissions/AskUserQuestionPermissionRequest/`
//! (`AskUserQuestionPermissionRequest.tsx`, `QuestionView.tsx`,
//! `SubmitQuestionsView.tsx`, `use-multiple-choice-state.ts`) and installed as
//! the production [`QuestionResponder`] by `ToolRegistry::discover` for
//! interactive sessions. A non-interactive run installs nothing and the tool
//! keeps its "requires an interactive answer source" bail.
//!
//! # What the dialog reproduces
//!
//! * One question at a time, 1-4 questions and 2-4 options (the tool's own
//!   [`parse_questions`](crate::tools::ask_user) enforces the counts before the
//!   responder is called).
//! * Up/Down move between the options; digits `1..=n` jump to (or, in a
//!   multiSelect question, toggle) option `n`. Legacy's `Select` does both
//!   (`src/components/CustomSelect/use-select-input.ts:241-281`).
//! * Enter selects the focused row. A single question that is single-select
//!   auto-submits — legacy's `handleQuestionAnswer` submits immediately when
//!   `questions.length === 1 && !isMultiSelect`
//!   (`AskUserQuestionPermissionRequest.tsx:442-450`).
//! * Space toggles the focused option in a multiSelect question
//!   (`use-multi-select-state.ts:354-381`); Enter toggles too, and the extra
//!   `Submit`/`Next` row (legacy's `submitButtonText`,
//!   `QuestionView.tsx:299-312`) advances when focused.
//! * The automatic last row is "Other", an inline text field. Its text becomes
//!   the answer for a single-select question, or the final comma-separated part
//!   of a multiSelect answer (`handleQuestionAnswer`, `:423-452`). The same text
//!   is returned as the question's `notes` annotation
//!   (`submitAnswers`, `:381-397`). While Other is focused every printing key
//!   types literally — Space included — because legacy's multi-select handler
//!   lets every non-navigation key fall through to the focused input
//!   (`use-multi-select-state.ts:253-265`), and editing the text also selects
//!   or deselects the Other value (`:217-244`).
//! * Left/Right and Tab/Shift+Tab move between questions, the `Tabs` bindings
//!   `QuestionView` mounts (`:484-536`).
//! * Down from the last row focuses the footer's "Chat about this" action
//!   (`QuestionView.tsx:271-389`), rendered as the numbered row legacy draws
//!   below the select. Enter on it rejects the call with the
//!   legacy feedback paragraph (`handleRespondToClaude`,
//!   `AskUserQuestionPermissionRequest.tsx:292-330`) so the model can
//!   reformulate; Esc still cancels. Up from the first option wraps to the
//!   last option row — Other — which is the `Select`'s own focus wrap
//!   (`use-select-navigation.ts:128-136`); the footer is not part of it.
//! * In a multiSelect question, plain `j`/`k` move focus like Down/Up
//!   (`use-multi-select-state.ts:292-345`). Single-select's `Select` binds
//!   only arrows and Ctrl+P/N, so letters stay inert there. While Other is
//!   focused they type literally in both modes.
//! * Esc cancels. Legacy's cancel path calls `toolUseConfirm.onReject()`
//!   (`:267-290`), i.e. the tool call fails rather than returning an empty
//!   answer; [`ask`] bails with the same refusal the test responder uses.
//! * After the last answer the submit view lists the answers and warns when
//!   some question is unanswered (`SubmitQuestionsView.tsx:56-75`); Enter on
//!   "Submit answers" returns them, Enter on (or Esc from) "Cancel" cancels.
//!
//! # Preview pane
//!
//! Legacy renders an option's `preview` in a bordered monospace box
//! (`PreviewBox.tsx`) whenever the focused option carries one, and only for
//! single-select questions (`QuestionView.tsx:235`). The content is passed
//! through `applyMarkdown` — for BOTH the `markdown` and `html` preview formats;
//! of the two, only HTML is validated (`validateHtmlPreview`,
//! `AskUserQuestionTool.tsx:247-265`). This port reuses
//! [`super::markdown::styled_rows_at_width`], the same renderer the transcript
//! uses for assistant messages, so headings, emphasis, code spans, list
//! markers, blockquote bars and tables carry their markdown styling. HTML
//! previews render as their source text, which is what legacy's
//! `applyMarkdown` produces too: it does not parse HTML either. Clipping and
//! the truncation bar follow `PreviewBox.tsx:99-152`. The validation gate in
//! `ask_user::execute` stays unchanged.
//!
//! # Row accounting
//!
//! Same rule as [`super::approval_dialog`]: [`QuestionDialog::render`] builds one
//! buffer. In an owned session the dialog replaces the transient overlay through
//! the absolute session painter, so resize never relies on the old cursor or row
//! count. The line-oriented fallback paints below the live band and walks back
//! over exactly its own rows.
//!
//! # Keys a test cannot prove
//!
//! The tests below drive constructed [`KeyEvent`]s, which proves the mapping
//! from crossterm codes to answers, not that a real console delivers them. No
//! PTY test was run for this dialog; the PTY harness (`crate::pty`,
//! `tests/tui_pty_acceptance.rs`) covers the shell's turn loop, not this
//! responder. The shipped CLI's install call is `main.rs`'s, and the plan-mode
//! "Skip interview" footer has no analogue here because the responder receives
//! no permission mode.
use std::io::{self, Write};
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, bail};
use crossterm::{
    cursor::{MoveTo, MoveToColumn, MoveUp},
    event::{Event, KeyCode, KeyEvent, KeyEventKind},
    queue,
    terminal::{Clear, ClearType, disable_raw_mode, enable_raw_mode, size as terminal_size},
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Widget},
};

use super::{
    InputEvent, busy_turn::DialogPause, colour, interactive_terminal_available, map_key, theme, ui,
};
use crate::tools::{Annotation, Question, QuestionAnswers, QuestionResponder};

/// The label legacy gives the free-text row (`QuestionView.tsx:205-213`). The
/// internal value is `__other__`; the model only ever sees the typed text.
const OTHER_LABEL: &str = "Other";

/// The footer action legacy appends after the option list
/// (`QuestionView.tsx:334-369`).
const CHAT_ABOUT_THIS: &str = "Chat about this";

/// Legacy's rejection prefix when the user supplies feedback instead of
/// plain-cancelling (`REJECT_MESSAGE_WITH_REASON_PREFIX`, `messages.ts:214-215`;
/// `cancelAndAbort`, `PermissionContext.ts:154-175`). `ask` puts this in the
/// error the tool reports, which is the port's `is_error: true` result.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const REJECT_MESSAGE_WITH_REASON_PREFIX: &str = "The user doesn't want to proceed with this tool use. The tool use was rejected (eg. if it was a file edit, the new_string was NOT written to the file). To tell you how to proceed, the user said:\n";

/// Preview rows shown before truncation. Legacy's `PreviewBox` defaults to 20
/// but caps against the content area (`PreviewBox.tsx:99-123`); the port keeps a
/// smaller fixed budget because the option list shares the frame.
const MAX_PREVIEW_LINES: usize = 10;

/// Widest preview box, matching `PreviewBox`'s `minWidth` default plus borders.
const MAX_PREVIEW_WIDTH: usize = 72;

/// Narrowest box interior: `PreviewBox`'s `minWidth` is 40 columns including
/// the two borders and the space on each side.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const MIN_PREVIEW_INNER_WIDTH: usize = 36;

/// One question's editable state.
#[derive(Clone, Debug, Default)]
struct QuestionState {
    /// Focused row: `0..options.len()` are options, `options.len()` is "Other",
    /// and (multiSelect only) `options.len()+1` is the Submit/Next row.
    focus: usize,
    /// Committed single-select answer. `None` until Enter lands on a row with a
    /// usable value.
    answer: Option<String>,
    /// Multi-select answers in toggle order. Legacy's
    /// `use-multi-select-state` pushes on select and filters on deselect, so the
    /// order is the user's, not the option list's.
    selected: Vec<String>,
    /// Whether "Other" participates in a multiSelect answer. Single-select uses
    /// [`Self::answer`] and [`Self::other`] instead.
    other_selected: bool,
    /// Inline "Other" text. Typed only while the Other row is focused, exactly
    /// like legacy's `SelectInputOption`.
    other: String,
}

/// The dialog's outcome. `Pending` is not returned by [`drive`]/[`run`]; it is
/// the per-keystroke "still open" value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DialogOutcome {
    Pending,
    Answered(QuestionAnswers),
    /// "Chat about this": legacy rejects the tool call with this feedback so
    /// the model reformulates the question (`handleRespondToClaude`,
    /// `AskUserQuestionPermissionRequest.tsx:292-330`).
    Feedback(String),
    Cancelled,
}

/// The mutable dialog: the questions, the answers so far, and which screen is
/// showing. `index == questions.len()` is legacy's submit view.
pub struct QuestionDialog {
    questions: Vec<Question>,
    states: Vec<QuestionState>,
    index: usize,
    /// Focus in the submit view: 0 = "Submit answers", 1 = "Cancel".
    submit_focus: usize,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl QuestionDialog {
    pub fn new(questions: &[Question]) -> Self {
        Self {
            questions: questions.to_vec(),
            states: vec![QuestionState::default(); questions.len()],
            index: 0,
            submit_focus: 0,
        }
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn index(&self) -> usize {
        self.index
    }

    pub fn in_submit_view(&self) -> bool {
        self.index >= self.questions.len()
    }

    /// Legacy's `hideSubmitTab`: a single, single-select question auto-submits,
    /// so there is no review tab (`AskUserQuestionPermissionRequest.tsx:264`).
    fn hide_submit_tab(&self) -> bool {
        self.questions.len() == 1 && !self.questions[0].multi_select
    }

    /// Highest navigable index: the last question, or the submit view when it
    /// exists.
    fn max_index(&self) -> usize {
        if self.hide_submit_tab() {
            self.questions.len().saturating_sub(1)
        } else {
            self.questions.len()
        }
    }

    fn other_row(&self) -> Option<usize> {
        self.questions.get(self.index).map(|q| q.options.len())
    }

    /// The footer row. Legacy's footer sits below the whole `Select`, and Down
    /// from its last item focuses it (`onDownFromLastItem`,
    /// `QuestionView.tsx:298-312,334-389`). The submit row, when present,
    /// precedes it.
    fn footer_row(&self) -> Option<usize> {
        self.questions.get(self.index).map(|q| {
            if q.multi_select {
                q.options.len() + 2
            } else {
                q.options.len() + 1
            }
        })
    }

    fn other_focused(&self) -> bool {
        !self.in_submit_view() && self.other_row() == Some(self.states[self.index].focus)
    }

    fn footer_focused(&self) -> bool {
        !self.in_submit_view() && self.footer_row() == Some(self.states[self.index].focus)
    }

    fn move_focus(&mut self, delta: isize) {
        if self.in_submit_view() {
            self.submit_focus = (self.submit_focus as isize + delta).clamp(0, 1) as usize;
            return;
        }
        let footer = self.footer_row().unwrap_or(0);
        // The footer is not a `Select` row, so the select's own focus wraps
        // inside its option list (`use-select-navigation.ts:128-136`, "Wrap to
        // last item if at the beginning"). The last option is "Other"; a
        // multiSelect question's Submit button is a separate focus state
        // (`use-multi-select-state.ts:292-345`), not the wrap target.
        let last_row = footer.saturating_sub(1);
        let wrap_target = self.other_row().unwrap_or(0).min(last_row);
        let current = self.states[self.index].focus.min(footer);
        let next = if current == footer {
            if delta < 0 { last_row } else { footer }
        } else if delta < 0 {
            if current == 0 {
                wrap_target
            } else {
                current - 1
            }
        } else if current >= last_row {
            footer
        } else {
            current + 1
        };
        self.states[self.index].focus = next;
    }

    fn next_question(&mut self) {
        if self.index < self.max_index() {
            self.index += 1;
            if !self.in_submit_view() {
                self.states[self.index].focus = 0;
            } else {
                self.submit_focus = 0;
            }
        }
    }

    fn previous_question(&mut self) {
        if self.index > 0 {
            self.index -= 1;
            self.states[self.index].focus = 0;
        }
    }

    fn toggle_option(&mut self, option: usize) {
        let question = &self.questions[self.index];
        let Some(option) = question.options.get(option) else {
            return;
        };
        let state = &mut self.states[self.index];
        if let Some(position) = state
            .selected
            .iter()
            .position(|label| label == &option.label)
        {
            state.selected.remove(position);
        } else {
            state.selected.push(option.label.clone());
        }
    }

    /// Enter/Return in the question view.
    fn submit_key(&mut self) -> DialogOutcome {
        if self.in_submit_view() {
            return match self.submit_focus {
                0 => DialogOutcome::Answered(self.answers()),
                _ => DialogOutcome::Cancelled,
            };
        }
        let multi_select = self.questions[self.index].multi_select;
        let option_count = self.questions[self.index].options.len();
        let focus = self.states[self.index].focus;
        if focus == self.footer_row().unwrap_or(usize::MAX) {
            return DialogOutcome::Feedback(self.chat_feedback());
        }
        if multi_select {
            if focus < option_count {
                self.toggle_option(focus);
            } else if focus == option_count {
                let state = &mut self.states[self.index];
                state.other_selected = !state.other_selected;
            } else {
                return self.advance_after_question();
            }
            DialogOutcome::Pending
        } else if focus < option_count {
            let label = self.questions[self.index].options[focus].label.clone();
            self.states[self.index].answer = Some(label);
            self.advance_after_question()
        } else {
            let text = self.states[self.index].other.trim().to_owned();
            if text.is_empty() {
                return DialogOutcome::Pending;
            }
            self.states[self.index].answer = Some(text);
            self.advance_after_question()
        }
    }

    /// Legacy's `handleRespondToClaude` (`AskUserQuestionPermissionRequest.tsx:292-330`).
    fn chat_feedback(&self) -> String {
        let answers = self.answers();
        let questions = self
            .questions
            .iter()
            .map(|question| {
                match answers
                    .answers
                    .iter()
                    .find(|(name, _)| name == &question.question)
                {
                    Some((_, answer)) => {
                        format!("- \"{}\"\n  Answer: {answer}", question.question)
                    }
                    None => format!("- \"{}\"\n  (No answer provided)", question.question),
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "The user wants to clarify these questions.\n    \
             This means they may have additional information, context or questions for you.\n    \
             Take their response into account and then reformulate the questions if appropriate.\n    \
             Start by asking them what they would like to clarify.\n\n    \
             Questions asked:\n{questions}"
        )
    }

    /// Leave a question after an answer: auto-submit, next question, or the
    /// review screen.
    fn advance_after_question(&mut self) -> DialogOutcome {
        if self.hide_submit_tab() {
            return DialogOutcome::Answered(self.answers());
        }
        if self.index + 1 < self.questions.len() {
            self.index += 1;
            self.states[self.index].focus = 0;
            DialogOutcome::Pending
        } else {
            self.index = self.questions.len();
            self.submit_focus = 0;
            DialogOutcome::Pending
        }
    }

    fn space_key(&mut self) -> DialogOutcome {
        if self.in_submit_view() || self.footer_focused() {
            return DialogOutcome::Pending;
        }
        let multi_select = self.questions[self.index].multi_select;
        let option_count = self.questions[self.index].options.len();
        let focus = self.states[self.index].focus;
        if focus == option_count {
            // The Other row is an input: Space is text there in BOTH modes.
            // Legacy only toggles options on Space outside an input and lets
            // the key fall through to the focused text field
            // (`use-multi-select-state.ts:253-265,354-381`).
            let state = &mut self.states[self.index];
            state.other.push(' ');
            if multi_select {
                // `updateInputValue` adds the input's value as soon as its
                // text is non-empty (`:217-244`).
                state.other_selected = true;
            }
        } else if multi_select && focus < option_count {
            self.toggle_option(focus);
        }
        DialogOutcome::Pending
    }

    fn character_key(&mut self, character: char) -> DialogOutcome {
        if self.in_submit_view() || self.footer_focused() {
            return DialogOutcome::Pending;
        }
        let multi_select = self.questions[self.index].multi_select;
        let other_row = self.questions[self.index].options.len();
        let focus = self.states[self.index].focus;
        if focus == other_row {
            // A focused text field types literally, including digits and
            // spaces (`use-select-input.ts:226-230`).
            if !character.is_control() {
                let state = &mut self.states[self.index];
                state.other.push(character);
                if multi_select {
                    state.other_selected = true;
                }
            }
            return DialogOutcome::Pending;
        }
        // `use-multi-select-state.ts:292-345` binds plain `j`/`k` to focus
        // movement in a multiSelect question. Single-select's `Select` does
        // not (`use-select-input.ts` handles arrows and Ctrl+P/N only), and the
        // Other text field returned above.
        if multi_select && matches!(character, 'j' | 'k') {
            self.move_focus(if character == 'j' { 1 } else { -1 });
            return DialogOutcome::Pending;
        }
        let Some(digit) = character.to_digit(10) else {
            return DialogOutcome::Pending;
        };
        let option = digit as usize;
        if option == 0 {
            return DialogOutcome::Pending;
        }
        let option = option - 1;
        if option < other_row {
            if multi_select {
                self.toggle_option(option);
            } else {
                let label = self.questions[self.index].options[option].label.clone();
                self.states[self.index].answer = Some(label);
                return self.advance_after_question();
            }
        } else if option == other_row {
            if multi_select {
                // `use-multi-select-state.ts:384-395` toggles the option at a
                // typed index, and Other is an option there.
                let state = &mut self.states[self.index];
                state.other_selected = !state.other_selected;
            } else {
                // Legacy auto-submits a pre-filled input when its index is
                // typed (`use-select-input.ts:265-278`); an empty field just
                // takes focus.
                let prefilled = self.states[self.index].other.trim().to_owned();
                if !prefilled.is_empty() {
                    self.states[self.index].answer = Some(prefilled);
                    return self.advance_after_question();
                }
                self.states[self.index].focus = other_row;
            }
        }
        DialogOutcome::Pending
    }

    fn backspace_key(&mut self) {
        if !self.other_focused() {
            return;
        }
        let state = &mut self.states[self.index];
        state.other.pop();
        if state.other.is_empty() {
            // Clearing the field removes the input's value from the selection
            // (`use-multi-select-state.ts:232-241`).
            state.other_selected = false;
        }
    }

    fn paste(&mut self, text: &str) {
        if !self.other_focused() {
            return;
        }
        let clean: String = text
            .chars()
            .filter(|character| !character.is_control())
            .collect();
        if clean.is_empty() {
            return;
        }
        let state = &mut self.states[self.index];
        state.other.push_str(&clean);
        if self.questions[self.index].multi_select {
            state.other_selected = true;
        }
    }

    /// One keystroke. Mirrors [`super::approval_dialog`]: a key that is not a
    /// press/repeat is ignored so a console's release events cannot double-apply.
    pub fn handle_key_event(&mut self, key: &KeyEvent) -> DialogOutcome {
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return DialogOutcome::Pending;
        }
        // Legacy mounts the Tabs bindings with
        // `isActive: !(isInTextInput && !isInSubmitView)`
        // (`AskUserQuestionPermissionRequest.tsx:525-530`). While the Other
        // input owns the keyboard, Left/Right move its caret and Tab does not
        // switch questions; this port has no caret model, so those keys are
        // inert instead of stranding a half-typed answer on another screen.
        let editing_other = self.other_focused();
        match map_key(key) {
            InputEvent::Cancel | InputEvent::Interrupt | InputEvent::Eof => {
                DialogOutcome::Cancelled
            }
            InputEvent::Up => {
                self.move_focus(-1);
                DialogOutcome::Pending
            }
            InputEvent::Down => {
                self.move_focus(1);
                DialogOutcome::Pending
            }
            InputEvent::Left if !editing_other => {
                self.previous_question();
                DialogOutcome::Pending
            }
            InputEvent::Right if !editing_other => {
                self.next_question();
                DialogOutcome::Pending
            }
            InputEvent::Tab if !editing_other => {
                self.next_question();
                DialogOutcome::Pending
            }
            // `map_key` folds Shift+Tab into `CycleMode` (`tty.rs:1994`);
            // `QuestionView`'s `Tabs` context binds it to tabs:previous.
            InputEvent::CycleMode if !editing_other => {
                self.previous_question();
                DialogOutcome::Pending
            }
            InputEvent::Submit => self.submit_key(),
            InputEvent::Char(' ') => self.space_key(),
            InputEvent::Char(character) => self.character_key(character),
            InputEvent::Backspace | InputEvent::Delete => {
                self.backspace_key();
                DialogOutcome::Pending
            }
            InputEvent::Paste(text) => {
                self.paste(&text);
                DialogOutcome::Pending
            }
            _ => DialogOutcome::Pending,
        }
    }

    /// The answer object legacy's `call()` returns: answered questions only,
    /// plus annotations for any question whose answer selected a preview or
    /// whose Other field has text.
    pub fn answers(&self) -> QuestionAnswers {
        let mut answers = Vec::new();
        let mut annotations = Vec::new();
        for (index, question) in self.questions.iter().enumerate() {
            let state = &self.states[index];
            let answer = if question.multi_select {
                let mut parts = state.selected.clone();
                let other = state.other.trim();
                if state.other_selected && !other.is_empty() {
                    parts.push(other.to_owned());
                }
                if parts.is_empty() {
                    None
                } else {
                    Some(parts.join(", "))
                }
            } else {
                state.answer.clone()
            };
            let preview = answer.as_ref().and_then(|answer| {
                question
                    .options
                    .iter()
                    .find(|option| &option.label == answer)
                    .and_then(|option| option.preview.clone())
            });
            let notes = {
                let trimmed = state.other.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            };
            // Legacy adds an annotation whenever either half is non-empty, even
            // for a question the user never got to (`:381-397`); mirror that so
            // `outcome_json` carries the same object.
            if preview.is_some() || notes.is_some() {
                annotations.push((question.question.clone(), Annotation { preview, notes }));
            }
            if let Some(answer) = answer {
                answers.push((question.question.clone(), answer));
            }
        }
        QuestionAnswers {
            answers,
            annotations,
        }
    }

    /// The dialog's rows. Everything the frame shows is built here once, so the
    /// printed and erased row counts always agree.
    #[cfg(test)]
    fn lines(&self, width: u16) -> Vec<Line<'static>> {
        self.layout(width).lines
    }

    fn layout(&self, width: u16) -> ModalLayout {
        let theme = theme::current();
        if self.in_submit_view() {
            self.submit_lines(&theme, width)
        } else {
            self.question_lines(&theme, width)
        }
    }

    fn question_lines(&self, theme: &theme::Theme, width: u16) -> ModalLayout {
        let question = &self.questions[self.index];
        let state = &self.states[self.index];
        let inactive = theme
            .style("inactive")
            .unwrap_or(Style::default().fg(Color::DarkGray));
        let suggestion = theme
            .style("suggestion")
            .unwrap_or(Style::default().fg(Color::Cyan));
        let permission = theme
            .style("permission")
            .unwrap_or(Style::default().fg(Color::Cyan));
        let ellipsis = theme.style("subtle").unwrap_or(inactive);
        let room = usize::from(width);
        let mut lines = Vec::new();
        lines.push(ui::trim_line_with_style(
            &Line::from(Span::styled(
                format!(
                    "Question {}/{} \u{00b7} {}",
                    self.index + 1,
                    self.questions.len(),
                    question.header
                ),
                inactive,
            )),
            room,
            ellipsis,
        ));
        let question_start = lines.len();
        for text in question.question.split('\n') {
            lines.extend(ui::wrap_dialog_lines(
                Line::from(Span::styled(
                    text.to_owned(),
                    permission.add_modifier(Modifier::BOLD),
                )),
                width,
            ));
        }
        let context = question_start..lines.len();
        lines.push(Line::default());
        let mut focused_row = lines.len();
        for (index, option) in question.options.iter().enumerate() {
            let focused = state.focus == index;
            if focused {
                focused_row = lines.len();
            }
            let mut spans = Vec::new();
            spans.push(Span::styled(
                if focused { "> " } else { "  " }.to_owned(),
                if focused { suggestion } else { inactive },
            ));
            spans.push(Span::styled(
                format!("{}. ", index + 1),
                Style::default().fg(Color::DarkGray),
            ));
            if question.multi_select {
                let selected = state.selected.iter().any(|label| label == &option.label);
                spans.push(Span::styled(
                    if selected { "[x] " } else { "[ ] " }.to_owned(),
                    if selected {
                        theme
                            .style("success")
                            .unwrap_or(Style::default().fg(Color::Green))
                    } else {
                        inactive
                    },
                ));
            }
            spans.push(Span::styled(
                option.label.clone(),
                if focused {
                    Style::default().add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                },
            ));
            // An option label is one row: wrapping it would produce an
            // unnumbered continuation that reads like another choice.
            lines.push(ui::trim_line_with_style(&Line::from(spans), room, ellipsis));
            if !option.description.is_empty() {
                for text in option.description.split('\n') {
                    let indent = if width >= 16 { "      " } else { "" };
                    lines.extend(ui::wrap_dialog_lines_indented(
                        Line::from(Span::styled(text.to_owned(), inactive)),
                        width,
                        indent,
                    ));
                }
            }
            if !question.multi_select && focused {
                if let Some(preview) = option.preview.as_deref() {
                    for row in Self::preview_box(preview, usize::from(width)) {
                        lines.push(Line::from(Span::styled(row, inactive)));
                    }
                }
            }
        }
        let other_focused = state.focus == question.options.len();
        if other_focused {
            focused_row = lines.len();
        }
        let mut other_spans = vec![
            Span::styled(
                if other_focused { "> " } else { "  " }.to_owned(),
                if other_focused { suggestion } else { inactive },
            ),
            Span::styled(
                format!("{}. ", question.options.len() + 1),
                Style::default().fg(Color::DarkGray),
            ),
            Span::styled(
                OTHER_LABEL.to_owned(),
                if other_focused {
                    Style::default().add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                },
            ),
        ];
        if state.other.is_empty() {
            other_spans.push(Span::styled(
                if question.multi_select {
                    ": type something"
                } else {
                    ": type something."
                }
                .to_owned(),
                inactive,
            ));
        } else if other_focused {
            let label_width = other_spans.iter().map(Span::width).sum::<usize>() + 2;
            if label_width + 3 <= usize::from(width) {
                other_spans.push(Span::raw(": "));
            } else if width >= 5 {
                other_spans.truncate(1);
            } else {
                other_spans.clear();
            }
            let label_width = other_spans.iter().map(Span::width).sum::<usize>();
            other_spans.extend(editable_spans(
                &state.other,
                state.other.chars().count(),
                usize::from(width).saturating_sub(label_width),
                suggestion,
            ));
        } else {
            other_spans.push(Span::styled(format!(": {}", state.other), Style::default()));
        }
        lines.push(ui::trim_line_with_style(
            &Line::from(other_spans),
            room,
            ellipsis,
        ));
        if question.multi_select {
            let submit_row = question.options.len() + 1;
            let focused = state.focus == submit_row;
            if focused {
                focused_row = lines.len();
            }
            // `SelectMulti` renders its submit button unnumbered
            // (`SelectMulti.tsx:190-194`), unlike the option rows above.
            lines.push(Line::from(vec![
                Span::styled(
                    if focused { "> " } else { "  " }.to_owned(),
                    if focused { suggestion } else { inactive },
                ),
                Span::styled(
                    if self.index + 1 == self.questions.len() {
                        "Submit"
                    } else {
                        "Next"
                    }
                    .to_owned(),
                    if focused {
                        Style::default().add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                    },
                ),
            ]));
        }
        // The "Chat about this" footer row. It is not part of the `Select`, but
        // Down from the last row focuses it and Enter rejects the call with
        // feedback (`QuestionView.tsx:334-389`); without this row the focus
        // moved somewhere invisible.
        let footer_focused = self.footer_focused();
        if footer_focused {
            focused_row = lines.len();
        }
        lines.push(Line::from(vec![
            Span::styled(
                if footer_focused { "> " } else { "  " }.to_owned(),
                if footer_focused { suggestion } else { inactive },
            ),
            Span::styled(
                format!("{}. ", question.options.len() + 2),
                Style::default().fg(Color::DarkGray),
            ),
            Span::styled(
                CHAT_ABOUT_THIS.to_owned(),
                if footer_focused {
                    suggestion.add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                },
            ),
        ]));
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            if self.questions.len() == 1 {
                "Enter to select \u{00b7} \u{2191}/\u{2193} to navigate \u{00b7} Esc to cancel"
            } else {
                "Enter to select \u{00b7} Tab/Arrow keys to navigate \u{00b7} Esc to cancel"
            }
            .to_owned(),
            inactive,
        )));
        ModalLayout {
            lines,
            focused_row,
            context,
            compact_focus: None,
        }
    }

    fn submit_lines(&self, theme: &theme::Theme, width: u16) -> ModalLayout {
        let inactive = theme
            .style("inactive")
            .unwrap_or(Style::default().fg(Color::DarkGray));
        let suggestion = theme
            .style("suggestion")
            .unwrap_or(Style::default().fg(Color::Cyan));
        let permission = theme
            .style("permission")
            .unwrap_or(Style::default().fg(Color::Cyan));
        let warning = theme
            .style("warning")
            .unwrap_or(Style::default().fg(Color::Yellow));
        let success = theme
            .style("success")
            .unwrap_or(Style::default().fg(Color::Green));
        let ellipsis = theme.style("subtle").unwrap_or(inactive);
        let room = usize::from(width);
        let answers = self.answers();
        let mut lines = vec![Line::from(Span::styled(
            "Review your answers".to_owned(),
            permission.add_modifier(Modifier::BOLD),
        ))];
        let unanswered = self
            .questions
            .iter()
            .filter(|question| {
                !answers
                    .answers
                    .iter()
                    .any(|(name, _)| name == &question.question)
            })
            .count();
        if unanswered > 0 {
            lines.push(Line::from(Span::styled(
                "! You have not answered all questions".to_owned(),
                warning,
            )));
        }
        let context_end = lines.len();
        for (question, answer) in &answers.answers {
            lines.push(Line::default());
            lines.push(ui::trim_line_with_style(
                &Line::from(Span::styled(
                    format!("\u{00b7} {question}"),
                    Style::default(),
                )),
                room,
                ellipsis,
            ));
            lines.push(ui::trim_line_with_style(
                &Line::from(Span::styled(format!("  \u{2192} {answer}"), success)),
                room,
                ellipsis,
            ));
        }
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            "Ready to submit your answers?".to_owned(),
            inactive,
        )));
        let focused_row = lines.len() + self.submit_focus;
        for (index, label) in ["Submit answers", "Cancel"].iter().enumerate() {
            let focused = self.submit_focus == index;
            lines.push(Line::from(vec![
                Span::styled(
                    if focused { "> " } else { "  " }.to_owned(),
                    if focused { suggestion } else { inactive },
                ),
                Span::styled(
                    (*label).to_owned(),
                    if focused {
                        Style::default().add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                    },
                ),
            ]));
        }
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            "Enter to select \u{00b7} \u{2191}/\u{2193} to navigate \u{00b7} Esc to cancel"
                .to_owned(),
            inactive,
        )));
        ModalLayout {
            lines,
            focused_row,
            context: 0..context_end,
            compact_focus: None,
        }
    }

    /// A bordered, plain-text preview. See the module docs for exactly what is
    /// and is not rendered.
    fn preview_box(preview: &str, width: usize) -> Vec<String> {
        let inner_width = width.saturating_sub(6).min(MAX_PREVIEW_WIDTH - 2);
        if inner_width < 4 {
            return preview
                .lines()
                .take(MAX_PREVIEW_LINES)
                .map(str::to_owned)
                .collect();
        }
        let content: Vec<&str> = preview.lines().collect();
        let truncated = content.len() > MAX_PREVIEW_LINES;
        let shown = content.len().min(MAX_PREVIEW_LINES);
        let mut rows = Vec::with_capacity(shown + 4);
        rows.push(format!(
            "    \u{250c}{}\u{2510}",
            "\u{2500}".repeat(inner_width)
        ));
        for line in content.iter().take(shown) {
            let mut clipped = super::truncate_to_width(line, inner_width);
            let padding = inner_width.saturating_sub(Span::raw(clipped.as_str()).width());
            clipped.push_str(&" ".repeat(padding));
            rows.push(format!("    \u{2502}{clipped}\u{2502}"));
        }
        if truncated {
            let hidden = content.len() - shown;
            let label = format!("... {hidden} more lines");
            let mut text: String = label.chars().take(inner_width).collect();
            text.push_str(&" ".repeat(inner_width.saturating_sub(text.chars().count())));
            rows.push(format!("    \u{2502}{text}\u{2502}"));
        }
        rows.push(format!(
            "    \u{2514}{}\u{2518}",
            "\u{2500}".repeat(inner_width)
        ));
        rows
    }

    /// The rendered frame. Its buffer height *is* the row count the painter
    /// prints and later erases.
    pub fn render(&self, width: u16) -> ui::Rendered {
        self.render_in(width, u16::MAX)
    }

    fn render_in(&self, width: u16, height: u16) -> ui::Rendered {
        self.layout(width).render(width, height)
    }
}

pub(super) struct ModalLayout {
    pub(super) lines: Vec<Line<'static>>,
    pub(super) focused_row: usize,
    pub(super) context: Range<usize>,
    pub(super) compact_focus: Option<Line<'static>>,
}

impl ModalLayout {
    pub(super) fn render(mut self, width: u16, height: u16) -> ui::Rendered {
        let row_limit = ui::inline_row_limit(height);
        if self.lines.len() > row_limit {
            if row_limit == 1
                && let Some(focus) = self.compact_focus.take()
            {
                self.lines = vec![focus];
            } else {
                let context_rows = self.context.len().min(row_limit.saturating_sub(1)).min(2);
                let body_rows = row_limit - context_rows;
                let start = self
                    .focused_row
                    .saturating_sub(body_rows.saturating_sub(1) / 2)
                    .max(self.context.start + context_rows)
                    .min(self.lines.len() - body_rows);
                let end = start + body_rows;
                let context = self.context.start..self.context.start + context_rows;
                self.lines = self
                    .lines
                    .into_iter()
                    .enumerate()
                    .filter(|(row, _)| context.contains(row) || (start..end).contains(row))
                    .map(|(_, line)| line)
                    .collect();
            }
        }
        let rows = self.lines.len().max(1).min(row_limit);
        let focus = (height == u16::MAX).then_some(self.focused_row);
        let area = Rect::new(0, 0, width.max(1), rows as u16);
        let mut buffer = Buffer::empty(area);
        Paragraph::new(self.lines).render(area, &mut buffer);
        ui::Rendered::new(buffer, None).with_focus(focus)
    }
}

pub(super) fn editable_spans(
    text: &str,
    caret: usize,
    room: usize,
    cursor_style: Style,
) -> Vec<Span<'static>> {
    if room == 0 {
        return Vec::new();
    }
    let span = Span::raw(text);
    let graphemes: Vec<_> = span
        .styled_graphemes(Style::default())
        .map(|item| item.symbol)
        .collect();
    let mut offset = 0usize;
    let cursor = graphemes
        .iter()
        .take_while(|symbol| {
            let before = offset < caret;
            offset += symbol.chars().count();
            before
        })
        .count();
    let mut available = room - 1;
    let mut start = cursor;
    while start > 0 {
        let width = Span::raw(graphemes[start - 1]).width();
        let Some(remaining) = available.checked_sub(width) else {
            break;
        };
        available = remaining;
        start -= 1;
    }
    let end = cursor
        + graphemes[cursor..]
            .iter()
            .take_while(|symbol| {
                let Some(remaining) = available.checked_sub(Span::raw(**symbol).width()) else {
                    return false;
                };
                available = remaining;
                true
            })
            .count();
    vec![
        Span::raw(graphemes[start..cursor].concat()),
        Span::styled("\u{258f}", cursor_style),
        Span::raw(graphemes[cursor..end].concat()),
    ]
}

/// Paint the dialog over `out`, drive it from `events`, and take its rows back
/// on the way out. The event source is a parameter so a test can feed known
/// keys to the real painter and still check the row accounting.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn drive<W: Write, I: Iterator<Item = Event>>(
    out: &mut W,
    dialog: &mut QuestionDialog,
    width: u16,
    mut events: I,
) -> io::Result<DialogOutcome> {
    drive_modal(
        out,
        dialog,
        (width, 24),
        QuestionDialog::render_in,
        handle_event,
        || Ok(events.next().map_or(ModalEvent::Closed, ModalEvent::Input)),
        DialogOutcome::Cancelled,
    )
}

/// Paint the dialog and drive it from the terminal's own events. Raw mode is
/// enabled here and restored on every exit path, so the caller gets the
/// terminal back exactly as handed over.
pub fn run<W: Write>(out: &mut W, dialog: &mut QuestionDialog) -> io::Result<DialogOutcome> {
    run_modal(
        out,
        dialog,
        QuestionDialog::render_in,
        handle_event,
        DialogOutcome::Cancelled,
    )
}

fn handle_event(dialog: &mut QuestionDialog, event: Event) -> Option<DialogOutcome> {
    match event {
        Event::Key(key) => match dialog.handle_key_event(&key) {
            DialogOutcome::Pending => None,
            outcome => Some(outcome),
        },
        Event::Paste(text) => {
            dialog.paste(&text);
            None
        }
        _ => None,
    }
}

pub(super) enum ModalEvent {
    Input(Event),
    Size((u16, u16)),
    Closed,
}

pub(super) fn drive_modal<W: Write, Dialog, Outcome>(
    out: &mut W,
    dialog: &mut Dialog,
    size: (u16, u16),
    render: impl Fn(&Dialog, u16, u16) -> ui::Rendered,
    handle_event: impl Fn(&mut Dialog, Event) -> Option<Outcome>,
    next_event: impl FnMut() -> io::Result<ModalEvent>,
    cancelled: Outcome,
) -> io::Result<Outcome> {
    let session_owned = super::session_viewport::diagnostics().owned;
    drive_modal_with_session_output(
        out,
        dialog,
        size,
        render,
        handle_event,
        next_event,
        cancelled,
        session_owned,
        |operation| match operation {
            ModalSessionOutput::Frame(rendered, (width, height)) => {
                let rows = super::session_buffer_rows(&rendered.buffer);
                let caret = rendered
                    .caret
                    .map(|(column, row)| (column, usize::from(row)));
                // Acquire the private writer only for this frame. The modal's
                // event wait must never hold CONOUT or the session mutex.
                super::with_band_output(|out| {
                    super::session_viewport::paint(out, rows, caret, width, height, colour::level())
                        .map(|_| ())
                })
            }
            ModalSessionOutput::Clear => super::with_band_output(|out| {
                super::session_viewport::clear_overlay(out).map(|_| ())
            }),
        },
    )
}

enum ModalSessionOutput<'a> {
    Frame(&'a ui::Rendered, (u16, u16)),
    Clear,
}

/// The event/resize loop with the session sink injected. Tests can reject every
/// ordinary-writer access while exercising real modal navigation and cleanup.
fn drive_modal_with_session_output<W: Write, Dialog, Outcome>(
    out: &mut W,
    dialog: &mut Dialog,
    mut size: (u16, u16),
    render: impl Fn(&Dialog, u16, u16) -> ui::Rendered,
    handle_event: impl Fn(&mut Dialog, Event) -> Option<Outcome>,
    mut next_event: impl FnMut() -> io::Result<ModalEvent>,
    cancelled: Outcome,
    session_owned: bool,
    mut session_output: impl FnMut(ModalSessionOutput<'_>) -> io::Result<()>,
) -> io::Result<Outcome> {
    size = (size.0.max(1), size.1.max(1));
    let mut previous: Vec<String> = Vec::new();
    let mut previous_caret = None;
    let mut manual_start = None;
    let result: io::Result<Outcome> = (|| {
        loop {
            let rendered = if manual_start.is_some() {
                ui::fit_to_viewport(
                    render(dialog, size.0, u16::MAX),
                    ui::inline_row_limit(size.1),
                    manual_start,
                    "PgUp/PgDn",
                )
            } else {
                render(dialog, size.0, size.1)
            };
            let lines = ui::lines_at(&rendered.buffer, colour::level());
            if previous != lines || (session_owned && previous_caret != Some(rendered.caret)) {
                if session_owned {
                    session_output(ModalSessionOutput::Frame(&rendered, size))?;
                    previous = lines;
                    previous_caret = Some(rendered.caret);
                } else {
                    erase(out, previous.len(), size.1)?;
                    previous.clear();
                    queue!(out, MoveToColumn(0))?;
                    for line in lines {
                        out.write_all(line.as_bytes())?;
                        if size.1 > 1 {
                            out.write_all(b"\r\n")?;
                        }
                        previous.push(line);
                    }
                    out.flush()?;
                }
            }
            let (width, height) = match next_event()? {
                ModalEvent::Closed => return Ok(cancelled),
                ModalEvent::Input(Event::Resize(width, height)) => {
                    if session_owned {
                        // The host may have reflowed through another size even
                        // when this event returns to the previous dimensions.
                        super::session_viewport::invalidate();
                        previous.clear();
                        previous_caret = None;
                    }
                    (width, height)
                }
                ModalEvent::Size(size) => size,
                ModalEvent::Input(event) => {
                    if let Event::Key(key) = &event {
                        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
                            continue;
                        }
                        let direction = match key.code {
                            KeyCode::PageUp => Some(-1),
                            KeyCode::PageDown => Some(1),
                            _ => None,
                        };
                        if let Some(direction) = direction {
                            manual_start = ui::dialog_scroll_start(
                                &render(dialog, size.0, u16::MAX),
                                ui::inline_row_limit(size.1),
                                manual_start,
                                direction,
                                true,
                            );
                            continue;
                        }
                        if manual_start.is_some()
                            && key.code == KeyCode::Enter
                            && rendered.focus().is_none()
                        {
                            manual_start = None;
                            continue;
                        }
                        manual_start = None;
                    } else if matches!(event, Event::Paste(_)) {
                        manual_start = None;
                    }
                    if let Some(outcome) = handle_event(dialog, event) {
                        return Ok(outcome);
                    }
                    continue;
                }
            };
            if width > 0 && height > 0 && size != (width, height) {
                if session_owned {
                    super::session_viewport::invalidate();
                }
                if !previous.is_empty() {
                    if !session_owned {
                        queue!(out, MoveTo(0, 0), Clear(ClearType::All))?;
                    }
                    previous.clear();
                    previous_caret = None;
                }
                size = (width, height);
                manual_start = None;
            }
        }
    })();
    let erased = if session_owned {
        session_output(ModalSessionOutput::Clear)
    } else {
        erase(out, previous.len(), size.1)
    };
    let outcome = result?;
    erased?;
    Ok(outcome)
}

pub(super) fn run_modal<W: Write, Dialog, Outcome>(
    out: &mut W,
    dialog: &mut Dialog,
    render: impl Fn(&Dialog, u16, u16) -> ui::Rendered,
    handle_event: impl Fn(&mut Dialog, Event) -> Option<Outcome>,
    cancelled: Outcome,
) -> io::Result<Outcome> {
    run_modal_with_reader(out, dialog, render, handle_event, cancelled, || {
        super::read_composer_event().map(Some)
    })
}

pub(super) fn run_nontext_modal<W: Write, Dialog, Outcome>(
    out: &mut W,
    dialog: &mut Dialog,
    render: impl Fn(&Dialog, u16, u16) -> ui::Rendered,
    handle_event: impl Fn(&mut Dialog, Event) -> Option<Outcome>,
    cancelled: Outcome,
) -> io::Result<Outcome> {
    let _input = super::NontextComposerGuard::new()?;
    run_modal_with_reader(out, dialog, render, handle_event, cancelled, super::read_nontext_composer_event)
}

fn run_modal_with_reader<W: Write, Dialog, Outcome>(
    out: &mut W,
    dialog: &mut Dialog,
    render: impl Fn(&Dialog, u16, u16) -> ui::Rendered,
    handle_event: impl Fn(&mut Dialog, Event) -> Option<Outcome>,
    cancelled: Outcome,
    mut read: impl FnMut() -> io::Result<Option<Event>>,
) -> io::Result<Outcome> {
    enable_raw_mode()?;
    let _raw = RawRestore;
    let mut pending_input = None;
    drive_modal(
        out,
        dialog,
        terminal_size().unwrap_or((80, 24)),
        render,
        handle_event,
        || {
            if let Some(event) = pending_input.take() {
                return Ok(ModalEvent::Input(event));
            }
            let event = if super::poll_composer_event(Duration::from_millis(200))? {
                read()?
            } else {
                None
            };
            let event = match event {
                Some(Event::Resize(width, height)) => {
                    return Ok(ModalEvent::Input(Event::Resize(width, height)));
                }
                event => event,
            };
            match terminal_size() {
                Ok(size) if size.0 > 0 && size.1 > 0 => {
                    pending_input = event;
                    Ok(ModalEvent::Size(size))
                }
                _ => Ok(event.map_or(ModalEvent::Size((0, 0)), ModalEvent::Input)),
            }
        },
        cancelled,
    )
}

fn erase<W: Write>(out: &mut W, rows: usize, height: u16) -> io::Result<()> {
    if rows > 0 {
        queue!(out, MoveToColumn(0))?;
        if height > 1 {
            queue!(out, MoveUp(rows as u16))?;
        }
        queue!(out, Clear(ClearType::FromCursorDown))?;
        out.flush()?;
    }
    Ok(())
}

struct RawRestore;

impl Drop for RawRestore {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
    }
}

/// Ask the questions on the terminal. `Err` when no prompt can be shown or the
/// human cancelled: both are legacy rejections, and the tool reports the call as
/// failed rather than inventing empty answers.
pub fn ask(questions: &[Question]) -> Result<QuestionAnswers> {
    if !interactive_terminal_available() {
        bail!("AskUserQuestion requires an interactive terminal; no answer prompt could be shown");
    }
    let _pump_pause = DialogPause::new()?;
    let mut dialog = QuestionDialog::new(questions);
    let mut out = io::stdout();
    match run(&mut out, &mut dialog)? {
        DialogOutcome::Answered(answers) => Ok(answers),
        // `handleRespondToClaude` (`AskUserQuestionPermissionRequest.tsx:292-330`)
        // rejects the tool call with the feedback paragraph so the model can
        // reformulate; the dialog's caller treats that as the tool's error text.
        DialogOutcome::Feedback(feedback) => bail!("{feedback}"),
        DialogOutcome::Cancelled | DialogOutcome::Pending => {
            bail!("user declined to answer questions")
        }
    }
}

/// The production [`QuestionResponder`]: a unit value because the dialog owns
/// all of its state for the lifetime of one [`ask`] call.
#[derive(Clone, Copy, Debug, Default)]
pub struct TerminalQuestionResponder;

impl QuestionResponder for TerminalQuestionResponder {
    fn answer(&self, questions: &[Question]) -> Result<QuestionAnswers> {
        ask(questions)
    }
}

/// The responder `main.rs` installs into [`crate::tools::LocalTools`].
pub fn responder() -> Arc<dyn QuestionResponder> {
    Arc::new(TerminalQuestionResponder)
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use serde_json::json;

    use super::*;
    use crate::tools::{format_answers, outcome_json};

    struct RejectLegacyWriter;

    impl Write for RejectLegacyWriter {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::other(
                "an owned modal accessed the ordinary writer",
            ))
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::other(
                "an owned modal flushed the ordinary writer",
            ))
        }
    }

    #[test]
    fn owned_modal_preserves_other_answer_across_resize_without_accessing_stdout() {
        let questions = [question(
            "Which option?",
            false,
            vec![option("preset", None)],
        )];
        let mut dialog = QuestionDialog::new(&questions);
        let answer = "中文 e\u{301} 👩🏽‍💻 custom";
        let mut events = [
            ModalEvent::Input(Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))),
            ModalEvent::Input(Event::Paste(answer.to_owned())),
            ModalEvent::Size((16, 3)),
            ModalEvent::Input(Event::Resize(28, 7)),
            ModalEvent::Input(Event::Key(KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::NONE,
            ))),
        ]
        .into_iter();
        let mut frames = Vec::new();
        let mut cleared = 0;
        let outcome = drive_modal_with_session_output(
            &mut RejectLegacyWriter,
            &mut dialog,
            (40, 8),
            QuestionDialog::render_in,
            handle_event,
            || Ok(events.next().unwrap_or(ModalEvent::Closed)),
            DialogOutcome::Cancelled,
            true,
            |operation| {
                match operation {
                    ModalSessionOutput::Frame(rendered, size) => {
                        let text = super::super::session_buffer_rows(&rendered.buffer)
                            .iter()
                            .map(Line::to_string)
                            .collect::<Vec<_>>()
                            .join("\n");
                        frames.push((size, text));
                    }
                    ModalSessionOutput::Clear => cleared += 1,
                }
                Ok(())
            },
        )
        .unwrap();
        let DialogOutcome::Answered(answers) = outcome else {
            panic!("the resized Other input did not submit its answer");
        };
        assert_eq!(answers.answers[0].1, answer);
        assert!(frames.iter().any(|(size, _)| *size == (16, 3)));
        assert!(frames.iter().any(|(size, _)| *size == (28, 7)));
        assert!(
            frames
                .iter()
                .any(|(_, text)| text.contains("中文") && text.contains("👩🏽‍💻"))
        );
        assert_eq!(cleared, 1);
    }

    #[test]
    fn owned_modal_repaints_caret_motion_even_when_text_cells_do_not_change() {
        let mut column = 2u16;
        let mut events = [KeyCode::Left, KeyCode::Enter].into_iter();
        let mut carets = Vec::new();
        drive_modal_with_session_output(
            &mut RejectLegacyWriter,
            &mut column,
            (20, 3),
            |column, _, _| ui::Rendered::new(Buffer::with_lines(["unchanged"]), Some((*column, 0))),
            |column, event| match event {
                Event::Key(key) if key.code == KeyCode::Left => {
                    *column = 0;
                    None
                }
                Event::Key(key) if key.code == KeyCode::Enter => Some(()),
                _ => None,
            },
            || {
                Ok(events.next().map_or(ModalEvent::Closed, |code| {
                    ModalEvent::Input(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)))
                }))
            },
            (),
            true,
            |operation| {
                if let ModalSessionOutput::Frame(rendered, _) = operation {
                    carets.push(rendered.caret);
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(carets, [Some((2, 0)), Some((0, 0))]);
    }

    #[test]
    fn owned_modal_repaints_a_native_resize_that_returns_to_the_same_size() {
        let mut events = [ModalEvent::Input(Event::Resize(20, 3)), ModalEvent::Closed].into_iter();
        let mut frames = Vec::new();
        let mut clears = 0;
        drive_modal_with_session_output(
            &mut RejectLegacyWriter,
            &mut (),
            (20, 3),
            |_, _, _| ui::Rendered::new(Buffer::with_lines(["unchanged"]), Some((2, 0))),
            |_, _| None::<()>,
            || Ok(events.next().unwrap_or(ModalEvent::Closed)),
            (),
            true,
            |operation| {
                match operation {
                    ModalSessionOutput::Frame(rendered, size) => {
                        frames.push((
                            ui::lines_at(&rendered.buffer, colour::level()),
                            rendered.caret,
                            size,
                        ));
                    }
                    ModalSessionOutput::Clear => clears += 1,
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0], frames[1]);
        assert_eq!(clears, 1);
    }

    #[test]
    fn owned_modal_unchanged_size_polls_do_not_emit_extra_frames() {
        let mut events = [
            ModalEvent::Size((20, 3)),
            ModalEvent::Size((20, 3)),
            ModalEvent::Size((20, 3)),
            ModalEvent::Closed,
        ]
        .into_iter();
        let mut frames = 0;
        let mut clears = 0;
        drive_modal_with_session_output(
            &mut RejectLegacyWriter,
            &mut (),
            (20, 3),
            |_, _, _| ui::Rendered::new(Buffer::with_lines(["unchanged"]), Some((2, 0))),
            |_, _| None::<()>,
            || Ok(events.next().unwrap_or(ModalEvent::Closed)),
            (),
            true,
            |operation| {
                match operation {
                    ModalSessionOutput::Frame(_, _) => frames += 1,
                    ModalSessionOutput::Clear => clears += 1,
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(frames, 1);
        assert_eq!(clears, 1);
    }

    #[test]
    fn owned_modal_clears_its_overlay_when_the_event_source_fails() {
        let mut operations = Vec::new();
        let error = drive_modal_with_session_output(
            &mut RejectLegacyWriter,
            &mut (),
            (0, 0),
            |_, width, height| {
                ui::Rendered::new(Buffer::empty(Rect::new(0, 0, width, height)), None)
            },
            |_, _| None::<()>,
            || Err(io::Error::other("event source disappeared")),
            (),
            true,
            |operation| {
                operations.push(match operation {
                    ModalSessionOutput::Frame(_, size) => {
                        assert_eq!(size, (1, 1));
                        "frame"
                    }
                    ModalSessionOutput::Clear => "clear",
                });
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "event source disappeared");
        assert_eq!(operations, ["frame", "clear"]);
    }

    fn option(label: &str, preview: Option<&str>) -> crate::tools::QuestionOption {
        crate::tools::QuestionOption {
            label: label.to_owned(),
            description: format!("about {label}"),
            preview: preview.map(str::to_owned),
        }
    }

    fn question(
        text: &str,
        multi_select: bool,
        options: Vec<crate::tools::QuestionOption>,
    ) -> Question {
        Question {
            question: text.to_owned(),
            header: "Header".to_owned(),
            options,
            multi_select,
        }
    }

    fn press(dialog: &mut QuestionDialog, code: KeyCode) -> DialogOutcome {
        dialog.handle_key_event(&KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn type_text(dialog: &mut QuestionDialog, text: &str) {
        for character in text.chars() {
            let outcome = press(dialog, KeyCode::Char(character));
            assert_eq!(outcome, DialogOutcome::Pending);
        }
    }

    /// The single-question, single-select path: Enter on an option auto-submits
    /// (`AskUserQuestionPermissionRequest.tsx:442-450`).
    #[test]
    fn single_select_answers_on_enter_and_auto_submits() {
        let questions = vec![question(
            "Which library?",
            false,
            vec![option("date-fns", None), option("moment", None)],
        )];
        let mut dialog = QuestionDialog::new(&questions);
        assert_eq!(press(&mut dialog, KeyCode::Down), DialogOutcome::Pending);
        let outcome = press(&mut dialog, KeyCode::Enter);
        let DialogOutcome::Answered(answers) = outcome else {
            panic!("expected an answer, got {outcome:?}");
        };
        assert_eq!(
            answers.answers,
            vec![("Which library?".to_owned(), "moment".to_owned())]
        );
        assert!(answers.annotations.is_empty());
    }

    /// Digits pick by index without moving focus first
    /// (`use-select-input.ts:255-281`).
    #[test]
    fn digits_select_an_option_by_its_one_based_index() {
        let questions = vec![question(
            "Which library?",
            false,
            vec![option("date-fns", None), option("moment", None)],
        )];
        let mut dialog = QuestionDialog::new(&questions);
        let DialogOutcome::Answered(answers) = press(&mut dialog, KeyCode::Char('2')) else {
            panic!("digit did not submit");
        };
        assert_eq!(answers.answers[0].1, "moment");
    }

    /// Space toggles in toggle order, Enter on the Submit row advances to the
    /// review screen, and the answer is legacy's `", "` join.
    #[test]
    fn multi_select_space_toggles_and_submit_joins_in_toggle_order() {
        let questions = vec![question(
            "Which features?",
            true,
            vec![option("auth", None), option("billing", None)],
        )];
        let mut dialog = QuestionDialog::new(&questions);
        assert_eq!(
            press(&mut dialog, KeyCode::Char(' ')),
            DialogOutcome::Pending
        );
        assert_eq!(press(&mut dialog, KeyCode::Down), DialogOutcome::Pending);
        assert_eq!(
            press(&mut dialog, KeyCode::Char(' ')),
            DialogOutcome::Pending
        );
        // Down twice: Other, then the Submit row.
        assert_eq!(press(&mut dialog, KeyCode::Down), DialogOutcome::Pending);
        assert_eq!(press(&mut dialog, KeyCode::Down), DialogOutcome::Pending);
        assert_eq!(press(&mut dialog, KeyCode::Enter), DialogOutcome::Pending);
        assert!(dialog.in_submit_view());
        let DialogOutcome::Answered(answers) = press(&mut dialog, KeyCode::Enter) else {
            panic!("submit view did not answer");
        };
        assert_eq!(answers.answers[0].1, "auth, billing");
    }

    /// The "Other" row is an inline text field; its text is both the answer and
    /// the question's `notes` annotation (`submitAnswers`, `:381-397`).
    #[test]
    fn other_text_becomes_the_answer_and_the_notes_annotation() {
        let questions = vec![question(
            "Which library?",
            false,
            vec![option("date-fns", None), option("moment", None)],
        )];
        let mut dialog = QuestionDialog::new(&questions);
        assert_eq!(press(&mut dialog, KeyCode::Down), DialogOutcome::Pending);
        assert_eq!(press(&mut dialog, KeyCode::Down), DialogOutcome::Pending);
        type_text(&mut dialog, "custom");
        let DialogOutcome::Answered(answers) = press(&mut dialog, KeyCode::Enter) else {
            panic!("Other did not submit");
        };
        assert_eq!(
            answers.answers,
            vec![("Which library?".to_owned(), "custom".to_owned())]
        );
        assert_eq!(
            answers.annotations,
            vec![(
                "Which library?".to_owned(),
                Annotation {
                    preview: None,
                    notes: Some("custom".to_owned()),
                }
            )]
        );
    }

    /// The Other text is added to a multiSelect answer only when the row itself
    /// is toggled, but it is always reported as notes — legacy's exact split.
    #[test]
    fn multi_select_other_text_is_joined_and_annotated() {
        let questions = vec![question(
            "Which features?",
            true,
            vec![option("auth", None), option("billing", None)],
        )];
        let mut dialog = QuestionDialog::new(&questions);
        // Down to Other before typing: option rows ignore letters.
        assert_eq!(press(&mut dialog, KeyCode::Down), DialogOutcome::Pending);
        assert_eq!(press(&mut dialog, KeyCode::Down), DialogOutcome::Pending);
        type_text(&mut dialog, "cache");
        assert_eq!(
            press(&mut dialog, KeyCode::Char(' ')),
            DialogOutcome::Pending
        );
        assert_eq!(press(&mut dialog, KeyCode::Down), DialogOutcome::Pending);
        assert_eq!(press(&mut dialog, KeyCode::Enter), DialogOutcome::Pending);
        let DialogOutcome::Answered(answers) = press(&mut dialog, KeyCode::Enter) else {
            panic!("submit view did not answer");
        };
        assert_eq!(answers.answers[0].1, "cache");
        assert_eq!(answers.annotations[0].1.notes.as_deref(), Some("cache"));
    }

    /// Two questions: answering each advances, and the review screen returns
    /// both in question order.
    #[test]
    fn multiple_questions_advance_and_review_returns_both() {
        let questions = vec![
            question(
                "Which library?",
                false,
                vec![option("date-fns", None), option("moment", None)],
            ),
            question(
                "Which runtime?",
                false,
                vec![option("node", None), option("bun", None)],
            ),
        ];
        let mut dialog = QuestionDialog::new(&questions);
        assert_eq!(press(&mut dialog, KeyCode::Enter), DialogOutcome::Pending);
        assert_eq!(dialog.index(), 1);
        assert_eq!(press(&mut dialog, KeyCode::Down), DialogOutcome::Pending);
        assert_eq!(press(&mut dialog, KeyCode::Enter), DialogOutcome::Pending);
        assert!(dialog.in_submit_view());
        assert_eq!(
            press(&mut dialog, KeyCode::Tab),
            DialogOutcome::Pending,
            "Tab at the submit view is bounded"
        );
        let DialogOutcome::Answered(answers) = press(&mut dialog, KeyCode::Enter) else {
            panic!("submit view did not answer");
        };
        assert_eq!(
            answers.answers,
            vec![
                ("Which library?".to_owned(), "date-fns".to_owned()),
                ("Which runtime?".to_owned(), "bun".to_owned()),
            ]
        );
    }

    /// Esc is a cancellation at every screen, matching legacy's `onCancel` path.
    #[test]
    fn escape_cancels_from_a_question_and_from_the_review_screen() {
        let questions = vec![
            question(
                "Which library?",
                false,
                vec![option("date-fns", None), option("moment", None)],
            ),
            question(
                "Which runtime?",
                false,
                vec![option("node", None), option("bun", None)],
            ),
        ];
        let mut dialog = QuestionDialog::new(&questions);
        assert_eq!(press(&mut dialog, KeyCode::Esc), DialogOutcome::Cancelled);

        let mut dialog = QuestionDialog::new(&questions);
        press(&mut dialog, KeyCode::Enter);
        press(&mut dialog, KeyCode::Enter);
        assert!(dialog.in_submit_view());
        assert_eq!(press(&mut dialog, KeyCode::Esc), DialogOutcome::Cancelled);
        // The Cancel row is the second one in the review list.
        let mut dialog = QuestionDialog::new(&questions);
        press(&mut dialog, KeyCode::Enter);
        press(&mut dialog, KeyCode::Enter);
        assert_eq!(press(&mut dialog, KeyCode::Down), DialogOutcome::Pending);
        assert_eq!(press(&mut dialog, KeyCode::Enter), DialogOutcome::Cancelled);
    }

    /// The answer JSON is legacy's `{questions, answers, annotations}` object,
    /// and the text form is `mapToolResultToToolResultBlockParam`'s sentence.
    #[test]
    fn answer_json_matches_the_legacy_output_shape() {
        let questions = vec![question(
            "Which library?",
            false,
            vec![
                option("date-fns", Some("<div>small</div>")),
                option("moment", None),
            ],
        )];
        let mut dialog = QuestionDialog::new(&questions);
        let DialogOutcome::Answered(answers) = press(&mut dialog, KeyCode::Enter) else {
            panic!("expected an answer");
        };

        assert_eq!(
            format_answers(&answers.answers, &answers.annotations),
            "User has answered your questions: \"Which library?\"=\"date-fns\" selected preview:\n<div>small</div>. You can now continue with the user's answers in mind."
        );
        assert_eq!(
            outcome_json(&questions, &answers.answers, &answers.annotations),
            json!({
                "questions": [{
                    "question": "Which library?",
                    "header": "Header",
                    "multiSelect": false,
                    "options": [
                        {"label": "date-fns", "description": "about date-fns", "preview": "<div>small</div>"},
                        {"label": "moment", "description": "about moment"}
                    ]
                }],
                "answers": {"Which library?": "date-fns"},
                "annotations": {"Which library?": {"preview": "<div>small</div>"}}
            })
        );
    }

    /// The preview pane renders the focused option's content verbatim — the
    /// documented divergence from `applyMarkdown` styling.
    #[test]
    fn the_preview_pane_shows_the_focused_option_content_as_text() {
        let questions = vec![question(
            "Which mockup?",
            false,
            vec![
                option("boxed", Some("<div>boxed</div>\nsecond line")),
                option("plain", None),
            ],
        )];
        let mut dialog = QuestionDialog::new(&questions);
        assert_eq!(press(&mut dialog, KeyCode::Down), DialogOutcome::Pending);
        assert_eq!(press(&mut dialog, KeyCode::Up), DialogOutcome::Pending);
        let text = dialog
            .lines(80)
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("<div>boxed</div>"), "{text}");
        assert!(text.contains("second line"), "{text}");
        assert!(text.contains('\u{250c}'), "a bordered box is drawn: {text}");
    }

    fn rendered_text(dialog: &QuestionDialog, width: u16) -> String {
        dialog
            .lines(width)
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The "Chat about this" footer is a rendered row, not just a keyboard
    /// destination: legacy numbers it below the select and moves the pointer
    /// onto it (`QuestionView.tsx:334-389`). Before this the focus could reach
    /// a row the frame never drew.
    #[test]
    fn the_chat_about_this_row_is_drawn_and_can_be_submitted() {
        let questions = vec![question(
            "Which library?",
            false,
            vec![option("date-fns", None), option("moment", None)],
        )];
        let mut dialog = QuestionDialog::new(&questions);
        let text = rendered_text(&dialog, 80);
        assert!(text.contains("4. Chat about this"), "{text}");
        assert!(!text.contains("> 4. Chat about this"), "{text}");
        // Option 1, option 2, Other, footer.
        for _ in 0..3 {
            assert_eq!(press(&mut dialog, KeyCode::Down), DialogOutcome::Pending);
        }
        let text = rendered_text(&dialog, 80);
        assert!(text.contains("> 4. Chat about this"), "{text}");
        let DialogOutcome::Feedback(feedback) = press(&mut dialog, KeyCode::Enter) else {
            panic!("Enter on the footer must reject with feedback");
        };
        assert!(feedback.contains("clarify these questions"), "{feedback}");
        assert!(feedback.contains("(No answer provided)"), "{feedback}");
    }

    /// `Select`'s focus wraps inside its own option rows; the footer is
    /// outside it (`use-select-navigation.ts:128-136`). Up from the first
    /// option goes to Other, not to the multiSelect Submit row, and Down on
    /// the footer stays there.
    #[test]
    fn up_from_the_first_option_wraps_inside_the_select_not_into_the_footer() {
        let single = vec![question(
            "Which library?",
            false,
            vec![option("date-fns", None), option("moment", None)],
        )];
        let mut dialog = QuestionDialog::new(&single);
        assert_eq!(press(&mut dialog, KeyCode::Up), DialogOutcome::Pending);
        assert_eq!(dialog.states[0].focus, 2, "wraps to Other");
        assert_eq!(press(&mut dialog, KeyCode::Down), DialogOutcome::Pending);
        assert_eq!(dialog.states[0].focus, 3, "then into the footer");
        assert_eq!(press(&mut dialog, KeyCode::Down), DialogOutcome::Pending);
        assert_eq!(dialog.states[0].focus, 3, "Down on the footer stays");
        assert_eq!(press(&mut dialog, KeyCode::Up), DialogOutcome::Pending);
        assert_eq!(dialog.states[0].focus, 2, "Up returns to the last row");

        let mut dialog = QuestionDialog::new(&single);
        assert_eq!(
            press(&mut dialog, KeyCode::Char('j')),
            DialogOutcome::Pending
        );
        assert_eq!(
            dialog.states[0].focus, 0,
            "single-select has no j/k binding"
        );

        let multi = vec![question(
            "Which features?",
            true,
            vec![option("auth", None), option("billing", None)],
        )];
        let mut dialog = QuestionDialog::new(&multi);
        assert_eq!(press(&mut dialog, KeyCode::Up), DialogOutcome::Pending);
        assert_eq!(
            dialog.states[0].focus, 2,
            "wraps to Other, not the Submit row"
        );
        // Other is a text field: j/k type there instead of navigating.
        assert_eq!(
            press(&mut dialog, KeyCode::Char('j')),
            DialogOutcome::Pending
        );
        assert_eq!(dialog.states[0].focus, 2);
        assert_eq!(dialog.states[0].other, "j");

        // On option rows `j`/`k` are the multiSelect aliases for Down/Up.
        let mut dialog = QuestionDialog::new(&multi);
        assert_eq!(press(&mut dialog, KeyCode::Down), DialogOutcome::Pending);
        assert_eq!(dialog.states[0].focus, 1);
        assert_eq!(
            press(&mut dialog, KeyCode::Char('k')),
            DialogOutcome::Pending
        );
        assert_eq!(dialog.states[0].focus, 0, "k moves up an option");
        assert_eq!(
            press(&mut dialog, KeyCode::Char('k')),
            DialogOutcome::Pending
        );
        assert_eq!(
            dialog.states[0].focus, 2,
            "k at the first option wraps to Other"
        );
        assert_eq!(press(&mut dialog, KeyCode::Down), DialogOutcome::Pending);
        assert_eq!(dialog.states[0].focus, 3, "Down reaches the Submit row");
        assert_eq!(
            press(&mut dialog, KeyCode::Char('j')),
            DialogOutcome::Pending
        );
        assert_eq!(
            dialog.states[0].focus, 4,
            "j from Submit falls through to the footer like Down"
        );
    }

    /// Legacy mounts the Tabs bindings with
    /// `isActive: !(isInTextInput && !isInSubmitView)`
    /// (`AskUserQuestionPermissionRequest.tsx:525-530`). While the Other input
    /// is focused, Left/Right belong to its caret and Tab must not change the
    /// question; Up/Down stay live there (`use-select-input.ts:165-190`).
    #[test]
    fn tab_and_horizontal_arrows_do_not_leave_the_other_input() {
        let questions = vec![
            question("First?", false, vec![option("one", None)]),
            question("Second?", false, vec![option("two", None)]),
        ];
        let mut dialog = QuestionDialog::new(&questions);
        assert_eq!(press(&mut dialog, KeyCode::Down), DialogOutcome::Pending);
        assert_eq!(dialog.states[0].focus, 1, "Down reaches Other");
        type_text(&mut dialog, "half-typed");
        for code in [
            KeyCode::Left,
            KeyCode::Right,
            KeyCode::Tab,
            KeyCode::BackTab,
        ] {
            assert_eq!(press(&mut dialog, code), DialogOutcome::Pending);
            assert_eq!(dialog.index(), 0, "{code:?} must not switch questions");
            assert_eq!(dialog.states[0].focus, 1, "{code:?} keeps Other focused");
            assert_eq!(dialog.states[0].other, "half-typed");
        }
        assert_eq!(press(&mut dialog, KeyCode::Up), DialogOutcome::Pending);
        assert_eq!(dialog.states[0].focus, 0, "Up still leaves Other");
        assert_eq!(
            dialog.states[0].other, "half-typed",
            "and the typed answer survives"
        );
        assert_eq!(press(&mut dialog, KeyCode::Right), DialogOutcome::Pending);
        assert_eq!(dialog.index(), 1, "outside the input Right switches");
    }

    /// Exiting through `drive` (the painter's event seam) erases every row it
    /// painted, and an exhausted event stream is a cancellation rather than an
    /// empty answer.
    #[test]
    fn drive_cancels_on_an_exhausted_event_stream_and_erases_its_rows() {
        let questions = vec![question(
            "Which library?",
            false,
            vec![option("date-fns", None), option("moment", None)],
        )];
        let mut dialog = QuestionDialog::new(&questions);
        let mut out = Vec::new();
        let outcome = drive(&mut out, &mut dialog, 80, std::iter::empty()).unwrap();
        assert_eq!(outcome, DialogOutcome::Cancelled);
        let printed = String::from_utf8(out).unwrap();
        let rows = printed.matches("\r\n").count();
        assert!(rows > 0, "the dialog painted");
        assert!(
            printed.contains(&format!("\u{1b}[{}A", rows)),
            "the erase walks back over exactly those rows: {printed:?}"
        );
    }

    #[test]
    fn a_short_question_frame_follows_focus_through_a_long_preview() {
        let preview = "你好世界\n".repeat(20);
        let questions = [question(
            "Choose a layout",
            false,
            vec![option("first", Some(&preview)), option("second", None)],
        )];
        let mut dialog = QuestionDialog::new(&questions);
        for (code, focus) in [(None, "> 1. first"), (Some(KeyCode::Down), "> 2. second")] {
            if let Some(code) = code {
                assert_eq!(press(&mut dialog, code), DialogOutcome::Pending);
            }
            let frame = dialog.render_in(30, 4);
            let lines = ui::lines_at(&frame.buffer, 0);
            assert_eq!(lines.len(), 3);
            assert_eq!(lines.first().map(String::as_str), Some("Choose a layout"));
            assert!(
                lines.iter().any(|line| line.starts_with(focus)),
                "{lines:?}"
            );
        }
        assert!(matches!(
            press(&mut dialog, KeyCode::Enter),
            DialogOutcome::Answered(_)
        ));
    }

    #[test]
    fn a_resized_question_keeps_typed_text_and_erases_only_the_new_height() {
        let questions = [question(
            "Which option?",
            false,
            vec![option("preset", None)],
        )];
        let mut dialog = QuestionDialog::new(&questions);
        let input = "abcdefghijklmnopqrstuvwx";
        let events = [
            Event::Resize(16, 3),
            Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
            Event::Paste(input.to_owned()),
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        ];
        let mut out = Vec::new();
        let DialogOutcome::Answered(answers) =
            drive(&mut out, &mut dialog, 80, events.into_iter()).unwrap()
        else {
            panic!("the focused Other row must remain usable");
        };
        assert_eq!(answers.answers[0].1, input);
        let bytes = String::from_utf8(out).unwrap();
        let (_, resized) = bytes
            .split_once("\u{1b}[2J")
            .expect("resize clears stale screen geometry");
        assert!(resized.contains("vwx"), "{resized:?}");
        assert!(resized.ends_with("\u{1b}[2A\u{1b}[J"), "{resized:?}");
        assert!(
            !resized.contains("\u{1b}[3J"),
            "resize must not purge scrollback"
        );
    }

    #[test]
    fn a_one_row_terminal_does_not_scroll_the_dialog_away() {
        let questions = [question("Pick one", false, vec![option("visible", None)])];
        let mut dialog = QuestionDialog::new(&questions);
        let mut out = Vec::new();
        let outcome = drive_modal(
            &mut out,
            &mut dialog,
            (20, 1),
            QuestionDialog::render_in,
            handle_event,
            || Ok(ModalEvent::Closed),
            DialogOutcome::Cancelled,
        )
        .unwrap();
        assert_eq!(outcome, DialogOutcome::Cancelled);
        let bytes = String::from_utf8(out).unwrap();
        assert!(bytes.contains("visible"), "{bytes:?}");
        assert!(!bytes.contains('\n'), "{bytes:?}");
        assert!(!bytes.contains("\u{1b}[1A"), "{bytes:?}");
    }

    #[test]
    fn long_option_labels_and_cjk_headers_stay_on_one_row_per_choice() {
        let mut long = option(
            "\u{6a21}\u{578b}\u{90e8}\u{7f72}\u{6d4b}\u{8bd5}\u{ff1a}\u{643a}\u{5e26}\u{8def}\u{5f84}\u{7684}\u{9009}\u{9879}",
            None,
        );
        long.description =
            "\u{63cf}\u{8ff0}".repeat(40) + " plain words that can wrap with their indent";
        let questions = vec![Question {
            question: "Which deployment should this session use?".to_owned(),
            header: "\u{90e8}\u{7f72}\u{9009}\u{62e9}\u{5668}".repeat(10),
            options: vec![long, option("short", None)],
            multi_select: true,
        }];
        let dialog = QuestionDialog::new(&questions);
        for width in [24u16, 40, 60, 80, 120] {
            let rendered = dialog.render(width);
            let rows = ui::plain_rows(&rendered.buffer);
            assert!(
                rows.iter()
                    .all(|row| Span::raw(row.as_str()).width() <= usize::from(width)),
                "{width}: {rows:?}"
            );
            let choices = rows
                .iter()
                .filter(|row| {
                    let text = row.trim_start_matches([' ', '>']);
                    let Some((number, _)) = text.split_once(". ") else {
                        return false;
                    };
                    !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
                })
                .count();
            // Two options plus Other and Chat about this are numbered; Submit is not.
            assert_eq!(
                choices, 4,
                "{width}: a label wrapped into a phantom row: {rows:?}"
            );
        }
    }
}
