use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use super::{InputEvent, MultiLineInput, display_multiline_text};

pub(super) const HINT: &str = "Multiline · Enter inserts a line · Esc to finish";

pub(super) fn hint(width: usize) -> &'static str {
    [
        HINT,
        "Multiline · Esc to finish",
        "Multiline · Esc",
        "Esc: finish",
        "Esc",
    ]
    .into_iter()
    .find(|hint| ratatui::text::Span::raw(*hint).width() <= width)
    .unwrap_or("M")
}

pub(super) fn shortcut_label(bindings: &[super::keybindings::Binding]) -> String {
    use super::keybindings::{
        ResolveResult, chord_to_display_string, current_platform, resolve_key,
    };
    let action = "chat:toggleMultiline";
    bindings.iter().rev().find_map(|binding| {
        let [stroke] = binding.chord.as_slice() else { return None };
        if binding.action.as_deref() != Some(action)
            || !matches!(binding.context.as_deref(), Some("Chat" | "Global"))
            || !matches!(resolve_key(stroke, &["Chat", "Global"], bindings), ResolveResult::Match(found) if found == action)
        {
            return None;
        }
        let key = chord_to_display_string(&binding.chord, current_platform());
        Some(format!("{key} for multiline drafts"))
    }).unwrap_or_default()
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DraftMode {
    active: bool,
    after_enter: bool,
}

impl DraftMode {
    pub(super) fn active(&self) -> bool {
        self.active
    }

    pub(super) fn map_key(&self, key: &KeyEvent, mapped: InputEvent) -> InputEvent {
        if key.kind == KeyEventKind::Release
            || (mapped == InputEvent::ToggleMultiline && key.kind != KeyEventKind::Press)
        {
            return InputEvent::Unhandled;
        }
        if !self.active || mapped == InputEvent::ToggleMultiline {
            return mapped;
        }
        match (key.code, key.modifiers) {
            (KeyCode::Esc, KeyModifiers::NONE) => InputEvent::Cancel,
            (KeyCode::Enter, KeyModifiers::CONTROL)
            | (KeyCode::Char('j'), KeyModifiers::CONTROL) => InputEvent::DraftLineFeed,
            (KeyCode::Enter, KeyModifiers::NONE) => InputEvent::Submit,
            (KeyCode::Char(ch), mods)
                if !ch.is_control()
                    && (mods == KeyModifiers::NONE || mods == KeyModifiers::SHIFT) =>
            {
                InputEvent::Char(ch)
            }
            (KeyCode::Tab, KeyModifiers::NONE) => InputEvent::Tab,
            (KeyCode::BackTab, KeyModifiers::SHIFT | KeyModifiers::NONE)
            | (KeyCode::Tab, KeyModifiers::SHIFT) => InputEvent::BackTab,
            _ => mapped,
        }
    }

    pub(super) fn handle(&mut self, event: &InputEvent, input: &mut MultiLineInput) -> bool {
        if *event == InputEvent::ToggleMultiline {
            self.active = !self.active;
            self.after_enter = false;
            return true;
        }
        if !self.active {
            return false;
        }
        match event {
            InputEvent::Tick
            | InputEvent::Resize(..)
            | InputEvent::Redraw
            | InputEvent::CopySelection => return false,
            InputEvent::Unhandled => return true,
            InputEvent::Cancel => self.active = false,
            InputEvent::Interrupt | InputEvent::Eof => {
                self.active = false;
                self.after_enter = false;
                return false;
            }
            InputEvent::Submit => {
                input.newline();
                self.after_enter = true;
                return true;
            }
            InputEvent::DraftLineFeed if self.after_enter => {}
            InputEvent::Newline | InputEvent::DraftLineFeed => input.newline(),
            InputEvent::Char(ch) if !ch.is_control() => input.insert_char(*ch),
            InputEvent::Paste(text) => input.insert_str(&display_multiline_text(text)),
            InputEvent::Tab => input.insert_str("    "),
            InputEvent::BackTab => {
                let indent = input.rows[input.row]
                    .iter()
                    .take(4)
                    .take_while(|&&c| c == ' ')
                    .count();
                input.rows[input.row].drain(..indent);
                input.column = input.column.saturating_sub(indent);
                input.vertical_goal = None;
            }
            InputEvent::WordLeft => {
                input.word_left();
            }
            InputEvent::WordRight => {
                input.word_right();
            }
            InputEvent::Backspace | InputEvent::BackspaceToken => {
                input.backspace();
            }
            InputEvent::Delete => {
                input.delete();
            }
            InputEvent::Left => {
                input.move_left();
            }
            InputEvent::Right => {
                input.move_right();
            }
            InputEvent::Up => {
                input.move_up();
            }
            InputEvent::Down => {
                input.move_down();
            }
            InputEvent::Home => input.home(),
            InputEvent::End | InputEvent::CtrlE => input.end(),
            _ => {}
        }
        self.after_enter = false;
        true
    }
}
































































































































































































































 
