//! Minimal HTML entity decoding and HTML-to-Markdown conversion shared by the
//! network tools.
//!
//! The legacy implementation pairs the `he` entity decoder with a `turndown`
//! DOM conversion. Neither is available here, so this module provides a
//! dependency-free equivalent: a named/numeric entity decoder and a
//! tokenizer-based block/inline Markdown writer. It is intentionally a
//! best-effort converter (no DOM, no layout) and covers the constructs the
//! WebFetch and WebSearch tools actually surface: headings, paragraphs, lists,
//! links, images, emphasis, inline code, fenced code blocks, blockquotes,
//! horizontal rules and tables.

/// Decode HTML character references (`&amp;`, `&#39;`, `&#x27;`, ...).
///
/// Unknown or malformed references are passed through unchanged, matching the
/// `he` library's default (non-strict) behaviour.
pub fn decode_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'&' {
            let ch = input[index..].chars().next().unwrap_or('\u{fffd}');
            out.push(ch);
            index += ch.len_utf8();
            continue;
        }
        let rest = &input[index + 1..];
        let end = rest
            .char_indices()
            .take(32)
            .find(|(_, ch)| *ch == ';')
            .map(|(offset, _)| offset);
        let Some(end) = end else {
            out.push('&');
            index += 1;
            continue;
        };
        match decode_one(&rest[..end]) {
            Some(text) => {
                out.push_str(&text);
                index += 1 + end + 1;
            }
            None => {
                out.push('&');
                index += 1;
            }
        }
    }
    out
}

fn decode_one(entity: &str) -> Option<String> {
    if let Some(digits) = entity.strip_prefix('#') {
        let (radix, digits) = match digits.strip_prefix(['x', 'X']) {
            Some(hex) => (16u32, hex),
            None => (10u32, digits),
        };
        let code = u32::from_str_radix(digits, radix).ok()?;
        let ch = char::from_u32(code)?;
        // Do not let numeric references smuggle C0/C1 controls (including
        // NUL) into the Markdown handed to the model.
        if ch.is_control() && !matches!(ch, '\t' | '\n' | '\r') {
            return Some("\u{fffd}".to_owned());
        }
        return Some(ch.to_string());
    }
    let decoded = match entity {
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "apos" => "'",
        // `he` decodes the space entities to their real code points, not to
        // U+0020 (verified against he under bun 1.4.0).
        "nbsp" => "\u{a0}",
        "ensp" => "\u{2002}",
        "emsp" => "\u{2003}",
        "thinsp" => "\u{2009}",
        "zwnj" => "\u{200c}",
        "zwj" => "\u{200d}",
        "shy" => "\u{ad}",
        "copy" => "\u{a9}",
        "reg" => "\u{ae}",
        "trade" => "\u{2122}",
        "deg" => "\u{b0}",
        "plusmn" => "\u{b1}",
        "times" => "\u{d7}",
        "divide" => "\u{f7}",
        "frac12" => "\u{bd}",
        "frac14" => "\u{bc}",
        "frac34" => "\u{be}",
        "sup2" => "\u{b2}",
        "sup3" => "\u{b3}",
        "micro" => "\u{b5}",
        "para" => "\u{b6}",
        "sect" => "\u{a7}",
        "middot" => "\u{b7}",
        "bull" => "\u{2022}",
        "hellip" => "\u{2026}",
        "prime" => "\u{2032}",
        "Prime" => "\u{2033}",
        "ndash" => "\u{2013}",
        "mdash" => "\u{2014}",
        "lsquo" => "\u{2018}",
        "rsquo" => "\u{2019}",
        "sbquo" => "\u{201a}",
        "ldquo" => "\u{201c}",
        "rdquo" => "\u{201d}",
        "bdquo" => "\u{201e}",
        "laquo" => "\u{ab}",
        "raquo" => "\u{bb}",
        "larr" => "\u{2190}",
        "uarr" => "\u{2191}",
        "rarr" => "\u{2192}",
        "darr" => "\u{2193}",
        "harr" => "\u{2194}",
        "ne" => "\u{2260}",
        "le" => "\u{2264}",
        "ge" => "\u{2265}",
        "infin" => "\u{221e}",
        "alpha" => "\u{3b1}",
        "beta" => "\u{3b2}",
        "gamma" => "\u{3b3}",
        "delta" => "\u{3b4}",
        "pi" => "\u{3c0}",
        "sigma" => "\u{3c3}",
        "omega" => "\u{3c9}",
        "Delta" => "\u{394}",
        "Omega" => "\u{3a9}",
        "euro" => "\u{20ac}",
        "pound" => "\u{a3}",
        "yen" => "\u{a5}",
        "cent" => "\u{a2}",
        "check" => "\u{2713}",
        "cross" => "\u{2717}",
        "star" => "\u{2605}",
        "hearts" => "\u{2665}",
        "spades" => "\u{2660}",
        "clubs" => "\u{2663}",
        "diams" => "\u{2666}",
        _ => return None,
    };
    Some(decoded.to_owned())
}

/// Elements whose content is never rendered as text.
const DROPPED: &[&str] = &[
    "script", "style", "head", "noscript", "svg", "template", "iframe", "canvas",
];
/// Elements that force a blank line after them.
const BLOCK: &[&str] = &[
    "p",
    "div",
    "section",
    "article",
    "header",
    "footer",
    "main",
    "aside",
    "nav",
    "form",
    "table",
    "figure",
    "figcaption",
    "dl",
    "dt",
    "dd",
    "address",
    "fieldset",
    "details",
    "summary",
    "tbody",
    "thead",
    "tfoot",
    "tr",
];

#[derive(Clone, PartialEq, Eq)]
enum Inline {
    Bold,
    Italic,
    Strike,
    Code,
    Link(Option<String>),
}

/// Convert an HTML document fragment to Markdown.
///
/// Blank-line runs are collapsed to a single blank line and the result is
/// trimmed, which is what `turndown` produces for the same input in the common
/// case.
pub fn html_to_markdown(html: &str) -> String {
    let stripped = strip_dropped(html);
    let mut writer = Writer::default();
    let lower = stripped.to_ascii_lowercase();
    let bytes = stripped.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'<' || !tag_starts_at(&stripped, index) {
            let next = find_next_tag(&stripped, index).unwrap_or(stripped.len());
            writer.text(&decode_entities(&stripped[index..next]));
            index = next;
            continue;
        }
        if stripped[index..].starts_with("<!--") {
            match stripped[index + 4..].find("-->") {
                Some(offset) => {
                    index += 4 + offset + 3;
                    continue;
                }
                None => break,
            }
        }
        let Some(close) = stripped[index..].find('>').map(|offset| index + offset) else {
            writer.text(&decode_entities(&stripped[index..]));
            break;
        };
        let raw_tag = &stripped[index + 1..close];
        let name = tag_name(raw_tag);
        if name == "pre" && !raw_tag.starts_with('/') {
            let body_start = close + 1;
            let end = lower[body_start..]
                .find("</pre")
                .map(|offset| body_start + offset)
                .unwrap_or(stripped.len());
            let body = &stripped[body_start..end];
            let (language, code) = pre_body(body);
            writer.fenced(language.as_deref(), &code);
            index = match lower[end..].find('>') {
                Some(offset) => end + offset + 1,
                None => stripped.len(),
            };
            continue;
        }
        index = close + 1;
        writer.tag(raw_tag);
    }
    writer.finish()
}

/// Extract the text and optional language hint from a `<pre>` body.
fn pre_body(body: &str) -> (Option<String>, String) {
    let mut language = None;
    let mut text = String::with_capacity(body.len());
    let mut cursor = 0;
    while cursor < body.len() {
        let Some(open) = find_next_tag(body, cursor) else {
            text.push_str(&body[cursor..]);
            break;
        };
        text.push_str(&decode_entities(&body[cursor..open]));
        let Some(close_rel) = body[open..].find('>') else {
            break;
        };
        let tag_end = open + close_rel + 1;
        let raw = &body[open + 1..tag_end - 1];
        if tag_name(raw) == "code" && !raw.starts_with('/') {
            if let Some(class) = attr(raw, "class") {
                let token = class
                    .split_whitespace()
                    .find(|token| token.starts_with("language-") || token.starts_with("lang-"))
                    .map(|token| {
                        token
                            .trim_start_matches("language-")
                            .trim_start_matches("lang-")
                            .to_owned()
                    });
                language = token;
            }
        }
        cursor = tag_end;
    }
    (language, text)
}

/// Remove the content of elements that must not contribute text.
fn strip_dropped(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let lower = html.to_ascii_lowercase();
    let mut cursor = 0;
    'outer: while cursor < html.len() {
        let Some(open) = find_next_tag(html, cursor) else {
            out.push_str(&html[cursor..]);
            break;
        };
        out.push_str(&html[cursor..open]);
        if html[open..].starts_with("<!--") {
            match html[open + 4..].find("-->") {
                Some(offset) => {
                    cursor = open + 4 + offset + 3;
                    continue;
                }
                None => break,
            }
        }
        let Some(close_rel) = html[open..].find('>') else {
            out.push_str(&html[open..]);
            break;
        };
        let tag_end = open + close_rel + 1;
        let raw = &html[open + 1..tag_end - 1];
        let name = tag_name(raw);
        if !DROPPED.contains(&name.as_str()) {
            out.push_str(&html[open..tag_end]);
            cursor = tag_end;
            continue;
        }
        if raw.trim_end().ends_with('/') {
            cursor = tag_end;
            continue;
        }
        let needle = format!("</{name}");
        let open_needle = format!("<{name}");
        let mut depth = 1usize;
        let mut search = tag_end;
        while depth > 0 {
            let next_open = lower[search..].find(&open_needle).map(|o| search + o);
            let next_close = lower[search..].find(&needle).map(|o| search + o);
            match (next_open, next_close) {
                (_, None) => {
                    cursor = html.len();
                    continue 'outer;
                }
                (Some(open_at), Some(close_at)) if open_at < close_at => {
                    depth += 1;
                    search = open_at + open_needle.len();
                }
                (_, Some(close_at)) => {
                    depth -= 1;
                    search = close_at + needle.len();
                }
            }
        }
        let Some(end_rel) = html[search..].find('>') else {
            cursor = html.len();
            continue;
        };
        cursor = search + end_rel + 1;
    }
    out
}

fn tag_name(raw: &str) -> String {
    let raw = raw.trim_start_matches('/').trim_start();
    raw.chars()
        .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '-')
        .collect::<String>()
        .to_ascii_lowercase()
}

/// A `<` only introduces markup when it is followed by a name, a closing
/// slash, a declaration (`!`) or a processing instruction (`?`). Treating
/// every `<` as a tag start swallows legitimate text such as `1 < 2`.
fn tag_starts_at(input: &str, index: usize) -> bool {
    input
        .as_bytes()
        .get(index + 1)
        .is_some_and(|byte| byte.is_ascii_alphabetic() || matches!(byte, b'/' | b'!' | b'?'))
}

fn find_next_tag(input: &str, from: usize) -> Option<usize> {
    let bytes = input.as_bytes();
    (from..bytes.len()).find(|&index| bytes[index] == b'<' && tag_starts_at(input, index))
}

fn attr(raw: &str, name: &str) -> Option<String> {
    let lower = raw.to_ascii_lowercase();
    let needle = format!("{name}=");
    let mut search = 0;
    while let Some(rel) = lower[search..].find(&needle) {
        let at = search + rel;
        let boundary = at == 0
            || raw[..at]
                .chars()
                .next_back()
                .is_none_or(|ch| ch.is_whitespace() || ch == '<');
        let value_start = at + needle.len();
        if !boundary {
            search = value_start;
            continue;
        }
        let rest = raw[value_start..].trim_start();
        let Some(quote) = rest.chars().next() else {
            return None;
        };
        if quote == '"' || quote == '\'' {
            let body = &rest[1..];
            return body.find(quote).map(|end| decode_entities(&body[..end]));
        }
        let end = rest
            .find(|ch: char| ch.is_whitespace() || ch == '>')
            .unwrap_or(rest.len());
        return Some(decode_entities(&rest[..end]));
    }
    None
}

#[derive(Default)]
struct Writer {
    out: String,
    inline: Vec<Inline>,
    lists: Vec<bool>,
    ol_counters: Vec<usize>,
    pending_space: bool,
    at_line_start: bool,
}

impl Writer {
    fn finish(mut self) -> String {
        while let Some(kind) = self.inline.pop() {
            self.close_inline(&kind);
        }
        self.out.push('\n');
        collapse_blank_lines(&self.out)
    }

    fn fenced(&mut self, language: Option<&str>, code: &str) {
        self.block();
        self.literal(&format!("```{}", language.unwrap_or("")));
        self.newline(1);
        self.literal(code.trim_end_matches('\n'));
        self.newline(1);
        self.literal("```");
        self.block();
    }

    fn text(&mut self, text: &str) {
        for ch in text.chars() {
            if ch.is_control() && !matches!(ch, '\t' | '\n' | '\r') {
                continue;
            }
            if ch.is_whitespace() {
                self.pending_space = true;
                continue;
            }
            if self.pending_space {
                self.pending_space = false;
                if !self.at_line_start && !self.out.ends_with(' ') {
                    self.out.push(' ');
                }
            }
            if self.at_line_start {
                for _ in 1..self.lists.len() {
                    self.out.push_str("  ");
                }
                self.at_line_start = false;
            }
            self.out.push(ch);
        }
    }

    fn newline(&mut self, count: usize) {
        self.pending_space = false;
        let trimmed = self.out.trim_end_matches([' ', '\t']).len();
        self.out.truncate(trimmed);
        let existing = self.out.chars().rev().take_while(|ch| *ch == '\n').count();
        for _ in existing..count {
            self.out.push('\n');
        }
        self.at_line_start = true;
    }

    fn block(&mut self) {
        self.newline(2);
    }

    fn literal(&mut self, text: &str) {
        self.out.push_str(text);
        self.at_line_start = false;
    }

    /// Emit a pending inter-word space before an inline marker, so
    /// `See <a>x</a>` keeps the space that precedes the tag.
    fn flush_space(&mut self) {
        if self.pending_space
            && !self.at_line_start
            && !self.out.is_empty()
            && !self.out.ends_with([' ', '\n', '\t'])
        {
            self.pending_space = false;
            self.out.push(' ');
        }
    }

    fn open_inline(&mut self, kind: Inline) {
        self.flush_space();
        match &kind {
            Inline::Bold => self.literal("**"),
            Inline::Italic => self.literal("*"),
            Inline::Strike => self.literal("~~"),
            Inline::Code => self.literal("`"),
            Inline::Link(_) => self.literal("["),
        }
        self.inline.push(kind);
    }

    fn close_inline(&mut self, kind: &Inline) {
        match kind {
            Inline::Bold => self.literal("**"),
            Inline::Italic => self.literal("*"),
            Inline::Strike => self.literal("~~"),
            Inline::Code => self.literal("`"),
            Inline::Link(href) => match href {
                Some(href) => self.literal(&format!("]({href})")),
                None => self.literal("]"),
            },
        }
    }

    fn pop_until(&mut self, kind: Inline) {
        while let Some(top) = self.inline.pop() {
            let matched = std::mem::discriminant(&top) == std::mem::discriminant(&kind);
            self.close_inline(&top);
            if matched {
                break;
            }
        }
    }

    fn tag(&mut self, raw: &str) {
        let closing = raw.starts_with('/');
        let self_closing = raw.trim_end().ends_with('/');
        let name = tag_name(raw);
        if name.is_empty() {
            return;
        }
        match name.as_str() {
            "br" => {
                self.newline(1);
                return;
            }
            "hr" => {
                self.block();
                self.literal("---");
                self.block();
                return;
            }
            "img" => {
                let alt = attr(raw, "alt").unwrap_or_default();
                let alt = escape_markdown_label(&alt);
                self.flush_space();
                match attr(raw, "src").and_then(|src| sanitize_url(&src)) {
                    Some(src) => self.literal(&format!("![{alt}]({src})")),
                    // A blocked or missing source degrades to its alt text
                    // rather than emitting a dangerous destination.
                    None => self.literal(&alt),
                }
                return;
            }
            "a" => {
                if closing {
                    self.pop_until(Inline::Link(None));
                } else if !self_closing {
                    let href = attr(raw, "href").and_then(|value| sanitize_url(&value));
                    self.open_inline(Inline::Link(href));
                }
                return;
            }
            "li" => {
                if closing {
                    self.newline(1);
                } else {
                    self.newline(1);
                    if self.lists.last().copied().unwrap_or(false) {
                        let value = self.ol_counters.last_mut().map(|counter| {
                            *counter += 1;
                            *counter
                        });
                        match value {
                            Some(value) => self.literal(&format!("{value}. ")),
                            None => self.literal("- "),
                        }
                    } else {
                        self.literal("- ");
                    }
                }
                return;
            }
            "ul" | "ol" => {
                if closing {
                    self.lists.pop();
                    self.ol_counters.pop();
                    self.block();
                } else {
                    self.lists.push(name == "ol");
                    let counter = if name == "ol" {
                        attr(raw, "start")
                            .and_then(|value| value.trim().parse::<usize>().ok())
                            .unwrap_or(1)
                            .saturating_sub(1)
                    } else {
                        0
                    };
                    self.ol_counters.push(counter);
                    self.newline(1);
                }
                return;
            }
            "blockquote" => {
                self.block();
                return;
            }
            "td" | "th" => {
                if closing {
                    self.literal(" | ");
                }
                return;
            }
            "table" => {
                self.block();
                return;
            }
            _ => {}
        }
        if let Some(level) = heading_level(&name) {
            self.block();
            if !closing {
                self.literal(&"#".repeat(level));
                self.literal(" ");
            }
            return;
        }
        if let Some(kind) = inline_tag(&name) {
            if closing {
                self.pop_until(kind);
            } else if !self_closing {
                self.open_inline(kind);
            }
            return;
        }
        if BLOCK.contains(&name.as_str()) {
            self.newline(1);
        }
    }
}

fn heading_level(name: &str) -> Option<usize> {
    let digits = name.strip_prefix('h')?;
    if digits.len() != 1 {
        return None;
    }
    let level = digits.parse::<usize>().ok()?;
    (1..=6).contains(&level).then_some(level)
}

fn inline_tag(name: &str) -> Option<Inline> {
    match name {
        "strong" | "b" => Some(Inline::Bold),
        "em" | "i" => Some(Inline::Italic),
        "del" | "s" | "strike" => Some(Inline::Strike),
        "code" | "tt" | "kbd" | "samp" => Some(Inline::Code),
        _ => None,
    }
}

fn collapse_blank_lines(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut newline_run = 0;
    for ch in input.chars() {
        if ch == '\n' {
            newline_run += 1;
            if newline_run > 2 {
                continue;
            }
        } else if !ch.is_whitespace() {
            newline_run = 0;
        }
        out.push(ch);
    }
    let lines: Vec<&str> = out.lines().map(str::trim_end).collect();
    let start = lines
        .iter()
        .position(|line| !line.is_empty())
        .unwrap_or(lines.len());
    let end = lines
        .iter()
        .rposition(|line| !line.is_empty())
        .map_or(start, |index| index + 1);
    lines[start..end].join("\n")
}

/// Reject active-content URL schemes in Markdown destinations while letting
/// ordinary absolute/relative links through, and escape the characters that
/// would otherwise terminate a `(...)` destination early.
fn sanitize_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let scheme_end = trimmed.find(':');
    let path_start = trimmed
        .find(|ch| matches!(ch, '/' | '?' | '#'))
        .unwrap_or(trimmed.len());
    if let Some(colon) = scheme_end {
        if colon < path_start {
            let scheme: String = trimmed[..colon]
                .chars()
                .filter(|ch| !ch.is_ascii_whitespace() && !ch.is_control())
                .collect::<String>()
                .to_ascii_lowercase();
            if !matches!(scheme.as_str(), "http" | "https" | "mailto" | "ftp") {
                return None;
            }
        }
    }
    let mut out = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '(' => out.push_str("\\("),
            ')' => out.push_str("\\)"),
            ch if ch.is_whitespace() => out.push_str("%20"),
            ch if ch.is_control() => {}
            ch => out.push(ch),
        }
    }
    Some(out)
}

fn escape_markdown_label(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '[' | ']' => {
                out.push('\\');
                out.push(ch);
            }
            ch if ch.is_control() && !matches!(ch, '\t' | '\n' | '\r') => {}
            ch => out.push(ch),
        }
    }
    out
}


































































































 
