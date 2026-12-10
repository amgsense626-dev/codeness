use ratatui::{style::Style, text::Span};

use crate::tty::theme::Theme;

/// A deliberately conservative, single-line highlighter. Unrecognised fences
/// stay literal. Tokens borrow slices until the final ratatui spans are built.
pub(super) struct CodeInk<'a> {
    comment: Option<&'static str>,
    keywords: &'static [&'static str],
    theme: &'a Theme,
    rust: bool,
}

/// The canonical spelling of the first info word when the chat renderer knows
/// it. Unknown languages return `None`, so the label can stay absent instead
/// of advertising a language the UI cannot name consistently. `md` is labelable
/// even though this highlighter has no Markdown palette.
pub(super) const LANGUAGES: &[&str] = &[
    "rust",
    "rs",
    "javascript",
    "js",
    "typescript",
    "ts",
    "tsx",
    "jsx",
    "python",
    "py",
    "json",
    // A plain-text fence still earns the same one-row label as a highlighted
    // language; the body is rendered verbatim.
    "text",
    "html",
    "htm",
    "svg",
    "xml",
    // Markdown has no syntax palette here, but the label still names it.
    "md",
    "markdown",
];

pub(super) fn canonical_language(info: &str) -> Option<&'static str> {
    let lang = info.split_whitespace().next()?.to_ascii_lowercase();
    LANGUAGES.iter().copied().find(|known| *known == lang)
}

impl<'a> CodeInk<'a> {
    pub(super) fn new(info: &str, theme: &'a Theme) -> Option<Self> {
        let lang = canonical_language(info)?;
        let (comment, keywords): (_, &[_]) = match lang {
            "rust" | "rs" => (
                Some("//"),
                &[
                    "as", "async", "await", "break", "const", "continue", "else", "enum", "false",
                    "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut",
                    "pub", "ref", "return", "self", "static", "struct", "trait", "true", "type",
                    "use", "where", "while",
                ],
            ),
            "js" | "javascript" | "ts" | "typescript" | "tsx" | "jsx" => (
                Some("//"),
                &[
                    "async",
                    "await",
                    "class",
                    "const",
                    "else",
                    "export",
                    "false",
                    "for",
                    "from",
                    "function",
                    "if",
                    "import",
                    "interface",
                    "let",
                    "new",
                    "null",
                    "return",
                    "throw",
                    "true",
                    "type",
                    "var",
                    "while",
                ],
            ),
            "py" | "python" => (
                Some("#"),
                &[
                    "False", "None", "True", "and", "as", "async", "await", "class", "def", "elif",
                    "else", "except", "for", "from", "if", "import", "in", "not", "or", "pass",
                    "return", "try", "while", "with", "yield",
                ],
            ),
            "html" | "htm" | "svg" | "xml" => (
                Some("<!--"),
                &[
                    "DOCTYPE", "html", "head", "body", "meta", "title", "style", "script", "svg",
                    "path", "g", "div", "class", "id", "lang", "charset", "name", "content",
                    "href", "xmlns",
                ],
            ),
            "json" => (None, &["false", "null", "true"]),
            _ => return None,
        };
        Some(Self {
            comment,
            keywords,
            theme,
            rust: matches!(lang, "rust" | "rs"),
        })
    }

    pub(super) fn line(&self, mut rest: &str) -> Vec<Span<'static>> {
        let mut spans: Vec<Span<'static>> = Vec::new();
        while let Some(first) = rest.chars().next() {
            let (len, token) = if self.comment.is_some_and(|prefix| rest.starts_with(prefix)) {
                (rest.len(), Some("subtle"))
            } else if self.rust
                && first == '\''
                && let Some(len) = lifetime_len(rest)
            {
                (len, None)
            } else if matches!(first, '\'' | '"') {
                let mut escaped = false;
                let end = rest[1..].char_indices().find_map(|(i, ch)| {
                    if !escaped && ch == first {
                        return Some(i + 2);
                    }
                    escaped = !escaped && ch == '\\';
                    None
                });
                (end.unwrap_or(rest.len()), Some("syntaxString"))
            } else if first.is_alphanumeric() || first == '_' {
                let end = rest
                    .find(|c: char| !c.is_alphanumeric() && c != '_')
                    .unwrap_or(rest.len());
                let word = &rest[..end];
                let token = if self.keywords.contains(&word) {
                    Some("syntaxKeyword")
                } else if first.is_ascii_digit() {
                    Some("warning")
                } else if rest[end..].starts_with('(') {
                    Some("syntaxFunction")
                } else {
                    None
                };
                (end, token)
            } else {
                (first.len_utf8(), None)
            };
            let style = token
                .and_then(|key| self.theme.style(key))
                .unwrap_or(Style::default());
            let (text, next) = rest.split_at(len);
            if let Some(last) = spans.last_mut().filter(|last| last.style == style) {
                last.content.to_mut().push_str(text);
            } else {
                spans.push(Span::styled(text.to_owned(), style));
            }
            rest = next;
        }
        spans
    }
}

fn lifetime_len(rest: &str) -> Option<usize> {
    let body = rest.strip_prefix('\'')?;
    let first = body.chars().next()?;
    if !(first.is_alphabetic() || first == '_') || body[first.len_utf8()..].starts_with('\'') {
        return None;
    }
    let end = body
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(body.len());
    Some(1 + end)
}















































 
