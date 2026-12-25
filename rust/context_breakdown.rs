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
//! not code points. `JSON.stringify` key order differs from `serde_json` (no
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
                    .map_or_default(|source| source.display_name().to_owned()),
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
    fn tokens(&self) -> i64 {
        // The hot path only needs the serialized wire length, so serialize
        // borrowed fields straight into a UTF-16 counter: this avoids cloning
        // every tool input/result and avoids materializing a second copy of a
        // potentially multi-megabyte result just to divide its length by four.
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

/// Use the same disjoint input buckets as compaction. Chat and Responses
/// include cache hits in their totals, while Anthropic reports separate buckets.
pub(crate) use crate::attachments::{
    ContextUsage as ApiUsage, context_usage_from_usage as api_usage_from_usage,
};

/// Everything `analyzeContextUsage` would otherwise read from the process. Each
/// field names the legacy expression that produces it.
///
/// `Clone` but not `Debug`: `api_count` is a `dyn Fn` trait object, so the
/// struct cannot derive `Debug` and a caller that wants to print the inputs has
/// to do it field by field.
#[derive(Clone)]
#[cfg_attr(test, derive(Default))]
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
    pub context_window: Option<i64>,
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
    /// because that predicate reads a feature flag and the `ToolSearch` name.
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
    pub(crate) api_usage: Option<ApiUsage>,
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
    pub max_tokens: Option<i64>,
    pub raw_max_tokens: Option<i64>,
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
    pub(crate) api_usage: Option<ApiUsage>,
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

    let mut cats = build_categories(&totals, inputs.user_type_ant);
    // The panel measures input only. Use the same total for the heading,
    // percentage and free space, falling back to the category estimate.
    let measured_input = inputs
        .api_usage
        .map(|usage| i64::try_from(usage.total_input_tokens()).unwrap_or(i64::MAX));
    let total_tokens = measured_input.unwrap_or_else(|| actual_usage(&cats));

    // :1112-1147 reserved buffer
    let mut reserved_tokens = 0i64;
    if inputs.context_window.is_none() {
        // No measured model capacity: never invent a reserve or free-space
        // estimate from a guessed default.
    } else if inputs.skip_reserved_buffer {
        // :1128 no buffer row at all — reactive compaction is transparent.
    } else if inputs.auto_compact_enabled {
        if let Some(threshold) = inputs.auto_compact_threshold {
            reserved_tokens = inputs
                .context_window
                .unwrap_or_default()
                .saturating_sub(threshold);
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
    let free_tokens = inputs.context_window.map(|window| {
        window
            .saturating_sub(total_tokens)
            .saturating_sub(reserved_tokens)
            .max(0)
    });
    if let Some(free_tokens) = free_tokens {
        cats.push(ContextCategory {
            name: FREE_SPACE_CATEGORY_NAME.to_owned(),
            tokens: free_tokens,
            color: "promptBorder".to_owned(),
            is_deferred: false,
        });
    }

    let grid_rows = inputs
        .context_window
        .map_or_else(Vec::new, |context_window| {
            build_grid(
                &cats,
                context_window,
                inputs.terminal_width,
                free_tokens.unwrap_or_default(),
                measured_input,
            )
        });

    ContextData {
        percentage: inputs.context_window.map_or(0, |context_window| {
            js_round(total_tokens as f64 / context_window as f64 * 100.0)
        }),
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
    measured_input: Option<i64>,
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
    let append_category = |grid: &mut Vec<GridSquare>, cat: &ContextCategory| {
        let exact = cat.tokens as f64 / context_window as f64 * total_squares as f64;
        let whole = exact.floor();
        let fractional = exact - whole;
        // A count can exceed the context window by orders of magnitude.
        // Only allocate visible squares, retaining the original percentages.
        let remaining = total_squares - grid.len() as i64;
        let percentage = percentage_of_total(cat.tokens);
        for i in 0..squares_for(cat).min(remaining) {
            grid.push(GridSquare {
                color: cat.color.clone(),
                is_filled: true,
                category_name: cat.name.clone(),
                tokens: cat.tokens,
                percentage,
                square_fullness: if (i as f64) == whole && fractional > 0.0 {
                    fractional
                } else {
                    1.0
                },
            });
        }
    };

    let is_reserved = |c: &ContextCategory| {
        c.name == RESERVED_CATEGORY_NAME || c.name == MANUAL_COMPACT_BUFFER_NAME
    };
    let non_deferred: Vec<&ContextCategory> = cats.iter().filter(|c| !c.is_deferred).collect();

    let mut grid = Vec::with_capacity(total_squares as usize);
    for cat in non_deferred
        .iter()
        .copied()
        .filter(|c| !is_reserved(c) && c.name != FREE_SPACE_CATEGORY_NAME)
    {
        append_category(&mut grid, cat);
    }

    // Category estimates can exceed the reported input or cover only part of
    // it. Bound their footprint and fill any gap with generic input squares.
    if let Some(tokens) = measured_input {
        let exact = tokens as f64 / context_window as f64 * total_squares as f64;
        let occupied = js_round(exact).clamp(1, total_squares);
        grid.resize_with(occupied as usize, || GridSquare {
            color: "promptBorder".to_owned(),
            is_filled: true,
            category_name: "Input".to_owned(),
            tokens,
            percentage: percentage_of_total(tokens),
            square_fullness: 1.0,
        });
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
        append_category(&mut grid, cat);
    }

    let mut squares = grid.into_iter();
    (0..grid_height)
        .map(|_| squares.by_ref().take(grid_width as usize).collect())
        .collect()
}

// ===========================================================================
// Markdown rendering (`context-noninteractive.ts`)
// ===========================================================================

/// `formatTokens(count)` (`src/utils/format.ts:133-135`).
///
/// `{notation:'compact', maximumFractionDigits:1}` under `en-US` renders
/// `196`→`196`, `1000`→`1.0K`, `33000`→`33.0K`, `166804`→`166.8K`,
/// `200000`→`200.0K`, `1000000`→`1.0M`. `formatNumber` lowercases and
/// `formatTokens` then removes the first `.0`, giving `1k`, `33k`, `166.8k`,
/// `200k`, `1m` — exactly the cells the legacy probe prints. The
/// `minimumFractionDigits` flip at 1000 (`formatNumber`'s
/// `shouldUseConsistentDecimals`) is invisible after the `.0` strip, so one
/// one-decimal pass is enough.
///
/// `Intl` rounds halves away from zero; `f64::format` rounds to the nearest
/// representable and can tie-to-even. Integer token counts almost never land on
/// an exact half of a compact unit; none of the measured cells do.
pub fn format_token_count(count: i64) -> String {
    let absolute = count.unsigned_abs();
    let (divisor, suffix) = if absolute >= 1_000_000_000_000 {
        (1_000_000_000_000_f64, "t")
    } else if absolute >= 1_000_000_000 {
        (1_000_000_000_f64, "b")
    } else if absolute >= 1_000_000 {
        (1_000_000_f64, "m")
    } else if absolute >= 1_000 {
        (1_000_f64, "k")
    } else {
        return count.to_string();
    };
    format!("{:.1}{suffix}", count as f64 / divisor).replace(".0", "")
}

/// The `> 0`-gated markdown table of [`ContextData`].
///
/// Mirrors legacy's non-interactive renderer, `formatContextAsMarkdownTable`
/// (`src/commands/context/context-noninteractive.ts:106-325`): header, then
/// every category with `tokens > 0` except Free space and the Autocompact
/// buffer (both appended after the loop, `:168-186`), each as
/// `tokens / rawMaxTokens * 100` at one decimal (`:164`). The detail blocks
/// follow in legacy's order — MCP Tools (`:192`), [ANT-ONLY] System Tools
/// (`:203`), [ANT-ONLY] System Prompt Sections (`:218`), Custom Agents
/// (`:233`), Memory Files (`:270`), Skills (`:281`) and the [ANT-ONLY] Message
/// Breakdown (`:292`).
///
/// The ant-only blocks are gated twice: `data.system_tools` /
/// `data.system_prompt_sections` are `Some` only when the producer's
/// `user_type_ant` was true (`analyzeContext.ts:1353-1358`), and the breakdown
/// reads the echoed flag. An external build therefore cannot print one.
///
/// Every token cell goes through [`format_token_count`], legacy's `formatTokens`
/// (`src/utils/format.ts:133-135` → `formatNumber`): `Intl.NumberFormat('en-US',
/// {notation:'compact', maximumFractionDigits:1, minimumFractionDigits: ...})`
/// lowercased, with the first `.0` removed. That is what turns the measured
/// `**Tokens:** 196 / 200k` and `| Free space | 166.8k |` into bytes, so the
/// plain-integer cells this function used to print were a visible divergence
/// (`SL-CTX-TABLES`).
pub fn context_breakdown_render(data: &ContextData) -> String {
    let mut out = String::from("## Context Usage\n\n");
    out += &format!("**Model:** {}  \n", data.model);
    if let Some(raw_max_tokens) = data.raw_max_tokens {
        out += &format!(
            "**Tokens:** {} / {} ({}%)\n\n",
            format_token_count(data.total_tokens),
            format_token_count(raw_max_tokens),
            data.percentage
        );
    } else {
        out += &format!(
            "**Estimated tokens:** {} (model capacity unavailable)\n\n",
            format_token_count(data.total_tokens)
        );
    }
    let visible: Vec<&ContextCategory> = data
        .categories
        .iter()
        .filter(|cat| {
            cat.tokens > 0
                && cat.name != FREE_SPACE_CATEGORY_NAME
                && cat.name != RESERVED_CATEGORY_NAME
        })
        .collect();
    if !visible.is_empty() {
        if data.raw_max_tokens.is_none() {
            out += "### Estimated usage by category (percentages unavailable)\n\n";
            out += "| Category | Estimated tokens |\n|----------|------------------|\n";
            for cat in visible {
                out += &format!("| {} | {} |\n", cat.name, format_token_count(cat.tokens));
            }
            out += "\n";
        } else {
            out += "### Estimated usage by category\n\n";
            out += "| Category | Tokens | Percentage |\n|----------|--------|------------|\n";
            for cat in &visible {
                // legacy: `((cat.tokens / rawMaxTokens) * 100).toFixed(1)`
                // (`context-noninteractive.ts:164`) — unclamped, no NaN guard.
                let percent = cat.tokens as f64 / data.raw_max_tokens.unwrap_or(1) as f64 * 100.0;
                out += &format!(
                    "| {} | {} | {:.1}% |\n",
                    cat.name,
                    format_token_count(cat.tokens),
                    percent
                );
            }
            for name in [FREE_SPACE_CATEGORY_NAME, RESERVED_CATEGORY_NAME] {
                if let Some(cat) = data
                    .categories
                    .iter()
                    .find(|cat| cat.name == name && cat.tokens > 0)
                {
                    let percent =
                        cat.tokens as f64 / data.raw_max_tokens.unwrap_or(1) as f64 * 100.0;
                    out += &format!(
                        "| {} | {} | {:.1}% |\n",
                        cat.name,
                        format_token_count(cat.tokens),
                        percent
                    );
                }
            }
            out += "\n";
        }
    }
    if !data.mcp_tools.is_empty() {
        out += "### MCP Tools\n\n| Tool | Server | Tokens |\n|------|--------|--------|\n";
        for tool in &data.mcp_tools {
            out += &format!(
                "| {} | {} | {} |\n",
                tool.name,
                tool.server_name,
                format_token_count(tool.tokens)
            );
        }
        out += "\n";
    }
    if let Some(tools) = &data.system_tools {
        if !tools.is_empty() {
            out += "### [ANT-ONLY] System Tools\n\n| Tool | Tokens |\n|------|--------|\n";
            for tool in tools {
                out += &format!("| {} | {} |\n", tool.name, format_token_count(tool.tokens));
            }
            out += "\n";
        }
    }
    if let Some(sections) = &data.system_prompt_sections {
        if !sections.is_empty() {
            out += "### [ANT-ONLY] System Prompt Sections\n\n| Section | Tokens |\n|---------|--------|\n";
            for section in sections {
                out += &format!(
                    "| {} | {} |\n",
                    section.name,
                    format_token_count(section.tokens)
                );
            }
            out += "\n";
        }
    }
    if !data.agents.is_empty() {
        out += "### Custom Agents\n\n| Agent Type | Source | Tokens |\n|------------|--------|--------|\n";
        for agent in &data.agents {
            out += &format!(
                "| {} | {} | {} |\n",
                agent.agent_type,
                agent_source_display(&agent.source),
                format_token_count(agent.tokens)
            );
        }
        out += "\n";
    }
    if !data.memory_files.is_empty() {
        out += "### Memory Files\n\n| Type | Path | Tokens |\n|------|------|--------|\n";
        for file in &data.memory_files {
            out += &format!(
                "| {} | {} | {} |\n",
                file.file_type,
                file.path,
                format_token_count(file.tokens)
            );
        }
        out += "\n";
    }
    if let Some(skills) = &data.skills {
        if skills.tokens > 0 && !skills.skill_frontmatter.is_empty() {
            out += "### Skills\n\n| Skill | Source | Tokens |\n|-------|--------|--------|\n";
            for skill in &skills.skill_frontmatter {
                out += &format!(
                    "| {} | {} | {} |\n",
                    skill.name,
                    skill.source,
                    format_token_count(skill.tokens)
                );
            }
            out += "\n";
        }
    }
    if data.user_type_ant {
        out += "### [ANT-ONLY] Message Breakdown\n\n| Category | Tokens |\n|----------|--------|\n";
        out += &format!(
            "| Tool calls | {} |\n| Tool results | {} |\n| Attachments | {} |\n\
             | Assistant messages (non-tool) | {} |\n| User messages (non-tool-result) | {} |\n\n",
            format_token_count(data.message_breakdown.tool_call_tokens),
            format_token_count(data.message_breakdown.tool_result_tokens),
            format_token_count(data.message_breakdown.attachment_tokens),
            format_token_count(data.message_breakdown.assistant_message_tokens),
            format_token_count(data.message_breakdown.user_message_tokens),
        );
        if !data.message_breakdown.tool_calls_by_type.is_empty() {
            out += "#### Top Tools\n\n| Tool | Call Tokens | Result Tokens |\n|------|-------------|---------------|\n";
            for tool in &data.message_breakdown.tool_calls_by_type {
                out += &format!(
                    "| {} | {} | {} |\n",
                    tool.name,
                    format_token_count(tool.call_tokens),
                    format_token_count(tool.result_tokens)
                );
            }
            out += "\n";
        }
        if !data.message_breakdown.attachments_by_type.is_empty() {
            out += "#### Top Attachments\n\n| Attachment | Tokens |\n|------------|--------|\n";
            for attachment in &data.message_breakdown.attachments_by_type {
                out += &format!(
                    "| {} | {} |\n",
                    attachment.name,
                    format_token_count(attachment.tokens)
                );
            }
            out += "\n";
        }
    }
    out
}

/// Legacy's Custom Agents source column (`context-noninteractive.ts:249-271`).
///
/// Unknown values pass through verbatim, matching that switch's `default` arm.
/// Note this table spells `policySettings` as `Policy`, while the Skills table
/// reuses `getSourceDisplayName`, which calls it `Managed`; the two legacy
/// tables genuinely differ.
pub fn agent_source_display(source: &str) -> &str {
    match source {
        "projectSettings" => "Project",
        "userSettings" => "User",
        "localSettings" => "Local",
        "flagSettings" => "Flag",
        "policySettings" => "Policy",
        "plugin" => "Plugin",
        "built-in" => "Built-in",
        other => other,
    }
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn panel_with_usage(usage: Value) -> ContextData {
        analyze_context(&BreakdownInputs {
            context_window: Some(10_000),
            auto_compact_enabled: true,
            auto_compact_threshold: Some(9_000),
            api_usage: api_usage_from_usage(&usage),
            api_count: Some(&|request| {
                (request.purpose == ApiCountPurpose::Messages).then_some(1_500)
            }),
            ..Default::default()
        })
    }

    fn free_space(data: &ContextData) -> i64 {
        data.categories
            .iter()
            .find(|category| category.name == FREE_SPACE_CATEGORY_NAME)
            .unwrap()
            .tokens
    }

    fn free_squares(data: &ContextData) -> usize {
        data.grid_rows
            .iter()
            .flatten()
            .filter(|square| square.category_name == FREE_SPACE_CATEGORY_NAME)
            .count()
    }

    #[test]
    fn context_counts_cached_chat_and_responses_input_once() {
        for usage in [
            json!({
                "prompt_tokens": 4_200, "completion_tokens": 111, "cached_tokens": 3_000,
                "prompt_tokens_details": {"cached_tokens": 3_000}
            }),
            json!({
                "input_tokens": 4_200, "output_tokens": 111, "cached_tokens": 3_000,
                "input_tokens_details": {"cached_tokens": 3_000}
            }),
        ] {
            let data = panel_with_usage(usage);
            assert_eq!(data.total_tokens, 4_200);
            assert_eq!(data.percentage, 42);
            assert_eq!(free_space(&data), 4_800);
            assert_eq!(free_squares(&data), 48);
            assert_eq!(data.api_usage.unwrap().output_tokens, 111);
            assert_eq!(data.api_usage.unwrap().cache_read_input_tokens, 0);
        }
    }

    #[test]
    fn context_keeps_anthropic_input_buckets_and_excludes_output() {
        let data = panel_with_usage(json!({
            "input_tokens": 700, "cache_creation_input_tokens": 500,
            "cache_read_input_tokens": 3_000, "output_tokens": 111
        }));
        assert_eq!(data.total_tokens, 4_200);
        assert_eq!(free_space(&data), 4_800);
        assert_eq!(
            data.api_usage,
            Some(ApiUsage {
                input_tokens: 700,
                cache_creation_input_tokens: 500,
                cache_read_input_tokens: 3_000,
                output_tokens: 111,
            })
        );
        let cached = panel_with_usage(json!({"input_tokens": 0, "cache_read_input_tokens": 700}));
        assert_eq!(cached.total_tokens, 700);
        assert_eq!(free_squares(&cached), 83);
    }

    #[test]
    fn context_uses_category_estimate_for_missing_or_empty_input() {
        for usage in [
            json!({"output_tokens": 100, "cached_tokens": 900}),
            json!({"input_tokens": 0, "output_tokens": 100}),
            json!({"prompt_tokens": -1, "completion_tokens": 100}),
        ] {
            let data = panel_with_usage(usage);
            assert_eq!(data.api_usage, None);
            assert_eq!(data.total_tokens, 1_500);
            assert_eq!(data.percentage, 15);
            assert_eq!(free_space(&data), 7_500);
        }
    }

    #[test]
    fn context_saturates_oversized_provider_input() {
        let data =
            panel_with_usage(json!({"input_tokens": u64::MAX, "cache_read_input_tokens": 1}));
        assert_eq!(data.total_tokens, i64::MAX);
        assert_eq!(free_space(&data), 0);
        assert_eq!(free_squares(&data), 0);
    }

    fn minimal_context_data() -> ContextData {
        ContextData {
            categories: Vec::new(),
            total_tokens: 196,
            max_tokens: Some(200_000),
            raw_max_tokens: Some(200_000),
            percentage: 0,
            grid_rows: Vec::new(),
            model: "claude-sonnet-4-5".to_owned(),
            memory_files: Vec::new(),
            mcp_tools: Vec::new(),
            deferred_builtin_tools: None,
            system_tools: None,
            system_prompt_sections: None,
            agents: Vec::new(),
            slash_commands: None,
            skills: None,
            auto_compact_threshold: None,
            is_auto_compact_enabled: false,
            message_breakdown: MessageBreakdown::default(),
            api_usage: None,
            user_type_ant: false,
        }
    }

    #[test]
    fn grid_bounds_oversized_counts_and_keeps_category_order() {
        let category = |name: &str, tokens| ContextCategory {
            name: name.into(),
            tokens,
            color: "prompt".into(),
            is_deferred: false,
        };
        for overflow in ["Messages", RESERVED_CATEGORY_NAME] {
            let cats = [category("System prompt", 2), category(overflow, i64::MAX)];
            let rows = build_grid(&cats, 25, Some(40), 0, None);
            assert_eq!(rows.len(), 5);
            assert!(rows.iter().all(|row| row.len() == 5));
            for (index, cell) in rows.iter().flatten().enumerate() {
                let expected = if index < 2 { &cats[0] } else { &cats[1] };
                assert_eq!(cell.category_name, expected.name);
                assert_eq!(cell.tokens, expected.tokens);
            }
        }
    }

    #[test]
    fn format_token_count_handles_units_and_boundaries() {
        assert_eq!(format_token_count(0), "0");
        assert_eq!(format_token_count(196), "196");
        assert_eq!(format_token_count(999), "999");
        assert_eq!(format_token_count(-42), "-42");
        assert_eq!(format_token_count(1_000), "1k");
        assert_eq!(format_token_count(-1_500), "-1.5k");
        assert_eq!(format_token_count(33_000), "33k");
        assert_eq!(format_token_count(166_804), "166.8k");
        assert_eq!(format_token_count(200_000), "200k");
        assert_eq!(format_token_count(1_000_000), "1m");
        assert_eq!(format_token_count(1_540_000), "1.5m");
        assert_eq!(format_token_count(1_000_000_000), "1b");
        assert_eq!(format_token_count(2_340_000_000), "2.3b");
        assert_eq!(format_token_count(1_000_000_000_000), "1t");
        assert_eq!(format_token_count(1_500_000_000_000), "1.5t");
    }

    #[test]
    fn agent_source_display_maps_known_sources_and_passes_unknown_verbatim() {
        assert_eq!(agent_source_display("projectSettings"), "Project");
        assert_eq!(agent_source_display("userSettings"), "User");
        assert_eq!(agent_source_display("localSettings"), "Local");
        assert_eq!(agent_source_display("flagSettings"), "Flag");
        assert_eq!(agent_source_display("policySettings"), "Policy");
        assert_eq!(agent_source_display("plugin"), "Plugin");
        assert_eq!(agent_source_display("built-in"), "Built-in");
        assert_eq!(agent_source_display("customSource"), "customSource");
        assert_eq!(agent_source_display(""), "");
    }

    #[test]
    fn context_breakdown_render_minimal_omits_empty_sections() {
        let mut data = minimal_context_data();
        // Zero-token categories and standalone Free space / Reserved rows must
        // not trigger the category table when no regular >0 category exists.
        data.categories = vec![
            ContextCategory {
                name: "System prompt".to_owned(),
                tokens: 0,
                color: "prompt".to_owned(),
                is_deferred: false,
            },
            ContextCategory {
                name: FREE_SPACE_CATEGORY_NAME.to_owned(),
                tokens: 166_804,
                color: "promptBorder".to_owned(),
                is_deferred: false,
            },
            ContextCategory {
                name: RESERVED_CATEGORY_NAME.to_owned(),
                tokens: 33_000,
                color: "warning".to_owned(),
                is_deferred: false,
            },
        ];
        data.skills = Some(SkillInfo {
            total_skills: 1,
            included_skills: 1,
            tokens: 0,
            skill_frontmatter: vec![SkillFrontmatterRow {
                name: "zero-skill".to_owned(),
                source: "User".to_owned(),
                tokens: 0,
            }],
        });
        data.system_tools = Some(Vec::new());
        data.system_prompt_sections = Some(Vec::new());

        let rendered = context_breakdown_render(&data);
        assert_eq!(
            rendered,
            "## Context Usage\n\n**Model:** claude-sonnet-4-5  \n**Tokens:** 196 / 200k (0%)\n\n"
        );
    }

    #[test]
    fn unknown_window_context_report_never_fabricates_200k() {
        let mut data = minimal_context_data();
        data.model = "gateway/model-without-published-window".into();
        data.total_tokens = 20_500;
        data.max_tokens = None;
        data.raw_max_tokens = None;
        data.percentage = 0;
        data.categories.clear();

        let rendered = context_breakdown_render(&data);
        assert!(rendered.contains("**Estimated tokens:** 20.5k (model capacity unavailable)"));
        assert!(!rendered.contains("200k"));
    }

    #[test]
    fn context_breakdown_render_orders_categories_and_non_ant_sections() {
        let mut data = minimal_context_data();
        data.total_tokens = 12_500;
        data.percentage = 6;
        // Put Free space and Autocompact buffer before regular categories to
        // confirm they are appended after visible regular rows.
        data.categories = vec![
            ContextCategory {
                name: RESERVED_CATEGORY_NAME.to_owned(),
                tokens: 33_000,
                color: "warning".to_owned(),
                is_deferred: false,
            },
            ContextCategory {
                name: FREE_SPACE_CATEGORY_NAME.to_owned(),
                tokens: 154_500,
                color: "promptBorder".to_owned(),
                is_deferred: false,
            },
            ContextCategory {
                name: "System prompt".to_owned(),
                tokens: 2_500,
                color: "prompt".to_owned(),
                is_deferred: false,
            },
            ContextCategory {
                name: "Empty bucket".to_owned(),
                tokens: 0,
                color: "muted".to_owned(),
                is_deferred: false,
            },
            ContextCategory {
                name: "Messages".to_owned(),
                tokens: 10_000,
                color: "messages".to_owned(),
                is_deferred: false,
            },
        ];
        data.mcp_tools = vec![McpToolDetail {
            name: "mcp__srv__query".to_owned(),
            server_name: "srv".to_owned(),
            tokens: 1_200,
            is_loaded: true,
        }];
        data.agents = vec![
            AgentDetail {
                agent_type: "reviewer".to_owned(),
                source: "policySettings".to_owned(),
                tokens: 450,
            },
            AgentDetail {
                agent_type: "custom".to_owned(),
                source: "vendor".to_owned(),
                tokens: 1_000,
            },
        ];
        data.memory_files = vec![MemoryFileDetail {
            path: "CLAUDE.md".to_owned(),
            file_type: "Project".to_owned(),
            tokens: 800,
        }];
        data.skills = Some(SkillInfo {
            total_skills: 1,
            included_skills: 1,
            tokens: 320,
            skill_frontmatter: vec![SkillFrontmatterRow {
                name: "lint".to_owned(),
                source: "Managed".to_owned(),
                tokens: 320,
            }],
        });

        let rendered = context_breakdown_render(&data);
        assert!(rendered.contains("**Tokens:** 12.5k / 200k (6%)\n\n"));
        let expected_categories = concat!(
            "### Estimated usage by category\n\n",
            "| Category | Tokens | Percentage |\n",
            "|----------|--------|------------|\n",
            "| System prompt | 2.5k | 1.2% |\n",
            "| Messages | 10k | 5.0% |\n",
            "| Free space | 154.5k | 77.2% |\n",
            "| Autocompact buffer | 33k | 16.5% |\n\n",
        );
        assert!(rendered.contains(expected_categories), "{rendered}");
        assert!(!rendered.contains("Empty bucket"));
        assert!(rendered.contains(
            "### MCP Tools\n\n| Tool | Server | Tokens |\n|------|--------|--------|\n| mcp__srv__query | srv | 1.2k |\n\n"
        ));
        assert!(rendered.contains(
            "### Custom Agents\n\n| Agent Type | Source | Tokens |\n|------------|--------|--------|\n| reviewer | Policy | 450 |\n| custom | vendor | 1k |\n\n"
        ));
        assert!(rendered.contains(
            "### Memory Files\n\n| Type | Path | Tokens |\n|------|------|--------|\n| Project | CLAUDE.md | 800 |\n\n"
        ));
        assert!(rendered.contains(
            "### Skills\n\n| Skill | Source | Tokens |\n|-------|--------|--------|\n| lint | Managed | 320 |\n\n"
        ));
        assert!(!rendered.contains("[ANT-ONLY]"));
    }

    #[test]
    fn context_breakdown_render_includes_ant_only_sections_when_enabled() {
        let mut data = minimal_context_data();
        data.user_type_ant = true;
        data.system_tools = Some(vec![NamedTokens {
            name: "Bash".to_owned(),
            tokens: 2_000,
        }]);
        data.system_prompt_sections = Some(vec![NamedTokens {
            name: "Intro".to_owned(),
            tokens: 1_500,
        }]);
        data.message_breakdown = MessageBreakdown {
            tool_call_tokens: 1_100,
            tool_result_tokens: 4_500,
            attachment_tokens: 300,
            assistant_message_tokens: 2_000,
            user_message_tokens: 900,
            tool_calls_by_type: vec![ToolTypeTokens {
                name: "Read".to_owned(),
                call_tokens: 200,
                result_tokens: 3_000,
            }],
            attachments_by_type: vec![NamedTokens {
                name: "file".to_owned(),
                tokens: 300,
            }],
            total_tokens_api: 8_800,
        };

        let rendered = context_breakdown_render(&data);
        assert!(rendered.contains(
            "### [ANT-ONLY] System Tools\n\n| Tool | Tokens |\n|------|--------|\n| Bash | 2k |\n\n"
        ));
        assert!(rendered.contains(
            "### [ANT-ONLY] System Prompt Sections\n\n| Section | Tokens |\n|---------|--------|\n| Intro | 1.5k |\n\n"
        ));
        assert!(rendered.contains(concat!(
            "### [ANT-ONLY] Message Breakdown\n\n",
            "| Category | Tokens |\n",
            "|----------|--------|\n",
            "| Tool calls | 1.1k |\n",
            "| Tool results | 4.5k |\n",
            "| Attachments | 300 |\n",
            "| Assistant messages (non-tool) | 2k |\n",
            "| User messages (non-tool-result) | 900 |\n\n",
            "#### Top Tools\n\n",
            "| Tool | Call Tokens | Result Tokens |\n",
            "|------|-------------|---------------|\n",
            "| Read | 200 | 3k |\n\n",
            "#### Top Attachments\n\n",
            "| Attachment | Tokens |\n",
            "|------------|--------|\n",
            "| file | 300 |\n\n",
        )));
    }
}
