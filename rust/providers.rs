//! Provider-specific JSON encoding and normalization. The HTTP layer never interprets rich frames.
use std::collections::BTreeMap;
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::{
    ContentBlock, InvalidProviderToolArguments, Message, ProviderTurn, RichEvent, RichMessage,
    RichOptions, SseFrame, SseFrameAction, TurnStatus, provider_sse_error, update_usage,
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
/// static API key (Bedrock `SigV4`, Vertex OAuth). The transport owns the HTTP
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
    fn turn(
        &self,
        response: &Value,
        workspace_root: Option<&std::path::Path>,
    ) -> Result<ProviderTurn>;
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
        (
            ProviderKind::OpenAiChat | ProviderKind::OpenAiResponses,
            "auto" | "none" | "required",
        ) => json!(value),
        (ProviderKind::OpenAiChat, name) => json!({"type":"function","function":{"name":name}}),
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

/// The Gemini rule, which is NOT the `OpenAI` rule: `src/services/api/geminiCompat.ts
/// :221-225` writes
/// `content: typeof block.content === 'string' ? block.content : block.content ?? ''`
/// — the array is passed through `UNstringified` as the `functionResponse.response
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
                        if content.iter().all(|c| c.get("type").and_then(Value::as_str) == Some("text")) {
                            block
                        } else {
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
                results.push(json!({"role":"tool","tool_call_id":result.id,"content":chat_tool_result(result, &mut content)}));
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
    let ordered_native = message
        .content
        .iter()
        .any(|block| matches!(block, ContentBlock::ResponsesReasoning(_)));
    for block in &message.content {
        if ordered_native
            && !matches!(block, ContentBlock::Text(_) | ContentBlock::Image(_))
            && !content.is_empty()
        {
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
/// [`ToolCall`]: [`push_call`] for the non-streaming path (Anthropic, `OpenAI`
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
fn normalize_provider_tool_input(
    name: &str,
    input: &Value,
    workspace_root: Option<&std::path::Path>,
) -> Value {
    match name {
        EDIT_TOOL_NAME => normalize_edit_input(input, workspace_root),
        WRITE_TOOL_NAME => normalize_write_input(input),
        _ => input.clone(),
    }
}

/// `FileEditTool.name` (`src/tools/FileEditTool/constants.ts:2`).
const EDIT_TOOL_NAME: &str = "Edit";
/// `FILE_WRITE_TOOL_NAME` (`src/tools/FileWriteTool/prompt.ts:3`).
const WRITE_TOOL_NAME: &str = "Write";

fn normalize_edit_input(input: &Value, workspace_root: Option<&std::path::Path>) -> Value {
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
    let Some(file_text) = read_for_edit_pre_pass(file_path, workspace_root) else {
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
    let lower = file_path.to_ascii_lowercase();
    lower.ends_with(".md") || lower.ends_with(".mdx")
}

/// Resolve a model-authored `file_path` the way legacy's `expandPath`
/// (`src/utils/path.ts:32-70`) does for the cases that can name a readable file:
/// a leading `~/`, otherwise absolute-or-relative-to-cwd. `expandPath` also
/// normalises separators, which is a no-op for a path that is about to be handed
/// to the OS unchanged.
fn pre_pass_path(
    file_path: &str,
    workspace_root: Option<&std::path::Path>,
) -> Option<std::path::PathBuf> {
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
    workspace_root
        .map(std::path::Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
        .map(|root| root.join(path))
}

/// The file's text in the view `readFileSyncWithMetadata` returns: encoding
/// detected from the bytes, decoded, then CRLF-normalised
/// (`src/utils/fileRead.ts:87-94`).
///
/// `Workspace::read_utf8` is the port's shared reader (encoding detection,
/// UTF-16LE/BE decoding, no silent replacement), so this delegates rather than
/// growing a second decoder. The same byte limit as the Edit tool ensures an
/// oversized file reaches that tool's normal size guard without this pre-pass
/// first reading and allocating its full contents.
///
/// `None` on any failure — missing file, directory, undecodable bytes — which is
/// legacy's `catch` returning the original input.
fn read_for_edit_pre_pass(
    file_path: &str,
    workspace_root: Option<&std::path::Path>,
) -> Option<String> {
    let path = pre_pass_path(file_path, workspace_root)?;
    let raw = crate::tools::Workspace::read_utf8(
        &path,
        crate::tools::MAX_EDIT_FILE_BYTES,
        EDIT_TOOL_NAME,
    )
    .ok()?;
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

#[cfg(test)]
mod edit_pre_pass_tests {
    use super::{normalize_edit_input, read_for_edit_pre_pass};

    #[test]
    fn edit_pre_pass_rejects_sparse_file_over_edit_limit() {
        let directory = tempfile::tempdir().expect("create file fixture");
        let path = directory.path().join("large.txt");
        let file = std::fs::File::create(&path).expect("create sparse file");
        file.set_len(crate::tools::MAX_EDIT_FILE_BYTES + 1)
            .expect("extend sparse file");

        assert!(
            read_for_edit_pre_pass(path.to_str().expect("temporary path is UTF-8"), None).is_none(),
            "oversized file must be rejected before the pre-pass reads its contents"
        );
    }

    #[test]
    fn edit_pre_pass_keeps_missing_file_fallback() {
        let directory = tempfile::tempdir().expect("create file fixture");
        let path = directory.path().join("missing.txt");

        assert!(
            read_for_edit_pre_pass(path.to_str().expect("temporary path is UTF-8"), None).is_none()
        );
    }

    #[test]
    fn edit_pre_pass_keeps_undecodable_file_fallback() {
        let directory = tempfile::tempdir().expect("create file fixture");
        let path = directory.path().join("binary.txt");
        std::fs::write(&path, [0xff]).expect("write undecodable file");

        assert!(
            read_for_edit_pre_pass(path.to_str().expect("temporary path is UTF-8"), None).is_none()
        );
    }

    #[test]
    fn edit_pre_pass_resolves_relative_paths_from_workspace_root() {
        let directory = tempfile::tempdir().expect("create workspace fixture");
        std::fs::write(directory.path().join("source.txt"), "<function_results>")
            .expect("write workspace file");
        let input = serde_json::json!({
            "file_path": "source.txt",
            "old_string": "<fnr>",
            "new_string": "<fnr> updated",
        });

        let normalized = normalize_edit_input(&input, Some(directory.path()));

        assert_eq!(normalized["old_string"], "<function_results>");
        assert_eq!(normalized["new_string"], "<function_results> updated");
    }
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
    field
        .as_str()
        .filter(|text| !text.trim().is_empty())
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
        Err(error)
            if error
                .downcast_ref::<InvalidProviderToolArguments>()
                .is_some_and(InvalidProviderToolArguments::is_incomplete_json) =>
        {
            Ok(())
        }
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

fn push_call(
    turn: &mut ProviderTurn,
    id: &str,
    name: &str,
    arguments: &Value,
    workspace_root: Option<&std::path::Path>,
) -> Result<()> {
    require_tool_object(arguments)?;
    require_tool_identity(id, name)?;
    if turn.tool_calls.iter().any(|c| c.id == id) {
        return Err(InvalidProviderToolArguments::invalid_identity().into());
    }
    let call = ToolCall {
        id: id.into(),
        name: name.into(),
        input: normalize_provider_tool_input(name, arguments, workspace_root),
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
/// `reasoning_content` is the canonical one (`DeepSeek`, vLLM, Qwen); `reasoning`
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
    workspace_root: Option<&std::path::Path>,
) -> Result<Option<Vec<(usize, ToolCall)>>> {
    let mut calls = Vec::new();
    let mut ids = std::collections::BTreeSet::new();
    let mut truncated = false;
    // Validate every member even when an earlier one was cut off. Otherwise
    // a malformed identity or non-EOF JSON sibling would disappear as a cut.
    let parts: Vec<_> = parts.collect::<Result<_>>()?;
    for (index, id, name, raw) in parts {
        if (!id.is_empty() && id.trim().is_empty()) || (!name.is_empty() && name.trim().is_empty())
        {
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
        if partial_identity {
            continue;
        }
        calls.push((
            index,
            ToolCall {
                id: id.into(),
                name: name.into(),
                input: normalize_provider_tool_input(name, &args, workspace_root),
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

fn supports_effort(model: &str, kind: ProviderKind, gates: &ThinkingGates) -> bool {
    // A deployment ID is opaque. Keep the operator's complete capability row
    // authoritative; without one, send the selected protocol field and let an
    // explicit provider rejection negotiate compatibility, not a model-name guess.
    gates.capability(model, kind, "effort").unwrap_or(true)
}

/// Shared with the transport's beta assembly. The legacy effort beta is also
/// enabled when effort itself is unset, so the presence of `output_config` is
/// not a sufficient header gate.
pub fn model_supports_effort_for_provider(model: &str, kind: ProviderKind) -> bool {
    supports_effort(model, kind, &ThinkingGates::from_env())
}

/// Resolve a selected level only against the connected deployment's explicit
/// contract. No built-in model family can suppress or reinterpret its effort.
fn applied_effort<'a>(
    model: &str,
    kind: ProviderKind,
    effort: &'a str,
    gates: &ThinkingGates,
) -> &'a str {
    match effort {
        "xhigh" if !supports_xhigh_effort(model, kind, gates) => "high",
        "max" if supports_max_effort(model, kind, gates) => "max",
        "max" if supports_xhigh_effort(model, kind, gates) => "xhigh",
        "max" => "high",
        _ => effort,
    }
}

fn supports_xhigh_effort(model: &str, kind: ProviderKind, gates: &ThinkingGates) -> bool {
    supports_effort(model, kind, gates)
        && gates
            .capability(model, kind, "xhigh_effort")
            .unwrap_or(true)
}

fn supports_max_effort(model: &str, kind: ProviderKind, gates: &ThinkingGates) -> bool {
    supports_effort(model, kind, gates)
        && gates.capability(model, kind, "max_effort").unwrap_or(true)
}

pub(super) fn request_effort_level<'a>(model: &str, kind: ProviderKind, level: &'a str) -> &'a str {
    applied_effort(model, kind, level, &ThinkingGates::from_env())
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
    let (_, switch_only) = super::chat_effort::chat_effort_wire(kind, host)
        // An invalid `CODENESS_CHAT_EFFORT_MODE` already fails client
        // construction (`GatewaySupport::for_client`), so this fallback is
        // unreachable in a running session; treating it as a gateway keeps the
        // picker from hiding a level on a settings typo.
        .unwrap_or_default();
    let gates = ThinkingGates::from_env();
    !switch_only
        && kind != ProviderKind::Gemini
        && (model_supports_max_effort_for_provider(model, kind)
            || supports_xhigh_effort(model, kind, &gates))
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
    if kind == ProviderKind::OpenAiResponses {
        // Responses never reserves a fixed token budget, including on retries.
        return Ok(None);
    }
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
                Some(tokens) if tokens <= 0 => Some(ThinkingIntent::Disabled),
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
    if gates.capability(model, kind, "thinking") == Some(false) {
        return Ok(None);
    }
    // Thinking is a wire/deployment contract, not a family-name heuristic.
    // Adaptive intent never invents a fixed budget from a built-in model table.
    let adaptive = gates
        .capability(model, kind, "adaptive_thinking")
        .unwrap_or(true);
    if adaptive && !gates.disable_adaptive {
        return Ok(Some(json!({"type":"adaptive"})));
    }
    let ThinkingIntent::Budget(budget) = intent else {
        bail!(
            "connected model {model} has adaptive thinking disabled; explicitly configure a thinking budget for a budget-based endpoint, or enable adaptive thinking"
        );
    };
    if gates.capability(model, kind, "adaptive_only") == Some(true) {
        bail!(
            "connected model {model} declares adaptive-only thinking and cannot accept a legacy thinking budget"
        );
    }
    let cap = max_tokens
        .checked_sub(1)
        .context("thinking requires positive max_tokens")?;
    Ok(Some(
        json!({"type":"enabled","budget_tokens":budget.min(u64::from(cap)).max(1)}),
    ))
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
            .or(match intent {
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
            Some(level @ ("xhigh" | "max")) => Some(
                match applied_effort(model, ProviderKind::OpenAiChat, level, gates) {
                    "max" => "max",
                    "xhigh" => "xhigh",
                    _ => "high",
                },
            ),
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

// Responses uses named effort. The Messages adaptive-thinking gate can require
// a numeric budget that the standard Responses encoder has already removed.
fn responses_level<'a>(
    model: &str,
    effort: Option<&'a str>,
    intent: Option<ThinkingIntent>,
    gates: &ThinkingGates,
) -> Option<&'a str> {
    let kind = ProviderKind::OpenAiResponses;
    if matches!(intent, None | Some(ThinkingIntent::Disabled))
        || !supports_effort(model, kind, gates)
    {
        return None;
    }
    match effort {
        None | Some("none") => None,
        Some(n) if n.parse::<i64>().is_ok() => Some("high"),
        Some(level) => Some(applied_effort(model, kind, level, gates)),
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
    if kind == ProviderKind::OpenAiResponses {
        return Ok(match responses_level(model, effort, intent, &gates) {
            Some(level) => E::Requested(level.into()),
            None if effort == Some("none") || matches!(intent, Some(ThinkingIntent::Disabled)) => {
                E::Off
            }
            None if effort.is_some() => E::Unavailable,
            None => E::Auto,
        });
    }
    let thinking = thinking_parameters(model, kind, max_tokens, intent, &gates)?;
    Ok(match kind {
        ProviderKind::Gemini if effort == Some("none") || thinking.is_none() => E::Off,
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
        } else if m.role == "assistant"
            && m.content.iter().all(is_thinking_block)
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
    if let Some(last) = rest.last_mut().filter(|last| last["role"] == "assistant")
        && let Some(blocks) = last["content"].as_array_mut()
    {
        while blocks.last().is_some_and(|block| {
            matches!(
                block["type"].as_str(),
                Some("thinking" | "redacted_thinking")
            )
        }) {
            blocks.pop();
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
    fn turn(
        &self,
        response: &Value,
        workspace_root: Option<&std::path::Path>,
    ) -> Result<ProviderTurn> {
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
                    workspace_root,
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
    fn turn(
        &self,
        response: &Value,
        workspace_root: Option<&std::path::Path>,
    ) -> Result<ProviderTurn> {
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
            if let Some(batch) = chat_tool_batch(parts, output_cut, workspace_root)? {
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
        if let Some(level) = responses_level(model, effort, intent, &gates) {
            body["reasoning"] = json!({"effort":level,"summary":"auto"});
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
    fn turn(
        &self,
        response: &Value,
        workspace_root: Option<&std::path::Path>,
    ) -> Result<ProviderTurn> {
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
                    let raw = item["arguments"]
                        .as_str()
                        .ok_or_else(InvalidProviderToolArguments::invalid_field)?;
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
                        workspace_root,
                    )?;
                }
                "reasoning" => {
                    turn.content.push(ContentBlock::ResponsesReasoning(
                        super::ResponsesReasoningItem::received(item)?,
                    ));
                }
                other => bail!("unsupported Responses output item: {other}"),
            }
        }
        turn.stop_reason = Some(responses_stop_reason(saw_tool_call).into());
        super::responses_reasoning::validate_received_turn(&turn)?;
        Ok(turn)
    }
}

#[cfg(test)]
mod responses_effort_tests {
    use super::{
        ProviderAdapter, ProviderKind, Responses, RichMessage, RichOptions,
        effective_thinking_budget, effort_report,
    };
    use crate::api::EffortReport;
    use crate::env_guard::EnvGuard;
    use serde_json::json;

    #[test]
    fn responses_ignores_messages_budget_requirement() {
        let _env = EnvGuard::set_multiple(&[
            ("CLAUDE_CODE_DISABLE_ADAPTIVE_THINKING", "1"),
            ("CLAUDE_CODE_DISABLE_THINKING", "0"),
            ("CLAUDE_CODE_MODEL_CAPABILITIES", "limited=thinking,effort"),
            ("MAX_THINKING_TOKENS", ""),
        ]);
        let kind = ProviderKind::OpenAiResponses;
        let messages = [RichMessage::user("test")];
        let high = EffortReport::Requested("high".into());
        for (model, mode, effort, expected) in [
            // ApiClient::request_options strips the numeric budget but retains enabled.
            ("connected-model", "enabled", None, EffortReport::Auto),
            ("connected-model", "enabled", Some("high"), high.clone()),
            ("limited", "adaptive", Some("max"), high),
            ("limited", "disabled", Some("high"), EffortReport::Off),
            ("limited", "adaptive", Some("none"), EffortReport::Off),
        ] {
            let options = RichOptions {
                thinking_mode: Some(mode.into()),
                reasoning_effort: effort.map(str::to_owned),
                ..Default::default()
            };
            let body = Responses
                .rich_body(model, 4096, &messages, &options, false)
                .unwrap();
            let reasoning = expected
                .requested_level()
                .map(|level| json!({"effort":level,"summary":"auto"}));
            assert_eq!(body.get("reasoning"), reasoning.as_ref());
            assert!(body.get("thinking").is_none());
            assert_eq!(
                effort_report(kind, model, 4096, &options, false).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn responses_retry_does_not_reserve_a_messages_budget() {
        let _env = EnvGuard::set_multiple(&[
            ("CLAUDE_CODE_DISABLE_ADAPTIVE_THINKING", "1"),
            ("CLAUDE_CODE_DISABLE_THINKING", "0"),
            ("CLAUDE_CODE_MODEL_CAPABILITIES", ""),
        ]);
        let options = RichOptions {
            thinking_mode: Some("enabled".into()),
            thinking_budget_tokens: Some(8192),
            ..Default::default()
        };
        let budget = |kind| effective_thinking_budget(kind, "connected-model", 4096, &options);
        assert_eq!(budget(ProviderKind::OpenAiResponses).unwrap(), None);
        assert_eq!(budget(ProviderKind::Anthropic).unwrap(), Some(4095));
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
    fn turn(
        &self,
        response: &Value,
        workspace_root: Option<&std::path::Path>,
    ) -> Result<ProviderTurn> {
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
                    push_call(
                        &mut turn,
                        &format!("toolu_gemini_{counter}"),
                        name,
                        &args,
                        workspace_root,
                    )?;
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
    fn turn(
        &self,
        response: &Value,
        workspace_root: Option<&std::path::Path>,
    ) -> Result<ProviderTurn> {
        ANTHROPIC.turn(response, workspace_root)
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
    fn turn(
        &self,
        response: &Value,
        workspace_root: Option<&std::path::Path>,
    ) -> Result<ProviderTurn> {
        ANTHROPIC.turn(response, workspace_root)
    }
}

/// Stateful parser for one SSE response. Only a protocol completion event commits the turn.
pub struct RichStream {
    kind: ProviderKind,
    workspace_root: Option<std::path::PathBuf>,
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
    let nested_kind = error
        .pointer("/type")
        .and_then(Value::as_str)
        .or_else(|| error.pointer("/code").and_then(Value::as_str));
    // Responses SSE uses an ErrorEvent with an outer code field. Keep the
    // existing nested error type/code untouched and normalize only this shape.
    let kind = nested_kind
        .or_else(|| {
            value
                .get("code")
                .and_then(Value::as_str)
                .map(normalize_provider_error_kind)
        })
        .unwrap_or("provider_error");
    format!(
        "provider SSE error: {}",
        json!({"error": {"type": kind, "message": message}})
    )
}

fn normalize_provider_error_kind(kind: &str) -> &str {
    match kind {
        "server_error" => "api_error",
        "rate_limit_exceeded" => "rate_limit_error",
        _ => kind,
    }
}

#[cfg(test)]
mod provider_error_envelope_tests {
    use super::provider_error_envelope;
    use crate::api::{ProviderErrorKind, RetryableErrorKind};
    use serde_json::{Value, json};

    fn envelope(value: Value) -> Value {
        serde_json::from_str(
            provider_error_envelope(&value)
                .strip_prefix("provider SSE error: ")
                .expect("error envelope prefix"),
        )
        .expect("valid normalized provider error")
    }

    #[test]
    fn responses_outer_code_survives_normalization() {
        for (code, expected_type) in [
            ("overloaded_error", "overloaded_error"),
            ("server_error", "api_error"),
            ("rate_limit_exceeded", "rate_limit_error"),
            ("invalid_request_error", "invalid_request_error"),
        ] {
            let error = envelope(json!({
                "type": "error",
                "code": code,
                "message": "provider message",
            }));
            assert_eq!(error["error"]["type"], expected_type);
            assert_eq!(error["error"]["message"], "provider message");
        }
    }

    #[test]
    fn responses_outer_codes_reach_the_live_stream_classifier() {
        for (code, expected) in [
            (
                "overloaded_error",
                ProviderErrorKind::Retryable(RetryableErrorKind::Overloaded),
            ),
            (
                "server_error",
                ProviderErrorKind::Retryable(RetryableErrorKind::Server),
            ),
            (
                "rate_limit_exceeded",
                ProviderErrorKind::Retryable(RetryableErrorKind::RateLimited),
            ),
        ] {
            let frame = json!({
                "type": "error",
                "code": code,
                "message": "provider message",
            });
            let raw_frame = frame.to_string();
            let mut stream = super::RichStream::for_kind(super::ProviderKind::OpenAiResponses);
            let error = stream
                .accept(crate::api::SseFrame::unnamed(&raw_frame), &mut |_| {})
                .expect_err("provider error frame must fail the stream");
            assert_eq!(
                crate::api::classify_stream_error_text(&error.to_string()),
                expected,
                "Responses code {code}"
            );
            if code == "overloaded_error" {
                assert!(crate::api::SseFrame::unnamed(&raw_frame).is_overload());
            }
        }

        let fatal = json!({
            "type": "error",
            "code": "invalid_request_error",
            "message": "invalid request",
        });
        assert_eq!(
            crate::api::classify_stream_error_text(&provider_error_envelope(&fatal)),
            ProviderErrorKind::Protocol(crate::api::ProtocolErrorKind::MalformedSse)
        );
    }

    #[test]
    fn nested_provider_kind_precedes_unrelated_outer_code() {
        let error = envelope(json!({
            "type": "error",
            "code": "invalid_request_error",
            "error": {"type": "overloaded_error", "message": "busy"},
            "message": "outer message",
        }));
        assert_eq!(error["error"]["type"], "overloaded_error");
        assert_eq!(error["error"]["message"], "busy");
    }

    #[test]
    fn existing_nested_provider_codes_are_not_rewritten() {
        for code in ["server_error", "rate_limit_exceeded"] {
            let error = envelope(json!({
                "error": {"code": code, "message": "provider message"},
                "code": "invalid_request_error",
            }));
            assert_eq!(error["error"]["type"], code);
        }
    }

    #[test]
    fn responses_summary_stream_is_separate_from_private_reasoning_deltas() {
        let mut stream = super::RichStream::for_kind(super::ProviderKind::OpenAiResponses);
        let mut events = Vec::new();
        let summary = serde_json::json!({
            "type": "response.reasoning_summary_text.delta",
            "output_index": 0,
            "summary_index": 0,
            "delta": "Reviewing the task requirements."
        });
        stream
            .accept(
                crate::api::SseFrame {
                    event: Some("response.reasoning_summary_text.delta".into()),
                    data: summary.to_string(),
                },
                &mut |event| events.push(event),
            )
            .unwrap();
        assert!(events.iter().any(|event| matches!(
            event,
            crate::api::RichEvent::ReasoningSummary(text)
                if text == "Reviewing the task requirements."
        )));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, crate::api::RichEvent::Reasoning(_)))
        );

        let reasoning = serde_json::json!({
            "type": "response.reasoning_text.delta",
            "output_index": 0,
            "content_index": 0,
            "delta": "private reasoning text"
        });
        stream
            .accept(
                crate::api::SseFrame {
                    event: Some("response.reasoning_text.delta".into()),
                    data: reasoning.to_string(),
                },
                &mut |event| events.push(event),
            )
            .unwrap();
        assert!(events.iter().any(|event| matches!(
            event,
            crate::api::RichEvent::Reasoning(text) if text == "private reasoning text"
        )));
    }
}

#[cfg(test)]
mod responses_terminal_reasoning_tests {
    use super::*;

    fn accept(stream: &mut RichStream, value: Value) -> Result<()> {
        stream.accept(SseFrame::unnamed(&value.to_string()), &mut |_| {})
    }

    fn opened_reasoning() -> Value {
        json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {
                "type": "reasoning",
                "id": "rs_terminal_fixture",
                "status": "in_progress",
                "summary": []
            }
        })
    }

    fn completed_reasoning() -> Value {
        json!({
            "type": "reasoning",
            "id": "rs_terminal_fixture",
            "status": "completed",
            "encrypted_content": "opaque-terminal-fixture",
            "summary": []
        })
    }

    fn completed_answer() -> Value {
        json!({
            "type": "message",
            "id": "msg_terminal_fixture",
            "status": "completed",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "answer"}]
        })
    }

    fn terminal_without_output() -> Value {
        json!({
            "type": "response.completed",
            "response": {"id": "resp_terminal_fixture", "status": "completed"}
        })
    }

    #[test]
    fn completed_response_rejects_missing_native_reasoning_after_open_or_delta() {
        for opening in [
            opened_reasoning(),
            json!({
                "type": "response.reasoning_summary_text.delta",
                "output_index": 0,
                "summary_index": 0,
                "delta": "synthetic summary"
            }),
            json!({
                "type": "response.reasoning_text.delta",
                "output_index": 0,
                "content_index": 0,
                "delta": "synthetic reasoning"
            }),
        ] {
            let mut stream = RichStream::for_kind(ProviderKind::OpenAiResponses);
            accept(&mut stream, opening).expect("reasoning start");
            accept(
                &mut stream,
                json!({
                    "type": "response.output_item.done",
                    "output_index": 1,
                    "item": completed_answer()
                }),
            )
            .expect("completed answer");
            accept(&mut stream, terminal_without_output()).expect("terminal event");
            let error = stream.finish().expect_err("missing native state must fail");
            assert!(error.is::<super::super::responses_reasoning::ResponsesProtocolError>());
            assert_eq!(
                error.to_string(),
                "Responses completed response omitted a streamed reasoning item"
            );
        }
    }

    #[test]
    fn completed_native_items_replay_when_terminal_omits_output() {
        let mut stream = RichStream::for_kind(ProviderKind::OpenAiResponses);
        accept(&mut stream, opened_reasoning()).expect("reasoning start");
        for (index, item) in [completed_reasoning(), completed_answer()]
            .into_iter()
            .enumerate()
        {
            accept(
                &mut stream,
                json!({
                    "type": "response.output_item.done",
                    "output_index": index,
                    "item": item
                }),
            )
            .expect("completed item");
        }
        accept(&mut stream, terminal_without_output()).expect("terminal event");
        let turn = stream.finish().expect("complete native state");
        assert_eq!(turn.status, TurnStatus::Completed);
        assert!(
            matches!(&turn.content[0], ContentBlock::ResponsesReasoning(item) if item.id() == Some("rs_terminal_fixture"))
        );
        assert_eq!(turn.text(), "answer");
    }

    #[test]
    fn terminal_snapshot_can_supply_the_native_item_without_done_event() {
        let mut stream = RichStream::for_kind(ProviderKind::OpenAiResponses);
        accept(&mut stream, opened_reasoning()).expect("reasoning start");
        accept(
            &mut stream,
            json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_terminal_fixture",
                    "status": "completed",
                    "output": [completed_reasoning(), completed_answer()]
                }
            }),
        )
        .expect("terminal snapshot");
        let turn = stream.finish().expect("complete native state");
        assert_eq!(turn.status, TurnStatus::Completed);
        assert!(
            matches!(&turn.content[0], ContentBlock::ResponsesReasoning(item) if item.id() == Some("rs_terminal_fixture"))
        );
        assert_eq!(turn.text(), "answer");
    }

    #[test]
    fn text_only_terminal_without_output_keeps_completed_text() {
        let mut stream = RichStream::for_kind(ProviderKind::OpenAiResponses);
        accept(
            &mut stream,
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": completed_answer()
            }),
        )
        .expect("completed answer");
        accept(&mut stream, terminal_without_output()).expect("terminal event");
        let turn = stream.finish().expect("text-only completed turn");
        assert_eq!(turn.status, TurnStatus::Completed);
        assert_eq!(turn.text(), "answer");
    }
}

fn validate_responses_completed_snapshot(previous: &Value, snapshot: &Value) -> Result<()> {
    let previous = previous.as_object().ok_or_else(|| {
        super::responses_reasoning::protocol_error(
            "Responses completed output item is not an object",
        )
    })?;
    if !snapshot.is_object()
        || previous
            .iter()
            .any(|(key, value)| snapshot.get(key) != Some(value))
    {
        return Err(super::responses_reasoning::protocol_error(
            "Responses terminal output conflicts with a completed output item",
        ));
    }
    Ok(())
}

fn validate_responses_terminal_manifest(
    completed: &BTreeMap<u64, Value>,
    response: &Value,
) -> Result<()> {
    let Some(output) = response.get("output") else {
        return Ok(());
    };
    let output = output.as_array().ok_or_else(|| {
        super::responses_reasoning::protocol_error(
            "Responses terminal output must be an array when present",
        )
    })?;
    for (ordinal, previous) in completed {
        let snapshot = usize::try_from(*ordinal)
            .ok()
            .and_then(|ordinal| output.get(ordinal))
            .ok_or_else(|| {
                super::responses_reasoning::protocol_error(
                    "Responses terminal output omitted a completed output item",
                )
            })?;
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
        Self::for_workspace(kind, None)
    }
    pub fn for_workspace(kind: ProviderKind, workspace_root: Option<&std::path::Path>) -> Self {
        Self {
            kind,
            workspace_root: workspace_root.map(std::path::Path::to_path_buf),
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
                ResponsesTextKind::Summary => {
                    self.thinking_parts
                        .entry(key)
                        .or_default()
                        .thinking
                        .push_str(delta);
                    self.reasoning_summary_event(delta, emit);
                }
                ResponsesTextKind::Reasoning => {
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
        self.responses_item_kind(
            output_index,
            item["type"]
                .as_str()
                .context("missing Responses item type")?,
        )?;
        if item["type"] == "reasoning" {
            let received = super::ResponsesReasoningItem::received(item)?;
            if let Some(id) = received.id() {
                if self
                    .responses_identities
                    .get(&output_index)
                    .is_some_and(|previous| previous != id)
                {
                    bail!("Responses reasoning identity changed");
                }
                if self
                    .responses_identities
                    .iter()
                    .any(|(index, previous)| *index != output_index && previous == id)
                {
                    bail!("duplicate Responses reasoning identity");
                }
                self.responses_identities
                    .insert(output_index, id.to_owned());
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
        if self
            .tool_parts
            .iter()
            .any(|(other, part)| *other != key && part.id == id)
        {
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
                arguments
                    .as_str()
                    .ok_or_else(InvalidProviderToolArguments::invalid_field)?,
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
        if self
            .responses_kinds
            .get(&output_index)
            .is_some_and(|previous| previous != kind)
        {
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
        let output = output
            .as_array()
            .context("Responses terminal output must be an array when present")?;
        validate_responses_tool_identities(output)?;
        for (ordinal, key) in &self.tool_slots {
            let item = output
                .get(*ordinal)
                .filter(|item| item["type"] == "function_call")
                .ok_or_else(|| {
                    super::responses_reasoning::protocol_error(
                        "Responses terminal output omitted a streamed tool call",
                    )
                })?;
            if let Some(part) = self.tool_parts.get(key) {
                if (!part.id.is_empty() && item["call_id"] != part.id)
                    || (!part.name.is_empty() && item["name"] != part.name)
                    || !item["arguments"]
                        .as_str()
                        .is_some_and(|arguments| arguments.starts_with(&part.args))
                {
                    return Err(super::responses_reasoning::protocol_error(
                        "Responses terminal output conflicts with a streamed tool call",
                    ));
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
            let part = usize::try_from(*ordinal)
                .ok()
                .and_then(|ordinal| output.get(ordinal))
                .filter(|item| item["type"] == "message")
                .and_then(|item| item["content"].as_array())
                .and_then(|parts| {
                    usize::try_from(*part_index)
                        .ok()
                        .and_then(|index| parts.get(index))
                });
            if !part.is_some_and(|part| {
                part["type"] == "output_text"
                    && part["text"]
                        .as_str()
                        .is_some_and(|snapshot| snapshot.starts_with(text))
            }) {
                return Err(super::responses_reasoning::protocol_error(
                    "Responses terminal output omitted or changed streamed answer content",
                ));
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

    fn reasoning_summary_event(&mut self, text: &str, emit: &mut impl FnMut(RichEvent)) {
        if !self.first_token {
            self.first_token = true;
            emit(RichEvent::FirstToken);
        }
        self.emitted = true;
        emit(RichEvent::ReasoningSummary(text.into()));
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
                                    return Err(
                                        InvalidProviderToolArguments::invalid_identity().into()
                                    );
                                }
                                self.anthropic_block_types.insert(i, "tool_use");
                                self.tool_delta(i, Some(id), Some(name), "", emit)?;
                                self.tool_parts.get_mut(&i).unwrap().initial_input =
                                    Some(b["input"].clone());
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
                        let i = value["index"]
                            .as_u64()
                            .ok_or_else(InvalidProviderToolArguments::invalid_block_update)?
                            as usize;
                        let d = &value["delta"];
                        let expected = match d["type"].as_str() {
                            Some("text_delta") => "text",
                            Some("input_json_delta") => "tool_use",
                            Some("thinking_delta" | "signature_delta") => "thinking",
                            _ => {
                                return Err(
                                    InvalidProviderToolArguments::invalid_block_update().into()
                                );
                            }
                        };
                        self.require_anthropic_delta_block(i, expected)?;
                        match d["type"].as_str().unwrap_or("") {
                            "text_delta" => self.text(
                                i,
                                d["text"].as_str().ok_or_else(
                                    InvalidProviderToolArguments::invalid_block_update,
                                )?,
                                emit,
                            ),
                            "input_json_delta" => {
                                self.tool_delta(
                                    i,
                                    None,
                                    None,
                                    d["partial_json"]
                                        .as_str()
                                        .ok_or_else(InvalidProviderToolArguments::invalid_field)?,
                                    emit,
                                )?;
                                // An explicitly streamed empty document is not
                                // the absence of argument deltas. The start
                                // object's zero-argument default applies only
                                // when no delta event arrived at all.
                                self.tool_parts.get_mut(&i).unwrap().saw_argument_delta = true;
                            }
                            "thinking_delta" => {
                                let t = d["thinking"].as_str().ok_or_else(
                                    InvalidProviderToolArguments::invalid_block_update,
                                )?;
                                // `claude.ts:2286-2298`: appended to the open
                                // thinking block, and still surfaced to the
                                // caller as a normalized reasoning event.
                                self.anthropic_thinking_block(i)?.thinking.push_str(t);
                                self.reasoning_event(t, emit);
                            }
                            "signature_delta" => {
                                let s = d["signature"].as_str().ok_or_else(
                                    InvalidProviderToolArguments::invalid_block_update,
                                )?;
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
                                Ok(call)
                                    if self.early_tools
                                        && self.pending_tool_arguments.is_none() =>
                                {
                                    self.streamed_tool_ids.insert(call.id.clone());
                                    emit(RichEvent::ToolUse(call));
                                }
                                Ok(_) => {}
                                Err(error) => {
                                    if let Some(arguments) =
                                        error.downcast_ref::<InvalidProviderToolArguments>()
                                    {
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
                    let output_index = value["output_index"]
                        .as_u64()
                        .context("missing Responses output_index")?;
                    if item["type"] == "function_call" {
                        // Same `output_index` the `added` and argument-delta
                        // events used, mapped through the block-key allocator so
                        // the call cannot land on the text block's key.
                        let i = usize::try_from(output_index)
                            .context("Responses output_index is too large")?;
                        self.responses_tool_item_snapshot(i, item)?;
                    } else if item["type"] == "reasoning" || item["type"] == "message" {
                        self.responses_item_snapshot(output_index, item, emit)?;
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
                    self.responses_item_kind(
                        i as u64,
                        item["type"]
                            .as_str()
                            .context("missing Responses item type")?,
                    )?;
                    match item["type"].as_str().unwrap_or("") {
                        "message" => {}
                        "function_call" => {
                            let key = self.tool_key(i);
                            let id = tool_identity_field(&item["call_id"])?;
                            let name = tool_identity_field(&item["name"])?;
                            if self.tool_parts.iter().any(|(other, part)| {
                                if *other == key {
                                    (!part.id.is_empty() && part.id != id)
                                        || (!part.name.is_empty() && part.name != name)
                                } else {
                                    part.id == id
                                }
                            }) {
                                return Err(InvalidProviderToolArguments::invalid_identity().into());
                            }
                            let arguments = match item.get("arguments") {
                                Some(value) => value
                                    .as_str()
                                    .ok_or_else(InvalidProviderToolArguments::invalid_field)?,
                                None => "",
                            };
                            self.tool_delta(key, Some(id), Some(name), arguments, emit)?;
                        }
                        "reasoning" => {
                            if let Some(id) = item["id"].as_str() {
                                if self
                                    .responses_identities
                                    .get(&(i as u64))
                                    .is_some_and(|previous| previous != id)
                                {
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
                                let raw = item["arguments"]
                                    .as_str()
                                    .ok_or_else(InvalidProviderToolArguments::invalid_field)?;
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
            input: normalize_provider_tool_input(&part.name, &args, self.workspace_root.as_deref()),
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
        let argument_error = if matches!(
            self.kind,
            ProviderKind::Anthropic | ProviderKind::Bedrock | ProviderKind::Vertex
        ) {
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
        if self.kind == ProviderKind::OpenAiResponses && self.turn.status == TurnStatus::Completed {
            let mut reasoning_indices = self
                .responses_kinds
                .iter()
                .filter_map(|(index, kind)| (kind == "reasoning").then_some(index))
                .chain(self.responses_parts.keys().filter_map(|(index, kind, _)| {
                    (*kind != ResponsesTextKind::Answer).then_some(index)
                }));
            if reasoning_indices.any(|index| {
                !self.responses_native.contains_key(index)
                    && !self.responses_completed.contains_key(index)
            }) {
                return Err(super::responses_reasoning::protocol_error(
                    "Responses completed response omitted a streamed reasoning item",
                ));
            }
        }
        if self.kind == ProviderKind::OpenAiResponses
            && self.turn.status != TurnStatus::Completed
            && !self.tool_parts.is_empty()
        {
            for part in self.tool_parts.values() {
                if output_cut {
                    validate_cut_tool_arguments(&part.args)?;
                } else {
                    part.arguments()?;
                }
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
            if blocks
                .insert(key, ContentBlock::ResponsesReasoning(item))
                .is_some()
            {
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
            let parts = tools
                .iter()
                .map(|(&i, p)| Ok((i, p.id.as_str(), p.name.as_str(), p.args.as_str())));
            if let Some(batch) = chat_tool_batch(parts, output_cut, self.workspace_root.as_deref())?
            {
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
                input: normalize_provider_tool_input(
                    &part.name,
                    &args,
                    self.workspace_root.as_deref(),
                ),
                name: part.name,
            };
            self.turn.tool_calls.push(call.clone());
            if blocks.insert(index, ContentBlock::ToolUse(call)).is_some() {
                bail!("stream content index collision");
            }
        }
        if self.kind == ProviderKind::OpenAiResponses {
            let mut ordered: Vec<_> = blocks.into_iter().collect();
            ordered.sort_by_key(|(key, _)| {
                responses_order
                    .get(key)
                    .copied()
                    .unwrap_or((u64::MAX, *key as u64))
            });
            self.turn
                .content
                .extend(ordered.into_iter().map(|(_, block)| block));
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
            self.turn.tool_calls = self
                .turn
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::ToolUse(call) => Some(call.clone()),
                    _ => None,
                })
                .collect();
            super::responses_reasoning::validate_received_turn(&self.turn)?;
        }
        Ok(self.turn)
    }
}
