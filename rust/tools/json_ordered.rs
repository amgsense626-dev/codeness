//! A small order-preserving JSON document model.
//!
//! `serde_json::Value` stores objects in a `BTreeMap` unless the
//! `preserve_order` feature is enabled, which would silently reorder every key
//! of a Jupyter notebook on rewrite. Notebook editing must round-trip the file
//! as closely as `JSON.parse` + `JSON.stringify(nb, null, 1)` does in the
//! legacy implementation, so this module keeps object keys in insertion order
//! and preserves number literals verbatim.

use anyhow::{Result, bail};

#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    /// The original number literal, kept verbatim.
    Number(String),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

impl Json {
    pub fn parse(input: &str) -> Result<Self> {
        let mut parser = Parser {
            bytes: input.as_bytes(),
            source: input,
            index: 0,
        };
        parser.skip_whitespace();
        let value = parser.value()?;
        parser.skip_whitespace();
        if parser.index != parser.bytes.len() {
            bail!("Notebook is not valid JSON.");
        }
        Ok(value)
    }

    pub fn as_array(&self) -> Option<&[Json]> {
        match self {
            Self::Array(items) => Some(items),
            _ => None,
        }
    }

    pub fn as_array_mut(&mut self) -> Option<&mut Vec<Json>> {
        match self {
            Self::Array(items) => Some(items),
            _ => None,
        }
    }

    pub fn as_object(&self) -> Option<&[(String, Json)]> {
        match self {
            Self::Object(entries) => Some(entries),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(value) => Some(value),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Number(raw) => raw.parse().ok(),
            _ => None,
        }
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(*value),
            _ => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&Json> {
        self.as_object()?
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
    }

    pub fn get_mut(&mut self, key: &str) -> Option<&mut Json> {
        self.as_object_mut()?
            .iter_mut()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
    }

    pub fn as_object_mut(&mut self) -> Option<&mut Vec<(String, Json)>> {
        match self {
            Self::Object(entries) => Some(entries),
            _ => None,
        }
    }

    /// Insert or replace an object member, appending new keys in order.
    pub fn set(&mut self, key: &str, value: Json) {
        if let Self::Object(entries) = self {
            if let Some(slot) = entries.iter_mut().find(|(name, _)| name == key) {
                slot.1 = value;
                return;
            }
            entries.push((key.to_owned(), value));
        }
    }

    /// Serialise the way `JSON.stringify(value, null, indent)` does.
    pub fn to_string_indent(&self, indent: usize) -> String {
        let mut out = String::new();
        self.write(&mut out, indent, 0);
        out
    }

    fn write(&self, out: &mut String, indent: usize, depth: usize) {
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(true) => out.push_str("true"),
            Self::Bool(false) => out.push_str("false"),
            Self::Number(raw) => out.push_str(raw),
            Self::String(value) => write_json_string(out, value),
            Self::Array(items) => {
                if items.is_empty() {
                    out.push_str("[]");
                    return;
                }
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    newline_and_indent(out, indent, depth + 1);
                    item.write(out, indent, depth + 1);
                }
                newline_and_indent(out, indent, depth);
                out.push(']');
            }
            Self::Object(entries) => {
                if entries.is_empty() {
                    out.push_str("{}");
                    return;
                }
                out.push('{');
                for (index, (key, value)) in entries.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    newline_and_indent(out, indent, depth + 1);
                    write_json_string(out, key);
                    out.push(':');
                    if indent > 0 {
                        out.push(' ');
                    }
                    value.write(out, indent, depth + 1);
                }
                newline_and_indent(out, indent, depth);
                out.push('}');
            }
        }
    }
}

fn newline_and_indent(out: &mut String, indent: usize, depth: usize) {
    if indent == 0 {
        return;
    }
    out.push('\n');
    for _ in 0..indent * depth {
        out.push(' ');
    }
}

/// `JSON.stringify` string escaping: control characters, quote and backslash
/// only. Non-ASCII and `/` are emitted literally.
fn write_json_string(out: &mut String, value: &str) {
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ch if (ch as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => out.push(ch),
        }
    }
    out.push('"');
}

struct Parser<'a> {
    bytes: &'a [u8],
    source: &'a str,
    index: usize,
}

impl Parser<'_> {
    fn skip_whitespace(&mut self) {
        while self.index < self.bytes.len()
            && matches!(self.bytes[self.index], b' ' | b'\t' | b'\n' | b'\r')
        {
            self.index += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.index).copied()
    }

    fn value(&mut self) -> Result<Json> {
        self.skip_whitespace();
        match self.peek() {
            Some(b'{') => self.object(),
            Some(b'[') => self.array(),
            Some(b'"') => Ok(Json::String(self.string()?)),
            Some(b't') => self.literal("true", Json::Bool(true)),
            Some(b'f') => self.literal("false", Json::Bool(false)),
            Some(b'n') => self.literal("null", Json::Null),
            Some(b'-') | Some(b'0'..=b'9') => self.number(),
            _ => bail!("Notebook is not valid JSON."),
        }
    }

    fn literal(&mut self, text: &str, value: Json) -> Result<Json> {
        if self.source[self.index..].starts_with(text) {
            self.index += text.len();
            return Ok(value);
        }
        bail!("Notebook is not valid JSON.")
    }

    fn number(&mut self) -> Result<Json> {
        let start = self.index;
        if self.peek() == Some(b'-') {
            self.index += 1;
        }
        // JSON forbids a leading zero before another digit (`01`).
        if self.peek() == Some(b'0') {
            self.index += 1;
            if matches!(self.peek(), Some(b'0'..=b'9')) {
                bail!("Notebook is not valid JSON.");
            }
        } else {
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.index += 1;
            }
        }
        if self.peek() == Some(b'.') {
            self.index += 1;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.index += 1;
            }
        }
        if matches!(self.peek(), Some(b'e') | Some(b'E')) {
            self.index += 1;
            if matches!(self.peek(), Some(b'+') | Some(b'-')) {
                self.index += 1;
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.index += 1;
            }
        }
        if self.index == start {
            bail!("Notebook is not valid JSON.");
        }
        let raw = &self.source[start..self.index];
        if raw.parse::<f64>().is_err() {
            bail!("Notebook is not valid JSON.");
        }
        Ok(Json::Number(raw.to_owned()))
    }

    fn string(&mut self) -> Result<String> {
        if self.peek() != Some(b'"') {
            bail!("Notebook is not valid JSON.");
        }
        self.index += 1;
        let mut out = String::new();
        loop {
            let Some(byte) = self.peek() else {
                bail!("Notebook is not valid JSON.");
            };
            match byte {
                b'"' => {
                    self.index += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.index += 1;
                    let Some(escape) = self.peek() else {
                        bail!("Notebook is not valid JSON.");
                    };
                    self.index += 1;
                    match escape {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let first = self.hex4()?;
                            let code = if (0xd800..0xdc00).contains(&first) {
                                // Surrogate pair: require the low half.
                                if self.peek() == Some(b'\\')
                                    && self.bytes.get(self.index + 1) == Some(&b'u')
                                {
                                    self.index += 2;
                                    let second = self.hex4()?;
                                    if (0xdc00..0xe000).contains(&second) {
                                        0x10000 + ((first - 0xd800) << 10) + (second - 0xdc00)
                                    } else {
                                        bail!("Notebook is not valid JSON.");
                                    }
                                } else {
                                    bail!("Notebook is not valid JSON.");
                                }
                            } else {
                                first
                            };
                            let Some(ch) = char::from_u32(code) else {
                                bail!("Notebook is not valid JSON.");
                            };
                            out.push(ch);
                        }
                        _ => bail!("Notebook is not valid JSON."),
                    }
                }
                _ => {
                    let ch = self.source[self.index..]
                        .chars()
                        .next()
                        .unwrap_or('\u{fffd}');
                    out.push(ch);
                    self.index += ch.len_utf8();
                }
            }
        }
    }

    fn hex4(&mut self) -> Result<u32> {
        let end = self.index + 4;
        if end > self.bytes.len() {
            bail!("Notebook is not valid JSON.");
        }
        let digits = &self.source[self.index..end];
        let value = u32::from_str_radix(digits, 16)
            .map_err(|_| anyhow::anyhow!("Notebook is not valid JSON."))?;
        self.index = end;
        Ok(value)
    }

    fn array(&mut self) -> Result<Json> {
        self.index += 1;
        let mut items = Vec::new();
        self.skip_whitespace();
        if self.peek() == Some(b']') {
            self.index += 1;
            return Ok(Json::Array(items));
        }
        loop {
            items.push(self.value()?);
            self.skip_whitespace();
            match self.peek() {
                Some(b',') => {
                    self.index += 1;
                }
                Some(b']') => {
                    self.index += 1;
                    return Ok(Json::Array(items));
                }
                _ => bail!("Notebook is not valid JSON."),
            }
        }
    }

    fn object(&mut self) -> Result<Json> {
        self.index += 1;
        let mut entries: Vec<(String, Json)> = Vec::new();
        self.skip_whitespace();
        if self.peek() == Some(b'}') {
            self.index += 1;
            return Ok(Json::Object(entries));
        }
        loop {
            self.skip_whitespace();
            let key = self.string()?;
            self.skip_whitespace();
            if self.peek() != Some(b':') {
                bail!("Notebook is not valid JSON.");
            }
            self.index += 1;
            let value = self.value()?;
            if let Some(slot) = entries.iter_mut().find(|(name, _)| *name == key) {
                // Last duplicate key wins, matching JSON.parse.
                slot.1 = value;
            } else {
                entries.push((key, value));
            }
            self.skip_whitespace();
            match self.peek() {
                Some(b',') => {
                    self.index += 1;
                }
                Some(b'}') => {
                    self.index += 1;
                    return Ok(Json::Object(entries));
                }
                _ => bail!("Notebook is not valid JSON."),
            }
        }
    }
}














































































 
