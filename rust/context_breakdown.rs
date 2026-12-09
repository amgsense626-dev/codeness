//! Per-category context breakdown — the category math behind `/context`.
//!
//! Port of `src/utils/analyzeContext.ts` (1382 physical lines, 1259 non-blank).
//! Legacy's `/context` panel builds a `ContextData` whose `categories` array
//! says *where the context window went*: System prompt, System tools, MCP
//! tools, the two deferred variants, Custom agents, Memory files, Skills,
//! Messages, the compaction buffer and Free space. Rust's
//! `commands.rs::context_command` prints counts and rough estimates but not
//! this per-category breakdown; this module is the missing math.
//!
//! # What is a port and what is an input
//!
//! Legacy computes almost every category total through
//! `countTokensWithFallback` (`:77`), which tries `countMessagesTokensWithAPI`
//! (a POST to `/v1/messages/count_tokens`) and then
//! `countTokensViaHaikuFallback` (a 1-token `messages.create`). When *both*
//! return null the category is **0** — there is no local fallback for the
//! category totals; `|| 0` at `:308`, `:347`, `:479`, `:759` and `?? 0` at
//! `:914` are the proof. Only three things are computed purely locally, and
//! those are exactly what this module implements as real math:
//!
//! 1. the proportional per-tool split of a bulk tool count
//!    (`countMcpToolTokens` `:643-665`, `countBuiltInToolTokens` `:419-434`);
//! 2. the per-block message breakdown (`processAssistantMessage` `:782`,
//!    `processUserMessage` `:805`, `processAttachment` `:839`);
//! 3. `estimateSkillFrontmatterTokens` (`src/skills/loadSkillsDir.ts:100`).
//!
//! The API half therefore stays a **parameter**: `BreakdownInputs::api_count`
//! is an injected `Fn(&ApiCountRequest) -> Option<i64>`, and `api_count: None`
//! reproduces legacy's both-paths-null behaviour. The live `/context` handler
//! injects `ApiClient::count_messages_tokens_with_api`, and the standalone
//! `codeness context` command passes `None` when no credential is configured, so
//! the module never reads the network itself.
//!
//! Nothing here reads the network, a global, the filesystem, an env var or a
//! feature flag. `getSystemContext`, `getMemoryFiles`, `isToolSearchEnabled`,
//! `isAutoCompactEnabled`, `getSdkBetas`, `getRuntimeMainLoopModel`,
//! `microcompactMessages`, `getCurrentUsage`, and the `USER_TYPE === 'ant'` /
//! `CLAUDE_CODE_SIMPLE` / `tengu_*` / `REACTIVE_COMPACT` / `CONTEXT_COLLAPSE`
//! gates are all callers' decisions, handed in as plain data fields.
//!
//! # Rounding, because it is load-bearing
//!
//! Legacy's split uses `Math.round` (halves toward +Infinity), i.e.
//! `floor(x + 0.5)` — Rust's `f64::round` sends halves away from zero. The
//! estimates measure `String.prototype.length`, which counts UTF-16 code units,
//! not code points. `JSON.stringify` key order differs from serde_json (no
//! `preserve_order` here), which permutes characters without adding or removing
//! any; every path in this module only measures *length*, so the estimate is
//! unaffected. Both facts are pinned by the tests.
//!
//! [`rough_tokens`]: crate::compact::rough_token_count

// The module is called by `main.rs`'s `/context` handler and by
// `commands.rs`'s `context` subcommand; the allowances keep the ported detail
// surfaces that the renderer does not print from warning.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

// ===========================================================================
// Constants mirrored from the spec
// ===========================================================================

/// `TOOL_TOKEN_COUNT_OVERHEAD` (`:75`): the API adds a ~500-token tool-prompt
/// preamble once per call, so N individual per-tool counts carry N×overhead.
/// Legacy subtracts it once from a bulk count (`:638`) and again from each
/// individual deferred-tool count (`:477`).
pub const TOOL_TOKEN_COUNT_OVERHEAD: i64 = 500;

/// `RESERVED_CATEGORY_NAME` (`:65`).
pub const RESERVED_CATEGORY_NAME: &str = "Autocompact buffer";

/// `MANUAL_COMPACT_BUFFER_NAME` (`:66`).
pub const MANUAL_COMPACT_BUFFER_NAME: &str = "Compact buffer";

/// `AUTOCOMPACT_BUFFER_TOKENS` (`src/services/compact/autoCompact.ts:62`).
#[cfg(test)]
pub const AUTOCOMPACT_BUFFER_TOKENS: i64 = 13_000;

/// `MANUAL_COMPACT_BUFFER_TOKENS` (`autoCompact.ts:65`), used verbatim as the
/// buffer category when autocompact is off (`:1141`).
pub const MANUAL_COMPACT_BUFFER_TOKENS: i64 = 3_000;

/// The `SYSTEM_PROMPT_DYNAMIC_BOUNDARY` marker (`src/constants/prompts.ts:114`)
/// that `countSystemTokens` filters out of the section list (`:287`).
pub const SYSTEM_PROMPT_DYNAMIC_BOUNDARY: &str = "__SYSTEM_PROMPT_DYNAMIC_BOUNDARY__";

/// `'Skills'` (`:1084`) — the row fed by `skillFrontmatterTokens`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SKILLS_CATEGORY_NAME: &str = "Skills";

/// `'Free space'` (`:1154`), the one category allowed to own 0 squares.
pub const FREE_SPACE_CATEGORY_NAME: &str = "Free space";

/// The names `SKILL_TOOL_NAME` can hold (`:36`), matched the way
/// `toolMatchesName` does at `:417` and `findToolByName` at `:518`.
pub const SKILL_TOOL_NAMES: [&str; 2] = ["Skill", "slash_command"];

// ===========================================================================
// Shared primitives
// ===========================================================================

/// UTF-16 code units — what `String.prototype.length` counts and what legacy
/// divides by `bytesPerToken`. Not code points: 3 emoji are 6 units (2 tokens)
/// where 6 code points would estimate 3. Same rule as `compact.rs:449`.
fn utf16_length(text: &str) -> i64 {
    text.encode_utf16().count() as i64
}

/// ECMAScript `Math.round`: `floor(x + 0.5)`, halves toward +Infinity.
fn js_round(value: f64) -> i64 {
    if value.is_nan() || value.is_infinite() {
        return 0;
    }
    (value + 0.5).floor() as i64
}

/// `roughTokenCountEstimation` (`src/services/tokenEstimation.ts:203`):
/// `Math.round(content.length / 4)`.
///
/// **Reuses** the already-ported [`crate::compact::rough_token_count`] rather
/// than copying it; `reuses_compact_rough_token_count` pins the reuse against
/// the embedded legacy vectors.
pub fn rough_tokens(content: &str) -> i64 {
    crate::compact::rough_token_count(content)
}

/// `roughTokenCountEstimation(content, bytesPerToken)` with an explicit ratio
/// (`tokenEstimation.ts:203`), as [`bytes_per_token_for_file_type`] drives it.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn rough_tokens_with_ratio(content: &str, bytes_per_token: i64) -> i64 {
    crate::compact::rough_token_count_estimation(content, bytes_per_token)
}

/// `bytesPerTokenForFileType` (`tokenEstimation.ts:215`): dense JSON costs ~2
/// chars/token (`json`/`jsonl`/`jsonc`), everything else 4.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn bytes_per_token_for_file_type(file_extension: &str) -> i64 {
    match file_extension {
        "json" | "jsonl" | "jsonc" => 2,
        _ => 4,
    }
}

/// The `jsonStringify` legacy feeds to `roughTokenCountEstimation`.
fn json_string(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "null".to_owned())
}

/// `Math.max(0, x - TOOL_TOKEN_COUNT_OVERHEAD)`, as performed at `:640` and
/// `:426`/`:477`.
fn subtract_overhead(count: i64) -> i64 {
    count.saturating_sub(TOOL_TOKEN_COUNT_OVERHEAD).max(0)
}

/// `[{ role: 'user', content }]` — the shape legacy counts a bare string in
/// (`:301`, `:343`, `:750`).
fn user_message(content: &str) -> Value {
    let mut m = serde_json::Map::new();
    m.insert("role".into(), Value::String("user".into()));
    m.insert("content".into(), Value::String(content.to_owned()));
    Value::Object(m)
}

// ===========================================================================
// Inputs
// ===========================================================================

/// The argument shape legacy's `countTokensWithFallback` (`:77`) accepts: a
/// message list plus a tool list. Both are opaque here — the injected counter
/// owns turning them into a request, because only the caller knows the model,
/// betas and provider the real endpoint needs.
#[derive(Clone, Debug, PartialEq)]
pub struct ApiCountRequest {
    /// Which counter wants the number, so a caller can route or log per
    /// category.
    pub purpose: ApiCountPurpose,
    /// `BetaToolUnion[]` — the request's `tools` array.
    pub tools: Vec<Value>,
    /// `BetaMessageParam[]` — the request's `messages` array. Empty is
    /// meaningful: the API layer substitutes a dummy `'foo'` message
    /// (`tokenEstimation.ts:177`), which is the counter's business.
    pub messages: Vec<Value>,
}

/// The five call sites whose totals legacy gets from the API.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApiCountPurpose {
    /// `countSystemTokens` `:301` — one call per named entry.
    SystemPromptSection,
    /// `countMemoryFileTokens` `:342` — one call per memory file.
    MemoryFile,
    /// `countToolDefinitionTokens` `:250` — the bulk tool-schema count used by
    /// the built-in, deferred-builtin, skill and MCP counters.
    ToolDefinitions,
    /// `countCustomAgentTokens` `:746` — one call per custom agent.
    CustomAgent,
    /// `approximateMessageTokens` `:900` — the whole conversation.
    Messages,
}

/// A tool as the breakdown needs it. Mirrors the `Tool` fields the spec reads:
/// `isMcp` (`:375`, `:628`), `alwaysLoad`
/// (`src/tools/ToolSearchTool/prompt.ts:65`), and the two schema shapes —
/// `inputSchema` for the built-in split (`:421`) and `inputJSONSchema` for the
/// MCP split (`:657`).
#[derive(Clone, Debug, PartialEq)]
pub struct BreakdownTool {
    pub name: String,
    pub is_mcp: bool,
    /// `tool.alwaysLoad === true` opts out of deferral even for MCP tools.
    pub always_load: bool,
    /// `tool.inputSchema`, the pre-serialization form `:421` stringifies.
    pub input_schema: Value,
    /// `tool.inputJSONSchema`. `None` falls back to `input_schema`.
    pub input_json_schema: Option<Value>,
    /// `await tool.prompt({...})` (`:652`), pre-resolved by the caller because
    /// resolving it reads permission and agent state.
    pub description: String,
}

impl BreakdownTool {
    pub fn new(name: &str, is_mcp: bool, description: &str, input_schema: Value) -> Self {
        Self {
            name: name.to_owned(),
            is_mcp,
            always_load: false,
            input_schema,
            input_json_schema: None,
            description: description.to_owned(),
        }
    }

    /// The schema the MCP estimate at `:657` stringifies (`?? {}` is the
    /// caller's `inputJSONSchema` being absent; an absent schema still costs
    /// `{}`).
    fn mcp_estimate_schema(&self) -> Value {
        self.input_json_schema
            .clone()
            .unwrap_or_else(|| self.input_schema.clone())
    }

    /// `toolToAPISchema`'s wire object: `name`, `description`, `input_schema`,
    /// plus `defer_loading` while tool search is deferring this class of tool.
    fn api_shape(&self, deferred: bool) -> Value {
        let mut m = serde_json::Map::new();
        m.insert("name".into(), Value::String(self.name.clone()));
        m.insert(
            "description".into(),
            Value::String(self.description.clone()),
        );
        m.insert("input_schema".into(), self.mcp_estimate_schema());
        if deferred {
            m.insert("defer_loading".into(), Value::Bool(true));
        }
        Value::Object(m)
    }
}

/// A memory file as `filterInjectedMemoryFiles(getMemoryFiles())` leaves it
/// (`:329`). `path`/`type` are copied into the detail rows; `content` is counted.
#[derive(Clone, Debug, PartialEq)]
pub struct BreakdownMemoryFile {
    pub path: String,
    pub file_type: String,
    pub content: String,
}

impl BreakdownMemoryFile {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(path: &str, file_type: &str, content: &str) -> Self {
        Self {
            path: path.to_owned(),
            file_type: file_type.to_owned(),
            content: content.to_owned(),
        }
    }
}

/// A custom agent as `countCustomAgentTokens` (`:732`) sees it. Only
/// non-`built-in` sources are counted (`:738`).
#[derive(Clone, Debug, PartialEq)]
pub struct BreakdownAgent {
    pub agent_type: String,
    /// `SettingSource | 'built-in' | 'plugin'`.
    pub source: String,
    /// `agent.whenToUse`, joined onto `agentType` for the count (`:750`).
    pub when_to_use: String,
}

/// The analyzer's agent row for one live definition.
///
/// Legacy's raw `Command.source` keys, not a debug spelling: the renderer's
/// Custom Agents table is `context-noninteractive.ts:249-271`'s switch, and
/// `countCustomAgentTokens` filters on the literal `"built-in"` (`:738`).
pub fn agent_breakdown_input(agent: &crate::agents::AgentDefinition) -> BreakdownAgent {
    BreakdownAgent {
        agent_type: agent.agent_type.clone(),
        source: match agent.source {
            crate::agents::AgentSource::BuiltIn => "built-in".to_owned(),
            crate::agents::AgentSource::Plugin => "plugin".to_owned(),
            crate::agents::AgentSource::User => "userSettings".to_owned(),
            crate::agents::AgentSource::Project => "projectSettings".to_owned(),
            crate::agents::AgentSource::Local => "localSettings".to_owned(),
            crate::agents::AgentSource::Flag => "flagSettings".to_owned(),
            crate::agents::AgentSource::Managed => "policySettings".to_owned(),
        },
        when_to_use: agent.when_to_use.clone(),
    }
}

/// [`BreakdownInputs::skills`] from discovered documents:
/// `(name, source label, description, whenToUse)` (`:994`).
///
/// The source label is legacy's render-time `getSourceDisplayName` form
/// (`User`, `Project`, `Managed`, `Plugin`, …), which
/// [`crate::skills::SkillSource::display_name`] implements. A skill whose
/// `disable-model-invocation` is set is not in `getSkillToolCommands`
/// (`src/tools/SkillTool/prompt.ts:202-207`), so it is not counted here either.
pub fn skill_breakdown_inputs(
    documents: Vec<crate::skills::SkillDocument>,
) -> Vec<(String, String, String, String)> {
    documents
        .into_iter()
        .filter(|skill| !skill.metadata.disable_model_invocation)
        .map(|skill| {
            (
                skill.metadata.user_facing_name().to_owned(),
                skill
                    .metadata
                    .source
                    .map(|source| source.display_name().to_owned())
                    .unwrap_or_default(),
                skill.metadata.description.clone(),
                skill.metadata.when_to_use.clone().unwrap_or_default(),
            )
        })
        .collect()
}

/// One section of the effective system prompt, plus the `getSystemContext()`
/// entries (`gitStatus` etc.) legacy appends to the same list (`:290`). `name`
/// is pre-decided: for prompt parts it is `extractSectionName` (port:
/// [`extract_section_name`]), for context entries it is the object key.
#[derive(Clone, Debug, PartialEq)]
pub struct SystemPromptPart {
    pub content: String,
    pub name: Option<String>,
    /// The global-cache boundary marker, dropped from the list (`:287`).
    pub is_boundary: bool,
}

impl SystemPromptPart {
    pub fn prompt(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            name: None,
            is_boundary: false,
        }
    }

    pub fn context(name: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            name: Some(name.into()),
            is_boundary: false,
        }
    }
}

/// A content block the local per-block breakdown can classify — the shapes
/// `processAssistantMessage` / `processUserMessage` / `processAttachment`
/// branch on.
#[derive(Clone, Debug, PartialEq)]
pub enum BreakdownBlock {
    /// `type: 'tool_use'` → `toolCallTokens`, keyed by `name` (`:791-797`).
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    /// `type: 'tool_result'` → `toolResultTokens`, keyed by the name the
    /// matching `id` resolved to, else `'unknown'` (`:823-831`).
    ToolResult {
        tool_use_id: Option<String>,
        content: Option<Value>,
    },
    /// Anything else: `text`, `image`, `thinking`, or an attachment envelope.
    Other(Value),
}

impl BreakdownBlock {
    /// `jsonStringify(block)` (`:788`, `:820`) — the whole block, not just its
    /// text; `msg.attachment` for an attachment (`:843`).
    pub fn serialized(&self) -> String {
        match self {
            Self::ToolUse { id, name, input } => {
                let mut m = serde_json::Map::new();
                m.insert("type".into(), Value::String("tool_use".into()));
                m.insert("id".into(), Value::String(id.clone()));
                m.insert("name".into(), Value::String(name.clone()));
                m.insert("input".into(), input.clone());
                json_string(&Value::Object(m))
            }
            Self::ToolResult {
                tool_use_id,
                content,
            } => {
                let mut m = serde_json::Map::new();
                m.insert("type".into(), Value::String("tool_result".into()));
                if let Some(id) = tool_use_id {
                    m.insert("tool_use_id".into(), Value::String(id.clone()));
                }
                if let Some(c) = content {
                    m.insert("content".into(), c.clone());
                }
                json_string(&Value::Object(m))
            }
            Self::Other(value) => json_string(value),
        }
    }

    fn tokens(&self) -> i64 {
        // `serialized()` above is the public, byte-shaped helper used by tests
        // and callers that need the JSON. The hot path only needs its length,
        // so serialize borrowed fields straight into a UTF-16 counter: this
        // avoids cloning every tool input/result and avoids materializing a
        // second copy of a potentially multi-megabyte result just to divide
        // its length by four.
        let units = match self {
            Self::ToolUse { id, name, input } => json_utf16_units(&ToolUseWire {
                kind: "tool_use",
                id,
                name,
                input,
            }),
            Self::ToolResult {
                tool_use_id,
                content,
            } => json_utf16_units(&ToolResultWire {
                kind: "tool_result",
                tool_use_id: tool_use_id.as_deref(),
                content: content.as_ref(),
            }),
            Self::Other(value) => json_utf16_units(value),
        };
        crate::compact::rough_token_count_utf16_units(units, 4)
    }

    /// `msg.attachment.type || 'unknown'` (`:846`).
    fn attachment_type(&self) -> Option<&str> {
        match self {
            Self::Other(value) => value
                .get("attachment")
                .and_then(|a| a.get("type"))
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty()),
            _ => None,
        }
    }
}

#[derive(serde::Serialize)]
struct ToolUseWire<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: &'a str,
    name: &'a str,
    input: &'a Value,
}

#[derive(serde::Serialize)]
struct ToolResultWire<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_use_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<&'a Value>,
}

#[derive(Default)]
struct Utf16CountingWriter {
    units: usize,
}

impl std::io::Write for Utf16CountingWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        // The serializer's bytes are UTF-8 (JSON escapes are ASCII). A UTF-16
        // code unit is emitted for every non-continuation byte, plus one more
        // for each four-byte (supplementary-plane) scalar.
        self.units = self.units.saturating_add(
            bytes
                .iter()
                .filter(|byte| **byte & 0b1100_0000 != 0b1000_0000)
                .map(|byte| usize::from(*byte & 0b1111_1000 == 0b1111_0000) + 1)
                .sum::<usize>(),
        );
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn json_utf16_units(value: &(impl serde::Serialize + ?Sized)) -> usize {
    let mut writer = Utf16CountingWriter::default();
    if serde_json::to_writer(&mut writer, value).is_err() {
        // Matches `json_string`'s fallback: an unrepresentable value serializes
        // as the four UTF-16 units of `null`.
        return 4;
    }
    writer.units
}

/// The legacy `msg.type` discriminator (`:889-896`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageRole {
    Assistant,
    User,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Attachment,
}

/// A message the local breakdown walks. `string_content` is the
/// `typeof content === 'string'` fast path at `:811`, which skips the block
/// loop entirely.
#[derive(Clone, Debug, PartialEq)]
pub struct BreakdownMessage {
    pub role: MessageRole,
    pub string_content: Option<String>,
    pub blocks: Vec<BreakdownBlock>,
}

impl BreakdownMessage {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn text(role: MessageRole, content: &str) -> Self {
        Self {
            role,
            string_content: Some(content.to_owned()),
            blocks: Vec::new(),
        }
    }

    pub fn blocks(role: MessageRole, blocks: Vec<BreakdownBlock>) -> Self {
        Self {
            role,
            string_content: None,
            blocks,
        }
    }
}

/// Map the live [`crate::api::RichMessage`] history to the analyzer's message
/// shape.
///
/// Legacy's `/context` receives the REPL's `Message[]` (`context.tsx:52`), which
/// is the same conversation the turn loop sends. Rust keeps it in
/// `registry.history` / `Session::rich_history`; this is the one conversion, so
/// the slash handler and the `context` subcommand cannot drift.
///
/// Dropped on purpose (each has no legacy block form): `Image` needs
/// `image_source()` (private to `providers.rs`), `Reasoning` is a shape the
/// Anthropic wire refuses (`providers.rs:302`), and `InstructionAttachment` is a
/// Rust-only persistence envelope. `ToolReferences` is rendered as the
/// `tool_reference` tool-result content legacy sends.
pub fn messages_from_rich(history: &[crate::api::RichMessage]) -> Vec<BreakdownMessage> {
    history
        .iter()
        .filter_map(|message| {
            let role = match message.role.as_str() {
                "assistant" => MessageRole::Assistant,
                "user" => MessageRole::User,
                // legacy's processMessage has no system branch (`:853-865`).
                _ => return None,
            };
            let blocks = message
                .content
                .iter()
                .filter_map(|block| match block {
                    crate::api::ContentBlock::ToolUse(call) => Some(BreakdownBlock::ToolUse {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        input: call.input.clone(),
                    }),
                    crate::api::ContentBlock::ToolResult(result) => {
                        // Mirror `ToolResult::anthropic_block`: when the result
                        // carries a structured `content_blocks` array (a
                        // `FileRead` image, an MCP array reply), that array IS
                        // the wire `content`; the `content` string is only a
                        // human-readable summary and may be empty. Feeding the
                        // summary to the count endpoint made a block-array tool
                        // result cost a handful of tokens instead of its real
                        // payload, which understated the Messages category and
                        // the panel total whenever no `last_usage` was
                        // available. The array is passed through verbatim so
                        // the local `jsonStringify` estimate and the API count
                        // both see what the model sees.
                        let content = match &result.content_blocks {
                            Some(blocks) => Some(Value::Array(blocks.clone())),
                            None => Some(Value::String(result.content.clone())),
                        };
                        Some(BreakdownBlock::ToolResult {
                            tool_use_id: Some(result.id.clone()),
                            content,
                        })
                    }
                    // The remaining blocks must reach the counter in ANTHROPIC
                    // wire shape, because `BreakdownBlock::Other` is serialized
                    // verbatim into the request and into the local
                    // `jsonStringify(block)` estimate. `serde_json::to_value`
                    // would emit the externally-tagged `{"Text": ...}` form, so
                    // the mapping is spelled out to match the port's canonical
                    // writer (`providers.rs:288-307`).
                    crate::api::ContentBlock::Text(text) => {
                        Some(BreakdownBlock::Other(serde_json::json!({
                            "type": "text",
                            "text": text
                        })))
                    }
                    crate::api::ContentBlock::ResponsesReasoning(item) => {
                        Some(BreakdownBlock::Other(serde_json::json!({
                            "type":"text", "text":item.summary_text()
                        })))
                    }
                    crate::api::ContentBlock::Thinking {
                        thinking,
                        signature,
                    } => Some(BreakdownBlock::Other(serde_json::json!({
                        "type": "thinking",
                        "thinking": thinking,
                        "signature": signature
                    }))),
                    crate::api::ContentBlock::RedactedThinking { data } => {
                        Some(BreakdownBlock::Other(serde_json::json!({
                            "type": "redacted_thinking",
                            "data": data
                        })))
                    }
                    crate::api::ContentBlock::ToolReferences { id, names } => {
                        Some(BreakdownBlock::Other(serde_json::json!({
                            "type": "tool_result",
                            "tool_use_id": id,
                            "content": names
                                .iter()
                                .map(|name| {
                                    serde_json::json!({"type": "tool_reference", "tool_name": name})
                                })
                                .collect::<Vec<_>>(),
                        })))
                    }
                    _ => None,
                })
                .collect();
            Some(BreakdownMessage::blocks(role, blocks))
        })
        .collect()
}

/// The `tool_use` names in a live history (`:444`, `:681`).
pub fn loaded_tool_names_from_rich(history: &[crate::api::RichMessage]) -> Vec<String> {
    let mut names: Vec<String> = history
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            crate::api::ContentBlock::ToolUse(call) => Some(call.name.clone()),
            _ => None,
        })
        .collect();
    names.sort();
    names.dedup();
    names
}

/// `getCurrentUsage(messages)` (`src/utils/tokens.ts:138-157`): the newest
/// assistant message's usage, read from the live turn's last reported usage.
///
/// Legacy returns null when no message carries usage; so does this. The two
/// cache buckets default to 0 like the `?? 0` at `:151-152`. OpenAI-shaped
/// providers spell the same buckets `prompt_tokens`/`completion_tokens`/
/// `cached_tokens`; the fallbacks match `attachments::token_count_from_usage`.
pub fn api_usage_from_usage(usage: &serde_json::Value) -> Option<ApiUsage> {
    let number = |name: &str| {
        usage.get(name).and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_u64().map(|v| i64::try_from(v).unwrap_or(i64::MAX)))
        })
    };
    let input_tokens = number("input_tokens").or_else(|| number("prompt_tokens"))?;
    Some(ApiUsage {
        input_tokens,
        output_tokens: number("output_tokens")
            .or_else(|| number("completion_tokens"))
            .unwrap_or(0),
        cache_creation_input_tokens: number("cache_creation_input_tokens").unwrap_or(0),
        cache_read_input_tokens: number("cache_read_input_tokens")
            .or_else(|| number("cached_tokens"))
            .unwrap_or(0),
    })
}

/// Everything `analyzeContextUsage` would otherwise read from the process. Each
/// field names the legacy expression that produces it.
///
/// `Clone` but not `Debug`: `api_count` is a `dyn Fn` trait object, so the
/// struct cannot derive `Debug` and a caller that wants to print the inputs has
/// to do it field by field.
#[derive(Clone)]
pub struct BreakdownInputs<'a> {
    /// `buildEffectiveSystemPrompt(...)` (`:939`) followed by
    /// `getSystemContext()` (`:279`) — the concatenation order at `:283-293`.
    pub system_prompt_parts: Vec<SystemPromptPart>,
    /// `filterInjectedMemoryFiles(await getMemoryFiles())` (`:329`).
    pub memory_files: Vec<BreakdownMemoryFile>,
    /// `tools` (`:922`), built-in and MCP together; split at `:375`/`:628`.
    pub tools: Vec<BreakdownTool>,
    /// `agentDefinitions.activeAgents` (`:738`).
    pub agents: Vec<BreakdownAgent>,
    /// `messages` after `microcompactMessages` (`:856`), pre-transformed by the
    /// caller. Drives the *local* breakdown only.
    pub messages: Vec<BreakdownMessage>,
    /// `getContextWindowForModel(runtimeModel, getSdkBetas())` (`:935`).
    pub context_window: i64,
    /// `isAutoCompactEnabled()` (`:1002`).
    pub auto_compact_enabled: bool,
    /// `getEffectiveContextWindowSize(model) - AUTOCOMPACT_BUFFER_TOKENS`
    /// (`:1004`), already resolved by the caller.
    pub auto_compact_threshold: Option<i64>,
    /// The `skipReservedBuffer` decision (`:1114-1127`), which reads the
    /// `REACTIVE_COMPACT` / `tengu_cobalt_raccoon` / `CONTEXT_COLLAPSE` gates.
    pub skip_reserved_buffer: bool,
    /// `isToolSearchEnabled(..., 'analyzeBuiltIn')` (`:388`).
    pub tool_search_defers_builtin: bool,
    /// `isToolSearchEnabled(..., 'analyzeMcp')` (`:672`).
    pub tool_search_defers_mcp: bool,
    /// `isDeferredTool(t)` per tool name (`:397`), answered by the caller
    /// because that predicate reads a feature flag and the ToolSearch name.
    pub deferred_builtin_tool_names: Vec<String>,
    /// Names seen in `tool_use` blocks (`:444`, `:681`) — the caller extracts
    /// them from the raw (pre-microcompact) message list.
    pub loaded_tool_names: Vec<String>,
    /// `getLimitedSkillToolCommands(getCwd())` rows: `(name, source label,
    /// description, whenToUse)`. `source label` is legacy's render-time
    /// `getSourceDisplayName` form (`User`, `Project`, `Managed`, `Plugin`, …),
    /// which [`crate::skills::SkillSource::display_name`] already implements.
    /// [`summarize_skills`] rolls these into `skillFrontmatterTokens` (`:994`),
    /// the single skills number — legacy has no second one.
    pub skills: Vec<(String, String, String, String)>,
    /// `getSkillToolInfo(getCwd())` tallies for the `slashCommands` block
    /// (`:529`, `:547-549`).
    ///
    /// Legacy's `analyzeContext.ts:535` `commandInfo: { totalCommands: 0,
    /// includedCommands: 0 }` is NOT a default argument — it is the early-return
    /// inside `countSlashCommandTokens` for a tool list holding no Skill tool
    /// (`:531-537`), and it is unreachable in effect: that same branch returns
    /// `slashCommandTokens: 0`, and `:1360` emits the whole `slashCommands` block
    /// only `slashCommandTokens > 0`, so a zeroed tally can never render. Where
    /// the guard passes, BOTH numbers come from `getSkillToolCommands(cwd).length`
    /// (`src/tools/SkillTool/prompt.ts:202-207`) — the same memoized array whose
    /// length feeds `totalSkills` (`analyzeContext.ts:600-601`), so legacy always
    /// has `totalCommands == includedCommands`. There is no cap and no
    /// total-vs-included split despite the `Limited` name. Produce these with
    /// [`command_info_from_skills`] rather than filling the field by hand.
    pub total_commands: i64,
    pub included_commands: i64,
    /// `process.env.USER_TYPE === 'ant'` (`:415`, `:1025`, `:1353`).
    pub user_type_ant: bool,
    /// `isEnvTruthy(process.env.CLAUDE_CODE_SIMPLE)` (`:325`).
    pub claude_code_simple: bool,
    /// `getCurrentUsage(originalMessages ?? messages)` (`:1163`).
    pub api_usage: Option<ApiUsage>,
    /// `getRuntimeMainLoopModel(...)` (`:930`), echoed into `ContextData.model`.
    pub model: String,
    /// `terminalWidth` (`:1179`); `None` is legacy's unset (falsy) case.
    pub terminal_width: Option<i64>,
    /// `SYSTEM_PROMPT_DYNAMIC_BOUNDARY`, overridable for tests.
    pub boundary_marker: &'a str,
    /// The injected API counter. `None` disables every API-backed total —
    /// exactly legacy's behaviour when both count paths return null.
    pub api_count: Option<&'a dyn Fn(&ApiCountRequest) -> Option<i64>>,
}

/// Test-fixture defaults only. Production callers must resolve
/// [`crate::compact::model_context_window`] for the live model; the 200k
/// baseline here must never become a front-end capacity when no model is
/// selected, which is why this implementation is compiled only for tests.
#[cfg(test)]
impl<'a> Default for BreakdownInputs<'a> {
    fn default() -> Self {
        Self {
            system_prompt_parts: Vec::new(),
            memory_files: Vec::new(),
            tools: Vec::new(),
            agents: Vec::new(),
            messages: Vec::new(),
            context_window: 200_000,
            auto_compact_enabled: true,
            auto_compact_threshold: Some(200_000 - AUTOCOMPACT_BUFFER_TOKENS),
            skip_reserved_buffer: false,
            tool_search_defers_builtin: false,
            tool_search_defers_mcp: false,
            deferred_builtin_tool_names: Vec::new(),
            loaded_tool_names: Vec::new(),
            skills: Vec::new(),
            total_commands: 0,
            included_commands: 0,
            user_type_ant: false,
            claude_code_simple: false,
            api_usage: None,
            model: String::new(),
            terminal_width: None,
            boundary_marker: SYSTEM_PROMPT_DYNAMIC_BOUNDARY,
            api_count: None,
        }
    }
}

/// The `apiUsage` shape (`:226`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ApiUsage {
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_creation_input_tokens: i64,
    pub cache_read_input_tokens: i64,
}

// ===========================================================================
// Outputs
// ===========================================================================

/// `ContextCategory` (`:111`). `color` stays a theme-key string — the palette
/// lives in the renderer, not here.
#[derive(Clone, Debug, PartialEq)]
pub struct ContextCategory {
    pub name: String,
    pub tokens: i64,
    pub color: String,
    /// `isDeferred` (`:115`): shown for visibility, excluded from usage
    /// (`:1100`) and from the grid (`:1193`).
    pub is_deferred: bool,
}

/// `MemoryFile` (`:128`).
#[derive(Clone, Debug, PartialEq)]
pub struct MemoryFileDetail {
    pub path: String,
    pub file_type: String,
    pub tokens: i64,
}

/// `McpTool` (`:134`).
#[derive(Clone, Debug, PartialEq)]
pub struct McpToolDetail {
    pub name: String,
    pub server_name: String,
    pub tokens: i64,
    pub is_loaded: bool,
}

/// `DeferredBuiltinTool` (`:141`).
#[derive(Clone, Debug, PartialEq)]
pub struct DeferredBuiltinDetail {
    pub name: String,
    pub tokens: i64,
    pub is_loaded: bool,
}

/// `SystemToolDetail` (`:147`) and `SystemPromptSectionDetail` (`:152`) share a
/// shape; legacy keeps them distinct, so this port does too.
#[derive(Clone, Debug, PartialEq)]
pub struct NamedTokens {
    pub name: String,
    pub tokens: i64,
}

/// `Agent` (`:157`).
#[derive(Clone, Debug, PartialEq)]
pub struct AgentDetail {
    pub agent_type: String,
    pub source: String,
    pub tokens: i64,
}

/// `SlashCommandInfo` (`:163`).
#[derive(Clone, Debug, PartialEq)]
pub struct SlashCommandInfo {
    pub total_commands: i64,
    pub included_commands: i64,
    pub tokens: i64,
}

/// One `skillFrontmatter` row (`:179`): the skill's identity, the scope that
/// owns it, and the frontmatter estimate. Legacy types `source` as
/// `SettingSource | 'plugin'` and maps it at the renderer
/// (`getSourceDisplayName`, `src/utils/settings/constants.ts:46-65`); this port
/// stores the already-rendered label — [`crate::skills::SkillSource::display_name`]
/// is that same mapping — because the table prints it verbatim.
#[derive(Clone, Debug, PartialEq)]
pub struct SkillFrontmatterRow {
    pub name: String,
    pub source: String,
    pub tokens: i64,
}

/// `SkillInfo` (`:179`).
#[derive(Clone, Debug, PartialEq)]
pub struct SkillInfo {
    pub total_skills: i64,
    pub included_skills: i64,
    pub tokens: i64,
    pub skill_frontmatter: Vec<SkillFrontmatterRow>,
}

/// The `messageBreakdown` block of `ContextData` (`:212`) plus the internal
/// `MessageBreakdown.totalTokens` (`:770`, filled from the API at `:914`).
#[derive(Clone, Debug, PartialEq, Default)]
pub struct MessageBreakdown {
    pub tool_call_tokens: i64,
    pub tool_result_tokens: i64,
    pub attachment_tokens: i64,
    pub assistant_message_tokens: i64,
    pub user_message_tokens: i64,
    /// Sorted by `call + result` descending (`:1323`).
    pub tool_calls_by_type: Vec<ToolTypeTokens>,
    /// Sorted by `tokens` descending (`:1331`).
    pub attachments_by_type: Vec<NamedTokens>,
    /// API-sourced; 0 with no injected counter, exactly like `?? 0` at `:914`.
    pub total_tokens_api: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolTypeTokens {
    pub name: String,
    pub call_tokens: i64,
    pub result_tokens: i64,
}

/// `GridSquare` (`:119`).
#[derive(Clone, Debug, PartialEq)]
pub struct GridSquare {
    pub color: String,
    pub is_filled: bool,
    pub category_name: String,
    pub tokens: i64,
    pub percentage: i64,
    pub square_fullness: f64,
}

/// `ContextData` (`:190`). The ant-only detail fields are `Option` for the same
/// reason legacy's are (`:1353-1358`).
#[derive(Clone, Debug, PartialEq)]
pub struct ContextData {
    pub categories: Vec<ContextCategory>,
    pub total_tokens: i64,
    pub max_tokens: i64,
    pub raw_max_tokens: i64,
    pub percentage: i64,
    pub grid_rows: Vec<Vec<GridSquare>>,
    pub model: String,
    pub memory_files: Vec<MemoryFileDetail>,
    pub mcp_tools: Vec<McpToolDetail>,
    pub deferred_builtin_tools: Option<Vec<DeferredBuiltinDetail>>,
    pub system_tools: Option<Vec<NamedTokens>>,
    pub system_prompt_sections: Option<Vec<NamedTokens>>,
    pub agents: Vec<AgentDetail>,
    pub slash_commands: Option<SlashCommandInfo>,
    pub skills: Option<SkillInfo>,
    pub auto_compact_threshold: Option<i64>,
    pub is_auto_compact_enabled: bool,
    pub message_breakdown: MessageBreakdown,
    pub api_usage: Option<ApiUsage>,
    /// `process.env.USER_TYPE === 'ant'` (`:1353`), echoed so the renderer can
    /// gate the Message Breakdown block. The two detail vectors above are
    /// already `Option`-gated by the same flag; the breakdown is not, because
    /// legacy computes it for every session and only *prints* it for ant
    /// (`context-noninteractive.ts:292`).
    pub user_type_ant: bool,
}

/// The per-category totals before they become a category list — the union of
/// legacy's seven counter shapes, so the assembly in [`build_categories`] reads
/// next to `:1008-1096`.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct CategoryTotals {
    pub system_prompt_tokens: i64,
    pub system_prompt_sections: Vec<NamedTokens>,
    pub claude_md_tokens: i64,
    pub memory_file_details: Vec<MemoryFileDetail>,
    pub built_in_tool_tokens: i64,
    pub deferred_builtin_tokens: i64,
    pub deferred_builtin_details: Vec<DeferredBuiltinDetail>,
    pub system_tool_details: Vec<NamedTokens>,
    pub mcp_tool_tokens: i64,
    pub mcp_tool_details: Vec<McpToolDetail>,
    pub deferred_mcp_tool_tokens: i64,
    pub agent_tokens: i64,
    pub agent_details: Vec<AgentDetail>,
    pub slash_command_tokens: i64,
    pub message_tokens: i64,
    /// `skillFrontmatterTokens` (`:994`), which `:1021` subtracts from
    /// `builtInToolTokens` and `:1082` gates the Skills row on.
    pub skill_frontmatter_tokens: i64,
}

// ===========================================================================
// extractSectionName (:261)
// ===========================================================================

/// `extractSectionName` (`:261`): the first `#`-heading in the section, else a
/// truncated preview of the first non-empty line.
///
/// The regex is `/^#+\s+(.+)$/m` — per line, so `\s+` cannot cross a line
/// break, and `#nospace` falls through to the preview. The 40-character cut
/// counts UTF-16 units (JS `length`/`slice`) and appends `'…'`.
pub fn extract_section_name(content: &str) -> String {
    for line in content.split('\n') {
        let hashes = line.len() - line.trim_start_matches('#').len();
        if hashes == 0 {
            continue;
        }
        let after = &line[hashes..];
        let ws = after.len() - after.trim_start_matches([' ', '\t']).len();
        if ws == 0 {
            continue;
        }
        // (.+) is greedy to end of line and `$` does not consume the trailing
        // spaces, so they stay in the name; JS only trims to *test* non-empty
        // (`content.split('\n').find(l => l.trim().length > 0)` is the preview
        // path, and the heading branch returns the raw capture).
        if !after[ws..].is_empty() {
            return after[ws..].to_owned();
        }
    }
    let first_line = content
        .split('\n')
        .find(|l| !l.trim().is_empty())
        .unwrap_or("");
    if utf16_length(first_line) > 40 {
        let cut: Vec<u16> = first_line.encode_utf16().take(40).collect();
        format!("{}…", String::from_utf16_lossy(&cut))
    } else {
        first_line.to_owned()
    }
}

// ===========================================================================
// The local proportional split (:643-665, :419-434)
// ===========================================================================

/// The arithmetic both breakdowns share: spread `subtract_overhead(bulk)` over
/// `estimates` proportionally, each `Math.round`-ed, with legacy's `|| 1` guard
/// on a zero estimate total (`:662`, `:423`).
fn distribute(bulk: i64, estimates: &[i64]) -> Vec<i64> {
    let total = estimates
        .iter()
        .fold(0i64, |total, estimate| total.saturating_add(*estimate))
        .max(1);
    let distributable = subtract_overhead(bulk);
    estimates
        .iter()
        .map(|e| js_round(*e as f64 / total as f64 * distributable as f64))
        .collect()
}

/// The MCP estimate string of `:649-658`:
/// `jsonStringify({name, description, input_schema: t.inputJSONSchema ?? {}})`.
/// Name *and* description are included precisely because MCP tools share one
/// base Zod `inputSchema` — `mcp_empty_desc_shared_schema` in the vectors is the
/// case where only the name separates two tools.
fn mcp_estimate_string(tool: &BreakdownTool) -> String {
    let mut m = serde_json::Map::new();
    m.insert("name".into(), Value::String(tool.name.clone()));
    m.insert(
        "description".into(),
        Value::String(tool.description.clone()),
    );
    m.insert("input_schema".into(), tool.mcp_estimate_schema());
    json_string(&Value::Object(m))
}

// ===========================================================================
// Per-category counters
// ===========================================================================

/// `countSystemTokens` (`:272`).
///
/// Named entries are the non-empty, non-boundary prompt parts (named by
/// [`extract_section_name`]) followed by the non-empty system-context entries
/// (named by their key) — `:283-293`. One API call per entry (`:299-303`); with
/// no counter every entry counts 0, which is what legacy's `|| 0` at `:308`
/// yields when both network paths return null, so the whole category then
/// vanishes at the `> 0` gate (`:1011`).
pub fn count_system_tokens(
    parts: &[SystemPromptPart],
    boundary_marker: &str,
    api_count: Option<&dyn Fn(&ApiCountRequest) -> Option<i64>>,
) -> (i64, Vec<NamedTokens>) {
    let mut sections = Vec::with_capacity(parts.len());
    let mut total = 0i64;
    for part in parts
        .iter()
        .filter(|p| !p.content.is_empty() && !(p.is_boundary || p.content == boundary_marker))
    {
        let name = part
            .name
            .clone()
            .unwrap_or_else(|| extract_section_name(&part.content));
        let tokens = api_count
            .and_then(|f| {
                f(&ApiCountRequest {
                    purpose: ApiCountPurpose::SystemPromptSection,
                    tools: Vec::new(),
                    messages: vec![user_message(&part.content)],
                })
            })
            .unwrap_or(0);
        total = total.saturating_add(tokens);
        sections.push(NamedTokens { name, tokens });
    }
    (total, sections)
}

/// `countMemoryFileTokens` (`:320`). `claude_code_simple` short-circuits to
/// empty (`:325`) because CLAUDE.md loading is disabled in that mode; one API
/// call per file (`:340-349`) summed into `claudeMdTokens` (`:352`).
pub fn count_memory_file_tokens(
    files: &[BreakdownMemoryFile],
    claude_code_simple: bool,
    api_count: Option<&dyn Fn(&ApiCountRequest) -> Option<i64>>,
) -> (i64, Vec<MemoryFileDetail>) {
    if claude_code_simple {
        return (0, Vec::new());
    }
    if files.is_empty() {
        return (0, Vec::new());
    }
    let mut total = 0i64;
    let details = files
        .iter()
        .map(|file| {
            let tokens = api_count
                .and_then(|f| {
                    f(&ApiCountRequest {
                        purpose: ApiCountPurpose::MemoryFile,
                        tools: Vec::new(),
                        messages: vec![user_message(&file.content)],
                    })
                })
                .unwrap_or(0);
            total = total.saturating_add(tokens);
            MemoryFileDetail {
                path: file.path.clone(),
                file_type: file.file_type.clone(),
                tokens,
            }
        })
        .collect();
    (total, details)
}

/// The slice of [`CategoryTotals`] that `countBuiltInToolTokens` fills.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct BuiltinToolCounts {
    pub built_in_tool_tokens: i64,
    pub deferred_builtin_tokens: i64,
    pub deferred_builtin_details: Vec<DeferredBuiltinDetail>,
    pub system_tool_details: Vec<NamedTokens>,
}

/// `countBuiltInToolTokens` (`:363`).
///
/// Splits the non-MCP tools into always-loaded and deferred (`:397-398`),
/// bulk-counts each group, then either folds the deferred group back into the
/// total (tool search off, `:492-505`) or counts it per tool, subtracts the
/// overhead from each (`:477`), and keeps only the already-loaded ones in the
/// total (`:508-514`). `systemToolDetails` exists only for
/// `USER_TYPE === 'ant'` (`:415`) and excludes the Skill tool (`:417`).
pub fn count_builtin_tool_tokens(
    tools: &[BreakdownTool],
    deferred_names: &[String],
    tool_search_defers: bool,
    loaded_tool_names: &[String],
    user_type_ant: bool,
    api_count: Option<&dyn Fn(&ApiCountRequest) -> Option<i64>>,
) -> BuiltinToolCounts {
    let built_in: Vec<&BreakdownTool> = tools.iter().filter(|t| !t.is_mcp).collect();
    if built_in.is_empty() {
        return BuiltinToolCounts::default();
    }

    // isDeferredTool (ToolSearchTool/prompt.ts:62): an alwaysLoad tool is never
    // deferred, so intersect the caller's set with !always_load.
    let deferred_names: HashSet<&str> = deferred_names.iter().map(String::as_str).collect();
    let defers = |t: &BreakdownTool| !t.always_load && deferred_names.contains(t.name.as_str());
    let always_loaded: Vec<&BreakdownTool> =
        built_in.iter().copied().filter(|t| !defers(t)).collect();
    let deferred: Vec<&BreakdownTool> = built_in.iter().copied().filter(|t| defers(t)).collect();

    let always_loaded_tokens = if always_loaded.is_empty() {
        0
    } else {
        count_tool_definition_tokens(&always_loaded, tool_search_defers, api_count)
    };

    // :419-434 — ant-only proportional split of the always-loaded bulk count.
    let system_tool_details = if !user_type_ant {
        Vec::new()
    } else {
        let rows: Vec<&BreakdownTool> = always_loaded
            .iter()
            .copied()
            .filter(|t| !SKILL_TOOL_NAMES.contains(&t.name.as_str()))
            .collect();
        if rows.is_empty() {
            Vec::new()
        } else {
            let estimates: Vec<i64> = rows
                .iter()
                .map(|t| rough_tokens(&json_string(&t.input_schema)))
                .collect();
            let total = estimates
                .iter()
                .fold(0i64, |total, estimate| total.saturating_add(*estimate))
                .max(1);
            let distributable = subtract_overhead(always_loaded_tokens);
            let mut details: Vec<NamedTokens> = rows
                .iter()
                .zip(&estimates)
                .map(|(t, e)| NamedTokens {
                    name: t.name.clone(),
                    tokens: js_round(*e as f64 / total as f64 * distributable as f64),
                })
                .collect();
            details.sort_by(|a, b| b.tokens.cmp(&a.tokens)); // :433
            details
        }
    };

    if deferred.is_empty() {
        return BuiltinToolCounts {
            built_in_tool_tokens: always_loaded_tokens,
            system_tool_details,
            ..Default::default()
        };
    }

    if !tool_search_defers {
        // :492-505 — tool search off: the deferred set is counted as ordinary
        // tools, so nothing is deferred and everything lands in the total.
        let deferred_tokens =
            count_tool_definition_tokens(&deferred, tool_search_defers, api_count);
        return BuiltinToolCounts {
            built_in_tool_tokens: always_loaded_tokens.saturating_add(deferred_tokens),
            system_tool_details,
            ..Default::default()
        };
    }

    // :442-491 — per-tool counts, overhead removed, only loaded ones kept.
    let loaded_tool_names: HashSet<&str> = loaded_tool_names.iter().map(String::as_str).collect();
    let mut details = Vec::new();
    let mut loaded_total = 0i64;
    let mut all_total = 0i64;
    for tool in deferred {
        let raw = count_tool_definition_tokens(&[tool], true, api_count);
        let tokens = subtract_overhead(raw);
        let is_loaded = loaded_tool_names.contains(tool.name.as_str());
        all_total = all_total.saturating_add(tokens);
        if is_loaded {
            loaded_total = loaded_total.saturating_add(tokens);
        }
        details.push(DeferredBuiltinDetail {
            name: tool.name.clone(),
            tokens,
            is_loaded,
        });
    }

    BuiltinToolCounts {
        built_in_tool_tokens: always_loaded_tokens.saturating_add(loaded_total),
        deferred_builtin_details: details,
        deferred_builtin_tokens: all_total.saturating_sub(loaded_total), // :512
        system_tool_details,
    }
}

/// `countToolDefinitionTokens` (`:234`): one bulk count for a tool list,
/// `result ?? 0` (`:257`) — so a missing counter is 0 exactly as legacy's null
/// becomes 0.
pub fn count_tool_definition_tokens(
    tools: &[&BreakdownTool],
    defer_loading: bool,
    api_count: Option<&dyn Fn(&ApiCountRequest) -> Option<i64>>,
) -> i64 {
    let shapes: Vec<Value> = tools.iter().map(|t| t.api_shape(defer_loading)).collect();
    api_count
        .and_then(|f| {
            f(&ApiCountRequest {
                purpose: ApiCountPurpose::ToolDefinitions,
                tools: shapes,
                // legacy sends `messages: []` (`:250`); the dummy-message
                // substitution lives in the API layer (tokenEstimation.ts:177).
                messages: Vec::new(),
            })
        })
        .unwrap_or(0)
}

/// `countMcpToolTokens` (`:616`).
///
/// Bulk-counts the MCP tools, subtracts the overhead once (`:638`), then
/// distributes locally (`:643-665`). `isLoaded` is `used-in-messages ||
/// !isDeferredTool(tool)` (`:707`); `serverName` is `name.split('__')[1] ||
/// 'unknown'` (`:705`). When tool search defers MCP, only the loaded tools count
/// toward the category (`:724`) and the rest become the deferred display row.
pub fn count_mcp_tool_tokens(
    tools: &[BreakdownTool],
    tool_search_defers: bool,
    loaded_tool_names: &[String],
    is_deferred_tool: &dyn Fn(&BreakdownTool) -> bool,
    api_count: Option<&dyn Fn(&ApiCountRequest) -> Option<i64>>,
) -> (i64, Vec<McpToolDetail>, i64) {
    let mcp_tools: Vec<&BreakdownTool> = tools.iter().filter(|t| t.is_mcp).collect();
    let loaded_tool_names: HashSet<&str> = loaded_tool_names.iter().map(String::as_str).collect();
    let total_raw = count_tool_definition_tokens(&mcp_tools, tool_search_defers, api_count);
    let total_tokens = subtract_overhead(total_raw);

    let estimates: Vec<i64> = mcp_tools
        .iter()
        .map(|t| rough_tokens(&mcp_estimate_string(t)))
        .collect();
    let per_tool = distribute(total_raw, &estimates);

    let mut details = Vec::new();
    for (i, tool) in mcp_tools.iter().enumerate() {
        let is_loaded = loaded_tool_names.contains(tool.name.as_str()) || !is_deferred_tool(tool);
        details.push(McpToolDetail {
            name: tool.name.clone(),
            server_name: tool
                .name
                .split("__")
                .nth(1)
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown")
                .to_owned(),
            tokens: per_tool.get(i).copied().unwrap_or(0),
            is_loaded,
        });
    }

    let mut loaded_tokens = 0i64;
    let mut deferred_tokens = 0i64;
    for detail in &details {
        if detail.is_loaded {
            loaded_tokens = loaded_tokens.saturating_add(detail.tokens);
        } else if tool_search_defers {
            deferred_tokens = deferred_tokens.saturating_add(detail.tokens);
        }
    }

    (
        if tool_search_defers {
            loaded_tokens
        } else {
            total_tokens
        },
        details,
        deferred_tokens,
    )
}

/// `countCustomAgentTokens` (`:732`). Content counted is
/// `[agentType, whenToUse].join(' ')` (`:750`); `built-in` sources are filtered
/// out before counting (`:738`).
pub fn count_custom_agents(
    agents: &[BreakdownAgent],
    api_count: Option<&dyn Fn(&ApiCountRequest) -> Option<i64>>,
) -> (i64, Vec<AgentDetail>) {
    let custom: Vec<&BreakdownAgent> = agents.iter().filter(|a| a.source != "built-in").collect();
    let mut total = 0i64;
    let details = custom
        .iter()
        .map(|a| {
            let tokens = api_count
                .and_then(|f| {
                    let content = format!("{} {}", a.agent_type, a.when_to_use);
                    f(&ApiCountRequest {
                        purpose: ApiCountPurpose::CustomAgent,
                        tools: Vec::new(),
                        messages: vec![user_message(&content)],
                    })
                })
                .unwrap_or(0);
            total = total.saturating_add(tokens);
            AgentDetail {
                agent_type: a.agent_type.clone(),
                source: a.source.clone(),
                tokens,
            }
        })
        .collect();
    (total, details)
}

/// `countSlashCommandTokens` (`:521`). Legacy counts the whole Skill/SlashCommand
/// tool schema; with no such tool the count is 0 and no `slashCommands` block is
/// emitted (`:1360`). The command tallies come from `getSkillToolInfo(getCwd())`
/// and so are inputs.
pub fn count_slash_command_tokens(
    skill_tool: Option<&BreakdownTool>,
    total_commands: i64,
    included_commands: i64,
    tool_search_defers: bool,
    api_count: Option<&dyn Fn(&ApiCountRequest) -> Option<i64>>,
) -> (i64, Option<SlashCommandInfo>) {
    let Some(tool) = skill_tool else {
        return (0, None);
    };
    let refs = [tool];
    let tokens = count_tool_definition_tokens(&refs, tool_search_defers, api_count);
    let info = SlashCommandInfo {
        total_commands,
        included_commands,
        tokens,
    };
    (tokens, (tokens > 0).then_some(info))
}

/// `estimateSkillFrontmatterTokens` (`src/skills/loadSkillsDir.ts:100`):
/// `[name, description, whenToUse].filter(Boolean).join(' ')` then the rough
/// estimate. `filter(Boolean)` drops the empty ones, so the *number of join
/// separators* depends on which fields are set — the vectors include the
/// name-only and all-empty cases to pin that.
pub fn estimate_skill_frontmatter_tokens(name: &str, description: &str, when_to_use: &str) -> i64 {
    let joined = [name, description, when_to_use]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    rough_tokens(&joined)
}

/// The `:994` roll-up plus the `:1368` `skills` block. `skillTokens` (the tool
/// schema count) is deliberately dropped: the comment at `:577-580` says it must
/// not be added to categories, and `:992-996` re-derives the number from the
/// per-skill estimates instead.
///
/// The tuple's `source` is carried into the row unchanged: callers pass the
/// legacy display label ([`crate::skills::SkillSource::display_name`], the port
/// of `getSourceDisplayName`), because legacy's own `skillFrontmatter.source`
/// is only ever consumed through that mapping (`context-noninteractive.ts:286`).
pub fn summarize_skills(skills: &[(String, String, String, String)]) -> (i64, Option<SkillInfo>) {
    let frontmatter: Vec<SkillFrontmatterRow> = skills
        .iter()
        .map(
            |(name, source, description, when_to_use)| SkillFrontmatterRow {
                name: name.clone(),
                source: source.clone(),
                tokens: estimate_skill_frontmatter_tokens(name, description, when_to_use),
            },
        )
        .collect();
    let tokens = frontmatter
        .iter()
        .fold(0i64, |total, skill| total.saturating_add(skill.tokens));
    let info = (tokens > 0).then(|| SkillInfo {
        total_skills: skills.len() as i64,
        included_skills: skills.len() as i64, // :600-601: both are skills.length
        tokens,
        skill_frontmatter: frontmatter,
    });
    (tokens, info)
}

/// `getSkillToolInfo(cwd)` (`src/tools/SkillTool/prompt.ts:198-208`) expressed
/// over rows the caller already enumerated for [`summarize_skills`].
///
/// Legacy's two call sites resolve to ONE array: `getSkillToolInfo` returns
/// `getSkillToolCommands(cwd).length` for both fields (`:202-207`), and
/// `getLimitedSkillToolCommands` is `return getSkillToolCommands(cwd)` with no
/// filtering at all (`:213-215`) — its own comment says "All commands are always
/// included (descriptions may be truncated to fit budget)" (`:210-212`). The
/// budget truncation lives in `formatCommandsWithinBudget` (`:70`), which shortens
/// description *text* and never drops an entry, so it cannot split total from
/// included. `analyzeContext.ts:600-601` confirms it from the other side:
/// `totalSkills: skills.length, includedSkills: skills.length`.
///
/// So `totalCommands == includedCommands == len`, always. The name "limited" and
/// the two-field shape are legacy's, not a behaviour.
///
/// Deliberately NOT a limit implementation: inventing a cap or a
/// total-vs-included split here would diverge from the spec being ported.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn command_info_from_skills(skills: &[(String, String, String, String)]) -> (i64, i64) {
    let len = skills.len() as i64;
    (len, len)
}

// ===========================================================================
// approximateMessageTokens — the local half (:770-916)
// ===========================================================================

/// The purely-local part of `approximateMessageTokens` (`:853`): the per-block
/// detail accumulated by `processAssistantMessage` (`:782`),
/// `processUserMessage` (`:805`) and `processAttachment` (`:839`). Legacy's
/// `totalTokens` for the same struct comes from the API (`:900`) and is filled
/// by [`analyze_context`].
///
/// A first pass maps `tool_use.id → name` (`:872-886`) so a `tool_result` is
/// attributed to the tool that produced it; an unmatched id yields `'unknown'`
/// (`:827`).
pub fn approximate_message_breakdown(messages: &[BreakdownMessage]) -> MessageBreakdown {
    // Legacy builds `Map<toolUseId, toolName>` first, then reads it once per
    // result. A `Vec` scan here was O(tool_uses * tool_results); the index map
    // keeps the same `Map.set` overwrite semantics in O(1) per block.
    let mut id_to_name: HashMap<String, String> = HashMap::new();
    for msg in messages {
        if msg.role != MessageRole::Assistant {
            continue;
        }
        for block in &msg.blocks {
            if let BreakdownBlock::ToolUse { id, name, .. } = block {
                // :877-881 ('name' in block ? block.name : undefined) || 'unknown'
                let key = if name.is_empty() { "unknown" } else { name };
                if !id.is_empty() {
                    id_to_name.insert(id.clone(), key.to_owned());
                }
            }
        }
    }

    let mut out = MessageBreakdown::default();
    let mut calls: Vec<(String, i64)> = Vec::new();
    let mut call_index: HashMap<String, usize> = HashMap::new();
    let mut results: Vec<(String, i64)> = Vec::new();
    let mut result_index: HashMap<String, usize> = HashMap::new();
    let mut attachments: Vec<(String, i64)> = Vec::new();
    let mut attachment_index: HashMap<String, usize> = HashMap::new();

    for msg in messages {
        match msg.role {
            MessageRole::Assistant => {
                for block in &msg.blocks {
                    let tokens = block.tokens();
                    match block {
                        BreakdownBlock::ToolUse { name, .. } => {
                            out.tool_call_tokens = out.tool_call_tokens.saturating_add(tokens);
                            let key = if name.is_empty() { "unknown" } else { name };
                            bump_indexed(&mut calls, &mut call_index, key, tokens);
                        }
                        // :798 else-branch: text and everything non-tool_use
                        _ => {
                            out.assistant_message_tokens =
                                out.assistant_message_tokens.saturating_add(tokens);
                        }
                    }
                }
            }
            MessageRole::User => {
                if let Some(text) = &msg.string_content {
                    // :811-816 string content, no block loop
                    out.user_message_tokens =
                        out.user_message_tokens.saturating_add(rough_tokens(text));
                    continue;
                }
                for block in &msg.blocks {
                    let tokens = block.tokens();
                    match block {
                        BreakdownBlock::ToolResult { tool_use_id, .. } => {
                            out.tool_result_tokens = out.tool_result_tokens.saturating_add(tokens);
                            let name = tool_use_id
                                .as_deref()
                                .and_then(|id| id_to_name.get(id).map(String::as_str))
                                .unwrap_or("unknown");
                            bump_indexed(&mut results, &mut result_index, name, tokens);
                        }
                        _ => {
                            out.user_message_tokens =
                                out.user_message_tokens.saturating_add(tokens);
                        }
                    }
                }
            }
            MessageRole::Attachment => {
                for block in &msg.blocks {
                    let tokens = block.tokens();
                    out.attachment_tokens = out.attachment_tokens.saturating_add(tokens);
                    let kind = block.attachment_type().unwrap_or("unknown");
                    bump_indexed(&mut attachments, &mut attachment_index, kind, tokens);
                }
            }
        }
    }

    // :1299-1314 merge the two tool maps by name; a name with only results keeps
    // callTokens 0 and vice versa.
    let mut merged: Vec<ToolTypeTokens> = Vec::new();
    let mut merged_index: HashMap<String, usize> = HashMap::new();
    for (name, call) in &calls {
        match merged_index.get(name) {
            Some(&index) => merged[index].call_tokens = *call,
            None => {
                merged_index.insert(name.clone(), merged.len());
                merged.push(ToolTypeTokens {
                    name: name.clone(),
                    call_tokens: *call,
                    result_tokens: 0,
                });
            }
        }
    }
    for (name, result) in &results {
        match merged_index.get(name) {
            Some(&index) => merged[index].result_tokens = *result,
            None => {
                merged_index.insert(name.clone(), merged.len());
                merged.push(ToolTypeTokens {
                    name: name.clone(),
                    call_tokens: 0,
                    result_tokens: *result,
                });
            }
        }
    }
    // :1323 sort by (call + result) descending; sort_by is stable, as V8's sort
    // is for the array forms legacy builds.
    merged.sort_by(|a, b| {
        b.call_tokens
            .saturating_add(b.result_tokens)
            .cmp(&a.call_tokens.saturating_add(a.result_tokens))
    });
    out.tool_calls_by_type = merged;

    attachments.sort_by(|a, b| b.1.cmp(&a.1)); // :1331
    out.attachments_by_type = attachments
        .into_iter()
        .map(|(name, tokens)| NamedTokens { name, tokens })
        .collect();
    out
}

fn bump_indexed(
    map: &mut Vec<(String, i64)>,
    index: &mut HashMap<String, usize>,
    key: &str,
    tokens: i64,
) {
    match index.get(key) {
        Some(&position) => map[position].1 = map[position].1.saturating_add(tokens),
        None => {
            index.insert(key.to_owned(), map.len());
            map.push((key.to_owned(), tokens));
        }
    }
}

/// `normalizeMessagesForAPI(...).map(...)` (`:901-911`): assistant messages are
/// reduced to `{role, content}` because the count endpoint errors on `id`, and
/// user messages pass `{role, content}` through.
fn api_message_shapes(messages: &[BreakdownMessage]) -> Vec<Value> {
    messages
        .iter()
        .map(|msg| {
            let role = match msg.role {
                MessageRole::Assistant => "assistant",
                MessageRole::User | MessageRole::Attachment => "user",
            };
            let content = match &msg.string_content {
                Some(text) => Value::String(text.clone()),
                None => Value::Array(
                    msg.blocks
                        .iter()
                        .map(|b| match b {
                            BreakdownBlock::ToolUse { id, name, input } => {
                                let mut m = serde_json::Map::new();
                                m.insert("type".into(), Value::String("tool_use".into()));
                                m.insert("id".into(), Value::String(id.clone()));
                                m.insert("name".into(), Value::String(name.clone()));
                                m.insert("input".into(), input.clone());
                                Value::Object(m)
                            }
                            BreakdownBlock::ToolResult {
                                tool_use_id,
                                content,
                            } => {
                                let mut m = serde_json::Map::new();
                                m.insert("type".into(), Value::String("tool_result".into()));
                                if let Some(i) = tool_use_id {
                                    m.insert("tool_use_id".into(), Value::String(i.clone()));
                                }
                                if let Some(c) = content {
                                    m.insert("content".into(), c.clone());
                                }
                                Value::Object(m)
                            }
                            BreakdownBlock::Other(v) => v.clone(),
                        })
                        .collect(),
                ),
            };
            let mut outer = serde_json::Map::new();
            outer.insert("role".into(), Value::String(role.to_owned()));
            outer.insert("content".into(), content);
            Value::Object(outer)
        })
        .collect()
}

// ===========================================================================
// Assembly (:1008-1295)
// ===========================================================================

/// `:1008-1096` — the category list, in emission order.
///
/// Order matters to the renderer and to the grid: System prompt, System tools,
/// MCP tools, MCP (deferred), System tools (deferred), Custom agents, Memory
/// files, Skills, Messages. Every entry is gated on `> 0`, so a category whose
/// API count came back null disappears instead of showing zero.
///
/// `System tools` is `builtInToolTokens - skillFrontmatterTokens` (`:1021`),
/// unclamped: when the skills estimate exceeds the tool count the difference is
/// negative and the same `> 0` gate drops the row. That single subtraction is
/// the only place legacy couples two categories, and both rows read the same
/// `skillFrontmatterTokens` — there is no name lookup.
pub fn build_categories(totals: &CategoryTotals, user_type_ant: bool) -> Vec<ContextCategory> {
    let mut cats: Vec<ContextCategory> = Vec::new();
    let mut push = |name: &str, tokens: i64, color: &str, is_deferred: bool| {
        if tokens > 0 {
            cats.push(ContextCategory {
                name: name.to_owned(),
                tokens,
                color: color.to_owned(),
                is_deferred,
            });
        }
    };

    // :1011 fixed overhead first
    push(
        "System prompt",
        totals.system_prompt_tokens,
        "promptBorder",
        false,
    );
    // :1021 built-in tools minus the Skills row
    push(
        if user_type_ant {
            "[ANT-ONLY] System tools"
        } else {
            "System tools"
        },
        totals
            .built_in_tool_tokens
            .saturating_sub(totals.skill_frontmatter_tokens),
        "inactive",
        false,
    );
    // :1034
    push(
        "MCP tools",
        totals.mcp_tool_tokens,
        "cyan_FOR_SUBAGENTS_ONLY",
        false,
    );
    // :1044 visible, but excluded from usage
    push(
        "MCP tools (deferred)",
        totals.deferred_mcp_tool_tokens,
        "inactive",
        true,
    );
    // :1054
    push(
        "System tools (deferred)",
        totals.deferred_builtin_tokens,
        "inactive",
        true,
    );
    // :1064
    push("Custom agents", totals.agent_tokens, "permission", false);
    // :1073
    push("Memory files", totals.claude_md_tokens, "claude", false);
    // :1082
    push("Skills", totals.skill_frontmatter_tokens, "warning", false);
    // :1090
    push(
        "Messages",
        totals.message_tokens,
        "purple_FOR_SUBAGENTS_ONLY",
        false,
    );
    cats
}

/// `:1100` — legacy's `actualUsage`: the sum of the rows that really occupy the
/// context window.
///
/// Legacy computes it over the list *before* the buffer row and Free space are
/// pushed (`:1100` vs `:1134`/`:1152`), so recomputing it from a finished list
/// has to drop three things: deferred rows (`isDeferred`, `:1101`), Free space,
/// and either buffer row. All four exclusions are load-bearing — without the
/// buffer one this returns `usage + 33000` and silently disagrees with
/// `ContextData::total_tokens`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn actual_usage(categories: &[ContextCategory]) -> i64 {
    categories
        .iter()
        .filter(|c| {
            !c.is_deferred
                && c.name != FREE_SPACE_CATEGORY_NAME
                && c.name != RESERVED_CATEGORY_NAME
                && c.name != MANUAL_COMPACT_BUFFER_NAME
        })
        .fold(0i64, |total, category| {
            total.saturating_add(category.tokens)
        })
}

/// The whole of `analyzeContextUsage` (`:918`) minus its I/O, which the inputs
/// already carry.
pub fn analyze_context(inputs: &BreakdownInputs<'_>) -> ContextData {
    let counter = inputs.api_count;

    let (system_prompt_tokens, system_prompt_sections) =
        count_system_tokens(&inputs.system_prompt_parts, inputs.boundary_marker, counter);
    let (claude_md_tokens, memory_file_details) =
        count_memory_file_tokens(&inputs.memory_files, inputs.claude_code_simple, counter);
    let builtin = count_builtin_tool_tokens(
        &inputs.tools,
        &inputs.deferred_builtin_tool_names,
        inputs.tool_search_defers_builtin,
        &inputs.loaded_tool_names,
        inputs.user_type_ant,
        counter,
    );
    let (mcp_tool_tokens, mcp_tool_details, deferred_mcp_tool_tokens) = count_mcp_tool_tokens(
        &inputs.tools,
        inputs.tool_search_defers_mcp,
        &inputs.loaded_tool_names,
        &|t: &BreakdownTool| t.is_mcp && !t.always_load,
        counter,
    );
    let (agent_tokens, agent_details) = count_custom_agents(&inputs.agents, counter);
    let skill_tool = inputs
        .tools
        .iter()
        .find(|t| SKILL_TOOL_NAMES.contains(&t.name.as_str()));
    let (slash_command_tokens, slash_commands) = count_slash_command_tokens(
        skill_tool,
        inputs.total_commands,
        inputs.included_commands,
        inputs.tool_search_defers_builtin,
        counter,
    );
    // :986-996 skills are counted last, outside the Promise.all, with error
    // isolation; the category number is the frontmatter roll-up, not the schema.
    let (skill_frontmatter_tokens, skills) = summarize_skills(&inputs.skills);
    let mut message_breakdown = approximate_message_breakdown(&inputs.messages);
    let message_tokens = counter
        .and_then(|f| {
            f(&ApiCountRequest {
                purpose: ApiCountPurpose::Messages,
                tools: Vec::new(),
                messages: api_message_shapes(&inputs.messages),
            })
        })
        .unwrap_or(0);
    message_breakdown.total_tokens_api = message_tokens;

    let totals = CategoryTotals {
        system_prompt_tokens,
        system_prompt_sections,
        claude_md_tokens,
        memory_file_details,
        built_in_tool_tokens: builtin.built_in_tool_tokens,
        deferred_builtin_tokens: builtin.deferred_builtin_tokens,
        deferred_builtin_details: builtin.deferred_builtin_details,
        system_tool_details: builtin.system_tool_details,
        mcp_tool_tokens,
        mcp_tool_details,
        deferred_mcp_tool_tokens,
        agent_tokens,
        agent_details,
        slash_command_tokens,
        message_tokens,
        skill_frontmatter_tokens,
    };

    // :1008-1096 categories, then :1100 actualUsage, THEN the buffer is pushed
    // (:1134/:1142) — the buffer is deliberately outside `actualUsage`, so the
    // order here is load-bearing.
    let mut cats = build_categories(&totals, inputs.user_type_ant);
    let usage = cats.iter().fold(0i64, |total, category| {
        if category.is_deferred {
            total
        } else {
            total.saturating_add(category.tokens)
        }
    });

    // :1112-1147 reserved buffer
    let mut reserved_tokens = 0i64;
    if inputs.skip_reserved_buffer {
        // :1128 no buffer row at all — reactive compaction is transparent.
    } else if inputs.auto_compact_enabled {
        if let Some(threshold) = inputs.auto_compact_threshold {
            reserved_tokens = inputs.context_window.saturating_sub(threshold);
            cats.push(ContextCategory {
                name: RESERVED_CATEGORY_NAME.to_owned(),
                tokens: reserved_tokens,
                color: "inactive".to_owned(),
                is_deferred: false,
            });
        }
    } else {
        reserved_tokens = MANUAL_COMPACT_BUFFER_TOKENS;
        cats.push(ContextCategory {
            name: MANUAL_COMPACT_BUFFER_NAME.to_owned(),
            tokens: reserved_tokens,
            color: "inactive".to_owned(),
            is_deferred: false,
        });
    }

    // :1150 Free space
    let free_tokens = inputs
        .context_window
        .saturating_sub(usage)
        .saturating_sub(reserved_tokens)
        .max(0);
    cats.push(ContextCategory {
        name: FREE_SPACE_CATEGORY_NAME.to_owned(),
        tokens: free_tokens,
        color: "promptBorder".to_owned(),
        is_deferred: false,
    });

    // :1163-1174 real API usage beats the estimate for the displayed total
    let total_tokens = match &inputs.api_usage {
        Some(u) => u
            .input_tokens
            .saturating_add(u.cache_creation_input_tokens)
            .saturating_add(u.cache_read_input_tokens),
        None => usage,
    };

    let grid_rows = build_grid(
        &cats,
        inputs.context_window,
        inputs.terminal_width,
        free_tokens,
    );

    ContextData {
        percentage: js_round(total_tokens as f64 / inputs.context_window as f64 * 100.0),
        categories: cats,
        total_tokens,
        max_tokens: inputs.context_window,
        raw_max_tokens: inputs.context_window,
        grid_rows,
        model: inputs.model.clone(),
        memory_files: totals.memory_file_details,
        mcp_tools: totals.mcp_tool_details,
        deferred_builtin_tools: inputs
            .user_type_ant
            .then_some(totals.deferred_builtin_details),
        system_tools: inputs.user_type_ant.then_some(totals.system_tool_details),
        system_prompt_sections: inputs
            .user_type_ant
            .then_some(totals.system_prompt_sections),
        agents: totals.agent_details,
        slash_commands,
        skills,
        auto_compact_threshold: inputs.auto_compact_threshold,
        is_auto_compact_enabled: inputs.auto_compact_enabled,
        message_breakdown,
        user_type_ant: inputs.user_type_ant,
        api_usage: inputs.api_usage,
    }
}

/// `:1176-1295` — the grid.
///
/// `GRID_WIDTH` is 5 on a narrow screen (< 80 cols), else 20 for a 1M+ window
/// and 10 otherwise; `GRID_HEIGHT` is 10 for 1M+ (narrow or not — legacy's
/// ternary nests width only), 5 for a narrow small window, else 10 (`:1180-1188`).
/// Each category gets `max(1, round(tokens/context*TOTAL))` squares except Free
/// space, which has no floor (`:1199-1201`). Non-reserved, non-free rows are laid
/// down first, Free space fills to `TOTAL - reservedSquares`, and the reserved
/// buffer lands last (`:1252-1289`). Rows are `GRID_WIDTH` slices with no
/// padding (`:1293`).
fn build_grid(
    cats: &[ContextCategory],
    context_window: i64,
    terminal_width: Option<i64>,
    free_tokens: i64,
) -> Vec<Vec<GridSquare>> {
    let is_narrow = matches!(terminal_width, Some(w) if w < 80);
    let big_window = context_window >= 1_000_000;
    let grid_width: i64 = if is_narrow {
        5
    } else if big_window {
        20
    } else {
        10
    };
    let grid_height: i64 = if big_window {
        10
    } else if is_narrow {
        5
    } else {
        10
    };
    let total_squares = grid_width * grid_height;

    let percentage_of_total = |tokens: i64| js_round(tokens as f64 / context_window as f64 * 100.0);
    let squares_for = |cat: &ContextCategory| {
        let exact = cat.tokens as f64 / context_window as f64 * total_squares as f64;
        if cat.name == FREE_SPACE_CATEGORY_NAME {
            js_round(exact)
        } else {
            js_round(exact).max(1)
        }
    };
    let create = |cat: &ContextCategory| -> Vec<GridSquare> {
        let exact = cat.tokens as f64 / context_window as f64 * total_squares as f64;
        let whole = exact.floor();
        let fractional = exact - whole;
        (0..squares_for(cat))
            .map(|i| GridSquare {
                color: cat.color.clone(),
                is_filled: true,
                category_name: cat.name.clone(),
                tokens: cat.tokens,
                percentage: percentage_of_total(cat.tokens),
                square_fullness: if (i as f64) == whole && fractional > 0.0 {
                    fractional
                } else {
                    1.0
                },
            })
            .collect()
    };

    let is_reserved = |c: &ContextCategory| {
        c.name == RESERVED_CATEGORY_NAME || c.name == MANUAL_COMPACT_BUFFER_NAME
    };
    let non_deferred: Vec<&ContextCategory> = cats.iter().filter(|c| !c.is_deferred).collect();

    let mut grid: Vec<GridSquare> = Vec::new();
    for cat in non_deferred
        .iter()
        .copied()
        .filter(|c| !is_reserved(c) && c.name != FREE_SPACE_CATEGORY_NAME)
    {
        for square in create(cat) {
            if (grid.len() as i64) < total_squares {
                grid.push(square);
            }
        }
    }

    let reserved_cat = non_deferred.iter().copied().find(|c| is_reserved(c));
    let reserved_square_count = reserved_cat.map(&squares_for).unwrap_or(0);
    let free_target = total_squares - reserved_square_count;
    while (grid.len() as i64) < free_target {
        grid.push(GridSquare {
            color: "promptBorder".to_owned(),
            is_filled: true,
            category_name: FREE_SPACE_CATEGORY_NAME.to_owned(),
            tokens: free_tokens,
            percentage: percentage_of_total(free_tokens),
            square_fullness: 1.0,
        });
    }
    if let Some(cat) = reserved_cat {
        for square in create(cat) {
            if (grid.len() as i64) < total_squares {
                grid.push(square);
            }
        }
    }

    (0..grid_height)
        .map(|row| {
            let start = (row * grid_width) as usize;
            let end = grid.len().min(start + grid_width as usize);
            if start >= grid.len() {
                Vec::new()
            } else {
                grid[start..end].to_vec()
            }
        })
        .collect()
}

// ===========================================================================
// Tests
// ===========================================================================
#[cfg(test)]
mod tests {
    use super::*;

    /// Legacy vectors below were produced on 2026-10-19 by driving the real
    /// TypeScript under `bun run` from `.tmp-laneCB-probe/`. The count-tokens
    /// endpoint was replaced by legacy's own `NODE_ENV=test` VCR fixture cache
    /// (`src/services/vcr.ts:382 withTokenCountVCR`), seeded under
    /// `CLAUDE_CODE_TEST_FIXTURES_ROOT`: pass 1 let legacy record a null per
    /// call, pass 2 re-ran the same input with the fixture rewritten to a chosen
    /// count, so all downstream math is legacy's. No network in either pass
    /// (base URL pinned to a dead port).
    const VECTORS: &str = r##"{
 "primitives": [
  {"s":"","utf16":0,"ratio4":0,"ratio2":0},
  {"s":"a","utf16":1,"ratio4":0,"ratio2":1},
  {"s":"ab","utf16":2,"ratio4":1,"ratio2":1},
  {"s":"abc","utf16":3,"ratio4":1,"ratio2":2},
  {"s":"abcd","utf16":4,"ratio4":1,"ratio2":2},
  {"s":"abcde","utf16":5,"ratio4":1,"ratio2":3},
  {"s":"abcdef","utf16":6,"ratio4":2,"ratio2":3},
  {"s":"abcdefg","utf16":7,"ratio4":2,"ratio2":4},
  {"s":"abcdefgh","utf16":8,"ratio4":2,"ratio2":4},
  {"s":"12345678901234","utf16":14,"ratio4":4,"ratio2":7},
  {"s":"你好世界中文","utf16":6,"ratio4":2,"ratio2":3},
  {"s":"😀😁😂","utf16":6,"ratio4":2,"ratio2":3},
  {"s":"ab😀cd","utf16":6,"ratio4":2,"ratio2":3},
  {"s":"a\nb\r\nc\n","utf16":7,"ratio4":2,"ratio2":4},
  {"s":"    ","utf16":4,"ratio4":1,"ratio2":2},
  {"s":"{\"name\":\"x\",\"description\":\"y\",\"input_schema\":{\"type\":\"object\"}}","utf16":63,"ratio4":16,"ratio2":32}
 ],
 "bytesPerToken": {"json":2,"jsonl":2,"jsonc":2,"ts":4,"none":4},
 "skillFrontmatter": [
  {"name":"alpha","description":"does a thing","whenToUse":"when needed","tokens":8},
  {"name":"beta","description":"short","whenToUse":"","tokens":3},
  {"name":"gamma","description":"","whenToUse":"","tokens":1},
  {"name":"delta","description":null,"whenToUse":null,"tokens":1},
  {"name":"","description":"","whenToUse":"","tokens":0},
  {"name":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee","description":"dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd","whenToUse":"wwwwwww","tokens":65}
 ],
 "mcpSplit": [
  {"case":"mcp_two_tools","bulk":1500,"total":1000,"perTool":[385,615]},
  {"case":"mcp_single_tool","bulk":800,"total":300,"perTool":[300]},
  {"case":"mcp_no_tools","bulk":500,"total":0,"perTool":[]},
  {"case":"mcp_below_overhead","bulk":300,"total":0,"perTool":[0]},
  {"case":"mcp_uneven_thirds","bulk":1007,"total":507,"perTool":[158,169,180]},
  {"case":"mcp_empty_desc_shared_schema","bulk":913,"total":413,"perTool":[212,201]}
 ],
 "panel": {
  "categories": [
    {"name":"System prompt","tokens":10000,"color":"promptBorder","isDeferred":false},
    {"name":"System tools","tokens":1000,"color":"inactive","isDeferred":false},
    {"name":"MCP tools","tokens":500,"color":"cyan_FOR_SUBAGENTS_ONLY","isDeferred":false},
    {"name":"Custom agents","tokens":1000,"color":"permission","isDeferred":false},
    {"name":"Memory files","tokens":1000,"color":"claude","isDeferred":false},
    {"name":"Messages","tokens":1000,"color":"purple_FOR_SUBAGENTS_ONLY","isDeferred":false},
    {"name":"Autocompact buffer","tokens":33000,"color":"inactive","isDeferred":false},
    {"name":"Free space","tokens":152500,"color":"promptBorder","isDeferred":false}
  ],
  "totalTokens":14500,"maxTokens":200000,"rawMaxTokens":200000,"percentage":7,
  "grid":{"rows":10,"cols":10,"total":100},
  "mcpTools":[{"name":"mcp__demo__echo","serverName":"demo","tokens":266,"isLoaded":false},
              {"name":"mcp__demo__list","serverName":"demo","tokens":234,"isLoaded":false}],
  "agents":[{"agentType":"MyAgent","source":"user","tokens":1000}],
  "memoryFiles":[{"type":"Project","tokens":1000}],
  "autoCompactThreshold":167000,"isAutoCompactEnabled":true,
  "systemPromptEntryCount":10
 },
 "customPromptPanel": {
  "comment": "Same analyzeContextUsage, but toolUseContext.options carries customSystemPrompt+appendSystemPrompt so the counted prompt parts are ours. 8 count-tokens calls were recorded instead of 16; CUSTOM has 5 newline-separated lines and APPEND 2, and only the two whole strings become entries - so entries are per-PART, never per-line, and the whitespace-only part is dropped by the length filter.",
  "countCalls": 8,
  "systemPromptEntries": 2,
  "categories": [
    {"name":"System prompt","tokens":2000,"color":"promptBorder","isDeferred":false},
    {"name":"System tools","tokens":1000,"color":"inactive","isDeferred":false},
    {"name":"MCP tools","tokens":500,"color":"cyan_FOR_SUBAGENTS_ONLY","isDeferred":false},
    {"name":"Custom agents","tokens":1000,"color":"permission","isDeferred":false},
    {"name":"Memory files","tokens":1000,"color":"claude","isDeferred":false},
    {"name":"Messages","tokens":1000,"color":"purple_FOR_SUBAGENTS_ONLY","isDeferred":false},
    {"name":"Autocompact buffer","tokens":33000,"color":"inactive","isDeferred":false},
    {"name":"Free space","tokens":160500,"color":"promptBorder","isDeferred":false}
  ],
  "totalTokens":6500,"percentage":3,
  "grid":{"rows":10,"cols":10,"total":100},
  "slashCommands":{"totalCommands":0,"includedCommands":0,"tokens":1000}
 },
 "messageBreakdown": {
  "toolCallTokens":19,"toolResultTokens":23,"attachmentTokens":0,
  "assistantMessageTokens":14,"userMessageTokens":10,
  "toolCallsByType":[{"name":"Bash","callTokens":19,"resultTokens":23}],
  "attachmentsByType":[]
 },
 "blocks": [
  {"json":"{\"type\":\"text\",\"text\":\"hello world this is text\"}","rough":12},
  {"json":"{\"type\":\"tool_use\",\"id\":\"tu_1\",\"name\":\"Bash\",\"input\":{\"command\":\"ls -la\"}}","rough":19},
  {"json":"{\"type\":\"thinking\",\"thinking\":\"pondering the infinite\",\"signature\":\"SIG\"}","rough":18}
 ]
}
"##;

    fn vectors() -> Value {
        serde_json::from_str(VECTORS).expect("embedded legacy vectors must parse")
    }

    // Named counters, not inline closures: `BreakdownInputs::api_count` borrows
    // the closure, so a temporary would be dropped while still borrowed.
    fn no_count(_: &ApiCountRequest) -> Option<i64> {
        None
    }
    fn count_500(_: &ApiCountRequest) -> Option<i64> {
        Some(500)
    }
    fn count_600(_: &ApiCountRequest) -> Option<i64> {
        Some(600)
    }
    fn count_1000(_: &ApiCountRequest) -> Option<i64> {
        Some(1000)
    }

    /// Vector number as a `usize` (serde_json has no `as_usize`).
    fn ui(v: &Value) -> usize {
        v.as_i64().expect("vector number") as usize
    }

    /// Every legacy counter bottoms out in this one function, so this is the
    /// load-bearing vector set.
    #[test]
    fn reuses_compact_rough_token_count() {
        for row in vectors()["primitives"].as_array().unwrap() {
            let s = row["s"].as_str().unwrap();
            let label = if s.chars().count() > 24 {
                format!("utf16={}", row["utf16"].as_i64().unwrap())
            } else {
                format!("{s:?}")
            };
            assert_eq!(
                utf16_length(s),
                row["utf16"].as_i64().unwrap(),
                "UTF-16 unit count for {label}"
            );
            assert_eq!(
                rough_tokens(s),
                row["ratio4"].as_i64().unwrap(),
                "roughTokenCountEstimation({label})"
            );
            assert_eq!(
                rough_tokens_with_ratio(s, 2),
                row["ratio2"].as_i64().unwrap(),
                "roughTokenCountEstimation({label}, 2)"
            );
            assert_eq!(
                rough_tokens(s),
                crate::compact::rough_token_count(s),
                "must delegate to compact::rough_token_count, not copy it ({label})"
            );
        }
    }

    #[test]
    fn bytes_per_token_matches_legacy_table() {
        let t = vectors()["bytesPerToken"].clone();
        for (ext, key) in [
            ("json", "json"),
            ("jsonl", "jsonl"),
            ("jsonc", "jsonc"),
            ("ts", "ts"),
            ("", "none"),
        ] {
            assert_eq!(
                bytes_per_token_for_file_type(ext),
                t[key].as_i64().unwrap(),
                "bytesPerTokenForFileType({ext:?})"
            );
        }
    }

    /// `estimateSkillFrontmatterTokens`: `filter(Boolean)` means the number of
    /// separators changes with which fields are set, not just the content.
    #[test]
    fn skill_frontmatter_estimate_matches_legacy() {
        for row in vectors()["skillFrontmatter"].as_array().unwrap() {
            let field = |k: &str| row[k].as_str().unwrap_or("").to_owned();
            assert_eq!(
                estimate_skill_frontmatter_tokens(
                    &field("name"),
                    &field("description"),
                    &field("whenToUse")
                ),
                row["tokens"].as_i64().unwrap(),
                "estimateSkillFrontmatterTokens({})",
                row["name"].as_str().unwrap_or("<empty>")
            );
        }
    }

    /// The differential for the proportional split: `countMcpToolTokens`' real
    /// output for six tool sets, each with its bulk count seeded.
    #[test]
    fn mcp_proportional_split_matches_legacy_function() {
        let specs: Vec<(&str, i64, Vec<BreakdownTool>)> = vec![
            (
                "mcp_two_tools",
                1500,
                vec![
                    BreakdownTool::new(
                        "mcp__srv__one",
                        true,
                        "first tool",
                        serde_json::json!({"type":"object","properties":{"a":{"type":"string"}}}),
                    ),
                    BreakdownTool::new(
                        "mcp__srv__two",
                        true,
                        "second tool with a much longer description than the first",
                        serde_json::json!({"type":"object","properties":{"b":{"type":"number"},"c":{"type":"boolean"}}}),
                    ),
                ],
            ),
            (
                "mcp_single_tool",
                800,
                vec![BreakdownTool::new(
                    "mcp__x__only",
                    true,
                    "solo",
                    serde_json::json!({}),
                )],
            ),
            ("mcp_no_tools", 500, Vec::new()),
            (
                "mcp_below_overhead",
                300,
                vec![BreakdownTool::new(
                    "mcp__y__tiny",
                    true,
                    "t",
                    serde_json::json!({}),
                )],
            ),
            (
                "mcp_uneven_thirds",
                1007,
                vec![
                    BreakdownTool::new("mcp__z__a", true, "a", serde_json::json!({})),
                    BreakdownTool::new("mcp__z__b", true, "bbb", serde_json::json!({})),
                    BreakdownTool::new("mcp__z__c", true, &"c".repeat(7), serde_json::json!({})),
                ],
            ),
            (
                "mcp_empty_desc_shared_schema",
                913,
                vec![
                    BreakdownTool::new(
                        "mcp__p__alpha",
                        true,
                        "",
                        serde_json::json!({"type":"object"}),
                    ),
                    BreakdownTool::new(
                        "mcp__p__beta",
                        true,
                        "",
                        serde_json::json!({"type":"object"}),
                    ),
                ],
            ),
        ];
        let rows = vectors()["mcpSplit"].as_array().unwrap().clone();

        for (case, bulk, tools) in &specs {
            let row = rows
                .iter()
                .find(|r| r["case"].as_str() == Some(*case))
                .unwrap();
            let f = move |_: &ApiCountRequest| Some(*bulk);
            let defers = |t: &BreakdownTool| t.is_mcp && !t.always_load;

            let (total, details, deferred) =
                count_mcp_tool_tokens(tools, false, &[], &defers, Some(&f));
            assert_eq!(
                total,
                row["total"].as_i64().unwrap(),
                "{case}: mcpToolTokens from bulk {bulk}"
            );
            let got: Vec<i64> = details.iter().map(|d| d.tokens).collect();
            let want: Vec<i64> = row["perTool"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_i64().unwrap())
                .collect();
            assert_eq!(got, want, "{case}: per-tool split");
            assert_eq!(deferred, 0, "{case}: nothing defers with tool search off");

            // Same inputs, tool search ON and nothing loaded: the category
            // empties. Unlike the built-in path — which re-counts each deferred
            // tool and charges `bulk - overhead` per tool (:465-480) — the MCP
            // path splits the ONE bulk count, so the deferred display row still
            // sums to `totalTokens` (`:714-720` over `:663`).
            let (d_total, d_details, d_tokens) =
                count_mcp_tool_tokens(tools, true, &[], &defers, Some(&f));
            assert_eq!(d_total, 0, "{case}: deferred category");
            assert_eq!(
                d_tokens,
                row["total"].as_i64().unwrap(),
                "{case}: deferred row = the split of the same single bulk count"
            );
            assert_eq!(
                d_details.iter().map(|d| d.tokens).sum::<i64>(),
                d_tokens,
                "{case}: the display rows add up to the deferred row"
            );
        }
    }

    /// `serverName` is `name.split('__')[1] || 'unknown'` (`:705`), and `''` is
    /// falsy in JS.
    #[test]
    fn mcp_server_name_extracts_second_segment() {
        let tools = vec![
            BreakdownTool::new("mcp__srv__one", true, "d", Value::Null),
            BreakdownTool::new("notmcp", true, "d", Value::Null),
            BreakdownTool::new("mcp____trailing", true, "d", Value::Null),
        ];
        let f = |_: &ApiCountRequest| Some(600i64);
        let (_, details, _) =
            count_mcp_tool_tokens(&tools, false, &[], &|t: &BreakdownTool| t.is_mcp, Some(&f));
        assert_eq!(details[0].server_name, "srv");
        assert_eq!(details[1].server_name, "unknown", "no '__' at all");
        assert_eq!(details[2].server_name, "unknown", "empty segment is falsy");
    }

    /// The probe's system prompt resolved to this many counted entries; the
    /// panel vector depends on it (`System prompt = entries × seeded count`).
    fn panel_parts() -> Vec<SystemPromptPart> {
        (0..vectors()["panel"]["systemPromptEntryCount"]
            .as_i64()
            .unwrap())
            .map(|i| SystemPromptPart::prompt(format!("# Section {i}\nbody text")))
            .collect()
    }

    /// The panel-level differential inputs: exactly what `probe4.ts` handed the
    /// real `analyzeContextUsage`.
    fn panel_inputs<'a>(f: &'a dyn Fn(&ApiCountRequest) -> Option<i64>) -> BreakdownInputs<'a> {
        BreakdownInputs {
            system_prompt_parts: panel_parts(),
            memory_files: vec![BreakdownMemoryFile::new(
                "E:\\agent\\doge-code-main\\CLAUDE.md",
                "Project",
                "# CLAUDE.md\nstuff",
            )],
            tools: vec![
                BreakdownTool::new(
                    "Bash",
                    false,
                    "runs a shell command",
                    serde_json::json!({"type":"object","properties":{"command":{"type":"string"}}}),
                ),
                BreakdownTool::new(
                    "Read",
                    false,
                    "reads a file",
                    serde_json::json!({"type":"object","properties":{"path":{"type":"string"}}}),
                ),
                BreakdownTool::new(
                    "mcp__demo__echo",
                    true,
                    "echoes input back",
                    serde_json::json!({"type":"object","properties":{"text":{"type":"string"}}}),
                ),
                BreakdownTool::new(
                    "mcp__demo__list",
                    true,
                    "lists things that exist",
                    serde_json::json!({"type":"object","properties":{}}),
                ),
            ],
            agents: vec![
                BreakdownAgent {
                    agent_type: "Explore".into(),
                    source: "built-in".into(),
                    when_to_use: "search a big codebase".into(),
                },
                BreakdownAgent {
                    agent_type: "MyAgent".into(),
                    source: "user".into(),
                    when_to_use: "do a very specific custom thing".into(),
                },
            ],
            messages: vec![
                BreakdownMessage::text(
                    MessageRole::User,
                    "please list the files in the project root",
                ),
                BreakdownMessage::blocks(
                    MessageRole::Assistant,
                    vec![
                        BreakdownBlock::Other(
                            serde_json::json!({"type":"text","text":"I will run a directory listing."}),
                        ),
                        BreakdownBlock::ToolUse {
                            id: "tu_1".into(),
                            name: "Bash".into(),
                            input: serde_json::json!({"command":"ls -la"}),
                        },
                    ],
                ),
                BreakdownMessage::blocks(
                    MessageRole::User,
                    vec![BreakdownBlock::ToolResult {
                        tool_use_id: Some("tu_1".into()),
                        content: Some(Value::String("total 12\ndrwxr-xr-x 4 . README.md".into())),
                    }],
                ),
            ],
            context_window: 200_000,
            auto_compact_enabled: true,
            auto_compact_threshold: Some(167_000),
            model: "claude-sonnet-4-5".into(),
            terminal_width: Some(100),
            api_count: Some(f),
            ..Default::default()
        }
    }

    #[test]
    fn panel_categories_match_legacy_assembly() {
        let f = |_: &ApiCountRequest| Some(1000i64);
        let data = analyze_context(&panel_inputs(&f));
        let v = vectors();
        let want = &v["panel"];

        let got: Vec<(&str, i64, &str, bool)> = data
            .categories
            .iter()
            .map(|c| (c.name.as_str(), c.tokens, c.color.as_str(), c.is_deferred))
            .collect();
        let expected: Vec<(&str, i64, &str, bool)> = want["categories"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                (
                    c["name"].as_str().unwrap(),
                    c["tokens"].as_i64().unwrap(),
                    c["color"].as_str().unwrap(),
                    c["isDeferred"].as_bool().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            got, expected,
            "categories (name, tokens, color, isDeferred)"
        );

        assert_eq!(data.total_tokens, want["totalTokens"].as_i64().unwrap());
        assert_eq!(data.max_tokens, want["maxTokens"].as_i64().unwrap());
        assert_eq!(data.raw_max_tokens, want["rawMaxTokens"].as_i64().unwrap());
        assert_eq!(data.percentage, want["percentage"].as_i64().unwrap());
        assert_eq!(data.grid_rows.len(), ui(&want["grid"]["rows"]));
        assert_eq!(
            data.grid_rows.iter().map(|r| r.len()).sum::<usize>(),
            ui(&want["grid"]["total"])
        );
        assert_eq!(data.grid_rows[0].len(), ui(&want["grid"]["cols"]));
        assert_eq!(
            data.auto_compact_threshold,
            Some(want["autoCompactThreshold"].as_i64().unwrap())
        );
        assert!(data.is_auto_compact_enabled);

        let want_mcp = want["mcpTools"].as_array().unwrap();
        assert_eq!(data.mcp_tools.len(), want_mcp.len());
        for (i, m) in data.mcp_tools.iter().enumerate() {
            assert_eq!(m.name, want_mcp[i]["name"].as_str().unwrap());
            assert_eq!(m.server_name, want_mcp[i]["serverName"].as_str().unwrap());
            assert_eq!(
                m.tokens,
                want_mcp[i]["tokens"].as_i64().unwrap(),
                "mcp {}",
                m.name
            );
            assert!(!m.is_loaded);
        }
        assert_eq!(
            data.agents,
            vec![AgentDetail {
                agent_type: "MyAgent".into(),
                source: "user".into(),
                tokens: 1000
            }],
            "built-in agents are filtered before counting (:738)"
        );
        let want_mem = want["memoryFiles"].as_array().unwrap();
        assert_eq!(data.memory_files.len(), want_mem.len());
        assert_eq!(
            data.memory_files[0].file_type,
            want_mem[0]["type"].as_str().unwrap()
        );
        assert_eq!(
            data.memory_files[0].tokens,
            want_mem[0]["tokens"].as_i64().unwrap()
        );
        // The ant-only fields stay hidden for a normal USER_TYPE (:1353-1358).
        assert!(data.system_prompt_sections.is_none());
        assert!(data.system_tools.is_none());
        assert!(data.deferred_builtin_tools.is_none());
        assert!(data.skills.is_none());
        assert!(data.slash_commands.is_none());
    }

    /// The local message breakdown against legacy's own numbers for the same
    /// three messages — pure local math, no API in the loop.
    #[test]
    fn message_breakdown_matches_legacy_blocks() {
        let b = vectors()["messageBreakdown"].clone();
        let mut inputs = panel_inputs(&no_count);
        inputs.api_count = None;
        let data = analyze_context(&inputs);
        let got = &data.message_breakdown;
        assert_eq!(got.tool_call_tokens, b["toolCallTokens"].as_i64().unwrap());
        assert_eq!(
            got.tool_result_tokens,
            b["toolResultTokens"].as_i64().unwrap()
        );
        assert_eq!(
            got.attachment_tokens,
            b["attachmentTokens"].as_i64().unwrap()
        );
        assert_eq!(
            got.assistant_message_tokens,
            b["assistantMessageTokens"].as_i64().unwrap()
        );
        assert_eq!(
            got.user_message_tokens,
            b["userMessageTokens"].as_i64().unwrap(),
            "the string-content message and the block loop share this bucket"
        );
        assert_eq!(got.tool_calls_by_type.len(), 1);
        assert_eq!(got.tool_calls_by_type[0].name, "Bash");
        assert_eq!(got.tool_calls_by_type[0].call_tokens, 19);
        assert_eq!(got.tool_calls_by_type[0].result_tokens, 23);
        assert!(got.attachments_by_type.is_empty());
        assert_eq!(got.total_tokens_api, 0, "no counter -> :914 `?? 0`");
    }

    /// A `tool_result` whose id matches nothing keys as `'unknown'` (`:827`).
    #[test]
    fn tool_result_without_a_matching_call_is_unknown() {
        let msgs = vec![BreakdownMessage::blocks(
            MessageRole::User,
            vec![BreakdownBlock::ToolResult {
                tool_use_id: Some("missing".into()),
                content: Some(Value::String("x".repeat(38))),
            }],
        )];
        let b = approximate_message_breakdown(&msgs);
        assert_eq!(b.tool_calls_by_type[0].name, "unknown");
        assert_eq!(b.tool_call_tokens, 0);
        assert_eq!(b.tool_result_tokens, b.tool_calls_by_type[0].result_tokens);
    }

    /// Attachments roll up by `attachment.type`, and `''` is falsy (`:846`).
    #[test]
    fn attachments_roll_up_by_type() {
        let mk = |t: &str, pad: usize| {
            BreakdownMessage::blocks(
                MessageRole::Attachment,
                vec![BreakdownBlock::Other(serde_json::json!({
                    "attachment": {"type": t, "data": "z".repeat(pad)}
                }))],
            )
        };
        let b = approximate_message_breakdown(&[mk("file", 400), mk("file", 400), mk("", 8)]);
        assert_eq!(b.attachments_by_type.len(), 2);
        assert_eq!(
            b.attachments_by_type[0].name, "file",
            "sorted by tokens desc"
        );
        assert_eq!(b.attachments_by_type[1].name, "unknown");
        assert_eq!(
            b.attachment_tokens,
            b.attachments_by_type.iter().map(|a| a.tokens).sum::<i64>(),
            "the by-type rows must sum to the bucket"
        );
    }

    /// Discriminating input for the system-prompt category: the boundary marker
    /// and empty parts are dropped (`:285-288`), names come from
    /// `extractSectionName` for prompt parts and from the key for context ones.
    #[test]
    fn system_prompt_sections_filter_boundary_and_empty() {
        let parts = vec![
            SystemPromptPart::prompt("# Intro\nfirst part"),
            SystemPromptPart::prompt(""),
            SystemPromptPart {
                content: SYSTEM_PROMPT_DYNAMIC_BOUNDARY.into(),
                name: None,
                is_boundary: true,
            },
            SystemPromptPart::context("gitStatus", "On branch main"),
        ];
        let f =
            |r: &ApiCountRequest| Some(utf16_length(r.messages[0]["content"].as_str().unwrap()));
        let (total, sections) =
            count_system_tokens(&parts, SYSTEM_PROMPT_DYNAMIC_BOUNDARY, Some(&f));
        assert_eq!(
            sections.len(),
            2,
            "boundary and empty parts are not entries"
        );
        assert_eq!(sections[0].name, "Intro");
        assert_eq!(
            sections[1].name, "gitStatus",
            "context entries keep their key"
        );
        assert_eq!(total, sections.iter().map(|s| s.tokens).sum::<i64>());

        // No counter: every entry is 0, so the total is 0 and the row vanishes.
        let (t_none, secs_none) = count_system_tokens(&parts, SYSTEM_PROMPT_DYNAMIC_BOUNDARY, None);
        assert_eq!(t_none, 0);
        assert_eq!(secs_none.len(), 2, "the section list still lists, at zero");
        assert!(secs_none.iter().all(|s| s.tokens == 0));

        // A content that equals the boundary marker is filtered even when the
        // flag is not set — legacy compares the string (:287).
        let by_content = vec![SystemPromptPart::prompt(SYSTEM_PROMPT_DYNAMIC_BOUNDARY)];
        assert_eq!(
            count_system_tokens(&by_content, SYSTEM_PROMPT_DYNAMIC_BOUNDARY, Some(&f)).0,
            0
        );
    }

    #[test]
    fn extract_section_name_matches_legacy() {
        assert_eq!(extract_section_name("# Heading\nbody"), "Heading");
        assert_eq!(
            extract_section_name("intro\n## Sub heading\n# later"),
            "Sub heading"
        );
        // /^#+\s+/ needs whitespace, so '#nospace' falls through to the preview
        assert_eq!(extract_section_name("#nospace\nsecond"), "#nospace");
        assert_eq!(extract_section_name("   \nreal line"), "real line");
        assert_eq!(extract_section_name(""), "");
        // The heading capture keeps its trailing spaces: `(.+)$` runs to end of
        // line and JS trims nothing on this branch.
        assert_eq!(
            extract_section_name("#  Spaced hashes  \nbody"),
            "Spaced hashes  "
        );
        let long = "a".repeat(50);
        let named = extract_section_name(&long);
        assert_eq!(named.chars().count(), 41, "40 chars + the ellipsis");
        assert!(named.ends_with('…'));
        let exactly40 = "b".repeat(40);
        assert_eq!(
            extract_section_name(&exactly40),
            exactly40,
            "not > 40, so uncut"
        );
        // Surrogate pair straddling the 40-unit cut must not panic or corrupt.
        let emoji_line = format!("{}{}", "😀".repeat(20), "tail");
        let cut = extract_section_name(&emoji_line);
        assert!(cut.ends_with('…'));
        assert_eq!(utf16_length(&cut[..cut.len() - '…'.len_utf8()]), 40);
    }

    /// Memory files: present, absent, and suppressed by SIMPLE mode.
    #[test]
    fn memory_files_present_absent_and_simple() {
        let files = vec![
            BreakdownMemoryFile::new("/p/CLAUDE.md", "Project", "aaaa"),
            BreakdownMemoryFile::new("/p/AGENTS.md", "User", "bbbbbbbb"),
        ];
        let f = |_: &ApiCountRequest| Some(7i64);
        let (total, details) = count_memory_file_tokens(&files, false, Some(&f));
        assert_eq!(total, 14);
        assert_eq!(details.len(), 2);
        assert_eq!(details[0].path, "/p/CLAUDE.md");
        assert_eq!(details[0].file_type, "Project");
        assert_eq!(details[1].file_type, "User");

        assert_eq!(
            count_memory_file_tokens(&[], false, Some(&f)),
            (0, Vec::new())
        );
        assert_eq!(
            count_memory_file_tokens(&files, true, Some(&f)),
            (0, Vec::new()),
            "CLAUDE_CODE_SIMPLE reports nothing (:325)"
        );
        let (no_api, rows) = count_memory_file_tokens(&files, false, None);
        assert_eq!(no_api, 0);
        assert_eq!(rows.len(), 2, "the detail rows still exist, at zero tokens");
    }

    /// A deferred built-in tool: unloaded tokens are displayed but never enter
    /// the total; loading one moves them in (`:508-514`).
    #[test]
    fn deferred_builtin_tool_loads_and_defers() {
        let tools = vec![
            BreakdownTool::new("Bash", false, "run", serde_json::json!({"type":"object"})),
            BreakdownTool::new(
                "WebSearch",
                false,
                "search",
                serde_json::json!({"type":"object"}),
            ),
        ];
        let deferred_names = vec!["WebSearch".to_string()];
        let f = |_: &ApiCountRequest| Some(900i64);

        // tool search OFF -> the deferred set is counted as regular (:492-505)
        let off = count_builtin_tool_tokens(&tools, &deferred_names, false, &[], false, Some(&f));
        assert_eq!(
            off.built_in_tool_tokens, 1800,
            "900 always-loaded + 900 deferred"
        );
        assert_eq!(off.deferred_builtin_tokens, 0);
        assert!(off.deferred_builtin_details.is_empty());

        // ON, nothing loaded -> 900 minus the 500 overhead is deferred only
        let on = count_builtin_tool_tokens(&tools, &deferred_names, true, &[], false, Some(&f));
        assert_eq!(on.built_in_tool_tokens, 900);
        assert_eq!(on.deferred_builtin_tokens, 400);
        assert_eq!(on.deferred_builtin_details[0].name, "WebSearch");
        assert_eq!(on.deferred_builtin_details[0].tokens, 400);
        assert!(!on.deferred_builtin_details[0].is_loaded);

        // ... and once loaded the same 400 joins the total
        let loaded = count_builtin_tool_tokens(
            &tools,
            &deferred_names,
            true,
            &["WebSearch".to_string()],
            false,
            Some(&f),
        );
        assert_eq!(loaded.built_in_tool_tokens, 1300);
        assert_eq!(loaded.deferred_builtin_tokens, 0);
        assert!(loaded.deferred_builtin_details[0].is_loaded);

        // alwaysLoad opts out of deferral even when named, which folds the tool
        // back into the ONE bulk always-loaded call (:397, :401-409): two tools,
        // one request, so 900 — not 1800, which is what two separate calls cost.
        let mut pinned = tools.clone();
        pinned[1].always_load = true;
        let never = count_builtin_tool_tokens(&pinned, &deferred_names, true, &[], false, Some(&f));
        assert_eq!(never.built_in_tool_tokens, 900);
        assert_eq!(never.deferred_builtin_tokens, 0);
        assert!(never.deferred_builtin_details.is_empty());

        // No built-in tools at all -> everything zero (:376)
        let mcp_only = vec![BreakdownTool::new("mcp__a__b", true, "x", Value::Null)];
        assert_eq!(
            count_builtin_tool_tokens(&mcp_only, &deferred_names, true, &[], true, Some(&f)),
            BuiltinToolCounts::default()
        );
    }

    /// The ant-only per-tool breakdown: Skill excluded, sorted desc, and the
    /// parts land on the distributable amount within rounding slack.
    #[test]
    fn ant_only_system_tool_breakdown_distribution() {
        let tools = vec![
            BreakdownTool::new(
                "Bash",
                false,
                "run",
                serde_json::json!({"type":"object","properties":{"c":{"type":"string"}}}),
            ),
            BreakdownTool::new("Read", false, "read", serde_json::json!({"type":"object"})),
            BreakdownTool::new(
                "Skill",
                false,
                "skills",
                serde_json::json!({"type":"object","properties":{"x":{"type":"string"}}}),
            ),
        ];
        let f = |_: &ApiCountRequest| Some(1500i64);
        let plain = count_builtin_tool_tokens(&tools, &[], false, &[], false, Some(&f));
        assert!(plain.system_tool_details.is_empty(), "not USER_TYPE=ant");
        let ant = count_builtin_tool_tokens(&tools, &[], false, &[], true, Some(&f));
        assert_eq!(ant.system_tool_details.len(), 2, "Skill excluded (:417)");
        assert!(
            ant.system_tool_details
                .windows(2)
                .all(|w| w[0].tokens >= w[1].tokens)
        );
        let sum: i64 = ant.system_tool_details.iter().map(|d| d.tokens).sum();
        assert!(
            (sum - 1000).abs() <= 2,
            "distributable is 1500-500=1000, rounding must not drift: got {sum}"
        );
        // The breakdown never changes the category total.
        assert_eq!(ant.built_in_tool_tokens, 1500);
    }

    /// Totals vs sums, in both directions.
    #[test]
    fn totals_equal_the_sum_of_non_deferred_categories() {
        let f = |_: &ApiCountRequest| Some(1234i64);
        let data = analyze_context(&panel_inputs(&f));
        // Use the function under test rather than re-deriving its filter here:
        // an inline duplicate of the filter is exactly how this test first
        // passed for the wrong reason (it counted the buffer row).
        assert_eq!(
            actual_usage(&data.categories),
            data.total_tokens,
            "totalTokens == sum of usage rows"
        );
        let tiles: i64 = data.categories.iter().map(|c| c.tokens).sum();
        assert_eq!(tiles, data.max_tokens, "rows tile the whole window");
        assert!(
            data.categories
                .iter()
                .any(|c| c.name == RESERVED_CATEGORY_NAME)
        );

        // Deferred rows are extra display: present, but they move neither the
        // total nor the tiling invariant of the counted rows.
        let mut inputs = panel_inputs(&f);
        inputs.deferred_builtin_tool_names = vec!["Bash".into(), "Read".into()];
        inputs.tool_search_defers_builtin = true;
        inputs.tool_search_defers_mcp = true;
        let d = analyze_context(&inputs);
        let deferred_sum: i64 = d
            .categories
            .iter()
            .filter(|c| c.is_deferred)
            .map(|c| c.tokens)
            .sum();
        assert!(deferred_sum > 0, "the deferred rows must actually appear");
        assert_eq!(
            actual_usage(&d.categories),
            d.total_tokens,
            "deferral must not leak into the total"
        );
        let names: Vec<&str> = d
            .categories
            .iter()
            .filter(|c| c.is_deferred)
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(
            names,
            vec!["MCP tools (deferred)", "System tools (deferred)"],
            "deferred MCP before deferred built-in (:1042-1061)"
        );
        // Free space absorbs the deferral rather than going negative.
        let free = d
            .categories
            .iter()
            .find(|c| c.name == FREE_SPACE_CATEGORY_NAME)
            .unwrap();
        assert!(free.tokens > 0);
    }

    /// `System tools` = built-in minus the skills estimate, unclamped; a
    /// negative difference drops the row through the same `> 0` gate.
    #[test]
    fn system_tools_subtracts_skills_and_can_vanish() {
        // skills roll-up > the built-in count -> row gone
        let mut inputs = panel_inputs(&count_500);
        let desc = "d".repeat(4000);
        let when = "w".repeat(4000);
        inputs.skills = vec![(
            "big-skill".into(),
            "user".into(),
            desc.clone(),
            when.clone(),
        )];
        assert!(
            estimate_skill_frontmatter_tokens("big-skill", &desc, &when) > 500,
            "the vector must actually exceed the tool count"
        );
        let data = analyze_context(&inputs);
        let names: Vec<&str> = data.categories.iter().map(|c| c.name.as_str()).collect();
        assert!(names.contains(&"Skills"));
        assert!(
            !names.contains(&"System tools"),
            "500 built-in minus a >500 skills estimate is negative: {names:?}"
        );

        // small skills -> 500 - 100
        let mut small = panel_inputs(&count_500);
        small.skills = vec![("s".into(), "user".into(), "d".repeat(399), String::new())];
        let d2 = analyze_context(&small);
        let st = d2
            .categories
            .iter()
            .find(|c| c.name == "System tools")
            .expect("System tools row");
        assert_eq!(st.tokens, 400);
        let skills_row = d2.categories.iter().find(|c| c.name == "Skills").unwrap();
        assert_eq!(skills_row.tokens, 100);
        assert_eq!(
            d2.skills.as_ref().unwrap().tokens,
            skills_row.tokens,
            "the Skills row and the skills block read one number (:992-996)"
        );
    }

    /// Fallback precedence with no API counter: every API-backed category is 0,
    /// so only the buffer and Free space remain — and which buffer depends on
    /// autocompact / skipReservedBuffer.
    #[test]
    fn absent_api_count_empties_every_api_category() {
        let mut inputs = panel_inputs(&no_count);
        inputs.api_count = None;
        let data = analyze_context(&inputs);
        let names: Vec<&str> = data.categories.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            vec![RESERVED_CATEGORY_NAME, FREE_SPACE_CATEGORY_NAME],
            "with no counts only the buffer and Free space survive"
        );
        assert_eq!(data.total_tokens, 0);
        assert_eq!(data.percentage, 0);
        assert_eq!(data.mcp_tools.iter().map(|m| m.tokens).sum::<i64>(), 0);

        // Autocompact off -> the manual 3k buffer row instead (:1139-1146)
        let mut manual = panel_inputs(&no_count);
        manual.api_count = None;
        manual.auto_compact_enabled = false;
        manual.auto_compact_threshold = None;
        let d = analyze_context(&manual);
        assert_eq!(d.categories[0].name, MANUAL_COMPACT_BUFFER_NAME);
        assert_eq!(d.categories[0].tokens, MANUAL_COMPACT_BUFFER_TOKENS);
        assert_eq!(d.auto_compact_threshold, None);
        assert!(!d.is_auto_compact_enabled);

        // skipReservedBuffer -> no buffer row at all (:1128)
        let mut skip = panel_inputs(&no_count);
        skip.api_count = None;
        skip.skip_reserved_buffer = true;
        let s = analyze_context(&skip);
        assert_eq!(s.categories.len(), 1);
        assert_eq!(s.categories[0].name, FREE_SPACE_CATEGORY_NAME);
        assert_eq!(s.categories[0].tokens, 200_000);
    }

    /// Real API usage beats the estimate for `totalTokens` (`:1167-1174`), the
    /// status-line consistency `:1161` asks for; output_tokens is never summed.
    #[test]
    fn api_usage_overrides_the_estimated_total() {
        let mut inputs = panel_inputs(&count_1000);
        inputs.api_usage = Some(ApiUsage {
            input_tokens: 100,
            output_tokens: 50,
            cache_creation_input_tokens: 200,
            cache_read_input_tokens: 300,
        });
        let data = analyze_context(&inputs);
        assert_eq!(data.total_tokens, 600);
        assert_eq!(data.percentage, js_round(600.0 / 200000.0 * 100.0));
        assert_eq!(data.api_usage.unwrap().output_tokens, 50);
        // ... while the rows themselves keep their estimates.
        assert_eq!(actual_usage(&data.categories), 14500);
    }

    #[test]
    fn grid_sizing_rules() {
        let f = |_: &ApiCountRequest| Some(1000i64);
        let mut inputs = panel_inputs(&f);
        // 200k, normal screen -> 10x10
        let d = analyze_context(&inputs);
        assert_eq!((d.grid_rows.len(), d.grid_rows[0].len()), (10, 10));
        // narrow -> 5x5
        inputs.terminal_width = Some(60);
        let d = analyze_context(&inputs);
        assert_eq!((d.grid_rows.len(), d.grid_rows[0].len()), (5, 5));
        // 1M+, normal -> 20x10
        inputs.terminal_width = Some(120);
        inputs.context_window = 1_000_000;
        inputs.auto_compact_threshold = Some(987_000);
        let d = analyze_context(&inputs);
        assert_eq!((d.grid_rows.len(), d.grid_rows[0].len()), (10, 20));
        // 1M+, narrow -> width 5 but height stays 10 (:1188 nests only width)
        inputs.terminal_width = Some(60);
        let d = analyze_context(&inputs);
        assert_eq!((d.grid_rows.len(), d.grid_rows[0].len()), (10, 5));
        // The buffer always keeps its own squares at the end of the grid.
        assert_eq!(
            d.grid_rows
                .last()
                .unwrap()
                .last()
                .map(|s| s.category_name.as_str()),
            Some(RESERVED_CATEGORY_NAME)
        );
    }

    /// Rows are sliced without padding, so a crowded window cannot overflow the
    /// grid and the last row may be short (`:1252-1289`).
    #[test]
    fn grid_rows_are_sliced_not_padded() {
        let f = |_: &ApiCountRequest| Some(1000i64);
        let mut inputs = panel_inputs(&f);
        inputs.context_window = 7_000;
        inputs.auto_compact_threshold = Some(3_000);
        inputs.terminal_width = Some(60);
        let d = analyze_context(&inputs);
        assert_eq!(d.grid_rows.len(), 5);
        assert!(d.grid_rows.iter().all(|r| r.len() <= 5));
        let flat: usize = d.grid_rows.iter().map(|r| r.len()).sum();
        assert!(flat <= 25, "the grid never overflows: {flat}");
    }

    #[test]
    fn block_serialization_rough_estimates_match_legacy() {
        for row in vectors()["blocks"].as_array().unwrap() {
            let json = row["json"].as_str().unwrap();
            assert_eq!(
                rough_tokens(json),
                row["rough"].as_i64().unwrap(),
                "roughTokenCountEstimation(jsonStringify(block)) for {json}"
            );
        }
        // Our own block type must measure the same length legacy measured
        // (serde_json sorts object keys, which changes order, never length).
        let block = BreakdownBlock::ToolUse {
            id: "tu_1".into(),
            name: "Bash".into(),
            input: serde_json::json!({"command":"ls -la"}),
        };
        assert_eq!(utf16_length(&block.serialized()), 74);
        assert_eq!(block.tokens(), 19);
    }

    /// The allocation-free counter must see exactly the same serialized
    /// characters as the allocating helper. This is the regression gate for
    /// the fast path: key order, optional fields, Unicode surrogate width and
    /// JSON escaping all feed the same length.
    #[test]
    fn allocation_free_token_count_matches_serialized_form() {
        let blocks = [
            BreakdownBlock::Other(serde_json::json!({
                "type": "text",
                "text": "plain \u{1F600} 中文 \n \"quoted\"",
            })),
            BreakdownBlock::Other(serde_json::json!({
                "type": "thinking",
                "thinking": "line one\nline two",
                "signature": "sig",
            })),
            BreakdownBlock::ToolUse {
                id: "tu_1".into(),
                name: "Bash".into(),
                input: serde_json::json!({
                    "command": "printf '😀'",
                    "nested": {"alpha": [1, 2, 3], "unicode": "中文"},
                }),
            },
            BreakdownBlock::ToolResult {
                tool_use_id: Some("tu_1".into()),
                content: Some(serde_json::json!("result \u{1F600} ")),
            },
            BreakdownBlock::ToolResult {
                tool_use_id: None,
                content: Some(serde_json::json!([
                    {"type": "text", "text": "block result"},
                    {"type": "image", "data": "..."},
                ])),
            },
        ];
        for block in blocks {
            assert_eq!(
                block.tokens(),
                rough_tokens(&block.serialized()),
                "fast serialized length diverged for {block:?}"
            );
        }
    }

    /// The `api_count` seam must receive what legacy actually sends: a
    /// tools-only call with `messages: []`, and one user-message call per
    /// string-bearing category.
    #[test]
    fn injected_counter_sees_legacy_request_shapes() {
        use std::sync::Mutex;
        let seen = Mutex::new(Vec::<ApiCountRequest>::new());
        let f = |r: &ApiCountRequest| -> Option<i64> {
            seen.lock().unwrap().push(r.clone());
            Some(1000)
        };
        let inputs = panel_inputs(&f);
        let expected_sections = inputs.system_prompt_parts.len();
        let _ = analyze_context(&inputs);
        let snapshot = seen.lock().unwrap();
        let count = |p: ApiCountPurpose| snapshot.iter().filter(|r| r.purpose == p).count();
        assert_eq!(
            count(ApiCountPurpose::SystemPromptSection),
            expected_sections,
            "one call per named entry"
        );
        assert_eq!(count(ApiCountPurpose::MemoryFile), 1);
        assert_eq!(
            count(ApiCountPurpose::CustomAgent),
            1,
            "built-in not counted"
        );
        assert_eq!(count(ApiCountPurpose::Messages), 1);
        let tool_calls: Vec<(usize, usize)> = snapshot
            .iter()
            .filter(|r| r.purpose == ApiCountPurpose::ToolDefinitions)
            .map(|r| (r.tools.len(), r.messages.len()))
            .collect();
        assert_eq!(
            tool_calls,
            vec![(2, 0), (2, 0)],
            "built-in bulk then MCP bulk, both with messages: [] as :250 sends"
        );
        for r in snapshot
            .iter()
            .filter(|r| r.purpose == ApiCountPurpose::ToolDefinitions)
        {
            for tool in &r.tools {
                assert!(tool.get("name").is_some());
                assert!(
                    tool.get("description").is_some(),
                    "the API schema carries it"
                );
                assert!(tool.get("input_schema").is_some());
                assert!(
                    tool.get("defer_loading").is_none(),
                    "tool search is off here"
                );
            }
        }
        // The Messages call gets the stripped {role, content} shapes (:901-911).
        let msgs = &snapshot
            .iter()
            .find(|r| r.purpose == ApiCountPurpose::Messages)
            .unwrap()
            .messages;
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[1]["role"].as_str(), Some("assistant"));
        assert!(
            msgs[1]["content"][1].get("id").is_some(),
            "tool_use keeps id inside content; the wrapper has none"
        );
        assert!(msgs[0].get("uuid").is_none());
    }

    /// A Skill tool present -> the slashCommands block appears with the counts
    /// the caller supplied; absent -> it stays hidden (:1360).
    #[test]
    fn slash_command_block_gates_on_its_own_count() {
        let mut inputs = panel_inputs(&count_600);
        let d = analyze_context(&inputs);
        assert!(
            d.slash_commands.is_none(),
            "no Skill tool in the panel inputs"
        );

        inputs.tools.push(BreakdownTool::new(
            "Skill",
            false,
            "invoke a skill",
            serde_json::json!({"type":"object"}),
        ));
        inputs.total_commands = 12;
        inputs.included_commands = 9;
        let d = analyze_context(&inputs);
        let sc = d.slash_commands.expect("Skill tool present");
        assert_eq!(sc.total_commands, 12);
        assert_eq!(sc.included_commands, 9);
        // 3 built-in tools now share one bulk call, so the MCP row is unchanged
        // and System tools grew by the same count the Skill row was charged.
        assert_eq!(sc.tokens, 600);
    }

    /// There is no command limit. `getSkillToolCommands(cwd).length` feeds BOTH
    /// `totalCommands` and `includedCommands` (`prompt.ts:202-207`) and the SAME
    /// array's length feeds `totalSkills`/`includedSkills`
    /// (`analyzeContext.ts:600-601`), so the two fields can never disagree —
    /// `getLimitedSkillToolCommands` is a bare `return getSkillToolCommands(cwd)`
    /// (`prompt.ts:213-215`) and the 1%-of-window budget only shortens
    /// description text (`:70-171`), never dropping an entry.
    #[test]
    fn command_tally_is_the_skill_count_with_no_cap() {
        let row = |name: &str| {
            (
                name.to_owned(),
                "user".to_owned(),
                String::new(),
                String::new(),
            )
        };
        for len in [0usize, 1, 7, 200, 5_000] {
            let skills: Vec<_> = (0..len).map(|i| row(&format!("s{i}"))).collect();
            let (total, included) = super::command_info_from_skills(&skills);
            assert_eq!(
                (total, included),
                (len as i64, len as i64),
                "no count is a cap, and total never diverges from included"
            );
            // And it agrees with the skills tally computed from the same rows.
            let (_, info) = super::summarize_skills(&skills);
            let (pair_total, pair_included) = info
                .map(|s| (s.total_skills, s.included_skills))
                .unwrap_or((0, 0));
            assert_eq!(
                (total, included),
                (pair_total, pair_included),
                "commands and skills are the same array's length"
            );
        }
    }

    /// Legacy's `:535` zeroed tally is unreachable in effect: the same guard that
    /// produces it also returns `slashCommandTokens: 0`, and the block is emitted
    /// only above zero tokens (`:1360`). A nonzero input must therefore vanish
    /// with no Skill tool — a zero that could never render is not a tally.
    ///
    /// (The complementary direction — Skill tool present, block renders the
    /// caller's numbers — is already pinned by
    /// [`slash_command_block_gates_on_its_own_count`], which is why nothing is
    /// repeated here. Note that the gate is on the TOKEN count, not on tool
    /// presence alone: with an API counter that returns nothing, even a present
    /// Skill tool yields no block.)
    #[test]
    fn zeroed_tally_cannot_render_alongside_a_missing_skill_tool() {
        let mut inputs = panel_inputs(&no_count);
        inputs
            .tools
            .retain(|t| !SKILL_TOOL_NAMES.contains(&t.name.as_str()));
        inputs.total_commands = 5;
        inputs.included_commands = 3;
        let d = analyze_context(&inputs);
        assert!(
            d.slash_commands.is_none(),
            "no Skill tool means no block, whatever the tallies say"
        );
    }

    /// probe6 (`customPromptPanel`): the counted entries are per system-prompt
    /// PART, never per line. Legacy's CUSTOM string carries five lines — a
    /// heading-less preamble, `# Real Heading`, a body line, a bare `######` and
    /// a whitespace-only line — and still contributed ONE entry, because the
    /// `:285` filter tests `content.length > 0` on the whole part.
    #[test]
    fn system_prompt_entries_are_per_part_not_per_line() {
        let c = vectors()["customPromptPanel"].clone();
        let custom = "preamble line with no heading at all, and it is definitely longer than forty characters\n# Real Heading\nbody of the section\n######\n   ";
        let append = "## Appended section heading   \nmore text";
        assert_eq!(
            custom.split('\n').count(),
            5,
            "the vector is five lines deep"
        );
        // Only '   ' is blank after trimming; '######' is six characters.
        assert_eq!(custom.lines().filter(|l| l.trim().is_empty()).count(), 1);

        let parts = vec![
            SystemPromptPart::prompt(custom),
            SystemPromptPart::prompt(append),
        ];
        let calls = std::cell::Cell::new(0usize);
        let f = |_: &ApiCountRequest| {
            calls.set(calls.get() + 1);
            Some(1000i64)
        };
        let (total, sections) =
            count_system_tokens(&parts, SYSTEM_PROMPT_DYNAMIC_BOUNDARY, Some(&f));
        let want_entries = c["systemPromptEntries"].as_i64().unwrap() as usize;
        assert_eq!(sections.len(), want_entries, "one entry per non-empty part");
        assert_eq!(
            calls.get(),
            want_entries,
            "legacy made one count call per entry"
        );
        assert_eq!(total, want_entries as i64 * 1000);
        assert_eq!(
            sections[0].name, "Real Heading",
            "first heading wins, not first line"
        );
    }

    /// The probe6 panel end-to-end: adding the Skill tool changes the tool
    /// roster by one, and the request count plus every row must match what the
    /// real function reported.
    #[test]
    fn custom_prompt_panel_matches_legacy_including_skill_tool() {
        let c = vectors()["customPromptPanel"].clone();
        // Cell, not a plain usize: the seam is `&dyn Fn`, and a closure that
        // mutates a captured variable is only FnMut.
        let calls = std::cell::Cell::new(0usize);
        let counter = |_: &ApiCountRequest| {
            calls.set(calls.get() + 1);
            Some(1000i64)
        };
        let mut inputs = panel_inputs(&counter);
        inputs.system_prompt_parts = vec![
            SystemPromptPart::prompt(
                "preamble line with no heading at all, and it is definitely longer than forty characters\n# Real Heading\nbody of the section\n######\n   ",
            ),
            SystemPromptPart::prompt("## Appended section heading   \nmore text"),
        ];
        inputs.tools.push(BreakdownTool::new(
            "Skill",
            false,
            "invoke a skill",
            serde_json::json!({"type":"object","properties":{"skill":{"type":"string"}}}),
        ));
        let data = analyze_context(&inputs);

        let got: Vec<(&str, i64)> = data
            .categories
            .iter()
            .map(|x| (x.name.as_str(), x.tokens))
            .collect();
        let want: Vec<(&str, i64)> = c["categories"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| (x["name"].as_str().unwrap(), x["tokens"].as_i64().unwrap()))
            .collect();
        assert_eq!(
            got, want,
            "categories with a custom system prompt + Skill tool"
        );
        assert_eq!(
            calls.get(),
            ui(&c["countCalls"]),
            "same number of count requests legacy made"
        );
        assert_eq!(data.total_tokens, c["totalTokens"].as_i64().unwrap());
        assert_eq!(data.percentage, c["percentage"].as_i64().unwrap());
        assert_eq!(data.grid_rows.len(), ui(&c["grid"]["rows"]));
        assert_eq!(
            data.grid_rows.iter().map(|r| r.len()).sum::<usize>(),
            ui(&c["grid"]["total"])
        );
        let sc = data
            .slash_commands
            .expect("the Skill tool makes slashCommands visible");
        let want_sc = c["slashCommands"].clone();
        assert_eq!(sc.tokens, want_sc["tokens"].as_i64().unwrap());
        assert_eq!(
            sc.total_commands,
            want_sc["totalCommands"].as_i64().unwrap()
        );
        // Three built-in tools share the ONE bulk call, so System tools is still
        // 1000 and the extra tool moved no category total.
        assert_eq!(
            data.categories
                .iter()
                .find(|x| x.name == "System tools")
                .unwrap()
                .tokens,
            1000
        );
    }

    /// `:1100` + `:1193` — the usage sum skips deferred rows, and (because
    /// legacy computes it *before* pushing Free space) must not include it.
    /// [`actual_usage`] is the "recompute from a finished list" form, so it has
    /// to drop Free space too.
    #[test]
    fn actual_usage_skips_deferred_and_free_space_rows() {
        let row = |name: &str, tokens: i64, deferred: bool| ContextCategory {
            name: name.into(),
            tokens,
            color: "inactive".into(),
            is_deferred: deferred,
        };
        let cats = vec![
            row("System prompt", 100, false),
            row("MCP tools (deferred)", 999, true),
            row("Messages", 50, false),
            row(FREE_SPACE_CATEGORY_NAME, 1234, false),
        ];
        assert_eq!(actual_usage(&cats), 150);
        // ... and matches what analyze_context computed for the real list.
        let data = analyze_context(&panel_inputs(&count_1000));
        assert_eq!(actual_usage(&data.categories), data.total_tokens);
    }

    /// Constants legacy depends on, re-pinned from the source it imports.
    #[test]
    fn constants_match_the_legacy_literals() {
        assert_eq!(TOOL_TOKEN_COUNT_OVERHEAD, 500);
        assert_eq!(AUTOCOMPACT_BUFFER_TOKENS, 13_000);
        assert_eq!(MANUAL_COMPACT_BUFFER_TOKENS, 3_000);
        assert_eq!(RESERVED_CATEGORY_NAME, "Autocompact buffer");
        assert_eq!(MANUAL_COMPACT_BUFFER_NAME, "Compact buffer");
        assert_eq!(FREE_SPACE_CATEGORY_NAME, "Free space");
        assert_eq!(SKILLS_CATEGORY_NAME, "Skills");
        assert_eq!(
            SYSTEM_PROMPT_DYNAMIC_BOUNDARY,
            "__SYSTEM_PROMPT_DYNAMIC_BOUNDARY__"
        );
        // :1133 buffer = contextWindow - (effectiveWindow - 13000), so with the
        // effective window 13k under the raw window the row is exactly 13000.
        let f = |_: &ApiCountRequest| Some(1000i64);
        let mut inputs = panel_inputs(&f);
        inputs.context_window = 167_000 + 13_000;
        inputs.auto_compact_threshold = Some(167_000);
        let d = analyze_context(&inputs);
        assert_eq!(
            d.categories
                .iter()
                .find(|c| c.name == RESERVED_CATEGORY_NAME)
                .unwrap()
                .tokens,
            AUTOCOMPACT_BUFFER_TOKENS
        );
    }

    /// The live-history mapping both `/context` consumers share: system turns
    /// are skipped, `tool_use` names survive (they drive the deferred split),
    /// and an image block is dropped rather than serialized into a shape the
    /// analyzer would mis-estimate.
    #[test]
    fn rich_history_maps_blocks_and_loaded_tool_names() {
        use crate::api::{ContentBlock, RichMessage};
        let history = vec![
            RichMessage::user("hello"),
            RichMessage {
                role: "assistant".into(),
                content: vec![
                    ContentBlock::ToolUse(crate::tools::ToolCall {
                        id: "call-1".into(),
                        name: "Bash".into(),
                        input: serde_json::json!({"command": "ls"}),
                    }),
                    ContentBlock::Text("done".into()),
                    ContentBlock::Image("data:image/png;base64,AA".into()),
                ],
                is_meta: None,
            },
            RichMessage {
                role: "system".into(),
                content: vec![ContentBlock::Text("meta".into())],
                is_meta: None,
            },
        ];
        let messages = messages_from_rich(&history);
        assert_eq!(messages.len(), 2, "the system turn has no legacy branch");
        assert_eq!(messages[0].role, MessageRole::User);
        assert_eq!(messages[0].string_content, None);
        assert_eq!(messages[0].blocks.len(), 1);
        assert!(matches!(messages[0].blocks[0], BreakdownBlock::Other(_)));
        assert_eq!(messages[1].role, MessageRole::Assistant);
        assert_eq!(messages[1].blocks.len(), 2, "Image must be dropped");
        assert!(matches!(
            messages[1].blocks[0],
            BreakdownBlock::ToolUse { .. }
        ));
        assert!(matches!(messages[1].blocks[1], BreakdownBlock::Other(_)));

        assert_eq!(
            loaded_tool_names_from_rich(&history),
            vec!["Bash".to_owned()]
        );
    }

    /// A `tool_result` whose real payload lives in `content_blocks` must reach
    /// the analyzer as the ARRAY `content` the provider sends, not as the short
    /// `content` summary. Regression: the mapping always used the summary, so a
    /// block-array result (a `FileRead` image, an MCP array reply) counted as a
    /// dozen tokens in the API-backed Messages category.
    #[test]
    fn rich_history_preserves_tool_result_content_blocks() {
        use crate::api::{ContentBlock, RichMessage};
        use crate::tools::ToolResult;

        let blocks = vec![serde_json::json!({"type": "text", "text": "x".repeat(4_000)})];
        let array_result = ToolResult::blocks("call-array", "[file body follows]", blocks.clone());
        let text_result = ToolResult::success("call-text", "plain body");
        let history = vec![RichMessage::tool_results([array_result, text_result])];

        let messages = messages_from_rich(&history);
        assert_eq!(messages.len(), 1);
        match &messages[0].blocks[0] {
            BreakdownBlock::ToolResult { content, .. } => {
                assert_eq!(
                    content,
                    &Some(Value::Array(blocks)),
                    "the wire array, not the summary string"
                );
            }
            other => panic!("expected a tool_result block, got {other:?}"),
        }
        match &messages[0].blocks[1] {
            BreakdownBlock::ToolResult { content, .. } => {
                assert_eq!(content, &Some(Value::String("plain body".to_owned())));
            }
            other => panic!("expected a string-content tool_result, got {other:?}"),
        }

        // The local estimate now sees the 4k-character body instead of the
        // summary, so the regression cannot silently return.
        let explanation = approximate_message_breakdown(&messages);
        assert!(
            explanation.tool_result_tokens >= rough_tokens(&"x".repeat(4_000)),
            "the block body must be counted: {:?}",
            explanation.tool_result_tokens
        );
    }

    /// `getCurrentUsage` (`tokens.ts:138-157`): the newest usage wins, cache
    /// buckets default to 0, and no usage is null rather than a zero object.
    #[test]
    fn api_usage_from_usage_matches_get_current_usage() {
        let usage = serde_json::json!({
            "input_tokens": 10,
            "output_tokens": 7,
            "cache_creation_input_tokens": 5,
            "cache_read_input_tokens": 100,
        });
        assert_eq!(
            api_usage_from_usage(&usage),
            Some(ApiUsage {
                input_tokens: 10,
                output_tokens: 7,
                cache_creation_input_tokens: 5,
                cache_read_input_tokens: 100,
            })
        );
        let no_cache = serde_json::json!({"input_tokens": 3});
        assert_eq!(
            api_usage_from_usage(&no_cache),
            Some(ApiUsage {
                input_tokens: 3,
                output_tokens: 0,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
            })
        );
        // OpenAI-family spelling of the same buckets.
        let compat = serde_json::json!({
            "prompt_tokens": 11,
            "completion_tokens": 2,
            "cached_tokens": 4,
        });
        assert_eq!(
            api_usage_from_usage(&compat).map(|u| u.input_tokens),
            Some(11)
        );
        assert_eq!(api_usage_from_usage(&serde_json::json!({})), None);
    }

    #[test]
    fn category_and_usage_math_saturates_at_i64_bounds() {
        let totals = CategoryTotals {
            built_in_tool_tokens: i64::MAX,
            skill_frontmatter_tokens: 1,
            mcp_tool_tokens: i64::MAX,
            agent_tokens: i64::MAX,
            claude_md_tokens: i64::MAX,
            message_tokens: i64::MAX,
            ..CategoryTotals::default()
        };
        let categories = build_categories(&totals, false);
        assert_eq!(
            categories
                .iter()
                .find(|category| category.name == "System tools")
                .map(|category| category.tokens),
            Some(i64::MAX - 1),
            "built-in tools minus skills must saturate, not wrap"
        );
        assert_eq!(
            actual_usage(&categories),
            i64::MAX,
            "summing category maxima must saturate"
        );

        let data = analyze_context(&BreakdownInputs {
            context_window: 1,
            auto_compact_enabled: false,
            api_usage: Some(ApiUsage {
                input_tokens: i64::MAX,
                output_tokens: 0,
                cache_creation_input_tokens: i64::MAX,
                cache_read_input_tokens: i64::MAX,
            }),
            ..Default::default()
        });
        assert_eq!(data.total_tokens, i64::MAX);
        assert_eq!(
            data.categories.last().map(|category| category.tokens),
            Some(0),
            "free space cannot underflow below zero"
        );
    }

    #[test]
    fn duplicate_tool_use_ids_use_the_last_map_set_value() {
        let messages = vec![
            BreakdownMessage::blocks(
                MessageRole::Assistant,
                vec![BreakdownBlock::ToolUse {
                    id: "call-1".into(),
                    name: "Bash".into(),
                    input: serde_json::json!({"command": "true"}),
                }],
            ),
            BreakdownMessage::blocks(
                MessageRole::Assistant,
                vec![BreakdownBlock::ToolUse {
                    id: "call-1".into(),
                    name: "Read".into(),
                    input: serde_json::json!({"file_path": "/a"}),
                }],
            ),
            BreakdownMessage::blocks(
                MessageRole::User,
                vec![BreakdownBlock::ToolResult {
                    tool_use_id: Some("call-1".into()),
                    content: Some(Value::String("ok".into())),
                }],
            ),
        ];
        let breakdown = approximate_message_breakdown(&messages);
        let read = breakdown
            .tool_calls_by_type
            .iter()
            .find(|row| row.name == "Read")
            .expect("the last tool_use name wins, as Map.set does");
        assert!(read.result_tokens > 0);
        assert!(
            breakdown
                .tool_calls_by_type
                .iter()
                .find(|row| row.name == "Bash")
                .is_some_and(|row| row.result_tokens == 0)
        );
    }

    #[test]
    fn long_tool_result_sessions_keep_order_without_quadratic_scans() {
        const CALLS: usize = 2_000;
        let mut messages = Vec::with_capacity(CALLS * 2);
        for index in 0..CALLS {
            let id = format!("call-{index}");
            messages.push(BreakdownMessage::blocks(
                MessageRole::Assistant,
                vec![BreakdownBlock::ToolUse {
                    id: id.clone(),
                    name: "Read".into(),
                    input: serde_json::json!({"file_path": format!("/{index}")}),
                }],
            ));
            messages.push(BreakdownMessage::blocks(
                MessageRole::User,
                vec![BreakdownBlock::ToolResult {
                    tool_use_id: Some(id),
                    content: Some(Value::String("x".into())),
                }],
            ));
        }
        let breakdown = approximate_message_breakdown(&messages);
        assert_eq!(breakdown.tool_calls_by_type.len(), 1);
        assert!(breakdown.tool_calls_by_type[0].call_tokens > 0);
        assert!(breakdown.tool_calls_by_type[0].result_tokens > 0);
    }
}
