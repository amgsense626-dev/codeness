//! Provider-specific JSON encoding and normalization. The HTTP layer never interprets rich frames.
use std::collections::BTreeMap;
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::{
    ContentBlock, InvalidProviderToolArguments, Message, ProviderTurn, RichEvent, RichMessage, RichOptions, SseFrame,
    SseFrameAction, TurnStatus, provider_sse_error, update_usage,
};
use crate::{
    provider_types::ApiFormat,
    tools::{ToolCall, ToolDefinition},
};

// `ProviderKind` now lives in `provider_types` so config and api both depend
// on the shared module instead of on each other (api ↔ config cycle break).
pub use crate::provider_types::ProviderKind;

/// How the transport authenticates one provider request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthScheme {
    /// `x-api-key: <key>` plus `anthropic-version`.
    AnthropicApiKey,
    /// `authorization: Bearer <key>` plus the Anthropic OAuth beta header.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    AnthropicBearer,
    /// `authorization: Bearer <key>`.
    Bearer,
    /// `x-goog-api-key: <key>`.
    GoogleApiKey,
    /// Credentials come from a [`RequestSigner`], not from a static key.
    Signed,
}

/// Everything a signer needs to authorize one provider request.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SigningRequest<'a> {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub method: &'a str,
    pub host: &'a str,
    pub path: &'a str,
    pub region: Option<&'a str>,
    pub service: Option<&'a str>,
}

/// Signing/authorization interface for providers whose credentials are not a
/// static API key (Bedrock SigV4, Vertex OAuth). The transport owns the HTTP
/// request; a signer supplies only the `authorization` header value.
pub trait RequestSigner: Sync + Send {
    /// Short name used in errors, e.g. `bearer-token`.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn name(&self) -> &'static str;
    /// `authorization` header value for one request. `payload` is the exact
    /// serialized JSON body that will be sent.
    fn authorization(&self, request: &SigningRequest<'_>, payload: &[u8]) -> Result<String>;
}

/// Pre-issued bearer token. Bedrock API keys and Vertex access tokens both
/// arrive as an opaque bearer string, so one signer covers both.
pub struct StaticTokenSigner {
    token: String,
}

impl StaticTokenSigner {
    pub fn new(token: impl Into<String>) -> Result<Self> {
        let token = token.into();
        if token.trim().is_empty() {
            bail!("signer token cannot be empty");
        }
        Ok(Self { token })
    }
}

impl RequestSigner for StaticTokenSigner {
    fn name(&self) -> &'static str {
        "bearer-token"
    }

    fn authorization(&self, _request: &SigningRequest<'_>, _payload: &[u8]) -> Result<String> {
        Ok(format!("Bearer {}", self.token))
    }
}

pub trait ProviderAdapter: Sync {
    fn path(&self) -> &'static str;
    fn kind(&self) -> ProviderKind;
    fn auth_scheme(&self) -> AuthScheme;
    /// Path appended after the API version segment. Defaults to [`Self::path`].
    fn endpoint_path(&self, model: &str, stream: bool) -> Result<String> {
        let _ = (model, stream);
        Ok(self.path().to_owned())
    }
    /// Version segment inserted between the base path and the endpoint path.
    /// `None` means the configured base URL already carries its version.
    fn version_prefix(&self) -> Option<&'static str> {
        Some("v1")
    }
    /// Query string for the endpoint, without the leading `?`.
    fn endpoint_query(&self, stream: bool) -> Option<String> {
        let _ = stream;
        None
    }
    fn body(
        &self,
        model: &str,
        max_tokens: u32,
        messages: &[Message],
        stream: bool,
    ) -> Result<Value>;
    fn text(&self, response: &Value) -> Result<String>;
    /// The source-aware body builder. `query_source` is legacy's
    /// `options.querySource` (`src/services/api/claude.ts:691`), the value both
    /// cache-breakpoint builders consume: `addCacheBreakpoints(..., querySource)`
    /// for the single message marker (`:3201-3240`, reaching
    /// `userMessageToMessageParam` / `assistantMessageToMessageParam` at `:598`
    /// / `:643`) and `buildSystemPromptBlocks(..., { querySource })` for the
    /// system blocks (`:3351-3374`). It is an input to `cache_control.ttl`
    /// (`getCacheControl`, `:364-380`), so a body built without it can never
    /// carry the 1h TTL even when the user and the allowlist both qualify.
    fn rich_body_with_source(
        &self,
        model: &str,
        max_tokens: u32,
        messages: &[RichMessage],
        options: &RichOptions,
        stream: bool,
        query_source: Option<&str>,
    ) -> Result<Value>;
    /// The source-less entry point: legacy's `querySource === undefined` exit
    /// in `should1hCacheTTL` (`src/services/api/claude.ts:433`), which can
    /// never match the allowlist and therefore always resolves to the 5m
    /// marker. Provided so the transport's existing `rich_body` callers keep
    /// compiling; every production request site should call
    /// [`Self::rich_body_with_source`] with the source it actually has.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn rich_body(
        &self,
        model: &str,
        max_tokens: u32,
        messages: &[RichMessage],
        options: &RichOptions,
        stream: bool,
    ) -> Result<Value> {
        self.rich_body_with_source(
            model,
            max_tokens,
            messages,
            options,
            stream,
            PromptCacheGates::NO_QUERY_SOURCE,
        )
    }
    fn turn(&self, response: &Value) -> Result<ProviderTurn>;
}
struct Anthropic;
struct Chat;
struct Responses;
struct Gemini;
struct Bedrock;
struct Vertex;
static ANTHROPIC: Anthropic = Anthropic;
static CHAT: Chat = Chat;
static RESPONSES: Responses = Responses;
static GEMINI: Gemini = Gemini;
static BEDROCK: Bedrock = Bedrock;
static VERTEX: Vertex = Vertex;

/// Anthropic Messages version strings pinned by the cloud provider SDKs.
const BEDROCK_ANTHROPIC_VERSION: &str = "bedrock-2023-05-31";
const VERTEX_ANTHROPIC_VERSION: &str = "vertex-2023-10-16";

#[cfg(test)]
use crate::agents::{
    bedrock_apply_region_prefix, bedrock_extract_model_id_from_arn,
    bedrock_inherit_parent_region_prefix, bedrock_is_foundation_model, bedrock_region_prefix,
};

/// Gemini content-block indices are offset above every real block index so a
/// stream that mixes text, tool calls and thoughts never collides.
const GEMINI_TOOL_INDEX_BASE: usize = 1_000_000;

pub fn adapter_for(kind: ProviderKind) -> &'static dyn ProviderAdapter {
    match kind {
        ProviderKind::Anthropic => &ANTHROPIC,
        ProviderKind::OpenAiChat => &CHAT,
        ProviderKind::OpenAiResponses => &RESPONSES,
        ProviderKind::Gemini => &GEMINI,
        ProviderKind::Bedrock => &BEDROCK,
        ProviderKind::Vertex => &VERTEX,
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn adapter(format: ApiFormat) -> &'static dyn ProviderAdapter {
    adapter_for(ProviderKind::from_format(format))
}

fn nonempty(text: String) -> Result<String> {
    if text.is_empty() {
        bail!("unsupported provider response: missing provider text content");
    }
    Ok(text)
}
fn schema(tool: &ToolDefinition) -> Result<(&str, &str, &Value)> {
    if tool.name.is_empty() || !tool.input_schema.is_object() {
        bail!("tool definition requires a name and object input_schema");
    }
    Ok((&tool.name, &tool.description, &tool.input_schema))
}

fn function_schemas(tools: &[ToolDefinition], chat: bool) -> Result<Vec<Value>> {
    tools
        .iter()
        .map(|tool| {
            let (name, original, parameters) = schema(tool)?;
            let description = tool.function_description.as_deref().unwrap_or(original);
            Ok(if chat {
                json!({"type":"function", "function":{"name":name, "description":description, "parameters":parameters}})
            } else {
                json!({"type":"function", "name":name, "description":description, "parameters":parameters})
            })
        })
        .collect()
}

fn choice(options: &RichOptions, kind: ProviderKind) -> Result<Option<Value>> {
    let Some(value) = options.tool_choice.as_deref() else {
        return Ok(None);
    };
    if options.tools.is_empty() && value != "none" {
        bail!("tool_choice requires tools");
    }
    let mapped = match (kind, value) {
        (ProviderKind::Gemini, "auto") => json!({"functionCallingConfig":{"mode":"AUTO"}}),
        (ProviderKind::Gemini, "none") => json!({"functionCallingConfig":{"mode":"NONE"}}),
        (ProviderKind::Gemini, "required") => json!({"functionCallingConfig":{"mode":"ANY"}}),
        (ProviderKind::Gemini, name) => {
            json!({"functionCallingConfig":{"mode":"ANY","allowedFunctionNames":[name]}})
        }
        (kind, "auto") if kind.is_anthropic_messages() => json!({"type":"auto"}),
        (kind, "none") if kind.is_anthropic_messages() => {
            bail!("Anthropic tool_choice none is unsupported; omit tools to disable tools")
        }
        (kind, "required") if kind.is_anthropic_messages() => json!({"type":"any"}),
        (kind, name) if kind.is_anthropic_messages() => json!({"type":"tool","name":name}),
        (ProviderKind::OpenAiChat, "auto" | "none" | "required") => json!(value),
        (ProviderKind::OpenAiChat, name) => json!({"type":"function","function":{"name":name}}),
        (ProviderKind::OpenAiResponses, "auto" | "none" | "required") => json!(value),
        (ProviderKind::OpenAiResponses, name) => json!({"type":"function","name":name}),
        (kind, _) => bail!("unsupported tool_choice for provider {}", kind.as_str()),
    };
    if !matches!(value, "auto" | "none" | "required")
        && !options.tools.iter().any(|v| v.name == value)
    {
        bail!("tool_choice names an undeclared tool");
    }
    Ok(Some(mapped))
}
fn validate_role(role: &str) -> Result<()> {
    if !matches!(role, "system" | "user" | "assistant") {
        bail!("unsupported rich message role: {role}");
    }
    Ok(())
}
fn image_source(url: &str) -> Result<Value> {
    if let Some((mime, data)) = url
        .strip_prefix("data:")
        .and_then(|s| s.split_once(";base64,"))
    {
        if !crate::image_resizer::IMAGE_MEDIA_TYPES.contains(&mime) || data.is_empty() {
            bail!("unsupported image data URL");
        }
        return Ok(json!({"type":"base64","media_type":mime,"data":data}));
    }
    if url.starts_with("https://") {
        Ok(json!({"type":"url","url":url}))
    } else {
        bail!("images require an HTTPS URL or base64 image data URL")
    }
}
/// Legacy `isThinkingBlock` (`src/utils/messages.ts:4776-4780`).
fn is_thinking_block(block: &ContentBlock) -> bool {
    matches!(
        block,
        ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. }
    )
}
/// Keep the existing string/JSON encoding for results without images.
fn compat_tool_result_text(result: &crate::tools::ToolResult) -> String {
    match &result.content_blocks {
        Some(blocks) => crate::json::stringify_js(&Value::Array(blocks.clone())),
        None => result.content.clone(),
    }
}

enum ToolOutputPart {
    Text(String),
    Image(String),
}

/// Tool images originate in Read, notebooks, or MCP. Older MCP transcripts
/// may contain unpadded or URL-safe base64, which the MCP reader also accepts.
fn tool_image_data_url(source: &Value) -> Option<String> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let mime = source["media_type"].as_str()?;
    let data = source["data"].as_str()?;
    if source["type"] != "base64"
        || !crate::image_resizer::IMAGE_MEDIA_TYPES.contains(&mime)
        || data.is_empty()
    {
        return None;
    }
    if STANDARD.decode(data).is_ok() {
        return Some(format!("data:{mime};base64,{data}"));
    }
    let bytes = crate::image_resizer::decode_base64_lenient(data)?;
    (!bytes.is_empty()).then(|| format!("data:{mime};base64,{}", STANDARD.encode(bytes)))
}

fn tool_image_parts(result: &crate::tools::ToolResult) -> Option<Vec<ToolOutputPart>> {
    let blocks = result.content_blocks.as_ref()?;
    let failed = result.is_error || result.error_flag == Some(true);
    let media = |block: &Value| {
        matches!(
            block["type"].as_str(),
            Some("image" | "document" | "audio" | "video")
        )
    };
    if !blocks
        .iter()
        .any(|b| b["type"] == "image" || (failed && media(b)))
    {
        return None;
    }
    let mut parts = Vec::new();
    for block in blocks {
        if failed && media(block) {
            continue;
        }
        parts.push(match (block["type"].as_str(), block["text"].as_str()) {
            (Some("image"), _) => match tool_image_data_url(&block["source"]) {
                Some(url) => ToolOutputPart::Image(url),
                // An external URL supplied by a tool remains readable. The
                // provider need not fetch it merely to acknowledge this call.
                None if block["source"]["type"] == "url" => {
                    ToolOutputPart::Text(crate::json::stringify_js(block))
                }
                None => ToolOutputPart::Text("[Tool returned an unsupported image]".into()),
            },
            (Some("text"), Some(text)) => ToolOutputPart::Text(text.to_owned()),
            _ => ToolOutputPart::Text(crate::json::stringify_js(block)),
        });
    }
    if parts.is_empty() {
        parts.push(ToolOutputPart::Text(
            "The tool failed without a text message.".into(),
        ));
    }
    Some(parts)
}

fn chat_tool_result(result: &crate::tools::ToolResult, user_content: &mut Vec<Value>) -> String {
    let Some(parts) = tool_image_parts(result) else {
        return compat_tool_result_text(result);
    };
    // Chat accepts images in a user message only. The caller emits all linked
    // role=tool messages first. Keep tool-authored captions in the tool role.
    let mut text = Vec::new();
    let mut image_index = 0;
    for part in parts {
        match part {
            ToolOutputPart::Text(value) => text.push(value),
            ToolOutputPart::Image(url) => {
                image_index += 1;
                text.push(format!("[Image {image_index} attached]"));
                let label = format!("Image {image_index} from tool call {}", result.id);
                user_content.push(json!({"type":"text", "text":label}));
                user_content.push(json!({"type":"image_url", "image_url":{"url":url}}));
            }
        }
    }
    text.join("\n")
}

fn responses_tool_result(result: &crate::tools::ToolResult) -> Value {
    match tool_image_parts(result) {
        None => Value::String(compat_tool_result_text(result)),
        Some(parts) => Value::Array(
            parts
                .into_iter()
                .map(|part| match part {
                    ToolOutputPart::Text(text) => json!({"type":"input_text", "text":text}),
                    ToolOutputPart::Image(url) => json!({"type":"input_image", "image_url":url}),
                })
                .collect(),
        ),
    }
}

/// The Gemini rule, which is NOT the OpenAI rule: `src/services/api/geminiCompat.ts
/// :221-225` writes
/// `content: typeof block.content === 'string' ? block.content : block.content ?? ''`
/// — the array is passed through UNstringified as the `functionResponse.response
/// .content` value. So this arm hands on whatever the wire content was, and only
/// falls back for a missing value.
///
/// Consequence worth stating rather than burying: a Gemini `functionResponse` is
/// defined as a JSON OBJECT, and legacy puts an ARRAY in `response.content`
/// anyway. This port mirrors that exactly, so an image `Read` against a Gemini
/// endpoint produces the same request body legacy produces — including whatever
/// the endpoint makes of it. Diverging here would be fixing legacy, not porting it.
fn compat_tool_result_value(result: &crate::tools::ToolResult) -> Value {
    match &result.content_blocks {
        Some(blocks) => Value::Array(blocks.clone()),
        None => Value::String(result.content.clone()),
    }
}

fn anthropic_blocks(message: &RichMessage) -> Result<Vec<Value>> {
    let mut blocks = Vec::new();
    for block in &message.content {
        blocks.push(match block {
            ContentBlock::Text(text) => json!({"type":"text","text":text}),
            ContentBlock::Image(url) if message.role == "user" => json!({"type":"image","source":image_source(url)?}),
            // Legacy's whole-document PDF block, delivered as its own `isMeta`
            // user turn (`FileReadTool.ts:999-1016`). The shape is the one
            // `readPDF` built at `:1004-1011`; it belongs to a user message.
            ContentBlock::Document { media_type, data } if message.role == "user" => json!({"type":"document","source":{"type":"base64","media_type":media_type,"data":data}}),
            ContentBlock::ToolUse(call) if message.role == "assistant" => json!({"type":"tool_use","id":call.id,"name":call.name,"input":call.input}),
            // `anthropic_block` is the single place that decides whether the
            // `is_error` key is sent at all (legacy's per-tool mapper decides;
            // see `ToolResult::error_flag`).
            //
            // `sanitizeErrorToolResultContent` (messages.ts:1884-1907) and
            // `smooshIntoToolResult` (messages.ts:2550-2553) both enforce the
            // API constraint: `is_error` tool_results must contain only text
            // blocks. A non-text block (image/document/search_result) under
            // `is_error:true` triggers a 400 on every call and cannot be
            // recovered by /fork. The port previously sent `content_blocks`
            // verbatim under `is_error:true`, producing a live 400 for any
            // error-result that carried a non-text block (e.g. a session
            // persisted before smoosh learned to filter). The fix is here,
            // at the single wire-synthesis funnel, so every path (live,
            // replay, resumed transcript) benefits. Text blocks are merged
            // with `\n\n` exactly as legacy does (`trContent.filter(...).map(...).join('\n\n')`).
            ContentBlock::ToolResult(result) if message.role == "user" => {
                let block = result.anthropic_block();
                if block.get("is_error").and_then(Value::as_bool) == Some(true) {
                    if let Some(content) = block.get("content").and_then(Value::as_array) {
                        if !content.iter().all(|c| c.get("type").and_then(Value::as_str) == Some("text")) {
                            let texts: Vec<String> = content.iter()
                                .filter(|c| c.get("type").and_then(Value::as_str) == Some("text"))
                                .filter_map(|c| c.get("text").and_then(Value::as_str).map(str::to_owned))
                                .collect();
                            let mut block = block;
                            block["content"] = if texts.is_empty() {
                                json!([])
                            } else {
                                json!([{"type":"text","text":texts.join("\n\n")}])
                            };
                            block
                        } else {
                            block
                        }
                    } else {
                        block
                    }
                } else {
                    block
                }
            },
            ContentBlock::ToolReferences { id, names } if message.role == "user" => json!({"type":"tool_result","tool_use_id":id,"content": names.iter().map(|name| json!({"type":"tool_reference","tool_name":name})).collect::<Vec<_>>()}),
            // Signed thinking goes back exactly as it arrived, in its original
            // position: legacy replays the assistant content array unchanged
            // (`src/services/api/claude.ts:676-679`).
            ContentBlock::Thinking { thinking, signature } if message.role == "assistant" => json!({"type":"thinking","thinking":thinking,"signature":signature}),
            ContentBlock::RedactedThinking { data } if message.role == "assistant" => json!({"type":"redacted_thinking","data":data}),
            ContentBlock::Reasoning(_) => bail!("Anthropic reasoning requires signed thinking blocks; replay is unsupported"),
            _ => bail!("content block is invalid for {} role", message.role),
        });
    }
    Ok(blocks)
}
/// Legacy compatibility adapters JSON.stringify reference arrays while native
/// Anthropic keeps blocks. Typed conversion avoids interpreting arbitrary text
/// as protocol data; struct field order preserves the measured JS string.
fn reference_json_text(names: &[String]) -> Result<String> {
    #[derive(serde::Serialize)]
    struct Reference<'a> {
        #[serde(rename = "type")]
        kind: &'static str,
        tool_name: &'a str,
    }
    crate::json::to_string_js(
        &names
            .iter()
            .map(|name| Reference {
                kind: "tool_reference",
                tool_name: name,
            })
            .collect::<Vec<_>>(),
    )
    .context("could not encode tool references")
}

/// Legacy `arguments: typeof block.input === 'string' ? block.input :
/// JSON.stringify(block.input ?? {})` (`src/services/api/openaiCompat.ts:233`,
/// `src/services/api/openaiResponsesCompat.ts:228`). A string input is already
/// wire text and is passed through unquoted; a missing input becomes `{}`; any
/// other value is spelled by `JSON.stringify`.
fn tool_arguments_text(input: &Value) -> String {
    match input {
        Value::String(text) => text.clone(),
        Value::Null => "{}".to_owned(),
        other => crate::json::stringify_js(other),
    }
}

fn chat_messages(message: &RichMessage) -> Result<Vec<Value>> {
    let mut content = Vec::new();
    let mut calls = Vec::new();
    let mut results = Vec::new();
    let mut reasoning = String::new();
    for block in &message.content {
        match block {
            ContentBlock::Text(text) => content.push(json!({"type":"text","text":text})),
            ContentBlock::Image(url) if message.role == "user" => { image_source(url)?; content.push(json!({"type":"image_url","image_url":{"url":url}})); },
            // Legacy's Chat converter maps only text and image blocks; every
            // other type falls out of the `flatMap` (`openaiCompat.ts:121-145`),
            // so a PDF `document` block contributes nothing here.
            ContentBlock::Document { .. } if message.role == "user" => {}
            ContentBlock::ToolUse(call) if message.role == "assistant" => calls.push(json!({"id":call.id,"type":"function","function":{"name":call.name,"arguments":tool_arguments_text(&call.input)}})),
            ContentBlock::ToolResult(result) if message.role == "user" => {
                results.push(json!({"role":"tool","tool_call_id":result.id,"content":chat_tool_result(result, &mut content)}))
            }
            ContentBlock::ToolReferences { id, names } if message.role == "user" => results.push(json!({"role":"tool","tool_call_id":id,"content":reference_json_text(names)?})),
            ContentBlock::Reasoning(text) if message.role == "assistant" => {
                if text.is_empty() {
                    bail!("Chat reasoning_content cannot be empty");
                }
                reasoning.push_str(text);
            },
            // Legacy builds the assistant message from its `text` and
            // `tool_use` blocks only (`src/services/api/openaiCompat.ts:218-235`),
            // so Anthropic-signed thinking never reaches the Chat wire.
            ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. } if message.role == "assistant" => {}
            _ => bail!("content block is invalid for {} role", message.role),
        }
    }
    if message.role == "system" && (!calls.is_empty() || !results.is_empty()) {
        bail!("system messages require text");
    }
    let mut out = Vec::new();
    // OpenAI Chat requires each tool response to immediately follow the
    // assistant message that issued it. Rich user turns can also carry
    // follow-up context such as "Tool loaded." or a queued prompt, so emit
    // their tool results first and retain the user content as the next message.
    out.extend(results);
    if !content.is_empty() || !calls.is_empty() || !reasoning.is_empty() {
        // Role decides the shape, because legacy uses two different ones.
        // A `user` message always carries the ARRAY
        // `mapAnthropicUserBlocksToOpenAIContent` built (`openaiCompat.ts:195-198`),
        // even when it holds a single text block. The collapsing branch is
        // legacy's ASSISTANT shape -- `:218-239` joins its text blocks and sends
        // `text || null` -- and applying it to both roles is what made the chat
        // body diverge from `tests/golden/tool_search_adapter_oracle.jsonl`.
        let simple = content.len() == 1 && content[0]["type"] == "text";
        let value = if message.role == "user" {
            json!(content)
        } else if simple {
            // Legacy's assistant shape is `text || null`
            // (`openaiCompat.ts:218-239`): a lone empty text block is sent as
            // `null`, which is what `finish`'s synthesized empty turn produces
            // on the next request. Returning `""` diverged on the wire.
            let text = content[0]["text"].clone();
            if message.role == "assistant" && text.as_str().is_some_and(str::is_empty) {
                Value::Null
            } else {
                text
            }
        } else if content.is_empty() {
            Value::Null
        } else {
            json!(content)
        };
        let mut msg = json!({"role":message.role,"content":value});
        if !reasoning.is_empty() {
            msg["reasoning_content"] = json!(reasoning);
        }
        if !calls.is_empty() {
            msg["tool_calls"] = json!(calls);
        }
        out.push(msg);
    }
    Ok(out)
}
fn response_items(message: &RichMessage) -> Result<Vec<Value>> {
    let mut content = Vec::new();
    let mut items = Vec::new();
    let ordered_native = message.content.iter().any(|block| matches!(block, ContentBlock::ResponsesReasoning(_)));
    for block in &message.content {
        if ordered_native && !matches!(block, ContentBlock::Text(_) | ContentBlock::Image(_)) && !content.is_empty() {
            items.push(json!({"type":"message","role":message.role,"content":std::mem::take(&mut content)}));
        }
        match block {
            ContentBlock::Text(text) => content.push(json!({"type":if message.role == "assistant" {"output_text"} else {"input_text"},"text":text})),
            ContentBlock::Image(url) if message.role == "user" => { image_source(url)?; content.push(json!({"type":"input_image","image_url":url})); },
            // Same rule as the Chat adapter: only text and image survive
            // legacy's Responses block map (`openaiResponsesCompat.ts:112-130`),
            // so a `document` block is dropped rather than rejected.
            ContentBlock::Document { .. } if message.role == "user" => {}
            ContentBlock::ToolUse(call) if message.role == "assistant" => items.push(json!({"type":"function_call","call_id":call.id,"name":call.name,"arguments":tool_arguments_text(&call.input)})),
            ContentBlock::ToolResult(result) if message.role == "user" => items.push(json!({"type":"function_call_output","call_id":result.id,"output":responses_tool_result(result)})),
            ContentBlock::ToolReferences { id, names } if message.role == "user" => items.push(json!({"type":"function_call_output","call_id":id,"output":reference_json_text(names)?})),
            ContentBlock::ResponsesReasoning(item) if message.role == "assistant" => items.push(item.replay_value()?),
            // Legacy keeps only the assistant's `text` and `tool_use` blocks
            // (`src/services/api/openaiResponsesCompat.ts:206-229`).
            ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. } if message.role == "assistant" => {}
            ContentBlock::Reasoning(_) => bail!("reasoning replay is unsupported by Responses"),
            _ => bail!("content block is invalid for {} role", message.role),
        }
    }
    if !content.is_empty() {
        // `type: 'message'` is required and was missing here: legacy tags every
        // conversation item it builds for Responses -- system
        // (`openaiResponsesCompat.ts:170`), user (`:198`) and assistant
        // (`:213`) -- and a real oracle run of
        // `convertAnthropicRequestToOpenAIResponses` emits it
        // (`tests/golden/tool_search_adapter_oracle.jsonl`, the `responses`
        // key). Found by the golden comparison in
        // `rust/computer_use/golden.rs:205`, not by reading.
        let message_item = json!({"type":"message","role":message.role,"content":content});
        if message.role == "user" || ordered_native {
            // Responses function_call_output items must follow their
            // function_call before a subsequent user message. Preserve any
            // accompanying user text/images after those results.
            items.push(message_item);
        } else {
            items.insert(0, message_item);
        }
    }
    Ok(items)
}
fn empty_turn() -> ProviderTurn {
    ProviderTurn {
        content: Vec::new(),
        tool_calls: Vec::new(),
        usage: None,
        stop_reason: None,
        status: TurnStatus::Completed,
        message_id: None,
    }
}

/// Copy the provider's assistant-message id into the turn. The OpenAI-compatible
/// formats use `id`, Gemini uses `responseId`, and Anthropic/Bedrock/Vertex use
/// `id`; an adapter that has none leaves it `None` rather than inventing one.
fn set_response_id(turn: &mut ProviderTurn, response: &Value) {
    turn.message_id = response
        .get("id")
        .or_else(|| response.get("responseId"))
        .and_then(Value::as_str)
        .map(str::to_owned);
}

/// The pre-pass legacy applies to a model-authored tool input before the tool
/// ever sees it: `normalizeToolInput`'s `FileEditTool` and `FileWriteTool` arms
/// (`src/utils/api.ts:622-645` and `:646-660`), called from
/// `normalizeContentFromAPI`'s `tool_use` case (`src/utils/messages.ts:2651`,
/// arm at `:2704`).
///
/// ## Why it lives here
///
/// This is the single funnel where a provider's `tool_use` becomes a
/// [`ToolCall`]: [`push_call`] for the non-streaming path (Anthropic, OpenAI
/// chat, Responses and Gemini all route through it) and the streamed assembler
/// in [`RichStream::finish`] for the SSE path. Preprocessing anywhere lower
/// would be re-applied per edit by the executor, and anywhere higher would miss
/// the offsets a provider reports. `rust/session_jsonl.rs`'s replay site is
/// deliberately NOT normalised: legacy records the normalised input in the
/// transcript and replays it verbatim, so normalising on replay would apply the
/// transform twice.
///
/// ## What the legacy pre-pass actually does, measured
///
/// Both arms are gated on `Tool.inputSchema.parse(input)`, a `z.strictObject`:
/// an unknown key makes the parse throw, `normalizeContentFromAPI` catches it
/// (`messages.ts:2709-2712`), and the original input is kept. [`has_only_keys`]
/// reproduces that gate rather than guessing at the shape.
///
/// `Edit` (`api.ts:622-645`) wraps the shipped single-`old_string` schema into
/// a one-element `edits` array *itself*, so `normalizeFileEditInput`'s
/// `edits.length === 0` early return (`FileEditTool/utils.ts:591`) is
/// unreachable through this wrapper: the pre-pass is **live**, and applies to
/// the shipped schema. (Measured under bun 1.4.0: handing the raw model input
/// to `normalizeFileEditInput` throws `TypeError: undefined is not an object
/// (evaluating 'e.length')`, which is exactly why the wrapper builds the array
/// first.)
///
/// Per edit (`FileEditTool/utils.ts:599-656`), inside one `try` whose `catch`
/// returns the ENTIRE original input unchanged — so a file that cannot be read
/// (a new file, a binary, a directory) gets **no** trailing-whitespace strip at
/// all, not just no de-sanitization:
///
/// 1. markdown (`.md`/`.mdx`, case-insensitive, on the `file_path` STRING)
///    keeps `new_string` verbatim, because two trailing spaces are a hard line
///    break; everything else is passed through [`strip_trailing_whitespace`];
/// 2. if the file contains `old_string`, it is kept as-is;
/// 3. otherwise the sanitized tokens in `old_string` are replaced, the SAME
///    replacements are applied to `new_string`, and the de-sanitized pair is
///    returned — but only if the de-sanitized string is actually found, which
///    the prose in `.loop/r80-lanes/WORKSPACE/REPORT.md` §7 got wrong (its own
///    measured row `desanitize <fnr> miss` returns the needle unchanged, and a
///    re-measurement under bun 1.4.0 agrees with that row, not the prose).
///
/// `Write` (`api.ts:646-660`) is the same markdown rule over `content`, with no
/// file read and no de-sanitization, so it applies to a brand-new file too.
///
/// ## Deliberate divergence: the CRLF view
///
/// Legacy decides both `includes()` tests against `readFileSyncCached`, whose
/// content has already been CRLF-normalised (`src/utils/fileRead.ts:94`). A
/// model-authored `old_string` holding a raw `\r\n` therefore never matches, so
/// the de-sanitize branch is silently skipped — measured: `"line one\r\nresult:
/// <fnr>"` came back with the token intact while the identical LF needle was
/// de-sanitized. This port decides the match in the same normalised view as the
/// file **and** normalises the needle to LF before testing, then hands back the
/// form that actually matched. That is the edit path's own view
/// (`FileEditTool.ts:214` normalises before `findActualString` at `:316`), and
/// the writer restores the file's endings on output
/// (`src/utils/file.ts:91-95`), so no line ending is lost by it.
///
/// The alternative — returning a de-sanitized needle that still carries `\r\n`
/// — would be describe-only: the tool would then answer "String to replace not
/// found in file." for a needle whose only problem was its line endings. The
/// `Edit` input is therefore byte-identical to what the model sent whenever no
/// strip and no replacement applies, and for a CRLF needle it is the LF spelling
/// the matcher works in.
fn normalize_provider_tool_input(name: &str, input: &Value) -> Value {
    match name {
        EDIT_TOOL_NAME => normalize_edit_input(input),
        WRITE_TOOL_NAME => normalize_write_input(input),
        _ => input.clone(),
    }
}

/// `FileEditTool.name` (`src/tools/FileEditTool/constants.ts:2`).
const EDIT_TOOL_NAME: &str = "Edit";
/// `FILE_WRITE_TOOL_NAME` (`src/tools/FileWriteTool/prompt.ts:3`).
const WRITE_TOOL_NAME: &str = "Write";

fn normalize_edit_input(input: &Value) -> Value {
    let Some(map) = input.as_object() else {
        return input.clone();
    };
    if !has_only_keys(
        map,
        &["file_path", "old_string", "new_string", "replace_all"],
    ) {
        return input.clone();
    }
    let (Some(file_path), Some(old_string), Some(new_string)) = (
        map.get("file_path").and_then(Value::as_str),
        map.get("old_string").and_then(Value::as_str),
        map.get("new_string").and_then(Value::as_str),
    ) else {
        return input.clone();
    };
    // `semanticBoolean` accepts the literals `"true"`/`"false"` as well as a
    // JSON boolean (`src/utils/semanticBoolean.ts:22-29`); anything else makes
    // the schema parse throw, which is a passthrough here like any other.
    if map.get("replace_all").is_some_and(|flag| {
        !matches!(flag, Value::Bool(_)) && !matches!(flag.as_str(), Some("true" | "false"))
    }) {
        return input.clone();
    }
    // The whole map is inside legacy's `try` (`utils.ts:599-654`), so a read
    // failure means the stripped `new_string` is NOT used either.
    let Some(file_text) = read_for_edit_pre_pass(file_path) else {
        return input.clone();
    };

    // `:610-612` — markdown keeps its trailing spaces, everything else loses
    // them. `stripTrailingWhitespace` itself is applied to the unmatched case
    // too (`:642-645`), so it is computed before the match decisions.
    let normalized_new = if is_markdown_path(file_path) {
        new_string.to_owned()
    } else {
        strip_trailing_whitespace(new_string)
    };

    // `:615` — the exact-match branch. The comparison is made in the file's own
    // normalised view (see the divergence note on
    // [`normalize_provider_tool_input`]) so a CRLF needle is not silently
    // treated as absent.
    let (chosen_old, applied) = if file_text.contains(&lf_view(old_string)) {
        (lf_view(old_string), Vec::new())
    } else {
        let (desanitized, applied) = desanitize_match_string(old_string);
        // `:627` — only a de-sanitized needle that is actually IN the file is
        // returned; otherwise `:641-645` keeps the original needle and only the
        // trailing-whitespace strip survives.
        if file_text.contains(&lf_view(&desanitized)) {
            (lf_view(&desanitized), applied)
        } else {
            (old_string.to_owned(), Vec::new())
        }
    };

    // `:629-632` — the exact replacements made to `old_string` are replayed on
    // `new_string`, in `DESANITIZATIONS` order.
    let mut chosen_new = normalized_new;
    for (from, to) in &applied {
        chosen_new = chosen_new.replace(from, to);
    }
    if chosen_old == old_string && chosen_new == new_string {
        return input.clone();
    }
    let mut out = map.clone();
    out.insert("old_string".into(), Value::String(chosen_old));
    out.insert("new_string".into(), Value::String(chosen_new));
    Value::Object(out)
}

/// `FileWriteTool`'s arm (`src/utils/api.ts:646-660`).
///
/// No file read and no de-sanitization: only the markdown exception stands
/// between the model's `content` and the bytes on disk, which is why a Write
/// that creates a new file is still stripped (and why an Edit that creates one
/// is not — see [`normalize_edit_input`]).
fn normalize_write_input(input: &Value) -> Value {
    let Some(map) = input.as_object() else {
        return input.clone();
    };
    if !has_only_keys(map, &["file_path", "content"]) {
        return input.clone();
    }
    let (Some(file_path), Some(content)) = (
        map.get("file_path").and_then(Value::as_str),
        map.get("content").and_then(Value::as_str),
    ) else {
        return input.clone();
    };
    if is_markdown_path(file_path) {
        return input.clone();
    }
    let stripped = strip_trailing_whitespace(content);
    if stripped == content {
        return input.clone();
    }
    let mut out = map.clone();
    out.insert("content".into(), Value::String(stripped));
    Value::Object(out)
}

/// `z.strictObject`'s acceptance in the one respect that changes behaviour
/// here: an unknown key makes the parse throw and the input reaches the tool
/// untouched.
fn has_only_keys(map: &serde_json::Map<String, Value>, allowed: &[&str]) -> bool {
    map.keys().all(|key| allowed.contains(&key.as_str()))
}

/// `/\.(md|mdx)$/i.test(file_path)` (`FileEditTool/utils.ts:597`,
/// `src/utils/api.ts:651`), tested on the `file_path` STRING before any
/// expansion and without a multiline flag — `"a.md\n"` is not markdown, which
/// `ends_with` reproduces and a `lines()`-style scan would not.
fn is_markdown_path(file_path: &str) -> bool {
    let lower = file_path.to_lowercase();
    lower.ends_with(".md") || lower.ends_with(".mdx")
}

/// Resolve a model-authored `file_path` the way legacy's `expandPath`
/// (`src/utils/path.ts:32-70`) does for the cases that can name a readable file:
/// a leading `~/`, otherwise absolute-or-relative-to-cwd. `expandPath` also
/// normalises separators, which is a no-op for a path that is about to be handed
/// to the OS unchanged.
fn pre_pass_path(file_path: &str) -> Option<std::path::PathBuf> {
    if file_path.contains('\0') {
        return None;
    }
    let trimmed = file_path.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed == "~" {
        return crate::config::home_dir();
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        return crate::config::home_dir().map(|home| home.join(rest));
    }
    let path = std::path::Path::new(trimmed);
    if path.is_absolute() {
        return Some(path.to_path_buf());
    }
    std::env::current_dir().ok().map(|cwd| cwd.join(path))
}

/// The file's text in the view `readFileSyncWithMetadata` returns: encoding
/// detected from the bytes, decoded, then CRLF-normalised
/// (`src/utils/fileRead.ts:87-94`).
///
/// `Workspace::read_utf8` is the port's shared reader (encoding detection,
/// UTF-16LE/BE decoding, no silent replacement), so this delegates rather than
/// growing a second decoder. `u64::MAX` deliberately imposes no ceiling: legacy
/// has none on this read either (`readFileSyncCached` reads the whole file), and
/// the `Edit` tool's own 1 GiB guard runs after this.
///
/// `None` on any failure — missing file, directory, undecodable bytes — which is
/// legacy's `catch` returning the original input.
fn read_for_edit_pre_pass(file_path: &str) -> Option<String> {
    let path = pre_pass_path(file_path)?;
    let raw = crate::tools::Workspace::read_utf8(&path, u64::MAX, EDIT_TOOL_NAME).ok()?;
    Some(lf_view(&raw))
}

/// `raw.replaceAll('\r\n','\n')` — the normalised view this pre-pass compares
/// in (`src/utils/fileRead.ts:94`).
fn lf_view(text: &str) -> String {
    text.replace("\r\n", "\n")
}

/// `DESANITIZATIONS` (`src/tools/FileEditTool/utils.ts:531-550`), in the object
/// literal's order because `Object.entries` preserves insertion order and the
/// replacements are applied sequentially.
const DESANITIZATIONS: [(&str, &str); 18] = [
    ("<fnr>", "<function_results>"),
    ("<n>", "<name>"),
    ("</n>", "</name>"),
    ("<o>", "<output>"),
    ("</o>", "</output>"),
    ("<e>", "<error>"),
    ("</e>", "</error>"),
    ("<s>", "<system>"),
    ("</s>", "</system>"),
    ("<r>", "<result>"),
    ("</r>", "</result>"),
    ("< META_START >", "<META_START>"),
    ("< META_END >", "<META_END>"),
    ("< EOT >", "<EOT>"),
    ("< META >", "<META>"),
    ("< SOS >", "<SOS>"),
    ("\n\nH:", "\n\nHuman:"),
    ("\n\nA:", "\n\nAssistant:"),
];

/// `desanitizeMatchString` (`src/tools/FileEditTool/utils.ts:557-574`): the
/// result plus the replacements that actually fired, which the caller replays on
/// `new_string`.
fn desanitize_match_string(text: &str) -> (String, Vec<(String, String)>) {
    let mut result = text.to_owned();
    let mut applied = Vec::new();
    for (from, to) in DESANITIZATIONS {
        if result.contains(from) {
            result = result.replace(from, to);
            applied.push((from.to_owned(), to.to_owned()));
        }
    }
    (result, applied)
}

/// `stripTrailingWhitespace` (`src/tools/FileEditTool/utils.ts:44-64`).
///
/// The line splitting is `str.split(/(\r\n|\n|\r)/)` + rejoin, which only ever
/// has to preserve whichever ending was there; the interesting half is
/// `part.replace(/\s+$/, '')`. JavaScript's `\s` is the ECMAScript `WhiteSpace`
/// ∪ `LineTerminator` product — it INCLUDES `\t`, `\v`, `\f`, NBSP, the
/// `U+2000..=U+200A` run, `U+2028`/`U+2029`, `U+202F`, `U+205F`, `U+3000` and the
/// BOM, and it EXCLUDES `U+0085` (NEL), `U+200B` (ZWSP) and `U+180E`. Rust's
/// `char::is_whitespace` is the wrong set in both directions (it has NEL and no
/// BOM), so the class is spelled out. Measured under bun 1.4.0 rather than
/// inferred; see `tests/innorm_lane_r81.rs`.
fn strip_trailing_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut line = String::new();
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '\r' => {
                push_trimmed_line(&mut out, &mut line);
                if chars.peek() == Some(&'\n') {
                    chars.next();
                    out.push_str("\r\n");
                } else {
                    out.push('\r');
                }
            }
            '\n' => {
                push_trimmed_line(&mut out, &mut line);
                out.push('\n');
            }
            _ => line.push(character),
        }
    }
    push_trimmed_line(&mut out, &mut line);
    out
}

fn push_trimmed_line(out: &mut String, line: &mut String) {
    out.push_str(line.trim_end_matches(is_javascript_whitespace));
    line.clear();
}

/// ECMAScript `\s`. See [`strip_trailing_whitespace`] for why this is not
/// `char::is_whitespace`.
fn is_javascript_whitespace(character: char) -> bool {
    matches!(
        character,
        '\u{0009}'
            | '\u{000A}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{3000}'
            | '\u{FEFF}'
    ) || ('\u{2000}'..='\u{200A}').contains(&character)
}

fn tool_arguments(raw: &str) -> Result<Value> {
    let arguments: Value = serde_json::from_str(raw)
        .map_err(|error| InvalidProviderToolArguments::invalid_json(&error))?;
    require_tool_object(&arguments)?;
    Ok(arguments)
}

fn require_tool_object(arguments: &Value) -> Result<()> {
    if !arguments.is_object() {
        return Err(InvalidProviderToolArguments::expected_object().into());
    }
    Ok(())
}

fn tool_identity_field(field: &Value) -> Result<&str> {
    field.as_str().filter(|text| !text.trim().is_empty())
        .ok_or_else(|| InvalidProviderToolArguments::invalid_identity().into())
}

fn require_tool_identity(id: &str, name: &str) -> Result<()> {
    if id.trim().is_empty() || name.trim().is_empty() {
        return Err(InvalidProviderToolArguments::invalid_identity().into());
    }
    Ok(())
}

fn validate_responses_tool_identities(output: &[Value]) -> Result<()> {
    let mut ids = std::collections::BTreeSet::new();
    for item in output.iter().filter(|item| item["type"] == "function_call") {
        let id = tool_identity_field(&item["call_id"])?;
        tool_identity_field(&item["name"])?;
        // A tool name can recur: two independent Read calls are legitimate.
        // Only invocation ids must be unique within an assistant turn.
        if !ids.insert(id) {
            return Err(InvalidProviderToolArguments::invalid_identity().into());
        }
    }
    Ok(())
}

fn validate_cut_tool_arguments(raw: &str) -> Result<()> {
    match tool_arguments(raw) {
        Ok(_) => Ok(()),
        Err(error) if error.downcast_ref::<InvalidProviderToolArguments>()
            .is_some_and(InvalidProviderToolArguments::is_incomplete_json) => Ok(()),
        Err(error) => Err(error),
    }
}

fn gemini_tool_arguments(call: &Value) -> Result<Value> {
    // Gemini's args field is optional for a zero-argument function. An
    // explicitly supplied non-object is malformed, not an omitted field.
    let Some(arguments) = call.get("args") else {
        return Ok(json!({}));
    };
    require_tool_object(arguments)?;
    Ok(arguments.clone())
}

fn push_call(turn: &mut ProviderTurn, id: &str, name: &str, arguments: &Value) -> Result<()> {
    require_tool_object(arguments)?;
    require_tool_identity(id, name)?;
    if turn.tool_calls.iter().any(|c| c.id == id) {
        return Err(InvalidProviderToolArguments::invalid_identity().into());
    }
    let call = ToolCall {
        id: id.into(),
        name: name.into(),
        input: normalize_provider_tool_input(name, arguments),
    };
    turn.content.push(ContentBlock::ToolUse(call.clone()));
    turn.tool_calls.push(call);
    Ok(())
}

fn chat_call_field<'a>(field: &'a Value, output_cut: bool, label: &str) -> Result<&'a str> {
    match field {
        Value::String(raw) => Ok(raw),
        Value::Null if output_cut => Ok(""),
        _ if label == "arguments" => Err(InvalidProviderToolArguments::invalid_field().into()),
        _ => Err(InvalidProviderToolArguments::invalid_identity().into()),
    }
}

fn chat_delta_string<'a>(field: &'a Value, label: &str) -> Result<Option<&'a str>> {
    match field {
        Value::Null => Ok(None),
        Value::String(text) => Ok(Some(text)),
        _ if label == "arguments" => Err(InvalidProviderToolArguments::invalid_field().into()),
        _ => Err(InvalidProviderToolArguments::invalid_identity().into()),
    }
}

/// The reasoning spellings an OpenAI-compatible gateway puts on the Chat wire.
///
/// `reasoning_content` is the canonical one (DeepSeek, vLLM, Qwen); `reasoning`
/// and `thinking` are emitted by gateways that grew out of other ecosystems.
/// They are the same hidden channel, never visible text. The first non-empty
/// string wins so a gateway that repeats the same text under two names cannot
/// double the reasoning block.
pub(super) fn chat_reasoning_text(value: &Value) -> Option<&str> {
    ["reasoning_content", "reasoning", "thinking"]
        .iter()
        .filter_map(|field| value.get(*field).and_then(Value::as_str))
        .find(|text| !text.is_empty())
}

// A partial member invalidates the whole batch: running its siblings before a
// retry would make it unsafe to ask for a fresh set of calls.
fn chat_tool_batch<'a>(
    parts: impl Iterator<Item = Result<(usize, &'a str, &'a str, &'a str)>>,
    output_cut: bool,
) -> Result<Option<Vec<(usize, ToolCall)>>> {
    let mut calls = Vec::new();
    let mut ids = std::collections::BTreeSet::new();
    let mut truncated = false;
    // Validate every member even when an earlier one was cut off. Otherwise
    // a malformed identity or non-EOF JSON sibling would disappear as a cut.
    let parts: Vec<_> = parts.collect::<Result<_>>()?;
    for (index, id, name, raw) in parts {
        if (!id.is_empty() && id.trim().is_empty()) || (!name.is_empty() && name.trim().is_empty()) {
            return Err(InvalidProviderToolArguments::invalid_identity().into());
        }
        let partial_identity = id.is_empty() || name.is_empty();
        if partial_identity {
            if output_cut {
                truncated = true;
            } else {
                return Err(InvalidProviderToolArguments::invalid_identity().into());
            }
        } else if !ids.insert(id) {
            return Err(InvalidProviderToolArguments::invalid_identity().into());
        }
        let args: Value = match serde_json::from_str(raw) {
            Ok(args) => args,
            Err(err) if output_cut && err.is_eof() => {
                truncated = true;
                continue;
            }
            Err(err) => return Err(InvalidProviderToolArguments::invalid_json(&err).into()),
        };
        require_tool_object(&args)?;
        if partial_identity { continue; }
        calls.push((
            index,
            ToolCall {
                id: id.into(),
                name: name.into(),
                input: normalize_provider_tool_input(name, &args),
            },
        ));
    }
    Ok((!truncated).then_some(calls))
}

const EFFORT_BETA: &str = "effort-2025-11-24";

/// Parse `CLAUDE_CODE_MODEL_CAPABILITIES`.
///
/// Format: `model=cap1,cap2;model2=cap3` — model ids and capability names are
/// case-insensitive, `;` separates deployments and `,` (or `|`) separates the
/// capabilities. Blank entries and entries without `=` are skipped rather than
/// failing the session: a capability hint must never keep the CLI from starting.
fn parse_capability_matrix(raw: &str) -> Vec<(String, Vec<String>)> {
    let mut rows = Vec::new();
    for entry in raw.split(';') {
        let Some((model, capabilities)) = entry.split_once('=') else {
            continue;
        };
        let model = model.trim().trim_matches('"');
        if model.is_empty() {
            continue;
        }
        let values = capabilities
            .split([',', '|'])
            .map(|value| value.trim().to_ascii_lowercase())
            .filter(|value| !value.is_empty())
            .collect::<Vec<_>>();
        if values.is_empty() {
            continue;
        }
        rows.push((model.to_ascii_lowercase(), values));
    }
    rows
}

#[derive(Default)]
struct ThinkingGates {
    always_effort: bool,
    disable_thinking: bool,
    disable_adaptive: bool,
    max_thinking_tokens: Option<i64>,
    capabilities: Vec<(String, Vec<String>)>,
    /// `CLAUDE_CODE_MODEL_CAPABILITIES` rows: the user's own per-deployment
    /// declaration, honoured on every wire (not just Bedrock/Vertex).
    declared: Vec<(String, Vec<String>)>,
}

impl ThinkingGates {
    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let truthy = |name: &str| lookup(name).is_some_and(|v| crate::config::is_env_truthy(&v));
        let mut gates = Self {
            always_effort: truthy("CLAUDE_CODE_ALWAYS_ENABLE_EFFORT"),
            disable_thinking: truthy("CLAUDE_CODE_DISABLE_THINKING"),
            disable_adaptive: truthy("CLAUDE_CODE_DISABLE_ADAPTIVE_THINKING"),
            max_thinking_tokens: lookup("MAX_THINKING_TOKENS")
                .filter(|v| !v.is_empty())
                .map(|v| thinking_token_prefix(&v).unwrap_or(0)),
            ..Default::default()
        };
        for tier in ["OPUS", "SONNET", "HAIKU"] {
            if let (Some(model), Some(capabilities)) = (
                lookup(&format!("ANTHROPIC_DEFAULT_{tier}_MODEL")),
                lookup(&format!(
                    "ANTHROPIC_DEFAULT_{tier}_MODEL_SUPPORTED_CAPABILITIES"
                )),
            ) {
                if !model.is_empty() {
                    gates.capabilities.push((
                        model.to_ascii_lowercase(),
                        capabilities
                            .split(',')
                            .map(|v| v.trim().to_ascii_lowercase())
                            .collect(),
                    ));
                }
            }
        }
        // `CLAUDE_CODE_MODEL_CAPABILITIES` is the deployment-scoped matrix a
        // gateway user writes by hand (`model=effort,xhigh_effort,max_effort;
        // other=effort`). It was never read here, so every capability the user
        // declared was inert: `effort` support fell back to the family guess and
        // `max` silently degraded to `high` on the compatibility wires.
        if let Some(raw) = lookup("CLAUDE_CODE_MODEL_CAPABILITIES") {
            gates.declared.extend(parse_capability_matrix(&raw));
        }
        gates
    }

    fn from_env() -> Self {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    fn capability(&self, model: &str, kind: ProviderKind, name: &str) -> Option<bool> {
        // An explicit `CLAUDE_CODE_MODEL_CAPABILITIES` row is the user's
        // declaration about one deployment and outranks every family default,
        // on every wire. The tier-pinned `ANTHROPIC_DEFAULT_*` rows below stay
        // cloud-only because they describe Anthropic's cloud adapters.
        if let Some((_, values)) = self
            .declared
            .iter()
            .find(|(pinned, _)| pinned.eq_ignore_ascii_case(model))
        {
            return Some(values.iter().any(|value| value == name));
        }
        if !matches!(kind, ProviderKind::Bedrock | ProviderKind::Vertex) {
            return None;
        }
        self.capabilities
            .iter()
            .find(|(pinned, _)| pinned.eq_ignore_ascii_case(model))
            .map(|(_, values)| values.iter().any(|v| v == name))
    }
}

/// JavaScript `parseInt(value, 10)` accepts a decimal prefix. Saturation is
/// sufficient here because the eventual budget is capped by `max_tokens`.
fn thinking_token_prefix(raw: &str) -> Option<i64> {
    let text = raw.trim();
    let (negative, digits) = if let Some(v) = text.strip_prefix('-') {
        (true, v)
    } else {
        (false, text.strip_prefix('+').unwrap_or(text))
    };
    let mut value = 0i64;
    let mut found = false;
    for byte in digits.bytes().take_while(u8::is_ascii_digit) {
        found = true;
        value = value
            .saturating_mul(10)
            .saturating_add(i64::from(byte - b'0'));
    }
    found.then_some(if negative { -value } else { value })
}

fn validated_effort(options: &RichOptions) -> Result<Option<&str>> {
    match options.reasoning_effort.as_deref() {
        // `xhigh` is a first-class level on the compatibility wires (it is what
        // `max` resolves to there); accepting it here lets a user set it
        // directly with `/effort xhigh` or `CLAUDE_CODE_EFFORT_LEVEL=xhigh`
        // instead of being rejected as unsupported.
        Some(effort @ ("none" | "low" | "medium" | "high" | "xhigh" | "max")) => Ok(Some(effort)),
        // Legacy `EffortValue = EffortLevel | number` (`src/utils/effort.ts:22`):
        // `parseEffortValue` accepts any integer (`isValidNumericEffort` =
        // `Number.isInteger`, `:218-220`) — no range check. A numeric effort rides
        // the `typeof effort === 'number'` arm on every compat wire: Gemini 8192,
        // Responses maps numeric effort to `high`, Chat/Anthropic passthrough gated by
        // `USER_TYPE === 'ant'` in legacy, but the compat converters never check
        // user type. Accept the integer here; per-wire handling follows below.
        Some(other) if other.parse::<i64>().is_ok() => Ok(Some(other)),
        Some(other) => bail!("unsupported reasoning_effort: {other}"),
        None => Ok(None),
    }
}

fn known_non_reasoning_openai_model(model: &str) -> bool {
    let model = super::canonical_model_name(model);
    model.contains("gpt-4o")
        || model.contains("gpt-4.1")
        || model == "gpt-4"
        || model.contains("gpt-4-")
        || model.contains("gpt-4-turbo")
        || model.contains("gpt-3.5")
}

fn supports_effort(model: &str, kind: ProviderKind, gates: &ThinkingGates) -> bool {
    if gates.always_effort {
        return true;
    }
    if let Some(supported) = gates.capability(model, kind, "effort") {
        return supported;
    }
    if let Some(descriptor) = crate::model_catalog::catalog().lookup_known(model, kind) {
        return descriptor.capabilities.effort;
    }
    supports_effort_legacy(model, kind)
}

/// Pre-catalog heuristic, retained as the unknown-model fallback and as the
/// oracle the catalog differential test compares against.
fn supports_effort_legacy(model: &str, kind: ProviderKind) -> bool {
    if matches!(
        kind,
        ProviderKind::OpenAiChat | ProviderKind::OpenAiResponses
    ) && known_non_reasoning_openai_model(model)
    {
        return false;
    }
    // The alias/vendor-family heuristics describe Anthropic model naming. A
    // compatibility wire (Chat/Responses/Gemini) may legitimately carry a
    // literal legacy family id — an Agent's `model: "sonnet"` — and that is
    // not evidence the wire cannot accept a level. Unknown merge ids on these
    // wires default to supported, matching the compat converters, which never
    // consult the family heuristics.
    if !kind.is_anthropic_messages() {
        return true;
    }
    let m = model.to_ascii_lowercase();
    let legacy_alias = matches!(
        m.as_str(),
        "haiku" | "sonnet" | "opus" | "fable" | "best" | "opusplan"
    );
    let legacy_vendor_id = m.starts_with("claude-")
        || m.starts_with("anthropic.claude-")
        || m.contains(".anthropic.claude-");
    if !legacy_alias && !legacy_vendor_id {
        return !matches!(kind, ProviderKind::Bedrock | ProviderKind::Vertex);
    }
    if m.contains("opus-4-6") || m.contains("sonnet-4-6") {
        return true;
    }
    if ["haiku", "sonnet", "opus"]
        .iter()
        .any(|family| m.contains(family))
    {
        return false;
    }
    !matches!(kind, ProviderKind::Bedrock | ProviderKind::Vertex)
}

/// Shared with the transport's beta assembly. The legacy effort beta is also
/// enabled when effort itself is unset, so the presence of output_config is
/// not a sufficient header gate.
pub fn model_supports_effort_for_provider(model: &str, kind: ProviderKind) -> bool {
    supports_effort(model, kind, &ThinkingGates::from_env())
}

/// Legacy `resolveAppliedEffort` (`src/utils/effort.ts`): `max` is an
/// application-level choice, not every effort-capable model accepts it. A
/// model that advertises `effort` without `max_effort` receives `high`, which
/// is the highest level it actually declared. Unknown/custom models keep
/// `max` so a gateway that accepts the level is not downgraded on a guess.
fn applied_effort<'a>(
    model: &str,
    kind: ProviderKind,
    effort: &'a str,
    gates: &ThinkingGates,
) -> &'a str {
    if effort == "xhigh" && kind.is_anthropic_messages() {
        if supports_max_effort(model, kind, gates) {
            "max"
        } else {
            "high"
        }
    } else if effort == "max" && !supports_max_effort(model, kind, gates) {
        "high"
    } else {
        effort
    }
}

fn supports_max_effort(model: &str, kind: ProviderKind, gates: &ThinkingGates) -> bool {
    if let Some(supported) = gates.capability(model, kind, "max_effort") {
        return supported;
    }
    if !supports_effort(model, kind, gates) {
        return false;
    }
    // The legacy `max` downgrade is an Anthropic Messages rule. The OpenAI
    // compat wires (Chat standard / Responses) deliberately keep the level for
    // gateways that understand it, which the wire tests pin.
    if !kind.is_anthropic_messages() {
        return true;
    }
    let canonical = super::canonical_model_name(model);
    canonical.contains("opus-4-6")
}

/// Whether this deployment's `CLAUDE_CODE_MODEL_CAPABILITIES` row declares a
/// level strictly above `high`.
///
/// On a gateway (`127.0.0.1`, an internal router, a private deployment) the host
/// is not `api.openai.com`, so [`crate::chat_effort::standard_max_level`] cannot
/// know the model. The user's own declaration is the only evidence that `max`
/// selects something above `high`; without it the picker hid `Max` and the wire
/// carried `high` for a model that accepts `xhigh`.
pub fn model_declares_effort_above_high(model: &str, kind: ProviderKind) -> bool {
    let gates = ThinkingGates::from_env();
    gates.capability(model, kind, "xhigh_effort") == Some(true)
        || gates.capability(model, kind, "max_effort") == Some(true)
}

/// The UI-side twin of [`supports_max_effort`]. `ModelRuntime::effort_caps`
/// uses this so the picker cannot offer a `Max` level that
/// [`applied_effort`] would silently downgrade on the wire.
pub fn model_supports_max_effort_for_provider(model: &str, kind: ProviderKind) -> bool {
    supports_max_effort(model, kind, &ThinkingGates::from_env())
}

/// Whether the picker can send a level higher than `high` on this deployment.
pub fn max_effort_reaches_the_wire(model: &str, kind: ProviderKind, base_url: &str) -> bool {
    let parsed = reqwest::Url::parse(base_url).ok();
    let host = parsed.as_ref().and_then(reqwest::Url::host_str);
    let (standard, switch_only) = super::chat_effort::chat_effort_wire(kind, host)
        // An invalid `CODENESS_CHAT_EFFORT_MODE` already fails client
        // construction (`GatewaySupport::for_client`), so this fallback is
        // unreachable in a running session; treating it as a gateway keeps the
        // picker from hiding a level on a settings typo.
        .unwrap_or_default();
    if standard {
        return super::chat_effort::standard_max_level(kind, host, model).is_some()
            || model_declares_effort_above_high(model, kind);
    }
    !switch_only
        && kind != ProviderKind::Gemini
        && model_supports_max_effort_for_provider(model, kind)
}

/// The budget actually sent after the provider cap is known.
///
/// The adapter and retry loop receive the resolved output ceiling. A retry
/// can re-derive the thinking budget against that new ceiling.
pub(super) fn effective_thinking_budget(
    kind: ProviderKind,
    model: &str,
    max_tokens: u32,
    options: &RichOptions,
) -> Result<Option<u64>> {
    let gates = ThinkingGates::from_env();
    if kind == ProviderKind::OpenAiChat {
        let plan = ChatThinking::resolve(model, max_tokens, options, &gates)?;
        return Ok(plan.budget);
    }
    let intent = thinking_intent(options, &gates)?;
    let Some(thinking) = thinking_parameters(model, kind, max_tokens, intent, &gates)? else {
        return Ok(None);
    };
    if kind == ProviderKind::Gemini {
        return match validated_effort(options)? {
            Some(level) => {
                Ok(
                    gemini_thinking_budget(model, level, gemini_max_tokens(model, max_tokens))?
                        .map(u64::from),
                )
            }
            None => Ok(None),
        };
    }
    Ok(thinking.get("budget_tokens").and_then(Value::as_u64))
}

#[derive(Clone, Copy)]
enum ThinkingIntent {
    Disabled,
    Adaptive,
    Budget(u64),
}

/// Resolve which shape of `thinking` this request asks for.
///
/// The contract has two halves and they are NOT the same question, which is what
/// made this function wrong:
///
/// 1. **Which config did the session resolve?** `main.tsx:2462-2494`. An explicit
///    `--thinking adaptive|enabled` sets `{type:'adaptive'}` and **never reads the
///    budget**; only the no-flag `else` branch consults `MAX_THINKING_TOKENS` /
///    `--max-thinking-tokens` (`:2478-2493`). `main.rs::resolve_session_thinking`
///    already encodes that split by carrying the budget form as mode `enabled` +
///    a positive budget, and the adaptive form as mode `adaptive`.
/// 2. **What goes on the wire?** `claude.ts:1610-1636`: if the model supports
///    adaptive thinking and `CLAUDE_CODE_DISABLE_ADAPTIVE_THINKING` is unset,
///    legacy emits `{type:'adaptive'}` and **discards** any budget. Budget tokens
///    are read only in the non-adaptive branch (`:1624-1629`).
///
/// So a budget attached to an explicit `adaptive` flag must be ignored here, and
/// — combined with [`thinking_parameters`] not letting `Budget` escape its
/// adaptive branch — a budget on an adaptive-capable model is discarded too.
fn thinking_intent(options: &RichOptions, gates: &ThinkingGates) -> Result<Option<ThinkingIntent>> {
    let intent = match options.thinking_mode.as_deref() {
        Some("disabled") => Some(ThinkingIntent::Disabled),
        // `main.tsx:2468-2472`: explicit adaptive wins outright; the budget is
        // not consulted, so any `thinking_budget_tokens` riding along is dropped
        // (legacy would discard it at `claude.ts:1617` anyway).
        Some("adaptive") => Some(ThinkingIntent::Adaptive),
        // `main.tsx:2468` folds explicit `enabled` into `{type:'adaptive'}`, but
        // the budget form reaches us as mode `enabled` + a positive budget
        // (`:2483-2486`), which is what distinguishes it.
        Some("enabled") => Some(
            match options.thinking_budget_tokens.filter(|tokens| *tokens > 0) {
                Some(tokens) => ThinkingIntent::Budget(tokens),
                None => ThinkingIntent::Adaptive,
            },
        ),
        Some(other) => bail!("unsupported thinking mode: {other}"),
        // The caller's resolved budget is authoritative when present. The env
        // is the legacy no-flag source, not an override of a CLI/settings
        // budget. This matters at `MAX_THINKING_TOKENS=0`: it must not erase a
        // positive `thinking_budget_tokens` that already came from
        // `--max-thinking-tokens` or the session resolver.
        None => match super::chat_effort::requested_budget(options, gates.max_thinking_tokens) {
            Some(tokens) => Some(ThinkingIntent::Budget(tokens)),
            // `gates` is built from the ENV only (`ThinkingGates::from_lookup`
            // reads `MAX_THINKING_TOKENS`, never the CLI flag), and a negative
            // or zero env value makes `shouldEnableThinkingByDefault()` return
            // `parseInt(...) > 0` = FALSE (`src/utils/thinking.ts:147-149`).
            // The `else` branch at `:2481-2492` then matches neither `> 0` nor
            // `=== 0`, so `thinkingConfig` keeps that disabled default. A
            // negative env budget therefore disables thinking — it is NOT the
            // "keeps the default" case, because here the default *is* disabled.
            //
            // The flag-sourced negative is a different answer (the default
            // remains adaptive, since `shouldEnableThinkingByDefault` only
            // consults the env), and that distinction belongs in
            // `main.rs::resolve_session_thinking`, which can see which source
            // the number came from. Providers only ever sees the env.
            None => match gates.max_thinking_tokens {
                Some(tokens) if tokens == 0 || tokens < 0 => Some(ThinkingIntent::Disabled),
                Some(_) => None,
                None => validated_effort(options)?.map(|effort| {
                    if effort == "none" {
                        ThinkingIntent::Disabled
                    } else {
                        ThinkingIntent::Adaptive
                    }
                }),
            },
        },
    };
    Ok(if gates.disable_thinking {
        intent.map(|_| ThinkingIntent::Disabled)
    } else {
        intent
    })
}

/// legacy's `hasThinking` as the port models it — the CONFIG view of the
/// thinking gate (`src/services/api/claude.ts:1601-1604`):
/// `thinkingConfig.type !== 'disabled' && !isEnvTruthy(CLAUDE_CODE_DISABLE_THINKING)`.
/// Deliberately NOT the emitted-thinking-block signal: that additionally
/// consults `modelSupportsThinking` (`:1610`), and legacy's temperature gate
/// does not.
///
/// Scope stated honestly: `thinkingConfig.type` is computed at
/// `main.tsx:2462-2492` from (CLI flag, per-model
/// `shouldEnableThinkingByDefault()`, `MAX_THINKING_TOKENS`) — this predicate
/// covers the flag and the env term, i.e. everything the caller controls
/// directly. The model-default term is not consulted, so a model whose legacy
/// default is disabled would send `temperature: 1` there while this port omits
/// it. That divergence is EQUAL across all four wires that share this gate
/// (Anthropic, chat, responses, gemini generationConfig) — recorded, and part
/// of the same remainder family as `temperatureOverride` and the
/// queryHaiku/queryWithModel aux sites.
fn config_has_thinking_enabled(options: &RichOptions, gates: &ThinkingGates) -> bool {
    !matches!(options.thinking_mode.as_deref(), Some("disabled")) && !gates.disable_thinking
}

/// The value half of legacy's temperature rule: `Some(1)` exactly when the
/// config view says thinking is off — the spread
/// `...(temperature !== undefined && { temperature })` (`:1723`) with the
/// `?? 1` fallback, since no `temperatureOverride` source exists in the port
/// yet. The compat wires carry `params.temperature` through unchanged
/// (`openaiCompat.ts:254`, `openaiResponsesCompat.ts:236`,
/// `geminiCompat.ts:296`), so the same value reaches all four bodies; WHERE
/// each puts it is the caller's business (Anthropic/chat/responses: top-level;
/// Gemini: inside `generationConfig`, which is what its conversion does).
/// Returning an Option instead of mutating a body keeps a caller from being
/// able to clobber its own request object by accident.
/// Key ABSENT while thinking is on is what the golden
/// `tool_search_adapter_oracle.jsonl` chat capture shows
/// (`[enable_thinking, max_tokens, messages, model, tools]`).
fn config_temperature(options: &RichOptions, gates: &ThinkingGates) -> Option<Value> {
    (!config_has_thinking_enabled(options, gates)).then(|| json!(1))
}

fn thinking_parameters(
    model: &str,
    kind: ProviderKind,
    max_tokens: u32,
    intent: Option<ThinkingIntent>,
    gates: &ThinkingGates,
) -> Result<Option<Value>> {
    let Some(intent @ (ThinkingIntent::Adaptive | ThinkingIntent::Budget(_))) = intent else {
        return Ok(None);
    };
    let canonical = super::canonical_model_name(model);
    let third_party = matches!(kind, ProviderKind::Bedrock | ProviderKind::Vertex);
    let descriptor = crate::model_catalog::catalog().lookup_known(model, kind);
    let supported = gates
        .capability(model, kind, "thinking")
        .unwrap_or_else(|| {
            descriptor.map_or_else(
                || legacy_thinking_support(&canonical, third_party),
                |descriptor| descriptor.capabilities.thinking,
            )
        });
    if !supported {
        return Ok(None);
    }
    let adaptive = gates
        .capability(model, kind, "adaptive_thinking")
        .unwrap_or_else(|| {
            descriptor.map_or_else(
                || legacy_thinking_adaptive(&canonical, third_party),
                |descriptor| descriptor.capabilities.adaptive_thinking,
            )
        });
    // `claude.ts:1611-1619`: when the model supports adaptive thinking and
    // `CLAUDE_CODE_DISABLE_ADAPTIVE_THINKING` is unset, legacy emits
    // `{type:'adaptive'}` and NEVER reads `budgetTokens` — that read lives in the
    // `else` branch at `:1624-1629`. Letting a `Budget` intent win here (the
    // previous `&& !matches!(intent, ThinkingIntent::Budget(_))`) therefore put
    // `{type:'enabled', budget_tokens}` on the wire where legacy puts
    // `{type:'adaptive'}`, for every adaptive-capable model with a
    // `MAX_THINKING_TOKENS` budget — including the no-flag case, which is the
    // common one.
    if adaptive && !gates.disable_adaptive {
        return Ok(Some(json!({"type":"adaptive"})));
    }
    let upper_limit = if canonical.contains("opus-4-6") || canonical.contains("sonnet-4-6") {
        128_000u64
    } else if canonical.contains("opus-4-1")
        || (canonical.contains("opus-4") && !canonical.contains("opus-4-5"))
    {
        32_000
    } else {
        64_000
    };
    let upper_limit = descriptor.map_or(upper_limit, |d| d.thinking_budget_upper);
    let budget = match intent {
        ThinkingIntent::Budget(tokens) => tokens,
        _ => upper_limit.saturating_sub(1),
    };
    let cap = max_tokens
        .checked_sub(1)
        .context("thinking requires positive max_tokens")?;
    Ok(Some(
        json!({"type":"enabled","budget_tokens":budget.min(u64::from(cap)).max(1)}),
    ))
}

/// Pre-catalog half of `thinking_parameters`, retained for unknown ids and as
/// the differential-test oracle.
fn legacy_thinking_support(canonical: &str, third_party: bool) -> bool {
    if third_party {
        canonical.contains("sonnet-4") || canonical.contains("opus-4")
    } else {
        !canonical.contains("claude-3-")
    }
}

fn legacy_thinking_adaptive(canonical: &str, third_party: bool) -> bool {
    if canonical.contains("opus-4-6") || canonical.contains("sonnet-4-6") {
        true
    } else if ["opus", "sonnet", "haiku"]
        .iter()
        .any(|v| canonical.contains(v))
    {
        false
    } else {
        !third_party
    }
}

struct ChatThinking {
    enabled: bool,
    budget: Option<u64>,
    level: Option<&'static str>,
}

impl ChatThinking {
    fn resolve(
        model: &str,
        max_tokens: u32,
        options: &RichOptions,
        gates: &ThinkingGates,
    ) -> Result<Self> {
        let effort = validated_effort(options)?;
        let intent = thinking_intent(options, gates)?;
        if effort == Some("none") || matches!(intent, None | Some(ThinkingIntent::Disabled)) {
            return Ok(Self {
                enabled: false,
                budget: None,
                level: None,
            });
        }
        // Gateway deployment IDs are opaque. Only an explicit numeric budget
        // should reserve tokens, and it must leave room in the actual wire cap.
        // `thinking_intent` decides whether thinking is on and whether the
        // mode is adaptive; `requested_budget` is the single budget-selection
        // rule. Keeping the env fallback there prevents an explicit adaptive
        // mode from resurrecting MAX_THINKING_TOKENS.
        let requested = super::chat_effort::requested_budget(options, gates.max_thinking_tokens)
            .or_else(|| match intent {
                Some(ThinkingIntent::Budget(tokens)) => Some(tokens),
                _ => None,
            });
        let budget = if let Some(requested) = requested {
            let cap = max_tokens;
            // Too small a cap cannot hold a valid budget; degrade to adaptive
            // (thinking on, no budget) instead of aborting the whole round.
            (cap >= 2).then(|| requested.min(u64::from(cap - 1)).max(1))
        } else {
            None
        };
        // Every named level, including `max`, goes through the same capability
        // gate as the standard Chat/Responses encoder. A special `max` bypass
        // used to put a level on gateway wires whose report already knew the
        // model could not use it.
        let level = match effort.filter(|_| supports_effort(model, ProviderKind::OpenAiChat, gates))
        {
            Some("low") => Some("low"),
            Some("medium") => Some("medium"),
            Some("high") => Some("high"),
            Some("xhigh") => Some("xhigh"),
            Some("max") => Some("max"),
            Some(n) if n.parse::<i64>().is_ok() => Some("high"),
            _ => None,
        };
        Ok(Self {
            enabled: true,
            budget,
            level,
        })
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn report(&self, switch_only: bool) -> super::EffortReport {
        use super::EffortReport as E;
        if !self.enabled {
            return E::Off;
        }
        match (self.level.filter(|_| !switch_only), self.budget) {
            (Some(level), Some(tokens)) => E::RequestedWithBudget {
                level: level.into(),
                tokens,
            },
            (Some(level), None) => E::Requested(level.into()),
            (None, Some(tokens)) => E::Budget(tokens),
            (None, None) if switch_only => E::SwitchOnly,
            (None, None) => E::Auto,
        }
    }
}

fn responses_level(effort: Option<&str>) -> &str {
    match effort {
        Some("max") => "max",
        Some(n) if n.parse::<i64>().is_ok() => "high",
        Some(level) => level,
        None => "medium",
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(super) fn effort_report(
    kind: ProviderKind,
    model: &str,
    max_tokens: u32,
    options: &RichOptions,
    switch_only: bool,
) -> Result<super::EffortReport> {
    use super::EffortReport as E;
    let gates = ThinkingGates::from_env();
    if kind == ProviderKind::OpenAiChat {
        return Ok(ChatThinking::resolve(model, max_tokens, options, &gates)?.report(switch_only));
    }
    let effort = validated_effort(options)?;
    let intent = thinking_intent(options, &gates)?;
    let thinking = thinking_parameters(model, kind, max_tokens, intent, &gates)?;
    Ok(match kind {
        ProviderKind::OpenAiResponses | ProviderKind::Gemini
            if effort == Some("none") || thinking.is_none() =>
        {
            E::Off
        }
        ProviderKind::OpenAiResponses => E::Requested(responses_level(effort).into()),
        ProviderKind::Gemini => match effort {
            Some(level) => {
                gemini_thinking_budget(model, level, gemini_max_tokens(model, max_tokens))?
                    .map_or(E::Unavailable, |budget| E::Budget(budget.into()))
            }
            None => E::Auto,
        },
        _ if matches!(intent, Some(ThinkingIntent::Disabled)) => E::Off,
        _ if let Some(level) = effort
            && supports_effort(model, kind, &gates) =>
        {
            E::Requested(applied_effort(model, kind, level, &gates).into())
        }
        _ => thinking
            .and_then(|v| v["budget_tokens"].as_u64())
            .map_or(E::Auto, E::Budget),
    })
}

/// The session latch behind the first-party 1h-TTL decision
/// (`src/services/api/claude.ts:409-430`).
///
/// Legacy keeps both answers in bootstrap STATE — `getPromptCache1hEligible` /
/// `setPromptCache1hEligible` and `getPromptCache1hAllowlist` /
/// `setPromptCache1hAllowlist`, both starting `null`. The FIRST
/// `should1hCacheTTL` call writes them and every later call reuses the stored
/// value, so a mid-session overage flip or a GrowthBook refresh cannot change
/// `cache_control.ttl` mid-conversation (~20K tokens of server-side prompt
/// cache per flip, `:409-411`).
///
/// The resolvers are arguments rather than fields so the latch is observable:
/// a second call whose resolver would answer differently must still return the
/// first answer. `OnceLock` rather than `Cell` keeps [`PromptCacheGates`]
/// `Sync` like the rest of the struct.
#[derive(Default)]
struct LongTtlLatch {
    /// `getPromptCache1hEligible()` — `null` until the first call.
    user_eligible: OnceLock<bool>,
    /// `getPromptCache1hAllowlist()` — `null` until the first call.
    allowlist: OnceLock<Vec<String>>,
}

impl LongTtlLatch {
    /// `if (userEligible === null) { …; setPromptCache1hEligible(…) }`
    /// (`src/services/api/claude.ts:412-419`).
    fn user_eligible(&self, resolve: impl FnOnce() -> bool) -> bool {
        *self.user_eligible.get_or_init(resolve)
    }

    /// The allowlist half (`src/services/api/claude.ts:421-439`): latch the
    /// config's `allowlist`, then match `query_source` against it. A pattern
    /// ending in `*` is a prefix match, every other pattern is an exact match.
    fn query_source_allowed(
        &self,
        query_source: &str,
        resolve: impl FnOnce() -> Vec<String>,
    ) -> bool {
        let allowlist = self.allowlist.get_or_init(resolve);
        allowlist
            .iter()
            .any(|pattern| match pattern.strip_suffix('*') {
                Some(prefix) => query_source.starts_with(prefix),
                None => query_source == pattern,
            })
    }
}

/// `src/services/api/claude.ts:339` (`getPromptCachingEnabled`) and
/// `src/services/api/claude.ts:364` (`getCacheControl`).
///
/// Legacy resolves the default small/sonnet/opus model and compares the request
/// model against it; this port resolves only the tiers pinned through
/// `ANTHROPIC_DEFAULT_{TIER}_MODEL`, so a build relying on the built-in
/// defaults keeps caching on instead of turning it off by mistake.
#[derive(Default)]
struct PromptCacheGates {
    disable_all: bool,
    disable_haiku: bool,
    disable_sonnet: bool,
    disable_opus: bool,
    /// `getAPIProvider() === 'bedrock' && isEnvTruthy(ENABLE_PROMPT_CACHING_1H_BEDROCK)`
    /// (`src/services/api/claude.ts:402-407`).
    long_ttl_bedrock: bool,
    /// `process.env.USER_TYPE === 'ant'` — the first `userEligible` leg
    /// (`src/services/api/claude.ts:415`). A strict equality, not truthiness.
    long_ttl_ant: bool,
    /// `isClaudeAISubscriber()` (`src/services/api/claude.ts:416`).
    long_ttl_subscriber: bool,
    /// `currentLimits.isUsingOverage` (`src/services/api/claude.ts:416`).
    long_ttl_overage: bool,
    /// `getFeatureValue_CACHED_MAY_BE_STALE('tengu_prompt_cache_1h_config', {})`
    /// `.allowlist ?? []` (`src/services/api/claude.ts:425-430`).
    ///
    /// No GrowthBook client exists in this tree, so production resolves the
    /// flag as ABSENT and this stays empty — legacy's `?? []`. The field is
    /// injected so the wire decision is testable without a live GrowthBook,
    /// the precedent set for the unreadable `tengu_tool_pear` /
    /// `tengu_amber_json_tools` gates at `rust/api.rs:5901-5912` (injected
    /// fields) and `rust/api.rs:5926-5930` (offline `false` in `from_env`).
    long_ttl_allowlist: Vec<String>,
    /// The two `should1hCacheTTL` bootstrap latches (`:409-430`).
    long_ttl: LongTtlLatch,
    /// `isEnvTruthy(process.env.CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS)` — the
    /// kill switch `shouldUseGlobalCacheScope` reads (`src/utils/betas.ts:227-232`).
    disable_experimental_betas: bool,
    pinned: Vec<(String, String)>,
}

impl PromptCacheGates {
    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let truthy = |name: &str| lookup(name).is_some_and(|v| crate::config::is_env_truthy(&v));
        let mut gates = Self {
            disable_all: truthy("DISABLE_PROMPT_CACHING"),
            disable_haiku: truthy("DISABLE_PROMPT_CACHING_HAIKU"),
            disable_sonnet: truthy("DISABLE_PROMPT_CACHING_SONNET"),
            disable_opus: truthy("DISABLE_PROMPT_CACHING_OPUS"),
            long_ttl_bedrock: truthy("ENABLE_PROMPT_CACHING_1H_BEDROCK"),
            // `process.env.USER_TYPE === 'ant'` (strict equality, `:415`).
            long_ttl_ant: lookup("USER_TYPE").is_some_and(|value| value == "ant"),
            // Neither remaining eligibility leg is an environment read:
            // [`Self::from_env`] fills the subscriber leg from the stored
            // credential record, and `currentLimits.isUsingOverage` has no
            // port, so the env-only seam leaves both `false`.
            long_ttl_subscriber: false,
            long_ttl_overage: false,
            // `tengu_prompt_cache_1h_config` is unreadable here, which is
            // legacy's `config.allowlist ?? []` with no cached value.
            long_ttl_allowlist: Vec::new(),
            disable_experimental_betas: truthy("CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS"),
            ..Default::default()
        };
        for tier in ["OPUS", "SONNET", "HAIKU"] {
            if let Some(model) = lookup(&format!("ANTHROPIC_DEFAULT_{tier}_MODEL")) {
                if !model.is_empty() {
                    gates.pinned.push((tier.to_owned(), model));
                }
            }
        }
        gates
    }

    /// The production seam. `isClaudeAISubscriber()` is the stored-credential
    /// flag (`crate::auth::stored_subscriber_flags_from_process().0`, the same
    /// leg `rust/api.rs:3080-3082` uses). `currentLimits.isUsingOverage` has no
    /// counterpart in this tree, so the overage leg stays `false` — legacy's
    /// value for a subscriber that never entered overage, and an overage flip
    /// could only ever REMOVE the 1h TTL.
    fn from_env() -> Self {
        let mut gates = Self::from_lookup(|name| std::env::var(name).ok());
        gates.long_ttl_subscriber = crate::auth::stored_subscriber_flags_from_process().0;
        gates
    }

    /// `src/services/api/claude.ts:339-362`. Caching defaults to on: every gate
    /// here can only turn it off.
    fn enabled(&self, model: &str) -> bool {
        if self.disable_all {
            return false;
        }
        for (tier, disabled) in [
            ("HAIKU", self.disable_haiku),
            ("SONNET", self.disable_sonnet),
            ("OPUS", self.disable_opus),
        ] {
            if !disabled {
                continue;
            }
            let matches_default = self.pinned.iter().any(|(pinned_tier, pinned)| {
                pinned_tier.as_str() == tier && pinned.eq_ignore_ascii_case(model)
            });
            if matches_default {
                return false;
            }
        }
        true
    }

    /// The source-less `querySource`. Legacy's `should1hCacheTTL` treats an
    /// undefined source as "match nothing" (`src/services/api/claude.ts:433`),
    /// so it always resolves to the 5m marker (`getCacheControl`, `:364-380`).
    ///
    /// The two production marker sites in this file take the real source from
    /// the request ([`ProviderAdapter::rich_body_with_source`]): legacy threads
    /// `options.querySource` into `buildSystemPromptBlocks({ querySource })`
    /// (`:3351-3374`, the system-block marker) and into
    /// `addCacheBreakpoints(..., querySource)` (`:3201-3240` → `:598`/`:643`,
    /// the single message marker), so both breakpoints of one request carry
    /// the SAME TTL decision. This constant is what the source-less seam —
    /// [`ProviderAdapter::rich_body`], which the transport called before the
    /// source was threaded — and the "no source" tests pass.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    const NO_QUERY_SOURCE: Option<&'static str> = None;

    /// `src/services/api/claude.ts:364-380`: `{ type: 'ephemeral' }`, plus
    /// `ttl: '1h'` when [`Self::should_1h_ttl`] says so. No Rust caller asks
    /// for `scope: 'global'`.
    fn marker(&self, kind: ProviderKind, query_source: Option<&str>) -> Value {
        if self.should_1h_ttl(kind, query_source) {
            json!({"type":"ephemeral","ttl":"1h"})
        } else {
            json!({"type":"ephemeral"})
        }
    }

    /// `should1hCacheTTL` (`src/services/api/claude.ts:399-440`).
    ///
    /// 3P Bedrock callers opt in with `ENABLE_PROMPT_CACHING_1H_BEDROCK` and
    /// manage their own billing, so no GrowthBook gate applies to them — that
    /// arm returns before any latch or allowlist read (`:402-407`). Everyone
    /// else must clear two session latches: the user is `USER_TYPE === 'ant'`
    /// or a Claude.ai subscriber that is NOT in overage (`:412-419`), and
    /// `query_source` matches the latched allowlist (`:423-439`).
    ///
    /// `tengu_prompt_cache_1h_config` is a GrowthBook value this tree cannot
    /// read (no client), so [`Self::long_ttl_allowlist`] is empty offline and
    /// the first-party arm never fires — identical to legacy's `?? []` fallback
    /// with no cached value.
    fn should_1h_ttl(&self, kind: ProviderKind, query_source: Option<&str>) -> bool {
        if kind == ProviderKind::Bedrock && self.long_ttl_bedrock {
            return true;
        }
        let user_eligible = self.long_ttl.user_eligible(|| {
            self.long_ttl_ant || (self.long_ttl_subscriber && !self.long_ttl_overage)
        });
        if !user_eligible {
            return false;
        }
        // `querySource !== undefined` (`:433`).
        let Some(query_source) = query_source else {
            return false;
        };
        self.long_ttl
            .query_source_allowed(query_source, || self.long_ttl_allowlist.clone())
    }

    /// `getCacheControl`'s scope term (`src/services/api/claude.ts:364-380`):
    /// `scope` is serialized ONLY for `'global'`; an `'org'` scope is the plain
    /// marker. `ttl` is orthogonal and already resolved by [`Self::marker`].
    fn marker_for_scope(
        &self,
        kind: ProviderKind,
        scope: Option<super::CacheScope>,
        query_source: Option<&str>,
    ) -> Value {
        let mut marker = self.marker(kind, query_source);
        if scope == Some(super::CacheScope::Global) {
            marker["scope"] = json!("global");
        }
        marker
    }

    /// `shouldUseGlobalCacheScope` (`src/utils/betas.ts:227-232`): first-party
    /// Anthropic only (Bedrock/Vertex are 3P and never matched
    /// `getAPIProvider() === 'firstParty'`), killed by
    /// `CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS`.
    ///
    /// Legacy's fourth provider, `foundry` (`src/utils/model/providers.ts:11-12`),
    /// is rejected at provider selection in this port
    /// (`rust/config.rs:3201-3203`), so `Anthropic` here is the first-party arm.
    fn global_scope_enabled(&self, kind: ProviderKind) -> bool {
        kind == ProviderKind::Anthropic && !self.disable_experimental_betas
    }

    /// `needsToolBasedCacheMarker` (`src/services/api/claude.ts:1213-1220`):
    /// with global caching on, a per-user MCP tool that will actually render
    /// (not deferred) makes the system prompt tool-based, so the global split is
    /// skipped and each block takes org scope.
    fn needs_tool_based_cache_marker(&self, kind: ProviderKind, tools: &[ToolDefinition]) -> bool {
        self.global_scope_enabled(kind)
            && tools
                .iter()
                .any(|tool| crate::mcp::is_mcp_tool_name(&tool.name) && !tool.defer_loading)
    }
}

fn anthropic_rich_body(
    kind: ProviderKind,
    model: &str,
    max_tokens: u32,
    messages: &[RichMessage],
    options: &RichOptions,
    stream: bool,
    query_source: Option<&str>,
) -> Result<Value> {
    anthropic_rich_body_with(
        kind,
        model,
        max_tokens,
        messages,
        options,
        stream,
        &PromptCacheGates::from_env(),
        query_source,
    )
}

fn anthropic_rich_body_with(
    kind: ProviderKind,
    model: &str,
    max_tokens: u32,
    messages: &[RichMessage],
    options: &RichOptions,
    stream: bool,
    cache: &PromptCacheGates,
    query_source: Option<&str>,
) -> Result<Value> {
    let gates = ThinkingGates::from_env();
    let caching = cache.enabled(model);
    let effort = validated_effort(options)?;
    let intent = thinking_intent(options, &gates)?;
    let mut system = Vec::new();
    let mut rest = Vec::new();
    for (index, m) in messages.iter().enumerate() {
        validate_role(&m.role)?;
        if m.content.is_empty() {
            bail!("rich message content cannot be empty");
        }
        if m.role == "system" {
            if let [ContentBlock::Text(t)] = m.content.as_slice() {
                // A caller may hand the adapter legacy's `SystemPrompt` array
                // already split (one message per element), or one joined string
                // — which is what `system_prompt::wire_text` produces today.
                // `expand_system_prompt_text` restores the boundary marker and
                // CLI prefix elements when the join preserved them, so the
                // static prefix still gets its `scope:'global'` block
                // (PROTO-002/003). `splitSysPromptPrefix` groups the elements;
                // it never looks at message boundaries.
                let elements = super::expand_system_prompt_text(t);
                if cache.global_scope_enabled(kind) {
                    system.extend(elements);
                } else {
                    // Defence in depth for a caller that sets
                    // `PromptInput.global_cache` for a wire this adapter does
                    // NOT scope globally: `splitSysPromptPrefix`'s default arm
                    // treats the marker as ordinary text, so it would reach the
                    // model. The marker is cache metadata only
                    // (`src/constants/prompts.ts:114-115`).
                    system.extend(elements.into_iter().filter(|element| {
                        element != crate::system_prompt::SYSTEM_PROMPT_DYNAMIC_BOUNDARY
                    }));
                }
            } else {
                bail!("system message requires text");
            }
        } else if m.role == "assistant" && m.content.iter().all(is_thinking_block)
            && !crate::query_helpers::is_anthropic_recovery_pair(m, messages.get(index + 1))
        {
            // Legacy `filterOrphanedThinkingOnlyMessages`
            // (`src/utils/messages.ts:4996-5063`, run by normalizeMessagesForAPI
            // at `:2311`) drops a thinking-only assistant message unless a
            // same-`message.id` sibling carries other content. A RichMessage is
            // already the whole merged response, so it has no such sibling.
            // A complete native-only response followed by our recovery meta
            // user is a retained exchange, with its original response boundary.
            continue;
        } else {
            rest.push(json!({"role":m.role,"content":anthropic_blocks(m)?}));
        }
    }
    // Legacy `filterTrailingThinkingFromLastAssistant`
    // (`src/utils/messages.ts:4786-4833`, run at `:2321-2322`): the API refuses
    // a final assistant message that ends in thinking, so trailing thinking
    // blocks of the last message are removed. Its `[No message content]`
    // placeholder for an all-thinking message cannot be reached here because
    // the orphan filter above already dropped such a message.
    if let Some(last) = rest.last_mut().filter(|last| last["role"] == "assistant") {
        if let Some(blocks) = last["content"].as_array_mut() {
            while blocks.last().is_some_and(|block| {
                matches!(
                    block["type"].as_str(),
                    Some("thinking" | "redacted_thinking")
                )
            }) {
                blocks.pop();
            }
        }
    }
    // The capability gates above resolve against the *raw* `model`, exactly as
    // legacy computes `getPromptCachingEnabled`/`modelSupportsThinking`/
    // `modelSupportsEffort` from `options.model` before the `[1m]` window marker
    // is ever stripped. Only the wire field is normalized: legacy sends
    // `model: normalizeModelStringForAPI(options.model)`
    // (`src/services/api/claude.ts:1706`, again on the non-streaming fallback at
    // `:873`), and `normalizeModelStringForAPI` is `stripModelContextSuffix`
    // (`src/utils/model/model.ts:744-746` → `src/utils/context.ts:78-80`). The
    // `[1m]` marker is a client-side context selector, not part of the id the
    // Messages API accepts, so `claude-sonnet-4-6[1m]` still goes out as
    // `claude-sonnet-4-6`. Bedrock and Vertex remove this field after building
    // it, so the normalization is inert for them and only Anthropic sends it.
    // Legacy prepends the attribution block as the FIRST system prompt element
    // (`src/services/api/claude.ts:1364-1371`), before any CLI prefix or
    // user-supplied prompt. The fingerprint is computed from the normalized
    // message list, so it must be derived from `rest` (the wire messages), not
    // the pre-normalization `messages`. `splitSysPromptPrefix` turns this
    // element into its own cache-unmarked first block.
    if !system
        .iter()
        .any(|block| block.starts_with("x-anthropic-billing-header"))
    {
        let fingerprint = super::compute_fingerprint_from_messages(&rest);
        let header = super::attribution_header(&fingerprint, None);
        if !header.is_empty() {
            system.insert(0, header);
        }
    }
    let wire_model = super::strip_model_context_suffix(model);
    let mut body = json!({"model":wire_model,"max_tokens":max_tokens,"messages":rest});
    if !system.is_empty() {
        // `system` is ALWAYS a block array: legacy's `buildSystemPromptBlocks`
        // (`src/services/api/claude.ts:3350-3374`) is
        // `splitSysPromptPrefix(...).map(block => ({ type:'text', text,
        //   ...(enablePromptCaching && block.cacheScope !== null && {cache_control}) }))`
        // — `.map` on an array, with no string-returning path anywhere. The
        // caching gate chooses whether a block CARRIES THE MARKER, never the
        // parameter's TYPE. Audit row #8 (`gap_system_param_is_a_block_array_even_
        // with_caching_disabled`) recorded the port degrading to a bare string
        // when caching was off; that branch is removed rather than widened, and
        // the green test that used to pin the string now pins the array.
        //
        // Segmentation is `splitSysPromptPrefix` (`src/utils/api.ts:321-435`),
        // ported byte-faithfully in `api.rs`. Each system message is one element
        // of legacy's `SystemPrompt` array; the helper groups the elements by
        // content (attribution header, CLI prefix, boundary-separated
        // static/dynamic), joins the rest with `'\n\n'`, and assigns each
        // block's cache scope. This replaces the previous single-block join,
        // which both used `'\n'` between elements and could not carry separate
        // scopes.
        //
        // `skipGlobalCacheForSystemPrompt` is `needsToolBasedCacheMarker`
        // (`src/services/api/claude.ts:1213-1220`, computed from the advertised
        // MCP tools); `global_cache_enabled` is `shouldUseGlobalCacheScope()`
        // (`src/utils/betas.ts:227-232`).
        let skip_global_cache = cache.needs_tool_based_cache_marker(kind, &options.tools);
        let global_cache_enabled = cache.global_scope_enabled(kind);
        let blocks =
            super::split_sys_prompt_prefix(&system, skip_global_cache, global_cache_enabled);
        let blocks = blocks
            .into_iter()
            .map(|block| {
                let mut value = json!({"type":"text","text":block.text});
                // `...(enablePromptCaching && block.cacheScope !== null &&
                // {cache_control})` (`claude.ts:3366-3372`): a null scope keeps
                // the block unmarked even when caching is on.
                if caching && block.cache_scope.is_some() {
                    // `buildSystemPromptBlocks`'s marker
                    // (`src/services/api/claude.ts:3366-3372`, whose
                    // `getCacheControl({ scope, querySource })` sits at
                    // `:3368-3371`) — the system prompt is the first cache
                    // breakpoint. Legacy passes the SAME `options.querySource`
                    // here as the message marker below, so one request cannot
                    // carry two different TTLs.
                    value["cache_control"] =
                        cache.marker_for_scope(kind, block.cache_scope, query_source);
                }
                value
            })
            .collect::<Vec<_>>();
        body["system"] = json!(blocks);
    }
    // Legacy always sends the `tools` key, even when the request advertises no
    // tools: the shared parameter builder returns `tools: allTools`
    // unconditionally (`src/services/api/claude.ts:1717`), and the tool-less
    // helpers pass `tools: []` straight into that same builder via
    // `queryModelWithoutStreaming` → `queryModel` (`:3412`, `:3471` → `:736`).
    // Omitting the key for a tool-less query changes the body shape the API
    // sees, so build the (possibly empty) array unconditionally.
    body["tools"] = Value::Array(
        options
            .tools
            .iter()
            .map(|tool| {
                let (name, description, input) = schema(tool)?;
                let mut definition =
                    json!({"name":name,"description":description,"input_schema":input});
                if tool.defer_loading {
                    definition["defer_loading"] = json!(true);
                }
                Ok(definition)
            })
            .collect::<Result<Vec<_>>>()?,
    );
    if caching {
        // NO tool-schema marker, deliberately. An earlier version of this block
        // put `cache_control` on the last tool, citing
        // `src/services/api/claude.ts:1394` ("toolSchemas (which carries the
        // cache_control marker)"). That comment is stale and the code refutes it
        // on every path (audit gap #15, closed 2026-10-24):
        //   * the ONE production builder is `filteredTools.map(tool =>
        //     toolToAPISchema(tool, {...}))` at `:1243-1252` and it passes
        //     `deferLoading` but NOT `cacheControl`;
        //   * `schema.cache_control` is written only at `src/utils/api.ts:229`,
        //     gated on `options.cacheControl`, and grepping `cacheControl` across
        //     all of `src/` finds only that definition plus unrelated field/
        //     variable names in `promptCacheBreakDetection.ts` — zero call sites;
        //   * `allTools = [...toolSchemas, ...extraToolSchemas]` (`:1402`) is then
        //     sent verbatim as `tools: allTools` (`:1717`).
        // So in legacy the cached prefix for tools is the array ORDER (tools
        // precede system-adjacent message content per the API's own prefix
        // model), never a marker inside a tool definition, and adding one here
        // changed bytes the API hashes for cache hits.
        //
        // The two marker sites that ARE real: the system block above
        // (`claude.ts:3368`) and the single message-level marker below
        // (`:3216`, per `user/assistantMessageToMessageParam` `:609`-`:669`).
        // `src/services/api/claude.ts:3216` — exactly one message-level marker
        // per request: the last block of the final message. The legacy skip for
        // a trailing `thinking`/`redacted_thinking` block
        // (`src/services/api/claude.ts:659-673`) is kept for placement parity;
        // as in legacy, where the trailing-thinking filter also runs first,
        // that filter above leaves it no input to act on.
        if let Some(messages) = body["messages"].as_array_mut() {
            if let Some(last) = messages.last_mut() {
                if let Some(blocks) = last["content"].as_array_mut() {
                    if let Some(block) = blocks.last_mut() {
                        let block_type = block["type"].as_str().unwrap_or("");
                        if block_type != "thinking" && block_type != "redacted_thinking" {
                            // `addCacheBreakpoints(..., querySource)`
                            // (`src/services/api/claude.ts:3201-3240`) hands the
                            // request's source to
                            // `user/assistantMessageToMessageParam`, whose
                            // `getCacheControl({ querySource })` is this marker
                            // (`:609`, `:621`, `:654`, `:669`).
                            block["cache_control"] = cache.marker(kind, query_source);
                        }
                    }
                }
            }
        }
    }
    if let Some(c) = choice(options, kind)? {
        body["tool_choice"] = c;
    }
    if supports_effort(model, kind, &gates) {
        if let Some(effort) = effort {
            // Preserve configureEffortParams' raw `none` output; the caller
            // controls which models expose that choice. No vendor acceptance
            // is inferred from this request-shape parity.
            body["output_config"] = json!({"effort":applied_effort(model, kind, effort, &gates)});
        }
        if kind == ProviderKind::Bedrock && (effort.is_some() || intent.is_some()) {
            body["anthropic_beta"] = json!([EFFORT_BETA]);
        }
    }
    // `src/services/api/claude.ts:484-507` `configureTaskBudgetParams` runs
    // after `configureEffortParams` in the shared params builder
    // (`:1563-1581`), so `output_config` keeps `effort` first and gains
    // `task_budget` second. That gate is `shouldIncludeFirstPartyOnlyBetas()`
    // plus the `'task_budget' in outputConfig` early return, which is why
    // Bedrock/Vertex bodies never carry it. The matching beta header is added
    // by the request layer from this serialized body, not here.
    super::apply_task_budget(
        &mut body,
        options.task_budget.as_ref(),
        kind,
        &super::BetaGates::from_env(),
    );
    if let Some(thinking) = thinking_parameters(model, kind, max_tokens, intent, &gates)? {
        body["thinking"] = thinking;
    }
    // Audit gap #23, closed 2026-10-24: `temperature` is sent on the config-only
    // `!hasThinking` branch. legacy (`src/services/api/claude.ts:1601-1604`) is
    //   hasThinking = thinkingConfig.type !== 'disabled'
    //               && !isEnvTruthy(CLAUDE_CODE_DISABLE_THINKING)
    // and then (:1699-1701, :1723)
    //   temperature = !hasThinking ? (options.temperatureOverride ?? 1) : undefined
    //   ...(temperature !== undefined && { temperature })
    // Two things this must NOT be, both of which an obvious implementation would
    // get wrong:
    //   * not gated on whether a `thinking` block was actually emitted — that
    //     depends on `modelSupportsThinking` too (`:1610`), so an
    //     unsupported-thinking model with thinking requested has
    //     `hasThinking === true` and NO temperature, while the emitted-block
    //     signal would say otherwise. `intent` above is the block signal; the
    //     predicate below is deliberately the config signal.
    //   not "always send 1": while thinking is enabled the API requires 1
    //     anyway and legacy OMITS the key — `temperature_is_omitted_while_
    //     thinking_is_enabled` pins that, and sending it there is the
    //     divergence that test exists to catch.
    // `options.temperatureOverride` (`:698`, set from
    // `apiQueryHookHelper.ts:102`) has no equivalent in this port yet, so the
    // `?? 1` fallback is the only reachable branch. Recorded, not silently
    // dropped: an override source is a separate gap. (An earlier draft also
    // listed the compat wires — openaiCompat.ts:254,
    // openaiResponsesCompat.ts:236, geminiCompat.ts:296 — as a second gap;
    // that one has since CLOSED, same rule through
    // `config_temperature`, guarded by
    // `config_temperature_reaches_all_four_wires_in_their_own_spelling`.)
    // A THIRD recorded remainder — CLOSED for compact, partially open elsewhere,
    // 2026-10-25 (r55-compact-think). In legacy the gate is a per-call-site
    // parameter, not only the CLI flag: `queryHaiku` (`claude.ts:3379`, forced at
    // `:3411`), `queryWithModel` (`:3438`, forced at `:3470`) and the compaction
    // summarizer (`compact.ts:1305`) each pass `{type:'disabled'}`, so legacy
    // sends `temperature: 1` on those requests. This paragraph previously named
    // THREE ports-side sites as leaving `thinking_mode: None`, and two of the
    // three were wrong — which matters because a lane was briefed off that list
    // and went to look for a call site that does not exist:
    //   * `tool_use_summary.rs` was never one. It builds a `RichOptions` and sets
    //     `thinking_mode: Some("disabled")` (now `:634`), so it already took the
    //     rich path's rule.
    //   * "the verification sender" does not exist in this port at all. Legacy's
    //     `verifyApiKey` (`claude.ts:536`) has exactly one caller,
    //     `src/hooks/useApiKeyVerification.ts:64`, and that hook is unported.
    //     Verified by grep both directions (`verify*` over `rust/` -> no send
    //     site; `verifyApiKey` over `src/` -> that one hook), not by reading this
    //     comment. Being precise about the scope, because auth code that DOES
    //     dial exists nearby: `auth login --authorization-code` performs a real
    //     PKCE exchange (`auth.rs:516 manual_login_capture`, pinned by
    //     `manual_login_exchanges_authorization_code_with_pkce_fields`). That is
    //     a token EXCHANGE, not legacy's cheap "is this key valid" probe, so it
    //     is not the missing site — and it is why a blanket "login issues no
    //     request" would have been false. An earlier draft of this paragraph said
    //     exactly that, relayed from a lane report; corrected on the grep.
    //   * `request_compact_summary` was the real one. It now sends
    //     `AuxThinking::Disabled` (see `api::send_cancelable_aux`), which is what
    //     closes the remainder — and the same term also drops the
    //     `clear_thinking` context-management strategy, because legacy derives
    //     both from `hasThinking` (`claude.ts:1639-1643` ->
    //     `apiMicrocompact.ts:78-87`).
    // STILL OPEN and NOT claimed fixed: `tty/prompt_suggestion.rs:315` uses plain
    // `send`. Legacy's `src/services/PromptSuggestion/promptSuggestion.ts` does
    // not reference `queryHaiku`/`queryWithModel`/`thinkingConfig`, so the
    // disabled-thinking rule probably does not apply — but that file's actual
    // request path was not traced, so this is UNVERIFIED, not settled. Fixing a
    // comment by guessing the next fact is how the above list got written.
    // The gate and the value both come from `config_temperature` so all four
    // anthropic-shape/compat bodies share one spelling (its doc records why
    // the gate is config-only and what is NOT in it).
    if let Some(temperature) = config_temperature(options, &gates) {
        body["temperature"] = temperature;
    }
    // Audit gap #22, closed 2026-10-24: `metadata` on EVERY anthropic-family
    // request. legacy spreads it into the shared params object
    // (`src/services/api/claude.ts:1720`, builder at `:509-534`), and
    // Bedrock/Vertex build their request from those SAME params (the SDK calls
    // at `:1847`/`:1893`/`:1921` pass the object through), so it belongs in
    // this one builder rather than at each caller. The OpenAI/Gemini compat
    // paths rebuild the request field-by-field and never carry `metadata`
    // (gemini/openai conversions take a named list — `temperature`, `tools`,
    // …) — which is why Chat/Responses/Gemini bodies must NOT get it here;
    // `anthropic_rich_body_with` already serves only the three anthropic-shape
    // adapters, so unconditional placement matches on all and is absent on the
    // compat family exactly as in legacy. Value shape + the recorded
    // key-order and account_uuid divergences: `api::api_metadata_value`.
    body["metadata"] = crate::api::api_metadata();
    if stream {
        body["stream"] = json!(true);
    }
    Ok(body)
}

impl ProviderAdapter for Anthropic {
    fn path(&self) -> &'static str {
        "messages"
    }
    fn kind(&self) -> ProviderKind {
        ProviderKind::Anthropic
    }
    fn auth_scheme(&self) -> AuthScheme {
        AuthScheme::AnthropicApiKey
    }
    fn endpoint_query(&self, _stream: bool) -> Option<String> {
        // Legacy reaches the Messages API through the SDK's BETA namespace
        // (`client.beta.messages`), whose URL carries `?beta=true` on both the
        // streaming and the non-streaming call. The audit measured
        // `POST /v1/messages?beta=true` from legacy and `POST /v1/messages`
        // from this port (PROTO-005). The body is unchanged; only the path
        // suffix differs. Bedrock/Vertex are excluded deliberately: their SDK
        // clients use their own resource paths, and the cloud request shape is
        // outside what the probe measured.
        Some("beta=true".to_owned())
    }
    fn body(
        &self,
        model: &str,
        max_tokens: u32,
        messages: &[Message],
        stream: bool,
    ) -> Result<Value> {
        let system = messages
            .iter()
            .filter(|m| m.role == "system")
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let rest = messages
            .iter()
            .filter(|m| m.role != "system")
            .collect::<Vec<_>>();
        let mut body = json!({"model":model,"max_tokens":max_tokens,"messages":rest});
        if !system.is_empty() {
            body["system"] = json!(system)
        };
        if stream {
            body["stream"] = json!(true)
        };
        Ok(body)
    }
    fn text(&self, response: &Value) -> Result<String> {
        let blocks = response["content"]
            .as_array()
            .context("missing Anthropic content blocks")?;
        if blocks
            .iter()
            .any(|b| b["type"] != "text" || !b["text"].is_string())
        {
            bail!(
                "unsupported provider response: non-text Anthropic content block (tool/reasoning unavailable)"
            );
        }
        nonempty(
            blocks
                .iter()
                .filter_map(|b| b["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n"),
        )
    }
    fn rich_body_with_source(
        &self,
        model: &str,
        max_tokens: u32,
        messages: &[RichMessage],
        options: &RichOptions,
        stream: bool,
        query_source: Option<&str>,
    ) -> Result<Value> {
        anthropic_rich_body(
            self.kind(),
            model,
            max_tokens,
            messages,
            options,
            stream,
            query_source,
        )
    }
    fn turn(&self, response: &Value) -> Result<ProviderTurn> {
        let mut turn = empty_turn();
        set_response_id(&mut turn, response);
        turn.stop_reason = response["stop_reason"].as_str().map(str::to_owned);
        turn.usage = response.get("usage").cloned();
        for block in response["content"]
            .as_array()
            .context("missing Anthropic content blocks")?
        {
            match block["type"].as_str().unwrap_or("") {
                "text" => turn.content.push(ContentBlock::Text(
                    block["text"]
                        .as_str()
                        .context("invalid Anthropic text")?
                        .into(),
                )),
                "tool_use" => push_call(
                    &mut turn,
                    tool_identity_field(&block["id"])?,
                    tool_identity_field(&block["name"])?,
                    &block["input"],
                )?,
                // Legacy keeps the response content as the API returned it
                // (`src/services/api/claude.ts:676-679` replays it unchanged),
                // so both blocks are carried whole for the next request.
                //
                // A `thinking` block may legitimately carry NO `signature` on
                // the non-streaming path. Legacy initialises the field to `''`
                // the moment it opens a thinking block and only overwrites it
                // if a `signature_delta` arrives (`claude.ts:2173-2174`), and
                // its non-streaming call carries `message.content` out without
                // ever re-reading it (`:876-888`); the only place legacy reads
                // `.signature` at all is the streaming delta handler
                // (`:2269-2284`). So legacy never rejects an unsigned block --
                // not on turn 1, and not on a follow-up, because it doesn't
                // validate the field where it builds the next request.
                //
                // This port's STREAMING parser matches legacy: `thinking: ''`
                // and `signature: ''` on open (see `PartialThinking` and
                // `content_block_start`), and an unsigned block is replayed as
                // `signature: ""`. The non-streaming parser used to be STRICTER
                // -- `block["signature"].as_str()?` errored when the key was
                // absent -- so a provider that returns `{thinking, type}` with
                // no signature killed the turn at parse with
                // "invalid Anthropic thinking signature" while the streaming
                // path handled the identical bytes. That is user-visible on the
                // default `--output-format text`/`json` path, i.e. a plain
                // `codeness "prompt"`, against the compat proxies this fork
                // exists for. Fixed to default `""` here, exactly as the
                // streaming path does.
                //
                // The replay-safety property the old fail-close protected is
                // NOT lost, only relocated: an Anthropic-signed thinking block
                // with no signature still cannot be sent back as signed on a
                // follow-up -- see the `reasoning` arm of `anthropic_wire_blocks`
                // and the pinned
                // `unsigned_and_opaque_reasoning_still_fails_before_follow_up`.
                // What changed is that a *provider* returning an unsigned block
                // is no longer refused on the turn that receives it.
                "thinking" => turn.content.push(ContentBlock::Thinking {
                    thinking: block["thinking"]
                        .as_str()
                        .context("invalid Anthropic thinking")?
                        .into(),
                    signature: block["signature"].as_str().unwrap_or_default().to_owned(),
                }),
                "redacted_thinking" => turn.content.push(ContentBlock::RedactedThinking {
                    data: block["data"]
                        .as_str()
                        .context("invalid Anthropic redacted_thinking data")?
                        .into(),
                }),
                other => bail!("unsupported Anthropic content block: {other}"),
            }
        }
        if turn.stop_reason.as_deref() == Some("max_tokens") {
            turn.status = TurnStatus::Incomplete("max_tokens".into());
        }
        Ok(turn)
    }
}
impl ProviderAdapter for Chat {
    fn path(&self) -> &'static str {
        "chat/completions"
    }
    fn kind(&self) -> ProviderKind {
        ProviderKind::OpenAiChat
    }
    fn auth_scheme(&self) -> AuthScheme {
        AuthScheme::Bearer
    }
    fn body(
        &self,
        model: &str,
        max_tokens: u32,
        messages: &[Message],
        stream: bool,
    ) -> Result<Value> {
        let mut body = json!({"model":model,"max_tokens":max_tokens,"messages":messages});
        if stream {
            body["stream"] = json!(true);
        }
        Ok(body)
    }
    /// Plain-text (non-rich) Chat read.
    ///
    /// Tool calls are refused, and the honest reason is that this reader is
    /// **legacy-invisible**: legacy never issues a request whose response this
    /// code parses. `createOpenAICompatStream` hardcodes `stream: true`
    /// (`src/services/api/openaiCompat.ts:287`), its only caller hands the
    /// reader to the SSE adapter (`src/services/api/claude.ts:1932-1941`), and
    /// all of `src/` touches `choices` in exactly two places — the request type
    /// declaration (`openaiCompat.ts:62`) and that stream chunk parser
    /// (`:358`). There is no legacy conversion of a chat `tool_calls` body into
    /// content to port, so the bail is a Rust-side fail-closed policy choice,
    /// not ported behavior. It is the right policy here because the two
    /// reachable callers cannot use a call anyway, and a call *replaces* the
    /// answer this reader can only return as a `String`:
    /// `request_compact_summary` needs summary text (`rust/main.rs:1603-1604`,
    /// via `send_cancelable`) and prompt suggestions need the suggestion text
    /// (`rust/tty/prompt_suggestion.rs:307`, via `send`). `Responses::text`
    /// refuses on the same grounds (`non-message Responses output`).
    ///
    /// `reasoning_content` is skipped instead of refused. That field accompanies
    /// the answer rather than replacing it, and this reader has nowhere to put
    /// it, so refusing would fail a reachable production call for no wire
    /// reason: `ApiClient::send` builds its body through `Chat::body`
    /// (`providers.rs:961`), which never declares `tools`, yet a thinking model
    /// still sets `reasoning_content`. Both callers above would then hard-fail
    /// on a response whose summary text is present and usable. This matches
    /// `Gemini::text` (`providers.rs:1541-1548`), the only other adapter with a
    /// sidecar thought field, which `continue`s past `thought` parts while still
    /// refusing a bare `functionCall`.
    fn text(&self, response: &Value) -> Result<String> {
        let message = response
            .pointer("/choices/0/message")
            .context("missing OpenAI chat message")?;
        if message.get("tool_calls").is_some() {
            bail!("unsupported provider response: OpenAI tool content");
        }
        nonempty(message["content"].as_str().unwrap_or_default().to_owned())
    }
    fn rich_body_with_source(
        &self,
        model: &str,
        max_tokens: u32,
        messages: &[RichMessage],
        options: &RichOptions,
        stream: bool,
        query_source: Option<&str>,
    ) -> Result<Value> {
        // The OpenAI chat-completions wire has no `cache_control` breakpoint,
        // so the source is unused by design.
        let _ = query_source;
        let mut wire = Vec::new();
        for m in messages {
            validate_role(&m.role)?;
            if m.content.is_empty() {
                bail!("rich message content cannot be empty");
            }
            wire.extend(chat_messages(m)?);
        }
        let mut body = json!({"model":model,"max_tokens":max_tokens,"messages":wire});
        if !options.tools.is_empty() {
            body["tools"] = Value::Array(function_schemas(&options.tools, true)?);
        }
        if let Some(c) = choice(options, ProviderKind::OpenAiChat)? {
            body["tool_choice"] = c;
        }
        let gates = ThinkingGates::from_env();
        let plan = ChatThinking::resolve(model, max_tokens, options, &gates)?;
        body["enable_thinking"] = json!(plan.enabled);
        if let Some(budget) = plan.budget {
            body["thinking_budget"] = json!(budget);
        }
        if let Some(level) = plan.level {
            body["reasoning_effort"] = json!(level);
        }
        if let Some(temperature) = config_temperature(options, &gates) {
            body["temperature"] = temperature;
        }
        if stream {
            body["stream"] = json!(true);
            body["stream_options"] = json!({"include_usage":true});
        }
        Ok(body)
    }
    fn turn(&self, response: &Value) -> Result<ProviderTurn> {
        let choices = response["choices"]
            .as_array()
            .context("missing Chat choices")?;
        if choices.len() != 1 {
            bail!("unsupported Chat response: expected exactly one choice");
        }
        let message = &choices[0]["message"];
        let mut turn = empty_turn();
        set_response_id(&mut turn, response);
        turn.stop_reason = choices[0]["finish_reason"]
            .as_str()
            .map(chat_finish_reason)
            .map(str::to_owned);
        turn.usage = response.get("usage").cloned();
        if let Some(text) = message["content"].as_str() {
            turn.content.push(ContentBlock::Text(text.into()));
        } else if let Some(parts) = message["content"].as_array() {
            for part in parts {
                if part["type"] != "text" {
                    bail!("unsupported Chat content block");
                }
                turn.content.push(ContentBlock::Text(
                    part["text"].as_str().context("invalid Chat text")?.into(),
                ));
            }
        }
        if let Some(text) = chat_reasoning_text(message) {
            turn.content.push(ContentBlock::Reasoning(text.into()));
        }
        let output_cut = choices[0]["finish_reason"] == "length";
        if output_cut {
            turn.status = TurnStatus::Incomplete("length".into());
        }
        if let Some(calls) = message["tool_calls"].as_array() {
            let parts = calls.iter().enumerate().map(|(i, call)| {
                if !call.is_object() || call["type"] != "function" {
                    return Err(InvalidProviderToolArguments::invalid_identity().into());
                }
                Ok((
                    i,
                    chat_call_field(&call["id"], output_cut, "id")?,
                    chat_call_field(&call["function"]["name"], output_cut, "name")?,
                    chat_call_field(&call["function"]["arguments"], output_cut, "arguments")?,
                ))
            });
            if let Some(batch) = chat_tool_batch(parts, output_cut)? {
                for (_, call) in batch {
                    turn.content.push(ContentBlock::ToolUse(call.clone()));
                    turn.tool_calls.push(call);
                }
            } else {
                turn.status = TurnStatus::TruncatedToolBatch;
            }
        }
        Ok(turn)
    }
}
impl ProviderAdapter for Responses {
    fn path(&self) -> &'static str {
        "responses"
    }
    fn kind(&self) -> ProviderKind {
        ProviderKind::OpenAiResponses
    }
    fn auth_scheme(&self) -> AuthScheme {
        AuthScheme::Bearer
    }
    fn body(
        &self,
        model: &str,
        max_tokens: u32,
        messages: &[Message],
        stream: bool,
    ) -> Result<Value> {
        let instructions = messages
            .iter()
            .filter(|m| m.role == "system")
            .map(|m| m.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let input = messages
            .iter()
            .filter(|m| m.role != "system")
            .map(|m| json!({"role":m.role,"content":m.content}))
            .collect::<Vec<_>>();
        let mut body = json!({"model":model,"max_output_tokens":max_tokens,"input":input});
        if !instructions.is_empty() {
            body["instructions"] = json!(instructions);
        }
        if stream {
            body["stream"] = json!(true);
        }
        Ok(body)
    }
    fn text(&self, response: &Value) -> Result<String> {
        if response["status"] != "completed" {
            bail!(
                "provider returned incomplete or failed Responses result (missing completed status)"
            );
        }
        let items = response["output"]
            .as_array()
            .context("missing Responses output")?;
        let mut text = Vec::new();
        for item in items {
            // A reasoning item is a sidecar to the answer, not a replacement
            // for it — exactly like Chat's `reasoning_content` skipped above
            // and Gemini's `thought` parts. Refusing it would fail a response
            // whose message text is present and usable.
            if item["type"] == "reasoning" {
                continue;
            }
            if item["type"] != "message" {
                bail!(
                    "unsupported provider response: non-message Responses output (tool unavailable)"
                );
            }
            let blocks = item["content"]
                .as_array()
                .context("missing Responses message content")?;
            for block in blocks {
                if block["type"] != "output_text" || !block["text"].is_string() {
                    bail!("unsupported provider response: non-text Responses output");
                }
                text.push(block["text"].as_str().unwrap_or_default());
            }
        }
        nonempty(text.join("\n"))
    }
    fn rich_body_with_source(
        &self,
        model: &str,
        max_tokens: u32,
        messages: &[RichMessage],
        options: &RichOptions,
        stream: bool,
        query_source: Option<&str>,
    ) -> Result<Value> {
        // The Responses wire has no `cache_control` breakpoint, so the source
        // is unused by design.
        let _ = query_source;
        let mut instructions = Vec::new();
        let mut input = Vec::new();
        for m in messages {
            validate_role(&m.role)?;
            if m.content.is_empty() {
                bail!("rich message content cannot be empty");
            }
            if m.role == "system" {
                if let [ContentBlock::Text(t)] = m.content.as_slice() {
                    instructions.push(t.clone());
                } else {
                    bail!("system message requires text");
                }
            } else {
                input.extend(response_items(m)?);
            }
        }
        let mut body = json!({"model":model,"max_output_tokens":max_tokens,"input":input});
        if !instructions.is_empty() {
            body["instructions"] = json!(instructions.join("\n"));
        }
        if !options.tools.is_empty() {
            body["tools"] = Value::Array(function_schemas(&options.tools, false)?);
        }
        if let Some(c) = choice(options, ProviderKind::OpenAiResponses)? {
            body["tool_choice"] = c;
        }
        let effort = validated_effort(options)?;
        let gates = ThinkingGates::from_env();
        let intent = thinking_intent(options, &gates)?;
        if effort != Some("none")
            && supports_effort(model, self.kind(), &gates)
            && thinking_parameters(model, self.kind(), max_tokens, intent, &gates)?.is_some()
        {
            body["reasoning"] = json!({"effort":responses_level(effort),"summary":"auto"});
        }
        // Responses conversion passes `temperature: input.temperature` through
        // (`src/services/api/openaiResponsesCompat.ts:236`); same undefined-
        // drops-key semantics as chat above.
        if let Some(temperature) = config_temperature(options, &gates) {
            body["temperature"] = temperature;
        }
        if stream {
            body["stream"] = json!(true);
        }
        Ok(body)
    }
    fn turn(&self, response: &Value) -> Result<ProviderTurn> {
        let mut turn = empty_turn();
        set_response_id(&mut turn, response);
        turn.usage = response.get("usage").cloned();
        turn.status = match response["status"]
            .as_str()
            .context("missing Responses status")?
        {
            "completed" => TurnStatus::Completed,
            "failed" => TurnStatus::Failed(
                response
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("provider failed")
                    .into(),
            ),
            "incomplete" => TurnStatus::Incomplete(
                response
                    .pointer("/incomplete_details/reason")
                    .and_then(Value::as_str)
                    .unwrap_or("provider incomplete")
                    .into(),
            ),
            other => TurnStatus::Incomplete(format!("Responses status {other}")),
        };
        // Stop reason is assigned after the output scan below: legacy derives it
        // from whether the turn carried a call, never from `status` (see
        // `responses_stop_reason`).
        let mut saw_tool_call = false;
        let output: &[Value] = match response.get("output") {
            Some(value) => value
                .as_array()
                .context("invalid Responses output")?
                .as_slice(),
            None if turn.status != TurnStatus::Completed => &[],
            None => bail!("missing Responses output"),
        };
        validate_responses_tool_identities(output)?;
        if matches!(&turn.status, TurnStatus::Incomplete(reason) if reason == "max_output_tokens")
            && output.iter().any(|item| item["type"] == "function_call")
        {
            turn.status = TurnStatus::TruncatedToolBatch;
        }
        for item in output {
            match item["type"].as_str().unwrap_or("") {
                "message" => {
                    for block in item["content"]
                        .as_array()
                        .context("missing Responses content")?
                    {
                        match block["type"].as_str().unwrap_or("") {
                            "output_text" => turn.content.push(ContentBlock::Text(
                                block["text"]
                                    .as_str()
                                    .context("invalid Responses text")?
                                    .into(),
                            )),
                            other => bail!("unsupported Responses content block: {other}"),
                        }
                    }
                }
                "function_call" if turn.status == TurnStatus::TruncatedToolBatch => {
                    let raw = item["arguments"].as_str().ok_or_else(InvalidProviderToolArguments::invalid_field)?;
                    validate_cut_tool_arguments(raw)?;
                }
                "function_call" => {
                    let raw = item["arguments"]
                        .as_str()
                        .ok_or_else(InvalidProviderToolArguments::invalid_field)?;
                    let args = tool_arguments(raw)?;
                    // Legacy's stop flag flips per *arguments delta*, not per
                    // call item (`openaiResponsesCompat.ts:500-511`), so an
                    // item that carries no argument text at all is not a
                    // tool_use stop. `raw.is_empty()` is that condition in the
                    // non-stream shape.
                    saw_tool_call |= !raw.is_empty();
                    push_call(
                        &mut turn,
                        tool_identity_field(&item["call_id"])?,
                        tool_identity_field(&item["name"])?,
                        &args,
                    )?;
                }
                "reasoning" => {
                    turn.content.push(ContentBlock::ResponsesReasoning(super::ResponsesReasoningItem::received(item)?));
                }
                other => bail!("unsupported Responses output item: {other}"),
            }
        }
        turn.stop_reason = Some(responses_stop_reason(saw_tool_call).into());
        super::responses_reasoning::validate_received_turn(&turn)?;
        Ok(turn)
    }
}

fn gemini_model(model: &str) -> Result<&str> {
    if model.is_empty()
        || model.contains(['/', '?', '#', ':'])
        || model.chars().any(char::is_whitespace)
    {
        bail!(
            "Gemini model name must be nonempty and must not contain '/', ':', '?', '#' or whitespace"
        );
    }
    Ok(model)
}

fn gemini_image_part(url: &str) -> Result<Value> {
    if let Some((mime, data)) = url
        .strip_prefix("data:")
        .and_then(|value| value.split_once(";base64,"))
    {
        if !matches!(
            mime,
            "image/png" | "image/jpeg" | "image/gif" | "image/webp"
        ) || data.is_empty()
        {
            bail!("unsupported image data URL");
        }
        return Ok(json!({"inlineData":{"mimeType":mime,"data":data}}));
    }
    bail!("Gemini accepts images only as base64 data URLs; remote image URLs are unsupported")
}

fn gemini_parts(message: &RichMessage, names: &BTreeMap<String, String>) -> Result<Vec<Value>> {
    let mut parts = Vec::new();
    for block in &message.content {
        match (message.role.as_str(), block) {
            ("user", ContentBlock::Text(text)) => parts.push(json!({"text":text})),
            ("user", ContentBlock::Image(url)) => parts.push(gemini_image_part(url)?),
            // `geminiCompat.ts:153-176` maps only text and image parts, so a
            // PDF `document` block drops out exactly as it does for the
            // OpenAI-family adapters.
            ("user", ContentBlock::Document { .. }) => {}
            ("user", ContentBlock::ToolResult(result)) => {
                let name = names.get(&result.id).with_context(|| {
                    format!(
                        "Gemini tool result {} has no matching tool_use in this conversation",
                        result.id
                    )
                })?;
                parts.push(
                    json!({"functionResponse":{"name":name,"response":{"content":compat_tool_result_value(result)}}}),
                );
            }
            (
                "user",
                ContentBlock::ToolReferences {
                    id,
                    names: references,
                },
            ) => {
                let name = names.get(id).with_context(|| {
                    format!("Gemini tool reference result {id} has no matching tool_use")
                })?;
                parts.push(json!({"functionResponse":{"name":name,"response":{"content":references.iter().map(|name| json!({"type":"tool_reference","tool_name":name})).collect::<Vec<_>>()}}}));
            }
            ("assistant", ContentBlock::Text(text)) => parts.push(json!({"text":text})),
            ("assistant", ContentBlock::ToolUse(call)) => {
                parts.push(json!({"functionCall":{"name":call.name,"args":call.input}}))
            }
            ("assistant", ContentBlock::Reasoning(_)) => bail!(
                "Gemini thought signatures are not persisted; this session cannot safely replay an assistant turn with thinking"
            ),
            // Legacy keeps only non-empty `text` and `tool_use` blocks of an
            // assistant message (`src/services/api/geminiCompat.ts:248-262`), so
            // Anthropic-signed thinking is not sent to Gemini.
            (
                "assistant",
                ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. },
            ) => {}
            (_, ContentBlock::Reasoning(_)) => {
                bail!("reasoning is only valid on assistant messages")
            }
            _ => bail!("content block is invalid for {} role", message.role),
        }
    }
    Ok(parts)
}

/// Gemini 2.5 Pro and Flash accept 65,536 output tokens. The 8192-token
/// fallback is for older models and gateways with an opaque deployment id.
pub(super) fn gemini_max_tokens(model: &str, max_tokens: u32) -> u32 {
    if ["gemini-2.5-pro", "gemini-2.5-flash"].iter().any(|prefix| {
        model
            .strip_prefix(*prefix)
            .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('-'))
    }) {
        max_tokens.min(65_536)
    } else {
        max_tokens.min(super::COMPAT_OUTPUT_DEFAULT)
    }
}

/// Both thoughts and the final answer consume `maxOutputTokens`. For small
/// caps, reserve half the available output (up to 1024 tokens) for the answer.
fn gemini_thinking_budget(model: &str, effort: &str, output_cap: u32) -> Result<Option<u32>> {
    let wanted = match effort {
        "none" => return Ok(None),
        "low" => 1024,
        "medium" => 4096,
        "high" | "xhigh" | "max" => 8192,
        level if level.parse::<i64>().is_ok() => 8192,
        other => bail!("unsupported Gemini reasoning_effort: {other}"),
    };
    let available = output_cap - output_cap.div_ceil(2).min(1024);
    let minimum = if model.starts_with("gemini-2.5-pro") {
        128
    } else if model.starts_with("gemini-2.5-flash-lite") {
        512
    } else {
        1
    };
    Ok((available >= minimum).then(|| wanted.min(available)))
}

fn gemini_usage(usage: Option<&Value>) -> Option<Value> {
    let usage = usage?.as_object()?;
    let count = |key| usage.get(key).and_then(Value::as_u64);
    let prompt = count("promptTokenCount");
    let tools = count("toolUsePromptTokenCount");
    let candidates = count("candidatesTokenCount");
    let thoughts = count("thoughtsTokenCount");
    // GenerateContent reports prompts, tool prompts, generated candidates
    // and thoughts as separate terms of totalTokenCount. Thinking shares the
    // output allowance with visible text and generated tool calls.
    let reported_sum = |left: Option<u64>, right: Option<u64>| match (left, right) {
        (Some(left), Some(right)) => Some(left.saturating_add(right)),
        _ => left.or(right),
    };
    let input = reported_sum(prompt, tools);
    let output = reported_sum(candidates, thoughts);
    let total = count("totalTokenCount").or_else(|| {
        input
            .zip(output)
            .map(|(input, output)| input.saturating_add(output))
    });
    let mut normalized = json!({});
    for (key, value) in [
        ("input_tokens", input),
        ("output_tokens", output),
        ("total_tokens", total),
    ] {
        if let Some(n) = value {
            normalized[key] = json!(n);
        }
    }
    if let Some(n) = thoughts {
        normalized["output_tokens_details"] = json!({"reasoning_tokens":n});
    }
    Some(normalized)
}

/// Published output ceilings on api.openai.com. Gateways can use these model
/// names for different deployments, so their own model listing takes precedence.
pub(super) fn official_openai_output_limit(model: &str) -> Option<u32> {
    // OpenAI snapshot ids append an ISO date to the unversioned model id.
    let family = model
        .len()
        .checked_sub(11)
        .and_then(|start| {
            let suffix = model.get(start..)?.as_bytes();
            suffix
                .iter()
                .enumerate()
                .all(|(i, byte)| match i {
                    0 | 5 | 8 => *byte == b'-',
                    _ => byte.is_ascii_digit(),
                })
                .then(|| &model[..start])
        })
        .unwrap_or(model);
    match model {
        "gpt-4o-2024-05-13" => Some(4096),
        _ => match family {
            "gpt-5.4" | "gpt-5.4-mini" | "gpt-5" | "gpt-5-mini" => Some(128_000),
            "o4-mini" | "o3" | "o3-mini" | "o1" => Some(100_000),
            "o1-mini" => Some(65_536),
            "gpt-4.1" | "gpt-4.1-mini" | "gpt-4.1-nano" => Some(32_768),
            "gpt-4o" | "gpt-4o-mini" => Some(16_384),
            "gpt-4-turbo" => Some(4096),
            _ => None,
        },
    }
}

/// Legacy `mapFinishReason` (`src/services/api/openaiCompat.ts:313-317`):
/// `tool_calls` -> `tool_use`, `length` -> `max_tokens`, anything else ->
/// `end_turn`. Chat's raw finish token is never a stop reason in legacy — the
/// only legacy reader of a chat completion is the SSE adapter, and it maps
/// through this function at both emit sites (`:524` and `:542`) — so the raw
/// token must not reach `result.stop_reason` here either.
pub fn chat_finish_reason(reason: &str) -> &'static str {
    if reason == "tool_calls" {
        "tool_use"
    } else if reason == "length" {
        "max_tokens"
    } else {
        "end_turn"
    }
}

/// A Chat choice may finish on the same frame as its final delta. After that,
/// gateways can still send usage or repeat the finish reason before closing.
pub(super) fn chat_stream_finish<'a>(
    seen: &mut Option<String>,
    choice: &'a Value,
) -> Result<Option<&'a str>> {
    let reason = choice["finish_reason"]
        .as_str()
        .filter(|s| !s.trim().is_empty());
    if let Some(previous) = seen.as_deref() {
        if let Some(delta) = choice["delta"].as_object() {
            for (field, value) in delta {
                if field == "role"
                    || value.is_null()
                    || value.as_str() == Some("")
                    || value.as_array().is_some_and(Vec::is_empty)
                {
                    continue;
                }
                if field == "tool_calls" {
                    bail!("Chat tool delta after finish_reason");
                }
                bail!("Chat {field} delta after finish_reason");
            }
        }
        if reason.is_some_and(|reason| reason != previous) {
            bail!("Chat stream sent conflicting finish reasons");
        }
        return Ok(None);
    }
    if let Some(reason) = reason {
        *seen = Some(reason.to_owned());
    }
    Ok(reason)
}

/// The Anthropic-shaped stop reason for a Responses terminal, which is the
/// legacy adapter's `stopReason` variable — a two-value flag, not a mapping of
/// the provider's status. It starts at `'end_turn'`
/// (`src/services/api/openaiResponsesCompat.ts:360`), flips to `'tool_use'`
/// only when function-call arguments actually arrive
/// (`:500-511`), and is then reported verbatim (`:573`, `:591`). Legacy never
/// reads `response.status` for the stop: it takes usage off
/// `response.completed` (`:514-517`) and throws on `response.failed`
/// (`:519-521`), and it does not handle `response.incomplete` at all, so a
/// truncated Responses turn stops as `end_turn`. The truncation is therefore
/// carried by `TurnStatus::Incomplete` here, not by the stop reason; inventing
/// an `incomplete -> max_tokens` rule would be divergence with no spec behind
/// it (Chat's `length -> max_tokens` is different — legacy maps it explicitly
/// at `openaiCompat.ts:315`).
fn responses_stop_reason(saw_tool_call: bool) -> &'static str {
    if saw_tool_call {
        "tool_use"
    } else {
        "end_turn"
    }
}

/// Legacy `mapGeminiFinishReason`: only MAX_TOKENS is distinguished, every other
/// terminal reason (STOP, SAFETY, RECITATION, ...) reports `end_turn`.
fn gemini_stop_reason(reason: &str) -> &'static str {
    if reason == "MAX_TOKENS" {
        "max_tokens"
    } else {
        "end_turn"
    }
}

fn gemini_candidate<'a>(response: &'a Value) -> Result<&'a Value> {
    if let Some(reason) = response
        .pointer("/promptFeedback/blockReason")
        .and_then(Value::as_str)
    {
        bail!("Gemini blocked the prompt: {reason}");
    }
    let candidates = response["candidates"]
        .as_array()
        .context("missing Gemini candidates")?;
    if candidates.len() != 1 {
        bail!("unsupported Gemini response: expected exactly one candidate");
    }
    Ok(&candidates[0])
}

impl ProviderAdapter for Gemini {
    fn path(&self) -> &'static str {
        "models"
    }
    fn kind(&self) -> ProviderKind {
        ProviderKind::Gemini
    }
    fn auth_scheme(&self) -> AuthScheme {
        AuthScheme::GoogleApiKey
    }
    fn version_prefix(&self) -> Option<&'static str> {
        None
    }
    fn endpoint_path(&self, model: &str, stream: bool) -> Result<String> {
        let model = gemini_model(model)?;
        Ok(format!(
            "models/{model}:{}",
            if stream {
                "streamGenerateContent"
            } else {
                "generateContent"
            }
        ))
    }
    fn endpoint_query(&self, stream: bool) -> Option<String> {
        // Gemini selects SSE with `alt=sse`; the URL, not a body flag, picks streaming.
        stream.then(|| "alt=sse".to_owned())
    }
    fn body(
        &self,
        model: &str,
        max_tokens: u32,
        messages: &[Message],
        _stream: bool,
    ) -> Result<Value> {
        gemini_model(model)?;
        let system = messages
            .iter()
            .filter(|message| message.role == "system")
            .map(|message| message.content.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let mut contents = Vec::new();
        for message in messages.iter().filter(|message| message.role != "system") {
            if message.content.is_empty() {
                continue;
            }
            let role = if message.role == "assistant" {
                "model"
            } else {
                "user"
            };
            contents.push(json!({"role":role,"parts":[{"text":message.content}]}));
        }
        if contents.is_empty() {
            bail!("Gemini request requires at least one non-system message");
        }
        let wire_max = gemini_max_tokens(model, max_tokens);
        let mut body = json!({"contents":contents,"generationConfig":{"maxOutputTokens":wire_max}});
        if !system.is_empty() {
            body["systemInstruction"] = json!({"parts":[{"text":system}]});
        }
        Ok(body)
    }
    fn text(&self, response: &Value) -> Result<String> {
        let candidate = gemini_candidate(response)?;
        let parts = candidate
            .pointer("/content/parts")
            .and_then(Value::as_array)
            .context("missing Gemini candidate parts")?;
        let mut text = Vec::new();
        for part in parts {
            if part.get("thought") == Some(&json!(true)) {
                continue;
            }
            if part.get("functionCall").is_some() {
                bail!(
                    "unsupported provider response: non-text Gemini function call (tool/reasoning unavailable)"
                );
            }
            if part.get("inlineData").is_some() {
                bail!("unsupported provider response: non-text Gemini inline data");
            }
            if let Some(value) = part["text"].as_str() {
                text.push(value);
            }
        }
        nonempty(text.join(""))
    }
    fn rich_body_with_source(
        &self,
        model: &str,
        max_tokens: u32,
        messages: &[RichMessage],
        options: &RichOptions,
        _stream: bool,
        query_source: Option<&str>,
    ) -> Result<Value> {
        // The Gemini wire has no cache-control breakpoint (`getCacheControl`
        // is an Anthropic Messages shape), so the source is unused by design.
        let _ = query_source;
        gemini_model(model)?;
        let mut names = BTreeMap::new();
        let mut contents = Vec::new();
        let mut system = Vec::new();
        for message in messages {
            validate_role(&message.role)?;
            if message.content.is_empty() {
                bail!("rich message content cannot be empty");
            }
            if message.role == "system" {
                if let [ContentBlock::Text(text)] = message.content.as_slice() {
                    system.push(text.clone());
                } else {
                    bail!("system message requires text");
                }
                continue;
            }
            // Gemini may omit call IDs; synthesized IDs restart each response.
            // Resolve results against preceding calls, not the last same-ID call
            // anywhere in the complete history (which mislabels older results).
            for block in &message.content {
                if let ContentBlock::ToolUse(call) = block {
                    names.insert(call.id.clone(), call.name.clone());
                }
            }
            let parts = gemini_parts(message, &names)?;
            if parts.is_empty() {
                continue;
            }
            let role = if message.role == "assistant" {
                "model"
            } else {
                "user"
            };
            contents.push(json!({"role":role,"parts":parts}));
        }
        if contents.is_empty() {
            bail!("Gemini request requires at least one non-system message");
        }
        let mut body = json!({"contents":contents});
        if !system.is_empty() {
            body["systemInstruction"] = json!({"parts":[{"text":system.join("\n")}]});
        }
        if !options.tools.is_empty() {
            body["tools"] = json!([{
                "functionDeclarations": options.tools.iter().map(|tool| {
                    let (name, description, input) = schema(tool)?;
                    Ok(json!({"name":name,"description":description,"parameters":input}))
                }).collect::<Result<Vec<_>>>()?
            }]);
        }
        if let Some(config) = choice(options, ProviderKind::Gemini)? {
            body["toolConfig"] = config;
        }
        let output_cap = gemini_max_tokens(model, max_tokens);
        let mut generation = json!({"maxOutputTokens":output_cap});
        let effort = validated_effort(options)?;
        let gates = ThinkingGates::from_env();
        let intent = thinking_intent(options, &gates)?;
        // The gemini conversion puts temperature INSIDE generationConfig
        // (`src/services/api/geminiCompat.ts:295-296`, reading the passed
        // `input.temperature`), unlike chat/responses where it is top-level —
        // same value rule, different spelling.
        if let Some(temperature) = config_temperature(options, &gates) {
            generation["temperature"] = temperature;
        }
        if effort != Some("none")
            && thinking_parameters(model, self.kind(), max_tokens, intent, &gates)?.is_some()
        {
            let mut thinking = json!({"includeThoughts":true});
            if let Some(effort) = effort {
                if let Some(budget) = gemini_thinking_budget(model, effort, output_cap)? {
                    thinking["thinkingBudget"] = json!(budget);
                    generation["thinkingConfig"] = thinking;
                }
            } else {
                generation["thinkingConfig"] = thinking;
            }
        }
        body["generationConfig"] = generation;
        Ok(body)
    }
    fn turn(&self, response: &Value) -> Result<ProviderTurn> {
        let candidate = gemini_candidate(response)?;
        let mut turn = empty_turn();
        set_response_id(&mut turn, response);
        turn.usage = gemini_usage(response.get("usageMetadata"));
        if let Some(reason) = candidate["finishReason"].as_str() {
            turn.stop_reason = Some(gemini_stop_reason(reason).to_owned());
            if reason == "MAX_TOKENS" {
                turn.status = TurnStatus::Incomplete("max_tokens".into());
            }
        }
        if let Some(parts) = candidate
            .pointer("/content/parts")
            .and_then(Value::as_array)
        {
            let mut counter = 0usize;
            for part in parts {
                if part.get("thought") == Some(&json!(true)) {
                    bail!(
                        "Gemini thought signatures are not persisted; this session cannot safely replay an assistant turn with thinking"
                    );
                }
                if let Some(text) = part["text"].as_str() {
                    if !text.is_empty() {
                        turn.content.push(ContentBlock::Text(text.into()));
                    }
                    continue;
                }
                if let Some(call) = part.get("functionCall") {
                    counter += 1;
                    let name = tool_identity_field(&call["name"])?;
                    let args = gemini_tool_arguments(call)?;
                    push_call(&mut turn, &format!("toolu_gemini_{counter}"), name, &args)?;
                    continue;
                }
                if part.get("inlineData").is_some() {
                    bail!("unsupported provider response: non-text Gemini inline data");
                }
            }
        }
        if turn.content.is_empty() && turn.status == TurnStatus::Completed {
            bail!("completed Gemini response has no output");
        }
        Ok(turn)
    }
}

impl ProviderAdapter for Bedrock {
    fn path(&self) -> &'static str {
        "model"
    }
    fn kind(&self) -> ProviderKind {
        ProviderKind::Bedrock
    }
    fn auth_scheme(&self) -> AuthScheme {
        AuthScheme::Signed
    }
    fn version_prefix(&self) -> Option<&'static str> {
        None
    }
    fn endpoint_path(&self, model: &str, stream: bool) -> Result<String> {
        if model.is_empty()
            || model.contains(['/', '?', '#'])
            || model.chars().any(char::is_whitespace)
        {
            bail!("Bedrock model id must be nonempty and must not contain '/', '?' or '#'");
        }
        Ok(format!(
            "model/{model}/{}",
            if stream {
                "invoke-with-response-stream"
            } else {
                "invoke"
            }
        ))
    }
    fn body(
        &self,
        model: &str,
        max_tokens: u32,
        messages: &[Message],
        stream: bool,
    ) -> Result<Value> {
        let mut body = ANTHROPIC.body(model, max_tokens, messages, stream)?;
        body["anthropic_version"] = json!(BEDROCK_ANTHROPIC_VERSION);
        if body
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == "ToolSearch"))
        {
            body["anthropic_beta"] = json!(["tool-search-tool-2025-10-19"]);
        }
        if let Some(map) = body.as_object_mut() {
            // Bedrock carries the model in the URL and frames streaming itself.
            map.remove("model");
            map.remove("stream");
        }
        Ok(body)
    }
    fn text(&self, response: &Value) -> Result<String> {
        ANTHROPIC.text(response)
    }
    fn rich_body_with_source(
        &self,
        model: &str,
        max_tokens: u32,
        messages: &[RichMessage],
        options: &RichOptions,
        stream: bool,
        query_source: Option<&str>,
    ) -> Result<Value> {
        let mut body = anthropic_rich_body(
            self.kind(),
            model,
            max_tokens,
            messages,
            options,
            stream,
            query_source,
        )?;
        body["anthropic_version"] = json!(BEDROCK_ANTHROPIC_VERSION);
        if body
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == "ToolSearch"))
        {
            let betas = body
                .as_object_mut()
                .context("Bedrock request body is not an object")?
                .entry("anthropic_beta")
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .context("invalid Bedrock beta list")?;
            let beta = json!("tool-search-tool-2025-10-19");
            if !betas.contains(&beta) {
                betas.push(beta);
            }
        }
        if let Some(map) = body.as_object_mut() {
            map.remove("model");
            map.remove("stream");
        }
        Ok(body)
    }
    fn turn(&self, response: &Value) -> Result<ProviderTurn> {
        ANTHROPIC.turn(response)
    }
}

impl ProviderAdapter for Vertex {
    fn path(&self) -> &'static str {
        "publishers/anthropic/models"
    }
    fn kind(&self) -> ProviderKind {
        ProviderKind::Vertex
    }
    fn auth_scheme(&self) -> AuthScheme {
        AuthScheme::Signed
    }
    fn version_prefix(&self) -> Option<&'static str> {
        None
    }
    fn endpoint_path(&self, model: &str, stream: bool) -> Result<String> {
        if model.is_empty()
            || model.contains(['/', '?', '#'])
            || model.chars().any(char::is_whitespace)
        {
            bail!("Vertex model id must be nonempty and must not contain '/', '?' or '#'");
        }
        // The project/location prefix lives in the configured base URL.
        Ok(format!(
            "publishers/anthropic/models/{model}:{}",
            if stream {
                "streamRawPredict"
            } else {
                "rawPredict"
            }
        ))
    }
    fn body(
        &self,
        model: &str,
        max_tokens: u32,
        messages: &[Message],
        stream: bool,
    ) -> Result<Value> {
        let mut body = ANTHROPIC.body(model, max_tokens, messages, stream)?;
        body["anthropic_version"] = json!(VERTEX_ANTHROPIC_VERSION);
        if let Some(map) = body.as_object_mut() {
            map.remove("model");
        }
        Ok(body)
    }
    fn text(&self, response: &Value) -> Result<String> {
        ANTHROPIC.text(response)
    }
    fn rich_body_with_source(
        &self,
        model: &str,
        max_tokens: u32,
        messages: &[RichMessage],
        options: &RichOptions,
        stream: bool,
        query_source: Option<&str>,
    ) -> Result<Value> {
        let mut body = anthropic_rich_body(
            self.kind(),
            model,
            max_tokens,
            messages,
            options,
            stream,
            query_source,
        )?;
        body["anthropic_version"] = json!(VERTEX_ANTHROPIC_VERSION);
        if let Some(map) = body.as_object_mut() {
            map.remove("model");
        }
        Ok(body)
    }
    fn turn(&self, response: &Value) -> Result<ProviderTurn> {
        ANTHROPIC.turn(response)
    }
}

/// Stateful parser for one SSE response. Only a protocol completion event commits the turn.
pub struct RichStream {
    kind: ProviderKind,
    pub turn: ProviderTurn,
    finished: bool,
    first_token: bool,
    emitted: bool,
    tool_parts: std::collections::BTreeMap<usize, PartialTool>,
    text_parts: std::collections::BTreeMap<usize, String>,
    reasoning_parts: std::collections::BTreeMap<usize, String>,
    /// Anthropic `thinking` blocks, keyed by the provider's block index. They
    /// are kept apart from `reasoning_parts` because the signature has to
    /// survive into the turn for replay.
    thinking_parts: std::collections::BTreeMap<usize, PartialThinking>,
    /// Anthropic `redacted_thinking` blocks: index -> opaque `data`.
    redacted_parts: std::collections::BTreeMap<usize, String>,
    /// Anthropic `content_block_start` block type, keyed by the provider's own
    /// block index. Legacy looks the block up by index for every delta and
    /// throws when it was never opened (`src/services/api/claude.ts:2192-2203`)
    /// or when it is not the type the delta requires (`:2273-2283` for
    /// `signature_delta`, `:2287-2297` for `thinking_delta`), so the parser has
    /// to know which type each index holds.
    anthropic_block_types: std::collections::BTreeMap<usize, &'static str>,
    /// Provider tool ordinal -> block key. Chat repeats one slot ordinal across
    /// continuation frames and Responses reuses `output_index` for the call's
    /// argument deltas, so the mapping has to survive frames.
    tool_slots: std::collections::BTreeMap<usize, usize>,
    /// The single text block for formats without a provider block index. Legacy
    /// allocates it once behind a `textStarted` guard
    /// (`src/services/api/openaiCompat.ts:388-401`), so later text deltas
    /// append to the same block instead of opening a second one.
    text_slot: Option<usize>,
    /// Responses sends the same part in delta, part-done, item-done and final
    /// response events. Each part owns one block across all of those frames.
    responses_parts: BTreeMap<(u64, ResponsesTextKind, u64), usize>,
    responses_native: BTreeMap<u64, (usize, super::ResponsesReasoningItem)>,
    responses_completed: BTreeMap<u64, Value>,
    responses_identities: BTreeMap<u64, String>,
    responses_kinds: BTreeMap<u64, String>,
    /// Next free content-block key. Chat and Responses have no block index of
    /// their own that can be trusted (Chat's `tool_calls[].index` restarts at
    /// 0, Responses reuses `output_index` for text and calls), so blocks are
    /// numbered in arrival order from here.
    next_block_key: usize,
    saw_anthropic_stop: bool,
    chat_finish: Option<String>,
    /// Tool-use ids already emitted at `content_block_stop`. The turn is still
    /// assembled by [`Self::finish`], and its caller skips these ids when it
    /// emits the completed turn so each call reaches the executor exactly once.
    streamed_tool_ids: std::collections::BTreeSet<String>,
    /// An EOF-shaped argument error cannot be classified as truncation until
    /// the terminal stop reason arrives. No subsequent call may dispatch past
    /// this barrier while that decision is pending.
    pending_tool_arguments: Option<InvalidProviderToolArguments>,
    closed_anthropic_blocks: std::collections::BTreeSet<usize>,
    early_tools: bool,
}
#[derive(Default)]
struct PartialTool {
    id: String,
    name: String,
    args: String,
    /// Anthropic opens a tool block with an object before streaming JSON.
    /// Use it only when no argument delta arrived (including zero-arg calls).
    initial_input: Option<Value>,
    saw_argument_delta: bool,
}

impl PartialTool {
    fn arguments(&self) -> Result<Value> {
        if !self.saw_argument_delta {
            if let Some(arguments) = &self.initial_input {
                return Ok(arguments.clone());
            }
        }
        tool_arguments(&self.args)
    }

    fn merge_responses_arguments(&mut self, arguments: &str) -> Result<()> {
        let suffix = arguments
            .strip_prefix(&self.args)
            .ok_or_else(InvalidProviderToolArguments::inconsistent_snapshot)?;
        self.args.push_str(suffix);
        Ok(())
    }
}
/// Legacy opens a thinking block with both fields empty "to ensure field
/// exists even if signature_delta never arrives"
/// (`src/services/api/claude.ts:2168-2176`), so an empty signature is a valid
/// end state and is replayed as such.
#[derive(Default)]
struct PartialThinking {
    thinking: String,
    signature: String,
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum ResponsesTextKind {
    Answer,
    Summary,
    Reasoning,
}

enum ResponsesTextUpdate<'a> {
    Delta(&'a str),
    Snapshot(&'a str),
}

/// Re-emit an error-shaped SSE body as the envelope the retry classifier
/// expects, preserving the provider's own type/code.
///
/// Both stream readers (`RichStream::accept` and `StreamState::accept` in
/// `api.rs`) share this rule: a bare `"message"` such as `Overloaded` would be
/// classified as `MalformedSse`, turning a retryable overload or rate limit
/// into a terminal turn.
pub(crate) fn provider_error_envelope(value: &Value) -> String {
    let error = &value["error"];
    let message = error
        .as_str()
        .or_else(|| error.pointer("/message").and_then(Value::as_str))
        .or_else(|| value.pointer("/message").and_then(Value::as_str))
        .unwrap_or("provider error");
    let kind = error
        .pointer("/type")
        .and_then(Value::as_str)
        .or_else(|| error.pointer("/code").and_then(Value::as_str))
        .unwrap_or("provider_error");
    format!(
        "provider SSE error: {}",
        json!({"error": {"type": kind, "message": message}})
    )
}

fn validate_responses_completed_snapshot(previous: &Value, snapshot: &Value) -> Result<()> {
    let previous = previous.as_object().ok_or_else(|| super::responses_reasoning::protocol_error("Responses completed output item is not an object"))?;
    if !snapshot.is_object() || previous.iter().any(|(key, value)| snapshot.get(key) != Some(value)) {
        return Err(super::responses_reasoning::protocol_error("Responses terminal output conflicts with a completed output item"));
    }
    Ok(())
}

fn validate_responses_terminal_manifest(completed: &BTreeMap<u64, Value>, response: &Value) -> Result<()> {
    let Some(output) = response.get("output") else {
        return Ok(());
    };
    let output = output.as_array().ok_or_else(|| super::responses_reasoning::protocol_error("Responses terminal output must be an array when present"))?;
    for (ordinal, previous) in completed {
        let snapshot = usize::try_from(*ordinal).ok().and_then(|ordinal| output.get(ordinal))
            .ok_or_else(|| super::responses_reasoning::protocol_error("Responses terminal output omitted a completed output item"))?;
        validate_responses_completed_snapshot(previous, snapshot)?;
    }
    Ok(())
}

impl RichStream {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(format: ApiFormat) -> Self {
        Self::for_kind(ProviderKind::from_format(format))
    }
    pub fn for_kind(kind: ProviderKind) -> Self {
        Self {
            kind,
            turn: empty_turn(),
            finished: false,
            first_token: false,
            emitted: false,
            tool_parts: Default::default(),
            text_parts: Default::default(),
            reasoning_parts: Default::default(),
            thinking_parts: Default::default(),
            redacted_parts: Default::default(),
            anthropic_block_types: Default::default(),
            tool_slots: Default::default(),
            text_slot: None,
            responses_parts: BTreeMap::new(),
            responses_native: BTreeMap::new(),
            responses_completed: BTreeMap::new(),
            responses_identities: BTreeMap::new(),
            responses_kinds: BTreeMap::new(),
            next_block_key: 0,
            saw_anthropic_stop: false,
            chat_finish: None,
            streamed_tool_ids: Default::default(),
            pending_tool_arguments: None,
            closed_anthropic_blocks: Default::default(),
            early_tools: true,
        }
    }

    /// Blocking consumers return one authoritative turn and never execute the
    /// per-block preview. Keeping this explicit permits whole-batch recovery
    /// after an output cut when no tool could have started.
    pub(crate) fn without_early_tools(mut self) -> Self {
        self.early_tools = false;
        self
    }
    /// Block key for a provider tool ordinal, allocating the next free content
    /// block on first sight and replaying it for every continuation frame.
    fn tool_key(&mut self, provider_index: usize) -> usize {
        if let Some(key) = self.tool_slots.get(&provider_index) {
            return *key;
        }
        let key = self.take_block_key();
        self.tool_slots.insert(provider_index, key);
        key
    }
    /// Chat's `delta.content` has no part index and belongs to one text block.
    fn text_key(&mut self) -> usize {
        if let Some(key) = self.text_slot {
            return key;
        }
        let key = self.take_block_key();
        self.text_slot = Some(key);
        key
    }
    fn responses_text_part(
        &mut self,
        output_index: u64,
        kind: ResponsesTextKind,
        part_index: u64,
        update: ResponsesTextUpdate<'_>,
        emit: &mut impl FnMut(RichEvent),
    ) -> Result<()> {
        use ResponsesTextUpdate::{Delta, Snapshot};

        if matches!(update, Delta("") | Snapshot("")) {
            return Ok(());
        }
        let part = (output_index, kind, part_index);
        let key = match self.responses_parts.get(&part) {
            Some(&key) => key,
            None => {
                let key = self.take_block_key();
                self.responses_parts.insert(part, key);
                key
            }
        };
        let delta = match update {
            Delta(delta) => delta,
            Snapshot(text) => {
                let seen = match kind {
                    ResponsesTextKind::Answer => self.text_parts.get(&key),
                    _ => self.thinking_parts.get(&key).map(|part| &part.thinking),
                };
                let seen = seen.map(String::as_str).unwrap_or_default();
                text.strip_prefix(seen)
                    .context("Responses text snapshot differs from streamed deltas")?
            }
        };
        if !delta.is_empty() {
            match kind {
                ResponsesTextKind::Answer => self.text(key, delta, emit),
                _ => {
                    self.thinking_parts
                        .entry(key)
                        .or_default()
                        .thinking
                        .push_str(delta);
                    self.reasoning_event(delta, emit);
                }
            }
        }
        Ok(())
    }

    fn responses_item_snapshot(
        &mut self,
        output_index: u64,
        item: &Value,
        emit: &mut impl FnMut(RichEvent),
    ) -> Result<()> {
        self.responses_item_kind(output_index, item["type"].as_str().context("missing Responses item type")?)?;
        if item["type"] == "reasoning" {
            let received = super::ResponsesReasoningItem::received(item)?;
            if let Some(id) = received.id() {
                if self.responses_identities.get(&output_index).is_some_and(|previous| previous != id) {
                    bail!("Responses reasoning identity changed");
                }
                if self.responses_identities.iter().any(|(index, previous)| *index != output_index && previous == id) {
                    bail!("duplicate Responses reasoning identity");
                }
                self.responses_identities.insert(output_index, id.to_owned());
            }
            if let Some((_, previous)) = self.responses_native.get_mut(&output_index) {
                previous.merge_snapshot(&received)?;
            } else {
                let key = self.take_block_key();
                self.responses_native.insert(output_index, (key, received));
            }
        }
        for field in ["summary", "content"] {
            let Some(parts) = item[field].as_array() else {
                continue;
            };
            for (index, part) in parts.iter().enumerate() {
                let kind = match (item["type"].as_str(), field, part["type"].as_str()) {
                    (Some("message"), "content", Some("output_text")) => ResponsesTextKind::Answer,
                    (Some("reasoning"), "summary", Some("summary_text") | None) => {
                        ResponsesTextKind::Summary
                    }
                    (Some("reasoning"), "content", Some("reasoning_text")) => {
                        ResponsesTextKind::Reasoning
                    }
                    _ => continue,
                };
                if let Some(text) = part["text"].as_str() {
                    self.responses_text_part(
                        output_index,
                        kind,
                        index as u64,
                        ResponsesTextUpdate::Snapshot(text),
                        emit,
                    )?;
                }
            }
        }
        Ok(())
    }

    fn responses_tool_item_snapshot(&mut self, output_index: usize, item: &Value) -> Result<()> {
        self.responses_item_kind(output_index as u64, "function_call")?;
        let id = tool_identity_field(&item["call_id"])?;
        let name = tool_identity_field(&item["name"])?;
        let key = self.tool_key(output_index);
        if self.tool_parts.iter().any(|(other, part)| *other != key && part.id == id) {
            return Err(InvalidProviderToolArguments::invalid_identity().into());
        }
        let part = self.tool_parts.entry(key).or_default();
        if (!part.id.is_empty() && part.id != id) || (!part.name.is_empty() && part.name != name) {
            return Err(InvalidProviderToolArguments::invalid_identity().into());
        }
        part.id = id.to_owned();
        part.name = name.to_owned();
        if let Some(arguments) = item.get("arguments") {
            part.merge_responses_arguments(
                arguments.as_str().ok_or_else(InvalidProviderToolArguments::invalid_field)?,
            )?;
        }
        Ok(())
    }

    fn responses_text_event(
        &mut self,
        event: &str,
        value: &Value,
        emit: &mut impl FnMut(RichEvent),
    ) -> Result<()> {
        use ResponsesTextKind::{Answer, Reasoning, Summary};
        use ResponsesTextUpdate::{Delta, Snapshot};

        let content_index = value["content_index"].as_u64().unwrap_or(0);
        let summary_index = value["summary_index"].as_u64().unwrap_or(0);
        // Some gateways use an empty done marker and only provide the full
        // text on the subsequent item or response snapshot.
        let snapshot = || Snapshot(value["text"].as_str().unwrap_or_default());
        let part_snapshot = || Snapshot(value["part"]["text"].as_str().unwrap_or_default());
        let (kind, index, update) = match event {
            "response.output_text.delta" => (
                Answer,
                content_index,
                Delta(
                    value["delta"]
                        .as_str()
                        .context("missing Responses text delta")?,
                ),
            ),
            "response.output_text.done" => (Answer, content_index, snapshot()),
            "response.content_part.added" | "response.output_content_part.added" => {
                if value["part"]["type"] != "output_text" {
                    bail!("unsupported Responses stream content part");
                }
                // The added frame opens a part. The provider may repeat its
                // initial contents in the following delta or done event.
                return Ok(());
            }
            "response.content_part.done" | "response.output_content_part.done" => {
                if value["part"]["type"] != "output_text" {
                    return Ok(());
                }
                (Answer, content_index, part_snapshot())
            }
            "response.reasoning_summary_text.delta" => (
                Summary,
                summary_index,
                Delta(value["delta"].as_str().unwrap_or_default()),
            ),
            "response.reasoning_summary_text.done" => (Summary, summary_index, snapshot()),
            "response.reasoning_summary_part.done" => (Summary, summary_index, part_snapshot()),
            "response.reasoning_text.delta" => (
                Reasoning,
                content_index,
                Delta(value["delta"].as_str().unwrap_or_default()),
            ),
            "response.reasoning_text.done" => (Reasoning, content_index, snapshot()),
            // Reasoning metadata such as reasoning_summary_part.added opens an empty part.
            other if other.contains("reasoning") => return Ok(()),
            other => bail!("unsupported Responses SSE event: {other}"),
        };
        self.responses_text_part(
            value["output_index"].as_u64().unwrap_or(0),
            kind,
            index,
            update,
            emit,
        )
    }
    fn responses_item_kind(&mut self, output_index: u64, kind: &str) -> Result<()> {
        if !matches!(kind, "reasoning" | "message" | "function_call") {
            bail!("unsupported Responses output item type");
        }
        if self.responses_kinds.get(&output_index).is_some_and(|previous| previous != kind) {
            bail!("Responses output item type changed");
        }
        self.responses_kinds.insert(output_index, kind.to_owned());
        Ok(())
    }
    fn responses_completed_item(&mut self, output_index: u64, item: &Value) -> Result<()> {
        if let Some(previous) = self.responses_completed.get(&output_index) {
            validate_responses_completed_snapshot(previous, item)?;
        }
        self.responses_completed.insert(output_index, item.clone());
        Ok(())
    }
    fn responses_terminal_manifest(&self, response: &Value) -> Result<()> {
        validate_responses_terminal_manifest(&self.responses_completed, response)?;
        let Some(output) = response.get("output") else {
            return Ok(());
        };
        let output = output.as_array().context("Responses terminal output must be an array when present")?;
        validate_responses_tool_identities(output)?;
        for (ordinal, key) in &self.tool_slots {
            let item = output.get(*ordinal).filter(|item| item["type"] == "function_call")
                .ok_or_else(|| super::responses_reasoning::protocol_error("Responses terminal output omitted a streamed tool call"))?;
            if let Some(part) = self.tool_parts.get(key) {
                if (!part.id.is_empty() && item["call_id"] != part.id)
                    || (!part.name.is_empty() && item["name"] != part.name)
                    || !item["arguments"].as_str().is_some_and(|arguments| arguments.starts_with(&part.args))
                {
                    return Err(super::responses_reasoning::protocol_error("Responses terminal output conflicts with a streamed tool call"));
                }
            }
        }
        for ((ordinal, kind, part_index), key) in &self.responses_parts {
            if *kind != ResponsesTextKind::Answer {
                continue;
            }
            let Some(text) = self.text_parts.get(key).filter(|text| !text.is_empty()) else {
                continue;
            };
            let part = usize::try_from(*ordinal).ok().and_then(|ordinal| output.get(ordinal))
                .filter(|item| item["type"] == "message")
                .and_then(|item| item["content"].as_array())
                .and_then(|parts| usize::try_from(*part_index).ok().and_then(|index| parts.get(index)));
            if !part.is_some_and(|part| part["type"] == "output_text"
                && part["text"].as_str().is_some_and(|snapshot| snapshot.starts_with(text)))
            {
                return Err(super::responses_reasoning::protocol_error("Responses terminal output omitted or changed streamed answer content"));
            }
        }
        Ok(())
    }
    fn take_block_key(&mut self) -> usize {
        let key = self.next_block_key;
        self.next_block_key += 1;
        key
    }
    /// Whether any model output reached the caller. A transport may replay the
    /// request only while this is false; once content was emitted the caller
    /// already saw it and a retry would duplicate it.
    pub fn emitted_any_content(&self) -> bool {
        self.emitted
    }
    /// At EOF, Chat's choice-level finish reason is sufficient. Some gateways
    /// close after that frame and an optional usage frame without a `[DONE]`
    /// trailer. Keep reading those frames until the transport actually ends.
    pub fn is_complete(&self) -> bool {
        self.finished || self.chat_finish.is_some()
    }
    fn text(&mut self, index: usize, text: &str, emit: &mut impl FnMut(RichEvent)) {
        if !self.first_token {
            self.first_token = true;
            emit(RichEvent::FirstToken);
        }
        self.emitted = true;
        self.text_parts.entry(index).or_default().push_str(text);
        emit(RichEvent::Text(text.into()));
    }
    fn reasoning(&mut self, index: usize, text: &str, emit: &mut impl FnMut(RichEvent)) {
        self.reasoning_parts
            .entry(index)
            .or_default()
            .push_str(text);
        self.reasoning_event(text, emit);
    }
    /// The caller-visible half of a reasoning delta, shared by unsigned
    /// reasoning and Anthropic thinking (which is stored separately).
    fn reasoning_event(&mut self, text: &str, emit: &mut impl FnMut(RichEvent)) {
        if !self.first_token {
            self.first_token = true;
            emit(RichEvent::FirstToken);
        }
        self.emitted = true;
        emit(RichEvent::Reasoning(text.into()));
    }
    /// Legacy resolves every delta against the block opened at its index and
    /// throws when there is none (`src/services/api/claude.ts:2192-2203`) or
    /// when it has another type (`:2273-2283`, `:2287-2297`).
    fn anthropic_thinking_block(&mut self, index: usize) -> Result<&mut PartialThinking> {
        match self.anthropic_block_types.get(&index) {
            None => bail!("Content block not found"),
            Some(&"thinking") => {}
            Some(_) => bail!("Content block is not a thinking block"),
        }
        self.thinking_parts
            .get_mut(&index)
            .context("Content block not found")
    }

    fn require_anthropic_delta_block(&self, index: usize, expected: &str) -> Result<()> {
        if self.closed_anthropic_blocks.contains(&index)
            || self.anthropic_block_types.get(&index).copied() != Some(expected)
        {
            return Err(InvalidProviderToolArguments::invalid_block_update().into());
        }
        Ok(())
    }
    fn tool_delta(
        &mut self,
        index: usize,
        id: Option<&str>,
        name: Option<&str>,
        args: &str,
        emit: &mut impl FnMut(RichEvent),
    ) -> Result<()> {
        if self.closed_anthropic_blocks.contains(&index) {
            return Err(InvalidProviderToolArguments::invalid_field().into());
        }
        let part = self.tool_parts.entry(index).or_default();
        // Chat may replace the id or name of a slot; its arguments remain a
        // single append-only JSON document (openaiCompat.ts:468-477).
        if let Some(id) = id {
            part.id = id.into();
        }
        if let Some(name) = name {
            part.name = name.into();
        }
        if !self.first_token {
            self.first_token = true;
            emit(RichEvent::FirstToken);
        }
        self.emitted = true;
        part.saw_argument_delta |= !args.is_empty();
        part.args.push_str(args);
        emit(RichEvent::ToolUseDelta {
            index,
            id: id.map(str::to_owned),
            name: name.map(str::to_owned),
            arguments: args.into(),
        });
        Ok(())
    }
    /// Accept one committed SSE frame — name and data together.
    ///
    /// A bare `&str` is accepted and means an unnamed frame (`From<&str>`),
    /// which is what [`super::FrameSource`]'s Bedrock arm produces and what
    /// every wireframe-less caller passes. The frame's NAME decides its fate
    /// here, via [`SseFrame::classify`]: this is the consolidation round 81
    /// deferred, so the parser itself can tell a keep-alive from a truncation
    /// and an `event: error` frame from ordinary data instead of relying on the
    /// transport seam to have done it.
    pub fn accept(
        &mut self,
        frame: impl Into<SseFrame>,
        emit: &mut impl FnMut(RichEvent),
    ) -> Result<()> {
        let frame = frame.into();
        // `[DONE]` is checked before the `finished` guard on purpose. Legacy
        // treats the terminator as a no-op in every reader that does not use it
        // as its completion marker: `geminiCompat.ts:387` and
        // `openaiResponsesCompat.ts:377` open their data loop with
        // `if (!data || data === '[DONE]') continue`, so on those two it must be
        // skipped even after the provider's own completion event has already
        // set `finished`. On Chat, `[DONE]` closes the stream early only after
        // the choice finished. A clean EOF can follow that choice directly.
        if frame.data == "[DONE]" {
            if self.kind != ProviderKind::OpenAiChat {
                return Ok(());
            }
            if self.finished {
                bail!("provider sent an event after stream completion");
            }
            if self.chat_finish.is_none() {
                bail!("unexpected [DONE]: missing Chat finish_reason");
            }
            self.finished = true;
            return Ok(());
        }
        if self.finished {
            bail!("provider sent an event after stream completion");
        }
        // The name decides, before anything is parsed: an empty body is a
        // keep-alive on the compat wires whatever name preceded it and a
        // truncation under a parsed Anthropic name; `event: ping` is never read
        // (`streaming.mjs:55-57`); `event: error` fails the stream on the name
        // alone (`:58-60`). [`SseFrame::classify`] is that whole rule and
        // [`super::StreamState::accept`] runs the same one, so the two readers
        // cannot disagree about a frame.
        match frame.classify(self.kind)? {
            SseFrameAction::Skip => return Ok(()),
            SseFrameAction::Error => return Err(provider_sse_error(&frame.data)),
            SseFrameAction::Parse => {}
        }
        let value: Value =
            serde_json::from_str(&frame.data).context("invalid provider SSE JSON")?;
        // Chat/Gemini/Responses reveal the assistant message id on their frame
        // envelopes (Anthropic's arrives in `message_start`, handled below).
        // Record it once so every tool call in this turn can be grouped.
        if self.turn.message_id.is_none() {
            if let Some(id) = value
                .get("id")
                .and_then(Value::as_str)
                .or_else(|| value.get("responseId").and_then(Value::as_str))
                .or_else(|| value.pointer("/response/id").and_then(Value::as_str))
            {
                self.turn.message_id = Some(id.to_owned());
            }
        }
        if value.get("error").is_some() || value["type"] == "error" {
            // The body-shape check runs on the streaming path where the frame
            // had no `event: error` name (a Bedrock `chunk` payload or a
            // gateway that never names its events). The transport's retry
            // classifier reads the provider error TYPE out of the message text
            // (`classify_stream_error_text` in `api.rs`), so a bare message
            // such as "Overloaded" would be classified as `MalformedSse` and
            // a retryable overload/rate limit would end the turn. Keep the
            // provider's own type/code in the envelope; the words the caller
            // sees are still the provider's message.
            bail!("{}", provider_error_envelope(&value));
        }
        match self.kind {
            // Bedrock's event-stream `response` payload is an Anthropic Messages
            // event; the transport's `FrameSource::EventStream` unwraps the AWS
            // framing before `accept` sees the JSON, so the Anthropic parse
            // applies verbatim here.
            ProviderKind::Anthropic | ProviderKind::Vertex | ProviderKind::Bedrock => {
                match value["type"].as_str().unwrap_or("") {
                    "message_start" => {
                        if let Some(id) = value.pointer("/message/id").and_then(Value::as_str) {
                            self.turn.message_id = Some(id.to_owned());
                            emit(RichEvent::MessageId(id.to_owned()));
                        }
                        if let Some(usage) = value.pointer("/message/usage") {
                            self.turn.usage = Some(usage.clone());
                            emit(RichEvent::Usage(usage.clone()));
                        }
                    }
                    "content_block_start" => {
                        let i = value["index"].as_u64().context("missing block index")? as usize;
                        if self.anthropic_block_types.contains_key(&i) {
                            return Err(InvalidProviderToolArguments::invalid_identity().into());
                        }
                        let b = &value["content_block"];
                        match b["type"].as_str().unwrap_or("") {
                            "text" => {
                                // Legacy overwrites the start block's `text` with
                                // `''` (`src/services/api/claude.ts:2157-2166`):
                                // the SDK sometimes returns text in
                                // `content_block_start` and then repeats the same
                                // text again in a `content_block_delta`, and there
                                // is no way to detect the duplicate. So only deltas
                                // accumulate. Carrying the start text instead
                                // doubles user-visible output ("HELO" at start plus
                                // "HELO" in the delta renders "HELOHELO"). The slot
                                // is still opened, which is what keeps legacy's
                                // `text: ''` key present and preserves the block's
                                // index and order for a later delta.
                                self.anthropic_block_types.insert(i, "text");
                                self.text_parts.entry(i).or_default();
                            }
                            "tool_use" => {
                                require_tool_object(&b["input"])?;
                                let id = tool_identity_field(&b["id"])?;
                                let name = tool_identity_field(&b["name"])?;
                                if self.tool_parts.values().any(|part| part.id == id) {
                                    return Err(InvalidProviderToolArguments::invalid_identity().into());
                                }
                                self.anthropic_block_types.insert(i, "tool_use");
                                self.tool_delta(i, Some(id), Some(name), "", emit)?;
                                self.tool_parts.get_mut(&i).unwrap().initial_input = Some(b["input"].clone());
                            }
                            "thinking" => {
                                // Legacy discards the start block's own `thinking`
                                // and `signature` and rebuilds both from deltas
                                // (`src/services/api/claude.ts:2168-2176`).
                                self.anthropic_block_types.insert(i, "thinking");
                                self.thinking_parts.insert(i, PartialThinking::default());
                            }
                            "redacted_thinking" => {
                                // No delta ever extends it: legacy copies the
                                // start block verbatim (`claude.ts:2177-2181`).
                                let data = b["data"]
                                    .as_str()
                                    .context("missing redacted_thinking data")?;
                                self.anthropic_block_types.insert(i, "redacted_thinking");
                                self.redacted_parts.insert(i, data.into());
                            }
                            other => bail!("unsupported Anthropic stream block: {other}"),
                        }
                    }
                    "content_block_delta" => {
                        let i = value["index"].as_u64().ok_or_else(InvalidProviderToolArguments::invalid_block_update)? as usize;
                        let d = &value["delta"];
                        let expected = match d["type"].as_str() {
                            Some("text_delta") => "text",
                            Some("input_json_delta") => "tool_use",
                            Some("thinking_delta" | "signature_delta") => "thinking",
                            _ => return Err(InvalidProviderToolArguments::invalid_block_update().into()),
                        };
                        self.require_anthropic_delta_block(i, expected)?;
                        match d["type"].as_str().unwrap_or("") {
                            "text_delta" => self.text(
                                i,
                                d["text"].as_str().ok_or_else(InvalidProviderToolArguments::invalid_block_update)?,
                                emit,
                            ),
                            "input_json_delta" => {
                                self.tool_delta(
                                    i,
                                    None,
                                    None,
                                    d["partial_json"].as_str().ok_or_else(InvalidProviderToolArguments::invalid_field)?,
                                    emit,
                                )?;
                                // An explicitly streamed empty document is not
                                // the absence of argument deltas. The start
                                // object's zero-argument default applies only
                                // when no delta event arrived at all.
                                self.tool_parts.get_mut(&i).unwrap().saw_argument_delta = true;
                            }
                            "thinking_delta" => {
                                let t = d["thinking"].as_str().ok_or_else(InvalidProviderToolArguments::invalid_block_update)?;
                                // `claude.ts:2286-2298`: appended to the open
                                // thinking block, and still surfaced to the
                                // caller as a normalized reasoning event.
                                self.anthropic_thinking_block(i)?.thinking.push_str(t);
                                self.reasoning_event(t, emit);
                            }
                            "signature_delta" => {
                                let s =
                                    d["signature"].as_str().ok_or_else(InvalidProviderToolArguments::invalid_block_update)?;
                                // Assigned, not appended (`claude.ts:2284`).
                                self.anthropic_thinking_block(i)?.signature = s.into();
                            }
                            _ => unreachable!("native delta kind was validated above"),
                        }
                    }
                    "message_delta" => {
                        if let Some(reason) =
                            value.pointer("/delta/stop_reason").and_then(Value::as_str)
                        {
                            self.saw_anthropic_stop = true;
                            self.turn.stop_reason = Some(reason.into());
                            emit(RichEvent::StopReason(reason.into()));
                            if reason == "max_tokens" {
                                self.turn.status = TurnStatus::Incomplete(reason.into());
                            }
                        }
                        if let Some(usage) = value.get("usage") {
                            // Merge, do not replace: `message_delta` carries
                            // `output_tokens` and usually reports
                            // `input_tokens: 0` or omits it, so an overwrite
                            // would erase the `message_start` input count and
                            // bill the request at zero prompt tokens. Legacy
                            // folds the same delta through `updateUsage`, whose
                            // `> 0` guard protects the input-side fields
                            // (`src/services/api/claude.ts:3070-3079`, called at
                            // `:2352`).
                            let merged = update_usage(self.turn.usage.as_ref(), Some(usage));
                            self.turn.usage = merged.clone();
                            if let Some(usage) = merged {
                                emit(RichEvent::Usage(usage));
                            }
                        }
                    }
                    "message_stop" => {
                        if !self.saw_anthropic_stop {
                            bail!("Anthropic stream missing stop_reason");
                        }
                        self.finished = true;
                    }
                    "content_block_stop" => {
                        let i = value["index"].as_u64().context("missing block index")? as usize;
                        if !self.anthropic_block_types.contains_key(&i)
                            || !self.closed_anthropic_blocks.insert(i)
                        {
                            return Err(InvalidProviderToolArguments::invalid_block_update().into());
                        }
                        // Legacy yields the assistant message at
                        // `content_block_stop` (`claude.ts:2309-2372`), not when
                        // the whole stream ends, which is what lets `query.ts`
                        // hand a completed `tool_use` to the streaming executor
                        // while the rest of the turn is still arriving. Emit the
                        // finished call here for the same reason. An unfinished
                        // JSON document must wait for the terminal stop reason:
                        // only a real output cut may recover it without running
                        // the malformed call.
                        if self.anthropic_block_types.get(&i) == Some(&"tool_use") {
                            match self.completed_tool_call(i) {
                                Ok(call) if self.early_tools && self.pending_tool_arguments.is_none() => {
                                    self.streamed_tool_ids.insert(call.id.clone());
                                    emit(RichEvent::ToolUse(call));
                                }
                                Ok(_) => {}
                                Err(error) => {
                                    if let Some(arguments) = error.downcast_ref::<InvalidProviderToolArguments>() {
                                        if arguments.is_incomplete_json() {
                                            self.pending_tool_arguments = Some(*arguments);
                                            return Ok(());
                                        }
                                    }
                                    return Err(error);
                                }
                            }
                        }
                    }
                    "ping" => {}
                    other => bail!("unsupported Anthropic SSE event: {other}"),
                }
            }
            ProviderKind::Gemini => {
                if let Some(reason) = value
                    .pointer("/promptFeedback/blockReason")
                    .and_then(Value::as_str)
                {
                    bail!("Gemini blocked the prompt: {reason}");
                }
                if let Some(usage) = gemini_usage(value.get("usageMetadata")) {
                    self.turn.usage = Some(usage.clone());
                    emit(RichEvent::Usage(usage));
                }
                let candidates = value["candidates"]
                    .as_array()
                    .context("missing Gemini candidates")?;
                if candidates.len() > 1 {
                    bail!("unsupported Gemini stream: multiple candidates");
                }
                if let Some(candidate) = candidates.first() {
                    if let Some(parts) = candidate
                        .pointer("/content/parts")
                        .and_then(Value::as_array)
                    {
                        for part in parts {
                            if part.get("thought") == Some(&json!(true)) {
                                if let Some(text) = part["text"].as_str() {
                                    self.reasoning(usize::MAX, text, emit);
                                }
                                continue;
                            }
                            if let Some(text) = part["text"].as_str() {
                                self.text(0, text, emit);
                                continue;
                            }
                            if let Some(call) = part.get("functionCall") {
                                let name = tool_identity_field(&call["name"])?;
                                let args = gemini_tool_arguments(call)?;
                                let ordinal = self.tool_parts.len() + 1;
                                let index = GEMINI_TOOL_INDEX_BASE + ordinal - 1;
                                let id = format!("toolu_gemini_{ordinal}");
                                let args = args.to_string();
                                self.tool_delta(index, Some(&id), Some(name), &args, emit)?;
                                continue;
                            }
                            if part.get("inlineData").is_some() {
                                bail!("unsupported Gemini stream part: inline data");
                            }
                        }
                    }
                    if let Some(reason) = candidate["finishReason"].as_str() {
                        // Legacy latches `tool_use` once a functionCall arrives
                        // (`geminiCompat.ts:501`) and never overwrites it with the
                        // mapped finish reason (`:506` ternary), so a call +
                        // STOP turn stops as `tool_use`, not `end_turn`.
                        let saw_call = !self.tool_parts.is_empty();
                        let stop = if saw_call {
                            "tool_use".to_owned()
                        } else {
                            gemini_stop_reason(reason).to_owned()
                        };
                        self.turn.stop_reason = Some(stop.clone());
                        emit(RichEvent::StopReason(stop));
                        if reason == "MAX_TOKENS" {
                            self.turn.status = TurnStatus::Incomplete("max_tokens".into());
                        }
                        self.finished = true;
                    }
                }
            }
            ProviderKind::OpenAiChat => {
                if let Some(usage) = value.get("usage").filter(|v| !v.is_null()) {
                    self.turn.usage = Some(usage.clone());
                    emit(RichEvent::Usage(usage.clone()));
                }
                let choices = value["choices"]
                    .as_array()
                    .context("missing Chat stream choices")?;
                if choices.len() > 1 {
                    bail!("unsupported Chat stream: multiple choices");
                }
                if let Some(c) = choices.first() {
                    let finish_reason = chat_stream_finish(&mut self.chat_finish, c)?;
                    if let Some(t) = c.pointer("/delta/content").and_then(Value::as_str) {
                        let key = self.text_key();
                        self.text(key, t, emit);
                    }
                    if let Some(t) = chat_reasoning_text(&c["delta"]) {
                        // Chat has no provider block index, so reserve the tail of the
                        // ordering space; this also avoids duplicating it in turn.content.
                        self.reasoning(usize::MAX, t, emit);
                    }
                    if let Some(calls) = c.pointer("/delta/tool_calls").filter(|v| !v.is_null()) {
                        for call in calls.as_array().context("invalid Chat tool_calls delta")? {
                            let i =
                                call["index"].as_u64().context("missing Chat tool index")? as usize;
                            if call
                                .get("type")
                                .is_some_and(|kind| !kind.is_null() && kind != "function")
                            {
                                return Err(InvalidProviderToolArguments::invalid_identity().into());
                            }
                            let function = &call["function"];
                            if !function.is_null() && !function.is_object() {
                                return Err(InvalidProviderToolArguments::invalid_identity().into());
                            }
                            let id = chat_delta_string(&call["id"], "id")?;
                            let name = chat_delta_string(&function["name"], "name")?;
                            let args = chat_delta_string(&function["arguments"], "arguments")?;
                            // The slot ordinal restarts at 0 like the text block, so it
                            // cannot be a block key. Legacy maps it through
                            // `toolIndexByOpenAIIndex` onto the shared arrival-order
                            // counter (`src/services/api/openaiCompat.ts:441-447`); the
                            // mapping is reused by every continuation frame.
                            let key = self.tool_key(i);
                            self.tool_delta(key, id, name, args.unwrap_or(""), emit)?;
                        }
                    }
                    if let Some(reason) = finish_reason {
                        // Legacy emits the mapped value in `message_delta`
                        // (`openaiCompat.ts:521-530`), so the mapped token is
                        // what a stream-json consumer and `result.stop_reason`
                        // both see. The raw token still drives truncation below.
                        let stop = chat_finish_reason(reason);
                        self.turn.stop_reason = Some(stop.into());
                        emit(RichEvent::StopReason(stop.into()));
                        if reason == "length" {
                            self.turn.status = TurnStatus::Incomplete(reason.into());
                        }
                    }
                }
            }
            ProviderKind::OpenAiResponses => match value["type"].as_str().unwrap_or("") {
                "response.created" | "response.in_progress" => {}
                "response.function_call_arguments.done" => {
                    let index = value["output_index"]
                        .as_u64()
                        .context("missing Responses output_index")?;
                    let key = self.tool_key(index as usize);
                    let arguments = value["arguments"]
                        .as_str()
                        .ok_or_else(InvalidProviderToolArguments::invalid_field)?;
                    self.tool_parts
                        .entry(key)
                        .or_default()
                        .merge_responses_arguments(arguments)?;
                }
                "response.output_item.done" => {
                    let item = &value["item"];
                    let output_index = value["output_index"].as_u64().context("missing Responses output_index")?;
                    if item["type"] == "function_call" {
                        // Same `output_index` the `added` and argument-delta
                        // events used, mapped through the block-key allocator so
                        // the call cannot land on the text block's key.
                        let i = usize::try_from(output_index).context("Responses output_index is too large")?;
                        self.responses_tool_item_snapshot(i, item)?;
                    } else if item["type"] == "reasoning" || item["type"] == "message" {
                        self.responses_item_snapshot(
                            output_index,
                            item,
                            emit,
                        )?;
                    } else {
                        bail!("unsupported Responses stream output item");
                    }
                    self.responses_completed_item(output_index, item)?;
                }
                "response.output_item.added" => {
                    let i = value["output_index"]
                        .as_u64()
                        .context("missing Responses output_index")?
                        as usize;
                    let item = &value["item"];
                    self.responses_item_kind(i as u64, item["type"].as_str().context("missing Responses item type")?)?;
                    match item["type"].as_str().unwrap_or("") {
                        "message" => {}
                        "function_call" => {
                            let key = self.tool_key(i);
                            let id = tool_identity_field(&item["call_id"])?;
                            let name = tool_identity_field(&item["name"])?;
                            if self.tool_parts.iter().any(|(other, part)| {
                                if *other == key {
                                    (!part.id.is_empty() && part.id != id) || (!part.name.is_empty() && part.name != name)
                                } else { part.id == id }
                            }) {
                                return Err(InvalidProviderToolArguments::invalid_identity().into());
                            }
                            let arguments = match item.get("arguments") {
                                Some(value) => value.as_str().ok_or_else(InvalidProviderToolArguments::invalid_field)?,
                                None => "",
                            };
                            self.tool_delta(
                                key,
                                Some(id),
                                Some(name),
                                arguments,
                                emit,
                            )?;
                        }
                        "reasoning" => {
                            if let Some(id) = item["id"].as_str() {
                                if self.responses_identities.get(&(i as u64)).is_some_and(|previous| previous != id) {
                                    bail!("Responses reasoning identity changed");
                                }
                                self.responses_identities.insert(i as u64, id.to_owned());
                            }
                            // No delta to derive from an `added` item: legacy's
                            // `getEventThinkingDelta` does not read `item` (the
                            // summary deltas arrive as their own events), so this
                            // frame opens nothing and must not fail.
                        }
                        other => bail!("unsupported Responses stream output item: {other}"),
                    }
                }
                "response.function_call_arguments.delta" => {
                    let i = value["output_index"]
                        .as_u64()
                        .context("missing Responses output_index")?
                        as usize;
                    let key = self.tool_key(i);
                    self.tool_delta(
                        key,
                        None,
                        None,
                        value["delta"]
                            .as_str()
                            .ok_or_else(InvalidProviderToolArguments::invalid_field)?,
                        emit,
                    )?;
                }
                "response.completed" | "response.failed" | "response.incomplete" => {
                    let response = &value["response"];
                    self.responses_terminal_manifest(response)?;
                    if let Some(usage) = response.get("usage") {
                        self.turn.usage = Some(usage.clone());
                        emit(RichEvent::Usage(usage.clone()));
                    }
                    let status = value["type"].as_str().unwrap_or("");
                    if status == "response.completed"
                        && response.get("status").is_some_and(|s| s != "completed")
                    {
                        bail!("Responses completed event has non-completed status");
                    }
                    if status == "response.failed" {
                        // Legacy throws (`openaiResponsesCompat.ts`:
                        // `response.failed received from Responses API`) so
                        // the failure reaches `claude.ts`'s non-streaming
                        // fallback; a silent `Failed` status here would end
                        // the turn as terminal instead of recoverable.
                        bail!(
                            "Responses failed: {}",
                            response
                                .pointer("/error/message")
                                .and_then(Value::as_str)
                                .unwrap_or("provider failed")
                        );
                    }
                    if status == "response.incomplete" {
                        self.turn.status = TurnStatus::Incomplete(
                            response
                                .pointer("/incomplete_details/reason")
                                .and_then(Value::as_str)
                                .unwrap_or("provider incomplete")
                                .into(),
                        );
                    }
                    if let Some(output) = response["output"].as_array() {
                        if matches!(&self.turn.status, TurnStatus::Incomplete(reason) if reason == "max_output_tokens")
                            && output.iter().any(|item| item["type"] == "function_call")
                        {
                            self.turn.status = TurnStatus::TruncatedToolBatch;
                        }
                        for (index, item) in output.iter().enumerate() {
                            if status == "response.completed" && item["type"] == "function_call" {
                                self.responses_tool_item_snapshot(index, item)?;
                            } else if item["type"] == "function_call" {
                                let raw = item["arguments"].as_str().ok_or_else(InvalidProviderToolArguments::invalid_field)?;
                                if self.turn.status == TurnStatus::TruncatedToolBatch {
                                    validate_cut_tool_arguments(raw)?;
                                } else {
                                    tool_arguments(raw)?;
                                }
                            } else {
                                self.responses_item_snapshot(index as u64, item, emit)?;
                            }
                        }
                    }
                    let saw_call = self.tool_parts.values().any(|part| !part.args.is_empty());
                    let stop = responses_stop_reason(saw_call);
                    self.turn.stop_reason = Some(stop.into());
                    emit(RichEvent::StopReason(stop.into()));
                    self.finished = true;
                }
                event => self.responses_text_event(event, &value, emit)?,
            },
        }
        Ok(())
    }
    /// The tool-use ids already emitted at `content_block_stop`.
    ///
    /// [`super::api::ApiClient::try_stream_rich`] consults this before emitting
    /// the completed turn's calls, so each call reaches [`RichEvent::ToolUse`]
    /// once: early when the block stopped, or at turn completion on adapters
    /// that have no per-block stop event.
    pub fn streamed_tool_ids(&self) -> &std::collections::BTreeSet<String> {
        &self.streamed_tool_ids
    }

    /// Preserve an already observed invalid argument document if the transport
    /// fails before finish() can classify the terminal status. A decoder/read
    /// error must not hide this evidence and enable a replay of the request.
    pub(crate) fn tool_argument_error(&self) -> Option<InvalidProviderToolArguments> {
        let mut pending = self.pending_tool_arguments;
        for part in self.tool_parts.values() {
            if let Err(error) = part.arguments() {
                if let Some(arguments) = error.downcast_ref::<InvalidProviderToolArguments>() {
                    if !arguments.is_incomplete_json() {
                        return Some(*arguments);
                    }
                    pending = Some(*arguments);
                }
            }
        }
        pending
    }

    /// Build the [`ToolCall`] for a tool block whose `content_block_stop`
    /// arrived.
    ///
    /// Uses the same input parsing and [`normalize_provider_tool_input`] pre-pass
    /// as [`Self::finish`], so the early event carries the exact call the
    /// completed turn will carry. The block itself stays in `tool_parts`: the
    /// turn still needs it for content and ordering.
    fn completed_tool_call(&self, index: usize) -> Result<ToolCall> {
        let part = self
            .tool_parts
            .get(&index)
            .context("Content block not found")?;
        require_tool_identity(&part.id, &part.name)?;
        if self.streamed_tool_ids.contains(&part.id)
            || self.turn.tool_calls.iter().any(|call| call.id == part.id)
        {
            return Err(InvalidProviderToolArguments::invalid_identity().into());
        }
        let args = part.arguments()?;
        Ok(ToolCall {
            id: part.id.clone(),
            input: normalize_provider_tool_input(&part.name, &args),
            name: part.name.clone(),
        })
    }

    pub fn finish(mut self) -> Result<ProviderTurn> {
        // A pending malformed call must never become a generic early-EOF
        // failure, which permits non-streaming fallback. Only an explicit
        // output-limit completion, before any call dispatched, can safely
        // discard this whole batch and ask for new complete calls.
        let output_cut = self.is_complete()
            && (self.turn.status == TurnStatus::TruncatedToolBatch
                || matches!(&self.turn.status, TurnStatus::Incomplete(reason) if super::is_output_limit_stop(reason)));
        let argument_error = if matches!(self.kind, ProviderKind::Anthropic | ProviderKind::Bedrock | ProviderKind::Vertex) {
            self.tool_argument_error()
        } else {
            None
        };
        if let Some(arguments) = argument_error {
            if output_cut && arguments.is_incomplete_json() && self.streamed_tool_ids.is_empty() {
                self.turn.status = TurnStatus::TruncatedToolBatch;
                self.tool_parts.clear();
            } else {
                return Err(arguments.into());
            }
        }
        if !self.is_complete() {
            return Err(super::IncompleteProviderStream.into());
        }
        if self.kind == ProviderKind::OpenAiResponses
            && self.turn.status != TurnStatus::Completed
            && !self.tool_parts.is_empty()
        {
            for part in self.tool_parts.values() {
                if output_cut { validate_cut_tool_arguments(&part.args)?; }
                else { part.arguments()?; }
            }
            if output_cut {
                self.turn.status = TurnStatus::TruncatedToolBatch;
            }
            self.tool_parts.clear();
        }
        let mut blocks = std::collections::BTreeMap::new();
        let mut responses_order = BTreeMap::new();
        for ((output_index, kind, part_index), key) in &self.responses_parts {
            if *kind == ResponsesTextKind::Answer {
                responses_order.insert(*key, (*output_index, *part_index));
            }
        }
        for (output_index, key) in &self.tool_slots {
            responses_order.insert(*key, (*output_index as u64, 0));
        }
        for (output_index, (key, item)) in self.responses_native {
            responses_order.insert(key, (output_index, 0));
            if blocks.insert(key, ContentBlock::ResponsesReasoning(item)).is_some() {
                bail!("stream content index collision");
            }
        }
        for (index, text) in self.text_parts {
            blocks.insert(index, ContentBlock::Text(text));
        }
        for (index, text) in self.reasoning_parts {
            if blocks
                .insert(index, ContentBlock::Reasoning(text))
                .is_some()
            {
                bail!("stream content index collision");
            }
        }
        // Keyed by the provider's block index like text and calls, so a
        // thinking block keeps its original position ahead of the `tool_use`
        // it led to.
        for (index, part) in self.thinking_parts {
            if self.kind == ProviderKind::OpenAiResponses {
                continue;
            }
            let block = ContentBlock::Thinking {
                thinking: part.thinking,
                signature: part.signature,
            };
            if blocks.insert(index, block).is_some() {
                bail!("stream content index collision");
            }
        }
        for (index, data) in self.redacted_parts {
            if blocks
                .insert(index, ContentBlock::RedactedThinking { data })
                .is_some()
            {
                bail!("stream content index collision");
            }
        }
        if self.kind == ProviderKind::OpenAiChat {
            let output_cut = self.turn.stop_reason.as_deref() == Some("max_tokens");
            let tools = std::mem::take(&mut self.tool_parts);
            let parts = tools.iter().map(|(&i, p)| {
                Ok((i, p.id.as_str(), p.name.as_str(), p.args.as_str()))
            });
            if let Some(batch) = chat_tool_batch(parts, output_cut)? {
                for (index, call) in batch {
                    self.turn.tool_calls.push(call.clone());
                    if blocks.insert(index, ContentBlock::ToolUse(call)).is_some() {
                        bail!("stream content index collision");
                    }
                }
            } else {
                self.turn.status = TurnStatus::TruncatedToolBatch;
            }
        }
        for (index, part) in self.tool_parts {
            let args = part.arguments()?;
            require_tool_identity(&part.id, &part.name)?;
            if self.turn.tool_calls.iter().any(|call| call.id == part.id) {
                return Err(InvalidProviderToolArguments::invalid_identity().into());
            }
            let call = ToolCall {
                id: part.id,
                input: normalize_provider_tool_input(&part.name, &args),
                name: part.name,
            };
            self.turn.tool_calls.push(call.clone());
            if blocks.insert(index, ContentBlock::ToolUse(call)).is_some() {
                bail!("stream content index collision");
            }
        }
        if self.kind == ProviderKind::OpenAiResponses {
            let mut ordered: Vec<_> = blocks.into_iter().collect();
            ordered.sort_by_key(|(key, _)| responses_order.get(key).copied().unwrap_or((u64::MAX, *key as u64)));
            self.turn.content.extend(ordered.into_iter().map(|(_, block)| block));
        } else {
            self.turn.content.extend(blocks.into_values());
        }
        if self.turn.content.is_empty() && self.turn.status == TurnStatus::Completed {
            // Every compat adapter in legacy synthesizes one empty text
            // block when a turn produces no content at all
            // (`openaiCompat.ts`, `geminiCompat.ts`,
            // `openaiResponsesCompat.ts`: `if (!emittedAnyContent)` yields
            // an empty `text` start/stop, so `claude.ts` never sees an
            // empty message list). A provider that answers `stop` with no
            // output is a legal empty turn, not a truncated stream — the
            // truncation case is already rejected above by `!finished`.
            self.turn.content.push(ContentBlock::Text(String::new()));
        }
        if self.kind == ProviderKind::OpenAiResponses {
            self.turn.tool_calls = self.turn.content.iter().filter_map(|block| match block {
                ContentBlock::ToolUse(call) => Some(call.clone()),
                _ => None,
            }).collect();
            super::responses_reasoning::validate_received_turn(&self.turn)?;
        }
        Ok(self.turn)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::ToolResult;

    fn strict_tool_block(index: usize, id: &str, raw: &str) -> Vec<Value> {
        vec![
            json!({"type":"content_block_start","index":index,"content_block":{"type":"tool_use","id":id,"name":"Read","input":{}}}),
            json!({"type":"content_block_delta","index":index,"delta":{"type":"input_json_delta","partial_json":raw}}),
            json!({"type":"content_block_stop","index":index}),
        ]
    }

    #[test]
    fn malformed_tool_arguments_json_requires_objects_on_every_provider() {
        for invalid in [Value::Null, json!([]), json!(3), json!("opaque-argument-canary")] {
            for kind in [ProviderKind::Anthropic, ProviderKind::Bedrock, ProviderKind::Vertex, ProviderKind::OpenAiChat, ProviderKind::OpenAiResponses, ProviderKind::Gemini] {
                let body = match kind {
                    ProviderKind::Anthropic | ProviderKind::Bedrock | ProviderKind::Vertex => json!({"content":[{"type":"tool_use","id":"bad","name":"Read","input":invalid}],"stop_reason":"tool_use"}),
                    ProviderKind::OpenAiChat => json!({"choices":[{"message":{"tool_calls":[{"type":"function","id":"bad","function":{"name":"Read","arguments":invalid.to_string()}}]},"finish_reason":"tool_calls"}]}),
                    ProviderKind::OpenAiResponses => json!({"status":"completed","output":[{"type":"function_call","call_id":"bad","name":"Read","arguments":invalid.to_string()}]}),
                    ProviderKind::Gemini => json!({"candidates":[{"content":{"parts":[{"functionCall":{"name":"Read","args":invalid}}]},"finishReason":"STOP"}]}),
                };
                let error = adapter_for(kind).turn(&body).unwrap_err();
                assert!(InvalidProviderToolArguments::is(&error), "{kind:?}: {error:#}");
                assert!(!format!("{error:#} {error:?}").contains("opaque-argument-canary"));
            }
        }
        for raw in ["", "{", "{}{}", "{\"opaque-argument-canary\":]"] {
            for kind in [ProviderKind::OpenAiChat, ProviderKind::OpenAiResponses] {
                let body = if kind == ProviderKind::OpenAiChat {
                    json!({"choices":[{"message":{"tool_calls":[{"type":"function","id":"bad","function":{"name":"Read","arguments":raw}}]},"finish_reason":"tool_calls"}]})
                } else {
                    json!({"status":"completed","output":[{"type":"function_call","call_id":"bad","name":"Read","arguments":raw}]})
                };
                let error = adapter_for(kind).turn(&body).unwrap_err();
                assert!(InvalidProviderToolArguments::is(&error));
                assert!(!format!("{error:#} {error:?}").contains("opaque-argument-canary"));
            }
        }
    }

    #[test]
    fn malformed_tool_arguments_native_stream_never_emits_a_bad_call() {
        for kind in [ProviderKind::Anthropic, ProviderKind::Bedrock, ProviderKind::Vertex] {
            for raw in ["", "{", "{}{}", "[]", "null", "{\"opaque-argument-canary\":]"] {
                let mut state = RichStream::for_kind(kind);
                let mut events = Vec::new();
                let mut result = Ok(());
                let frames = strict_tool_block(0, "bad", raw).into_iter().chain([
                    json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
                    json!({"type":"message_stop"}),
                ]);
                for frame in frames {
                    result = state.accept(frame.to_string().as_str(), &mut |event| events.push(event));
                    if result.is_err() { break; }
                }
                let error = match result {
                    Err(error) => error,
                    Ok(()) => state.finish().unwrap_err(),
                };
                assert!(InvalidProviderToolArguments::is(&error), "{kind:?}/{raw}: {error:#}");
                assert!(!events.iter().any(|event| matches!(event, RichEvent::ToolUse(_))));
                assert!(!format!("{error:#} {error:?}").contains("opaque-argument-canary"));
            }
        }
    }

    #[test]
    fn malformed_tool_arguments_pending_cut_blocks_later_calls_until_terminal_status() {
        for stop in ["tool_use", "max_tokens"] {
            let mut state = RichStream::new(ApiFormat::Anthropic);
            let mut emitted = Vec::new();
            for frame in strict_tool_block(0, "cut", "{").into_iter()
                .chain(strict_tool_block(1, "later-valid", "{}"))
                .chain([json!({"type":"message_delta","delta":{"stop_reason":stop}}), json!({"type":"message_stop"})])
            {
                state.accept(frame.to_string().as_str(), &mut |event| emitted.push(event)).unwrap();
            }
            assert!(!emitted.iter().any(|event| matches!(event, RichEvent::ToolUse(_))));
            if stop == "max_tokens" {
                let turn = state.finish().unwrap();
                assert_eq!(turn.status, TurnStatus::TruncatedToolBatch);
                assert!(turn.tool_calls.is_empty());
            } else {
                assert!(InvalidProviderToolArguments::is(&state.finish().unwrap_err()));
            }
        }
    }

    #[test]
    fn malformed_tool_arguments_output_cut_after_a_dispatched_call_is_terminal() {
        let mut state = RichStream::new(ApiFormat::Anthropic);
        let mut emitted = Vec::new();
        for frame in strict_tool_block(0, "valid", "{}").into_iter()
            .chain(strict_tool_block(1, "cut", "{"))
            .chain([json!({"type":"message_delta","delta":{"stop_reason":"max_tokens"}}), json!({"type":"message_stop"})])
        {
            state.accept(frame.to_string().as_str(), &mut |event| emitted.push(event)).unwrap();
        }
        let ids: Vec<_> = emitted.iter().filter_map(|event| match event {
            RichEvent::ToolUse(call) => Some(call.id.as_str()), _ => None,
        }).collect();
        assert_eq!(ids, ["valid"]);
        assert!(InvalidProviderToolArguments::is(&state.finish().unwrap_err()));
    }

    #[test]
    fn malformed_tool_arguments_do_not_erase_explicit_zero_argument_inputs() {
        for input in [json!({}), json!({"path":"initial"})] {
            let mut state = RichStream::new(ApiFormat::Anthropic);
            let mut emitted = Vec::new();
            for frame in [
                json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"zero","name":"Read","input":input}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
                json!({"type":"message_stop"}),
            ] {
                state.accept(frame.to_string().as_str(), &mut |event| emitted.push(event)).unwrap();
            }
            let turn = state.finish().unwrap();
            assert_eq!(turn.tool_calls[0].input, input);
            let early = emitted.iter().find_map(|event| match event {RichEvent::ToolUse(call) => Some(call), _ => None}).unwrap();
            assert_eq!(early, &turn.tool_calls[0]);
        }
        let missing = json!({"candidates":[{"content":{"parts":[{"functionCall":{"name":"Read"}}]},"finishReason":"STOP"}]});
        let turn = GEMINI.turn(&missing).unwrap();
        assert_eq!(turn.tool_calls[0].input, json!({}));
        let mut state = RichStream::for_kind(ProviderKind::Gemini);
        state.accept(missing.to_string().as_str(), &mut |_| {}).unwrap();
        assert_eq!(state.finish().unwrap().tool_calls[0].input, json!({}));
        for invalid in [Value::Null, json!([]), json!("opaque-argument-canary")] {
            let frame = json!({"candidates":[{"content":{"parts":[{"functionCall":{"name":"Read","args":invalid}}]},"finishReason":"STOP"}]});
            let mut state = RichStream::for_kind(ProviderKind::Gemini);
            assert!(InvalidProviderToolArguments::is(&state.accept(frame.to_string().as_str(), &mut |_| {}).unwrap_err()));
        }
    }

    #[test]
    fn malformed_tool_arguments_string_protocols_require_final_json_for_zero_args() {
        for kind in [ProviderKind::OpenAiChat, ProviderKind::OpenAiResponses] {
            for field in [None, Some(Value::Null), Some(json!("")), Some(json!({})), Some(json!("{}"))] {
                let mut call = if kind == ProviderKind::OpenAiChat {
                    json!({"type":"function","id":"zero","function":{"name":"Read"}})
                } else {
                    json!({"type":"function_call","call_id":"zero","name":"Read"})
                };
                if let Some(arguments) = &field {
                    if kind == ProviderKind::OpenAiChat { call["function"]["arguments"] = arguments.clone(); }
                    else { call["arguments"] = arguments.clone(); }
                }
                let body = if kind == ProviderKind::OpenAiChat {
                    json!({"choices":[{"message":{"tool_calls":[call]},"finish_reason":"tool_calls"}]})
                } else { json!({"status":"completed","output":[call]}) };
                let result = adapter_for(kind).turn(&body);
                if field == Some(json!("{}")) {
                    assert_eq!(result.unwrap().tool_calls[0].input, json!({}));
                } else {
                    assert!(InvalidProviderToolArguments::is(&result.unwrap_err()), "{kind:?}/{field:?}");
                }
            }
        }
        for raw in ["", "{}"] {
            let mut state = RichStream::new(ApiFormat::Openai);
            for frame in [
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"zero","function":{"name":"Read","arguments":raw}}]}}]}),
                json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
            ] { state.accept(frame.to_string().as_str(), &mut |_| {}).unwrap(); }
            if raw.is_empty() { assert!(InvalidProviderToolArguments::is(&state.finish().unwrap_err())); }
            else { assert_eq!(state.finish().unwrap().tool_calls[0].input, json!({})); }
        }
    }

    #[test]
    fn malformed_tool_arguments_cannot_change_an_already_dispatched_block() {
        let mut state = RichStream::new(ApiFormat::Anthropic);
        for frame in strict_tool_block(0, "valid", "{}") {
            state.accept(frame.to_string().as_str(), &mut |_| {}).unwrap();
        }
        let changed = json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{}"}});
        let error = state.accept(changed.to_string().as_str(), &mut |_| {}).unwrap_err();
        assert!(InvalidProviderToolArguments::is(&error));
    }

    #[test]
    fn malformed_tool_arguments_responses_cut_only_tolerates_unfinished_json() {
        for raw in ["{", "{}", "{}{}", "null", "[]", "{\"canary\":]"] {
            let call = json!({"type":"function_call","call_id":"cut","name":"Read","arguments":raw});
            let response = json!({"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[call]});
            let mut stream = RichStream::new(ApiFormat::OpenaiResponses);
            let result = (|| {
                for frame in [
                    json!({"type":"response.output_item.added","output_index":0,"item":call}),
                    json!({"type":"response.incomplete","response":response}),
                ] { stream.accept(frame.to_string().as_str(), &mut |_| {})?; }
                stream.finish()
            })();
            for result in [RESPONSES.turn(&response), result] {
                if matches!(raw, "{" | "{}") {
                    let turn = result.unwrap();
                    assert_eq!(turn.status, TurnStatus::TruncatedToolBatch);
                    assert!(turn.tool_calls.is_empty());
                } else {
                    assert!(InvalidProviderToolArguments::is(&result.unwrap_err()), "{raw}");
                }
            }
        }
    }

    #[test]
    fn malformed_tool_arguments_blank_and_duplicate_identities_fail_on_json_wires() {
        let body = |kind, id: Value, name: Value, duplicate| {
            let call = match kind {
                ProviderKind::Anthropic | ProviderKind::Bedrock | ProviderKind::Vertex => json!({"type":"tool_use","id":id,"name":name,"input":{}}),
                ProviderKind::OpenAiChat => json!({"type":"function","id":id,"function":{"name":name,"arguments":"{}"}}),
                ProviderKind::OpenAiResponses => json!({"type":"function_call","call_id":id,"name":name,"arguments":"{}"}),
                ProviderKind::Gemini => json!({"functionCall":{"name":name,"args":{}}}),
            };
            let calls = if duplicate { vec![call.clone(), call] } else { vec![call] };
            match kind {
                ProviderKind::Anthropic | ProviderKind::Bedrock | ProviderKind::Vertex => json!({"content":calls,"stop_reason":"tool_use"}),
                ProviderKind::OpenAiChat => json!({"choices":[{"message":{"tool_calls":calls},"finish_reason":"tool_calls"}]}),
                ProviderKind::OpenAiResponses => json!({"status":"completed","output":calls}),
                ProviderKind::Gemini => json!({"candidates":[{"content":{"parts":calls},"finishReason":"STOP"}]}),
            }
        };
        for kind in [ProviderKind::Anthropic, ProviderKind::Bedrock, ProviderKind::Vertex, ProviderKind::OpenAiChat, ProviderKind::OpenAiResponses, ProviderKind::Gemini] {
            for invalid in [json!(""), json!(" \t"), Value::Null, json!(17)] {
                let error = adapter_for(kind).turn(&body(kind, json!("valid"), invalid.clone(), false)).unwrap_err();
                assert!(InvalidProviderToolArguments::is(&error), "{kind:?}: {error:#}");
                if kind != ProviderKind::Gemini {
                    let error = adapter_for(kind).turn(&body(kind, invalid, json!("Read"), false)).unwrap_err();
                    assert!(InvalidProviderToolArguments::is(&error), "{kind:?}: {error:#}");
                }
            }
            if kind != ProviderKind::Gemini {
                assert!(InvalidProviderToolArguments::is(&adapter_for(kind).turn(&body(kind, json!("same"), json!("Read"), true)).unwrap_err()));
            }
        }
        // Repeated tool names with distinct invocation ids remain valid.
        assert_eq!(ANTHROPIC.turn(&json!({"content":[
            {"type":"tool_use","id":"first","name":"Read","input":{}},
            {"type":"tool_use","id":"second","name":"Read","input":{}},
        ],"stop_reason":"tool_use"})).unwrap().tool_calls.len(), 2);
        assert_eq!(GEMINI.turn(&body(ProviderKind::Gemini, json!("ignored"), json!("Read"), true)).unwrap().tool_calls.len(), 2);
    }

    #[test]
    fn malformed_tool_arguments_stream_identity_cannot_replay_or_split_a_call() {
        for kind in [ProviderKind::Anthropic, ProviderKind::Bedrock, ProviderKind::Vertex] {
            for (index, id, name) in [(1, "valid", "Read"), (1, " \t", "Read"), (1, "other", " \t"), (0, "other", "Read")] {
                let mut state = RichStream::for_kind(kind);
                let mut emitted = Vec::new();
                for frame in strict_tool_block(0, "valid", "{}") {
                    state.accept(frame.to_string().as_str(), &mut |event| emitted.push(event)).unwrap();
                }
                let frame = json!({"type":"content_block_start","index":index,"content_block":{"type":"tool_use","id":id,"name":name,"input":{}}});
                let error = state.accept(frame.to_string().as_str(), &mut |event| emitted.push(event)).unwrap_err();
                assert!(InvalidProviderToolArguments::is(&error));
                assert_eq!(emitted.iter().filter(|event| matches!(event, RichEvent::ToolUse(_))).count(), 1);
            }
        }
        for invalid in ["", " \t"] {
            assert!(InvalidProviderToolArguments::is(&finish_chat_deltas(&[
                json!({"index":0,"id":invalid,"function":{"name":"Read","arguments":"{}"}}),
            ]).unwrap_err()));
            assert!(InvalidProviderToolArguments::is(&finish_chat_deltas(&[
                json!({"index":0,"id":"valid","function":{"name":invalid,"arguments":"{}"}}),
            ]).unwrap_err()));
        }
        assert!(InvalidProviderToolArguments::is(&finish_chat_deltas(&[
            json!({"index":0,"id":"same","function":{"name":"Read","arguments":"{}"}}),
            json!({"index":1,"id":"same","function":{"name":"Read","arguments":"{}"}}),
        ]).unwrap_err()));
        for (id, raw) in [("cut", "{}"), (" \t", "{}"), ("other", "[]"), ("other", "{}{}") ] {
            let response = json!({"choices":[{"message":{"tool_calls":[
                {"type":"function","id":"cut","function":{"name":"Read","arguments":"{"}},
                {"type":"function","id":id,"function":{"name":"Read","arguments":raw}},
            ]},"finish_reason":"length"}]});
            assert!(InvalidProviderToolArguments::is(&CHAT.turn(&response).unwrap_err()), "a cut must not hide invalid sibling {id}/{raw}");
        }
        for (id, name) in [("same", "Read"), (" \t", "Read"), ("other", " \t")] {
            let mut state = RichStream::new(ApiFormat::OpenaiResponses);
            let first = json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"same","name":"Read","arguments":"{}"}});
            state.accept(first.to_string().as_str(), &mut |_| {}).unwrap();
            let next = json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","call_id":id,"name":name,"arguments":"{}"}});
            assert!(InvalidProviderToolArguments::is(&state.accept(next.to_string().as_str(), &mut |_| {}).unwrap_err()));
        }
        let mut state = RichStream::for_kind(ProviderKind::Gemini);
        let frame = json!({"candidates":[{"content":{"parts":[{"functionCall":{"name":" \t","args":{}}}]},"finishReason":"STOP"}]});
        assert!(InvalidProviderToolArguments::is(&state.accept(frame.to_string().as_str(), &mut |_| {}).unwrap_err()));
    }

    #[test]
    fn malformed_tool_arguments_native_deltas_require_their_open_block_kind() {
        for kind in [ProviderKind::Anthropic, ProviderKind::Bedrock, ProviderKind::Vertex] {
            for block_type in [None, Some("text"), Some("tool_use"), Some("thinking")] {
                for closed in [false, true] {
                    for (delta_type, field, expected) in [
                        ("text_delta", "text", "text"),
                        ("input_json_delta", "partial_json", "tool_use"),
                        ("thinking_delta", "thinking", "thinking"),
                        ("signature_delta", "signature", "thinking"),
                    ] {
                        let mut state = RichStream::for_kind(kind);
                        if let Some(block_type) = block_type {
                            let start = json!({"type":"content_block_start","index":0,"content_block":{"type":block_type,"id":"call","name":"Read","input":{},"text":"","thinking":"","signature":""}});
                            state.accept(start.to_string().as_str(), &mut |_| {}).unwrap();
                            if closed {
                                state.accept(r#"{"type":"content_block_stop","index":0}"#, &mut |_| {}).unwrap();
                            }
                        }
                        let mut delta = json!({"type":delta_type});
                        delta[field] = json!(if field == "partial_json" { "{}" } else { "delta" });
                        let frame = json!({"type":"content_block_delta","index":0,"delta":delta});
                        let mut emitted = Vec::new();
                        let result = state.accept(frame.to_string().as_str(), &mut |event| emitted.push(event));
                        if !closed && block_type == Some(expected) {
                            assert!(result.is_ok());
                        } else {
                            assert!(InvalidProviderToolArguments::is(&result.unwrap_err()), "{kind:?}/{block_type:?}/{closed}/{delta_type}");
                            assert!(emitted.is_empty(), "a rejected delta must not alter caller-visible evidence");
                        }
                    }
                }
            }
        }
    }

    fn native_reasoning_fixture() -> Value {
        json!({"type":"reasoning","id":"rs-native-fixture","summary":[{"type":"summary_text","text":"Public summary"}],"encrypted_content":"opaque-native-canary","status":"completed"})
    }

    fn bind_native_fixture(turn: &mut ProviderTurn) {
        let source = super::super::ResponsesReasoningSource::new(
            &reqwest::Url::parse("http://127.0.0.1:9/v1/responses").unwrap(),
            "fixture",
        ).unwrap();
        super::super::responses_reasoning::bind_turn(turn, &source).unwrap();
    }

    #[test]
    fn responses_native_json_replays_exact_reasoning_before_the_tool() {
        let reasoning = native_reasoning_fixture();
        let mut turn = RESPONSES.turn(&json!({"status":"completed","output":[
            reasoning,
            {"type":"function_call","call_id":"call-native","name":"Read","arguments":"{}"}
        ]})).unwrap();
        bind_native_fixture(&mut turn);
        let history = [RichMessage::user("read"), turn.assistant_message(), RichMessage::tool_results([ToolResult::success("call-native", "fixture-ok")])];
        let body = RESPONSES.rich_body("fixture", 100, &history, &RichOptions::default(), false).unwrap();
        let input = body["input"].as_array().unwrap();
        assert_eq!(input[1], native_reasoning_fixture());
        assert_eq!(input[2]["type"], "function_call");
        assert_eq!(input[3]["type"], "function_call_output");
        assert!(input[3]["output"].as_str().unwrap().contains("fixture-ok"));
    }

    #[test]
    fn responses_native_stream_snapshots_are_idempotent_and_provider_ordered() {
        let reasoning = native_reasoning_fixture();
        let call = json!({"type":"function_call","call_id":"call-native","name":"Read","arguments":"{}"});
        let mut stream = RichStream::new(ApiFormat::OpenaiResponses);
        for event in [
            json!({"type":"response.output_item.done","output_index":1,"item":call}),
            json!({"type":"response.output_item.done","output_index":0,"item":reasoning}),
            json!({"type":"response.completed","response":{"status":"completed","output":[reasoning,call]}}),
        ] {
            stream.accept(event.to_string().as_str(), &mut |_| {}).unwrap();
        }
        let mut turn = stream.finish().unwrap();
        bind_native_fixture(&mut turn);
        assert_eq!(turn.content.len(), 2);
        assert!(matches!(turn.content[0], ContentBlock::ResponsesReasoning(_)));
        assert!(matches!(turn.content[1], ContentBlock::ToolUse(_)));
        let body = RESPONSES.rich_body("fixture", 100, &[turn.assistant_message()], &RichOptions::default(), false).unwrap();
        assert_eq!(body["input"][0], native_reasoning_fixture());
        assert_eq!(body["input"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn responses_native_conflicting_ciphertext_is_rejected_without_payload() {
        let mut stream = RichStream::new(ApiFormat::OpenaiResponses);
        let first = json!({"type":"response.output_item.done","output_index":0,"item":native_reasoning_fixture()});
        stream.accept(first.to_string().as_str(), &mut |_| {}).unwrap();
        let mut changed = native_reasoning_fixture();
        changed["encrypted_content"] = json!("different-opaque-canary");
        let event = json!({"type":"response.completed","response":{"status":"completed","output":[changed]}});
        let error = stream.accept(event.to_string().as_str(), &mut |_| {}).unwrap_err().to_string();
        assert!(error.contains("conflicts"));
        assert!(!error.contains("opaque-canary"));
    }

    #[test]
    fn responses_native_state_is_refused_on_every_other_wire() {
        let mut turn = RESPONSES.turn(&json!({"status":"completed","output":[native_reasoning_fixture()]})).unwrap();
        bind_native_fixture(&mut turn);
        for kind in [ProviderKind::Anthropic, ProviderKind::OpenAiChat, ProviderKind::Gemini, ProviderKind::Bedrock, ProviderKind::Vertex] {
            assert!(adapter_for(kind).rich_body("fixture", 100, &[turn.assistant_message()], &RichOptions::default(), false).is_err(), "{kind:?}");
        }
    }

    #[test]
    fn responses_native_duplicate_ids_and_type_changes_fail_before_tool_events() {
        let raw = native_reasoning_fixture();
        let response = json!({"status":"completed","output":[raw,raw,{"type":"function_call","call_id":"side-effect","name":"Write","arguments":"{}"}]});
        assert!(RESPONSES.turn(&response).is_err());
        let mut stream = RichStream::new(ApiFormat::OpenaiResponses);
        let mut events = Vec::new();
        let event = json!({"type":"response.output_item.done","output_index":0,"item":raw});
        stream.accept(event.to_string().as_str(), &mut |event| events.push(event)).unwrap();
        let changed = json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"changed"}]}]}});
        assert!(stream.accept(changed.to_string().as_str(), &mut |event| events.push(event)).is_err());
        assert!(!events.iter().any(|event| matches!(event, RichEvent::ToolUse(_))));
        let mut duplicate = RichStream::new(ApiFormat::OpenaiResponses);
        let terminal = json!({"type":"response.completed","response":response});
        assert!(duplicate.accept(terminal.to_string().as_str(), &mut |_| {}).is_err());
    }

    #[test]
    fn responses_native_out_of_order_tools_match_json_execution_order() {
        let reasoning = native_reasoning_fixture();
        let first = json!({"type":"function_call","call_id":"first","name":"Read","arguments":"{\"file_path\":\"first.txt\"}"});
        let second = json!({"type":"function_call","call_id":"second","name":"Glob","arguments":"{\"pattern\":\"*.rs\"}"});
        let response = json!({"status":"completed","output":[reasoning,first,second]});
        let json_turn = RESPONSES.turn(&response).unwrap();
        let mut stream = RichStream::new(ApiFormat::OpenaiResponses);
        for event in [
            json!({"type":"response.output_item.done","output_index":2,"item":second}),
            json!({"type":"response.output_item.done","output_index":1,"item":first}),
            json!({"type":"response.completed","response":response}),
        ] {
            stream.accept(event.to_string().as_str(), &mut |_| {}).unwrap();
        }
        let stream_turn = stream.finish().unwrap();
        assert_eq!(stream_turn.content, json_turn.content);
        assert_eq!(stream_turn.tool_calls, json_turn.tool_calls);
        assert_eq!(stream_turn.tool_calls.iter().map(|call| call.id.as_str()).collect::<Vec<_>>(), ["first", "second"]);
    }

    #[test]
    fn responses_native_missing_cipher_fails_before_tools_or_final_commit() {
        for cipher in [None, Some(Value::Null), Some(json!(""))] {
            for with_tool in [false, true] {
                let mut reasoning = native_reasoning_fixture();
                match &cipher {
                    Some(value) => reasoning["encrypted_content"] = value.clone(),
                    None => { reasoning.as_object_mut().unwrap().remove("encrypted_content"); }
                }
                let output = if with_tool {
                    json!([reasoning,{"type":"function_call","call_id":"side-effect","name":"Write","arguments":"{}"}])
                } else {
                    json!([reasoning,{"type":"message","content":[{"type":"output_text","text":"final"}]}])
                };
                let response = json!({"status":"completed","output":output});
                let error = RESPONSES.turn(&response).unwrap_err();
                assert!(error.to_string().contains("no encrypted reasoning state"));
                let mut stream = RichStream::new(ApiFormat::OpenaiResponses);
                let mut events = Vec::new();
                let event = json!({"type":"response.completed","response":response});
                stream.accept(event.to_string().as_str(), &mut |event| events.push(event)).unwrap();
                assert!(stream.finish().is_err());
                assert!(!events.iter().any(|event| matches!(event, RichEvent::ToolUse(_) | RichEvent::Complete(_))));
            }
        }
    }

    fn terminal_manifest_output() -> Vec<Value> {
        vec![
            native_reasoning_fixture(),
            json!({"type":"function_call","id":"fc-manifest","call_id":"call-manifest","name":"Read","arguments":"{\"file_path\":\"fixture.txt\"}"}),
            json!({"type":"message","id":"msg-manifest","role":"assistant","content":[{"type":"output_text","text":"manifest answer"}]}),
        ]
    }

    fn stream_completed_manifest_items(output: &[Value], events: &mut Vec<RichEvent>) -> RichStream {
        let mut state = RichStream::new(ApiFormat::OpenaiResponses);
        for index in [2, 1, 0] {
            let event = json!({"type":"response.output_item.done","output_index":index,"item":output[index]});
            state.accept(event.to_string().as_str(), &mut |event| events.push(event)).unwrap();
        }
        state
    }

    #[test]
    fn responses_explicit_terminal_manifest_cannot_omit_completed_items() {
        let original = terminal_manifest_output();
        let mut invalid = vec![json!([]), json!([original[0]]), json!([original[0],original[1]]), json!([original[0],original[2]]), json!([original[1],original[2]]), Value::Null, json!({}), json!("not-an-array")];
        for (ordinal, field, changed) in [
            (0,"id",json!("changed-native")),
            (0,"type",json!("message")),
            (0,"encrypted_content",json!("changed-opaque-canary")),
            (1,"call_id",json!("changed-call")),
            (1,"name",json!("Glob")),
            (1,"arguments",json!("{\"file_path\":\"different.txt\"}")),
            (2,"id",json!("changed-message")),
            (2,"content",json!([{"type":"output_text","text":"different answer"}])),
        ] {
            let mut output = original.clone();
            output[ordinal][field] = changed;
            invalid.push(json!(output));
        }
        for output in invalid {
            let mut events = Vec::new();
            let mut state = stream_completed_manifest_items(&original, &mut events);
            let terminal = json!({"type":"response.completed","response":{"status":"completed","output":output}});
            let error = state.accept(terminal.to_string().as_str(), &mut |event| events.push(event)).unwrap_err();
            assert!(error.is::<super::super::responses_reasoning::ResponsesProtocolError>());
            assert!(!format!("{error:#} {error:?}").contains("opaque-canary"));
            assert!(!events.iter().any(|event| matches!(event,RichEvent::ToolUse(_) | RichEvent::Complete(_))));
            assert!(state.finish().is_err());
        }
    }

    #[test]
    fn responses_missing_or_consistent_terminal_manifest_preserves_json_sse_parity() {
        let output = terminal_manifest_output();
        let expected = RESPONSES.turn(&json!({"status":"completed","output":output})).unwrap();
        for terminal_output in [None,Some(json!(output))] {
            let mut events = Vec::new();
            let mut state = stream_completed_manifest_items(&output, &mut events);
            let mut response = json!({"status":"completed"});
            if let Some(output) = terminal_output {
                response["output"] = output;
            }
            let terminal = json!({"type":"response.completed","response":response});
            state.accept(terminal.to_string().as_str(), &mut |_| {}).unwrap();
            let completed = state.finish().unwrap();
            assert_eq!(completed.content,expected.content);
            assert_eq!(completed.tool_calls,expected.tool_calls);
        }
        for added in [false,true] {
            let mut state = RichStream::new(ApiFormat::OpenaiResponses);
            if added {
                let provisional = json!({"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":output[0]["id"]}});
                state.accept(provisional.to_string().as_str(), &mut |_| {}).unwrap();
            }
            let terminal = json!({"type":"response.completed","response":{"status":"completed","output":output}});
            state.accept(terminal.to_string().as_str(), &mut |_| {}).unwrap();
            let completed = state.finish().unwrap();
            assert_eq!(completed.content,expected.content);
            assert_eq!(completed.tool_calls,expected.tool_calls);
        }
    }

    #[test]
    fn responses_completed_snapshots_allow_terminal_enrichment_but_never_ghost_tools() {
        let call = json!({"type":"function_call","call_id":"plain-call","name":"Read","arguments":"{}"});
        let mut state = RichStream::new(ApiFormat::OpenaiResponses);
        let done = json!({"type":"response.output_item.done","output_index":0,"item":call});
        state.accept(done.to_string().as_str(), &mut |_| {}).unwrap();
        let terminal = json!({"type":"response.completed","response":{"status":"completed","output":[]}});
        assert!(state.accept(terminal.to_string().as_str(), &mut |_| {}).is_err());
        let mut state = RichStream::new(ApiFormat::OpenaiResponses);
        state.accept(done.to_string().as_str(), &mut |_| {}).unwrap();
        let mut enriched = call.clone();
        enriched["status"] = json!("completed");
        let terminal = json!({"type":"response.completed","response":{"status":"completed","output":[enriched]}});
        state.accept(terminal.to_string().as_str(), &mut |_| {}).unwrap();
        assert_eq!(state.finish().unwrap().tool_calls.len(),1);
    }

    #[test]
    fn responses_terminal_manifest_cannot_commit_provisional_ghost_tools_or_text() {
        let mut preludes = Vec::new();
        preludes.push(vec![json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"provisional","name":"Read","arguments":"{}"}})]);
        for argument_event in ["response.function_call_arguments.delta","response.function_call_arguments.done"] {
            let mut event = json!({"type":argument_event,"output_index":0});
            event[if argument_event.ends_with(".delta") {"delta"} else {"arguments"}] = json!("{}");
            preludes.push(vec![json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"provisional","name":"Read","arguments":""}}),event]);
        }
        preludes.push(vec![json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{}"})]);
        preludes.push(vec![json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"streamed answer"})]);
        for prelude in &preludes {
            let mut state = RichStream::new(ApiFormat::OpenaiResponses);
            let mut events = Vec::new();
            for event in prelude {
                state.accept(event.to_string().as_str(), &mut |event| events.push(event)).unwrap();
            }
            let terminal = json!({"type":"response.completed","response":{"status":"completed","output":[]}});
            assert!(state.accept(terminal.to_string().as_str(), &mut |event| events.push(event)).is_err());
            assert!(state.finish().is_err());
            assert!(!events.iter().any(|event| matches!(event,RichEvent::ToolUse(_) | RichEvent::Complete(_))));
        }
        for output in [
            json!([{"type":"message","content":[]}]),
            json!([{"type":"message","content":[{"type":"output_text","text":"changed answer"}]}]),
            json!([{"type":"function_call","call_id":"provisional","name":"Read"}]),
            json!([{"type":"function_call","call_id":"provisional","name":"Read","arguments":""}]),
        ] {
            let tool = output[0]["type"] == "function_call";
            let prelude = if tool {&preludes[0]} else {&preludes[4]};
            let mut state = RichStream::new(ApiFormat::OpenaiResponses);
            for event in prelude {
                state.accept(event.to_string().as_str(), &mut |_| {}).unwrap();
            }
            let terminal = json!({"type":"response.completed","response":{"status":"completed","output":output}});
            assert!(state.accept(terminal.to_string().as_str(), &mut |_| {}).is_err());
        }
        for prelude in &preludes[..3] {
            let mut state = RichStream::new(ApiFormat::OpenaiResponses);
            for event in prelude {
                state.accept(event.to_string().as_str(), &mut |_| {}).unwrap();
            }
            let terminal = json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"function_call","call_id":"provisional","name":"Read","arguments":"{}"}]}});
            state.accept(terminal.to_string().as_str(), &mut |_| {}).unwrap();
            assert_eq!(state.finish().unwrap().tool_calls.len(),1);
        }
    }

    #[test]
    fn adapters_carry_the_provider_message_id() {
        let response = serde_json::json!({
            "id": "msg_group_1",
            "content": [],
            "stop_reason": "end_turn"
        });
        let turn = Anthropic.turn(&response).expect("minimal Anthropic turn");
        assert_eq!(turn.message_id.as_deref(), Some("msg_group_1"));

        let gemini = serde_json::json!({
            "responseId": "gemini_group_1",
            "candidates": [{"content": {"parts": [{"text": "x"}]}, "finishReason": "STOP"}]
        });
        let turn = Gemini.turn(&gemini).expect("minimal Gemini turn");
        assert_eq!(turn.message_id.as_deref(), Some("gemini_group_1"));
    }

    #[test]
    fn js_json_compat_tool_text_matches_stringify() {
        let result = ToolResult::blocks(
            "t1",
            "summary",
            vec![json!({
                "type": "text",
                "n": 18_446_744_073_709_551_615u64,
                "z": -0.0,
                "u": "a\u{2028}b",
            })],
        );
        let text = compat_tool_result_text(&result);
        assert_eq!(
            text,
            "[{\"type\":\"text\",\"n\":18446744073709552000,\"z\":0,\"u\":\"a\u{2028}b\"}]"
        );
        assert!(!text.contains("\\u2028"), "U+2028 must stay raw: {text}");
    }

    #[test]
    fn mcp_tool_images_keep_captions_ids_and_error_text() {
        let image = json!({"type":"image", "source":{"type":"base64","media_type":"image/png","data":"_w"}});
        let blocks = json!([{"type":"text", "text":"first caption"}, image, {"type":"text", "text":"last caption"}]);
        let message = RichMessage::tool_results([
            ToolResult::mcp("first", &blocks, false),
            ToolResult::mcp("second", &json!([image]), false),
            ToolResult::mcp(
                "failed",
                &json!([image, {"type":"text","text":"capture failed"}]),
                true,
            ),
        ]);
        let url = "data:image/png;base64,/w==";
        let chat = chat_messages(&message).unwrap();
        let ids: Vec<_> = chat[..3]
            .iter()
            .map(|row| row["tool_call_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["first", "second", "failed"]);
        assert_eq!(
            chat[0]["content"],
            "first caption\n[Image 1 attached]\nlast caption"
        );
        assert_eq!(chat[2]["content"], "capture failed");
        assert_eq!(chat[3]["role"], "user");
        let pictures = chat[3]["content"].as_array().unwrap();
        assert_eq!(pictures.len(), 4);
        for (pair, id) in pictures.chunks_exact(2).zip(["first", "second"]) {
            assert_eq!(pair[0]["text"], format!("Image 1 from tool call {id}"));
            assert_eq!(pair[1]["image_url"]["url"], url);
        }
        let responses = response_items(&message).unwrap();
        assert_eq!(responses.len(), 3);
        assert_eq!(
            responses[0]["output"],
            json!([
                {"type":"input_text","text":"first caption"},
                {"type":"input_image","image_url":url},
                {"type":"input_text","text":"last caption"},
            ])
        );
        assert_eq!(responses[1]["call_id"], "second");
        assert_eq!(responses[1]["output"][0]["image_url"], url);
        assert_eq!(
            responses[2]["output"],
            json!([{"type":"input_text","text":"capture failed"}])
        );
    }

    #[test]
    fn js_json_tool_arguments_match_stringify() {
        assert_eq!(tool_arguments_text(&json!({"n": 1.0})), "{\"n\":1}");
        assert_eq!(
            tool_arguments_text(&json!({"n": 18_446_744_073_709_551_615u64})),
            "{\"n\":18446744073709552000}"
        );
        assert_eq!(tool_arguments_text(&json!({"z": -0.0})), "{\"z\":0}");
        assert_eq!(
            tool_arguments_text(&json!({"u": "a\u{2028}b"})),
            "{\"u\":\"a\u{2028}b\"}"
        );
        // `input ?? {}` for a missing input, and a string input passed through
        // unquoted (`openaiCompat.ts:233`).
        assert_eq!(tool_arguments_text(&Value::Null), "{}");
        assert_eq!(
            tool_arguments_text(&json!("{\"raw\":true}")),
            "{\"raw\":true}"
        );
    }

    #[test]
    fn js_json_reference_text_keeps_legacy_field_order() {
        assert_eq!(
            reference_json_text(&["Read".to_owned(), "Bash".to_owned()]).unwrap(),
            "[{\"type\":\"tool_reference\",\"tool_name\":\"Read\"},\
             {\"type\":\"tool_reference\",\"tool_name\":\"Bash\"}]"
        );
    }

    #[test]
    fn chat_tool_results_precede_follow_up_user_content() {
        let assistant = RichMessage {
            role: "assistant".into(),
            content: vec![
                ContentBlock::ToolUse(crate::tools::ToolCall {
                    id: "search-1".into(),
                    name: "ToolSearch".into(),
                    input: json!({"query":"select:mcp__one__fixture_echo"}),
                }),
                ContentBlock::ToolUse(crate::tools::ToolCall {
                    id: "echo-1".into(),
                    name: "mcp__one__fixture_echo".into(),
                    input: json!({"value":"payload"}),
                }),
            ],
            is_meta: None,
        };
        let user = RichMessage {
            role: "user".into(),
            content: vec![
                ContentBlock::ToolReferences {
                    id: "search-1".into(),
                    names: vec!["mcp__one__fixture_echo".into()],
                },
                ContentBlock::ToolResult(ToolResult::success("echo-1", "echoed")),
                ContentBlock::Text("Tool loaded.".into()),
                ContentBlock::Image("data:image/png;base64,aGVsbG8=".into()),
            ],
            is_meta: Some(true),
        };
        let body = adapter_for(ProviderKind::OpenAiChat)
            .rich_body(
                "fixture",
                8192,
                &[assistant, user],
                &RichOptions::default(),
                false,
            )
            .unwrap();
        let wire = body["messages"].as_array().unwrap();
        assert_eq!(wire.len(), 4);
        assert_eq!(wire[0]["role"], "assistant");
        assert_eq!(wire[0]["tool_calls"][0]["id"], "search-1");
        assert_eq!(wire[0]["tool_calls"][1]["id"], "echo-1");
        assert_eq!(
            wire[0],
            json!({"role":"assistant","content":null,"tool_calls":[
                {"id":"search-1","type":"function","function":{"name":"ToolSearch","arguments":"{\"query\":\"select:mcp__one__fixture_echo\"}"}},
                {"id":"echo-1","type":"function","function":{"name":"mcp__one__fixture_echo","arguments":"{\"value\":\"payload\"}"}}
            ]})
        );
        assert_eq!(wire[1]["role"], "tool");
        assert_eq!(wire[1]["tool_call_id"], "search-1");
        assert_eq!(
            wire[1]["content"],
            "[{\"type\":\"tool_reference\",\"tool_name\":\"mcp__one__fixture_echo\"}]"
        );
        assert_eq!(wire[2]["role"], "tool");
        assert_eq!(wire[2]["tool_call_id"], "echo-1");
        assert_eq!(wire[3]["role"], "user");
        assert_eq!(wire[3]["content"][0]["text"], "Tool loaded.");
        assert_eq!(
            wire[3]["content"][1]["image_url"]["url"],
            "data:image/png;base64,aGVsbG8="
        );
    }

    /// Legacy's assistant content is `text || null` (`openaiCompat.ts:218-239`),
    /// and `RichStream::finish` synthesizes exactly one empty text block for an
    /// empty completed turn. Replaying that turn used to send `content: ""`, which
    /// is falsy-different on the wire; it must be `null` like legacy's.
    #[test]
    fn chat_assistant_empty_text_replays_as_null_content() {
        let assistant = RichMessage {
            role: "assistant".into(),
            content: vec![ContentBlock::Text(String::new())],
            is_meta: None,
        };
        assert_eq!(
            chat_messages(&assistant).unwrap(),
            vec![json!({"role": "assistant", "content": null})]
        );
        // Non-empty single text still collapses to a bare string.
        let assistant = RichMessage {
            role: "assistant".into(),
            content: vec![ContentBlock::Text("hi".into())],
            is_meta: None,
        };
        assert_eq!(
            chat_messages(&assistant).unwrap(),
            vec![json!({"role": "assistant", "content": "hi"})]
        );
    }

    #[test]
    fn responses_tool_outputs_precede_follow_up_user_content() {
        let assistant = RichMessage {
            role: "assistant".into(),
            content: vec![ContentBlock::ToolUse(crate::tools::ToolCall {
                id: "search-1".into(),
                name: "ToolSearch".into(),
                input: json!({"query":"select:mcp__one__fixture_echo"}),
            })],
            is_meta: None,
        };
        let user = RichMessage {
            role: "user".into(),
            content: vec![
                ContentBlock::ToolReferences {
                    id: "search-1".into(),
                    names: vec!["mcp__one__fixture_echo".into()],
                },
                ContentBlock::Text("Tool loaded.".into()),
            ],
            is_meta: Some(true),
        };
        let body = adapter_for(ProviderKind::OpenAiResponses)
            .rich_body(
                "fixture",
                8192,
                &[assistant, user],
                &RichOptions::default(),
                false,
            )
            .unwrap();
        let wire = body["input"].as_array().unwrap();
        assert_eq!(wire[0]["type"], "function_call");
        assert_eq!(wire[0]["call_id"], "search-1");
        assert_eq!(wire[1]["type"], "function_call_output");
        assert_eq!(wire[1]["call_id"], "search-1");
        assert_eq!(
            wire[1]["output"],
            "[{\"type\":\"tool_reference\",\"tool_name\":\"mcp__one__fixture_echo\"}]"
        );
        assert_eq!(wire[2]["type"], "message");
        assert_eq!(wire[2]["content"][0]["text"], "Tool loaded.");
    }

    #[test]
    fn chat_effort_numeric_budget_respects_the_wire_cap_independent_of_the_deployment_name() {
        let gates = ThinkingGates::default();
        let options = RichOptions {
            reasoning_effort: Some("low".into()),
            thinking_mode: Some("enabled".into()),
            thinking_budget_tokens: Some(24_000),
            ..Default::default()
        };
        for (max, wanted) in [(32_000, 24_000), (8192, 8191), (128, 127)] {
            let plan = ChatThinking::resolve("custom-model", max, &options, &gates).unwrap();
            assert_eq!(plan.budget, Some(wanted));
            assert_eq!(plan.report(false).requested_level(), Some("low"));
            assert!(
                plan.report(false)
                    .description()
                    .contains(&format!("{wanted} tokens"))
            );
            assert_eq!(
                plan.report(true),
                super::super::EffortReport::Budget(wanted)
            );
        }
        // A cap that cannot hold a valid budget degrades to thinking-on with no
        // numeric budget instead of failing the whole round.
        let plan = ChatThinking::resolve("custom-model", 1, &options, &gates).unwrap();
        assert!(plan.budget.is_none());
        let _lock = crate::test_support::process_env_guard();
        let _env = crate::test_support::EnvGuard::remove(&[
            "CLAUDE_CODE_DISABLE_THINKING",
            "CLAUDE_CODE_DISABLE_ADAPTIVE_THINKING",
            "MAX_THINKING_TOKENS",
        ]);
        for model in [
            "x/sonnet-bridge",
            "haiku",
            "lab/claude-3-legacy",
            "custom/opaque",
        ] {
            for (mode, numeric, expected) in [
                ("adaptive", None, None),
                ("enabled", Some(2048), Some(2048)),
                ("disabled", Some(2048), None),
            ] {
                let opts = RichOptions {
                    reasoning_effort: Some("low".into()),
                    thinking_mode: Some(mode.into()),
                    thinking_budget_tokens: numeric,
                    ..Default::default()
                };
                let body = CHAT
                    .rich_body(model, 32_000, &[RichMessage::user("hi")], &opts, true)
                    .unwrap();
                assert_eq!(body["model"], model);
                assert_eq!(body["enable_thinking"], mode != "disabled");
                assert_eq!(
                    body.get("thinking_budget").and_then(Value::as_u64),
                    expected
                );
                assert_eq!(
                    body.get("reasoning_effort").and_then(Value::as_str),
                    (mode != "disabled").then_some("low")
                );
            }
        }
    }

    #[test]
    fn effort_wire_chat_distinguishes_explicit_levels_without_enabling_disabled_thinking() {
        for effort in ["none", "low", "medium", "high", "xhigh", "max"] {
            let options = RichOptions {
                reasoning_effort: Some(effort.into()),
                ..Default::default()
            };
            let body = CHAT
                .rich_body(
                    "fake-model",
                    32_000,
                    &[RichMessage::user("hi")],
                    &options,
                    false,
                )
                .unwrap();
            assert_eq!(body["enable_thinking"], effort != "none");
            let field = (effort != "none").then_some(effort);
            assert_eq!(body.get("reasoning_effort").and_then(Value::as_str), field);
            assert!(body.get("thinking_budget").is_none());
        }
        for (mode, effort, expected) in [
            ("disabled", "high", false),
            ("enabled", "none", false),
            ("adaptive", "none", false),
        ] {
            let options = RichOptions {
                reasoning_effort: Some(effort.into()),
                thinking_mode: Some(mode.into()),
                ..Default::default()
            };
            let body = CHAT
                .rich_body(
                    "fake-model",
                    32_000,
                    &[RichMessage::user("hi")],
                    &options,
                    false,
                )
                .unwrap();
            assert_eq!(body["enable_thinking"], expected);
            assert!(body.get("reasoning_effort").is_none());
            assert!(body.get("thinking_budget").is_none());
        }
    }

    #[test]
    fn known_non_reasoning_openai_models_receive_no_effort_fields() {
        let options = RichOptions {
            reasoning_effort: Some("high".into()),
            thinking_mode: Some("adaptive".into()),
            ..Default::default()
        };
        for model in ["gpt-4o", "openai/gpt-4o-mini", "gpt-4.1", "gpt-4-turbo"] {
            let chat = CHAT
                .rich_body(model, 32_000, &[RichMessage::user("hi")], &options, false)
                .unwrap();
            assert!(chat.get("reasoning_effort").is_none(), "{model}: {chat}");
            let responses = RESPONSES
                .rich_body(model, 32_000, &[RichMessage::user("hi")], &options, false)
                .unwrap();
            assert!(responses.get("reasoning").is_none(), "{model}: {responses}");
        }
        for model in ["gpt-5.4", "o3-mini", "custom/reasoning-deployment"] {
            let chat = CHAT
                .rich_body(model, 32_000, &[RichMessage::user("hi")], &options, false)
                .unwrap();
            assert_eq!(chat["reasoning_effort"], "high", "{model}: {chat}");
        }
    }

    #[test]
    fn effort_wire_responses_none_max_and_summary_match_legacy() {
        for effort in ["none", "low", "medium", "high", "xhigh", "max"] {
            let body = RESPONSES
                .rich_body(
                    "fake-model",
                    32_000,
                    &[RichMessage::user("hi")],
                    &RichOptions {
                        reasoning_effort: Some(effort.into()),
                        ..Default::default()
                    },
                    false,
                )
                .unwrap();
            if effort == "none" {
                assert!(body.get("reasoning").is_none());
            } else {
                assert_eq!(body["reasoning"], json!({"effort":effort,"summary":"auto"}));
            }
        }
        for mode in ["disabled", "adaptive", "enabled"] {
            let body = RESPONSES
                .rich_body(
                    "fake-model",
                    32_000,
                    &[RichMessage::user("hi")],
                    &RichOptions {
                        thinking_mode: Some(mode.into()),
                        ..Default::default()
                    },
                    false,
                )
                .unwrap();
            if mode == "disabled" {
                assert!(body.get("reasoning").is_none());
            } else {
                assert_eq!(
                    body["reasoning"],
                    json!({"effort":"medium","summary":"auto"})
                );
            }
        }
        let default_body = RESPONSES
            .rich_body(
                "fake-model",
                32_000,
                &[RichMessage::user("hi")],
                &RichOptions::default(),
                false,
            )
            .unwrap();
        assert!(default_body.get("reasoning").is_none());
        let disabled = RESPONSES
            .rich_body(
                "fake-model",
                32_000,
                &[RichMessage::user("hi")],
                &RichOptions {
                    reasoning_effort: Some("high".into()),
                    thinking_mode: Some("disabled".into()),
                    ..Default::default()
                },
                false,
            )
            .unwrap();
        assert!(disabled.get("reasoning").is_none());
    }

    #[test]
    fn xhigh_anthropic_family_uses_declared_max_or_high_without_changing_max() {
        let _guard = crate::env_guard::EnvGuard::set_multiple(&[
            ("CLAUDE_CODE_ALWAYS_ENABLE_EFFORT", "0"),
            ("CLAUDE_CODE_DISABLE_THINKING", "0"),
            ("MAX_THINKING_TOKENS", ""),
            (
                "CLAUDE_CODE_MODEL_CAPABILITIES",
                "fixture-max=effort,max_effort;fixture-high=effort;fixture-none=thinking",
            ),
        ]);
        for kind in [
            ProviderKind::Anthropic,
            ProviderKind::Bedrock,
            ProviderKind::Vertex,
        ] {
            for (model, expected) in [
                ("claude-opus-4-6", Some("max")),
                ("claude-sonnet-4-6", Some("high")),
                ("claude-sonnet-4-5", None),
                ("fixture-max", Some("max")),
                ("fixture-high", Some("high")),
                ("fixture-none", None),
            ] {
                for requested in ["xhigh", "max"] {
                    let body = adapter_for(kind)
                        .rich_body(
                            model,
                            32_000,
                            &[RichMessage::user("hi")],
                            &RichOptions {
                                reasoning_effort: Some(requested.into()),
                                thinking_mode: Some("adaptive".into()),
                                ..Default::default()
                            },
                            false,
                        )
                        .unwrap();
                    assert_eq!(
                        body.pointer("/output_config/effort")
                            .and_then(Value::as_str),
                        expected,
                        "{kind:?}/{model}/{requested}: {body}"
                    );
                }
            }
        }
    }

    #[test]
    fn effort_wire_anthropic_cloud_adapters_match_model_capabilities() {
        let _lock = crate::test_support::process_env_guard();
        let _env = crate::test_support::EnvGuard::remove(&[
            "CLAUDE_CODE_DISABLE_ADAPTIVE_THINKING",
            "CLAUDE_CODE_DISABLE_THINKING",
        ]);
        for kind in [
            ProviderKind::Anthropic,
            ProviderKind::Bedrock,
            ProviderKind::Vertex,
        ] {
            let provider = adapter_for(kind);
            for (model, requested, output, thinking) in [
                (
                    "claude-opus-4-6",
                    "max",
                    Some("max"),
                    json!({"type":"adaptive"}),
                ),
                (
                    "claude-sonnet-4-6",
                    "max",
                    Some("high"),
                    json!({"type":"adaptive"}),
                ),
                // Sonnet 4.5 has thinking budgets but does not advertise a
                // named effort capability, so no `output_config` is emitted
                // even when `max` is requested.
                (
                    "claude-sonnet-4-5",
                    "max",
                    None,
                    json!({"type":"enabled","budget_tokens":31_999}),
                ),
                (
                    "claude-sonnet-4-5",
                    "low",
                    None,
                    json!({"type":"enabled","budget_tokens":31_999}),
                ),
                (
                    "claude-opus-4-1",
                    "medium",
                    None,
                    json!({"type":"enabled","budget_tokens":31_999}),
                ),
            ] {
                let body = provider
                    .rich_body(
                        model,
                        32_000,
                        &[RichMessage::user("hi")],
                        &RichOptions {
                            reasoning_effort: Some(requested.into()),
                            ..Default::default()
                        },
                        true,
                    )
                    .unwrap();
                assert_eq!(body["thinking"], thinking, "{kind:?} {model}");
                assert_eq!(
                    body.pointer("/output_config/effort")
                        .and_then(Value::as_str),
                    output
                );
                if kind == ProviderKind::Bedrock {
                    assert!(body.get("model").is_none());
                    assert!(body.get("stream").is_none());
                    if output.is_some() {
                        assert_eq!(body["anthropic_beta"], json!([EFFORT_BETA]));
                    }
                } else if kind == ProviderKind::Vertex {
                    assert!(body.get("model").is_none());
                    assert_eq!(body["stream"], true);
                }
            }
            let none = provider
                .rich_body(
                    "claude-opus-4-6",
                    32_000,
                    &[RichMessage::user("hi")],
                    &RichOptions {
                        reasoning_effort: Some("none".into()),
                        ..Default::default()
                    },
                    false,
                )
                .unwrap();
            assert_eq!(none["output_config"]["effort"], "none");
            assert!(none.get("thinking").is_none());
            for model in ["claude-haiku-4-5", "future-model"] {
                let body = provider
                    .rich_body(
                        model,
                        32_000,
                        &[RichMessage::user("hi")],
                        &RichOptions {
                            reasoning_effort: Some("high".into()),
                            ..Default::default()
                        },
                        false,
                    )
                    .unwrap();
                assert_eq!(
                    body.get("thinking").is_some(),
                    kind == ProviderKind::Anthropic
                );
                assert_eq!(
                    body.get("output_config").is_some(),
                    kind == ProviderKind::Anthropic && model == "future-model"
                );
            }
        }
        let large = ANTHROPIC
            .rich_body(
                "claude-sonnet-4-5",
                100_000,
                &[RichMessage::user("hi")],
                &RichOptions {
                    reasoning_effort: Some("high".into()),
                    ..Default::default()
                },
                false,
            )
            .unwrap();
        assert_eq!(large["thinking"]["budget_tokens"], 63_999);
    }

    #[test]
    fn prompt_cache_markers_follow_legacy_breakpoints() {
        let body = ANTHROPIC
            .rich_body(
                "claude-sonnet-4-5",
                8_000,
                &[
                    RichMessage {
                        is_meta: None,
                        role: "system".into(),
                        content: vec![ContentBlock::Text("sys".into())],
                    },
                    RichMessage::user("hi"),
                ],
                &RichOptions {
                    tools: vec![
                        ToolDefinition::new("Read", "read", json!({"type":"object"})),
                        ToolDefinition::new("Grep", "grep", json!({"type":"object"})),
                    ],
                    ..Default::default()
                },
                false,
            )
            .unwrap();
        // `src/services/api/claude.ts:609` — the system prompt travels as a
        // block array whose block carries the marker. The FIRST block is the
        // attribution header (`:1364-1371`), cache-unmarked; the caller's
        // system text is the next block.
        assert!(
            body["system"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with("x-anthropic-billing-header")
        );
        assert_eq!(body["system"][0].get("cache_control"), None);
        let user_system = body["system"]
            .as_array()
            .unwrap()
            .iter()
            .find(|block| block["text"] == "sys")
            .expect("the caller's system block survives the header");
        assert_eq!(user_system["type"], "text");
        assert_eq!(user_system["cache_control"], json!({"type":"ephemeral"}));
        // FIXED 2026-10-24 (audit gap #15). NO tool carries the marker. This
        // assertion used to be `body["tools"][1]["cache_control"] ==
        // json!({"type":"ephemeral"})`, citing `claude.ts:1394` — a comment the
        // code contradicts: `toolToAPISchema`'s one caller (`:1243-1252`) passes
        // `deferLoading` but never `cacheControl`, `schema.cache_control`
        // (`src/utils/api.ts:229`) has no call site anywhere in `src/`, and
        // `allTools` is sent verbatim at `:1717`. See the long comment at the
        // cache block in `anthropic_rich_body_with` for the full trace.
        for tool in body["tools"].as_array().expect("tools array") {
            assert!(
                tool.get("cache_control").is_none(),
                "legacy never marks a tool schema: {tool}"
            );
        }
        // `src/services/api/claude.ts:3216` — exactly one message-level marker,
        // on the last block of the final message.
        assert_eq!(
            body["messages"][0]["content"][0]["cache_control"],
            json!({"type":"ephemeral"})
        );
        let markers = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|message| {
                message["content"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|block| block.get("cache_control").is_some())
                    .count()
            })
            .sum::<usize>();
        assert_eq!(markers, 1);
    }

    /// `buildSystemPromptBlocks` (`src/services/api/claude.ts:3351-3375`):
    /// `splitSysPromptPrefix(...).map(block => ({type:'text', text,
    /// ...(enablePromptCaching && block.cacheScope !== null && {cache_control})}))`.
    ///
    /// The pre-port body joined every system message with `'\n'` into ONE
    /// marked block. This asserts the split bytes: each system message is one
    /// element of legacy's `SystemPrompt` array, the rest joins with `'\n\n'`,
    /// the attribution header and CLI prefix become their own blocks, and a
    /// null-scope block carries no marker even with caching on.
    #[test]
    fn system_prompt_blocks_follow_split_sys_prompt_prefix_at_the_wire() {
        const HEADER: &str =
            "x-anthropic-billing-header: cc_version=2.1.0; cc_entrypoint=cli; cch=abc123;";
        const PREFIX: &str = "You are Claude Code, Anthropic's official CLI for Claude.";
        let system = |text: &str| RichMessage {
            role: "system".into(),
            content: vec![ContentBlock::Text(text.into())],
            is_meta: None,
        };
        let messages = vec![
            system(HEADER),
            system(PREFIX),
            system("section a"),
            system("section b"),
            RichMessage::user("hi"),
        ];
        let body = anthropic_rich_body_with(
            ProviderKind::Anthropic,
            "claude-sonnet-4-5",
            8_000,
            &messages,
            &RichOptions::default(),
            false,
            &PromptCacheGates::from_lookup(|_| None),
            PromptCacheGates::NO_QUERY_SOURCE,
        )
        .unwrap();
        assert_eq!(
            body["system"],
            json!([
                {"type":"text","text":HEADER},
                {"type":"text","text":PREFIX,"cache_control":{"type":"ephemeral"}},
                {"type":"text","text":"section a\n\nsection b","cache_control":{"type":"ephemeral"}},
            ])
        );
    }

    /// The global-cache arm: first-party Anthropic with the boundary present.
    /// The static prefix takes `scope: 'global'`; the header, CLI prefix and
    /// dynamic tail take NO marker (`cacheScope: null`), exactly
    /// `getCacheControl` (`src/services/api/claude.ts:364-380`) plus the
    /// `cacheScope !== null` guard.
    #[test]
    fn global_cache_scope_splits_static_and_dynamic_system_blocks() {
        const BOUNDARY: &str = "__SYSTEM_PROMPT_DYNAMIC_BOUNDARY__";
        const HEADER: &str =
            "x-anthropic-billing-header: cc_version=2.1.0; cc_entrypoint=cli; cch=abc123;";
        const PREFIX: &str = "You are Claude Code, Anthropic's official CLI for Claude.";
        let system = |text: &str| RichMessage {
            role: "system".into(),
            content: vec![ContentBlock::Text(text.into())],
            is_meta: None,
        };
        let messages = vec![
            system(HEADER),
            system(PREFIX),
            system("static a"),
            system(BOUNDARY),
            system("dynamic c"),
            RichMessage::user("hi"),
        ];
        let body = anthropic_rich_body_with(
            ProviderKind::Anthropic,
            "claude-sonnet-4-5",
            8_000,
            &messages,
            &RichOptions::default(),
            false,
            &PromptCacheGates::from_lookup(|_| None),
            PromptCacheGates::NO_QUERY_SOURCE,
        )
        .unwrap();
        assert_eq!(
            body["system"],
            json!([
                {"type":"text","text":HEADER},
                {"type":"text","text":PREFIX},
                {"type":"text","text":"static a","cache_control":{"type":"ephemeral","scope":"global"}},
                {"type":"text","text":"dynamic c"},
            ])
        );

        // `CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS` turns
        // `shouldUseGlobalCacheScope()` off (`src/utils/betas.ts:227-232`), so
        // the default org arm runs instead.
        let disabled = PromptCacheGates::from_lookup(|name| {
            (name == "CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS").then(|| "1".to_owned())
        });
        let org = anthropic_rich_body_with(
            ProviderKind::Anthropic,
            "claude-sonnet-4-5",
            8_000,
            &messages,
            &RichOptions::default(),
            false,
            &disabled,
            PromptCacheGates::NO_QUERY_SOURCE,
        )
        .unwrap();
        // With global caching off the boundary is NOT special in
        // `splitSysPromptPrefix`; the adapter also strips the marker before
        // joining, because it is cache metadata and never model-facing text
        // (`prompts.ts:114-115`). So the rest block is the plain join.
        assert_eq!(
            org["system"],
            json!([
                {"type":"text","text":HEADER},
                {"type":"text","text":PREFIX,"cache_control":{"type":"ephemeral"}},
                {"type":"text","text":"static a\n\ndynamic c",
                 "cache_control":{"type":"ephemeral"}},
            ])
        );
    }

    /// `needsToolBasedCacheMarker` (`src/services/api/claude.ts:1213-1220`):
    /// an advertised, non-deferred MCP tool switches the system prompt to the
    /// tool-based cache shape (boundary skipped, every block org-scoped). A
    /// DEFERRED MCP tool does not — it will not render in the request.
    #[test]
    fn mcp_tools_select_the_tool_based_cache_shape() {
        const BOUNDARY: &str = "__SYSTEM_PROMPT_DYNAMIC_BOUNDARY__";
        let system = |text: &str| RichMessage {
            role: "system".into(),
            content: vec![ContentBlock::Text(text.into())],
            is_meta: None,
        };
        let messages = vec![
            system("a"),
            system(BOUNDARY),
            system("b"),
            RichMessage::user("hi"),
        ];
        let body_for = |defer_loading: bool| {
            let options = RichOptions {
                tools: vec![crate::tools::ToolDefinition {
                    defer_loading,
                    ..crate::tools::ToolDefinition::new(
                        "mcp__server__read",
                        "read",
                        json!({"type":"object"}),
                    )
                }],
                ..RichOptions::default()
            };
            anthropic_rich_body_with(
                ProviderKind::Anthropic,
                "claude-sonnet-4-5",
                8_000,
                &messages,
                &options,
                false,
                &PromptCacheGates::from_lookup(|_| None),
                PromptCacheGates::NO_QUERY_SOURCE,
            )
            .unwrap()
        };

        let rendered = body_for(false);
        // Block 0 is the attribution header every request carries
        // (`claude.ts:1364-1371`); it is cache-unmarked and precedes the split.
        let rendered_system = rendered["system"].as_array().unwrap();
        assert!(
            rendered_system[0]["text"]
                .as_str()
                .unwrap()
                .starts_with("x-anthropic-billing-header")
        );
        assert_eq!(rendered_system[0].get("cache_control"), None);
        assert_eq!(
            &rendered_system[1..],
            &[json!({"type":"text","text":"a\n\nb","cache_control":{"type":"ephemeral"}})],
            "a rendered MCP tool must skip the global split"
        );
        assert!(
            rendered["tools"][0].get("defer_loading").is_none(),
            "sanity: the tool is advertised, not deferred"
        );

        let deferred = body_for(true);
        let deferred_system = deferred["system"].as_array().unwrap();
        assert!(
            deferred_system[0]["text"]
                .as_str()
                .unwrap()
                .starts_with("x-anthropic-billing-header")
        );
        assert_eq!(
            &deferred_system[1..],
            &[
                json!({"type":"text","text":"a","cache_control":{"type":"ephemeral","scope":"global"}}),
                json!({"type":"text","text":"b"}),
            ],
            "a deferred MCP tool does not render, so the global split stays"
        );
        assert_eq!(deferred["tools"][0]["defer_loading"], json!(true));
    }

    /// The request path sends NO cache-editing field today, which is what
    /// makes the ported transform in `compact.rs` a specification rather than a
    /// live feature.
    ///
    /// `feature('CACHED_MICROCOMPACT')` measures FALSE in this restore
    /// (`.tmp-vim-probe/feature-all-gates.json`: 0 of 87 `feature()` literals
    /// are truthy), so legacy's baseline never sets `useCachedMC` and
    /// `addCacheBreakpoints` returns before either edit pass
    /// (`claude.ts:3246`). Wiring the ported pass in here without also
    /// supplying the state machine would emit `cache_edits` blocks and
    /// `cache_reference` markers on requests where legacy emits neither.
    ///
    /// This test pins the CURRENT shape so that future wiring is a visible,
    /// deliberate change rather than an accident: if someone enables the
    /// transform, this assertion must be updated in the same commit that
    /// supplies the gate.
    #[test]
    fn request_path_emits_no_cache_editing_fields() {
        let body = ANTHROPIC
            .rich_body(
                "claude-sonnet-4-5",
                8_000,
                &[
                    RichMessage::user("prompt"),
                    RichMessage {
                        is_meta: None,
                        role: "assistant".into(),
                        content: vec![ContentBlock::ToolUse(crate::tools::ToolCall {
                            id: "t1".into(),
                            name: "Read".into(),
                            input: json!({"file_path": "a.txt"}),
                        })],
                    },
                    RichMessage::tool_results([crate::tools::ToolResult::success("t1", "AAA")]),
                    RichMessage::user("next"),
                ],
                &RichOptions::default(),
                false,
            )
            .unwrap();
        let serialized = serde_json::to_string(&body).unwrap();
        assert!(
            !serialized.contains("cache_edits"),
            "no cache_edits block may be sent: {serialized}"
        );
        assert!(
            !serialized.contains("cache_reference"),
            "no cache_reference marker may be sent: {serialized}"
        );
        assert!(
            !serialized.contains("cache_deleted_input_tokens"),
            "no cache-deletion accounting is emitted"
        );
    }

    #[test]
    fn prompt_cache_gates_follow_legacy_env_switches() {
        let plain = PromptCacheGates::from_lookup(|_| None);
        assert!(plain.enabled("claude-sonnet-4-5"));

        let global = PromptCacheGates::from_lookup(|name| {
            (name == "DISABLE_PROMPT_CACHING").then(|| "1".to_owned())
        });
        assert!(!global.enabled("claude-sonnet-4-5"));

        let sonnet = PromptCacheGates::from_lookup(|name| match name {
            "DISABLE_PROMPT_CACHING_SONNET" => Some("true".to_owned()),
            "ANTHROPIC_DEFAULT_SONNET_MODEL" => Some("claude-sonnet-4-5".to_owned()),
            _ => None,
        });
        assert!(!sonnet.enabled("claude-sonnet-4-5"));
        assert!(sonnet.enabled("claude-opus-4-6"));
    }

    #[test]
    fn prompt_cache_long_ttl_requires_the_bedrock_opt_in() {
        let plain = PromptCacheGates::from_lookup(|_| None);
        assert_eq!(
            plain.marker(ProviderKind::Bedrock, PromptCacheGates::NO_QUERY_SOURCE),
            json!({"type":"ephemeral"})
        );
        let opted_in = PromptCacheGates::from_lookup(|name| {
            (name == "ENABLE_PROMPT_CACHING_1H_BEDROCK").then(|| "1".to_owned())
        });
        assert_eq!(
            opted_in.marker(ProviderKind::Bedrock, PromptCacheGates::NO_QUERY_SOURCE),
            json!({"type":"ephemeral","ttl":"1h"})
        );
        // The opt-in is Bedrock's alone (`src/services/api/claude.ts:399-407`).
        assert_eq!(
            opted_in.marker(ProviderKind::Anthropic, PromptCacheGates::NO_QUERY_SOURCE),
            json!({"type":"ephemeral"})
        );
    }
    /// Both production marker sites now read the request's own `querySource`,
    /// exactly as legacy does: `buildSystemPromptBlocks({ querySource })`
    /// (`src/services/api/claude.ts:3351-3374`, marker at `:3368-3371`) for the
    /// system blocks, and `addCacheBreakpoints(..., querySource)`
    /// (`:3201-3240` -> `:609`/`:654`) for the single message-level marker.
    /// Both breakpoints of ONE body must agree, because legacy hands the same
    /// `options.querySource` to both. Before this threading both call sites
    /// passed [`PromptCacheGates::NO_QUERY_SOURCE`], so no first-party request
    /// could ever carry `ttl: '1h'`.
    #[test]
    fn prompt_cache_1h_ttl_reaches_both_wire_markers_from_the_request_source() {
        const HEADER: &str =
            "x-anthropic-billing-header: cc_version=2.1.0; cc_entrypoint=cli; cch=abc123;";
        let system = |text: &str| RichMessage {
            role: "system".into(),
            content: vec![ContentBlock::Text(text.into())],
            is_meta: None,
        };
        let messages = vec![
            system(HEADER),
            system("You are Claude Code, Anthropic's official CLI for Claude."),
            system("section"),
            RichMessage::user("hi"),
        ];
        let eligible = || PromptCacheGates {
            long_ttl_ant: true,
            long_ttl_allowlist: vec!["repl_main_thread*".to_owned(), "sdk".to_owned()],
            ..PromptCacheGates::from_lookup(|_| None)
        };
        let body_for = |query_source: Option<&str>| {
            anthropic_rich_body_with(
                ProviderKind::Anthropic,
                "claude-sonnet-4-5",
                8_000,
                &messages,
                &RichOptions::default(),
                false,
                &eligible(),
                query_source,
            )
            .unwrap()
        };
        // Every marked breakpoint of one body: the system blocks first, then
        // the single message-level marker on the last block of the final
        // message (`:3216`).
        let markers_of = |body: &Value| {
            let mut found = body["system"]
                .as_array()
                .expect("system is a block array")
                .iter()
                .filter_map(|block| block.get("cache_control").cloned())
                .collect::<Vec<Value>>();
            let last = body["messages"]
                .as_array()
                .expect("messages is an array")
                .last()
                .expect("a final message");
            let last_block = last["content"]
                .as_array()
                .expect("a cache-marked final message travels as blocks")
                .last()
                .expect("a final block");
            found.push(
                last_block
                    .get("cache_control")
                    .cloned()
                    .unwrap_or_else(|| panic!("the message-level marker is missing: {last}")),
            );
            found
        };

        // Main thread (`repl_main_thread*` prefix) and SDK: the 1h TTL at
        // EVERY breakpoint.
        for source in ["repl_main_thread", "sdk"] {
            let markers = markers_of(&body_for(Some(source)));
            assert!(
                markers.len() >= 2,
                "{source}: the system block and the message block are both marked: {markers:?}"
            );
            for marker in &markers {
                assert_eq!(
                    marker,
                    &json!({"type":"ephemeral","ttl":"1h"}),
                    "an allowlisted `{source}` takes the 1h TTL at every breakpoint"
                );
            }
        }

        // A subagent (`agent:*`) and a summariser (`session_memory`) are not in
        // this allowlist: the same eligible user still gets 5m everywhere.
        for source in ["agent:custom", "session_memory"] {
            let markers = markers_of(&body_for(Some(source)));
            assert!(!markers.is_empty());
            for marker in &markers {
                assert_eq!(
                    marker,
                    &json!({"type":"ephemeral"}),
                    "`{source}` is not allowlisted, so every breakpoint stays 5m"
                );
            }
        }

        // The source-less seam is 5m as well: `querySource !== undefined`
        // (`:433`), so no source can never match the allowlist.
        let markers = markers_of(&body_for(PromptCacheGates::NO_QUERY_SOURCE));
        assert!(!markers.is_empty());
        for marker in &markers {
            assert_eq!(
                marker,
                &json!({"type":"ephemeral"}),
                "a request with no query source keeps the 5m marker"
            );
        }
    }

    /// The adapter seam: [`ProviderAdapter::rich_body`] is the source-less
    /// path (legacy's `querySource === undefined`, `:433`) and
    /// [`ProviderAdapter::rich_body_with_source`] carries the request's source
    /// through to the body. Offline the GrowthBook allowlist resolves to
    /// legacy's `?? []` (`:425-430`), so even a main-thread source cannot earn
    /// the 1h TTL from `from_env` — this pins that the delegation reaches the
    /// same wire markers and that the port never invents a `ttl` the env gates
    /// did not grant.
    #[test]
    fn adapter_rich_body_and_source_aware_builder_agree_without_a_growthbook_flag() {
        let messages = [RichMessage::user("hi")];
        let marker_of = |body: &Value| body["messages"][0]["content"][0]["cache_control"].clone();
        let untagged = ANTHROPIC
            .rich_body(
                "claude-sonnet-4-5",
                8_000,
                &messages,
                &RichOptions::default(),
                false,
            )
            .unwrap();
        let tagged = ANTHROPIC
            .rich_body_with_source(
                "claude-sonnet-4-5",
                8_000,
                &messages,
                &RichOptions::default(),
                false,
                Some("repl_main_thread"),
            )
            .unwrap();
        assert_eq!(
            marker_of(&untagged),
            marker_of(&tagged),
            "`rich_body` must delegate to `rich_body_with_source` with no source"
        );
        for body in [&untagged, &tagged] {
            assert!(
                !serde_json::to_string(body).unwrap().contains("\"ttl\""),
                "an unreadable `tengu_prompt_cache_1h_config` allowlist keeps the 5m marker"
            );
        }
    }

    /// The first-party arm of `should1hCacheTTL`
    /// (`src/services/api/claude.ts:409-439`): an eligible user AND a query
    /// source matched by the `tengu_prompt_cache_1h_config` allowlist. Only
    /// that pair emits `ttl: '1h'`; everything else is the plain 5m marker
    /// (`getCacheControl`, `:364-380`, which omits `ttl` entirely).
    #[test]
    fn prompt_cache_1h_ttl_requires_an_eligible_user_and_an_allowlisted_source() {
        let eligible = PromptCacheGates {
            long_ttl_ant: true,
            long_ttl_allowlist: vec!["repl_main_thread*".to_owned(), "sdk".to_owned()],
            ..PromptCacheGates::from_lookup(|_| None)
        };
        // Trailing `*` is a prefix match (`:434-438`).
        assert_eq!(
            eligible.marker(ProviderKind::Anthropic, Some("repl_main_thread:agent")),
            json!({"type":"ephemeral","ttl":"1h"}),
            "an eligible ant user plus an allowlisted prefix takes the 1h TTL"
        );
        // Every other pattern is an exact match.
        assert_eq!(
            eligible.marker(ProviderKind::Anthropic, Some("sdk")),
            json!({"type":"ephemeral","ttl":"1h"})
        );
        assert_eq!(
            eligible.marker(ProviderKind::Anthropic, Some("sdk-ts")),
            json!({"type":"ephemeral"}),
            "a non-wildcard pattern does not prefix-match"
        );
        // Ineligible query sources keep the 5m default. `repl_main_thread*` is a
        // prefix pattern, so `repl_main_thread_x` DOES match legacy's
        // `querySource.startsWith(pattern.slice(0, -1))`
        // (src/services/api/claude.ts:438-443); a source that matches nothing is
        // what keeps the 5m default.
        assert_eq!(
            eligible.marker(ProviderKind::Anthropic, Some("repl_main_thread_x")),
            json!({"type":"ephemeral","ttl":"1h"}),
            "a trailing-star pattern is a prefix match, so this source matches"
        );
        assert_eq!(
            eligible.marker(ProviderKind::Anthropic, Some("unlisted_source")),
            json!({"type":"ephemeral"}),
            "an unlisted query source keeps the 5m default"
        );
        assert_eq!(
            eligible.marker(ProviderKind::Anthropic, None),
            json!({"type":"ephemeral"}),
            "`querySource !== undefined` (`:433`): no source never matches"
        );
        // An eligible allowlist with an INELIGIBLE user is still 5m.
        let ineligible_user = PromptCacheGates {
            long_ttl_allowlist: vec!["*".to_owned()],
            ..PromptCacheGates::from_lookup(|_| None)
        };
        assert_eq!(
            ineligible_user.marker(ProviderKind::Anthropic, Some("repl_main_thread")),
            json!({"type":"ephemeral"}),
            "the user latch gates the allowlist, not the other way round"
        );
    }

    /// `isClaudeAISubscriber() && !currentLimits.isUsingOverage`
    /// (`src/services/api/claude.ts:416`): the subscriber leg qualifies a
    /// non-ant user, and an overage subscriber is disqualified again.
    #[test]
    fn prompt_cache_1h_ttl_subscriber_leg_excludes_overage() {
        let subscriber = PromptCacheGates {
            long_ttl_subscriber: true,
            long_ttl_allowlist: vec!["*".to_owned()],
            ..PromptCacheGates::from_lookup(|_| None)
        };
        assert_eq!(
            subscriber.marker(ProviderKind::Anthropic, Some("repl_main_thread")),
            json!({"type":"ephemeral","ttl":"1h"}),
            "an all-sources allowlist matches every source for a subscriber under the limit"
        );
        let overage = PromptCacheGates {
            long_ttl_subscriber: true,
            long_ttl_overage: true,
            long_ttl_allowlist: vec!["*".to_owned()],
            ..PromptCacheGates::from_lookup(|_| None)
        };
        assert_eq!(
            overage.marker(ProviderKind::Anthropic, Some("repl_main_thread")),
            json!({"type":"ephemeral"}),
            "`currentLimits.isUsingOverage` disqualifies the subscriber leg"
        );
    }

    /// No GrowthBook client exists in this tree, so `tengu_prompt_cache_1h_config`
    /// is never read: legacy's `getFeatureValue_CACHED_MAY_BE_STALE(..., {})`
    /// yields `config.allowlist ?? []` (`:425-430`), and an empty allowlist
    /// matches nothing. The port's documented default is therefore "no 1h TTL"
    /// for first-party traffic, while the Bedrock env arm is unaffected because
    /// legacy short-circuits it before any GrowthBook read (`:402-407`).
    #[test]
    fn prompt_cache_1h_ttl_is_off_when_the_allowlist_flag_is_absent() {
        let ant = PromptCacheGates {
            long_ttl_ant: true,
            ..PromptCacheGates::from_lookup(|_| None)
        };
        assert!(
            ant.long_ttl_allowlist.is_empty(),
            "an unreadable flag resolves to legacy's `?? []`"
        );
        assert_eq!(
            ant.marker(ProviderKind::Anthropic, Some("repl_main_thread")),
            json!({"type":"ephemeral"}),
            "an absent allowlist keeps even an eligible user at 5m"
        );
        let bedrock = PromptCacheGates::from_lookup(|name| {
            (name == "ENABLE_PROMPT_CACHING_1H_BEDROCK").then(|| "1".to_owned())
        });
        assert_eq!(
            bedrock.marker(ProviderKind::Bedrock, PromptCacheGates::NO_QUERY_SOURCE),
            json!({"type":"ephemeral","ttl":"1h"}),
            "the Bedrock arm never consults the GrowthBook flag"
        );
    }

    /// The two bootstrap latches (`getPromptCache1hEligible` /
    /// `getPromptCache1hAllowlist`, `:409-430`): the FIRST resolution wins and
    /// every later call reuses it, even when the resolver would now answer
    /// differently — that is what stops a mid-session overage flip or a
    /// GrowthBook refresh from changing `cache_control.ttl` mid-conversation.
    #[test]
    fn prompt_cache_1h_latches_eligibility_and_allowlist_on_the_first_call() {
        let latch = LongTtlLatch::default();
        assert!(latch.user_eligible(|| true), "the first call resolves");
        assert!(
            latch.user_eligible(|| false),
            "a repeat call reuses the latched `true`"
        );
        assert!(
            latch.query_source_allowed("repl_main_thread", || vec!["repl_main_thread".to_owned()])
        );
        assert!(
            !latch.query_source_allowed("sdk", || vec!["sdk".to_owned()]),
            "the allowlist latch keeps the first (main-thread-only) config"
        );

        // The same latches reached through `marker`: repeat calls on one gate
        // instance are byte-identical, so the server-side prefix stays warm.
        let gates = PromptCacheGates {
            long_ttl_ant: true,
            long_ttl_allowlist: vec!["repl_main_thread*".to_owned()],
            ..PromptCacheGates::from_lookup(|_| None)
        };
        for _ in 0..3 {
            assert_eq!(
                gates.marker(ProviderKind::Anthropic, Some("repl_main_thread")),
                json!({"type":"ephemeral","ttl":"1h"})
            );
            assert_eq!(
                gates.marker(ProviderKind::Anthropic, Some("sdk")),
                json!({"type":"ephemeral"})
            );
        }
    }

    #[test]
    fn effort_wire_bedrock_merges_effort_and_tool_search_betas() {
        let body = BEDROCK
            .rich_body(
                "us.anthropic.claude-opus-4-6-v1:0",
                32_000,
                &[RichMessage::user("hi")],
                &RichOptions {
                    reasoning_effort: Some("max".into()),
                    tools: vec![ToolDefinition::new(
                        "ToolSearch",
                        "search",
                        json!({"type":"object"}),
                    )],
                    ..Default::default()
                },
                false,
            )
            .unwrap();
        assert_eq!(
            body["anthropic_beta"],
            json!([EFFORT_BETA, "tool-search-tool-2025-10-19"])
        );
        assert_eq!(body["output_config"]["effort"], "max");
        assert_eq!(body["anthropic_version"], BEDROCK_ANTHROPIC_VERSION);
        assert!(body.get("model").is_none());
        let unset = BEDROCK
            .rich_body(
                "claude-opus-4-6",
                32_000,
                &[RichMessage::user("hi")],
                &RichOptions {
                    thinking_mode: Some("adaptive".into()),
                    ..Default::default()
                },
                false,
            )
            .unwrap();
        assert_eq!(unset["anthropic_beta"], json!([EFFORT_BETA]));
        assert!(unset.get("output_config").is_none());
    }

    /// `configureTaskBudgetParams` (`src/services/api/claude.ts:484-507`) is
    /// reached through the shared Anthropic-shape body builder, so the
    /// serialized bodies of all three adapters that use it are checked here:
    /// Anthropic carries the key, Bedrock and Vertex (non-first-party) do not.
    /// The beta header is asserted at the request layer in `api::tests`.
    #[test]
    fn task_budget_reaches_only_the_anthropic_serialized_body() {
        // A host (or CI shell) that exports this gate would make the first
        // assertion fail for an environmental reason: the gate is exactly the
        // first-party-only condition under test. Pin it off for this test.
        let _env = crate::env_guard::EnvGuard::set("CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS", "");
        let budget = super::super::TaskBudget {
            total: 250_000,
            remaining: Some(100_000),
        };
        let options = RichOptions {
            task_budget: Some(budget),
            ..Default::default()
        };
        let anthropic = ANTHROPIC
            .rich_body(
                "claude-sonnet-4-6",
                32_000,
                &[RichMessage::user("hi")],
                &options,
                false,
            )
            .unwrap();
        assert_eq!(
            anthropic["output_config"]["task_budget"],
            json!({"type":"tokens","total":250_000,"remaining":100_000})
        );
        for (name, body) in [
            (
                "bedrock",
                BEDROCK
                    .rich_body(
                        "us.anthropic.claude-opus-4-6-v1:0",
                        32_000,
                        &[RichMessage::user("hi")],
                        &options,
                        false,
                    )
                    .unwrap(),
            ),
            (
                "vertex",
                VERTEX
                    .rich_body(
                        "claude-sonnet-4-6",
                        32_000,
                        &[RichMessage::user("hi")],
                        &options,
                        false,
                    )
                    .unwrap(),
            ),
        ] {
            assert!(
                body.get("output_config").is_none(),
                "{name} must not carry output_config.task_budget: {body}"
            );
        }
    }

    #[test]
    fn literal_family_ids_support_effort_on_compat_wires_only() {
        let gates = ThinkingGates::default();
        for kind in [
            ProviderKind::OpenAiChat,
            ProviderKind::OpenAiResponses,
            ProviderKind::Gemini,
        ] {
            for id in ["opus", "sonnet", "haiku", "fable", "best", "opusplan"] {
                assert!(
                    supports_effort(id, kind, &gates),
                    "{id} on {kind:?} must default to supported"
                );
            }
        }
        // Anthropic Messages keeps the legacy family heuristic.
        assert!(!supports_effort("haiku", ProviderKind::Anthropic, &gates));
        assert!(supports_effort(
            "claude-sonnet-4-6",
            ProviderKind::Anthropic,
            &gates
        ));
        // The non-reasoning OpenAI exclusion still wins.
        assert!(!supports_effort("gpt-4o", ProviderKind::OpenAiChat, &gates));
    }

    #[test]
    fn chat_adaptive_thinking_does_not_carry_a_budget() {
        let gates = ThinkingGates::default();
        let options = RichOptions {
            thinking_mode: Some("adaptive".into()),
            thinking_budget_tokens: Some(2048),
            ..Default::default()
        };
        let plan = ChatThinking::resolve("gpt-5.4", 8192, &options, &gates).unwrap();
        assert!(plan.enabled);
        assert_eq!(plan.budget, None, "adaptive must omit the budget");
        assert_eq!(plan.level, None);
    }

    #[test]
    fn effort_wire_thinking_gates_match_source_env_precedence() {
        let env = BTreeMap::from([
            ("MAX_THINKING_TOKENS", "  +2048tail"),
            ("ANTHROPIC_DEFAULT_OPUS_MODEL", "custom-pinned-model"),
            (
                "ANTHROPIC_DEFAULT_OPUS_MODEL_SUPPORTED_CAPABILITIES",
                "effort,max_effort,thinking,adaptive_thinking",
            ),
        ]);
        let gates = ThinkingGates::from_lookup(|name| env.get(name).map(|v| v.to_string()));
        assert_eq!(gates.max_thinking_tokens, Some(2048));
        assert!(supports_effort(
            "CUSTOM-PINNED-MODEL",
            ProviderKind::Bedrock,
            &gates
        ));
        assert_eq!(
            applied_effort("custom-pinned-model", ProviderKind::Bedrock, "max", &gates),
            "max"
        );
        let options = RichOptions {
            reasoning_effort: Some("low".into()),
            ..Default::default()
        };
        assert_eq!(
            thinking_parameters(
                "claude-sonnet-4-5",
                ProviderKind::Bedrock,
                32_000,
                thinking_intent(&options, &gates).unwrap(),
                &gates
            )
            .unwrap(),
            Some(json!({"type":"enabled","budget_tokens":2048}))
        );
        let explicit = RichOptions {
            thinking_mode: Some("enabled".into()),
            ..options.clone()
        };
        assert_eq!(
            thinking_parameters(
                "claude-sonnet-4-5",
                ProviderKind::Bedrock,
                32_000,
                thinking_intent(&explicit, &gates).unwrap(),
                &gates
            )
            .unwrap(),
            Some(json!({"type":"enabled","budget_tokens":31_999}))
        );
        assert_eq!(
            thinking_parameters(
                "custom-pinned-model",
                ProviderKind::Bedrock,
                32_000,
                thinking_intent(&options, &gates).unwrap(),
                &gates
            )
            .unwrap(),
            Some(json!({"type":"adaptive"}))
        );
        let no_adaptive = ThinkingGates {
            disable_adaptive: true,
            ..gates
        };
        assert_eq!(
            thinking_parameters(
                "custom-pinned-model",
                ProviderKind::Bedrock,
                1000,
                thinking_intent(&options, &no_adaptive).unwrap(),
                &no_adaptive
            )
            .unwrap(),
            Some(json!({"type":"enabled","budget_tokens":999}))
        );
        let no_thinking = ThinkingGates {
            disable_thinking: true,
            ..no_adaptive
        };
        assert!(
            thinking_parameters(
                "custom-pinned-model",
                ProviderKind::Bedrock,
                32_000,
                thinking_intent(&explicit, &no_thinking).unwrap(),
                &no_thinking
            )
            .unwrap()
            .is_none()
        );
        for (raw, expected) in [
            ("0", Some(0)),
            ("-1", Some(-1)),
            ("2048tokens", Some(2048)),
            ("+4096x", Some(4096)),
            ("not-a-budget", None),
        ] {
            assert_eq!(thinking_token_prefix(raw), expected);
        }
        let zero =
            ThinkingGates::from_lookup(|name| (name == "MAX_THINKING_TOKENS").then(|| "0".into()));
        assert!(
            thinking_parameters(
                "claude-opus-4-6",
                ProviderKind::Anthropic,
                32_000,
                thinking_intent(&options, &zero).unwrap(),
                &zero
            )
            .unwrap()
            .is_none()
        );
        assert_eq!(
            thinking_parameters(
                "claude-opus-4-6",
                ProviderKind::Anthropic,
                32_000,
                thinking_intent(&explicit, &zero).unwrap(),
                &zero
            )
            .unwrap(),
            Some(json!({"type":"adaptive"}))
        );
    }

    /// A budget is DISCARDED on an adaptive-capable model and honoured on a
    /// non-adaptive one — both directions pinned.
    ///
    /// Replaces `explicit_thinking_budget_survives_an_adaptive_model`, whose
    /// expectation was provably wrong: it asserted that `{type:'enabled',
    /// budgetTokens:2048}` reaches the wire for `claude-opus-4-6`. Legacy does the
    /// opposite at `src/services/api/claude.ts:1611-1619` — when
    /// `modelSupportsAdaptiveThinking` and adaptive is not disabled it emits
    /// `{type:'adaptive'}` and never reads `budgetTokens` (that read is in the
    /// `else` branch, `:1624-1629`). So the old assertion encoded a divergence
    /// rather than detecting one, and the sibling
    /// `effort_wire_thinking_gates_match_source_env_precedence` case for
    /// `"custom-pinned-model"` (advertised `adaptive_thinking`) was right.
    ///
    /// Both halves are asserted so this cannot pass by simply dropping every
    /// budget: the non-adaptive model must still get `enabled` + its budget.
    #[test]
    fn a_budget_is_discarded_on_an_adaptive_model_and_kept_on_a_legacy_one() {
        let _env = crate::test_support::process_env_guard();
        let options = RichOptions {
            // Mode `enabled` + a positive budget is exactly the no-flag
            // `{type:'enabled', budgetTokens}` config `main.tsx:2481-2486`
            // produces, carried through `main.rs::resolve_session_thinking`.
            thinking_mode: Some("enabled".into()),
            thinking_budget_tokens: Some(2048),
            ..Default::default()
        };
        let body = |model: &str| {
            adapter_for(ProviderKind::Anthropic)
                .rich_body(model, 32_000, &[RichMessage::user("hi")], &options, false)
                .unwrap()
        };

        // Adaptive-capable (`claude.ts:1611-1619`): adaptive, no budget.
        let adaptive = body("claude-opus-4-6");
        assert_eq!(
            adaptive["thinking"],
            json!({"type":"adaptive"}),
            "an adaptive model takes the adaptive branch and discards the budget"
        );
        assert!(adaptive.get("temperature").is_none());

        // Not adaptive-capable (`:1620-1635`): the budget IS used, capped by
        // `max_tokens - 1` (`:1630`). Here 2048 < 31_999, so it passes through.
        let budget = body("claude-sonnet-4-5");
        assert_eq!(
            budget["thinking"],
            json!({"type":"enabled","budget_tokens":2048}),
            "a non-adaptive model keeps the requested budget"
        );
        assert!(budget.get("temperature").is_none());

        // And the cap is real, not incidental: a budget above `max_tokens - 1`
        // is clamped (`:1630`).
        let clamped = adapter_for(ProviderKind::Anthropic)
            .rich_body(
                "claude-sonnet-4-5",
                1000,
                &[RichMessage::user("hi")],
                &options,
                false,
            )
            .unwrap();
        assert_eq!(
            clamped["thinking"],
            json!({"type":"enabled","budget_tokens":999}),
            "the budget is clamped to max_tokens - 1"
        );
    }

    #[test]
    fn effort_wire_gemini_respects_independent_thinking_mode() {
        for effort in ["low", "medium", "high", "max"] {
            let body = GEMINI
                .rich_body(
                    "gemini-fake-model",
                    32_000,
                    &[RichMessage::user("hi")],
                    &RichOptions {
                        reasoning_effort: Some(effort.into()),
                        thinking_mode: Some("disabled".into()),
                        ..Default::default()
                    },
                    false,
                )
                .unwrap();
            assert!(body["generationConfig"].get("thinkingConfig").is_none());
        }
        for effort in [None, Some("none"), Some("max")] {
            let body = GEMINI
                .rich_body(
                    "gemini-2.5-pro",
                    32_000,
                    &[RichMessage::user("hi")],
                    &RichOptions {
                        reasoning_effort: effort.map(str::to_owned),
                        thinking_mode: Some("adaptive".into()),
                        ..Default::default()
                    },
                    false,
                )
                .unwrap();
            assert_eq!(
                body["generationConfig"].get("thinkingConfig").cloned(),
                match effort {
                    Some("none") => None,
                    Some("max") => Some(json!({"includeThoughts":true,"thinkingBudget":8192})),
                    _ => Some(json!({"includeThoughts":true})),
                }
            );
        }
    }

    #[test]
    fn effort_wire_unknown_values_and_signed_history_remain_fail_closed() {
        let reasoning = RichMessage {
            is_meta: None,
            role: "assistant".into(),
            content: vec![ContentBlock::Reasoning("opaque".into())],
        };
        for kind in [
            ProviderKind::Anthropic,
            ProviderKind::OpenAiChat,
            ProviderKind::OpenAiResponses,
            ProviderKind::Gemini,
            ProviderKind::Bedrock,
            ProviderKind::Vertex,
        ] {
            let provider = adapter_for(kind);
            for (effort, mode) in [
                (Some("bogus"), Some("disabled")),
                // `101` used to pin fail-closed here, but legacy accepts any
                // integer as a numeric effort (`EffortValue = EffortLevel |
                // number`, `isValidNumericEffort` = `Number.isInteger`) — the
                // fail-closed pin now lives in the numeric-effort test below.
                (None, Some("bogus")),
            ] {
                assert!(
                    provider
                        .rich_body(
                            "fake-model",
                            32_000,
                            &[RichMessage::user("hi")],
                            &RichOptions {
                                reasoning_effort: effort.map(str::to_owned),
                                thinking_mode: mode.map(str::to_owned),
                                ..Default::default()
                            },
                            false
                        )
                        .is_err(),
                    "{kind:?} {effort:?} {mode:?}"
                );
            }
            if kind != ProviderKind::OpenAiChat {
                assert!(
                    provider
                        .rich_body(
                            "claude-opus-4-6",
                            32_000,
                            std::slice::from_ref(&reasoning),
                            &RichOptions {
                                reasoning_effort: Some("max".into()),
                                thinking_mode: Some("adaptive".into()),
                                ..Default::default()
                            },
                            false
                        )
                        .is_err(),
                    "{kind:?}"
                );
            }
            if kind.is_anthropic_messages() {
                // A signed thinking block is no longer fatal: legacy keeps the
                // API block in the assistant message and replays it unchanged
                // (`src/services/api/claude.ts:676-679`).
                let turn = provider
                    .turn(&json!({"content":[{"type":"thinking","thinking":"secret","signature":"sig"}]}))
                    .unwrap();
                match &turn.content[..] {
                    [
                        ContentBlock::Thinking {
                            thinking,
                            signature,
                        },
                    ] => {
                        assert_eq!((thinking.as_str(), signature.as_str()), ("secret", "sig"));
                    }
                    other => panic!("{kind:?} expected one signed thinking block, got {other:?}"),
                }
                let mut parser = RichStream::for_kind(kind);
                assert!(
                    parser
                        .accept(
                            r#"{"type":"content_block_start","index":0,"content_block":{"type":"redacted_thinking","data":"opaque"}}"#,
                            &mut |_| {}
                        )
                        .is_ok(),
                    "{kind:?}"
                );
            }
        }
    }

    #[test]
    fn numeric_effort_maps_like_legacy_on_compat_wires() {
        // `EffortValue = EffortLevel | number` (`src/utils/effort.ts:22`);
        // `parseEffortValue` accepts any integer (`isValidNumericEffort` =
        // `Number.isInteger`, `:218-220`), and both compat converters take the
        // `typeof effort === 'number'` arm without a user-type gate:
        // Responses maps numeric effort to `high`, Gemini budgets 8192. Probes run under
        // bun against the verbatim legacy functions (probed 2026-11-06).
        for effort in ["0", "50", "101", "5000", "-1"] {
            let body = RESPONSES
                .rich_body(
                    "fake-model",
                    32_000,
                    &[RichMessage::user("hi")],
                    &RichOptions {
                        reasoning_effort: Some(effort.into()),
                        ..Default::default()
                    },
                    false,
                )
                .unwrap();
            assert_eq!(
                body["reasoning"],
                json!({"effort":"high","summary":"auto"}),
                "numeric effort {effort} must clamp to high on Responses"
            );
            let gemini_body = GEMINI
                .rich_body(
                    "gemini-2.5-pro",
                    32_000,
                    &[RichMessage::user("hi")],
                    &RichOptions {
                        reasoning_effort: Some(effort.into()),
                        ..Default::default()
                    },
                    false,
                )
                .unwrap();
            assert_eq!(
                gemini_body["generationConfig"]["thinkingConfig"],
                json!({"includeThoughts":true,"thinkingBudget":8192}),
                "numeric effort {effort} must budget 8192 on Gemini"
            );
        }
        // Non-integer strings still fail closed on every wire.
        for kind in [
            ProviderKind::Anthropic,
            ProviderKind::OpenAiChat,
            ProviderKind::OpenAiResponses,
            ProviderKind::Gemini,
            ProviderKind::Bedrock,
            ProviderKind::Vertex,
        ] {
            assert!(
                adapter_for(kind)
                    .rich_body(
                        "fake-model",
                        32_000,
                        &[RichMessage::user("hi")],
                        &RichOptions {
                            reasoning_effort: Some("10.5".into()),
                            ..Default::default()
                        },
                        false
                    )
                    .is_err(),
                "{kind:?} fractional effort must fail closed"
            );
        }
    }

    #[test]
    fn explicit_budget_outranks_zero_max_thinking_env_on_every_provider() {
        let gates = ThinkingGates::from_lookup(|name| {
            (name == "MAX_THINKING_TOKENS").then(|| "0".to_owned())
        });
        let options = RichOptions {
            thinking_mode: Some("enabled".into()),
            thinking_budget_tokens: Some(2048),
            ..Default::default()
        };
        assert_eq!(
            thinking_intent(&options, &gates)
                .unwrap()
                .map(|intent| match intent {
                    ThinkingIntent::Budget(tokens) => tokens,
                    _ => 0,
                }),
            Some(2048),
            "an explicit CLI/settings budget must survive MAX_THINKING_TOKENS=0"
        );
        assert_eq!(
            thinking_parameters(
                "claude-sonnet-4-5",
                ProviderKind::Anthropic,
                32_000,
                thinking_intent(&options, &gates).unwrap(),
                &gates,
            )
            .unwrap(),
            Some(json!({"type":"enabled","budget_tokens":2048}))
        );
        assert_eq!(
            ChatThinking::resolve("gpt-5.4", 32_000, &options, &gates)
                .unwrap()
                .budget,
            Some(2048)
        );
    }

    #[test]
    fn responses_blocks_fail_closed() {
        let adapter = adapter(ApiFormat::OpenaiResponses);
        let body = adapter
            .body(
                "m",
                100,
                &[Message::system("guide".into()), Message::user("hi")],
                false,
            )
            .unwrap();
        assert_eq!(body["instructions"], "guide");
        assert_eq!(body["input"][0]["content"], "hi");
        assert_eq!(body["max_output_tokens"], 100);
        assert_eq!(adapter.text(&json!({"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"hi"}]}]})).unwrap(),"hi");
        assert!(
            adapter
                .text(&json!({"output":[{"type":"function_call","call_id":"c"}]}))
                .is_err()
        );
        assert!(
            adapter
                .text(&json!({"output":[{"type":"reasoning","summary":[]}]}))
                .is_err()
        );
    }

    #[test]
    fn responses_reasoning_item_is_carried_like_streaming() {
        let adapter = adapter(ApiFormat::OpenaiResponses);
        let wire = json!({"status":"completed","output":[
            {"type":"reasoning","id":"rs-1","summary":[{"type":"summary_text","text":"trace"}],"encrypted_content":"fixture-trace"},
            {"type":"message","content":[{"type":"output_text","text":"hi"}]},
            {"type":"function_call","call_id":"c","name":"Read","arguments":"{}"}
        ]});
        let turn = adapter
            .turn(&wire)
            .unwrap_or_else(|error| panic!("reasoning item must parse: {error}"));
        assert_eq!(turn.status, TurnStatus::Completed);
        assert_eq!(turn.stop_reason.as_deref(), Some("tool_use"));
        assert_eq!(turn.tool_calls.len(), 1);
        match turn.content.as_slice() {
            [
                ContentBlock::ResponsesReasoning(item),
                ContentBlock::Text(text),
                ContentBlock::ToolUse(_),
            ] => {
                assert_eq!(item.summary_text(), "trace");
                assert!(item.replay_value().is_err());
                assert_eq!(text, "hi");
            }
            other => panic!("unexpected turn content: {other:?}"),
        }
        // Plain-text reader: reasoning is a sidecar, the message is the answer.
        assert_eq!(
            adapter
                .text(&json!({"status":"completed","output":[
                    {"type":"reasoning","id":"rs-1","summary":[{"type":"summary_text","text":"trace"}]},
                    {"type":"message","content":[{"type":"output_text","text":"hi"}]}
                ]}))
                .unwrap(),
            "hi"
        );
        let empty = adapter
            .turn(&json!({"status":"completed","output":[
                {"type":"reasoning","id":"rs-2","summary":[],"encrypted_content":"fixture-empty"},
                {"type":"message","content":[{"type":"output_text","text":"hi"}]}
            ]}))
            .unwrap();
        // `ContentBlock` (api.rs:80) deliberately has no `PartialEq`, so
        // compare by shape instead of `assert_eq!` on the vec (E0369).
        match empty.content.as_slice() {
            [ContentBlock::ResponsesReasoning(item), ContentBlock::Text(text)] => {
                assert!(item.summary_text().is_empty());
                assert_eq!(text, "hi");
            }
            other => panic!("expected one text block, got {other:?}"),
        }
        let replay = adapter
            .rich_body(
                "m",
                100,
                &[RichMessage::user("hi"), turn.assistant_message()],
                &RichOptions::default(),
                false,
            )
            ;
        assert!(replay.is_err(), "unbound native source must be explicit");
    }
    #[test]
    fn function_tool_descriptions_are_opt_in_and_keep_the_original_schema() {
        let definition = crate::tools::definitions()
            .into_iter()
            .find(|tool| tool.name == "TodoWrite")
            .unwrap();
        let original = &definition.description;
        let brief = definition.function_description.as_deref().unwrap();
        assert!(original.contains("<reasoning>"));
        assert!(!brief.contains("<reasoning>"));

        let external_schema = json!({"type":"object", "required":["label"],
            "properties":{"label":{"type":"string"}}});
        let external = ToolDefinition::new(
            "TodoWrite",
            "User's own replacement",
            external_schema.clone(),
        );
        let mcp = ToolDefinition::new(
            "mcp__custom__TodoWrite",
            "Remote tool instructions",
            external_schema,
        );
        for (tool, expected_brief) in [
            (&definition, brief),
            (&external, "User's own replacement"),
            (&mcp, "Remote tool instructions"),
        ] {
            let options = RichOptions {
                tools: vec![tool.clone()],
                ..Default::default()
            };
            for format in [
                ApiFormat::Anthropic,
                ApiFormat::Openai,
                ApiFormat::OpenaiResponses,
            ] {
                let request = adapter(format)
                    .rich_body("m", 100, &[RichMessage::user("hello")], &options, false)
                    .unwrap();
                let wire = &request["tools"][0];
                let (entry, schema_field, expected) = match format {
                    ApiFormat::Anthropic => (wire, "input_schema", tool.description.as_str()),
                    ApiFormat::Openai => (&wire["function"], "parameters", expected_brief),
                    ApiFormat::OpenaiResponses => (wire, "parameters", expected_brief),
                };
                assert_eq!(entry["description"], expected);
                assert_eq!(entry[schema_field], tool.input_schema);
            }
        }
    }

    #[test]
    fn rich_tools_round_trip_all_wire_formats() {
        let tools = RichOptions {
            tools: vec![ToolDefinition::new(
                "Read",
                "read",
                json!({"type":"object"}),
            )],
            ..Default::default()
        };
        for format in [
            ApiFormat::Anthropic,
            ApiFormat::Openai,
            ApiFormat::OpenaiResponses,
        ] {
            let adapter = adapter(format);
            let body = adapter
                .rich_body("m", 100, &[RichMessage::user("hi")], &tools, false)
                .unwrap();
            assert_eq!(body["tools"].as_array().unwrap().len(), 1);
            let wire = match format {
                ApiFormat::Anthropic => {
                    json!({"content":[{"type":"tool_use","id":"c","name":"Read","input":{"file_path":"a"}}],"stop_reason":"tool_use"})
                }
                ApiFormat::Openai => {
                    json!({"choices":[{"message":{"tool_calls":[{"type":"function","id":"c","function":{"name":"Read","arguments":"{\"file_path\":\"a\"}"}}]},"finish_reason":"tool_calls"}]})
                }
                ApiFormat::OpenaiResponses => {
                    json!({"status":"completed","output":[{"type":"function_call","call_id":"c","name":"Read","arguments":"{\"file_path\":\"a\"}"}]})
                }
            };
            let turn = adapter.turn(&wire).unwrap();
            assert_eq!(turn.tool_calls[0].id, "c");
            // All three providers must converge on the same Anthropic stop
            // token for one tool turn. Anthropic carries it natively; Chat's
            // `finish_reason:"tool_calls"` is mapped
            // (`src/services/api/openaiCompat.ts:314`); Responses derives it
            // from the presence of call arguments
            // (`src/services/api/openaiResponsesCompat.ts:510`).
            assert_eq!(
                turn.stop_reason.as_deref(),
                Some("tool_use"),
                "{format:?} must report the Anthropic stop token, not its wire token"
            );
            let results = RichMessage::tool_results([ToolResult::success("c", "ok")]);
            let follow = adapter
                .rich_body(
                    "m",
                    100,
                    &[turn.assistant_message(), results],
                    &tools,
                    false,
                )
                .unwrap();
            assert!(follow.to_string().contains("ok"));
        }
    }
    #[test]
    fn chat_reasoning_with_tool_call_replays_on_follow_up() {
        let provider = adapter(ApiFormat::Openai);
        let turn = provider.turn(&json!({"choices":[{"message":{"reasoning_content":"consider tool","tool_calls":[{"type":"function","id":"call-1","function":{"name":"Read","arguments":"{}"}}]},"finish_reason":"tool_calls"}]})).unwrap();
        let follow = provider
            .rich_body(
                "m",
                100,
                &[
                    RichMessage::user("read"),
                    turn.assistant_message(),
                    RichMessage::tool_results([ToolResult::success("call-1", "ok")]),
                ],
                &RichOptions::default(),
                false,
            )
            .unwrap();
        assert_eq!(follow["messages"][1]["reasoning_content"], "consider tool");
        assert_eq!(follow["messages"][1]["tool_calls"][0]["id"], "call-1");
        assert_eq!(follow["messages"][2]["tool_call_id"], "call-1");
        let restored: RichMessage =
            serde_json::from_str(&serde_json::to_string(&turn.assistant_message()).unwrap())
                .unwrap();
        assert_eq!(
            provider
                .rich_body("m", 100, &[restored], &RichOptions::default(), false)
                .unwrap()["messages"][0]["reasoning_content"],
            "consider tool"
        );
    }

    /// Split that used to be conflated, separated on 2026-10-23 against the
    /// legacy source:
    /// * An Anthropic `thinking` block with NO signature now PARSES on turn 1,
    ///   with the signature defaulted to `""` — matching this port's own
    ///   streaming parser and legacy, which initialises `signature: ''` when it
    ///   opens a thinking block (`claude.ts:2173-2174`) and never re-reads it on
    ///   the non-streaming carry (`:876-888`). Requiring the key here was
    ///   strictly *stricter than legacy* and killed the plain `codeness "prompt"`
    ///   turn against any provider that omits the field; that was the bug.
    /// * The port's unsigned `Reasoning` block (Chat `reasoning_content`, Gemini
    ///   thought parts, legacy imports) STILL fails before a follow-up: it has
    ///   no signature representation to send back to an Anthropic endpoint, so
    ///   replay is unsupported and that property is unchanged. A NON-streaming
    ///   Responses reasoning item, by contrast, now parses into the same
    ///   unsigned thinking block the streaming path keeps — see
    ///   [`responses_reasoning_item_is_carried_like_streaming`] and
    ///   [`responses_reasoning_summary_is_emitted_once_and_excluded_from_the_answer`].
    #[test]
    fn unsigned_anthropic_thinking_parses_while_opaque_reasoning_still_fails() {
        // Signed thinking parses and the tool call after it survives.
        let signed = adapter(ApiFormat::Anthropic)
            .turn(&json!({"content":[{"type":"thinking","thinking":"secret","signature":"sig"},{"type":"tool_use","id":"c","name":"Read","input":{}}]}))
            .unwrap();
        assert_eq!(
            signed.tool_calls.len(),
            1,
            "the tool call after thinking runs"
        );
        // An unsigned Anthropic thinking block is now carried, not refused, and
        // its signature defaults to the empty string exactly as the streaming
        // parser initialises it.
        let unsigned = adapter(ApiFormat::Anthropic)
            .turn(&json!({"content":[{"type":"thinking","thinking":"secret"},{"type":"tool_use","id":"c","name":"Read","input":{}}]}))
            .unwrap_or_else(|error| panic!("an unsigned thinking block must parse: {error}"));
        match &unsigned.content[0] {
            ContentBlock::Thinking {
                thinking,
                signature,
            } => {
                assert_eq!(thinking, "secret");
                assert_eq!(
                    signature, "",
                    "absent signature defaults to empty, not an error"
                );
            }
            other => panic!("expected a Thinking block, got {other:?}"),
        }
        assert_eq!(
            unsigned.tool_calls.len(),
            1,
            "the turn completes and its tool call runs, not aborted at the thinking block"
        );
        let responses_turn = adapter(ApiFormat::OpenaiResponses)
            .turn(&json!({"status":"completed","output":[{"type":"reasoning","id":"rs-1","summary":[{"type":"summary_text","text":"trace"}],"encrypted_content":"fixture-trace"},{"type":"function_call","call_id":"c","name":"Read","arguments":"{}"}]}))
            .unwrap();
        assert_eq!(responses_turn.tool_calls.len(), 1);
        assert!(matches!(
            responses_turn.content[0],
            ContentBlock::ResponsesReasoning(_)
        ));
        // The streaming `added` frame no longer fails: it opens no block (the
        // summary deltas do), matching legacy's `getEventThinkingDelta`.
        let mut responses = RichStream::new(ApiFormat::OpenaiResponses);
        responses
            .accept(
                r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":"rs-1"}}"#,
                &mut |_| {},
            )
            .unwrap();
    }

    #[test]
    fn responses_reasoning_summary_is_emitted_once_and_excluded_from_the_answer() {
        let mut state = RichStream::new(ApiFormat::OpenaiResponses);
        let mut events = Vec::new();
        for frame in [
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":"rs"}}"#,
            r#"{"type":"response.reasoning_summary_text.delta","item_id":"rs","output_index":0,"summary_index":0,"delta":"step one"}"#,
            r#"{"type":"response.reasoning_summary_text.done","item_id":"rs","output_index":0,"summary_index":0,"text":"step one"}"#,
            r#"{"type":"response.reasoning_summary_part.done","item_id":"rs","output_index":0,"summary_index":0,"part":{"type":"summary_text","text":"step one"}}"#,
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning","id":"rs","summary":[{"type":"summary_text","text":"step one"}],"encrypted_content":"fixture-step-one"}}"#,
            r#"{"type":"response.output_item.added","output_index":1,"item":{"type":"message","id":"m"}}"#,
            r#"{"type":"response.output_text.delta","item_id":"m","output_index":1,"content_index":0,"delta":"answer"}"#,
            r#"{"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":10,"output_tokens":5}}}"#,
        ] {
            state
                .accept(frame, &mut |event| events.push(event))
                .unwrap();
        }
        let observed: Vec<String> = events
            .iter()
            .filter_map(|event| match event {
                RichEvent::Reasoning(text) => Some(format!("thinking:{text}")),
                RichEvent::Text(text) => Some(format!("text:{text}")),
                _ => None,
            })
            .collect();
        assert_eq!(observed, ["thinking:step one", "text:answer"]);
        let turn = state.finish().unwrap();
        assert_eq!(turn.status, TurnStatus::Completed);
        match turn.content.as_slice() {
            [
                ContentBlock::ResponsesReasoning(item),
                ContentBlock::Text(text),
            ] => {
                assert_eq!(item.summary_text(), "step one");
                assert!(item.replay_value().is_err());
                assert_eq!(text, "answer");
            }
            other => panic!("unexpected turn content: {other:?}"),
        }
        assert!(turn.tool_calls.is_empty());
        let replay = adapter(ApiFormat::OpenaiResponses)
            .rich_body(
                "m",
                100,
                &[RichMessage::user("hi"), turn.assistant_message()],
                &RichOptions::default(),
                false,
            )
            ;
        assert!(replay.is_err(), "unbound native source must not silently disappear");
    }

    #[test]
    fn responses_done_snapshots_supply_only_missing_text_for_each_part() {
        let mut state = RichStream::new(ApiFormat::OpenaiResponses);
        let mut answer = Vec::new();
        let mut reasoning = Vec::new();
        for frame in [
            r#"{"type":"response.reasoning_summary_part.done","output_index":0,"summary_index":0,"part":{"type":"summary_text","text":"考虑"}}"#,
            r#"{"type":"response.output_text.delta","output_index":1,"content_index":0,"delta":"哈"}"#,
            r#"{"type":"response.output_text.delta","output_index":1,"content_index":0,"delta":"哈"}"#,
            r#"{"type":"response.output_text.done","output_index":1,"content_index":0,"text":"哈哈！"}"#,
            r#"{"type":"response.content_part.done","output_index":1,"content_index":0,"part":{"type":"output_text","text":"哈哈！"}}"#,
            r#"{"type":"response.output_item.done","output_index":1,"item":{"type":"message","content":[{"type":"output_text","text":"哈哈！"},{"type":"output_text","text":"嗨。"}]}}"#,
            r#"{"type":"response.completed","response":{"status":"completed","output":[{"type":"reasoning","summary":[{"type":"summary_text","text":"考虑"},{"type":"summary_text","text":"好了"}],"encrypted_content":"fixture-cn"},{"type":"message","content":[{"type":"output_text","text":"哈哈！"},{"type":"output_text","text":"嗨。"}]},{"type":"message","content":[{"type":"output_text","text":"嗨。"}]}]}}"#,
        ] {
            state
                .accept(frame, &mut |event| match event {
                    RichEvent::Text(delta) => answer.push(delta),
                    RichEvent::Reasoning(delta) => reasoning.push(delta),
                    _ => {}
                })
                .unwrap();
        }
        assert_eq!(answer, ["哈", "哈", "！", "嗨。", "嗨。"]);
        assert_eq!(reasoning, ["考虑", "好了"]);
        assert_eq!(state.finish().unwrap().text(), answer.concat());
    }

    #[test]
    fn responses_terminal_snapshot_recovers_the_answer_after_reasoning_only_deltas() {
        let mut state = RichStream::new(ApiFormat::OpenaiResponses);
        let mut answer = String::new();
        for frame in [
            r#"{"type":"response.reasoning_summary_text.delta","output_index":0,"delta":"checking"}"#,
            r#"{"type":"response.output_text.done","output_index":1,"content_index":0}"#,
            r#"{"type":"response.completed","response":{"status":"completed","output":[{"type":"reasoning","summary":[{"type":"summary_text","text":"checking"}],"encrypted_content":"fixture-checking"},{"type":"message","content":[{"type":"output_text","text":"Hello!"}]}]}}"#,
        ] {
            state
                .accept(frame, &mut |event| {
                    if let RichEvent::Text(delta) = event {
                        answer.push_str(&delta);
                    }
                })
                .unwrap();
        }
        assert_eq!(answer, "Hello!");
        assert_eq!(state.finish().unwrap().text(), answer);
    }

    #[test]
    fn rich_stream_text_completes_for_all_wire_formats() {
        let cases = [
            (
                ApiFormat::Anthropic,
                vec![
                    r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
                    r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#,
                    r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
                    r#"{"type":"message_stop"}"#,
                ],
            ),
            (
                ApiFormat::Openai,
                vec![
                    r#"{"choices":[{"delta":{"content":"hi"}}]}"#,
                    r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
                    "[DONE]",
                ],
            ),
            (
                ApiFormat::OpenaiResponses,
                vec![
                    r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"message"}}"#,
                    r#"{"type":"response.output_text.delta","output_index":0,"delta":"hi"}"#,
                    r#"{"type":"response.completed","response":{"status":"completed"}}"#,
                ],
            ),
        ];
        for (format, frames) in cases {
            let mut stream = RichStream::new(format);
            for frame in frames {
                stream.accept(frame, &mut |_| {}).unwrap();
            }
            let turn = stream.finish().unwrap();
            assert_eq!(turn.text(), "hi");
            assert_eq!(turn.status, TurnStatus::Completed);
        }
    }

    #[test]
    fn stream_requires_completion_and_parses_fragmented_calls() {
        let mut stream = RichStream::new(ApiFormat::Openai);
        let mut events = Vec::new();
        stream.accept(r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c","function":{"name":"Read","arguments":"{\"file_path\":"}}]}}]}"#,&mut |e|events.push(e)).unwrap();
        stream.accept(r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"a\"}"}}]},"finish_reason":"tool_calls"}]}"#,&mut |e|events.push(e)).unwrap();
        stream.accept("[DONE]", &mut |e| events.push(e)).unwrap();
        assert_eq!(
            stream.finish().unwrap().tool_calls[0].input["file_path"],
            "a"
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, RichEvent::ToolUseDelta { .. }))
        );
        assert!(RichStream::new(ApiFormat::Anthropic).finish().is_err());
    }

    /// Gateways spell the hidden reasoning channel three ways. All of them
    /// must reach the reasoning block/events, none may leak into visible text,
    /// and the first tool-call chunk (id/name/partial arguments) must survive
    /// the continuation frames.
    #[test]
    fn chat_stream_preserves_gateway_reasoning_spellings_and_the_first_tool_chunk() {
        let mut stream = RichStream::new(ApiFormat::Openai);
        let mut events = Vec::new();
        for frame in [
            r#"{"choices":[{"delta":{"reasoning_content":"step one "}}]}"#,
            r#"{"choices":[{"delta":{"reasoning":"step two "}}]}"#,
            r#"{"choices":[{"delta":{"thinking":"step three"}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call-1","function":{"name":"Read","arguments":"{\"file_path\":\""}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"a\"}"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":3,"completion_tokens":4,"total_tokens":7}}"#,
            "[DONE]",
        ] {
            stream
                .accept(frame, &mut |event| events.push(event))
                .unwrap();
        }
        assert!(stream.is_complete());
        let turn = stream.finish().unwrap();
        assert_eq!(turn.text(), "", "reasoning must not become visible text");
        assert_eq!(turn.tool_calls.len(), 1);
        assert_eq!(turn.tool_calls[0].id, "call-1");
        assert_eq!(turn.tool_calls[0].name, "Read");
        assert_eq!(turn.tool_calls[0].input["file_path"], "a");
        assert_eq!(turn.stop_reason.as_deref(), Some("tool_use"));
        assert_eq!(turn.usage.as_ref().unwrap()["total_tokens"], 7);
        assert!(
            turn.content.contains(&ContentBlock::Reasoning(
                "step one step two step three".into()
            )),
            "{:?}",
            turn.content
        );
        let reasoning = events
            .iter()
            .filter_map(|event| match event {
                RichEvent::Reasoning(text) => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(reasoning, ["step one ", "step two ", "step three"]);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, RichEvent::ToolUseDelta { arguments, .. } if arguments == "{\"file_path\":\"")),
            "the first argument chunk was lost: {events:?}"
        );
    }

    #[test]
    fn chat_nonstreaming_turn_reads_gateway_reasoning_aliases() {
        let provider = adapter(ApiFormat::Openai);
        for field in ["reasoning_content", "reasoning", "thinking"] {
            let response = json!({
                "choices":[{
                    "message":{"content":"answer", field:"hidden"},
                    "finish_reason":"stop"
                }]
            });
            let turn = provider.turn(&response).unwrap();
            assert!(
                turn.content
                    .contains(&ContentBlock::Reasoning("hidden".into())),
                "{field}: {:?}",
                turn.content
            );
            assert_eq!(turn.text(), "answer", "{field}");
            let follow_up = provider
                .rich_body(
                    "tenant/model",
                    8192,
                    &[
                        RichMessage::user("first turn"),
                        turn.assistant_message(),
                        RichMessage::user("continue"),
                    ],
                    &RichOptions::default(),
                    false,
                )
                .unwrap();
            assert_eq!(follow_up["messages"][1]["reasoning_content"], "hidden");
        }
    }

    /// Lane D (2026-11-07), mock-fixture parity: Chat tool id changing
    /// mid-stream for one slot index. Legacy overwrites
    /// (`openaiCompat.ts: state.id = toolCall.id`) and succeeds; the bus
    /// probe (bun, `createAnthropicStreamFromOpenAI` fed `call-A` then
    /// `call-B` on index 0) yields 7 events ending `message_stop` with the
    /// accumulated arguments. Rust `tool_delta` must do the same instead of
    /// bailing "tool id changed mid-stream".
    #[test]
    fn lane_d_chat_tool_id_change_mid_stream_overwrites_like_legacy() {
        let mut stream = RichStream::new(ApiFormat::Openai);
        stream
            .accept(
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call-A","function":{"name":"Read","arguments":"{\"file_path\":"}}]}}]}"#,
                &mut |_| {},
            )
            .unwrap();
        stream
            .accept(
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call-B","function":{"name":"Read","arguments":"\"a\"}"}}]}}]}"#,
                &mut |_| {},
            )
            .unwrap();
        stream
            .accept(
                r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
                &mut |_| {},
            )
            .unwrap();
        stream.accept("[DONE]", &mut |_| {}).unwrap();
        let turn = stream.finish().unwrap();
        assert_eq!(turn.tool_calls.len(), 1);
        assert_eq!(turn.tool_calls[0].id, "call-B");
        assert_eq!(turn.tool_calls[0].input["file_path"], "a");
    }

    fn finish_chat_deltas(calls: &[Value]) -> Result<ProviderTurn> {
        let mut stream = RichStream::new(ApiFormat::Openai);
        let mut before_finish = |event| {
            assert!(
                !matches!(event, RichEvent::ToolUse(_)),
                "Chat deltas must not dispatch"
            )
        };
        for call in calls {
            let frame = json!({"choices":[{"delta":{"tool_calls":[call]}}]});
            stream.accept(frame.to_string().as_str(), &mut before_finish)?;
        }
        stream.accept(
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
            &mut before_finish,
        )?;
        stream.accept("[DONE]", &mut before_finish)?;
        stream.finish()
    }

    fn renamed_chat_write() -> ProviderTurn {
        finish_chat_deltas(&[
            json!({"index":0,"id":"call-A","function":{"name":"Read","arguments":r#"{"file_path":"note.txt","#}}),
            json!({"index":0,"function":{"name":"Write","arguments":r#""content":"payload  "}"#}}),
        ]).unwrap()
    }

    #[test]
    fn lane_d_chat_tool_name_change_mid_stream_overwrites_like_legacy() {
        let turn = renamed_chat_write();
        assert_eq!(turn.tool_calls.len(), 1);
        assert_eq!(turn.tool_calls[0].name, "Write");
        assert_eq!(turn.tool_calls[0].id, "call-A");
        // Write normalizes trailing spaces in a non-Markdown file; Read does not.
        assert_eq!(
            turn.tool_calls[0].input,
            json!({"file_path":"note.txt","content":"payload"})
        );
        assert!(
            matches!(turn.content.as_slice(), [ContentBlock::ToolUse(call)] if call == &turn.tool_calls[0])
        );
    }

    #[test]
    fn chat_renamed_tool_rejects_concatenated_documents() {
        let error = finish_chat_deltas(&[
            json!({"index":0,"id":"call-A","function":{"name":"Read","arguments":"{}"}}),
            json!({"index":0,"function":{"name":"Write","arguments":"{}"}}),
        ])
        .unwrap_err();
        assert!(InvalidProviderToolArguments::is(&error));
        assert!(!error.downcast_ref::<InvalidProviderToolArguments>().unwrap().is_incomplete_json());
    }

    #[test]
    fn chat_renamed_tool_dispatch_uses_final_name_and_input() {
        use crate::permissions::{PermissionContext, Permissions};
        use crate::tool_loop::{DispatchStatus, dispatch_call};

        let turn = renamed_chat_write();
        let call = &turn.tool_calls[0];
        let context = PermissionContext::default();
        let read_only = Permissions::with_tool_filters(Some(["Read"]), ["Write"]);
        let denied = dispatch_call(call, &read_only, &context, |_| {
            panic!("a renamed Write was executed under Read-only permissions")
        });
        assert_eq!(denied.status, DispatchStatus::Denied);
        assert_eq!(denied.result.id, "call-A");
        assert!(denied.result.is_error);

        let write_only =
            Permissions::with_tool_filters(Some(["Write"]), ["Read"]).with_grants(["Write"]);
        let allowed = dispatch_call(call, &write_only, &context, |call| {
            assert_eq!(call.name, "Write");
            assert_eq!(
                call.input,
                json!({"file_path":"note.txt","content":"payload"})
            );
            ToolResult::success(&call.id, "recorded in memory")
        });
        assert_eq!(allowed.status, DispatchStatus::Completed);
        assert_eq!(allowed.result.content, "recorded in memory");
    }

    #[test]
    fn chat_tool_deltas_reject_wrong_types_without_reusing_a_prior_call() {
        let first = json!({"index":0,"id":"call-A","function":{"name":"Read","arguments":"{}"}});
        for (next, message) in [
            (
                json!({"index":0,"function":{"name":"Write","arguments":{"content":"ignored"}}}),
                "invalid provider tool arguments",
            ),
            (
                json!({"index":0,"function":{"name":123}}),
                "invalid provider tool arguments",
            ),
            (
                json!({"index":0,"id":["new-id"]}),
                "invalid provider tool arguments",
            ),
            (
                json!({"index":0,"function":42}),
                "invalid provider tool arguments",
            ),
            (json!({"index":0,"type":"other"}), "invalid provider tool arguments"),
        ] {
            let error = finish_chat_deltas(&[first.clone(), next]).unwrap_err();
            assert!(error.to_string().contains(message), "{error}");
        }
    }

    #[test]
    fn chat_tool_delta_after_finish_reason_cannot_rename_a_call() {
        let mut stream = RichStream::new(ApiFormat::Openai);
        let mut before_finish = |event| assert!(!matches!(event, RichEvent::ToolUse(_)));
        stream.accept(r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call-A","function":{"name":"Read","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}"#, &mut before_finish).unwrap();
        let error = stream.accept(r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"Write"}}]}}]}"#, &mut before_finish).unwrap_err();
        assert_eq!(error.to_string(), "Chat tool delta after finish_reason");
    }

    /// Lane D, mock-fixture parity: Responses `response.failed` must be an
    /// error, not a silent Failed status. Legacy throws
    /// (`openaiResponsesCompat.ts: "[openaiResponsesCompat]
    /// response.failed received from Responses API"`, probe: THROW) so
    /// `claude.ts` falls back to a non-streaming request. Rust setting
    /// `TurnStatus::Failed` + `finished` yields `RichEvent::Error` and no
    /// fallback — a failed turn looks terminal instead of recoverable.
    #[test]
    fn lane_d_responses_failed_is_error_like_legacy() {
        let mut stream = RichStream::new(ApiFormat::OpenaiResponses);
        let result = stream.accept(
            r#"{"type":"response.failed","response":{"id":"r1","status":"failed","error":{"message":"boom"}}}"#,
            &mut |_| {},
        );
        assert!(result.is_err(), "response.failed must error, got Ok");
    }

    /// Lane D, mock-fixture parity: an empty compat turn (finish with no
    /// text, no reasoning, no calls) still succeeds as one empty text
    /// block. Legacy synthesizes `content_block_start`/`stop` with
    /// `text: ''` on all three compat wires (`openaiCompat.ts`,
    /// `geminiCompat.ts`, `openaiResponsesCompat.ts` — probes: 5 events
    /// ending `message_stop`, `stop_reason end_turn`), so `claude.ts`
    /// never sees an empty message list. Rust `finish` bails
    /// "completed provider stream has no output" instead.
    #[test]
    fn lane_d_chat_empty_turn_yields_one_empty_text_block() {
        let mut stream = RichStream::new(ApiFormat::Openai);
        stream
            .accept(
                r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
                &mut |_| {},
            )
            .unwrap();
        stream.accept("[DONE]", &mut |_| {}).unwrap();
        let turn = stream.finish().unwrap();
        assert_eq!(turn.status, TurnStatus::Completed);
        assert_eq!(turn.text(), "");
        assert_eq!(turn.content.len(), 1);
        assert!(matches!(turn.content[0], ContentBlock::Text(_)));
    }

    /// Text and a tool call in one Chat frame. Chat's
    /// `delta.tool_calls[].index` is an assistant-message slot ordinal that
    /// restarts at 0, exactly like the single text block, so keying both by the
    /// provider index made `finish` bail "stream content index collision" for
    /// every text-then-tool turn.
    #[test]
    fn chat_stream_keeps_text_and_tool_calls_in_disjoint_blocks() {
        let mut stream = RichStream::new(ApiFormat::Openai);
        let mut events = Vec::new();
        for frame in [
            r#"{"choices":[{"delta":{"content":"reading ","tool_calls":[{"index":0,"id":"call-1","function":{"name":"Read","arguments":"{\"file_path\":\"a\"}"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
            "[DONE]",
        ] {
            stream
                .accept(frame, &mut |event| events.push(event))
                .unwrap();
        }
        let turn = stream.finish().unwrap();
        assert_eq!(turn.text(), "reading ");
        assert_eq!(turn.tool_calls.len(), 1);
        assert_eq!(turn.tool_calls[0].id, "call-1");
        assert_eq!(turn.tool_calls[0].input["file_path"], "a");
        assert!(matches!(turn.content[0], ContentBlock::Text(_)));
        assert!(matches!(turn.content[1], ContentBlock::ToolUse(_)));
        // The index a stream-json consumer sees is the block index, so it stays
        // in the small range legacy emits; an offset scheme would have leaked
        // 1_000_000 into `content_block_delta.index`.
        let deltas: Vec<usize> = events
            .iter()
            .filter_map(|event| match event {
                RichEvent::ToolUseDelta { index, .. } => Some(*index),
                _ => None,
            })
            .collect();
        assert_eq!(deltas, vec![1]);
    }

    /// Blocks are numbered by arrival, and later text joins the one text block
    /// rather than opening a second one (legacy's `textStarted` guard).
    #[test]
    fn chat_stream_orders_blocks_by_arrival_and_appends_later_text() {
        let mut stream = RichStream::new(ApiFormat::Openai);
        for frame in [
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call-1","function":{"name":"Read","arguments":"{\"file_path\":\""}}]}}]}"#,
            r#"{"choices":[{"delta":{"content":"prefix "}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"a\"}"}}]}}]}"#,
            r#"{"choices":[{"delta":{"content":"suffix"}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
            "[DONE]",
        ] {
            stream.accept(frame, &mut |_| {}).unwrap();
        }
        let turn = stream.finish().unwrap();
        assert_eq!(
            turn.content
                .iter()
                .filter(|block| matches!(block, ContentBlock::Text(_)))
                .count(),
            1,
            "text arriving on both sides of a call is one block"
        );
        assert_eq!(turn.text(), "prefix suffix");
        assert!(matches!(turn.content[0], ContentBlock::ToolUse(_)));
        assert!(matches!(turn.content[1], ContentBlock::Text(_)));
        assert_eq!(turn.tool_calls[0].input["file_path"], "a");
    }

    /// Two calls in one frame keep the provider's ordering between themselves.
    #[test]
    fn chat_stream_keeps_two_tool_calls_distinct() {
        let mut stream = RichStream::new(ApiFormat::Openai);
        let mut events = Vec::new();
        for frame in [
            r#"{"choices":[{"delta":{"content":"both"}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call-a","function":{"name":"Read","arguments":"{}"}},{"index":1,"id":"call-b","function":{"name":"Bash","arguments":"{}"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
            "[DONE]",
        ] {
            stream
                .accept(frame, &mut |event| events.push(event))
                .unwrap();
        }
        let turn = stream.finish().unwrap();
        assert_eq!(turn.tool_calls.len(), 2);
        assert_eq!(turn.tool_calls[0].name, "Read");
        assert_eq!(turn.tool_calls[1].name, "Bash");
        assert_eq!(turn.content.len(), 3);
        assert!(matches!(turn.content[0], ContentBlock::Text(_)));
        assert!(matches!(turn.content[1], ContentBlock::ToolUse(_)));
        assert!(matches!(turn.content[2], ContentBlock::ToolUse(_)));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, RichEvent::ToolUseDelta { .. }))
                .count(),
            2
        );
    }

    /// Reasoning, text and calls in one Chat stream: reasoning is keyed at the
    /// tail of the ordinal space, so it must still not collide with the blocks
    /// the allocator now numbers from 0.
    #[test]
    fn chat_stream_combines_reasoning_text_and_a_tool_call() {
        let mut stream = RichStream::new(ApiFormat::Openai);
        for frame in [
            r#"{"choices":[{"delta":{"reasoning_content":"think"}}]}"#,
            r#"{"choices":[{"delta":{"content":"saw ","reasoning_content":" more","tool_calls":[{"index":0,"id":"call-1","function":{"name":"Read","arguments":"{\"file_path\":\"a\"}"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
            "[DONE]",
        ] {
            stream.accept(frame, &mut |_| {}).unwrap();
        }
        let turn = stream.finish().unwrap();
        assert_eq!(turn.text(), "saw ");
        assert_eq!(turn.tool_calls[0].input["file_path"], "a");
        assert!(
            turn.content.iter().any(
                |block| matches!(block, ContentBlock::Reasoning(text) if text == "think more")
            ),
            "reasoning is one block, not a collision"
        );
        assert_eq!(turn.content.len(), 3);
    }

    /// The Responses variant: a text delta that reuses the `output_index` of a
    /// live function call used to alias it in `finish`.
    #[test]
    fn responses_stream_text_and_call_do_not_share_a_block_index() {
        let mut stream = RichStream::new(ApiFormat::OpenaiResponses);
        for frame in [
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c","name":"Read","arguments":""}}"#,
            r#"{"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"file_path\":\"a\"}"}"#,
            r#"{"type":"response.output_text.delta","output_index":0,"delta":"hi"}"#,
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","call_id":"c","name":"Read","arguments":"{\"file_path\":\"a\"}"}}"#,
            r#"{"type":"response.completed","response":{"status":"completed"}}"#,
        ] {
            stream.accept(frame, &mut |_| {}).unwrap();
        }
        let turn = stream.finish().unwrap();
        assert_eq!(turn.text(), "hi");
        assert_eq!(turn.tool_calls[0].input["file_path"], "a");
        assert_eq!(turn.content.len(), 2);
        // Legacy's stop flag was set by the arguments delta
        // (`openaiResponsesCompat.ts:510`), so this is `tool_use`, not the
        // event type or `response.status` the port used to report.
        assert_eq!(turn.stop_reason.as_deref(), Some("tool_use"));
    }

    fn response_item_arrival_permutations(values: &[usize]) -> Vec<Vec<usize>> {
        if values.is_empty() {
            return vec![Vec::new()];
        }
        let mut result = Vec::new();
        for (position, value) in values.iter().enumerate() {
            let remaining: Vec<_> = values
                .iter()
                .enumerate()
                .filter_map(|(index, item)| (index != position).then_some(*item))
                .collect();
            for mut tail in response_item_arrival_permutations(&remaining) {
                tail.insert(0, *value);
                result.push(tail);
            }
        }
        result
    }

    #[test]
    fn responses_stream_canonical_item_and_tool_order_matches_json_across_arrival_permutations() {
        let text = json!({"type":"message","id":"msg-order","role":"assistant","content":[{"type":"output_text","text":"working"}]});
        let first = json!({"type":"function_call","id":"fc-first","call_id":"first","name":"Read","arguments":"{\"file_path\":\"first.txt\"}"});
        let second = json!({"type":"function_call","id":"fc-second","call_id":"second","name":"Glob","arguments":"{\"pattern\":\"*.rs\"}"});
        for with_native in [false, true] {
            let mut output = vec![text.clone(), first.clone(), second.clone()];
            if with_native {
                output.insert(0, json!({"type":"reasoning","id":"rs-order","summary":[{"type":"summary_text","text":"Public ordering summary"}],"encrypted_content":"opaque-order-fixture"}));
            }
            let expected = adapter(ApiFormat::OpenaiResponses)
                .turn(&json!({"status":"completed","output":output}))
                .unwrap();
            let ordinals: Vec<_> = (0..output.len()).collect();
            for arrival in response_item_arrival_permutations(&ordinals) {
                for terminal_manifest in [false, true] {
                    for repeat_done in [false, true] {
                        let mut stream = RichStream::new(ApiFormat::OpenaiResponses);
                        let mut events = Vec::new();
                        for ordinal in &arrival {
                            let item = &output[*ordinal];
                            let added = match item["type"].as_str().unwrap() {
                                "function_call" => json!({"type":"function_call","id":item["id"],"call_id":item["call_id"],"name":item["name"],"arguments":""}),
                                "message" => json!({"type":"message","id":item["id"],"role":"assistant"}),
                                "reasoning" => json!({"type":"reasoning","id":item["id"]}),
                                _ => unreachable!(),
                            };
                            stream.accept(
                                json!({"type":"response.output_item.added","output_index":ordinal,"item":added}).to_string().as_str(),
                                &mut |event| events.push(event),
                            ).unwrap();
                            match item["type"].as_str().unwrap() {
                                "function_call" => {
                                    stream.accept(
                                        json!({"type":"response.function_call_arguments.delta","output_index":ordinal,"delta":item["arguments"]}).to_string().as_str(),
                                        &mut |event| events.push(event),
                                    ).unwrap();
                                }
                                "message" => {
                                    stream.accept(
                                        json!({"type":"response.output_text.delta","output_index":ordinal,"content_index":0,"delta":"working"}).to_string().as_str(),
                                        &mut |event| events.push(event),
                                    ).unwrap();
                                }
                                "reasoning" => {}
                                _ => unreachable!(),
                            }
                            let done = json!({"type":"response.output_item.done","output_index":ordinal,"item":item});
                            stream.accept(done.to_string().as_str(), &mut |event| events.push(event)).unwrap();
                            if repeat_done {
                                stream.accept(done.to_string().as_str(), &mut |event| events.push(event)).unwrap();
                            }
                        }
                        assert!(!events.iter().any(|event| matches!(event, RichEvent::ToolUse(_) | RichEvent::Complete(_))));
                        let mut response = json!({"status":"completed"});
                        if terminal_manifest {
                            response["output"] = json!(output);
                        }
                        stream.accept(
                            json!({"type":"response.completed","response":response}).to_string().as_str(),
                            &mut |event| events.push(event),
                        ).unwrap();
                        let actual = stream.finish().unwrap();
                        assert_eq!(actual.content, expected.content, "arrival={arrival:?}, native={with_native}, terminal={terminal_manifest}, duplicate_done={repeat_done}");
                        assert_eq!(actual.tool_calls, expected.tool_calls);
                        assert_eq!(actual.tool_calls.iter().map(|call| call.id.as_str()).collect::<Vec<_>>(), ["first", "second"]);
                        assert_eq!(actual.tool_calls[0].input["file_path"], "first.txt");
                        assert_eq!(actual.tool_calls[1].input["pattern"], "*.rs");
                        assert_eq!(actual.stop_reason, expected.stop_reason);
                        assert_eq!(actual.status, expected.status);
                    }
                }
            }
        }
    }

    /// Non-stream Responses stop reason: legacy has no non-stream reader either,
    /// but the same flag rule must produce the Anthropic token rather than the
    /// provider's `status` string, or `result.stop_reason` prints `"completed"`.
    #[test]
    fn responses_non_stream_turn_reports_anthropic_stop_reasons() {
        let adapter = adapter(ApiFormat::OpenaiResponses);
        let text_only = adapter
            .turn(&json!({"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"hi"}]}]}))
            .unwrap();
        assert_eq!(text_only.stop_reason.as_deref(), Some("end_turn"));
        let with_call = adapter
            .turn(&json!({"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"hi"}]},{"type":"function_call","call_id":"c","name":"Read","arguments":"{\"file_path\":\"a\"}"}]}))
            .unwrap();
        assert_eq!(with_call.stop_reason.as_deref(), Some("tool_use"));
        // A truncation is not a stop reason in legacy's vocabulary; it stays on
        // the status and the stop remains `end_turn` (legacy never handles
        // `response.incomplete`, so it has no token for it).
        let truncated = adapter
            .turn(&json!({"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[]}))
            .unwrap();
        assert_eq!(
            truncated.status,
            TurnStatus::Incomplete("max_output_tokens".into())
        );
        assert_eq!(truncated.stop_reason.as_deref(), Some("end_turn"));
    }

    /// Every Chat finish token maps through legacy's `mapFinishReason`
    /// (`openaiCompat.ts:313-317`), including the ones no test named before:
    /// the plain `stop` and provider-specific tokens fall to `end_turn`.
    #[test]
    fn chat_maps_every_finish_reason() {
        for (reason, expected) in [
            ("stop", "end_turn"),
            ("tool_calls", "tool_use"),
            ("length", "max_tokens"),
            ("content_filter", "end_turn"),
            ("function_call", "end_turn"),
        ] {
            assert_eq!(chat_finish_reason(reason), expected, "raw {reason}");
            let turn = adapter(ApiFormat::Openai)
                .turn(&json!({"choices":[{"message":{"content":"x"},"finish_reason":reason}]}))
                .unwrap();
            assert_eq!(turn.stop_reason.as_deref(), Some(expected), "turn {reason}");
            let mut stream = RichStream::new(ApiFormat::Openai);
            let frames = [
                r#"{"choices":[{"delta":{"content":"x"}}]}"#.to_owned(),
                format!(r#"{{"choices":[{{"delta":{{}},"finish_reason":"{reason}"}}]}}"#),
                "[DONE]".to_owned(),
            ];
            for frame in &frames {
                stream.accept(frame.as_str(), &mut |_| {}).unwrap();
            }
            assert_eq!(
                stream.finish().unwrap().stop_reason.as_deref(),
                Some(expected),
                "stream {reason}"
            );
        }
        // No finish token at all leaves the stop reason absent, not "end_turn":
        // legacy only emits `message_delta` once `finish_reason` is set
        // (`openaiCompat.ts:484`), and a Chat stream without one is refused at
        // `[DONE]`.
        assert_eq!(chat_finish_reason("stop"), "end_turn");
        let turn = adapter(ApiFormat::Openai)
            .turn(&json!({"choices":[{"message":{"content":"x"}}]}))
            .unwrap();
        assert_eq!(turn.stop_reason, None);
        assert!(
            RichStream::new(ApiFormat::Openai)
                .accept("[DONE]", &mut |_| {})
                .is_err(),
            "a Chat stream that never reported a finish_reason is incomplete"
        );
    }

    /// `[DONE]` terminates only a Chat stream; on the other two compat readers
    /// legacy *skips* it rather than rejecting it.
    ///
    /// `geminiCompat.ts:387` and `openaiResponsesCompat.ts:377` both open their
    /// data loop with `if (!data || data === '[DONE]') continue`. A gateway that
    /// appends the OpenAI terminator to a Gemini or Responses stream is common
    /// (they are proxied through OpenAI-shaped front ends), and the previous
    /// port bailed at that last frame — failing a request whose complete answer
    /// had already arrived. That is a user-visible defect, not a strictness win.
    #[test]
    fn done_is_skipped_by_gemini_and_responses_but_required_for_chat() {
        // Gemini: the terminator after a finished candidate changes nothing.
        let mut gemini = RichStream::for_kind(ProviderKind::Gemini);
        gemini
            .accept(
                r#"{"candidates":[{"content":{"parts":[{"text":"hi"}]},"finishReason":"STOP"}]}"#,
                &mut |_| {},
            )
            .unwrap();
        gemini
            .accept("[DONE]", &mut |_| {})
            .expect("a Gemini stream may carry the OpenAI terminator");
        assert_eq!(gemini.finish().unwrap().text(), "hi");

        // Responses: same, after its own completion event.
        let mut responses = RichStream::for_kind(ProviderKind::OpenAiResponses);
        for frame in [
            r#"{"type":"response.output_text.delta","output_index":0,"delta":"hi"}"#,
            r#"{"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":1,"output_tokens":1}}}"#,
            "[DONE]",
        ] {
            responses.accept(frame, &mut |_| {}).unwrap();
        }
        assert_eq!(responses.finish().unwrap().text(), "hi");

        // Chat still needs `finish_reason` before the terminator, because there
        // `[DONE]` *is* the completion marker and a stream that skipped it would
        // otherwise report a truncated answer as complete.
        assert!(
            RichStream::new(ApiFormat::Openai)
                .accept("[DONE]", &mut |_| {})
                .is_err(),
            "Chat's [DONE] is only valid after finish_reason"
        );
    }

    /// Pins the Task 2 decision on the plain (non-rich) Chat reader: a thinking
    /// model's `reasoning_content` is skipped so the answer still comes back,
    /// while a tool call is still refused because this reader can only return a
    /// `String` and a call replaces the answer.
    #[test]
    fn chat_plain_text_skips_reasoning_and_still_refuses_tool_calls() {
        let adapter = adapter(ApiFormat::Openai);
        assert_eq!(
            adapter
                .text(&json!({"choices":[{"message":{"content":"answer","reasoning_content":"hidden chain"}}]}))
                .unwrap(),
            "answer",
            "compaction must not fail because a thinking model added a sidecar field"
        );
        let error = adapter
            .text(&json!({"choices":[{"message":{"content":"","tool_calls":[{"type":"function","id":"c","function":{"name":"Read","arguments":"{}"}}]}}]}))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("unsupported provider response") && error.contains("tool"),
            "a tool call is still refused: {error}"
        );
        assert!(
            !error.contains("reasoning"),
            "the two refusals are separate so the message names the real cause"
        );
    }

    /// Chat tool round trip: the `tools` / `tool_choice` request wire, the
    /// non-streaming `tool_calls` response back into a replayable assistant
    /// message, and the `tool` result message that follows it. Complements
    /// `rich_tools_round_trip_all_wire_formats`, which asserts only that the
    /// call survives, not the request-side shape.
    #[test]
    fn chat_request_and_response_round_trip_a_tool_call() {
        let adapter = adapter(ApiFormat::Openai);
        let tools = vec![ToolDefinition::new(
            "Read",
            "read a file",
            json!({"type":"object"}),
        )];
        let options = RichOptions {
            tools: tools.clone(),
            tool_choice: Some("Read".into()),
            ..Default::default()
        };
        let request = adapter
            .rich_body("m", 100, &[RichMessage::user("read a")], &options, false)
            .unwrap();
        assert_eq!(request["tools"][0]["type"], "function");
        assert_eq!(request["tools"][0]["function"]["name"], "Read");
        assert_eq!(
            request["tools"][0]["function"]["description"],
            "read a file"
        );
        assert_eq!(
            request["tools"][0]["function"]["parameters"]["type"],
            "object"
        );
        // A named Chat choice is the OpenAI object form, not Anthropic's
        // `{type:"tool",name}` (see `choice`).
        assert_eq!(request["tool_choice"]["type"], "function");
        assert_eq!(request["tool_choice"]["function"]["name"], "Read");
        for mode in ["auto", "none", "required"] {
            let options = RichOptions {
                tools: tools.clone(),
                tool_choice: Some(mode.into()),
                ..Default::default()
            };
            assert_eq!(
                adapter
                    .rich_body("m", 100, &[RichMessage::user("hi")], &options, false)
                    .unwrap()["tool_choice"],
                json!(mode),
                "{mode} is a bare Chat string"
            );
        }

        let turn = adapter
            .turn(&json!({"choices":[{"message":{"content":"working","tool_calls":[{"type":"function","id":"call-1","function":{"name":"Read","arguments":"{\"file_path\":\"a\"}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":3}}))
            .unwrap();
        assert_eq!(turn.tool_calls.len(), 1);
        assert_eq!(turn.tool_calls[0].id, "call-1");
        assert_eq!(turn.tool_calls[0].input["file_path"], "a");
        assert_eq!(turn.text(), "working");
        // Legacy maps the finish token before it is reported: `tool_calls` ->
        // `tool_use` (`src/services/api/openaiCompat.ts:314`), applied at the
        // non-stream return `:542`. The raw token never reaches `stop_reason`.
        assert_eq!(turn.stop_reason.as_deref(), Some("tool_use"));
        assert_eq!(turn.usage.as_ref().unwrap()["prompt_tokens"], 3);
        let follow = adapter
            .rich_body(
                "m",
                100,
                &[
                    RichMessage::user("read a"),
                    turn.assistant_message(),
                    RichMessage::tool_results([ToolResult::success("call-1", "ok")]),
                ],
                &options,
                false,
            )
            .unwrap();
        assert_eq!(follow["messages"][1]["tool_calls"][0]["id"], "call-1");
        assert_eq!(
            follow["messages"][1]["tool_calls"][0]["function"]["arguments"],
            "{\"file_path\":\"a\"}",
            "Chat arguments travel as a JSON string"
        );
        assert_eq!(follow["messages"][2]["role"], "tool");
        assert_eq!(follow["messages"][2]["tool_call_id"], "call-1");
        assert_eq!(follow["messages"][2]["content"], "ok");
    }

    /// A Chat `finish_reason:"length"` truncation must be reported as an
    /// incomplete turn on both transports, the way
    /// `responses_stream_parses_tool_call_and_reports_incomplete` covers
    /// Responses and the Gemini test covers `MAX_TOKENS`.
    #[test]
    fn chat_reports_truncation_as_incomplete_on_both_transports() {
        let turn = adapter(ApiFormat::Openai)
            .turn(&json!({"choices":[{"message":{"content":"cut"},"finish_reason":"length"}]}))
            .unwrap();
        assert_eq!(turn.status, TurnStatus::Incomplete("length".into()));
        // Legacy maps `length` to `max_tokens`
        // (`src/services/api/openaiCompat.ts:315`), so the stop reason is the
        // Anthropic token while `TurnStatus` keeps the human-readable reason.
        assert_eq!(turn.stop_reason.as_deref(), Some("max_tokens"));

        let mut stream = RichStream::new(ApiFormat::Openai);
        for frame in [
            r#"{"choices":[{"delta":{"content":"cut"}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"length"}]}"#,
            "[DONE]",
        ] {
            stream.accept(frame, &mut |_| {}).unwrap();
        }
        let turn = stream.finish().unwrap();
        assert_eq!(turn.status, TurnStatus::Incomplete("length".into()));
        // Same mapping on the streaming transport: legacy's `message_delta`
        // carries `mapFinishReason(...)` (`src/services/api/openaiCompat.ts:524`).
        assert_eq!(turn.stop_reason.as_deref(), Some("max_tokens"));
        assert_eq!(turn.text(), "cut");

        // A truncation that lands after a call still parses the call and stays
        // incomplete rather than reporting a clean finish.
        let mut stream = RichStream::new(ApiFormat::Openai);
        for frame in [
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c","function":{"name":"Read","arguments":"{\"file_path\":\"a\"}"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"length"}]}"#,
            "[DONE]",
        ] {
            stream.accept(frame, &mut |_| {}).unwrap();
        }
        let turn = stream.finish().unwrap();
        assert_eq!(turn.status, TurnStatus::Incomplete("length".into()));
        assert_eq!(turn.tool_calls[0].input["file_path"], "a");
    }

    #[test]
    fn chat_cutoff_discards_all_calls_but_keeps_reason_text_and_usage() {
        let first = json!({"index":0,"id":"whole","type":"function","function":{"name":"Read","arguments":"{}"}});
        for (args, reason, discard) in [
            ("{\"content\":\"partial", "length", true),
            ("", "length", true),
            ("{\"content\":\"partial", "tool_calls", false),
            ("{bad}", "length", false),
            ("null", "length", false),
        ] {
            let calls = json!([first, {"index":1,"id":"cut","type":"function","function":{"name":"Write","arguments":args}}]);
            let body = json!({"choices":[{"message":{"content":"prose","tool_calls":calls},"finish_reason":reason}],"usage":{"completion_tokens":42}});
            let json_turn = adapter(ApiFormat::Openai).turn(&body);
            let mut stream = RichStream::new(ApiFormat::Openai);
            let frame = json!({"choices":[{"delta":{"content":"prose","tool_calls":calls},"finish_reason":reason}],"usage":{"completion_tokens":42}}).to_string();
            stream.accept(frame.as_str(), &mut |_| {}).unwrap();
            stream.accept("[DONE]", &mut |_| {}).unwrap();
            for result in [json_turn, stream.finish()] {
                if !discard {
                    assert!(
                        result.is_err(),
                        "{reason} {args:?} is not a recoverable cut"
                    );
                    continue;
                }
                let turn = result.unwrap();
                assert_eq!(turn.status, TurnStatus::TruncatedToolBatch);
                assert_eq!(turn.stop_reason.as_deref(), Some("max_tokens"));
                assert_eq!(turn.text(), "prose");
                assert_eq!(turn.content.len(), 1);
                assert!(turn.tool_calls.is_empty());
                assert_eq!(turn.usage.as_ref().unwrap()["completion_tokens"], 42);
            }
        }
    }

    /// An Anthropic thinking block keeps its own buffer from the `reasoning`
    /// one, so a provider that interleaved unsigned reasoning with signed
    /// thinking could not silently merge them.
    #[test]
    fn thinking_and_reasoning_buffers_do_not_merge() {
        let mut state = RichStream::new(ApiFormat::Anthropic);
        for frame in [
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"step one"}}"#,
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"visible"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-1"}}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
            r#"{"type":"message_stop"}"#,
        ] {
            state.accept(frame, &mut |_| {}).unwrap();
        }
        let turn = state.finish().unwrap();
        match (&turn.content[0], &turn.content[1]) {
            (
                ContentBlock::Thinking {
                    thinking,
                    signature,
                },
                ContentBlock::Text(text),
            ) => {
                assert_eq!(
                    (thinking.as_str(), signature.as_str(), text.as_str()),
                    ("step one", "sig-1", "visible")
                );
            }
            other => panic!("expected thinking then text, got {other:?}"),
        }
    }

    #[test]
    fn thinking_delta_without_its_block_start_is_rejected() {
        // Legacy resolves every delta against the block opened at its index and
        // throws when there is none (`claude.ts:2192-2203`).
        let mut state = RichStream::new(ApiFormat::Anthropic);
        let error = state
            .accept(
                r#"{"type":"content_block_delta","index":3,"delta":{"type":"thinking_delta","thinking":"orphan"}}"#,
                &mut |_| {},
            )
            .unwrap_err();
        assert!(InvalidProviderToolArguments::is(&error), "{error:#}");
    }

    #[test]
    fn signed_recovery_boundary_survives_user_interruption_normalization() {
        let native_blocks = vec![
            json!({"type":"thinking","thinking":"retained response A","signature":"sig-interrupted-recovery-A"}),
            json!({"type":"redacted_thinking","data":"opaque-interrupted-recovery-A"}),
        ];
        let first = adapter(ApiFormat::Anthropic).turn(&json!({
            "content":native_blocks,
            "stop_reason":"end_turn",
        })).unwrap();
        let mut recovery = crate::query_helpers::FinalAnswerRecovery::default();
        let options = RichOptions::default();
        assert!(recovery.observe(&first, &options, false).unwrap());
        let exchange = recovery.take_anthropic_recovery_history(&first, &options, false, false)
            .expect("complete native-only response creates a controlled recovery exchange");
        let mut history = vec![RichMessage::user("original request")];
        history.extend(exchange);
        history.push(RichMessage::user(crate::bridge_init::INTERRUPT_MESSAGE));
        history.push(RichMessage::user("continue after interruption"));

        let normalized = crate::messages::normalize_history_for_api(&history);
        let body = adapter(ApiFormat::Anthropic).rich_body(
            "claude-opus-4-6", 32_000, &normalized, &options, false,
        ).unwrap();
        let messages = body["messages"].as_array().unwrap();
        let retained: Vec<_> = messages.iter().filter(|message| {
            message["role"] == "assistant" && message["content"].as_array().is_some_and(|blocks| {
                blocks.iter().any(|block| block["signature"] == "sig-interrupted-recovery-A")
            })
        }).collect();
        assert_eq!(retained.len(), 1, "normalizing later user messages must not orphan the controlled native response: {body}");
        assert_eq!(retained[0]["content"], json!(native_blocks), "response A must retain its exact native block sequence");
        let all_blocks: Vec<_> = messages.iter().flat_map(|message| {
            message["content"].as_array().into_iter().flatten()
        }).collect();
        assert_eq!(all_blocks.iter().filter(|block| block["signature"] == "sig-interrupted-recovery-A").count(), 1);
        assert_eq!(all_blocks.iter().filter(|block| block["data"] == "opaque-interrupted-recovery-A").count(), 1);
        let texts = messages.iter().flat_map(|message| {
            message["content"].as_array().into_iter().flatten()
        }).filter_map(|block| block["text"].as_str()).collect::<Vec<_>>();
        assert!(texts.iter().any(|text| text.contains(crate::bridge_init::INTERRUPT_MESSAGE)));
        assert!(texts.iter().any(|text| text.contains("continue after interruption")));
    }

    /// The full loop: a streamed signed-thinking + tool_use turn is replayed on
    /// the next Anthropic request unchanged and in order; the non-streaming
    /// parser takes the same blocks; and a thinking-only assistant message is
    /// dropped as an orphan (`messages.ts:4996-5063`).
    #[test]
    fn signed_thinking_stream_round_trips_into_the_next_request() {
        let mut state = RichStream::new(ApiFormat::Anthropic);
        let mut reasoning = String::new();
        for frame in [
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"plan first"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-A"}}"#,
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"t1","name":"Read","input":{}}}"#,
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"file_path\":\"a\"}"}}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#,
            r#"{"type":"message_stop"}"#,
        ] {
            state
                .accept(frame, &mut |event| {
                    if let RichEvent::Reasoning(delta) = event {
                        reasoning.push_str(&delta);
                    }
                })
                .unwrap();
        }
        let turn = state.finish().unwrap();
        assert_eq!(turn.tool_calls.len(), 1);
        // The UI still gets the thinking text as reasoning deltas.
        assert_eq!(reasoning, "plan first");

        let history = vec![
            RichMessage::user("read a"),
            turn.assistant_message(),
            RichMessage::tool_results(vec![crate::tools::ToolResult::success("t1", "file bytes")]),
        ];
        let body = adapter(ApiFormat::Anthropic)
            .rich_body(
                "claude-opus-4-6",
                32_000,
                &history,
                &RichOptions::default(),
                false,
            )
            .unwrap();
        assert_eq!(
            body["messages"][1]["content"][0],
            json!({"type": "thinking", "thinking": "plan first", "signature": "sig-A"})
        );
        assert_eq!(body["messages"][1]["content"][1]["type"], "tool_use");
        // The signed replay must not be dropped by the orphan filter.
        assert_eq!(body["messages"][1]["role"], "assistant");

        // Non-streaming carries the same two kinds.
        let parsed = adapter(ApiFormat::Anthropic)
            .turn(&json!({"content":[
                {"type":"thinking","thinking":"t","signature":"s"},
                {"type":"redacted_thinking","data":"opaque"},
                {"type":"text","text":"answer"}
            ]}))
            .unwrap();
        assert_eq!(parsed.content.len(), 3);
        let replayed = adapter(ApiFormat::Anthropic)
            .rich_body(
                "claude-opus-4-6",
                32_000,
                &[parsed.assistant_message()],
                &RichOptions::default(),
                false,
            )
            .unwrap();
        assert_eq!(replayed["messages"][0]["content"][0]["type"], "thinking");
        assert_eq!(
            replayed["messages"][0]["content"][1],
            json!({"type": "redacted_thinking", "data": "opaque"})
        );

        // A thinking-only assistant message is an orphan and is dropped.
        let orphan = RichMessage {
            is_meta: None,
            role: "assistant".into(),
            content: vec![ContentBlock::Thinking {
                thinking: "nothing else".into(),
                signature: "s".into(),
            }],
        };
        let body = adapter(ApiFormat::Anthropic)
            .rich_body(
                "claude-opus-4-6",
                32_000,
                &[RichMessage::user("hi"), orphan],
                &RichOptions::default(),
                false,
            )
            .unwrap();
        assert_eq!(body["messages"].as_array().unwrap().len(), 1);
    }

    /// The two compat wires keep only text and tool_use from an assistant turn
    /// (`openaiCompat.ts:218-235`, `openaiResponsesCompat.ts:206-229`,
    /// `geminiCompat.ts:248-262`), so a signed Anthropic block is dropped rather
    /// than forwarded with a signature the other provider cannot verify.
    #[test]
    fn signed_thinking_is_dropped_on_the_compat_wires() {
        let history = vec![RichMessage {
            is_meta: None,
            role: "assistant".into(),
            content: vec![
                ContentBlock::Thinking {
                    thinking: "secret".into(),
                    signature: "sig".into(),
                },
                ContentBlock::Text("visible".into()),
            ],
        }];
        let empty = RichOptions::default();
        for format in [ApiFormat::Openai, ApiFormat::OpenaiResponses] {
            let body = adapter(format)
                .rich_body("m", 100, &history, &empty, false)
                .unwrap();
            let text = serde_json::to_string(&body).unwrap();
            assert!(!text.contains("secret"), "{format:?} leaked thinking text");
            assert!(!text.contains("sig"), "{format:?} leaked the signature");
            assert!(text.contains("visible"), "{format:?} lost the answer");
        }
    }

    /// Preserve output-limit recovery without fabricating an executable empty
    /// object from a partially generated tool call.
    #[test]
    fn malformed_tool_arguments_output_cut_without_a_dispatched_call_recovers() {
        let mut state = RichStream::new(ApiFormat::Anthropic);
        for frame in [
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t1","name":"Write","input":{}}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"file_path\":\"a\""}}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"max_tokens"}}"#,
            r#"{"type":"message_stop"}"#,
        ] {
            state.accept(frame, &mut |_| {}).unwrap();
        }
        let turn = state
            .finish()
            .expect("a cut mid-tool-call must not fail the stream");
        assert!(turn.tool_calls.is_empty());
        assert!(!turn.content.iter().any(|block| matches!(block, ContentBlock::ToolUse(_))));
        assert_eq!(turn.status, TurnStatus::TruncatedToolBatch);
    }

    /// Every tool's schema is an object; parseable scalars are not zero args.
    #[test]
    fn a_parsed_non_object_tool_input_is_still_refused() {
        let mut state = RichStream::new(ApiFormat::Anthropic);
        for frame in [
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t1","name":"Read","input":{}}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"[1,2]"}}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#,
            r#"{"type":"message_stop"}"#,
        ] {
            state.accept(frame, &mut |_| {}).unwrap();
        }
        assert!(
            state
                .finish()
                .unwrap_err()
                .to_string()
                .contains("invalid provider tool arguments"),
            "a well-formed non-object input must not be silently emptied"
        );
    }

    /// The duplicate-text rule: the SDK sometimes puts text in
    /// `content_block_start` and then repeats the same text in a
    /// `content_block_delta` (`src/services/api/claude.ts:2157-2166`, which
    /// overwrites the start block with `text: ''` because "there doesn't seem to
    /// be a way to detect when a content_block_delta message duplicates the
    /// text"). Only deltas may accumulate, so `start{text:"HELO"}` followed by
    /// `delta{text_delta:"HELO"}` renders `HELO` — not `HELOHELO`.
    #[test]
    fn text_in_the_start_block_is_discarded_so_deltas_do_not_duplicate_it() {
        let mut state = RichStream::new(ApiFormat::Anthropic);
        let mut rendered = String::new();
        for frame in [
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":"HELO"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"HELO"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":" world"}}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
            r#"{"type":"message_stop"}"#,
        ] {
            state
                .accept(frame, &mut |event| {
                    if let RichEvent::Text(delta) = event {
                        rendered.push_str(&delta);
                    }
                })
                .unwrap();
        }
        let turn = state.finish().unwrap();
        // The accumulated answer and what the UI was streamed both say HELO.
        assert_eq!(turn.text(), "HELO world");
        assert_eq!(rendered, "HELO world");
        // The start text alone is never surfaced to the caller either: one block
        // carries the whole answer, so a client that renders every
        // `RichEvent::Text` cannot double it.
        assert_eq!(turn.content.len(), 1);
        assert!(
            matches!(&turn.content[0], ContentBlock::Text(text) if text == "HELO world"),
            "{:?}",
            turn.content
        );
    }

    /// The other half of the rule: discarding the start text must not discard
    /// the text. A provider that leaves the start block empty and carries
    /// everything in deltas — the ordinary shape — still renders in full, and
    /// the block keeps its index so a later block cannot take its place.
    #[test]
    fn an_empty_start_block_still_accumulates_its_deltas() {
        let mut state = RichStream::new(ApiFormat::Anthropic);
        for frame in [
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"HELO"}}"#,
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":"ignored"}}"#,
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":" world"}}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
            r#"{"type":"message_stop"}"#,
        ] {
            state.accept(frame, &mut |_| {}).unwrap();
        }
        let turn = state.finish().unwrap();
        assert_eq!(turn.text(), "HELO world");
        // Two separate blocks, in index order, each holding only its deltas.
        assert_eq!(turn.content.len(), 2);
        let texts: Vec<&str> = turn
            .content
            .iter()
            .map(|block| match block {
                ContentBlock::Text(text) => text.as_str(),
                other => panic!("expected text blocks, got {other:?}"),
            })
            .collect();
        assert_eq!(texts, vec!["HELO", " world"]);
    }

    /// Discarding the start *payload* must not discard the start *fact*: the
    /// block has to stay open so its later deltas land at the right index, which
    /// is what keeps a text block ahead of a `tool_use` that follows it.
    #[test]
    fn discarding_start_text_still_opens_the_block_for_its_deltas() {
        let mut state = RichStream::new(ApiFormat::Anthropic);
        for frame in [
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":"HELO"}}"#,
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"t1","name":"Read","input":{}}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"HELO"}}"#,
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"file_path\":\"a\"}"}}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#,
            r#"{"type":"message_stop"}"#,
        ] {
            state.accept(frame, &mut |_| {}).unwrap();
        }
        let turn = state.finish().unwrap();
        // The text block exists (its slot survived) and holds exactly the delta.
        assert!(
            matches!(&turn.content[0], ContentBlock::Text(text) if text == "HELO"),
            "{:?}",
            turn.content
        );
        assert!(matches!(&turn.content[1], ContentBlock::ToolUse(_)));
    }

    #[test]
    fn anthopic_stream_preserves_mixed_block_order_and_usage() {
        let mut state = RichStream::new(ApiFormat::Anthropic);
        let mut events = Vec::new();
        for frame in [
            r#"{"type":"message_start","message":{"usage":{"input_tokens":2}}}"#,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello"}}"#,
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"id1","name":"Read","input":{}}}"#,
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"file_path\":\"a\"}"}}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":3}}"#,
            r#"{"type":"message_stop"}"#,
        ] {
            state
                .accept(frame, &mut |event| events.push(event))
                .unwrap();
        }
        let turn = state.finish().unwrap();
        assert_eq!(turn.text(), "hello");
        assert_eq!(turn.tool_calls[0].input["file_path"], "a");
        assert!(matches!(turn.content[0], ContentBlock::Text(_)));
        assert!(matches!(turn.content[1], ContentBlock::ToolUse(_)));
        assert_eq!(turn.usage.unwrap()["output_tokens"], 3);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, RichEvent::FirstToken))
        );
    }

    #[test]
    fn a_responses_output_limit_discards_the_entire_incomplete_tool_batch() {
        let full = json!({"type":"function_call","name":"Read","call_id":"first","arguments":"{}"});
        let partial = json!({"type":"function_call","name":"Read","call_id":"cut","arguments":"{\"file_path\":"});
        let terminal = json!({
            "status":"incomplete", "incomplete_details":{"reason":"max_output_tokens"},
            "output":[full, partial]
        });
        let turn = Responses.turn(&terminal).unwrap();
        assert_eq!(turn.status, TurnStatus::TruncatedToolBatch);
        assert!(turn.tool_calls.is_empty() && turn.content.is_empty());

        let mut stream = RichStream::new(ApiFormat::OpenaiResponses);
        let mut events = Vec::new();
        for (i, item) in terminal["output"].as_array().unwrap().iter().enumerate() {
            let frame = json!({"type":"response.output_item.added","output_index":i,"item":item});
            stream
                .accept(frame.to_string().as_str(), &mut |e| events.push(e))
                .unwrap();
        }
        let frame = json!({"type":"response.incomplete","response":terminal});
        stream
            .accept(frame.to_string().as_str(), &mut |e| events.push(e))
            .unwrap();
        let turn = stream.finish().unwrap();
        assert_eq!(turn.status, TurnStatus::TruncatedToolBatch);
        assert!(turn.tool_calls.is_empty() && turn.content.is_empty());
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, RichEvent::ToolUse(_)))
        );
    }

    #[test]
    fn responses_stream_parses_tool_call_and_reports_incomplete() {
        let mut state = RichStream::new(ApiFormat::OpenaiResponses);
        for frame in [
            r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"c","name":"Read","arguments":""}}"#,
            r#"{"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"file_path\":\"a\"}"}"#,
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","call_id":"c","name":"Read","arguments":"{\"file_path\":\"a\"}"}}"#,
            r#"{"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":1}}}"#,
        ] {
            state.accept(frame, &mut |_| {}).unwrap();
        }
        assert_eq!(
            state.finish().unwrap().tool_calls[0].input["file_path"],
            "a"
        );
        let mut incomplete = RichStream::new(ApiFormat::OpenaiResponses);
        incomplete.accept(r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"}}}"#, &mut |_| {}).unwrap();
        assert_eq!(
            incomplete.finish().unwrap().status,
            TurnStatus::Incomplete("max_output_tokens".into())
        );
        let mut unsupported = RichStream::new(ApiFormat::OpenaiResponses);
        assert!(unsupported.accept(r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"unknown"}}"#, &mut |_| {}).is_err());
    }

    #[test]
    fn responses_completed_snapshot_can_supply_a_tool_without_prior_tool_frames() {
        let mut stream = RichStream::new(ApiFormat::OpenaiResponses);
        let mut events = Vec::new();
        stream
            .accept(
                r#"{"type":"response.output_text.delta","output_index":0,"delta":"Saved page."}"#,
                &mut |event| events.push(event),
            )
            .unwrap();
        stream
            .accept(
                r#"{"type":"response.completed","response":{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"Saved page."}]},{"type":"function_call","call_id":"write-page","name":"Write","arguments":"{\"file_path\":\"index.html\",\"content\":\"<h1>ok</h1>\"}"}]}}"#,
                &mut |event| events.push(event),
            )
            .unwrap();

        let turn = stream.finish().unwrap();
        assert_eq!(turn.status, TurnStatus::Completed);
        assert_eq!(turn.stop_reason.as_deref(), Some("tool_use"));
        assert_eq!(turn.text(), "Saved page.");
        assert_eq!(turn.tool_calls.len(), 1);
        assert_eq!(turn.tool_calls[0].id, "write-page");
        assert_eq!(turn.tool_calls[0].name, "Write");
        assert_eq!(turn.tool_calls[0].input["file_path"], "index.html");
        assert_eq!(turn.tool_calls[0].input["content"], "<h1>ok</h1>");
        assert!(
            turn.content.iter().any(
                |block| matches!(block, ContentBlock::ToolUse(call) if call.id == "write-page")
            )
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, RichEvent::ToolUse(_)))
        );
    }

    #[test]
    fn responses_terminal_tool_snapshot_must_match_streamed_arguments() {
        let mut stream = RichStream::new(ApiFormat::OpenaiResponses);
        stream
            .accept(
                r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"write-page","name":"Write","arguments":""}}"#,
                &mut |_| {},
            )
            .unwrap();
        stream
            .accept(
                r#"{"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"file_path\":\"first.html\"}"}"#,
                &mut |_| {},
            )
            .unwrap();
        assert!(
            stream
                .accept(
                    r#"{"type":"response.completed","response":{"status":"completed","output":[{"type":"function_call","call_id":"write-page","name":"Write","arguments":"{\"file_path\":\"second.html\"}"}]}}"#,
                    &mut |_| {},
                )
                .is_err(),
            "the terminal snapshot cannot silently replace arguments already streamed"
        );
    }

    #[test]
    fn responses_final_argument_snapshots_complete_only_the_missing_suffix() {
        for completion in ["arguments", "item", "response"] {
            let mut stream = RichStream::new(ApiFormat::OpenaiResponses);
            let item = json!({
                "type": "function_call", "call_id": "write-page", "name": "Write",
                "arguments": r#"{"file_path":"index.html","content":"ok"}"#
            });
            for frame in [
                json!({"type":"response.output_item.added", "output_index":0,
                    "item":{"type":"function_call", "call_id":"write-page", "name":"Write", "arguments":""}}),
                json!({"type":"response.function_call_arguments.delta", "output_index":0,
                    "delta": r#"{"file_path":"index.html","content":"#}),
            ] {
                stream
                    .accept(frame.to_string().as_str(), &mut |_| {})
                    .unwrap();
            }
            let snapshot = match completion {
                "arguments" => json!({"type":"response.function_call_arguments.done",
                    "output_index":0, "arguments":item["arguments"]}),
                "item" => {
                    json!({"type":"response.output_item.done", "output_index":0, "item":item})
                }
                _ => {
                    json!({"type":"response.completed", "response":{"status":"completed", "output":[item]}})
                }
            };
            stream
                .accept(snapshot.to_string().as_str(), &mut |_| {})
                .unwrap();
            if completion != "response" {
                stream
                    .accept(snapshot.to_string().as_str(), &mut |_| {})
                    .unwrap();
                stream
                    .accept(
                        r#"{"type":"response.completed","response":{"status":"completed"}}"#,
                        &mut |_| {},
                    )
                    .unwrap();
            }
            let turn = stream.finish().unwrap();
            assert_eq!(turn.tool_calls.len(), 1, "{completion}");
            assert_eq!(
                turn.tool_calls[0].input,
                json!({"file_path":"index.html", "content":"ok"})
            );
            assert_eq!(turn.stop_reason.as_deref(), Some("tool_use"));
        }
    }

    #[test]
    fn responses_done_item_can_supply_a_call_without_an_added_frame() {
        let mut stream = RichStream::new(ApiFormat::OpenaiResponses);
        let item = json!({"type":"function_call", "call_id":"write-page", "name":"Write",
            "arguments":r#"{"file_path":"index.html","content":"ok"}"#});
        for frame in [
            json!({"type":"response.output_item.done", "output_index":0, "item":item}),
            json!({"type":"response.completed", "response":{"status":"completed", "output":[item]}}),
        ] {
            stream
                .accept(frame.to_string().as_str(), &mut |_| {})
                .unwrap();
        }
        let turn = stream.finish().unwrap();
        assert_eq!(turn.tool_calls.len(), 1);
        assert_eq!(turn.tool_calls[0].id, "write-page");
        assert_eq!(turn.tool_calls[0].input["content"], "ok");
    }

    #[test]
    fn responses_terminal_snapshot_rejects_invalid_arguments_and_conflicting_identity() {
        for arguments in ["", "{", "[]", "null"] {
            let mut stream = RichStream::new(ApiFormat::OpenaiResponses);
            let terminal = json!({"type":"response.completed", "response":{"status":"completed",
                "output":[{"type":"function_call", "call_id":"write-page", "name":"Write", "arguments":arguments}]}});
            stream
                .accept(terminal.to_string().as_str(), &mut |_| {})
                .unwrap();
            assert!(stream.finish().is_err(), "{arguments:?}");
        }
        for (id, name) in [("other-id", "Write"), ("write-page", "Edit")] {
            let mut stream = RichStream::new(ApiFormat::OpenaiResponses);
            stream.accept(
                r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"write-page","name":"Write","arguments":"{}"}}"#,
                &mut |_| {},
            ).unwrap();
            let terminal = json!({"type":"response.completed", "response":{"status":"completed",
                "output":[{"type":"function_call", "call_id":id, "name":name, "arguments":"{}"}]}});
            assert!(
                stream
                    .accept(terminal.to_string().as_str(), &mut |_| {})
                    .is_err()
            );
        }
    }

    #[test]
    fn incomplete_responses_turn_discards_streamed_calls_for_any_reason() {
        for reason in ["max_output_tokens", "content_filter"] {
            let mut stream = RichStream::new(ApiFormat::OpenaiResponses);
            stream.accept(
                r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"write-page","name":"Write","arguments":"{}"}}"#,
                &mut |_| {},
            ).unwrap();
            let terminal = json!({"type":"response.incomplete", "response":{"status":"incomplete",
                "incomplete_details":{"reason":reason}}});
            stream
                .accept(terminal.to_string().as_str(), &mut |_| {})
                .unwrap();
            let turn = stream.finish().unwrap();
            assert!(turn.tool_calls.is_empty(), "{reason}");
            assert!(
                !turn
                    .content
                    .iter()
                    .any(|block| matches!(block, ContentBlock::ToolUse(_)))
            );
            assert_ne!(turn.status, TurnStatus::Completed);
        }
    }

    #[test]
    fn incomplete_responses_terminal_snapshot_does_not_create_tool_calls() {
        let mut stream = RichStream::new(ApiFormat::OpenaiResponses);
        stream
            .accept(
                r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[{"type":"function_call","call_id":"write-page","name":"Write","arguments":"{\"file_path\":\"index.html\"}"}]}}"#,
                &mut |_| {},
            )
            .unwrap();
        let turn = stream.finish().unwrap();
        assert_eq!(turn.status, TurnStatus::TruncatedToolBatch);
        assert!(turn.tool_calls.is_empty());
        assert!(turn.content.is_empty());
    }

    #[test]
    fn failed_responses_terminal_snapshot_does_not_create_tool_calls() {
        let mut stream = RichStream::new(ApiFormat::OpenaiResponses);
        let mut events = Vec::new();
        assert!(
            stream
                .accept(
                    r#"{"type":"response.failed","response":{"status":"failed","error":{"message":"provider failure"},"output":[{"type":"function_call","call_id":"write-page","name":"Write","arguments":"{\"file_path\":\"index.html\"}"}]}}"#,
                    &mut |event| events.push(event),
                )
                .is_err()
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, RichEvent::ToolUse(_)))
        );
    }

    #[test]
    fn provider_kinds_cover_every_format_and_round_trip() {
        for (format, kind) in [
            (ApiFormat::Anthropic, ProviderKind::Anthropic),
            (ApiFormat::Openai, ProviderKind::OpenAiChat),
            (ApiFormat::OpenaiResponses, ProviderKind::OpenAiResponses),
        ] {
            assert_eq!(ProviderKind::from_format(format), kind);
            assert_eq!(adapter_for(kind).kind(), kind);
            assert_eq!(adapter(format).kind(), kind);
        }
        for kind in [
            ProviderKind::Anthropic,
            ProviderKind::OpenAiChat,
            ProviderKind::OpenAiResponses,
            ProviderKind::Gemini,
            ProviderKind::Bedrock,
            ProviderKind::Vertex,
        ] {
            assert_eq!(adapter_for(kind).kind(), kind);
            assert!(!kind.as_str().is_empty());
            assert_eq!(ProviderKind::from_name(kind.as_str()), Some(kind));
        }
        assert_eq!(
            ProviderKind::from_name(" Gemini "),
            Some(ProviderKind::Gemini)
        );
        assert_eq!(ProviderKind::from_name("bogus"), None);
        assert!(ProviderKind::Anthropic.is_anthropic_messages());
        assert!(ProviderKind::Bedrock.is_anthropic_messages());
        assert!(ProviderKind::Vertex.is_anthropic_messages());
        assert!(!ProviderKind::Gemini.is_anthropic_messages());
        assert!(ProviderKind::Anthropic.accepts_client_request_id());
        assert!(ProviderKind::Gemini.accepts_client_request_id());
        assert!(!ProviderKind::Bedrock.accepts_client_request_id());
        assert!(!ProviderKind::Vertex.accepts_client_request_id());
        assert_eq!(
            adapter_for(ProviderKind::Gemini).auth_scheme(),
            AuthScheme::GoogleApiKey
        );
        assert_eq!(
            adapter_for(ProviderKind::Anthropic).auth_scheme(),
            AuthScheme::AnthropicApiKey
        );
        assert_eq!(
            adapter_for(ProviderKind::OpenAiChat).auth_scheme(),
            AuthScheme::Bearer
        );
        assert_eq!(
            adapter_for(ProviderKind::Bedrock).auth_scheme(),
            AuthScheme::Signed
        );
    }

    /// The `ProviderKind` set is a *wire family* list, and Microsoft Foundry is
    /// deliberately absent from it. Foundry speaks Anthropic Messages (legacy
    /// builds `AnthropicFoundry` from the same `defaultHeaders`/`ARGS` as the 1P
    /// client, `src/services/api/client.ts:230-236`), so the body encoders here
    /// would work; what cannot be derived from `src/` is the request URL and the
    /// authorization header, both decided inside `@anthropic-ai/foundry-sdk`
    /// (which is not a dependency of this tree). Folding the name onto
    /// `Anthropic` is therefore the one move that must stay impossible: it would
    /// look like support and send traffic to a guessed endpoint.
    /// `config::env_provider_selection` is what refuses the enable variable;
    /// this pins that no spelling of the provider name selects a family.
    #[test]
    fn microsoft_foundry_names_no_wire_family() {
        for name in [
            "foundry",
            "microsoft-foundry",
            "azure",
            "azure-foundry",
            "azure-openai",
            "aoai",
            "openai", // real, and NOT a Foundry alias
        ] {
            let resolved = ProviderKind::from_name(name);
            if name == "openai" {
                assert_eq!(resolved, Some(ProviderKind::OpenAiChat), "{name}");
            } else {
                assert_eq!(resolved, None, "{name} must not resolve a wire family");
            }
        }
        // No variant's canonical name mentions Foundry either, so a settings
        // round-trip cannot invent one.
        for kind in [
            ProviderKind::Anthropic,
            ProviderKind::OpenAiChat,
            ProviderKind::OpenAiResponses,
            ProviderKind::Gemini,
            ProviderKind::Bedrock,
            ProviderKind::Vertex,
        ] {
            assert!(
                !kind.as_str().contains("foundry"),
                "{} leaks a Foundry name",
                kind.as_str()
            );
            assert_eq!(ProviderKind::from_name(kind.as_str()), Some(kind));
        }
        // A *user-pointed* Anthropic-Messages endpoint is the documented way out
        // of the error, so the plain adapter must stay reachable and must keep
        // the Messages shape and path.
        assert!(ProviderKind::Anthropic.is_anthropic_messages());
        let body = adapter_for(ProviderKind::Anthropic)
            .body("claude-opus-4-6", 1024, &[Message::user("hi")], false)
            .unwrap();
        assert_eq!(body["model"], "claude-opus-4-6");
        assert_eq!(adapter_for(ProviderKind::Anthropic).path(), "messages");
    }

    /// Legacy puts the model on the wire through `normalizeModelStringForAPI`
    /// (`src/services/api/claude.ts:1706`), which strips the client-side
    /// `[<digits>][k|m]` context marker (`src/utils/model/model.ts:744-746` →
    /// `src/utils/context.ts:78-80`), while the capability gates keep the raw
    /// name. A `[1m]` model must therefore still send the bare id.
    #[test]
    fn anthropic_wire_model_drops_the_context_marker_the_gates_still_see() {
        let body = adapter(ApiFormat::Anthropic)
            .rich_body(
                "claude-sonnet-4-6[1m]",
                1024,
                &[RichMessage::user("hi")],
                &RichOptions::default(),
                false,
            )
            .unwrap();
        assert_eq!(body["model"], "claude-sonnet-4-6");
        // A model with no marker is untouched, and a marker on a non-Anthropic
        // wire is not this function's business.
        let plain = adapter(ApiFormat::Anthropic)
            .rich_body(
                "claude-sonnet-4-6",
                1024,
                &[RichMessage::user("hi")],
                &RichOptions::default(),
                false,
            )
            .unwrap();
        assert_eq!(plain["model"], "claude-sonnet-4-6");
    }

    /// Legacy always includes the `tools` key, so a tool-less request sends
    /// `"tools": []` rather than omitting the field
    /// (`src/services/api/claude.ts:1717` `tools: allTools`).
    #[test]
    fn anthropic_body_always_carries_the_tools_key_even_when_empty() {
        let body = adapter(ApiFormat::Anthropic)
            .rich_body(
                "m",
                1024,
                &[RichMessage::user("hi")],
                &RichOptions::default(),
                false,
            )
            .unwrap();
        let tools = body
            .get("tools")
            .and_then(Value::as_array)
            .expect("the tools key must be present");
        assert!(tools.is_empty(), "{tools:?}");
    }

    #[test]
    fn static_token_signer_supplies_bearer_authorization() {
        let signer = StaticTokenSigner::new("secret-token").unwrap();
        assert_eq!(signer.name(), "bearer-token");
        let request = SigningRequest {
            method: "POST",
            host: "bedrock-runtime.us-east-1.amazonaws.com",
            path: "/model/m/invoke",
            region: Some("us-east-1"),
            service: Some("bedrock"),
        };
        assert_eq!(
            signer.authorization(&request, b"{}").unwrap(),
            "Bearer secret-token"
        );
        assert!(StaticTokenSigner::new("  ").is_err());
    }

    #[test]
    fn gemini_request_encodes_system_tools_choice_and_thinking() {
        let options = RichOptions {
            tools: vec![ToolDefinition::new(
                "Read",
                "read",
                json!({"type":"object"}),
            )],
            tool_choice: Some("auto".into()),
            reasoning_effort: Some("high".into()),
            ..RichOptions::default()
        };
        let body = adapter_for(ProviderKind::Gemini)
            .rich_body(
                "gemini-2.5-pro",
                2048,
                &[RichMessage::user("hi"), RichMessage::user("again")],
                &options,
                true,
            )
            .unwrap();
        assert_eq!(body["contents"][0]["role"], "user");
        assert_eq!(body["contents"][0]["parts"][0]["text"], "hi");
        assert_eq!(body["tools"][0]["functionDeclarations"][0]["name"], "Read");
        assert_eq!(body["toolConfig"]["functionCallingConfig"]["mode"], "AUTO");
        assert_eq!(body["generationConfig"]["maxOutputTokens"], 2048);
        assert_eq!(
            body["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            1024
        );
        assert_eq!(
            body["generationConfig"]["thinkingConfig"]["includeThoughts"],
            true
        );
        // Gemini selects streaming through the URL, never a body flag.
        assert!(body.get("stream").is_none());
        // `none` disables thinking entirely, matching the legacy budget map.
        let quiet = adapter_for(ProviderKind::Gemini)
            .rich_body(
                "gemini-2.5-pro",
                16,
                &[RichMessage::user("hi")],
                &RichOptions {
                    reasoning_effort: Some("none".into()),
                    ..RichOptions::default()
                },
                false,
            )
            .unwrap();
        assert!(quiet["generationConfig"].get("thinkingConfig").is_none());
        assert!(
            adapter_for(ProviderKind::Gemini)
                .rich_body(
                    "gemini-2.5-pro",
                    16,
                    &[RichMessage::user("hi")],
                    &RichOptions {
                        reasoning_effort: Some("bogus".into()),
                        ..RichOptions::default()
                    },
                    false,
                )
                .unwrap_err()
                .to_string()
                .contains("reasoning_effort")
        );
        // A named tool forces ANY plus the allowed name.
        let forced = adapter_for(ProviderKind::Gemini)
            .rich_body(
                "gemini-2.5-pro",
                16,
                &[RichMessage::user("hi")],
                &RichOptions {
                    tools: vec![ToolDefinition::new(
                        "Read",
                        "read",
                        json!({"type":"object"}),
                    )],
                    tool_choice: Some("Read".into()),
                    ..RichOptions::default()
                },
                false,
            )
            .unwrap();
        assert_eq!(
            forced["toolConfig"]["functionCallingConfig"]["allowedFunctionNames"][0],
            "Read"
        );
    }

    #[test]
    fn gemini_plain_body_and_system_instruction() {
        let body = adapter_for(ProviderKind::Gemini)
            .body(
                "gemini-2.5-pro",
                512,
                &[
                    Message::system("guide".into()),
                    Message::user("hi"),
                    Message::assistant("answer".into()),
                ],
                true,
            )
            .unwrap();
        assert_eq!(body["systemInstruction"]["parts"][0]["text"], "guide");
        assert_eq!(body["contents"][0]["role"], "user");
        assert_eq!(body["contents"][1]["role"], "model");
        assert_eq!(body["contents"][1]["parts"][0]["text"], "answer");
        assert_eq!(body["generationConfig"]["maxOutputTokens"], 512);
        assert!(
            adapter_for(ProviderKind::Gemini)
                .body(
                    "gemini-2.5-pro",
                    16,
                    &[Message::system("only".into())],
                    false
                )
                .is_err()
        );
    }

    #[test]
    fn gemini_reused_synthetic_ids_do_not_relabel_earlier_tool_results() {
        let mut messages = vec![RichMessage::user("go")];
        for name in ["ToolSearch", "Read"] {
            messages.push(RichMessage {
                is_meta: None,
                role: "assistant".into(),
                content: vec![ContentBlock::ToolUse(ToolCall {
                    id: "gemini-call-1".into(),
                    name: name.into(),
                    input: json!({}),
                })],
            });
            messages.push(RichMessage::tool_results([ToolResult::success(
                "gemini-call-1",
                name,
            )]));
        }
        let body = adapter_for(ProviderKind::Gemini)
            .rich_body(
                "gemini-2.5-pro",
                16,
                &messages,
                &RichOptions::default(),
                false,
            )
            .unwrap();
        assert_eq!(
            body["contents"][2]["parts"][0]["functionResponse"]["name"],
            "ToolSearch"
        );
        assert_eq!(
            body["contents"][4]["parts"][0]["functionResponse"]["name"],
            "Read"
        );
    }

    #[test]
    fn gemini_tool_results_carry_the_declared_tool_name() {
        let messages = vec![
            RichMessage::user("read a"),
            RichMessage {
                is_meta: None,
                role: "assistant".into(),
                content: vec![ContentBlock::ToolUse(ToolCall {
                    id: "c1".into(),
                    name: "Read".into(),
                    input: json!({"file_path":"a"}),
                })],
            },
            RichMessage::tool_results([ToolResult::success("c1", "contents")]),
        ];
        let body = adapter_for(ProviderKind::Gemini)
            .rich_body(
                "gemini-2.5-pro",
                16,
                &messages,
                &RichOptions::default(),
                false,
            )
            .unwrap();
        assert_eq!(
            body["contents"][1]["parts"][0]["functionCall"]["name"],
            "Read"
        );
        assert_eq!(
            body["contents"][2]["parts"][0]["functionResponse"]["name"],
            "Read"
        );
        assert_eq!(
            body["contents"][2]["parts"][0]["functionResponse"]["response"]["content"],
            "contents"
        );
        // Without the assistant turn there is no id-to-name mapping, so the
        // request fails closed instead of sending an anonymous functionResponse.
        assert!(
            adapter_for(ProviderKind::Gemini)
                .rich_body(
                    "gemini-2.5-pro",
                    16,
                    &[
                        RichMessage::user("read a"),
                        RichMessage::tool_results([ToolResult::success("c1", "contents")]),
                    ],
                    &RichOptions::default(),
                    false,
                )
                .unwrap_err()
                .to_string()
                .contains("no matching tool_use")
        );
        // Gemini accepts images only as inline base64 data.
        let with_image = adapter_for(ProviderKind::Gemini)
            .rich_body(
                "gemini-2.5-pro",
                16,
                &[RichMessage {
                    is_meta: None,
                    role: "user".into(),
                    content: vec![
                        ContentBlock::Text("look".into()),
                        ContentBlock::Image("data:image/png;base64,AAAA".into()),
                    ],
                }],
                &RichOptions::default(),
                false,
            )
            .unwrap();
        assert_eq!(
            with_image["contents"][0]["parts"][1]["inlineData"]["mimeType"],
            "image/png"
        );
        assert!(
            adapter_for(ProviderKind::Gemini)
                .rich_body(
                    "gemini-2.5-pro",
                    16,
                    &[RichMessage {
                        is_meta: None,
                        role: "user".into(),
                        content: vec![ContentBlock::Image("https://example.com/a.png".into())],
                    }],
                    &RichOptions::default(),
                    false,
                )
                .is_err()
        );
    }

    #[test]
    fn gemini_stream_emits_text_reasoning_and_tool_calls() {
        let mut stream = RichStream::for_kind(ProviderKind::Gemini);
        let mut events = Vec::new();
        for frame in [
            r#"{"candidates":[{"content":{"parts":[{"text":"think","thought":true}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"text":"hi"}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"Read","args":{"file_path":"a"}}}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"text":"done"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":4,"thoughtsTokenCount":51,"totalTokenCount":58}}"#,
        ] {
            stream
                .accept(frame, &mut |event| events.push(event))
                .unwrap();
        }
        assert!(stream.is_complete());
        assert!(stream.emitted_any_content());
        let turn = stream.finish().unwrap();
        assert_eq!(turn.text(), "hidone");
        assert_eq!(turn.status, TurnStatus::Completed);
        // Legacy latches `tool_use` on functionCall (`geminiCompat.ts:501`) and
        // the finishReason ternary (`:506`) never overwrites it, so this
        // call+STOP stream stops as `tool_use`, not `end_turn`.
        assert_eq!(turn.stop_reason.as_deref(), Some("tool_use"));
        assert_eq!(turn.tool_calls.len(), 1);
        assert_eq!(turn.tool_calls[0].id, "toolu_gemini_1");
        assert_eq!(turn.tool_calls[0].name, "Read");
        assert_eq!(turn.tool_calls[0].input["file_path"], "a");
        let usage = turn.usage.unwrap();
        assert_eq!(usage["output_tokens"], 55);
        assert_eq!(usage["output_tokens_details"]["reasoning_tokens"], 51);
        assert_eq!(usage["total_tokens"], 58);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, RichEvent::Reasoning(text) if text == "think"))
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, RichEvent::ToolUseDelta { .. }))
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, RichEvent::Usage(_)))
        );
        // A stream that never carries finishReason is not committed.
        let mut truncated = RichStream::for_kind(ProviderKind::Gemini);
        truncated
            .accept(
                r#"{"candidates":[{"content":{"parts":[{"text":"partial"}]}}]}"#,
                &mut |_| {},
            )
            .unwrap();
        assert!(!truncated.is_complete());
        assert!(
            truncated
                .finish()
                .unwrap_err()
                .to_string()
                .contains("incomplete")
        );
        // MAX_TOKENS is reported as an incomplete turn.
        let mut capped = RichStream::for_kind(ProviderKind::Gemini);
        capped
            .accept(
                r#"{"candidates":[{"content":{"parts":[{"text":"cut"}]},"finishReason":"MAX_TOKENS"}]}"#,
                &mut |_| {},
            )
            .unwrap();
        assert_eq!(
            capped.finish().unwrap().status,
            TurnStatus::Incomplete("max_tokens".into())
        );
    }

    #[test]
    fn gemini_json_preserves_reasoning_counts_and_missing_usage_fields() {
        let response = |metadata: Value| {
            let turn = adapter_for(ProviderKind::Gemini)
                .turn(&json!({
                    "candidates": [{"content":{"parts":[{"text":"answer"}]},"finishReason":"STOP"}],
                    "usageMetadata":metadata
                }))
                .unwrap();
            turn.usage.unwrap()
        };
        let full = response(json!({"promptTokenCount":2,"toolUsePromptTokenCount":3,
            "candidatesTokenCount":4,"thoughtsTokenCount":51}));
        assert_eq!(
            full,
            json!({"input_tokens":5,"output_tokens":55,"total_tokens":60,
            "output_tokens_details":{"reasoning_tokens":51}})
        );
        assert_eq!(
            response(json!({"thoughtsTokenCount":0})),
            json!({"output_tokens":0,
            "output_tokens_details":{"reasoning_tokens":0}})
        );
        assert_eq!(
            response(json!({"totalTokenCount":6})),
            json!({"total_tokens":6})
        );
        assert_eq!(
            response(json!({"candidatesTokenCount":4})),
            json!({"output_tokens":4})
        );
    }

    #[test]
    fn gemini_non_streaming_turn_reads_calls_and_rejects_thoughts() {
        let turn = adapter_for(ProviderKind::Gemini)
            .turn(&json!({
                "candidates":[{
                    "content":{"parts":[
                        {"text":"hello"},
                        {"functionCall":{"name":"Read","args":{"file_path":"a"}}}
                    ]},
                    "finishReason":"STOP"
                }],
                "usageMetadata":{"promptTokenCount":2,"candidatesTokenCount":3}
            }))
            .unwrap();
        assert_eq!(turn.text(), "hello");
        assert_eq!(turn.tool_calls[0].name, "Read");
        assert_eq!(turn.tool_calls[0].id, "toolu_gemini_1");
        assert_eq!(turn.usage.unwrap()["input_tokens"], 2);
        // Thought parts cannot be replayed without their signature.
        assert!(
            adapter_for(ProviderKind::Gemini)
                .turn(&json!({"candidates":[{"content":{"parts":[{"text":"t","thought":true}]},"finishReason":"STOP"}]}))
                .unwrap_err()
                .to_string()
                .contains("signature")
        );
        // A candidate with no output at all is not a successful turn.
        assert!(
            adapter_for(ProviderKind::Gemini)
                .turn(&json!({"candidates":[{"content":{"parts":[]},"finishReason":"SAFETY"}]}))
                .is_err()
        );
        assert!(
            adapter_for(ProviderKind::Gemini)
                .turn(&json!({"candidates":[{"content":{"parts":[{"text":"a"}]}},{"content":{"parts":[{"text":"b"}]}}]}))
                .is_err()
        );
        // Reasoning replay is refused rather than silently dropped.
        assert!(
            adapter_for(ProviderKind::Gemini)
                .rich_body(
                    "gemini-2.5-pro",
                    16,
                    &[RichMessage {
                        is_meta: None,
                        role: "assistant".into(),
                        content: vec![ContentBlock::Reasoning("private".into())],
                    }],
                    &RichOptions::default(),
                    false,
                )
                .unwrap_err()
                .to_string()
                .contains("signature")
        );
    }

    #[test]
    fn bedrock_and_vertex_use_anthropic_wire_format_without_a_model_field() {
        for (kind, version) in [
            (ProviderKind::Bedrock, BEDROCK_ANTHROPIC_VERSION),
            (ProviderKind::Vertex, VERTEX_ANTHROPIC_VERSION),
        ] {
            let adapter = adapter_for(kind);
            let body = adapter
                .body(
                    "claude-model",
                    128,
                    &[Message::system("guide".into()), Message::user("hi")],
                    true,
                )
                .unwrap();
            assert_eq!(body["anthropic_version"], version);
            assert_eq!(body["max_tokens"], 128);
            assert_eq!(body["system"], "guide");
            assert_eq!(body["messages"][0]["content"], "hi");
            assert!(body.get("model").is_none(), "model belongs in the URL");
            if kind == ProviderKind::Bedrock {
                // Bedrock frames streaming itself; `stream` is not a body field.
                assert!(body.get("stream").is_none());
            } else {
                assert_eq!(body["stream"], true);
            }
            // The rich path keeps Anthropic tool encoding and the version field.
            let options = RichOptions {
                tools: vec![ToolDefinition::new(
                    "Read",
                    "read",
                    json!({"type":"object"}),
                )],
                tool_choice: Some("auto".into()),
                ..Default::default()
            };
            let rich = adapter
                .rich_body(
                    "claude-model",
                    128,
                    &[RichMessage::user("hi")],
                    &options,
                    false,
                )
                .unwrap();
            assert_eq!(rich["anthropic_version"], version);
            assert_eq!(rich["tools"][0]["name"], "Read");
            assert_eq!(rich["tool_choice"]["type"], "auto");
            assert!(rich.get("model").is_none());
            // Response decoding is shared with the direct Anthropic API.
            let wire = json!({"content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn"});
            assert_eq!(adapter.text(&wire).unwrap(), "hello");
            let turn = adapter
                .turn(&json!({"content":[{"type":"tool_use","id":"c","name":"Read","input":{}}],"stop_reason":"tool_use"}))
                .unwrap();
            assert_eq!(turn.tool_calls[0].id, "c");
        }
    }

    #[test]
    fn bedrock_streaming_reuses_the_anthropic_event_parse() {
        // The AWS event-stream framing is unwrapped by the transport's
        // `FrameSource::EventStream` before `RichStream::accept` sees it, so a
        // Bedrock stream delivers the *same* Anthropic event JSON a direct
        // call does. This is the point of the framing decoder: it changes the
        // transport, not the model grammar.
        let mut bedrock = RichStream::for_kind(ProviderKind::Bedrock);
        let mut events = Vec::new();
        for frame in [
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
            r#"{"type":"message_stop"}"#,
        ] {
            bedrock
                .accept(frame, &mut |event| events.push(event))
                .unwrap();
        }
        let turn = bedrock.finish().unwrap();
        assert_eq!(turn.text(), "hi");
        assert_eq!(turn.status, TurnStatus::Completed);
    }

    #[test]
    fn bedrock_streaming_still_fails_closed_on_an_unframable_event() {
        // Replacing the old "Bedrock always bails" assertion: the bail now
        // belongs one layer down (a bad event-stream frame never becomes a JSON
        // event, see `api::event_stream` tests). At this layer a Bedrock stream
        // that is handed a non-Anthropic-shaped event — an unframed payload that
        // slipped through — must still be rejected, not mis-parsed into an empty
        // answer. This is the same guard the Anthropic arm enforces.
        let mut bedrock = RichStream::for_kind(ProviderKind::Bedrock);
        let error = bedrock
            .accept(r#"{"content":[{"type":"text","text":"hi"}]}"#, &mut |_| {})
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("unsupported Anthropic SSE event") || error.contains("type"),
            "{error}"
        );
        // Vertex streams the same Anthropic SSE format and parses normally.
        let mut vertex = RichStream::for_kind(ProviderKind::Vertex);
        let mut events = Vec::new();
        for frame in [
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
            r#"{"type":"message_stop"}"#,
        ] {
            vertex
                .accept(frame, &mut |event| events.push(event))
                .unwrap();
        }
        let turn = vertex.finish().unwrap();
        assert_eq!(turn.text(), "hi");
        assert_eq!(turn.status, TurnStatus::Completed);
    }

    #[test]
    fn compat_bodies_use_the_output_cap_for_the_model() {
        let oversized = 32_000u32;
        // The field name differs per wire format: `max_tokens` for Chat
        // (`openaiCompat.ts:56`), `max_output_tokens` for Responses
        // (`openaiResponsesCompat.ts:237`), `maxOutputTokens` for Gemini
        // (`geminiCompat.ts:297`).
        let chat = CHAT
            .rich_body(
                "deepseek-v3",
                oversized,
                &[RichMessage::user("hi")],
                &RichOptions::default(),
                true,
            )
            .unwrap();
        assert_eq!(chat["max_tokens"], oversized);
        let responses = RESPONSES
            .rich_body(
                "gpt-5",
                oversized,
                &[RichMessage::user("hi")],
                &RichOptions::default(),
                true,
            )
            .unwrap();
        assert_eq!(responses["max_output_tokens"], oversized);
        let gemini = GEMINI
            .rich_body(
                "gemini-2.5-pro",
                oversized,
                &[RichMessage::user("hi")],
                &RichOptions::default(),
                false,
            )
            .unwrap();
        assert_eq!(gemini["generationConfig"]["maxOutputTokens"], oversized);
        // The plain and the rich bodies receive the same resolved ceiling.
        assert_eq!(
            CHAT.body("m", oversized, &[Message::user("hi")], false)
                .unwrap()["max_tokens"],
            oversized
        );
        assert_eq!(
            RESPONSES
                .body("m", oversized, &[Message::user("hi")], false)
                .unwrap()["max_output_tokens"],
            oversized
        );
        assert_eq!(
            GEMINI
                .body("gemini-2.5-pro", oversized, &[Message::user("hi")], false)
                .unwrap()["generationConfig"]["maxOutputTokens"],
            oversized
        );
        for (model, cap) in [
            ("gemini-2.5-pro", 65_536),
            ("gemini-2.5-flash-preview-05-20", 65_536),
            ("gemini-2.5-flash-lite", 65_536),
            ("custom-gemini", 8192),
        ] {
            assert_eq!(gemini_max_tokens(model, 100_000), cap, "{model}");
        }
        // At or below the limit the value is forwarded untouched — the clamp is
        // an upper bound, not a rounding of every request to 8192.
        assert_eq!(
            CHAT.body("m", 8192, &[Message::user("hi")], false).unwrap()["max_tokens"],
            8192
        );
        assert_eq!(
            CHAT.body("m", 4096, &[Message::user("hi")], false).unwrap()["max_tokens"],
            4096
        );
        assert_eq!(
            GEMINI
                .body("gemini-2.5-pro", 16, &[Message::user("hi")], false)
                .unwrap()["generationConfig"]["maxOutputTokens"],
            16
        );
        // The Anthropic family is exempt: same oversized budget, unclamped.
        let anthropic = ANTHROPIC
            .rich_body(
                "claude-sonnet-4-5",
                oversized,
                &[RichMessage::user("hi")],
                &RichOptions::default(),
                true,
            )
            .unwrap();
        assert_eq!(anthropic["max_tokens"], oversized);
    }

    /// The `is_error` key is per-tool, not blanket. Legacy's non-shell mappers
    /// return the block without the key (`src/tools/MCPTool/MCPTool.ts:70-76`,
    /// `ConfigTool.ts:411-424`), its Bash/PowerShell mappers return
    /// `is_error: interrupted` (`src/tools/BashTool/BashTool.tsx:621`,
    /// `src/tools/PowerShellTool/PowerShellTool.tsx:434`) so a completed command
    /// DOES send `false`, and every failure path writes `true`
    /// (`src/services/tools/toolExecution.ts:402/481/671/724/1034`).
    #[test]
    fn tool_result_error_flag_is_omitted_per_tool_not_blanket() {
        let encode = |result: ToolResult| {
            {
                ANTHROPIC
                    .rich_body(
                        "m",
                        100,
                        &[RichMessage::user("hi"), RichMessage::tool_results([result])],
                        &RichOptions::default(),
                        false,
                    )
                    .unwrap()
            }
            .pointer("/messages/1/content/0")
            .cloned()
            .unwrap()
        };
        // A tool whose mapper omits it: no key at all.
        let omitted = encode(ToolResult::success("t1", "out"));
        assert!(
            omitted.get("is_error").is_none(),
            "a non-shell success must not carry is_error: {omitted}"
        );
        // Bash/PowerShell, command completed: the key is present and false.
        let shell_ok = encode(ToolResult::sent("t2", "out", false));
        assert_eq!(
            shell_ok.get("is_error"),
            Some(&json!(false)),
            "a completed shell result sends is_error:false: {shell_ok}"
        );
        // Any failure, however produced: true.
        let failed = encode(ToolResult::failure("t3", "boom"));
        assert_eq!(failed.get("is_error"), Some(&json!(true)), "{failed}");
        // A shell command aborted while running sends is_error:true as well.
        let interrupted = encode(ToolResult::sent("t4", "out", true));
        assert_eq!(
            interrupted.get("is_error"),
            Some(&json!(true)),
            "{interrupted}"
        );
        // Fail-closed derivation: a result the executor marks failed must never
        // look like a success on the wire, even with an absent error_flag (this
        // is what a session file written before the field exists deserialises
        // to).
        let stale = encode(ToolResult {
            id: "t5".into(),
            content: "boom".into(),
            content_blocks: None,
            data: None,
            is_error: true,
            error_flag: None,
        });
        assert_eq!(
            stale.get("is_error"),
            Some(&json!(true)),
            "is_error:true forces the key regardless of error_flag: {stale}"
        );
    }

    /// API constraint: `is_error` tool_results must contain only text blocks
    /// (`sanitizeErrorToolResultContent` messages.ts:1884, `smooshIntoToolResult`
    /// messages.ts:2550). A non-text block under `is_error:true` triggers a 400
    /// "all content must be type text if is_error is true" on every call. The
    /// fix in `anthropic_blocks` strips non-text blocks from error results,
    /// merging text blocks with `\n\n` exactly as legacy does.
    #[test]
    fn is_error_tool_result_strips_non_text_blocks() {
        let encode = |result: ToolResult| {
            ANTHROPIC
                .rich_body(
                    "m",
                    100,
                    &[RichMessage::user("hi"), RichMessage::tool_results([result])],
                    &RichOptions::default(),
                    false,
                )
                .unwrap()
                .pointer("/messages/1/content/0")
                .cloned()
                .unwrap()
        };
        // Error with image + text: image stripped, text kept.
        let err_image = encode(ToolResult {
            id: "t-img".into(),
            content: "failed to read image".into(),
            content_blocks: Some(vec![
                json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":"..."}}),
                json!({"type":"text","text":"failed to read image"}),
            ]),
            data: None,
            is_error: true,
            error_flag: Some(true),
        });
        assert_eq!(err_image.get("is_error"), Some(&json!(true)), "{err_image}");
        let content = err_image
            .get("content")
            .and_then(Value::as_array)
            .expect("array content");
        assert_eq!(content.len(), 1, "non-text stripped: {err_image}");
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[0]["text"], "failed to read image");

        // Error with only non-text: becomes empty array (legacy: textOnly = []).
        let err_only_image = encode(ToolResult {
            id: "t-only".into(),
            content: "failed".into(),
            content_blocks: Some(vec![
                json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":"..."}}),
            ]),
            data: None,
            is_error: true,
            error_flag: Some(true),
        });
        assert_eq!(
            err_only_image
                .get("content")
                .and_then(Value::as_array)
                .map(|a| a.len()),
            Some(0),
            "{err_only_image}"
        );

        // Success with image: untouched (no is_error key).
        let ok_image = encode(ToolResult {
            id: "t-ok".into(),
            content: "read image".into(),
            content_blocks: Some(vec![
                json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":"..."}}),
            ]),
            data: None,
            is_error: false,
            error_flag: None,
        });
        assert!(ok_image.get("is_error").is_none(), "{ok_image}");
        assert_eq!(
            ok_image
                .get("content")
                .and_then(Value::as_array)
                .map(|a| a.len()),
            Some(1),
            "success keeps non-text: {ok_image}"
        );
    }

    /// The compat-wire half of audit gap #23 (closed alongside #22): legacy
    /// computes `temperature` ONCE (`claude.ts:1699-1701,1723`) and every
    /// compat conversion passes `params.temperature` through unchanged
    /// (`openaiCompat.ts:254`, `openaiResponsesCompat.ts:236`,
    /// `geminiCompat.ts:295-296`), so all four bodies must carry the same
    /// config-only rule. The Anthropic arm is covered by the wire tests in
    /// `tests/api_protocol_verification.rs`; this pins the three compat shapes
    /// in both thinking states, at the one place the placement differs:
    /// Gemini nests it in `generationConfig`.
    #[test]
    fn config_temperature_reaches_all_four_wires_in_their_own_spelling() {
        let messages = || vec![RichMessage::user("hi")];
        for thinking_off in [false, true] {
            let options = RichOptions {
                thinking_mode: thinking_off.then(|| "disabled".to_owned()),
                ..RichOptions::default()
            };
            let expected = thinking_off.then(|| json!(1));
            let label = if thinking_off { "off" } else { "on" };
            for (kind, path) in [
                (ProviderKind::Anthropic, "temperature"),
                (ProviderKind::OpenAiChat, "temperature"),
                (ProviderKind::OpenAiResponses, "temperature"),
                (ProviderKind::Gemini, "generationConfig.temperature"),
            ] {
                let body = adapter_for(kind)
                    .rich_body("m", 1024, &messages(), &options, false)
                    .unwrap();
                let measured = match path {
                    "temperature" => body.get("temperature").cloned(),
                    _ => body["generationConfig"].get("temperature").cloned(),
                };
                assert_eq!(
                    measured,
                    expected,
                    "{kind:?} with thinking {label}: {path} at {path:?} must be \
                     {:?}, body keys: {:?}",
                    expected,
                    body.as_object().map(|m| m.keys().collect::<Vec<_>>())
                );
            }
        }
        // The env kill switch selects the SAME value rule as the flag, on every
        // wire — this is the `!isEnvTruthy(CLAUDE_CODE_DISABLE_THINKING)` term
        // of hasThinking (`claude.ts:1602-1604`), not a fifth behaviour.
        let gates = ThinkingGates::from_lookup(|name| {
            (name == "CLAUDE_CODE_DISABLE_THINKING").then(|| "1".to_owned())
        });
        for kind in [
            ProviderKind::Anthropic,
            ProviderKind::OpenAiChat,
            ProviderKind::OpenAiResponses,
            ProviderKind::Gemini,
        ] {
            assert_eq!(
                config_temperature(&RichOptions::default(), &gates),
                Some(json!(1)),
                "{kind:?} would drop the env kill switch"
            );
            // A per-model / per-call-site default-enabled thinking config is
            // not what this env disables: with thinking ENABLED explicitly the
            // key stays absent even under the env? No — the env term wins
            // (`:1603`), so an enabled flag still yields temperature. Pinned:
            let enabled = RichOptions {
                thinking_mode: Some("enabled".into()),
                ..RichOptions::default()
            };
            assert_eq!(
                config_temperature(&enabled, &gates),
                Some(json!(1)),
                "CLAUDE_CODE_DISABLE_THINKING wins over --thinking enabled"
            );
        }
    }

    // -----------------------------------------------------------------------
    // Named-frame boundaries. `accept` takes the whole `SseFrame` since the
    // round-85 consolidation, so the parser itself can now be driven with the
    // `event:` name a real wire carries; before that it saw only the data
    // string and every name decision lived at the transport seam.
    // -----------------------------------------------------------------------

    /// `event: error` fails the stream on the NAME alone
    /// (`@anthropic-ai/sdk/core/streaming.mjs:58-60`): the SDK's error branch
    /// is reached without `JSON.parse`, so a body that is valid JSON but not
    /// error-shaped is still an error. Without the rule the same frame parsed,
    /// matched no event branch, and died as `unsupported Anthropic SSE event:
    /// ` — an empty name, the provider's own words discarded (measured by the
    /// round-85 discrimination revert).
    #[test]
    fn a_named_error_frame_fails_the_stream_even_when_its_body_is_innocuous() {
        let mut stream = RichStream::for_kind(ProviderKind::Anthropic);
        let error = stream
            .accept(
                SseFrame::named("error", r#"{"detail":"gateway hiccup"}"#),
                &mut |_| {},
            )
            .unwrap_err();
        assert!(
            error.to_string().contains("provider SSE error"),
            "the error name was not honoured: {error}"
        );
    }

    /// The SDK's error payload is `safeJSON(sse.data) ?? sse.data`
    /// (`streaming.mjs:59`; `safeJSON` is `JSON.parse` or `undefined`,
    /// `values.mjs:86-93`), so a non-JSON body travels verbatim instead of
    /// surfacing as `invalid provider SSE JSON` — the operator sees what the
    /// provider actually said.
    #[test]
    fn a_named_error_frame_with_a_non_json_body_travels_verbatim() {
        let mut stream = RichStream::for_kind(ProviderKind::Anthropic);
        let error = stream
            .accept(SseFrame::named("error", "upstream exploded"), &mut |_| {})
            .unwrap_err();
        assert!(
            error.to_string().contains("upstream exploded"),
            "the raw body was not carried into the error: {error}"
        );
        assert!(
            !error.to_string().contains("invalid provider SSE JSON"),
            "an error frame must not be reported as a parse failure: {error}"
        );
    }

    /// A JSON error body is mined for the provider's own sentence, matching the
    /// extraction the body-shape check applies to error-shaped frames that
    /// arrive without the name.
    #[test]
    fn a_named_error_frame_with_a_json_error_body_reports_the_provider_message() {
        let mut stream = RichStream::for_kind(ProviderKind::Anthropic);
        let error = stream
            .accept(
                SseFrame::named(
                    "error",
                    r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
                ),
                &mut |_| {},
            )
            .unwrap_err();
        assert!(
            error.to_string().contains("Overloaded"),
            "the provider message was lost: {error}"
        );
    }

    /// An error-shaped body that arrives WITHOUT an `event: error` name must
    /// keep the provider's type in the message. The transport retry classifier
    /// (`classify_stream_error_text` in `api.rs`) looks for
    /// `overloaded_error` / `rate_limit_error` / `api_error` in that text, so
    /// dropping the type would turn a retryable overload or rate limit into a
    /// terminal `MalformedSse`.
    #[test]
    fn an_unnamed_error_body_keeps_the_provider_type_for_retry_classification() {
        for (payload, expected_type) in [
            (
                r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
                "overloaded_error",
            ),
            (
                r#"{"error":{"type":"rate_limit_error","code":"slow_down","message":"slow down"}}"#,
                "rate_limit_error",
            ),
        ] {
            let mut stream = RichStream::for_kind(ProviderKind::Anthropic);
            let error = stream
                .accept(SseFrame::unnamed(payload), &mut |_| {})
                .unwrap_err();
            let text = error.to_string();
            assert!(
                text.contains(expected_type),
                "the provider type {expected_type} was lost: {text}"
            );
            assert!(
                text.contains("provider SSE error"),
                "the error was not reported as a provider SSE failure: {text}"
            );
            // The point of keeping the type is that the retry classifier sees
            // it. Assert the verdict, not just the substring: a regression in
            // `classify_stream_error_text` would otherwise leave this green.
            assert!(
                super::super::is_retryable_stream_error(&error),
                "the retry classifier no longer treats {expected_type} as retryable: {text}"
            );
        }
        // The provider's own sentence is still what the operator reads.
        let mut stream = RichStream::for_kind(ProviderKind::Anthropic);
        let error = stream
            .accept(
                SseFrame::unnamed(
                    r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
                ),
                &mut |_| {},
            )
            .unwrap_err();
        assert!(error.to_string().contains("Overloaded"));
        // A top-level `message` next to `type: error` is used instead of the
        // generic fallback.
        let mut stream = RichStream::for_kind(ProviderKind::Anthropic);
        let error = stream
            .accept(
                SseFrame::unnamed(r#"{"type":"error","message":"gateway down"}"#),
                &mut |_| {},
            )
            .unwrap_err();
        assert!(error.to_string().contains("gateway down"), "{error}");
    }

    /// An error frame with NO body is an error, not a truncation. The SDK
    /// reaches the `:58-60` branch without calling `JSON.parse`, so the empty
    /// body never becomes `JSON.parse('')`; the error branch therefore outranks
    /// the truncation rule for this name.
    #[test]
    fn an_empty_error_frame_is_an_error_not_a_truncation() {
        let mut stream = RichStream::for_kind(ProviderKind::Anthropic);
        let error = stream
            .accept(SseFrame::named("error", ""), &mut |_| {})
            .unwrap_err();
        assert!(
            error.to_string().contains("provider SSE error"),
            "the empty error frame was misclassified: {error}"
        );
        assert!(
            !error.to_string().contains("truncated provider SSE event"),
            "the truncation message fired for a name the SDK fails by name: {error}"
        );
    }

    /// `event: ping` is `continue`d at `streaming.mjs:55-57` without `sse.data`
    /// ever being read — a body that even LOOKS like an error must be ignored,
    /// because the name decided before the body existed.
    #[test]
    fn a_ping_with_a_body_is_still_a_keepalive_on_anthropic() {
        let mut stream = RichStream::for_kind(ProviderKind::Anthropic);
        stream
            .accept(
                SseFrame::named(
                    "ping",
                    r#"{"type":"error","error":{"type":"api_error","message":"not real"}}"#,
                ),
                &mut |_| {},
            )
            .expect("a ping's body is never read, whatever it contains");
    }

    /// An unnamed empty frame is the SDK's no-name no-branch case and this
    /// port's keep-alive. Inside the parser this was previously unreachable —
    /// the transport seam classified it away.
    #[test]
    fn an_unnamed_empty_frame_is_a_keepalive_inside_the_parser() {
        let mut stream = RichStream::for_kind(ProviderKind::Anthropic);
        stream
            .accept(SseFrame::unnamed(""), &mut |_| {})
            .expect("an unnamed empty frame is a keep-alive");
    }

    /// A parsed Anthropic name with no body is a truncated event
    /// (`JSON.parse('')` throws in the `:30-54` branches). Asserted at the
    /// parser level: before the consolidation, `accept` could not see the name
    /// and reported `invalid provider SSE JSON` for the same bytes.
    #[test]
    fn a_truncated_named_message_start_is_an_error_inside_the_parser() {
        let mut stream = RichStream::for_kind(ProviderKind::Anthropic);
        let error = stream
            .accept(SseFrame::named("message_start", ""), &mut |_| {})
            .unwrap_err();
        assert!(
            error.to_string().contains("truncated provider SSE event")
                && error.to_string().contains("message_start"),
            "the truncation was not reported with its name: {error}"
        );
    }

    /// The compat readers never read `event:` names
    /// (`openaiCompat.ts:345-351` collects `data:` lines only), so a name
    /// cannot make their wires strict: an empty body under a parsed Anthropic
    /// name is still just a skip there.
    #[test]
    fn a_named_empty_frame_is_skipped_on_compat_wires() {
        let mut stream = RichStream::for_kind(ProviderKind::OpenAiChat);
        stream
            .accept(SseFrame::named("message_start", ""), &mut |_| {})
            .expect("compat wires skip empty bodies under any name");
    }

    /// An event arriving after the protocol's completion marker is a stream
    /// that kept talking past its own end — the interruption guard both
    /// readers apply. The frames are the minimal honest Anthropic turn: the
    /// `message_stop` handler requires a preceding stop reason
    /// (`Anthropic stream missing stop_reason`).
    #[test]
    fn an_event_after_the_completion_marker_is_rejected() {
        let mut stream = RichStream::for_kind(ProviderKind::Anthropic);
        for frame in [
            SseFrame::named(
                "message_start",
                r#"{"type":"message_start","message":{"id":"m","role":"assistant","content":[],"usage":{"input_tokens":1,"output_tokens":0}}}"#,
            ),
            SseFrame::named(
                "content_block_start",
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            ),
            SseFrame::named(
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#,
            ),
            SseFrame::named(
                "message_delta",
                r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
            ),
            SseFrame::named("message_stop", r#"{"type":"message_stop"}"#),
        ] {
            stream.accept(frame, &mut |_| {}).unwrap();
        }
        let error = stream
            .accept(
                SseFrame::named(
                    "content_block_delta",
                    r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"late"}}"#,
                ),
                &mut |_| {},
            )
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("provider sent an event after stream completion"),
            "the post-completion event was not rejected: {error}"
        );
    }

    /// An `event: error` frame carries the name to `RichStream` end to end
    /// through the real decoder: the wire bytes are SSE, and the failure must
    /// surface from the parser that consumed them.
    #[test]
    fn a_wire_shaped_error_frame_fails_the_stream_through_the_decoder() {
        use super::super::{FrameSource, ProviderKind as Kind};
        let mut decoder = FrameSource::for_kind(Kind::Anthropic);
        let frames = decoder
            .push(b"event: error\ndata: {\"detail\":\"nope\"}\n\n")
            .unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].event.as_deref(), Some("error"));
        let mut stream = RichStream::for_kind(Kind::Anthropic);
        let error = stream
            .accept(frames.into_iter().next().unwrap(), &mut |_| {})
            .unwrap_err();
        assert!(
            error.to_string().contains("provider SSE error"),
            "the decoder-committed error frame was not honoured: {error}"
        );
    }

    /// Legacy `getBedrockRegionPrefix` / `applyBedrockRegionPrefix` /
    /// `extractModelIdFromArn` / `isFoundationModel`
    /// (`src/utils/model/bedrock.ts:181-265`) and the agent inheritance rule
    /// (`src/utils/model/agent.ts:59-68`), byte-checked against the legacy
    /// probe (`.tmp-r96-probe.mjs`): same inputs, same outputs.
    #[test]
    fn bedrock_region_prefix_helpers_match_legacy() {
        assert_eq!(
            bedrock_region_prefix("eu.anthropic.claude-sonnet-4-5-20250929-v1:0"),
            Some("eu")
        );
        assert_eq!(
            bedrock_region_prefix("us.anthropic.claude-3-7-sonnet-20250219-v1:0"),
            Some("us")
        );
        assert_eq!(
            bedrock_region_prefix(
                "arn:aws:bedrock:ap-northeast-2:123:inference-profile/global.anthropic.claude-opus-4-6-v1"
            ),
            Some("global")
        );
        assert_eq!(
            bedrock_region_prefix("anthropic.claude-3-5-sonnet-20241022-v2:0"),
            None
        );
        assert_eq!(bedrock_region_prefix("claude-sonnet-4-5-20250929"), None);
        assert_eq!(
            bedrock_region_prefix(
                "arn:aws:bedrock:us-east-1:123:foundation-model/anthropic.claude-sonnet-4-5-v1:0"
            ),
            None
        );
        assert_eq!(
            bedrock_region_prefix(
                "arn:aws:bedrock:us-east-1:123:inference-profile/apac.anthropic.claude-sonnet-4-5-v1:0"
            ),
            Some("apac")
        );
        assert_eq!(
            bedrock_apply_region_prefix("us.anthropic.claude-sonnet-4-5-v1:0", "eu"),
            "eu.anthropic.claude-sonnet-4-5-v1:0"
        );
        assert_eq!(
            bedrock_apply_region_prefix("anthropic.claude-sonnet-4-5-v1:0", "eu"),
            "eu.anthropic.claude-sonnet-4-5-v1:0"
        );
        assert_eq!(
            bedrock_apply_region_prefix("claude-sonnet-4-5-20250929", "eu"),
            "claude-sonnet-4-5-20250929"
        );
        assert_eq!(
            bedrock_extract_model_id_from_arn(
                "arn:aws:bedrock:us-east-1:123:inference-profile/us.anthropic.claude-sonnet-4-6-v1"
            ),
            "us.anthropic.claude-sonnet-4-6-v1"
        );
        assert_eq!(
            bedrock_extract_model_id_from_arn("us.anthropic.claude-sonnet-4-6-v1"),
            "us.anthropic.claude-sonnet-4-6-v1"
        );
        assert_eq!(
            bedrock_extract_model_id_from_arn("arn:aws:bedrock:us-east-1:123"),
            "arn:aws:bedrock:us-east-1:123"
        );
        assert!(bedrock_is_foundation_model(
            "anthropic.claude-sonnet-4-5-v1:0"
        ));
        assert!(!bedrock_is_foundation_model("claude-sonnet-4-5-20250929"));
        // Inheritance: non-Bedrock-format resolved ids pass through (legacy
        // `applyBedrockRegionPrefix` returns first-party ids as-is); a spec
        // that already carries its own prefix wins over the parent's.
        assert_eq!(
            bedrock_inherit_parent_region_prefix(
                "claude-sonnet-4-6",
                "sonnet",
                Some("eu"),
                ProviderKind::Bedrock
            ),
            "claude-sonnet-4-6"
        );
        assert_eq!(
            bedrock_inherit_parent_region_prefix(
                "us.anthropic.claude-sonnet-4-5-v1:0",
                "us.anthropic.claude-sonnet-4-5-v1:0",
                Some("eu"),
                ProviderKind::Bedrock
            ),
            "us.anthropic.claude-sonnet-4-5-v1:0"
        );
        assert_eq!(
            bedrock_inherit_parent_region_prefix(
                "anthropic.claude-sonnet-4-5-v1:0",
                "sonnet",
                Some("eu"),
                ProviderKind::Bedrock
            ),
            "eu.anthropic.claude-sonnet-4-5-v1:0"
        );
        assert_eq!(
            bedrock_inherit_parent_region_prefix(
                "anthropic.claude-sonnet-4-5-v1:0",
                "sonnet",
                Some("eu"),
                ProviderKind::Vertex
            ),
            "anthropic.claude-sonnet-4-5-v1:0"
        );
    }

    #[test]
    fn bedrock_agent_routes_do_not_invent_a_model_for_an_unmapped_tier() {
        let routes = crate::model_tiers::AgentModelRoutes::default();
        let parent = "eu.anthropic.parent-deployment";
        for tier in crate::model_tiers::ModelTier::ALL {
            assert_eq!(routes.resolve_tier(tier, parent).unwrap(), parent);
        }
        assert_eq!(
            routes
                .resolve(
                    Some("anthropic.child-deployment"),
                    parent,
                    ProviderKind::Bedrock,
                    false,
                )
                .unwrap(),
            "eu.anthropic.child-deployment"
        );
        assert_eq!(
            routes
                .resolve(
                    Some("us.anthropic.own-region"),
                    parent,
                    ProviderKind::Bedrock,
                    false,
                )
                .unwrap(),
            "us.anthropic.own-region"
        );
    }
}

#[cfg(test)]
mod model_catalog_differential_tests {
    use super::*;

    const IDS: &[&str] = &[
        "claude-opus-4-6",
        "claude-opus-4-6-20260101",
        "claude-opus-4-6[1m]",
        "claude-sonnet-4-6",
        "claude-opus-4-5-20251101",
        "claude-sonnet-4-5-20250929",
        "claude-sonnet-4-20250514",
        "claude-opus-4-1-20250805",
        "claude-opus-4-20250514",
        "claude-haiku-4-5-20251001",
        "claude-3-7-sonnet-20250219",
        "claude-3-5-sonnet-20241022",
        "claude-3-5-haiku-20241022",
        "claude-3-opus-20240229",
        "claude-3-sonnet-20240229",
        "claude-3-haiku-20240307",
        "us.anthropic.claude-opus-4-6-v1:0",
        "claude-sonnet-4-5@20250929",
    ];

    #[test]
    fn effort_matches_the_legacy_heuristic_for_shipped_ids() {
        let catalog = crate::model_catalog::ModelCatalog::builtin();
        for kind in [
            ProviderKind::Anthropic,
            ProviderKind::Bedrock,
            ProviderKind::Vertex,
        ] {
            for id in IDS {
                let descriptor = catalog.lookup_known(id, kind).unwrap();
                assert_eq!(
                    descriptor.capabilities.effort,
                    supports_effort_legacy(id, kind),
                    "{id} {kind:?}"
                );
            }
        }
        for id in [
            "gpt-4o",
            "gpt-4o-mini",
            "gpt-4.1",
            "gpt-4-turbo",
            "gpt-5.4",
            "o3-mini",
        ] {
            for kind in [ProviderKind::OpenAiChat, ProviderKind::OpenAiResponses] {
                let descriptor = catalog.lookup_known(id, kind).unwrap();
                assert_eq!(
                    descriptor.capabilities.effort,
                    supports_effort_legacy(id, kind),
                    "{id} {kind:?}"
                );
            }
        }
    }

    #[test]
    fn thinking_profile_matches_the_legacy_heuristic_for_shipped_ids() {
        let catalog = crate::model_catalog::ModelCatalog::builtin();
        for kind in [
            ProviderKind::Anthropic,
            ProviderKind::Bedrock,
            ProviderKind::Vertex,
        ] {
            let third_party = matches!(kind, ProviderKind::Bedrock | ProviderKind::Vertex);
            for id in IDS {
                let descriptor = catalog.lookup_known(id, kind).unwrap();
                let canonical = crate::api::canonical_model_name(id);
                assert_eq!(
                    descriptor.capabilities.thinking,
                    legacy_thinking_support(&canonical, third_party),
                    "{id} {kind:?}"
                );
                assert_eq!(
                    descriptor.capabilities.adaptive_thinking,
                    legacy_thinking_adaptive(&canonical, third_party),
                    "{id} {kind:?}"
                );
                assert_eq!(
                    descriptor.thinking_budget_upper,
                    legacy_upper(&canonical),
                    "{id} {kind:?}"
                );
            }
        }
        for id in ["gpt-4o", "gpt-5.4", "o3-mini"] {
            for kind in [ProviderKind::OpenAiChat, ProviderKind::OpenAiResponses] {
                let descriptor = catalog.lookup_known(id, kind).unwrap();
                let canonical = crate::api::canonical_model_name(id);
                assert_eq!(
                    descriptor.capabilities.thinking,
                    legacy_thinking_support(&canonical, false)
                );
                assert_eq!(
                    descriptor.capabilities.adaptive_thinking,
                    legacy_thinking_adaptive(&canonical, false)
                );
                assert_eq!(descriptor.thinking_budget_upper, 64_000);
            }
        }
    }

    fn legacy_upper(canonical: &str) -> u64 {
        if canonical.contains("opus-4-6") || canonical.contains("sonnet-4-6") {
            128_000
        } else if canonical.contains("opus-4-1")
            || (canonical.contains("opus-4") && !canonical.contains("opus-4-5"))
        {
            32_000
        } else {
            64_000
        }
    }
}
