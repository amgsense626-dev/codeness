use super::code_ink::LANGUAGES;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tty) struct Fence {
    pub(in crate::tty) marker: u8,
    pub(in crate::tty) len: usize,
    pub(in crate::tty) lang: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tty) enum FirstLine {
    Plain,
    Code(Fence),
    Delimiter,
}

/// At a line boundary `fence` is the incoming state. After a mid-line cut it is
/// the state *after* the first retained fragment, whose role is given by `first`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::tty) struct Lead {
    pub(in crate::tty) first: Option<FirstLine>,
    pub(in crate::tty) fence: Option<Fence>,
}

#[derive(Clone, Copy, Debug, Default)]
struct Language {
    bytes: [u8; "typescript".len()],
    used: usize,
    done: bool,
}

impl Language {
    fn push(&mut self, ch: char) {
        if self.done {
            return;
        }
        if ch.is_whitespace() {
            self.done = self.used != 0;
        } else if ch.is_ascii() && self.used < self.bytes.len() {
            self.bytes[self.used] = ch.to_ascii_lowercase() as u8;
            self.used += 1;
        } else {
            self.used = 0;
            self.done = true;
        }
    }

    fn name(&self) -> &'static str {
        LANGUAGES
            .iter()
            .copied()
            .find(|lang| lang.as_bytes() == &self.bytes[..self.used])
            .unwrap_or("")
    }
}

#[derive(Clone, Copy, Debug)]
enum Line {
    Indent(u8),
    Run {
        marker: u8,
        len: usize,
    },
    Info {
        marker: u8,
        len: usize,
        word: Language,
    },
    ClosingSpace,
    Body,
}

impl Default for Line {
    fn default() -> Self {
        Self::Indent(0)
    }
}

impl Line {
    fn push(&mut self, ch: char, fence: Option<Fence>) {
        match self {
            Self::Indent(spaces) if ch == ' ' && *spaces < 3 => *spaces += 1,
            Self::Indent(_)
                if matches!(ch, '`' | '~') && fence.is_none_or(|f| ch == char::from(f.marker)) =>
            {
                *self = Self::Run {
                    marker: ch as u8,
                    len: 1,
                };
            }
            Self::Run { marker, len } if ch == char::from(*marker) => *len = len.saturating_add(1),
            Self::Run { marker, len } => {
                if let Some(active) = fence {
                    *self = if *len >= active.len && matches!(ch, ' ' | '\t') {
                        Self::ClosingSpace
                    } else {
                        Self::Body
                    };
                } else if *len >= 3 {
                    let mut word = Language::default();
                    word.push(ch);
                    *self = Self::Info {
                        marker: *marker,
                        len: *len,
                        word,
                    };
                } else {
                    *self = Self::Body;
                }
            }
            Self::Info { marker: b'`', .. } if ch == '`' => *self = Self::Body,
            Self::Info { word, .. } => word.push(ch),
            Self::ClosingSpace if matches!(ch, ' ' | '\t') => {}
            _ => *self = Self::Body,
        }
    }

    fn finish(self, active: Option<Fence>) -> Lead {
        let fence = match (active, self) {
            // While active, only a run of the opening marker can reach these states.
            (Some(f), Self::Run { len, .. }) if len >= f.len => None,
            (Some(_), Self::ClosingSpace) => None,
            (None, Self::Run { marker, len }) if len >= 3 => Some(Fence {
                marker,
                len,
                lang: "",
            }),
            (None, Self::Info { marker, len, word }) => Some(Fence {
                marker,
                len,
                lang: word.name(),
            }),
            _ => active,
        };
        let first = if fence != active {
            FirstLine::Delimiter
        } else {
            active.map_or(FirstLine::Plain, FirstLine::Code)
        };
        Lead {
            first: Some(first),
            fence,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(in crate::tty) struct FencePrefix {
    active: Option<Fence>,
    line: Line,
}

impl FencePrefix {
    pub(in crate::tty) fn scan_char(&mut self, ch: char) {
        if ch == '\n' {
            self.active = std::mem::take(&mut self.line).finish(self.active).fence;
        } else {
            self.line.push(ch, self.active);
        }
    }

    pub(in crate::tty) fn lead(&self, retained: &str) -> Lead {
        if matches!(self.line, Line::Indent(0)) {
            return Lead {
                first: None,
                fence: self.active,
            };
        }
        // A snapshot may end before the newline. Resolve this one line for display
        // without committing a delimiter that a later delta could invalidate.
        let mut line = self.line;
        for ch in retained.chars() {
            if ch == '\n' || matches!(line, Line::Body) {
                break;
            }
            line.push(ch, self.active);
        }
        line.finish(self.active)
    }
}


































































































































































































































































 
