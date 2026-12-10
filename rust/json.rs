//! `src/utils/json.ts` + `src/utils/jsonRead.ts`: JSONC parsing, JSONL
//! scanning and comment-preserving array insertion.
//!
//! Legacy splits these across two modules because `stripBOM` is a leaf that
//! breaks an import cycle (`json.ts` -> `log.ts` -> ... -> `settings`); this
//! port keeps them together. The VS Code-family `keybindings.json` surface
//! (`src/commands/terminalSetup/terminalSetup.tsx:225`, `:258`) is the reason
//! comments and trailing commas matter: the editor writes that file with both,
//! and a strict `JSON.parse` would refuse a file the editor itself produced.
//!
//! Differences from legacy, all deliberate:
//!
//! * Legacy's `jsonc-parser` recovers from malformed input (`[1,,2]` parses as
//!   `[1, 2]`, `{ not json` as `{}`). This port strips the JSONC extensions
//!   and then parses strictly, so malformed input yields `None` instead of a
//!   silently repaired value. Every legacy caller already treats `null` as
//!   "unparseable", so the strict answer is the safer half of the two.
//! * `parseJSONL` accepts `string | Buffer`; the Rust port takes `&str`, the
//!   only thing its callers have.
//! * `zodToJsonSchema` is not ported: it converts a Zod schema, and this crate
//!   has no Zod type. Rust tool definitions already carry JSON Schema
//!   (`rust/tools/mod.rs`'s wire fixtures), so there is no input to convert.

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::chrome::{JsValue, js_stringify, js_stringify_pretty};

/// `JSON.stringify(value)` with JS semantics: insertion-order keys (array
/// indices first), shortest-round-trip numbers (`6`, not `6.0`), `-0` → `0`,
/// `NaN`/`±Infinity` → `null`, and JS's string escaping. Used by wire surfaces
/// whose bytes are compared against legacy.
pub fn stringify_js(value: &Value) -> String {
    js_stringify(&JsValue::from_serde(value))
}

/// `JSON.stringify(value, null, indent)` with the same JS semantics as
/// [`stringify_js`].
pub fn stringify_js_pretty(value: &Value, indent: usize) -> String {
    js_stringify_pretty(&JsValue::from_serde(value), indent)
}

/// `JSON.stringify(value)` for any `Serialize` type (structs included).
///
/// The value is converted through `serde_json::Value` so field order is the
/// serializer's declaration order and numeric formatting is [`stringify_js`]'s
/// JS spelling. Use this on wire/file producers whose bytes legacy compares.
pub fn to_string_js<T: Serialize + ?Sized>(value: &T) -> Result<String, serde_json::Error> {
    Ok(stringify_js(&serde_json::to_value(value)?))
}

/// `JSON.stringify(value, null, indent)` for any `Serialize` type.
pub fn to_string_pretty_js<T: Serialize + ?Sized>(
    value: &T,
    indent: usize,
) -> Result<String, serde_json::Error> {
    Ok(stringify_js_pretty(&serde_json::to_value(value)?, indent))
}

/// UTF-8 BOM (U+FEFF), the byte PowerShell 5.x prefixes to `Out-File` /
/// `Set-Content` output (`src/utils/jsonRead.ts:12`).
const UTF8_BOM: char = '\u{feff}';

/// `stripBOM` (`src/utils/jsonRead.ts:14`): drop one leading BOM.
pub fn strip_bom(content: &str) -> &str {
    content.strip_prefix(UTF8_BOM).unwrap_or(content)
}

/// `safeParseJSONC` (`src/utils/json.ts:65-76`): empty input is `None`, a BOM
/// is stripped first, comments and trailing commas are accepted, and a parse
/// failure is `None` after logging the error.
pub fn safe_parse_jsonc(json: &str) -> Option<Value> {
    if json.is_empty() {
        return None;
    }
    match serde_json::from_str(&strip_trailing_commas(&strip_comments(strip_bom(json)))) {
        Ok(value) => Some(value),
        Err(error) => {
            crate::error_log::log_error(&error.to_string());
            None
        }
    }
}

/// `parseJSONL` (`src/utils/json.ts:182-190`): one JSON value per line,
/// skipping blank and malformed lines.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn parse_jsonl<T: DeserializeOwned>(data: &str) -> Vec<T> {
    strip_bom(data)
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() {
                None
            } else {
                serde_json::from_str(line).ok()
            }
        })
        .collect()
}

/// `addItemToJSONCArray` (`src/utils/json.ts:228-277`): append `new_item` to
/// the array in `content`, preserving comments and formatting. Empty or
/// non-array content is replaced by a fresh array; a parse failure falls back
/// to one.
///
/// Comments survive verbatim, but a comment that trailed the previous last
/// element ends up after the new item: legacy's `jsonc-parser` edits the tree
/// and keeps the two on their original sides. The output is still valid JSONC
/// and the comment text is unchanged.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn add_item_to_jsonc_array(content: &str, new_item: Value) -> String {
    let fresh_array = || pretty_json_4(&Value::Array(vec![new_item.clone()]));
    if content.trim().is_empty() {
        return fresh_array();
    }
    let clean = strip_bom(content);
    let Some(Value::Array(items)) = safe_parse_jsonc(clean) else {
        return fresh_array();
    };
    let Some(closing) = array_closing(clean) else {
        return fresh_array();
    };
    let item = pretty_json_4(&new_item);
    if items.is_empty() {
        let insert_at = clean[..closing].trim_end().len();
        return format!(
            "{}\n{}\n{}",
            &clean[..insert_at],
            indent_lines(&item, 4),
            &clean[closing..]
        );
    }
    let Some(last_end) = last_non_trivia_end(clean, closing) else {
        return fresh_array();
    };
    let separator = if clean.as_bytes()[last_end - 1] == b',' {
        String::new()
    } else {
        ",".to_owned()
    };
    format!(
        "{}{separator}\n{}{}",
        &clean[..last_end],
        item,
        &clean[last_end..]
    )
}

/// `jsonStringify(value, null, 4)`: the JS serializer with a four-space
/// indent, so number spelling and key order match `JSON.stringify` too.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn pretty_json_4(value: &Value) -> String {
    stringify_js_pretty(value, 4)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn indent_lines(text: &str, spaces: usize) -> String {
    let padding = " ".repeat(spaces);
    text.lines()
        .map(|line| format!("{padding}{line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Index of the `]` that closes the top-level array, skipping strings and
/// comments. The input has already parsed as JSONC, so every opener closes.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn array_closing(input: &str) -> Option<usize> {
    let bytes = input.as_bytes();
    let mut index = 0;
    let mut depth = 0usize;
    while index < bytes.len() {
        match bytes[index] {
            b'"' => index = string_end(input, index),
            b'/' if bytes.get(index + 1) == Some(&b'/') => {
                index = line_comment_end(input, index);
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                index = block_comment_end(input, index);
            }
            b'[' | b'{' => {
                depth += 1;
                index += 1;
            }
            b']' | b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 && bytes[index] == b']' {
                    return Some(index);
                }
                index += 1;
            }
            _ => index += 1,
        }
    }
    None
}

/// Index just past the last non-whitespace token before `limit`, skipping
/// comments. A trailing comment is trivia, so it does not move the position.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn last_non_trivia_end(input: &str, limit: usize) -> Option<usize> {
    let bytes = input.as_bytes();
    let mut index = 0;
    let mut last = None;
    while index < limit {
        match bytes[index] {
            b'"' => {
                index = string_end(input, index);
                last = Some(index);
            }
            b'/' if bytes.get(index + 1) == Some(&b'/') => {
                index = line_comment_end(input, index);
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                index = block_comment_end(input, index);
            }
            byte if byte.is_ascii_whitespace() => index += 1,
            _ => {
                last = Some(index + 1);
                index += 1;
            }
        }
    }
    last
}

/// Index just past the closing quote of the string starting at `start`.
fn string_end(input: &str, start: usize) -> usize {
    let bytes = input.as_bytes();
    let mut index = start + 1;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            b'"' => return index + 1,
            _ => index += 1,
        }
    }
    bytes.len()
}

fn line_comment_end(input: &str, start: usize) -> usize {
    match input[start..].find('\n') {
        Some(offset) => start + offset + 1,
        None => input.len(),
    }
}

fn block_comment_end(input: &str, start: usize) -> usize {
    match input[start + 2..].find("*/") {
        Some(offset) => start + 2 + offset + 2,
        None => input.len(),
    }
}

/// Remove `//` and `/* */` comments outside string literals, replacing a
/// block comment with one space so adjacent tokens stay separated.
fn strip_comments(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut output = String::with_capacity(input.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'"' => {
                let end = string_end(input, index);
                output.push_str(&input[index..end]);
                index = end;
            }
            b'/' if bytes.get(index + 1) == Some(&b'/') => {
                index = line_comment_end(input, index);
                output.push('\n');
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                index = block_comment_end(input, index);
                output.push(' ');
            }
            _ => {
                let character = input[index..]
                    .chars()
                    .next()
                    .expect("index is a char boundary");
                output.push(character);
                index += character.len_utf8();
            }
        }
    }
    output
}

/// Drop commas that are followed only by whitespace before `]` or `}`.
fn strip_trailing_commas(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut output = String::with_capacity(input.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'"' {
            let end = string_end(input, index);
            output.push_str(&input[index..end]);
            index = end;
            continue;
        }
        if bytes[index] == b',' {
            let mut next = index + 1;
            while next < bytes.len() && bytes[next].is_ascii_whitespace() {
                next += 1;
            }
            if next < bytes.len() && (bytes[next] == b']' || bytes[next] == b'}') {
                index += 1;
                continue;
            }
        }
        let character = input[index..]
            .chars()
            .next()
            .expect("index is a char boundary");
        output.push(character);
        index += character.len_utf8();
    }
    output
}


























































































































































































 
