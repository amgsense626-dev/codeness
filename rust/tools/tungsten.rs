//! `tungsten`: internal terminal-session bridge (unavailable backend).
//!
//! Ported from `src/tools/TungstenTool/TungstenTool.ts` (`name: 'tungsten'`,
//! `userFacingName() -> 'Tungsten'`). Legacy registers this tool only behind
//! `process.env.USER_TYPE === 'ant'` (`src/tools.ts:215`) and its own
//! `isEnabled()` returns a literal `false`, so it never reaches the advertised
//! pool in this build — this port mirrors that: the tool stays
//! dispatch-capable through the executor but is never advertised, like
//! `Sleep` and the `Cron*` trio.
//!
//! The legacy schemas are pass-through (`parse(value) { return value }`), so
//! the input is not validated here — any JSON value is accepted, matching
//! legacy, which imposes no field constraints.

use anyhow::{Result, bail};
use serde_json::Value;

pub const TUNGSTEN_TOOL_NAME: &str = "tungsten";

pub const USER_FACING_NAME: &str = "Tungsten";

pub const DESCRIPTION: &str = "Internal terminal-session bridge used by Anthropic builds. This restored workspace keeps the tool registered so configs and older transcripts remain readable, but the original backend is absent.";

pub const PROMPT: &str = r#"Tungsten is not executable in this restored workspace. If the user needs terminal automation, use the standard Bash tool or another available local tool instead."#;

pub const UNAVAILABLE_ERROR: &str =
    "Tungsten is unavailable in this restored workspace; use Bash or another local tool instead.";

/// Legacy `isEnabled()` is a literal `false` (`TungstenTool.ts:36-38`), so the
/// tool is never advertised — this predicate pins that fact.
pub fn is_enabled() -> bool {
    false
}

/// Legacy `isReadOnly()` is a literal `true` (`TungstenTool.ts:39-41`).
pub fn is_read_only() -> bool {
    true
}

/// Legacy `isConcurrencySafe()` is a literal `true` (`TungstenTool.ts:42-44`).
pub fn is_concurrency_safe() -> bool {
    true
}

pub fn definition() -> crate::tools::ToolDefinition {
    crate::tools::ToolDefinition::new(
        TUNGSTEN_TOOL_NAME,
        DESCRIPTION,
        serde_json::json!({
            "type": "object",
            "additionalProperties": true,
            "properties": {}
        }),
    )
}

/// Execute the tool.
///
/// Input is accepted as-is (pass-through schema in legacy), and the result
/// mirrors legacy `call()`: a `{ ok: false, error }` payload. Because the
/// backend is absent this remains an error result, surfaced as `Err` through
/// this port's `Result<String>` executor — callers that need the structured
/// shape use [`unavailable_payload`].
pub fn execute(_input: &Value) -> Result<String> {
    bail!("{}", UNAVAILABLE_ERROR)
}

/// The structured `{ ok: false, error }` payload legacy's `call()` returns.
pub fn unavailable_payload() -> Value {
    serde_json::json!({
        "ok": false,
        "error": UNAVAILABLE_ERROR,
    })
}

















































 
