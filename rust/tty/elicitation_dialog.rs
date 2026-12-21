//! The interactive MCP elicitation prompt.
//!
//! Ported from `src/components/mcp/ElicitationDialog.tsx` (mounted by
//! `src/screens/REPL.tsx:55`) and the validation helpers in
//! `src/utils/mcp/elicitationValidation.ts`. Legacy queues the request from
//! `src/services/mcp/elicitationHandler.ts`; this port answers it from the
//! threaded responder seam in [`crate::mcp`], which `run_tui` installs for the
//! lifetime of the interactive loop.
//!
//! # Form mode
//!
//! [`ElicitationDialog`] renders the `requestedSchema` properties in the order
//! `serde_json` stores them (alphabetical: this crate builds JSON maps with a
//! `BTreeMap`, so the server's insertion order is not preserved) and reproduces
//! the dialog's field contract:
//!
//! * `string` (plain, or `format: email|uri|date|date-time`) is an inline text
//!   field. Typing validates on every keystroke exactly as legacy's
//!   `handleTextInputChange` -> `commitTextField` does; an invalid value is kept
//!   as text, carries the legacy error string, and blocks Accept.
//! * `number` / `integer` are text fields whose value is coerced and range
//!   checked by [`crate::mcp::validate_elicitation_input`] (the port of
//!   `validateElicitationInput`).
//! * `boolean` is toggled with Space (unset -> `true` -> `false`), unset with
//!   Backspace, and accepts `y`/`n` as direct answers (legacy's yes/no
//!   typeahead, `ElicitationDialog.tsx:671-675`).
//! * a single-select enum (`enum`, `enumNames`, or `oneOf` const/title) renders
//!   as a collapsed accordion: Right expands, Up/Down move, Space selects and
//!   collapses, Enter selects/collapses/advances, Backspace unsets.
//! * a multi-select enum (`type: "array"` with `items.enum`/`items.anyOf`)
//!   renders the same accordion with Space toggling an option and Enter
//!   checking the focused one before advancing. `minItems`/`maxItems` use
//!   legacy's error text (`"Select at least N item(s)"`).
//! * `required` fields carry the `This field is required` error when Accept is
//!   pressed without a value (`validateRequired`, `:731-743`).
//! * `title` and `description` render above the value; the field name is the
//!   fallback label, as in legacy (`schema.title || name`, `:807-809`).
//! * `default` values seed the form and text defaults are validated at open
//!   time, matching `ElicitationDialog.tsx:161-185`.
//!
//! Up/Down cycle through the fields and the two buttons (`schemaFields.length +
//! 2`, `:314-327`), Enter on a field advances, Left/Right switch Accept and
//! Decline, and Esc is `cancel` (the `Dialog`'s `onCancel`,
//! `:957`). There is no phase-2 waiting state: this port answers the server
//! request directly, so Accept returns `{action:"accept"}` for URL mode and the
//! caller opens the page ([`ask`]) the way legacy's `handleAccept` does
//! (`:1050-1056`).
//!
//! # URL mode
//!
//! The URL branch is the consent screen only: the message, the URL with its
//! host emphasised, and Accept/Decline. Accept opens the page with the same
//! `rundll32 url,OpenURL` invocation [`crate::auth`] uses (no shell, so a query
//! string is not re-parsed); the accept result carries no content because
//! `ElicitResultSchema` has none for that mode.
//!
//! # Row accounting
//!
//! Same rule as [`super::approval_dialog`] and [`super::question_dialog`]:
//! [`ElicitationDialog::render`] builds one buffer, and its height is both what
//! the painter prints and what it erases. Tests drive `drive` with constructed
//! [`Event`]s and assert the printed rows are walked back exactly.
//!
//! # Keys a test cannot prove
//!
//! The tests below construct [`KeyEvent`]s, so they prove the mapping from
//! crossterm codes to answers, not that a real console delivers those codes.
//! No PTY test is run for this dialog; `crate::pty` covers the shell's turn
//! loop, not this responder.
use crossterm::event::{Event, KeyEvent, KeyEventKind};
use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use serde_json::{Map, Value};
use std::io::{self, Write};

use super::question_dialog::{ModalEvent, ModalLayout, drive_modal, editable_spans, run_modal};
use super::{
    InputEvent, busy_turn::DialogPause, interactive_terminal_available, map_key, theme, ui,
};
use crate::mcp::{
    ElicitationAction, ElicitationPrompt, ElicitationRequest, ElicitationResponder,
    ElicitationResult, validate_elicitation_input,
};

/// Legacy's required-field message (`updateValidationError(field, 'This field is
/// required')`, `ElicitationDialog.tsx:342,615`).
const REQUIRED_ERROR: &str = "This field is required";

/// Placeholder shown for an unset value (`not set`, a dim italic span in
/// legacy's renderer, `:851-924`).
const NOT_SET: &str = "not set";

/// One answer from the dialog. `Pending` is not returned by [`drive`]/[`run`];
/// it is the per-keystroke "still open" value.
#[derive(Clone, Debug, PartialEq)]
pub enum ElicitationOutcome {
    Pending,
    Answered(ElicitationResult),
}

/// One selectable value and its display label.
#[derive(Clone, Debug, PartialEq, Eq)]
struct EnumOption {
    value: String,
    label: String,
}

/// The field shapes `PrimitiveSchemaDefinitionSchema` allows.
#[derive(Clone, Debug, PartialEq, Eq)]
enum FieldKind {
    /// `string` (plain) or a formatted/number string coerced on commit.
    /// `plain` is `true` only when the schema has no `format`; legacy's
    /// `commitTextField` keeps an empty value set for a plain string and unsets
    /// every other text type (`:365-382`).
    Text {
        plain: bool,
    },
    Boolean,
    Enum,
    MultiSelect {
        min_items: Option<usize>,
        max_items: Option<usize>,
    },
}

/// One `requestedSchema.properties` entry.
#[derive(Clone, Debug)]
struct Field {
    name: String,
    title: Option<String>,
    description: Option<String>,
    required: bool,
    kind: FieldKind,
    options: Vec<EnumOption>,
    schema: Value,
}

impl Field {
    fn label(&self) -> &str {
        self.title.as_deref().unwrap_or(&self.name)
    }
}

/// The mutable value/error state of one field.
#[derive(Clone, Debug, Default)]
struct FieldState {
    /// Raw text for [`FieldKind::Text`].
    text: String,
    /// Caret position in `text`, counted in characters.
    caret: usize,
    /// Committed value. `None` means the field is unset.
    value: Option<Value>,
    /// Legacy's `validationErrors[fieldName]`.
    error: Option<String>,
    /// Enum/multi-select accordion state (`expandedAccordion`,
    /// `accordionOptionIndex`).
    expanded: bool,
    option: usize,
}

/// Which row owns the keyboard: a field, or one of the two buttons.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Focus {
    Field(usize),
    Accept,
    Decline,
}

/// The form half of the dialog.
struct FormState {
    fields: Vec<Field>,
    states: Vec<FieldState>,
    focus: Focus,
}

/// The URL half of the dialog.
struct UrlState {
    url: String,
    accept_focused: bool,
}

enum DialogKind {
    Form(FormState),
    Url(UrlState),
}

/// The whole dialog: the server's message plus the mode-specific state.
pub struct ElicitationDialog {
    server: String,
    message: String,
    kind: DialogKind,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl ElicitationDialog {
    pub fn new(server: &str, request: &ElicitationRequest) -> Self {
        match request {
            ElicitationRequest::Form {
                message,
                requested_schema,
            } => {
                let fields = fields_from_schema(requested_schema);
                let states = fields.iter().map(default_state).collect();
                let focus = if fields.is_empty() {
                    Focus::Accept
                } else {
                    Focus::Field(0)
                };
                Self {
                    server: server.to_owned(),
                    message: message.clone(),
                    kind: DialogKind::Form(FormState {
                        fields,
                        states,
                        focus,
                    }),
                }
            }
            ElicitationRequest::Url { message, url, .. } => Self {
                server: server.to_owned(),
                message: message.clone(),
                kind: DialogKind::Url(UrlState {
                    url: url.clone(),
                    accept_focused: true,
                }),
            },
        }
    }

    /// One keystroke. A non-press/repeat event is ignored so a console's
    /// release events cannot double-apply, matching both sibling dialogs.
    pub fn handle_key_event(&mut self, key: &KeyEvent) -> ElicitationOutcome {
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return ElicitationOutcome::Pending;
        }
        self.handle(map_key(key))
    }

    fn handle(&mut self, event: InputEvent) -> ElicitationOutcome {
        match &mut self.kind {
            DialogKind::Form(form) => form.handle(event),
            DialogKind::Url(url) => url.handle(event),
        }
    }

    /// The dialog's rows. Everything the frame shows is built here once, so the
    /// printed and erased row counts always agree.
    fn layout(&self, width: u16) -> ModalLayout {
        match &self.kind {
            DialogKind::Form(form) => form.lines(&self.server, &self.message, width),
            DialogKind::Url(url) => url.lines(&self.server, &self.message, width),
        }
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

// ---------------------------------------------------------------------------
// schema -> fields
// ---------------------------------------------------------------------------

fn string_field(definition: &Value, key: &str) -> Option<String> {
    definition
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn usize_field(definition: &Value, key: &str) -> Option<usize> {
    definition
        .get(key)
        .and_then(Value::as_f64)
        .map(|value| value.max(0.0) as usize)
}

fn field_kind(definition: &Value) -> FieldKind {
    match definition.get("type").and_then(Value::as_str) {
        Some("boolean") => FieldKind::Boolean,
        Some("array") => FieldKind::MultiSelect {
            min_items: usize_field(definition, "minItems"),
            max_items: usize_field(definition, "maxItems"),
        },
        Some("string") if definition.get("enum").is_some() || definition.get("oneOf").is_some() => {
            FieldKind::Enum
        }
        Some("string") => FieldKind::Text {
            plain: definition.get("format").and_then(Value::as_str).is_none(),
        },
        // `number` / `integer`; `parse_elicitation_request` rejected anything
        // else before this dialog was built.
        _ => FieldKind::Text { plain: false },
    }
}

/// Option values and labels for a single- or multi-select enum.
///
/// `oneOf`/`anyOf` carry `{const, title}`; the legacy `enum` shape pairs values
/// with `enumNames` when present (`getEnumLabels`,
/// `elicitationValidation.ts:102-119`).
fn enum_options(definition: &Value) -> Vec<EnumOption> {
    let collection = definition
        .get("items")
        .filter(|_| definition.get("type").and_then(Value::as_str) == Some("array"))
        .unwrap_or(definition);
    if let Some(one_of) = collection.get("oneOf").and_then(Value::as_array) {
        return one_of
            .iter()
            .filter_map(|item| {
                let value = item.get("const")?.as_str()?.to_owned();
                let label = item
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or(&value)
                    .to_owned();
                Some(EnumOption { value, label })
            })
            .collect();
    }
    if let Some(any_of) = collection.get("anyOf").and_then(Value::as_array) {
        return any_of
            .iter()
            .filter_map(|item| {
                let value = item.get("const")?.as_str()?.to_owned();
                let label = item
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or(&value)
                    .to_owned();
                Some(EnumOption { value, label })
            })
            .collect();
    }
    let Some(values) = collection.get("enum").and_then(Value::as_array) else {
        return Vec::new();
    };
    let names = definition.get("enumNames").and_then(Value::as_array);
    values
        .iter()
        .enumerate()
        .filter_map(|(index, value)| {
            let value = value.as_str()?.to_owned();
            let label = names
                .and_then(|names| names.get(index))
                .and_then(Value::as_str)
                .unwrap_or(&value)
                .to_owned();
            Some(EnumOption { value, label })
        })
        .collect()
}

fn fields_from_schema(schema: &Value) -> Vec<Field> {
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return Vec::new();
    };
    properties
        .iter()
        .map(|(name, definition)| {
            let kind = field_kind(definition);
            let options = match kind {
                FieldKind::Enum | FieldKind::MultiSelect { .. } => enum_options(definition),
                _ => Vec::new(),
            };
            Field {
                name: name.clone(),
                title: string_field(definition, "title"),
                description: string_field(definition, "description"),
                required: required.contains(&name.as_str()),
                kind,
                options,
                schema: definition.clone(),
            }
        })
        .collect()
}

/// `String(value)` for the JSON scalars a text field can default to. Integral
/// numbers render without `.0`, as JavaScript's `String(n)` does.
fn js_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => number.to_string(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn default_state(field: &Field) -> FieldState {
    let default = field.schema.get("default");
    match &field.kind {
        FieldKind::Text { .. } => {
            let Some(default) = default else {
                return FieldState::default();
            };
            let text = js_string(default);
            let mut state = FieldState {
                caret: text.chars().count(),
                text,
                // Legacy seeds `formValues` with the raw default and only then
                // validates the string form (`ElicitationDialog.tsx:161-185`).
                value: Some(default.clone()),
                ..FieldState::default()
            };
            if !state.text.is_empty() {
                // The default stays in `formValues`; validation only decides
                // whether the seeded value already carries an error.
                state.error = validate_elicitation_input(&state.text, &field.schema).error;
            }
            state
        }
        FieldKind::Boolean => FieldState {
            value: default.and_then(Value::as_bool).map(Value::Bool),
            ..FieldState::default()
        },
        FieldKind::Enum => FieldState {
            // Legacy seeds `formValues` with the raw default, in-enum or not;
            // the renderer and `getEnumLabel` fall back to the raw value.
            value: default
                .and_then(Value::as_str)
                .map(|value| Value::String(value.to_owned())),
            ..FieldState::default()
        },
        FieldKind::MultiSelect { .. } => {
            let selected: Vec<Value> = default
                .and_then(Value::as_array)
                .map(|values| {
                    values
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|value| Value::String(value.to_owned()))
                        .collect()
                })
                .unwrap_or_default();
            FieldState {
                value: if selected.is_empty() {
                    None
                } else {
                    Some(Value::Array(selected))
                },
                ..FieldState::default()
            }
        }
    }
}

// ---------------------------------------------------------------------------
// text editing
// ---------------------------------------------------------------------------

fn byte_index(text: &str, character_index: usize) -> usize {
    text.char_indices()
        .nth(character_index)
        .map(|(index, _)| index)
        .unwrap_or(text.len())
}

fn insert_character(text: &mut String, caret: &mut usize, character: char) {
    let index = byte_index(text, *caret);
    text.insert(index, character);
    *caret += 1;
}

fn remove_before(text: &mut String, caret: &mut usize) {
    if *caret == 0 {
        return;
    }
    let index = byte_index(text, *caret - 1);
    text.remove(index);
    *caret -= 1;
}

fn remove_at(text: &mut String, caret: usize) {
    if caret >= text.chars().count() {
        return;
    }
    let index = byte_index(text, caret);
    text.remove(index);
}

// ---------------------------------------------------------------------------
// form state machine
// ---------------------------------------------------------------------------

/// `validateRequired`'s notion of a missing value
/// (`ElicitationDialog.tsx:731-743`): unset, `null`, the empty string, or an
/// empty array.
fn value_is_missing(value: &Option<Value>) -> bool {
    match value {
        None | Some(Value::Null) => true,
        Some(Value::String(text)) => text.is_empty(),
        Some(Value::Array(values)) => values.is_empty(),
        Some(_) => false,
    }
}

impl FormState {
    fn row_count(&self) -> usize {
        self.fields.len() + 2
    }

    fn focus_row(&self) -> usize {
        match self.focus {
            Focus::Field(index) => index,
            Focus::Accept => self.fields.len(),
            Focus::Decline => self.fields.len() + 1,
        }
    }

    fn set_focus_row(&mut self, row: usize) {
        self.focus = if row < self.fields.len() {
            Focus::Field(row)
        } else if row == self.fields.len() {
            Focus::Accept
        } else {
            Focus::Decline
        };
    }

    fn focused_field(&self) -> Option<usize> {
        match self.focus {
            Focus::Field(index) => Some(index),
            _ => None,
        }
    }

    fn move_focus(&mut self, delta: isize) {
        // Leaving a field collapses its accordion, as legacy's
        // `handleNavigation` does before computing the next row (`:289-327`).
        if let Some(index) = self.focused_field() {
            self.states[index].expanded = false;
        }
        let count = self.row_count() as isize;
        let next = (self.focus_row() as isize + delta).rem_euclid(count);
        self.set_focus_row(next as usize);
        if let Some(index) = self.focused_field() {
            self.states[index].caret = self.states[index].text.chars().count();
        }
    }

    fn handle(&mut self, event: InputEvent) -> ElicitationOutcome {
        match event {
            // Legacy consumes Esc inside an expanded accordion and only
            // collapses it; the dialog's `confirm:no` cancel is inactive while
            // `expandedAccordion` is set (`ElicitationDialog.tsx:490-603`).
            InputEvent::Cancel if self.accordion_open() => {
                self.collapse_accordion();
                return ElicitationOutcome::Pending;
            }
            InputEvent::Cancel | InputEvent::Interrupt | InputEvent::Eof => {
                return ElicitationOutcome::Answered(ElicitationResult {
                    action: ElicitationAction::Cancel,
                    content: None,
                });
            }
            InputEvent::Up => {
                if self.accordion_open() {
                    self.move_accordion(-1);
                } else {
                    self.move_focus(-1);
                }
                return ElicitationOutcome::Pending;
            }
            InputEvent::Down => {
                if self.accordion_open() {
                    self.move_accordion(1);
                } else {
                    self.move_focus(1);
                }
                return ElicitationOutcome::Pending;
            }
            InputEvent::Tab => {
                self.move_focus(1);
                return ElicitationOutcome::Pending;
            }
            InputEvent::BackTab | InputEvent::CycleMode => {
                self.move_focus(-1);
                return ElicitationOutcome::Pending;
            }
            InputEvent::Submit => return self.submit(),
            InputEvent::Char(' ') if self.text_focused() => {
                self.edit_text(|text, caret| insert_character(text, caret, ' '));
                return ElicitationOutcome::Pending;
            }
            InputEvent::Char(' ') => {
                self.space();
                return ElicitationOutcome::Pending;
            }
            InputEvent::Char(character) => {
                if self.text_focused() {
                    self.edit_text(|text, caret| insert_character(text, caret, character));
                } else {
                    self.typed_character(character);
                }
                return ElicitationOutcome::Pending;
            }
            InputEvent::Backspace => {
                if self.text_focused() {
                    self.edit_text(|text, caret| remove_before(text, caret));
                } else {
                    self.unset_focused();
                }
                return ElicitationOutcome::Pending;
            }
            InputEvent::Delete => {
                if self.text_focused() {
                    self.edit_text(|text, caret| remove_at(text, *caret));
                } else {
                    self.unset_focused();
                }
                return ElicitationOutcome::Pending;
            }
            InputEvent::Left => {
                if self.accordion_open() {
                    self.collapse_accordion();
                } else if self.text_focused() {
                    if let Some(index) = self.focused_field() {
                        let caret = &mut self.states[index].caret;
                        *caret = caret.saturating_sub(1);
                    }
                } else if self.focus == Focus::Accept {
                    self.focus = Focus::Decline;
                } else if self.focus == Focus::Decline {
                    self.focus = Focus::Accept;
                }
                return ElicitationOutcome::Pending;
            }
            InputEvent::Right => {
                if self.accordion_open() {
                    // Right is not bound inside the accordion; legacy only
                    // consumes it to expand a collapsed row.
                } else if self.text_focused() {
                    if let Some(index) = self.focused_field() {
                        let state = &mut self.states[index];
                        state.caret = (state.caret + 1).min(state.text.chars().count());
                    }
                } else if self.focus == Focus::Accept {
                    self.focus = Focus::Decline;
                } else if self.focus == Focus::Decline {
                    self.focus = Focus::Accept;
                } else {
                    self.expand_accordion();
                }
                return ElicitationOutcome::Pending;
            }
            InputEvent::Home => {
                if let Some(index) = self.focused_field() {
                    self.states[index].caret = 0;
                }
                return ElicitationOutcome::Pending;
            }
            InputEvent::End => {
                if let Some(index) = self.focused_field() {
                    let state = &mut self.states[index];
                    state.caret = state.text.chars().count();
                }
                return ElicitationOutcome::Pending;
            }
            InputEvent::Paste(text) if self.text_focused() => {
                for character in text.chars().filter(|character| !character.is_control()) {
                    self.edit_text(|text, caret| insert_character(text, caret, character));
                }
                return ElicitationOutcome::Pending;
            }
            _ => return ElicitationOutcome::Pending,
        }
    }

    fn text_focused(&self) -> bool {
        self.focused_field().is_some_and(|index| {
            matches!(self.fields[index].kind, FieldKind::Text { .. })
                && !self.states[index].expanded
        })
    }

    fn accordion_open(&self) -> bool {
        self.focused_field()
            .is_some_and(|index| self.states[index].expanded)
    }

    fn collapse_accordion(&mut self) {
        let Some(index) = self.focused_field() else {
            return;
        };
        // Legacy's Left/Esc arm re-runs `validateMultiSelect` when the
        // accordion closes (`ElicitationDialog.tsx:495-499`), which is what
        // turns a pre-seeded short selection into a visible error.
        if matches!(self.fields[index].kind, FieldKind::MultiSelect { .. }) {
            self.validate_multi(index);
        }
        self.states[index].expanded = false;
    }

    fn move_accordion(&mut self, delta: isize) {
        let Some(index) = self.focused_field() else {
            return;
        };
        let count = self.fields[index].options.len();
        if count == 0 {
            self.states[index].expanded = false;
            return;
        }
        let current = self.states[index].option as isize;
        let next = (current + delta).clamp(0, count as isize - 1);
        if next == current {
            // Up at the first row / Down at the last collapses; Down also
            // advances to the next row, matching `:500-517`.
            self.states[index].expanded = false;
            if delta > 0 {
                self.move_focus(1);
            }
        } else {
            self.states[index].option = next as usize;
        }
    }

    fn expand_accordion(&mut self) {
        let Some(index) = self.focused_field() else {
            return;
        };
        let start = match &self.fields[index].kind {
            FieldKind::Enum => self.states[index]
                .value
                .as_ref()
                .and_then(Value::as_str)
                .and_then(|value| {
                    self.fields[index]
                        .options
                        .iter()
                        .position(|option| option.value == value)
                })
                .unwrap_or(0),
            FieldKind::MultiSelect { .. } => 0,
            _ => return,
        };
        self.states[index].option = start;
        self.states[index].expanded = true;
    }

    fn edit_text(&mut self, edit: impl FnOnce(&mut String, &mut usize)) {
        let Some(index) = self.focused_field() else {
            return;
        };
        {
            let state = &mut self.states[index];
            edit(&mut state.text, &mut state.caret);
        }
        self.commit_text(index);
    }

    /// Legacy `commitTextField` (`:365-383`): empty non-plain strings unset,
    /// an empty plain string stays set once it had a value, and every other
    /// input keeps the raw text plus the validation result.
    fn commit_text(&mut self, index: usize) {
        let field = &self.fields[index];
        let FieldKind::Text { plain } = field.kind else {
            return;
        };
        let raw = self.states[index].text.clone();
        let state = &mut self.states[index];
        if raw.is_empty() {
            if plain && state.value.is_some() {
                state.value = Some(Value::String(String::new()));
                state.error = None;
            } else {
                state.value = None;
                state.error = None;
            }
            return;
        }
        let validation = validate_elicitation_input(&raw, &field.schema);
        state.value = validation
            .value
            .or_else(|| Some(Value::String(raw.clone())));
        state.error = validation.error;
    }

    fn space(&mut self) {
        let Some(index) = self.focused_field() else {
            return;
        };
        if self.states[index].expanded {
            match &self.fields[index].kind {
                FieldKind::Enum => {
                    let option = self.fields[index]
                        .options
                        .get(self.states[index].option)
                        .map(|option| option.value.clone());
                    if let Some(option) = option {
                        self.states[index].value = Some(Value::String(option));
                        self.states[index].error = None;
                    }
                    self.states[index].expanded = false;
                }
                FieldKind::MultiSelect { .. } => {
                    self.toggle_multi_option(index, self.states[index].option);
                }
                _ => self.states[index].expanded = false,
            }
            return;
        }
        match self.fields[index].kind {
            FieldKind::Boolean => {
                let next = match self.states[index].value.as_ref().and_then(Value::as_bool) {
                    Some(true) => false,
                    _ => true,
                };
                self.states[index].value = Some(Value::Bool(next));
                self.states[index].error = None;
            }
            // A collapsed enum/multi-select only expands on Right
            // (`ElicitationDialog.tsx:703-707`); Space is not bound there.
            FieldKind::Enum | FieldKind::MultiSelect { .. } => {}
            FieldKind::Text { .. } => {}
        }
    }

    fn typed_character(&mut self, character: char) {
        let Some(index) = self.focused_field() else {
            return;
        };
        if self.states[index].expanded {
            // Legacy's accordion typeahead jumps to a prefix-matching label
            // (`runTypeahead`, `:459-466`). A single-character match is the
            // useful subset; digits are not bound in this port.
            let lower = character.to_ascii_lowercase();
            if let Some(position) = self.fields[index]
                .options
                .iter()
                .position(|option| option.label.to_ascii_lowercase().starts_with(lower))
            {
                self.states[index].option = position;
            }
            return;
        }
        match self.fields[index].kind {
            FieldKind::Boolean => match character.to_ascii_lowercase() {
                'y' => {
                    self.states[index].value = Some(Value::Bool(true));
                    self.states[index].error = None;
                }
                'n' => {
                    self.states[index].value = Some(Value::Bool(false));
                    self.states[index].error = None;
                }
                _ => {}
            },
            FieldKind::Enum | FieldKind::MultiSelect { .. } => {
                let lower = character.to_ascii_lowercase();
                if let Some(position) = self.fields[index]
                    .options
                    .iter()
                    .position(|option| option.label.to_ascii_lowercase().starts_with(lower))
                {
                    self.states[index].expanded = true;
                    self.states[index].option = position;
                }
            }
            FieldKind::Text { .. } => {}
        }
    }

    fn toggle_multi_option(&mut self, index: usize, option: usize) {
        let Some(choice) = self.fields[index].options.get(option).cloned() else {
            return;
        };
        let mut selected: Vec<String> = self.states[index]
            .value
            .as_ref()
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        if let Some(position) = selected.iter().position(|value| value == &choice.value) {
            selected.remove(position);
        } else {
            selected.push(choice.value);
        }
        self.states[index].value = if selected.is_empty() {
            None
        } else {
            Some(Value::Array(
                selected.into_iter().map(Value::String).collect(),
            ))
        };
        self.validate_multi(index);
    }

    fn validate_multi(&mut self, index: usize) {
        let FieldKind::MultiSelect {
            min_items,
            max_items,
        } = self.fields[index].kind
        else {
            return;
        };
        let selected = self.states[index]
            .value
            .as_ref()
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        let required = self.fields[index].required;
        let too_few = min_items.is_some_and(|min| selected < min && (selected > 0 || required));
        let too_many = max_items.is_some_and(|max| selected > max);
        let error = if too_few {
            let min = min_items.unwrap_or_default();
            Some(format!(
                "Select at least {min} {}",
                if min == 1 { "item" } else { "items" }
            ))
        } else if too_many {
            let max = max_items.unwrap_or_default();
            Some(format!(
                "Select at most {max} {}",
                if max == 1 { "item" } else { "items" }
            ))
        } else {
            None
        };
        self.states[index].error = error;
    }

    fn unset_focused(&mut self) {
        let Some(index) = self.focused_field() else {
            return;
        };
        match self.fields[index].kind {
            FieldKind::Enum => {
                self.states[index].value = None;
                self.states[index].error = None;
                self.states[index].expanded = false;
            }
            FieldKind::MultiSelect { .. } => {
                self.states[index].value = None;
                self.states[index].error = None;
                self.states[index].expanded = false;
            }
            FieldKind::Boolean => {
                self.states[index].value = None;
                self.states[index].error = None;
            }
            FieldKind::Text { .. } => {
                self.states[index].text.clear();
                self.states[index].caret = 0;
                self.commit_text(index);
            }
        }
    }

    fn submit(&mut self) -> ElicitationOutcome {
        let Some(index) = self.focused_field() else {
            return match self.focus {
                Focus::Accept => self.accept(),
                Focus::Decline => ElicitationOutcome::Answered(ElicitationResult {
                    action: ElicitationAction::Decline,
                    content: None,
                }),
                Focus::Field(_) => ElicitationOutcome::Pending,
            };
        };
        if self.states[index].expanded {
            match self.fields[index].kind {
                FieldKind::Enum => {
                    let option = self.fields[index]
                        .options
                        .get(self.states[index].option)
                        .map(|option| option.value.clone());
                    if let Some(option) = option {
                        self.states[index].value = Some(Value::String(option));
                        self.states[index].error = None;
                    }
                    self.states[index].expanded = false;
                    self.move_focus(1);
                }
                FieldKind::MultiSelect { .. } => {
                    let option = self.states[index].option;
                    if let Some(choice) = self.fields[index].options.get(option) {
                        let selected = self.states[index]
                            .value
                            .as_ref()
                            .and_then(Value::as_array)
                            .is_some_and(|values| {
                                values
                                    .iter()
                                    .any(|value| value.as_str() == Some(&choice.value))
                            });
                        if !selected {
                            self.toggle_multi_option(index, option);
                        }
                    }
                    self.states[index].expanded = false;
                    self.move_focus(1);
                }
                _ => self.states[index].expanded = false,
            }
            return ElicitationOutcome::Pending;
        }
        // Text fields commit on every keystroke; Enter just advances, exactly
        // like legacy's `handleTextInputSubmit` -> `handleNavigation('down')`.
        self.move_focus(1);
        ElicitationOutcome::Pending
    }

    /// Legacy's Accept branch (`:607-626`): required errors are written first,
    /// then the dialog refuses while any field still carries an error and moves
    /// the focus to the first bad row.
    fn accept(&mut self) -> ElicitationOutcome {
        for (index, field) in self.fields.iter().enumerate() {
            if field.required && value_is_missing(&self.states[index].value) {
                self.states[index].error = Some(REQUIRED_ERROR.to_owned());
            }
        }
        for index in 0..self.fields.len() {
            if !matches!(self.fields[index].kind, FieldKind::MultiSelect { .. }) {
                continue;
            }
            // `validate_multi` mirrors `validateMultiSelect`, which clears the
            // error when `minItems` is absent. A required field that is still
            // empty must keep the required error written above: legacy fails
            // `validateRequired()` before it reaches the per-field checks
            // (`ElicitationDialog.tsx:607-626,731-743`).
            if self.fields[index].required && value_is_missing(&self.states[index].value) {
                continue;
            }
            self.validate_multi(index);
        }
        if let Some(index) =
            (0..self.fields.len()).find(|index| self.states[*index].error.is_some())
        {
            self.focus = Focus::Field(index);
            self.states[index].caret = self.states[index].text.chars().count();
            return ElicitationOutcome::Pending;
        }
        let mut content = Map::new();
        for (index, field) in self.fields.iter().enumerate() {
            if let Some(value) = &self.states[index].value {
                content.insert(field.name.clone(), value.clone());
            }
        }
        ElicitationOutcome::Answered(ElicitationResult {
            action: ElicitationAction::Accept,
            content: Some(Value::Object(content)),
        })
    }

    // -- rendering ---------------------------------------------------------

    fn lines(&self, server: &str, message: &str, width: u16) -> ModalLayout {
        let theme = theme::current();
        let inactive = theme
            .style("inactive")
            .unwrap_or(Style::default().fg(Color::DarkGray));
        let permission = theme
            .style("permission")
            .unwrap_or(Style::default().fg(Color::Cyan));
        let suggestion = theme
            .style("suggestion")
            .unwrap_or(Style::default().fg(Color::Cyan));
        let success = theme
            .style("success")
            .unwrap_or(Style::default().fg(Color::Green));
        let error_style = theme
            .style("error")
            .unwrap_or(Style::default().fg(Color::Red));
        let ellipsis = theme.style("subtle").unwrap_or(inactive);
        let room = usize::from(width);
        let clip = |line: Line<'static>| ui::trim_line_with_style(&line, room, ellipsis);

        let mut lines = Vec::new();
        lines.push(clip(Line::from(Span::styled(
            format!("MCP server \u{201c}{server}\u{201d} requests your input"),
            permission.add_modifier(Modifier::BOLD),
        ))));
        if !message.is_empty() {
            lines.push(clip(Line::from(Span::styled(
                message.to_owned(),
                Style::default(),
            ))));
        }
        lines.push(Line::default());
        let context = if message.is_empty() { 0..1 } else { 1..2 };
        let mut focused_row = lines.len();

        for (index, field) in self.fields.iter().enumerate() {
            let state = &self.states[index];
            let focused = self.focus == Focus::Field(index);
            if focused {
                focused_row = lines.len();
            }
            let set = state.value.is_some()
                && !matches!(&state.value, Some(Value::String(text)) if text.is_empty())
                && !matches!(&state.value, Some(Value::Array(values)) if values.is_empty());
            let checkbox = if state.error.is_some() {
                "[!]"
            } else if set {
                "[x]"
            } else if field.required {
                "[*]"
            } else {
                "[ ]"
            };
            let checkbox_style = if state.error.is_some() {
                error_style
            } else if set {
                success
            } else if field.required {
                error_style
            } else {
                inactive
            };
            let mut spans = vec![
                Span::styled(
                    if focused { "> " } else { "  " }.to_owned(),
                    if focused { suggestion } else { inactive },
                ),
                Span::styled(checkbox.to_owned(), checkbox_style),
                Span::styled(" ".to_owned(), Style::default()),
                Span::styled(
                    field.label().to_owned(),
                    if focused {
                        Style::default().add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                    },
                ),
                Span::styled(": ".to_owned(), Style::default()),
            ];
            let available = usize::from(width);
            let label_width = spans.iter().map(Span::width).sum::<usize>();
            if focused && available.saturating_sub(label_width) < 6 {
                let value_space = available.div_ceil(2).clamp(5, 24);
                let label_space = available.saturating_sub(value_space + 4);
                spans.truncate(1);
                if label_space > 0 {
                    let label = super::truncate_to_width(field.label(), label_space);
                    spans.push(Span::raw(format!("{label}: ")));
                } else if available < 5 {
                    spans.clear();
                }
            }
            let room = available.saturating_sub(spans.iter().map(Span::width).sum::<usize>());
            if focused && matches!(field.kind, FieldKind::Text { .. }) && !state.text.is_empty() {
                spans.extend(editable_spans(&state.text, state.caret, room, suggestion));
            } else {
                spans.extend(self.value_spans(field, state, inactive));
            }
            lines.push(clip(Line::from(spans)));
            if let Some(description) = &field.description {
                lines.push(clip(Line::from(Span::styled(
                    format!("      {description}"),
                    inactive,
                ))));
            }
            if let Some(error) = &state.error {
                lines.push(clip(Line::from(Span::styled(
                    format!("      {error}"),
                    error_style,
                ))));
            }
            if state.expanded {
                for (option_index, option) in field.options.iter().enumerate() {
                    let selected = match &field.kind {
                        FieldKind::Enum => state
                            .value
                            .as_ref()
                            .and_then(Value::as_str)
                            .is_some_and(|value| value == option.value),
                        FieldKind::MultiSelect { .. } => state
                            .value
                            .as_ref()
                            .and_then(Value::as_array)
                            .is_some_and(|values| {
                                values
                                    .iter()
                                    .any(|value| value.as_str() == Some(&option.value))
                            }),
                        _ => false,
                    };
                    let option_focused = focused && state.option == option_index;
                    if option_focused {
                        focused_row = lines.len();
                    }
                    let indent = if width < 20 { "" } else { "      " };
                    let marker = match &field.kind {
                        FieldKind::Enum if selected => "(o)",
                        FieldKind::Enum => "( )",
                        FieldKind::MultiSelect { .. } if selected => "[x]",
                        _ => "[ ]",
                    };
                    lines.push(clip(Line::from(vec![
                        Span::styled(
                            format!("{indent}{}", if option_focused { "> " } else { "  " }),
                            if option_focused { suggestion } else { inactive },
                        ),
                        Span::styled(
                            format!("{marker} "),
                            if selected { success } else { inactive },
                        ),
                        Span::styled(
                            option.label.clone(),
                            if option_focused {
                                Style::default().add_modifier(Modifier::BOLD)
                            } else {
                                Style::default()
                            },
                        ),
                    ])));
                }
            }
        }

        lines.push(Line::default());
        if !matches!(self.focus, Focus::Field(_)) {
            focused_row = lines.len();
        }
        lines.push(action_line(
            self.focus == Focus::Accept,
            self.focus == Focus::Decline,
            width,
            inactive,
            success,
            error_style,
        ));
        lines.push(Line::default());
        let footer = "Enter to confirm \u{00b7} \u{2191}/\u{2193} navigate \u{00b7} Esc cancel";
        let footer = if Span::raw(footer).width() <= room {
            footer
        } else {
            "Enter \u{00b7} \u{2191}\u{2193} \u{00b7} Esc"
        };
        lines.push(clip(Line::from(Span::styled(footer.to_owned(), inactive))));
        ModalLayout {
            lines,
            focused_row,
            context,
            compact_focus: None,
        }
    }

    fn value_spans(
        &self,
        field: &Field,
        state: &FieldState,
        inactive: Style,
    ) -> Vec<Span<'static>> {
        match &field.kind {
            FieldKind::Text { .. } => {
                if !state.text.is_empty() {
                    vec![Span::raw(state.text.clone())]
                } else {
                    vec![Span::styled(
                        NOT_SET.to_owned(),
                        inactive.add_modifier(Modifier::ITALIC),
                    )]
                }
            }
            FieldKind::Boolean => match state.value.as_ref().and_then(Value::as_bool) {
                Some(value) => vec![Span::styled(
                    if value { "true" } else { "false" }.to_owned(),
                    Style::default(),
                )],
                None => vec![Span::styled(
                    NOT_SET.to_owned(),
                    inactive.add_modifier(Modifier::ITALIC),
                )],
            },
            FieldKind::Enum => match state.value.as_ref().and_then(Value::as_str) {
                Some(value) => {
                    let label = field
                        .options
                        .iter()
                        .find(|option| option.value == value)
                        .map(|option| option.label.clone())
                        .unwrap_or_else(|| value.to_owned());
                    vec![Span::styled(label, Style::default())]
                }
                None => vec![Span::styled(
                    NOT_SET.to_owned(),
                    inactive.add_modifier(Modifier::ITALIC),
                )],
            },
            FieldKind::MultiSelect { .. } => {
                let labels: Vec<String> = state
                    .value
                    .as_ref()
                    .and_then(Value::as_array)
                    .map(|values| {
                        values
                            .iter()
                            .filter_map(Value::as_str)
                            .map(|value| {
                                field
                                    .options
                                    .iter()
                                    .find(|option| option.value == value)
                                    .map(|option| option.label.clone())
                                    .unwrap_or_else(|| value.to_owned())
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                if labels.is_empty() {
                    vec![Span::styled(
                        NOT_SET.to_owned(),
                        inactive.add_modifier(Modifier::ITALIC),
                    )]
                } else {
                    vec![Span::styled(labels.join(", "), Style::default())]
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// URL state machine
// ---------------------------------------------------------------------------

impl UrlState {
    fn handle(&mut self, event: InputEvent) -> ElicitationOutcome {
        match event {
            InputEvent::Cancel | InputEvent::Interrupt | InputEvent::Eof => {
                ElicitationOutcome::Answered(ElicitationResult {
                    action: ElicitationAction::Cancel,
                    content: None,
                })
            }
            InputEvent::Left | InputEvent::Right | InputEvent::Tab | InputEvent::BackTab => {
                self.accept_focused = !self.accept_focused;
                ElicitationOutcome::Pending
            }
            InputEvent::Submit => ElicitationOutcome::Answered(ElicitationResult {
                action: if self.accept_focused {
                    ElicitationAction::Accept
                } else {
                    ElicitationAction::Decline
                },
                content: None,
            }),
            _ => ElicitationOutcome::Pending,
        }
    }

    fn lines(&self, server: &str, message: &str, width: u16) -> ModalLayout {
        let theme = theme::current();
        let inactive = theme
            .style("inactive")
            .unwrap_or(Style::default().fg(Color::DarkGray));
        let permission = theme
            .style("permission")
            .unwrap_or(Style::default().fg(Color::Cyan));
        let success = theme
            .style("success")
            .unwrap_or(Style::default().fg(Color::Green));
        let error_style = theme
            .style("error")
            .unwrap_or(Style::default().fg(Color::Red));
        let ellipsis = theme.style("subtle").unwrap_or(inactive);
        let room = usize::from(width);
        let clip = |line: Line<'static>| ui::trim_line_with_style(&line, room, ellipsis);

        let mut lines = vec![
            clip(Line::from(Span::styled(
                format!("MCP server \u{201c}{server}\u{201d} wants to open a URL"),
                permission.add_modifier(Modifier::BOLD),
            ))),
            clip(Line::from(Span::styled(
                message.to_owned(),
                Style::default(),
            ))),
            Line::default(),
        ];
        let (before, domain, after) = split_url(&self.url);
        let domain_style = Style::default().add_modifier(Modifier::BOLD);
        let destination = if Span::raw(self.url.as_str()).width() <= usize::from(width) {
            Line::from(vec![
                Span::raw(before),
                Span::styled(domain.clone(), domain_style),
                Span::raw(after),
            ])
        } else {
            Line::from(Span::styled(
                super::truncate_to_width(&domain, usize::from(width)),
                domain_style,
            ))
        };
        lines.push(destination);
        lines.push(Line::default());
        let focused_row = lines.len();
        lines.push(action_line(
            self.accept_focused,
            !self.accept_focused,
            width,
            inactive,
            success,
            error_style,
        ));
        lines.push(Line::default());
        let footer = "Enter to confirm \u{00b7} \u{2190}/\u{2192} switch \u{00b7} Esc cancel";
        let footer = if Span::raw(footer).width() <= room {
            footer
        } else {
            "Enter \u{00b7} \u{2190}\u{2192} \u{00b7} Esc"
        };
        lines.push(clip(Line::from(Span::styled(footer.to_owned(), inactive))));
        let (action, action_style) = if self.accept_focused {
            ("Accept", success)
        } else {
            ("Decline", error_style)
        };
        let compact_focus = Line::from(vec![
            Span::styled(
                format!("> {action} "),
                action_style.add_modifier(Modifier::BOLD),
            ),
            Span::styled(domain, domain_style),
        ]);
        ModalLayout {
            lines,
            focused_row,
            context: 3..4,
            compact_focus: Some(compact_focus),
        }
    }
}

fn action_line(
    accept: bool,
    decline: bool,
    width: u16,
    inactive: Style,
    success: Style,
    error: Style,
) -> Line<'static> {
    let button = |label, focused, style: Style| {
        let color = if focused { style } else { inactive };
        [
            Span::styled(if focused { "> " } else { "  " }, color),
            Span::styled(
                label,
                if focused {
                    color.add_modifier(Modifier::BOLD)
                } else {
                    color
                },
            ),
        ]
    };
    let accept_button = button("Accept", accept, success);
    let decline_button = button("Decline", decline, error);
    if width < 21 {
        return Line::from(if decline {
            decline_button.to_vec()
        } else {
            accept_button.to_vec()
        });
    }
    Line::from(
        accept_button
            .into_iter()
            .chain([Span::raw("    ")])
            .chain(decline_button)
            .collect::<Vec<_>>(),
    )
}

/// Split a URL into the text before its host, the host, and the rest, so the
/// host can be emphasised like legacy's `urlBeforeDomain`/`domain`/
/// `urlAfterDomain` (`ElicitationDialog.tsx:1030-1042`).
fn split_url(url: &str) -> (String, String, String) {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return (String::new(), url.to_owned(), String::new());
    };
    let Some(domain) = parsed.host_str() else {
        return (String::new(), url.to_owned(), String::new());
    };
    match url.find(domain) {
        Some(index) => (
            url[..index].to_owned(),
            domain.to_owned(),
            url[index + domain.len()..].to_owned(),
        ),
        None => (String::new(), url.to_owned(), String::new()),
    }
}

// ---------------------------------------------------------------------------
// painting / terminal loop
// ---------------------------------------------------------------------------

/// Paint the dialog over `out`, drive it from `events`, and take its rows back
/// on the way out. The event source is a parameter so a test can feed known
/// keys to the real painter and still check the row accounting.
///
/// Only tests call this; [`ask`] uses [`run`], which reads the terminal.
#[cfg_attr(not(test), allow(dead_code))]
pub fn drive<W: Write, I: Iterator<Item = Event>>(
    out: &mut W,
    dialog: &mut ElicitationDialog,
    width: u16,
    mut events: I,
) -> io::Result<ElicitationOutcome> {
    drive_modal(
        out,
        dialog,
        (width, 24),
        ElicitationDialog::render_in,
        handle_event,
        || Ok(events.next().map_or(ModalEvent::Closed, ModalEvent::Input)),
        cancelled(),
    )
}

/// Paint the dialog and drive it from the terminal's own events. Raw mode is
/// enabled here and restored on every exit path.
pub fn run<W: Write>(
    out: &mut W,
    dialog: &mut ElicitationDialog,
) -> io::Result<ElicitationOutcome> {
    run_modal(
        out,
        dialog,
        ElicitationDialog::render_in,
        handle_event,
        cancelled(),
    )
}

fn cancelled() -> ElicitationOutcome {
    ElicitationOutcome::Answered(ElicitationResult {
        action: ElicitationAction::Cancel,
        content: None,
    })
}

fn handle_event(dialog: &mut ElicitationDialog, event: Event) -> Option<ElicitationOutcome> {
    let outcome = match event {
        Event::Key(key) => dialog.handle_key_event(&key),
        Event::Paste(text) => {
            for character in text.chars().filter(|character| !character.is_control()) {
                let key = KeyEvent::new(
                    crossterm::event::KeyCode::Char(character),
                    crossterm::event::KeyModifiers::NONE,
                );
                if let outcome @ ElicitationOutcome::Answered(_) = dialog.handle_key_event(&key) {
                    return Some(outcome);
                }
            }
            return None;
        }
        _ => return None,
    };
    if matches!(outcome, ElicitationOutcome::Pending) {
        None
    } else {
        Some(outcome)
    }
}

// ---------------------------------------------------------------------------
// process launch (URL mode)
// ---------------------------------------------------------------------------

/// The program and arguments used to open a URL, returned as data so a test can
/// prove no shell is involved. `rundll32 url,OpenURL` is legacy's Windows
/// opener (`src/utils/browser.ts:49-56`) and the one [`crate::auth`] uses.
fn browser_command(url: &str) -> (&'static str, Vec<String>) {
    ("rundll32", vec!["url,OpenURL".to_owned(), url.to_owned()])
}

fn open_browser(url: &str) -> bool {
    let (program, args) = browser_command(url);
    std::process::Command::new(program)
        .args(&args)
        .status()
        .is_ok_and(|status| status.success())
}

/// Ask one elicitation on the terminal.
///
/// A missing terminal (or an I/O failure) answers `cancel`, which is the
/// headless default the transport keeps when no responder is installed.
pub fn ask(server: &str, request: &ElicitationRequest) -> ElicitationResult {
    if !interactive_terminal_available() {
        return ElicitationResult {
            action: ElicitationAction::Cancel,
            content: None,
        };
    }
    let Ok(_pause) = DialogPause::new() else {
        return ElicitationResult {
            action: ElicitationAction::Cancel,
            content: None,
        };
    };
    let mut dialog = ElicitationDialog::new(server, request);
    let mut out = io::stdout();
    match run(&mut out, &mut dialog) {
        Ok(ElicitationOutcome::Answered(result)) => {
            if matches!(request, ElicitationRequest::Url { .. })
                && result.action == ElicitationAction::Accept
                && let ElicitationRequest::Url { url, .. } = request
            {
                let _ = open_browser(url);
            }
            result
        }
        _ => ElicitationResult {
            action: ElicitationAction::Cancel,
            content: None,
        },
    }
}

/// The production [`ElicitationResponder`]: a unit value because the dialog
/// owns all of its state for the lifetime of one [`ask`] call.
#[derive(Clone, Copy, Debug, Default)]
pub struct TerminalElicitationResponder;

impl ElicitationResponder for TerminalElicitationResponder {
    fn answer(&self, prompt: &ElicitationPrompt<'_>) -> ElicitationResult {
        ask(prompt.server, prompt.request)
    }
}

/// The responder `run_tui` installs into [`crate::mcp`].
pub fn responder() -> std::sync::Arc<dyn ElicitationResponder> {
    std::sync::Arc::new(TerminalElicitationResponder)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::{
        cursor::{MoveToColumn, MoveUp},
        event::{KeyCode, KeyModifiers},
        terminal::{Clear, ClearType},
    };

    #[test]
    fn drive_escape_cancels_and_clears_exactly_the_rendered_rows() {
        let request = ElicitationRequest::Form {
            message: "Confirm test action".into(),
            requested_schema: serde_json::json!({"type": "object", "properties": {}}),
        };
        let mut dialog = ElicitationDialog::new("test-server", &request);
        let rows = dialog.render(80).buffer.area.height;
        let mut output = Vec::new();
        // Enter would accept this empty form if Escape were ignored.
        let events = [KeyCode::Esc, KeyCode::Enter]
            .into_iter()
            .map(|code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE)));

        let outcome = drive(&mut output, &mut dialog, 80, events).unwrap();

        assert_eq!(
            outcome,
            ElicitationOutcome::Answered(ElicitationResult {
                action: ElicitationAction::Cancel,
                content: None,
            })
        );
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("Confirm test action"));
        assert_eq!(output.matches("\r\n").count(), usize::from(rows));
        let cleanup = format!(
            "{}{}{}",
            MoveToColumn(0),
            MoveUp(rows),
            Clear(ClearType::FromCursorDown)
        );
        assert!(output.ends_with(&cleanup));
    }
}
