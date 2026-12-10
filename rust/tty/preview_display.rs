use std::borrow::Cow;

use super::{display_multiline_text, is_ansi_final};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Escape {
    #[default]
    Text,
    Esc,
    ShortIntro,
    ShortParams,
    Csi,
    Osc,
    OscEsc,
}

impl Escape {
    /// Return true if `ch` survives `strip_ansi_sequences`.
    fn visible(&mut self, ch: char) -> bool {
        use Escape::*;
        loop {
            *self = match (*self, ch) {
                (Text, '\x1b') => Esc,
                (Text, '\u{9b}') | (Esc, '[') => Csi,
                (Text, _) => return true,
                (Esc, ']') => Osc,
                (Esc, _) => {
                    *self = ShortIntro;
                    continue;
                }
                (ShortIntro, '[' | ']' | '(' | ')' | '#' | ';' | '?') => ShortIntro,
                (ShortIntro | ShortParams, '0'..='9' | ';') => ShortParams,
                (ShortIntro | ShortParams, c) if is_ansi_final(c) => Text,
                (Csi, ' '..='?') => Csi,
                (Csi, '@'..='~') => Text,
                (ShortIntro | ShortParams | Csi, _) => {
                    // The skip helpers peek: an invalid tail belongs to the outer parser.
                    *self = Text;
                    continue;
                }
                (Osc | OscEsc, '\x07') | (OscEsc, '\\') => Text,
                (Osc | OscEsc, '\x1b') => OscEsc,
                (Osc | OscEsc, _) => Osc,
            };
            return false;
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct DisplayCarry {
    escape: Escape,
    after_cr: bool,
}

impl DisplayCarry {
    pub(super) fn scan(&mut self, raw: &str, mut put: impl FnMut(char)) {
        for ch in raw.chars() {
            if !self.escape.visible(ch) {
                continue;
            }
            // CRLF pairing sees the stripped stream, before other controls are filtered.
            let after_cr = std::mem::replace(&mut self.after_cr, ch == '\r');
            match ch {
                '\n' if after_cr => {}
                '\r' | '\n' => put('\n'),
                '\t' => {
                    for _ in 0..4 {
                        put(' ');
                    }
                }
                c if !c.is_control() => put(c),
                _ => {}
            }
        }
    }

    pub(super) fn suffix<'a>(&self, raw: &'a str) -> Cow<'a, str> {
        if self.escape == Escape::Text && !self.after_cr {
            return display_multiline_text(raw);
        }
        let mut result = String::new();
        self.clone().scan(raw, |ch| result.push(ch));
        Cow::Owned(result)
    }
}






















































 
