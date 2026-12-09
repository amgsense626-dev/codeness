//! Decode the UTF-16 stream emitted by ConHost with VT input enabled.
//!
//! Crossterm's Windows backend reads INPUT_RECORDs, not VT sequences. ConHost
//! represents a VT string as key-down records with VK/scan code zero, so feeding
//! those records to that backend loses paste framing and control keys.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};

pub(super) const ESCAPE_DELAY: Duration = Duration::from_millis(30);
const MAX_SEQUENCE: usize = 96;
const PASTE_END: &str = "\x1b[201~";

#[derive(Default)]
pub(super) struct Decoder {
    sequence: String,
    escape_started: Option<Instant>,
    paste: Option<String>,
    paste_end: String,
    high_surrogate: Option<u16>,
    events: VecDeque<Event>,
}

impl Decoder {
    pub(super) fn pending(&self) -> bool {
        !self.sequence.is_empty() || self.paste.is_some() || self.high_surrogate.is_some()
    }

    pub(super) fn pop(&mut self) -> Option<Event> {
        self.events.pop_front()
    }

    pub(super) fn escape_wait(&self, now: Instant) -> Option<Duration> {
        (self.sequence == "\x1b").then_some(()).and_then(|()| {
            self.escape_started
                .map(|started| ESCAPE_DELAY.saturating_sub(now.saturating_duration_since(started)))
        })
    }

    pub(super) fn expire_escape(&mut self, now: Instant) {
        if self.escape_wait(now) == Some(Duration::ZERO) {
            self.sequence.clear();
            self.escape_started = None;
            self.events.push_back(key(KeyCode::Esc, KeyModifiers::NONE));
        }
    }

    pub(super) fn native_key_boundary(&mut self) {
        if self.sequence == "\x1b" {
            self.sequence.clear();
            self.escape_started = None;
            self.events.push_back(key(KeyCode::Esc, KeyModifiers::NONE));
        }
    }

    /// Sequence boundaries and UTF-16 surrogate boundaries are independent of
    /// ReadConsoleInput batch boundaries. No CR or LF leaves a paste as a key.
    pub(super) fn push(&mut self, unit: u16, now: Instant) {
        if let Some(high) = self.high_surrogate.take() {
            if (0xdc00..=0xdfff).contains(&unit) {
                let scalar =
                    0x10000 + ((u32::from(high) - 0xd800) << 10) + u32::from(unit) - 0xdc00;
                self.character(char::from_u32(scalar).unwrap(), now);
                return;
            }
            self.character(char::REPLACEMENT_CHARACTER, now);
        }
        match unit {
            0xd800..=0xdbff => self.high_surrogate = Some(unit),
            0xdc00..=0xdfff => self.character(char::REPLACEMENT_CHARACTER, now),
            _ => self.character(char::from_u32(u32::from(unit)).unwrap(), now),
        }
    }

    fn character(&mut self, character: char, now: Instant) {
        if let Some(paste) = self.paste.as_mut() {
            self.paste_end.push(character);
            while !PASTE_END.starts_with(&self.paste_end) {
                let first = self.paste_end.chars().next().unwrap();
                paste.push(first);
                self.paste_end.drain(..first.len_utf8());
            }
            if self.paste_end == PASTE_END {
                self.paste_end.clear();
                let text = self.paste.take().unwrap();
                self.events.push_back(Event::Paste(text));
            }
            return;
        }
        if self.sequence.is_empty() {
            if character == '\x1b' {
                self.sequence.push(character);
                self.escape_started = Some(now);
            } else {
                self.events.push_back(character_key(character));
            }
            return;
        }
        if self.sequence == "\x1b" && !matches!(character, '[' | 'O') {
            self.sequence.clear();
            self.escape_started = None;
            if character == '\x1b' {
                self.events.push_back(key(KeyCode::Esc, KeyModifiers::NONE));
                self.sequence.push(character);
                self.escape_started = Some(now);
            } else {
                let Event::Key(mut event) = character_key(character) else {
                    unreachable!()
                };
                event.modifiers |= KeyModifiers::ALT;
                self.events.push_back(Event::Key(event));
            }
            return;
        }
        if character == '\x1b' {
            self.sequence.clear();
            self.sequence.push(character);
            self.escape_started = Some(now);
            return;
        }
        self.sequence.push(character);
        let complete = match self.sequence.as_bytes().get(1) {
            Some(b'O') => self.sequence.len() >= 3 && ('\x40'..='\x7e').contains(&character),
            // X10 mouse has three bytes after its otherwise-final M.
            Some(b'[') if self.sequence.starts_with("\x1b[M") => self.sequence.chars().count() >= 6,
            Some(b'[') => self.sequence.len() >= 3 && ('\x40'..='\x7e').contains(&character),
            _ => true,
        };
        if !complete && self.sequence.len() < MAX_SEQUENCE {
            return;
        }
        let sequence = std::mem::take(&mut self.sequence);
        self.escape_started = None;
        if sequence == "\x1b[200~" {
            self.paste = Some(String::new());
        } else if let Some(event) = parse_sequence(&sequence) {
            self.events.push_back(event);
        }
        // Unknown terminal reports are consumed as reports. Replaying their
        // digits or terminator as keys could confirm a non-text modal.
    }
}

fn key(code: KeyCode, modifiers: KeyModifiers) -> Event {
    Event::Key(KeyEvent::new(code, modifiers))
}

fn character_key(character: char) -> Event {
    match character {
        '\r' => key(KeyCode::Enter, KeyModifiers::NONE),
        '\t' => key(KeyCode::Tab, KeyModifiers::NONE),
        '\x7f' | '\x08' => key(KeyCode::Backspace, KeyModifiers::NONE),
        '\0' => key(KeyCode::Char(' '), KeyModifiers::CONTROL),
        '\x01'..='\x1a' => key(
            KeyCode::Char(char::from_u32(character as u32 - 1 + u32::from(b'a')).unwrap()),
            KeyModifiers::CONTROL,
        ),
        '\x1c'..='\x1f' => key(
            KeyCode::Char(char::from_u32(character as u32 - 0x1c + u32::from(b'4')).unwrap()),
            KeyModifiers::CONTROL,
        ),
        _ => key(
            KeyCode::Char(character),
            if character.is_uppercase() {
                KeyModifiers::SHIFT
            } else {
                KeyModifiers::NONE
            },
        ),
    }
}

fn modifiers(parameter: u16) -> KeyModifiers {
    let bits = parameter.saturating_sub(1);
    let mut modifiers = KeyModifiers::NONE;
    for (bit, modifier) in [
        (1, KeyModifiers::SHIFT),
        (2, KeyModifiers::ALT),
        (4, KeyModifiers::CONTROL),
        (8, KeyModifiers::SUPER),
    ] {
        if bits & bit != 0 {
            modifiers |= modifier;
        }
    }
    modifiers
}

fn cursor_key(final_byte: u8) -> Option<KeyCode> {
    Some(match final_byte {
        b'A' => KeyCode::Up,
        b'B' => KeyCode::Down,
        b'C' => KeyCode::Right,
        b'D' => KeyCode::Left,
        b'H' => KeyCode::Home,
        b'F' => KeyCode::End,
        b'P'..=b'S' => KeyCode::F(final_byte - b'P' + 1),
        _ => return None,
    })
}

fn parse_sequence(sequence: &str) -> Option<Event> {
    if let Some(body) = sequence.strip_prefix("\x1bO") {
        let final_byte = *body.as_bytes().last()?;
        let parameters = body.get(..body.len() - 1)?;
        let modifier = parameters
            .split(';')
            .nth(1)
            .and_then(|value| value.parse::<u16>().ok())
            .map(modifiers)
            .unwrap_or(KeyModifiers::NONE);
        return cursor_key(final_byte).map(|code| key(code, modifier));
    }
    let body = sequence.strip_prefix("\x1b[")?;
    if body == "I" {
        return Some(Event::FocusGained);
    }
    if body == "O" {
        return Some(Event::FocusLost);
    }
    if body == "Z" {
        return Some(key(KeyCode::BackTab, KeyModifiers::SHIFT));
    }
    if let Some(body) = body.strip_prefix('M') {
        let values = body
            .chars()
            .map(|ch| u16::try_from(ch as u32).ok()?.checked_sub(32))
            .collect::<Option<Vec<_>>>()?;
        if values.len() != 3 {
            return None;
        }
        return mouse(values[0], values[1], values[2], false, false);
    }
    let final_byte = *body.as_bytes().last()?;
    let parameters = body.get(..body.len() - 1)?;
    if let Some(parameters) = parameters.strip_prefix('<') {
        let values = parameters
            .split(';')
            .map(str::parse::<u16>)
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        return (values.len() == 3 && matches!(final_byte, b'M' | b'm'))
            .then(|| mouse(values[0], values[1], values[2], final_byte == b'm', true))
            .flatten();
    }
    let values = if parameters.is_empty() {
        Vec::new()
    } else {
        parameters
            .split(';')
            .map(str::parse::<u16>)
            .collect::<Result<Vec<_>, _>>()
            .ok()?
    };
    let modifier = values
        .get(1)
        .copied()
        .map(modifiers)
        .unwrap_or(KeyModifiers::NONE);
    if let Some(code) = cursor_key(final_byte) {
        return Some(key(code, modifier));
    }
    if final_byte == b'~' {
        let code = match *values.first()? {
            1 | 7 => KeyCode::Home,
            2 => KeyCode::Insert,
            3 => KeyCode::Delete,
            4 | 8 => KeyCode::End,
            5 => KeyCode::PageUp,
            6 => KeyCode::PageDown,
            11..=15 => KeyCode::F((values[0] - 10) as u8),
            17..=21 => KeyCode::F((values[0] - 11) as u8),
            23..=24 => KeyCode::F((values[0] - 12) as u8),
            _ => return None,
        };
        return Some(key(code, modifier));
    }
    None
}

fn mouse(button: u16, column: u16, row: u16, released: bool, sgr: bool) -> Option<Event> {
    let column = column.checked_sub(1)?;
    let row = row.checked_sub(1)?;
    let mut modifiers = KeyModifiers::NONE;
    if button & 4 != 0 {
        modifiers |= KeyModifiers::SHIFT;
    }
    if button & 8 != 0 {
        modifiers |= KeyModifiers::ALT;
    }
    if button & 16 != 0 {
        modifiers |= KeyModifiers::CONTROL;
    }
    let id = button & 3;
    let mouse_button = match id {
        0 => MouseButton::Left,
        1 => MouseButton::Middle,
        2 => MouseButton::Right,
        _ => MouseButton::Left,
    };
    let kind = if button & 64 != 0 {
        match id {
            0 => MouseEventKind::ScrollUp,
            1 => MouseEventKind::ScrollDown,
            2 => MouseEventKind::ScrollLeft,
            _ => MouseEventKind::ScrollRight,
        }
    } else if released || (!sgr && id == 3) {
        MouseEventKind::Up(mouse_button)
    } else if button & 32 != 0 {
        if id == 3 {
            MouseEventKind::Moved
        } else {
            MouseEventKind::Drag(mouse_button)
        }
    } else {
        MouseEventKind::Down(mouse_button)
    };
    Some(Event::Mouse(MouseEvent {
        kind,
        column,
        row,
        modifiers,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_parts(parts: &[&[u16]]) -> Vec<Event> {
        let mut decoder = Decoder::default();
        let now = Instant::now();
        for part in parts {
            for &unit in *part {
                decoder.push(unit, now);
            }
        }
        decoder.expire_escape(now + ESCAPE_DELAY);
        std::iter::from_fn(|| decoder.pop()).collect()
    }

    #[test]
    fn native_vt_every_split_preserves_paste_unicode_and_independent_enter() {
        let text = "first\r\nSECOND 👩‍💻\x1b[20X\n";
        let units = format!("\x1b[200~{text}\x1b[201~\r")
            .encode_utf16()
            .collect::<Vec<_>>();
        let expected = vec![
            Event::Paste(text.into()),
            key(KeyCode::Enter, KeyModifiers::NONE),
        ];
        for split in 0..=units.len() {
            assert_eq!(
                decode_parts(&[&units[..split], &units[split..]]),
                expected,
                "split {split}"
            );
        }
        let parts = units.iter().map(std::slice::from_ref).collect::<Vec<_>>();
        assert_eq!(decode_parts(&parts), expected);
    }

    #[test]
    fn native_vt_navigation_modifiers_focus_mouse_and_escape_survive_every_split() {
        let cases = [
            ("\x1b[A", key(KeyCode::Up, KeyModifiers::NONE)),
            (
                "\x1b[1;6D",
                key(KeyCode::Left, KeyModifiers::SHIFT | KeyModifiers::CONTROL),
            ),
            ("\x1b[3;3~", key(KeyCode::Delete, KeyModifiers::ALT)),
            ("\x1bOP", key(KeyCode::F(1), KeyModifiers::NONE)),
            ("\x1bOF", key(KeyCode::End, KeyModifiers::NONE)),
            ("\x1b[24~", key(KeyCode::F(12), KeyModifiers::NONE)),
            ("\x1b[Z", key(KeyCode::BackTab, KeyModifiers::SHIFT)),
            ("\x1b[I", Event::FocusGained),
            ("\x1b[O", Event::FocusLost),
            ("\x1bx", key(KeyCode::Char('x'), KeyModifiers::ALT)),
            ("\x1b", key(KeyCode::Esc, KeyModifiers::NONE)),
            ("\x03", key(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            (
                "\x1b[<0;4;9M",
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: 3,
                    row: 8,
                    modifiers: KeyModifiers::NONE,
                }),
            ),
            (
                "\x1b[<20;4;9m",
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Up(MouseButton::Left),
                    column: 3,
                    row: 8,
                    modifiers: KeyModifiers::SHIFT | KeyModifiers::CONTROL,
                }),
            ),
            (
                "\x1b[<65;1;1M",
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::ScrollDown,
                    column: 0,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
            ),
            (
                "\x1b[<35;2;3M",
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Moved,
                    column: 1,
                    row: 2,
                    modifiers: KeyModifiers::NONE,
                }),
            ),
            (
                "\x1b[M !!",
                Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: 0,
                    row: 0,
                    modifiers: KeyModifiers::NONE,
                }),
            ),
        ];
        for (sequence, expected) in cases {
            let units = sequence.encode_utf16().collect::<Vec<_>>();
            for split in 0..=units.len() {
                assert_eq!(
                    decode_parts(&[&units[..split], &units[split..]]),
                    [expected.clone()],
                    "{sequence:?}, split {split}"
                );
            }
        }
    }

    #[test]
    fn native_vt_paste_never_times_out_or_emits_control_keys_before_its_end() {
        let mut decoder = Decoder::default();
        let start = Instant::now();
        for unit in "\x1b[200~\r\n\x1b[20".encode_utf16() {
            decoder.push(unit, start);
        }
        decoder.expire_escape(start + Duration::from_secs(3600));
        assert!(decoder.pending());
        assert!(decoder.pop().is_none());
        for unit in "1~\x1b".encode_utf16() {
            decoder.push(unit, start);
        }
        assert_eq!(decoder.pop(), Some(Event::Paste("\r\n".into())));
        assert!(decoder.pop().is_none());
        decoder.expire_escape(start + ESCAPE_DELAY);
        assert_eq!(decoder.pop(), Some(key(KeyCode::Esc, KeyModifiers::NONE)));
    }

    #[test]
    fn native_vt_unsupported_reports_cannot_turn_into_modal_confirmation() {
        let units = "\x1b[?2004;1$y\x1b[999~\x1b[<0;0;0M\r"
            .encode_utf16()
            .collect::<Vec<_>>();
        assert_eq!(
            decode_parts(&[&units]),
            [key(KeyCode::Enter, KeyModifiers::NONE)]
        );
    }

    #[test]
    fn native_vt_bounded_unknown_unicode_reports_never_slice_inside_utf8() {
        for prefix in ["\x1b[", "\x1bO"] {
            let sequence = prefix.to_owned() + &"é".repeat(47) + "\x1b";
            let units = sequence.encode_utf16().collect::<Vec<_>>();
            for split in 0..=units.len() {
                assert_eq!(
                    decode_parts(&[&units[..split], &units[split..]]),
                    [key(KeyCode::Esc, KeyModifiers::NONE)],
                    "{prefix:?} split {split}"
                );
            }
        }
    }

    #[test]
    fn native_vt_a_new_escape_recovers_from_an_incomplete_terminal_report() {
        let units = "\x1b[123;\x1b".encode_utf16().collect::<Vec<_>>();
        assert_eq!(
            decode_parts(&[&units]),
            [key(KeyCode::Esc, KeyModifiers::NONE)]
        );
    }
}
