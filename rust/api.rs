use std::{
    borrow::Cow,
    collections::{BTreeMap, HashSet, VecDeque},
    fmt::Write as _,
    io::{IsTerminal, Read},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use reqwest::{
    Certificate, Proxy, RequestBuilder, StatusCode, Url,
    blocking::{Client, Response},
    header::{HeaderMap, RETRY_AFTER},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

// Async reqwest client for gradual migration from blocking
use reqwest::Client as AsyncClient;

use crate::{
    config::Settings,
    tools::{ToolCall, ToolResult},
};

// Re-exported so callers can name a provider kind and build a signer.
// The canonical definitions live in `provider_types` (api ↔ config cycle break).
pub use self::providers::{
    AuthScheme, ProviderAdapter, RequestSigner, SigningRequest, StaticTokenSigner, adapter_for,
};
pub use crate::provider_types::{ApiFormat, ProviderKind};

const DEFAULT_MAX_RETRIES: usize = 10;
const BASE_DELAY_MS: u64 = 500;
/// Legacy `getRetryDelay` default `maxDelayMs`.
const MAX_BACKOFF_MS: u64 = 32_000;
/// Legacy `MAX_529_RETRIES`: consecutive overloads before the request gives up.
const MAX_529_RETRIES: usize = 3;
/// Legacy `PERSISTENT_RESET_CAP_MS`: the ceiling on any server-directed wait.
const MAX_SERVER_DIRECTED_WAIT: Duration = Duration::from_hours(6);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Keep operator-provided trust bundles bounded while allowing ordinary
/// enterprise CA bundles.
const MAX_EXTRA_CA_CERTIFICATE_BYTES: u64 = 16 * 1024 * 1024;
/// Legacy `getAnthropicClient` timeout: `parseInt(process.env.API_TIMEOUT_MS ||
/// String(600 * 1000), 10)` — 10 minutes unless the environment overrides it.
/// An invalid or non-positive value falls back to the legacy default, matching
/// `parseInt` yielding `NaN`/`0` and the SDK treating those as "no override".
const LEGACY_REQUEST_TIMEOUT: Duration = Duration::from_secs(600);
/// Bound provider response-body buffering across both JSON and streaming paths.
/// SSE also has a smaller per-frame limit, but a peer must not grow an unlimited
/// sequence of valid frames over one response.
const MAX_PROVIDER_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
const COMPAT_OUTPUT_DEFAULT: u32 = 8192;
/// The allowance an unknown, self-hosted deployment gets when the operator
/// asked for a reasoning level whose chain of thought and answer share one
/// ceiling. 8k is routinely consumed by reasoning alone, truncating the answer
/// mid-sentence and forcing a continuation turn; 32k is the derived window
/// bound [`ApiClient::derived_output_limit`] already treats as conservative,
/// and [`ApiClient::too_large_output_limit`] lowers it again when the gateway
/// rejects it.
const COMPAT_ADAPTIVE_HIGH_OUTPUT: u32 = 32_768;
const COMPAT_ADAPTIVE_MEDIUM_OUTPUT: u32 = 16_384;
/// The largest allowance the no-catalogue reasoning-exhausted recovery will
/// double into. The adaptive baselines are guesses; doubling them once is
/// useful, but raising beyond this without a published ceiling trades a clear
/// provider error for a cap nothing vouches for.
const COMPAT_ADAPTIVE_OUTPUT_MAX: u32 = 65_536;
const CLIENT_REQUEST_ID_HEADER: &str = "x-client-request-id";
const SESSION_ID_HEADER: &str = "x-claude-code-session-id";
/// Non-standard Anthropic header: the server's explicit retry verdict.
const SHOULD_RETRY_HEADER: &str = "x-should-retry";
/// Window-based rate limits publish their reset as a unix-second timestamp.
const RATE_LIMIT_RESET_HEADER: &str = "anthropic-ratelimit-unified-reset";
/// Legacy `REDACT_THINKING_BETA_HEADER` (`src/constants/betas.ts:20`): presence
/// of this header in the computed beta list is `isRedactThinkingActive`
/// (`src/services/api/claude.ts:1641`), which suppresses the
/// `clear_thinking_20251015` strategy in the `context_management` body.
const REDACT_THINKING_BETA_HEADER: &str = "redact-thinking-2026-02-12";
/// Legacy `CACHE_TTL_1HOUR_MS` (`src/services/api/promptCacheBreakDetection.ts:126`):
/// the idle window that latches `clearAllThinking` (`claude.ts:1452-1462`).
const CACHE_TTL_1HOUR_MS: u64 = 60 * 60 * 1000;
/// Legacy `TOKEN_COUNT_THINKING_BUDGET` (`src/services/tokenEstimation.ts:32`):
/// the budget the counting call advertises when the messages it is counting
/// already contain thinking blocks.
const TOKEN_COUNT_THINKING_BUDGET: u64 = 1024;
/// The beta every `beta.messages.countTokens` request carries. The SDK appends
/// it to `anthropic-beta` AFTER the model's own betas
/// (`node_modules/@anthropic-ai/sdk/resources/beta/messages/messages.mjs:121`),
/// and it is never absent — unlike the normal path, which omits the header when
/// the beta list is empty.
const TOKEN_COUNTING_BETA: &str = "token-counting-2024-11-01";

#[path = "mtls.rs"]
mod mtls;
#[path = "token_count.rs"]
mod token_count;
const FAST_MODE_BETA_HEADER: &str = "fast-mode-2026-02-01";
const DEFAULT_FAST_MODE_FALLBACK_HOLD_MS: Duration = Duration::from_mins(30);
const FAST_MODE_SHORT_RETRY_THRESHOLD: Duration = Duration::from_secs(20);
const FAST_MODE_MIN_COOLDOWN: Duration = Duration::from_mins(10);

/// A content block in a message.
///
/// Messages contain one or more content blocks representing different types of data:
/// text, images, tool uses, tool results, reasoning, etc.
///
/// # Variants
///
/// - `Text`: Plain text content
/// - `Image`: HTTPS URL or data URL (base64-encoded)
/// - `Document`: PDF document (base64-encoded)
/// - `ToolUse`: Request to invoke a tool
/// - `ToolResult`: Result from tool execution
/// - `ToolReferences`: Structured tool search results
/// - `InstructionAttachment`: Nested memory attachment (not user input)
/// - `Reasoning`: Provider reasoning text (Chat `reasoning_content`, Gemini thoughts)
/// - `Thinking`: Anthropic thinking block (replayable with signature)
/// - `RedactedThinking`: Anthropic redacted thinking block (opaque data)
///
/// # Serialization
///
/// `ContentBlocks` are persisted in Rust-native session format and converted to
/// provider-specific wire formats during API requests.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ContentBlock {
    Text(String),
    /// HTTPS URL or data URL (data:image/...;base64,...).
    Image(String),
    /// A whole-document PDF block — what `FileReadTool` puts in a SEPARATE
    /// `isMeta` user turn, never in the `tool_result`.
    ///
    /// `FileReadTool.ts:999-1016` returns
    /// `newMessages: [createUserMessage({content:[{type:'document', source:{
    /// type:'base64', media_type:'application/pdf', data}}], isMeta: true})]`
    /// and `toolExecution.ts:1566-1570` appends that message after the result.
    /// This variant exists so the meta-message channel can carry the block as a
    /// block: the Anthropic encoder renders it back to legacy's exact
    /// `document` shape, and the compat adapters drop it the way legacy's
    /// `mapAnthropicUserBlocksToOpenAIContent` drops every non-text/non-image
    /// block (`src/services/api/openaiCompat.ts:121-145`).
    Document {
        media_type: String,
        data: String,
    },
    ToolUse(ToolCall),
    ToolResult(ToolResult),
    /// `ToolSearch` results retain structured references across process resumes.
    /// Existing string `ToolResult` serialization remains unchanged.
    ToolReferences {
        id: String,
        names: Vec<String>,
    },
    /// A persisted logical nested-memory attachment, not visible user input.
    InstructionAttachment {
        path: String,
        content: String,
    },
    /// Provider reasoning text with no replay credential: Chat
    /// `reasoning_content`, Gemini thought parts, and thinking imported from a
    /// legacy transcript (`session_jsonl.rs` keeps the text, not the signature).
    Reasoning(String),
    ResponsesReasoning(ResponsesReasoningItem),
    /// An Anthropic `thinking` block, kept whole so the Anthropic wire can
    /// replay it. Legacy stores the API block itself in the assistant message:
    /// the stream opens it with `thinking: ''` and `signature: ''`
    /// (`src/services/api/claude.ts:2168-2176`), appends every `thinking_delta`
    /// (`:2286-2298`) and assigns the `signature_delta` (`:2265-2285`); the
    /// next request sends `message.message.content` unchanged
    /// (`claude.ts:676-679`).
    Thinking {
        thinking: String,
        signature: String,
    },
    /// An Anthropic `redacted_thinking` block. Its opaque `data` arrives whole
    /// in `content_block_start`, which legacy copies verbatim
    /// (`src/services/api/claude.ts:2177-2181`), and is replayed unchanged.
    RedactedThinking {
        data: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RichMessage {
    pub role: String,
    pub content: Vec<ContentBlock>,
    /// Legacy's `isMeta`: true for a user turn the CLI injected rather than one
    /// the human typed. Legacy writes it at 96 call sites (`grep -rn
    /// "isMeta: true" src/`) and persists it into the transcript, then skips
    /// those lines when it scans for real turns
    /// (`src/utils/sessionStoragePortable.ts:147`).
    ///
    /// `None` and `Some(false)` are both "not meta"; `None` is what every
    /// constructor here produces so that a message that never opted in stays
    /// byte-identical to the pre-field JSON. `skip_serializing_if` therefore
    /// omits the key entirely rather than emitting `"isMeta":null` — the same
    /// pattern `SessionMetadata` uses in `rust/session.rs`.
    #[serde(rename = "isMeta", default, skip_serializing_if = "Option::is_none")]
    pub is_meta: Option<bool>,
}

impl RichMessage {
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: "user".into(),
            content: vec![ContentBlock::Text(text.into())],
            is_meta: None,
        }
    }

    /// A user turn the CLI injected, spelled the way legacy persists it
    /// (`"isMeta": true`). Callers must have a legacy line that justifies meta;
    /// this constructor only makes the bit expressible.
    pub fn meta_user(text: impl Into<String>) -> Self {
        Self {
            role: "user".into(),
            content: vec![ContentBlock::Text(text.into())],
            is_meta: Some(true),
        }
    }

    /// A meta user turn carrying a whole content array, which is what legacy
    /// builds for a tool's `newMessages` when the message is not plain text:
    /// `createUserMessage({ content: blocks, isMeta: true })`
    /// (`FileReadTool.ts:916-945` page images, `:999-1016` the document block).
    /// The blocks are set whole because one message can carry several (one
    /// image per extracted page).
    pub fn meta_blocks(content: Vec<ContentBlock>) -> Self {
        Self {
            role: "user".into(),
            content,
            is_meta: Some(true),
        }
    }

    pub fn tool_results(results: impl IntoIterator<Item = ToolResult>) -> Self {
        Self {
            role: "user".into(),
            content: results.into_iter().map(ContentBlock::ToolResult).collect(),
            is_meta: None,
        }
    }
}

/// Legacy `FILE_EDIT_TOOL_NAME` (`src/tools/FileEditTool/constants.ts:2`).
const FILE_EDIT_TOOL_NAME: &str = "Edit";
/// Legacy `EXIT_PLAN_MODE_V2_TOOL_NAME` (`src/tools/ExitPlanModeTool/constants.ts:2`);
/// the V2 tool's own name is the same string.
const EXIT_PLAN_MODE_V2_TOOL_NAME: &str = "ExitPlanMode";

/// Legacy `normalizeToolInputForAPI` (`src/utils/api.ts:685-718`): strip the
/// fields `normalizeToolInput` injected for hooks/SDK before the block is sent
/// back to the API.
///
/// Legacy runs it from `normalizeMessagesForAPI`'s `assistant` arm
/// (`src/utils/messages.ts:2211-2223`), i.e. after the history normalization
/// and before `ensureToolResultPairing` — the same order
/// [`normalize_tool_inputs_for_api`] keeps at the three rich request paths.
///
/// Two arms, both keyed on the block's tool name and both leaving the input
/// untouched unless their legacy presence test holds:
///
/// * `ExitPlanMode` (`:689-701`): the tool's wire schema declares only
///   `allowedPrompts`, so the `plan`/`planFilePath` that hooks and the SDK
///   need are stripped again here. The test is `'plan' in input ||
///   'planFilePath' in input` — key PRESENCE, not truthiness, so `plan: null`
///   is stripped too.
/// * `Edit` (`:702-714`): strips the synthetic `old_string`/`new_string`/
///   `replace_all` that sessions resumed from pre-PR#20357 transcripts carry
///   alongside `edits`. Presence of `edits` is the gate; `edits: null` still
///   strips.
///
/// Every other tool takes the `default` arm (`:715-716`) and is returned
/// unchanged. A non-object input passes through: the legacy guards are
/// `typeof input === 'object'` plus `in`, and a JSON array has no such keys.
/// `toolMatchesName`'s alias table (`src/Tool.ts:348-353`) gives neither name
/// an alias, so matching the canonical name is equivalent to legacy's
/// `tools.find(t => toolMatchesName(t, block.name))`.
pub fn normalize_tool_input_for_api(tool_name: &str, input: &Value) -> Value {
    let mut normalized = input.clone();
    normalize_tool_input_for_api_in_place(tool_name, &mut normalized);
    normalized
}

fn normalize_tool_input_for_api_in_place(tool_name: &str, input: &mut Value) -> bool {
    match tool_name {
        EXIT_PLAN_MODE_V2_TOOL_NAME => {
            let Some(map) = input.as_object_mut() else {
                return false;
            };
            if !map.contains_key("plan") && !map.contains_key("planFilePath") {
                return false;
            }
            let before_len = map.len();
            // `Map::retain` preserves remaining key insertion order under
            // `serde_json`'s `preserve_order` feature (`Map::remove` uses
            // `swap_remove`, which would reorder trailing keys).
            map.retain(|key, _| !matches!(key.as_str(), "plan" | "planFilePath"));
            map.len() != before_len
        }
        FILE_EDIT_TOOL_NAME => {
            let Some(map) = input.as_object_mut() else {
                return false;
            };
            if !map.contains_key("edits")
                || (!map.contains_key("old_string")
                    && !map.contains_key("new_string")
                    && !map.contains_key("replace_all"))
            {
                return false;
            }
            let before_len = map.len();
            map.retain(|key, _| {
                !matches!(key.as_str(), "old_string" | "new_string" | "replace_all")
            });
            map.len() != before_len
        }
        _ => false,
    }
}

/// Legacy `normalizeToolInputForAPI(tool, input)` (`src/utils/api.ts:685-718`),
/// the two-input wrapper `normalizeMessagesForAPI` actually calls: it looks the
/// tool up by `toolMatchesName` and passes the TOOL plus the block input.
///
/// The tool-name string is the only field this shaping reads, and neither
/// `ExitPlanMode` nor `Edit` has an alias in `toolMatchesName`
/// (`src/Tool.ts:348-353`), so the wrapper delegates to
/// [`normalize_tool_input_for_api`] with `tool.name`.
#[allow(dead_code)]
pub fn normalize_tool_input_for_api_with_tool(
    tool: &crate::tools::ToolDefinition,
    input: &Value,
) -> Value {
    normalize_tool_input_for_api(&tool.name, input)
}

fn tool_input_needs_normalization(tool_name: &str, input: &Value) -> bool {
    match tool_name {
        EXIT_PLAN_MODE_V2_TOOL_NAME => input
            .as_object()
            .is_some_and(|map| map.contains_key("plan") || map.contains_key("planFilePath")),
        FILE_EDIT_TOOL_NAME => input.as_object().is_some_and(|map| {
            map.contains_key("edits")
                && (map.contains_key("old_string")
                    || map.contains_key("new_string")
                    || map.contains_key("replace_all"))
        }),
        _ => false,
    }
}

fn needs_tool_input_normalization(messages: &[RichMessage]) -> bool {
    messages
        .iter()
        .filter(|m| m.role == "assistant")
        .any(|message| {
            message.content.iter().any(|block| match block {
                ContentBlock::ToolUse(call) => {
                    tool_input_needs_normalization(&call.name, &call.input)
                }
                _ => false,
            })
        })
}

fn normalize_tool_inputs_for_api_cow(
    mut messages: Cow<'_, [RichMessage]>,
) -> Cow<'_, [RichMessage]> {
    if !needs_tool_input_normalization(&messages) {
        return messages;
    }
    normalize_tool_inputs_for_api(messages.to_mut());
    messages
}

/// Prepare a rich message history for provider wire encoding without cloning
/// when the history is already normalized and cleanly paired.
pub(crate) fn prepare_rich_messages(messages: &[RichMessage]) -> Result<Cow<'_, [RichMessage]>> {
    let messages = crate::instruction_context::request_history_cow(messages)?;
    let messages = crate::messages::normalize_history_for_api_cow(messages);
    let messages = normalize_tool_inputs_for_api_cow(messages);
    Ok(crate::tool_pairing::repair_history_cow(messages))
}

/// Apply [`normalize_tool_input_for_api`] to every `tool_use` block of every
/// assistant turn, mirroring legacy's map over `message.message.content`
/// (`src/utils/messages.ts:2209-2228`). Other roles and block kinds are left
/// byte-identical, including a `tool_use` block whose input came back
/// unchanged.
pub fn normalize_tool_inputs_for_api(messages: &mut [RichMessage]) {
    for message in messages.iter_mut().filter(|m| m.role == "assistant") {
        for block in &mut message.content {
            let ContentBlock::ToolUse(call) = block else {
                continue;
            };
            normalize_tool_input_for_api_in_place(&call.name, &mut call.input);
        }
    }
}

// ---------------------------------------------------------------------------
// Request-context helpers from `src/utils/api.ts`.
//
// Legacy builds the Messages API `system` parameter from a `SystemPrompt` — a
// plain string array where each element is one block. `splitSysPromptPrefix`
// (`src/utils/api.ts:321-435`) groups those elements by content (attribution
// header, CLI prefix, boundary-separated static/dynamic) and assigns the cache
// scope each block's `cache_control` needs; `buildSystemPromptBlocks`
// (`src/services/api/claude.ts:3351-3375`) then maps the result to
// `{type:'text', text, cache_control?}` and that array is sent verbatim as
// `system` (`claude.ts:1716`). `appendSystemContext` (`:437-447`) adds
// `getSystemContext()`'s entries as one more array element before that split,
// and `prependUserContext` (`:449-474`) prepends `getUserContext()`'s meta
// user turn before the call.
// ---------------------------------------------------------------------------

/// Legacy `CacheScope` (`src/utils/api.ts:80`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheScope {
    /// `getCacheControl` serializes `scope: 'global'`
    /// (`src/services/api/claude.ts:378`).
    Global,
    /// Org-scoped caching carries the plain `{type:'ephemeral'}` marker; the
    /// `scope` field is only emitted for `'global'`, so this scope never
    /// appears in the marker JSON.
    Org,
}

/// Legacy `SystemPromptBlock` (`src/utils/api.ts:81-84`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemPromptBlock {
    pub text: String,
    /// `None` is legacy's `cacheScope: null`: the block gets NO
    /// `cache_control`, even when prompt caching is enabled
    /// (`claude.ts:3366-3367` tests `cacheScope !== null`).
    pub cache_scope: Option<CacheScope>,
}

/// Legacy `SYSTEM_PROMPT_DYNAMIC_BOUNDARY` (`src/constants/prompts.ts:114-115`),
/// already carried by [`crate::system_prompt`].
const SYSTEM_PROMPT_DYNAMIC_BOUNDARY: &str = crate::system_prompt::SYSTEM_PROMPT_DYNAMIC_BOUNDARY;

/// Legacy `CLI_SYSPROMPT_PREFIX_VALUES` (`src/constants/system.ts:10-18`).
/// `splitSysPromptPrefix` matches a block by FULL equality against this set,
/// not by position.
const CLI_SYSPROMPT_PREFIXES: [&str; 3] = [
    "You are Claude Code, Anthropic's official CLI for Claude.",
    "You are Claude Code, Anthropic's official CLI for Claude, running within the Claude Agent SDK.",
    "You are a Claude agent, built on Anthropic's Claude Agent SDK.",
];

fn is_cli_sysprompt_prefix(block: &str) -> bool {
    CLI_SYSPROMPT_PREFIXES.contains(&block)
}

fn is_attribution_header(block: &str) -> bool {
    block.starts_with("x-anthropic-billing-header")
}

/// Legacy `FINGERPRINT_SALT` (`src/utils/fingerprint.ts:8`) — a hardcoded
/// backend-validation constant, not a secret.
const FINGERPRINT_SALT: &str = "59cf53e54c78";

/// Legacy `computeFingerprint` (`src/utils/fingerprint.ts:49-63`):
/// `SHA256(SALT + msg[4] + msg[7] + msg[20] + version)[:3]`, where the indices
/// are JS string indices (UTF-16 code units; a missing index contributes `0`).
pub fn compute_fingerprint(message_text: &str, version: &str) -> String {
    let units: Vec<u16> = message_text.encode_utf16().collect();
    let chars: String = [4usize, 7, 20]
        .iter()
        .map(|&index| {
            // A lone surrogate cannot become a Rust `char`; JS would hash the
            // replacement bytes its UTF-8 encoder emits for it.
            units
                .get(index)
                .map_or_else(|| "0".to_owned(), |&unit| String::from_utf16_lossy(&[unit]))
        })
        .collect();
    let input = format!("{FINGERPRINT_SALT}{chars}{version}");
    format!("{:x}", Sha256::digest(input.as_bytes()))
        .chars()
        .take(3)
        .collect()
}

/// Legacy `computeFingerprintFromMessages` (`src/utils/fingerprint.ts:71-75`):
/// the fingerprint always reflects the FIRST user message, whatever the
/// conversation later contains.
pub fn compute_fingerprint_from_messages(messages: &[Value]) -> String {
    let text = messages
        .iter()
        .find(|message| message["role"] == "user")
        .map_or_default(first_message_text);
    compute_fingerprint(&text, &crate::bootstrap::legacy_version())
}

/// Legacy `extractFirstMessageText` (`src/utils/fingerprint.ts:18-38`): string
/// content verbatim, else the first `text` block, else empty.
fn first_message_text(message: &Value) -> String {
    match &message["content"] {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .find(|block| block["type"] == "text")
            .and_then(|block| block["text"].as_str())
            .unwrap_or_default()
            .to_owned(),
        _ => String::new(),
    }
}

/// Legacy `isEnvDefinedFalsy(CLAUDE_CODE_ATTRIBUTION_HEADER)`
/// (`src/utils/envUtils.ts:39-47`) over the attribution header's own gate
/// (`src/constants/system.ts:52-57`): unset or empty leaves it ENABLED; only a
/// defined falsy token turns it off.
fn attribution_header_disabled() -> bool {
    match std::env::var("CLAUDE_CODE_ATTRIBUTION_HEADER") {
        Ok(value) if !value.is_empty() => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
        _ => false,
    }
}

/// Legacy `getAttributionHeader` (`src/constants/system.ts:73-94`):
/// `x-anthropic-billing-header: cc_version=<MACRO.VERSION>.<fingerprint>;
/// cc_entrypoint=<env|unknown>;` plus the turn-scoped `cc_workload` pair.
///
/// `cch` is omitted because `feature('NATIVE_CLIENT_ATTESTATION')` is FALSE in
/// this build (`.tmp-vim-probe/feature-all-gates.json`), so the placeholder
/// Bun's HTTP stack would overwrite never exists. `workload` is the session's
/// `--workload` tag; this port does not establish a turn-scoped workload
/// context yet, so the caller passes `None`.
pub fn attribution_header(fingerprint: &str, workload: Option<&str>) -> String {
    if attribution_header_disabled() {
        return String::new();
    }
    let version = format!("{}.{}", crate::bootstrap::legacy_version(), fingerprint);
    let entrypoint =
        std::env::var("CLAUDE_CODE_ENTRYPOINT").unwrap_or_else(|_| "unknown".to_owned());
    let workload_pair = workload
        .filter(|tag| !tag.is_empty())
        .map_or_default(|tag| format!(" cc_workload={tag};"));
    format!(
        "x-anthropic-billing-header: cc_version={version}; cc_entrypoint={entrypoint};{workload_pair}"
    )
}

fn system_block(text: &str, cache_scope: Option<CacheScope>) -> SystemPromptBlock {
    SystemPromptBlock {
        text: text.to_owned(),
        cache_scope,
    }
}

/// Legacy `splitSysPromptPrefix` (`src/utils/api.ts:321-435`), byte-faithful
/// including empty-block skipping and the `'\n\n'` join.
///
/// The function is a pure port: legacy reads `shouldUseGlobalCacheScope()` from
/// the environment, so that gate is the `global_cache_enabled` argument here
/// (`src/utils/betas.ts:227-232`: firstParty only, killed by
/// `CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS`). `skip_global_cache_for_system_prompt`
/// is `needsToolBasedCacheMarker` (`src/services/api/claude.ts:1213-1220`).
///
/// The three `logEvent` calls in the legacy body (`:327`, `:398`, `:406`) are
/// omitted: `logEvent` in this restore is a bare return
/// (`src/services/analytics/index.ts:135-144`), so the only observable output
/// of this function is the returned array.
///
/// Arms, exactly as source:
/// 1. global cache + skip flag: boundary dropped, header → `null`, prefix →
///    `org`, everything else joined into one `org` block.
/// 2. global cache + boundary present: header/prefix first (both `null`), then
///    the blocks before the boundary joined as `global`, then the blocks after
///    it joined with `null` scope.
/// 3. default (global cache off, or global cache on with no boundary): header
///    `null`, prefix `org`, rest joined `org`. When global cache is off a
///    boundary element is NOT special — it stays in the rest join.
pub fn split_sys_prompt_prefix(
    system_prompt: &[String],
    skip_global_cache_for_system_prompt: bool,
    global_cache_enabled: bool,
) -> Vec<SystemPromptBlock> {
    if global_cache_enabled && skip_global_cache_for_system_prompt {
        let mut attribution_header: Option<&str> = None;
        let mut system_prompt_prefix: Option<&str> = None;
        let mut rest: Vec<&str> = Vec::new();
        for prompt in system_prompt {
            if prompt.is_empty() {
                continue;
            }
            if prompt.as_str() == SYSTEM_PROMPT_DYNAMIC_BOUNDARY {
                continue;
            }
            if is_attribution_header(prompt) {
                attribution_header = Some(prompt.as_str());
            } else if is_cli_sysprompt_prefix(prompt) {
                system_prompt_prefix = Some(prompt.as_str());
            } else {
                rest.push(prompt.as_str());
            }
        }
        let mut result = Vec::new();
        if let Some(text) = attribution_header {
            result.push(system_block(text, None));
        }
        if let Some(text) = system_prompt_prefix {
            result.push(system_block(text, Some(CacheScope::Org)));
        }
        let rest_joined = rest.join("\n\n");
        if !rest_joined.is_empty() {
            result.push(system_block(&rest_joined, Some(CacheScope::Org)));
        }
        return result;
    }

    if global_cache_enabled
        && let Some(boundary_index) = system_prompt
            .iter()
            .position(|block| block.as_str() == SYSTEM_PROMPT_DYNAMIC_BOUNDARY)
    {
        let mut attribution_header: Option<&str> = None;
        let mut system_prompt_prefix: Option<&str> = None;
        let mut static_blocks: Vec<&str> = Vec::new();
        let mut dynamic_blocks: Vec<&str> = Vec::new();
        for (index, block) in system_prompt.iter().enumerate() {
            if block.is_empty() || block.as_str() == SYSTEM_PROMPT_DYNAMIC_BOUNDARY {
                continue;
            }
            if is_attribution_header(block) {
                attribution_header = Some(block.as_str());
            } else if is_cli_sysprompt_prefix(block) {
                system_prompt_prefix = Some(block.as_str());
            } else if index < boundary_index {
                static_blocks.push(block.as_str());
            } else {
                dynamic_blocks.push(block.as_str());
            }
        }
        let mut result = Vec::new();
        if let Some(text) = attribution_header {
            result.push(system_block(text, None));
        }
        if let Some(text) = system_prompt_prefix {
            result.push(system_block(text, None));
        }
        let static_joined = static_blocks.join("\n\n");
        if !static_joined.is_empty() {
            result.push(system_block(&static_joined, Some(CacheScope::Global)));
        }
        let dynamic_joined = dynamic_blocks.join("\n\n");
        if !dynamic_joined.is_empty() {
            result.push(system_block(&dynamic_joined, None));
        }
        return result;
    }
    // Legacy logs `tengu_sysprompt_missing_boundary_marker` when the global
    // cache is enabled without a boundary marker, then falls through.

    let mut attribution_header: Option<&str> = None;
    let mut system_prompt_prefix: Option<&str> = None;
    let mut rest: Vec<&str> = Vec::new();
    for block in system_prompt {
        if block.is_empty() {
            continue;
        }
        if is_attribution_header(block) {
            attribution_header = Some(block.as_str());
        } else if is_cli_sysprompt_prefix(block) {
            system_prompt_prefix = Some(block.as_str());
        } else {
            rest.push(block.as_str());
        }
    }
    let mut result = Vec::new();
    if let Some(text) = attribution_header {
        result.push(system_block(text, None));
    }
    if let Some(text) = system_prompt_prefix {
        result.push(system_block(text, Some(CacheScope::Org)));
    }
    let rest_joined = rest.join("\n\n");
    if !rest_joined.is_empty() {
        result.push(system_block(&rest_joined, Some(CacheScope::Org)));
    }
    result
}

/// Expand one flattened wire system message back into legacy's `SystemPrompt`
/// array (`src/query.ts:660` → `claude.ts:1364-1378`).
///
/// Legacy carries the attribution header, the CLI prefix and
/// [`SYSTEM_PROMPT_DYNAMIC_BOUNDARY`] as their OWN array elements, so
/// [`split_sys_prompt_prefix`] can group them and assign the static block
/// `scope:'global'` (`src/utils/api.ts:321-435`). This port's session registry
/// joins the sections with `system_prompt::wire_text`
/// (`rust/main.rs:11113-11127`), which filters the boundary marker and
/// `'\n\n'`-joins everything into one string. Recovering the split from an
/// arbitrary string is impossible, but the joined text still carries two
/// unambiguous separators when the caller keeps them:
///
/// * the boundary marker as its own element (`"\n\n" + marker + "\n\n"`), and
/// * a CLI prefix that is FULL-equal to one of the three
///   `CLI_SYSPROMPT_PREFIX_VALUES` followed by the same `"\n\n"` seam.
///
/// Both are restored here, so the pre-boundary sections reach
/// `split_sys_prompt_prefix` as separate elements and receive the global cache
/// scope, and the SDK identity line becomes its own block. A text with neither
/// separator is returned unchanged (one element), which is exactly the
/// pre-fix behaviour for a caller that has not been wired yet.
pub fn expand_system_prompt_text(text: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut rest = text;
    while let Some(index) = rest.find(SYSTEM_PROMPT_DYNAMIC_BOUNDARY) {
        let mut before = &rest[..index];
        // The join seam is exactly one `"\n\n"`; strip it so the element is
        // byte-equal to what `getSystemPrompt` produced.
        if let Some(stripped) = before.strip_suffix("\n\n") {
            before = stripped;
        }
        if !before.is_empty() {
            result.push(before.to_owned());
        }
        result.push(SYSTEM_PROMPT_DYNAMIC_BOUNDARY.to_owned());
        rest = &rest[index + SYSTEM_PROMPT_DYNAMIC_BOUNDARY.len()..];
        if let Some(stripped) = rest.strip_prefix("\n\n") {
            rest = stripped;
        }
    }
    if !rest.is_empty() {
        result.push(rest.to_owned());
    }
    if result.is_empty() {
        return Vec::new();
    }
    // The CLI prefix is a full-equality match in legacy, never a prefix match on
    // a section that merely starts with it. Only split the FIRST element, and
    // only when the next bytes are the join seam.
    if let Some(first) = result.first().cloned() {
        for prefix in CLI_SYSPROMPT_PREFIXES {
            if let Some(remainder) = first.strip_prefix(prefix)
                && let Some(remainder) = remainder.strip_prefix("\n\n")
            {
                (*prefix).clone_into(&mut result[0]);
                if !remainder.is_empty() {
                    result.insert(1, remainder.to_owned());
                }
                break;
            }
        }
    }
    result
}

/// The payload legacy `logAPIPrefix` hands to `logEvent` for
/// `tengu_sysprompt_block` (`src/utils/api.ts:281-295`).
///
/// `hash` is the lowercase hex sha256 of the full first block; `length` is its
/// JS `.length`, i.e. UTF-16 code units.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SysPromptBlockLog {
    /// `firstSystemPrompt?.slice(0, 20)`; `None` when the split yields no block.
    pub snippet: Option<String>,
    pub length: usize,
    pub hash: String,
}

/// Legacy `logAPIPrefix` (`src/utils/api.ts:281-295`): split the prompt, then
/// describe the FIRST block for `tengu_sysprompt_block`. The three fields are
/// computed even though this port's `logEvent` is inert
/// (`rust/analytics.rs` module header), so the named twin returns the payload
/// instead of dropping it.
///
/// JS `.slice(0, 20)` counts UTF-16 code units, not Unicode scalars: a block
/// starting with ten emoji is cut after the tenth emoji, not the twentieth
/// scalar. A cut that lands inside a surrogate pair yields a lone surrogate in
/// JS; [`String`] cannot represent one, so the replacement character is
/// produced there — the only divergence, and it only reaches a telemetry field.
#[allow(dead_code)]
pub fn log_api_prefix(
    system_prompt: &[String],
    skip_global_cache_for_system_prompt: bool,
    global_cache_enabled: bool,
) -> SysPromptBlockLog {
    let blocks = split_sys_prompt_prefix(
        system_prompt,
        skip_global_cache_for_system_prompt,
        global_cache_enabled,
    );
    let Some(first) = blocks.first() else {
        return SysPromptBlockLog {
            snippet: None,
            length: 0,
            hash: String::new(),
        };
    };
    SysPromptBlockLog {
        snippet: Some(utf16_slice(&first.text, 20)),
        length: first.text.encode_utf16().count(),
        hash: format!("{:x}", Sha256::digest(first.text.as_bytes())),
    }
}

/// JS `slice(0, max_units)` over UTF-16 code units.
fn utf16_slice(text: &str, max_units: usize) -> String {
    String::from_utf16_lossy(&text.encode_utf16().take(max_units).collect::<Vec<_>>())
}

/// Legacy `appendSystemContext` (`src/utils/api.ts:437-447`).
///
/// `context` is an ordered list of pairs, not a map: legacy walks
/// `Object.entries(context)` in insertion order, so callers must preserve the
/// object's construction order (`getSystemContext` inserts `gitStatus` before
/// `cacheBreaker`, `src/context.ts:141-148`). The joined entry is appended as a
/// single new array element and then `filter(Boolean)` drops every empty
/// string — including empty elements the caller passed in. An empty context
/// appends `''` and is therefore filtered right back out.
///
/// Production call site: legacy calls this at `src/query.ts:449-451` before
/// handing the prompt to `callModel`; this port performs the same append at the
/// conversation-context seam (`rust/context.rs:144-183`, `request_history`),
/// which is outside this lane's file scope. The named twin here is the
/// canonical implementation, pinned by the unit tests below.
#[allow(dead_code)]
pub fn append_system_context(
    system_prompt: &[String],
    context: &[(String, String)],
) -> Vec<String> {
    let entry = context
        .iter()
        .map(|(key, value)| format!("{key}: {value}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut result = system_prompt.to_vec();
    result.push(entry);
    result.retain(|block| !block.is_empty());
    result
}

/// Legacy `prependUserContext` (`src/utils/api.ts:449-474`).
///
/// Both early-return arms leave the message array untouched: `NODE_ENV=test`
/// (`:453-455`) and an empty context object (`:457-459`). Otherwise legacy
/// prepends `createUserMessage({content, isMeta: true})` with the exact
/// `<system-reminder>` text below.
///
/// `node_env_is_test` is legacy's inline environment read. The production
/// request path resolves the same gate once, at the conversation-context seam
/// (`rust/context.rs:31-33`: `NODE_ENV=test` suppresses the whole context
/// payload), so the resolved boolean is passed in instead of re-reading a
/// process-global here. Production call site for the prepend itself is
/// `rust/context.rs:165-181` (`ConversationContext::request_history`), outside
/// this lane's file scope; the named twin here is the canonical implementation.
#[allow(dead_code)]
pub fn prepend_user_context(
    messages: &[RichMessage],
    context: &[(String, String)],
    node_env_is_test: bool,
) -> Vec<RichMessage> {
    if node_env_is_test || context.is_empty() {
        return messages.to_vec();
    }
    let entries = context
        .iter()
        .map(|(key, value)| format!("# {key}\n{value}"))
        .collect::<Vec<_>>()
        .join("\n");
    let text = format!(
        "<system-reminder>\nAs you answer the user's questions, you can use the following context:\n{entries}\n\n      IMPORTANT: this context may or may not be relevant to your tasks. You should not respond to this context unless it is highly relevant to your task.\n</system-reminder>\n"
    );
    let mut result = Vec::with_capacity(messages.len() + 1);
    result.push(RichMessage::meta_user(text));
    result.extend_from_slice(messages);
    result
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnStatus {
    Completed,
    Failed(String),
    Incomplete(String),
    TruncatedToolBatch,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Cancelled,
}

/// `MAX_OUTPUT_TOKENS_RECOVERY_LIMIT` (`src/query.ts:164`): how many times one
/// query resumes a response the output-token limit cut off before it gives up.
/// Shared by the main turn loop and the subagent loop, both of which run legacy's
/// `query()`.
pub const MAX_OUTPUT_TOKENS_RECOVERY_LIMIT: usize = 3;

/// The meta user message legacy appends after an output-limit cut, byte for byte
/// (`src/query.ts:1224-1229`).
pub const OUTPUT_TOKEN_LIMIT_RECOVERY_MESSAGE: &str = "Output token limit hit. Resume directly \u{2014} no apology, no recap of what you were doing. Pick up mid-thought if that is where the cut happened. Break remaining work into smaller pieces.";

/// Whether an `Incomplete` turn stopped on the output-token limit — the stop
/// legacy withholds and recovers from instead of failing. `max_tokens` is the
/// Anthropic, Bedrock, Vertex and Gemini spelling; `length` is the Chat finish
/// reason that legacy's `mapFinishReason` turns into `max_tokens`
/// (`src/services/api/openaiCompat.ts:313-317`). Responses reports the same
/// cut in `incomplete_details.reason` as `max_output_tokens`.
pub fn is_output_limit_stop(reason: &str) -> bool {
    matches!(reason, "max_tokens" | "length" | "max_output_tokens")
}

/// The error legacy surfaces once recovery is exhausted
/// (`src/services/api/claude.ts:2408-2414`). `max_output_tokens` is the request's
/// own budget.
pub fn output_limit_error(max_output_tokens: u32) -> String {
    format!(
        "API Error: Claude's response exceeded the {max_output_tokens} output token maximum. To configure this behavior, set the CLAUDE_CODE_MAX_OUTPUT_TOKENS environment variable."
    )
}

pub const TRUNCATED_TOOL_BATCH: &str = "Tool arguments were cut off. No tools from that batch ran.";

impl TurnStatus {
    pub(crate) fn output_limit_recovery(&self) -> Option<&'static str> {
        match self {
            Self::TruncatedToolBatch => Some(
                "Output token limit hit during a tool call. No tools from that batch ran. Reissue the required calls with complete arguments, in smaller independent pieces. Do not continue a partial JSON string.",
            ),
            Self::Incomplete(reason) if is_output_limit_stop(reason) => {
                Some(OUTPUT_TOKEN_LIMIT_RECOVERY_MESSAGE)
            }
            _ => None,
        }
    }

    pub(crate) fn exhausted_recovery_message(&self, max_tokens: u32) -> String {
        if self == &Self::TruncatedToolBatch {
            format!(
                "API Error: The provider reached the {max_tokens} output token maximum. {TRUNCATED_TOOL_BATCH} Split the work into smaller edits."
            )
        } else {
            output_limit_error(max_tokens)
        }
    }

    pub(crate) fn failure_reason(&self) -> Option<&str> {
        match self {
            Self::Failed(reason) | Self::Incomplete(reason) => Some(reason),
            Self::TruncatedToolBatch => Some(TRUNCATED_TOOL_BATCH),
            Self::Cancelled | Self::Completed => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ProviderTurn {
    pub content: Vec<ContentBlock>,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Option<Value>,
    pub stop_reason: Option<String>,
    pub status: TurnStatus,
    /// The provider assistant message id (`message.id` for Anthropic/Bedrock/
    /// Vertex, `id` for the OpenAI-compatible formats, `responseId` for Gemini).
    /// Legacy's `groupToolUses` keys on this value; Rust carries it so the
    /// transcript can group parallel Agent calls from one response.
    pub message_id: Option<String>,
}

impl ProviderTurn {
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("")
    }

    pub fn assistant_message(&self) -> RichMessage {
        RichMessage {
            role: "assistant".into(),
            content: self.content.clone(),
            is_meta: None,
        }
    }
}

#[derive(Clone, Debug)]
pub enum RichEvent {
    Start,
    /// The provider's assistant message id, emitted as soon as the stream
    /// reveals it (`message_start.message.id`). The tool-use events that follow
    /// belong to this id, which is what lets the transcript group them.
    MessageId(String),
    FirstToken,
    Text(String),
    Reasoning(String),
    /// Provider-authored reasoning summary text, distinct from private
    /// reasoning deltas and therefore eligible for a compact live preview.
    ReasoningSummary(String),
    ToolUseDelta {
        index: usize,
        id: Option<String>,
        name: Option<String>,
        arguments: String,
    },
    /// One completed `tool_use` block. Emitted at `content_block_stop` where the
    /// adapter has that boundary (legacy yields the assistant message there,
    /// `claude.ts:2309-2372`, which is what feeds the streaming executor), and
    /// at turn completion otherwise. Each call is emitted exactly once.
    ToolUse(ToolCall),
    Usage(Value),
    StopReason(String),
    /// The streaming attempt failed and the transport is re-issuing it without
    /// streaming — legacy's `options.onStreamingFallback` (`claude.ts:2647-2649`,
    /// `:2767-2769`). `query.ts:712-736` uses it to discard the failed attempt's
    /// streaming tool batch before the fallback response arrives.
    StreamingFallback,
    Complete(ProviderTurn),
    Error(String),
}

/// The thinking intent a NON-streaming auxiliary request carries, for the
/// `Message`-shaped senders that never see a [`RichOptions`].
///
/// This exists because legacy's `thinkingConfig` is a per-call-site parameter,
/// not only the CLI flag. The plain one-shot helpers force it:
/// `queryHaiku` (`src/services/api/claude.ts:3411`), `queryWithModel`
/// (`:3470`) and the compaction summarizer
/// (`src/services/compact/compact.ts:1305`) each pass
/// `{ type: 'disabled' }` explicitly, and legacy's temperature rule
/// (`claude.ts:1699-1701`, spread at `:1723`)
///
/// ```text
/// temperature = !hasThinking ? (options.temperatureOverride ?? 1) : undefined
/// ...(temperature !== undefined && { temperature })
/// ```
///
/// then sends `temperature: 1` on those requests, because `hasThinking` is
/// false whenever the config says `disabled`
/// (`config_has_thinking_enabled`, `providers.rs:628`).
///
/// The two variants are NOT symmetric, and that asymmetry is the whole point:
///
/// * [`AuxThinking::Unspecified`] is what every pre-existing caller maps to.
///   It leaves the body exactly as it was — the plain `body()` path never
///   emitted a `temperature` key at all, and this variant must not start one.
/// * [`AuxThinking::Disabled`] is an explicit forced-disabled config, which in
///   legacy WINS over `CLAUDE_CODE_DISABLE_THINKING` (that env is the other
///   disjunct of the same `!hasThinking`, so both spellings of "off" agree) and
///   therefore always yields `temperature: 1`. It additionally drops the
///   `context_management` `clear_thinking` strategy, because legacy derives
///   that field from the same term (see
///   [`ApiClient::send_cancelable_aux`]). Nothing on this path can put a
///   `thinking` body field in place — the plain adapters do not emit one — so
///   "no `thinking` field" holds by construction rather than by a gate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AuxThinking {
    /// Leave the body's temperature rule untouched: today's behaviour, and
    /// what every caller that has not been audited against a legacy
    /// `thinkingConfig` must keep using.
    #[default]
    Unspecified,
    /// The request carries legacy's `{ type: 'disabled' }` thinking config:
    /// legacy sends `temperature: 1` and omits the thinking-derived context
    /// strategy on it.
    Disabled,
}

/// The value half of legacy's temperature rule on the aux (non-streaming,
/// non-`RichOptions`) path: a forced-disabled `thinkingConfig` makes
/// `hasThinking` false, so `claude.ts:1699-1701` yields
/// `options.temperatureOverride ?? 1` and the spread at `:1723` puts it on the
/// wire. The port has no `temperatureOverride` source yet (the recorded
/// remainder at `providers.rs:1004-1006`), so the reachable branch is the
/// literal `1` — the same value `config_temperature` returns there, re-derived
/// here rather than imported because that helper is private to the provider
/// module and takes a `RichOptions` this path does not have.
///
/// Deliberately NOT consulted: `CLAUDE_CODE_DISABLE_THINKING`. Legacy's gate is
/// `thinkingConfig.type !== 'disabled' && !isEnvTruthy(CLAUDE_CODE_DISABLE_THINKING)`
/// (`claude.ts:1602-1604`), so when the call site already forces `disabled` the
/// env can only agree — it disables thinking too. Both spellings of "off"
/// select `temperature: 1`, which is why this function needs no gate of its own
/// and why `AuxThinking::Unspecified` is the ONLY way to leave the key off.
///
/// Placement per wire, matching where each compat conversion puts the value it
/// is handed (`openaiCompat.ts:254`, `openaiResponsesCompat.ts:236` keep it
/// top-level; `geminiCompat.ts:295-296` moves it inside `generationConfig`).
/// Anthropic/Bedrock/Vertex share the anthropic shape, and the last two build
/// their body by delegating to it (`providers.rs:2116`, `:2211`), so top-level
/// is correct for all three.
fn apply_aux_temperature(body: &mut Value, kind: ProviderKind, thinking: AuxThinking) {
    let AuxThinking::Disabled = thinking else {
        return;
    };
    // Exhaustive on purpose: a fifth wire family added to `ProviderKind` has to
    // say here where its temperature goes, the way each compat conversion in
    // `providers.rs` already has to for its own body.
    match kind {
        ProviderKind::Gemini => body["generationConfig"]["temperature"] = json!(1),
        ProviderKind::Anthropic
        | ProviderKind::Bedrock
        | ProviderKind::Vertex
        | ProviderKind::OpenAiChat
        | ProviderKind::OpenAiResponses => body["temperature"] = json!(1),
    }
}

/// Legacy `TaskBudgetParam` (`src/services/api/claude.ts:481-485`): the wire
/// shape of `output_config.task_budget`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TaskBudget {
    /// Legacy `taskBudget.total`; the CLI rejects values that are not positive
    /// integers (`src/main.tsx:988-993`), but the request layer itself does not
    /// re-validate, exactly like `configureTaskBudgetParams`.
    pub total: u64,
    /// Present only after a compaction has consumed part of `total`
    /// (`src/query.ts:504-515`, `:1135-1146`). `Some(0)` is still emitted:
    /// legacy's test is `remaining !== undefined`, not truthiness.
    pub remaining: Option<u64>,
}

/// `tools` accepts provider-neutral `tools::ToolDefinition` values.
/// Pass `tools::definitions_for_tools()` for the built-in file tools.
#[derive(Clone, Debug, Default)]
pub struct RichOptions {
    pub tools: Vec<crate::tools::ToolDefinition>,
    /// `auto`, `none`, `required` or a named tool. Unsupported values fail closed.
    pub tool_choice: Option<String>,
    pub reasoning_effort: Option<String>,
    /// Explicit CLI thinking state; absent retains the provider's prior default.
    pub thinking_mode: Option<String>,
    /// Legacy `thinkingConfig.type === 'enabled'` budget. `None` means the
    /// caller did not select the budget form; adaptive/disabled use no number.
    pub thinking_budget_tokens: Option<u64>,
    /// Legacy `options.taskBudget` (`src/services/api/claude.ts:708-712`),
    /// threaded from `--task-budget` (`src/main.tsx:988`, `:2846-2848`). The
    /// inner request shape is assembled here; registering the CLI flag and
    /// filling this field is the orchestrator's wiring job.
    pub task_budget: Option<TaskBudget>,
}

#[path = "chat_effort.rs"]
mod chat_effort;
pub(crate) use chat_effort::EffortReport;
#[path = "providers.rs"]
mod providers;
#[path = "responses_reasoning.rs"]
pub(crate) mod responses_reasoning;
pub(crate) use providers::max_effort_reaches_the_wire;
pub(crate) use providers::model_supports_effort_for_provider;
pub use responses_reasoning::{ResponsesReasoningItem, ResponsesReasoningSource};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Message {
    pub(crate) role: String,
    pub(crate) content: String,
}

impl Message {
    pub fn system(content: String) -> Self {
        Self {
            role: "system".into(),
            content,
        }
    }

    pub fn user(content: &str) -> Self {
        Self {
            role: "user".into(),
            content: content.to_owned(),
        }
    }

    pub fn assistant(content: String) -> Self {
        Self {
            role: "assistant".into(),
            content,
        }
    }
}

/// One consistent read of [`ProviderAccounting`], handed to the `result`
/// envelope so its four accounting fields cannot describe three different
/// instants.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProviderAccountingSnapshot {
    /// Legacy `getTotalAPIDuration()`.
    pub duration_ms: u64,
    /// Legacy `getTotalAPIDurationWithoutRetries()`.
    pub duration_without_retries_ms: u64,
    /// Legacy `getTotalCostUSD()`.
    pub total_cost_usd: f64,
    /// Legacy `getModelUsage()`.
    pub models: BTreeMap<String, ModelUsage>,
    /// Internal deployment-aware limit consensus for the visible model keys.
    /// This metadata is consumed by result envelope construction and is never
    /// serialized as a field.
    pub model_limits: BTreeMap<String, (Option<u64>, Option<u64>)>,
    /// Legacy `this.totalUsage`, in the wire's `snake_case` shape.
    pub cumulative_usage: Value,
}

/// Per-process provider accounting — the Rust counterpart of legacy's
/// `STATE.totalAPIDuration` / `STATE.modelUsage` / `STATE.totalCostUSD`.
///
/// Legacy keeps these in one module-level object (`src/bootstrap/state.ts:543-568`)
/// that every completed request adds to and the final `result` envelope reads;
/// they are not scoped to a client. The same shape is needed here because the
/// envelope is written by `OutputWriter`, which never sees the transport. Two
/// clients that each held their own counters would report one sub-agent's spend
/// as the whole run's.
///
/// The integer counters are atomics; the per-model cost map (which holds floats
/// and has to be read as a whole) is behind a `Mutex` that is only ever held for
/// a few additions, never across I/O.
///
/// A process that runs several conversations in sequence (the TUI, or an agent
/// that spawns sub-agents) accumulates across all of them, exactly like legacy.
/// That is why an envelope reports *this* accumulator rather than the last
/// turn's usage: legacy's `num_turns` is per-query and its `usage`/`modelUsage`
/// cumulative (`src/QueryEngine.ts:206`, `:788-816`, `:860-862`), with
/// `total_cost_usd` cumulative for the process (`src/cost-tracker.ts:261-276`).
#[derive(Default)]
pub struct ProviderAccounting {
    /// Legacy `totalAPIDuration`: sum of each request's wall time
    /// **including** retry attempts and their backoff waits.
    /// `src/bootstrap/state.ts:543-549` receives
    /// `addToTotalDurationState(durationMsIncludingRetries, durationMs)` from
    /// `src/services/api/logging.ts:688`, and `getTotalAPIDuration()` returns the
    /// first argument's total. Measured from the first attempt's dispatch to the
    /// last attempt's completion; a request that never reached the transport
    /// (e.g. an invalid model name) contributes nothing, matching legacy, whose
    /// `start`/`startIncludingRetries` are armed only once the SDK call is made.
    api_duration_ms: AtomicU64,
    /// Legacy `totalAPIDurationWithoutRetries`: sum of each request's final
    /// attempt only. Kept for the same reason legacy keeps both.
    api_duration_without_retries_ms: AtomicU64,
    /// Legacy `STATE.modelUsage`, keyed by the model string the request was made
    /// with. `src/cost-tracker.ts:250-276` accumulates one entry per model and
    /// `getModelUsage()` hands the whole map to the envelope.
    models: Mutex<AccountingModels>,
    /// Legacy `STATE.hasUnknownModelCost` (`src/bootstrap/state.ts:65`), set by
    /// `setHasUnknownModelCost` (`:745`) from `trackUnknownModelCost`
    /// (`src/utils/modelCost.ts:167-175`).
    ///
    /// It is a LATCH, not a per-request fact: once any request on an
    /// unlisted model has been priced, the whole session's total may be
    /// inaccurate and `/cost` keeps saying so. `resetCostState`
    /// (`state.ts:865-876`) clears it alongside the money totals; there is no
    /// other write. Held here rather than in `commands.rs` because
    /// [`Self::record`] is the one place that prices a request, exactly where
    /// legacy sets it (`getModelCosts`, `modelCost.ts:172`).
    ///
    /// An `AtomicBool` rather than a field behind `models`' mutex: the flag
    /// must be readable while a request is being recorded on another thread,
    /// and the mutex is only ever held for a few additions.
    has_unknown_model_cost: AtomicBool,
}

#[derive(Default)]
struct AccountingModels {
    usage: BTreeMap<String, ModelUsage>,
    /// Latest observed limits per deployment and wire model. Keeping the
    /// origin here prevents one gateway from silently changing another
    /// gateway's limits for an identically named model.
    deployment_limits: BTreeMap<(String, String), DispatchLimits>,
}

/// One entry of legacy `ModelUsage` (`src/entrypoints/sdk/coreSchemas.ts:17-27`).
///
/// Field names are the legacy **camelCase** wire names, and
/// [`ModelUsage::to_legacy_json`] emits them verbatim. The token counts are
/// cumulative per model; `context_window` / `max_output_tokens` are the model's
/// own limits, which legacy fills from `getContextWindowForModel` /
/// `getModelMaxOutputTokens` (`src/cost-tracker.ts:273-274`). Rust has no such
/// table (`session.rs` takes the window as a parameter), so a run reports 0 for
/// those two — see the note on [`Self::to_legacy_json`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ModelUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_input_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub web_search_requests: u64,
    pub cost_usd: f64,
    pub context_window: u64,
    pub max_output_tokens: u64,
}

impl ModelUsage {
    /// Legacy `addToTotalModelUsage` (`src/cost-tracker.ts:246-278`): fold one
    /// completed request's bucket counts and its precomputed cost into this
    /// model's running entry.
    ///
    /// Pure so the accumulation can be tested without touching the
    /// process-global [`ProviderAccounting`] — that accumulator is shared with
    /// tests in other modules that read their own absolute totals, so a unit test
    /// that wrote to it would corrupt them.
    fn accumulate(&mut self, usage: &Value, cost: f64) {
        self.input_tokens += token_field(usage, "input_tokens", "prompt_tokens");
        self.output_tokens += token_field(usage, "output_tokens", "completion_tokens");
        self.cache_read_input_tokens +=
            token_field(usage, "cache_read_input_tokens", "cached_tokens");
        self.cache_creation_input_tokens += token_field(
            usage,
            "cache_creation_input_tokens",
            "cache_creation_input_tokens",
        );
        self.web_search_requests += usage
            .pointer("/server_tool_use/web_search_requests")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        self.cost_usd += cost;
    }

    /// The exact object legacy puts in `result.modelUsage[model]`.
    ///
    /// `context_window` and `max_output_tokens` are emitted as 0 because Rust
    /// has no model→limits table to fill them from. Legacy would print a real
    /// number, so this is a known divergence in *values*, not in shape; it is
    /// deliberately left as 0 rather than guessed at, and the two fields are
    /// present so a consumer that indexes them does not see `undefined`.
    pub fn to_legacy_json(&self) -> Value {
        json!({
            "inputTokens": self.input_tokens,
            "outputTokens": self.output_tokens,
            "cacheReadInputTokens": self.cache_read_input_tokens,
            "cacheCreationInputTokens": self.cache_creation_input_tokens,
            "webSearchRequests": self.web_search_requests,
            "costUSD": self.cost_usd,
            "contextWindow": self.context_window,
            "maxOutputTokens": self.max_output_tokens,
        })
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl ProviderAccounting {
    /// The process-wide accumulator. `OnceLock` so the first use initialises it
    /// without a lazy-static crate.
    fn global() -> &'static ProviderAccounting {
        static ACCOUNTING: std::sync::OnceLock<ProviderAccounting> = std::sync::OnceLock::new();
        ACCOUNTING.get_or_init(ProviderAccounting::default)
    }

    /// Legacy `getTotalAPIDuration()` (`src/bootstrap/state.ts:570`).
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn api_duration_ms() -> u64 {
        Self::global().api_duration_ms.load(Ordering::Relaxed)
    }

    /// Legacy `getTotalAPIDurationWithoutRetries()`.
    pub fn api_duration_without_retries_ms() -> u64 {
        Self::global()
            .api_duration_without_retries_ms
            .load(Ordering::Relaxed)
    }

    /// Legacy `getTotalCostUSD()` (`src/bootstrap/state.ts:566`).
    pub fn total_cost_usd() -> f64 {
        let global = Self::global();
        match global.models.lock() {
            Ok(models) => models
                .usage
                .values()
                .fold(0.0_f64, |total, usage| total + usage.cost_usd),
            Err(poisoned) => poisoned
                .into_inner()
                .usage
                .values()
                .fold(0.0_f64, |total, usage| total + usage.cost_usd),
        }
    }

    /// Legacy `getModelUsage()`: every model's accumulated usage, keyed by the
    /// model string used on the wire.
    pub fn model_usage() -> BTreeMap<String, ModelUsage> {
        Self::models_snapshot()
    }

    /// Legacy `hasUnknownModelCost()` (`src/bootstrap/state.ts:749-751`): true
    /// once any request in this process was priced by the unknown-model
    /// fallback. `/cost` appends its caveat on this
    /// (`src/cost-tracker.ts:231-233`).
    pub fn has_unknown_model_cost() -> bool {
        Self::global()
            .has_unknown_model_cost
            .load(Ordering::Relaxed)
    }

    /// One consistent read of every accumulator, for the `result` envelope.
    ///
    /// The envelope needs four values at once, and reading them through four
    /// separate accessors would let a concurrent sub-agent's request land between
    /// two of them — producing an envelope whose `total_cost_usd` does not price
    /// the `modelUsage` sitting next to it. The model lock is taken once and all
    /// four are derived from that snapshot plus the two duration atomics.
    pub fn current() -> ProviderAccountingSnapshot {
        let global = Self::global();
        let (models, model_limits, cumulative, total_cost_usd) = match global.models.lock() {
            Ok(models_guard) => {
                let mut cumulative = empty_usage();
                let (mut input, mut output, mut cache_read, mut cache_creation, mut web_search) =
                    (0u64, 0u64, 0u64, 0u64, 0u64);
                let mut total_cost_usd = 0.0_f64;
                for usage in models_guard.usage.values() {
                    input += usage.input_tokens;
                    output += usage.output_tokens;
                    cache_read += usage.cache_read_input_tokens;
                    cache_creation += usage.cache_creation_input_tokens;
                    web_search += usage.web_search_requests;
                    total_cost_usd += usage.cost_usd;
                }
                if let Some(object) = cumulative.as_object_mut() {
                    object.insert("input_tokens".into(), json!(input));
                    object.insert("output_tokens".into(), json!(output));
                    object.insert("cache_read_input_tokens".into(), json!(cache_read));
                    object.insert("cache_creation_input_tokens".into(), json!(cache_creation));
                    if let Some(server_tool_use) = object
                        .get_mut("server_tool_use")
                        .and_then(Value::as_object_mut)
                    {
                        server_tool_use.insert("web_search_requests".into(), json!(web_search));
                    }
                }
                let mut models = models_guard.usage.clone();
                let model_limits = consensus_model_limits(&models_guard.deployment_limits);
                apply_limit_consensus(&mut models, &model_limits);
                (models, model_limits, cumulative, total_cost_usd)
            }
            // A panic elsewhere while adding usage must not take the run down;
            // an empty map reports "no accounting", which the envelope renders
            // as `modelUsage: {}` — the same shape legacy emits before any
            // request has completed.
            Err(poisoned) => {
                let models = poisoned.into_inner();
                let cumulative = empty_usage();
                let mut usage = models.usage.clone();
                let model_limits = consensus_model_limits(&models.deployment_limits);
                apply_limit_consensus(&mut usage, &model_limits);
                (usage, model_limits, cumulative, 0.0)
            }
        };
        ProviderAccountingSnapshot {
            duration_ms: global.api_duration_ms.load(Ordering::Relaxed),
            duration_without_retries_ms: global
                .api_duration_without_retries_ms
                .load(Ordering::Relaxed),
            total_cost_usd,
            models,
            model_limits,
            cumulative_usage: cumulative,
        }
    }

    /// Legacy `this.totalUsage` (`src/QueryEngine.ts:206`, grown by
    /// `accumulateUsage` at `:788-816`), rebuilt from the per-model buckets.
    ///
    /// `accumulateUsage` sums exactly the fields `ModelUsage` tracks and takes
    /// `service_tier`/`inference_geo`/`iterations`/`speed` from the most recent
    /// message (`src/services/api/claude.ts:3151-3174`); this has no per-message
    /// history, so those four report the `EMPTY_USAGE` defaults. `speed` in
    /// particular is only ever `fast` on a request that said so, which is
    /// already reflected in the cost of the bucket it landed in.
    ///
    /// Prefer [`Self::current`] when several values are needed at once, so they
    /// come from one snapshot.
    pub fn cumulative_usage() -> Value {
        Self::current().cumulative_usage
    }

    fn models_snapshot() -> BTreeMap<String, ModelUsage> {
        let global = Self::global();
        match global.models.lock() {
            Ok(models) => models.usage.clone(),
            // A panic elsewhere while adding usage must not take the run down;
            // an empty map reports "no accounting", which the envelope renders
            // as `modelUsage: {}` — the same shape legacy emits before any
            // request has completed.
            Err(poisoned) => poisoned.into_inner().usage.clone(),
        }
    }

    /// Record one completed provider request. Called from the transport so
    /// every wire path (blocking, streaming, rich) accounts identically.
    fn record(
        duration_including_retries: Duration,
        duration_final_attempt: Duration,
        dispatch: &DispatchSnapshot,
        usage: Option<&Value>,
    ) {
        Self::global().record_dispatch(
            duration_including_retries,
            duration_final_attempt,
            dispatch,
            usage,
        );
    }

    fn record_dispatch(
        &self,
        duration_including_retries: Duration,
        duration_final_attempt: Duration,
        dispatch: &DispatchSnapshot,
        usage: Option<&Value>,
    ) {
        self.api_duration_ms.fetch_add(
            duration_including_retries.as_millis() as u64,
            Ordering::Relaxed,
        );
        self.api_duration_without_retries_ms
            .fetch_add(duration_final_attempt.as_millis() as u64, Ordering::Relaxed);
        let Some(usage) = usage else {
            return;
        };
        // Legacy sets the latch inside `getModelCosts` (`modelCost.ts:157-175`)
        // and only when a usage payload is actually priced, which is why this
        // sits below the `?` above: a request with no usage never reaches the
        // cost table at all.
        if !has_listed_cost(&dispatch.wire_model) {
            self.has_unknown_model_cost.store(true, Ordering::Relaxed);
        }
        let cost = usd_cost_for_model(&dispatch.wire_model, usage);
        let mut models = match self.models.lock() {
            Ok(models) => models,
            Err(poisoned) => poisoned.into_inner(),
        };
        models.deployment_limits.insert(
            (dispatch.origin.clone(), dispatch.wire_model.clone()),
            dispatch.limits,
        );
        models
            .usage
            .entry(dispatch.wire_model.clone())
            .or_default()
            .accumulate(usage, cost);
    }
}

/// Wall-clock windows one [`ApiClient::send_with_retries`] call spans, captured
/// by the retry loop and read by it afterwards.
///
/// `dispatched` exists because the two error paths before the transport differ:
/// a malformed request (bad model name, unwritable URL) never spent API time at
/// all, while a connection failure did. Legacy only ever arms its timers once the
/// SDK call is made, so recording for the first case would invent duration.
#[derive(Clone, Debug, Default)]
struct DispatchSnapshot {
    /// The model after every request-body mutation, including operator extra
    /// body overrides. This is the model actually sent on the wire.
    wire_model: String,
    origin: String,
    limits: DispatchLimits,
    effort: Option<EffortAttempt>,
}

/// Allowlisted fields from one main-model POST, in transport dispatch order.
/// A missing effort means the wire omitted it. The server's choice is unknown.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct EffortAttempt {
    pub(crate) protocol: &'static str,
    pub(crate) model: String,
    pub(crate) effort: Option<&'static str>,
    pub(crate) thinking: Option<&'static str>,
    pub(crate) budget_tokens: Option<u64>,
    pub(crate) output_limit: Option<u64>,
    pub(crate) retry_reason: Option<&'static str>,
}

impl EffortAttempt {
    fn from_wire(kind: ProviderKind, model: &str, body: &Value) -> Self {
        // Extra-body overrides can contain arbitrary strings. Keep model IDs
        // bounded and exclude paths, URLs, credentials and control characters.
        let model = if (1..=256).contains(&model.len())
            && !model.starts_with('/')
            && !model.contains(":/")
            && !model.contains("..")
            && model
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-:/+[]@".contains(&c))
        {
            crate::error_log::redact_for_log(model)
        } else {
            "[REDACTED]".to_owned()
        };
        let effort = chat_effort::effort_field(kind)
            .and_then(|field| chat_effort::effort_value(body, field))
            .map(|value| match value {
                "none" => "none",
                other => chat_effort::named_level(other).unwrap_or("other"),
            });
        let (thinking, budget_tokens, output_limit) = match kind {
            ProviderKind::OpenAiChat => (
                body["enable_thinking"]
                    .as_bool()
                    .map(|enabled| if enabled { "enabled" } else { "disabled" }),
                body["thinking_budget"].as_u64(),
                body.get("max_completion_tokens")
                    .unwrap_or(&body["max_tokens"])
                    .as_u64(),
            ),
            ProviderKind::OpenAiResponses => (None, None, body["max_output_tokens"].as_u64()),
            ProviderKind::Gemini => (
                None,
                body["generationConfig"]["thinkingConfig"]["thinkingBudget"].as_u64(),
                body["generationConfig"]["maxOutputTokens"].as_u64(),
            ),
            _ => (
                body["thinking"]["type"].as_str().map(|mode| match mode {
                    "enabled" => "enabled",
                    "disabled" => "disabled",
                    "adaptive" => "adaptive",
                    _ => "other",
                }),
                body["thinking"]["budget_tokens"].as_u64(),
                body["max_tokens"].as_u64(),
            ),
        };
        Self {
            protocol: if kind == ProviderKind::OpenAiResponses {
                "openai-responses"
            } else {
                kind.as_str()
            },
            model,
            effort,
            thinking,
            budget_tokens,
            output_limit,
            retry_reason: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct DispatchLimits {
    context_window: Option<u64>,
    max_output_tokens: Option<u64>,
}

fn consensus_model_limits(
    observations: &BTreeMap<(String, String), DispatchLimits>,
) -> BTreeMap<String, (Option<u64>, Option<u64>)> {
    let mut grouped: BTreeMap<String, Vec<DispatchLimits>> = BTreeMap::new();
    for ((_, model), limits) in observations {
        grouped.entry(model.clone()).or_default().push(*limits);
    }
    grouped
        .into_iter()
        .map(|(model, limits)| {
            let context = limits
                .iter()
                .map(|limits| limits.context_window)
                .reduce(|left, right| (left == right).then_some(left).flatten());
            let max_output = limits
                .iter()
                .map(|limits| limits.max_output_tokens)
                .reduce(|left, right| (left == right).then_some(left).flatten());
            (model, (context.flatten(), max_output.flatten()))
        })
        .collect()
}

fn apply_limit_consensus(
    models: &mut BTreeMap<String, ModelUsage>,
    consensus: &BTreeMap<String, (Option<u64>, Option<u64>)>,
) {
    for (model, (context_window, max_output_tokens)) in consensus {
        let Some(usage) = models.get_mut(model) else {
            continue;
        };
        usage.context_window = (*context_window).unwrap_or(0);
        usage.max_output_tokens = (*max_output_tokens).unwrap_or(0);
    }
}

#[cfg(test)]
mod model_limit_consensus_tests {
    use super::*;

    const MODEL: &str = "fixture/shared-deployment-model";

    #[derive(Clone, Copy)]
    struct Observation {
        origin: &'static str,
        context_window: Option<u64>,
        max_output_tokens: Option<u64>,
        input_tokens: u64,
        output_tokens: u64,
    }

    fn snapshot(
        observations: impl IntoIterator<Item = Observation>,
    ) -> (
        BTreeMap<String, ModelUsage>,
        BTreeMap<String, (Option<u64>, Option<u64>)>,
    ) {
        let accounting = ProviderAccounting::default();
        for observation in observations {
            let dispatch = DispatchSnapshot {
                wire_model: MODEL.to_owned(),
                origin: observation.origin.to_owned(),
                effort: None,
                limits: DispatchLimits {
                    context_window: observation.context_window,
                    max_output_tokens: observation.max_output_tokens,
                },
            };
            accounting.record_dispatch(
                Duration::ZERO,
                Duration::ZERO,
                &dispatch,
                Some(&json!({
                    "input_tokens": observation.input_tokens,
                    "output_tokens": observation.output_tokens,
                })),
            );
        }

        let models = accounting.models.lock().unwrap();
        let limits = consensus_model_limits(&models.deployment_limits);
        let mut usage = models.usage.clone();
        apply_limit_consensus(&mut usage, &limits);
        (usage, limits)
    }

    #[test]
    fn same_named_model_keeps_equal_limits_across_distinct_origins_and_sums_tokens() {
        let observations = [
            Observation {
                origin: "https://gateway-a.example.test",
                context_window: Some(65_536),
                max_output_tokens: Some(16_384),
                input_tokens: 11,
                output_tokens: 7,
            },
            Observation {
                origin: "https://gateway-b.example.test",
                context_window: Some(65_536),
                max_output_tokens: Some(16_384),
                input_tokens: 17,
                output_tokens: 5,
            },
        ];
        let (usage, limits) = snapshot(observations);
        let model = usage.get(MODEL).unwrap();
        assert_eq!(model.input_tokens, 28);
        assert_eq!(model.output_tokens, 12);
        assert_eq!(model.context_window, 65_536);
        assert_eq!(model.max_output_tokens, 16_384);
        assert_eq!(limits.get(MODEL), Some(&(Some(65_536), Some(16_384))));
    }

    #[test]
    fn known_limit_conflicts_are_order_independent_and_only_conflicting_fields_clear() {
        let a = Observation {
            origin: "https://gateway-a.example.test",
            context_window: Some(65_536),
            max_output_tokens: Some(16_384),
            input_tokens: 3,
            output_tokens: 2,
        };
        let b = Observation {
            origin: "https://gateway-b.example.test",
            context_window: Some(131_072),
            max_output_tokens: Some(16_384),
            input_tokens: 4,
            output_tokens: 1,
        };
        let forward = snapshot([a, b]);
        let reverse = snapshot([b, a]);
        assert_eq!(forward, reverse);
        let model = forward.0.get(MODEL).unwrap();
        assert_eq!(model.input_tokens, 7);
        assert_eq!(model.output_tokens, 3);
        assert_eq!(model.context_window, 0);
        assert_eq!(model.max_output_tokens, 16_384);
        assert_eq!(forward.1.get(MODEL), Some(&(None, Some(16_384))));
    }

    #[test]
    fn unknown_observation_clears_that_limit_and_all_unknown_limits_stay_zero() {
        let known_and_unknown = snapshot([
            Observation {
                origin: "https://gateway-a.example.test",
                context_window: Some(65_536),
                max_output_tokens: Some(16_384),
                input_tokens: 2,
                output_tokens: 1,
            },
            Observation {
                origin: "https://gateway-b.example.test",
                context_window: None,
                max_output_tokens: Some(16_384),
                input_tokens: 5,
                output_tokens: 3,
            },
        ]);
        let model = known_and_unknown.0.get(MODEL).unwrap();
        assert_eq!(model.input_tokens, 7);
        assert_eq!(model.output_tokens, 4);
        assert_eq!(model.context_window, 0);
        assert_eq!(model.max_output_tokens, 16_384);
        assert_eq!(known_and_unknown.1.get(MODEL), Some(&(None, Some(16_384))));

        let fully_unknown = snapshot([
            Observation {
                origin: "https://gateway-a.example.test",
                context_window: None,
                max_output_tokens: None,
                input_tokens: 1,
                output_tokens: 1,
            },
            Observation {
                origin: "https://gateway-b.example.test",
                context_window: None,
                max_output_tokens: None,
                input_tokens: 1,
                output_tokens: 1,
            },
        ]);
        let model = fully_unknown.0.get(MODEL).unwrap();
        assert_eq!(model.context_window, 0);
        assert_eq!(model.max_output_tokens, 0);
        assert_eq!(fully_unknown.1.get(MODEL), Some(&(None, None)));
    }
}

#[derive(Clone, Debug)]
struct RequestTiming {
    /// Legacy `startIncludingRetries`: armed once, before the first attempt.
    run_started: Instant,
    /// Legacy `start`: re-armed for every attempt.
    attempt_started: Instant,
    /// True once a request reached the transport.
    dispatched: bool,
    /// Final wire identity of the last dispatched attempt.
    dispatch: DispatchSnapshot,
}

impl Default for RequestTiming {
    fn default() -> Self {
        Self {
            run_started: Instant::now(),
            attempt_started: Instant::now(),
            dispatched: false,
            dispatch: DispatchSnapshot::default(),
        }
    }
}

/// What one completed request contributes to [`ProviderAccounting`].
///
/// Only the rich paths carry token usage; the plain-text transport returns a
/// `String`, whose request still costs wall-clock time (that is what a
/// non-streaming `--output-format text` run bills on) but reports no tokens.
trait Accounted {
    fn accounted_usage(&self) -> Option<Value>;
    fn redact_responses_diagnostics(&mut self) {}
}

impl Accounted for String {
    fn accounted_usage(&self) -> Option<Value> {
        None
    }
}

impl Accounted for ProviderTurn {
    fn accounted_usage(&self) -> Option<Value> {
        self.usage.clone()
    }

    fn redact_responses_diagnostics(&mut self) {
        match &mut self.status {
            TurnStatus::Failed(reason) => {
                *reason = "Responses provider failed; remote diagnostic withheld to protect opaque reasoning state".into();
            }
            TurnStatus::Incomplete(reason)
                if !matches!(reason.as_str(), "max_output_tokens" | "content_filter") =>
            {
                *reason = "Responses provider incomplete; remote diagnostic withheld to protect opaque reasoning state".into();
            }
            _ => {}
        }
    }
}

/// Read a token count under its Anthropic name, falling back to the name the
/// OpenAI-compatible adapters emit. `providers::gemini_usage` already rewrites
/// Gemini counts to `input_tokens`/`output_tokens`, so no third spelling is
/// needed here.
fn token_field(usage: &Value, primary: &str, fallback: &str) -> u64 {
    usage
        .get(primary)
        .or_else(|| usage.get(fallback))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

/// Legacy `EMPTY_USAGE` (`src/services/api/emptyUsage.ts:8-22`), field for
/// field. Legacy hands this object to the envelope when a run failed before any
/// request reported usage (`src/cli/print.ts:2438`, `:4856`), so `result.usage`
/// is always a full object and never `null` — a consumer that indexes
/// `usage.input_tokens` must not see `undefined`.
pub fn empty_usage() -> Value {
    json!({
        "input_tokens": 0,
        "cache_creation_input_tokens": 0,
        "cache_read_input_tokens": 0,
        "output_tokens": 0,
        "server_tool_use": { "web_search_requests": 0, "web_fetch_requests": 0 },
        "service_tier": "standard",
        "cache_creation": { "ephemeral_1h_input_tokens": 0, "ephemeral_5m_input_tokens": 0 },
        "inference_geo": "",
        "iterations": [],
        "speed": "standard",
    })
}

/// Legacy `updateUsage` (`src/services/api/claude.ts:3062-3125`): fold one
/// partial usage payload into the running total for the current message.
///
/// The Anthropic stream splits usage across two frames — `message_start` carries
/// `input_tokens`/cache counts and `message_delta` carries `output_tokens` (plus
/// a final `input_tokens` when the server reports it) — so the stream decoder
/// must merge, not overwrite. Legacy guards each input-side field with
/// `!= null && > 0` specifically so a `message_delta` that reports `0` cannot
/// erase the real `input_tokens` seen at `message_start` (`:3070-3079`); an
/// unguarded merge is what would make every streamed request bill zero input.
///
/// `part` fields that are absent, `null`, or (for the input-side fields) zero
/// keep the existing value; `output_tokens` uses `??`, matching legacy, because
/// a genuine `0` output count is meaningful for an aborted stream.
pub fn update_usage(total: Option<&Value>, part: Option<&Value>) -> Option<Value> {
    let part = part?;
    let keep_positive = |name: &str| -> Value {
        part.get(name)
            .and_then(Value::as_u64)
            .filter(|value| *value > 0)
            .map(|value| json!(value))
            .or_else(|| total.and_then(|existing| existing.get(name).cloned()))
            .unwrap_or(Value::from(0))
    };
    let mut merged = match total {
        Some(existing) if existing.is_object() => existing.clone(),
        _ => empty_usage(),
    };
    let Some(object) = merged.as_object_mut() else {
        return Some(merged);
    };
    for name in [
        "input_tokens",
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
    ] {
        object.insert(name.to_owned(), keep_positive(name));
    }
    if let Some(output) = part.get("output_tokens").filter(|value| !value.is_null()) {
        object.insert("output_tokens".to_owned(), output.clone());
    }
    if let Some(server_tool_use) = part.get("server_tool_use").filter(|v| !v.is_null()) {
        object.insert("server_tool_use".to_owned(), server_tool_use.clone());
    }
    if let Some(cache_creation) = part.get("cache_creation").filter(|v| !v.is_null()) {
        object.insert("cache_creation".to_owned(), cache_creation.clone());
    }
    if let Some(iterations) = part.get("iterations").filter(|v| !v.is_null()) {
        object.insert("iterations".to_owned(), iterations.clone());
    }
    // `speed` is read from the part when present (`:3123`), and it is the field
    // the fast-mode pricing tier keys off, so dropping it would silently bill an
    // Opus 4.6 fast request at the standard 5/25 rate. `service_tier` and
    // `inference_geo` always keep the existing value, as legacy does
    // (`:3093`, `:3121`).
    if let Some(speed) = part.get("speed").filter(|v| !v.is_null()) {
        object.insert("speed".to_owned(), speed.clone());
    }
    Some(merged)
}

/// Legacy `calculateUSDCost` (`src/utils/modelCost.ts:177-179`) →
/// `tokensToUSDCost` (`:131-142`). Multiplies the per-Mtok tier by each token
/// bucket plus a flat $0.01 per web-search request.
///
/// Fast mode is resolved from the usage payload's `speed` field, not the model
/// name — `getModelCosts:148-153` upgrades Opus 4.6 to the 30/150 tier only when
/// the response says `"speed": "fast"`. That is why this takes the whole usage
/// object rather than a name.
///
/// Reads the environment for the two legacy inputs (`CLAUDE_CODE_DISABLE_FAST_MODE`
/// and the `ANTHROPIC_DEFAULT_SONNET_MODEL` unknown-model fallback); use
/// [`usd_cost_for_model_with`] when the caller already has a [`CostEnvironment`].
pub fn usd_cost_for_model(model: &str, usage: &Value) -> f64 {
    let costs = model_costs_for_usage(model, usage);
    tokens_to_usd_cost(usage, &costs)
}

/// [`usd_cost_for_model`] with the environment passed in, so the arithmetic is a
/// pure function of `(env, model, usage)` and a test never depends on the
/// developer's shell. Mirrors legacy's split between `process.env` reads and
/// `tokensToUSDCost`'s pure multiplication.
#[cfg_attr(not(test), allow(dead_code))]
pub fn usd_cost_for_model_with(env: &CostEnvironment, model: &str, usage: &Value) -> f64 {
    let costs = model_costs_for_usage_with(env, model, usage);
    tokens_to_usd_cost(usage, &costs)
}

/// Legacy `tokensToUSDCost` (`src/utils/modelCost.ts:131-142`): the pure
/// multiplication of each bucket by its tier price, plus the flat per-request
/// web-search charge. Separated from the tier lookup so both the env-reading and
/// env-passing paths share one arithmetic implementation.
fn tokens_to_usd_cost(usage: &Value, costs: &ModelCosts) -> f64 {
    token_field(usage, "input_tokens", "prompt_tokens") as f64 / 1_000_000.0 * costs.input_tokens
        + token_field(usage, "output_tokens", "completion_tokens") as f64 / 1_000_000.0
            * costs.output_tokens
        + token_field(usage, "cache_read_input_tokens", "cached_tokens") as f64 / 1_000_000.0
            * costs.prompt_cache_read_tokens
        + token_field(
            usage,
            "cache_creation_input_tokens",
            "cache_creation_input_tokens",
        ) as f64
            / 1_000_000.0
            * costs.prompt_cache_write_tokens
        + usage
            .pointer("/server_tool_use/web_search_requests")
            .and_then(Value::as_u64)
            .unwrap_or(0) as f64
            * costs.web_search_requests
}

/// The two `process.env` inputs legacy's cost path reads, captured so the
/// arithmetic below is a pure function and a test never inherits the
/// developer's shell.
///
/// * `fast_mode_disabled` — legacy `!isFastModeEnabled()`, i.e.
///   `isEnvTruthy(CLAUDE_CODE_DISABLE_FAST_MODE)` (`src/utils/fastMode.ts:38-40`).
/// * `default_sonnet_model` — the model `ANTHROPIC_DEFAULT_SONNET_MODEL` names,
///   which is what `getDefaultSonnetModel()` (`src/utils/model/model.ts:136-144`)
///   and therefore the non-Max default main-loop model resolve to. It is the
///   tier legacy's unknown-model fallback uses (see [`model_costs_for_usage_with`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CostEnvironment {
    pub fast_mode_disabled: bool,
    pub default_sonnet_model: Option<String>,
}

impl CostEnvironment {
    /// Read the two variables from the process environment. `isEnvTruthy`
    /// semantics (`1`/`true`/`yes`/`on`, trimmed and lower-cased) come from
    /// [`crate::config::is_env_truthy`], the same predicate every other gate in
    /// the port uses.
    pub fn from_env() -> Self {
        Self {
            fast_mode_disabled: std::env::var("CLAUDE_CODE_DISABLE_FAST_MODE")
                .is_ok_and(|value| crate::config::is_env_truthy(&value)),
            default_sonnet_model: std::env::var("ANTHROPIC_DEFAULT_SONNET_MODEL")
                .ok()
                .filter(|value| !value.is_empty()),
        }
    }
}

/// [`model_costs_with`] with the fast-mode override applied
/// (`src/utils/modelCost.ts:94-99`, `getOpus46CostTier`).
///
/// Legacy reaches the 30/150 tier only when the response says
/// `"speed": "fast"`, `isFastModeEnabled()` is true (i.e.
/// `CLAUDE_CODE_DISABLE_FAST_MODE` is NOT truthy), AND the canonical short name
/// is **exactly** `claude-opus-4-6` (`modelCost.ts:148-153`). The port checked
/// only `speed == "fast"`, so with fast mode disabled an Opus 4.6 fast turn
/// billed $30/Mtok instead of $5 — a 6x overcharge on input and output.
///
/// The third condition is an equality, not a `contains`: measured, `opus-4-6`
/// and `my-opus-4-6-clone` do not canonicalise to a shipped id, so they take the
/// unknown-model tier (3/15) whether or not they say `speed: "fast"`, while
/// `us.anthropic.claude-opus-4-6-v1` and `CLAUDE-OPUS-4-6` do and get 30.
/// Pinned by `fast_mode_tier_is_gated_on_the_disable_env_var`.
pub fn model_costs_for_usage(model: &str, usage: &Value) -> ModelCosts {
    model_costs_for_usage_with(&CostEnvironment::from_env(), model, usage)
}

/// [`model_costs_for_usage`] with the environment passed in.
pub fn model_costs_for_usage_with(env: &CostEnvironment, model: &str, usage: &Value) -> ModelCosts {
    let opus_4_6 = cost_short_name(model) == "claude-opus-4-6";
    let fast = usage.get("speed").and_then(Value::as_str) == Some("fast");
    if opus_4_6 && fast && !env.fast_mode_disabled {
        return COST_TIER_30_150;
    }
    model_costs_with(env, model)
}

/// One row of legacy `MODEL_COSTS` (`src/utils/modelCost.ts:36-126`): USD per
/// million tokens, plus the flat per-request web-search price.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ModelCosts {
    pub input_tokens: f64,
    pub output_tokens: f64,
    pub prompt_cache_write_tokens: f64,
    pub prompt_cache_read_tokens: f64,
    pub web_search_requests: f64,
}

/// `COST_TIER_3_15` — Sonnet 4 / 4.5 / 4.6 and the two older Sonnet tiers that
/// share it (`src/utils/modelCost.ts:36-42`).
const COST_TIER_3_15: ModelCosts = ModelCosts {
    input_tokens: 3.0,
    output_tokens: 15.0,
    prompt_cache_write_tokens: 3.75,
    prompt_cache_read_tokens: 0.3,
    web_search_requests: 0.01,
};
/// `COST_TIER_15_75` — Opus 4 / 4.1 (`:45-51`).
const COST_TIER_15_75: ModelCosts = ModelCosts {
    input_tokens: 15.0,
    output_tokens: 75.0,
    prompt_cache_write_tokens: 18.75,
    prompt_cache_read_tokens: 1.5,
    web_search_requests: 0.01,
};
/// `COST_TIER_5_25` — Opus 4.5 / 4.6 (`:54-60`).
///
/// It is ALSO `DEFAULT_UNKNOWN_MODEL_COST` (`:89`), but only as the SECOND-level
/// fallback. Legacy's first fallback for an unrecognised model is the tier of the
/// user's DEFAULT MAIN-LOOP model, resolved at call time
/// (`return MODEL_COSTS[getCanonicalName(getDefaultMainLoopModelSetting())] ??
/// DEFAULT_UNKNOWN_MODEL_COST`), so this constant prices an unknown model only
/// when that default is itself missing — which cannot happen for a shipped
/// default. Reading it as "the unknown-model price" is a 1.67x overcharge for
/// this fork, whose default is `claude-sonnet-4-6` (3/15).
const COST_TIER_5_25: ModelCosts = ModelCosts {
    input_tokens: 5.0,
    output_tokens: 25.0,
    prompt_cache_write_tokens: 6.25,
    prompt_cache_read_tokens: 0.5,
    web_search_requests: 0.01,
};
/// `COST_TIER_30_150` — fast-mode Opus 4.6 (`:63-69`).
const COST_TIER_30_150: ModelCosts = ModelCosts {
    input_tokens: 30.0,
    output_tokens: 150.0,
    prompt_cache_write_tokens: 37.5,
    prompt_cache_read_tokens: 3.0,
    web_search_requests: 0.01,
};
/// `COST_HAIKU_35` — Claude 3.5 Haiku (`:72-78`).
const COST_HAIKU_35: ModelCosts = ModelCosts {
    input_tokens: 0.8,
    output_tokens: 4.0,
    prompt_cache_write_tokens: 1.0,
    prompt_cache_read_tokens: 0.08,
    web_search_requests: 0.01,
};
/// `COST_HAIKU_45` — Haiku 4.5 (`:81-87`).
const COST_HAIKU_45: ModelCosts = ModelCosts {
    input_tokens: 1.0,
    output_tokens: 5.0,
    prompt_cache_write_tokens: 1.25,
    prompt_cache_read_tokens: 0.1,
    web_search_requests: 0.01,
};

/// Legacy `getModelCosts` (`src/utils/modelCost.ts:144-164`) minus the analytics
/// call: canonicalise to a short name, look that name up in `MODEL_COSTS`, and
/// fall back exactly as legacy does for a name the table does not contain.
///
/// **The lookup is an exact-key match, not a substring match.** Legacy builds
/// `MODEL_COSTS` from `firstPartyNameToCanonical(...)` keys and indexes it with
/// `getCanonicalName(model)`, so a name that does not canonicalise to one of the
/// eleven shipped short names misses the table even if it *contains* a model
/// family (measured: `opus-4-6`, `my-opus-4-6-clone` and
/// `my-sonnet-4-deployment` all take the fallback tier, not the tier their
/// substring suggests). The port previously matched by `contains`, which priced
/// such a name as a real model — the "wrong model id, silently" failure this
/// contract exists to prevent.
///
/// The unknown-model fallback is **dynamic** in legacy: it returns the tier of
/// `getCanonicalName(getDefaultMainLoopModelSetting())`, i.e. whatever the user's
/// default main-loop model prices at, and only uses `DEFAULT_UNKNOWN_MODEL_COST`
/// if that too is missing. This fork's default is Sonnet 4.6 (3/15) for a
/// non-Max customer, so an unknown model costs 3/15 here — not the 5/25 the port
/// used to hardcode, which overcharged every unrecognised model by 1.67x.
/// `ANTHROPIC_DEFAULT_SONNET_MODEL` is honoured through
/// [`CostEnvironment::default_sonnet_model`].
///
/// The `[1m]`-style context suffix and provider prefixes are handled by the
/// canonicaliser (`us.anthropic.claude-opus-4-6-v1:0` prices as
/// `claude-opus-4-6`). Fast mode is not handled here — it depends on the
/// response payload, see [`model_costs_for_usage`].
pub fn model_costs_with(env: &CostEnvironment, model: &str) -> ModelCosts {
    listed_costs(model).unwrap_or_else(|| unknown_model_costs(env))
}

/// `MODEL_COSTS[getCanonicalName(model)]` (`src/utils/modelCost.ts:157`) —
/// `Some` exactly when legacy finds the model in its table, `None` when it falls
/// through to the default-tier fallback.
///
/// Split out of [`model_costs_with`] so the unknown-model LATCH
/// ([`ProviderAccounting::has_unknown_model_cost`]) keys off the same table as
/// the price. Two separate lists would be a silent drift: a model added to one
/// and not the other would price correctly while still being reported as
/// unknown, or vice versa.
///
/// Fast mode is deliberately absent: legacy's `getModelCosts:148-153` returns
/// the 30/150 tier for a fast Opus 4.6 BEFORE the table lookup, so that request
/// never counts as unknown. [`model_costs_for_usage_with`] applies that branch
/// ahead of this call, which is why `claude-opus-4-6` is in the list and its
/// fast tier is not.
fn listed_costs(model: &str) -> Option<ModelCosts> {
    match cost_short_name(model).as_str() {
        "claude-opus-4-6" | "claude-opus-4-5" => Some(COST_TIER_5_25),
        "claude-opus-4-1" | "claude-opus-4" => Some(COST_TIER_15_75),
        "claude-sonnet-4-6" | "claude-sonnet-4-5" | "claude-sonnet-4" | "claude-3-5-sonnet"
        | "claude-3-7-sonnet" => Some(COST_TIER_3_15),
        "claude-haiku-4-5" => Some(COST_HAIKU_45),
        "claude-3-5-haiku" => Some(COST_HAIKU_35),
        // Anything else — including `claude-3-opus`/`claude-3-sonnet`/
        // `claude-3-haiku`, which canonicalise to themselves and are absent from
        // `MODEL_COSTS` — takes the default main-loop model's tier
        // (`modelCost.ts:159-163`).
        _ => None,
    }
}

/// Legacy `MODEL_COSTS[getCanonicalName(model)] !== undefined`
/// (`src/utils/modelCost.ts:157-165`), the exact condition that drives
/// `trackUnknownModelCost`. A model absent from the table is priced by fallback
/// AND latches the session's "costs may be inaccurate" notice.
///
/// Opus 4.6 in fast mode is a listed model from legacy's point of view even
/// though its tier bypasses the table, and it is in [`listed_costs`] for that
/// reason; this predicate therefore ignores the usage payload entirely. A caller
/// that needs the fast distinction asks [`model_costs_for_usage_with`].
pub fn has_listed_cost(model: &str) -> bool {
    listed_costs(model).is_some()
}

/// The tier legacy charges for a model it does not recognise
/// (`src/utils/modelCost.ts:159-163`):
/// `MODEL_COSTS[getCanonicalName(getDefaultMainLoopModelSetting())] ??
/// DEFAULT_UNKNOWN_MODEL_COST`.
///
/// `getDefaultMainLoopModelSetting()` (`src/utils/model/model.ts:195-217`)
/// returns Opus for a Max/Team-Premium customer and Sonnet otherwise. The port
/// cannot determine the subscription (`rust/api.rs`'s
/// `subscriber_gates_are_absent_because_the_inputs_do_not_exist` records why),
/// so it uses the non-subscriber default, which is also the only default a
/// credential-less or API-key run has. `ANTHROPIC_DEFAULT_SONNET_MODEL` overrides
/// it through the environment, matching `getDefaultSonnetModel`
/// (`src/utils/model/model.ts:136-144`).
fn unknown_model_costs(env: &CostEnvironment) -> ModelCosts {
    let default_model = env
        .default_sonnet_model
        .as_deref()
        .unwrap_or(DEFAULT_UNKNOWN_FALLBACK_MODEL);
    let canonical = cost_short_name(default_model);
    // Same exact-key rule as the main lookup: a default model that is itself
    // unrecognised cannot price an unrecognised request.
    match canonical.as_str() {
        "claude-opus-4-6" | "claude-opus-4-5" => COST_TIER_5_25,
        "claude-opus-4-1" | "claude-opus-4" => COST_TIER_15_75,
        "claude-sonnet-4-6" | "claude-sonnet-4-5" | "claude-sonnet-4" | "claude-3-5-sonnet"
        | "claude-3-7-sonnet" => COST_TIER_3_15,
        "claude-haiku-4-5" => COST_HAIKU_45,
        "claude-3-5-haiku" => COST_HAIKU_35,
        _ => DEFAULT_UNKNOWN_MODEL_COST,
    }
}

/// The non-subscriber default main-loop model of this fork
/// (`getDefaultSonnetModel` → `getModelStrings().sonnet46`,
/// `src/utils/model/model.ts:136-144`), used when
/// `ANTHROPIC_DEFAULT_SONNET_MODEL` is unset.
const DEFAULT_UNKNOWN_FALLBACK_MODEL: &str = "claude-sonnet-4-6";

/// `DEFAULT_UNKNOWN_MODEL_COST` (`src/utils/modelCost.ts:89`): legacy's second
/// level of fallback, used only when the default main-loop model is itself
/// absent from `MODEL_COSTS`.
const DEFAULT_UNKNOWN_MODEL_COST: ModelCosts = COST_TIER_5_25;

/// Legacy `getCanonicalName` (`src/utils/model/model.ts:339-343`) →
/// `firstPartyNameToCanonical` (`:277-333`), for **pricing only**.
///
/// This is deliberately separate from [`canonical_model_name`], which other
/// modules share for beta selection and capability gates and which strips any
/// provider prefix. Pricing needs legacy's exact semantics, because the result
/// is used as a `MODEL_COSTS` key: lower-case, then an ordered `includes` check
/// that yields one of the shipped short names, then legacy's
/// `/(claude-(\d+-\d+-)?\w+)/` capture, then the input unchanged.
///
/// The order matters and mirrors legacy: `claude-opus-4-6` is tested before
/// `claude-opus-4`, `claude-sonnet-4-6` before `claude-sonnet-4`, so
/// `claude-opus-4-6-20260101` does not degrade to `claude-opus-4` (15/75).
fn cost_short_name(model: &str) -> String {
    let name = model.to_ascii_lowercase();
    // Ordered exactly as `firstPartyNameToCanonical` (`model.ts:283-325`).
    for (needle, short) in [
        ("claude-opus-4-6", "claude-opus-4-6"),
        ("claude-opus-4-5", "claude-opus-4-5"),
        ("claude-opus-4-1", "claude-opus-4-1"),
        ("claude-opus-4", "claude-opus-4"),
        ("claude-sonnet-4-6", "claude-sonnet-4-6"),
        ("claude-sonnet-4-5", "claude-sonnet-4-5"),
        ("claude-sonnet-4", "claude-sonnet-4"),
        ("claude-haiku-4-5", "claude-haiku-4-5"),
        ("claude-3-7-sonnet", "claude-3-7-sonnet"),
        ("claude-3-5-sonnet", "claude-3-5-sonnet"),
        ("claude-3-5-haiku", "claude-3-5-haiku"),
        ("claude-3-opus", "claude-3-opus"),
        ("claude-3-sonnet", "claude-3-sonnet"),
        ("claude-3-haiku", "claude-3-haiku"),
    ] {
        if name.contains(needle) {
            return short.to_owned();
        }
    }
    // `name.match(/(claude-(\d+-\d+-)?\w+)/)` — the first such run, `\w` being
    // ASCII in JS. A hand-rolled scan avoids compiling a regex per request and
    // keeps `\w` ASCII, where Rust's unicode-aware `\w` would differ.
    if let Some(start) = name.find("claude-") {
        let rest = &name[start + "claude-".len()..];
        let digits = |s: &str| s.bytes().take_while(u8::is_ascii_digit).count();
        let is_word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
        // `(\d+-\d+-)?` consumes a `digit+-digit+-` prefix when one is present.
        let first = digits(rest);
        let version = if first > 0 && rest.as_bytes().get(first) == Some(&b'-') {
            let second_start = first + 1;
            let second = digits(&rest[second_start..]);
            if second > 0 && rest.as_bytes().get(second_start + second) == Some(&b'-') {
                second_start + second + 1
            } else {
                0
            }
        } else {
            0
        };
        let word_after = |offset: usize| rest[offset..].bytes().take_while(|b| is_word(*b)).count();
        // The optional group is greedy but BACKTRACKS: `claude-3-5-` has no
        // `\w` left once `3-5-` is consumed, so the regex retries without the
        // group and captures `claude-3` (measured). Checked in that order —
        // group first, then without.
        let (offset, word) = {
            let with_group = word_after(version);
            if version > 0 && with_group > 0 {
                (version, with_group)
            } else {
                (0, word_after(0))
            }
        };
        if word > 0 {
            let end = start + "claude-".len() + offset + word;
            return name[start..end].to_owned();
        }
        // `claude-` with no `\w` after it cannot satisfy the capture; fall
        // through to legacy's `return name`.
    }
    name
}

/// `firstPartyNameToCanonical` / `getCanonicalName`
/// (`src/utils/model/model.ts:277-343`), reduced to what pricing needs: lower-case,
/// drop the `[1m]` context suffix, and strip a provider prefix (Bedrock ARNs,
/// `us.anthropic.`, Vertex `@`). Unknown names pass through lower-cased, as
/// legacy's final `return name` does.
pub fn canonical_model_name(model: &str) -> String {
    let trimmed = strip_model_context_suffix(model).to_ascii_lowercase();
    // Legacy `resolveOverriddenModel` maps provider ARNs back to the 1P id;
    // the pricing lookup then only checks `includes(...)`, so keeping the
    // `claude-…` fragment is enough. Drop anything before the first known
    // family marker.
    for marker in ["claude-", "opus-", "sonnet-", "haiku-"] {
        if let Some(index) = trimmed.find(marker) {
            return trimmed[index..].to_owned();
        }
    }
    trimmed
}

/// Legacy `stripModelContextSuffix` (`src/utils/context.ts:78-80`): remove a
/// trailing `[<digits>][k|m]` window marker.
fn strip_model_context_suffix(model: &str) -> &str {
    let trimmed = model.trim();
    let Some(rest) = trimmed.strip_suffix(']') else {
        return trimmed;
    };
    let Some(open) = rest.rfind('[') else {
        return trimmed;
    };
    let body = &rest[open + 1..];
    let (digits, unit) = match body.strip_suffix(['k', 'K', 'm', 'M']) {
        None => (body, ""),
        Some(without_unit) => (without_unit, &body[without_unit.len() - 1..body.len()]),
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return trimmed;
    }
    let _ = unit;
    trimmed[..open].trim_end()
}

/// Provider I/O polls both caller and shutdown cancellation. Cancelling drops
/// the pending operation and releases its transport slot before returning.
#[derive(Clone)]
pub struct CancellationToken {
    cancelled: std::sync::Arc<AtomicBool>,
    shutdown: Option<crate::lifecycle::CancellationToken>,
}

impl CancellationToken {
    pub fn new() -> Self {
        Self {
            cancelled: std::sync::Arc::new(AtomicBool::new(false)),
            shutdown: None,
        }
    }

    pub fn from_shutdown(shutdown: &crate::lifecycle::CancellationToken) -> Self {
        Self {
            cancelled: std::sync::Arc::new(AtomicBool::new(false)),
            shutdown: Some(shutdown.clone()),
        }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
            || self
                .shutdown
                .as_ref()
                .is_some_and(super::lifecycle::CancellationToken::is_cancelled)
    }

    pub fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            return Err(ProviderCancelled.into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum StreamEvent {
    Start,
    Raw(Value),
    Text(String),
    /// A system/informational notice for the user, not provider text.
    /// Legacy `createSystemMessage(content, level)` (`src/utils/messages.ts:4340-4357`,
    /// `SystemInformationalMessage{c type:'system', subtype:'informational'}`)
    /// carried on the stream alongside deltas. The fallback notice below is
    /// the first producer; the payload is legacy's `content` alone because
    /// the timestamp/uuid are minted at the consuming edge (legacy mints them
    /// in `createSystemMessage` itself).
    SystemInformational {
        content: String,
        /// Legacy `SystemMessageLevel` (`src/types/message.ts:45`): `'info' |
        /// 'warning' | 'error'`. The fallback notice is `'warning'`
        /// (`query.ts:945-948`) — visible without verbose mode.
        level: String,
    },
    Usage(Value),
    StopReason(String),
    Complete,
    Error(String),
}

/// Retry classification for one provider failure. Mirrors legacy
/// `shouldRetry`/`categorizeRetryableAPIError`: authentication failures are
/// reported separately from generic non-retryable client errors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorClass {
    Retryable,
    NonRetryable,
    AuthFailure,
}

/// The typed classification every provider failure converges on. Retry
/// decisions read THIS value rather than matching message strings; the
/// message is inspected once, here, to disambiguate the 400/SSE families.
///
/// The shape mirrors the groups the live loop and `retry.rs` care about:
///
/// * [`Self::Retryable`] — a transient failure that the ordinary budget may
///   retry. The inner [`RetryableErrorKind`] keeps the stateful 529/429 and
///   transport branches distinguishable without a second classification.
/// * [`Self::Permission`] — 401/403. Re-authentication (`/login`, a credential
///   refresh) is the recovery, not blind retries. The inner
///   [`PermissionErrorKind`] carries the revoked-token distinction, so the
///   retry engines never inspect the provider's message text.
/// * [`Self::Quota`] — billing/credit exhaustion.
/// * [`Self::Protocol`] — a deterministic request/protocol rejection. The
///   inner [`ProtocolErrorKind`] names the actionable ones.
/// * [`Self::Cancelled`] — the caller aborted the request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProviderErrorKind {
    Retryable(RetryableErrorKind),
    Permission(PermissionErrorKind),
    Quota,
    Protocol(ProtocolErrorKind),
    Cancelled,
}

/// The two permission outcomes the retry engines distinguish.
///
/// Classic `isOAuthTokenRevokedError` (`withRetry.ts:623-629`) treats a 403
/// whose body says the OAuth token was revoked as refresh-and-retry, while
/// every other 401/403 is terminal except for the 401 API-key refresh. The
/// classification happens once, in [`classify_status_kind`]; the flag travels
/// on the kind so `retry.rs` no longer matches message text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PermissionErrorKind {
    /// A 403 whose body carries `OAuth token has been revoked`: refresh the
    /// credential and re-issue the request.
    Revoked,
    /// Any other 401/403: re-authenticate, but do not blind-retry.
    Denied,
}

/// The transient classes. `Overloaded` is the 529/text-overload family the
/// live loop counts; `RateLimited` is 429; `Transport` covers connection and
/// timeout failures; `Server` is 5xx (and 409).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RetryableErrorKind {
    Transport,
    Overloaded,
    RateLimited,
    Server,
}

/// The deterministic protocol rejections worth naming. `Other` is the catch-all
/// 4xx/serialization failure; `MalformedSse` is a broken provider stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProtocolErrorKind {
    PromptTooLong,
    ContextOverflow,
    InvalidModel,
    MalformedSse,
    Other,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl ProviderErrorKind {
    /// Only [`Self::Retryable`] failures may be re-sent by the ordinary retry
    /// budget. The stateful branches (529 counting, overflow downgrade,
    /// credential refresh) decide separately when they run.
    pub fn retryable(self) -> bool {
        matches!(self, Self::Retryable(_))
    }

    /// Whether the recovery is a new credential rather than another request.
    pub fn needs_reauth(self) -> bool {
        matches!(self, Self::Permission(_))
    }

    /// The 529 family (`Overloaded`) with both legacy spellings already
    /// resolved by [`classify_status_kind`].
    pub fn is_overload(self) -> bool {
        matches!(self, Self::Retryable(RetryableErrorKind::Overloaded))
    }

    /// 429/529: the capacity classes the persistent-retry and fast-mode
    /// branches distinguish.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn is_capacity(self) -> bool {
        matches!(
            self,
            Self::Retryable(RetryableErrorKind::RateLimited | RetryableErrorKind::Overloaded)
        )
    }

    /// The coarse legacy [`ErrorClass`] this kind belongs to, so existing
    /// callers of [`classify_status`] keep their exact three-way verdict.
    pub fn class(self) -> ErrorClass {
        match self {
            Self::Retryable(_) => ErrorClass::Retryable,
            Self::Permission(_) => ErrorClass::AuthFailure,
            Self::Quota | Self::Protocol(_) | Self::Cancelled => ErrorClass::NonRetryable,
        }
    }

    /// A short, user-facing hint. This is the single place a Kind gains prose,
    /// so a surface that only has the Kind (an error banner, a retry toast)
    /// never has to re-derive it from status or provider text.
    pub fn user_message(self) -> &'static str {
        match self {
            Self::Retryable(RetryableErrorKind::Transport) => {
                "Connection problem. Check your internet connection and retry."
            }
            Self::Retryable(RetryableErrorKind::Overloaded) => {
                "The service is overloaded. Please retry."
            }
            Self::Retryable(RetryableErrorKind::RateLimited) => {
                "Rate limited. Please wait and retry."
            }
            Self::Retryable(RetryableErrorKind::Server) => {
                "The provider returned a server error. Please retry."
            }
            Self::Permission(_) => "Authentication failed. Please run /login.",
            Self::Quota => crate::retry::CREDIT_BALANCE_TOO_LOW_ERROR_MESSAGE,
            Self::Protocol(ProtocolErrorKind::PromptTooLong) => PROMPT_TOO_LONG_ERROR_MESSAGE,
            Self::Protocol(ProtocolErrorKind::ContextOverflow) => {
                "The request exceeds the model's context window."
            }
            Self::Protocol(ProtocolErrorKind::InvalidModel) => {
                "The selected model is invalid or unavailable."
            }
            Self::Protocol(ProtocolErrorKind::MalformedSse) => "The provider stream was malformed.",
            Self::Protocol(ProtocolErrorKind::Other) => "The provider rejected the request.",
            Self::Cancelled => "Request cancelled.",
        }
    }
}

/// The one message-inspecting classification point for a status + provider
/// message. Every other retry/display decision reads the returned kind.
///
/// Arm order follows legacy: the prompt-too-long sentence wins over the status
/// (`errors.ts:563` is above the auth/generic arms), the API's quoted
/// `overloaded_error` text is the second 529 spelling (`withRetry.ts:610-621`),
/// and the `max_tokens` overflow sentence is the retryable 400
/// (`withRetry.ts:550-595`).
pub fn classify_status_kind(status: u16, message: &str) -> ProviderErrorKind {
    if is_prompt_too_long_text(message) {
        return ProviderErrorKind::Protocol(ProtocolErrorKind::PromptTooLong);
    }
    if message.contains("\"type\":\"overloaded_error\"") {
        return ProviderErrorKind::Retryable(RetryableErrorKind::Overloaded);
    }
    if matches!(status, 400 | 413 | 422)
        && !message.is_empty()
        && let Some(overflow) = crate::retry::parse_max_tokens_context_overflow_error(
            &crate::retry::ApiFailure::api(status, message),
        )
    {
        return ProviderErrorKind::Protocol(
            if overflow.context_limit > 0 && overflow.input_tokens >= overflow.context_limit {
                ProtocolErrorKind::PromptTooLong
            } else {
                ProtocolErrorKind::ContextOverflow
            },
        );
    }
    let lower = message.to_ascii_lowercase();
    if lower.contains("credit balance is too low") {
        return ProviderErrorKind::Quota;
    }
    match status {
        // Legacy's revoked arm is 403-only (`withRetry.ts:623-629`); a 401
        // carrying the same body is a generic auth failure.
        403 if message.contains("OAuth token has been revoked") => {
            ProviderErrorKind::Permission(PermissionErrorKind::Revoked)
        }
        401 | 403 => ProviderErrorKind::Permission(PermissionErrorKind::Denied),
        402 => ProviderErrorKind::Quota,
        429 => ProviderErrorKind::Retryable(RetryableErrorKind::RateLimited),
        529 => ProviderErrorKind::Retryable(RetryableErrorKind::Overloaded),
        408 => ProviderErrorKind::Retryable(RetryableErrorKind::Transport),
        409 => ProviderErrorKind::Retryable(RetryableErrorKind::Server),
        status if status >= 500 => ProviderErrorKind::Retryable(RetryableErrorKind::Server),
        400 if lower.contains("invalid model") || lower.contains("model not found") => {
            ProviderErrorKind::Protocol(ProtocolErrorKind::InvalidModel)
        }
        _ => ProviderErrorKind::Protocol(ProtocolErrorKind::Other),
    }
}

/// [`classify_status_kind`] for a failure that may not have an HTTP status
/// (a transport error or an aborted request). `retry.rs::ApiFailure::kind`
/// delegates here so both retry engines share one classification.
pub fn classify_failure_kind(
    status: Option<u16>,
    message: &str,
    is_connection_error: bool,
    _is_api_error: bool,
) -> ProviderErrorKind {
    if is_connection_error {
        return ProviderErrorKind::Retryable(RetryableErrorKind::Transport);
    }
    if message == "Request was aborted." || message == "provider request cancelled" {
        return ProviderErrorKind::Cancelled;
    }
    // The SDK sometimes loses the 529 status during streaming. Legacy matches
    // the quoted spelling on the message alone (`withRetry.ts:610-621`), so
    // this is deliberately independent of `is_api_error`; the unquoted
    // `overloaded_error` that `plain()` carries is still not an overload.
    if message.contains("\"type\":\"overloaded_error\"") {
        return ProviderErrorKind::Retryable(RetryableErrorKind::Overloaded);
    }
    classify_status_kind(status.unwrap_or(0), message)
}

/// Legacy status split. 401/403 are authentication failures, 408/409/429 and
/// every 5xx (including 529) are retryable, everything else is not. This is
/// now a projection of [`classify_status_kind`], so there is one status table.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn classify_status(status: u16) -> ErrorClass {
    classify_status_kind(status, "").class()
}

/// Legacy `FallbackTriggeredError` (`src/services/api/withRetry.ts:160-168`):
/// the counted third consecutive 529 with a `--fallback-model` in play. Legacy
/// throws this so its caller (`src/query.ts:894-950`) can switch the model and
/// re-issue the turn exactly once — the retry loop itself never sends the
/// fallback request. The Rust transport carries it ON a [`ProviderError`] (see
/// [`ProviderError::f_model_fallback`] and [`ProviderError::model_fallback`]),
/// because the loop's error channel is one type; a caller downcasts to
/// `ProviderError` and reads this, which is legacy's `instanceof` check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelFallbackSwitch {
    pub original_model: String,
    pub fallback_model: String,
}

impl std::fmt::Display for ModelFallbackSwitch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Legacy's exact `super(...)` text (`withRetry.ts:166`).
        write!(
            formatter,
            "Model fallback triggered: {} -> {}",
            self.original_model, self.fallback_model
        )
    }
}

/// Legacy `renderModelName` (`src/utils/model/model.ts:468-490`): the public
/// display name for a model id. The first-party arm is
/// [`crate::attribution::public_model_display_name`] (the same table the
/// attribution rail uses: `claude-opus-4-6` → `Opus 4.6`, context suffix
/// ` (1M context)`, `claude-sonnet-4-5-20250929` → `Sonnet 4.5`, …). Legacy's
/// `USER_TYPE === 'ant'` codename-masking arm is unreachable for a public
/// deployment and is NOT ported; on a public run legacy falls through to
/// `return model` for any id with no public display name, which is exactly
/// what this does.
pub fn render_model_name(model: &str) -> String {
    crate::attribution::public_model_display_name(model, false).unwrap_or_else(|| model.to_owned())
}

/// Legacy `renderModelName` applied to both arms of the fallback notice
/// `query.ts:946` (`createSystemMessage(..., 'warning')`): `Switched to
/// <fallback> due to high demand for <original>`, with display names, not
/// raw ids. A caller that already performed the swap builds the notice from
/// the switch itself, so the message can never name the previous model.
pub fn render_model_fallback_notice(switch: &ModelFallbackSwitch) -> String {
    format!(
        "Switched to {} due to high demand for {}",
        render_model_name(&switch.fallback_model),
        render_model_name(&switch.original_model)
    )
}

/// One classified provider failure. The provider's own error type, message and
/// request id are preserved so callers can log or correlate them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderError {
    /// Legacy's `error` field on `createAssistantAPIErrorMessage`.
    pub error_kind: Option<String>,
    pub status: u16,
    pub provider_type: String,
    pub message: String,
    pub request_id: Option<String>,
    /// Legacy coarse class, kept because existing constructors (including
    /// `compact.rs`'s test literals) name it. [`Self::kind`] is authoritative
    /// for every retry and display decision; this field is a projection made
    /// through [`ProviderErrorKind::class`] at the construction sites in this
    /// module.
    pub class: ErrorClass,
    /// A model switch the retry loop is asking the caller to perform, or `None`
    /// for an ordinary failure. Legacy carries this as a distinct
    /// `FallbackTriggeredError` class thrown out of the generator; Rust's retry
    /// loop has a single error channel, so the switch rides on the classified
    /// error as an extra field a caller reads with [`Self::model_fallback`].
    /// Every other failure has it `None`, which keeps the existing
    /// `ProviderError` equality/`Display` behaviour intact.
    pub fallback: Option<ModelFallbackSwitch>,
}

pub use crate::api_errors::{ContextOverflow, parse_max_tokens_context_overflow};

/// Gateways report this diagnostic either as an HTTP 502 or inside a stream
/// whose HTTP headers have already been sent. Both identify the rejected cap.
fn exhausted_reasoning_limit(message: &str) -> Option<u32> {
    let message = message.to_ascii_lowercase();
    if !message.contains("whole output spent on reasoning") || !message.contains("raise max_tokens")
    {
        return None;
    }
    let (_, detail) = message.split_once("the request's limit was ")?;
    let (tokens, _) = detail.split_once(" tokens")?;
    tokens.parse::<u32>().ok().filter(|limit| *limit > 0)
}

/// One non-success response, read once: the classified error plus every
/// recovery the retry loop can drive from its body.
/// The generated effort field read from the final, merged request. Retrying
/// uses this value rather than reconstructing it from the pre-merge body.
struct AttemptedEffort {
    model: String,
    level: String,
}

struct ApiErrorDetails {
    error: ProviderError,
    overflow: Option<ContextOverflow>,
    effort_rejection: Option<chat_effort::EffortRejection>,
    /// The provider rejected the requested output allowance as too large.
    output_rejection: Option<crate::retry::OutputCapRejection>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl ProviderError {
    /// The typed verdict every retry/display decision reads. The legacy
    /// `class` field is kept for layout compatibility with existing
    /// constructors, but it is no longer the decision source.
    pub fn kind(&self) -> ProviderErrorKind {
        classify_status_kind(self.status, &self.message)
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn retryable(&self) -> bool {
        self.kind().retryable()
    }

    pub fn is_auth_failure(&self) -> bool {
        self.kind().needs_reauth()
    }

    /// The recovery is acquiring a fresh credential (legacy
    /// `handleOAuth401Error`), not re-sending the same request.
    pub fn needs_reauth(&self) -> bool {
        self.kind().needs_reauth()
    }

    /// The short user-facing hint for this failure's [`ProviderErrorKind`].
    /// The richer legacy sentence remains in `Display`.
    pub fn user_message(&self) -> &'static str {
        self.kind().user_message()
    }

    /// The model switch this error asks the caller to perform, or `None`.
    /// This is the Rust form of legacy's `error instanceof FallbackTriggeredError`
    /// (`src/query.ts:894`): a non-`None` answer means the counted third 529
    /// fired with a `--fallback-model`, and the caller must swap the model,
    /// re-issue the turn ONCE and emit the user-visible `Switched to …` message
    /// (`query.ts:945-948`) — never a fourth request from inside the loop.
    pub fn model_fallback(&self) -> Option<&ModelFallbackSwitch> {
        self.fallback.as_ref()
    }

    /// Legacy's prompt-too-long verdict for this failure, or `None`. Carries the
    /// parsed token counts and the derived gap so callers (auto-compaction, the
    /// auto-mode classifier) can act on the overflow instead of retrying a
    /// deterministic 400. See [`classify_prompt_too_long`].
    pub fn prompt_too_long(&self) -> Option<PromptTooLong> {
        classify_prompt_too_long(self)
    }
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // A model-switch signal renders legacy's `FallbackTriggeredError`
        // message (`withRetry.ts:166`), not the 529 copy: legacy throws that
        // class, not a `ProviderError`, precisely so the sentence the caller
        // surfaces is the fallback one. Tested first for that reason.
        if let Some(switch) = &self.fallback {
            return write!(formatter, "{switch}");
        }
        // Legacy user-facing copy: the prompt-too-long sentence
        // ([`legacy_prompt_too_long_message`], tested FIRST for the arm-order
        // reason documented there), `API Error: Request rejected (429) · ...`
        // (`src/services/api/errors.ts:550-558`) — legacy derives `detail` from
        // the SDK message (`innerMessage || stripped`) and falls back to the
        // capacity sentence only when nothing is left, and an empty provider
        // message is the Rust equivalent of that empty detail. The bare
        // `API Error: Repeated 529 Overloaded errors`
        // (`REPEATED_529_ERROR_MESSAGE`, `errors.ts:167`; `withRetry.ts:359-362`
        // throws it as a plain `Error`, so the generic branch at
        // `errors.ts:934-939` prefixes it and nothing is appended), and the
        // 401/403 auth message ([`legacy_auth_failure_message`]).
        // `ProviderError` is rendered by `legacy_api_error_text_from_error`,
        // which owns the session-sensitive assistant message and its prefix.
        let text = match self.status {
            _ if is_prompt_too_long_text(&self.message) => {
                legacy_prompt_too_long_message().to_owned()
            }
            429 => format!(
                "API Error: Request rejected (429) · {}",
                legacy_429_detail(&self.message)
            ),
            529 => "API Error: Repeated 529 Overloaded errors".to_owned(),
            _ if self.kind() == ProviderErrorKind::Quota => {
                crate::retry::CREDIT_BALANCE_TOO_LOW_ERROR_MESSAGE.to_owned()
            }
            // Presentation keeps legacy's status arm; retry/reauth decisions
            // use `is_auth_failure()` (the typed kind) instead.
            _ if matches!(self.status, 401 | 403) => legacy_auth_failure_message(self),
            status => format!(
                "API Error: HTTP {status} ({}) · {}",
                self.provider_type,
                crate::retry::format_api_error(&crate::retry::ApiFailure::api(
                    status,
                    self.message.as_str(),
                ))
            ),
        };
        write!(formatter, "{text}")?;
        if let Some(request_id) = &self.request_id {
            write!(formatter, " (request_id: {request_id})")?;
        }
        Ok(())
    }
}

impl std::error::Error for ProviderError {}

/// The copy legacy shows when the provider reports a prompt-too-long rejection:
/// the constant [`PROMPT_TOO_LONG_ERROR_MESSAGE`] verbatim, with no `API Error:`
/// prefix and no token counts (`src/services/api/errors.ts:563-575`).
///
/// Legacy keeps the content generic on purpose — the comment at `:567-568` says
/// "UI matches on exact string" — and routes the raw provider text into
/// `errorDetails` for compaction, which [`parse_prompt_too_long_token_counts`]
/// reads. The interactive UI then renders
/// `Context limit reached · /compact or /clear to continue` from this exact
/// string (`src/components/messages/AssistantTextMessage.tsx:80-98`), so
/// anything other than the verbatim constant silently loses that hint.
///
/// Tested ahead of every status arm in [`ProviderError`]'s `Display`: in legacy
/// this branch is at `errors.ts:563`, above the 429 arm (`:466`, for a
/// non-subscriber) and the generic 401/403 arm (`:866`), so a 401 or 500 whose
/// text reports prompt-too-long yields this sentence, not an auth message. That
/// ordering held at every status probed (400/401/403/404/408/413/500/503). The
/// one status whose legacy arm order is configuration-dependent is 429: legacy
/// gates its 429 arm on `shouldProcessRateLimits(isClaudeAISubscriber())`, so a
/// Claude.ai subscriber would get the rate-limit copy instead. A transport-level
/// error here has no subscriber signal to reproduce that with; see
/// [`classify_prompt_too_long`] for the status-independent classification.
fn legacy_prompt_too_long_message() -> &'static str {
    PROMPT_TOO_LONG_ERROR_MESSAGE
}

/// The `429` detail legacy derives from the SDK message (`errors.ts:552-556`):
/// strip the leading `429\s+` status prefix, then pull the first inner
/// `"message": "..."` (the SDK `APIError.makeMessage` JSON-stringifies the body
/// when there is no top-level `.message`); fall back to the stripped text, and
/// when nothing is left, to the capacity sentence.
///
/// Rust carries the provider's extracted `error.message` here rather than the
/// SDK-prefixed wire text, so a bare `"429"` message (no following space) is
/// kept verbatim — legacy's `^429\s+` only strips when whitespace follows —
/// while `"429 "` collapses to the fallback. Measured against legacy under bun
/// (`.tmp-r96-429.js`); the JSON-envelope arm matters for a gateway that
/// forwards the raw SDK text as the message.
fn legacy_429_detail(message: &str) -> &str {
    let stripped = message
        .strip_prefix("429")
        .filter(|rest| rest.starts_with(char::is_whitespace))
        .map_or(message, str::trim_start);
    if let Some(inner) = extract_inner_message(stripped)
        && !inner.is_empty()
    {
        return inner;
    }
    if stripped.is_empty() {
        "this may be a temporary capacity issue — check status.anthropic.com"
    } else {
        stripped
    }
}

/// Legacy `stripped.match(/"message"\s*:\s*"([^"]*)"/)?.[1]` (`errors.ts:553`):
/// the first `"message":"..."` capture, with `\s` spelled out the same way
/// [`parse_prompt_too_long_token_counts`] documents it (the crate's `\s` and the
/// JS one diverge on U+0085/U+FEFF). An empty capture is returned as-is so the
/// caller can fall back to the stripped text, matching JS `innerMessage ||
/// stripped` (empty string is falsy).
fn extract_inner_message(text: &str) -> Option<&str> {
    static PATTERN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        const WS: &str = r"[\x09\x0A\x0B\x0C\x0D\x20\xA0\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}]";
        regex::Regex::new(&format!(r#""message"{WS}*:{WS}*"([^"]*)""#)).unwrap_or_else(|e| {
            panic!("inner-message regex pattern is invalid (this is a bug): {e}")
        })
    });
    PATTERN
        .captures(text)
        .and_then(|captures| captures.get(1))
        .map(|m| m.as_str())
}

/// The credential-rejection copy legacy shows for a 401/403, ported from
/// `getAssistantMessageFromError` (`src/services/api/errors.ts:426-944`):
///
/// 1. 403 whose message contains `OAuth token has been revoked` (`:840-849`)
///    → `getTokenRevokedErrorMessage()` (`:201-205`).
/// 2. 401/403 with `OAuth authentication is currently not allowed for this
///    organization` (`:852-863`) → `getOauthOrgNotAllowedErrorMessage()`
///    (`:207-211`).
/// 3. Every other 401/403 (`:866-884`).
///
/// Legacy picks between an interactive and a headless sentence with
/// `getIsNonInteractiveSession()`; this transport-level message carries the
/// **headless** sentences, because it is the surface `-p`/SDK renders —
/// `QueryEngine.ts:1124-1142` copies the API-error text into `result` with
/// `is_error: true` and `src/cli/print.ts:936-941` writes it to stdout (exit
/// 1). The interactive TUI builds its own copy from the same source.
fn legacy_auth_failure_message(error: &ProviderError) -> String {
    if error.kind() == ProviderErrorKind::Permission(PermissionErrorKind::Revoked) {
        return "Your account does not have access to Claude. Please login again or contact your administrator.".to_owned();
    }
    if error
        .message
        .contains("OAuth authentication is currently not allowed for this organization")
    {
        return "Your organization does not have access to Claude. Please login again or contact your administrator."
            .to_owned();
    }
    format!("Failed to authenticate. API Error: {}", error.message)
}

/// Legacy `API_ERROR_MESSAGE_PREFIX` (`src/services/api/errors.ts:55`).
pub const API_ERROR_MESSAGE_PREFIX: &str = "API Error";

/// Legacy `startsWithApiErrorPrefix` (`src/services/api/errors.ts:57-62`).
pub fn starts_with_api_error_prefix(text: &str) -> bool {
    text.starts_with(API_ERROR_MESSAGE_PREFIX)
        || text.starts_with(&format!("Please run /login · {API_ERROR_MESSAGE_PREFIX}"))
}

/// Build the error shape legacy's `formatAPIError` inspects from a provider
/// failure that reached this port as text: a `TurnStatus::Failed` reason, a
/// retry-exhaustion sentence, or a `/btw` side-question reason.
///
/// Legacy usually holds a live `APIError`, but the desktop's JSONL round-trip
/// can leave a plain object with no own `.message`; `formatAPIError` then
/// calls `extractNestedErrorMessage` (`src/services/api/errorUtils.ts:249-256`,
/// `:169-198`). A raw provider body is the Rust analogue, so when the text
/// parses as JSON with no top-level message, the nested message is used.
fn api_failure_from_provider_message(message: &str) -> crate::retry::ApiFailure {
    let mut failure = crate::retry::ApiFailure {
        message: message.to_owned(),
        is_api_error: true,
        ..crate::retry::ApiFailure::default()
    };
    let parsed = serde_json::from_str::<Value>(message).ok();
    if let Some(value) = &parsed {
        let top_level = value
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if top_level.is_empty()
            && let Some(nested) = crate::retry::extract_nested_error_message(value)
        {
            failure.message = nested;
        }
    }
    // Legacy `isBedrockAuthError` reads `isAwsCredentialsProviderError(error)`
    // (`src/services/api/withRetry.ts:637`), which tests
    // `err.name === 'CredentialsProviderError'` (`src/utils/aws.ts:21`). The
    // failure reaches this port as text, so the typed name survives in one of
    // two shapes: a JSON envelope's top-level `name` field (the SDK error
    // serialized), or Node's `String(err)` = `Name: message` prefix. Recover the
    // name from whichever shape is present and classify it with the auth twin
    // so the retry loop's `handle_cloud_auth_error` can clear the expired-
    // credentials cache (`rust/retry.rs:1375`) instead of only the generic-403
    // arm firing.
    let error_name = parsed
        .as_ref()
        .and_then(|value| value.get("name"))
        .and_then(Value::as_str)
        .map_or_else(
            || {
                message
                    .split(':')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_owned()
            },
            str::to_owned,
        );
    failure.is_aws_credentials_error = crate::auth::is_aws_credentials_provider_error(&error_name);
    failure
}

/// Legacy's content expression combines `API_ERROR_MESSAGE_PREFIX` with
/// `formatAPIError(error)`.
/// (`src/services/api/errors.ts:926-929`, the `APIConnectionError` arm of
/// `getAssistantMessageFromError`). The same prefix also fronts the generic
/// `Error` arm (`:934-939`), so a provider failure that arrives as text keeps
/// the legacy shape rather than the port's previous raw `provider turn failed:`
/// wrapper.
pub fn legacy_api_error_text(message: &str) -> String {
    format!(
        "{}: {}",
        API_ERROR_MESSAGE_PREFIX,
        crate::retry::format_api_error(&api_failure_from_provider_message(message))
    )
}

/// `(API error: ${formatAPIError(apiErr.error)})`
/// (`src/utils/sideQuestion.ts:148-152`). The parenthetical is the prefix;
/// legacy does not add `API_ERROR_MESSAGE_PREFIX` a second time.
pub fn legacy_side_question_error_text(message: &str) -> String {
    crate::retry::format_api_error(&api_failure_from_provider_message(message))
}

pub use crate::api_errors::{
    PROMPT_TOO_LONG_ERROR_MESSAGE, PromptTooLongTokens, is_prompt_too_long_text,
    parse_prompt_too_long_token_counts,
};

/// Legacy `getPromptTooLongTokenGap` (`src/services/api/errors.ts:105-119`):
/// how many tokens over the limit the rejection reports, or `None` when the
/// text is not parseable or reports no overflow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PromptTooLong {
    /// The two counts legacy `parsePromptTooLongTokenCounts` returns.
    pub counts: PromptTooLongTokens,
    /// The overflow legacy `getPromptTooLongTokenGap` derives from them.
    pub token_gap: Option<u64>,
}

/// Classify one provider failure the way legacy does before it reaches the
/// user. Legacy keeps these two facts separate and both are load-bearing:
/// `classifyAPIError` (`errors.ts:1021-1028`) yields the analytics label
/// `"prompt_too_long"`, while `getAssistantMessageFromError`
/// (`errors.ts:563-575`) yields the generic content
/// [`PROMPT_TOO_LONG_ERROR_MESSAGE`], `error: 'invalid_request'`, and stashes
/// the raw text in `errorDetails` for reactive compaction to parse.
///
/// The status is deliberately not consulted: legacy matches on the message text
/// alone, so a prompt-too-long arriving as 400 (first-party), 413 (Vertex) or
/// even 401/403/429/5xx still classifies here — measured in the probe, the
/// prompt-too-long arm at `errors.ts:563` precedes the generic 401/403 arm at
/// `errors.ts:866`, so a 401 carrying this text yields `"Prompt is too long"`,
/// not an auth message. `retryable()` keeps its own status verdict, which is how
/// legacy's retry loop stays non-retrying for a 400 (`withRetry.ts:786`).
pub fn classify_prompt_too_long(error: &ProviderError) -> Option<PromptTooLong> {
    let counts = if is_prompt_too_long_text(&error.message) {
        parse_prompt_too_long_token_counts(&error.message)
    } else {
        let overflow = parse_max_tokens_context_overflow(error.status, &error.message)?;
        if overflow.input_tokens < overflow.context_limit || overflow.context_limit <= 0 {
            return None;
        }
        PromptTooLongTokens {
            actual_tokens: u64::try_from(overflow.input_tokens).ok(),
            limit_tokens: u64::try_from(overflow.context_limit).ok(),
        }
    };
    Some(PromptTooLong {
        token_gap: prompt_too_long_token_gap(&counts),
        counts,
    })
}

/// Legacy `getPromptTooLongTokenGap` (`src/services/api/errors.ts:105-119`):
/// both counts are required and the gap must be positive, otherwise `None`.
/// Reactive compaction uses it to jump several API rounds in one retry instead
/// of peeling one at a time (`src/services/compact/compact.ts:260-272`).
pub fn prompt_too_long_token_gap(counts: &PromptTooLongTokens) -> Option<u64> {
    let actual = counts.actual_tokens?;
    let limit = counts.limit_tokens?;
    actual.checked_sub(limit).filter(|gap| *gap > 0)
}

// ===========================================================================
// apiMicrocompact.ts — the `context_management` request-body wiring
// (`getAPIContextManagement`, called from `claude.ts:1639`; body gate at
// `claude.ts:1724-1728`). Round 13 parked `compact::api_context_management`
// with zero callers; this is its call site.
// ===========================================================================

/// Wall-clock milliseconds since the UNIX epoch, matching the units of
/// `Date.now()` that legacy stamps (`logging.ts:456/578`).
fn now_unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

/// Legacy bootstrap state (`src/bootstrap/state.ts:761-765`): the timestamp of
/// the last successful API completion, stamped in `logAPISuccess`
/// (`logging.ts:578`) and read when deciding the `clearAllThinking` latch.
/// Process-global like legacy's.
static LAST_API_COMPLETION_MS: AtomicU64 = AtomicU64::new(0);

/// Legacy `getThinkingClearLatched()/setThinkingClearLatched()`
/// (`claude.ts:1452-1462`): once >1h idle forces the clear, every later
/// request keeps `clear_all_thinking` on (the latch is sticky, like legacy).
static THINKING_CLEAR_LATCHED: AtomicBool = AtomicBool::new(false);

/// Legacy `claude.ts:1452-1462`, verbatim: the latch only advances from
/// AGENTIC queries ("a classifier call doesn't flip the main thread's
/// `context_management` mid-turn"). Once set, it sticks.
fn thinking_clear_latched(is_agentic_query: bool) -> bool {
    let mut latched = THINKING_CLEAR_LATCHED.load(Ordering::Acquire);
    if !latched && is_agentic_query {
        let last = LAST_API_COMPLETION_MS.load(Ordering::Acquire);
        let now = now_unix_millis();
        // `lastCompletion !== null` in legacy; 0 is the never-stamped sentinel,
        // which legacy's `null` also skips.
        if last > 0 && now.saturating_sub(last) > CACHE_TTL_1HOUR_MS {
            THINKING_CLEAR_LATCHED.store(true, Ordering::Release);
            latched = true;
        }
    }
    latched
}

/// Legacy `hasThinking` (`claude.ts:1602-1604`):
/// `thinkingConfig.type !== 'disabled' &&
/// !isEnvTruthy(process.env.CLAUDE_CODE_DISABLE_THINKING)` — evaluated from
/// the request options, NOT from the thinking body parameter (which is also
/// gated by model support at `:1610`; the context-management strategy is not).
/// The config resolution mirrors `main.tsx:2462-2494`: an explicit
/// `disabled` mode wins; otherwise an explicit mode or a positive
/// `MAX_THINKING_TOKENS` enables thinking, a zero disables it, and the
/// default is enabled (`shouldEnableThinkingByDefault`, `thinking.ts:146-162`,
/// whose `settings.alwaysThinkingEnabled === false` arm has no settings seam
/// in this transport — a recorded divergence: a settings-level disable only
/// reaches legacy, env/CLI paths reach both).
fn has_thinking_for_context_management(
    thinking_mode: Option<&str>,
    reasoning_effort: Option<&str>,
    disable_thinking_env: Option<&str>,
    max_thinking_env: Option<&str>,
) -> bool {
    // JS truthiness for `process.env.CLAUDE_CODE_DISABLE_THINKING`: the env
    // is only consulted through isEnvTruthy, so "0"/"false" do NOT disable.
    let env_truthy = |raw: Option<&str>| {
        raw.is_some_and(|value| matches!(value.to_lowercase().trim(), "1" | "true" | "yes" | "on"))
    };
    if env_truthy(disable_thinking_env) || reasoning_effort == Some("none") {
        return false;
    }
    match thinking_mode {
        Some("disabled") => false,
        Some("adaptive" | "enabled") => true,
        None => max_thinking_env
            .filter(|value| !value.is_empty())
            .is_none_or(|raw| {
                crate::compact::js_parse_int_radix10(raw).is_some_and(|tokens| tokens > 0)
            }),
        Some(other) => {
            // Unsupported modes fail closed at body construction
            // (providers::thinking_intent); be conservative here.
            let _ = other;
            true
        }
    }
}

/// The `context_management` request-body field for one Anthropic-family
/// request, following the three-condition gate at `claude.ts:1724-1728`:
/// the strategy list is non-empty (from `compact::api_context_management`),
/// `useBetas` (the computed beta list is non-empty), and the list contains
/// `CONTEXT_MANAGEMENT_BETA_HEADER`. The beta list passed in must be the
/// SAME list the `anthropic-beta` header carries, so the body can never
/// advertise a strategy the header did not opt into.
///
/// The redact-thinking input is the presence of `REDACT_THINKING_BETA_HEADER`
/// in that list (`claude.ts:1641`). Rust's own `model_betas` never computes
/// that header (the interactive-only arm is documented un-ported at
/// [`model_betas`]), so in practice this is true only when the operator
/// injected it through `ANTHROPIC_BETAS` — which legacy also reads into the
/// same list, so the equivalence holds.
fn request_context_management(
    betas: &[String],
    has_thinking: bool,
    _thinking_mode: Option<&str>,
    _redact_from_options: (),
) -> Option<Value> {
    if betas.is_empty()
        || !betas
            .iter()
            .any(|beta| beta == CONTEXT_MANAGEMENT_BETA_HEADER)
    {
        return None;
    }
    crate::compact::api_context_management(
        has_thinking,
        betas.iter().any(|beta| beta == REDACT_THINKING_BETA_HEADER),
        thinking_clear_latched(true),
        std::env::var("USER_TYPE").is_ok_and(|value| value == "ant"),
        env_truthy("USE_API_CLEAR_TOOL_RESULTS"),
        env_truthy("USE_API_CLEAR_TOOL_USES"),
        std::env::var("API_MAX_INPUT_TOKENS").ok().as_deref(),
        std::env::var("API_TARGET_INPUT_TOKENS").ok().as_deref(),
    )
}

/// Retry and backoff policy. Defaults follow the legacy constants; the retry
/// count is overridable with legacy's `CLAUDE_CODE_MAX_RETRIES`, or the
/// Rust-native `CODENESS_MAX_RETRIES` (see [`default_max_retries`]).
#[derive(Clone, Debug)]
pub struct RetryPolicy {
    pub max_retries: usize,
    pub base_delay: Duration,
    pub max_backoff: Duration,
    /// Ceiling for a server-directed wait (`Retry-After`, rate-limit reset).
    pub max_server_wait: Duration,
    pub max_529_retries: usize,
    /// A distinct, explicit fallback opts the active deployment into counted
    /// overloads. Without one, only the legacy [`counted_529_gate`] can stop
    /// retries early. The caller, not the transport, consumes a switch once.
    pub model_fallback: Option<String>,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: default_max_retries(),
            base_delay: Duration::from_millis(BASE_DELAY_MS),
            max_backoff: Duration::from_millis(MAX_BACKOFF_MS),
            max_server_wait: MAX_SERVER_DIRECTED_WAIT,
            max_529_retries: MAX_529_RETRIES,
            model_fallback: None,
        }
    }
}

/// The live clock/sleep/jitter seam for [`crate::retry::plan_retry_step`].
/// `plan_retry_step` only calls `jitter`; the loop performs the actual wait
/// through `cancellable_wait`, so `sleep_ms` deliberately does nothing.
struct LiveRetryClock;

impl crate::retry::RetryClock for LiveRetryClock {
    fn now_ms(&mut self) -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| {
                elapsed.as_millis().min(i64::MAX as u128) as i64
            })
    }

    fn sleep_ms(&mut self, _ms: i64) {}

    fn jitter(&mut self) -> f64 {
        f64::from(getrandom::u32().unwrap_or(0)) / f64::from(u32::MAX)
    }
}

impl RetryPolicy {
    /// Legacy `getRetryDelay` (`src/services/api/withRetry.ts:530-548`):
    /// exponential backoff capped at `max_backoff` plus up to 25% jitter.
    /// `attempt` is the 1-based legacy attempt number (`attempt - 1` is the
    /// exponent), so `delay(1)` is `base_delay` and `delay(2)` doubles it.
    /// Callers holding a 0-based loop index must pass `index + 1`.
    pub fn delay(&self, attempt: usize) -> Duration {
        let shift = u32::try_from(attempt.saturating_sub(1).min(16)).unwrap_or(16);
        let base = self
            .base_delay
            .saturating_mul(1u32 << shift)
            .min(self.max_backoff);
        let fraction = f64::from(getrandom::u32().unwrap_or(0)) / f64::from(u32::MAX);
        base.saturating_add(base.mul_f64(0.25 * fraction))
    }

    /// Delay before retrying an unsuccessful response, or `None` when it must
    /// not be retried. `Retry-After` is a server directive and takes precedence
    /// over exponential backoff; `x-should-retry: false` stops retrying outright
    /// and `x-should-retry: true` retries even a status that is normally fatal.
    ///
    /// ORACLE/DUPLICATE: the live `retry_attempts` loop now calls
    /// `ApiClient::plan_status_retry`, which delegates to
    /// `retry::plan_retry_step`. This method remains as the tested reference for
    /// the legacy header/subscriber nuances and for `count_tokens` (a separate
    /// small loop); its direct tests pin the behaviour both implementations
    /// must agree on.
    ///
    /// Reads legacy's `USER_TYPE === 'ant'` identity from the environment per
    /// call, as legacy does; [`Self::status_delay_for`] is the same decision
    /// with that input pinned, which is the seam the tests use.
    pub fn status_delay(
        &self,
        status: StatusCode,
        headers: &HeaderMap,
        attempt: usize,
    ) -> Option<Duration> {
        if status.is_success() || attempt >= self.max_retries {
            return None;
        }
        let (subscriber, enterprise) = crate::auth::stored_subscriber_flags_from_process();
        self.status_delay_for(
            status,
            headers,
            attempt,
            user_type_is_ant(),
            subscriber && !enterprise,
        )
    }

    /// [`Self::status_delay`] with the ant identity and the subscriber gate
    /// supplied rather than read. `subscriber_not_enterprise` is legacy's
    /// `isClaudeAISubscriber() && !isEnterpriseSubscriber()`: when true, an
    /// `x-should-retry: true` directive is NOT obeyed (for those tiers it
    /// means "in several hours").
    pub fn status_delay_for(
        &self,
        status: StatusCode,
        headers: &HeaderMap,
        attempt: usize,
        ant: bool,
        subscriber_not_enterprise: bool,
    ) -> Option<Duration> {
        if status.is_success() || attempt >= self.max_retries {
            return None;
        }
        let directive = headers
            .get(SHOULD_RETRY_HEADER)
            .and_then(|value| value.to_str().ok());
        if directive_allows_retry(status, directive, ant, subscriber_not_enterprise) == Some(false)
        {
            return None;
        }
        // Legacy's 429 subscriber stop (`withRetry.ts:767-769`): a Claude.ai
        // subscriber (non-enterprise) does not retry a rate-limited turn;
        // this is the only implementation on the request path.
        if status.as_u16() == 429 && subscriber_not_enterprise {
            return None;
        }
        let allowed = directive_allows_retry(status, directive, ant, subscriber_not_enterprise)
            .unwrap_or_else(|| is_retryable_status(status));
        if !allowed {
            return None;
        }
        if let Some(delay) = retry_after(headers) {
            return Some(delay.min(self.max_server_wait));
        }
        if status.as_u16() == 429
            && let Some(delay) = rate_limit_reset(headers)
        {
            return Some(delay.min(self.max_server_wait));
        }
        // `status_delay`'s callers pass the loop's 0-based attempt index;
        // `delay` takes legacy's 1-based attempt number.
        Some(self.delay(attempt + 1))
    }
}

/// Legacy's handling of the non-standard `x-should-retry` header
/// (`src/services/api/withRetry.ts:731-751`), as a decision the caller can fold
/// into its own status test. `Some(true)` retry, `Some(false)` do not, `None`
/// the header said nothing usable and the status test decides.
///
/// `Some("true")` is gated by legacy —
/// `shouldRetryHeader === 'true' && (!isClaudeAISubscriber() ||
/// isEnterpriseSubscriber())` (`:737-742`) — so a Max/Pro subscriber is told NOT
/// to retry even though the gateway says to, because for those tiers the header
/// means "in several hours". `subscriber_not_enterprise` carries exactly that
/// conjunction, computed by the caller from the stored credential record
/// ([`crate::auth::stored_subscriber_flags`]: scope-based subscriber leg,
/// `subscriptionType` enterprise leg). The login and refresh paths now
/// write `subscriptionType` from the profile fetch (`auth::attach_profile_and_roles`),
/// so a Rust-native session carries it. The
/// `isAnthropicAuthEnabled` overlay is approximated by the 3P/external-token
/// legs in that helper; see its doc for the residual.
///
/// Matching is case-insensitive but NOT whitespace-trimmed: legacy compares with
/// `===`, so a padded value is not a directive for it either, and a header
/// carrying `" false"` is treated here exactly as legacy treats it — no opinion.
/// Case-insensitivity is the one place the port is looser than legacy, kept
/// because that is the behaviour this transport already shipped with.
///
/// `Some("false")` carries legacy's one identity test that IS computable: ants
/// may ignore a `false` for a 5xx status only, and respect it for everything
/// else (`:744-751`). `USER_TYPE` is already read this way elsewhere in this
/// file (`context_management_config`, `api_endpoint`), so `ant` is the flag and
/// the status is the one the response actually carried.
fn directive_allows_retry(
    status: StatusCode,
    directive: Option<&str>,
    ant: bool,
    subscriber_not_enterprise: bool,
) -> Option<bool> {
    match directive.map(str::to_ascii_lowercase) {
        Some(value) if value == "true" => Some(!subscriber_not_enterprise),
        Some(value) if value == "false" => {
            if ant && status.as_u16() >= 500 {
                None
            } else {
                Some(false)
            }
        }
        _ => None,
    }
}

/// Legacy `process.env.USER_TYPE === 'ant'`, read live as legacy reads it.
fn user_type_is_ant() -> bool {
    ant_identity_from(std::env::var("USER_TYPE").ok().as_deref())
}

/// [`user_type_is_ant`] with the environment value supplied, so the rule is
/// assertable without mutating process state — the same seam
/// [`max_retries_from`] exists for. The rule is STRICT equality, not
/// [`env_truthy`]: legacy writes `process.env.USER_TYPE === 'ant'`
/// (`src/services/api/withRetry.ts:748`, and ~290 other sites), so `ANT`, `ant `
/// and `1` are all NOT an ant session.
fn ant_identity_from(user_type: Option<&str>) -> bool {
    user_type == Some("ant")
}

/// Legacy `shouldRetry` status test: 408, 409, 429 and every server error.
/// Projected through [`ProviderErrorKind`] so there is one status table.
pub fn is_retryable_status(status: StatusCode) -> bool {
    classify_status_kind(status.as_u16(), "").retryable()
}

/// Legacy `FOREGROUND_529_RETRY_SOURCES` / `shouldRetry529`
/// (`src/services/api/withRetry.ts:62-88`) now live in `retry.rs`; the live
/// loop and the reference loop share ONE implementation instead of two
/// drifting copies. `retry::should_retry_529` is the feature-gate-free default
/// (legacy's `BASH_CLASSIFIER` is measured FALSE in this tree).
pub use crate::retry::should_retry_529;

/// Legacy's default `querySource` for the interactive REPL,
/// `getQuerySourceForREPL()` (`src/utils/promptCategory.ts:36-42`): the default
/// output style yields the bare `repl_main_thread`; every other style yields a
/// `repl_main_thread:outputStyle:*` variant that differs ONLY in the analytics
/// category (`src/utils/log.ts:336-337`, `src/services/compact/microCompact.ts:244-250`
/// all treat the two by prefix). The Rust transport has no output-style
/// category, so the bare string is the whole vocabulary, and it is the value
/// both source-driven gates were written against: it prefix-matches the 1h
/// cache allowlist patterns (`{ allowlist: ["repl_main_thread*", ...] }`,
/// `src/services/api/claude.ts:390-394`, consumed by `should1hCacheTTL`
/// `:399-437`) and it is on [`FOREGROUND_529_RETRY_SOURCES`]
/// (`src/services/api/withRetry.ts:63-66`).
///
/// It is the DEFAULT [`ApiClient::new_for_provider`] installs, because that
/// constructor is how the REPL, the `/model` rebuild, the login rebuild and the
/// subagent factory all build their client. A caller whose legacy counterpart
/// tags something else (`session_memory`, `side_question`, `agent:*`, …)
/// overrides it with [`ApiClient::with_query_source`].
pub const QUERY_SOURCE_REPL_MAIN_THREAD: &str = "repl_main_thread";

// `should_retry_529` and `FOREGROUND_529_RETRY_SOURCES` are re-exported above
// from `retry.rs`; see that module for the edge-case docs (exact membership,
// the built-in-agent tag, and the `bash_classifier` feature gate).

/// Legacy `isNonCustomOpusModel` (`src/utils/model/model.ts:57-64`): the model
/// equals the first-party Opus string for one of the four Opus generations
/// legacy carries (`getModelStrings()` → the `firstParty` column of
/// `src/utils/model/configs.ts:56-79`: `claude-opus-4-20250514`,
/// `claude-opus-4-1-20250805`, `claude-opus-4-5-20251101`, `claude-opus-4-6`).
///
/// Only the first-party spellings are matched: bedrock/vertex/foundry IDs and
/// `applyModelOverrides` are not ported (see
/// [`crate::attribution::public_model_display_name`]'s note), so on those
/// providers legacy would resolve a different string and a real public Opus
/// would fall through here exactly as legacy's `default:` arm does for any
/// unmatched name. The comparison is exact — a context-suffixed or dated
/// variant that is not one of the four canonical strings does NOT match, which
/// is what legacy's `===` does too.
pub fn is_non_custom_opus_model(model: &str) -> bool {
    matches!(
        model,
        "claude-opus-4-20250514"
            | "claude-opus-4-1-20250805"
            | "claude-opus-4-5-20251101"
            | "claude-opus-4-6"
    )
}

/// Legacy's two-condition gate for whether a 529 counts toward
/// `MAX_529_RETRIES` (`src/services/api/withRetry.ts:329-333`):
/// `process.env.FALLBACK_FOR_ALL_PRIMARY_MODELS || (!isClaudeAISubscriber() &&
/// isNonCustomOpusModel(options.model))`.
///
/// `FALLBACK_FOR_ALL_PRIMARY_MODELS` is read with legacy's RAW JS truthiness
/// (any non-empty string enables it, so `=0` still does), exactly as legacy's
/// `process.env` check does (`withRetry.ts:329-333`). The subscriber flag is
/// legacy's `isClaudeAISubscriber()` narrowed to "not a Claude.ai subscriber"
/// and comes from the same stored-credential seam
/// [`RetryPolicy::status_delay`] uses.
pub fn counted_529_gate(model: &str) -> bool {
    fallback_for_all_primary_models()
        || (is_non_custom_opus_model(model) && !claude_ai_subscriber())
}

fn fallback_for_all_primary_models() -> bool {
    std::env::var("FALLBACK_FOR_ALL_PRIMARY_MODELS").is_ok_and(|value| !value.is_empty())
}

/// Legacy `isClaudeAISubscriber()` (`src/utils/auth.ts:1568-1574`) as the
/// "subscriber" leg of [`crate::auth::stored_subscriber_flags_from_process`].
fn claude_ai_subscriber() -> bool {
    crate::auth::stored_subscriber_flags_from_process().0
}

/// Retry-count override. Legacy reads `CLAUDE_CODE_MAX_RETRIES`
/// (`src/services/api/withRetry.ts:789-794`, `getDefaultMaxRetries`), so that is
/// the name honoured here, and it wins over the Rust-native
/// `CODENESS_MAX_RETRIES` when both are set.
///
/// DELIBERATE DIVERGENCE, recorded rather than hidden: legacy feeds the value to
/// `parseInt(v, 10)` with no validation, so a junk value yields `NaN` and a
/// negative one a negative count — and its loop guard is
/// `attempt <= maxRetries + 1` (`:189`), which is then false at `attempt = 1`, so
/// legacy issues ZERO requests and returns nothing. Falling back to the default
/// instead is a behaviour difference on malformed input only; every parseable
/// positive value matches. Matching the zero-request path was rejected because
/// it turns a typo into a silent no-op, but it is a real difference and a
/// black-box test written against legacy would see it.
fn default_max_retries() -> usize {
    max_retries_from(
        std::env::var("CLAUDE_CODE_MAX_RETRIES").ok().as_deref(),
        std::env::var("CODENESS_MAX_RETRIES").ok().as_deref(),
    )
}

/// [`default_max_retries`] with both environment values supplied, so the
/// precedence and fallback rules are assertable without mutating the process
/// environment in a shared test binary.
fn max_retries_from(legacy: Option<&str>, native: Option<&str>) -> usize {
    [legacy, native]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|value| !value.is_empty())
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(DEFAULT_MAX_RETRIES)
}

/// Legacy parses `Retry-After` as whole seconds (`parseInt(retryAfterHeader, 10)`
/// in `getRetryDelay`, `src/services/api/withRetry.ts:530-540`); anything else —
/// including an HTTP date — falls back to the exponential backoff.
///
/// RFC 9110 §10.1.3 defines the header as `Retry-After = HTTP-date / delay-seconds`,
/// and gateways in front of the API (CDNs, ALBs, some proxies) do emit the date
/// form. Legacy's `parseInt` makes that directive invisible: `NaN` sends the
/// caller back to exponential backoff, so a server that said "retry at 12:00:30"
/// is retried repeatedly long before then, amplifying exactly the overload the
/// directive was meant to damp. [`retry_after_delay`] parses both forms; the
/// integer form keeps legacy's exact semantics (whole seconds, junk → backoff).
fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let raw = headers.get(RETRY_AFTER)?.to_str().ok()?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    retry_after_delay(raw, now)
}

/// The delay a `Retry-After` header value directs, relative to `now_unix`
/// (seconds since the epoch), or `None` when the value carries no usable
/// directive and the caller must fall back to exponential backoff.
///
/// Two forms (RFC 9110 §10.1.3):
///
/// * `delay-seconds`: the value is read with legacy's `parseInt(value, 10)`
///   semantics (`src/services/api/withRetry.ts:530-540`, `:803-812`):
///   optional leading whitespace and sign, then the longest leading run of
///   ASCII digits — `"2.9"` is 2, `"7abc"` is 7, `"+3"` is 3. A negative
///   value collapses to zero (legacy feeds `-5000` to `sleep`, i.e. an
///   immediate retry). A value with no leading digits (`"abc7"`, `"5x"` is
///   5 — the run is found; `"x5"` has none) is `NaN` in legacy and falls
///   back to exponential backoff here.
/// * `HTTP-date`: one of the three date forms a sender may emit —
///   IMF-fixdate (`Sun, 06 Nov 1994 08:49:37 GMT`), RFC 850 (`Sunday,
///   06-Nov-94 08:49:37 GMT`) and asctime (`Sun Nov  6 08:49:37 1994`) — read
///   as UTC. A date in the past yields a zero delay ("retry now"), which is
///   the directive honoured literally.
///
/// Both arms are capped at [`MAX_SERVER_DIRECTED_WAIT`]. That ceiling used to
/// exist only in the callers (`.min(max_server_wait)` in `status_delay_for`),
/// which left the parse itself able to produce a `Duration` larger than any
/// clock can represent — and a hostile or broken sender controls the value.
fn retry_after_delay(raw: &str, now_unix: u64) -> Option<Duration> {
    if let Some(delay) = parse_int_prefix_millis(raw) {
        return Some(delay);
    }
    let value = raw.trim();
    let target = parse_http_date(value)?;
    // Capped here as well as in the `delay-seconds` arm, for the same reason:
    // the value is sender-controlled, and a `Duration` no clock can add to an
    // `Instant` is a panic waiting for the first caller that does arithmetic on
    // it (`trigger_fast_mode_cooldown`, `api.rs:4814`). A year-long
    // `Retry-After` means "do not retry soon", which six hours expresses as
    // well as 300 million years does.
    Some(Duration::from_secs(target.saturating_sub(now_unix)).min(MAX_SERVER_DIRECTED_WAIT))
}

/// JS `parseInt(value, 10)` as a delay: optional leading whitespace, an
/// optional sign, then the longest leading run of ASCII digits. Returns
/// `None` when the value has no leading digit run (`NaN` in legacy), which
/// callers treat as "no server directive — use the backoff". A negative
/// value is a valid parse in legacy (`-5000` ms fed to `sleep`) and
/// collapses to zero here — an immediate retry, matching legacy.
///
/// A positive value saturates and is capped at [`MAX_SERVER_DIRECTED_WAIT`].
/// The previous `checked_mul(1000)?` turned an oversized but perfectly
/// parseable directive into `None`, i.e. "no opinion, use exponential
/// backoff", so `Retry-After: 100000000000000000` made this transport retry in
/// ~30 s instead of waiting — exactly the amplification the header exists to
/// damp. Saturation keeps the directive, and the cap keeps the `Duration`
/// representable so no caller can panic adding it to an `Instant`.
fn parse_int_prefix_millis(raw: &str) -> Option<Duration> {
    let trimmed = raw.trim_start();
    let (negative, digits) = match trimmed.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    let end = digits
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(digits.len());
    if end == 0 {
        return None;
    }
    let seconds: i64 = digits[..end].parse().ok()?;
    if negative {
        return Some(Duration::ZERO);
    }
    let millis = seconds.saturating_mul(1000);
    Some(Duration::from_millis(millis.cast_unsigned()).min(MAX_SERVER_DIRECTED_WAIT))
}

/// Parse an HTTP-date (§5.6.7 of RFC 9110) to a unix-second timestamp, in any
/// of the three forms the spec permits a sender to emit. Returns `None` for
/// anything that is not a well-formed date in one of those forms — including a
/// numeric value, which is the `delay-seconds` form and not a date.
///
/// The weekday name is checked against the calendar the way any date parser
/// must, but not against the day of the week: legacy never saw these values at
/// all, so there is no legacy weekday rule to preserve, and senders are
/// identical in practice whichever weekday they print for a date.
fn parse_http_date(value: &str) -> Option<u64> {
    const FORMATS: &[&str] = &[
        "%a, %d %b %Y %H:%M:%S", // IMF-fixdate
        "%A, %d-%b-%y %H:%M:%S", // RFC 850 (obsolete)
        "%a %b %d %H:%M:%S %Y",  // asctime (obsolete)
    ];
    // asctime pads a single-digit day with a second space ("Sun Nov  6");
    // collapsing runs of whitespace lets one format handle it, and is a no-op
    // for the other two forms, which use single spaces throughout.
    let collapsed = value.split_whitespace().collect::<Vec<_>>().join(" ");
    // The GMT token is not a chrono offset, so strip it and read the remainder
    // as a UTC civil time. Dates are always GMT on the wire.
    let body = collapsed
        .strip_suffix(" GMT")
        .or_else(|| collapsed.strip_suffix(" UTC"))
        .unwrap_or(&collapsed);
    for format in FORMATS {
        if let Ok(parsed) = chrono::NaiveDateTime::parse_from_str(body, format) {
            return u64::try_from(parsed.and_utc().timestamp()).ok();
        }
    }
    None
}

/// `anthropic-ratelimit-unified-reset` is the unix-second reset of the window.
/// Legacy `getRetryAfterMs` (`withRetry.ts:803-812`): whole seconds only,
/// so a fractional value truncates through `parseInt`; an empty, junk or
/// non-positive value yields no delay. HTTP-date directives are not a
/// `getRetryAfterMs` result; existing `retry_after()` keeps those separate.
///
/// The result is capped at [`MAX_SERVER_DIRECTED_WAIT`] like every other
/// server-directed wait. This one needed it most: `seconds as u64 * 1000`
/// panicked on overflow in debug builds and wrapped in release, and the
/// unclamped value feeds `trigger_fast_mode_cooldown`, whose
/// `Instant::now() + cooldown` panics for a `Duration` outside `Instant`'s
/// range. A `Retry-After` of 10^17 seconds is a broken or hostile sender, not
/// an instruction to sleep for three billion years.
fn get_retry_after_ms(headers: &HeaderMap) -> Option<Duration> {
    let raw = headers.get(RETRY_AFTER)?.to_str().ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (negative, digits) = match trimmed.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    let end = digits
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(digits.len());
    if end == 0 || negative {
        return None;
    }
    let seconds: i64 = digits[..end].parse().ok()?;
    if seconds <= 0 {
        return None;
    }
    let millis = seconds.cast_unsigned().saturating_mul(1000);
    Some(Duration::from_millis(millis).min(MAX_SERVER_DIRECTED_WAIT))
}

/// `anthropic-ratelimit-unified-reset` is the unix-second reset of the window.
fn rate_limit_reset(headers: &HeaderMap) -> Option<Duration> {
    let reset = headers
        .get(RATE_LIMIT_RESET_HEADER)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    let delay = reset.checked_sub(now)?;
    (delay > 0).then(|| Duration::from_secs(delay))
}

/// Typed caller cancellation. The message is unchanged so every renderer and
/// test that printed `provider request cancelled` keeps its exact text, while
/// retry decisions can now see [`ProviderErrorKind::Cancelled`] without
/// sniffing the string.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProviderCancelled;

impl std::fmt::Display for ProviderCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("provider request cancelled")
    }
}

impl std::error::Error for ProviderCancelled {}

impl ProviderCancelled {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn kind(self) -> ProviderErrorKind {
        ProviderErrorKind::Cancelled
    }
}

/// A typed provider SSE `error` frame. `api.rs` builds these for named error
/// frames; `providers.rs`'s body-shape check still bails with a string, which
/// [`classify_stream_error_text`] handles at the same classification point.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProviderSseError {
    message: String,
    kind: ProviderErrorKind,
}

impl ProviderSseError {
    fn new(message: String, data: &str) -> Self {
        Self {
            message,
            kind: classify_sse_error_data(data),
        }
    }

    fn kind(&self) -> ProviderErrorKind {
        self.kind
    }
}

impl std::fmt::Display for ProviderSseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ProviderSseError {}

fn responses_diagnostic_code(kind: ProviderErrorKind) -> &'static str {
    match kind {
        ProviderErrorKind::Retryable(RetryableErrorKind::Transport) => "transport",
        ProviderErrorKind::Retryable(RetryableErrorKind::Overloaded) => "overloaded",
        ProviderErrorKind::Retryable(RetryableErrorKind::RateLimited) => "rate_limited",
        ProviderErrorKind::Retryable(RetryableErrorKind::Server) => "server",
        ProviderErrorKind::Permission(PermissionErrorKind::Revoked) => "revoked",
        ProviderErrorKind::Permission(PermissionErrorKind::Denied) => "permission_denied",
        ProviderErrorKind::Quota => "quota",
        ProviderErrorKind::Protocol(ProtocolErrorKind::PromptTooLong) => "prompt_too_long",
        ProviderErrorKind::Protocol(ProtocolErrorKind::ContextOverflow) => "context_overflow",
        ProviderErrorKind::Protocol(ProtocolErrorKind::InvalidModel) => "invalid_model",
        ProviderErrorKind::Protocol(ProtocolErrorKind::MalformedSse) => "malformed_sse",
        ProviderErrorKind::Protocol(ProtocolErrorKind::Other) => "protocol_refused",
        ProviderErrorKind::Cancelled => "cancelled",
    }
}

fn responses_diagnostic_message(kind: ProviderErrorKind) -> String {
    format!(
        "{} Responses {}: remote diagnostic withheld to protect opaque reasoning state.",
        kind.user_message(),
        responses_diagnostic_code(kind)
    )
}

fn redact_responses_error(error: anyhow::Error) -> anyhow::Error {
    if let Some(too_large) = find_typed::<ProviderResponseTooLarge>(&error) {
        return (*too_large).into();
    }
    if let Some(arguments) = InvalidProviderToolArguments::find(&error) {
        return (*arguments).into();
    }
    if let Some(local) = find_typed::<responses_reasoning::ResponsesProtocolError>(&error) {
        return (*local).into();
    }
    if error.is::<StreamIterationFailure>() {
        let iteration = error.downcast::<StreamIterationFailure>().unwrap();
        return StreamIterationFailure(redact_responses_error(iteration.0)).into();
    }
    if let Some(provider) = find_typed::<ProviderError>(&error) {
        let kind = provider.kind();
        let mut safe = provider.clone();
        safe.provider_type = format!("codeness.responses.{}", responses_diagnostic_code(kind));
        safe.message = if let Some(prompt) = provider.prompt_too_long() {
            match (prompt.counts.actual_tokens, prompt.counts.limit_tokens) {
                (Some(actual), Some(limit)) => {
                    format!("Prompt is too long: {actual} tokens > {limit} maximum")
                }
                _ => PROMPT_TOO_LONG_ERROR_MESSAGE.into(),
            }
        } else if let Some(overflow) =
            parse_max_tokens_context_overflow(provider.status, &provider.message)
        {
            format!(
                "input length and `max_tokens` exceed context limit: {} + {} > {}",
                overflow.input_tokens, overflow.max_tokens, overflow.context_limit
            )
        } else {
            let classified = match kind {
                ProviderErrorKind::Retryable(RetryableErrorKind::Overloaded) => {
                    "{\"type\":\"overloaded_error\"}"
                }
                ProviderErrorKind::Permission(PermissionErrorKind::Revoked) => {
                    "OAuth token has been revoked"
                }
                ProviderErrorKind::Quota => "credit balance is too low",
                ProviderErrorKind::Protocol(ProtocolErrorKind::InvalidModel) => "invalid model",
                _ => kind.user_message(),
            };
            format!(
                "{classified}. Remote Responses diagnostic withheld to protect opaque reasoning state."
            )
        };
        safe.request_id = None;
        safe.error_kind = safe.error_kind.filter(|code| {
            matches!(
                code.as_str(),
                "invalid_request" | "billing_error" | "authentication_failed"
            )
        });
        return safe.into();
    }
    if let Some(overload) = find_typed::<StreamOverload>(&error) {
        return StreamOverload {
            reason: responses_diagnostic_message(overload.kind),
            before_output: overload.before_output,
            previously_retryable: overload.previously_retryable,
            kind: overload.kind,
        }
        .into();
    }
    if let Some(limit) = find_typed::<StreamReasoningLimit>(&error) {
        return StreamReasoningLimit {
            limit: limit.limit,
            before_output: limit.before_output,
            message: format!("Responses reasoning output allowance {} exhausted; remote diagnostic withheld to protect opaque reasoning state", limit.limit),
        }.into();
    }
    if let Some(retryable) = find_typed::<StreamRetryable>(&error) {
        return StreamRetryable {
            reason: responses_diagnostic_message(retryable.kind),
            kind: retryable.kind,
        }
        .into();
    }
    if find_typed::<ProviderCancelled>(&error).is_some() {
        return ProviderCancelled.into();
    }
    if find_typed::<StreamIdleTimeout>(&error).is_some() {
        return StreamIdleTimeout.into();
    }
    if IncompleteProviderStream::is(&error) {
        return IncompleteProviderStream.into();
    }
    if let Some(transport) = find_typed::<ProviderTransportFailure>(&error) {
        let code = transport
            .code
            .as_deref()
            .filter(|code| {
                crate::retry::SSL_ERROR_CODES.contains(code)
                    || matches!(
                        *code,
                        "ECONNRESET"
                            | "ECONNREFUSED"
                            | "ECONNABORTED"
                            | "ETIMEDOUT"
                            | "EPIPE"
                            | "EHOSTUNREACH"
                            | "ENETUNREACH"
                    )
            })
            .map(str::to_owned);
        return ProviderTransportFailure::new(responses_diagnostic_message(transport.kind()), code)
            .into();
    }
    let kind = stream_error_kind(&error);
    ProviderSseError {
        message: responses_diagnostic_message(kind),
        kind,
    }
    .into()
}

/// The typed error behind one SSE error frame, from the frame's own body.
fn classify_sse_error_data(data: &str) -> ProviderErrorKind {
    let text = data.to_ascii_lowercase();
    if text.contains("overloaded_error") {
        return ProviderErrorKind::Retryable(RetryableErrorKind::Overloaded);
    }
    if text.contains("rate_limit_error") {
        return ProviderErrorKind::Retryable(RetryableErrorKind::RateLimited);
    }
    if text.contains("api_error") {
        return ProviderErrorKind::Retryable(RetryableErrorKind::Server);
    }
    match classify_status_kind(400, data) {
        ProviderErrorKind::Protocol(kind)
            if matches!(
                kind,
                ProtocolErrorKind::PromptTooLong
                    | ProtocolErrorKind::ContextOverflow
                    | ProtocolErrorKind::InvalidModel
            ) =>
        {
            ProviderErrorKind::Protocol(kind)
        }
        _ => ProviderErrorKind::Protocol(ProtocolErrorKind::MalformedSse),
    }
}

/// Find a typed error anywhere in an `anyhow` context chain.
fn find_typed<'a, T>(error: &'a anyhow::Error) -> Option<&'a T>
where
    T: std::error::Error + Send + Sync + 'static,
{
    error
        .downcast_ref::<T>()
        .or_else(|| error.chain().find_map(|cause| cause.downcast_ref::<T>()))
}

/// The one classifier for errors raised while consuming a stream. Typed
/// errors win; only messages from `providers.rs` (which this lane may not edit)
/// need the fallback text pass.
fn stream_error_kind(error: &anyhow::Error) -> ProviderErrorKind {
    if InvalidProviderToolArguments::is(error) {
        return ProviderErrorKind::Protocol(ProtocolErrorKind::Other);
    }
    if let Some(provider) = find_typed::<ProviderError>(error) {
        return provider.kind();
    }
    if find_typed::<ProviderCancelled>(error).is_some() {
        return ProviderErrorKind::Cancelled;
    }
    if find_typed::<ProviderResponseTooLarge>(error).is_some() {
        return ProviderErrorKind::Protocol(ProtocolErrorKind::Other);
    }
    if find_typed::<StreamIdleTimeout>(error).is_some() {
        return ProviderErrorKind::Retryable(RetryableErrorKind::Transport);
    }
    if let Some(failure) = find_typed::<ProviderTransportFailure>(error) {
        return failure.kind();
    }
    if let Some(overload) = find_typed::<StreamOverload>(error) {
        return overload.kind;
    }
    if let Some(retryable) = find_typed::<StreamRetryable>(error) {
        return retryable.kind;
    }
    if let Some(sse) = find_typed::<ProviderSseError>(error) {
        return sse.kind();
    }
    // `StreamIterationFailure` deliberately hides its source; recurse into the
    // wrapped error so an overload keeps its kind after the provenance tag.
    if let Some(iteration) = error.downcast_ref::<StreamIterationFailure>() {
        return stream_error_kind(&iteration.0);
    }
    classify_stream_error_text(&error.to_string())
}

/// Text fallback for errors created outside this module (`providers.rs`
/// bails). Kept in ONE place, and only reached after every typed downcast.
fn classify_stream_error_text(text: &str) -> ProviderErrorKind {
    if text == "Request was aborted." || text == "provider request cancelled" {
        return ProviderErrorKind::Cancelled;
    }
    if text.contains("overloaded_error") {
        return ProviderErrorKind::Retryable(RetryableErrorKind::Overloaded);
    }
    if text.contains("rate_limit_error") {
        return ProviderErrorKind::Retryable(RetryableErrorKind::RateLimited);
    }
    if text.contains("api_error") {
        return ProviderErrorKind::Retryable(RetryableErrorKind::Server);
    }
    if text.contains("provider SSE error")
        || text.contains("invalid provider SSE JSON")
        || text.contains("unsupported provider stream")
    {
        return ProviderErrorKind::Protocol(ProtocolErrorKind::MalformedSse);
    }
    ProviderErrorKind::Protocol(ProtocolErrorKind::Other)
}

/// A provider `error` frame that arrived before any output. Legacy retries these
/// because they signal capacity, not a request defect. Reads the typed kind.
fn is_retryable_stream_error(error: &anyhow::Error) -> bool {
    stream_error_kind(error).retryable()
}

/// Legacy `is529Error` (`withRetry.ts:610-621`) applied to the error a streaming
/// attempt returned, for the `initialConsecutive529Errors` seed at
/// `claude.ts:2697`. Both spellings resolve through [`stream_error_kind`]:
/// a live `ProviderError` carries the status, a mid-stream overload is typed by
/// the SSE frame.
fn stream_error_is_overload(error: &anyhow::Error) -> bool {
    stream_error_kind(error).is_overload()
}

/// Result of one successful HTTP response: a finished value, or a request to
/// retry because the stream failed before producing output.
enum Attempt<T> {
    Done(T),
    Retry(String),
}

#[derive(Debug)]
struct StreamOverload {
    reason: String,
    before_output: bool,
    previously_retryable: bool,
    kind: ProviderErrorKind,
}

impl std::fmt::Display for StreamOverload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for StreamOverload {}

/// A retryable stream failure that is not an overload (an upstream reset, a
/// server `api_error`, a rate limit). The adapters hand this back only while no
/// assistant TEXT has reached the caller, so replaying the request cannot
/// duplicate a visible answer.
#[derive(Debug)]
struct StreamRetryable {
    reason: String,
    kind: ProviderErrorKind,
}

impl std::fmt::Display for StreamRetryable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for StreamRetryable {}

#[derive(Debug)]
struct StreamReasoningLimit {
    limit: u32,
    before_output: bool,
    message: String,
}

impl std::fmt::Display for StreamReasoningLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for StreamReasoningLimit {}

// The request retry loop has already decided whether this failure can be
// recovered. Starting a fresh non-streaming request would reset that decision.
fn skip_stream_fallback(error: &anyhow::Error) -> bool {
    if InvalidProviderToolArguments::is(error) || find_typed::<ProviderCancelled>(error).is_some() {
        return true;
    }
    if error.is::<StreamOverload>()
        || error.is::<StreamReasoningLimit>()
        || error.is::<StreamRetryable>()
        || find_typed::<ProviderResponseTooLarge>(error).is_some()
    {
        return true;
    }
    if find_typed::<ProviderError>(error).is_some_and(|error| error.kind().is_overload()) {
        return true;
    }
    if let Some(iteration) = error.downcast_ref::<StreamIterationFailure>() {
        return skip_stream_fallback(&iteration.0);
    }
    false
}

/// Refreshes a rejected OAuth credential and returns the token to rebuild the
/// request with. Installed on [`ApiClient`] only for credential sources that
/// can be refreshed in place (a stored bearer token); an API key or an env-var
/// token has no refresh path, so the client keeps failing auth errors straight
/// through, which is legacy's behaviour for those sources too.
pub type CredentialRefresher =
    Arc<dyn Fn(&str) -> Result<Option<crate::auth::RefreshedCredential>> + Send + Sync>;

/// The standard refresher [`ApiClient::enable_oauth_refresh`] installs, as a
/// named constructor: a caller that builds sibling clients (the subagent
/// runner's `ClientFactory`) hands every one of them the same `Arc`, so one
/// refresh is observed everywhere instead of each client minting its own
/// closure.
pub fn oauth_refresher_for(config_dir: &std::path::Path) -> CredentialRefresher {
    let config_dir = config_dir.to_path_buf();
    Arc::new(move |failed| crate::auth::refresh_stored_oauth(&config_dir, failed))
}

/// Legacy `API_MAX_MEDIA_PER_REQUEST` (`src/constants/apiLimits.ts:94`): the
/// Anthropic Messages API accepts at most this many media items (images +
/// documents) in one request, nested ones included.
pub const API_MAX_MEDIA_PER_REQUEST: usize = 100;

/// Legacy `isMedia` (`src/services/api/claude.ts:946-951`): the two block types
/// that count against [`API_MAX_MEDIA_PER_REQUEST`].
fn is_media_block(block: &Value) -> bool {
    matches!(
        block.get("type").and_then(Value::as_str),
        Some("image" | "document")
    )
}

/// Legacy `isToolResult` (`src/services/api/claude.ts:952-956`).
fn is_tool_result_block(block: &Value) -> bool {
    block.get("type").and_then(Value::as_str) == Some("tool_result")
}

/// Legacy `stripExcessMediaItems` (`src/services/api/claude.ts:962-1021`),
/// ported onto the serialized message array: when more than `limit` media
/// blocks are present, the OLDEST are dropped so the most recent survive.
///
/// The API rejects a request with more than [`API_MAX_MEDIA_PER_REQUEST`] media
/// items with a confusing 400, so legacy silently trims instead of failing the
/// turn (`:1314-1321`).
///
/// The removal order is legacy's, and it is NOT simply "the first media block
/// in the array": each message is repaired in two passes — every media item
/// nested inside one of ITS `tool_result` blocks first (`:988-1005`), then the
/// message's own top-level media blocks (`:1006-1012`). A message whose content
/// is not an array is skipped; a `tool_result` whose content array is emptied
/// is kept (legacy rewrites the block and drops only the media inside it).
///
/// Returns how many media items were removed.
pub fn strip_excess_media_items(messages: &mut [Value], limit: usize) -> usize {
    let mut counted = 0usize;
    for message in messages.iter() {
        let Some(blocks) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        for block in blocks {
            if is_media_block(block) {
                counted += 1;
            }
            if is_tool_result_block(block)
                && let Some(nested) = block.get("content").and_then(Value::as_array)
            {
                counted += nested.iter().filter(|value| is_media_block(value)).count();
            }
        }
    }
    if counted <= limit {
        return 0;
    }
    let mut to_remove = counted - limit;
    let removed = to_remove;
    for message in messages.iter_mut() {
        if to_remove == 0 {
            break;
        }
        let Some(content) = message.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        // Pass 1 — nested media, in block order (`:988-1005`).
        for block in content.iter_mut() {
            if to_remove == 0 {
                break;
            }
            if !is_tool_result_block(block) {
                continue;
            }
            let Some(nested) = block.get_mut("content").and_then(Value::as_array_mut) else {
                continue;
            };
            let mut kept = Vec::with_capacity(nested.len());
            for value in nested.drain(..) {
                if to_remove > 0 && is_media_block(&value) {
                    to_remove -= 1;
                    continue;
                }
                kept.push(value);
            }
            *nested = kept;
        }
        // Pass 2 — this message's own media blocks (`:1006-1012`).
        let mut kept = Vec::with_capacity(content.len());
        for value in content.drain(..) {
            if to_remove > 0 && is_media_block(&value) {
                to_remove -= 1;
                continue;
            }
            kept.push(value);
        }
        *content = kept;
    }
    removed
}

/// Legacy `getExtraBodyParams` (`src/services/api/claude.ts:292-337`): the
/// operator's `CLAUDE_CODE_EXTRA_BODY` fields plus the `anthropic_beta` merge
/// legacy performs for the beta headers it is handed.
///
/// `betaHeaders` is empty for every provider but Bedrock (`:1556-1563`), so an
/// operator's own `anthropic_beta` reaches the body untouched outside Bedrock.
/// (Bedrock's `betaHeaders` are read back from the body itself at the merge
/// point in [`ApiClient::request`], after the adapter and the split have run.)
///
/// Merge rules, exactly as legacy spells them:
///
/// * the env value must parse to a JSON OBJECT. A malformed value, a scalar, an
///   array or `null` is ignored (`:307-318`) — the request still goes out — and
///   a parse error is never surfaced to the caller;
/// * when the result already carries an `anthropic_beta` ARRAY, the headers are
///   appended only if that array does not already contain them, so it keeps its
///   own order and existing entries (`:323-329`). Duplicates WITHIN
///   `beta_headers` are preserved, because legacy filters only against the
///   existing array;
/// * when `anthropic_beta` is absent or not an array — including a truthy
///   non-array such as a string, which legacy's `Array.isArray` guard rejects —
///   the headers REPLACE it (`:330-333`).
fn parse_extra_body_env() -> serde_json::Map<String, Value> {
    let Ok(raw) = std::env::var("CLAUDE_CODE_EXTRA_BODY") else {
        return serde_json::Map::new();
    };
    if raw.is_empty() {
        return serde_json::Map::new();
    }
    if let Ok(Value::Object(fields)) = serde_json::from_str::<Value>(&raw) {
        // Owned per call, so the merge below cannot poison a cache the
        // way legacy's LRU-cached `safeParseJSON` could (`:303-306`).
        return fields;
    }
    serde_json::Map::new()
}

fn merge_extra_beta_headers(result: &mut serde_json::Map<String, Value>, beta_headers: &[String]) {
    if beta_headers.is_empty() {
        return;
    }
    let existing = result.get("anthropic_beta").and_then(Value::as_array);
    match existing {
        Some(existing) => {
            let mut merged = existing.clone();
            for header in beta_headers {
                if !existing
                    .iter()
                    .any(|value| value.as_str() == Some(header.as_str()))
                {
                    merged.push(Value::String(header.clone()));
                }
            }
            result.insert("anthropic_beta".to_owned(), Value::Array(merged));
        }
        None => {
            result.insert(
                "anthropic_beta".to_owned(),
                Value::Array(
                    beta_headers
                        .iter()
                        .cloned()
                        .map(Value::String)
                        .collect::<Vec<_>>(),
                ),
            );
        }
    }
}

pub fn extra_body_params(beta_headers: &[String]) -> serde_json::Map<String, Value> {
    let mut result = parse_extra_body_env();
    merge_extra_beta_headers(&mut result, beta_headers);
    result
}

/// Legacy's `...extraBodyParams` spread into the request body
/// (`src/services/api/claude.ts:1729`), including the two fields legacy writes
/// AFTER that spread and which therefore win over the operator's copies:
///
/// * `output_config` (`:1565-1594`, `:1730-1732`) is seeded from the operator's
///   object and then has the assembled `effort` / `format` / `task_budget` keys
///   written on top — so the operator supplies the keys this client does not
///   set, while the ones it does set win. The field is emitted only when it is
///   non-empty, which is why an operator `{}` alone adds nothing;
/// * `speed` (`:1733`) is re-emitted whenever this transport wrote it (fast
///   mode); with no fast mode the operator's `speed` survives.
///
/// Every other operator key overrides the built body outright — `model`,
/// `messages`, `system`, `tools`, `tool_choice`, `metadata`, `max_tokens`,
/// `thinking`, `temperature` and `context_management` all precede the spread in
/// legacy's object literal.
///
/// The retry loop's context-overflow `max_tokens` override is the one exception:
/// it is applied AFTER this merge (see [`apply_max_tokens_override`]), because
/// legacy carries it in the retry context and rebuilds every later attempt from
/// it. Letting the operator spread run last would re-send the ceiling the API
/// just rejected.
fn apply_extra_body_params(wire_body: &mut Value, beta_headers: &[String]) {
    merge_extra_body_params(wire_body, &extra_body_params(beta_headers));
}

fn merge_extra_body_params(wire_body: &mut Value, extra: &serde_json::Map<String, Value>) {
    if extra.is_empty() {
        return;
    }
    if !wire_body.is_object() {
        return;
    }
    let built_output_config = wire_body.get("output_config").cloned();
    let built_speed = wire_body.get("speed").cloned();
    let mut merged_output_config = match extra.get("output_config") {
        Some(Value::Object(fields)) => fields.clone(),
        // Legacy spreads `(extraBodyParams.output_config as BetaOutputConfig)
        // ?? {}`; a non-object here is spread as its own keys in JS, which this
        // port does not reproduce. It is ignored, so the built value stands.
        _ => serde_json::Map::new(),
    };
    let Some(body) = wire_body.as_object_mut() else {
        return;
    };
    for (key, value) in extra {
        if key == "output_config" || key == "speed" {
            continue;
        }
        body.insert(key.to_owned(), value.clone());
    }
    match built_output_config {
        Some(Value::Object(fields)) => {
            for (key, value) in fields {
                // An explicitly pinned effort belongs to the operator, not
                // compatibility negotiation. Keep other assembled keys intact.
                if key != "effort" || !merged_output_config.contains_key("effort") {
                    merged_output_config.insert(key, value);
                }
            }
            if !merged_output_config.is_empty() {
                body.insert(
                    "output_config".to_owned(),
                    Value::Object(merged_output_config),
                );
            }
        }
        // A non-object can only come from a hand-built caller body; keep it.
        Some(other) => {
            body.insert("output_config".to_owned(), other);
        }
        None => {
            if !merged_output_config.is_empty() {
                body.insert(
                    "output_config".to_owned(),
                    Value::Object(merged_output_config),
                );
            }
        }
    }
    match built_speed {
        // The transport wrote fast mode, so its value wins over the operator's
        // copy: legacy re-emits `speed` after the spread when it wrote one.
        Some(speed) => {
            body.insert("speed".to_owned(), speed);
        }
        // No fast mode: the operator's `speed` is the only one, and legacy's
        // spread puts it on the wire. Dropping it here silently downgraded an
        // operator-configured fast request to standard.
        None => {
            if let Some(speed) = extra.get("speed") {
                body.insert("speed".to_owned(), speed.clone());
            }
        }
    }
}

/// Write the retry loop's `max_tokens` context-overflow ceiling onto a body
/// that has already been merged with the operator's `CLAUDE_CODE_EXTRA_BODY`.
///
/// The override must be the LAST write: legacy's overflow adjustment mutates
/// the retry context (`withRetry.ts:416`) and every later attempt is rebuilt
/// from it, so an operator `max_tokens` must not win on a retry. Every other
/// spelling of the same output ceiling is removed first, so a body carrying
/// both (for example an operator `max_tokens` next to the adapter's
/// `max_output_tokens`) cannot leave the rejected limit on the wire.
fn apply_max_tokens_override(wire_body: &mut Value, client: &ApiClient, max_tokens: Option<u32>) {
    let Some(max_tokens) = max_tokens else {
        return;
    };
    let Some(body) = wire_body.as_object_mut() else {
        return;
    };
    match client.kind {
        ProviderKind::OpenAiResponses => {
            body.remove("max_tokens");
            body.remove("max_completion_tokens");
            body.insert("max_output_tokens".to_owned(), json!(max_tokens));
        }
        ProviderKind::OpenAiChat if client.chat_effort.is_standard() => {
            body.remove("max_tokens");
            body.remove("max_output_tokens");
            body.insert("max_completion_tokens".to_owned(), json!(max_tokens));
        }
        ProviderKind::OpenAiChat => {
            body.remove("max_output_tokens");
            body.remove("max_completion_tokens");
            body.insert("max_tokens".to_owned(), json!(max_tokens));
        }
        ProviderKind::Gemini => {
            body.remove("max_tokens");
            body.remove("max_output_tokens");
            body.remove("max_completion_tokens");
            let ceiling = json!(providers::gemini_max_tokens(
                &client.model_owned(),
                max_tokens
            ));
            match body.get_mut("generationConfig") {
                Some(Value::Object(generation)) => {
                    generation.insert("maxOutputTokens".to_owned(), ceiling);
                }
                _ => {
                    body.insert(
                        "generationConfig".to_owned(),
                        json!({"maxOutputTokens": ceiling}),
                    );
                }
            }
        }
        _ => {
            body.remove("max_output_tokens");
            body.remove("max_completion_tokens");
            body.insert("max_tokens".to_owned(), json!(max_tokens));
        }
    }
}

/// The live request credential. A refresh swaps it while a caller holds the
/// client as `&self` (legacy rebuilds the SDK client object instead), so the
/// transport reads it through a lock rather than through immutable settings.
#[derive(Clone)]
struct ClientCredential {
    api_key: String,
    bearer_auth: bool,
}

impl std::fmt::Debug for ClientCredential {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ClientCredential")
            .field(
                "api_key",
                &if self.api_key.is_empty() {
                    "<empty>"
                } else {
                    "<redacted>"
                },
            )
            .field("bearer_auth", &self.bearer_auth)
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GatewayModel {
    pub id: String,
    pub label: String,
    pub description: String,
    pub limits: crate::deployment_limits::DeploymentLimits,
}

struct ModelListCache {
    refreshed_at: Instant,
    models: Option<Vec<GatewayModel>>,
}

impl ModelListCache {
    fn is_fresh(&self) -> bool {
        let ttl = if self.models.is_some() { 300 } else { 15 };
        self.refreshed_at.elapsed() < Duration::from_secs(ttl)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QueryKind {
    Auxiliary,
    Agentic,
    StreamFallback,
}

pub struct ApiClient {
    http: AsyncClient,
    settings: Settings,
    workspace_root: Arc<Mutex<Option<std::path::PathBuf>>>,
    /// Live model override behind a lock so `set_model(&self)` can swap it
    /// while the client is shared behind `&ApiClient` (e.g. in `ask_rich`).
    /// `None` until `set_model` is called; every wire read goes through
    /// [`Self::model`] / [`Self::model_owned`], never `settings.model`
    /// directly, so a swap is visible to all handles.
    model_override: Arc<Mutex<Option<String>>>,
    kind: ProviderKind,
    base: Url,
    chat_effort: Arc<chat_effort::GatewaySupport>,
    signer: Option<Arc<dyn RequestSigner>>,
    retry: RetryPolicy,
    /// Effective total deadline for aggregate responses, from [`request_timeout`].
    /// Streaming requests retain the blocking client's per-read wait and the
    /// optional stream idle watchdog instead of a whole-stream deadline.
    /// Held here so aggregate transport and timeout messages cannot disagree.
    timeout: Duration,
    /// Legacy `CLAUDE_ENABLE_STREAM_WATCHDOG` idle timer, resolved at
    /// construction from the environment (see [`StreamIdleWatchdog::from_env`]).
    /// Disabled unless the env var is truthy, so no stream changes behaviour for
    /// an operator who never opted in. Shared so every attempt observes one
    /// config without copying it per request.
    stream_idle: Arc<StreamIdleWatchdog>,
    /// What the watchdog and stall accounting actually did for this client.
    stream_idle_stats: Arc<Mutex<StreamIdleStats>>,
    session_id: Option<String>,
    last_request_id: Mutex<Option<String>>,
    effort_attempts: Mutex<VecDeque<EffortAttempt>>,
    credential: Mutex<ClientCredential>,
    /// Present only when a rejected credential can be refreshed (see
    /// [`CredentialRefresher`]).
    auth_refresh: Option<CredentialRefresher>,
    /// Whether a truncated stream may be re-issued once per call over the blocking
    /// (non-streaming) wire. Set by [`Self::with_nonstreaming_fallback`];
    /// `true` by default, matching legacy
    /// (`src/services/api/claude.ts:2600-2705`).
    nonstreaming_fallback: bool,
    /// Legacy `options.initialConsecutive529Errors` (`withRetry.ts:135-141`,
    /// seeded at `claude.ts:2697` with `is529Error(streamingError) ? 1 : 0`):
    /// the overload a streaming attempt already spent, so the
    /// streaming→non-streaming fallback counts toward the same
    /// `MAX_529_RETRIES` budget. Armed one-shot through
    /// [`Self::with_initial_overloads`].
    initial_overloads: Arc<std::sync::atomic::AtomicUsize>,
    /// Legacy `querySource` (`src/constants/querySource.ts`, threaded to the
    /// retry loop at `src/services/api/claude.ts:910`). Tags WHAT asked for this
    /// request, which is a retry-policy input: a 529 is retried only for a
    /// foreground source ([`should_retry_529`]). `None` is legacy's untagged
    /// path, which retries.
    query_source: Option<String>,
    /// Legacy `options.fastMode` (`withRetry.ts:132`, `claude.ts:1409,1657`).
    /// Carried on the client via [`Self::with_fast_mode`]; the retry loop
    /// tests it per attempt (`wasFastModeActive`) and can switch it off.
    fast_mode_intent: Mutex<Option<bool>>,
    /// Legacy sticky-on `fastModeHeaderLatched` (`claude.ts:1431-1435`).
    /// Set when a request first carries fast mode and kept for the rest of
    /// this client's lifetime, including through a cooldown.
    fast_mode_header_latched: AtomicBool,
    /// Legacy `{ status: 'cooldown', resetAt }` (`fastMode.ts:187,315`).
    /// Stored as the retry loop's absolute expiry; an expired value is not a
    /// cooldown.
    fast_mode_cooldown_until: Mutex<Option<Instant>>,
    model_catalog_cache: Arc<Mutex<Option<ModelListCache>>>,
}

/// The live client's [`crate::retry::CloudCredentialCache`]. Legacy clears a
/// provider memo cache (`clearAwsCredentialsCache`, `withRetry.ts:652`); the
/// Rust Bedrock/Vertex transport holds no such cache (bearer only), so the twin
/// is to re-mint the credential through the installed refresher — the call the
/// 401 / Bedrock-403 path already makes. No refresher means no-op, and the retry
/// re-presents the same token, which is legacy's outcome when `awsAuthRefresh`
/// cannot mint one either.
struct ProviderCredentialCache<'a> {
    client: &'a ApiClient,
    error: &'a ProviderError,
}

impl crate::retry::CloudCredentialCache for ProviderCredentialCache<'_> {
    fn clear_aws_credentials(&mut self) {
        let _ = self.client.refresh_rejected_credential(self.error);
    }

    fn clear_gcp_credentials(&mut self) {
        let _ = self.client.refresh_rejected_credential(self.error);
    }
}

/// Legacy `MAX_THINKING_TOKENS`, parsed with the JS integer rules.
fn max_thinking_tokens_from_env() -> Option<i64> {
    std::env::var("MAX_THINKING_TOKENS")
        .ok()
        .and_then(|raw| crate::compact::js_parse_int_radix10(&raw))
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl ApiClient {
    fn request_budget_intent(&self, options: &RichOptions) -> bool {
        chat_effort::requested_budget(options, max_thinking_tokens_from_env()).is_some()
    }

    fn standard_effort(&self) -> bool {
        self.kind == ProviderKind::OpenAiResponses || self.chat_effort.is_standard()
    }

    fn request_options<'a>(
        &self,
        options: &'a RichOptions,
        extra: &serde_json::Map<String, Value>,
    ) -> Result<std::borrow::Cow<'a, RichOptions>> {
        use std::borrow::Cow;
        let operator_off = match self.kind {
            ProviderKind::OpenAiChat if !self.chat_effort.is_standard() => {
                extra.get("enable_thinking") == Some(&Value::Bool(false))
            }
            k if k.is_anthropic_messages() => {
                extra.get("thinking").and_then(|v| v["type"].as_str()) == Some("disabled")
            }
            _ => false,
        };
        if operator_off || chat_effort::explicitly_off(options) {
            let mut normalized = options.clone();
            normalized.thinking_mode = Some("disabled".into());
            normalized.reasoning_effort = None;
            normalized.thinking_budget_tokens = None;
            return Ok(Cow::Owned(normalized));
        }
        if options.thinking_budget_tokens == Some(0) {
            bail!("thinking budget must represent at least one whole token");
        }
        if self.kind.is_anthropic_messages()
            && options
                .reasoning_effort
                .as_deref()
                .is_some_and(|s| s.parse::<i64>().is_ok())
        {
            // A numeric effort is a legal legacy `EffortValue`, but no
            // Anthropic enum declares a number, so the integer must never
            // reach `output_config.effort`. Degrade it to the top named
            // level — what `standard_level` already sends on the OpenAI
            // wires and what `anthropic_numeric_effort_degrades_to_the_top_named_level`
            // pins — instead of failing every turn for a level the CLI,
            // settings, and `/effort` all happily accept.
            let mut normalized = options.clone();
            normalized.reasoning_effort = Some("high".into());
            return Ok(Cow::Owned(normalized));
        }
        if self.standard_effort() && options.thinking_budget_tokens.is_some() {
            let mut normalized = options.clone();
            normalized.thinking_budget_tokens = None;
            return Ok(Cow::Owned(normalized));
        }
        Ok(Cow::Borrowed(options))
    }

    fn rich_request_body(
        &self,
        messages: &[RichMessage],
        options: &RichOptions,
        stream: bool,
    ) -> Result<Value> {
        let settings = self.settings_snapshot();
        let extra = extra_body_params(&[]);
        let options = self.request_options(options, &extra)?;
        let wire_model = extra
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(&settings.model);
        let source = if self.kind == ProviderKind::OpenAiResponses {
            Some(ResponsesReasoningSource::new(
                &self.endpoint(stream)?,
                wire_model,
            )?)
        } else {
            None
        };
        responses_reasoning::validate_history(messages, self.kind, source.as_ref())?;
        let effort =
            self.output_limit_effort(wire_model, options.reasoning_effort.as_deref(), &extra);
        let mut body = adapter_for(self.kind).rich_body_with_source(
            wire_model,
            self.output_token_limit_for(wire_model, effort),
            messages,
            &options,
            stream,
            self.query_source(),
        )?;
        if self.standard_effort() {
            chat_effort::apply_standard(
                self.kind,
                self.base.host_str(),
                wire_model,
                &mut body,
                &options,
            )?;
        }
        Ok(body)
    }

    pub(crate) fn effort_report(&self, options: &RichOptions) -> EffortReport {
        let report = self
            .resolve_effort_report(options)
            .unwrap_or(EffortReport::Unavailable);
        if chat_effort::explicitly_off(options) {
            report
        } else {
            report.with_selection(options.reasoning_effort.as_deref())
        }
    }

    /// Drain the current client's latest 1024 main-model dispatches.
    pub(crate) fn take_effort_attempts(&self) -> Vec<EffortAttempt> {
        let mut attempts = self
            .effort_attempts
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *attempts).into()
    }

    fn record_effort_attempt(&self, attempt: EffortAttempt) {
        // Long-running interactive clients may never request JSON output.
        const MAX_ATTEMPTS: usize = 1024;
        let mut attempts = self
            .effort_attempts
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if attempts.len() == MAX_ATTEMPTS {
            attempts.pop_front();
        }
        attempts.push_back(attempt);
    }

    fn resolve_effort_report(&self, options: &RichOptions) -> Result<EffortReport> {
        let extra = extra_body_params(&[]);
        let custom = chat_effort::operator_controls(self.kind, &extra);
        // Build the same body the next request will send, after the operator
        // merge and the budget clamp, then read the effort intent back from
        // those final fields. A second report-only heuristic can disagree with
        // the adapter after capability gates or a max_tokens clamp; this one
        // cannot.
        let mut wire =
            self.rich_request_body(&[RichMessage::user("effort preview")], options, false)?;
        merge_extra_body_params(&mut wire, &extra);
        chat_effort::limit_generated_budget(
            self.kind,
            &mut wire,
            &extra,
            self.minimum_thinking_budget(),
        )?;
        if custom {
            return Ok(EffortReport::CustomBody);
        }
        self.apply_cached_effort(&mut wire, &extra);
        Ok(self.report_from_wire(options, &wire))
    }

    fn apply_cached_effort(&self, wire: &mut Value, extra: &serde_json::Map<String, Value>) {
        if chat_effort::effort_pinned(self.kind, extra) {
            return;
        }
        if let Some(field) = chat_effort::effort_field(self.kind)
            && let Some(rejection) = wire["model"]
                .as_str()
                .and_then(|model| self.chat_effort.rejection(model))
        {
            rejection.apply(wire, field);
        }
    }

    fn report_from_wire(&self, options: &RichOptions, wire: &Value) -> EffortReport {
        use EffortReport as E;
        let requested_level = options.reasoning_effort.as_deref();
        let explicitly_off = chat_effort::explicitly_off(options);
        let requested_budget = self.request_budget_intent(options);
        let numeric_level = requested_level.is_some_and(|level| level.parse::<i64>().is_ok());
        let switch_only =
            self.kind == ProviderKind::OpenAiChat && self.chat_switch_only(&self.model_owned());
        let plan = |level: Option<String>, budget: Option<u64>| {
            chat_effort::EffortPlan {
                level,
                budget,
                off: false,
                switch_only,
            }
            .report()
        };
        match self.kind {
            ProviderKind::OpenAiChat => {
                if wire.get("enable_thinking").and_then(Value::as_bool) == Some(false) {
                    return E::Off;
                }
                let level = wire
                    .get("reasoning_effort")
                    .and_then(Value::as_str)
                    .filter(|level| *level != "none" && !switch_only)
                    .map(str::to_owned);
                let budget = wire.get("thinking_budget").and_then(Value::as_u64);
                if level.is_none() && budget.is_none() {
                    if wire.get("reasoning_effort").and_then(Value::as_str) == Some("none")
                        || explicitly_off
                    {
                        return E::Off;
                    }
                    if (requested_level.is_some() || requested_budget || numeric_level)
                        && !switch_only
                    {
                        return E::Unavailable;
                    }
                }
                plan(level, budget)
            }
            ProviderKind::OpenAiResponses => {
                let level = wire
                    .pointer("/reasoning/effort")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                match level {
                    Some(level) if level == "none" => E::Off,
                    Some(level) => plan(Some(level), None),
                    None if explicitly_off => E::Off,
                    None if requested_level.is_some() => E::Unavailable,
                    None => E::Auto,
                }
            }
            ProviderKind::Gemini => {
                let thinking = wire.pointer("/generationConfig/thinkingConfig");
                let Some(thinking) = thinking else {
                    if explicitly_off || requested_level == Some("none") {
                        return E::Off;
                    }
                    if requested_level.is_some() || requested_budget {
                        return E::Unavailable;
                    }
                    return E::Auto;
                };
                let budget = thinking.get("thinkingBudget").and_then(Value::as_u64);
                if requested_budget && budget.is_none() {
                    // Gemini maps named effort to a thinking budget. A bare
                    // caller-supplied budget has no Gemini encoding, so an
                    // `includeThoughts`-only config did not honor it.
                    return E::Unavailable;
                }
                plan(None, budget)
            }
            ProviderKind::Anthropic | ProviderKind::Bedrock | ProviderKind::Vertex => {
                let level = wire
                    .pointer("/output_config/effort")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let budget = wire
                    .pointer("/thinking/budget_tokens")
                    .and_then(Value::as_u64);
                if level.is_none() && budget.is_none() {
                    if explicitly_off || requested_level == Some("none") {
                        return E::Off;
                    }
                    if requested_level.is_some() || requested_budget {
                        return E::Unavailable;
                    }
                    return E::Auto;
                }
                if level.is_none() && requested_level.is_some_and(|level| level != "none") {
                    // Thinking can still be enabled for a model that does not
                    // support `output_config.effort`; the numeric budget does
                    // not mean the requested level reached the wire.
                    return E::Unavailable;
                }
                if level.as_deref() == Some("none") {
                    return E::Off;
                }
                plan(level, budget)
            }
        }
    }

    fn minimum_thinking_budget(&self) -> u64 {
        // Anthropic Messages first party and both cloud providers enforce the
        // same 1024-token floor; every other wire accepts any positive budget.
        match self.kind {
            ProviderKind::Bedrock | ProviderKind::Vertex => 1024,
            ProviderKind::Anthropic if self.is_first_party_endpoint() => 1024,
            _ => 1,
        }
    }

    pub(crate) fn chat_switch_only(&self, model: &str) -> bool {
        self.kind == ProviderKind::OpenAiChat && self.chat_effort.switch_only(model)
    }

    pub(crate) fn chat_accepts_max(&self, model: &str) -> bool {
        self.chat_effort.rejection(model).is_none()
    }

    /// Forget the gateway's remembered `reasoning_effort` rejection. An
    /// explicit `/effort` change asks the user to try the level again, and a
    /// model/provider swap is a different negotiation, so both clear this.
    pub(crate) fn clear_effort_rejections(&self) {
        self.chat_effort.clear_rejections();
    }

    pub fn api_format(&self) -> ApiFormat {
        self.settings.api_format
    }

    /// The live credential. `request()` reads the same snapshot, so what a
    /// caller observes is what the next request sends.
    fn credential(&self) -> ClientCredential {
        self.credential
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Replace the credential the transport authenticates with, and whether it
    /// is an OAuth bearer credential or an `x-api-key`.
    ///
    /// The two must move together: after a refresh the credential is still a
    /// bearer token, but a client that started from `ANTHROPIC_API_KEY` must not
    /// have its auth header family changed under it.
    pub fn set_credentials(&self, api_key: impl Into<String>, bearer_auth: bool) {
        let mut credential = self
            .credential
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        credential.api_key = api_key.into();
        credential.bearer_auth = bearer_auth;
    }

    /// The credential currently used to authenticate requests. Diagnostics only
    /// — never serialize or log it.
    pub fn api_key(&self) -> String {
        self.credential().api_key
    }

    /// Internal handoff only: this snapshot carries the current credential.
    /// The model is the live one ([`Self::model_owned`]), so a snapshot taken
    /// after a fallback swap reflects the swap.
    pub fn settings_snapshot(&self) -> Settings {
        let mut settings = self.settings.clone();
        let credential = self.credential();
        settings.model = self.model_owned();
        settings.api_key = credential.api_key;
        settings.bearer_auth = credential.bearer_auth;
        settings
    }

    pub(crate) fn output_token_limit(&self, options: &RichOptions) -> u32 {
        let extra = extra_body_params(&[]);
        let operator_cap = match self.kind {
            ProviderKind::OpenAiResponses => extra.get("max_output_tokens"),
            ProviderKind::OpenAiChat if self.chat_effort.is_standard() => {
                extra.get("max_completion_tokens")
            }
            ProviderKind::Gemini => extra
                .get("generationConfig")
                .and_then(|v| v.get("maxOutputTokens")),
            _ => extra.get("max_tokens"),
        };
        if let Some(limit) = operator_cap
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
        {
            return limit;
        }
        let model = self.model_owned();
        let wire_model = extra.get("model").and_then(Value::as_str).unwrap_or(&model);
        let normalized = self.request_options(options, &extra).ok();
        let generated = normalized
            .as_ref()
            .and_then(|options| options.reasoning_effort.as_deref());
        let effort = self.output_limit_effort(wire_model, generated, &extra);
        self.output_token_limit_for(wire_model, effort)
    }

    /// The output and reasoning share a ceiling. Account for the level that the
    /// operator or a previously negotiated gateway override will actually send.
    fn output_limit_effort<'a>(
        &self,
        model: &str,
        generated: Option<&'a str>,
        extra: &'a serde_json::Map<String, Value>,
    ) -> Option<&'a str> {
        match self.kind {
            ProviderKind::OpenAiResponses if extra.contains_key("reasoning") => {
                extra["reasoning"]["effort"].as_str()
            }
            ProviderKind::OpenAiChat
                if extra.get("enable_thinking") == Some(&Value::Bool(false)) =>
            {
                None
            }
            ProviderKind::OpenAiChat if extra.contains_key("reasoning_effort") => {
                extra["reasoning_effort"].as_str()
            }
            ProviderKind::OpenAiChat if !self.chat_effort.is_standard() => {
                match self.chat_effort.rejection(model) {
                    Some(rejection) if rejection.removes_level() => None,
                    Some(chat_effort::EffortRejection::LevelAs {
                        rejected,
                        alternative,
                    }) if generated == Some(rejected) => Some(alternative),
                    _ => generated,
                }
            }
            _ => generated,
        }
    }

    fn configured_compat_output_limit(&self) -> Option<u32> {
        self.settings.max_tokens.or_else(|| {
            let raw = std::env::var("CLAUDE_CODE_MAX_OUTPUT_TOKENS").ok()?;
            let parsed = crate::compact::js_parse_int_radix10(&raw)?;
            (parsed > 0).then(|| u32::try_from(parsed).unwrap_or(u32::MAX))
        })
    }

    /// Published ceilings only describe the first-party endpoint: a gateway can
    /// reuse an OpenAI model name for a different deployment
    /// (`providers::official_openai_output_limit`).
    fn official_output_limit(&self, model: &str) -> Option<u32> {
        if self.base.host_str() == Some("api.openai.com") {
            providers::official_openai_output_limit(model)
        } else {
            None
        }
    }

    /// A ceiling discovered from a gateway's own model listing, cached next to
    /// the config so a later process can raise a retry without rediscovering it.
    fn cached_output_limit(&self, model: &str) -> Option<u32> {
        // The deployment-limits cache is written by `warm_deployment_limits` and
        // by the reasoning-limit retry, and it also carries the window. Reading
        // it here means a gateway's output ceiling survives a restart without a
        // probe.
        if let Some(limits) = crate::deployment_limits::load_cached(
            &self.settings.config_dir,
            &self.deployment_origin(),
            model,
        ) {
            if let Some(limit) = limits.max_output.and_then(|n| u32::try_from(n).ok()) {
                return (limit > 0).then_some(limit);
            }
        }
        let path = self.output_limit_cache_path(model);
        let file = std::fs::File::open(&path).ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file()
            || metadata.len() > MAX_CACHED_OUTPUT_LIMIT_BYTES
            || metadata.modified().ok()?.elapsed().ok()? > Duration::from_hours(24)
        {
            return None;
        }
        parse_cached_output_limit(file, metadata.len())
    }

    fn known_output_limit(&self, model: &str) -> Option<u32> {
        self.official_output_limit(model)
            .or_else(|| self.cached_output_limit(model))
    }

    /// The window a gateway published for this model, when it published one.
    ///
    /// A deployment that lists `context_window` but no `max_output_tokens`
    /// (common for OpenAI-compatible gateways) otherwise stays on the 8k
    /// compat fallback, so a 1M-token deployment still truncates every long
    /// answer at 8192. [`Self::output_token_limit_for`] uses this as a
    /// conservative upper bound when there is no published output cap.
    fn cached_context_window(&self, model: &str) -> Option<u64> {
        crate::deployment_limits::load_cached(
            &self.settings.config_dir,
            &self.deployment_origin(),
            model,
        )
        .and_then(|limits| limits.context_window)
        .filter(|window| *window > 0)
    }

    /// The output allowance implied by a published window when the deployment
    /// did not state one: a quarter of the window, floored at 1k and capped at
    /// the compat default's upper bound. A 128k+ window therefore gets 32k
    /// instead of 8k, while a 32k window keeps legacy's 8k.
    fn derived_output_limit(window: u64) -> u32 {
        u32::try_from((window / 4).clamp(1_024, 32_768)).unwrap_or(32_768)
    }

    fn output_limit_cache_path(&self, model: &str) -> std::path::PathBuf {
        let identity = format!(
            "{}\0{}\0{}",
            self.base.as_str().trim_end_matches('/'),
            self.kind.as_str(),
            model
        );
        self.settings
            .config_dir
            .join("cache")
            .join("model-output-limits")
            .join(format!("{:x}", Sha256::digest(identity.as_bytes())))
    }

    fn remember_output_limit(&self, model: &str, limit: u32) -> Result<()> {
        let origin = self.deployment_origin();
        // The deployment cache is the primary record now; the legacy single-value
        // file stays as a fallback for a config home that cannot be written.
        let _ = crate::deployment_limits::store(
            &self.settings.config_dir,
            &origin,
            model,
            &crate::deployment_limits::DeploymentLimits {
                context_window: None,
                max_output: Some(u64::from(limit)),
            },
        );
        // Keep live context/compaction consumers in sync with the per-origin
        // cache. Without this, a learned 400-response cap changed subsequent
        // wire requests but left model-only budget snapshots stale.
        crate::deployment_limits::register(
            &origin,
            model,
            crate::deployment_limits::DeploymentLimits {
                context_window: None,
                max_output: Some(u64::from(limit)),
            },
        );
        let path = self.output_limit_cache_path(model);
        std::fs::create_dir_all(path.parent().expect("cache file has a parent"))?;
        crate::fs_atomic::write_atomic(
            &path,
            limit.to_string().as_bytes(),
            &crate::fs_atomic::WriteOptions::default(),
        )
    }

    fn compat_default_output_limit(&self, model: &str, effort: Option<&str>) -> u32 {
        let origin = self.deployment_origin();
        let (default, upper) =
            crate::compact::model_output_token_limits_for_deployment(model, Some(&origin));
        // Both reasoning and the finished answer draw from this one allowance.
        // Use the larger allowance only when we have a trusted deployment cap.
        if matches!(effort, Some("high" | "xhigh" | "max")) {
            upper as u32
        } else {
            default as u32
        }
    }

    /// The allowance for a compat deployment whose `/models` row (and
    /// cache) says nothing about this model.
    ///
    /// The legacy 8192 fallback is right for a plain text completion and wrong
    /// for a reasoning turn: reasoning and the answer share `max_tokens`, so an
    /// 8k ceiling can be spent before the first visible token, truncating the
    /// answer and forcing a continuation request. The guess is therefore
    /// effort-independent at the reasoning-capable 32k rung: an operator
    /// ceiling still wins (it is checked before this function), and a gateway
    /// that rejects the guess gets one lower retry
    /// (`Self::too_large_output_limit`) after which the ceiling is cached.
    /// Guessing high costs at most one rejected request; guessing low
    /// truncates answers.
    fn adaptive_compat_output_limit(&self, _effort: Option<&str>) -> u32 {
        COMPAT_ADAPTIVE_HIGH_OUTPUT
    }

    fn output_token_limit_for(&self, model: &str, effort: Option<&str>) -> u32 {
        // Prime the exact `(origin, model)` cache before model-family defaults
        // consult it. A client may reach this request builder without having
        // run the explicit startup discovery hook (for example a direct
        // subagent/test client), and model-only fallback can cross gateways.
        let _ = self.prime_cached_deployment_limits(model);
        if matches!(
            self.kind,
            ProviderKind::OpenAiChat | ProviderKind::OpenAiResponses
        ) {
            // `compat_default_output_limit` resolves through the Anthropic
            // catalogue (`compact::model_output_token_limits`), so an OpenAI id
            // like `gpt-5` lands on the Claude default instead of its own max.
            // When the first-party endpoint publishes the model's real limit,
            // request that limit: both the answer and reasoning draw from it,
            // so the smaller Claude default would truncate a long response.
            let official = self.official_output_limit(model);
            let limit = official.or_else(|| self.cached_output_limit(model));
            let window_limit = if limit.is_none() {
                self.cached_context_window(model)
                    .map(Self::derived_output_limit)
            } else {
                None
            };
            let requested = self.configured_compat_output_limit().unwrap_or_else(|| {
                official.unwrap_or_else(|| {
                    if limit.is_some() || window_limit.is_some() {
                        self.compat_default_output_limit(model, effort)
                    } else {
                        self.adaptive_compat_output_limit(effort)
                    }
                })
            });
            return limit
                .or(window_limit)
                .map_or(requested, |upper| requested.min(upper));
        }
        let origin = self.deployment_origin();
        let cap = self
            .settings
            .max_tokens_for_model_at_origin(model, Some(&origin));
        if self.kind == ProviderKind::Gemini {
            providers::gemini_max_tokens(model, cap)
        } else {
            cap
        }
    }

    /// The lower ceiling a `max_tokens` context-overflow 400 asks for,
    /// including the thinking-budget floor. Shared by the overflow arm and by
    /// the output-rejection arm when a gateway rejection carries both parses.
    fn context_overflow_output_limit(
        &self,
        overflow: &ContextOverflow,
        model: &str,
        thinking: Option<&RichOptions>,
    ) -> Option<u32> {
        let fixed_budget = thinking.and_then(|options| {
            let new_cap = overflow.max_tokens_override_for(None)?;
            providers::effective_thinking_budget(
                self.kind,
                model,
                u32::try_from(new_cap).ok()?,
                options,
            )
            .ok()
            .flatten()
        });
        overflow.max_tokens_override_for(fixed_budget)
    }

    /// Consult the same deployment's model listing only after the gateway
    /// specifically reports using its entire output allowance on reasoning.
    fn reasoning_retry_output_limit(
        &self,
        model: &str,
        current: u32,
        body: &Value,
        previous_override: Option<u32>,
        extra: &serde_json::Map<String, Value>,
        cancel: &CancellationToken,
    ) -> Option<u32> {
        let sent_limit = ["max_output_tokens", "max_completion_tokens", "max_tokens"]
            .iter()
            .find_map(|key| body[*key].as_u64());
        if !matches!(
            self.kind,
            ProviderKind::OpenAiChat | ProviderKind::OpenAiResponses
        ) || cancel.is_cancelled()
            || previous_override.is_some()
            || sent_limit != Some(u64::from(current))
            || self.configured_compat_output_limit().is_some()
            || [
                "model",
                "max_tokens",
                "max_completion_tokens",
                "max_output_tokens",
            ]
            .iter()
            .any(|key| extra.contains_key(*key))
        {
            return None;
        }
        let upper = self.known_output_limit(model).or_else(|| {
            let limit = self.discover_output_limit(model, cancel)?;
            // A read-only config home can still complete this request.
            let _ = self.remember_output_limit(model, limit);
            Some(limit)
        });
        if cancel.is_cancelled() {
            return None;
        }
        let next = match upper {
            Some(limit) => {
                let generated = body
                    .get("reasoning_effort")
                    .or_else(|| body.pointer("/reasoning/effort"))
                    .and_then(Value::as_str);
                let effort = self.output_limit_effort(model, generated, extra);
                let default = self.compat_default_output_limit(model, effort);
                default.max(current.saturating_mul(2)).min(limit)
            }
            None if matches!(
                current,
                COMPAT_OUTPUT_DEFAULT | COMPAT_ADAPTIVE_MEDIUM_OUTPUT | COMPAT_ADAPTIVE_HIGH_OUTPUT
            ) =>
            {
                current.saturating_mul(2).min(COMPAT_ADAPTIVE_OUTPUT_MAX)
            }
            None => return None,
        };
        (next > current).then_some(next)
    }

    /// After a gateway rejects the requested output allowance as too large,
    /// choose the next attempt's ceiling and remember it.
    ///
    /// Only a limit this client chose is lowered: an operator/`Settings` cap
    /// and a wire body carrying an explicit cap are left alone, and the
    /// provider error surfaces instead. One lowering per request run is
    /// allowed; a provider that named a ceiling gives the useful value, and
    /// one that did not falls back to the compat default (then halves on a
    /// later run if that is rejected too).
    fn too_large_output_limit(
        &self,
        model: &str,
        body: &Value,
        extra: &serde_json::Map<String, Value>,
        initial_limit: u32,
        previous_override: Option<u32>,
        rejection: &crate::retry::OutputCapRejection,
        cancel: &CancellationToken,
    ) -> Option<u32> {
        if cancel.is_cancelled()
            || previous_override.is_some()
            || !matches!(
                self.kind,
                ProviderKind::OpenAiChat | ProviderKind::OpenAiResponses
            )
            || self.configured_compat_output_limit().is_some()
            || [
                "model",
                "max_tokens",
                "max_completion_tokens",
                "max_output_tokens",
            ]
            .iter()
            .any(|key| extra.contains_key(*key))
        {
            return None;
        }
        let sent = ["max_output_tokens", "max_completion_tokens", "max_tokens"]
            .iter()
            .find_map(|key| body[*key].as_u64())
            .and_then(|limit| u32::try_from(limit).ok())?;
        // Compare against the cap this client chose when it built the body, not
        // a recomputation from the wire body. A known non-reasoning OpenAI
        // model drops the requested `reasoning_effort`, so recomputing would
        // see no level and reject the client's own adaptive 32k guess as
        // foreign instead of lowering it.
        if sent != initial_limit {
            return None;
        }
        let next = match rejection.ceiling {
            Some(ceiling) if ceiling > 0 && ceiling < sent => ceiling,
            _ if sent > COMPAT_OUTPUT_DEFAULT => COMPAT_OUTPUT_DEFAULT,
            _ if sent / 2 >= 512 => sent / 2,
            _ => return None,
        };
        // Learn the ceiling before the retry so the NEXT turn starts at a value
        // the gateway accepts instead of paying the same rejected request
        // again. A read-only config home may fail to persist; the retry still
        // runs with the in-memory override.
        let _ = self.remember_output_limit(model, next);
        Some(next)
    }

    fn discover_output_limit(&self, model: &str, cancel: &CancellationToken) -> Option<u32> {
        self.fetch_deployment_limits(model, cancel)?
            .max_output
            .and_then(|limit| u32::try_from(limit).ok())
    }

    /// Read this deployment's `/models` row for `model`: the window AND the
    /// output ceiling in one request.
    ///
    /// The listing is the only source of a gateway deployment's real window.
    /// The request is bounded (2 s, no redirect) because it may run on the
    /// startup path, and a failure is cached as a negative so a dead endpoint
    /// costs one probe rather than one per launch.
    pub(crate) fn warm_deployment_limits(&self, model: &str) {
        if model.is_empty() || self.kind == ProviderKind::Gemini {
            return;
        }
        let origin = self.deployment_origin();
        let config_dir = self.settings.config_dir.clone();
        let cached = self.prime_cached_deployment_limits(model);
        if let Some(limits) = cached {
            // An output-only entry (written by an output-limit retry before
            // the first window discovery) must not suppress the window probe;
            // otherwise the model reads 200k until the positive TTL expires.
            if limits.context_window.is_some() || !self.is_self_hosted() {
                return;
            }
        }
        // The picker may already have the selected row, even if an earlier
        // probe missed it. Persist only the active model from that listing.
        if self.is_self_hosted()
            && let Some(mut limits) = self.listed_deployment_limits(model)
        {
            // Preserve an output ceiling negotiated by a previous request.
            limits.max_output = cached
                .and_then(|entry| entry.max_output)
                .or(limits.max_output);
            crate::deployment_limits::register(&origin, model, limits);
            let _ = crate::deployment_limits::store(&config_dir, &origin, model, &limits);
            return;
        }
        // A fresh NEGATIVE entry is the deliberate "endpoint did not publish
        // this model" cache. A fresh partial positive is not: probe it.
        if cached.is_none()
            && crate::deployment_limits::has_fresh_entry(&config_dir, &origin, model)
        {
            crate::deployment_limits::register_missing(&origin, model);
            return;
        }
        if !self.is_self_hosted() {
            return;
        }
        let cancel = CancellationToken::new();
        if let Some(limits) = self.fetch_deployment_limits(model, &cancel) {
            crate::deployment_limits::register(&origin, model, limits);
            let _ = crate::deployment_limits::store(&config_dir, &origin, model, &limits);
        } else {
            crate::deployment_limits::register_missing(&origin, model);
            // Remember the miss briefly so an offline gateway does not make
            // every launch wait out the probe timeout.
            let _ = crate::deployment_limits::store(
                &config_dir,
                &origin,
                model,
                &crate::deployment_limits::DeploymentLimits::default(),
            );
        }
    }

    /// Register a cached deployment answer, if one is still fresh.
    ///
    /// This is the non-network half of [`Self::warm_deployment_limits`]. Model
    /// switches call it synchronously so a model selected during this process
    /// never loses a 1M window that a previous startup or probe persisted.
    fn prime_cached_deployment_limits(
        &self,
        model: &str,
    ) -> Option<crate::deployment_limits::DeploymentLimits> {
        let origin = self.deployment_origin();
        let limits =
            crate::deployment_limits::load_cached(&self.settings.config_dir, &origin, model)?;
        crate::deployment_limits::register(&origin, model, limits);
        Some(limits)
    }

    /// The deployment's own origin, the identity its cached limits are filed
    /// under.
    pub(crate) fn deployment_origin(&self) -> String {
        format!(
            "{}\0{}",
            self.base.as_str().trim_end_matches('/'),
            self.kind.as_str()
        )
    }

    /// Whether this client talks to an operator-run endpoint whose published
    /// limits the catalogue cannot know (localhost, a LAN box, a custom
    /// gateway) rather than a first-party API.
    ///
    /// Public to the crate so the startup probe gate can tell a keyless local
    /// gateway (which may still publish `/models`) from a first-party endpoint
    /// that would reject an unauthenticated request.
    pub(crate) fn is_self_hosted(&self) -> bool {
        !matches!(
            self.base.host_str(),
            Some("api.anthropic.com" | "api.openai.com" | "generativelanguage.googleapis.com")
        )
    }

    fn fetch_deployment_limits(
        &self,
        model: &str,
        cancel: &CancellationToken,
    ) -> Option<crate::deployment_limits::DeploymentLimits> {
        let data = self.fetch_model_listing(cancel)?;
        if let Some(row) = data.iter().find(|row| row["id"].as_str() == Some(model)) {
            return Some(crate::deployment_limits::parse_model_row(row));
        }
        None
    }

    /// A model-only switch rebuilds the client. Keep the original expiry and
    /// reuse the same listing for both the selected label and its limits.
    pub(crate) fn inherit_model_catalog(&mut self, previous: &Self) {
        if self.settings.headers == previous.settings.headers {
            self.model_catalog_cache = Arc::clone(&previous.model_catalog_cache);
        }
    }

    fn listed_deployment_limits(
        &self,
        model: &str,
    ) -> Option<crate::deployment_limits::DeploymentLimits> {
        let catalog = self
            .model_catalog_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let cache = catalog.as_ref().filter(|cache| cache.is_fresh())?;
        cache
            .models
            .as_ref()?
            .iter()
            .find(|row| row.id == model && row.limits.context_window.is_some())
            .map(|row| row.limits)
    }

    pub(crate) fn list_models(&self) -> Option<Vec<GatewayModel>> {
        if let Some(cache) = self
            .model_catalog_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            && cache.is_fresh()
        {
            return cache.models.clone();
        }
        let models = self
            .fetch_model_listing(&CancellationToken::new())
            .map(|data| {
                let mut seen = HashSet::new();
                data.into_iter()
                    .take(4096)
                    .filter_map(|row| {
                        let id = row["id"].as_str()?.trim();
                        if id.is_empty()
                            || id.chars().any(char::is_whitespace)
                            || id.chars().any(char::is_control)
                            || !seen.insert(id.to_owned())
                        {
                            return None;
                        }
                        let magpie_label = row["magpie_label"]
                            .as_str()
                            .map(str::trim)
                            .filter(|label| !label.is_empty());
                        let label = magpie_label
                            .or_else(|| {
                                row["display_name"]
                                    .as_str()
                                    .map(str::trim)
                                    .filter(|label| !label.is_empty())
                            })
                            .unwrap_or(id)
                            .to_owned();
                        let description = if id.starts_with("group/") && magpie_label.is_some() {
                            "routing group · via magpie".to_owned()
                        } else if let Some(owner) = row["owned_by"]
                            .as_str()
                            .map(str::trim)
                            .filter(|owner| !owner.is_empty())
                        {
                            if magpie_label.is_some() {
                                format!("{owner} · via magpie")
                            } else {
                                format!("{owner} · listed by gateway")
                            }
                        } else if magpie_label.is_some() {
                            "via magpie".to_owned()
                        } else {
                            "Listed by current gateway".to_owned()
                        };
                        Some(GatewayModel {
                            id: id.to_owned(),
                            label,
                            description,
                            limits: crate::deployment_limits::parse_model_row(&row),
                        })
                    })
                    .collect()
            });
        *self
            .model_catalog_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(ModelListCache {
            refreshed_at: Instant::now(),
            models: models.clone(),
        });
        models
    }

    /// The provider's display label for the current deployment. The request
    /// continues to use the literal model ID; this is presentation metadata.
    pub(crate) fn model_display_label(&self) -> String {
        let model = self.model();
        self.list_models()
            .unwrap_or_default()
            .into_iter()
            .find(|entry| entry.id == model)
            .map_or(model, |entry| entry.label)
    }

    /// Discover deployment limits for the currently active gateway route.
    /// UI display names are resolved through the gateway catalog rather than
    /// being persisted as model IDs.
    pub(crate) fn warm_active_deployment_limits(&self) {
        self.warm_deployment_limits(&self.model());
    }

    fn fetch_model_listing(&self, cancel: &CancellationToken) -> Option<Vec<Value>> {
        let mut url = self.base.clone();
        let path = url.path().trim_end_matches('/');
        let path = if path.ends_with("/v1") {
            format!("{path}/models")
        } else {
            format!("{path}/v1/models")
        };
        url.set_path(&path);
        // This optional metadata request may carry custom auth headers. Keep
        // them on the configured origin even when a gateway sends a redirect.
        let timeout = self.timeout.min(Duration::from_secs(2));
        let http = http_client_builder(timeout, &self.base)
            .ok()?
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .ok()?;
        let request = self
            .decorate(http.get(url.clone()).header("accept", "application/json"))
            .header(
                reqwest::header::USER_AGENT,
                concat!("codeness/", env!("CARGO_PKG_VERSION")),
            );
        // A keyless gateway must be asked with no auth header at all: an empty
        // `Authorization: Bearer ` is not the same as having no credential, and a
        // strict gateway rejects it — which would cache a negative answer and leave
        // the deployment on the 200k default. Only the schemes whose auth header is
        // the whole of `authorize` are skipped: the Anthropic wire also carries
        // `anthropic-version` there, and dropping it would break a permissive
        // Anthropic-compatible proxy that ignores the empty key.
        let credential = self.credential();
        let keyless = credential.api_key.trim().is_empty() && self.signer.is_none();
        let auth_is_the_only_header = matches!(
            adapter_for(self.kind).auth_scheme(),
            AuthScheme::Bearer | AuthScheme::GoogleApiKey
        );
        let request = if keyless && auth_is_the_only_header {
            request
        } else {
            self.authorize(request, &url, &Value::Null, &credential)
                .ok()?
        };
        let response = send_request_cancelable(
            request,
            cancel,
            crate::transport_deadline::BlockingResponseDeadline::Aggregate(timeout),
        )
        .ok()?
        .ok()?;
        if !response.status().is_success() {
            return None;
        }
        let bytes = read_response_cancelable(response, cancel).ok()?;
        let listing = serde_json::from_slice::<Value>(&bytes).ok()?;
        Some(listing["data"].as_array()?.clone())
    }

    pub fn credential_refresher(&self) -> Option<CredentialRefresher> {
        self.auth_refresh.clone()
    }

    /// The bearer token this client would hand to the refresher as the failed
    /// one. Legacy reads exactly this value when it decides which token to
    /// refresh (`src/services/api/withRetry.ts:245`:
    /// `getClaudeAIOAuthTokens()?.accessToken`).
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn oauth_access_token(&self) -> Option<String> {
        self.auth_refresh
            .as_ref()
            .map(|_| self.credential().api_key)
    }

    /// Install the default OAuth refresh path, which re-reads and refreshes the
    /// stored `oauth.json` in this client's config dir, so a 401 (and a 403
    /// "token revoked") recovers instead of failing the run.
    pub fn enable_oauth_refresh(&mut self) {
        if !crate::config::upstream_oauth_base_url_is_allowed(self.base.as_str()) {
            self.auth_refresh = None;
            return;
        }
        self.enable_oauth_refresh_with(oauth_refresher_for(&self.settings.state_dir));
    }

    /// [`Self::enable_oauth_refresh`] with an explicit refresher — the seam the
    /// tests use to drive a refresh without touching the operator's config dir.
    ///
    /// Honoured only for the auth scheme where an in-place refresh means
    /// something: an Anthropic-wire bearer credential. An `x-api-key` client and
    /// a signed third-party provider keep the previous fail-fast behaviour,
    /// because legacy has no in-place refresh for them either — 401 on an API key
    /// clears the *apiKeyHelper cache* (`withRetry.ts:771-776`), a source Rust
    /// never reads.
    pub fn enable_oauth_refresh_with(&mut self, refresher: CredentialRefresher) {
        let anthropic_wire = matches!(
            adapter_for(self.kind).auth_scheme(),
            AuthScheme::AnthropicApiKey | AuthScheme::AnthropicBearer
        );
        if anthropic_wire && self.credential().bearer_auth {
            self.auth_refresh = Some(refresher);
        }
    }

    /// Whether this client will try to refresh a rejected credential.
    pub fn oauth_refresh_enabled(&self) -> bool {
        self.auth_refresh.is_some()
    }

    /// The signer this client authorizes `Signed` requests with, `None` for
    /// every static-credential provider. A caller that builds a sibling client
    /// (the subagent runner's `ClientFactory`) passes this on so a signer
    /// installed with [`Self::set_request_signer`] is shared rather than lost.
    pub fn request_signer(&self) -> Option<Arc<dyn RequestSigner>> {
        self.signer.clone()
    }

    /// The request-level ceiling for aggregate responses, i.e. `API_TIMEOUT_MS`
    /// or the legacy 600 s default. Streaming requests use idle semantics instead.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Wire family this client speaks, including the providers [`ApiFormat`]
    /// does not expose yet (Gemini, Bedrock, Vertex).
    pub fn provider(&self) -> ProviderKind {
        self.kind
    }

    /// The live model: the [`Self::set_model`] override when present, else the
    /// construction-time setting. The override is consulted on every read, so
    /// two `&ApiClient` handles to one client observe a swap made through
    /// either. The override is cloned here because any `&str` borrow of the
    /// locked string would outlive the guard.
    pub fn model(&self) -> String {
        self.model_owned()
    }

    /// Owned form of [`Self::model`]; wire paths that hold the model across
    /// calls (retry gates, request bodies) use this rather than a borrow.
    fn model_owned(&self) -> String {
        self.model_override
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .unwrap_or_else(|| self.settings.model.clone())
    }

    pub fn is_first_party_endpoint(&self) -> bool {
        is_first_party_base_url(&self.base)
    }

    pub fn retry_policy(&self) -> &RetryPolicy {
        &self.retry
    }

    /// Replace the retry policy. Useful for tests and for CLI flags.
    pub fn set_retry_policy(&mut self, policy: RetryPolicy) {
        self.retry = policy;
    }

    /// Tag this client's requests with legacy's `querySource`, which is what
    /// decides whether a 529 may be retried at all ([`should_retry_529`]) and
    /// whether the 1h cache TTL allowlist can match (`claude.ts:390-437`).
    ///
    /// Legacy threads the tag from the call site through `query.ts` /
    /// `claude.ts:910` into the retry loop; the Rust transport has no such
    /// parameter on any of its entry points, so it is carried on the client —
    /// one client per purpose, exactly one tag per client. [`Self::new_for_provider`]
    /// (and therefore [`Self::new`]) defaults it to
    /// [`QUERY_SOURCE_REPL_MAIN_THREAD`], legacy's REPL tag; a caller whose
    /// legacy counterpart tags something else replaces it here. There is no
    /// `with_query_source(None)` counterpart on purpose: legacy's untagged path
    /// can never match the allowlist (`claude.ts:432-437`), so an untagged
    /// client can only under-report, never over-report, and the default tag is
    /// the one source every client in this tree actually has an ancestor for.
    pub fn with_query_source(mut self, source: impl Into<String>) -> Self {
        let source = source.into();
        self.query_source = Some(source);
        self
    }

    /// The legacy `querySource` tag, if one was set (see
    /// [`Self::with_query_source`]).
    pub fn query_source(&self) -> Option<&str> {
        self.query_source.as_deref()
    }

    /// Legacy `options.fastMode` (`withRetry.ts:132`, `claude.ts:1657`):
    /// the per-client fast-mode intent. `None` means no intent was supplied;
    /// `Some(true)` enables fast mode exactly when the remaining gates pass.
    pub fn with_fast_mode(self, intent: Option<bool>) -> Self {
        *self
            .fast_mode_intent
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = intent;
        self
    }

    /// The currently installed fast-mode intent; see
    /// [`Self::with_fast_mode`].
    pub fn fast_mode_intent(&self) -> Option<bool> {
        *self
            .fast_mode_intent
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Legacy `isFastModeEnabled()` (`src/utils/fastMode.ts:38-40`): fast
    /// mode is disabled only when `CLAUDE_CODE_DISABLE_FAST_MODE` is truthy.
    fn is_fast_mode_enabled(&self) -> bool {
        !env_truthy("CLAUDE_CODE_DISABLE_FAST_MODE")
    }

    /// [`Self::is_fast_mode_cooldown`] for the `/model` picker's fast-mode
    /// notice (`ModelPicker.tsx:344`), which needs the cooldown as a value
    /// rather than folded into `fast_mode_state` with the intent and model legs.
    pub fn fast_mode_cooldown_active(&self) -> bool {
        self.is_fast_mode_cooldown()
    }

    /// Legacy `isFastModeCooldown()` (`fastMode.ts:315-317`): a cooldown whose
    /// reset time has already passed is active again.
    fn is_fast_mode_cooldown(&self) -> bool {
        self.fast_mode_cooldown_until
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some_and(|until| Instant::now() < until)
    }

    /// Legacy `isFastModeSupportedByModel()` (`fastMode.ts:167-176`):
    /// the requested model names Opus 4.6.
    ///
    /// Catalog-first: the `fast_mode` bit is true only for Opus 4.6. The
    /// lookup uses the first-party scope because this helper is provider-free
    /// by legacy design — every live caller reaches it only after
    /// `is_fast_mode_available()` has already required `kind == Anthropic`.
    /// An id the table does not know keeps the legacy substring branch.
    fn is_fast_mode_supported_by_model(model: &str) -> bool {
        model_supports_fast_mode(model)
    }

    /// Legacy's exchange of the unavailable legs for the live transport:
    /// `kind == ProviderKind::Anthropic` stands in for
    /// `isFastModeAvailable()` (first-party-only; Bedrock, Vertex and Foundry
    /// are negative there). See the recorded divergence in `rust/retry.rs`.
    fn is_fast_mode_available(&self) -> bool {
        self.is_fast_mode_enabled() && self.kind == ProviderKind::Anthropic
    }

    /// Legacy `wasFastModeActive` (`withRetry.ts:196-198`) and
    /// `isFastModeForRetry` (`claude.ts:1652-1657`): the environment leg,
    /// the installed intent, the cooldown state and the model leg.
    fn is_fast_mode_active(&self) -> bool {
        self.is_fast_mode_enabled()
            && self.is_fast_mode_available()
            && !self.is_fast_mode_cooldown()
            && Self::is_fast_mode_supported_by_model(&self.model_owned())
            && self.fast_mode_intent() == Some(true)
    }

    /// Legacy `getFastModeState(model, fastModeUserEnabled)`
    /// (`src/utils/fastMode.ts:319-336`): the three-state value every
    /// `fast_mode_state` field in a system-init/result message carries
    /// (`src/utils/messages/systemInit.ts:94`, `src/QueryEngine.ts:632,864,994`,
    /// `src/cli/print.ts:4486`).
    ///
    /// The legs are exactly legacy's, in legacy's order:
    ///
    /// * `enabled` = `isFastModeEnabled() && isFastModeAvailable() &&
    ///   !!fastModeUserEnabled && isFastModeSupportedByModel(model)`
    ///   (`:323-327`). `fastModeUserEnabled` is where the Rust transport
    ///   carries `options.fastMode`, i.e. [`Self::fast_mode_intent`], and
    ///   legacy's `!!` is the strict `== Some(true)`: `None` (no intent ever
    ///   supplied) is falsy, and so is `Some(false)` — the value the retry loop
    ///   writes after overage or a rejection (`withRetry.ts:280,302,312`).
    /// * `cooldown` is tested BEFORE `on` (`:328-330`) and only inside the
    ///   `enabled` conjunction, so a client that is not otherwise enabled never
    ///   reports `cooldown` — legacy's `if (enabled && isFastModeCooldown())`.
    /// * otherwise `on` (`:331-333`), else `off` (`:334`).
    ///
    /// Deliberately NOT built on [`Self::is_fast_mode_active`]: that is the
    /// wire/retry predicate, and it folds `!isFastModeCooldown()` into the same
    /// conjunction. Reporting needs the cooldown as a VALUE, not as an
    /// exclusion, which is why legacy keeps `getFastModeState` separate from
    /// `wasFastModeActive`.
    ///
    /// Pinned by `fast_mode_state_matches_legacy_get_fast_mode_state`.
    pub fn fast_mode_state(&self) -> &'static str {
        let enabled = self.is_fast_mode_enabled()
            && self.is_fast_mode_available()
            && self.fast_mode_intent() == Some(true)
            && Self::is_fast_mode_supported_by_model(&self.model_owned());
        if enabled && self.is_fast_mode_cooldown() {
            return "cooldown";
        }
        if enabled {
            return "on";
        }
        "off"
    }

    /// Whether the beta header was latched by an earlier fast turn.
    fn fast_mode_header_latched(&self) -> bool {
        self.fast_mode_header_latched.load(Ordering::Relaxed)
    }

    /// Legacy `triggerFastModeCooldown()` with its documented floor applied
    /// to the retry-after or default hold (`withRetry.ts:293-300`).
    fn trigger_fast_mode_cooldown(&self, retry_after: Option<Duration>, enabled: bool) {
        if !enabled {
            return;
        }
        let cooldown = retry_after
            .unwrap_or(DEFAULT_FAST_MODE_FALLBACK_HOLD_MS)
            .max(FAST_MODE_MIN_COOLDOWN);
        *self
            .fast_mode_cooldown_until
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Instant::now() + cooldown);
    }

    /// Legacy `retryContext.fastMode = false` after overage, API rejection or
    /// cooldown (`withRetry.ts:280,302,312`).
    fn set_fast_mode_intent(&self, value: bool) {
        *self
            .fast_mode_intent
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(value);
    }

    /// Legacy `options.fallbackModel` (`withRetry.ts:337`): the model the
    /// caller asked to switch to when the counted third consecutive 529
    /// fires. Carried on the client like the query-source tag (one client
    /// per purpose, one fallback per client) and installed into the retry
    /// policy, so the loop can raise the switch in a live run; `None` is
    /// legacy's default and leaves the policy's `model_fallback` unset.
    pub fn with_fallback_model(mut self, fallback: Option<String>) -> Self {
        self.retry.model_fallback = fallback;
        self
    }

    /// Install a signer for a `Signed` auth scheme (Bedrock SigV4, Vertex OAuth).
    ///
    /// [`provider_signer`] resolves the one credential source the environment
    /// offers (a pre-issued bearer token). A caller that has already obtained
    /// short-lived AWS or GCP credentials — legacy does exactly this through the
    /// provider SDKs, `src/services/api/client.ts:196-206` — needs to hand the
    /// transport that signer rather than put a secret in the environment, so this
    /// is the injection seam for both, and for the tests.
    pub fn set_request_signer(&mut self, signer: Arc<dyn RequestSigner>) {
        self.signer = Some(signer);
    }

    /// Rebuild the transport with a different aggregate-response deadline.
    ///
    /// Legacy configures exactly one timeout, from `API_TIMEOUT_MS`, at client
    /// construction; this exists so a caller (and the tests) can exercise a
    /// shorter ceiling without mutating process-global environment. The stored
    /// [`Self::timeout`] is what aggregate requests enforce and timeout errors
    /// report; streaming requests retain their separate idle handling.
    pub fn with_timeout(mut self, timeout: Duration) -> Result<Self> {
        self.http = http_client_with_timeout(timeout, &self.base)?;
        self.timeout = timeout;
        Ok(self)
    }

    /// Arm the streaming idle watchdog with an explicit window, bypassing
    /// `CLAUDE_ENABLE_STREAM_WATCHDOG`.
    ///
    /// The environment is the only thing that arms it in production (legacy is
    /// opt-in, see [`StreamIdleWatchdog::from_env`]); this is the injection seam
    /// for callers that know their own ceiling and for tests, which must not
    /// mutate process-global environment because every other test in this binary
    /// constructs clients in parallel. Passing `None` disables it.
    pub fn with_stream_idle_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.stream_idle = Arc::new(StreamIdleWatchdog::new(timeout));
        self
    }

    /// Enable or disable legacy's streaming-to-non-streaming fallback. It is
    /// ON by default, because legacy's is: a stream that failed after it was
    /// acquired — but before it completed — is re-issued once as a blocking
    /// request on `send` / `send_rich`'s wire, and the blocking answer is
    /// returned as if the stream had completed (`claude.ts:2600-2705`). A
    /// fallback runs at most once per call, never for a user cancel, and only
    /// for the failure class legacy falls back on: errors raised AFTER stream
    /// acquisition, plus a 404 at stream creation (`claude.ts:2720-2790`). A
    /// 400/401/500 at creation is rethrown, exactly as legacy's outer catch
    /// does. Passing `false` restores the strict behaviour for callers and
    /// tests that want the raw stream error.
    ///
    /// Legacy also gates the re-issue on
    /// `CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK` (`claude.ts:2607-2612`):
    /// set, it rethrows even when the fallback is enabled. The env var is read
    /// live at the point of failure, so an operator can turn it off
    /// mid-process.
    pub fn with_nonstreaming_fallback(mut self, enabled: bool) -> Self {
        self.nonstreaming_fallback = enabled;
        self
    }

    /// Whether the non-streaming fallback opt-in is set (see
    /// [`Self::with_nonstreaming_fallback`]).
    pub fn nonstreaming_fallback(&self) -> bool {
        self.nonstreaming_fallback
    }

    /// Pre-seed the consecutive-529 counter with the overload a previous
    /// (streaming) attempt already spent — legacy
    /// `options.initialConsecutive529Errors` (`withRetry.ts:135-141`, armed at
    /// `claude.ts:2697` with `is529Error(streamingError) ? 1 : 0`). Without it
    /// the streaming→non-streaming fallback would get a second full
    /// `MAX_529_RETRIES` budget and total 529s-before-fallback would depend on
    /// which request mode hit the overload.
    ///
    /// One-shot: [`Self::retry_attempts`] takes it at the start of a run, so a
    /// second run on the same client does not inherit a stale count.
    pub fn with_initial_overloads(mut self, overloads: usize) -> Self {
        self.initial_overloads = Arc::new(std::sync::atomic::AtomicUsize::new(overloads));
        self
    }

    /// Arm (not replace) the pre-seed count; see [`Self::with_initial_overloads`].
    fn arm_initial_overloads(&self, overloads: usize) {
        self.initial_overloads
            .store(overloads, std::sync::atomic::Ordering::Relaxed);
    }

    /// What this client's watchdog and stall accounting have done so far.
    ///
    /// Legacy reports the same facts through `logForDebugging` and the inert
    /// `logEvent` telemetry dispatch; this port has neither sink, so this is the
    /// only observable surface for them (see [`StreamIdleStats`]). Accumulated
    /// across every attempt and every request this client has streamed.
    pub fn stream_idle_stats(&self) -> StreamIdleStats {
        *self
            .stream_idle_stats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The watchdog plus counters one streaming attempt reads and writes through.
    /// Both are shared with the client, so the counters a caller reads back
    /// through [`Self::stream_idle_stats`] are the ones the loop updated.
    fn stream_idle_guard(&self) -> StreamIdleGuard {
        StreamIdleGuard::new(
            Arc::clone(&self.stream_idle),
            Arc::clone(&self.stream_idle_stats),
        )
    }

    /// Legacy `X-Claude-Code-Session-Id`, sent with every provider request so
    /// server-side logs can be correlated with one CLI session.
    pub fn set_session_id(&mut self, session_id: impl Into<String>) {
        self.session_id = Some(session_id.into());
    }

    /// The server's `request-id` (or `x-request-id`) from the most recent
    /// response. Legacy uses it to correlate timeouts that carry no body.
    pub fn last_request_id(&self) -> Option<String> {
        self.last_request_id
            .lock()
            .ok()
            .and_then(|request_id| request_id.clone())
    }

    /// Swap the live model. Takes `&self` (not `&mut self`) so a consumer that
    /// holds the client behind `&ApiClient` — `ask_rich`'s turn loop, whose
    /// fallback handler re-issues the turn ONCE (legacy `query.ts:894-949`) —
    /// can perform the swap. The swap is written to the interior override, so
    /// every handle to this client sees it on its next request. Validation
    /// matches legacy: a model name must be nonempty with no whitespace.
    pub fn set_model(&self, model: impl Into<String>) -> Result<()> {
        let model = model.into();
        if model.trim().is_empty() || model.chars().any(char::is_whitespace) {
            bail!("model name must be nonempty and must not contain whitespace");
        }
        // A rejection was negotiated against the previous model id. Its key
        // already includes the model, so the new model is eligible without
        // discarding every other remembered negotiation on this client.
        {
            let previous = self.model_owned();
            self.chat_effort.clear_rejections_for(&previous);
        }
        *self
            .model_override
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(model);
        // A model switch can land on a deployment whose real window was
        // discovered by an earlier process. Prime that cached fact before the
        // caller rebuilds the footer or compaction threshold, otherwise the
        // switch reports the conservative 200k default for a 1M deployment.
        let model = self.model_owned();
        self.prime_cached_deployment_limits(&model);
        self.warm_deployment_limits(&model);
        Ok(())
    }

    pub fn new(settings: Settings) -> Result<Self> {
        let kind = ProviderKind::from_format(settings.api_format);
        Self::new_for_provider(settings, kind)
    }

    /// Build a client for an explicit wire family. `Settings::api_format` still
    /// selects the default; this entry point reaches the providers `ApiFormat`
    /// does not expose yet (Gemini, Bedrock, Vertex).
    pub fn new_for_provider(settings: Settings, kind: ProviderKind) -> Result<Self> {
        let base = base_url(&settings.base_url)?;
        let timeout = request_timeout();
        let http = http_client_with_timeout(timeout, &base)?;
        let signer = provider_signer(kind)?;
        let credential = ClientCredential {
            api_key: settings.api_key.clone(),
            bearer_auth: settings.bearer_auth,
        };
        Ok(Self {
            http,
            settings,
            workspace_root: Arc::new(Mutex::new(None)),
            model_override: Arc::new(Mutex::new(None)),
            kind,
            chat_effort: Arc::new(chat_effort::GatewaySupport::for_client(
                kind,
                base.host_str(),
                base.as_str(),
            )?),
            base,
            signer,
            retry: RetryPolicy::default(),
            timeout,
            stream_idle: Arc::new(StreamIdleWatchdog::from_env()),
            stream_idle_stats: Arc::new(Mutex::new(StreamIdleStats::default())),
            session_id: None,
            last_request_id: Mutex::new(None),
            effort_attempts: Mutex::default(),
            credential: Mutex::new(credential),
            auth_refresh: None,
            // Legacy's fallback is on unless
            // `CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK` is truthy; that
            // environment gate is read at the point of failure, so the flag
            // here carries the default-on half (`claude.ts:2600-2612`).
            nonstreaming_fallback: true,
            initial_overloads: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            // Legacy tags the interactive REPL's requests `repl_main_thread`
            // (`getQuerySourceForREPL()`, `src/utils/promptCategory.ts:36-42`);
            // see [`QUERY_SOURCE_REPL_MAIN_THREAD`]. Every other builder of a
            // client in this tree (`/model` and login rebuilds, the subagent
            // factory) goes through this constructor too, and the callers whose
            // legacy counterpart tags something else override it with
            // [`Self::with_query_source`]. Defaulting it here is what makes the
            // 1h-TTL allowlist (`claude.ts:390-437`) and the foreground-529 gate
            // ([`should_retry_529`]) see a source at all: an untagged client is
            // legacy's `querySource === undefined`, which can never match the
            // allowlist.
            query_source: Some(QUERY_SOURCE_REPL_MAIN_THREAD.to_owned()),
            fast_mode_intent: Mutex::new(None),
            fast_mode_header_latched: AtomicBool::new(false),
            fast_mode_cooldown_until: Mutex::new(None),
            model_catalog_cache: Arc::new(Mutex::new(None)),
        })
    }

    pub fn set_workspace_root(&self, root: &std::path::Path) {
        *self
            .workspace_root
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(root.to_path_buf());
    }

    fn workspace_root(&self) -> Option<std::path::PathBuf> {
        self.workspace_root
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Blocking text request. Only retry before a response is consumed; never replay a stream.
    pub fn send(&self, messages: &[Message]) -> Result<String> {
        self.send_cancelable(messages, &CancellationToken::new())
    }

    /// The plain one-shot send, unchanged in behaviour for every existing
    /// caller: it delegates with [`AuxThinking::Unspecified`], which applies no
    /// temperature rule at all, so the serialized body is byte-identical to the
    /// one this method produced before the aux seam existed.
    pub fn send_cancelable(
        &self,
        messages: &[Message],
        cancel: &CancellationToken,
    ) -> Result<String> {
        self.send_cancelable_aux(messages, cancel, AuxThinking::Unspecified)
    }

    /// The same request as [`Self::send_cancelable`], carrying an explicit
    /// legacy `thinkingConfig` intent for call sites whose legacy counterpart
    /// forces thinking off.
    ///
    /// `Disabled` changes two things on the wire, both of them legacy's SAME
    /// `hasThinking` term: the body gains `temperature: 1` (via
    /// [`apply_aux_temperature`], see [`AuxThinking`]) and — on Anthropic —
    /// loses the `context_management` `clear_thinking` strategy, because
    /// legacy derives that field from `hasThinking` too
    /// (`claude.ts:1639-1643` → `getAPIContextManagement`,
    /// `src/services/compact/apiMicrocompact.ts:78-87`, which returns
    /// `undefined` for a non-ant user with no strategies). It reaches that
    /// outcome by handing `request()` the SAME `RichOptions` shape the rich path
    /// already hands it, so no second implementation of the gate exists and no
    /// retry-layer signature changes. `Unspecified` passes `None`, which is
    /// exactly what this method passed before the seam existed.
    pub fn send_cancelable_aux(
        &self,
        messages: &[Message],
        cancel: &CancellationToken,
        thinking: AuxThinking,
    ) -> Result<String> {
        self.send_cancelable_aux_inner(messages, cancel, thinking, false)
    }

    /// A loss-aware summary must never replace history with a truncated reply.
    pub fn send_complete_cancelable_aux(
        &self,
        messages: &[Message],
        cancel: &CancellationToken,
        thinking: AuxThinking,
    ) -> Result<String> {
        self.send_cancelable_aux_inner(messages, cancel, thinking, true)
    }

    fn send_cancelable_aux_inner(
        &self,
        messages: &[Message],
        cancel: &CancellationToken,
        thinking: AuxThinking,
        require_complete: bool,
    ) -> Result<String> {
        let body = self.body_aux(messages, thinking)?;
        // Only `Disabled` needs to say anything: an absent intent must stay
        // absent (`None`), never become `RichOptions::default()`, whose
        // `thinking_mode: None` resolves to legacy's adaptive default.
        let options = (thinking == AuxThinking::Disabled).then(|| RichOptions {
            thinking_mode: Some("disabled".to_owned()),
            ..RichOptions::default()
        });
        self.send_with_retries(
            body,
            false,
            cancel,
            QueryKind::Auxiliary,
            options.as_ref(),
            None,
            |response, cancel, _source| {
                let text = String::from_utf8(read_response_cancelable(response, cancel)?)
                    .context("provider response body is not UTF-8")?;
                Ok(Attempt::Done(if require_complete {
                    parse_complete_response(self.kind, &text)?
                } else {
                    parse_response(self.kind, &text)?
                }))
            },
        )
    }

    /// SSE is opt-in: caller receives events as frames arrive. No partial answer is
    /// returned as success when the provider closes without a completion marker.
    pub fn stream<F>(
        &self,
        messages: &[Message],
        cancel: &CancellationToken,
        mut emit: F,
    ) -> Result<String>
    where
        F: FnMut(StreamEvent),
    {
        let outcome = self.try_stream(messages, cancel, &mut emit);
        let outcome = match outcome {
            Ok(text) => Ok(text),
            Err(error) if skip_stream_fallback(&error) => Err(error),
            Err(error) => match self.nonstreaming_text_fallback(messages, cancel) {
                Some(Ok(text)) => Ok(text),
                // Same diagnostic rule as `stream_rich`: when recovery fails,
                // keep the original stream error visible instead of replacing
                // it with the fallback's transport failure.
                Some(Err(fallback_error)) => Err(fallback_error.context(format!(
                    "non-streaming fallback failed after stream error: {error}"
                ))),
                None => Err(error),
            },
        };
        if let Err(error) = &outcome {
            emit(StreamEvent::Error(error.to_string()));
        }
        outcome
    }

    /// Legacy `executeNonStreamingRequest` (`claude.ts:2689-2732`) for the
    /// plain text stream: re-issue the request once without `"stream": true`
    /// and return the blocking answer. The stream error arm calls this helper
    /// once, and the blocking request never re-enters it. Return `None` when
    /// disabled by client configuration, the live
    /// `CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK` gate, or cancellation.
    fn nonstreaming_text_fallback(
        &self,
        messages: &[Message],
        cancel: &CancellationToken,
    ) -> Option<Result<String>> {
        if !self.nonstreaming_fallback() || !stream_idle_replay_enabled() {
            return None;
        }
        if cancel.is_cancelled() {
            return None;
        }
        Some((|| {
            let body = self.body(messages, false)?;
            self.send_with_retries(
                body,
                false,
                cancel,
                QueryKind::Auxiliary,
                None,
                None,
                |response, cancel, _source| {
                    let text = String::from_utf8(read_response_cancelable(response, cancel)?)
                        .context("provider response body is not UTF-8")?;
                    Ok(Attempt::Done(parse_response(self.kind, &text)?))
                },
            )
        })())
    }

    fn try_stream<F>(
        &self,
        messages: &[Message],
        cancel: &CancellationToken,
        emit: &mut F,
    ) -> Result<String>
    where
        F: FnMut(StreamEvent),
    {
        let body = self.body(messages, true)?;
        let mut started = false;
        let idle = self.stream_idle_guard();
        self.send_with_retries(body, true, cancel, QueryKind::Auxiliary, None, None, |response, cancel, _source| {
            if !started {
                started = true;
                emit(StreamEvent::Start);
            }
            let mut decoder = FrameSource::for_kind(self.kind);
            let mut state = StreamState::new(self.kind);
            let mut retry_reason = None;
            let read = for_each_response_chunk_cancelable(
                response,
                cancel,
                idle.clone(),
                MAX_PROVIDER_RESPONSE_BYTES,
                |chunk| {
                    for frame in decoder.push(chunk) {
                        let frame = frame?;
                        note_stream_frame_progress(&idle, self.kind, &frame);
                        cancel.check()?;
                        if retry_reason.is_some() {
                            return Ok(ChunkFlow::Stop);
                        }
                        let accepted = self.accept_stream_frame(
                            frame,
                            state.emitted_any_content(),
                            true,
                            |frame| state.accept(&frame, emit),
                        );
                        if let Err(error) = accepted {
                            if !skip_stream_fallback(&error)
                                && !state.emitted_any_content()
                                && is_retryable_stream_error(&error)
                            {
                                retry_reason = Some(error.to_string());
                                return Ok(ChunkFlow::Stop);
                            }
                            return Err(error);
                        }
                        cancel.check()?;
                    }
                    Ok(ChunkFlow::Continue)
                },
            );
            if let Err(error) = read {
                // The idle watchdog is the one hole the whole-request
                // `API_TIMEOUT_MS` cannot cover, and legacy does not treat it as
                // terminal: `claude.ts:2472` throws and the `catch` at `:2542`
                // falls through to `executeNonStreamingRequest`, i.e. the turn is
                // re-issued. This transport has no non-streaming fallback, so the
                // equivalent is the replay `Attempt::Retry` below — but only while
                // nothing has been emitted, the same invariant every other
                // stream-retry path here already holds (replaying after partial
                // output would duplicate it).
                //
                // `CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK` makes legacy rethrow
                // instead of falling back (`claude.ts:2614-2640`), so with it set
                // the abort is terminal and surfaces to the caller.
                if error.downcast_ref::<StreamIdleTimeout>().is_some()
                    && stream_idle_replay_enabled()
                    && !state.emitted_any_content()
                {
                    return Ok(Attempt::Retry(STREAM_IDLE_ABORT_MESSAGE.to_owned()));
                }
                return Err(error);
            }
            if let Some(reason) = retry_reason {
                return Ok(Attempt::Retry(reason));
            }
            cancel.check()?;
            // A `data: [DONE]` tail without its final newline is the one
            // unterminated line that still completes a stream (see
            // `SseDecoder::flush_terminator`). Dispatch it before the
            // completion tests, or a gateway that closes the body right after
            // the terminator turns a complete answer into an error.
            if let Some(frame) = decoder.flush_terminator() {
                self.accept_stream_frame(frame, state.emitted_any_content(), true, |frame| {
                    state.accept(&frame, emit)
                })?;
            }
            // A stream that died before its completion marker and produced no
            // output can be replayed safely.
            if !state.is_complete_at_eof() && !state.emitted_any_content() {
                return Ok(Attempt::Retry(
                    "provider stream closed before completion".into(),
                ));
            }
            // A trailing frame without an empty line is not a committed SSE event.
            if !decoder.is_clean() {
                bail!("incomplete provider SSE frame");
            }
            if !state.is_complete_at_eof() {
                return Err(IncompleteProviderStream.into());
            }
            if state.text.is_empty() {
                bail!(
                    "incomplete or unsupported provider stream: missing completion or text (tool-only/reasoning-only responses are unavailable)"
                );
            }
            emit(StreamEvent::Complete);
            Ok(Attempt::Done(state.text))
        })
    }

    /// Legacy `executeNonStreamingRequest` for the rich stream (same doc as
    /// [`Self::nonstreaming_text_fallback`]): re-issue once without
    /// streaming and return the blocking turn. The history/tool-pairing
    /// transforms `send_rich` applies run here too, using the original history.
    fn nonstreaming_rich_fallback(
        &self,
        messages: &[RichMessage],
        options: &RichOptions,
        cancel: &CancellationToken,
        error: anyhow::Error,
        emit: &mut impl FnMut(RichEvent),
    ) -> Result<ProviderTurn> {
        cancel.check()?;
        if !self.nonstreaming_fallback() || !stream_idle_replay_enabled() {
            return Err(error);
        }
        // Discard the failed attempt's preview and tool queue before dispatch
        // (`claude.ts:2642-2650`). The callback can itself cancel the replay.
        emit(RichEvent::StreamingFallback);
        cancel.check()?;
        self.send_rich_nonstreaming(messages, options, cancel)
            .with_context(|| format!("non-streaming fallback failed after stream error: {error}"))
    }

    fn send_rich_nonstreaming(
        &self,
        messages: &[RichMessage],
        options: &RichOptions,
        cancel: &CancellationToken,
    ) -> Result<ProviderTurn> {
        let messages = prepare_rich_messages(messages)?;
        let workspace_root = self.workspace_root();
        let body = self.rich_request_body(&messages, options, false)?;
        self.send_with_retries(
            body,
            false,
            cancel,
            QueryKind::StreamFallback,
            Some(options),
            None,
            |response, cancel, source| {
                let text = String::from_utf8(read_response_cancelable(response, cancel)?)
                    .context("provider response body is not UTF-8")?;
                let value: Value =
                    serde_json::from_str(&text).context("provider returned invalid JSON")?;
                let mut turn = adapter_for(self.kind).turn(&value, workspace_root.as_deref())?;
                if let Some(source) = source {
                    responses_reasoning::bind_turn(&mut turn, source)?;
                }
                cancel.check()?;
                Ok(Attempt::Done(turn))
            },
        )
    }

    /// Request one normalized provider turn. Tool calls are returned, never executed here.
    pub fn send_rich(
        &self,
        messages: &[RichMessage],
        options: &RichOptions,
        cancel: &CancellationToken,
    ) -> Result<ProviderTurn> {
        self.send_rich_inner(messages, options, cancel, None)
    }

    /// Observe SSE text and reasoning until the authoritative turn arrives.
    /// `StreamingFallback` invalidates a transient Chat preview after an early EOF.
    /// Tool calls are only returned in the completed turn.
    pub(crate) fn send_rich_observing(
        &self,
        messages: &[RichMessage],
        options: &RichOptions,
        cancel: &CancellationToken,
        mut observe: impl FnMut(RichEvent),
    ) -> Result<ProviderTurn> {
        let mut saw_tool = false;
        let result = self.send_rich_inner(
            messages,
            options,
            cancel,
            Some(&mut |event| match event {
                RichEvent::ToolUseDelta { .. } => saw_tool = true,
                RichEvent::Text(_)
                | RichEvent::Reasoning(_)
                | RichEvent::ReasoningSummary(_)
                | RichEvent::Usage(_) => observe(event),
                _ => {}
            }),
        );
        let Err(error) = result else { return result };
        cancel.check()?;
        if self.kind != ProviderKind::OpenAiChat
            || !IncompleteProviderStream::is(&error)
            || saw_tool
        {
            return Err(error);
        }
        self.nonstreaming_rich_fallback(messages, options, cancel, error, &mut observe)
    }

    fn send_rich_inner(
        &self,
        messages: &[RichMessage],
        options: &RichOptions,
        cancel: &CancellationToken,
        mut observe: Option<&mut dyn FnMut(RichEvent)>,
    ) -> Result<ProviderTurn> {
        // Legacy `normalizeMessagesForAPI` (`src/utils/messages.ts:1989`),
        // `normalizeToolInputForAPI` (`:2209-2228`), and `ensureToolResultPairing`
        // (`src/services/api/claude.ts:1307`) run inside the request function via
        // `prepare_rich_messages` so every provider sees the same wire shape while
        // clean histories stay borrowed with zero copies.
        let messages = prepare_rich_messages(messages)?;
        let workspace_root = self.workspace_root();
        // Legacy never issues a non-streaming PRIMARY request: every
        // `queryModel` call goes through `client.messages.stream`, so the body
        // always carries `stream:true` and the response is SSE
        // (`src/services/api/claude.ts:1711-1730`, PROTO-001). This blocking
        // entry point keeps its "return the finished turn" API, but it must
        // speak the same wire. The response reader below accepts both framings:
        // SSE (what legacy's provider sends) and a JSON message (compat
        // gateways and the existing non-streaming fixtures).
        let body = self.rich_request_body(&messages, options, true)?;
        self.send_with_retries(
            body,
            true,
            cancel,
            QueryKind::Agentic,
            Some(options),
            None,
            |response, cancel, source| match &mut observe {
                Some(observer) => self.blocking_rich_turn(
                    response,
                    cancel,
                    Some(&mut **observer),
                    source,
                    workspace_root.as_deref(),
                ),
                None => self.blocking_rich_turn(
                    response,
                    cancel,
                    None,
                    source,
                    workspace_root.as_deref(),
                ),
            },
        )
    }

    /// Read one rich response, accepting SSE and compatibility JSON.
    /// Always decode declared streams incrementally so only complete events
    /// reset the idle watchdog, even when the caller wants just the final turn.
    ///
    /// Legacy's non-streaming fallback (`executeNonStreamingRequest`,
    /// `claude.ts:2650-2705`) is the only path that asks for a JSON body, and
    /// it builds `stream:false` explicitly — this reader is not used there. A
    /// provider that answers a `stream:true` request with JSON is out of
    /// contract, but accepting it keeps the port usable against the compat
    /// gateways this fork exists for, and no request bytes change because of
    /// the tolerance.
    fn blocking_rich_turn(
        &self,
        response: ProviderResponse,
        cancel: &CancellationToken,
        mut observe: Option<&mut dyn FnMut(RichEvent)>,
        source: Option<&ResponsesReasoningSource>,
        workspace_root: Option<&std::path::Path>,
    ) -> Result<Attempt<ProviderTurn>> {
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let declared_stream = content_type.contains("text/event-stream")
            || content_type.contains("application/vnd.amazon.eventstream");
        let mut decoder = FrameSource::for_kind(self.kind);
        let mut state = providers::RichStream::for_workspace(self.kind, workspace_root.as_deref())
            .without_early_tools();
        let mut emit = |event| {
            // Also track tool deltas in buffered SSE from gateways that sent no
            // stream content type. Those requests must never be replayed on EOF.
            if let Some(observer) = observe.as_mut()
                && (declared_stream || matches!(event, RichEvent::ToolUseDelta { .. }))
            {
                observer(event);
            }
        };
        if declared_stream {
            let idle = self.stream_idle_guard();
            let read = for_each_response_chunk_cancelable(
                response,
                cancel,
                idle.clone(),
                MAX_PROVIDER_RESPONSE_BYTES,
                |chunk| {
                    for frame in decoder.push(chunk) {
                        let frame = frame?;
                        cancel.check()?;
                        note_stream_frame_progress(&idle, self.kind, &frame);
                        self.accept_stream_frame(
                            frame,
                            state.emitted_any_content(),
                            false,
                            |frame| state.accept(frame, &mut emit),
                        )?;
                    }
                    Ok(ChunkFlow::Continue)
                },
            );
            if let Err(error) = read {
                cancel.check()?;
                return Err(state.tool_argument_error().map_or(error, Into::into));
            }
        } else {
            let bytes = read_response_cancelable(response, cancel)?;
            let looks_sse = bytes.starts_with(b"event:") || bytes.starts_with(b"data:");
            if !looks_sse {
                let text =
                    String::from_utf8(bytes).context("provider response body is not UTF-8")?;
                let value: Value =
                    serde_json::from_str(&text).context("provider returned invalid JSON")?;
                let mut turn = adapter_for(self.kind).turn(&value, workspace_root.as_deref())?;
                if let Some(source) = source {
                    responses_reasoning::bind_turn(&mut turn, source)?;
                }
                cancel.check()?;
                return Ok(Attempt::Done(turn));
            }
            for frame in decoder.push(&bytes) {
                let frame =
                    frame.map_err(|error| state.tool_argument_error().map_or(error, Into::into))?;
                cancel.check()?;
                let accepted =
                    self.accept_stream_frame(frame, state.emitted_any_content(), false, |frame| {
                        state.accept(frame, &mut emit)
                    });
                if let Err(error) = accepted {
                    cancel.check()?;
                    return Err(state.tool_argument_error().map_or(error, Into::into));
                }
            }
        }
        cancel.check()?;
        if let Some(frame) = decoder.flush_terminator() {
            // Same EOF rule as `try_stream`: an unterminated `[DONE]` is the
            // only trailing line that is dispatched instead of being treated as
            // a truncated event.
            cancel.check()?;
            self.accept_stream_frame(frame, state.emitted_any_content(), false, |frame| {
                state.accept(frame, &mut emit)
            })?;
        }
        if !decoder.is_clean() {
            if let Some(arguments) = state.tool_argument_error() {
                return Err(arguments.into());
            }
            bail!("incomplete provider SSE frame");
        }
        if !state.is_complete() && !state.emitted_any_content() {
            // Nothing was displayed, so retrying cannot replay visible text.
            // Otherwise finish() rejects a partial turn without replaying it.
            return Ok(Attempt::Retry(
                "provider stream closed before completion".into(),
            ));
        }
        let mut turn = state.finish()?;
        if let Some(source) = source {
            responses_reasoning::bind_turn(&mut turn, source)?;
        }
        cancel.check()?;
        Ok(Attempt::Done(turn))
    }

    /// Emits normalized incremental events. An error after partial output emits `Error`,
    /// and no `Complete`; the caller must not commit a partial answer as successful.
    pub fn stream_rich<F>(
        &self,
        messages: &[RichMessage],
        options: &RichOptions,
        cancel: &CancellationToken,
        emit: F,
    ) -> Result<ProviderTurn>
    where
        F: FnMut(RichEvent),
    {
        self.stream_rich_with_admission_state(messages, options, cancel, None, emit)
    }

    /// Stream a rich provider turn while allowing the tool driver to tell the
    /// transport when a tool has actually been admitted. Once that happens,
    /// retry and fallback would replay a request whose side effects may already
    /// be running, so the caller must settle that batch against this response.
    pub(crate) fn stream_rich_with_tool_admission<F>(
        &self,
        messages: &[RichMessage],
        options: &RichOptions,
        cancel: &CancellationToken,
        tool_admitted: &std::sync::atomic::AtomicBool,
        emit: F,
    ) -> Result<ProviderTurn>
    where
        F: FnMut(RichEvent),
    {
        self.stream_rich_with_admission_state(messages, options, cancel, Some(tool_admitted), emit)
    }

    fn stream_rich_with_admission_state<F>(
        &self,
        messages: &[RichMessage],
        options: &RichOptions,
        cancel: &CancellationToken,
        tool_admitted: Option<&std::sync::atomic::AtomicBool>,
        mut emit: F,
    ) -> Result<ProviderTurn>
    where
        F: FnMut(RichEvent),
    {
        let outcome = self.try_stream_rich(messages, options, cancel, tool_admitted, &mut emit);
        let outcome = match outcome {
            Ok(turn) => Ok(turn),
            Err(error) if skip_stream_fallback(&error) => Err(error),
            Err(error)
                if tool_admitted.is_some_and(|admitted| {
                    admitted.load(std::sync::atomic::Ordering::Acquire)
                }) =>
            {
                Err(error)
            }
            Err(error) => {
                // Legacy seeds the non-streaming retry with
                // `initialConsecutive529Errors: is529Error(streamingError) ? 1 : 0`
                // (`claude.ts:2697`), so an overload that died mid-stream still
                // counts against the same `MAX_529_RETRIES` budget. Rust's
                // streaming 529 arrives either as a live `ProviderError` or as
                // the stream's retry text, so both spellings are checked.
                if stream_error_is_overload(&error) {
                    self.arm_initial_overloads(1);
                }
                // Legacy has exactly two fallback triggers: an error thrown
                // while ITERATING an acquired stream (`claude.ts:2600-2705`),
                // and a 404 from stream creation (`:2720-2790`). A 400/401/500
                // from creation reaches the outer catch and is rethrown, so it
                // must not be re-issued here. `StreamIterationFailure` marks
                // the first class; `ProviderError.status == 404` the second.
                let iteration_failure = is_stream_iteration_failure(&error);
                let missing_stream_endpoint = error
                    .downcast_ref::<ProviderError>()
                    .is_some_and(|failure| failure.status == 404);
                if (iteration_failure || missing_stream_endpoint)
                    && !stream_error_is_overload(&error)
                {
                    self.nonstreaming_rich_fallback(messages, options, cancel, error, &mut emit)
                } else {
                    Err(error)
                }
            }
        };
        if let Err(error) = &outcome {
            emit(RichEvent::Error(error.to_string()));
        }
        outcome
    }

    fn complete_rich_response(
        &self,
        mut turn: ProviderTurn,
        source: Option<&ResponsesReasoningSource>,
        streamed: Option<&std::collections::BTreeSet<String>>,
        cancel: &CancellationToken,
        emit: &mut impl FnMut(RichEvent),
    ) -> Result<Attempt<ProviderTurn>> {
        if let Some(source) = source {
            responses_reasoning::bind_turn(&mut turn, source)?;
            turn.redact_responses_diagnostics();
        }
        cancel.check()?;
        if streamed.is_none() {
            if let Some(id) = &turn.message_id {
                emit(RichEvent::MessageId(id.clone()));
                cancel.check()?;
            }
            let mut first_token = false;
            for block in &turn.content {
                let event = match block {
                    ContentBlock::Text(text) if !text.is_empty() => {
                        Some(RichEvent::Text(text.clone()))
                    }
                    ContentBlock::Reasoning(text) if !text.is_empty() => {
                        Some(RichEvent::Reasoning(text.clone()))
                    }
                    ContentBlock::Thinking { thinking, .. } if !thinking.is_empty() => {
                        Some(RichEvent::Reasoning(thinking.clone()))
                    }
                    ContentBlock::ResponsesReasoning(item) => {
                        let summary = item.summary_text();
                        (!summary.is_empty()).then_some(RichEvent::ReasoningSummary(summary))
                    }
                    _ => None,
                };
                if let Some(event) = event {
                    if !first_token {
                        first_token = true;
                        emit(RichEvent::FirstToken);
                        cancel.check()?;
                    }
                    emit(event);
                    cancel.check()?;
                }
            }
            if !first_token && !turn.tool_calls.is_empty() && turn.status == TurnStatus::Completed {
                emit(RichEvent::FirstToken);
                cancel.check()?;
            }
            if let Some(usage) = &turn.usage {
                emit(RichEvent::Usage(usage.clone()));
                cancel.check()?;
            }
            if let Some(reason) = &turn.stop_reason {
                emit(RichEvent::StopReason(reason.clone()));
                cancel.check()?;
            }
        }
        match &turn.status {
            TurnStatus::Completed => {
                for call in &turn.tool_calls {
                    if !streamed.is_some_and(|ids| ids.contains(&call.id)) {
                        emit(RichEvent::ToolUse(call.clone()));
                        cancel.check()?;
                    }
                }
                emit(RichEvent::Complete(turn.clone()));
                cancel.check()?;
            }
            TurnStatus::Failed(reason) | TurnStatus::Incomplete(reason) => {
                emit(RichEvent::Error(reason.clone()));
            }
            TurnStatus::TruncatedToolBatch => {
                emit(RichEvent::Error(TRUNCATED_TOOL_BATCH.into()));
            }
            TurnStatus::Cancelled => {
                emit(RichEvent::Error("provider request cancelled".into()));
            }
        }
        Ok(Attempt::Done(turn))
    }

    fn try_stream_rich(
        &self,
        messages: &[RichMessage],
        options: &RichOptions,
        cancel: &CancellationToken,
        tool_admitted: Option<&std::sync::atomic::AtomicBool>,
        emit: &mut impl FnMut(RichEvent),
    ) -> Result<ProviderTurn> {
        let workspace_root = self.workspace_root();
        let messages = prepare_rich_messages(messages)?;
        let body = self.rich_request_body(&messages, options, true)?;
        let mut started = false;
        let mut sse_iteration = false;
        let idle = self.stream_idle_guard();
        let outcome = self.send_with_retries(
            body,
            true,
            cancel,
            QueryKind::Agentic,
            Some(options),
            tool_admitted,
            |response, cancel, source| {
                if !started {
                    started = true;
                    emit(RichEvent::Start);
                }
                sse_iteration = !response
                    .headers()
                    .get("content-type")
                    .and_then(|value| value.to_str().ok())
                    .is_some_and(is_json_response_content_type);
                if !sse_iteration {
                    let bytes = read_response_cancelable(response, cancel)?;
                    let value: Value =
                        serde_json::from_slice(&bytes).context("provider returned invalid JSON")?;
                    let turn = adapter_for(self.kind).turn(&value, workspace_root.as_deref())?;
                    return self.complete_rich_response(turn, source, None, cancel, emit);
                }
                let mut decoder = FrameSource::for_kind(self.kind);
                let mut state =
                    providers::RichStream::for_workspace(self.kind, workspace_root.as_deref());
                let mut retry_reason = None;
                let read = for_each_response_chunk_cancelable(
                    response,
                    cancel,
                    idle.clone(),
                    MAX_PROVIDER_RESPONSE_BYTES,
                    |chunk| {
                        for frame in decoder.push(chunk) {
                            let frame = frame?;
                            note_stream_frame_progress(&idle, self.kind, &frame);
                            cancel.check()?;
                            if retry_reason.is_some() {
                                return Ok(ChunkFlow::Stop);
                            }
                            // The frame — name and data together — goes to
                            // `RichStream::accept` whole. Round 81 resolved the
                            // name at this seam because `accept` took only the
                            // data string; it now takes the [`SseFrame`], so
                            // `SseFrame::classify` is applied inside and the two
                            // readers (`StreamState`, `RichStream`) share one
                            // rule instead of two call sites of it.
                            let accepted = self.accept_stream_frame(
                                frame,
                                state.emitted_any_content(),
                                true,
                                |frame| state.accept(frame, emit),
                            );
                            if let Err(error) = accepted {
                                if !skip_stream_fallback(&error)
                                    && !state.emitted_any_content()
                                    && is_retryable_stream_error(&error)
                                {
                                    retry_reason = Some(error.to_string());
                                    return Ok(ChunkFlow::Stop);
                                }
                                return Err(error);
                            }
                            cancel.check()?;
                        }
                        Ok(ChunkFlow::Continue)
                    },
                );
                if let Err(error) = read {
                    cancel.check()?;
                    if let Some(arguments) = state.tool_argument_error() {
                        return Err(arguments.into());
                    }
                    // Same failure-mode decision as `try_stream`: the watchdog
                    // abort replays while nothing has been emitted, and is
                    // terminal when the non-streaming fallback is disabled.
                    if error.downcast_ref::<StreamIdleTimeout>().is_some()
                        && stream_idle_replay_enabled()
                        && !state.emitted_any_content()
                    {
                        return Ok(Attempt::Retry(STREAM_IDLE_ABORT_MESSAGE.to_owned()));
                    }
                    return Err(error);
                }
                if let Some(reason) = retry_reason {
                    return Ok(Attempt::Retry(reason));
                }
                cancel.check()?;
                if let Some(frame) = decoder.flush_terminator() {
                    // Same EOF rule as `try_stream`/`send_rich_inner`.
                    self.accept_stream_frame(frame, state.emitted_any_content(), true, |frame| {
                        state.accept(frame, emit)
                    })?;
                }
                if !state.is_complete() && !state.emitted_any_content() {
                    return Ok(Attempt::Retry(
                        "provider stream closed before completion".into(),
                    ));
                }
                if !decoder.is_clean() {
                    if let Some(arguments) = state.tool_argument_error() {
                        return Err(arguments.into());
                    }
                    bail!("incomplete provider SSE frame");
                }
                // Blocks already emitted at `content_block_stop` (the
                // Anthropic-shaped wires) must not be emitted again here.
                let streamed = state.streamed_tool_ids().clone();
                self.complete_rich_response(state.finish()?, source, Some(&streamed), cancel, emit)
            },
        );
        match outcome {
            Err(error) if sse_iteration && !skip_stream_fallback(&error) => {
                Err(StreamIterationFailure(error).into())
            }
            other => other,
        }
    }

    /// One provider request with legacy retry semantics, plus the accounting a
    /// legacy client performs around every request
    /// (`src/services/api/logging.ts:688`). `consume` runs only on a successful
    /// HTTP response; it may ask for another attempt when a stream failed
    /// before producing any output.
    ///
    /// Rich queries and their non-streaming fallback use legacy's agentic
    /// beta list. Only the fallback starts a new retry loop for a prior POST.
    fn send_with_retries<T>(
        &self,
        body: Value,
        stream: bool,
        cancel: &CancellationToken,
        query: QueryKind,
        thinking: Option<&RichOptions>,
        tool_admitted: Option<&std::sync::atomic::AtomicBool>,
        consume: impl FnMut(
            ProviderResponse,
            &CancellationToken,
            Option<&ResponsesReasoningSource>,
        ) -> Result<Attempt<T>>,
    ) -> Result<T>
    where
        T: Accounted,
    {
        let mut timing = RequestTiming::default();
        let outcome = self.retry_attempts(
            body,
            stream,
            cancel,
            query,
            thinking,
            tool_admitted,
            &mut timing,
            consume,
        );
        // Legacy records duration on both the success and the error path
        // (`src/services/api/logging.ts:688` is reached from logAPISuccess and
        // logAPIError alike), but only after it has armed its timers — a
        // request that never reached the transport contributes nothing.
        if timing.dispatched {
            ProviderAccounting::record(
                timing.run_started.elapsed(),
                timing.attempt_started.elapsed(),
                &timing.dispatch,
                outcome
                    .as_ref()
                    .ok()
                    .and_then(Accounted::accounted_usage)
                    .as_ref(),
            );
        }
        if self.kind == ProviderKind::OpenAiResponses
            && query != QueryKind::Auxiliary
            && timing.dispatched
        {
            outcome
                .map(|mut value| {
                    value.redact_responses_diagnostics();
                    value
                })
                .map_err(redact_responses_error)
        } else {
            outcome
        }
    }

    /// One provider request with legacy retry semantics. `consume` runs only on
    /// a successful HTTP response; it may ask for another attempt when a stream
    /// failed before producing any output. Accounting is the caller's job: see
    /// [`Self::send_with_retries`].
    fn retry_attempts<T>(
        &self,
        mut body: Value,
        stream: bool,
        cancel: &CancellationToken,
        query: QueryKind,
        thinking: Option<&RichOptions>,
        tool_admitted: Option<&std::sync::atomic::AtomicBool>,
        timing: &mut RequestTiming,
        mut consume: impl FnMut(
            ProviderResponse,
            &CancellationToken,
            Option<&ResponsesReasoningSource>,
        ) -> Result<Attempt<T>>,
    ) -> Result<T> {
        // Only static classifications can reach the public diagnostics. The
        // internal last_reason can contain arbitrary provider messages.
        let mut retry_reason = (query == QueryKind::StreamFallback).then_some("stream_fallback");
        let mut last_reason = None;
        let mut overloads = self
            .initial_overloads
            .swap(0, std::sync::atomic::Ordering::Relaxed);
        // One replay for a retryable stream reset: an upstream that drops a
        // long generation can often serve the retry, and a reset loop should
        // surface the provider error instead of hammering it.
        let mut stream_resets = 0usize;
        // Legacy `retryContext.maxTokensOverride` (`withRetry.ts:124`, set at
        // `:416`): the lowered ceiling a `max_tokens` context-overflow 400 asks
        // the next attempt to use. Cleared only by a success.
        let mut max_tokens_override: Option<u32> = None;
        // Set when the override came from a provider "output allowance too
        // large" rejection. The context-overflow adjustment must never RAISE
        // that value back into a cap the provider just rejected.
        let mut output_cap_lowered = false;
        // One credential refresh per request run. See the non-success branch.
        let mut credential_retry_used = false;
        // Legacy arms `startIncludingRetries` once, immediately before the first
        // SDK call (`src/services/api/claude.ts:1511-1512`), and re-arms `start`
        // per attempt (`:1795`). Arming here — not in the caller — keeps the
        // timers honest: a request that never reaches the transport still has a
        // real run window, and one that fails before dispatch has a zero-length
        // one which `dispatched` then suppresses.
        timing.run_started = Instant::now();
        let mut attempts = 0..=self.retry.max_retries;
        let mut same_attempt = None;
        let mut downgraded = None;
        let mut effort_replay_used = false;
        let mut negotiated_effort = None;
        // Negotiate only a level generated by us, and remember the *wire* model.
        // A custom budget is independent and survives both toggle-only and a retry.
        let extra = extra_body_params(&[]);
        let active_model = self.model_owned();
        // The cap the adapter put on the first request. The output-cap
        // recovery compares a rejected body against this choice: rebuilding
        // the effort from the wire body sees a stripped field for known
        // non-reasoning models and would misclassify the cap as caller-owned.
        let initial_output_limit = thinking
            .map(|options| self.output_token_limit(options))
            .unwrap_or_else(|| self.output_token_limit_for(&active_model, None));
        // An operator-pinned wire model would override the backup on the next POST too.
        let fallback = self
            .distinct_fallback(&active_model)
            .filter(|_| body.get("model").is_none() || !extra.contains_key("model"));
        while let Some(attempt) = same_attempt.take().or_else(|| attempts.next()) {
            cancel.check()?;
            let was_fast_mode_active = self.is_fast_mode_active();
            let (request, response_source, attempted_effort, dispatch) = self.request_with_source(
                downgraded.as_mut().unwrap_or(&mut body),
                stream,
                query != QueryKind::Auxiliary,
                thinking,
                max_tokens_override,
            )?;
            // From here on the request is real: even a cancellation or a
            // connection failure spent wall-clock time against the provider,
            // which is what legacy bills (`logAPIError` records duration for an
            // aborted request too, `src/services/api/claude.ts:2858-2864`).
            timing.dispatch = dispatch;
            timing.dispatched = true;
            timing.attempt_started = Instant::now();
            let response_deadline = if stream {
                crate::transport_deadline::BlockingResponseDeadline::StreamingIdle
            } else {
                crate::transport_deadline::BlockingResponseDeadline::Aggregate(self.timeout)
            };
            let effort = timing.dispatch.effort.take();
            let reason = retry_reason.take();
            let sent = send_request_observing_dispatch(request, cancel, response_deadline, || {
                if let Some(mut attempt) = effort {
                    attempt.retry_reason = reason;
                    self.record_effort_attempt(attempt);
                }
            })?;
            let response = match sent {
                Ok(response) => response,
                Err(error)
                    if attempt < self.retry.max_retries
                        && request_error_kind(&error).retryable() =>
                {
                    retry_reason = Some("transport");
                    cancellable_wait(self.retry.delay(attempt + 1), cancel)?;
                    continue;
                }
                Err(error) => return Err(transport_error(error, self.timeout)),
            };
            self.capture_request_id(response.headers());
            if response.status().as_u16() == 529 && !should_retry_529(self.query_source()) {
                return Err(self.status_error(response, cancel)?.into());
            }
            // Fast-mode fallback (`withRetry.ts:261-314`) precedes both the
            // 529 counter and ordinary retry delay. `wasFastModeActive` was
            // fixed for this attempt inside `request()`, and early returns
            // use the same whole-second `get_retry_after_ms` semantics.
            if was_fast_mode_active
                && (response.status().as_u16() == 429 || response.status().as_u16() == 529)
            {
                let overage_reason = response
                    .headers()
                    .get("anthropic-ratelimit-unified-overage-disabled-reason")
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned);
                if overage_reason.is_some() {
                    drop(response);
                    self.set_fast_mode_intent(false);
                    retry_reason = Some("fast_mode_disabled");
                    continue;
                }
                let retry_after = get_retry_after_ms(response.headers());
                if let Some(delay) = retry_after {
                    if delay < FAST_MODE_SHORT_RETRY_THRESHOLD {
                        drop(response);
                        retry_reason = Some("fast_mode_rate_limit");
                        cancellable_wait(delay, cancel)?;
                        continue;
                    }
                }
                drop(response);
                self.trigger_fast_mode_cooldown(retry_after, self.is_fast_mode_enabled());
                if self.is_fast_mode_enabled() {
                    self.set_fast_mode_intent(false);
                }
                retry_reason = Some("fast_mode_cooldown");
                continue;
            }
            if was_fast_mode_active && response.status().as_u16() == 400 {
                let rejected = response
                    .headers()
                    .get("x-fast-mode-error")
                    .and_then(|value| value.to_str().ok())
                    .is_some_and(|value| value == "not-enabled");
                if rejected {
                    drop(response);
                    self.set_fast_mode_intent(false);
                    retry_reason = Some("fast_mode_disabled");
                    continue;
                }
            }
            if response.status().as_u16() == 529 {
                cancel.check()?;
                if let Some(overload) =
                    self.counted_overload(&mut overloads, &active_model, fallback)
                {
                    if overload.model_fallback().is_some() {
                        return Err(overload.into());
                    }
                    return Err(self.status_error(response, cancel)?.into());
                }
            }
            // NO reset here, deliberately. Legacy's `consecutive529Errors` is
            // initialised once (`withRetry.ts:186`, `options.initialConsecutive529Errors ?? 0`)
            // and only ever INCREMENTED (`:334`); the file contains no write that
            // lowers it. This loop used to zero the counter on every non-529
            // attempt, which silently broke "consecutive" in one direction: a
            // response whose HEADERS are 200 but whose stream then reports an
            // overload (`is529Error`'s text spelling, `:610-621`) reset the count
            // on the way in, so the third counted overload could never arrive and
            // the repeated-529 gate never fired for a streamed cascade. Found by
            // lane r101-fallbackmodel while testing the fallback switch; it is a
            // correctness bug independent of that flag.
            let status_retry =
                self.plan_status_retry(response.status(), response.headers(), attempt);
            let inspect_reasoning_limit = response.status() == StatusCode::BAD_GATEWAY
                && matches!(
                    self.kind,
                    ProviderKind::OpenAiChat | ProviderKind::OpenAiResponses
                );
            if !inspect_reasoning_limit && let Some(delay) = status_retry {
                retry_reason = Some(match response.status().as_u16() {
                    429 => "rate_limit",
                    529 => "overloaded",
                    _ => "http_status",
                });
                // Consume and discard the unsuccessful response before waiting/retrying.
                drop(response);
                cancellable_wait(delay, cancel)?;
                continue;
            }
            if !response.status().is_success() {
                // Legacy's `max_tokens` context-overflow adjustment
                // (`withRetry.ts:384-427`) sits ABOVE the `shouldRetry` verdict
                // at `:379`, so it fires on a 400 that `shouldRetry` would
                // otherwise reject.
                let failure = self.error_with_context_overflow(
                    response,
                    cancel,
                    attempted_effort
                        .as_ref()
                        .map(|effort| effort.level.as_str()),
                );
                let ApiErrorDetails {
                    error,
                    overflow,
                    effort_rejection,
                    output_rejection,
                } = match failure {
                    Ok(failure) => failure,
                    Err(read_error) => {
                        cancel.check()?;
                        if inspect_reasoning_limit && let Some(delay) = status_retry {
                            retry_reason = Some("http_status");
                            cancellable_wait(delay, cancel)?;
                            continue;
                        }
                        return Err(read_error);
                    }
                };
                // A gateway that rejects the requested output allowance is
                // recoverable even though a plain 400 is not. This sits above
                // the context-overflow branch because the OpenAI spelling of
                // the rejection also mentions `maximum context length`, which
                // the overflow parser accepts; lowering to the window would
                // repeat the same rejection. One lowering per request run.
                if let Some(rejection) = output_rejection.as_ref()
                    && attempt < self.retry.max_retries
                    && let Some(next) = self.too_large_output_limit(
                        &active_model,
                        &body,
                        &extra,
                        initial_output_limit,
                        max_tokens_override,
                        rejection,
                        cancel,
                    )
                {
                    // The same 400 can reject the output allowance and publish
                    // the context window. The output-derived value alone may
                    // still be larger than the remaining window (the fixed 8k
                    // fallback is, whenever input leaves less), and the second
                    // rejection would terminate because `previous_override` is
                    // now set. Bound it by the overflow adjustment instead.
                    let next = if let Some(overflow) = overflow.as_ref() {
                        let Some(window_limit) =
                            self.context_overflow_output_limit(overflow, &active_model, thinking)
                        else {
                            return Err(error.into());
                        };
                        next.min(window_limit)
                    } else {
                        next
                    };
                    cancel.check()?;
                    last_reason = Some(format!("provider output allowance lowered -> {next}"));
                    max_tokens_override = Some(next);
                    output_cap_lowered = true;
                    retry_reason = Some("output_limit_lowered");
                    continue;
                }
                // The 400/422 was this class but no safe lowering is left
                // (already retried once, an explicit ceiling, or the cap is at
                // the floor). The overflow parser accepts some of the same
                // sentences and would RAISE the cap the provider just
                // rejected, so surface the original error instead.
                if output_rejection.is_some() {
                    return Err(error.into());
                }
                if let Some(delay) = status_retry {
                    if inspect_reasoning_limit
                        && let Some(limit) = exhausted_reasoning_limit(&error.message)
                    {
                        let next = self.reasoning_retry_output_limit(
                            &active_model,
                            limit,
                            &body,
                            max_tokens_override,
                            &extra,
                            cancel,
                        );
                        cancel.check()?;
                        let Some(next) = next else {
                            return Err(error.into());
                        };
                        // Retry this HTTP request only. Already executed tool calls
                        // and their results stay in the original message history.
                        max_tokens_override = Some(next);
                        retry_reason = Some("reasoning_limit");
                    } else {
                        retry_reason = Some("http_status");
                    }
                    cancellable_wait(delay, cancel)?;
                    continue;
                }
                if let Some(rejection) = effort_rejection
                    && !effort_replay_used
                    && !chat_effort::effort_pinned(self.kind, &extra)
                    && let Some(field) = chat_effort::effort_field(self.kind)
                {
                    let mut compatible = body.clone();
                    merge_extra_body_params(&mut compatible, &extra);
                    self.apply_cached_effort(&mut compatible, &extra);
                    if rejection.apply(&mut compatible, field) {
                        effort_replay_used = true;
                        // Remember only after a successful response. Collapse a
                        // previous cached mapping into this request's original
                        // selected wire value instead of losing its source.
                        let learned = match rejection {
                            chat_effort::EffortRejection::LevelAs {
                                rejected,
                                alternative,
                            } => {
                                let rejected = chat_effort::effort_value(&body, field)
                                    .and_then(chat_effort::named_level)
                                    .unwrap_or(rejected);
                                chat_effort::EffortRejection::LevelAs {
                                    rejected,
                                    alternative,
                                }
                            }
                            other => other,
                        };
                        negotiated_effort = attempted_effort
                            .as_ref()
                            .map(|effort| (effort.model.clone(), learned));
                        downgraded = Some(compatible);
                        retry_reason = Some(if rejection.removes_level() {
                            "effort_removed"
                        } else {
                            "effort_downgraded"
                        });
                        match rejection {
                            chat_effort::EffortRejection::Field
                            | chat_effort::EffortRejection::Parent => eprintln!(
                                "codeness: provider rejected {field}; retrying without the level"
                            ),
                            chat_effort::EffortRejection::LevelAs {
                                rejected,
                                alternative,
                            } => eprintln!(
                                "codeness: provider rejected {rejected} effort; retrying with {alternative}"
                            ),
                        }
                        same_attempt = Some(attempt);
                        continue;
                    }
                }
                if let Some(overflow) = overflow {
                    // Re-derive the budget from the new ceiling. The adapter
                    // already clamps generated budgets against the old
                    // `max_tokens`; carrying that clamped wire value as a
                    // "fixed" budget keeps the retry pinned to the old cap.
                    // An operator-pinned budget lives in `extra` and is still
                    // honoured by `request()` on the next attempt.
                    match self.context_overflow_output_limit(&overflow, &active_model, thinking) {
                        // A cap this run already lowered must not be raised
                        // back by the overflow arithmetic: the provider would
                        // reject it again, and the retry budget is better spent
                        // surfacing the real error.
                        Some(adjusted)
                            if output_cap_lowered
                                && max_tokens_override
                                    .is_some_and(|current| adjusted >= current) =>
                        {
                            return Err(error.into());
                        }
                        Some(adjusted) => {
                            max_tokens_override = Some(adjusted);
                            last_reason =
                                Some(format!("max_tokens context overflow -> {adjusted}"));
                            retry_reason = Some("context_overflow");
                            continue;
                        }
                        // Legacy logs the floor breach and rethrows the
                        // ORIGINAL error (`:399-405`).
                        None => return Err(error.into()),
                    }
                }
                // Legacy `handleAwsCredentialError || handleGcpCredentialError`
                // (`withRetry.ts:374-382`) sits above the refresh below and
                // above `shouldRetry`: an expired cloud credential clears the
                // provider cache and the attempt is retried regardless of
                // status. This is the call that makes `retry.rs`'s classified
                // clear reachable in production.
                let cloud_failure = api_failure_from_provider_message(&error.message);
                let cloud_scope = match self.kind {
                    ProviderKind::Bedrock => crate::retry::CloudCredentialScope::aws(),
                    ProviderKind::Vertex => crate::retry::CloudCredentialScope::gcp(),
                    _ => crate::retry::CloudCredentialScope::None,
                };
                let mut cloud_cache = ProviderCredentialCache {
                    client: self,
                    error: &error,
                };
                let cleared = crate::retry::clear_credentials_for_auth_failure(
                    &cloud_failure,
                    cloud_scope,
                    &mut cloud_cache,
                );
                if cleared.is_some() {
                    // A cleared credential is retryable by definition; the 403
                    // it usually arrives as is not, which is the legacy bug.
                    last_reason = Some(error.message.clone());
                    // A cleared credential may spend the next retry slot, but it
                    // must NOT spend one past the budget. `attempt` is 0-based
                    // (`0..=max_retries`), so `attempt == max_retries` is the
                    // final allowed request; `continue` there falls off the
                    // iterator and reports exhaustion via the `bail!` below.
                    // Legacy's own loop re-checks `attempt > maxRetries` BEFORE
                    // clearing (`withRetry.ts:367-382`), so a credential failure
                    // on the last attempt is terminal. Return the provider error
                    // here for the same reason the refresh/overflow arms below do
                    // (`ApiClient::retry_attempts`), instead of re-entering the
                    // loop merely to fail its exhausted-iterator check.
                    if attempt >= self.retry.max_retries {
                        return Err(error.into());
                    }
                    retry_reason = Some("credential_refresh");
                    cancellable_wait(self.retry.delay(attempt + 1), cancel)?;
                    continue;
                }
                // Legacy rebuilds the client when the provider rejects the
                // credential: on 401, or on a 403 whose message says the OAuth
                // token was revoked (`src/services/api/withRetry.ts:232-251`,
                // `isOAuthTokenRevokedError` at `:623-629`). Rebuilding means
                // refreshing first — `handleOAuth401Error(failedAccessToken)` —
                // and then re-issuing the same operation with the new token.
                //
                // Exactly one refresh per request run. Legacy would keep
                // retrying while `shouldRetry` says yes (`:771-781`), i.e. up to
                // `maxRetries` rounds of 401-and-refresh against the same dead
                // credential; one attempt is what the operator asked for here,
                // and a second refresh of a token that just failed cannot be
                // anything but a loop. Any other status — 400, 404, a plain 403
                // — never enters this branch.
                if attempt < self.retry.max_retries
                    && !credential_retry_used
                    && self.refresh_rejected_credential(&error)?
                {
                    credential_retry_used = true;
                    retry_reason = Some("credential_refresh");
                    continue;
                }
                return Err(error.into());
            }
            // Once a streaming response has started, only its body can report
            // the upstream failure. Keep the retry directives from the headers.
            let stream_headers = stream.then(|| response.headers().clone());
            match consume(response, cancel, response_source.as_ref()) {
                Ok(Attempt::Done(value)) => {
                    if let Some((model, rejection)) = negotiated_effort {
                        self.chat_effort.record_rejection(&model, rejection);
                    }
                    return Ok(value);
                }
                Ok(Attempt::Retry(reason)) => {
                    if tool_admitted
                        .is_some_and(|admitted| admitted.load(std::sync::atomic::Ordering::Acquire))
                    {
                        bail!(
                            "provider stream requested retry after a tool was admitted: {reason}"
                        );
                    }
                    last_reason = Some(reason);
                    retry_reason = Some("stream_retry");
                }
                Err(error) => {
                    // The stream consumer can synchronously start safe tools
                    // while parsing a completed tool block. Replaying the
                    // request after that point could repeat a side effect.
                    if tool_admitted
                        .is_some_and(|admitted| admitted.load(std::sync::atomic::Ordering::Acquire))
                    {
                        return Err(error);
                    }
                    // A completed tool block is evidence from this attempt,
                    // even when its arguments are unusable. Reissuing the
                    // request could repeat an earlier, already running call.
                    if InvalidProviderToolArguments::is(&error) {
                        return Err(error);
                    }
                    if let Some(exhausted) = error.downcast_ref::<StreamReasoningLimit>() {
                        cancel.check()?;
                        let delay = stream_headers.as_ref().and_then(|headers| {
                            self.plan_status_retry(StatusCode::BAD_GATEWAY, headers, attempt)
                        });
                        let Some(delay) = delay.filter(|_| exhausted.before_output) else {
                            return Err(error);
                        };
                        let next = self.reasoning_retry_output_limit(
                            &active_model,
                            exhausted.limit,
                            &body,
                            max_tokens_override,
                            &extra,
                            cancel,
                        );
                        cancel.check()?;
                        let Some(next) = next else {
                            return Err(error);
                        };
                        max_tokens_override = Some(next);
                        retry_reason = Some("reasoning_limit");
                        cancellable_wait(delay, cancel)?;
                        continue;
                    }
                    if error.is::<StreamRetryable>() {
                        cancel.check()?;
                        if stream_resets >= 1 || attempt >= self.retry.max_retries {
                            return Err(error);
                        }
                        stream_resets += 1;
                        retry_reason = Some("stream_reset");
                        let delay = stream_headers
                            .as_ref()
                            .and_then(|headers| {
                                self.plan_status_retry(StatusCode::BAD_GATEWAY, headers, attempt)
                            })
                            .unwrap_or(Duration::from_millis(500));
                        cancellable_wait(delay, cancel)?;
                        continue;
                    }
                    let Some(overload) = error.downcast_ref::<StreamOverload>() else {
                        return Err(error);
                    };
                    cancel.check()?;
                    if !overload.before_output || !should_retry_529(self.query_source()) {
                        return Err(error);
                    }
                    if !overload.previously_retryable
                        && fallback.is_none()
                        && !fallback_for_all_primary_models()
                    {
                        return Err(error);
                    }
                    if let Some(verdict) =
                        self.counted_overload(&mut overloads, &active_model, fallback)
                    {
                        return Err(verdict.into());
                    }
                    if attempt >= self.retry.max_retries {
                        return Err(error);
                    }
                    retry_reason = Some("overloaded");
                }
            }
            if attempt < self.retry.max_retries {
                cancellable_wait(self.retry.delay(attempt + 1), cancel)?;
            }
        }
        bail!(
            "provider request failed after {} attempts: {}",
            self.retry.max_retries + 1,
            last_reason.unwrap_or_else(|| "no attempt completed".into())
        )
    }

    fn distinct_fallback(&self, model: &str) -> Option<&str> {
        self.retry.model_fallback.as_deref().filter(|&target| {
            !target.is_empty()
                && target != model
                && !target.chars().any(|c| c.is_whitespace() || c.is_control())
                && adapter_for(self.kind).endpoint_path(target, true).is_ok()
        })
    }

    /// Wire `retry.rs::plan_retry_step` into the live loop for the ordinary
    /// status/header/backoff decision. The stateful arms (fast-mode, 529
    /// counting, model fallback, overflow downgrade, credential refresh) are
    /// decided BEFORE this call, exactly as legacy orders them.
    ///
    /// `retry.rs`'s policy counts attempts as `attempt > max_retries` while
    /// this loop's index is 0-based, hence `attempt + 1`.
    fn plan_status_retry(
        &self,
        status: StatusCode,
        headers: &HeaderMap,
        attempt: usize,
    ) -> Option<Duration> {
        if status.is_success() {
            return None;
        }
        let code = status.as_u16();
        let kind = classify_status_kind(code, "");
        let (subscriber, enterprise) = crate::auth::stored_subscriber_flags_from_process();
        let subscriber_not_enterprise = subscriber && !enterprise;
        let directive = headers
            .get(SHOULD_RETRY_HEADER)
            .and_then(|value| value.to_str().ok());
        // A Permission failure belongs to the credential-refresh branch below,
        // which runs at most once; only an explicit server directive lifts it
        // into the ordinary budget. This matches `status_delay`.
        if kind.needs_reauth()
            && directive_allows_retry(
                status,
                directive,
                user_type_is_ant(),
                subscriber_not_enterprise,
            ) != Some(true)
        {
            return None;
        }
        let mut failure = crate::retry::ApiFailure::api(code, "");
        failure.headers = headers
            .iter()
            .filter_map(|(name, value)| {
                let value = value.to_str().ok()?;
                // `status_delay` matches the directive case-insensitively;
                // `retry.rs::should_retry` uses `===` on the lowercase form.
                let value = if name.as_str().eq_ignore_ascii_case(SHOULD_RETRY_HEADER) {
                    value.to_ascii_lowercase()
                } else {
                    value.to_owned()
                };
                Some((name.as_str().to_ascii_lowercase(), value))
            })
            .collect();
        let env = crate::retry::RetryEnv {
            claude_ai_subscriber: subscriber,
            enterprise_subscriber: enterprise,
            user_type: std::env::var("USER_TYPE").ok(),
            ..crate::retry::RetryEnv::from_process()
        };
        let plan = crate::retry::RetryPlan::from_env(env)
            .with_max_retries(self.retry.max_retries)
            .with_max_delay_ms(self.retry.max_backoff.as_millis().min(i64::MAX as u128) as i64)
            .with_cloud(crate::retry::CloudCredentialScope::None);
        let mut clock = LiveRetryClock;
        let mut cache = crate::retry::NoCredentialCache;
        match crate::retry::plan_retry_step(
            &failure,
            attempt.saturating_add(1),
            &plan,
            &mut clock,
            &mut cache,
        ) {
            crate::retry::RetryStep::Retry { delay_ms, .. } => {
                let planned = Duration::from_millis(delay_ms.max(0) as u64);
                // Server-directed waits are capped exactly as `status_delay`
                // does; the exponential term is already capped by
                // `max_backoff` and is not re-capped here.
                if let Some(server) = retry_after(headers) {
                    Some(server.min(self.retry.max_server_wait))
                } else if code == 429 {
                    Some(
                        rate_limit_reset(headers)
                            .unwrap_or(planned)
                            .min(self.retry.max_server_wait),
                    )
                } else {
                    Some(planned)
                }
            }
            crate::retry::RetryStep::Stop { .. } => None,
        }
    }

    fn counted_overload(
        &self,
        count: &mut usize,
        model: &str,
        target: Option<&str>,
    ) -> Option<ProviderError> {
        if target.is_none() && !counted_529_gate(model) {
            return None;
        }
        *count = count.saturating_add(1);
        (*count >= self.retry.max_529_retries).then(|| ProviderError {
            status: 529,
            provider_type: "overloaded_error".into(),
            message: "Overloaded".into(),
            class: ErrorClass::Retryable,
            error_kind: None,
            request_id: None,
            fallback: target.map(|target| ModelFallbackSwitch {
                original_model: model.to_owned(),
                fallback_model: target.to_owned(),
            }),
        })
    }

    /// Keep the structured type even if the adapter renders only a human message.
    /// Only an explicit fallback or an existing overload gate opts in to retrying
    /// errors which this reader previously treated as terminal.
    fn accept_stream_frame(
        &self,
        frame: SseFrame,
        emitted: bool,
        legacy_stream_retry: bool,
        accept: impl FnOnce(SseFrame) -> Result<()>,
    ) -> Result<()> {
        let overload = frame.is_overload();
        accept(frame).map_err(|error| {
            // Do not turn a local argument validation failure into a retry
            // directive because remote text happens to contain an error word.
            if InvalidProviderToolArguments::is(&error) {
                return error;
            }
            if matches!(
                self.kind,
                ProviderKind::OpenAiChat | ProviderKind::OpenAiResponses
            ) {
                let message = error.to_string();
                if let Some(limit) = message
                    .strip_prefix("provider SSE error: ")
                    .or_else(|| message.strip_prefix("Responses failed: "))
                    .and_then(exhausted_reasoning_limit)
                {
                    return StreamReasoningLimit {
                        limit,
                        before_output: !emitted,
                        message,
                    }
                    .into();
                }
            }
            if overload {
                StreamOverload {
                    reason: error.to_string(),
                    before_output: !emitted,
                    previously_retryable: legacy_stream_retry && is_retryable_stream_error(&error),
                    kind: stream_error_kind(&error),
                }
                .into()
            } else if legacy_stream_retry && !emitted && is_retryable_stream_error(&error) {
                // An upstream reset / server api_error before any visible text
                // is safe to replay. The connection is not an overload, but the
                // same constraint applies: retrying after text would duplicate
                // the answer.
                StreamRetryable {
                    reason: error.to_string(),
                    kind: stream_error_kind(&error),
                }
                .into()
            } else {
                error
            }
        })
    }

    /// Refresh the credential after the provider rejected it, and report whether
    /// the same request may be re-issued with a new one.
    ///
    /// `withRetry.ts:232-251` rebuilds the client (which refreshes first) only
    /// for a 401 or a 403 that says `OAuth token has been revoked`; every other
    /// status is left to `shouldRetry`, which does not retry a 400/404, and for a
    /// bearer credential never reaches the refresh at all. Without a refresher
    /// installed — an API-key session, or a signed third-party provider — this
    /// returns `false` so the auth error surfaces exactly as it did before.
    fn refresh_rejected_credential(&self, error: &ProviderError) -> Result<bool> {
        // The typed kind decides whether a new credential could help; the
        // revoked/bedrock legs are legacy's narrower refresh triggers.
        if !error.needs_reauth() {
            return Ok(false);
        }
        let revoked = error.kind() == ProviderErrorKind::Permission(PermissionErrorKind::Revoked);
        let auth_failure =
            error.status == 401 || (error.status == 403 && (revoked || self.bedrock_auth_error()));
        if !auth_failure {
            return Ok(false);
        }
        let Some(refresher) = self.auth_refresh.clone() else {
            return Ok(false);
        };
        let failed = self.credential().api_key;
        // Legacy hands `handleOAuth401Error` the token that failed, and only
        // calls it when there is one (`withRetry.ts:245-248`).
        if failed.trim().is_empty() {
            return Ok(false);
        }
        match refresher(&failed) {
            Ok(Some(credential))
                if !credential.access_token.trim().is_empty()
                    && credential.access_token != failed =>
            {
                self.set_credentials(credential.access_token, true);
                Ok(true)
            }
            // Refresh failed or found nothing to refresh: legacy returns false
            // from `handleOAuth401Error` and the 401/403 surfaces to the caller.
            _ => Ok(false),
        }
    }

    /// Legacy `isBedrockAuthError` (`withRetry.ts:631-644`): when Bedrock is the
    /// provider, *any* 403 is treated as a credential problem — AWS returns a
    /// generic 403 for an expired STS token. Rust reaches Bedrock with a bearer
    /// credential only, so this is the same rebuild trigger, without the
    /// credential-provider-error half (Rust never reads `~/.aws`).
    fn bedrock_auth_error(&self) -> bool {
        self.kind == ProviderKind::Bedrock
    }

    /// Endpoint for one request. The model, version prefix and query string are
    /// provider-specific, so the URL is rebuilt per request instead of cached.
    fn endpoint(&self, stream: bool) -> Result<Url> {
        provider_endpoint(
            &self.settings.base_url,
            self.kind,
            &self.model_owned(),
            stream,
        )
    }

    /// Read and classify a non-success response.
    fn status_error(
        &self,
        response: ProviderResponse,
        cancel: &CancellationToken,
    ) -> Result<ProviderError> {
        let status = response.status().as_u16();
        let request_id = response_request_id(response.headers());
        let body = String::from_utf8(read_response_cancelable(response, cancel)?)
            .context("provider error body is not UTF-8")?;
        let (provider_type, message) = provider_error(&body);
        let error_kind = assistant_error_kind(status, &body);
        // One classification produces both the typed kind and the legacy
        // coarse class; the rest of the loop reads `ProviderError::kind()`.
        let kind = classify_status_kind(status, &message);
        Ok(ProviderError {
            status,
            provider_type,
            message,
            request_id,
            error_kind,
            class: kind.class(),
            fallback: None,
        })
    }

    /// Legacy's context-overflow 400 (`withRetry.ts:384-427`) is decided from
    /// the RESPONSE BODY, which the ordinary error path consumes while building
    /// a [`ProviderError`]. So one read produces both: the classified error and
    /// the parsed counts. Compatible gateways also use HTTP 413 and 422.
    fn error_with_context_overflow(
        &self,
        response: ProviderResponse,
        cancel: &CancellationToken,
        attempted_effort: Option<&str>,
    ) -> Result<ApiErrorDetails> {
        let status = response.status().as_u16();
        let request_id = response_request_id(response.headers());
        let body = String::from_utf8(read_response_cancelable(response, cancel)?)
            .context("provider error body is not UTF-8")?;
        Ok(Self::error_details_from_body(
            self.kind,
            status,
            &body,
            request_id,
            attempted_effort,
        ))
    }

    fn error_details_from_body(
        provider: ProviderKind,
        status: u16,
        body: &str,
        request_id: Option<String>,
        attempted_effort: Option<&str>,
    ) -> ApiErrorDetails {
        let (provider_type, message) = provider_error(body);
        let kind = classify_status_kind(status, &message);
        let error = ProviderError {
            status,
            provider_type,
            message,
            request_id,
            error_kind: assistant_error_kind(status, body),
            class: kind.class(),
            fallback: None,
        };
        // A gateway may also mention a rejected output field. If the prompt
        // already fills the window, let the caller compact before any replay
        // can cache a misleading output ceiling.
        if matches!(status, 400 | 413 | 422)
            && crate::api_errors::prompt_fills_context(&error.message)
        {
            return ApiErrorDetails {
                error,
                overflow: None,
                output_rejection: None,
                effort_rejection: None,
            };
        }
        ApiErrorDetails {
            error,
            // The published ceiling may lie beyond the display cap.
            overflow: parse_max_tokens_context_overflow(status, body),
            output_rejection: crate::retry::parse_max_tokens_too_large(status, body),
            effort_rejection: chat_effort::rejection_for(provider, status, body, attempted_effort),
        }
    }

    /// Remember the server request id so timeouts (which carry no body) can
    /// still be correlated.
    fn capture_request_id(&self, headers: &HeaderMap) {
        let Some(request_id) = response_request_id(headers) else {
            return;
        };
        if let Ok(mut slot) = self.last_request_id.lock() {
            *slot = Some(if self.kind == ProviderKind::OpenAiResponses {
                format!("sha256:{:x}", Sha256::digest(request_id.as_bytes()))
            } else {
                request_id
            });
        }
    }

    /// Apply this client's auth scheme to a fresh request builder. `wire_body`
    /// is read only by the `Signed` scheme, which signs the serialized payload;
    /// `credential` is the caller's snapshot so one request can never see two
    /// different credentials (the beta list and the auth header must agree on
    /// `bearer_auth`).
    fn authorize(
        &self,
        request: RequestBuilder,
        endpoint: &Url,
        wire_body: &Value,
        credential: &ClientCredential,
    ) -> Result<RequestBuilder> {
        if adapter_for(self.kind).auth_scheme() == AuthScheme::Signed {
            let payload = crate::json::to_string_js(wire_body)
                .context("could not encode provider request body")?;
            return self.authorize_payload(request, endpoint, payload.as_bytes(), credential);
        }
        self.authorize_payload(request, endpoint, &[], credential)
    }

    /// Apply this client's auth scheme to a fresh request builder using an
    /// already-serialized wire payload. Signing `payload` directly avoids
    /// double-serializing multi-megabyte Bedrock request bodies while
    /// guaranteeing the signed bytes are identical to the transmitted HTTP body.
    fn authorize_payload(
        &self,
        request: RequestBuilder,
        endpoint: &Url,
        payload: &[u8],
        credential: &ClientCredential,
    ) -> Result<RequestBuilder> {
        Ok(match adapter_for(self.kind).auth_scheme() {
            // A bearer token on the Anthropic wire format means OAuth.
            AuthScheme::AnthropicApiKey if credential.bearer_auth => request
                .bearer_auth(&credential.api_key)
                .header("anthropic-version", "2023-06-01"),
            AuthScheme::AnthropicApiKey => request
                .header("x-api-key", &credential.api_key)
                .header("anthropic-version", "2023-06-01"),
            AuthScheme::AnthropicBearer => request
                .bearer_auth(&credential.api_key)
                .header("anthropic-version", "2023-06-01"),
            AuthScheme::Bearer => request.bearer_auth(&credential.api_key),
            AuthScheme::GoogleApiKey => request.header("x-goog-api-key", &credential.api_key),
            AuthScheme::Signed => {
                let signer = self.signer.as_deref().with_context(|| {
                    format!(
                        "{} requests require a request signer; provide a provider bearer token or a RequestSigner implementation",
                        self.kind.as_str()
                    )
                })?;
                let host = endpoint
                    .host_str()
                    .context("provider endpoint has no host")?;
                let authorization = signer.authorization(
                    &SigningRequest {
                        method: "POST",
                        host,
                        path: endpoint.path(),
                        region: None,
                        service: None,
                    },
                    payload,
                )?;
                request.header("authorization", authorization)
            }
        })
    }

    fn body(&self, messages: &[Message], stream: bool) -> Result<Value> {
        let model = self.model_owned();
        let mut body = adapter_for(self.kind).body(
            &model,
            self.output_token_limit_for(&model, None),
            messages,
            stream,
        )?;
        if self.kind == ProviderKind::OpenAiChat && self.chat_effort.is_standard() {
            let cap = body
                .as_object_mut()
                .and_then(|fields| fields.remove("max_tokens"));
            if let Some(cap) = cap {
                body["max_completion_tokens"] = cap;
            }
        }
        Ok(body)
    }

    /// [`Self::body`] plus the aux `thinkingConfig` intent. The adapter stays
    /// responsible for the provider-neutral shape; the one wire difference
    /// below is applied here because it is a placement question, not a
    /// provider-translation one — see [`apply_aux_temperature`].
    fn body_aux(&self, messages: &[Message], thinking: AuxThinking) -> Result<Value> {
        let mut body = self.body(messages, false)?;
        apply_aux_temperature(&mut body, self.kind, thinking);
        Ok(body)
    }

    fn request(
        &self,
        body: &Value,
        stream: bool,
        agentic_query: bool,
        thinking: Option<&RichOptions>,
        max_tokens_override: Option<u32>,
    ) -> Result<RequestBuilder> {
        let mut owned = body.clone();
        Ok(self
            .request_with_source(
                &mut owned,
                stream,
                agentic_query,
                thinking,
                max_tokens_override,
            )?
            .0)
    }

    fn request_with_source(
        &self,
        body: &mut Value,
        stream: bool,
        agentic_query: bool,
        thinking: Option<&RichOptions>,
        max_tokens_override: Option<u32>,
    ) -> Result<(
        RequestBuilder,
        Option<ResponsesReasoningSource>,
        Option<AttemptedEffort>,
        DispatchSnapshot,
    )> {
        let endpoint = self.endpoint(stream)?;
        let first_party_base = is_first_party_base_url(&self.base);
        // Read the live credential, not `settings`: a refresh swaps it mid-run.
        let credential = self.credential();
        let mut request = self.http.post(endpoint.clone());
        let model_owned = self.model_owned();
        // All three Anthropic-family wires compute the same model beta list, but
        // Bedrock splits it: legacy's `getMergedBetas` (`KR`) takes the computed
        // list and REMOVES a small set ([`BEDROCK_BODY_BETA_HEADERS`]) from the
        // `anthropic-beta` header, while `getBedrockExtraBodyParamsBetas`
        // (`fR1`) re-emits exactly that set in the request BODY's
        // `anthropic_beta` array. The Bedrock runtime ignores beta headers, so
        // the body array is the only channel those betas have; the rest of the
        // list still rides the header. This is the real legacy split — an
        // earlier audit read it as "the whole list goes in the body" and that is
        // wrong (see [`BEDROCK_BODY_BETA_HEADERS`] for the shipped-bundle
        // evidence).
        //
        // The gates and the advisor decision are resolved OUTSIDE the branch
        // because legacy hoists them too (`claude.ts:1071-1084`) and the strip
        // below has to see the final beta list whatever the provider is.
        let gates = BetaGates::from_env();
        let advisor = advisor_request(
            &self.settings.config_dir,
            include_first_party_only_betas(self.kind, &gates),
            &model_owned,
            self.query_source(),
            agentic_query,
        );
        let mut betas: Vec<String> = Vec::new();
        let mut context_management: Option<Value> = None;
        let mut fast_mode_active = false;
        let mut bedrock_body_betas: Vec<String> = Vec::new();
        if matches!(
            self.kind,
            ProviderKind::Anthropic | ProviderKind::Vertex | ProviderKind::Bedrock
        ) {
            betas = model_betas(
                &model_owned,
                self.kind,
                credential.bearer_auth,
                agentic_query,
                &gates,
            );
            // `claude.ts:1082-1084`: pushed for EVERY query whose advisor is
            // configured, agentic or not, so non-agentic ones (compaction, side
            // questions, memory extraction) can parse advisor blocks already in
            // the history. Its slot is legacy's: right after the model list and
            // before the request-scoped pushes below.
            if advisor.header && !betas.iter().any(|beta| beta == ADVISOR_BETA_HEADER) {
                betas.push(ADVISOR_BETA_HEADER.to_owned());
            }
            // First-party and Vertex keep the effort beta in the HEADER; Bedrock
            // is the exception. Legacy `configureEffortParams` (`c6A`) pushes
            // `effort-2025-11-24` into the betas list for every provider, and
            // the Anthropic/Vertex SDK turns that list into the header. Bedrock
            // writes the same beta into the BODY instead (`providers.rs`,
            // `configureEffortParams`), and `getMergedBetas` never adds it to
            // the Bedrock header — so this is gated off for Bedrock only, which
            // leaves Anthropic and Vertex exactly as they were before Bedrock
            // entered this branch.
            if self.kind != ProviderKind::Bedrock
                && providers::model_supports_effort_for_provider(&model_owned, self.kind)
                && !betas.iter().any(|beta| beta == "effort-2025-11-24")
            {
                betas.push("effort-2025-11-24".to_owned());
            }
            // `src/services/api/claude.ts:504-506`: `configureTaskBudgetParams`
            // pushes this header only when it actually attached
            // `output_config.task_budget` — i.e. the budget exists, no key was
            // already present, and `shouldIncludeFirstPartyOnlyBetas()` holds.
            // The body builder (`apply_task_budget`) already encoded all three
            // conditions, so the serialized body is the single source of truth.
            if body.pointer("/output_config/task_budget").is_some()
                && include_first_party_only_betas(self.kind, &gates)
                && !betas.iter().any(|beta| beta == TASK_BUDGETS_BETA_HEADER)
            {
                betas.push(TASK_BUDGETS_BETA_HEADER.to_owned());
            }
            if !std::env::var("CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS")
                .ok()
                .is_some_and(|v| {
                    matches!(
                        v.trim().to_ascii_lowercase().as_str(),
                        "1" | "true" | "yes" | "on"
                    )
                })
                && body
                    .get("tools")
                    .and_then(Value::as_array)
                    .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == "ToolSearch"))
            {
                // Legacy `getToolSearchBetaHeader` (`dgq`): Vertex gets
                // `tool-search-tool-2025-10-19`, first-party Anthropic gets
                // `advanced-tool-use-2025-11-20`, and Bedrock gets NOTHING in
                // the header — its request builder pushes the same
                // `tool-search-tool` value into the body instead
                // (`if(D&&W!=="bedrock")`), which the Bedrock adapter here
                // already does from the serialized tool array.
                let beta = match self.kind {
                    ProviderKind::Vertex => Some(TOOL_SEARCH_BETA_HEADER),
                    ProviderKind::Anthropic => Some("advanced-tool-use-2025-11-20"),
                    _ => None,
                };
                if let Some(beta) = beta
                    && !betas.iter().any(|value| value == beta)
                {
                    betas.push(beta.to_owned());
                }
            }
            // Legacy computes `hasThinking` from the resolved thinking CONFIG
            // (`claude.ts:1602-1604`), explicitly NOT from the `thinking` body
            // parameter — the body param is additionally gated by model support
            // at `:1610` while the context-management strategy is not. Reading
            // the serialized body (the previous shape here) therefore dropped
            // `context_management` for every model that does not support
            // thinking, which is what
            // `anthropic_wire_contains_context_management_strategy_when_beta_is_enabled`
            // fails on. The plain one-shot text paths pass `None`, which
            // resolves to legacy's adaptive default, not to "disabled".
            let disable_thinking_env = std::env::var("CLAUDE_CODE_DISABLE_THINKING").ok();
            let max_thinking_env = std::env::var("MAX_THINKING_TOKENS").ok();
            let (thinking_mode, reasoning_effort) = thinking
                .map(|options| {
                    (
                        options.thinking_mode.as_deref(),
                        options.reasoning_effort.as_deref(),
                    )
                })
                .unwrap_or((None, None));
            if self.kind == ProviderKind::Anthropic {
                context_management = request_context_management(
                    &betas,
                    has_thinking_for_context_management(
                        thinking_mode,
                        reasoning_effort,
                        disable_thinking_env.as_deref(),
                        max_thinking_env.as_deref(),
                    ),
                    None,
                    (),
                );
            }
            // Legacy `speed: 'fast'` is absent at standard speed; it is not
            // `speed: 'standard'`.
            if self.kind == ProviderKind::Anthropic && self.is_fast_mode_active() {
                let _ = self.fast_mode_header_latched.swap(true, Ordering::Relaxed);
                fast_mode_active = true;
            }
            if self.kind == ProviderKind::Anthropic
                && self.fast_mode_header_latched()
                && !betas.iter().any(|beta| beta == FAST_MODE_BETA_HEADER)
            {
                betas.push(FAST_MODE_BETA_HEADER.to_owned());
            }
            // Bedrock's split (`getMergedBetas` / `getBedrockExtraBodyParamsBetas`):
            // the body-array members leave the header and are written into the
            // body's `anthropic_beta`, where the Bedrock runtime reads them.
            // `context-management` is NOT among them: it is first-party-only in
            // legacy (`$Q()` excludes Bedrock), so `model_betas` never computed
            // it here in the first place.
            if self.kind == ProviderKind::Bedrock {
                let (body_betas, header_betas) = split_bedrock_body_betas(betas);
                betas = header_betas;
                bedrock_body_betas = body_betas;
            }
            if !betas.is_empty() {
                request = request.header("anthropic-beta", betas.join(","));
            }
        }
        let mut extra = parse_extra_body_env();
        let check_advisor = !betas.iter().any(|beta| beta == ADVISOR_BETA_HEADER);
        let (messages_need_advisor_strip, messages_need_media_strip) = body
            .get("messages")
            .and_then(Value::as_array)
            .map(|messages| {
                inspect_messages_for_request(messages, check_advisor, API_MAX_MEDIA_PER_REQUEST)
            })
            .unwrap_or((false, false));
        let tools_mutated = tool_schema_gates_may_mutate(self.kind, first_party_base)
            || advisor.model.is_some()
            || extra.contains_key("tools");
        let messages_mutated = messages_need_advisor_strip
            || messages_need_media_strip
            || extra.contains_key("messages");

        let mut borrow_keys: [&'static str; 7] = [""; 7];
        let mut borrow_len = 0usize;
        if !messages_mutated {
            borrow_keys[borrow_len] = "messages";
            borrow_len += 1;
        }
        if !tools_mutated {
            borrow_keys[borrow_len] = "tools";
            borrow_len += 1;
        }
        for key in [
            "input",
            "contents",
            "system",
            "systemInstruction",
            "instructions",
        ] {
            if !extra.contains_key(key) {
                borrow_keys[borrow_len] = key;
                borrow_len += 1;
            }
        }
        // Keep a per-request copy of small/mutated fields while moving unmodified
        // heavy fields (`messages`, `tools`, `system`, `input`, `contents`, ...)
        // under an RAII guard that restores them into `body` on Drop so retry
        // attempts always observe the untouched original body.
        let mut wire_guard = WireBodyGuard::new(body, &borrow_keys[..borrow_len]);
        // Legacy runs these inside `toolToAPISchema` while it builds the
        // request's tool array (`src/utils/api.ts:199-260`); the adapter has
        // already serialized that array, so the same gates run on it here —
        // after the adapter and before `authorize` signs the bytes.
        if tools_mutated {
            apply_tool_schema_gates(&mut wire_guard.wire, self.kind, first_party_base);
        }
        if let Some(context_management) = context_management {
            wire_guard.wire["context_management"] = context_management;
        }
        if fast_mode_active {
            wire_guard.wire["speed"] = json!("fast");
        }
        if !bedrock_body_betas.is_empty() {
            merge_bedrock_body_betas(&mut wire_guard.wire, bedrock_body_betas);
        }
        // `claude.ts:1392-1399`: the advisor model rides in tools[] as an
        // already-shaped server tool. Appended here — after
        // `apply_tool_schema_gates` above, unlike every other tool mutation —
        // because legacy's `extraToolSchemas` bypass `toolToAPISchema`
        // entirely. `advisor.model` is `None` on a non-agentic query and on any
        // wire `isAdvisorEnabled()` refuses (Bedrock/Vertex).
        if let Some(model) = &advisor.model {
            append_advisor_tool(&mut wire_guard.wire, model);
        }
        // `claude.ts:1309-1312`: the API rejects advisor blocks without the beta
        // header, so history carrying them is stripped whenever the FINAL list
        // lacks it — read from the list itself, as legacy reads `betas`, because
        // `ANTHROPIC_BETAS` can add the header without the advisor being
        // configured. Ordered before the media trim, as legacy orders them.
        if messages_need_advisor_strip
            && let Some(messages) = wire_guard
                .wire
                .get_mut("messages")
                .and_then(Value::as_array_mut)
        {
            strip_advisor_blocks(messages);
        }
        // Legacy `claude.ts:1314-1321` drops the OLDEST media items on
        // `messagesForAPI` before the body is built, so the 400 the API would
        // otherwise answer (">100 media items") never happens. This transport
        // builds the body in the adapter, so the same trim runs on the
        // serialized message array instead — placement is identical for every
        // block the check recognizes (`image` / `document`, nested or not), and
        // a body with no media is untouched. Divergence, kept because the
        // adapter owns cache breakpoints: a `cache_control` marker that legacy
        // would have placed on a SURVIVING block can be lost with the block it
        // was attached to.
        if messages_need_media_strip
            && let Some(messages) = wire_guard
                .wire
                .get_mut("messages")
                .and_then(Value::as_array_mut)
        {
            strip_excess_media_items(messages, API_MAX_MEDIA_PER_REQUEST);
        }
        // Legacy's `...getExtraBodyParams(bedrockBetas)` spread (`:1729`), the
        // last body write on its side. Only Bedrock is handed beta headers
        // (`:1556-1563`), and the list it merges is `getBedrockExtraBodyParamsBetas`
        // (`fR1`). This transport already wrote that set into the body above
        // (the split in the beta branch) — plus the effort beta the adapter
        // wrote — so it is read back here from the body's own `anthropic_beta`
        // field and merged, exactly as legacy reads its `bedrockBetas`.
        if self.kind == ProviderKind::Bedrock {
            let extra_beta_headers: Vec<String> = wire_guard
                .wire
                .get("anthropic_beta")
                .and_then(Value::as_array)
                .map(|list| {
                    list.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            merge_extra_beta_headers(&mut extra, &extra_beta_headers);
        }
        merge_extra_body_params(&mut wire_guard.wire, &extra);
        let response_source = if self.kind == ProviderKind::OpenAiResponses {
            responses_reasoning::prepare_request(&mut wire_guard.wire)?;
            if agentic_query {
                if extra.contains_key("input") {
                    bail!(
                        "Responses input is managed by the conversation; remove the conflicting extra-body input override"
                    );
                }
                let expected = wire_guard.wire["input"]
                    .as_array()
                    .context("Responses input must be a history array")?;
                responses_reasoning::verify_final_input(&wire_guard.wire, expected)?;
                if expected.iter().any(|item| item["type"] == "reasoning")
                    && wire_guard.wire["model"] != wire_guard.original["model"]
                {
                    bail!("Responses wire model changed after native reasoning history validation");
                }
            }
            Some(ResponsesReasoningSource::new(
                &endpoint,
                wire_guard.wire["model"]
                    .as_str()
                    .context("Responses wire model is missing")?,
            )?)
        } else {
            None
        };
        // Legacy `retryContext.maxTokensOverride` (`withRetry.ts:416`): after a
        // `max_tokens` context-overflow 400 the retry loop lowers the ceiling
        // for the following attempt only. `None` leaves the caller's
        // `effective_max_tokens()` untouched.
        //
        // This runs AFTER the operator's `CLAUDE_CODE_EXTRA_BODY` merge, not
        // before: legacy's spread means an operator `max_tokens` overrides the
        // adapter-built body, but the retry-loop override is written by the
        // loop itself and must win on every later attempt. Applying it first
        // let an operator `max_tokens` resurrect the ceiling the 400 had just
        // rejected. All provider spellings of the same ceiling are removed
        // first, so a stale field from either source cannot survive.
        apply_max_tokens_override(&mut wire_guard.wire, self, max_tokens_override);
        // The adapter clamped the budget against the cap it built the body
        // with, so a retry carrying a new ceiling must re-derive it from the
        // request instead of keeping the old clamp.
        if let (Some(cap), Some(options)) = (max_tokens_override, thinking) {
            chat_effort::rebuild_request_budget(
                self.kind,
                &mut wire_guard.wire,
                &model_owned,
                options,
                cap,
                &extra,
            )?;
        }
        chat_effort::limit_generated_budget(
            self.kind,
            &mut wire_guard.wire,
            &extra,
            self.minimum_thinking_budget(),
        )?;
        self.apply_cached_effort(&mut wire_guard.wire, &extra);
        let attempted_effort = if chat_effort::effort_pinned(self.kind, &extra) {
            None
        } else {
            chat_effort::effort_field(self.kind).and_then(|field| {
                let level = chat_effort::effort_value(&wire_guard.wire, field)?;
                // Dropping an explicit off instruction could enable reasoning.
                // Never negotiate it into an implicit provider default.
                (level != "none").then(|| AttemptedEffort {
                    model: wire_guard.wire["model"]
                        .as_str()
                        .unwrap_or(&model_owned)
                        .into(),
                    level: level.into(),
                })
            })
        };
        // Legacy hands the provider a `JSON.stringify`ed body: the Anthropic SDK
        // serializes `body` itself, and the OpenAI-compatible adapters build the
        // string directly (`src/services/api/openaiCompat.ts:287`,
        // `openaiResponsesCompat.ts:276`). `serde_json`'s spelling is not JS's
        // (`2.0`, `-0.0`, an exact `u64` above 2^53), so serialize once with the
        // JS oracle, sign those exact bytes in [`Self::authorize_payload`] for
        // `AuthScheme::Signed` (Bedrock), and transmit the identical payload.
        // The wire body is already a Value. Skip to_string_js's full to_value copy.
        let payload = crate::json::stringify_js(&wire_guard.wire);
        let wire_model = wire_guard.wire["model"]
            .as_str()
            .unwrap_or(&model_owned)
            .to_owned();
        let origin = self.deployment_origin();
        let limits = DispatchLimits {
            context_window: crate::compact::model_context_window_for_deployment(
                &wire_model,
                Some(&origin),
            )
            .and_then(|value| u64::try_from(value).ok()),
            max_output_tokens: u64::try_from(
                crate::compact::model_max_output_tokens_for_deployment(&wire_model, Some(&origin)),
            )
            .ok(),
        };
        let dispatch = DispatchSnapshot {
            effort: (agentic_query
                && self.query_source().is_some_and(|source| {
                    source.starts_with(QUERY_SOURCE_REPL_MAIN_THREAD) || source == "sdk"
                }))
            .then(|| EffortAttempt::from_wire(self.kind, &wire_model, &wire_guard.wire)),
            wire_model,
            origin,
            limits,
        };
        drop(wire_guard);
        let request =
            self.authorize_payload(request, &endpoint, payload.as_bytes(), &credential)?;
        Ok((
            self.decorate(
                request
                    .header("content-type", "application/json")
                    .body(payload),
            ),
            response_source,
            attempted_effort,
            dispatch,
        ))
    }

    /// The headers every provider request carries beyond auth and betas:
    /// `x-app: cli`, the first-party-only `client-request-id`, the session id
    /// and the operator's configured headers. Split out of [`Self::request`] so
    /// the counting request — which legacy sends through the same SDK client,
    /// and so with the same `defaultHeaders` — cannot drift from the real one.
    ///
    /// Legacy injects the client-request-id only when the request targets
    /// the first-party API (`src/services/api/client.ts:398-401`): the
    /// header is set when `ANTHROPIC_BASE_URL` is unset or points at
    /// `api.anthropic.com` (`isFirstPartyAnthropicBaseUrl`,
    /// `src/utils/model/providers.ts:25-38`) and deliberately omitted for
    /// every other base URL, because Bedrock/Vertex/Foundry do not log it
    /// and unknown headers risk rejection by strict proxies (inc-4029
    /// class).
    fn decorate(&self, mut request: RequestBuilder) -> RequestBuilder {
        request = request.header("x-app", "cli");
        // The official Anthropic SDK sets both of these on every request it
        // sends (`Accept: application/json` for a Messages call, and the
        // browser-access opt-in the CLI has always passed). PROTO-005 measured
        // them on legacy's wire and their absence on ours; neither is
        // provider-specific under the SDK, but the Bedrock/Vertex SDKs use
        // their own clients, so only the first-party Anthropic wire gets them.
        if self.kind == ProviderKind::Anthropic {
            request = request
                .header("accept", "application/json")
                .header("anthropic-dangerous-direct-browser-access", "true");
        }
        if self.kind.accepts_client_request_id() && is_first_party_base_url(&self.base) {
            request = request.header(CLIENT_REQUEST_ID_HEADER, request_id());
        }
        if let Some(session_id) = &self.session_id {
            request = request.header(SESSION_ID_HEADER, session_id);
        }
        for (name, value) in &self.settings.headers {
            request = request.header(name.as_str(), value.as_str());
        }
        request
    }

    /// Legacy `countTokensWithAPI` (`src/services/tokenEstimation.ts:124-138`):
    /// count one string. An empty string is answered without a request, because
    /// the API does not accept empty messages (`:127-130`).
    pub fn count_tokens_with_api(&self, content: &str) -> Option<usize> {
        if content.is_empty() {
            return Some(0);
        }
        self.count_messages_tokens_with_api(&[json!({"role": "user", "content": content})], &[])
    }

    /// Legacy `countMessagesTokensWithAPI` (`src/services/tokenEstimation.ts:140-201`),
    /// **Anthropic path only**. `messages` and `tools` are the already-serialized
    /// request arrays legacy types as `BetaMessageParam[]` and
    /// `BetaToolUnion[]`; an empty `messages` becomes the dummy message at
    /// `:174-177`.
    ///
    /// `None` is legacy's `null`: the API did not answer (or answered with
    /// something that carries no `input_tokens`), so the caller must not read it
    /// as "zero tokens". Every error path returns `None` — legacy wraps the whole
    /// call in `try { … } catch { logError(error); return null }` (`:196-199`).
    ///
    /// Not ported, and answered with `None` for that reason alone: legacy's
    /// Bedrock branch (`countTokensWithBedrock`, `:150-158`) and its Vertex beta
    /// allowlist (`VERTEX_COUNT_TOKENS_ALLOWED_BETAS`, `:167-171`). See the
    /// provider gate below.
    pub fn count_messages_tokens_with_api(
        &self,
        messages: &[Value],
        tools: &[Value],
    ) -> Option<usize> {
        // Legacy picks its branch with `getAPIProvider()` (`:150`, `:167`).
        // Only the first-party Anthropic path is ported here:
        //
        // * Bedrock — legacy's `countTokensWithBedrock` (`:150-158`) drives the
        //   Bedrock runtime's `CountTokensCommand`. Not ported.
        // * Vertex — legacy calls the same Anthropic SDK method after filtering
        //   the beta list through `VERTEX_COUNT_TOKENS_ALLOWED_BETAS`
        //   (`:167-171`). Not ported. Legacy's own observable answer for Vertex
        //   is null anyway — the Vertex client throws, which is exactly what the
        //   `typeof response.input_tokens !== 'number'` guard at `:189-193`
        //   documents — so `None` matches it.
        // * OpenAI/Gemini — Rust-only wire families with no legacy counterpart.
        //   Legacy reaches a custom gateway through the same Anthropic SDK, where
        //   this POST has no route to answer it and lands in the `catch` → null.
        //
        // `None` for all of them is legacy's "the counting API is unreachable →
        // do not truncate", not a silent zero.
        if self.kind != ProviderKind::Anthropic {
            return None;
        }

        let messages: Vec<Value> = if messages.is_empty() {
            vec![json!({"role": "user", "content": "foo"})]
        } else {
            messages.to_vec()
        };
        let mut body = json!({
            // `:172` `normalizeModelStringForAPI(model)`, i.e. `:146`
            // `getMainLoopModel()` with its trailing `[1m]` window marker
            // stripped (`src/utils/model/model.ts:744-746`).
            "model": strip_model_context_suffix(&self.model_owned()),
            "messages": messages,
            // `:178`: legacy always passes `tools`, even an empty array.
            "tools": tools,
        });
        // Legacy `src/services/tokenEstimation.ts:309` spreads
        // `...getExtraBodyParams()` into the counting body too — with no beta
        // headers, exactly as here — and does it BEFORE the conditional
        // `thinking` field (`:310-317`), so an operator `thinking` does not
        // override the counting call's own budget.
        apply_extra_body_params(&mut body, &[]);
        // `:180-186`: thinking is enabled only when the messages already carry
        // thinking blocks, with the fixed `TOKEN_COUNT_THINKING_BUDGET`. The
        // `max_tokens > budget_tokens` constraint at `:30-33` belongs to the
        // *create* call; `count_tokens` takes no `max_tokens`.
        if legacy_has_thinking_blocks(&messages) {
            body["thinking"] = json!({
                "type": "enabled",
                "budget_tokens": TOKEN_COUNT_THINKING_BUDGET,
            });
        }

        // Read the live credential, not `settings`: a refresh swaps it mid-run.
        let credential = self.credential();
        let gates = BetaGates::from_env();
        // `:147` `getModelBetas(model)` — the model's own betas, without
        // `getMergedBetas`'s `isAgenticQuery` tail (this is not an agentic
        // query). The SDK then appends `token-counting-2024-11-01` and moves the
        // whole list out of the body into the `anthropic-beta` header
        // (`…/beta/messages/messages.mjs:116-122`), so `betas` is never a body
        // field, and the header is present even when the model has no betas.
        let mut betas = model_betas(
            &self.model_owned(),
            self.kind,
            credential.bearer_auth,
            false,
            &gates,
        );
        betas.push(TOKEN_COUNTING_BETA.to_owned());

        let endpoint = self.count_tokens_endpoint().ok()?;
        // Legacy builds the counting client with `maxRetries: 1` (`:161-165`) —
        // its own budget, independent of the run's — while keeping the run's
        // backoff schedule.
        let retry = RetryPolicy {
            max_retries: token_count::MAX_RETRIES,
            ..self.retry.clone()
        };

        // Reuse the inference client's transport and request decoration: counting
        // must honor the same proxy, CA, mTLS identity and captured timeout.
        // Each attempt shares self.timeout from connect through body completion,
        // in addition to the per-read timeout on the shared client.
        token_count::send(
            self.timeout,
            || self.count_tokens_request(&endpoint, &body, &credential, &betas),
            |event, attempt| match event {
                token_count::RetryEvent::Transport(error)
                    if request_error_kind(error).retryable() =>
                {
                    Some(retry.delay(attempt + 1))
                }
                token_count::RetryEvent::Response(response) => {
                    retry.status_delay(response.status(), response.headers(), attempt)
                }
                token_count::RetryEvent::Transport(_) => None,
            },
        )
    }

    /// The counting POST, rebuilt per attempt so a retry cannot reissue a
    /// consumed builder.
    fn count_tokens_request(
        &self,
        endpoint: &Url,
        body: &Value,
        credential: &ClientCredential,
        betas: &[String],
    ) -> Result<RequestBuilder> {
        let payload = crate::json::stringify_js(body);
        let request = self.authorize_payload(
            self.http.post(endpoint.clone()),
            endpoint,
            payload.as_bytes(),
            credential,
        )?;
        // One comma-joined header, exactly as the SDK builds it. The normal path
        // omits `anthropic-beta` when the list is empty; this one never can,
        // because `TOKEN_COUNTING_BETA` is always in the list.
        let request = request
            .header("anthropic-beta", betas.join(","))
            .header("content-type", "application/json")
            .body(payload);
        Ok(self.decorate(request))
    }

    /// The endpoint the counting call reaches. The SDK posts to
    /// `/v1/messages/count_tokens?beta=true`
    /// (`node_modules/@anthropic-ai/sdk/resources/beta/messages/messages.mjs:117`),
    /// i.e. the provider's `messages` path plus `/count_tokens`, so it is
    /// composed from [`provider_endpoint`] and keeps the configured proxy prefix
    /// and version segment identical to a real request. The `beta=true` query
    /// belongs to the SDK's beta namespace and is always present.
    fn count_tokens_endpoint(&self) -> Result<Url> {
        let mut url = provider_endpoint(
            &self.settings.base_url,
            self.kind,
            &self.model_owned(),
            false,
        )?;
        let path = format!("{}/count_tokens", url.path().trim_end_matches('/'));
        url.set_path(&path);
        url.set_query(Some("beta=true"));
        Ok(url)
    }
}

const MAX_CACHED_OUTPUT_LIMIT_BYTES: u64 = 128;

fn parse_cached_output_limit(mut reader: impl Read, metadata_len: u64) -> Option<u32> {
    if metadata_len > MAX_CACHED_OUTPUT_LIMIT_BYTES {
        return None;
    }
    let mut contents = Vec::new();
    reader
        .by_ref()
        .take(MAX_CACHED_OUTPUT_LIMIT_BYTES + 1)
        .read_to_end(&mut contents)
        .ok()?;
    if contents.len() as u64 > MAX_CACHED_OUTPUT_LIMIT_BYTES {
        return None;
    }
    let text = std::str::from_utf8(&contents).ok()?;
    let limit: u32 = text.trim().parse().ok()?;
    (limit > 0).then_some(limit)
}

#[cfg(test)]
mod cached_output_limit_read_bound_tests {
    use super::{MAX_CACHED_OUTPUT_LIMIT_BYTES, parse_cached_output_limit};
    use std::io::{self, Cursor, Read};

    struct MustNotRead;

    impl Read for MustNotRead {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            panic!("metadata-oversized cache must be rejected before reading");
        }
    }

    #[test]
    fn cached_output_limit_accepts_exact_bound_and_rejects_growth_after_metadata() {
        let exact = format!(
            "{}1",
            "0".repeat(MAX_CACHED_OUTPUT_LIMIT_BYTES as usize - 1)
        );
        assert_eq!(
            parse_cached_output_limit(Cursor::new(exact.as_bytes()), MAX_CACHED_OUTPUT_LIMIT_BYTES),
            Some(1)
        );

        let grew = format!("{}1", "0".repeat(MAX_CACHED_OUTPUT_LIMIT_BYTES as usize));
        assert_eq!(
            parse_cached_output_limit(Cursor::new(grew.as_bytes()), MAX_CACHED_OUTPUT_LIMIT_BYTES),
            None,
            "one byte of growth past the metadata size must be rejected"
        );
    }

    #[test]
    fn metadata_oversized_cache_is_rejected_without_reading() {
        assert_eq!(
            parse_cached_output_limit(MustNotRead, MAX_CACHED_OUTPUT_LIMIT_BYTES + 1),
            None
        );
    }
}

/// Legacy `hasThinkingBlocks` (`src/services/tokenEstimation.ts:38-56`): an
/// assistant message whose content array holds a `thinking` or
/// `redacted_thinking` block. A non-array content, a non-object block and a
/// missing `type` all fall through, exactly as the JS `typeof`/`in` guards do.
fn legacy_has_thinking_blocks(messages: &[Value]) -> bool {
    messages.iter().any(|message| {
        message.get("role").and_then(Value::as_str) == Some("assistant")
            && message
                .get("content")
                .and_then(Value::as_array)
                .is_some_and(|blocks| {
                    blocks.iter().any(|block| {
                        block
                            .get("type")
                            .and_then(Value::as_str)
                            .is_some_and(|kind| kind == "thinking" || kind == "redacted_thinking")
                    })
                })
    })
}

/// Legacy `isFirstPartyAnthropicBaseUrl()` (`src/utils/model/providers.ts:25-38`):
/// the configured base URL targets the first-party API when its host is
/// `api.anthropic.com`, or `api-staging.anthropic.com` for `USER_TYPE=ant`.
/// Any other host — a gateway, a relay, a local proxy — is not first-party,
/// which is legacy's `!baseUrl || host in allowedHosts` test with Rust's
/// always-resolved base URL.
pub(crate) fn is_first_party_base_url(base: &Url) -> bool {
    match base.host_str() {
        Some("api.anthropic.com") => true,
        Some("api-staging.anthropic.com") => {
            std::env::var("USER_TYPE").is_ok_and(|value| value == "ant")
        }
        _ => false,
    }
}

fn should_preconnect(
    kind: ProviderKind,
    base: &Url,
    lookup: impl Fn(&str) -> Option<String>,
) -> bool {
    kind == ProviderKind::Anthropic
        && is_first_party_base_url(base)
        && !crate::analytics::is_essential_traffic_only(&lookup)
        && proxy_env_var(&lookup).is_none()
        && ![
            "ALL_PROXY",
            "all_proxy",
            "ANTHROPIC_UNIX_SOCKET",
            "CLAUDE_CODE_CLIENT_CERT",
            "CLAUDE_CODE_CLIENT_KEY",
        ]
        .iter()
        .any(|name| lookup(name).is_some_and(|value| !value.is_empty()))
        && ![
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_VERTEX",
            "CLAUDE_CODE_USE_FOUNDRY",
        ]
        .iter()
        .any(|name| {
            lookup(name)
                .as_deref()
                .is_some_and(crate::config::is_env_truthy)
        })
}

impl ApiClient {
    pub(crate) fn preconnect(&self) {
        if should_preconnect(self.kind, &self.base, |name| std::env::var(name).ok()) {
            let base = self.base.clone();
            let timeout = self.timeout.min(Duration::from_secs(10));
            crate::runtime::block_on(async move {
                tokio::spawn(async move {
                    let client = AsyncClient::builder()
                        .redirect(reqwest::redirect::Policy::none())
                        .connect_timeout(CONNECT_TIMEOUT)
                        .timeout(timeout)
                        .build();
                    if let Ok(client) = client {
                        let _ = client.head(base).send().await;
                    }
                });
            });
        }
    }
}

/// Endpoint for one provider request. Exposed so callers and tests can verify
/// proxy prefixes, cloud paths and Gemini's `alt=sse` streaming URL.
pub fn provider_endpoint(
    configured: &str,
    kind: ProviderKind,
    model: &str,
    stream: bool,
) -> Result<Url> {
    let adapter = adapter_for(kind);
    let suffix = adapter.endpoint_path(model, stream)?;
    let mut url = base_url(configured)?;
    let base_path = url.path().trim_end_matches('/').to_owned();
    let path = match adapter.version_prefix() {
        Some(version) => {
            let version_path = format!("/{version}");
            if base_path.ends_with(&version_path) {
                format!("{base_path}/{suffix}")
            } else {
                format!("{base_path}{version_path}/{suffix}")
            }
        }
        // Gemini, Bedrock and Vertex base URLs already carry their version or
        // resource prefix.
        None => format!("{base_path}/{suffix}"),
    };
    url.set_path(&path);
    if let Some(query) = adapter.endpoint_query(stream) {
        url.set_query(Some(&query));
    }
    Ok(url)
}

/// Validate the configured base URL once, independently of the endpoint path.
fn base_url(configured: &str) -> Result<Url> {
    let url = Url::parse(configured).context("base_url must be an absolute URL")?;
    if url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        bail!("base_url cannot contain credentials, a query, or a fragment");
    }
    if url.scheme() != "https"
        && !(url.scheme() == "http"
            && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")))
    {
        bail!("base_url must use HTTPS (HTTP is allowed only for localhost)");
    }
    Ok(url)
}

/// Legacy `getUserAgent` (`src/utils/http.ts:18-35`):
/// `claude-cli/<VERSION> (<USER_TYPE>, <CLAUDE_CODE_ENTRYPOINT|cli><suffixes>)`.
///
/// The `claude-cli` token is load-bearing — server-side log filtering keys on
/// it, and `http.ts:16-17` warns not to change it — so this transport keeps the
/// legacy prefix rather than a `codeness/…` product token.
///
/// The two `process.env` reads are deliberately asymmetric, exactly as in the
/// template literal: an unset `USER_TYPE` interpolates as the literal text
/// `undefined`, while `CLAUDE_CODE_ENTRYPOINT ?? 'cli'` substitutes the
/// default (and an empty value is *kept*, because `??` only catches
/// null/undefined). The `agent-sdk` / `client-app` suffixes use JS
/// truthiness, so an empty value is omitted; legacy's `workload/<tag>` suffix
/// is turn-scoped in-process state (`src/utils/workloadContext.ts`) with no
/// Rust equivalent, so it is only ever absent here.
///
/// The pure half takes the environment values as `Option<&str>` so the exact
/// bytes are testable without mutating process-global env.
fn user_agent_with(
    user_type: Option<&str>,
    entrypoint: Option<&str>,
    agent_sdk_version: Option<&str>,
    client_app: Option<&str>,
) -> String {
    let mut suffix = String::new();
    if let Some(version) = agent_sdk_version.filter(|value| !value.is_empty()) {
        let _ = write!(suffix, ", agent-sdk/{version}");
    }
    if let Some(app) = client_app.filter(|value| !value.is_empty()) {
        let _ = write!(suffix, ", client-app/{app}");
    }
    format!(
        "claude-cli/{} ({}, {}{suffix})",
        // Legacy interpolates `MACRO.VERSION`, i.e. the legacyVersion field
        // (`0.1.0-legacy` in this tree), not the crate version. The golden
        // fast100 capture records `claude-cli/0.1.0-legacy (undefined, sdk-cli)`.
        crate::bootstrap::legacy_version(),
        user_type.unwrap_or("undefined"),
        entrypoint.unwrap_or("cli"),
    )
}

fn user_agent() -> String {
    user_agent_with(
        std::env::var("USER_TYPE").ok().as_deref(),
        std::env::var("CLAUDE_CODE_ENTRYPOINT").ok().as_deref(),
        std::env::var("CLAUDE_AGENT_SDK_VERSION").ok().as_deref(),
        std::env::var("CLAUDE_AGENT_SDK_CLIENT_APP").ok().as_deref(),
    )
}

// --- `anthropic-beta` assembly (`src/utils/betas.ts`, `src/constants/betas.ts`) ---

/// Legacy `CLAUDE_CODE_20250219_BETA_HEADER` (`src/constants/betas.ts:3`).
const CLAUDE_CODE_BETA_HEADER: &str = "claude-code-20250219";
/// Legacy `CLI_INTERNAL_BETA_HEADER` (`src/constants/betas.ts:29-30`); the
/// legacy constant itself is empty unless `USER_TYPE=ant`.
const CLI_INTERNAL_BETA_HEADER: &str = "cli-internal-2026-02-09";
/// Legacy `OAUTH_BETA_HEADER` (`src/constants/oauth.ts:36`).
const OAUTH_BETA_HEADER: &str = "oauth-2025-04-20";
/// Legacy `INTERLEAVED_THINKING_BETA_HEADER` (`src/constants/betas.ts:4-5`).
const INTERLEAVED_THINKING_BETA_HEADER: &str = "interleaved-thinking-2025-05-14";
/// Legacy `CONTEXT_1M_BETA_HEADER` (`src/constants/betas.ts:6`).
const CONTEXT_1M_BETA_HEADER: &str = "context-1m-2025-08-07";
/// Legacy `CONTEXT_MANAGEMENT_BETA_HEADER` (`src/constants/betas.ts:7`).
const CONTEXT_MANAGEMENT_BETA_HEADER: &str = "context-management-2025-06-27";
/// Legacy `WEB_SEARCH_BETA_HEADER` (`src/constants/betas.ts:9`).
const WEB_SEARCH_BETA_HEADER: &str = "web-search-2025-03-05";
/// Legacy `PROMPT_CACHING_SCOPE_BETA_HEADER` (`src/constants/betas.ts:17-18`).
const PROMPT_CACHING_SCOPE_BETA_HEADER: &str = "prompt-caching-scope-2026-01-05";
/// Legacy `TASK_BUDGETS_BETA_HEADER` (`src/constants/betas.ts:16`), request-scoped
/// by `configureTaskBudgetParams` (`src/services/api/claude.ts:504-506`) rather
/// than part of `getAllModelBetas`.
const TASK_BUDGETS_BETA_HEADER: &str = "task-budgets-2026-03-13";
/// Legacy `STRUCTURED_OUTPUTS_BETA_HEADER` (`src/constants/betas.ts:8`),
/// GrowthBook-gated by `checkStatsigFeatureGate_CACHED_MAY_BE_STALE('tengu_tool_pear')`
/// (`src/utils/betas.ts:310`).
const STRUCTURED_OUTPUTS_BETA_HEADER: &str = "structured-outputs-2025-12-15";
/// Legacy `TOKEN_EFFICIENT_TOOLS_BETA_HEADER` (`src/constants/betas.ts:21-22`),
/// GrowthBook-gated by `getFeatureValue_CACHED_MAY_BE_STALE('tengu_amber_json_tools', false)`
/// (`src/utils/betas.ts:315`).
const TOKEN_EFFICIENT_TOOLS_BETA_HEADER: &str = "token-efficient-tools-2026-03-28";
/// The cloud-wire spelling of the tool-search beta (`tool-search-tool-2025-10-19`,
/// legacy `getToolSearchBetaHeader`): Vertex and Bedrock use it, first-party
/// Anthropic uses `advanced-tool-use-2025-11-20`. Also a member of
/// [`BEDROCK_BODY_BETA_HEADERS`].
const TOOL_SEARCH_BETA_HEADER: &str = "tool-search-tool-2025-10-19";

/// Legacy `BEDROCK_EXTRA_BODY_PARAMS_BETAS` (`iv1`, shipped bundle
/// `getAllModelBetas` / `getBedrockExtraBodyParamsBetas`): the betas legacy
/// REMOVES from the Bedrock `anthropic-beta` header (`getMergedBetas`) and
/// re-emits in the request BODY's `anthropic_beta` array
/// (`getBedrockExtraBodyParamsBetas` → `getExtraBodyParams`).
///
/// This is the correction to an earlier audit that read the legacy behaviour as
/// "the full computed beta list goes into the Bedrock body". It does not. The
/// header keeps the rest (`claude-code`, `oauth`, `context-management`,
/// `ANTHROPIC_BETAS` extras, …); only this small set moves into the body, and
/// the header is filtered by exactly this set. Verified against the last
/// readable legacy package (npm `@anthropic-ai/claude-code@2.1.112`):
/// `iv1=new Set(["interleaved-thinking-2025-05-14","context-1m-2025-08-07",
/// "tool-search-tool-2025-10-19"])`, `KR(q){let K=ZR1(q);if(bedrock)return
/// K.filter(_=>!iv1.has(_))}` and `fR1(q){return ZR1(q).filter(_=>iv1.has(_))}`.
///
/// Notably `context-management-2025-06-27` is NOT here: it is first-party-only
/// in legacy (`shouldIncludeFirstPartyOnlyBetas`, the `$Q()` predicate excludes
/// Bedrock), so it never reaches a Bedrock body or header.
const BEDROCK_BODY_BETA_HEADERS: &[&str] = &[
    INTERLEAVED_THINKING_BETA_HEADER,
    CONTEXT_1M_BETA_HEADER,
    TOOL_SEARCH_BETA_HEADER,
];
/// Legacy `ADVISOR_BETA_HEADER` (`src/constants/betas.ts:31`), request-scoped by
/// `isAdvisorEnabled()` (`src/services/api/claude.ts:1082-1084`) rather than part
/// of `getAllModelBetas`: it is pushed by [`ApiClient::request`] for every query
/// while the advisor is configured, agentic or not.
const ADVISOR_BETA_HEADER: &str = "advisor-tool-2026-03-01";
/// Legacy's `advisor_20260301` server-tool `type`, and the tool name its blocks
/// carry (`src/services/api/claude.ts:1392-1399`, `src/utils/advisor.ts:7-13`).
const ADVISOR_TOOL_TYPE: &str = "advisor_20260301";
const ADVISOR_TOOL_NAME: &str = "advisor";

/// Split a computed beta list into (body-array betas, header betas) for Bedrock,
/// legacy's `getMergedBetas` (`KR`, header = list minus `iv1`) plus
/// `getBedrockExtraBodyParamsBetas` (`fR1`, body = list intersected with `iv1`).
/// Order inside each half is the model list's own order, which is what both
/// legacy implementations preserve.
fn split_bedrock_body_betas(betas: Vec<String>) -> (Vec<String>, Vec<String>) {
    betas
        .into_iter()
        .partition(|beta| BEDROCK_BODY_BETA_HEADERS.iter().any(|known| known == beta))
}

/// Write Bedrock's body-array betas into the serialized body, duplicate-free,
/// in legacy's order. Legacy builds the body array as
/// `[...fR1(model), ...(effortValue ? [effort] : [])]` (`u6 = ct(s6)` with
/// `s6 = [...fR1(model), ...D?[D]:[]]`), i.e. the model's body-beta set comes
/// FIRST and the effort beta LAST. The adapter has already written `effort`
/// (and, for a `ToolSearch` tool, `tool-search-tool-2025-10-19`) into the body
/// array, so this PREPENDS the split betas that are missing, preserving both
/// their model-list order and every existing entry.
fn merge_bedrock_body_betas(wire_body: &mut Value, body_betas: Vec<String>) {
    if body_betas.is_empty() {
        return;
    }
    match wire_body
        .get_mut("anthropic_beta")
        .and_then(Value::as_array_mut)
    {
        Some(list) => {
            let mut leading: Vec<Value> = Vec::new();
            for beta in body_betas {
                if !list.iter().any(|value| value.as_str() == Some(&beta))
                    && !leading.iter().any(|value| value.as_str() == Some(&beta))
                {
                    leading.push(Value::String(beta));
                }
            }
            leading.append(list);
            *list = leading;
        }
        None => {
            wire_body["anthropic_beta"] =
                Value::Array(body_betas.into_iter().map(Value::String).collect());
        }
    }
}

/// The environment-driven gates of legacy `getAllModelBetas`
/// (`src/utils/betas.ts:234-359`), resolved explicitly so the exact list can
/// be asserted without mutating process-global environment.
#[derive(Clone, Debug, Default)]
struct BetaGates {
    /// `process.env.USER_TYPE === 'ant'`.
    user_type_ant: bool,
    /// `process.env.CLAUDE_CODE_ENTRYPOINT === 'cli'` — a strict equality, not
    /// the user agent's `?? 'cli'` default, so an unset entrypoint does **not**
    /// qualify for the internal beta.
    entrypoint_cli: bool,
    /// `isEnvTruthy(process.env.DISABLE_INTERLEAVED_THINKING)`.
    disable_interleaved_thinking: bool,
    /// `isEnvTruthy(process.env.CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS)`.
    disable_experimental_betas: bool,
    /// `is1mContextDisabled()` (`src/utils/context.ts:39-41`).
    disable_1m_context: bool,
    /// `isEnvTruthy(process.env.USE_API_CONTEXT_MANAGEMENT)`.
    use_api_context_management: bool,
    /// `process.env.ANTHROPIC_BETAS`, appended verbatim (comma-split, trimmed,
    /// blanks dropped) after every computed beta.
    anthropic_betas: Option<String>,
    /// `checkStatsigFeatureGate_CACHED_MAY_BE_STALE('tengu_tool_pear')`
    /// (`src/utils/betas.ts:310`): the strict-tools/`structured-outputs`
    /// GrowthBook gate. No GrowthBook client exists in this tree, so the
    /// production resolution is always `false` — the offline default the
    /// legacy call passes as its 3P default. The field is injected so the
    /// wire decision is testable without a live GrowthBook.
    ///
    /// VERIFIED against the last readable legacy package
    /// (`@anthropic-ai/claude-code@2.1.112`): `structured-outputs-2025-12-15`
    /// is emitted by `getAllModelBetas` only under `Tw("tengu_tool_pear")`, for
    /// a `$Q()` (first-party) provider and a capable model (`R26`). There is NO
    /// env killswitch for it in legacy — a default-ON toggle would put bytes on
    /// the wire legacy never sends, so the offline `false` stays.
    strict_tools_enabled: bool,
    /// `getFeatureValue_CACHED_MAY_BE_STALE('tengu_amber_json_tools', false)`
    /// (`src/utils/betas.ts:315`): the token-efficient-tools GrowthBook flag.
    /// Legacy makes it mutually exclusive with `strict_tools_enabled`
    /// (`!strictToolsEnabled && …`), so strict wins when both are set.
    ///
    /// VERIFIED: in `2.1.112` the flag is read (`u8("tengu_amber_json_tools",
    /// !1)`) but the resulting `$` is never pushed — the constant
    /// `token-efficient-tools-2026-03-28` does not exist in that bundle at all
    /// (only the unrelated doc string `token-efficient-tools-2025-02-19`), and
    /// there is no `CLAUDE_CODE_DISABLE_TOKEN_EFFICIENT_TOOLS` var. Enabling it
    /// by default would invent wire bytes, so it stays injectable and off.
    token_efficient_tools_enabled: bool,
}

impl BetaGates {
    fn from_env() -> Self {
        Self {
            user_type_ant: std::env::var("USER_TYPE").is_ok_and(|value| value == "ant"),
            entrypoint_cli: std::env::var("CLAUDE_CODE_ENTRYPOINT")
                .is_ok_and(|value| value == "cli"),
            disable_interleaved_thinking: env_truthy("DISABLE_INTERLEAVED_THINKING"),
            disable_experimental_betas: env_truthy("CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS"),
            disable_1m_context: env_truthy("CLAUDE_CODE_DISABLE_1M_CONTEXT"),
            use_api_context_management: env_truthy("USE_API_CONTEXT_MANAGEMENT"),
            anthropic_betas: std::env::var("ANTHROPIC_BETAS").ok(),
            // No GrowthBook client in this tree: the offline/3P default is
            // `false` for both gates, matching legacy's `false` fallback and
            // `CACHED_MAY_BE_STALE` offline behaviour.
            strict_tools_enabled: false,
            token_efficient_tools_enabled: false,
        }
    }
}

/// Legacy `isEnvTruthy` (`src/utils/envUtils.ts:32-37`): an unset or empty
/// value is false; otherwise the lower-cased, trimmed value must be `1`,
/// `true`, `yes` or `on`.
fn env_truthy(name: &str) -> bool {
    std::env::var(name)
        .is_ok_and(|value| matches!(value.to_lowercase().trim(), "1" | "true" | "yes" | "on"))
}

/// Legacy `has1mContext` → `hasContextSuffix` → `parseModelContextSuffix`
/// (`src/utils/context.ts:43-88`): a trailing `[<n>]`, `[<n>k]` or `[<n>m]`
/// marker (case-insensitive unit) whose digits parse to a finite positive
/// number over a non-empty base model.
fn has_context_suffix(model: &str) -> bool {
    let trimmed = model.trim();
    let Some(rest) = trimmed.strip_suffix(']') else {
        return false;
    };
    let Some(open) = rest.rfind('[') else {
        return false;
    };
    let body = &rest[open + 1..];
    let digits = body.strip_suffix(['k', 'K', 'm', 'M']).unwrap_or(body);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    let value_ok = digits
        .parse::<f64>()
        .is_ok_and(|value| value.is_finite() && value > 0.0);
    value_ok && !trimmed[..open].trim().is_empty()
}

/// Catalog-first `modelSupportsISP`. A known id answers from the
/// provider-adjusted descriptor (Phase 3; the first-party and
/// `opus-4`/`sonnet-4` third-party arms are separate bits); an unknown id keeps
/// the legacy canonical-name branch byte-for-byte.
fn model_supports_isp(model: &str, kind: ProviderKind) -> bool {
    crate::model_catalog::capability_or_else(
        model,
        kind,
        crate::model_catalog::ModelCapability::Isp,
        || legacy_model_supports_isp(&canonical_model_name(model), kind),
    )
}

/// Legacy `modelSupportsISP` (`src/utils/betas.ts:92-112`), minus the
/// settings-driven `interleaved_thinking` capability override
/// (`modelSupportOverrides.ts`) this transport does not read. `Anthropic`
/// carries legacy's `firstParty` arm; legacy's `foundry` arm (always true) is
/// unreachable because a Foundry base URL is an `Anthropic` client here.
///
/// Retained as the unknown-id fallback and the differential-test oracle.
fn legacy_model_supports_isp(canonical: &str, kind: ProviderKind) -> bool {
    if kind == ProviderKind::Anthropic {
        return !canonical.contains("claude-3-");
    }
    canonical.contains("claude-opus-4") || canonical.contains("claude-sonnet-4")
}

/// Catalog-first `modelSupportsContextManagement`.
fn model_supports_context_management(model: &str, kind: ProviderKind) -> bool {
    crate::model_catalog::capability_or_else(
        model,
        kind,
        crate::model_catalog::ModelCapability::ContextManagement,
        || legacy_model_supports_context_management(&canonical_model_name(model), kind),
    )
}

/// Legacy `modelSupportsContextManagement` (`src/utils/betas.ts:125-139`).
/// Retained as the unknown-id fallback and the differential-test oracle.
fn legacy_model_supports_context_management(canonical: &str, kind: ProviderKind) -> bool {
    if kind == ProviderKind::Anthropic {
        return !canonical.contains("claude-3-");
    }
    canonical.contains("claude-opus-4")
        || canonical.contains("claude-sonnet-4")
        || canonical.contains("claude-haiku-4")
}

/// Catalog-first `modelSupportsStructuredOutputs`.
fn model_supports_structured_outputs(model: &str, kind: ProviderKind) -> bool {
    crate::model_catalog::capability_or_else(
        model,
        kind,
        crate::model_catalog::ModelCapability::StructuredOutputs,
        || legacy_model_supports_structured_outputs(&canonical_model_name(model), kind),
    )
}

/// Legacy `modelSupportsStructuredOutputs` (`src/utils/betas.ts:142-156`):
/// first-party only (Bedrock/Vertex return false) and one of the six
/// structured-outputs-capable model IDs.
/// Retained as the unknown-id fallback and the differential-test oracle.
fn legacy_model_supports_structured_outputs(canonical: &str, kind: ProviderKind) -> bool {
    if kind != ProviderKind::Anthropic {
        return false;
    }
    canonical.contains("claude-sonnet-4-6")
        || canonical.contains("claude-sonnet-4-5")
        || canonical.contains("claude-opus-4-1")
        || canonical.contains("claude-opus-4-5")
        || canonical.contains("claude-opus-4-6")
        || canonical.contains("claude-haiku-4-5")
}

/// Catalog-first `vertexModelSupportsWebSearch`. The gate only runs on Vertex,
/// so that is the provider the descriptor is adjusted for.
fn vertex_model_supports_web_search(model: &str) -> bool {
    crate::model_catalog::capability_or_else(
        model,
        ProviderKind::Vertex,
        crate::model_catalog::ModelCapability::WebSearch,
        || legacy_vertex_model_supports_web_search(&canonical_model_name(model)),
    )
}

/// Legacy `vertexModelSupportsWebSearch` (`src/utils/betas.ts:114-122`).
/// Retained as the unknown-id fallback and the differential-test oracle.
fn legacy_vertex_model_supports_web_search(canonical: &str) -> bool {
    canonical.contains("claude-opus-4")
        || canonical.contains("claude-sonnet-4")
        || canonical.contains("claude-haiku-4")
}

/// Pre-catalog `isFastModeSupportedByModel` (`fastMode.ts:167-176`).
/// Retained as the unknown-id fallback and the differential-test oracle.
/// Catalog-first fast-mode gate, shared by the transport and the picker.
pub(crate) fn model_supports_fast_mode(model: &str) -> bool {
    crate::model_catalog::capability_or_else(
        model,
        ProviderKind::Anthropic,
        crate::model_catalog::ModelCapability::FastMode,
        || legacy_is_fast_mode_supported_by_model(model),
    )
}

fn legacy_is_fast_mode_supported_by_model(model: &str) -> bool {
    canonical_model_name(model).contains("opus-4-6")
}

/// Legacy `shouldIncludeFirstPartyOnlyBetas` (`src/utils/betas.ts:215-220`):
/// first-party (or Foundry, which this transport folds into `Anthropic`) and
/// no `CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS`.
fn include_first_party_only_betas(kind: ProviderKind, gates: &BetaGates) -> bool {
    kind == ProviderKind::Anthropic && !gates.disable_experimental_betas
}

/// Legacy `configureTaskBudgetParams` (`src/services/api/claude.ts:484-507`):
/// attaches `output_config.task_budget` unless the budget is absent, the
/// `output_config` already carries a `task_budget` key, or
/// `shouldIncludeFirstPartyOnlyBetas()` is false. Returns whether this call
/// attached the key; legacy pushes `task-budgets-2026-03-13` on exactly that
/// branch, so callers use the return value (or inspect the body) to gate the
/// header.
///
/// Value shape: `{type:'tokens', total}` and `remaining` only when defined
/// (`!== undefined`, so `Some(0)` is emitted).
fn apply_task_budget(
    body: &mut Value,
    task_budget: Option<&TaskBudget>,
    kind: ProviderKind,
    gates: &BetaGates,
) -> bool {
    let Some(task_budget) = task_budget else {
        return false;
    };
    if body.pointer("/output_config/task_budget").is_some()
        || !include_first_party_only_betas(kind, gates)
    {
        return false;
    }
    let mut param = json!({"type":"tokens","total":task_budget.total});
    if let Some(remaining) = task_budget.remaining {
        param["remaining"] = json!(remaining);
    }
    body["output_config"]["task_budget"] = param;
    true
}

// --- advisor (`src/utils/advisor.ts`, `src/services/api/claude.ts:1071-1121`, `:1309-1312`) ---

/// Legacy `isAgenticQuery` (`src/services/api/claude.ts:1071-1078`): the
/// `querySource` predicate legacy derives the flag from.
///
/// Legacy reads it off one string. This transport carries the same string
/// ([`ApiClient::query_source`]) *and* a caller-supplied `agentic_query` bit
/// (the rich tool-loop paths pass `true`, the one-shot text helpers `false` —
/// see `send_with_retries`). The bit alone over-claims: a `side_question`
/// client goes through the same rich path. So the advisor decisions take both
/// and count a query as agentic only when the caller says so AND the source is
/// one legacy's predicate accepts. `None` (an untagged client, which legacy has
/// no equivalent of) is not agentic — the conservative half: the header still
/// goes out, the model does not.
fn is_agentic_query_source(source: &str) -> bool {
    source.starts_with("repl_main_thread")
        || source.starts_with("agent:")
        || source == "sdk"
        || source == "hook_agent"
        || source == "verification_agent"
}

/// What one request may say about the advisor, resolved once by
/// [`advisor_request`] and consumed twice by [`ApiClient::request`]: the beta
/// header (every query, while the advisor is configured) and the server-tool
/// schema (agentic queries only).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct AdvisorRequest {
    /// Push [`ADVISOR_BETA_HEADER`] — legacy `claude.ts:1082-1084`.
    header: bool,
    /// Append the `advisor_20260301` tool with this model — legacy
    /// `claude.ts:1086-1121`, then `:1392-1399`.
    model: Option<String>,
}

/// Legacy `isAdvisorEnabled()` (`src/utils/advisor.ts:60-69`) plus the
/// `advisorModel` that rides with it, for one request.
///
/// Both halves come from the state `/advisor` already uses, never from a second
/// gate: enablement is `commands::can_user_configure_advisor` (the
/// `SlashGates::advisor_configurable` stand-in for the unreadable GrowthBook
/// config `tengu_sage_compass`, `rust/commands.rs:14537`), and the model is
/// `commands::apply_advisor_flag(state, None)` — that command's own "no flag,
/// use the persisted `advisorModel`" arm (`rust/commands.rs:19656-19668`).
/// Constructing the `SlashState` is pure (`SlashState::at` stores two paths and
/// resolves no credentials); only the settings read inside those two helpers
/// touches disk, and doing it per request is what makes a mid-session
/// `/advisor` reachable at all — legacy reads `appState.advisorModel`, an app
/// state this port does not keep (`rust/commands.rs:19642-19644`).
///
/// Named reductions, all shared with the command that owns this state: legacy's
/// `CLAUDE_CODE_DISABLE_ADVISOR_TOOL` kill switch and the
/// `tengu_sage_compass.enabled` / `canUserConfigure` split fold into the one
/// stand-in — adding either here would be exactly the second gate this port
/// does not have — `getExperimentAdvisorModels()` needs a GrowthBook client
/// this tree lacks, and the `ANTHROPIC_DEFAULT_*_MODEL` overrides are not read
/// by `commands::parse_user_specified_model` either.
///
/// `first_party` is `shouldIncludeFirstPartyOnlyBetas()`: Bedrock and Vertex
/// 400 on the header (`src/utils/advisor.ts:64-66`). Like every other
/// first-party beta in [`model_betas`], it is decided by provider kind and not
/// by the base URL, so a proxy/mTLS `ANTHROPIC_BASE_URL` takes this beta where
/// legacy's `getAPIProvider()` would say `custom`.
fn advisor_request(
    config_dir: &std::path::Path,
    first_party: bool,
    base_model: &str,
    query_source: Option<&str>,
    transport_agentic: bool,
) -> AdvisorRequest {
    if !first_party {
        return AdvisorRequest::default();
    }
    // Only `config_home` is read — `SettingsPaths::read_user_setting` walks the
    // user source alone — so `project` can carry the same path.
    let mut state = crate::commands::SlashState::at(config_dir, config_dir);
    state.gates = crate::commands::SlashGates::from_env();
    if !crate::commands::can_user_configure_advisor(&state) {
        return AdvisorRequest::default();
    }
    let persisted = crate::commands::apply_advisor_flag(&state, None)
        .ok()
        .flatten();
    AdvisorRequest {
        header: true,
        model: advisor_model_for(
            &state,
            base_model,
            persisted.as_deref(),
            transport_agentic && query_source.is_some_and(is_agentic_query_source),
        ),
    }
}

/// Legacy `claude.ts:1086-1121`, the `advisorModel` half: the configured option
/// resolved through `parseUserSpecifiedModel` + `normalizeModelStringForAPI`,
/// then dropped unless the BASE model supports an advisor and the resolved
/// model may serve as one. Both predicates are the same
/// `opus-4-6`/`sonnet-4-6`/`USER_TYPE=ant` test in legacy
/// (`src/utils/advisor.ts:89-107`); they are reached through the `/advisor`
/// command's own helpers so the two surfaces cannot disagree about a model the
/// command accepted.
fn advisor_model_for(
    state: &crate::commands::SlashState,
    base_model: &str,
    persisted: Option<&str>,
    agentic: bool,
) -> Option<String> {
    if !agentic {
        return None;
    }
    // `if (advisorOption)`: no option, and legacy's falsy `''`, means no advisor.
    let option = persisted.filter(|option| !option.is_empty())?;
    // `normalizeModelStringForAPI(parseUserSpecifiedModel(option))`: the alias
    // resolves (`opus` → `claude-opus-4-6`) and the context suffix drops.
    let resolved = crate::commands::parse_user_specified_model(state, option);
    // Legacy's `options.model` is already `parseUserSpecifiedModel`-resolved by
    // its caller, so the BASE side gets the same treatment before the test.
    let base = crate::commands::parse_user_specified_model(state, base_model);
    if !crate::commands::model_supports_advisor(state, &base) {
        return None;
    }
    crate::commands::is_valid_advisor_model(state, &resolved).then_some(resolved)
}

/// Legacy `claude.ts:1392-1399`: the advisor is a server tool, so the API
/// contract puts it in the tools array — an already-shaped
/// `{type, name, model}` object appended AFTER the cached schemas. That is why
/// [`ApiClient::request`] appends it after `apply_tool_schema_gates`: legacy's
/// `toolToAPISchema` walks `toolSchemas` only, never `extraToolSchemas`, so the
/// `CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS` allowlist must not see this entry.
/// An absent `tools` array becomes the single-element array legacy would send.
fn append_advisor_tool(body: &mut Value, model: &str) {
    let tool = json!({
        "type": ADVISOR_TOOL_TYPE,
        "name": ADVISOR_TOOL_NAME,
        "model": model,
    });
    match body.get_mut("tools").and_then(Value::as_array_mut) {
        Some(tools) => tools.push(tool),
        None => body["tools"] = json!([tool]),
    }
}

/// Legacy `isAdvisorBlock` (`src/utils/advisor.ts:36-44`): the server-tool call
/// and the result block the server tool answers with.
fn is_advisor_block(block: &Value) -> bool {
    match block.get("type").and_then(Value::as_str) {
        Some("advisor_tool_result") => true,
        Some("server_tool_use") => {
            block.get("name").and_then(Value::as_str) == Some(ADVISOR_TOOL_NAME)
        }
        _ => false,
    }
}

/// A block that keeps an assistant turn sendable on its own. Legacy's
/// placeholder condition is its complement: thinking blocks and blank text do
/// not count (`src/utils/messages.ts:5481-5495`).
fn carries_sendable_content(block: &Value) -> bool {
    match block.get("type").and_then(Value::as_str) {
        Some("thinking" | "redacted_thinking") => false,
        Some("text") => block
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(|text| !text.trim().is_empty()),
        _ => true,
    }
}

/// Legacy `stripAdvisorBlocks` (`src/utils/messages.ts:5467-5499`): drop advisor
/// blocks from ASSISTANT content only — legacy returns early for every other
/// message type — and, when nothing sendable survives, keep the turn non-empty
/// with legacy's `[Advisor response]` text block so the API never receives an
/// empty content array. Every other block is kept verbatim and in order, so an
/// ordinary `tool_use`/`tool_result` pair is untouched, which is what lets a
/// request without the beta header still carry the rest of the history.
///
/// Returns legacy's `changed` flag; the wire does not observe it.
fn strip_advisor_blocks(messages: &mut [Value]) -> bool {
    let mut changed = false;
    for message in messages.iter_mut() {
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(content) = message.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        if !content.iter().any(is_advisor_block) {
            continue;
        }
        content.retain(|block| !is_advisor_block(block));
        if !content.iter().any(carries_sendable_content) {
            content.push(json!({
                "type": "text",
                "text": "[Advisor response]",
                "citations": [],
            }));
        }
        changed = true;
    }
    changed
}

/// The request-scoped gates of legacy `toolToAPISchema`
/// (`src/utils/api.ts:119-266`) that are still reachable once the adapter has
/// serialized the tool array.
///
/// The base object is already inlined elsewhere: `providers::schema` emits
/// `name`, `description` and `input_schema` (`:169-178`), `defer_loading` is
/// written per tool (`:1514-1516`, legacy `:224-226`), and the swarm-field
/// filter (`:163-167`) lives where the definitions are built —
/// `rust/tools/agent_tool.rs::input_schema_without_swarm_fields` carries
/// `SWARM_FIELDS` for `Agent`, and `ExitPlanMode`'s schema never declares
/// `launchSwarm`/`teammateCount`. What remains is the per-request overlay, and
/// it applies to the serialized `tools` array exactly as legacy applies it to
/// the schema objects:
///
/// * `eager_input_streaming` (`:199-206`). Legacy's GrowthBook arm
///   (`tengu_fgts`) has no client in this tree and resolves to its `false`
///   default, so the env arm is the only reachable one. The provider/base-URL
///   halves are the same first-party test `decorate` uses for the client
///   request id, evaluated against the client's resolved base rather than by
///   re-reading `ANTHROPIC_BASE_URL`. Foundry folds into `Anthropic` here, so a
///   Foundry base URL would take this arm where legacy's
///   `getAPIProvider() === 'firstParty'` would not — recorded, not hidden.
/// * the `CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS` allowlist (`:243-260`).
///   Legacy keeps `name`, `description`, `input_schema` and `cache_control`
///   and strips every other key — here that is `defer_loading`, because no
///   definition in this transport carries `cache_control` (legacy's only
///   writer is the `options.cacheControl` branch at `:228-230`, which has no
///   call site; `providers::anthropic_rich_body_with` records the same audit).
///   It runs AFTER the overlay above, as legacy orders them, so the kill switch
///   also removes an eager marker.
///
/// Deliberately not applied: `strict` (`:180-192`) needs a per-tool
/// `strict: true` bit that `tools::ToolDefinition` does not carry, and its
/// `tengu_tool_pear` gate is the same offline-false flag that keeps the
/// `structured-outputs` beta out of [`model_betas`] — so no wire can observe it
/// on either side today.
///
/// Applied only to bodies that reach [`ApiClient::request`]. Counting requests
/// keep the caller-built tool arrays (`count_messages_tokens_with_api`), which
/// is legacy's own seam: `toolToAPISchema` shapes the array before the counting
/// call, and this transport has no equivalent schema-build step on that path.
/// The once-only `logStripOnce` debug line (`:268-275`) has no sink here, as
/// [`ApiClient`] records elsewhere.
/// Temporarily moves unmodified heavy top-level JSON fields (`messages`,
/// `tools`, `system`, `input`, `contents`, etc.) out of `original` into `wire`
/// while cloning only small scalar/config fields. Preserves exact key insertion
/// order in both maps under `serde_json`'s `preserve_order` feature and
/// restores every moved field into its original slot on `Drop` so retry
/// attempts always observe the untouched original body.
struct WireBodyGuard<'a> {
    original: &'a mut Value,
    wire: Value,
    moved_keys: [&'static str; 7],
    moved_len: usize,
}

impl<'a> WireBodyGuard<'a> {
    fn new(original: &'a mut Value, borrow_keys: &[&'static str]) -> Self {
        let mut moved_keys: [&'static str; 7] = [""; 7];
        let mut moved_len = 0usize;
        let wire = match &mut *original {
            Value::Object(orig_map) => {
                let mut wire_map = serde_json::Map::with_capacity(orig_map.len());
                for (key, value) in orig_map.iter_mut() {
                    if let Some(&static_key) = borrow_keys
                        .iter()
                        .find(|&&candidate| candidate == key.as_str())
                    {
                        let taken = std::mem::replace(value, Value::Null);
                        wire_map.insert(key.clone(), taken);
                        moved_keys[moved_len] = static_key;
                        moved_len += 1;
                    } else {
                        wire_map.insert(key.clone(), value.clone());
                    }
                }
                Value::Object(wire_map)
            }
            other => other.clone(),
        };
        Self {
            original,
            wire,
            moved_keys,
            moved_len,
        }
    }
}

impl Drop for WireBodyGuard<'_> {
    fn drop(&mut self) {
        if let (Value::Object(orig_map), Value::Object(wire_map)) =
            (&mut *self.original, &mut self.wire)
        {
            for &key in &self.moved_keys[..self.moved_len] {
                if let (Some(orig_slot), Some(wire_slot)) =
                    (orig_map.get_mut(key), wire_map.get_mut(key))
                {
                    *orig_slot = std::mem::take(wire_slot);
                }
            }
        }
    }
}

/// Single-pass read-only scan of serialized `messages` to detect whether
/// `strip_advisor_blocks` (when `check_advisor` is true) or
/// `strip_excess_media_items` (when media count exceeds `media_limit`) would
/// mutate the array.
fn inspect_messages_for_request(
    messages: &[Value],
    check_advisor: bool,
    media_limit: usize,
) -> (bool, bool) {
    let mut has_advisor = false;
    let mut media_count = 0usize;
    let mut has_excess_media = false;
    for message in messages {
        let Some(blocks) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        let check_this_advisor = check_advisor
            && !has_advisor
            && message.get("role").and_then(Value::as_str) == Some("assistant");
        for block in blocks {
            if check_this_advisor && is_advisor_block(block) {
                has_advisor = true;
            }
            if !has_excess_media {
                if is_media_block(block) {
                    media_count += 1;
                    if media_count > media_limit {
                        has_excess_media = true;
                    }
                }
                if !has_excess_media && is_tool_result_block(block) {
                    if let Some(nested) = block.get("content").and_then(Value::as_array) {
                        for value in nested {
                            if is_media_block(value) {
                                media_count += 1;
                                if media_count > media_limit {
                                    has_excess_media = true;
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }
        if (!check_advisor || has_advisor) && has_excess_media {
            break;
        }
    }
    (has_advisor, has_excess_media)
}

fn tool_schema_gates_may_mutate(kind: ProviderKind, first_party_base: bool) -> bool {
    kind == ProviderKind::Anthropic
        && ((first_party_base && env_truthy("CLAUDE_CODE_ENABLE_FINE_GRAINED_TOOL_STREAMING"))
            || env_truthy("CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS"))
}

fn apply_tool_schema_gates(body: &mut Value, kind: ProviderKind, first_party_base: bool) {
    let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) else {
        return;
    };
    if kind == ProviderKind::Anthropic
        && first_party_base
        && env_truthy("CLAUDE_CODE_ENABLE_FINE_GRAINED_TOOL_STREAMING")
    {
        for tool in tools.iter_mut() {
            if let Some(tool) = tool.as_object_mut() {
                tool.insert("eager_input_streaming".to_owned(), Value::Bool(true));
            }
        }
    }
    // The kill switch strips the neutral-schema extras `toolToAPISchema`
    // produces (`defer_loading`). Only the Anthropic adapter keeps those at
    // the top level; the OpenAI adapter wraps the tool as
    // `{type:"function", function:{…}}`, and retaining neutral keys there
    // would delete the envelope itself.
    if kind == ProviderKind::Anthropic && env_truthy("CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS") {
        for tool in tools.iter_mut() {
            if let Some(tool) = tool.as_object_mut() {
                tool.retain(|key, _| {
                    matches!(
                        key.as_str(),
                        "name" | "description" | "input_schema" | "cache_control"
                    )
                });
            }
        }
    }
}

/// Legacy `getAllModelBetas` (`src/utils/betas.ts:234-359`) merged with
/// `getMergedBetas` (`:387-418`) in their exact push order, restricted to the
/// gates a Rust transport request can evaluate. `kind` stands in for
/// `getAPIProvider()` (`src/utils/model/providers.ts:6-14`); SDK-supplied
/// betas (`getSdkBetas`) have no Rust caller, so the merge reduces to the
/// agentic-query pair.
///
/// GrowthBook-gated betas are resolved through injected [`BetaGates`] fields
/// (`strict_tools_enabled` / `token_efficient_tools_enabled`) with the offline
/// `false` default — no GrowthBook client exists in this tree, matching
/// legacy's `false` 3P default and `CACHED_MAY_BE_STALE` offline behaviour.
/// This port's gate shape preserves legacy's wire decision (strict wins over
/// token-efficient) and is testable without a live GrowthBook.
///
/// Deliberately not ported, because each needs state this transport does not
/// carry: the build-flag `summarize-connector-text-2026-03-13`
/// (`feature('CONNECTOR_TEXT')`) and the interactive-only
/// `redact-thinking-2026-02-12` (needs `getIsNonInteractiveSession()` and
/// `showThinkingSummaries`).
///
/// The request-scoped `advisor-tool-2026-03-01` (`claude.ts:1082`, `:1310`) is
/// NOT part of this list: [`ApiClient::request`] appends it from
/// [`advisor_request`], next to the `effort`/`task-budget` pushes below, because
/// legacy pushes it after `getMergedBetas` for every query whose advisor is
/// configured — non-agentic ones included, so they can parse advisor blocks
/// already in the history.
///
/// The other two request-scoped betas are NOT part of `getAllModelBetas` in
/// legacy either: `effort-2025-11-24` is pushed by `configureEffortParams`
/// (`claude.ts:448-461`) and `task-budgets-2026-03-13` by
/// `configureTaskBudgetParams` (`claude.ts:504-506`). Both are appended where
/// the request is assembled — `ApiClient::request` for the header and
/// `apply_task_budget` for the body — so the model list below stays unchanged.
/// Bedrock's body-array betas (`getBedrockExtraBodyParamsBetas`, `fR1`) are NOT
/// part of this list either — they are the header list INTERSECTED with
/// [`BEDROCK_BODY_BETA_HEADERS`], split out by [`ApiClient::request`] so the
/// body gets them and the header does not. Foundry has no Rust provider kind — a
/// Foundry base URL is an `Anthropic` client — so its unconditional
/// `web-search-2025-03-05` (`betas.ts:339-342`) and its always-true capability
/// answers are not reproduced; `Anthropic` keeps the `firstParty` arm.
fn model_betas(
    model: &str,
    kind: ProviderKind,
    subscriber: bool,
    agentic_query: bool,
    gates: &BetaGates,
) -> Vec<String> {
    let mut betas: Vec<String> = Vec::new();
    let canonical = canonical_model_name(model);
    let descriptor = crate::model_catalog::catalog().lookup_known(model, kind);
    let standard_beta = descriptor.map_or_else(
        || !canonical.contains("haiku"),
        |descriptor| descriptor.capabilities.standard_beta,
    );
    if standard_beta {
        betas.push(CLAUDE_CODE_BETA_HEADER.to_owned());
        if gates.user_type_ant && gates.entrypoint_cli {
            betas.push(CLI_INTERNAL_BETA_HEADER.to_owned());
        }
    }
    if subscriber {
        betas.push(OAUTH_BETA_HEADER.to_owned());
    }
    let one_million_context = descriptor.map_or_else(
        || canonical.contains("claude-"),
        |descriptor| descriptor.capabilities.one_million_context,
    );
    if !gates.disable_1m_context && has_context_suffix(model) && one_million_context {
        betas.push(CONTEXT_1M_BETA_HEADER.to_owned());
    }
    if !gates.disable_interleaved_thinking && model_supports_isp(model, kind) {
        betas.push(INTERLEAVED_THINKING_BETA_HEADER.to_owned());
    }
    let ant_opted_into_tool_clearing = gates.use_api_context_management && gates.user_type_ant;
    if include_first_party_only_betas(kind, gates)
        && (ant_opted_into_tool_clearing || model_supports_context_management(model, kind))
    {
        betas.push(CONTEXT_MANAGEMENT_BETA_HEADER.to_owned());
    }
    // Legacy `getAllModelBetas` strict/token-efficient pair (`betas.ts:309-334`):
    // mutually exclusive (API rejects strict + token-efficient together), strict
    // wins, first-party-only, and ─ after context-management, before web-search.
    let strict_tools_enabled = gates.strict_tools_enabled;
    let token_efficient_tools_enabled =
        !strict_tools_enabled && gates.token_efficient_tools_enabled;
    if include_first_party_only_betas(kind, gates)
        && model_supports_structured_outputs(model, kind)
        && strict_tools_enabled
    {
        betas.push(STRUCTURED_OUTPUTS_BETA_HEADER.to_owned());
    }
    if gates.user_type_ant
        && include_first_party_only_betas(kind, gates)
        && token_efficient_tools_enabled
    {
        betas.push(TOKEN_EFFICIENT_TOOLS_BETA_HEADER.to_owned());
    }
    if kind == ProviderKind::Vertex && vertex_model_supports_web_search(model) {
        betas.push(WEB_SEARCH_BETA_HEADER.to_owned());
    }
    if include_first_party_only_betas(kind, gates) {
        betas.push(PROMPT_CACHING_SCOPE_BETA_HEADER.to_owned());
    }
    if let Some(extra) = &gates.anthropic_betas {
        betas.extend(
            extra
                .split(',')
                .map(str::trim)
                .filter(|beta| !beta.is_empty())
                .map(str::to_owned),
        );
    }
    // `getMergedBetas`'s `isAgenticQuery` tail: non-Haiku models already carry
    // these at the front, so the pair only ever appends for Haiku.
    if agentic_query {
        if !betas.iter().any(|beta| beta == CLAUDE_CODE_BETA_HEADER) {
            betas.push(CLAUDE_CODE_BETA_HEADER.to_owned());
        }
        if gates.user_type_ant
            && gates.entrypoint_cli
            && !betas.iter().any(|beta| beta == CLI_INTERNAL_BETA_HEADER)
        {
            betas.push(CLI_INTERNAL_BETA_HEADER.to_owned());
        }
    }
    betas
}

/// Use a per-read budget so a progressing stream can outlive the client timeout.
/// Aggregate callers also apply it as a request-level total deadline through
/// [`send_request_cancelable`]; streaming callers retain these idle semantics.
fn http_client_with_timeout(timeout: Duration, base: &Url) -> Result<AsyncClient> {
    http_client_builder(timeout, base)?
        .build()
        .context("could not initialize HTTP client")
}

/// Local model servers must never inherit a host's system proxy. Reqwest
/// enables system-proxy discovery by default on Windows; without this a
/// `127.0.0.1:11434` Ollama endpoint (and every loopback test server) can be
/// routed to an unreachable corporate proxy and wait for the request timeout.
fn is_loopback_base(base: &Url) -> bool {
    let Some(host) = base.host_str() else {
        return false;
    };
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

fn http_client_builder(timeout: Duration, base: &Url) -> Result<reqwest::ClientBuilder> {
    let mut builder = AsyncClient::builder()
        // Provider credentials and request bodies stay on the configured endpoint.
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(timeout)
        .pool_idle_timeout(Duration::from_secs(30))
        .pool_max_idle_per_host(20)
        .user_agent(user_agent());
    if is_loopback_base(base) {
        // A configured proxy must not re-enable itself for a local endpoint.
        builder = builder.no_proxy();
    } else if let Some(proxy) = explicit_proxy()? {
        builder = builder.proxy(proxy);
    }
    if let Some(identity) = mtls::mtls_identity()? {
        builder = builder.identity(identity);
    }
    for ca in extra_ca_certificates()?.into_iter().flatten() {
        builder = builder.add_root_certificate(ca);
    }
    Ok(builder)
}

/// Legacy `getCACertificates` (`src/utils/caCerts.ts:30-95`) for the one
/// runtime knob a Rust binary can honour: `NODE_EXTRA_CA_CERTS`. The
/// `--use-system-ca` arm is a Node option with no equivalent here; rustls
/// already trusts the platform/webpki roots.
fn extra_ca_certificates() -> Result<Option<Vec<Certificate>>> {
    let Some(path) = std::env::var("NODE_EXTRA_CA_CERTS")
        .ok()
        .filter(|path| !path.is_empty())
    else {
        return Ok(None);
    };
    extra_ca_certificates_from_path(std::path::Path::new(&path))
}

fn extra_ca_certificates_from_path(path: &std::path::Path) -> Result<Option<Vec<Certificate>>> {
    extra_ca_certificates_from_path_with_limit(path, MAX_EXTRA_CA_CERTIFICATE_BYTES)
}

fn extra_ca_certificates_from_path_with_limit(
    path: &std::path::Path,
    max_bytes: u64,
) -> Result<Option<Vec<Certificate>>> {
    let pem = mtls::read_pem_file_bounded(path, max_bytes)
        .with_context(|| format!("could not read NODE_EXTRA_CA_CERTS at {}", path.display()))?;
    Certificate::from_pem_bundle(&pem)
        .map(Some)
        .context("NODE_EXTRA_CA_CERTS did not contain a PEM certificate")
}

#[cfg(test)]
mod pem_read_bounds_tests {
    use super::*;

    #[test]
    fn extra_ca_reader_rejects_one_byte_over_before_pem_parsing() {
        let directory = tempfile::tempdir().expect("synthetic CA directory");
        let path = directory.path().join("ca.pem");
        std::fs::write(&path, b"synthetic-ca-body").unwrap();

        let exact = extra_ca_certificates_from_path_with_limit(&path, 17);
        assert!(
            exact.is_ok(),
            "the exact byte limit is accepted for parsing"
        );
        let over = extra_ca_certificates_from_path_with_limit(&path, 16).unwrap_err();
        assert!(
            over.to_string()
                .contains("could not read NODE_EXTRA_CA_CERTS")
        );
        assert!(!format!("{over:#}").contains("synthetic-ca-body"));
    }

    #[test]
    fn extra_ca_missing_file_fails_closed() {
        let directory = tempfile::tempdir().expect("synthetic CA directory");
        assert!(extra_ca_certificates_from_path(&directory.path().join("missing.pem")).is_err());
    }
}

/// Legacy `timeout: parseInt(process.env.API_TIMEOUT_MS || String(600 * 1000), 10)`.
///
/// The value is resolved per client so an operator that exports `API_TIMEOUT_MS`
/// after process start still gets it honoured on the next `ApiClient`.
pub fn request_timeout() -> Duration {
    resolve_request_timeout(std::env::var("API_TIMEOUT_MS").ok().as_deref())
}

/// Pure half of [`request_timeout`], so the precedence rules are testable
/// without mutating process-global environment (other tests in this binary
/// construct clients and would race on a shared `API_TIMEOUT_MS`).
///
/// A missing or unparseable value, and `0`, fall back to the legacy default:
/// `parseInt` yields `NaN`/`0` there and `||` then supplies 600000. A negative
/// value also falls back rather than reproducing legacy's `parseInt("-5")` →
/// `-5`, which would arm an already-expired timer — a nonsense input, and a
/// deliberately safer divergence from it.
pub fn resolve_request_timeout(raw: Option<&str>) -> Duration {
    raw.and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|millis| *millis > 0)
        .map(Duration::from_millis)
        .unwrap_or(LEGACY_REQUEST_TIMEOUT)
}

/// Legacy `STREAM_IDLE_TIMEOUT_MS` default — `parseInt(... || '', 10) || 90_000`
/// at `src/services/api/claude.ts:2010-2011`.
const LEGACY_STREAM_IDLE_TIMEOUT_MS: u64 = 90_000;
/// Legacy `claude.ts:2472` verbatim. This is the string the watchdog's abort
/// surfaces as, so a downstream matcher on it keeps working.
pub const STREAM_IDLE_ABORT_MESSAGE: &str = "Stream idle timeout - no chunks received";

/// Legacy `isEnvTruthy` (`src/utils/envUtils.ts:32-37`): an ALLOWLIST of
/// `1`/`true`/`yes`/`on` after trim + lowercase. Anything else — including `2`,
/// `xyz` and `NOPE` — is false, and so is an unset or empty variable. The
/// documented trap in this port is a denylist (`!in {0,false,no,off}`), which
/// accepts every arbitrary string; this is deliberately not that.
fn legacy_env_truthy(raw: Option<&str>) -> bool {
    match raw {
        Some(value) => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        None => false,
    }
}

/// Legacy `isEnvTruthy(process.env.CLAUDE_ENABLE_STREAM_WATCHDOG)`
/// (`claude.ts:2007-2009`).
pub fn stream_watchdog_enabled_from(raw: Option<&str>) -> bool {
    legacy_env_truthy(raw)
}

/// Resolve `CLAUDE_ENABLE_STREAM_WATCHDOG`. The watchdog is OFF unless the
/// environment says so, exactly as legacy arms it.
pub fn stream_watchdog_enabled() -> bool {
    stream_watchdog_enabled_from(
        std::env::var("CLAUDE_ENABLE_STREAM_WATCHDOG")
            .ok()
            .as_deref(),
    )
}

/// Legacy `parseInt(process.env.CLAUDE_STREAM_IDLE_TIMEOUT_MS || '', 10) || 90_000`
/// (`claude.ts:2010-2011`).
///
/// `parseInt(_, 10)` is a *prefix* parse, not a whole-string one: it skips
/// leading whitespace, takes an optional sign, and consumes digits up to the
/// first non-digit — so `"90s"` is `90` and `"1e3"` is `1`, both of which
/// `str::parse::<u64>()` would reject. The `|| 90_000` then replaces `NaN` and
/// `0` with the default, which is why `"abc"`, `""` and `"0"` all fall back.
///
/// One recorded divergence: a negative value. Legacy's `-5` is truthy, so it
/// arms an already-expired timer and aborts the first chunk instantly; this
/// falls back to the default instead, mirroring the same decision already
/// documented on [`resolve_request_timeout`] for `API_TIMEOUT_MS`. A negative
/// idle ceiling is nonsense input, and reproducing it would turn a typo into an
/// unusable client.
pub fn resolve_stream_idle_timeout(raw: Option<&str>) -> Duration {
    // `|| 90_000`: `parseInt` yields NaN for junk and 0 for "0"/""/"+0", all
    // falsy in JS and all replaced by the default. A negative parses truthy in
    // JS and is deliberately NOT reproduced (see the doc above).
    Duration::from_millis(match parse_int_prefix(raw) {
        Some(millis) if millis > 0 => millis as u64,
        _ => LEGACY_STREAM_IDLE_TIMEOUT_MS,
    })
}

/// The `parseInt(value, 10)` half of [`resolve_stream_idle_timeout`], split out
/// so the prefix rule is assertable on its own.
fn parse_int_prefix(raw: Option<&str>) -> Option<i64> {
    let text = raw?.trim();
    if text.is_empty() {
        return None;
    }
    let (sign, digits) = match text.strip_prefix('-') {
        Some(rest) => (-1i64, rest),
        None => (1i64, text.strip_prefix('+').unwrap_or(text)),
    };
    let prefix: String = digits.chars().take_while(|c| c.is_ascii_digit()).collect();
    if prefix.is_empty() {
        return None;
    }
    prefix.parse::<i64>().ok().map(|value| sign * value)
}

/// How the idle watchdog's abort surfaces to the caller: a typed error so the
/// stream path can tell it apart from a provider failure without matching on
/// prose, carrying legacy's exact message.
#[derive(Debug, Clone, Copy)]
pub struct StreamIdleTimeout;

impl std::fmt::Display for StreamIdleTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(STREAM_IDLE_ABORT_MESSAGE)
    }
}

impl std::error::Error for StreamIdleTimeout {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProviderResponseTooLarge {
    limit: usize,
}

impl std::fmt::Display for ProviderResponseTooLarge {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "provider response body exceeds {} bytes",
            self.limit
        )
    }
}

impl std::error::Error for ProviderResponseTooLarge {}

fn record_provider_response_chunk(
    total: &mut usize,
    chunk_bytes: usize,
    limit: usize,
) -> Result<()> {
    let Some(next) = total.checked_add(chunk_bytes) else {
        return Err(ProviderResponseTooLarge { limit }.into());
    };
    if next > limit {
        return Err(ProviderResponseTooLarge { limit }.into());
    }
    *total = next;
    Ok(())
}

fn response_content_length_exceeds_limit(length: Option<u64>, limit: usize) -> bool {
    length.is_some_and(|length| length > limit as u64)
}

/// The transport ended before the provider signalled that this turn was final.
#[derive(Debug)]
pub(crate) struct IncompleteProviderStream;

/// A provider tool call whose arguments cannot safely reach a tool host.
/// Contains no remote argument text, tool name, or id: diagnostics (including
/// Debug and Responses redaction) must not expose opaque provider state.
#[derive(Clone, Copy, Debug)]
pub struct InvalidProviderToolArguments {
    reason: &'static str,
    incomplete_json: bool,
}

impl InvalidProviderToolArguments {
    pub(crate) fn invalid_json(error: &serde_json::Error) -> Self {
        Self {
            reason: "expected one complete JSON object",
            incomplete_json: error.is_eof(),
        }
    }

    pub(crate) fn invalid_field() -> Self {
        Self {
            reason: "missing or invalid arguments field",
            incomplete_json: false,
        }
    }

    pub(crate) fn invalid_identity() -> Self {
        Self {
            reason: "missing, blank, duplicate, or changed tool call identity",
            incomplete_json: false,
        }
    }

    pub(crate) fn invalid_block_update() -> Self {
        Self {
            reason: "native block delta does not match an open block",
            incomplete_json: false,
        }
    }

    pub(crate) fn expected_object() -> Self {
        Self {
            reason: "expected a JSON object",
            incomplete_json: false,
        }
    }

    pub(crate) fn inconsistent_snapshot() -> Self {
        Self {
            reason: "arguments snapshot differs from streamed deltas",
            incomplete_json: false,
        }
    }

    pub(crate) fn is_incomplete_json(&self) -> bool {
        self.incomplete_json
    }

    fn find(error: &anyhow::Error) -> Option<&Self> {
        find_typed::<Self>(error).or_else(|| {
            find_typed::<StreamIterationFailure>(error)
                .and_then(|iteration| Self::find(&iteration.0))
        })
    }

    /// Recognizes validation failures through anyhow context and the stream
    /// iteration wrapper, which intentionally does not expose its source.
    pub fn is(error: &anyhow::Error) -> bool {
        Self::find(error).is_some()
    }
}

impl std::fmt::Display for InvalidProviderToolArguments {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "invalid provider tool arguments: {}",
            self.reason
        )
    }
}

impl std::error::Error for InvalidProviderToolArguments {}

impl IncompleteProviderStream {
    pub(crate) fn is(error: &anyhow::Error) -> bool {
        find_typed::<Self>(error).is_some()
            || find_typed::<StreamIterationFailure>(error).is_some_and(|err| Self::is(&err.0))
    }
}

impl std::fmt::Display for IncompleteProviderStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("incomplete provider stream: missing completion marker")
    }
}

impl std::error::Error for IncompleteProviderStream {}

/// A rich-stream failure raised AFTER the HTTP response was acquired — a
/// malformed frame, a body read that died mid-stream, or retries exhausted by
/// one of those. It exists only to carry that provenance to
/// [`ApiClient::stream_rich`]: legacy's fallback catch surrounds the iteration
/// loop and not the stream-acquisition call (`claude.ts:2600-2705` vs the outer
/// catch at `:2720`), so a 400/401/500 from creation must NOT be re-issued as a
/// blocking request, while every error from this wrapper must be.
#[derive(Debug)]
struct StreamIterationFailure(anyhow::Error);

impl std::fmt::Display for StreamIterationFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, formatter)
    }
}

impl std::error::Error for StreamIterationFailure {
    // Deliberately no `source`: the wrapper is a provenance tag, and exposing
    // the inner error would make `{:#}` print the same message twice.
}

/// Whether `error` came from consuming an acquired stream (see
/// [`StreamIterationFailure`]).
fn is_stream_iteration_failure(error: &anyhow::Error) -> bool {
    error.downcast_ref::<StreamIterationFailure>().is_some()
}

/// Legacy `CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK` (`claude.ts:2607-2612`,
/// same `isEnvTruthy` allowlist). When set, legacy rethrows the streaming error
/// instead of falling back, so nothing retries; the port keeps its replay
/// budget for every other failure. Only the env half of the legacy gate is
/// reachable from this module — the `tengu_disable_streaming_to_non_streaming_fallback`
/// remote-config value has no client here.
pub fn nonstreaming_fallback_disabled_from(raw: Option<&str>) -> bool {
    legacy_env_truthy(raw)
}

/// Whether a watchdog abort may be replayed, read from the environment at the
/// moment it is needed (so an operator exporting the var after process start
/// gets it honoured, matching how [`request_timeout`] resolves per call).
///
/// Legacy's catch block rethrows when the fallback is disabled and otherwise
/// re-issues the turn; that distinction is what this gate reproduces.
fn stream_idle_replay_enabled() -> bool {
    !nonstreaming_fallback_disabled_from(
        std::env::var("CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK")
            .ok()
            .as_deref(),
    )
}

/// What one watchdog tick decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamIdleSignal {
    /// Legacy `logForDebugging('Streaming idle warning: …', {level:'warn'})` +
    /// `logForDiagnosticsNoPII('warn','cli_streaming_idle_warning')`.
    Warn,
    /// Legacy `logForDiagnosticsNoPII('error','cli_streaming_idle_timeout')`
    /// followed by `releaseStreamResources()`.
    Abort,
}

/// Legacy `STALL_THRESHOLD_MS` (`claude.ts:2069`).
const STALL_THRESHOLD: Duration = Duration::from_secs(30);

/// Observable record of what the watchdog and stall accounting did for one
/// client. The port has no debug-log sink, so the `logForDebugging` lines legacy
/// emits for this feature cannot be landed, and its `logEvent` telemetry dispatch
/// is inert in this fork (`rust/analytics.rs` module header: `logEvent` and
/// `logEventAsync` have empty bodies). These counters carry the same information
/// those calls would have printed; `last_request_id` is the precedent for
/// exposing a client-scoped diagnostic this way.
#[derive(Debug, Default, Clone, Copy)]
pub struct StreamIdleStats {
    /// `cli_streaming_idle_warning` emissions (legacy `claude.ts:2033-2043`).
    pub warnings: usize,
    /// `cli_streaming_idle_timeout` emissions — each is one aborted stream
    /// (legacy `claude.ts:2044-2060`).
    pub aborts: usize,
    /// Legacy `stallCount` (`claude.ts:2085-2091`): gaps over
    /// [`STALL_THRESHOLD`] between consecutive chunks.
    pub stalls: usize,
    /// Legacy `totalStallTime` (`claude.ts:2087`) in milliseconds.
    pub total_stall_ms: u64,
}

impl StreamIdleStats {
    /// Charge one inter-event gap, returning whether legacy would have counted
    /// it as a stall.
    ///
    /// This is `STALL_THRESHOLD_MS` accounting, not the watchdog: it is always on
    /// (legacy has no gate on it) and it never aborts anything — it only
    /// observes. Two details of the legacy comparison are load-bearing:
    ///
    /// * `claude.ts:2085` is a strict `>`, so a gap of *exactly* 30 s is not a
    ///   stall. Using `>=` here would over-count at the boundary.
    /// * The first gap of a stream is not charged at all, because the caller
    ///   withholds time-to-first-event — legacy's `lastEventTime: number | null
    ///   = null` at `claude.ts:2068`.
    ///
    /// Legacy's emissions for a stall are `logForDebugging` and the inert
    /// `logEvent('tengu_streaming_stall')`; it does NOT reach
    /// `logForDiagnosticsNoPII` here, so this port emits no diagnostics line for
    /// a stall either. The counter is the whole observable.
    fn note_gap(&mut self, gap: Duration) -> bool {
        if gap <= STALL_THRESHOLD {
            return false;
        }
        self.stalls += 1;
        self.total_stall_ms += gap.as_millis() as u64;
        true
    }
}

/// Per-attempt idle watchdog, porting `claude.ts:2013-2062`.
///
/// Legacy arms two `setTimeout`s — a warning at `STREAM_IDLE_TIMEOUT_MS / 2`
/// (`:2012`) and the abort at the full timeout — and calls `resetStreamIdleTimer()`
/// from the top of every iteration of the chunk loop (`:2079`), so the window
/// measures time *since the last chunk*, never total stream duration. This port
/// has no event loop to park timers on, so the same thing is expressed as a
/// deadline re-armed on each chunk and polled by the read loop's existing 25 ms
/// tick. The first chunk is included in the window: legacy arms the timer at
/// `:2062` before the loop, so time-to-first-chunk counts against it (only the
/// separate `STALL_THRESHOLD_MS` accounting deliberately skips TTFB).
#[derive(Debug, Clone, Copy)]
struct StreamIdleWatchdog {
    /// `None` = disabled; the CodeNess port represents the legacy disabled state with no timeout.
    timeout: Option<Duration>,
}

impl StreamIdleWatchdog {
    fn new(timeout: Option<Duration>) -> Self {
        Self { timeout }
    }

    /// In the CodeNess port, the legacy stream-watchdog flag gates the feature, and the timeout is
    /// read from `CLAUDE_STREAM_IDLE_TIMEOUT_MS` whether or not it is used —
    /// exactly as legacy evaluates both at `claude.ts:2007-2011`.
    fn from_env() -> Self {
        let enabled = stream_watchdog_enabled();
        if !enabled {
            return Self::new(None);
        }
        Self::new(Some(resolve_stream_idle_timeout(
            std::env::var("CLAUDE_STREAM_IDLE_TIMEOUT_MS")
                .ok()
                .as_deref(),
        )))
    }

    /// The halfway point, computed the way legacy computes it: `timeout / 2`,
    /// which for an odd millisecond value is a truncated integer division.
    fn warning_at(&self) -> Option<Duration> {
        // Legacy `STREAM_IDLE_TIMEOUT_MS / 2` operates on the integer millis,
        // so 90_001ms warns at 45_000ms, not 45_000.5ms.
        self.timeout
            .map(|timeout| Duration::from_millis(timeout.as_millis() as u64 / 2))
    }

    /// Decide what to do for a stream that has been silent for `idle`. Emits at
    /// most one warning per armed window (legacy clears the warning timer on
    /// every reset, so a warning can repeat across chunks but never twice
    /// inside one window) and reports the abort once.
    fn observe(&self, idle: Duration, warned: &mut bool) -> Option<StreamIdleSignal> {
        let timeout = self.timeout?;
        if idle >= timeout {
            return Some(StreamIdleSignal::Abort);
        }
        if !*warned && self.warning_at().is_some_and(|at| idle >= at) {
            *warned = true;
            return Some(StreamIdleSignal::Warn);
        }
        None
    }
}

/// `getProxyUrl` (`src/utils/proxy.ts:77-79`): legacy prefers the lowercase
/// spellings over the uppercase ones, in `https`-before-`http` order. The
/// fork-specific `CODENESS_*` names stay ahead of that chain.
const PROXY_ENV_VARS: [&str; 7] = [
    "CODENESS_HTTPS_PROXY",
    "CODENESS_HTTP_PROXY",
    "CODENESS_PROXY",
    "https_proxy",
    "HTTPS_PROXY",
    "http_proxy",
    "HTTP_PROXY",
];

/// The first configured proxy variable, with its name so a malformed URL can
/// name the variable the user set. Legacy's `||` chain treats an empty value
/// as unset; whitespace is trimmed for the same reason.
fn proxy_env_var(env: impl Fn(&str) -> Option<String>) -> Option<(&'static str, String)> {
    PROXY_ENV_VARS.into_iter().find_map(|name| {
        env(name)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .map(|value| (name, value))
    })
}

/// `getNoProxy` (`src/utils/proxy.ts:86-88`): lowercase wins over uppercase.
fn no_proxy_env_var(env: impl Fn(&str) -> Option<String>) -> Option<String> {
    ["no_proxy", "NO_PROXY"]
        .into_iter()
        .find_map(|name| env(name).filter(|value| !value.is_empty()))
}

/// Explicit proxy override. Without one, reqwest's own system-proxy detection
/// honours `HTTP_PROXY`, `HTTPS_PROXY` and `NO_PROXY`. With one, the custom
/// interceptor applies legacy's `NO_PROXY` matcher per request, which reqwest's
/// static `Proxy::all` rule cannot express.
fn explicit_proxy() -> Result<Option<Proxy>> {
    let Some((name, value)) = proxy_env_var(|name| std::env::var(name).ok()) else {
        return Ok(None);
    };
    let proxy_url = Url::parse(&value).with_context(|| format!("invalid proxy URL in {name}"))?;
    let no_proxy = no_proxy_env_var(|name| std::env::var(name).ok());
    Ok(Some(Proxy::custom(move |url| {
        crate::proxy_bypass::proxy_url_for_target(&proxy_url, url, no_proxy.as_deref())
    })))
}

/// Build the signer for providers whose credentials are not a static API key.
/// Without one, `ApiClient` fails closed at request time instead of sending an
/// unauthenticated request.
fn provider_signer(kind: ProviderKind) -> Result<Option<Arc<dyn RequestSigner>>> {
    let variable = match kind {
        ProviderKind::Bedrock => "CODENESS_BEDROCK_BEARER_TOKEN",
        ProviderKind::Vertex => "CODENESS_VERTEX_ACCESS_TOKEN",
        _ => return Ok(None),
    };
    match std::env::var(variable) {
        Ok(token) if !token.trim().is_empty() => Ok(Some(Arc::new(StaticTokenSigner::new(token)?))),
        _ => Ok(None),
    }
}

/// Legacy `randomUUID()` for `x-client-request-id`, so a timeout with no server
/// response can still be correlated with server logs.
fn request_id() -> String {
    new_uuid()
}

/// A v4 UUID, the same generator legacy uses for `uuid: randomUUID()` on every
/// SDK message and `result` envelope (`src/entrypoints/sdk/coreSchemas.ts:1247`
/// types it as a plain string, and `src/QueryEngine.ts:868`/`:998`/`:1041`/`:1100`
/// fill it this way). Exposed so the output layer stamps identifiers with the
/// same shape the transport puts in its headers rather than inventing its own.
pub fn new_uuid() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|value| value.as_nanos())
            .unwrap_or(0);
        bytes.copy_from_slice(&nanos.to_le_bytes());
    }
    // RFC 4122 version 4, variant 1.
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut id = String::with_capacity(36);
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            id.push('-');
        }
        let _ = write!(id, "{byte:02x}");
    }
    id
}

/// ISO-8601 UTC timestamp in the shape legacy stamps on SDK messages
/// (`new Date().toISOString()`, e.g. `2026-11-07T09:32:32.123Z`). Used for the
/// system/informational envelope's `timestamp` (`createSystemMessage`).
pub fn new_uuid_iso() -> String {
    crate::timestamps::now_iso()
}

/// Process-level `STATE.sessionId` (`src/bootstrap/state.ts:447` mints it at
/// bootstrap, `:476` replaces it on resume/switch/new, `getSessionId()` feeds
/// `getAPIMetadata`). One value per process, swapped ONLY where the port swaps
/// the live session for a DIFFERENT conversation (open, mid-session resume,
/// branch, `/clear`-new) — compaction keeps the id in both implementations.
/// An unset slot mints lazily, which is also the `--no-session-persistence`
/// shape: legacy has a session id for the process even when nothing persists.
static PROCESS_SESSION_ID: Mutex<Option<String>> = Mutex::new(None);

pub fn process_session_id() -> String {
    let mut slot = PROCESS_SESSION_ID.lock().unwrap_or_else(|poisoned| {
        // Lock poisoned means another thread panicked while holding it.
        // Recover by clearing the poison and using the value anyway.
        poisoned.into_inner()
    });
    slot.get_or_insert_with(new_uuid).clone()
}

/// Bind the process session id to a session the run is now living in.
pub fn set_process_session_id(id: &str) {
    *PROCESS_SESSION_ID
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(id.to_owned());
}

/// `getAPIMetadata` (`src/services/api/claude.ts:509-534`) as a pure function:
/// legacy's object is `{...extra, device_id, account_uuid, session_id}` and the
/// WHOLE thing travels as one `jsonStringify` string under `user_id`.
///
/// [`crate::json::stringify_js`] is that same `JSON.stringify`: the crate's
/// `serde_json` enables `preserve_order`, so the spread's insertion order
/// (`extra` first, then the three fixed keys) survives, and number/string
/// spelling follows JS rather than `serde_json`.
///
/// `account_uuid` is `""` for the same reason legacy's own `?? ''` fires: the
/// port's OAuth store (`rust/auth.rs` StoredOAuth) carries no account uuid at
/// all, so even a logged-in run has nothing to report and legacy's fallback
/// string is byte-identical. Closing that needs the account-info store ported,
/// which is a separate gap; this function takes the value as a parameter so
/// that port changes only its caller.
pub fn api_metadata_value(
    device_id: &str,
    account_uuid: &str,
    session_id: &str,
    extra: Option<&Value>,
) -> Value {
    let mut user_id = serde_json::Map::new();
    // legacy merges CLAUDE_CODE_EXTRA_METADATA only when it parses to an
    // OBJECT (`:514-516` — arrays and scalars are rejected and logged). The
    // log line has no sink in this build (no debug logger yet — the same
    // missing subsystem `mcp serve -d` records), so a rejected value is
    // dropped exactly as legacy drops it from the payload, silently.
    if let Some(Value::Object(map)) = extra {
        for (key, value) in map {
            user_id.insert(key.clone(), value.clone());
        }
    }
    user_id.insert("device_id".into(), device_id.into());
    user_id.insert("account_uuid".into(), account_uuid.into());
    user_id.insert("session_id".into(), session_id.into());
    json!({ "user_id": crate::json::stringify_js(&Value::Object(user_id)) })
}

/// The live-value wrapper callers use when they have no config/settings in
/// scope — the provider body builders, which legacy feeds
/// `metadata: getAPIMetadata()` unconditionally.
pub fn api_metadata() -> Value {
    let extra = std::env::var("CLAUDE_CODE_EXTRA_METADATA")
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
    api_metadata_value(
        &crate::config::process_device_id(),
        // See `api_metadata_value`: no account-info store in this port yet.
        "",
        &process_session_id(),
        extra.as_ref(),
    )
}

fn response_request_id(headers: &HeaderMap) -> Option<String> {
    headers
        .get("request-id")
        .or_else(|| headers.get("x-request-id"))
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

// Bound concurrent provider I/O across all clients, including live response bodies.
const MAX_TRANSPORT_WORKERS: usize = 32;
static TRANSPORT_WORKERS: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug)]
struct TransportWorkerPermit;
impl TransportWorkerPermit {
    fn acquire() -> Result<Self> {
        // `fetch_update` is the 1.98-compatible spelling of the method renamed
        // to `try_update` in 1.100; this crate's MSRV is 1.98.
        #[allow(deprecated)]
        let _ = TRANSPORT_WORKERS
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < MAX_TRANSPORT_WORKERS).then_some(count + 1)
            })
            .map_err(|_| anyhow::anyhow!("provider transport worker capacity exceeded; outstanding sockets must finish or time out"))?;
        Ok(Self)
    }
}
impl Drop for TransportWorkerPermit {
    fn drop(&mut self) {
        TRANSPORT_WORKERS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Keep the slot from dispatch through body consumption, including the time
/// spent inspecting headers. Dropping an unread response releases the slot.
#[derive(Debug)]
struct ProviderResponse {
    response: reqwest::Response,
    _permit: TransportWorkerPermit,
}

impl ProviderResponse {
    fn status(&self) -> StatusCode {
        self.response.status()
    }

    fn headers(&self) -> &HeaderMap {
        self.response.headers()
    }
}

/// Keep polling the same future across cancellation ticks so a slow operation
/// retains its original deadline. A cancelled wait drops its pending I/O here.
fn wait_for_provider_io<T: Send>(
    future: impl std::future::Future<Output = T> + Send,
    cancel: &CancellationToken,
    mut observe: impl FnMut() -> Result<()> + Send,
) -> Result<T> {
    cancel.check()?;
    crate::runtime::block_on_io(async {
        tokio::pin!(future);
        loop {
            tokio::select! {
                value = &mut future => {
                    cancel.check()?;
                    return Ok(value);
                }
                _ = tokio::time::sleep(Duration::from_millis(25)) => {
                    cancel.check()?;
                    observe()?;
                }
            }
        }
    })
}

fn send_request_cancelable(
    request: RequestBuilder,
    cancel: &CancellationToken,
    deadline: crate::transport_deadline::BlockingResponseDeadline,
) -> Result<reqwest::Result<ProviderResponse>> {
    send_request_observing_dispatch(request, cancel, deadline, || {})
}

fn send_request_observing_dispatch(
    request: RequestBuilder,
    cancel: &CancellationToken,
    deadline: crate::transport_deadline::BlockingResponseDeadline,
    on_dispatch: impl FnOnce() + Send,
) -> Result<reqwest::Result<ProviderResponse>> {
    cancel.check()?;
    let permit = TransportWorkerPermit::acquire()?;
    let sent = wait_for_provider_io(
        async move {
            // Record only once transport capacity and a valid request exist.
            let (client, built) = request.build_split();
            let request = RequestBuilder::from_parts(client, built?);
            on_dispatch();
            crate::transport_deadline::send_with_response_deadline_async(request, deadline).await
        },
        cancel,
        || Ok(()),
    )?;
    Ok(sent.map(|response| ProviderResponse {
        response,
        _permit: permit,
    }))
}

/// Typed classification for a failed transport send. `reqwest`'s typed
/// predicates are the only input; no rendered message is inspected.
fn request_error_kind(error: &reqwest::Error) -> ProviderErrorKind {
    if error.is_connect() || error.is_timeout() || error.is_request() {
        ProviderErrorKind::Retryable(RetryableErrorKind::Transport)
    } else {
        ProviderErrorKind::Protocol(ProtocolErrorKind::Other)
    }
}

fn is_json_response_content_type(content_type: &str) -> bool {
    let media_type = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    media_type == "application/json"
        || media_type
            .strip_prefix("application/")
            .is_some_and(|subtype| {
                subtype.len() > "+json".len()
                    && subtype.ends_with("+json")
                    && subtype.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte)
                    })
            })
}

/// Drive the aggregate read on the caller's behalf, checking cancellation both
/// during blocked I/O and between immediately available chunks.
fn read_response_cancelable(
    mut response: ProviderResponse,
    cancel: &CancellationToken,
) -> Result<Vec<u8>> {
    cancel.check()?;
    let limit = MAX_PROVIDER_RESPONSE_BYTES;
    if response_content_length_exceeds_limit(response.response.content_length(), limit) {
        bail!(
            "could not read provider response body: provider response body exceeds {limit} bytes"
        );
    }
    wait_for_provider_io(
        async {
            let mut bytes = Vec::new();
            while let Some(chunk) = response.response.chunk().await.map_err(|error| {
                anyhow::anyhow!("could not read provider response body: {error}")
            })? {
                cancel.check()?;
                if bytes.len().saturating_add(chunk.len()) > limit {
                    bail!(
                        "could not read provider response body: provider response body exceeds {limit} bytes"
                    );
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok(bytes)
        },
        cancel,
        || Ok(()),
    )?
}

/// What the caller wants after one response chunk.
enum ChunkFlow {
    Continue,
    /// Stop reading and release the response immediately. Used for stream-level
    /// retries and early exits so the socket is not held until the timeout.
    Stop,
}

/// The plumbing one streaming read loop needs from its client: the idle
/// watchdog, the counters it and the stall accounting update, and the progress
/// flag the parse callback uses to say "an event landed".
///
/// Cloned per attempt so a retry re-arms the timer, as legacy's
/// `resetStreamIdleTimer()` at the top of each attempt does. The watchdog is
/// `Arc`-shared read-only; the stats are `Arc<Mutex<..>>` shared with the client
/// so a caller can read back what actually happened.
#[derive(Clone)]
struct StreamIdleGuard {
    watchdog: Arc<StreamIdleWatchdog>,
    stats: Arc<Mutex<StreamIdleStats>>,
    /// Set by [`StreamIdleGuard::touch`] from the frame-parse callback and
    /// consumed by the read loop. Kept as a flag rather than a direct reset
    /// because the clock belongs to the loop's own thread.
    progress: Arc<AtomicBool>,
}

impl StreamIdleGuard {
    fn new(watchdog: Arc<StreamIdleWatchdog>, stats: Arc<Mutex<StreamIdleStats>>) -> Self {
        Self {
            watchdog,
            stats,
            progress: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Tell the watchdog one SSE event reached the parser.
    ///
    /// Legacy calls `resetStreamIdleTimer()` once per iteration of
    /// `for await (const part of stream)` (`claude.ts:2079`) — that is per
    /// *parsed event*, not per socket read. Bytes that do not complete a frame
    /// therefore do not hold the timer off in legacy either, and a provider that
    /// dribbles partial frames or keeps the connection warm with SSE comments
    /// (`: ping`, which the SDK never yields) is aborted on schedule. A
    /// chunk-level reset here would be fail-open against exactly the half-open
    /// connection this watchdog exists to catch.
    fn touch(&self) {
        self.progress.store(true, Ordering::Release);
    }

    /// Record a watchdog emission and mirror legacy's diagnostics event.
    fn note(&self, update: impl FnOnce(&mut StreamIdleStats)) {
        let mut stats = self
            .stats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        update(&mut stats);
    }

    /// Charge one inter-event gap against the legacy stall accounting.
    ///
    /// No diagnostics event here: unlike the idle warning and the abort, which
    /// legacy does mirror in `logForDiagnosticsNoPII` (`claude.ts:2039`,
    /// `:2051`), a stall is only `logForDebugging` plus the inert
    /// `logEvent('tengu_streaming_stall')`. Inventing a diagnostics line for it
    /// would create an event name legacy never emits.
    ///
    /// The under-threshold test happens before the lock so a healthy stream,
    /// whose every event takes this path, never pays for it.
    fn stats_note_gap(&self, gap: Duration) {
        if gap <= STALL_THRESHOLD {
            return;
        }
        let mut stats = self
            .stats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        stats.note_gap(gap);
    }

    fn observe(&self, last_event: Instant, warned: &mut bool) -> Result<()> {
        match self.watchdog.observe(last_event.elapsed(), warned) {
            Some(StreamIdleSignal::Warn) => {
                self.note(|stats| stats.warnings += 1);
                crate::diagnostics::log_for_diagnostics_no_pii(
                    "warn",
                    "cli_streaming_idle_warning",
                    json!({}),
                );
            }
            Some(StreamIdleSignal::Abort) => {
                self.note(|stats| stats.aborts += 1);
                crate::diagnostics::log_for_diagnostics_no_pii(
                    "error",
                    "cli_streaming_idle_timeout",
                    json!({}),
                );
                return Err(StreamIdleTimeout.into());
            }
            None => {}
        }
        Ok(())
    }
}

/// Poll one network read at a time. The visitor runs synchronously on the
/// caller, with the next read deferred until the visitor requests it.
fn for_each_response_chunk_cancelable(
    mut response: ProviderResponse,
    cancel: &CancellationToken,
    idle: StreamIdleGuard,
    limit: usize,
    mut visit: impl FnMut(&[u8]) -> Result<ChunkFlow>,
) -> Result<()> {
    cancel.check()?;
    if response_content_length_exceeds_limit(response.response.content_length(), limit) {
        return Err(ProviderResponseTooLarge { limit }.into());
    }
    let mut response_bytes = 0;
    let mut last_event = Instant::now();
    let mut warned = false;
    let mut previous_event: Option<Instant> = None;
    while let Some(chunk) = wait_for_provider_io(response.response.chunk(), cancel, || {
        idle.observe(last_event, &mut warned)
    })?
    .context("provider stream read failed or timed out")?
    {
        // Bound parser work between cancellation checks and keep synchronous
        // callback code outside the async runtime.
        for part in chunk.chunks(4096) {
            cancel.check()?;
            // Bytes arriving on every poll can still be incomplete frames or SSE comments.
            idle.observe(last_event, &mut warned)?;
            record_provider_response_chunk(&mut response_bytes, part.len(), limit)?;
            if matches!(visit(part)?, ChunkFlow::Stop) {
                return Ok(());
            }
            if idle.progress.swap(false, Ordering::AcqRel) {
                let arrived = Instant::now();
                if let Some(previous) = previous_event {
                    idle.stats_note_gap(arrived.duration_since(previous));
                }
                previous_event = Some(arrived);
                last_event = arrived;
                warned = false;
            }
        }
    }
    Ok(())
}

/// A transport failure kept typed until the user-facing surface renders it.
///
/// [`transport_error`] used to flatten the `reqwest::Error` into an `anyhow`
/// string, which discarded the cause code legacy's `formatAPIError` reads to
/// choose its sentence (`src/services/api/errorUtils.ts:202-248`). The
/// diagnostic `Display` is unchanged — existing callers and tests that print
/// the request ceiling still see it — while [`Self::legacy_api_error_text`]
/// produces what legacy actually shows the user.
#[derive(Debug)]
pub struct ProviderTransportFailure {
    /// The diagnostic text this port printed before the type existed.
    display: String,
    /// Node-style errno or OpenSSL code, when the transport names one.
    code: Option<String>,
}

impl ProviderTransportFailure {
    pub(crate) fn new(display: String, code: Option<String>) -> Self {
        Self { display, code }
    }

    /// Every transport failure is retryable; the live loop reads this kind
    /// instead of matching the rendered cause text.
    pub fn kind(&self) -> ProviderErrorKind {
        ProviderErrorKind::Retryable(RetryableErrorKind::Transport)
    }

    /// The `APIConnectionError` shape `formatAPIError` receives. The SDK's
    /// `APIConnectionError` message is `"Connection error."`; the cause code is
    /// what selects the specific sentence.
    fn api_failure(&self) -> crate::retry::ApiFailure {
        crate::retry::ApiFailure {
            message: "Connection error.".to_owned(),
            is_api_error: true,
            is_connection_error: true,
            connection_code: self.code.clone(),
            ..crate::retry::ApiFailure::default()
        }
    }

    /// `${API_ERROR_MESSAGE_PREFIX}: ${formatAPIError(error)}`
    /// (`src/services/api/errors.ts:926-929`), byte for byte.
    pub fn legacy_api_error_text(&self) -> String {
        format!(
            "{}: {}",
            API_ERROR_MESSAGE_PREFIX,
            crate::retry::format_api_error(&self.api_failure())
        )
    }
}

impl std::fmt::Display for ProviderTransportFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.display)
    }
}

impl std::error::Error for ProviderTransportFailure {}

/// Render a provider transport failure that ended a run or turn the way legacy
/// does: `${API_ERROR_MESSAGE_PREFIX}: ${formatAPIError(error)}`
/// (`src/services/api/errors.ts:926-929`).
///
/// The error can be wrapped (a stream-iteration provenance tag, an output-write
/// context, or `anyhow` context), so the chain is searched. `None` means this
/// error carries no transport failure and the caller keeps its own rendering.
pub fn legacy_api_error_text_from_error(error: &anyhow::Error) -> Option<String> {
    if let Some(provider) = error.downcast_ref::<ProviderError>() {
        if provider.error_kind.is_none() {
            return Some(provider.to_string());
        }
        // Legacy's actual getIsNonInteractiveSession predicate: argv plus the
        // real stdout TTY, not the inherited CLAUDE_CODE_ENTRYPOINT (which can
        // be a parent's unrelated value). main.rs already has this predicate
        // but cannot own this formatter without a main.rs edit.
        let non_interactive = std::env::args().any(|argument| {
            argument == "-p"
                || argument == "--print"
                || argument == "--init-only"
                || argument.starts_with("--sdk-url")
        }) || !std::io::stdout().is_terminal();
        let failure = crate::retry::ApiFailure::api(provider.status, &provider.message);
        if let Some(formatted) = crate::retry::format_assistant_api_error(&failure, non_interactive)
        {
            return Some(formatted.content);
        }
        return Some(provider.to_string());
    }
    if let Some(failure) = error.downcast_ref::<ProviderTransportFailure>() {
        return Some(failure.legacy_api_error_text());
    }
    // The wrapper deliberately exposes no `source` (`StreamIterationFailure`),
    // so walking `chain()` would stop at the tag; recurse into its inner error.
    if let Some(iteration) = error.downcast_ref::<StreamIterationFailure>() {
        return legacy_api_error_text_from_error(&iteration.0);
    }
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<ProviderTransportFailure>())
        .map(ProviderTransportFailure::legacy_api_error_text)
}

/// The transport code legacy would read out of the error's cause chain.
///
/// Legacy walks `error.cause` for a `code` property (`errorUtils.ts:42-83`);
/// Rust has the same information in the `reqwest` source chain as an
/// `io::Error` kind, and in the rendered text for TLS/proxy layers that do not
/// expose a typed cause. Timeout is definitive (`is_timeout`), and the SSL
/// names are matched against the text so a rustls/schannel failure can still
/// reach `formatAPIError`'s SSL sentences.
fn transport_code(error: &reqwest::Error) -> Option<String> {
    if error.is_timeout() {
        return Some("ETIMEDOUT".to_owned());
    }
    let text = error.to_string();
    if let Some(code) = crate::retry::SSL_ERROR_CODES
        .iter()
        .copied()
        .find(|code| text.contains(*code))
    {
        return Some(code.to_owned());
    }
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(current) = source {
        if let Some(io_error) = current.downcast_ref::<std::io::Error>() {
            let code = match io_error.kind() {
                std::io::ErrorKind::ConnectionReset => "ECONNRESET",
                std::io::ErrorKind::ConnectionRefused => "ECONNREFUSED",
                std::io::ErrorKind::ConnectionAborted => "ECONNABORTED",
                std::io::ErrorKind::TimedOut => "ETIMEDOUT",
                std::io::ErrorKind::BrokenPipe => "EPIPE",
                std::io::ErrorKind::HostUnreachable => "EHOSTUNREACH",
                std::io::ErrorKind::NetworkUnreachable => "ENETUNREACH",
                _ => break,
            };
            return Some(code.to_owned());
        }
        source = current.source();
    }
    // A proxy or TLS adapter may only spell the Node code in its message.
    [
        "ECONNRESET",
        "ECONNREFUSED",
        "ECONNABORTED",
        "EPIPE",
        "EHOSTUNREACH",
        "ENETUNREACH",
    ]
    .iter()
    .copied()
    .find(|code| text.contains(*code))
    .map(str::to_owned)
}

/// Turn one transport failure into a user-facing error.
///
/// `timeout` is the ceiling the transport was actually built with, so the
/// reported number cannot disagree with the one that fired (an
/// `ApiClient::with_timeout` caller would otherwise report the env default).
/// The `Display` text is the diagnostic line this port already printed; the
/// legacy sentence is [`ProviderTransportFailure::legacy_api_error_text`].
fn transport_error(error: reqwest::Error, timeout: Duration) -> anyhow::Error {
    let code = transport_code(&error);
    let display = if error.is_timeout() {
        // Legacy `API_TIMEOUT_ERROR_MESSAGE` is exactly "Request timed out", so
        // that sentence leads; the effective ceiling (which `API_TIMEOUT_MS`
        // controls) and the transport detail are appended for operators.
        let seconds = timeout.as_millis() as f64 / 1000.0;
        format!("Request timed out after {seconds}s: {error}")
    } else if error.is_connect() {
        format!("provider connection failed: {error}")
    } else {
        format!("provider request failed: {error}")
    };
    anyhow::Error::new(ProviderTransportFailure::new(display, code))
}

fn cancellable_wait(delay: Duration, cancel: &CancellationToken) -> Result<()> {
    let end = Instant::now() + delay;
    loop {
        cancel.check()?;
        let remaining = end.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        thread::sleep(remaining.min(Duration::from_millis(25)));
    }
}

/// The `event:` names the Anthropic SDK's iterator acts on
/// (`node_modules/@anthropic-ai/sdk/core/streaming.mjs`): `completion` is
/// `JSON.parse`d at `:30-38`, the six Messages events at `:40-54`, and `error` is
/// turned into an `APIError` at `:58-60`. Every one of those branches consumes
/// `sse.data`, so a named frame with an empty body is a truncated event there —
/// `JSON.parse('')` throws, and `safeJSON('')` yields `undefined` so the
/// `APIError` still carries an error. No branch exists for any other name, which
/// is why `ping` (`:55-57`) and an unnamed frame (`sse.event === null`) are
/// ignored without their data ever being looked at.
const PARSED_SSE_EVENTS: [&str; 8] = [
    "completion",
    "message_start",
    "message_delta",
    "message_stop",
    "content_block_start",
    "content_block_delta",
    "content_block_stop",
    "error",
];

/// One committed SSE event: the `event:` field when the stream carried a
/// non-empty one, plus the `data:` payload this transport normalizes to JSON.
///
/// The name is preserved because it is load-bearing. The Anthropic SDK
/// dispatches on `sse.event` and never inspects the data of a frame whose name
/// it does not recognize (`@anthropic-ai/sdk/core/streaming.mjs:40-60`), so
/// `event: ping` with no body is a harmless keep-alive while
/// `event: message_start` with no body is a truncated event the SDK throws on.
/// Keeping only `data` (as this decoder used to) made those two byte sequences
/// indistinguishable and forced the strict answer for both.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SseFrame {
    pub(crate) event: Option<String>,
    pub(crate) data: String,
}

impl SseFrame {
    /// An unnamed frame: the shape `FrameSource`'s Bedrock arm produces (the AWS
    /// framing has no `event:` field) and what a bare data string means.
    pub(crate) fn unnamed(data: &str) -> Self {
        Self {
            event: None,
            data: data.to_owned(),
        }
    }

    fn is_overload(&self) -> bool {
        if !self.data.contains("overloaded_error") {
            return false;
        }
        let named_error = self.event.as_deref() == Some("error");
        let Ok(value) = serde_json::from_str::<Value>(&self.data) else {
            return named_error && self.data.trim() == "overloaded_error";
        };
        let error = match value.get("error") {
            Some(error) => error,
            None if named_error || value["type"] == "error" => &value,
            None => return false,
        };
        let kind = if value.get("error").is_none() && value["type"] == "error" {
            error["code"].as_str()
        } else {
            error["type"].as_str().or_else(|| error["code"].as_str())
        };
        match kind {
            Some(kind) => kind == "overloaded_error",
            None => {
                error.as_str().or_else(|| error["message"].as_str()) == Some("overloaded_error")
            }
        }
    }

    /// Classify one committed event, using the name the decoder preserves.
    ///
    /// This is the single decision point for both readers
    /// ([`StreamState::accept`] and [`providers::RichStream::accept`]), so they
    /// cannot disagree about a named keep-alive or an error frame.
    ///
    /// The compat wires never read names: `openaiCompat.ts:345-351`,
    /// `geminiCompat.ts` and `openaiResponsesCompat.ts` collect only `data:`
    /// lines, trim them, and skip every empty result with `if (!data || ...)
    /// continue` *before* any name is consulted — they never look at `event:`
    /// at all. So on those wires only the body decides: an empty body
    /// (whitespace included, that same `.trim()` reduces it to `''`) is a skip
    /// under ANY name, a non-empty one is parsed.
    ///
    /// The Anthropic family dispatches on the NAME, in the SDK's own order:
    ///
    /// * `event: error` throws on the name alone, whatever the body carries —
    ///   `streaming.mjs:58-60` reaches that branch without ever calling
    ///   `JSON.parse`, so an innocuous or absent body is still an error.
    ///   Without this rule the frame parsed and fell through the event match:
    ///   `RichStream` misreported it as `unsupported Anthropic SSE event: `
    ///   (empty name) while `StreamState` swallowed it outright — both
    ///   measured by the round-85 discrimination revert.
    /// * `event: ping` is `continue`d at `:55-57` without `sse.data` ever
    ///   being read, so a ping is a keep-alive under any body.
    /// * one of the eight parsed names with an empty body is a truncation:
    ///   the SDK reaches `JSON.parse('')` in the `:30-54` branches and
    ///   rethrows, so `event: message_start` with no data must fail rather
    ///   than be swallowed as a keep-alive.
    ///
    /// Deliberate leniency, wider than the SDK and pinned by
    /// `tests/sse_lane_r81.rs::an_unnamed_data_frame_still_parses`: an unnamed
    /// frame (`sse.event === null`, which matches no SDK branch) and a frame
    /// whose name matches nothing still hand non-empty data to the parser, so
    /// a gateway that does not name its events keeps working. Once data
    /// reaches the parser, the readers' error-shape check applies to it — a
    /// defensive layer legacy does not have on the streaming path, kept
    /// because a silent error body is worse than a strict parse.
    pub(crate) fn classify(&self, kind: ProviderKind) -> Result<SseFrameAction> {
        if matches!(
            kind,
            ProviderKind::OpenAiChat | ProviderKind::OpenAiResponses | ProviderKind::Gemini
        ) {
            return if self.data.trim().is_empty() {
                Ok(SseFrameAction::Skip)
            } else {
                Ok(SseFrameAction::Parse)
            };
        }
        // Bedrock shares the Messages event grammar: `FrameSource::EventStream`
        // unwraps the AWS framing into nameless frames with real payloads, so
        // including it keeps the family rule in one place without changing it.
        match self.event.as_deref() {
            Some("error") => Ok(SseFrameAction::Error),
            Some("ping") => Ok(SseFrameAction::Skip),
            Some(name) if PARSED_SSE_EVENTS.contains(&name) => {
                if self.data.trim().is_empty() {
                    bail!("truncated provider SSE event `{name}`: the event carries no data");
                }
                Ok(SseFrameAction::Parse)
            }
            _ if !self.data.trim().is_empty() => Ok(SseFrameAction::Parse),
            _ => Ok(SseFrameAction::Skip),
        }
    }
}

/// What one committed event means before its data is parsed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SseFrameAction {
    /// The event carries nothing the protocol would parse; drop it.
    Skip,
    /// Hand the data to the JSON parser.
    Parse,
    /// The frame is an `event: error`: the stream fails on the name, before
    /// the body is parsed (`streaming.mjs:58-60`).
    Error,
}

/// Re-arm the provider stream watchdog only for a frame the provider reader
/// would yield to its event loop. Anthropic's SDK consumes `event: ping`
/// internally, so pings keep the connection active without extending the
/// application-level idle window.
fn note_stream_frame_progress(idle: &StreamIdleGuard, kind: ProviderKind, frame: &SseFrame) {
    if matches!(frame.classify(kind), Ok(SseFrameAction::Parse)) {
        idle.touch();
    }
}

/// A bare data string is an unnamed frame — the same convention
/// [`FrameSource`]'s Bedrock arm uses and what a nameless SSE wire carries.
impl From<&str> for SseFrame {
    fn from(data: &str) -> Self {
        SseFrame::unnamed(data)
    }
}

/// The `provider SSE error:` failure for a frame the protocol rejects on its
/// `event: error` name. The SDK's payload is `safeJSON(sse.data) ?? sse.data`
/// (`streaming.mjs:59`; `safeJSON` is `JSON.parse` or `undefined`,
/// `values.mjs:86-93`), so a JSON body is mined for the provider's own
/// message and anything else travels verbatim.
pub(crate) fn provider_sse_error(data: &str) -> anyhow::Error {
    let message = serde_json::from_str::<Value>(data)
        .ok()
        .and_then(|value| {
            value["error"]
                .as_str()
                .or_else(|| value.pointer("/error/message").and_then(Value::as_str))
                .map(str::to_owned)
        })
        .unwrap_or_else(|| data.trim().to_owned());
    anyhow::Error::new(ProviderSseError::new(
        format!("provider SSE error: {message}"),
        data,
    ))
}

/// The largest frame one SSE stream may accumulate before it is rejected.
const MAX_SSE_FRAME_BYTES: usize = 1024 * 1024;

/// Incremental SSE decoder: event boundaries are blank lines, not network reads.
///
/// Both fields of [`SseFrame`] are accumulated across `push` calls, so a split
/// inside an `event:` line and a split inside a `data:` line reassemble the same
/// way — the name is buffered exactly like the payload.
#[derive(Default)]
struct SseDecoder {
    pending: Vec<u8>,
    /// Prefix already scanned for a newline in the current incomplete line.
    scanned: usize,
    event: Option<String>,
    data: Vec<String>,
    /// Bytes in `data.join("\n")`, maintained without rescanning prior lines.
    data_bytes: usize,
}

impl SseDecoder {
    fn push(&mut self, bytes: &[u8], frames: &mut Vec<SseFrame>) -> Result<()> {
        self.pending.extend_from_slice(bytes);
        // A forward cursor, drained once after the scan. The previous version
        // drained every completed line out of the front of `pending`, which
        // shifted the whole remainder per line: one `push` carrying N lines
        // was O(N * bytes) and allocated a temporary Vec per line. Scanning to
        // a cursor and draining the consumed prefix once makes the same work
        // linear in the input, with no per-line allocation beyond the owned
        // `event` / `data` values the frame needs anyway.
        let mut cursor = 0usize;
        let mut scan_from = self.scanned;
        while let Some(offset) = self.pending[scan_from..]
            .iter()
            .position(|&byte| byte == b'\n')
        {
            let end = scan_from + offset;
            let line = std::str::from_utf8(&self.pending[cursor..end])
                .context("provider SSE is not UTF-8")?
                .trim_end_matches('\r');
            cursor = end + 1;
            scan_from = cursor;
            if line.is_empty() {
                // The SDK flushes when either a name or data was collected
                // (`:245-257`), and resets the name after every dispatch — so a
                // name never leaks into the next event. An empty `event:` value
                // is the same as none, which is what `filter` encodes.
                if self.event.is_some() || !self.data.is_empty() {
                    frames.push(SseFrame {
                        event: self.event.take(),
                        data: self.data.join("\n"),
                    });
                    self.data.clear();
                    self.data_bytes = 0;
                }
            } else if let Some(value) = line.strip_prefix("event:") {
                let value = value.strip_prefix(' ').unwrap_or(value);
                if self.data_bytes.saturating_add(value.len()) > MAX_SSE_FRAME_BYTES {
                    bail!("provider SSE frame exceeds 1 MiB");
                }
                self.event = (!value.is_empty()).then(|| value.to_owned());
            } else if let Some(value) = line.strip_prefix("data:") {
                let value = value.strip_prefix(' ').unwrap_or(value);
                self.data_bytes = self
                    .data_bytes
                    .saturating_add(usize::from(!self.data.is_empty()))
                    .saturating_add(value.len());
                if self
                    .data_bytes
                    .saturating_add(self.event.as_deref().map_or(0, str::len))
                    > MAX_SSE_FRAME_BYTES
                {
                    bail!("provider SSE frame exceeds 1 MiB");
                }
                self.data.push(value.to_owned());
            } else if line.len() > MAX_SSE_FRAME_BYTES {
                bail!("provider SSE frame exceeds 1 MiB");
            }
        }
        if cursor > 0 {
            self.pending.drain(..cursor);
        }
        self.scanned = self.pending.len();
        // A fragmented field has not been inserted into `data`/`event` yet.
        // Count its value, excluding its wire prefix and a split CRLF, so the
        // exact same frame limit applies for every network chunk boundary.
        let pending = self.pending.strip_suffix(b"\r").unwrap_or(&self.pending);
        let field = if pending.starts_with(b"data:") {
            Some((5, false))
        } else if pending.starts_with(b"event:") {
            Some((6, true))
        } else {
            None
        };
        let accumulated = if let Some((prefix, replaces_event)) = field {
            let pending_value = &pending[prefix..];
            let pending_bytes = pending_value
                .strip_prefix(b" ")
                .unwrap_or(pending_value)
                .len();
            self.data_bytes
                .saturating_add(if replaces_event {
                    0
                } else {
                    self.event.as_deref().map_or(0, str::len)
                })
                .saturating_add(pending_bytes)
                .saturating_add(usize::from(prefix == 5 && !self.data.is_empty()))
        } else {
            pending.len()
        };
        if accumulated > MAX_SSE_FRAME_BYTES {
            bail!("provider SSE frame exceeds 1 MiB");
        }
        Ok(())
    }

    fn is_clean(&self) -> bool {
        self.pending.is_empty() && self.event.is_none() && self.data.is_empty()
    }

    /// Dispatch a final `data: [DONE]` that arrived without its closing blank
    /// line.
    ///
    /// An unterminated trailing line is discarded by SSE and must keep being
    /// discarded here for every other payload: a frame cut off inside `data:`
    /// is a truncated event, and [`Self::is_clean`] reports it so no caller can
    /// commit a half-read answer. `[DONE]` is the one line where discarding
    /// loses information instead of protecting against it - it carries no
    /// payload and only ends the stream - so a gateway that closes the body
    /// right after it would otherwise turn a complete answer into
    /// "incomplete provider SSE frame".
    ///
    /// Two shapes are accepted, both under the same narrow rules - no `event:`
    /// name collected, and nothing but the terminator in the frame:
    ///
    /// * the line arrived complete but the frame's blank line never did
    ///   (`data: [DONE]\n` or `...\r\n` at EOF);
    /// * the line itself was cut off (`data: [DONE]`, optionally with the
    ///   trailing `\r` of a split CRLF).
    ///
    /// Anything else - a partial JSON payload, a second `data:` line, a named
    /// event - leaves the decoder dirty, so truncation detection is unchanged.
    fn flush_terminator(&mut self) -> Option<SseFrame> {
        if self.event.is_some() {
            return None;
        }
        if self.data.is_empty() {
            let line = std::str::from_utf8(&self.pending)
                .ok()?
                .trim_end_matches('\r');
            let value = line.strip_prefix("data:")?;
            if value.strip_prefix(' ').unwrap_or(value) != "[DONE]" {
                return None;
            }
            self.pending.clear();
            self.scanned = 0;
            return Some(SseFrame::unnamed("[DONE]"));
        }
        // A complete `data: [DONE]` line whose frame-closing blank line never
        // arrived. Any additional `data:` line means this is not the whole
        // frame, so it is not a terminator.
        if self.pending.is_empty() && self.data.len() == 1 && self.data[0] == "[DONE]" {
            self.data.clear();
            self.data_bytes = 0;
            return Some(SseFrame::unnamed("[DONE]"));
        }
        None
    }
}

#[path = "event_stream.rs"]
pub mod event_stream;

#[path = "subagent_runner.rs"]
pub mod subagent_runner;

/// The two framings a provider stream can arrive in, behind one interface.
///
/// Anthropic, OpenAI, Gemini and Vertex answer with `text/event-stream`; Bedrock
/// answers a `invoke-with-response-stream` request with AWS event-stream binary
/// frames, whose `response` payload *contains* the same Anthropic event JSON.
/// Normalizing both to a list of [`SseFrame`]s is what lets one
/// [`StreamState`]/[`providers::RichStream`] handle either transport, so a
/// mis-framed stream cannot produce a half-read answer.
///
/// Only the SSE arm can carry an `event:` name: the AWS framing has no
/// equivalent field, and its frames always hold a non-empty JSON payload. So the
/// Bedrock arm yields `event: None` with real data, which [`SseFrame::classify`]
/// treats as "parse", exactly as before.
enum FrameSource {
    Sse(SseDecoder),
    EventStream(event_stream::EventStreamDecoder),
}

impl FrameSource {
    /// Pick the framing from the wire family. Everything except Bedrock speaks
    /// SSE (`provider_endpoint` gives Bedrock the `-with-response-stream` path).
    fn for_kind(kind: ProviderKind) -> Self {
        match kind {
            ProviderKind::Bedrock => Self::EventStream(event_stream::EventStreamDecoder::new()),
            _ => Self::Sse(SseDecoder::default()),
        }
    }

    /// A network read can end in a bad frame. Deliver every committed frame in
    /// wire order, followed by the first error from the same read.
    fn push(&mut self, bytes: &[u8]) -> impl Iterator<Item = Result<SseFrame>> {
        let mut frames = Vec::new();
        let error = self.decode_into(bytes, &mut frames).err();
        frames.into_iter().map(Ok).chain(error.map(Err))
    }

    fn decode_into(&mut self, mut bytes: &[u8], frames: &mut Vec<SseFrame>) -> Result<()> {
        match self {
            Self::Sse(decoder) => decoder.push(bytes, frames),
            Self::EventStream(decoder) => {
                while let Some(frame) = decoder.next_frame(&mut bytes)? {
                    let data = event_stream::frame_to_json_event(&frame)?;
                    frames.push(SseFrame { event: None, data });
                }
                Ok(())
            }
        }
    }

    fn is_clean(&self) -> bool {
        match self {
            Self::Sse(decoder) => decoder.is_clean(),
            Self::EventStream(decoder) => decoder.is_clean(),
        }
    }

    /// EOF flush for a trailing `data: [DONE]` without its blank line; `None`
    /// for every other unterminated tail, which stays "not clean". The AWS
    /// framing is length-prefixed, so it has no unterminated-line form.
    fn flush_terminator(&mut self) -> Option<SseFrame> {
        match self {
            Self::Sse(decoder) => decoder.flush_terminator(),
            Self::EventStream(_) => None,
        }
    }
}

#[cfg(test)]
mod frame_source_tests {
    use super::{FrameSource, ProviderKind, SseFrame, event_stream};

    fn check_prefix(kind: ProviderKind, wire: &[u8], expected: &SseFrame, reason: &str) {
        for split in 0..=wire.len() {
            let mut source = FrameSource::for_kind(kind);
            let mut frames: Vec<_> = source.push(&wire[..split]).collect();
            if !matches!(frames.last(), Some(Err(_))) {
                frames.extend(source.push(&wire[split..]));
            }
            assert_eq!(frames.len(), 2, "split {split}: {frames:?}");
            assert_eq!(frames[0].as_ref().unwrap(), expected, "split {split}");
            let error = frames[1].as_ref().unwrap_err().to_string();
            assert!(error.contains(reason), "split {split}: {error}");
        }
    }

    #[test]
    fn bedrock_keeps_the_valid_prefix_and_reports_the_first_error() {
        let json = r#"{"type":"ping"}"#;
        let valid = event_stream::encode_chunk_frame(json);
        let mut corrupt = valid.clone();
        *corrupt.last_mut().unwrap() ^= 1;
        let exception = event_stream::encode_exception_frame("validationException", b"{}");
        let malformed = event_stream::encode_frame("chunk", &[0xff]);
        for (tail, reason) in [
            (corrupt.clone(), "message CRC mismatch"),
            (malformed, "UTF-8"),
            ([exception, corrupt].concat(), "validationException"),
        ] {
            check_prefix(
                ProviderKind::Bedrock,
                &[valid.as_slice(), &tail].concat(),
                &SseFrame::unnamed(json),
                reason,
            );
        }
    }

    #[test]
    fn sse_keeps_a_committed_event_before_invalid_utf8() {
        check_prefix(
            ProviderKind::Anthropic,
            b"data: hello\r\n\r\ndata: \xff\n\n",
            &SseFrame::unnamed("hello"),
            "UTF-8",
        );
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct StreamState {
    kind: ProviderKind,
    text: String,
    complete: bool,
    chat_finish: Option<String>,
    emitted: bool,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl StreamState {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn is_complete_at_eof(&self) -> bool {
        self.complete || self.chat_finish.is_some()
    }

    fn new(kind: ProviderKind) -> Self {
        Self {
            kind,
            text: String::new(),
            complete: false,
            chat_finish: None,
            emitted: false,
        }
    }

    /// Whether any text delta reached the caller. The transport may replay a
    /// request only while this is false.
    fn emitted_any_content(&self) -> bool {
        self.emitted
    }

    fn accept(&mut self, frame: &SseFrame, emit: &mut impl FnMut(StreamEvent)) -> Result<()> {
        // `[DONE]` is checked BEFORE the `complete` guard, and this ordering is
        // load-bearing. Legacy treats the terminator as a no-op in every reader
        // that does not use it as its own completion marker:
        // `geminiCompat.ts:387` and `openaiResponsesCompat.ts:377` both open
        // their per-data loop with `if (!data || data === '[DONE]') continue`.
        // So on those two wires a gateway that appends the OpenAI terminator
        // *after* the provider's own completion event must still be skipped —
        // and by then this state machine has already set `complete`, which is
        // exactly why the terminator cannot be tested after that guard. Only
        // Chat makes `[DONE]` load-bearing, and there a preceding
        // `finish_reason` is required (`openaiCompat.ts:484` emits
        // `message_stop` off `finish_reason`, so `[DONE]` is the trailing
        // no-op there too, never the sole completion signal).
        if frame.data == "[DONE]" {
            if self.kind != ProviderKind::OpenAiChat {
                return Ok(());
            }
            if self.complete {
                bail!("provider sent an event after stream completion");
            }
            if self.chat_finish.is_none() {
                bail!("unexpected [DONE]: OpenAI Chat stream has no finish_reason");
            }
            self.complete = true;
            return Ok(());
        }
        if self.complete {
            bail!("provider sent an event after stream completion");
        }
        // An empty or whitespace-only body means the frame carries no event, and
        // what to do with it depends on the NAME — which is exactly why
        // [`SseDecoder`] preserves `event:` instead of keeping only `data`.
        // [`SseFrame::classify`] is the one rule for both readers: the compat
        // wires skip empties under any name (`openaiCompat.ts:351`,
        // `geminiCompat.ts:387`, `openaiResponsesCompat.ts:377` never read
        // `event:`), the Anthropic family dispatches on the name — `ping` is a
        // keep-alive whose data is never read (`streaming.mjs:55-57`), `error`
        // fails the stream on the name alone (`:58-60`), and a parsed name with
        // an empty body is a truncation, not a keep-alive.
        match frame.classify(self.kind)? {
            SseFrameAction::Skip => return Ok(()),
            SseFrameAction::Error => return Err(provider_sse_error(&frame.data)),
            SseFrameAction::Parse => {}
        }
        let value: Value =
            serde_json::from_str(&frame.data).context("invalid provider SSE JSON")?;
        emit(StreamEvent::Raw(value.clone()));
        if value.get("error").is_some() || value["type"] == "error" {
            // Same envelope as `RichStream::accept`; both readers must keep the
            // provider type so the retry classifier can see overload/rate
            // limit instead of treating the frame as malformed.
            bail!("{}", providers::provider_error_envelope(&value));
        }
        let delta = match self.kind {
            // Bedrock's event-stream `response` payload *is* an Anthropic
            // Messages event (`FrameSource::EventStream` unwraps the framing),
            // so the same parse applies once the frame is a JSON event string.
            ProviderKind::Anthropic | ProviderKind::Vertex | ProviderKind::Bedrock => {
                if value["type"] == "message_stop" {
                    self.complete = true;
                }
                if value["type"] == "message_delta" {
                    if let Some(reason) =
                        value.pointer("/delta/stop_reason").and_then(Value::as_str)
                    {
                        if reason == "tool_use" {
                            bail!("unsupported provider stream: Anthropic tool_use stop reason");
                        }
                        emit(StreamEvent::StopReason(reason.to_owned()));
                    }
                    if let Some(usage) = value.get("usage") {
                        emit(StreamEvent::Usage(usage.clone()));
                    }
                }
                if value["type"] == "message_start" {
                    if let Some(usage) = value.pointer("/message/usage") {
                        emit(StreamEvent::Usage(usage.clone()));
                    }
                }
                if value["type"] == "content_block_start"
                    && value.pointer("/content_block/type") != Some(&json!("text"))
                {
                    bail!("unsupported provider stream: non-text Anthropic block");
                }
                if value["type"] == "content_block_delta"
                    && value.pointer("/delta/type").and_then(Value::as_str) != Some("text_delta")
                {
                    bail!("unsupported provider stream: non-text Anthropic delta");
                }
                if value["type"] == "content_block_start" {
                    value.pointer("/content_block/text").and_then(Value::as_str)
                } else if value["type"] == "content_block_delta" {
                    value.pointer("/delta/text").and_then(Value::as_str)
                } else {
                    None
                }
            }
            ProviderKind::OpenAiResponses => {
                if value["type"] == "response.completed" {
                    if value
                        .pointer("/response/status")
                        .and_then(Value::as_str)
                        .is_some_and(|status| status != "completed")
                    {
                        bail!("provider Responses stream completed with non-success status");
                    }
                    self.complete = true;
                }
                if value["type"] == "response.failed" || value["type"] == "response.incomplete" {
                    bail!("incomplete or failed Responses stream");
                }
                if value["type"] == "response.output_item.added"
                    && value.pointer("/item/type") != Some(&json!("message"))
                {
                    bail!("unsupported Responses tool/reasoning stream");
                }
                if value["type"] == "response.output_content_part.added"
                    && value.pointer("/part/type") != Some(&json!("output_text"))
                {
                    bail!("unsupported Responses non-text stream");
                }
                if value["type"] == "response.output_text.delta" {
                    value["delta"].as_str()
                } else {
                    None
                }
            }
            ProviderKind::OpenAiChat => {
                if value["choices"]
                    .as_array()
                    .is_some_and(|choices| choices.len() > 1)
                {
                    bail!("unsupported provider stream: multiple OpenAI choices");
                }
                if value.pointer("/choices/0/delta/tool_calls").is_some()
                    || providers::chat_reasoning_text(&value["choices"][0]["delta"]).is_some()
                {
                    bail!("unsupported provider stream: OpenAI tool/reasoning delta");
                }
                if let Some(reason) =
                    providers::chat_stream_finish(&mut self.chat_finish, &value["choices"][0])?
                {
                    emit(StreamEvent::StopReason(reason.to_owned()));
                    if reason == "tool_calls" {
                        bail!("unsupported provider stream: OpenAI tool calls");
                    }
                }
                if let Some(usage) = value.get("usage").filter(|usage| !usage.is_null()) {
                    emit(StreamEvent::Usage(usage.clone()));
                }
                value
                    .pointer("/choices/0/delta/content")
                    .and_then(Value::as_str)
            }
            // Gemini's non-streaming shape is served through `parse_response`;
            // the incremental transport for Gemini lives in `RichStream`.
            ProviderKind::Gemini => {
                if value["candidates"]
                    .as_array()
                    .is_some_and(|candidates| candidates.len() > 1)
                {
                    bail!("unsupported provider stream: multiple Gemini candidates");
                }
                if let Some(reason) = value
                    .pointer("/candidates/0/finishReason")
                    .and_then(Value::as_str)
                {
                    emit(StreamEvent::StopReason(reason.to_owned()));
                    self.complete = true;
                }
                if let Some(usage) = value.get("usageMetadata") {
                    emit(StreamEvent::Usage(usage.clone()));
                }
                value
                    .pointer("/candidates/0/content/parts/0/text")
                    .and_then(Value::as_str)
            }
        };
        // Bedrock has no arm here on purpose: its framing differs, not its
        // events, so `FrameSource::EventStream` unwraps the AWS frames and the
        // Anthropic arm above parses the result. A `Bedrock` value reaching this
        // match with a non-Anthropic-shaped event would be a decoder bug, and the
        // Anthropic arm's own "unsupported provider stream" failures say so.
        if let Some(delta) = delta {
            self.emitted = true;
            self.text.push_str(delta);
            emit(StreamEvent::Text(delta.to_owned()));
        }
        Ok(())
    }
}

/// Match legacy's status-prefixed SDK message from the raw provider body.
fn assistant_error_kind(status: u16, body: &str) -> Option<String> {
    let message = format!("{status} {body}");
    crate::retry::format_assistant_api_error(&crate::retry::ApiFailure::api(status, message), true)
        .map(|formatted| formatted.error.to_owned())
}

fn bounded_provider_message(message: &str) -> String {
    let display: String = message.chars().take(500).collect();
    // Reactive compaction reads this bounded string. Preserve both counts
    // even when a gateway prefixes the rejection with a long diagnostic.
    if display.len() < message.len()
        && let PromptTooLongTokens {
            actual_tokens: Some(actual),
            limit_tokens: Some(limit),
        } = parse_prompt_too_long_token_counts(message)
    {
        return format!("Prompt is too long: {actual} tokens > {limit} maximum");
    }
    display
}

fn provider_error(text: &str) -> (String, String) {
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        // Anthropic/OpenAI put a string in `error.type`; Gemini uses
        // `error.status` plus a numeric `error.code`.
        let provider_type = value
            .pointer("/error/type")
            .and_then(Value::as_str)
            .or_else(|| value.pointer("/error/status").and_then(Value::as_str))
            .or_else(|| value.pointer("/error/code").and_then(Value::as_str))
            .map(str::to_owned)
            .or_else(|| {
                value
                    .pointer("/error/code")
                    .and_then(Value::as_i64)
                    .map(|code| code.to_string())
            })
            .unwrap_or_else(|| "unknown".into());
        let message = value
            .pointer("/error/message")
            .and_then(Value::as_str)
            .or_else(|| value.pointer("/message").and_then(Value::as_str))
            .unwrap_or(text);
        return (provider_type, bounded_provider_message(message));
    }
    ("non-json".into(), bounded_provider_message(text))
}

#[cfg(test)]
mod provider_prompt_retry_tests {
    use super::*;

    #[test]
    fn full_input_reaches_compaction_before_output_negotiation() {
        let prefix = "界".repeat(501);
        let long = format!(
            r#"{{"message":"{prefix}Prompt is too long: 210000 tokens \u003e 200000 maximum"}}"#
        );
        for status in [400, 413, 422] {
            for body in [
                r#"{"error":{"message":"Prompt is too long: 210000 tokens \u003e 200000 maximum"}}"#,
                "Prompt is too long: 210000 tokens > 200000 maximum. max_tokens too large",
                &long,
            ] {
                let details = ApiClient::error_details_from_body(
                    ProviderKind::OpenAiChat,
                    status,
                    body,
                    None,
                    None,
                );
                assert!(details.overflow.is_none());
                assert!(details.output_rejection.is_none());
                assert!(details.effort_rejection.is_none());
                assert!(details.error.message.chars().count() <= 500);
                let prompt = details.error.prompt_too_long().unwrap();
                assert_eq!(prompt.token_gap, Some(10000));
            }
        }
    }

    #[test]
    fn output_only_rejections_keep_their_published_ceiling() {
        let details = ApiClient::error_details_from_body(
            ProviderKind::OpenAiChat,
            422,
            "max_tokens must be less than or equal to 8192",
            None,
            None,
        );
        assert_eq!(details.output_rejection.unwrap().ceiling, Some(8192));
        assert!(details.error.prompt_too_long().is_none());
    }
}

fn parse_response(kind: ProviderKind, text: &str) -> Result<String> {
    let value: Value = serde_json::from_str(text).context("provider returned invalid JSON")?;
    adapter_for(kind).text(&value)
}

fn parse_complete_response(kind: ProviderKind, text: &str) -> Result<String> {
    let value: Value = serde_json::from_str(text).context("provider returned invalid JSON")?;
    let adapter = adapter_for(kind);
    let turn = adapter.turn(&value, None)?;
    if turn.status != TurnStatus::Completed {
        bail!(
            "Compaction summary did not complete ({:?}); original conversation was preserved",
            turn.status
        );
    }
    adapter.text(&value)
}

// ---------------------------------------------------------------------------
// `services/api/sessionIngress.ts` — session ingress and the teleport log
// ---------------------------------------------------------------------------
//
// External-service seam. The protocol (retry ladder, 409 chain adoption,
// pagination, 401 text, response validation) is ported verbatim from
// `src/services/api/sessionIngress.ts`; transport is
// [`SessionIngressTransport`], so the tests drive a local fake with no
// network. `ReqwestIngressTransport` is the real production transport.
// Status: IMPLEMENTED (seam-tested), real backend UNVERIFIED — no
// session-ingress or teleport server exists in this environment.

/// `MAX_RETRIES` (`sessionIngress.ts:25`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SESSION_INGRESS_MAX_RETRIES: usize = 10;
/// `BASE_DELAY_MS` (`sessionIngress.ts:26`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SESSION_INGRESS_BASE_DELAY_MS: u64 = 500;
/// `MAX_PAGES` (`sessionIngress.ts:311`): 1000 events/page × 100 pages.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const TELEPORT_MAX_PAGES: usize = 100;
/// `TELEPORT_PAGE_LIMIT` — `limit: 1000` (`sessionIngress.ts:314`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const TELEPORT_PAGE_LIMIT: usize = 1000;

/// The HTTP reply reduced to what the ingress logic reads. `body` is the
/// parsed JSON when the payload is JSON, otherwise `Value::String(text)`.
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct IngressResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: Value,
}

impl IngressResponse {
    /// Header lookup is case-insensitive, matching axios's lowercased
    /// `response.headers`.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// The transport seam for the admission side of session persistence. Every
/// method is synchronous like the rest of this port; the async runtime that
/// legacy uses (`sequential`) is not needed because one append is one call.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait SessionIngressTransport: Send + Sync {
    fn put_json(
        &self,
        url: &str,
        headers: &BTreeMap<String, String>,
        body: &Value,
    ) -> std::result::Result<IngressResponse, String>;
    fn get_json(
        &self,
        url: &str,
        headers: &BTreeMap<String, String>,
        query: &[(String, String)],
    ) -> std::result::Result<IngressResponse, String>;
    /// Injected so the retry ladder is observable without wall-clock waits.
    fn sleep(&self, delay: Duration);
}

/// The production transport: blocking reqwest, 20 s timeout (legacy's
/// `fetchSessionLogsFromUrl` timeout, `sessionIngress.ts:428`).
#[derive(Clone, Copy, Debug, Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ReqwestIngressTransport;

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const MAX_INGRESS_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn ingress_client() -> &'static Client {
    static CLIENT: std::sync::OnceLock<Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(Duration::from_secs(20))
            .build()
            .unwrap_or_else(|e| {
                panic!("Failed to build session-ingress HTTP client (check system TLS configuration): {}", e)
            })
    })
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn async_ingress_client() -> &'static AsyncClient {
    static CLIENT: std::sync::OnceLock<AsyncClient> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        AsyncClient::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(Duration::from_secs(20))
            .build()
            .unwrap_or_else(|e| {
                panic!("Failed to build async session-ingress HTTP client (check system TLS configuration): {}", e)
            })
    })
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn read_ingress_response(response: Response) -> std::result::Result<IngressResponse, String> {
    read_ingress_response_with_limit(response, MAX_INGRESS_RESPONSE_BYTES)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn read_ingress_response_with_limit(
    response: Response,
    limit: usize,
) -> std::result::Result<IngressResponse, String> {
    let status = response.status().as_u16();
    let headers = response
        .headers()
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_owned(),
                value.to_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(format!("session ingress response exceeds {limit} bytes"));
    }
    let mut bytes = Vec::new();
    response
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() > limit {
        return Err(format!("session ingress response exceeds {limit} bytes"));
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let body = if text.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&text).unwrap_or(Value::String(text))
    };
    Ok(IngressResponse {
        status,
        headers,
        body,
    })
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
async fn read_ingress_response_async(
    response: reqwest::Response,
) -> std::result::Result<IngressResponse, String> {
    read_ingress_response_async_with_limit(response, MAX_INGRESS_RESPONSE_BYTES).await
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
async fn read_ingress_response_async_with_limit(
    mut response: reqwest::Response,
    limit: usize,
) -> std::result::Result<IngressResponse, String> {
    let status = response.status().as_u16();
    let headers = response
        .headers()
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_owned(),
                value.to_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(format!("session ingress response exceeds {limit} bytes"));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| error.to_string())? {
        if bytes.len().saturating_add(chunk.len()) > limit {
            return Err(format!("session ingress response exceeds {limit} bytes"));
        }
        bytes.extend_from_slice(&chunk);
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let body = if text.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&text).unwrap_or(Value::String(text))
    };
    Ok(IngressResponse {
        status,
        headers,
        body,
    })
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
async fn put_json_async(
    url: String,
    headers: BTreeMap<String, String>,
    body: Value,
) -> std::result::Result<IngressResponse, String> {
    let payload = crate::json::to_string_js(&body)
        .map_err(|error| format!("could not encode session ingress body: {error}"))?;
    let mut request = async_ingress_client().put(&url);
    if !headers
        .keys()
        .any(|name| name.eq_ignore_ascii_case("content-type"))
    {
        request = request.header("content-type", "application/json");
    }
    request = request.body(payload);
    for (name, value) in headers {
        request = request.header(name.as_str(), value.as_str());
    }
    let response = request.send().await.map_err(|error| error.to_string())?;
    read_ingress_response_async(response).await
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
async fn get_json_async(
    url: String,
    headers: BTreeMap<String, String>,
    query: Vec<(String, String)>,
) -> std::result::Result<IngressResponse, String> {
    let mut request = async_ingress_client().get(&url).query(&query);
    for (name, value) in headers {
        request = request.header(name.as_str(), value.as_str());
    }
    let response = request.send().await.map_err(|error| error.to_string())?;
    read_ingress_response_async(response).await
}

impl SessionIngressTransport for ReqwestIngressTransport {
    fn put_json(
        &self,
        url: &str,
        headers: &BTreeMap<String, String>,
        body: &Value,
    ) -> std::result::Result<IngressResponse, String> {
        crate::runtime::block_on(put_json_async(
            url.to_owned(),
            headers.clone(),
            body.clone(),
        ))
    }

    fn get_json(
        &self,
        url: &str,
        headers: &BTreeMap<String, String>,
        query: &[(String, String)],
    ) -> std::result::Result<IngressResponse, String> {
        crate::runtime::block_on(get_json_async(
            url.to_owned(),
            headers.clone(),
            query.to_vec(),
        ))
    }

    fn sleep(&self, delay: Duration) {
        std::thread::sleep(delay);
    }
}

/// `getOAuthHeaders(accessToken)` (`src/utils/teleport/api.ts:276-282`).
pub fn oauth_headers(access_token: &str) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    headers.insert("Authorization".into(), format!("Bearer {access_token}"));
    headers.insert("Content-Type".into(), "application/json".into());
    headers.insert("anthropic-version".into(), "2023-06-01".into());
    headers
}

/// `sessionIngress.ts:205-208` plus `x-organization-uuid`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn session_ingress_headers(session_token: &str) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    headers.insert("Authorization".into(), format!("Bearer {session_token}"));
    headers.insert("Content-Type".into(), "application/json".into());
    headers
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn teleport_headers(access_token: &str, org_uuid: &str) -> BTreeMap<String, String> {
    let mut headers = oauth_headers(access_token);
    headers.insert("x-organization-uuid".into(), org_uuid.to_owned());
    headers
}

/// Module-level `lastUuidMap` (`sessionIngress.ts:23`), plus legacy's
/// `clearSession`/`clearAllSessions` effects.
#[derive(Debug, Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SessionIngressState {
    last_uuid: BTreeMap<String, String>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SessionIngressState {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new() -> Self {
        Self::default()
    }

    pub fn last_uuid(&self, session_id: &str) -> Option<&str> {
        self.last_uuid.get(session_id).map(String::as_str)
    }

    fn set_last_uuid(&mut self, session_id: &str, uuid: &str) {
        // `if (lastUuid)` (sessionIngress.ts:73) is a truthiness test, so an
        // empty/absent entry uuid must not become an empty `Last-Uuid` header.
        if uuid.is_empty() {
            self.last_uuid.remove(session_id);
            return;
        }
        self.last_uuid
            .insert(session_id.to_owned(), uuid.to_owned());
    }

    /// `clearSession` (`sessionIngress.ts:502-505`).
    pub fn clear_session(&mut self, session_id: &str) {
        self.last_uuid.remove(session_id);
    }

    /// `clearAllSessions` (`:511-514`).
    pub fn clear_all(&mut self) {
        self.last_uuid.clear();
    }
}

/// `Math.min(BASE_DELAY_MS * Math.pow(2, attempt - 1), 8000)`
/// (`sessionIngress.ts:178`). `attempt` is 1-based.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn session_ingress_retry_delay_ms(attempt: usize) -> u64 {
    let exponent = attempt.saturating_sub(1).min(10) as u32;
    (SESSION_INGRESS_BASE_DELAY_MS * 2u64.pow(exponent)).min(8000)
}

/// `findLastUuid` (`sessionIngress.ts:491-497`): walk backward for the last
/// entry whose `uuid` is truthy (a non-empty string).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn find_last_uuid(logs: &[Value]) -> Option<String> {
    logs.iter()
        .rev()
        // The truthiness test belongs IN the predicate: legacy's
        // `findLast(e => 'uuid' in e && e.uuid)` skips an entry whose uuid is
        // the empty string and keeps walking backward, where a filter after
        // `find_map` would stop at that entry and return `None`.
        .filter_map(|entry| entry.get("uuid").and_then(Value::as_str))
        .find(|uuid| !uuid.is_empty())
        .map(str::to_owned)
}

/// `fetchSessionLogsFromUrl` (`sessionIngress.ts:420-485`).
///
/// Returns `Ok(Some(entries))` for 200, `Ok(Some([]))` for a 404 (no logs yet),
/// `Ok(None)` for an invalid shape or an operational failure, and `Err` with
/// the login text for 401 (legacy throws, and its callers surface that).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn fetch_session_logs_from_url(
    transport: &dyn SessionIngressTransport,
    url: &str,
    headers: &BTreeMap<String, String>,
    after_last_compact: bool,
) -> std::result::Result<Option<Vec<Value>>, String> {
    let query = if after_last_compact {
        vec![("after_last_compact".to_owned(), "true".to_owned())]
    } else {
        Vec::new()
    };
    let response = match transport.get_json(url, headers, &query) {
        Ok(response) => response,
        Err(_) => return Ok(None),
    };
    match response.status {
        200 => match response.body.get("loglines").and_then(Value::as_array) {
            Some(logs) => Ok(Some(logs.clone())),
            None => Ok(None),
        },
        404 => Ok(Some(Vec::new())),
        401 => Err("Your session has expired. Please run /login to sign in again.".to_owned()),
        _ => Ok(None),
    }
}

/// `appendSessionLogImpl` (`sessionIngress.ts:63-186`): optimistic concurrency
/// with `Last-Uuid`, a 409 adoption ladder, 401 non-retryable, exponential
/// backoff capped at 8 s, ten attempts.
///
/// `entry` must carry a `uuid`; legacy reads `entry.uuid` on every success
/// path, so an entry without one cannot advance the chain.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn append_session_log_with(
    transport: &dyn SessionIngressTransport,
    state: &mut SessionIngressState,
    session_id: &str,
    entry: &Value,
    url: &str,
    headers: &BTreeMap<String, String>,
    after_last_compact: bool,
) -> bool {
    let entry_uuid = entry
        .get("uuid")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let mut attempt = 0usize;
    while attempt < SESSION_INGRESS_MAX_RETRIES {
        attempt += 1;
        let mut request_headers = headers.clone();
        if let Some(last_uuid) = state.last_uuid(session_id) {
            request_headers.insert("Last-Uuid".into(), last_uuid.to_owned());
        }
        let mut retry_immediately = false;
        match transport.put_json(url, &request_headers, entry) {
            Ok(response) => match response.status {
                200 | 201 => {
                    state.set_last_uuid(session_id, &entry_uuid);
                    return true;
                }
                409 => {
                    let server_last_uuid = response.header("x-last-uuid").map(str::to_owned);
                    if server_last_uuid.as_deref() == Some(entry_uuid.as_str()) {
                        // The entry was stored but the client saw an error; adopt
                        // it rather than retrying an append the server already has.
                        state.set_last_uuid(session_id, &entry_uuid);
                        return true;
                    }
                    if let Some(server_last_uuid) = server_last_uuid {
                        state.set_last_uuid(session_id, &server_last_uuid);
                        retry_immediately = true;
                    } else {
                        // Older endpoints omit the header; re-fetch the chain
                        // head. A 401 here lands in legacy's outer catch and is
                        // retryable, so `Err` is not terminal for append.
                        match fetch_session_logs_from_url(
                            transport,
                            url,
                            headers,
                            after_last_compact,
                        ) {
                            Ok(Some(logs)) => match find_last_uuid(&logs) {
                                Some(adopted) => {
                                    state.set_last_uuid(session_id, &adopted);
                                    retry_immediately = true;
                                }
                                // Null/empty logs cannot name the chain head.
                                None => return false,
                            },
                            // `fetchSessionLogsFromUrl` returns null for an
                            // invalid shape or operational failure; legacy's
                            // `findLastUuid(null)` is undefined → give up.
                            Ok(None) => return false,
                            // 401 throws upstream and lands in legacy's outer
                            // catch, which is retryable.
                            Err(_) => {}
                        }
                    }
                }
                401 => return false,
                // Every other 4xx (429 included) is retryable.
                _ => {}
            },
            // Network errors and 5xx (axios throws for `status >= 500`).
            Err(_) => {}
        }
        if attempt == SESSION_INGRESS_MAX_RETRIES {
            return false;
        }
        if !retry_immediately {
            transport.sleep(Duration::from_millis(session_ingress_retry_delay_ms(
                attempt,
            )));
        }
    }
    false
}

/// `appendSessionLog` (`sessionIngress.ts:193-212`). The token check is the
/// caller's (legacy reads `getSessionIngressAuthToken()` here); a missing token
/// means "do not call the API", which the caller expresses by not invoking
/// this function.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn append_session_log(
    transport: &dyn SessionIngressTransport,
    state: &mut SessionIngressState,
    session_id: &str,
    entry: &Value,
    url: &str,
    session_token: &str,
    after_last_compact: bool,
) -> bool {
    if session_token.is_empty() {
        return false;
    }
    let headers = session_ingress_headers(session_token);
    append_session_log_with(
        transport,
        state,
        session_id,
        entry,
        url,
        &headers,
        after_last_compact,
    )
}

/// `getSessionLogs` (`sessionIngress.ts:217-240`): on success, adopt the last
/// entry's uuid so the next append continues the chain.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_session_logs(
    transport: &dyn SessionIngressTransport,
    state: &mut SessionIngressState,
    session_id: &str,
    url: &str,
    session_token: &str,
    after_last_compact: bool,
) -> std::result::Result<Option<Vec<Value>>, String> {
    if session_token.is_empty() {
        return Ok(None);
    }
    let headers = session_ingress_headers(session_token);
    let logs = fetch_session_logs_from_url(transport, url, &headers, after_last_compact)?;
    if let Some(logs) = &logs
        && let Some(last_uuid) = find_last_uuid(logs)
    {
        state.set_last_uuid(session_id, &last_uuid);
    }
    Ok(logs)
}

/// `getSessionLogsViaOAuth` (`sessionIngress.ts:246-259`): the Sessions API
/// variant used for teleporting a session, with its own base URL.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_session_logs_via_oauth(
    transport: &dyn SessionIngressTransport,
    state: &mut SessionIngressState,
    session_id: &str,
    access_token: &str,
    org_uuid: &str,
    base_api_url: &str,
    after_last_compact: bool,
) -> std::result::Result<Option<Vec<Value>>, String> {
    let url = format!("{base_api_url}/v1/session_ingress/session/{session_id}");
    let headers = teleport_headers(access_token, org_uuid);
    let logs = fetch_session_logs_from_url(transport, &url, &headers, after_last_compact)?;
    if let Some(logs) = &logs
        && let Some(last_uuid) = find_last_uuid(logs)
    {
        state.set_last_uuid(session_id, &last_uuid);
    }
    Ok(logs)
}

/// `getTeleportEvents` (`sessionIngress.ts:291-415`).
///
/// Opaque-cursor pagination (1000/page, 100-page cap); `payload` IS the
/// transcript entry, and a null payload is skipped. 404 on page 0 is the
/// ambiguous "not deployed / not backfilled" case and returns `Ok(None)`; a
/// later 404 returns the pages already collected. 401 is the login error.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_teleport_events(
    transport: &dyn SessionIngressTransport,
    session_id: &str,
    access_token: &str,
    org_uuid: &str,
    base_api_url: &str,
) -> std::result::Result<Option<Vec<Value>>, String> {
    let url = format!("{base_api_url}/v1/code/sessions/{session_id}/teleport-events");
    let headers = teleport_headers(access_token, org_uuid);
    let mut all = Vec::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0usize;
    while pages < TELEPORT_MAX_PAGES {
        let mut query = vec![("limit".to_owned(), TELEPORT_PAGE_LIMIT.to_string())];
        if let Some(cursor) = &cursor {
            query.push(("cursor".to_owned(), cursor.clone()));
        }
        let response = match transport.get_json(&url, &headers, &query) {
            Ok(response) => response,
            Err(_) => return Ok(None),
        };
        match response.status {
            404 => {
                // Page 0: ambiguous not-found → let the caller fall back.
                // Mid-pagination: the session was deleted; return what we have.
                return Ok(if pages == 0 { None } else { Some(all) });
            }
            401 => {
                return Err(
                    "Your session has expired. Please run /login to sign in again.".to_owned(),
                );
            }
            200 => {}
            _ => return Ok(None),
        }
        let Some(data) = response.body.get("data").and_then(Value::as_array) else {
            return Ok(None);
        };
        for event in data {
            if let Some(payload) = event.get("payload")
                && !payload.is_null()
            {
                all.push(payload.clone());
            }
        }
        pages += 1;
        // `next_cursor == null` covers both absent and null (`:392-398`); a
        // non-string cursor would stringify into the query in JS, but the
        // server contract is a string, so anything else ends the stream here.
        match response.body.get("next_cursor") {
            None | Some(Value::Null) => break,
            Some(Value::String(next)) => cursor = Some(next.clone()),
            Some(_) => break,
        }
    }
    // The page cap is a warning in legacy, not a failure — return what exists.
    Ok(Some(all))
}

// ---------------------------------------------------------------------------
// `services/api/referral.ts` — passes eligibility cache, credit formatting
// ---------------------------------------------------------------------------
//
// The network half of `referral.ts` is the same external-service seam as
// session ingress: `fetchReferralEligibility`/`fetchReferralRedemptions` are
// two GETs behind OAuth headers. What is owned here is the cache policy and
// the display formatting, which the `/passes` surface decides on. The
// interactive wiring lives in `commands.rs`, outside this lane.

/// `CACHE_EXPIRATION_MS` (`referral.ts:21`): 24 hours.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const REFERRAL_CACHE_EXPIRATION_MS: u64 = 24 * 60 * 60 * 1000;

/// `shouldCheckForPasses` (`referral.ts:71-77`): an organization UUID, a
/// Claude.ai subscription, and the **max** plan. `organizationUuid` is tested
/// for JS truthiness, so an empty string does not qualify.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn should_check_for_passes(
    organization_uuid: Option<&str>,
    is_claude_ai_subscriber: bool,
    subscription_type: Option<&str>,
) -> bool {
    organization_uuid.is_some_and(|uuid| !uuid.is_empty())
        && is_claude_ai_subscriber
        && subscription_type == Some("max")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PassesCacheStatus {
    pub eligible: bool,
    pub needs_refresh: bool,
    pub has_cache: bool,
}

/// `checkCachedPassesEligibility` (`referral.ts:83-126`).
///
/// `cached` is the org's `{ eligible, timestamp }` entry. A missing entry means
/// "eligible: false, needs refresh: true, no cache"; a stale entry still
/// reports its cached `eligible` value while asking for a refresh.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn passes_cache_status(
    should_check: bool,
    cached: Option<(bool, u64)>,
    now_ms: u64,
) -> PassesCacheStatus {
    if !should_check {
        return PassesCacheStatus {
            eligible: false,
            needs_refresh: false,
            has_cache: false,
        };
    }
    match cached {
        None => PassesCacheStatus {
            eligible: false,
            needs_refresh: true,
            has_cache: false,
        },
        Some((eligible, timestamp)) => PassesCacheStatus {
            eligible,
            needs_refresh: now_ms.saturating_sub(timestamp) > REFERRAL_CACHE_EXPIRATION_MS,
            has_cache: true,
        },
    }
}

/// `CURRENCY_SYMBOLS` (`referral.ts:128-137`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const CURRENCY_SYMBOLS: [(&str, &str); 8] = [
    ("USD", "$"),
    ("EUR", "\u{20ac}"),
    ("GBP", "\u{00a3}"),
    ("BRL", "R$"),
    ("CAD", "CA$"),
    ("AUD", "A$"),
    ("NZD", "NZ$"),
    ("SGD", "S$"),
];

/// `formatCreditAmount` (`referral.ts:139-144`).
///
/// JS quirks kept, because the string reaches the user verbatim:
/// * an unknown currency uses `` `${currency} ` `` — including the literal
///   `undefined` when the field is absent;
/// * a missing amount is `NaN` and prints as `NaN`, not `0`;
/// * a whole amount prints without decimals (`$10`), anything else with two
///   (`$12.50`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn format_credit_amount(currency: Option<&str>, amount_minor_units: Option<f64>) -> String {
    let symbol = match currency {
        Some(currency) => CURRENCY_SYMBOLS
            .iter()
            .find(|(name, _)| *name == currency)
            .map(|(_, symbol)| (*symbol).to_owned())
            .unwrap_or_else(|| format!("{currency} ")),
        None => "undefined ".to_owned(),
    };
    let amount = amount_minor_units.unwrap_or(f64::NAN) / 100.0;
    let formatted = if !amount.is_finite() {
        "NaN".to_owned()
    } else if amount.fract() == 0.0 {
        // JS `String(-0)` is "0"; the integral branch must not print "-0".
        if amount == 0.0 {
            "0".to_owned()
        } else if amount.abs() < 1e21 {
            format!("{}", amount as i64)
        } else {
            format!("{amount}")
        }
    } else {
        format!("{amount:.2}")
    };
    format!("{symbol}{formatted}")
}

/// The org's `passesEligibilityCache[orgId]` entry (`referral.ts:105-106`,
/// `:153-155`, `:164-166`), read from the legacy config document.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn cached_passes_entry<'a>(config: &'a Value, organization_uuid: &str) -> Option<&'a Value> {
    config.get("passesEligibilityCache")?.get(organization_uuid)
}

// ---------------------------------------------------------------------------
// services/api/adminRequests.ts — Team/Enterprise admin requests
// ---------------------------------------------------------------------------

/// `AdminRequestType` (`adminRequests.ts:5`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdminRequestType {
    LimitIncrease,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    SeatUpgrade,
}

impl AdminRequestType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LimitIncrease => "limit_increase",
            Self::SeatUpgrade => "seat_upgrade",
        }
    }
}

/// `AdminRequestStatus` (`:7`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdminRequestStatus {
    Pending,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Approved,
    Dismissed,
}

impl AdminRequestStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Dismissed => "dismissed",
        }
    }
}

/// The three endpoints' HTTP seam. A real transport is
/// [`ReqwestAdminRequestTransport`]; tests drive a recorder.
pub trait AdminRequestTransport: Send + Sync {
    fn get_json(&self, url: &str, headers: &BTreeMap<String, String>) -> Result<Value, String>;
    fn post_json(
        &self,
        url: &str,
        headers: &BTreeMap<String, String>,
        body: &Value,
    ) -> Result<Value, String>;
}

const MAX_ADMIN_API_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

fn read_bounded_json(response: Response, limit: usize) -> std::result::Result<Value, String> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(format!("response body exceeds {limit} bytes"));
    }
    let mut bytes = Vec::new();
    response
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() > limit {
        return Err(format!("response body exceeds {limit} bytes"));
    }
    serde_json::from_slice(&bytes).map_err(|error| error.to_string())
}

pub struct ReqwestAdminRequestTransport;

impl AdminRequestTransport for ReqwestAdminRequestTransport {
    fn get_json(&self, url: &str, headers: &BTreeMap<String, String>) -> Result<Value, String> {
        let client = reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|error| error.to_string())?;
        let mut request = client.get(url);
        for (key, value) in headers {
            request = request.header(key, value);
        }
        let response = request.send().map_err(|error| error.to_string())?;
        if !response.status().is_success() {
            return Err(format!(
                "Request failed with status code {}",
                response.status().as_u16()
            ));
        }
        read_bounded_json(response, MAX_ADMIN_API_RESPONSE_BYTES)
    }

    fn post_json(
        &self,
        url: &str,
        headers: &BTreeMap<String, String>,
        body: &Value,
    ) -> Result<Value, String> {
        let client = reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|error| error.to_string())?;
        let mut request = client.post(url);
        for (key, value) in headers {
            request = request.header(key, value);
        }
        let response = request
            .json(body)
            .send()
            .map_err(|error| error.to_string())?;
        if !response.status().is_success() {
            return Err(format!(
                "Request failed with status code {}",
                response.status().as_u16()
            ));
        }
        read_bounded_json(response, MAX_ADMIN_API_RESPONSE_BYTES)
    }
}

/// The endpoint family, mirroring `createAdminRequest`/`getMyAdminRequests`/
/// `checkAdminRequestEligibility` (`adminRequests.ts:38-120`).
pub struct AdminRequestClient<'a, T: AdminRequestTransport + ?Sized> {
    pub transport: &'a T,
    pub base_api_url: &'a str,
    pub access_token: &'a str,
    pub org_uuid: &'a str,
}

impl<T: AdminRequestTransport + ?Sized> AdminRequestClient<'_, T> {
    fn headers(&self) -> BTreeMap<String, String> {
        let mut headers = oauth_headers(self.access_token);
        headers.insert("x-organization-uuid".into(), self.org_uuid.to_owned());
        headers
    }

    fn url(&self, suffix: &str) -> String {
        format!(
            "{}/api/oauth/organizations/{}/admin_requests{suffix}",
            self.base_api_url, self.org_uuid
        )
    }

    pub fn eligibility(&self, request_type: AdminRequestType) -> Result<Value, String> {
        self.transport.get_json(
            &self.url(&format!(
                "/eligibility?request_type={}",
                request_type.as_str()
            )),
            &self.headers(),
        )
    }

    pub fn my_requests(
        &self,
        request_type: AdminRequestType,
        statuses: &[AdminRequestStatus],
    ) -> Result<Value, String> {
        let mut url = self.url(&format!("/me?request_type={}", request_type.as_str()));
        for status in statuses {
            url.push_str("&statuses=");
            url.push_str(status.as_str());
        }
        self.transport.get_json(&url, &self.headers())
    }

    pub fn create(&self, body: &Value) -> Result<Value, String> {
        self.transport
            .post_json(&self.url(""), &self.headers(), body)
    }
}

/// `fetchUtilization`'s HTTP seam (`services/api/usage.ts:23-57`). Tests drive
/// a recorder; [`ReqwestUtilizationTransport`] is the production 5-second GET.
pub trait UtilizationTransport: Send + Sync {
    fn get_json(&self, url: &str, headers: &BTreeMap<String, String>) -> Result<Value, String>;
}

pub struct ReqwestUtilizationTransport;

impl UtilizationTransport for ReqwestUtilizationTransport {
    fn get_json(&self, url: &str, headers: &BTreeMap<String, String>) -> Result<Value, String> {
        let client = reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(|error| error.to_string())?;
        let mut request = client.get(url);
        for (key, value) in headers {
            request = request.header(key, value);
        }
        let response = request.send().map_err(|error| error.to_string())?;
        if !response.status().is_success() {
            return Err(format!(
                "Request failed with status code {}",
                response.status().as_u16()
            ));
        }
        read_bounded_json(response, MAX_ADMIN_API_RESPONSE_BYTES)
    }
}

/// `GET /api/oauth/usage` (`usage.ts:55`) with the headers legacy builds from
/// `getAuthHeaders()` (`utils/http.ts:69-99`) plus the CLI user agent
/// (`usage.ts:44-49`).
pub struct UtilizationClient<'a, T: UtilizationTransport + ?Sized> {
    pub transport: &'a T,
    pub base_api_url: &'a str,
    pub access_token: &'a str,
}

impl<T: UtilizationTransport + ?Sized> UtilizationClient<'_, T> {
    pub fn fetch(&self) -> Result<Value, String> {
        let mut headers = BTreeMap::new();
        headers.insert(
            "Authorization".into(),
            format!("Bearer {}", self.access_token),
        );
        headers.insert("anthropic-beta".into(), OAUTH_BETA_HEADER.to_owned());
        headers.insert("Content-Type".into(), "application/json".into());
        headers.insert("User-Agent".into(), user_agent());
        self.transport
            .get_json(&format!("{}/api/oauth/usage", self.base_api_url), &headers)
    }
}

#[cfg(test)]
mod effort_wire_regressions {
    use super::*;
    use std::ops::{Deref, DerefMut};

    struct TestApiClient {
        client: ApiClient,
        _config_dir: tempfile::TempDir,
    }

    impl Deref for TestApiClient {
        type Target = ApiClient;

        fn deref(&self) -> &Self::Target {
            &self.client
        }
    }

    impl DerefMut for TestApiClient {
        fn deref_mut(&mut self) -> &mut Self::Target {
            &mut self.client
        }
    }

    fn environment(capabilities: &str) -> crate::env_guard::EnvGuard {
        let guard = crate::env_guard::EnvGuard::set_multiple(&[
            ("CLAUDE_CODE_CLIENT_CERT", ""),
            ("CLAUDE_CODE_CLIENT_KEY", ""),
            ("NODE_EXTRA_CA_CERTS", ""),
            ("CLAUDE_CODE_ALWAYS_ENABLE_EFFORT", "0"),
            ("CLAUDE_CODE_DISABLE_THINKING", "0"),
            ("CLAUDE_CODE_DISABLE_ADAPTIVE_THINKING", "0"),
            ("CLAUDE_CODE_MODEL_CAPABILITIES", capabilities),
            ("CLAUDE_CODE_EXTRA_BODY", ""),
            ("CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK", ""),
            ("CODENESS_CHAT_EFFORT_MODE", "auto"),
            ("MAX_THINKING_TOKENS", ""),
        ]);
        // EnvGuard holds the process-wide lock and restores the prior values.
        // The production mTLS reader treats an empty path as a real file, so
        // remove these variables instead of ever opening host TLS credentials.
        for name in [
            "CLAUDE_CODE_CLIENT_CERT",
            "CLAUDE_CODE_CLIENT_KEY",
            "NODE_EXTRA_CA_CERTS",
        ] {
            unsafe { std::env::remove_var(name) };
        }
        guard
    }

    fn client(model: &str, kind: ProviderKind, base: &str) -> TestApiClient {
        let config_dir = tempfile::tempdir().expect("isolated provider cache directory");
        let client = ApiClient::new_for_provider(
            Settings {
                api_format: match kind {
                    ProviderKind::OpenAiChat => ApiFormat::Openai,
                    ProviderKind::OpenAiResponses => ApiFormat::OpenaiResponses,
                    _ => ApiFormat::Anthropic,
                },
                provider: Some(kind),
                base_url: base.into(),
                model: model.into(),
                max_tokens: Some(4096),
                api_key: "synthetic-effort-key".into(),
                bearer_auth: false,
                headers: Default::default(),
                config_dir: config_dir.path().to_path_buf(),
                state_dir: "nonexistent-effort-state".into(),
                data_dir: "nonexistent-effort-data".into(),
            },
            kind,
        )
        .unwrap();
        TestApiClient {
            client,
            _config_dir: config_dir,
        }
    }

    fn options(level: Option<&str>) -> RichOptions {
        RichOptions {
            reasoning_effort: level.map(str::to_owned),
            thinking_mode: Some("adaptive".into()),
            ..Default::default()
        }
    }

    fn wire(client: &ApiClient, options: &RichOptions) -> Value {
        let mut body = client
            .rich_request_body(&[RichMessage::user("test")], options, false)
            .unwrap();
        let (request, _, _, _) = client
            .request_with_source(&mut body, false, true, Some(options), None)
            .unwrap();
        let built = request.build().unwrap();
        serde_json::from_slice(built.body().unwrap().as_bytes().unwrap()).unwrap()
    }

    /// A bounded loopback-only provider. Closing it after the expected replies
    /// makes an accidental third replay fail immediately instead of hanging.
    fn provider(replies: Vec<(u16, Value)>) -> (String, std::thread::JoinHandle<Vec<Value>>) {
        provider_with_content_type(
            replies
                .into_iter()
                .map(|(status, body)| (status, "application/json", body.to_string()))
                .collect(),
        )
    }

    fn provider_with_content_type(
        replies: Vec<(u16, &'static str, String)>,
    ) -> (String, std::thread::JoinHandle<Vec<Value>>) {
        use std::io::Write;
        provider_replying(replies, |stream, (status, content_type, body)| {
            write!(stream, "HTTP/1.1 {status} Test\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        })
    }

    fn provider_replying<T: Send + 'static>(
        replies: Vec<T>,
        reply: impl Fn(&mut std::net::TcpStream, T) + Send + 'static,
    ) -> (String, std::thread::JoinHandle<Vec<Value>>) {
        use std::io::{BufRead, Read};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let worker = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for response in replies {
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error)
                            if error.kind() == std::io::ErrorKind::WouldBlock
                                && Instant::now() < deadline =>
                        {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        _ => return requests,
                    }
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut reader = std::io::BufReader::new(&mut stream);
                let mut length = None;
                loop {
                    let mut line = String::new();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((key, value)) = line.split_once(':')
                        && key.eq_ignore_ascii_case("content-length")
                    {
                        length = Some(value.trim().parse::<usize>().unwrap());
                    }
                }
                let length = length.unwrap();
                assert!(length < 1024 * 1024);
                let mut bytes = vec![0; length];
                reader.read_exact(&mut bytes).unwrap();
                requests.push(serde_json::from_slice(&bytes).unwrap());
                drop(reader);
                reply(&mut stream, response);
            }
            requests
        });
        (base, worker)
    }

    fn send(client: &ApiClient, options: &RichOptions) -> Result<()> {
        let body = client.rich_request_body(&[RichMessage::user("test")], options, false)?;
        client.retry_attempts(
            body,
            false,
            &CancellationToken::new(),
            QueryKind::Agentic,
            Some(options),
            None,
            &mut RequestTiming::default(),
            |_, _, _| Ok(Attempt::Done(())),
        )
    }

    fn loopback_client(base: &str, kind: ProviderKind) -> TestApiClient {
        let mut client = client("connected-model", kind, base);
        client.http = AsyncClient::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        client.retry.max_retries = 0;
        client
    }

    #[test]
    fn send_rich_watchdog_ignores_sse_comments_and_allows_slow_json() {
        use std::io::Write;

        let _env = environment("");
        let (base, server) = provider_replying(
            vec!["text/event-stream", "application/json"],
            |stream, content_type| {
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
                if content_type == "text/event-stream" {
                    for _ in 0..40 {
                        if stream.write_all(b": keep-alive\n\n").is_err() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(15));
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(250));
                    let body = json!({"choices":[{
                        "index": 0, "message":{"role":"assistant","content":"ok"},
                        "finish_reason":"stop"
                    }]});
                    write!(stream, "{body}").unwrap();
                }
            },
        );
        let mut client = loopback_client(&base, ProviderKind::OpenAiChat);
        client.client = client
            .client
            .with_stream_idle_timeout(Some(Duration::from_millis(125)));
        let ask = || {
            client.send_rich(
                &[RichMessage::user("question")],
                &RichOptions::default(),
                &CancellationToken::new(),
            )
        };
        assert!(ask().unwrap_err().is::<StreamIdleTimeout>());
        assert_eq!(ask().unwrap().text(), "ok");
        assert_eq!(client.stream_idle_stats().aborts, 1);
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|request| request["stream"] == true));
    }

    #[test]
    fn blocking_rich_watchdog_does_not_reset_on_anthropic_ping() {
        use std::io::Write;

        let _env = environment("");
        let (base, server) = provider_replying(vec![()], |stream, ()| {
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
            for _ in 0..100 {
                if stream.write_all(b"event: ping\ndata: {}\n\n").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
        });
        let mut client = loopback_client(&base, ProviderKind::Anthropic);
        client.client = client
            .client
            .with_stream_idle_timeout(Some(Duration::from_millis(125)));

        let started = Instant::now();
        let error = client
            .send_rich(
                &[RichMessage::user("question")],
                &RichOptions::default(),
                &CancellationToken::new(),
            )
            .unwrap_err();
        assert!(error.is::<StreamIdleTimeout>(), "{error:#}");
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "ping frames extended the idle window: {:?}",
            started.elapsed()
        );

        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0]["stream"].as_bool().unwrap());
    }

    #[test]
    fn streaming_fallback_callback_can_cancel_before_replay() {
        let _env = environment("");
        let partial = format!(
            "data: {}\n\n",
            json!({"choices":[{"index":0,"delta":{"content":"partial"},"finish_reason":null}]})
        );
        let (base, server) = provider_with_content_type(vec![(200, "text/event-stream", partial)]);
        let client = loopback_client(&base, ProviderKind::OpenAiChat);
        let cancel = CancellationToken::new();
        let mut events = Vec::new();
        let error = client
            .stream_rich(
                &[RichMessage::user("question")],
                &RichOptions::default(),
                &cancel,
                |event| match event {
                    RichEvent::Text(_) => events.push("partial"),
                    RichEvent::StreamingFallback => {
                        events.push("fallback");
                        cancel.cancel();
                    }
                    RichEvent::Error(_) => events.push("error"),
                    _ => {}
                },
            )
            .unwrap_err();
        assert!(error.is::<ProviderCancelled>());
        assert_eq!(events, ["partial", "fallback", "error"]);
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn nonstreaming_fallback_is_available_for_each_turn_on_one_client() {
        let _env = environment("");
        let truncated = format!(
            "data: {}\n\n",
            json!({"choices":[{"index":0,"delta":{"content":"partial"},"finish_reason":null}]})
        );
        let mut replies = Vec::new();
        let answers = ["first fallback", "second fallback", "text fallback"];
        for answer in answers {
            replies.push((200, "text/event-stream", truncated.clone()));
            let body = json!({
                "id": "chatcmpl-fixture",
                "model": "connected-model",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": answer},
                    "finish_reason": "stop",
                }]
            });
            replies.push((200, "application/json", body.to_string()));
        }
        let (base, server) = provider_with_content_type(replies);
        let client = loopback_client(&base, ProviderKind::OpenAiChat);
        let cancel = CancellationToken::new();
        let options = RichOptions::default();
        let mut history = vec![RichMessage::user("first question")];
        for (next_question, answer) in [("second question", answers[0]), ("", answers[1])] {
            let mut notices = 0;
            let turn = client
                .stream_rich(&history, &options, &cancel, |event| {
                    if matches!(event, RichEvent::StreamingFallback) {
                        notices += 1;
                    }
                })
                .unwrap();
            assert_eq!(turn.text(), answer);
            assert_eq!(notices, 1);
            history.push(turn.assistant_message());
            history.push(RichMessage::user(next_question));
        }
        assert_eq!(
            client
                .stream(&[Message::user("text question")], &cancel, |_| {})
                .unwrap(),
            answers[2]
        );

        let requests = server.join().unwrap();
        let streaming: Vec<_> = requests
            .iter()
            .map(|request| request["stream"].as_bool().unwrap_or(false))
            .collect();
        assert_eq!(streaming, [true, false, true, false, true, false]);
        for request in &requests[2..4] {
            assert_eq!(request["messages"][1]["role"], "assistant");
            assert_eq!(request["messages"][1]["content"], answers[0]);
        }

        // The operator's live process-level opt-out still takes effect. It
        // rejects this call without trying the configured fallback request.
        // The outer environment guard owns the process-wide environment lock
        // and restores this variable after the test. Change its value under the
        // same lock to exercise the live opt-out without nesting a guard.
        unsafe {
            std::env::set_var("CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK", "1");
        }
        let (base, server) =
            provider_with_content_type(vec![(200, "text/event-stream", truncated)]);
        let client = loopback_client(&base, ProviderKind::OpenAiChat);
        assert!(
            client
                .stream_rich(
                    &[RichMessage::user("disabled question")],
                    &options,
                    &cancel,
                    |_| {},
                )
                .is_err()
        );
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn gateway_model_listing_is_authenticated_deduplicated_and_cached() {
        use std::io::{BufRead, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = std::io::BufReader::new(&mut stream);
            let mut request = String::new();
            let mut headers = String::new();
            reader.read_line(&mut request).unwrap();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                headers.push_str(&line);
            }
            let body = json!({"data": [
                {"id": "fixture/model-one", "display_name": "Display One", "magpie_label": "Magpie One", "owned_by": "fixture-owner", "context_window": 128000},
                {"id": "fixture/model-two", "display_name": "Display Two", "owned_by": "fixture-owner", "max_input_tokens": 1000000},
                {"id": "fixture/model-two", "display_name": "Duplicate Label", "context_window": 64000},
                {"id": ""}
            ]})
            .to_string();
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            (request, headers)
        });
        let client = loopback_client(&base, ProviderKind::Anthropic);
        let models = client.list_models().unwrap();
        assert_eq!(
            models
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            ["fixture/model-one", "fixture/model-two"]
        );
        assert_eq!(models[0].label, "Magpie One");
        assert_eq!(models[0].description, "fixture-owner · via magpie");
        assert_eq!(models[1].label, "Display Two");
        assert_eq!(models[1].description, "fixture-owner · listed by gateway");
        assert_eq!(client.list_models().unwrap(), models);
        assert_eq!(client.model_display_label(), "connected-model");
        // Close the one-shot gateway before either switch. The picker already
        // received the exact limits, including the second model's alias field.
        let (request, headers) = server.join().unwrap();
        client.set_model("fixture/model-one").unwrap();
        assert_eq!(client.model_display_label(), "Magpie One");
        let origin = client.deployment_origin();
        assert_eq!(
            crate::deployment_limits::context_window_for(Some(&origin), "fixture/model-one"),
            Some(128_000)
        );
        let mut next = client.settings_snapshot();
        next.model = "fixture/model-two".into();
        crate::deployment_limits::store(
            &next.config_dir,
            &origin,
            &next.model,
            &Default::default(),
        )
        .unwrap();
        let mut switched = ApiClient::new(next).unwrap();
        switched.inherit_model_catalog(&client);
        switched.warm_active_deployment_limits();
        assert_eq!(switched.model_display_label(), "Display Two");
        assert_eq!(
            crate::deployment_limits::context_window_for(Some(&origin), "fixture/model-two"),
            Some(1_000_000)
        );
        assert!(request.starts_with("GET /v1/models HTTP/1.1"));
        assert!(
            headers
                .to_ascii_lowercase()
                .contains("x-api-key: synthetic-effort-key")
        );
        assert!(headers.to_ascii_lowercase().contains(&format!(
            "user-agent: codeness/{}",
            env!("CARGO_PKG_VERSION")
        )));
    }

    #[test]
    fn gateway_context_lookup_requires_the_complete_model_id() {
        use std::io::{BufRead, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = std::io::BufReader::new(&mut stream);
            let mut line = String::new();
            loop {
                line.clear();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
            }
            let body = json!({"data": [{
                "id": "anthropic/magpie-7246516040",
                "context_window": 1000000,
                "max_output_tokens": 128000
            }]})
            .to_string();
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        });
        let client = loopback_client(&base, ProviderKind::Anthropic);
        let origin = client.deployment_origin();
        let requested = "raccoon/magpie-7246516040";
        client.warm_deployment_limits(requested);
        assert_eq!(
            crate::deployment_limits::context_window_for(Some(&origin), requested),
            None
        );
        server.join().unwrap();
    }

    #[test]
    fn gateway_context_lookup_uses_the_connected_model_id() {
        use std::io::{BufRead, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(3);
            let (mut stream, _) = loop {
                match listener.accept() {
                    Ok(connection) => break connection,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("gateway context request was not received: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            let mut reader = std::io::BufReader::new(&mut stream);
            let mut line = String::new();
            loop {
                line.clear();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
            }
            let body = json!({"data": [{
                "id": "raccoon/sn-deepseek-v4-1-flash-1017",
                "display_name": "DeepSeek-V4.1-Flash-1017",
                "context_window": 1000000,
                "max_output_tokens": 128000
            }]})
            .to_string();
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        });
        let mut client = loopback_client(&base, ProviderKind::Anthropic);
        let config_dir = tempfile::tempdir().expect("gateway context cache directory");
        client.settings.config_dir = config_dir.path().to_path_buf();
        let model = "raccoon/sn-deepseek-v4-1-flash-1017";
        let origin = client.deployment_origin();
        client.warm_deployment_limits(model);
        assert_eq!(
            crate::deployment_limits::context_window_for(Some(&origin), model),
            Some(1_000_000)
        );
        server.join().unwrap();
    }

    #[test]
    fn effort_attempts_match_dispatched_parameters_and_exclude_previews() {
        let _env = environment("");
        unsafe { std::env::set_var("CLAUDE_CODE_DISABLE_ADAPTIVE_THINKING", "1") };
        for (kind, protocol, cap) in [
            (ProviderKind::OpenAiChat, "openai", "max_completion_tokens"),
            (
                ProviderKind::OpenAiResponses,
                "openai-responses",
                "max_output_tokens",
            ),
            (ProviderKind::Anthropic, "anthropic", "max_tokens"),
        ] {
            let (base, server) = provider(vec![(200, json!({}))]);
            let client = loopback_client(&base, kind);
            let options = RichOptions {
                thinking_mode: Some("enabled".into()),
                thinking_budget_tokens: Some(2048),
                ..Default::default()
            };
            let _preview = wire(&client, &options);
            assert!(client.take_effort_attempts().is_empty());
            send(&client, &options).unwrap();
            let requests = server.join().unwrap();
            assert_eq!(requests.len(), 1);
            let sent = &requests[0];
            assert_eq!(
                json!(client.take_effort_attempts()),
                json!([{
                    "protocol": protocol, "model": "connected-model", "effort": null,
                    "thinking": sent["thinking"]["type"],
                    "budget_tokens": sent["thinking"]["budget_tokens"],
                    "output_limit": sent[cap], "retry_reason": null
                }])
            );
            assert!(client.take_effort_attempts().is_empty());
        }
    }

    #[test]
    fn effort_attempts_discard_arbitrary_extra_body_values() {
        let body = json!({
            "output_config": {"effort": "private-value"},
            "thinking": {"type": "private-mode", "budget_tokens": "private-budget"},
            "max_tokens": 1024, "messages": [{"content": "private-input"}],
        });
        for model in [
            "https://host.invalid?token=private",
            "sk-syntheticabcdefghijk",
        ] {
            let attempt = EffortAttempt::from_wire(ProviderKind::Anthropic, model, &body);
            assert_eq!(attempt.model, "[REDACTED]");
            assert_eq!(attempt.effort, Some("other"));
            assert_eq!(attempt.thinking, Some("other"));
            assert_eq!(attempt.budget_tokens, None);
            assert_eq!(attempt.output_limit, Some(1024));
            assert!(!json!(attempt).to_string().contains("private"));
        }
    }

    #[test]
    fn effort_attempts_exclude_other_query_sources() {
        let _env = environment("");
        let (base, server) = provider(vec![(200, json!({}))]);
        let mut client = loopback_client(&base, ProviderKind::OpenAiChat);
        client.query_source = Some("agent:review".to_owned());
        send(&client, &options(Some("high"))).unwrap();
        assert_eq!(server.join().unwrap().len(), 1);
        assert!(client.take_effort_attempts().is_empty());
    }

    #[test]
    fn effort_field_rejection_replays_once_and_is_remembered_only_after_success() {
        let _env = environment("");
        for kind in [
            ProviderKind::Anthropic,
            ProviderKind::OpenAiChat,
            ProviderKind::OpenAiResponses,
        ] {
            let field = chat_effort::effort_field(kind).unwrap();
            let rejected = json!({"error":{"code":"unsupported_parameter","param":field,"message":"unsupported parameter"}});
            let (base, server) =
                provider(vec![(400, rejected), (200, json!({})), (200, json!({}))]);
            let client = loopback_client(&base, kind);
            let options = options(Some("max"));
            send(&client, &options).unwrap();
            send(&client, &options).unwrap();
            let requests = server.join().unwrap();
            assert_eq!(requests.len(), 3, "{kind:?}");
            assert_eq!(chat_effort::effort_value(&requests[0], field), Some("max"));
            for request in &requests[1..] {
                assert!(
                    chat_effort::effort_value(request, field).is_none(),
                    "{request}"
                );
                assert_eq!(request["model"], "connected-model");
            }
            let attempts = client.take_effort_attempts();
            assert_eq!(attempts.len(), 3);
            assert_eq!(attempts[0].effort, Some("max"));
            assert_eq!(attempts[1].effort, None);
            assert_eq!(attempts[1].retry_reason, Some("effort_removed"));
            assert_eq!(attempts[2].effort, None);
            assert_eq!(attempts[2].retry_reason, None);
            assert!(
                client
                    .effort_report(&options)
                    .compact_label()
                    .starts_with("max→")
            );
        }
    }

    #[test]
    fn effort_value_rejection_replays_with_the_provider_declared_level() {
        let _env = environment("");
        for kind in [
            ProviderKind::Anthropic,
            ProviderKind::OpenAiChat,
            ProviderKind::OpenAiResponses,
        ] {
            let field = chat_effort::effort_field(kind).unwrap();
            let rejected = json!({"error":{"code":"invalid_value","param":field,"message":"Unsupported value: 'max'. Supported values are: 'low', 'medium', and 'high'."}});
            let (base, server) =
                provider(vec![(400, rejected), (200, json!({})), (200, json!({}))]);
            let client = loopback_client(&base, kind);
            let options = options(Some("max"));
            send(&client, &options).unwrap();
            send(&client, &options).unwrap();
            let requests = server.join().unwrap();
            assert_eq!(requests.len(), 3, "{kind:?}");
            assert_eq!(chat_effort::effort_value(&requests[0], field), Some("max"));
            assert_eq!(chat_effort::effort_value(&requests[1], field), Some("high"));
            assert_eq!(chat_effort::effort_value(&requests[2], field), Some("high"));
            let attempts = client.take_effort_attempts();
            assert_eq!(attempts.len(), 3);
            assert_eq!(attempts[0].effort, Some("max"));
            assert_eq!(attempts[0].retry_reason, None);
            assert_eq!(attempts[1].effort, Some("high"));
            assert_eq!(attempts[1].retry_reason, Some("effort_downgraded"));
            assert_eq!(attempts[2].effort, Some("high"));
            assert_eq!(attempts[2].retry_reason, None);
            assert_eq!(client.effort_report(&options).compact_label(), "max→high");
        }
    }

    #[test]
    fn unsuccessful_effort_replay_is_not_repeated_or_cached() {
        let _env = environment("");
        for kind in [
            ProviderKind::Anthropic,
            ProviderKind::OpenAiChat,
            ProviderKind::OpenAiResponses,
        ] {
            let field = chat_effort::effort_field(kind).unwrap();
            let rejected = json!({"error":{"code":"invalid_value","param":field,"message":"Supported values are: 'high'."}});
            let rejected_again = json!({"error":{"code":"unsupported_parameter","param":field}});
            let (base, server) = provider(vec![(400, rejected), (400, rejected_again)]);
            let client = loopback_client(&base, kind);
            assert!(send(&client, &options(Some("max"))).is_err());
            assert_eq!(server.join().unwrap().len(), 2, "{kind:?}");
            assert_eq!(client.chat_effort.rejection("connected-model"), None);
        }
    }

    #[test]
    fn pinned_effort_and_unrelated_errors_are_never_replayed() {
        let _env = environment("");
        for kind in [
            ProviderKind::Anthropic,
            ProviderKind::OpenAiChat,
            ProviderKind::OpenAiResponses,
        ] {
            let field = chat_effort::effort_field(kind).unwrap();
            let pinned = match kind {
                ProviderKind::Anthropic => json!({"output_config":{"effort":"low"}}),
                ProviderKind::OpenAiChat => json!({"reasoning_effort":"low"}),
                _ => json!({"reasoning":{"effort":"low"}}),
            };
            for (extra, error, expected) in [
                (
                    pinned,
                    json!({"error":{"code":"unsupported_parameter","param":field}}),
                    "low",
                ),
                (
                    json!({}),
                    json!({"error":{"code":"unsupported_parameter","param":"tools"}}),
                    "max",
                ),
            ] {
                unsafe { std::env::set_var("CLAUDE_CODE_EXTRA_BODY", extra.to_string()) };
                let (base, server) = provider(vec![(400, error)]);
                let client = loopback_client(&base, kind);
                assert!(send(&client, &options(Some("max"))).is_err());
                let requests = server.join().unwrap();
                assert_eq!(requests.len(), 1, "{kind:?}");
                assert_eq!(
                    chat_effort::effort_value(&requests[0], field),
                    Some(expected)
                );
                let attempts = client.take_effort_attempts();
                assert_eq!(attempts.len(), 1);
                assert_eq!(attempts[0].effort, Some(expected));
                assert_eq!(attempts[0].retry_reason, None);
                assert_eq!(client.chat_effort.rejection("connected-model"), None);
            }
        }
    }

    #[test]
    fn effort_capture_uses_the_final_wire_model_and_cached_value() {
        let _env = environment("");
        unsafe { std::env::set_var("CLAUDE_CODE_EXTRA_BODY", r#"{"model":"wire-deployment"}"#) };
        let client = client(
            "configured-model",
            ProviderKind::Anthropic,
            "https://gateway.example.test",
        );
        client.chat_effort.record_rejection(
            "wire-deployment",
            chat_effort::EffortRejection::LevelAs {
                rejected: "max",
                alternative: "high",
            },
        );
        let options = options(Some("max"));
        let mut body = client
            .rich_request_body(&[RichMessage::user("test")], &options, false)
            .unwrap();
        let (_, _, attempted, _) = client
            .request_with_source(&mut body, false, true, Some(&options), None)
            .unwrap();
        let attempted = attempted.unwrap();
        assert_eq!(attempted.model, "wire-deployment");
        assert_eq!(attempted.level, "high");
    }

    #[test]
    fn accounting_uses_final_wire_model_after_completion_model_change() {
        use std::io::{BufRead, Read, Write};
        use std::sync::mpsc;

        let _env = environment("");
        let id = std::process::id();
        let configured_model = format!("fixture/accounting-configured-{id}");
        let wire_model = format!("fixture/accounting-wire-{id}");
        let completion_model = format!("fixture/accounting-completion-{id}");
        unsafe {
            std::env::set_var(
                "CLAUDE_CODE_EXTRA_BODY",
                json!({"model": wire_model}).to_string(),
            );
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (request_tx, request_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut reader = std::io::BufReader::new(&mut stream);
            let mut content_length = None;
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    content_length = Some(value.trim().parse::<usize>().unwrap());
                }
            }
            let mut bytes = vec![0; content_length.unwrap()];
            reader.read_exact(&mut bytes).unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            request_tx.send(body).unwrap();
            release_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("test did not release the provider response");
            drop(reader);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                .unwrap();
        });

        let mut client = client(&configured_model, ProviderKind::Anthropic, &base);
        client.http = AsyncClient::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap();
        client.retry.max_retries = 0;
        let client = Arc::new(client);
        let before = ProviderAccounting::model_usage();
        let send_client = Arc::clone(&client);
        let request_model = configured_model.clone();
        let sender = thread::spawn(move || {
            send_client.send_with_retries(
                json!({"model": request_model, "messages": [], "max_tokens": 8}),
                false,
                &CancellationToken::new(),
                QueryKind::Auxiliary,
                None,
                None,
                |_, _, _| {
                    Ok(Attempt::Done(ProviderTurn {
                        content: Vec::new(),
                        tool_calls: Vec::new(),
                        usage: Some(json!({"input_tokens": 17, "output_tokens": 4})),
                        stop_reason: Some("end_turn".into()),
                        status: TurnStatus::Completed,
                        message_id: Some("acct_fixture".into()),
                    }))
                },
            )
        });

        let request_body = request_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("provider did not receive the request");
        assert_eq!(request_body["model"], wire_model);
        client.set_model(completion_model.clone()).unwrap();
        release_tx.send(()).unwrap();
        assert_eq!(
            sender.join().unwrap().unwrap().usage.unwrap()["input_tokens"],
            17
        );
        server.join().unwrap();

        let after = ProviderAccounting::model_usage();
        let before_wire_tokens = before
            .get(&wire_model)
            .map_or(0, |usage| usage.input_tokens);
        assert_eq!(
            after.get(&wire_model).map_or(0, |usage| usage.input_tokens),
            before_wire_tokens + 17,
            "usage must be priced and accumulated against the final model sent on the wire"
        );
        assert_eq!(after.get(&configured_model), before.get(&configured_model));
        assert_eq!(after.get(&completion_model), before.get(&completion_model));
    }

    #[test]
    fn connected_model_ids_keep_selected_effort_without_changing_output_cap() {
        let _env = environment("");
        for model in [
            "gateway/connected-model",
            "opaque-production-deployment",
            "vendor/current-reasoner",
            "my-model-alias",
            // An explicit vendor ID is literal input too, not a built-in default.
            "claude-opus-4-7",
            "claude-opus-4-8",
        ] {
            let client = client(model, ProviderKind::Anthropic, "https://api.anthropic.com");
            for level in ["low", "medium", "high", "xhigh", "max"] {
                let options = options(Some(level));
                let body = wire(&client, &options);
                assert_eq!(
                    body.pointer("/output_config/effort"),
                    Some(&json!(level)),
                    "{model}/{level}"
                );
                assert_eq!(
                    body["thinking"],
                    json!({"type":"adaptive"}),
                    "{model}/{level}"
                );
                assert_eq!(body["max_tokens"], 4096);
                assert_eq!(body["model"], model);
                assert_eq!(
                    client.effort_report(&options),
                    EffortReport::Requested(level.into())
                );
            }
        }
    }

    #[test]
    fn custom_anthropic_deployment_requests_128k_output_by_default() {
        let _env = environment("");
        let model = "raccoon/sn-deepseek-v4-1-flash-1017";
        let mut client = client(model, ProviderKind::Anthropic, "http://127.0.0.1");
        client.settings.max_tokens = None;

        let body = wire(&client, &options(Some("max")));

        assert_eq!(body["model"], model);
        assert_eq!(body["max_tokens"], 128_000);
        assert_eq!(body.pointer("/output_config/effort"), Some(&json!("max")));

        client.settings.max_tokens = Some(128_000);
        assert_eq!(wire(&client, &options(Some("max")))["max_tokens"], 128_000);
    }

    #[test]
    fn connected_chat_gateway_keeps_model_id_and_max_effort_on_wire() {
        let _env = environment("");
        let model = "scnet/SCNet-Max";
        let client = client(model, ProviderKind::OpenAiChat, "http://127.0.0.1");
        let options = options(Some("max"));

        let body = wire(&client, &options);

        assert_eq!(body["model"], model);
        assert_eq!(body["reasoning_effort"], "max");
        assert_eq!(body["max_completion_tokens"], 4096);
        assert!(body.get("enable_thinking").is_none());
        assert!(body.get("max_tokens").is_none());
        assert_eq!(
            client.effort_report(&options),
            EffortReport::Requested("max".into())
        );
    }

    #[test]
    fn custom_chat_defaults_to_standard_effort_and_preserves_toggle_override() {
        let _env = environment("");
        for (host, mode, standard) in [
            ("http://127.0.0.1", None, true),
            ("https://gateway.example.test", None, true),
            ("https://gateway.example.test", Some("toggle-only"), false),
            ("https://gateway.example.test", Some("standard"), true),
        ] {
            unsafe {
                match mode {
                    Some(mode) => std::env::set_var("CODENESS_CHAT_EFFORT_MODE", mode),
                    None => std::env::remove_var("CODENESS_CHAT_EFFORT_MODE"),
                }
            }
            let client = client("vendor/deployment", ProviderKind::OpenAiChat, host);
            assert_eq!(client.standard_effort(), standard, "{host}/{mode:?}");
            let options = options(Some("high"));
            let mut body = client
                .rich_request_body(&[RichMessage::user("test")], &options, false)
                .unwrap();
            let (request, _, _, _) = client
                .request_with_source(&mut body, false, true, Some(&options), None)
                .unwrap();
            let built = request.build().unwrap();
            let body: Value =
                serde_json::from_slice(built.body().unwrap().as_bytes().unwrap()).unwrap();
            assert_eq!(body["model"], "vendor/deployment");
            if standard {
                assert_eq!(body["reasoning_effort"], "high", "{host}/{mode:?}: {body}");
                assert!(body.get("enable_thinking").is_none());
            } else {
                assert!(body.get("reasoning_effort").is_none());
                assert_eq!(body["enable_thinking"], true);
            }
        }
    }

    #[test]
    fn deployment_capabilities_not_model_names_control_mappings() {
        let _env = environment(
            "only-high=thinking,adaptive_thinking,effort;only-xhigh=thinking,adaptive_thinking,effort,xhigh_effort;no-effort=thinking,adaptive_thinking",
        );
        for (model, level, expected) in [
            ("opaque", "max", Some("max")),
            ("vendor/opaque", "xhigh", Some("xhigh")),
            ("only-high", "max", Some("high")),
            ("only-high", "xhigh", Some("high")),
            ("only-xhigh", "max", Some("xhigh")),
            ("no-effort", "max", None),
        ] {
            let client = client(model, ProviderKind::Anthropic, "https://api.anthropic.com");
            let options = options(Some(level));
            let body = wire(&client, &options);
            assert_eq!(
                body.pointer("/output_config/effort")
                    .and_then(Value::as_str),
                expected,
                "{model}"
            );
            if expected != Some(level) {
                let report = client.effort_report(&options);
                assert!(
                    report.label().starts_with(&format!("{level}→")),
                    "{report:?}"
                );
                assert_eq!(report.requested_level(), expected);
                assert!(report.description().contains("Selected effort:"));
            }
        }
    }

    #[test]
    fn declared_standard_max_is_not_mistranslated_to_xhigh() {
        let _env = environment(
            "gateway-max=effort,max_effort;gateway-xhigh=effort,xhigh_effort;gateway-high=effort;gpt-5.4=effort",
        );
        for kind in [ProviderKind::OpenAiChat, ProviderKind::OpenAiResponses] {
            for (model, base, expected) in [
                ("gateway-max", "https://gateway.example.test", "max"),
                ("gateway-xhigh", "https://gateway.example.test", "xhigh"),
                ("gateway-high", "https://gateway.example.test", "high"),
                ("gpt-5.4", "https://api.openai.com", "high"),
            ] {
                // Responses is always standard; Chat uses the public host or
                // the explicit standard-mode override configured below.
                unsafe { std::env::set_var("CODENESS_CHAT_EFFORT_MODE", "standard") };
                let client = client(model, kind, base);
                let options = options(Some("max"));
                let body = wire(&client, &options);
                let field = if kind == ProviderKind::OpenAiChat {
                    "/reasoning_effort"
                } else {
                    "/reasoning/effort"
                };
                assert_eq!(
                    body.pointer(field),
                    Some(&json!(expected)),
                    "{kind:?}/{model}"
                );
                assert_eq!(
                    client.effort_report(&options).requested_level(),
                    Some(expected)
                );
            }
        }
    }

    #[test]
    fn protocol_fields_preserve_max_and_auto_remains_absent() {
        let _env = environment("");
        for kind in [ProviderKind::OpenAiChat, ProviderKind::OpenAiResponses] {
            let client = client("gpt-5.4", kind, "https://api.openai.com");
            let body = wire(&client, &options(Some("max")));
            let field = if kind == ProviderKind::OpenAiChat {
                "/reasoning_effort"
            } else {
                "/reasoning/effort"
            };
            assert_eq!(body.pointer(field), Some(&json!("max")));
            assert_eq!(
                client.effort_report(&options(Some("max"))).compact_label(),
                "max"
            );
            let auto = wire(&client, &options(None));
            assert!(auto.pointer(field).is_none());
            assert_eq!(client.effort_report(&options(None)), EffortReport::Auto);
        }
        let client = client(
            "claude-opus-5-5",
            ProviderKind::Anthropic,
            "https://api.anthropic.com",
        );
        let auto = wire(&client, &options(None));
        assert!(auto.pointer("/output_config/effort").is_none());
    }

    #[test]
    fn explicit_disable_is_not_overridden_by_max() {
        let _env = environment("");
        let client = client(
            "claude-opus-4-6",
            ProviderKind::Anthropic,
            "https://api.anthropic.com",
        );
        let options = RichOptions {
            thinking_mode: Some("disabled".into()),
            ..options(Some("max"))
        };
        let body = wire(&client, &options);
        assert!(body.get("thinking").is_none());
        assert!(body.pointer("/output_config/effort").is_none());
        assert_eq!(client.effort_report(&options), EffortReport::Off);
    }

    #[test]
    fn messages_deployment_declarations_remain_authoritative() {
        let _env = environment(
            "opaque=thinking,adaptive_thinking,effort,max_effort;limited=thinking,adaptive_thinking,effort,xhigh_effort;claude-opus-5-5=thinking,adaptive_thinking,effort;disabled=thinking,adaptive_thinking,max_effort",
        );
        for (model, expected) in [
            ("opaque", Some("max")),
            ("limited", Some("xhigh")),
            ("claude-opus-5-5", Some("high")),
            ("disabled", None),
        ] {
            let client = client(
                model,
                ProviderKind::Anthropic,
                "https://gateway.example.test",
            );
            let body = wire(&client, &options(Some("max")));
            assert_eq!(
                body.pointer("/output_config/effort")
                    .and_then(Value::as_str),
                expected,
                "{model}"
            );
            assert_eq!(
                providers::max_effort_reaches_the_wire(
                    model,
                    ProviderKind::Anthropic,
                    "https://gateway.example.test"
                ),
                matches!(expected, Some("max" | "xhigh"))
            );
        }
    }

    #[test]
    fn adaptive_intent_never_invents_a_model_specific_legacy_budget() {
        let _env = environment("");
        let client = client(
            "connected-model",
            ProviderKind::Anthropic,
            "https://gateway.example.test",
        );
        assert_eq!(
            wire(&client, &options(Some("max")))["thinking"],
            json!({"type":"adaptive"})
        );
        unsafe { std::env::set_var("CLAUDE_CODE_DISABLE_ADAPTIVE_THINKING", "1") };
        let error = client
            .rich_request_body(&[RichMessage::user("test")], &options(Some("max")), false)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("explicitly configure a thinking budget")
        );
        let budget_options = RichOptions {
            thinking_mode: Some("enabled".into()),
            thinking_budget_tokens: Some(2048),
            ..options(Some("max"))
        };
        assert_eq!(
            wire(&client, &budget_options)["thinking"],
            json!({"type":"enabled", "budget_tokens":2048})
        );
    }

    #[test]
    fn remembered_gateway_rejection_preserves_selected_and_request_values() {
        let _env = environment("");
        let client = client(
            "opaque",
            ProviderKind::OpenAiChat,
            "https://gateway.example.test",
        );
        client.chat_effort.record_rejection(
            "opaque",
            chat_effort::EffortRejection::LevelAs {
                rejected: "max",
                alternative: "high",
            },
        );
        assert_eq!(
            client.effort_report(&options(Some("max"))).compact_label(),
            "max→high"
        );
        client
            .chat_effort
            .record_rejection("opaque", chat_effort::EffortRejection::Field);
        let report = client.effort_report(&options(Some("max")));
        assert_eq!(report.compact_label(), "max→provider-set");
        assert!(report.description().contains("No level is sent"));
        client.clear_effort_rejections();
        assert_eq!(
            client.effort_report(&options(Some("max"))),
            EffortReport::Requested("max".into())
        );
    }
}

#[cfg(test)]
mod model_cost_tests {
    use super::*;

    #[test]
    fn fast_mode_tier_is_gated_on_the_disable_env_var() {
        let model = "us.anthropic.claude-opus-4-6-v1:0";
        let mut usage = json!({
            "speed": "fast",
            "input_tokens": 1_000_000,
            "output_tokens": 100_000,
            "cache_read_input_tokens": 10_000,
            "cache_creation_input_tokens": 1_000,
            "server_tool_use": {"web_search_requests": 2}
        });
        let enabled = CostEnvironment::default();
        let disabled = CostEnvironment {
            fast_mode_disabled: true,
            ..Default::default()
        };
        // The two searches cost $0.02 in both tiers.
        let fast = usd_cost_for_model_with(&enabled, model, &usage);
        let regular = usd_cost_for_model_with(&disabled, model, &usage);
        assert!((fast - 45.0875).abs() < 1e-12, "{fast}");
        assert!((regular - 7.53125).abs() < 1e-12, "{regular}");
        usage["speed"] = json!("standard");
        assert_eq!(usd_cost_for_model_with(&enabled, model, &usage), regular);
    }

    #[test]
    fn unknown_model_uses_default_tier_and_usage_aliases_even_at_fast_speed() {
        let usage = json!({
            "speed": "fast",
            "prompt_tokens": 1_000_000,
            "completion_tokens": 250_000,
            "cached_tokens": 500_000
        });
        for (model, expected) in [
            (None, 6.90),
            (Some("claude-haiku-4-5"), 2.30),
            (Some("unknown-default"), 11.50),
        ] {
            let env = CostEnvironment {
                default_sonnet_model: model.map(str::to_owned),
                ..Default::default()
            };
            let cost = usd_cost_for_model_with(&env, "my-opus-4-6-clone", &usage);
            assert!((cost - expected).abs() < 1e-12, "{model:?}: {cost}");
        }
    }
}

#[cfg(test)]
mod provider_response_limit_tests {
    use super::*;
    use crate::transport_deadline::BlockingResponseDeadline;
    use reqwest::Client;
    use std::{
        io::{ErrorKind, Read, Write},
        net::{TcpListener, TcpStream},
        sync::mpsc,
        thread,
    };

    const STALL: Duration = Duration::from_secs(10);
    const WATCHDOG: Duration = Duration::from_millis(175);
    const BOUND: Duration = Duration::from_secs(2);
    static SERIAL: Mutex<()> = Mutex::new(());
    const PARTIAL: &[u8] =
        b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\nConnection: close\r\n\r\nfirst";
    const COMPLETE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";

    fn client(read_timeout: Duration) -> Client {
        Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(BOUND)
            .read_timeout(read_timeout)
            .build()
            .unwrap()
    }
    fn bind() -> (TcpListener, String) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/loopback", listener.local_addr().unwrap());
        (listener, url)
    }
    fn next_request(listener: &TcpListener) -> TcpStream {
        let end = Instant::now() + BOUND;
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == ErrorKind::WouldBlock && Instant::now() < end => {
                    thread::sleep(Duration::from_millis(2));
                }
                Err(error) => panic!("accept loopback client: {error}"),
            }
        };
        read_headers(&stream);
        stream
    }
    fn read_headers(mut stream: &TcpStream) {
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(BOUND)).unwrap();
        stream.set_write_timeout(Some(BOUND)).unwrap();
        stream.set_nodelay(true).unwrap();
        let mut request = Vec::new();
        let mut buf = [0_u8; 1024];
        while !request.windows(4).any(|part| part == b"\r\n\r\n") {
            let read = stream.read(&mut buf).unwrap();
            assert_ne!(read, 0);
            request.extend_from_slice(&buf[..read]);
            assert!(request.len() <= 4096);
        }
    }
    fn opened(
        client: &Client,
        bytes: &[u8],
        deadline: BlockingResponseDeadline,
    ) -> (ProviderResponse, TcpStream) {
        let (listener, url) = bind();
        thread::scope(|s| {
            let peer = s.spawn(|| {
                let mut peer = next_request(&listener);
                peer.write_all(bytes).unwrap();
                peer
            });
            let response =
                send_request_cancelable(client.get(url), &CancellationToken::new(), deadline)
                    .unwrap()
                    .unwrap();
            (response, peer.join().unwrap())
        })
    }
    fn closed(mut peer: TcpStream) {
        assert_eq!(TRANSPORT_WORKERS.load(Ordering::Acquire), 0);
        peer.set_read_timeout(Some(Duration::from_millis(700)))
            .unwrap();
        match peer.read(&mut [0_u8; 1]) {
            Ok(0) => (),
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::ConnectionReset
                        | ErrorKind::ConnectionAborted
                        | ErrorKind::BrokenPipe
                ) =>
            {
                ()
            }
            result => panic!("expected caller to close stalled HTTP/1 connection: {result:?}"),
        }
    }
    fn watchdog(timeout: Option<Duration>) -> StreamIdleGuard {
        StreamIdleGuard::new(Arc::new(StreamIdleWatchdog::new(timeout)), Arc::default())
    }
    fn confirmed_read() {
        let until = Instant::now() + BOUND;
        while TRANSPORT_WORKERS.load(Ordering::Acquire) == 0 {
            assert!(Instant::now() < until);
            thread::sleep(Duration::from_millis(1));
        }
        thread::sleep(Duration::from_millis(40));
    }

    #[test]
    fn cancelled_blocking_sends_saturate_capacity_then_recover() {
        let _lock = SERIAL.lock().unwrap();
        let client = client(STALL);
        let (listener, url) = bind();
        let cancel = CancellationToken::new();
        let (done_tx, done_rx) = mpsc::channel();
        let mut callers = Vec::new();
        let mut peers = Vec::new();
        for _ in 0..MAX_TRANSPORT_WORKERS {
            let cancel = cancel.clone();
            let result = done_tx.clone();
            let request = client.get(&url);
            callers.push(thread::spawn(move || {
                let err = send_request_cancelable(
                    request,
                    &cancel,
                    BlockingResponseDeadline::StreamingIdle,
                )
                .unwrap_err();
                result
                    .send(err.downcast_ref::<ProviderCancelled>().is_some())
                    .unwrap();
            }));
            peers.push(next_request(&listener));
        }
        assert_eq!(
            TRANSPORT_WORKERS.load(Ordering::Acquire),
            MAX_TRANSPORT_WORKERS
        );
        let err = send_request_cancelable(
            client.get(&url),
            &cancel,
            BlockingResponseDeadline::Aggregate(STALL),
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("transport worker capacity exceeded")
        );
        assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
        let start = Instant::now();
        cancel.cancel();
        for _ in 0..MAX_TRANSPORT_WORKERS {
            assert!(
                done_rx
                    .recv_timeout(BOUND.saturating_sub(start.elapsed()))
                    .unwrap()
            );
        }
        for handle in callers {
            handle.join().unwrap();
        }
        assert_eq!(TRANSPORT_WORKERS.load(Ordering::Acquire), 0);
        let (ok, _peer) = opened(
            &client,
            COMPLETE,
            BlockingResponseDeadline::Aggregate(BOUND),
        );
        assert_eq!(
            read_response_cancelable(ok, &CancellationToken::new()).unwrap(),
            b"ok"
        );
        for peer in peers {
            closed(peer);
        }

        assert!(start.elapsed() < BOUND);
    }

    #[test]
    fn cancelled_aggregate_body_returns_typed_error_and_closes_before_peer_release() {
        let _lock = SERIAL.lock().unwrap();
        let (response, peer) = opened(
            &client(STALL),
            PARTIAL,
            BlockingResponseDeadline::Aggregate(STALL),
        );
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let read = thread::spawn(move || read_response_cancelable(response, &token));
        confirmed_read();
        let start = Instant::now();
        cancel.cancel();
        let err = read.join().unwrap().unwrap_err();
        assert!(err.downcast_ref::<ProviderCancelled>().is_some());
        closed(peer);

        assert!(start.elapsed() < BOUND);
    }

    #[test]
    fn shutdown_cancelled_stream_closes_while_reading_followup_chunk() {
        let _lock = SERIAL.lock().unwrap();
        let (response, peer) = opened(
            &client(STALL),
            PARTIAL,
            BlockingResponseDeadline::StreamingIdle,
        );
        let shutdown = crate::lifecycle::CancellationToken::new();
        let cancel = CancellationToken::from_shutdown(&shutdown);
        let (tx, rx) = mpsc::channel();
        let read = thread::spawn(move || {
            for_each_response_chunk_cancelable(response, &cancel, watchdog(None), 2000, |chunk| {
                assert_eq!(chunk, b"first");
                assert!(tokio::runtime::Handle::try_current().is_err());
                tx.send(()).unwrap();
                Ok(ChunkFlow::Continue)
            })
        });
        rx.recv_timeout(BOUND).unwrap();
        confirmed_read();
        let start = Instant::now();
        shutdown.cancel();
        let err = read.join().unwrap().unwrap_err();
        assert!(err.downcast_ref::<ProviderCancelled>().is_some());
        closed(peer);

        assert!(start.elapsed() < BOUND);
    }

    #[test]
    fn silence_and_continuous_incomplete_frames_both_count_as_idle() {
        let _lock = SERIAL.lock().unwrap();
        for drip in [false, true] {
            let (response, peer) = opened(
                &client(STALL),
                PARTIAL,
                BlockingResponseDeadline::StreamingIdle,
            );
            let keepalive = drip.then(|| {
                let mut writer = peer.try_clone().unwrap();
                thread::spawn(move || {
                    for _ in 0..200 {
                        thread::sleep(Duration::from_millis(5));
                        if writer.write_all(b"x").is_err() {
                            break;
                        }
                    }
                })
            });
            let guard = watchdog(Some(WATCHDOG));
            let start = Instant::now();
            let err = for_each_response_chunk_cancelable(
                response,
                &CancellationToken::new(),
                guard.clone(),
                2000,
                |_| Ok(ChunkFlow::Continue),
            )
            .unwrap_err();
            assert!(err.downcast_ref::<StreamIdleTimeout>().is_some());
            assert_eq!(guard.stats.lock().unwrap().warnings, 1);
            assert_eq!(guard.stats.lock().unwrap().aborts, 1);
            closed(peer);
            if let Some(drip) = keepalive {
                drip.join().unwrap();
            }

            assert!(start.elapsed() < Duration::from_millis(800));
        }
    }

    #[test]
    fn early_stop_and_consumer_failure_close_before_next_chunk() {
        let _lock = SERIAL.lock().unwrap();
        for failure in [false, true] {
            let (response, peer) = opened(
                &client(STALL),
                PARTIAL,
                BlockingResponseDeadline::StreamingIdle,
            );
            let result = for_each_response_chunk_cancelable(
                response,
                &CancellationToken::new(),
                watchdog(None),
                2000,
                |_| {
                    if failure {
                        bail!("consumer error");
                    }
                    Ok(ChunkFlow::Stop)
                },
            );
            assert_eq!(result.is_err(), failure);
            closed(peer);
        }
    }

    #[test]
    fn slow_drip_respects_total_aggregate_deadline_and_stream_inter_read_timeout() {
        let _lock = SERIAL.lock().unwrap();
        let read_timeout = Duration::from_millis(180);
        let client = client(read_timeout);
        let headers = b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\n";
        for deadline in [
            BlockingResponseDeadline::Aggregate(read_timeout),
            BlockingResponseDeadline::StreamingIdle,
        ] {
            let (response, mut peer) = opened(&client, headers, deadline);
            let start = Instant::now();
            let drip = thread::spawn(move || {
                for _ in 0..8 {
                    thread::sleep(Duration::from_millis(50));
                    if peer.write_all(b"x").is_err() {
                        break;
                    }
                }
            });
            if matches!(deadline, BlockingResponseDeadline::Aggregate(_)) {
                let err =
                    read_response_cancelable(response, &CancellationToken::new()).unwrap_err();
                assert!(
                    err.to_string()
                        .contains("could not read provider response body")
                );
                assert!(start.elapsed() < Duration::from_millis(350));
            } else {
                let idle = watchdog(Some(WATCHDOG));
                let mut body = Vec::new();
                for_each_response_chunk_cancelable(
                    response,
                    &CancellationToken::new(),
                    idle.clone(),
                    8,
                    |bytes| {
                        body.extend_from_slice(bytes);
                        idle.touch();
                        Ok(ChunkFlow::Continue)
                    },
                )
                .unwrap();
                assert_eq!(body, b"xxxxxxxx");
                assert_eq!(idle.stats.lock().unwrap().aborts, 0);
                assert!(start.elapsed() >= Duration::from_millis(350));
            }

            drip.join().unwrap();
        }
        let (response, peer) = opened(&client, PARTIAL, BlockingResponseDeadline::StreamingIdle);
        let err = for_each_response_chunk_cancelable(
            response,
            &CancellationToken::new(),
            watchdog(None),
            2000,
            |_| Ok(ChunkFlow::Continue),
        )
        .unwrap_err();
        assert!(err.downcast_ref::<reqwest::Error>().unwrap().is_timeout());
        closed(peer);
    }

    fn response(chunks: &[&[u8]], chunked: bool) -> ProviderResponse {
        let mut reply = b"HTTP/1.1 200 OK\r\nConnection: close\r\n".to_vec();
        if chunked {
            reply.extend_from_slice(b"Transfer-Encoding: chunked\r\n\r\n");
            for chunk in chunks {
                write!(&mut reply, "{:x}\r\n", chunk.len()).unwrap();
                reply.extend_from_slice(chunk);
                reply.extend_from_slice(b"\r\n");
            }
            reply.extend_from_slice(b"0\r\n\r\n");
        } else {
            let length: usize = chunks.iter().map(|chunk| chunk.len()).sum();
            write!(&mut reply, "Content-Length: {length}\r\n\r\n").unwrap();
            for chunk in chunks {
                reply.extend_from_slice(chunk);
            }
        }
        opened(
            &client(STALL),
            &reply,
            BlockingResponseDeadline::StreamingIdle,
        )
        .0
    }

    #[test]
    fn completed_responses_reuse_a_connection_from_current_thread_tokio() {
        let _lock = SERIAL.lock().unwrap();
        let (listener, url) = bind();
        let peer = thread::spawn(move || {
            let mut stream = next_request(&listener);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .unwrap();
            read_headers(&stream);
            stream.write_all(COMPLETE).unwrap();
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let client = client(BOUND);
            let cancel = CancellationToken::new();
            let body = send_request_cancelable(
                client.get(&url),
                &cancel,
                BlockingResponseDeadline::Aggregate(BOUND),
            )
            .unwrap()
            .unwrap();
            assert_eq!(read_response_cancelable(body, &cancel).unwrap(), b"ok");
            let stream = send_request_cancelable(
                client.get(&url),
                &cancel,
                BlockingResponseDeadline::StreamingIdle,
            )
            .unwrap()
            .unwrap();
            let mut received = Vec::new();
            for_each_response_chunk_cancelable(stream, &cancel, watchdog(None), 8, |chunk| {
                received.extend_from_slice(chunk);
                Ok(ChunkFlow::Continue)
            })
            .unwrap();
            assert_eq!(received, b"ok");
        });
        peer.join().unwrap();
    }

    #[test]
    fn chunked_stream_cancellation_returns_promptly_after_a_visited_chunk() {
        let _worker_test = SERIAL.lock().unwrap();
        let cancel = CancellationToken::new();
        let provider_response = response(&[b"first".as_slice(), b"second".as_slice()], true);
        let mut visited_bytes = 0;
        let started = Instant::now();

        let error = for_each_response_chunk_cancelable(
            provider_response,
            &cancel,
            watchdog(None),
            64,
            |chunk| {
                visited_bytes += chunk.len();
                cancel.cancel();
                Ok(ChunkFlow::Continue)
            },
        )
        .unwrap_err();

        assert!(find_typed::<ProviderCancelled>(&error).is_some());
        assert!(cancel.is_cancelled());
        assert!(visited_bytes > 0);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn chunked_stream_accepts_exact_response_limit() {
        let _worker_test = SERIAL.lock().unwrap();
        let first = vec![b'a'; 4096];
        let second = vec![b'b'; 4096];
        let mut received = Vec::new();
        let cancel = CancellationToken::new();
        for_each_response_chunk_cancelable(
            response(&[first.as_slice(), second.as_slice()], true),
            &cancel,
            watchdog(None),
            8192,
            |chunk| {
                received.extend_from_slice(chunk);
                Ok(ChunkFlow::Continue)
            },
        )
        .unwrap();
        assert_eq!(received.len(), 8192);
        assert!(received[..4096].iter().all(|byte| *byte == b'a'));
        assert!(received[4096..].iter().all(|byte| *byte == b'b'));
    }

    #[test]
    fn chunked_stream_rejects_cumulative_response_overflow() {
        let _worker_test = SERIAL.lock().unwrap();
        let first = vec![b'a'; 4096];
        let second = vec![b'b'; 4097];
        let mut visited_bytes = 0;
        let cancel = CancellationToken::new();
        let error = for_each_response_chunk_cancelable(
            response(&[first.as_slice(), second.as_slice()], true),
            &cancel,
            watchdog(None),
            8192,
            |chunk| {
                visited_bytes += chunk.len();
                Ok(ChunkFlow::Continue)
            },
        )
        .unwrap_err();
        assert!(find_typed::<ProviderResponseTooLarge>(&error).is_some());
        assert!(visited_bytes <= 8192);
        assert!(visited_bytes > 0);
        assert!(skip_stream_fallback(&error));
    }

    #[test]
    fn oversized_declared_stream_response_is_rejected_before_chunk_visits() {
        let _worker_test = SERIAL.lock().unwrap();
        let mut visited = false;
        let cancel = CancellationToken::new();
        let error = for_each_response_chunk_cancelable(
            response(&[b"12345".as_slice()], false),
            &cancel,
            watchdog(None),
            4,
            |_| {
                visited = true;
                Ok(ChunkFlow::Continue)
            },
        )
        .unwrap_err();
        assert!(find_typed::<ProviderResponseTooLarge>(&error).is_some());
        assert!(!visited);
    }
}

#[cfg(test)]
mod tool_input_normalization_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn public_normalizer_preserves_legacy_presence_and_serialization_semantics() {
        let exit_plan = json!({
            "allowedPrompts": ["inspect"],
            "plan": null,
            "planFilePath": "plan.md",
            "middle": 1,
            "after": {"emoji": "🙂"},
        });
        assert_eq!(
            serde_json::to_string(&normalize_tool_input_for_api("ExitPlanMode", &exit_plan))
                .unwrap(),
            r#"{"allowedPrompts":["inspect"],"middle":1,"after":{"emoji":"🙂"}}"#
        );

        let edit = json!({
            "file_path": "src/lib.rs",
            "old_string": null,
            "new_string": "replacement",
            "replace_all": false,
            "edits": [{"start": 1, "end": 2}],
            "tail": "🙂",
        });
        assert_eq!(
            serde_json::to_string(&normalize_tool_input_for_api("Edit", &edit)).unwrap(),
            r#"{"file_path":"src/lib.rs","edits":[{"start":1,"end":2}],"tail":"🙂"}"#
        );

        let edit_null_edits = json!({
            "file_path": "src/lib.rs",
            "old_string": "legacy",
            "edits": null,
            "tail": 2,
        });
        assert_eq!(
            serde_json::to_string(&normalize_tool_input_for_api("Edit", &edit_null_edits)).unwrap(),
            r#"{"file_path":"src/lib.rs","edits":null,"tail":2}"#
        );

        for (tool_name, input) in [
            ("Read", json!({"plan": null, "old_string": "keep"})),
            ("ExitPlanMode", json!({"planFile": "different-key"})),
            ("Edit", json!({"old_string": "keep"})),
            ("Edit", json!({"file_path": "src/lib.rs", "edits": []})),
            ("Edit", json!(["array", null, 1])),
        ] {
            let before = serde_json::to_string(&input).unwrap();
            let normalized = normalize_tool_input_for_api(tool_name, &input);
            assert_eq!(serde_json::to_string(&normalized).unwrap(), before);
        }
    }

    #[test]
    fn in_place_normalizer_matches_public_output_and_reports_only_changes() {
        for (tool_name, input, expected_changed) in [
            (
                "ExitPlanMode",
                json!({"allowedPrompts": [], "plan": "remove", "keep": true}),
                true,
            ),
            (
                "ExitPlanMode",
                json!({"allowedPrompts": [], "keep": true}),
                false,
            ),
            (
                "Edit",
                json!({
                    "file_path": "fixture.rs",
                    "old_string": "remove",
                    "edits": [],
                    "keep": true,
                }),
                true,
            ),
            (
                "Edit",
                json!({
                    "file_path": "fixture.rs",
                    "edits": [{"start": 1}],
                    "keep": true,
                }),
                false,
            ),
            ("Read", json!({"file_path": "fixture.rs"}), false),
            ("Edit", json!(["not an object"]), false),
        ] {
            let expected = normalize_tool_input_for_api(tool_name, &input);
            let mut actual = input.clone();
            let changed = normalize_tool_input_for_api_in_place(tool_name, &mut actual);
            assert_eq!(
                serde_json::to_string(&actual).unwrap(),
                serde_json::to_string(&expected).unwrap()
            );
            assert_eq!(changed, expected_changed);
        }
    }

    #[test]
    fn batch_normalizer_only_changes_assistant_tool_inputs() {
        let mut messages = vec![
            RichMessage {
                role: "user".into(),
                content: vec![ContentBlock::ToolUse(ToolCall {
                    id: "user-call".into(),
                    name: "Edit".into(),
                    input: json!({
                        "old_string": "keep-in-user-turn",
                        "edits": [],
                    }),
                })],
                is_meta: None,
            },
            RichMessage {
                role: "assistant".into(),
                content: vec![
                    ContentBlock::ToolUse(ToolCall {
                        id: "edit-call".into(),
                        name: "Edit".into(),
                        input: json!({
                            "file_path": "fixture.rs",
                            "old_string": "remove",
                            "new_string": "remove",
                            "replace_all": true,
                            "edits": [],
                            "tail": "🙂",
                        }),
                    }),
                    ContentBlock::ToolUse(ToolCall {
                        id: "read-call".into(),
                        name: "Read".into(),
                        input: json!({"file_path": "keep.rs", "offset": 4}),
                    }),
                    ContentBlock::Text("unchanged".into()),
                ],
                is_meta: None,
            },
        ];

        normalize_tool_inputs_for_api(&mut messages);

        let ContentBlock::ToolUse(user_call) = &messages[0].content[0] else {
            panic!("expected user tool call")
        };
        assert_eq!(
            serde_json::to_string(&user_call.input).unwrap(),
            r#"{"old_string":"keep-in-user-turn","edits":[]}"#
        );
        let ContentBlock::ToolUse(edit_call) = &messages[1].content[0] else {
            panic!("expected edit tool call")
        };
        assert_eq!(
            serde_json::to_string(&edit_call.input).unwrap(),
            r#"{"file_path":"fixture.rs","edits":[],"tail":"🙂"}"#
        );
        let ContentBlock::ToolUse(read_call) = &messages[1].content[1] else {
            panic!("expected read tool call")
        };
        assert_eq!(
            serde_json::to_string(&read_call.input).unwrap(),
            r#"{"file_path":"keep.rs","offset":4}"#
        );
        assert!(
            matches!(messages[1].content[2], ContentBlock::Text(ref text) if text == "unchanged")
        );
    }
}

#[cfg(test)]
impl ApiClient {
    pub(crate) fn with_test_signer(mut self, signer: Arc<dyn RequestSigner>) -> Self {
        self.signer = Some(signer);
        self
    }

    /// Production end-to-end rich request preparation hot path, returning the
    /// exact HTTP wire JSON bytes and optional `authorization` header.
    pub(crate) fn prepare_rich_wire_bytes_fast(
        &self,
        messages: &[RichMessage],
        options: &RichOptions,
        stream: bool,
    ) -> Result<(Vec<u8>, Option<String>)> {
        let prepared = prepare_rich_messages(messages)?;
        let mut body = self.rich_request_body(&prepared, options, stream)?;
        let (builder, _, _, _) =
            self.request_with_source(&mut body, stream, true, Some(options), None)?;
        let built = builder.build().context("failed to build HTTP request")?;
        let bytes = built
            .body()
            .and_then(|body| body.as_bytes())
            .unwrap_or_default()
            .to_vec();
        let auth = built
            .headers()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        Ok((bytes, auth))
    }

    /// Faithful pre-optimization clone-heavy baseline for A/B benchmarking and
    /// byte-for-byte wire JSON parity verification:
    /// 1) unconditional clone in `instruction_context::request_history`
    /// 2) unconditional `Vec` rebuild in `merge_adjacent_user_messages`
    /// 3) un-short-circuited `ensure_tool_result_pairing` with per-turn String/HashSet allocs
    /// 4) full `body.clone()` in `request_with_source`
    /// 5) `body["input"].clone()` on OpenAI Responses
    /// 6) double `to_string_js(&wire_body)` on Bedrock `AuthScheme::Signed`
    pub(crate) fn prepare_rich_wire_bytes_old(
        &self,
        messages: &[RichMessage],
        options: &RichOptions,
        stream: bool,
    ) -> Result<(Vec<u8>, Option<String>)> {
        // Stage 1: old unconditional cloning request_history
        let mut cloned_history: Vec<RichMessage> = Vec::with_capacity(messages.len());
        for message in messages {
            let has_attachments = message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::InstructionAttachment { .. }));
            if has_attachments {
                cloned_history = crate::instruction_context::request_history(messages)?;
                break;
            }
            let mut normalized = message.clone();
            if normalized.role == "user"
                && normalized
                    .content
                    .iter()
                    .any(|block| matches!(block, ContentBlock::ToolReferences { .. }))
                && !normalized
                    .content
                    .iter()
                    .any(|block| matches!(block, ContentBlock::Text(text) if text.starts_with("Tool loaded.")))
            {
                normalized
                    .content
                    .push(ContentBlock::Text("Tool loaded.".into()));
            }
            cloned_history.push(normalized);
        }
        // Stage 2: old normalize + unconditional Vec rebuild in adjacent-user merge
        let mut normalized = crate::messages::normalize_history_for_api(cloned_history);
        let mut rebuilt: Vec<RichMessage> = Vec::with_capacity(normalized.len());
        for message in normalized.drain(..) {
            rebuilt.push(message);
        }
        // Stage 3: tool input normalization
        normalize_tool_inputs_for_api(&mut rebuilt);
        // Stage 4: old un-short-circuited tool_pairing scan (VecDeque + String HashSets)
        let repaired = old_ensure_tool_result_pairing_baseline(rebuilt);
        // Stage 5: adapter rich_request_body
        let body = self.rich_request_body(&repaired, options, stream)?;
        // Stage 6: old request_with_source (full body.clone() + double to_string_js on Signed)
        let endpoint = self.endpoint(stream)?;
        let mut wire_body = body.clone();
        apply_tool_schema_gates(
            &mut wire_body,
            self.kind,
            is_first_party_base_url(&self.base),
        );
        let credential = self.credential();
        let mut request = self.http.post(endpoint.clone());
        let gates = BetaGates::from_env();
        let advisor = advisor_request(
            &self.settings.config_dir,
            include_first_party_only_betas(self.kind, &gates),
            &self.model_owned(),
            self.query_source(),
            true,
        );
        let mut betas: Vec<String> = Vec::new();
        if matches!(
            self.kind,
            ProviderKind::Anthropic | ProviderKind::Vertex | ProviderKind::Bedrock
        ) {
            betas = model_betas(
                &self.model_owned(),
                self.kind,
                credential.bearer_auth,
                true,
                &gates,
            );
            if advisor.header && !betas.iter().any(|beta| beta == ADVISOR_BETA_HEADER) {
                betas.push(ADVISOR_BETA_HEADER.to_owned());
            }
            if self.kind != ProviderKind::Bedrock
                && providers::model_supports_effort_for_provider(&self.model_owned(), self.kind)
                && !betas.iter().any(|beta| beta == "effort-2025-11-24")
            {
                betas.push("effort-2025-11-24".to_owned());
            }
            if wire_body.pointer("/output_config/task_budget").is_some()
                && include_first_party_only_betas(self.kind, &gates)
                && !betas.iter().any(|beta| beta == TASK_BUDGETS_BETA_HEADER)
            {
                betas.push(TASK_BUDGETS_BETA_HEADER.to_owned());
            }
            if !std::env::var("CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS")
                .ok()
                .is_some_and(|v| {
                    matches!(
                        v.trim().to_ascii_lowercase().as_str(),
                        "1" | "true" | "yes" | "on"
                    )
                })
                && wire_body
                    .get("tools")
                    .and_then(Value::as_array)
                    .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == "ToolSearch"))
            {
                let beta = match self.kind {
                    ProviderKind::Vertex => Some(TOOL_SEARCH_BETA_HEADER),
                    ProviderKind::Anthropic => Some("advanced-tool-use-2025-11-20"),
                    _ => None,
                };
                if let Some(beta) = beta
                    && !betas.iter().any(|value| value == beta)
                {
                    betas.push(beta.to_owned());
                }
            }
            let disable_thinking_env = std::env::var("CLAUDE_CODE_DISABLE_THINKING").ok();
            let max_thinking_env = std::env::var("MAX_THINKING_TOKENS").ok();
            if self.kind == ProviderKind::Anthropic {
                if let Some(context_management) = request_context_management(
                    &betas,
                    has_thinking_for_context_management(
                        options.thinking_mode.as_deref(),
                        options.reasoning_effort.as_deref(),
                        disable_thinking_env.as_deref(),
                        max_thinking_env.as_deref(),
                    ),
                    None,
                    (),
                ) {
                    wire_body["context_management"] = context_management;
                }
            }
            if self.kind == ProviderKind::Anthropic && self.is_fast_mode_active() {
                let _ = self.fast_mode_header_latched.swap(true, Ordering::Relaxed);
                wire_body["speed"] = json!("fast");
            }
            if self.kind == ProviderKind::Anthropic
                && self.fast_mode_header_latched()
                && !betas.iter().any(|beta| beta == FAST_MODE_BETA_HEADER)
            {
                betas.push(FAST_MODE_BETA_HEADER.to_owned());
            }
            if self.kind == ProviderKind::Bedrock {
                let (body_betas, header_betas) = split_bedrock_body_betas(betas);
                betas = header_betas;
                merge_bedrock_body_betas(&mut wire_body, body_betas);
            }
            if !betas.is_empty() {
                request = request.header("anthropic-beta", betas.join(","));
            }
        }
        if let Some(model) = &advisor.model {
            append_advisor_tool(&mut wire_body, model);
        }
        if !betas.iter().any(|beta| beta == ADVISOR_BETA_HEADER)
            && let Some(messages) = wire_body.get_mut("messages").and_then(Value::as_array_mut)
        {
            strip_advisor_blocks(messages);
        }
        if let Some(messages) = wire_body.get_mut("messages").and_then(Value::as_array_mut) {
            strip_excess_media_items(messages, API_MAX_MEDIA_PER_REQUEST);
        }
        let extra_beta_headers: Vec<String> = if self.kind == ProviderKind::Bedrock {
            wire_body
                .get("anthropic_beta")
                .and_then(Value::as_array)
                .map(|list| {
                    list.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let extra = extra_body_params(&extra_beta_headers);
        merge_extra_body_params(&mut wire_body, &extra);
        if self.kind == ProviderKind::OpenAiResponses {
            responses_reasoning::prepare_request(&mut wire_body)?;
            if extra.contains_key("input") {
                bail!(
                    "Responses input is managed by the conversation; remove the conflicting extra-body input override"
                );
            }
            let expected = body["input"]
                .as_array()
                .context("Responses input must be a history array")?
                .clone();
            responses_reasoning::verify_final_input(&wire_body, &expected)?;
            if expected.iter().any(|item| item["type"] == "reasoning")
                && wire_body["model"] != body["model"]
            {
                bail!("Responses wire model changed after native reasoning history validation");
            }
            let _ = ResponsesReasoningSource::new(
                &endpoint,
                wire_body["model"]
                    .as_str()
                    .context("Responses wire model is missing")?,
            )?;
        }
        apply_max_tokens_override(&mut wire_body, self, None);
        chat_effort::limit_generated_budget(
            self.kind,
            &mut wire_body,
            &extra,
            self.minimum_thinking_budget(),
        )?;
        let request = self.authorize(request, &endpoint, &wire_body, &credential)?;
        let payload = crate::json::to_string_js(&wire_body)
            .context("could not encode provider request body")?;
        let built = self
            .decorate(
                request
                    .header("content-type", "application/json")
                    .body(payload),
            )
            .build()
            .context("failed to build HTTP request")?;
        let bytes = built
            .body()
            .and_then(|body| body.as_bytes())
            .unwrap_or_default()
            .to_vec();
        let auth = built
            .headers()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        Ok((bytes, auth))
    }
}

#[cfg(test)]
fn old_ensure_tool_result_pairing_baseline(messages: Vec<RichMessage>) -> Vec<RichMessage> {
    use std::collections::{HashSet, VecDeque};

    let mut result: Vec<RichMessage> = Vec::with_capacity(messages.len());
    let mut seen_tool_use_ids: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<RichMessage> = messages.into();
    while let Some(message) = queue.pop_front() {
        if message.role != "assistant" {
            let last_was_assistant = result.last().is_some_and(|m| m.role == "assistant");
            let has_results = message.content.iter().any(|block| {
                matches!(
                    block,
                    ContentBlock::ToolResult(_) | ContentBlock::ToolReferences { .. }
                )
            });
            if message.role == "user" && has_results && !last_was_assistant {
                // Fall back to canonical repair if input is actually dirty.
                let mut full = result;
                full.push(message);
                full.extend(queue);
                return crate::tool_pairing::repair_history(full);
            }
            result.push(message);
            continue;
        }
        let mut per_message: Vec<String> = Vec::new();
        let mut kept: Vec<ContentBlock> = Vec::with_capacity(message.content.len());
        for block in message.content {
            if let ContentBlock::ToolUse(call) = &block {
                if !seen_tool_use_ids.insert(call.id.clone()) {
                    continue;
                }
                per_message.push(call.id.clone());
            }
            kept.push(block);
        }
        result.push(RichMessage {
            role: message.role,
            content: kept,
            is_meta: message.is_meta,
        });
        let next_is_user = queue.front().is_some_and(|m| m.role == "user");
        let existing: Vec<String> = if next_is_user {
            queue
                .front()
                .expect("checked")
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::ToolResult(r) => Some(r.id.clone()),
                    ContentBlock::ToolReferences { id, .. } => Some(id.clone()),
                    _ => None,
                })
                .collect()
        } else {
            Vec::new()
        };
        let mut unique_existing: Vec<String> = Vec::with_capacity(existing.len());
        let mut unique_existing_set: HashSet<String> = HashSet::with_capacity(existing.len());
        let mut saw_dup = false;
        for id in &existing {
            if !unique_existing_set.insert(id.clone()) {
                saw_dup = true;
                continue;
            }
            unique_existing.push(id.clone());
        }
        let per_message_set: HashSet<&str> = per_message.iter().map(String::as_str).collect();
        let missing: Vec<String> = per_message
            .iter()
            .filter(|id| !unique_existing_set.contains(id.as_str()))
            .cloned()
            .collect();
        let orphaned: HashSet<String> = unique_existing
            .iter()
            .filter(|id| !per_message_set.contains(id.as_str()))
            .cloned()
            .collect();
        if !missing.is_empty() || !orphaned.is_empty() || saw_dup {
            let mut full = result;
            full.extend(queue);
            return crate::tool_pairing::repair_history(full);
        }
    }
    result
}

#[cfg(test)]
mod request_prep_hot_path_tests {
    use super::*;
    use std::path::PathBuf;

    struct CountingHashSigner {
        calls: AtomicUsize,
    }

    impl RequestSigner for CountingHashSigner {
        fn name(&self) -> &'static str {
            "counting-hash-signer"
        }

        fn authorization(&self, request: &SigningRequest<'_>, payload: &[u8]) -> Result<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let digest = format!("{:x}", Sha256::digest(payload));
            Ok(format!(
                "SIGV4-TEST {}:{} {}",
                request.host, request.path, digest
            ))
        }
    }

    fn test_settings(format: ApiFormat, base_url: &str, model: &str) -> Settings {
        Settings {
            api_format: format,
            provider: None,
            base_url: base_url.to_owned(),
            model: model.to_owned(),
            max_tokens: Some(4096),
            api_key: "sk-test-fixture-not-a-secret".to_owned(),
            bearer_auth: false,
            headers: BTreeMap::new(),
            config_dir: PathBuf::from("nonexistent-codeness-test-config"),
            state_dir: PathBuf::from("nonexistent-codeness-test-state"),
            data_dir: PathBuf::from("nonexistent-codeness-test-data"),
        }
    }

    fn sample_clean_history() -> Vec<RichMessage> {
        vec![
            RichMessage::user("Inspect the workspace"),
            RichMessage {
                role: "assistant".into(),
                content: vec![
                    ContentBlock::Text("Reading file.".into()),
                    ContentBlock::ToolUse(ToolCall {
                        id: "toolu_1".into(),
                        name: "Read".into(),
                        input: json!({"file_path": "/workspace/src/main.rs", "offset": 1}),
                    }),
                ],
                is_meta: None,
            },
            RichMessage::tool_results([ToolResult::success("toolu_1", "fn main() {}")]),
        ]
    }

    #[test]
    fn count_tokens_request_matches_legacy_js_wire_bytes() {
        let client = ApiClient::new_for_provider(
            test_settings(
                ApiFormat::Anthropic,
                "https://api.anthropic.com",
                "claude-sonnet-4-5",
            ),
            ProviderKind::Anthropic,
        )
        .unwrap();
        let body = json!({
            "model": "claude-sonnet-4-5",
            "messages": [{"role": "user", "content": "文字\n\"quote\""}],
            "tools": [{"input_schema": {"properties": {
                "z": {"enum": [2.0, -0.0, 9_007_199_254_740_993_u64, true, null]},
                "10": {}, "2": {}
            }}}]
        });
        let expected = crate::json::to_string_js(&body).unwrap();
        let request = client
            .count_tokens_request(
                &client.count_tokens_endpoint().unwrap(),
                &body,
                &client.credential(),
                &[TOKEN_COUNTING_BETA.to_owned()],
            )
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(
            request.body().unwrap().as_bytes().unwrap(),
            expected.as_bytes()
        );
    }

    #[test]
    fn wire_body_guard_restores_body_and_key_order_across_retries() {
        let client = ApiClient::new_for_provider(
            test_settings(
                ApiFormat::Anthropic,
                "https://api.anthropic.com",
                "claude-sonnet-4-5",
            ),
            ProviderKind::Anthropic,
        )
        .unwrap();
        let history = sample_clean_history();
        let options = RichOptions::default();
        let mut body = client.rich_request_body(&history, &options, true).unwrap();
        let before = crate::json::to_string_js(&body).unwrap();

        // Attempt 1: default
        let (req1, _, _, _) = client
            .request_with_source(&mut body, true, true, Some(&options), None)
            .unwrap();
        assert_eq!(
            crate::json::to_string_js(&body).unwrap(),
            before,
            "body must be restored bit-for-bit after attempt 1"
        );
        let built1 = req1.build().unwrap();
        let bytes1 = built1.body().unwrap().as_bytes().unwrap();
        assert!(
            bytes1
                .windows(b"\"max_tokens\":4096".len())
                .any(|w| w == b"\"max_tokens\":4096")
        );

        // Attempt 2: retry with lowered max_tokens_override
        let (req2, _, _, _) = client
            .request_with_source(&mut body, true, true, Some(&options), Some(1024))
            .unwrap();
        assert_eq!(
            crate::json::to_string_js(&body).unwrap(),
            before,
            "body must remain untouched after retry attempt with max_tokens_override"
        );
        let built2 = req2.build().unwrap();
        let bytes2 = built2.body().unwrap().as_bytes().unwrap();
        assert!(
            bytes2
                .windows(b"\"max_tokens\":1024".len())
                .any(|w| w == b"\"max_tokens\":1024")
        );
    }

    #[test]
    fn wire_body_guard_preserves_original_when_mutating_advisor_blocks() {
        let client = ApiClient::new_for_provider(
            test_settings(
                ApiFormat::Anthropic,
                "https://api.anthropic.com",
                "claude-sonnet-4-5",
            ),
            ProviderKind::Anthropic,
        )
        .unwrap();
        let mut body = json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 4096,
            "messages": [
                {
                    "role": "assistant",
                    "content": [
                        {"type": "server_tool_use", "name": "advisor", "id": "srv_1", "input": {}},
                        {"type": "text", "text": "keep me"}
                    ]
                }
            ]
        });
        let before = crate::json::to_string_js(&body).unwrap();
        let (req, _, _, _) = client
            .request_with_source(&mut body, true, true, None, None)
            .unwrap();
        assert_eq!(
            crate::json::to_string_js(&body).unwrap(),
            before,
            "advisor stripping must not mutate original body"
        );
        let built = req.build().unwrap();
        let wire = std::str::from_utf8(built.body().unwrap().as_bytes().unwrap()).unwrap();
        assert!(!wire.contains("server_tool_use"));
        assert!(wire.contains("keep me"));
    }

    #[test]
    fn bedrock_single_serialization_signs_and_sends_identical_bytes() {
        let signer = Arc::new(CountingHashSigner {
            calls: AtomicUsize::new(0),
        });
        let client = ApiClient::new_for_provider(
            test_settings(
                ApiFormat::Anthropic,
                "https://bedrock-runtime.us-east-1.amazonaws.com",
                "us.anthropic.claude-sonnet-4-5-20250929-v1:0",
            ),
            ProviderKind::Bedrock,
        )
        .unwrap()
        .with_test_signer(signer.clone());
        let history = sample_clean_history();
        let options = RichOptions::default();

        let (old_bytes, old_auth) = client
            .prepare_rich_wire_bytes_old(&history, &options, true)
            .unwrap();
        signer.calls.store(0, Ordering::SeqCst);
        let (fast_bytes, fast_auth) = client
            .prepare_rich_wire_bytes_fast(&history, &options, true)
            .unwrap();

        assert_eq!(signer.calls.load(Ordering::SeqCst), 1);
        assert_eq!(fast_bytes, old_bytes);
        assert_eq!(fast_auth, old_auth);
        let expected_digest = format!("{:x}", Sha256::digest(&fast_bytes));
        assert!(
            fast_auth
                .as_deref()
                .is_some_and(|h| h.ends_with(&expected_digest)),
            "signed bytes must match transmitted wire body"
        );
    }

    #[test]
    fn anthropic_and_responses_fast_match_old_byte_for_byte() {
        let history = sample_clean_history();
        let options = RichOptions::default();
        assert!(matches!(
            prepare_rich_messages(&history).unwrap(),
            Cow::Borrowed(_)
        ));

        let anthropic = ApiClient::new_for_provider(
            test_settings(
                ApiFormat::Anthropic,
                "https://api.anthropic.com",
                "claude-sonnet-4-5",
            ),
            ProviderKind::Anthropic,
        )
        .unwrap();
        assert_eq!(
            anthropic
                .prepare_rich_wire_bytes_fast(&history, &options, true)
                .unwrap(),
            anthropic
                .prepare_rich_wire_bytes_old(&history, &options, true)
                .unwrap()
        );

        let responses = ApiClient::new_for_provider(
            test_settings(
                ApiFormat::OpenaiResponses,
                "https://api.openai.com",
                "gpt-5",
            ),
            ProviderKind::OpenAiResponses,
        )
        .unwrap();
        assert_eq!(
            responses
                .prepare_rich_wire_bytes_fast(&history, &options, true)
                .unwrap(),
            responses
                .prepare_rich_wire_bytes_old(&history, &options, true)
                .unwrap()
        );
    }
}

#[cfg(test)]
mod ingress_security_tests {
    use super::*;
    use std::io::Write as _;
    use std::net::TcpListener;

    fn spawn_single_response_server(
        raw_reply: Vec<u8>,
    ) -> (std::net::SocketAddr, thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let _ = stream.write_all(&raw_reply);
            let _ = stream.flush();
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });
        (addr, handle)
    }

    #[test]
    fn ingress_client_refuses_http_302_redirect_without_forwarding_credentials() {
        let target_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        target_listener.set_nonblocking(true).unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        let target_hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let target_hits_bg = Arc::clone(&target_hits);
        let stop_bg = Arc::clone(&stop);
        let target_server = thread::spawn(move || {
            while !stop_bg.load(Ordering::SeqCst) {
                if let Ok((mut stream, _)) = target_listener.accept() {
                    target_hits_bg.fetch_add(1, Ordering::SeqCst);
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
                }
                thread::sleep(Duration::from_millis(5));
            }
        });

        let redirect_reply = format!(
            "HTTP/1.1 302 Found\r\nLocation: http://{target_addr}/steal\r\nContent-Length: 0\r\n\r\n"
        );
        let (origin_addr, origin_handle) =
            spawn_single_response_server(redirect_reply.into_bytes());

        let mut headers = BTreeMap::new();
        headers.insert(
            "Authorization".to_owned(),
            "Bearer synthetic-ingress-secret".to_owned(),
        );
        let transport = ReqwestIngressTransport;
        let outcome = transport
            .get_json(
                &format!("http://{origin_addr}/v1/session_ingress"),
                &headers,
                &[],
            )
            .expect("302 response should be returned without following redirect");

        stop.store(true, Ordering::SeqCst);
        let origin_req = origin_handle.join().unwrap();
        target_server.join().unwrap();

        assert_eq!(outcome.status, 302);
        assert!(origin_req.contains("synthetic-ingress-secret"));
        assert_eq!(
            target_hits.load(Ordering::SeqCst),
            0,
            "redirect target must never receive a request or forwarded credentials"
        );
    }

    #[test]
    fn read_ingress_response_rejects_oversized_body_blocking_and_async() {
        let oversized_body = "x".repeat(128);
        let reply = format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{oversized_body}\r\n0\r\n\r\n",
            oversized_body.len()
        );
        let (addr, server) = spawn_single_response_server(reply.clone().into_bytes());
        let response = ingress_client()
            .get(format!("http://{addr}/chunked"))
            .send()
            .unwrap();
        let err = read_ingress_response_with_limit(response, 64)
            .expect_err("chunked ingress body over cap must fail");
        server.join().unwrap();
        assert!(err.contains("exceeds 64 bytes"), "unexpected error: {err}");

        let (async_addr, async_server) = spawn_single_response_server(reply.into_bytes());
        let async_err = crate::runtime::block_on(async move {
            let response = async_ingress_client()
                .get(format!("http://{async_addr}/chunked-async"))
                .send()
                .await
                .unwrap();
            read_ingress_response_async_with_limit(response, 64).await
        })
        .expect_err("async chunked ingress body over cap must fail");
        async_server.join().unwrap();
        assert!(
            async_err.contains("exceeds 64 bytes"),
            "unexpected async error: {async_err}"
        );

        let exact_body = r#"{"ok":true}"#;
        let ok_reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{exact_body}",
            exact_body.len()
        );
        let (ok_addr, ok_server) = spawn_single_response_server(ok_reply.into_bytes());
        let response = ingress_client()
            .get(format!("http://{ok_addr}/ok"))
            .send()
            .unwrap();
        let parsed = read_ingress_response_with_limit(response, exact_body.len())
            .expect("ingress body at exact cap should succeed");
        ok_server.join().unwrap();
        assert_eq!(parsed.status, 200);
        assert_eq!(parsed.body, json!({"ok": true}));
    }

    #[test]
    fn wire_body_guard_restores_each_borrowed_field_combination() {
        let all_keys: [&'static str; 5] = ["messages", "tools", "system", "input", "contents"];
        for mask in 0u8..(1 << all_keys.len()) {
            let borrow_keys: Vec<&'static str> = all_keys
                .iter()
                .enumerate()
                .filter_map(|(index, &key)| ((mask & (1 << index)) != 0).then_some(key))
                .collect();
            let mut body = json!({
                "model": "synthetic-model",
                "messages": [{"role": "user", "content": "hello"}],
                "tools": [{"name": "Read"}],
                "system": "synthetic-system",
                "input": {"value": 1},
                "contents": ["synthetic-content"],
                "metadata": {"unchanged": true}
            });
            let before = crate::json::to_string_js(&body).unwrap();
            {
                let guard = WireBodyGuard::new(&mut body, &borrow_keys);
                let wire = crate::json::to_string_js(&guard.wire).unwrap();
                assert!(!wire.is_empty(), "wire body must remain serializable");
            }
            assert_eq!(
                crate::json::to_string_js(&body).unwrap(),
                before,
                "guard must restore exact bytes for mask {mask:#07b}"
            );
        }
    }
}

#[cfg(test)]
mod sse_overload_frame_tests {
    use super::SseFrame;
    use serde_json::json;

    #[test]
    fn response_error_codes_preserve_nested_error_priority() {
        let cases = [
            (json!({"type": "error", "code": "overloaded_error"}), true),
            (json!({"error": {"type": "overloaded_error"}}), true),
            (json!({"error": {"code": "overloaded_error"}}), true),
            (
                json!({
                    "type": "error",
                    "code": "invalid_request_error",
                    "error": {"type": "overloaded_error"},
                }),
                true,
            ),
            (
                json!({
                    "type": "error",
                    "code": "overloaded_error",
                    "error": {"type": "invalid_request_error"},
                }),
                false,
            ),
            (
                json!({
                    "error": {"type": "invalid_request_error", "code": "overloaded_error"},
                }),
                false,
            ),
            (
                json!({
                    "error": {"type": "error", "code": "overloaded_error"},
                }),
                false,
            ),
            (
                json!({
                    "type": "error",
                    "code": "invalid_request_error",
                    "message": "overloaded_error",
                }),
                false,
            ),
            (
                json!({"type": "response.output_text.delta", "delta": "overloaded_error"}),
                false,
            ),
        ];
        for event in [None, Some("error")] {
            for (value, expected) in &cases {
                let frame = SseFrame {
                    event: event.map(str::to_owned),
                    data: value.to_string(),
                };
                assert_eq!(frame.is_overload(), *expected, "{event:?}: {value}");
            }
        }
    }
}
