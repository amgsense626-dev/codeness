//! A shared ordered-JSON writer so the files these tools persist are byte-identical
//! to what the legacy `JSON.stringify(value, null, 2)` calls write.
//!
//! Why this exists: `serde_json::Map` is a `BTreeMap` unless the `preserve_order`
//! cargo feature is on, so `serde_json::to_string_pretty` sorts object keys
//! alphabetically. Legacy writes task files
//! (`id, subject, description, activeForm, owner, status, blocks, blockedBy,
//! metadata`), the team file (`name, description, createdAt, leadAgentId,
//! leadSessionId, hiddenPaneIds, teamAllowedPaths, members`) and mailbox entries
//! (`from, text, timestamp, read, color, summary`) in *literal* order, and those
//! files are read by the legacy tree and by other processes. Keeping the same
//! order is what makes a Rust-written task list diff-free against a
//! TypeScript-written one.
//!
//! `Json` itself (in [`super::json_ordered`]) is the parse/serialize engine; this
//! module is the ergonomic builder on top of it.
use super::json_ordered::Json;
use serde_json::Value;

/// Builder for an ordered JSON object.
#[derive(Clone, Debug, Default)]
pub struct Object(Vec<(String, Json)>);

impl Object {
    pub fn new() -> Self {
        Self(Vec::new())
    }

    /// Append a member. Keys are written in the order they are pushed, so a
    /// caller reproduces a literal by pushing in the same order.
    pub fn set(mut self, key: &str, value: impl Into<Json>) -> Self {
        self.0.push((key.to_owned(), value.into()));
        self
    }

    /// Append only when `value` is `Some`, matching `JSON.stringify`'s habit of
    /// dropping `undefined` members.
    pub fn set_some<T: Into<Json>>(self, key: &str, value: Option<T>) -> Self {
        match value {
            Some(value) => self.set(key, value),
            None => self,
        }
    }

    pub fn finish(self) -> Json {
        Json::Object(self.0)
    }

    /// `JSON.stringify(value, null, 2)`.
    pub fn to_pretty_string(self) -> String {
        self.finish().to_string_indent(2)
    }

    /// `JSON.stringify(value)` — the compact form the tools put in
    /// `tool_result` text, where key order is again the literal's order.
    pub fn to_compact_string(self) -> String {
        self.finish().to_string_indent(0)
    }
}

/// `JSON.stringify(value)` for an already-built [`Json`] document.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn to_compact_string(value: &Json) -> String {
    value.to_string_indent(0)
}

/// `JSON.stringify(value, null, 2)` for an already-built [`Json`] document.
pub fn to_pretty_string(value: &Json) -> String {
    value.to_string_indent(2)
}

/// Ordered array.
pub fn array(items: impl IntoIterator<Item = impl Into<Json>>) -> Json {
    Json::Array(items.into_iter().map(Into::into).collect())
}

/// Ordered array of strings, the common case (`blocks`, `subscriptions`, …).
pub fn string_array(items: &[String]) -> Json {
    Json::Array(
        items
            .iter()
            .map(|item| Json::String(item.clone()))
            .collect(),
    )
}

impl From<&str> for Json {
    fn from(value: &str) -> Self {
        Json::String(value.to_owned())
    }
}

impl From<String> for Json {
    fn from(value: String) -> Self {
        Json::String(value)
    }
}

impl From<bool> for Json {
    fn from(value: bool) -> Self {
        Json::Bool(value)
    }
}

impl From<u64> for Json {
    fn from(value: u64) -> Self {
        Json::Number(value.to_string())
    }
}

impl From<i64> for Json {
    fn from(value: i64) -> Self {
        Json::Number(value.to_string())
    }
}

impl From<Object> for Json {
    fn from(value: Object) -> Self {
        value.finish()
    }
}

/// Convert an arbitrary `serde_json::Value` (a user-supplied `metadata` object)
/// into the ordered model. Object keys take serde_json's sorted order; the values
/// round-trip exactly, which is what matters for a re-read.
pub fn from_value(value: &Value) -> Json {
    match value {
        Value::Null => Json::Null,
        Value::Bool(true) => Json::Bool(true),
        Value::Bool(false) => Json::Bool(false),
        Value::Number(number) => Json::Number(number.to_string()),
        Value::String(text) => Json::String(text.clone()),
        Value::Array(items) => Json::Array(items.iter().map(from_value).collect()),
        Value::Object(entries) => Json::Object(
            entries
                .iter()
                .map(|(key, value)| (key.clone(), from_value(value)))
                .collect(),
        ),
    }
}

/// `Some(json)` for a present value, `None` for `Value::Null`, so a caller can
/// use [`Object::set_some`] the way legacy uses an optional field.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn optional(value: Option<&Value>) -> Option<Json> {
    match value {
        Some(Value::Null) | None => None,
        Some(value) => Some(from_value(value)),
    }
}









































































 
