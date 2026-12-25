use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};

use crate::{
    agents::{AGENT_TOOL_NAME, LEGACY_AGENT_TOOL_NAME},
    api::{ContentBlock, Message, ProviderTurn, RichEvent, RichMessage, TurnStatus},
    cli_args::{Options, OutputFormat},
    config::Settings,
    tools::{ToolCall, ToolDefinition},
};

/// Terminal error envelopes are machine-readable, so one oversized provider
/// body must not turn the frame into an unbounded write. The full error still
/// reaches the log path; the result envelope keeps a bounded, valid UTF-8 head
/// with an explicit marker.
const MAX_ERROR_ENTRY_BYTES: usize = 32 * 1024;
const ERROR_TRUNCATION_SUFFIX: &str = "\n[truncated]";

/// Validated, local-only JSON Schema. External references are deliberately disabled.
pub struct OutputSchema {
    schema: Value,
    validator: Option<jsonschema::Validator>,
    synthetic: Option<crate::tools::synthetic_output::SyntheticOutputTool>,
}

impl OutputSchema {
    pub fn parse(raw: &str) -> Result<Self> {
        let schema: Value = serde_json::from_str(raw).context("--json-schema is not valid JSON")?;
        if !schema.is_object() && !schema.is_boolean() {
            bail!("--json-schema must be an object or boolean JSON Schema");
        }
        // Never fetch remote references or read local files while compiling a schema.
        reject_external_refs(&schema)?;
        let synthetic = if schema.is_object() {
            Some(
                crate::tools::synthetic_output::create_synthetic_output_tool(&schema)
                    .map_err(|error| anyhow::anyhow!("invalid --json-schema: {error}"))?,
            )
        } else {
            // Retain the existing text-output boolean-schema contract. The
            // dynamic legacy tool itself requires an object, checked below.
            None
        };
        let validator = if synthetic.is_none() {
            Some(
                jsonschema::validator_for(&schema)
                    .map_err(|error| anyhow::anyhow!("invalid --json-schema: {error}"))?,
            )
        } else {
            None
        };
        Ok(Self {
            schema,
            validator,
            synthetic,
        })
    }

    pub fn tool_definition(&self) -> Result<ToolDefinition> {
        if !self.schema.is_object() {
            bail!("StructuredOutput tool requires an object JSON Schema");
        }
        self.synthetic
            .as_ref()
            .map(crate::tools::synthetic_output::SyntheticOutputTool::definition)
            .context("StructuredOutput tool requires an object JSON Schema")
    }

    pub fn validate_value(&self, instance: &Value) -> Result<()> {
        if let Some(tool) = &self.synthetic {
            tool.call(instance)
                .map_err(|error| anyhow::anyhow!("{}", error.message))?;
            return Ok(());
        }
        let errors: Vec<_> = self
            .validator
            .as_ref()
            .context("missing boolean-schema validator")?
            .iter_errors(instance)
            .take(5)
            .map(|error| {
                format!(
                    "{}: {error}",
                    if error.instance_path.as_str().is_empty() {
                        "/"
                    } else {
                        error.instance_path.as_str()
                    }
                )
            })
            .collect();
        if !errors.is_empty() {
            bail!("structured output schema mismatch: {}", errors.join("; "));
        }
        Ok(())
    }

    pub fn validate_tool_call(&self, call: &ToolCall) -> Result<Value> {
        if call.name != "StructuredOutput" {
            bail!("expected StructuredOutput tool call, got {}", call.name);
        }
        if call.id.is_empty() {
            bail!("StructuredOutput tool call requires an id");
        }
        self.validate_value(&call.input)?;
        Ok(call.input.clone())
    }

    pub fn validate(&self, answer: &str) -> Result<Value> {
        let instance: Value = serde_json::from_str(answer)
            .context("structured output is not valid JSON (schema mismatch)")?;
        self.validate_value(&instance)?;
        Ok(instance)
    }
}

/// Which legacy terminal failure a run ended with.
///
/// Legacy `SDKResultErrorSchema` (`src/entrypoints/sdk/coreSchemas.ts:1428`)
/// admits exactly four `result.subtype` values, and `src/cli/print.ts:935-956`
/// renders a different text-mode line for each one:
///
/// * `error_during_execution` → `Execution error`
/// * `error_max_turns` → `Error: Reached max turns (<maxTurns>)`
/// * `error_max_budget_usd` → `Error: Exceeded USD budget (<maxBudgetUsd>)`
/// * `error_max_structured_output_retries` →
///   `Error: Failed to provide valid structured output after maximum retries`
///
/// Rust previously reported every failure as `error_during_execution`, which
/// left a stream-json/json consumer unable to tell "the model ran out of turns"
/// from "the schema never validated". The subtype is now classified from the
/// root error, so a caller that only has an `anyhow::Error` (the tool loop uses
/// `?` and `bail!`) still gets the legacy discriminator.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureKind {
    Execution,
    MaxTurns,
    MaxBudgetUsd,
    MaxStructuredOutputRetries,
}

impl FailureKind {
    /// The exact `result.subtype` string legacy emits.
    pub fn as_legacy_str(self) -> &'static str {
        match self {
            Self::Execution => "error_during_execution",
            Self::MaxTurns => "error_max_turns",
            Self::MaxBudgetUsd => "error_max_budget_usd",
            Self::MaxStructuredOutputRetries => "error_max_structured_output_retries",
        }
    }

    /// The exact text `-p` (default output format) writes to **stdout** for this
    /// subtype, per `src/cli/print.ts:935-956`. `error` is the root failure
    /// message, which carries the numeric ceiling the legacy template
    /// interpolates (`Error: Reached max turns (3)`). None of these four
    /// branches ends with a newline — unlike the `success` branch, which
    /// appends one.
    pub fn text_line(self, error: &str) -> String {
        let interpolated = |prefix: &str| match parenthesised_value(error) {
            Some(value) => format!("{prefix} ({value})"),
            None => prefix.to_owned(),
        };
        match self {
            Self::Execution => "Execution error".to_owned(),
            Self::MaxTurns => interpolated("Error: Reached max turns"),
            Self::MaxBudgetUsd => interpolated("Error: Exceeded USD budget"),
            Self::MaxStructuredOutputRetries => {
                "Error: Failed to provide valid structured output after maximum retries".to_owned()
            }
        }
    }

    /// The exact string legacy puts in `result.errors[0]` for this subtype.
    ///
    /// This is a **second** string family, distinct from the text-mode
    /// sentences above. `QueryEngine.ts` builds the envelope
    /// (`Reached maximum number of turns (3)`, `Reached maximum budget
    /// ($0.05)`, `Failed to provide valid structured output after 5 attempts`)
    /// while `print.ts:935-956` builds the `-p` stdout line
    /// (`Error: Reached max turns (3)` and friends). A consumer reading
    /// `errors[]` must not see the stdout sentence, so the two mappings are
    /// deliberately separate functions.
    pub fn legacy_error_entry(self, error: &str) -> String {
        match self {
            // Legacy's own execution path forwards the real message verbatim
            // (`print.ts:2442` → `errorMessage(error)`), so there is nothing
            // to translate.
            Self::Execution => error.to_owned(),
            Self::MaxTurns => match parenthesised_value(error) {
                Some(turns) => format!("Reached maximum number of turns ({turns})"),
                None => "Reached maximum number of turns".to_owned(),
            },
            Self::MaxBudgetUsd => match parenthesised_value(error).map(strip_dollar) {
                Some(budget) => format!("Reached maximum budget (${budget})"),
                None => "Reached maximum budget".to_owned(),
            },
            // Legacy interpolates the retry ceiling, which only the caller
            // knows (`MAX_STRUCTURED_OUTPUT_RETRIES`). Recover it when the
            // message phrased it numerically; otherwise pass the message
            // through rather than inventing a number.
            Self::MaxStructuredOutputRetries => match digit_after(error, "after") {
                Some(attempts) => {
                    format!("Failed to provide valid structured output after {attempts} attempts")
                }
                None => error.to_owned(),
            },
        }
    }
}

/// One frame read from a `--input-format stream-json` stream.
///
/// `src/cli/print.ts:4019-4052` handles history and transport frames before a
/// frame can become a prompt: `assistant`/`system` replay into the conversation,
/// `control_response` echoes only in replay mode, and `keep_alive` /
/// `update_environment_variables` are silent. Anything else is either a prompt
/// (`user`/`message`) or a type this loop does not understand.
#[derive(Clone, Debug, PartialEq)]
pub enum StreamInput {
    Prompt(String),
    Assistant(Value),
    System,
    ControlResponse(Value),
    Ignore,
}

pub fn stream_input(value: &Value) -> Result<StreamInput> {
    match value.get("type").and_then(Value::as_str) {
        None | Some("user" | "message") => prompt_from_envelope(value).map(StreamInput::Prompt),
        Some("assistant") => Ok(StreamInput::Assistant(value.clone())),
        Some("system") => Ok(StreamInput::System),
        Some("control_response") => Ok(StreamInput::ControlResponse(value.clone())),
        Some("keep_alive" | "ping" | "update_environment_variables") => Ok(StreamInput::Ignore),
        Some(_) => bail!("unsupported stream-json input type"),
    }
}

fn prompt_from_envelope(value: &Value) -> Result<String> {
    // Legacy's print loop runs `toInternalMessages([message])` before it reads
    // the prompt (`src/cli/print.ts:4045`). For a user envelope the conversion
    // is the one place the SDK shape (`isSynthetic`, missing timestamps/uuid) is
    // normalized, so it is applied here rather than re-implemented inline.
    let converted;
    let envelope = if value.get("type").and_then(Value::as_str) == Some("user") {
        if value.get("message").is_none() {
            bail!("stream-json user envelope requires message");
        }
        let mut new_uuid = crate::remote_session::random_uuid_v4;
        converted = crate::messages::to_internal_messages(
            std::slice::from_ref(value),
            &crate::remote_session::now_iso(),
            &mut new_uuid,
        );
        converted
            .first()
            .and_then(|message| message.get("message"))
            .context("stream-json user envelope requires message")?
    } else {
        value
    };
    let content = envelope
        .get("prompt")
        .or_else(|| envelope.get("content"))
        .context("stream-json input requires prompt or content")?;
    if let Some(text) = content.as_str() {
        return Ok(text.to_owned());
    }
    if let Some(block) = content.as_object()
        && block.get("type").and_then(Value::as_str) == Some("text")
    {
        return block
            .get("text")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .context("stream-json text block requires text");
    }
    let blocks = content
        .as_array()
        .context("stream-json content must be text or an array of text blocks")?;
    let mut text = String::new();
    for block in blocks {
        if block.get("type").and_then(Value::as_str) != Some("text") {
            bail!("stream-json user content supports only text blocks");
        }
        text.push_str(
            block
                .get("text")
                .and_then(Value::as_str)
                .context("stream-json text block requires text")?,
        );
    }
    Ok(text)
}

/// `toInternalMessages([message])` followed by `mutableMessages.push` for an
/// `assistant` history frame (`src/cli/print.ts:4045-4048`).
///
/// The returned pair is the same turn in both tracks the port maintains: the
/// text track [`Message`] and the rich [`RichMessage`]. Only blocks the text
/// track can mirror are accepted (text/thinking/redacted thinking), because
/// `session::history_alignment` compares the two tracks before every rich
/// request and would otherwise discard the whole rich transcript.
pub fn replay_assistant_message(value: &Value) -> Option<(Message, RichMessage)> {
    let mut new_uuid = crate::remote_session::random_uuid_v4;
    let converted = crate::messages::to_internal_messages(
        std::slice::from_ref(value),
        &crate::remote_session::now_iso(),
        &mut new_uuid,
    );
    let message = converted.first()?;
    if message.get("type").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    let content = message.get("message")?.get("content")?;
    let blocks = replay_blocks(content)?;
    let text = blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    Some((
        Message {
            role: "assistant".into(),
            content: text,
        },
        RichMessage {
            role: "assistant".into(),
            content: blocks,
            is_meta: None,
        },
    ))
}

fn replay_blocks(content: &Value) -> Option<Vec<ContentBlock>> {
    let raw = match content {
        Value::String(text) => return Some(vec![ContentBlock::Text(text.clone())]),
        Value::Array(blocks) => blocks,
        _ => return None,
    };
    if raw.is_empty() {
        return None;
    }
    let mut blocks = Vec::with_capacity(raw.len());
    for block in raw {
        let converted = match block.get("type").and_then(Value::as_str) {
            Some("text") => ContentBlock::Text(
                block
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            ),
            Some("thinking") => ContentBlock::Thinking {
                thinking: block
                    .get("thinking")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                signature: block
                    .get("signature")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            },
            Some("redacted_thinking") => ContentBlock::RedactedThinking {
                data: block
                    .get("data")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            },
            _ => return None,
        };
        blocks.push(converted);
    }
    Some(blocks)
}

fn strip_dollar(value: &str) -> String {
    value.trim_start_matches('$').to_owned()
}

/// First `(...)` group in `text`, used to recover the number legacy interpolated
/// into its max-turns and max-budget sentences.
fn parenthesised_value(text: &str) -> Option<&str> {
    let start = text.find('(')?;
    let rest = &text[start + 1..];
    let end = rest.find(')')?;
    (!rest[..end].trim().is_empty()).then_some(rest[..end].trim())
}

/// First integer at or after the first occurrence of `anchor`.
fn digit_after(text: &str, anchor: &str) -> Option<String> {
    let from = text.find(anchor)? + anchor.len();
    let digits: String = text[from..]
        .chars()
        .skip_while(|character| !character.is_ascii_digit())
        .take_while(char::is_ascii_digit)
        .collect();
    (!digits.is_empty()).then_some(digits)
}

/// Classify one terminal failure into its legacy `result.subtype`.
///
/// The tool loop signals the three special ceilings by `bail!`ing with the
/// legacy message text, so classification is a deterministic substring test on
/// that text. Anything else is an execution error, which is also what legacy's
/// own `catch` in `runHeadless` reports (`print.ts:2429`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn classify_failure(error: &anyhow::Error) -> FailureKind {
    classify_text(&format!("{error:#}"))
}

/// Substring classification shared by [`classify_failure`] and the
/// string-taking writers, so a caller with only a rendered message gets the
/// same subtype as one holding the `anyhow::Error`.
///
/// Both message families are recognised — the `-p` sentences *and* legacy's
/// envelope strings — so re-classifying an already-classified error (which is
/// what happens when a wrapped root cause carries the ceiling text) is stable.
pub fn classify_text(text: &str) -> FailureKind {
    if text.contains("valid structured output after") {
        return FailureKind::MaxStructuredOutputRetries;
    }
    if text.contains("Reached max turns") || text.contains("Reached maximum number of turns") {
        return FailureKind::MaxTurns;
    }
    if text.contains("Exceeded USD budget") || text.contains("Reached maximum budget") {
        return FailureKind::MaxBudgetUsd;
    }
    FailureKind::Execution
}

/// Optional identifiers and frame extras carried by structured stream messages.
///
/// Rich messages are deliberately owned by the output boundary rather than by
/// the legacy `api::Message` type. This keeps tool/reasoning events in memory
/// until the caller has a real rich-session schema to persist them.
///
/// Fields beyond the three envelope identifiers exist because legacy's
/// `normalizeMessage` (`src/utils/queryHelpers.ts:102-222`) reads them from the
/// message it normalizes. The enqueue site is the only place that has them, so
/// the caller threads them here and each frame arm uses the ones it owns:
///
/// * [`Self::model`] — the resolved model on an assistant frame's API message
///   (`message.model`).
/// * [`Self::timestamp`] — a user frame's `timestamp` (`_.timestamp`). Minted at
///   serialize time when the caller has none, exactly as the message's creation
///   time would be.
/// * [`Self::tool_use_result`] — a user frame's structured tool output
///   (`_.toolUseResult`), e.g. Bash's `{stdout,stderr,…}` or Read's file body.
/// * [`Self::api_message`] — the complete provider API message for an assistant
///   frame. Built by the writer from a real [`ProviderTurn`]; `None` for a
///   synthetic/test frame, which falls back to legacy's minimal shape.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OutputMetadata {
    pub parent_tool_use_id: Option<String>,
    pub uuid: Option<String>,
    pub session_id: Option<String>,
    pub model: Option<String>,
    pub timestamp: Option<String>,
    pub tool_use_result: Option<Value>,
    pub api_message: Option<Value>,
}

/// One `tool_progress` frame. Mirrors the legacy `SDKToolProgressMessageSchema`:
/// emitted while a long-running tool call is still executing, so SDK consumers
/// can render live progress instead of waiting for the `tool_result`.
///
/// [`Self::mcp`] is the one field the legacy SDK schema does not have. Legacy
/// delivers the same object to its in-process `MCPTool` UI rather than over the
/// wire (`client.ts:3095-3110` → `MCPTool/UI.tsx:57`); the port has no such
/// in-process channel, so the payload rides the frame and is serialized only
/// when present.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolProgressFrame {
    pub tool_use_id: String,
    pub tool_name: String,
    pub parent_tool_use_id: Option<String>,
    pub elapsed_time_seconds: f64,
    pub task_id: Option<String>,
    /// Legacy `ProgressMessage.data` for an MCP call:
    /// `{type:'mcp_progress', status, serverName, toolName, progress, total?,
    /// progressMessage?}` ([`crate::mcp::McpProgressEvent::to_legacy_data`]).
    ///
    /// `None` for every non-MCP call and for an MCP call whose registry has not
    /// enabled the progress sink, which keeps the serialized envelope
    /// byte-identical to legacy's `tool_progress` shape.
    pub mcp: Option<Value>,
}

/// Whether legacy forwards this `tool_progress` frame to the SDK stream.
///
/// `normalizeMessage`'s shell-progress arm breaks unless the session is remote
/// (`isEnvTruthy(CLAUDE_CODE_REMOTE)`) or containerised
/// (`CLAUDE_CODE_CONTAINER_ID` is a non-empty string)
/// (`src/utils/queryHelpers.ts:161-168`). An MCP progress frame carries the
/// in-process channel's payload, which legacy never routes through this gate,
/// so it is always forwarded.
///
/// Takes the two values rather than reading the environment so the rule is
/// pure and testable.
pub fn tool_progress_is_forwardable(
    frame: &ToolProgressFrame,
    remote: Option<&str>,
    container: Option<&str>,
) -> bool {
    if frame.mcp.is_some() {
        return true;
    }
    let remote = remote.is_some_and(crate::config::is_env_truthy);
    let container = container.is_some_and(|value| !value.is_empty());
    remote || container
}

/// One entry of `result.permission_denials`
/// (`SDKPermissionDenialSchema`, `src/entrypoints/sdk/coreSchemas.ts:1399-1405`).
#[derive(Clone, Debug, PartialEq)]
pub struct PermissionDenial {
    /// Legacy `sdkCompatToolName(tool.name)` (`QueryEngine.ts:264`) — the name
    /// as advertised to the SDK, not necessarily the internal one.
    pub tool_name: String,
    pub tool_use_id: String,
    pub tool_input: Value,
}

impl PermissionDenial {
    pub fn to_legacy_json(&self) -> Value {
        json!({
            "tool_name": self.tool_name,
            "tool_use_id": self.tool_use_id,
            "tool_input": self.tool_input,
        })
    }
}

/// The run statistics legacy puts in **every** `result` envelope, success and
/// error alike (`SDKResultSuccessSchema`/`SDKResultErrorSchema`,
/// `src/entrypoints/sdk/coreSchemas.ts:1407-1451`).
///
/// Previously the Rust failure envelope carried only
/// `type`/`subtype`/`is_error`/`errors`, so a stream-json consumer that did
/// `result.total_cost_usd` or `result.num_turns` on a failed run saw
/// `undefined` while the same field on a successful run was present. This type
/// closes that gap **with real values only**:
///
/// * [`RunStats::default`] is deliberately *empty* (all `Option::None`, empty
///   vectors) so [`RunStats::merge_into`] can omit any field the caller has no
///   source for. A zero here would be indistinguishable from "this run spent
///   nothing", which is exactly the fabricated data the parity rules forbid;
///   legacy itself prints `0`/`EMPTY_USAGE` only in the two shutdown paths that
///   genuinely have no data (`src/cli/print.ts:2428-2446`, `:4841-4866`).
/// * The caller in `main.rs` owns the numbers: `duration_ms` from the
///   wall clock, `num_turns` from the tool loop's counter, and
///   `usage`/`modelUsage`/`total_cost_usd`/`duration_api_ms` from
///   [`crate::api::ProviderAccounting`], which the transport fills.
/// * Cost is the one field this module can derive itself — when the caller
///   leaves `total_cost_usd` unset, [`RunStats::merge_into`] falls back to
///   [`crate::api::usd_cost_for_model`] over the accumulated per-model usage, so
///   a reported cost is always consistent with the tokens it claims to price.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RunStats {
    /// Legacy `duration_ms: Date.now() - startTime`
    /// (`QueryEngine.ts:1086`) — whole query, wall clock.
    pub duration_ms: Option<u64>,
    /// Legacy `duration_api_ms: getTotalAPIDuration()`.
    pub duration_api_ms: Option<u64>,
    /// Legacy `num_turns` (`QueryEngine.ts:1089`; the max-turns variant takes
    /// `attachment.turnCount`, `:857`). Legacy counts a turn per user-visible
    /// message starting at 1 (`query.ts:276`, `:753-755`), which the caller
    /// translates.
    pub num_turns: Option<u64>,
    /// Legacy `stop_reason: lastStopReason` — the provider's last reported stop
    /// reason, `null` when no turn ever completed (`QueryEngine.ts:802-808`).
    pub stop_reason: Option<Option<String>>,
    /// Legacy `total_cost_usd: getTotalCost()`.
    pub total_cost_usd: Option<f64>,
    /// Legacy `usage: this.totalUsage` — cumulative, see
    /// [`crate::api::ProviderAccounting::cumulative_usage`].
    pub usage: Option<Value>,
    /// Legacy `modelUsage: getModelUsage()`.
    pub model_usage: Option<Map<String, Value>>,
    /// Private per-model limit consensus from provider accounting. This map is
    /// merged internally and is never written to the public result envelope.
    pub(crate) provider_model_limits: Option<BTreeMap<String, (Option<u64>, Option<u64>)>>,
    /// Legacy `permission_denials: this.permissionDenials`, pushed for every
    /// non-`allow` decision (`QueryEngine.ts:261-268`). `None` omits the field
    /// because the caller has no denial list to hand over; `Some(vec![])` is the
    /// affirmative "the run denied nothing" that legacy emits.
    pub permission_denials: Option<Vec<PermissionDenial>>,
    /// Per-prompt evidence from the verification tracker, independent of the
    /// provider's success or failure and the transport's permission denials.
    pub verification: Option<Value>,
    /// The transport's allowlisted parameter report for the actual request.
    /// This carries neither model reasoning content nor raw provider bodies.
    pub reasoning: Option<Value>,
    /// Legacy
    /// `fast_mode_state: getFastModeState(mainLoopModel, initialAppState.fastMode)`
    /// (`src/QueryEngine.ts:1147-1150`, repeated on the max-turns/budget/`ede`
    /// envelopes at `:994`, `:1037`, `:1096`), one of [`FAST_MODE_STATES`]
    /// (`src/utils/fastMode.ts:319-336`) and optional in the schema
    /// (`src/entrypoints/sdk/coreSchemas.ts:1447`, enum at `:1422`).
    /// `None` means the caller has no fast-mode state for this run and the key
    /// is omitted -- the same "no source, no claim" rule `permission_denials`
    /// follows, so an unset value never becomes a fabricated `"off"`.
    pub fast_mode_state: Option<String>,
    /// Legacy `session_id: getSessionId()`.
    pub session_id: Option<String>,
    /// Legacy `uuid: randomUUID()` on the result message itself.
    pub uuid: Option<String>,
}

impl RunStats {
    /// Fill the four fields legacy reads from process-global state at envelope
    /// time — `getTotalAPIDuration()`, `getTotalCost()`, `getModelUsage()` and
    /// `this.totalUsage` — from the transport's own accumulator
    /// ([`crate::api::ProviderAccounting`]).
    ///
    /// This is what lets the failure envelope carry real numbers without the
    /// caller threading them: the transport records usage on every request, and
    /// legacy reads the same shared STATE here
    /// (`src/QueryEngine.ts:854-862`, `src/bootstrap/state.ts:543-568`). Fields
    /// the caller already set keep their values, so a sub-agent run can report
    /// its own spend instead of the process total.
    ///
    /// Unlike the caller-owned fields, these four are filled **unconditionally**
    /// when they are unset, including with zeros: a run that made no provider
    /// request really did spend nothing, and legacy prints
    /// `usage: EMPTY_USAGE, modelUsage: {}` in exactly that case
    /// (`src/cli/print.ts:2438-2439`). That is a reported fact, not a filler.
    pub fn with_provider_accounting(mut self) -> Self {
        let accounting = crate::api::ProviderAccounting::current();
        if self.duration_api_ms.is_none() {
            self.duration_api_ms = Some(accounting.duration_ms);
        }
        if self.model_usage.is_none() {
            let mut object = Map::new();
            for (model, usage) in &accounting.models {
                object.insert(model.clone(), usage.to_legacy_json());
            }
            self.model_usage = Some(object);
        }
        if self.provider_model_limits.is_none() {
            self.provider_model_limits = Some(accounting.model_limits);
        }
        if self.usage.is_none() {
            self.usage = Some(accounting.cumulative_usage);
        }
        if self.total_cost_usd.is_none() {
            self.total_cost_usd = Some(accounting.total_cost_usd);
        }
        self
    }

    /// Insert the fields legacy always carries, skipping the ones with no value.
    ///
    /// `is_error`/`subtype`/`errors` are the writer's business and untouched
    /// here. `fast_mode_state` was the one legacy field this type could not
    /// report; see [`RunStats::fast_mode_state`].
    fn merge_into(&self, result: &mut Value) {
        let Some(object) = result.as_object_mut() else {
            return;
        };
        let insert = |object: &mut Map<String, Value>, key: &str, value: Value| {
            object.insert(key.to_owned(), value);
        };
        if let Some(value) = self.duration_ms {
            insert(object, "duration_ms", json!(value));
        }
        if let Some(value) = self.duration_api_ms {
            insert(object, "duration_api_ms", json!(value));
        }
        if let Some(value) = self.num_turns {
            insert(object, "num_turns", json!(value));
        }
        // `Option<Option<String>>`: the outer Option is "do we know", the inner
        // is legacy's literal `stop_reason: null` when no turn ever completed.
        // Serialising the inner directly produces both cases.
        if let Some(value) = &self.stop_reason {
            insert(object, "stop_reason", json!(value));
        }
        if let Some(value) = self.total_cost_usd {
            insert(object, "total_cost_usd", json!(value));
        }
        if let Some(value) = &self.usage {
            insert(object, "usage", value.clone());
        }
        if let Some(value) = &self.model_usage {
            // Only use limits observed for a single deployment, or when every
            // observed deployment agreed. A same-named model across gateways
            // must not inherit whichever gateway happened to register last.
            let mut models = Map::new();
            for (model, usage) in value {
                let limits = self
                    .provider_model_limits
                    .as_ref()
                    .and_then(|limits| limits.get(model));
                models.insert(model.clone(), with_model_limits(model, usage, limits));
            }
            insert(object, "modelUsage", Value::Object(models));
        }
        if let Some(denials) = &self.permission_denials {
            insert(
                object,
                "permission_denials",
                Value::Array(
                    denials
                        .iter()
                        .map(PermissionDenial::to_legacy_json)
                        .collect(),
                ),
            );
        }
        if let Some(report) = self.verification.as_ref().filter(|v| v.is_object()) {
            insert(object, "verification", report.clone());
        }
        if let Some(report) = self.reasoning.as_ref().and_then(reasoning_parameters) {
            insert(object, "reasoning", report);
        }
        if let Some(value) = &self.session_id {
            insert(object, "session_id", json!(value));
        }
        // Legacy order: `fast_mode_state` sits immediately before `uuid`
        // (`QueryEngine.ts:1147-1151`).
        if let Some(value) = &self.fast_mode_state {
            insert(object, "fast_mode_state", json!(value));
        }
        if let Some(value) = &self.uuid {
            insert(object, "uuid", json!(value));
        }
    }

    /// True when no field carries a value, i.e. the writer would emit exactly
    /// the pre-parity envelope. Tests use it to assert the default really is
    /// "omit" rather than "zero".
    pub fn is_empty(&self) -> bool {
        self.duration_ms.is_none()
            && self.duration_api_ms.is_none()
            && self.num_turns.is_none()
            && self.stop_reason.is_none()
            && self.total_cost_usd.is_none()
            && self.usage.is_none()
            && self.model_usage.is_none()
            && self.permission_denials.is_none()
            && self.verification.is_none()
            && self.reasoning.is_none()
            && self.session_id.is_none()
            && self.fast_mode_state.is_none()
            && self.uuid.is_none()
    }
}

/// Keep each terminal diagnostic on one line, even if a deployment name
/// contains formatting characters. The JSON reports come from the tracker
/// and transport's bounded, public fields.
fn diagnostic_line(text: &str) -> String {
    crate::error_log::redact_for_log(text).replace(['\n', '\r', '\t', '\u{2028}', '\u{2029}'], " ")
}

/// Only publish the request parameter allowlist, even if a caller provides
/// other provider metadata. An omitted effort on the wire is an explicit null.
fn reasoning_parameters(report: &Value) -> Option<Value> {
    let mut parameters = Map::new();
    for key in [
        "protocol",
        "model",
        "source",
        "requested_effort",
        "sent_effort",
        "retry_reason",
    ] {
        let value = match report.get(key) {
            Some(Value::String(text)) => Value::String(diagnostic_line(text)),
            Some(Value::Null) => Value::Null,
            _ => continue,
        };
        parameters.insert(key.into(), value);
    }
    for key in ["max_output_tokens", "thinking_budget_tokens"] {
        if let Some(value) = report.get(key)
            && (value.is_null() || value.is_u64())
        {
            parameters.insert(key.into(), value.clone());
        }
    }
    parameters
        .contains_key("sent_effort")
        .then_some(Value::Object(parameters))
}

pub(crate) fn reasoning_summary(report: &Value) -> Option<String> {
    let report = reasoning_parameters(report)?;
    let protocol = report["protocol"].as_str()?;
    let model = report["model"].as_str()?;
    let source = report["source"].as_str()?;
    let sent = report["sent_effort"].as_str().unwrap_or("server default");
    let mut parts = vec![format!("Reasoning: {protocol} {model} · source: {source}")];
    if let Some(requested) = report["requested_effort"].as_str() {
        parts.push(format!("requested: {requested}"));
    }
    parts.push(format!("sent: {sent}"));
    if let Some(limit) = report["max_output_tokens"].as_u64() {
        parts.push(format!("max output: {limit}"));
    }
    if let Some(budget) = report.get("thinking_budget_tokens") {
        parts.push(match budget.as_u64() {
            Some(tokens) => format!("thinking budget: {tokens}"),
            None => "thinking budget: not sent".into(),
        });
    }
    if let Some(reason) = report["retry_reason"].as_str() {
        parts.push(format!("retry: {reason}"));
    }
    Some(parts.join(" · "))
}

/// Show a short list in the terminal. The result envelope has the full scope.
fn scope_summary(items: &Value, label: impl Fn(&Value) -> Option<String>) -> String {
    const LIMIT: usize = 3;
    let Some(items) = items.as_array() else {
        return String::new();
    };
    let mut names: Vec<_> = items.iter().take(LIMIT).filter_map(label).collect();
    if items.len() > LIMIT {
        names.push(format!("+{} more", items.len() - LIMIT));
    }
    names.join(", ")
}

/// Render the same per-prompt status in interactive feedback and print mode.
pub(crate) fn verification_summary(report: &Value) -> Option<String> {
    fn revision(item: &Value) -> Option<String> {
        Some(format!(
            "{}@{}",
            item["path"].as_str()?,
            item["version"].as_u64()?
        ))
    }

    let status = report["status"].as_str()?;
    let reason = report["reason"].as_str()?;
    let mut parts = vec![format!("Verification: {status} ({reason})")];
    let denied = scope_summary(&report["denied_paths"], |path| {
        path.as_str().map(str::to_owned)
    });
    if !denied.is_empty() {
        parts.push(format!("denied: {denied}"));
    }
    let changes = scope_summary(&report["changes"], |change| {
        Some(format!(
            "{} {}",
            revision(change)?,
            change["status"].as_str()?
        ))
    });
    if !changes.is_empty() {
        parts.push(changes);
    }
    if let Some(check) = report["checks"].as_array().and_then(|checks| checks.last())
        && let Some(command) = check["command"].as_str()
        && let Some(outcome) = check["status"].as_str()
    {
        let scope = scope_summary(&check["scope"], revision);
        let mut detail = format!("{command} {outcome}");
        if !scope.is_empty() {
            detail.push_str(&format!(" [{scope}]"));
        }
        parts.push(detail);
    }
    Some(diagnostic_line(&parts.join(" · ")))
}

/// Provider-neutral messages that can be serialized to the legacy NDJSON
/// envelope. Provider-specific content blocks remain `serde_json::Value` so
/// this module does not encode Anthropic or OpenAI wire formats.
#[derive(Clone, Debug, PartialEq)]
pub enum StructuredMessage {
    Assistant {
        content: Vec<Value>,
        metadata: OutputMetadata,
    },
    User {
        content: Vec<Value>,
        metadata: OutputMetadata,
    },
    Partial {
        event: Value,
        metadata: OutputMetadata,
    },
    Hook {
        subtype: String,
        fields: Map<String, Value>,
        metadata: OutputMetadata,
    },
    /// Legacy `SystemInformationalMessage` (`src/utils/messages.ts:4340-4357`,
    /// produced by `createSystemMessage(content, level)`): `{type:'system',
    /// subtype:'informational', content, level}`. The `Switched to …` model
    /// fallback notice (`src/query.ts:945-948`, `'warning'` level) is the
    /// producer this lane wires. Unlike `Partial` it is NOT gated behind
    /// `--include-partial-messages` and unlike `Hook` it is NOT gated behind
    /// `--include-hook-events`: legacy yields it unconditionally (a
    /// `'warning'` is visible without verbose mode), and the print-mode
    /// verbose gate in [`Self::write_message`] handles presentation. The
    /// timestamp/uuid legacy mints in `createSystemMessage` here are minted
    /// by [`Self::message_value`] so serialized bytes match legacy's shape.
    SystemInformational {
        content: String,
        level: String,
        metadata: OutputMetadata,
    },
    ToolProgress {
        frame: ToolProgressFrame,
        metadata: OutputMetadata,
    },
    /// Legacy `rate_limit_event` (`src/cli/print.ts:1128-1138`): the SDK
    /// mapping of an internal limits snapshot, emitted for every status change.
    /// [`crate::messages::to_sdk_rate_limit_info`] owns the field filter and the
    /// falsy-input rule; this envelope only adds the message identity.
    RateLimitEvent {
        limits: Value,
        metadata: OutputMetadata,
    },
    /// A history frame echoed back unchanged on the replay path
    /// (`src/cli/print.ts:4031-4035`, `:4048-4050`). Legacy's `output.enqueue`
    /// sends the SDK's own object; rebuilding it here would drop keys the
    /// consumer sent.
    Replay { value: Value },
    /// Legacy `system/init` — the **first** message on the stream-json wire for
    /// every query turn (`src/QueryEngine.ts:540` yields
    /// `buildSystemInitMessage(...)` before anything else), carrying the session
    /// metadata an SDK client needs to render pickers and gate UI
    /// (`SDKSystemMessageSchema`, `src/entrypoints/sdk/coreSchemas.ts:1457-1494`).
    ///
    /// The payload is the already-assembled object because **this module cannot
    /// build it**: every field comes from the tool registry, the MCP client
    /// list, the command/skill/plugin registries, the auth source and the
    /// settings layer. [`build_system_init`] takes each one as a parameter and
    /// is the only supported way to produce this variant, so no field can be
    /// silently zero-filled on the way to the wire.
    Init(Map<String, Value>),
}

/// One `mcp_servers[]` entry of the init envelope. Legacy maps each client's
/// connection `type` onto the wire key `status`
/// (`src/utils/messages/systemInit.ts:63-66`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InitMcpServer<'a> {
    pub name: &'a str,
    pub status: &'a str,
}

/// One `plugins[]` entry. `source` is the `"name@marketplace"` identifier,
/// marked `@internal` in the legacy schema but still emitted
/// (`coreSchemas.ts:1478-1489`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InitPlugin<'a> {
    pub name: &'a str,
    pub path: &'a str,
    pub source: Option<&'a str>,
}

/// Every value the `system/init` envelope needs, supplied by the caller. The
/// fields are non-optional on purpose: an init message with a missing or empty
/// registry is a real state the caller must say so about, not something the
/// output layer may invent on its own.
///
/// Two legacy transforms are the caller's job because they need registries this
/// module cannot see, and both happen **before** the lists reach here:
/// * `slash_commands`/`skills` are filtered on `userInvocable !== false`
///   (`systemInit.ts:69-71`, `:77-79`);
/// * `agents` are the `agentType` strings, not agent objects (`:76`).
///
/// The `tools` → `Task` rename is *not* the caller's job: see
/// [`sdk_compat_tool_name`].
#[derive(Clone, Debug, PartialEq)]
pub struct SystemInitInputs<'a> {
    /// Internal tool names as advertised to the model; each one is mapped
    /// through [`sdk_compat_tool_name`] here, so callers pass what they hold.
    pub tools: &'a [String],
    pub mcp_servers: &'a [InitMcpServer<'a>],
    pub model: &'a str,
    pub permission_mode: crate::permissions::PermissionMode,
    /// Legacy `commands.filter(userInvocable !== false).map(name)`.
    pub slash_commands: &'a [String],
    /// Legacy `getAnthropicApiKeyWithSource().source`; validated against the
    /// runtime set at [`API_KEY_SOURCES`] (auth.ts:209-213), NOT the disjoint
    /// schema enum `coreSchemas.ts:57-59` — see that const for why.
    pub api_key_source: &'a str,
    /// Legacy `getSdkBetas()` — the betas the SDK layer registered for this
    /// process, not the per-request header list (`api::model_betas`).
    ///
    /// `None` is legacy's `undefined`: `filterAllowedSdkBetas` returns
    /// `undefined` (never `[]`) when no allowlisted beta survives
    /// (`src/utils/betas.ts:64-72,88`), and `JSON.stringify` omits the key.
    /// `Some` (including an empty slice, which the filter never produces)
    /// emits the array.
    pub betas: Option<&'a [String]>,
    pub cwd: &'a str,
    pub session_id: &'a str,
    pub agents: &'a [String],
    /// Legacy `skills.filter(userInvocable !== false).map(name)`.
    pub skills: &'a [String],
    pub plugins: &'a [InitPlugin<'a>],
    pub claude_code_version: &'a str,
    pub output_style: &'a str,
    /// Legacy `getFastModeState(model, fastMode)`, which always resolves to one
    /// of `off`/`cooldown`/`on` (`src/utils/fastMode.ts:319-336`). `None`
    /// omits the key: the schema makes it optional, so a caller with no fast
    /// mode state at all must not be forced to claim `"off"`.
    pub fast_mode_state: Option<&'a str>,
    /// The message's own `uuid` (`systemInit.ts:85` uses `randomUUID()`); the
    /// caller supplies it so this module stays free of a randomness source.
    pub uuid: &'a str,
}

/// Bookkeeping for the `--include-partial-messages` (`stream_event`) family.
///
/// Legacy forwards the provider's raw stream event verbatim for **every** kind
/// (`src/QueryEngine.ts:816-824`), so an SDK consumer sees `message_start`,
/// `content_block_start`, the `content_block_delta`s, `content_block_stop`,
/// `message_delta`, `message_stop` and can rebuild the assistant blocks and the
/// turn's usage itself. The port's provider layer normalizes those events into
/// [`RichEvent`] (see its documentation in `api.rs:791-821`), which keeps every
/// payload but not every boundary, and boundaries are exactly what an SDK
/// consumer needs. This struct remembers, for the turn in progress, which
/// boundary frames the writer has already emitted and what it still owes, so
/// [`OutputWriter::write_rich_event`] can produce them in legacy order.
///
/// Every field is per-turn; [`Self::reset`] runs on `RichEvent::Start` (one per
/// provider attempt, `api.rs:4499-4501`) and when a turn closes.
#[derive(Default)]
struct PartialStreamState {
    /// `Start` was seen: the turn's `message_start` frame is still owed.
    message_start_pending: bool,
    /// `message.id` the provider revealed while the frame was still owed
    /// (`RichEvent::MessageId`, `providers.rs:3517-3521`).
    message_id: Option<String>,
    /// `message_start.message.usage` folded in while the frame was still owed.
    message_start_usage: Option<Value>,
    /// `FirstToken` was seen: the turn's first content block is about to open,
    /// which is legacy's `content_block_start` position.
    first_block_pending: bool,
    /// Legacy `index` of the block a following delta extends.
    open_block: Option<usize>,
    /// The next `index` handed to a block the provider never numbered.
    next_block: usize,
    /// A `message_delta` carrying `stop_reason` was emitted: the turn owes the
    /// closing `message_stop` frame.
    stop_seen: bool,
    /// `tool_use` blocks opened by `index`, so `ToolUse` can close the right one
    /// (`providers.rs:3637-3650` emits it at `content_block_stop`).
    tool_blocks: Vec<(String, usize)>,
}

impl PartialStreamState {
    fn reset(&mut self) {
        *self = Self::default();
    }

    /// Legacy `index` for a block the provider did not number.
    fn take_index(&mut self) -> usize {
        let index = self.next_block;
        self.next_block += 1;
        index
    }

    /// The `message_start` frame, once, with whatever `message.id`/`message.usage`
    /// arrived while it was still owed. `None` when it is already out or the
    /// turn never started.
    fn message_start_frame(&mut self) -> Option<Value> {
        if !self.message_start_pending {
            return None;
        }
        self.message_start_pending = false;
        let mut message = Map::new();
        if let Some(id) = self.message_id.take() {
            message.insert("id".into(), json!(id));
        }
        message.insert("type".into(), json!("message"));
        message.insert("role".into(), json!("assistant"));
        message.insert("content".into(), json!([]));
        if let Some(usage) = self.message_start_usage.take() {
            message.insert("usage".into(), usage);
        }
        Some(json!({"type": "message_start", "message": Value::Object(message)}))
    }

    /// The boundary frames owed **before** the event's own frames, in legacy
    /// order.
    fn pre_frames(&mut self, event: &RichEvent) -> Vec<Value> {
        let mut frames = Vec::new();
        match event {
            // One per provider attempt (`api.rs:4499-4501`). The `message_start`
            // frame is deferred: `message.id` and the start usage arrive in the
            // events that follow and legacy carries both on `message_start`.
            RichEvent::Start => {
                self.reset();
                self.message_start_pending = true;
            }
            RichEvent::MessageId(id) => {
                self.message_id = Some(id.clone());
            }
            // The last moment `message_start` can still be enriched with what
            // the provider told us before any block opened. Legacy's first
            // frame of every attempt is `message_start`
            // (`src/services/api/claude.ts` yields it from the provider's own
            // `message_start`), and `FirstToken` is emitted immediately before
            // the first content event (`providers.rs:3356-3420`).
            RichEvent::FirstToken => {
                self.first_block_pending = true;
                if let Some(frame) = self.message_start_frame() {
                    frames.push(frame);
                }
            }
            // `message_start.message.usage` while the frame is still owed
            // (`providers.rs:3522-3525`); otherwise legacy's `message_delta`
            // usage (`claude.ts:3070-3079`, folded by `updateUsage`).
            RichEvent::Usage(usage) => {
                if self.message_start_pending {
                    self.message_start_usage = Some(usage.clone());
                } else {
                    frames.push(json!({
                        "type": "message_delta",
                        "delta": {"stop_reason": Value::Null, "stop_sequence": Value::Null},
                        "usage": usage,
                    }));
                }
            }
            // `message_delta` ends the turn: close the open block first, exactly
            // as the provider's `content_block_stop` precedes it on the wire.
            RichEvent::StopReason(reason) => {
                if let Some(frame) = self.message_start_frame() {
                    frames.push(frame);
                }
                if let Some(index) = self.open_block.take() {
                    frames.push(json!({"type": "content_block_stop", "index": index}));
                }
                self.stop_seen = true;
                frames.push(json!({
                    "type": "message_delta",
                    "delta": {"stop_reason": reason, "stop_sequence": Value::Null},
                }));
            }
            // A completed `tool_use` block: legacy's `content_block_stop` for
            // the index the block was opened with.
            RichEvent::ToolUse(call) => {
                if let Some(frame) = self.message_start_frame() {
                    frames.push(frame);
                }
                let index = match self.tool_blocks.iter().position(|(id, _)| id == &call.id) {
                    Some(position) => self.tool_blocks.remove(position).1,
                    None => self.take_index(),
                };
                frames.push(json!({"type": "content_block_stop", "index": index}));
            }
            // The turn's first content block opens here. Legacy opens every
            // block with `content_block_start`, but the normalized delta events
            // no longer carry a "block begins" boundary except for the turn's
            // first one (see the module note on `FirstToken`).
            RichEvent::Text(_) => {
                if let Some(frame) = self.message_start_frame() {
                    frames.push(frame);
                }
                if self.first_block_pending {
                    self.first_block_pending = false;
                    let index = self.take_index();
                    self.open_block = Some(index);
                    frames.push(json!({
                        "type": "content_block_start",
                        "index": index,
                        "content_block": {"type": "text", "text": ""},
                    }));
                }
            }
            RichEvent::Reasoning(_) | RichEvent::ReasoningSummary(_) => {
                if let Some(frame) = self.message_start_frame() {
                    frames.push(frame);
                }
                if self.first_block_pending {
                    self.first_block_pending = false;
                    let index = self.take_index();
                    self.open_block = Some(index);
                    frames.push(json!({
                        "type": "content_block_start",
                        "index": index,
                        "content_block": {"type": "thinking", "thinking": ""},
                    }));
                }
            }
            // The adapter's `content_block_start` for a `tool_use` block reaches
            // this writer as a delta carrying the block's identity and no
            // arguments (`providers.rs:3547-3550`); a real `input_json_delta`
            // repeats neither (`:3579-3585`). That is the only remaining tool
            // block boundary, so it is what opens one.
            RichEvent::ToolUseDelta {
                index,
                id,
                name,
                arguments,
            } => {
                if let Some(frame) = self.message_start_frame() {
                    frames.push(frame);
                }
                if self.first_block_pending || (id.is_some() && arguments.is_empty()) {
                    self.first_block_pending = false;
                    let mut block = json!({"type": "tool_use", "input": {}});
                    if let Some(id) = id {
                        block["id"] = json!(id);
                    }
                    if let Some(name) = name {
                        block["name"] = json!(name);
                    }
                    frames.push(json!({
                        "type": "content_block_start",
                        "index": index,
                        "content_block": block,
                    }));
                    self.open_block = None;
                    if let Some(id) = id {
                        self.tool_blocks.push((id.clone(), *index));
                    }
                }
            }
            // A non-streaming retry has no partial frames of its own. Discard
            // any pending boundaries from the abandoned stream.
            RichEvent::StreamingFallback => self.reset(),
            // Terminal envelopes: the `message_start` a content-free turn never
            // flushed is still owed before the message/failure line.
            RichEvent::Complete(_) | RichEvent::Error(_) => {
                if let Some(frame) = self.message_start_frame() {
                    frames.push(frame);
                }
            }
        }
        frames
    }
}

type TextRenderer = fn(&str, &mut dyn Write) -> io::Result<()>;

pub struct OutputWriter {
    format: OutputFormat,
    text_renderer: Option<TextRenderer>,
    schema: Option<String>,
    include_partial: bool,
    include_hooks: bool,
    /// Effective verbose flag (`options.verbose`, already folded with the
    /// config value by the caller via `Options::effective_verbose`). Legacy
    /// `src/cli/print.ts` consumes it in exactly two places: `json` + verbose
    /// accumulates every message and prints the whole array (`:851`,
    /// `:922-924`), while `stream-json` + verbose writes each message as it
    /// arrives (`:884-885`) and a non-verbose stream writes no per-message
    /// lines at all. Text output ignores the flag.
    ///
    /// Both consumes live on the **print** path (`--print`, `options.print`):
    /// the stream-input / SDK path writes per-message lines
    /// unconditionally, verbose or not (pinned by
    /// `tests/integration_main.rs` `stream_input_envelope` and
    /// `tests/main_chain_fixture.rs` `stream_input_keepalive_user_blocks_and_invalid_input`,
    /// both of which run `--input-format stream-json --output-format
    /// stream-json` with no `--print` and no `--verbose` and still expect
    /// every message line). The gate in [`Self::write_message`] therefore
    /// applies only when [`Self::print_mode`] is set.
    verbose: bool,
    /// Whether this run is the `--print` headless path. See [`Self::verbose`]
    /// for why the verbose gate is scoped to it.
    print_mode: bool,
    /// Run-level envelope statistics, see [`RunStats`]. Set once by the caller
    /// for the whole run; per-request values layer over it.
    stats: RunStats,
    /// Legacy `startTime` (`QueryEngine.ts:241`). Held as an `Instant` rather
    /// than a finished number because `duration_ms` is measured when the
    /// envelope is written, not when the writer is built.
    run_started: Option<std::time::Instant>,
    /// Where the `write_*_stdout` family sends bytes. `None` is the process
    /// stdout, which is what every pre-existing call site gets; the
    /// `--sdk-url` print loop (`main.rs::run_sdk_remote`) installs a sink that
    /// parses each NDJSON line and writes it through
    /// `structured_io::RemoteIo::write`.
    ///
    /// The mutex is locked per `write` call, never held across a turn: the
    /// print loop's sink re-enters `RemoteIo`, and a long-held guard would
    /// deadlock against the same thread's control-request reads.
    sink: Option<std::sync::Mutex<Box<dyn Write + Send>>>,
    /// Per-turn bookkeeping for the `--include-partial-messages` frame family.
    /// See [`PartialStreamState`]: the provider layer normalizes raw stream
    /// events into [`RichEvent`], so the frame *boundaries* legacy forwards
    /// verbatim (`message_start`/`content_block_start`/`content_block_stop`/
    /// `message_delta`/`message_stop`) are re-derived here.
    ///
    /// `RefCell` because every writer method takes `&self` (the print path
    /// shares one writer across the run) and this is per-stream state, not
    /// configuration. Nothing here is observed across threads: [`Self`] is
    /// already `!Sync` through its `Box<dyn Write>` sink.
    partial: std::sync::Mutex<PartialStreamState>,
    /// Per-turn bookkeeping for the assistant frame's API-message payload.
    ///
    /// The assistant frame is built after validation. Keep the stream's latest
    /// usage in case the completed turn omits it, independently of whether the
    /// caller also requested partial frames.
    turn_frame: std::sync::Mutex<TurnFrameState>,
}

/// Facts scoped to one attempt at producing the assistant frame.
#[derive(Default)]
struct TurnFrameState {
    /// Streamed assistant frames retain the legacy `null` stop reason.
    streamed: bool,
    latest_usage: Option<Value>,
}

impl TurnFrameState {
    /// Fold one forwarded provider event into this attempt's frame state.
    fn observe(&mut self, event: &RichEvent) {
        match event {
            RichEvent::Start => {
                self.streamed = true;
                self.latest_usage = None;
            }
            RichEvent::StreamingFallback => *self = Self::default(),
            // The decoder already folds message_delta into message_start.
            RichEvent::Usage(usage) if self.streamed && !usage.is_null() => {
                self.latest_usage = Some(usage.clone());
            }
            _ => {}
        }
    }

    /// The `(usage, stop_reason)` pair the assistant API message reports, and
    /// reset for the next turn.
    fn take(&mut self, turn: &ProviderTurn) -> (Option<Value>, Option<String>) {
        let attempt = std::mem::take(self);
        if attempt.streamed {
            let usage = turn.usage.as_ref().filter(|value| !value.is_null());
            (usage.cloned().or(attempt.latest_usage), None)
        } else {
            (turn.usage.clone(), turn.stop_reason.clone())
        }
    }
}

/// One borrowed writer over the process stdout or an installed
/// [`OutputWriter`] sink. See [`OutputWriter::output_handle`].
pub enum OutputHandle<'a> {
    Stdout(io::StdoutLock<'static>),
    Sink(&'a std::sync::Mutex<Box<dyn Write + Send>>),
}

impl Write for OutputHandle<'_> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        match self {
            OutputHandle::Stdout(lock) => lock.write(buffer),
            OutputHandle::Sink(mutex) => mutex
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .write(buffer),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            OutputHandle::Stdout(lock) => lock.flush(),
            OutputHandle::Sink(mutex) => mutex
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .flush(),
        }
    }
}

/// Owns one response's output state. The caller must commit the session before
/// `finish_success`; provider errors go to `finish_failure`, not `emit_event`.
/// Once an output write fails, further stdout writes are suppressed: a partially
/// written NDJSON line cannot safely be followed by another result envelope.
pub struct OutputTransaction<'a, W: Write> {
    writer: &'a OutputWriter,
    out: &'a mut W,
    terminal_attempted: bool,
    output_error: Option<String>,
    /// Messages accumulated for the `json` + verbose terminal array
    /// (`print.ts:851`, `:922-924`). Only fed in `json` mode; the
    /// stream-json path writes per message and never accumulates.
    messages: Vec<Value>,
    /// Statistics for **this** response. The caller updates it as the tool loop
    /// progresses (`num_turns` after each provider turn, `stop_reason` from the
    /// last completed turn, `permission_denials` on each denial), so the
    /// terminal envelope reports the run that just ended rather than a stale
    /// snapshot. Legacy keeps exactly these as per-query locals in `ask()`
    /// (`turnCount`, `lastStopReason`, `this.permissionDenials`).
    stats: RunStats,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl<'a, W: Write> OutputTransaction<'a, W> {
    pub fn new(writer: &'a OutputWriter, out: &'a mut W) -> Self {
        Self {
            writer,
            out,
            terminal_attempted: false,
            output_error: None,
            messages: Vec::new(),
            stats: RunStats::default(),
        }
    }

    /// Build a transaction whose terminal envelopes carry `stats`.
    pub fn with_stats(writer: &'a OutputWriter, out: &'a mut W, stats: RunStats) -> Self {
        Self {
            stats,
            ..Self::new(writer, out)
        }
    }

    /// Replace this response's statistics.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn set_stats(&mut self, stats: RunStats) {
        self.stats = stats;
    }

    /// Edit this response's statistics in place — how the tool loop records a
    /// turn count, a stop reason, or one more denial as it goes.
    pub fn stats_mut(&mut self) -> &mut RunStats {
        &mut self.stats
    }

    pub fn stats(&self) -> &RunStats {
        &self.stats
    }

    fn ensure_open(&self) -> Result<()> {
        if self.terminal_attempted {
            bail!("terminal output has already been attempted");
        }
        if let Some(error) = &self.output_error {
            bail!("stdout previously failed: {error}");
        }
        Ok(())
    }

    fn emit(&mut self, write: impl FnOnce(&OutputWriter, &mut W) -> Result<()>) -> Result<()> {
        self.ensure_open()?;
        let result = write(self.writer, self.out);
        if let Err(error) = &result {
            self.output_error = Some(format!("{error:#}"));
        }
        result
    }

    /// Forward only nonterminal provider events; `Complete` is emitted after
    /// validation by `emit_turn`, and provider errors by `finish_failure`.
    pub fn emit_event(&mut self, event: &RichEvent, metadata: OutputMetadata) -> Result<()> {
        if matches!(event, RichEvent::Error(_) | RichEvent::Complete(_)) {
            bail!("provider terminal events must be finalized by the caller");
        }
        self.emit(|writer, out| writer.write_rich_event(event, metadata, out))
    }

    pub fn emit_turn(&mut self, turn: &ProviderTurn, metadata: OutputMetadata) -> Result<()> {
        self.record_turn(turn);
        if self.writer.format == OutputFormat::Json {
            // `json` mode writes nothing per message: legacy accumulates
            // silently (`print.ts:851`) and prints the array at the end,
            // and only when verbose. Non-verbose json drops the message.
            self.ensure_open()?;
            if self.writer.verbose {
                let content = self.writer.turn_content(turn)?;
                let mut metadata = metadata;
                let model = metadata.model.clone();
                metadata.api_message = Some(self.writer.assistant_api_message(
                    turn,
                    &content,
                    model.as_deref(),
                ));
                let message = StructuredMessage::Assistant { content, metadata };
                // `isNotEmptyMessage`: a turn whose only text block is
                // `(no content)` or the interrupt marker never joins the
                // array — same gate as the streaming writer.
                if self.writer.message_is_not_empty(&message) {
                    self.messages.push(self.writer.message_value(&message)?);
                }
            }
            return Ok(());
        }
        self.emit(|writer, out| writer.write_turn_message(turn, metadata, out))
    }

    pub fn emit_message(&mut self, message: &StructuredMessage) -> Result<()> {
        if self.writer.format == OutputFormat::Text
            && let StructuredMessage::SystemInformational { content, .. } = message
        {
            self.ensure_open()?;
            if self.writer.print_mode {
                let _ = writeln!(io::stderr().lock(), "{content}");
            }
            return Ok(());
        }
        if self.writer.format == OutputFormat::Json {
            // Same accumulation-only arm as `emit_turn`, with legacy's
            // array filter (`print.ts:892-909`): `Partial` is the
            // `stream_event` family legacy excludes, so it never joins the
            // array; every other variant is an SDK message it keeps.
            self.ensure_open()?;
            let keep = self.writer.message_is_not_empty(message)
                && !matches!(message, StructuredMessage::Partial { .. });
            if self.writer.verbose && keep {
                self.messages.push(self.writer.message_value(message)?);
            }
            return Ok(());
        }
        self.emit(|writer, out| writer.write_message(message, out))
    }

    /// Forward a live `tool_progress` frame. Nonterminal, so it does not close
    /// the transaction; a write failure is still recorded and will surface
    /// alongside — never instead of — the provider root error.
    pub fn emit_tool_progress(
        &mut self,
        frame: &ToolProgressFrame,
        metadata: OutputMetadata,
    ) -> Result<()> {
        // Legacy's `normalizeMessage` drops shell progress unless the session is
        // remote or containerised (`src/utils/queryHelpers.ts:161-168`): a local
        // `-p` stream for the same 3 s Bash command carries no frame. Applying
        // the gate at this boundary reproduces that without touching the
        // producer, and leaves the MCP payload frames alone — those carry an
        // in-process channel's content, not this frame.
        let remote = std::env::var("CLAUDE_CODE_REMOTE").ok();
        let container = std::env::var("CLAUDE_CODE_CONTAINER_ID").ok();
        if !tool_progress_is_forwardable(frame, remote.as_deref(), container.as_deref()) {
            return Ok(());
        }
        self.emit(|writer, out| writer.write_tool_progress(frame, metadata, out))
    }

    /// Write one already-built NDJSON envelope through this transaction's
    /// output.
    ///
    /// The `tool_use_summary` line has no [`StructuredMessage`] arm in
    /// `output.rs`; `ask_rich` used to lock stdout directly for it. Going
    /// through the transaction keeps the `--sdk-url` sink and the ordinary
    /// stdout on the same handle, so the line cannot bypass the SDK socket and
    /// cannot deadlock against a sink lock.
    pub fn emit_raw_value(&mut self, value: &Value) -> Result<()> {
        self.ensure_open()?;
        if self.writer.format != OutputFormat::StreamJson {
            bail!("raw NDJSON envelopes require --output-format stream-json");
        }
        let result = write_ndjson(self.out, value);
        if let Err(error) = &result {
            self.output_error = Some(format!("{error:#}"));
        }
        result
    }

    /// Call only after provider completion, schema validation, and durable
    /// session commit. Invalid turns and schemas do not attempt a success line.
    /// The terminal envelope carries this transaction's [`RunStats`].
    pub fn finish_success(&mut self, turn: &ProviderTurn) -> Result<()> {
        self.ensure_open()?;
        // Check the complete result before marking the terminal line as attempted.
        // The writer will independently validate again before its first byte.
        self.writer.validate_completed_turn(turn)?;
        self.terminal_attempted = true;
        self.record_turn(turn);
        let stats = self.stats.clone();
        // Legacy `src/cli/print.ts:922-924`: `json` + verbose prints the
        // accumulated message array (which already includes the final
        // result, pushed as `lastMessage` in the loop) instead of only the
        // result message. The array is one compact JSON line, like the
        // single envelope it replaces.
        if self.writer.format == OutputFormat::Json && self.writer.verbose {
            let result = self.write_verbose_json_array(&turn.text(), &stats);
            if let Err(error) = &result {
                self.output_error = Some(format!("{error:#}"));
            }
            return result;
        }
        let result = self
            .writer
            .write_completed_turn_with_stats(turn, &stats, self.out);
        if let Err(error) = &result {
            self.output_error = Some(format!("{error:#}"));
        }
        result
    }

    /// Write the `json` + verbose terminal line: every accumulated message
    /// followed by the result envelope, as one JSON array.
    fn write_verbose_json_array(&mut self, answer: &str, stats: &RunStats) -> Result<()> {
        let envelope = self.writer.result_envelope(answer, stats)?;
        let mut array = std::mem::take(&mut self.messages);
        array.push(envelope);
        write_ndjson(self.out, &Value::Array(array))
    }

    /// Fold one provider turn's own reported fact into this response's stats:
    /// `stop_reason`.
    ///
    /// Legacy derives `result.stop_reason` from the last turn that reported one
    /// (`src/QueryEngine.ts:765-766` takes it off the assistant message,
    /// `:806-807` off the `message_delta`), and that value is already on the turn
    /// the transport returns, so this layer can carry it without the caller
    /// threading anything. A turn that reports no stop reason leaves the previous
    /// value alone rather than clearing it, because legacy's `lastStopReason`
    /// only moves when the provider actually says something.
    ///
    /// `num_turns` is deliberately **not** inferred here. Legacy counts a turn per
    /// user-visible message (`:659`, `:753-755`), which only the tool loop can
    /// see; a transaction cannot tell a one-turn answer from a three-turn run
    /// whose caller never emitted the middle turns, so guessing would print a
    /// number that is wrong rather than absent. The loop that counts provider
    /// iterations sets it through [`Self::stats_mut`].
    pub fn record_turn(&mut self, turn: &ProviderTurn) {
        if let Some(reason) = &turn.stop_reason {
            self.stats.stop_reason = Some(Some(reason.clone()));
        }
    }

    /// Finalize a validated synthetic StructuredOutput call after the session
    /// has been committed. Emit its tool result and terminal success at most once.
    /// In stream-json, the assistant tool-use turn must already have been emitted.
    /// `json` + verbose prints the same full message array as
    /// [`Self::finish_success`] (`print.ts:922-924`): the accumulated
    /// messages, the synthetic tool's user `tool_result`, and the result
    /// envelope that carries `structured_output`.
    pub fn finish_structured_tool(
        &mut self,
        call: &ToolCall,
        metadata: OutputMetadata,
    ) -> Result<()> {
        self.ensure_open()?;
        let raw = self
            .writer
            .schema
            .as_deref()
            .context("StructuredOutput requires --json-schema")?;
        let schema = OutputSchema::parse(raw)?;
        schema.tool_definition()?;
        schema.validate_tool_call(call)?;
        self.terminal_attempted = true;
        let stats = self.stats.clone();
        if self.writer.format == OutputFormat::Json && self.writer.verbose {
            let result = self.write_verbose_structured_tool_array(call, metadata, &stats);
            if let Err(error) = &result {
                self.output_error = Some(format!("{error:#}"));
            }
            return result;
        }
        let result = self
            .writer
            .write_structured_tool_result_with_metadata_and_stats(call, metadata, &stats, self.out);
        if let Err(error) = &result {
            self.output_error = Some(format!("{error:#}"));
        }
        result
    }

    /// The `json` + verbose structured-tool terminal: the synthetic tool's
    /// user `tool_result` joins the accumulated messages before the array
    /// is written, exactly as the stream-json arm writes it as a line.
    fn write_verbose_structured_tool_array(
        &mut self,
        call: &ToolCall,
        metadata: OutputMetadata,
        stats: &RunStats,
    ) -> Result<()> {
        let encoded = self.writer.structured_tool_encoded(call)?;
        let message = structured_tool_result_message(call, &encoded, metadata);
        self.messages.push(self.writer.message_value(&message)?);
        self.write_verbose_json_array(&encoded, stats)
    }

    /// Return the provider/schema/session root error even if stdout fails. An
    /// attempted error envelope is terminal whether or not the write succeeded.
    /// The returned error belongs on stderr and determines the nonzero exit code.
    pub fn finish_failure(&mut self, root: anyhow::Error) -> anyhow::Error {
        if self.terminal_attempted {
            return anyhow::anyhow!("{root:#}; terminal output was already attempted");
        }
        self.terminal_attempted = true;
        if let Some(write_error) = &self.output_error {
            return anyhow::anyhow!("{root:#}; stdout previously failed: {write_error}");
        }
        // Two mutually exclusive terminal shapes, chosen by output format, so a
        // failure is never written twice or in the wrong shape:
        //   * text (`-p` default) has **no** envelope at all. `src/cli/print.ts:935-956`
        //     switches on the subtype and `writeToStdout`s one of the four fixed
        //     sentences, with no trailing newline (`src/utils/process.ts:28` writes
        //     verbatim; only the `success` branch appends its own '\n').
        //   * json / stream-json get the `result` envelope instead, and must not
        //     also see the text sentence.
        // Either way the *returned* error stays the caller's root cause: it is
        // what lands on stderr and sets the nonzero exit code. A failed stdout
        // write is appended to it, never substituted for it, so a disconnected
        // pipe cannot hide why the run failed.
        let rendered = format!("{root:#}");
        if self.writer.format == OutputFormat::Text {
            if let Err(error) = self.writer.write_text_failure(&rendered, self.out) {
                self.output_error = Some(format!("{error:#}"));
                return anyhow::anyhow!("{root:#}; text failure line write failed: {error:#}");
            }
            self.writer
                .write_text_diagnostics(&self.stats, &mut io::stderr());
        } else if let Err(error) =
            self.writer
                .write_failure_with_stats(&rendered, &self.stats, self.out)
        {
            self.output_error = Some(format!("{error:#}"));
            return anyhow::anyhow!("{root:#}; error envelope write failed: {error:#}");
        }
        root
    }

    pub fn terminal_attempted(&self) -> bool {
        self.terminal_attempted
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl OutputWriter {
    pub fn new(options: &Options) -> Self {
        Self {
            format: options.output_format,
            text_renderer: None,
            schema: options.json_schema.clone(),
            include_partial: options.include_partial_messages,
            include_hooks: options.include_hook_events,
            verbose: options.verbose,
            print_mode: options.print,
            stats: RunStats::default(),
            run_started: None,
            sink: None,
            partial: std::sync::Mutex::new(PartialStreamState::default()),
            turn_frame: std::sync::Mutex::new(TurnFrameState::default()),
        }
    }

    /// Route the `write_*_stdout` family through `sink` instead of
    /// `io::stdout()`.
    ///
    /// This is the seam `--sdk-url` needs: legacy's `RemoteIO.write` sends
    /// each assistant/result/control frame to the SDK socket and writes nothing
    /// to the local stdout (`src/cli/remoteIO.ts:228-242`). The alternative —
    /// writing the frames to stdout and forwarding the process's stdout to the
    /// socket — would corrupt the local stream and could not be undone by a
    /// caller.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn with_sink(mut self, sink: Box<dyn Write + Send>) -> Self {
        self.install_sink(sink);
        self
    }

    /// [`Self::with_sink`] for a writer that is already borrowed.
    pub fn install_sink(&mut self, sink: Box<dyn Write + Send>) {
        self.sink = Some(std::sync::Mutex::new(sink));
    }

    pub(crate) fn set_text_renderer(&mut self, renderer: TextRenderer) {
        self.text_renderer = Some(renderer);
    }

    /// The writer the next output must use: the installed sink, otherwise the
    /// process stdout. Locked per `write` call (see [`OutputHandle`]).
    pub fn output_handle(&self) -> OutputHandle<'_> {
        match &self.sink {
            Some(mutex) => OutputHandle::Sink(mutex),
            None => OutputHandle::Stdout(io::stdout().lock()),
        }
    }

    /// Whether this writer is in effective verbose mode; see the field note
    /// for the two legacy print behaviors it drives.
    pub fn verbose(&self) -> bool {
        self.verbose
    }

    /// Attach the run's identity and denial list to every envelope this writer
    /// emits, so a long-lived writer (the TUI, a stream-input session) reports
    /// the same `session_id` on every result, as legacy's module-global
    /// `getSessionId()` does.
    pub fn with_run_stats(mut self, stats: RunStats) -> Self {
        self.stats = stats;
        self
    }

    /// Start the `duration_ms` clock. Legacy arms `startTime` once per query
    /// (`QueryEngine.ts:241`) and reads it when the envelope is written; passing
    /// an already-elapsed `Instant` is all the caller has to do.
    pub fn with_run_clock(mut self, started: std::time::Instant) -> Self {
        self.run_started = Some(started);
        self
    }

    pub fn run_stats(&self) -> &RunStats {
        &self.stats
    }

    pub fn write_answer(&self, answer: &str) -> Result<()> {
        self.write_to(answer, &mut self.output_handle())
    }

    /// Emit a structured event immediately to stdout (or the installed sink)
    /// in stream-json mode.
    /// The caller owns event ordering and must send a terminal result separately.
    pub fn write_message_stdout(&self, message: &StructuredMessage) -> Result<()> {
        self.write_message(message, &mut self.output_handle())
    }

    /// Forward actual rich provider events without inventing provider frames.
    /// Once a provider turn completes, its full ordered assistant content is
    /// emitted as a single message, including text, reasoning and tool calls.
    /// `ToolUse` is intentionally not emitted separately: it is already part
    /// of the completed assistant message. `Complete` is not a final success:
    /// the tool loop may still have work and a schema may still reject the answer.
    /// Provider errors are emitted as terminal error envelopes.
    ///
    /// With `--include-partial-messages` every event kind is also forwarded as
    /// the legacy `stream_event` frame legacy passes through verbatim
    /// (`src/QueryEngine.ts:816-824`). The boundary frames an SDK consumer needs
    /// to rebuild blocks and usage (`message_start`, `content_block_start`,
    /// `content_block_stop`, `message_delta`, `message_stop`) come from
    /// [`PartialStreamState`] and are written **before** the event's own frame,
    /// so the family keeps legacy wire order. The `content_block_delta` frames
    /// themselves are unchanged.
    pub fn write_rich_event(
        &self,
        event: &RichEvent,
        metadata: OutputMetadata,
        out: &mut impl Write,
    ) -> Result<()> {
        if self.format != OutputFormat::StreamJson {
            bail!("rich event output requires --output-format stream-json");
        }
        // Assistant metadata is needed even without partial messages.
        self.turn_frame
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .observe(event);
        let boundary: Vec<Value> = if self.include_partial {
            self.partial
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .pre_frames(event)
        } else {
            Vec::new()
        };
        for frame in boundary {
            self.write_stream_frame(&frame, &metadata, out)?;
        }
        match event {
            RichEvent::Text(text) if self.include_partial => self.write_stream_frame(
                &json!({"type": "content_block_delta", "delta": {"type": "text_delta", "text": text}}),
                &metadata, out,
            ),
            RichEvent::Reasoning(text) | RichEvent::ReasoningSummary(text)
                if self.include_partial => self.write_stream_frame(
                &json!({"type": "content_block_delta", "delta": {"type": "thinking_delta", "thinking": text}}),
                &metadata, out,
            ),
            // Legacy's `input_json_delta` carries ONLY `partial_json`; the tool
            // id and name belong on the preceding `content_block_start` event,
            // never on the delta (`src/services/api/openaiCompat.ts:470-479`
            // yields `{type:'input_json_delta', partial_json}`, and the
            // Anthropic wire format it mirrors is the same). Emitting `id`/`name`
            // here invented two keys the SDK schema does not have — and with
            // `None` they serialized as `null`, which a strict consumer rejects.
            // `index` is kept: legacy does put it on `content_block_delta`
            // (`src/services/api/openaiCompat.ts:404-410`).
            RichEvent::ToolUseDelta { index, arguments, .. } if self.include_partial => self.write_stream_frame(
                &json!({"type": "content_block_delta", "index": index, "delta": {"type": "input_json_delta", "partial_json": arguments}}),
                &metadata, out,
            ),
            RichEvent::Complete(turn) if turn.status == TurnStatus::Completed => {
                self.write_turn_message(turn, metadata, out)
            }
            RichEvent::Complete(turn) => {
                self.write_failure(turn.status.failure_reason().unwrap_or("provider turn cancelled"), out)
            }
            RichEvent::Error(reason) => self.write_failure(reason, out),
            RichEvent::Start
            | RichEvent::MessageId(_)
            | RichEvent::FirstToken
            | RichEvent::Usage(_)
            | RichEvent::StopReason(_)
            | RichEvent::ToolUse(_)
            | RichEvent::StreamingFallback
            | RichEvent::Text(_)
            | RichEvent::Reasoning(_)
            | RichEvent::ReasoningSummary(_)
            | RichEvent::ToolUseDelta { .. } => Ok(()),
        }
    }

    /// Close the turn's partial frame family with legacy's `message_stop`,
    /// which follows the `message_delta` that carried `stop_reason`
    /// (`src/QueryEngine.ts:816-824` forwards the provider's own two frames).
    ///
    /// Emitted only for a turn that reached `message_delta`
    /// ([`PartialStreamState::stop_seen`]): a stream that never reported a stop
    /// reason has no stream to close, so a non-streaming turn, a turn the tool
    /// loop re-drives, and a provider error that never finished a message emit
    /// nothing. The bookkeeping is reset either way, so the next turn cannot
    /// inherit it.
    fn write_message_stop(&self, metadata: OutputMetadata, out: &mut impl Write) -> Result<()> {
        let closing = if self.include_partial {
            let mut state = self.partial.lock().unwrap_or_else(|p| p.into_inner());
            let closing = state.stop_seen;
            state.reset();
            closing
        } else {
            false
        };
        if !closing {
            return Ok(());
        }
        self.write_stream_frame(&json!({"type": "message_stop"}), &metadata, out)
    }

    fn write_stream_frame(
        &self,
        event: &Value,
        parent: &OutputMetadata,
        out: &mut impl Write,
    ) -> Result<()> {
        self.write_partial_event(
            event,
            OutputMetadata {
                session_id: parent.session_id.clone(),
                parent_tool_use_id: parent.parent_tool_use_id.clone(),
                uuid: Some(crate::api::new_uuid()),
                ..Default::default()
            },
            out,
        )
    }

    /// Emit the actual provider assistant turn as one ordered content-block
    /// message. Call this for non-streaming rich turns as well; streamed turns
    /// already emit it on `RichEvent::Complete` and must not emit it twice.
    ///
    /// An assistant turn the legacy `isNotEmptyMessage` gate rejects — a single
    /// text block that is blank, `(no content)`, or the tool-use interrupt
    /// marker — writes nothing (see [`Self::message_is_not_empty`]).
    pub fn write_turn_message(
        &self,
        turn: &ProviderTurn,
        metadata: OutputMetadata,
        out: &mut impl Write,
    ) -> Result<()> {
        let content = self.turn_content(turn)?;
        let mut metadata = metadata;
        let model = metadata.model.clone();
        metadata.api_message = Some(self.assistant_api_message(turn, &content, model.as_deref()));
        self.write_message(
            &StructuredMessage::Assistant {
                content,
                metadata: metadata.clone(),
            },
            out,
        )?;
        // Legacy yields the assistant message at `content_block_stop` and only
        // then the turn's remaining `stream_event`s
        // (`src/services/api/claude.ts:2309-2372`), so the closing
        // `message_stop` frame follows the message it closes.
        self.write_message_stop(metadata, out)
    }

    /// The complete provider API message legacy forwards on an assistant frame
    /// (`probes/proto/legacy-stream.jsonl`).
    ///
    /// Key order is the measured capture: `id,type,role,model,content,
    /// stop_reason,stop_sequence,usage,context_management`. The provider's
    /// `message_id` is the `id`; the resolved `model` comes from the turn's
    /// [`OutputMetadata`] because `ProviderTurn` does not carry it.
    ///
    /// Prefer the completed turn's usage. Streamed frames retain the legacy
    /// `null` stop reason, and non-streaming retries use the response's reason.
    fn assistant_api_message(
        &self,
        turn: &ProviderTurn,
        content: &[Value],
        model: Option<&str>,
    ) -> Value {
        let (usage, stop_reason) = self
            .turn_frame
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take(turn);
        let mut message = Map::new();
        message.insert(
            "id".into(),
            turn.message_id.clone().map_or(Value::Null, Value::String),
        );
        message.insert("type".into(), json!("message"));
        message.insert("role".into(), json!("assistant"));
        message.insert("model".into(), json!(model));
        message.insert("content".into(), Value::Array(content.to_vec()));
        message.insert(
            "stop_reason".into(),
            stop_reason.map_or(Value::Null, Value::String),
        );
        message.insert("stop_sequence".into(), Value::Null);
        message.insert("usage".into(), usage.unwrap_or(Value::Null));
        message.insert("context_management".into(), Value::Null);
        Value::Object(message)
    }

    /// The assistant content blocks of a completed turn, validated.
    ///
    /// [`Self::write_turn_message`] emits these; the JSON verbose
    /// accumulator ([`OutputTransaction`]) serializes the same blocks
    /// without writing, so the two paths can never disagree about what a
    /// turn's message contains.
    pub fn turn_content(&self, turn: &ProviderTurn) -> Result<Vec<Value>> {
        if turn.status != TurnStatus::Completed {
            bail!("assistant message requires a completed provider turn");
        }
        let content = turn
            .content
            .iter()
            .map(|block| match block {
                ContentBlock::ResponsesReasoning(item) => Ok(item.public_block()),
                ContentBlock::Text(text) => Ok(json!({"type": "text", "text": text})),
                ContentBlock::Reasoning(thinking) => {
                    Ok(json!({"type": "thinking", "thinking": thinking}))
                }
                // The SDK stream carries the API block as it arrived.
                ContentBlock::Thinking {
                    thinking,
                    signature,
                } => Ok(json!({"type": "thinking", "thinking": thinking, "signature": signature})),
                ContentBlock::RedactedThinking { data } => {
                    Ok(json!({"type": "redacted_thinking", "data": data}))
                }
                ContentBlock::ToolUse(call) => Ok(json!({
                    "type": "tool_use", "id": call.id, "name": call.name, "input": call.input,
                })),
                ContentBlock::Image(_)
                | ContentBlock::Document { .. }
                | ContentBlock::ToolResult(_)
                | ContentBlock::ToolReferences { .. }
                | ContentBlock::InstructionAttachment { .. } => {
                    bail!("provider assistant turn contains a user-only content block")
                }
            })
            .collect::<Result<Vec<_>>>()?;
        if content.is_empty() {
            bail!("completed provider turn has no assistant content");
        }
        Ok(content)
    }

    /// Validate the terminal success contract without writing bytes.
    pub fn validate_completed_turn(&self, turn: &ProviderTurn) -> Result<()> {
        match &turn.status {
            TurnStatus::Completed if turn.tool_calls.is_empty() => {
                // `isResultSuccessful` (`queryHelpers.ts:56-94`) is the one
                // owner of the terminal-turn rule: non-empty text, or an
                // `end_turn` that deliberately produced nothing.
                if !crate::query_helpers::is_result_successful(turn) {
                    bail!("completed provider turn has no final text");
                }
                let text = turn.text();
                if let Some(raw) = &self.schema {
                    OutputSchema::parse(raw)?.validate(&text)?;
                }
                Ok(())
            }
            TurnStatus::Completed => bail!("provider turn has pending tool calls"),
            TurnStatus::Cancelled => bail!("provider turn cancelled"),
            status => bail!(
                "provider turn did not complete: {}",
                status.failure_reason().expect("incomplete turn")
            ),
        }
    }

    /// Serialize only a truly completed provider turn. Keep the caller's tool
    /// loop as the owner of turn limits and tool execution; this method is the
    /// final output gate once that loop has finished successfully.
    pub fn write_completed_turn(&self, turn: &ProviderTurn, out: &mut impl Write) -> Result<()> {
        self.write_completed_turn_with_stats(turn, &RunStats::default(), out)
    }

    /// [`Self::write_completed_turn`] with the caller's run statistics.
    pub fn write_completed_turn_with_stats(
        &self,
        turn: &ProviderTurn,
        stats: &RunStats,
        out: &mut impl Write,
    ) -> Result<()> {
        self.validate_completed_turn(turn)?;
        let text = turn.text();
        self.write_final_result_with_stats(&text, stats, out)
    }

    /// Emit a terminal error, including after partial output has already been
    /// flushed. No success result is emitted for a failed or cancelled turn.
    ///
    /// The `result.subtype` is the legacy discriminator for the failure, not a
    /// constant: `error_max_turns`, `error_max_budget_usd` and
    /// `error_max_structured_output_retries` each get their own value so a
    /// stream-json consumer can branch on it.
    pub fn write_failure(&self, error: &str, out: &mut impl Write) -> Result<()> {
        self.write_failure_kind(classify_text(error), error, out)
    }

    /// [`Self::write_failure`] with the caller's run statistics, so a failure
    /// envelope carries the same `duration_ms`/`num_turns`/`usage` family the
    /// success envelope does.
    pub fn write_failure_with_stats(
        &self,
        error: &str,
        stats: &RunStats,
        out: &mut impl Write,
    ) -> Result<()> {
        self.write_failure_kind_with_stats(classify_text(error), error, stats, out)
    }

    /// [`Self::write_failure`] with the subtype supplied by the caller, so a
    /// caller that already knows which ceiling it hit does not depend on
    /// substring matching its own message.
    ///
    /// `result.errors[0]` carries legacy's envelope string for that subtype
    /// (`Reached maximum number of turns (3)`), not the `-p` stdout sentence.
    /// An execution error keeps the caller's message verbatim, which is what
    /// legacy does.
    pub fn write_failure_kind(
        &self,
        kind: FailureKind,
        error: &str,
        out: &mut impl Write,
    ) -> Result<()> {
        self.write_failure_kind_with_stats(kind, error, &RunStats::default(), out)
    }

    /// [`Self::write_failure_kind`] with the caller's run statistics merged in.
    ///
    /// `stats` is layered on top of [`Self::stats`] (the writer-level values a
    /// run set once), so a caller that only knows the turn count for this one
    /// failure can pass it here without rebuilding the writer.
    pub fn write_failure_kind_with_stats(
        &self,
        kind: FailureKind,
        error: &str,
        stats: &RunStats,
        out: &mut impl Write,
    ) -> Result<()> {
        if self.format == OutputFormat::Text {
            bail!("terminal error envelope requires --output-format json or stream-json");
        }
        let entry = bounded_error_entry(&kind.legacy_error_entry(error));
        let mut envelope = json!({
            "type": "result", "subtype": kind.as_legacy_str(),
            "is_error": true, "errors": [entry],
        });
        let stats = self.effective_stats(stats);
        stats.merge_into(&mut envelope);
        if kind == FailureKind::Execution {
            // Legacy's catch envelope (`src/cli/print.ts:2428-2445`) hardcodes
            // the zero family: even a failure after several provider turns
            // reports `num_turns: 0`, `duration_ms: 0`, `EMPTY_USAGE`,
            // `modelUsage: {}`, `permission_denials: []`, `stop_reason: null`,
            // `total_cost_usd: 0`. The max-turns / budget / structured-retry
            // envelopes keep the real counters, so only this arm resets.
            envelope["duration_ms"] = json!(0);
            envelope["duration_api_ms"] = json!(0);
            envelope["num_turns"] = json!(0);
            envelope["stop_reason"] = serde_json::Value::Null;
            envelope["total_cost_usd"] = json!(0);
            envelope["usage"] = crate::api::empty_usage();
            envelope["modelUsage"] = json!({});
            envelope["permission_denials"] = json!([]);
            // The one field legacy's catch envelope does NOT carry is
            // `fast_mode_state` (`src/cli/print.ts:2428-2445`); the result
            // envelopes `QueryEngine` itself builds all do, on the failure
            // subtypes too (`QueryEngine.ts:994`, `:1037`, `:1096`) as well as
            // on success (`:1147-1150`). `RunStats::merge_into` inserts it for
            // every envelope, so this arm -- and only this arm -- drops it.
            if let Some(object) = envelope.as_object_mut() {
                object.remove("fast_mode_state");
            }
        }
        // A turn that reached `message_delta` owes its closing `message_stop`
        // frame, and legacy's stream events precede the terminal result
        // (`src/QueryEngine.ts:816-824`). The frame's session identity comes
        // from the run stats this envelope reports, because a failure envelope
        // has no per-message metadata of its own.
        self.write_message_stop(
            OutputMetadata {
                session_id: stats.session_id,
                ..Default::default()
            },
            out,
        )?;
        write_ndjson(out, &envelope)
    }

    /// The envelope fields this writer reports: the caller-supplied stats,
    /// topped up from the transport's own accounting and a freshly generated
    /// `uuid`.
    ///
    /// `uuid` is legacy's `randomUUID()` on the result message itself
    /// (`QueryEngine.ts:868`, `:1100`) — a real value the output layer can own,
    /// unlike `session_id`, which only the caller knows.
    fn effective_stats(&self, stats: &RunStats) -> RunStats {
        let mut merged = stats.clone();
        if merged.is_empty() {
            merged = self.stats.clone();
        } else {
            // Field-wise fallback: the per-call stats win, and anything it does
            // not carry comes from the run-level stats.
            let base = self.stats.clone();
            if merged.duration_ms.is_none() {
                merged.duration_ms = base.duration_ms;
            }
            if merged.duration_api_ms.is_none() {
                merged.duration_api_ms = base.duration_api_ms;
            }
            if merged.num_turns.is_none() {
                merged.num_turns = base.num_turns;
            }
            if merged.stop_reason.is_none() {
                merged.stop_reason = base.stop_reason;
            }
            if merged.total_cost_usd.is_none() {
                merged.total_cost_usd = base.total_cost_usd;
            }
            if merged.usage.is_none() {
                merged.usage = base.usage;
            }
            if merged.model_usage.is_none() {
                merged.model_usage = base.model_usage;
            }
            if merged.provider_model_limits.is_none() {
                merged.provider_model_limits = base.provider_model_limits;
            }
            if merged.permission_denials.is_none() {
                merged.permission_denials = base.permission_denials;
            }
            if merged.verification.is_none() {
                merged.verification = base.verification;
            }
            if merged.reasoning.is_none() {
                merged.reasoning = base.reasoning;
            }
            if merged.session_id.is_none() {
                merged.session_id = base.session_id;
            }
            if merged.uuid.is_none() {
                merged.uuid = base.uuid;
            }
            if merged.fast_mode_state.is_none() {
                merged.fast_mode_state = base.fast_mode_state;
            }
        }
        // Legacy measures `duration_ms` when the envelope is built
        // (`Date.now() - startTime`), so a writer holding the run clock derives
        // it at write time and the caller never has to remember to.
        if merged.duration_ms.is_none()
            && let Some(started) = self.run_started
        {
            merged.duration_ms = Some(started.elapsed().as_millis() as u64);
        }
        if merged.uuid.is_none() {
            merged.uuid = Some(crate::api::new_uuid());
        }
        merged.with_provider_accounting()
    }

    pub fn write_failure_stdout(&self, error: &str) -> Result<()> {
        self.write_failure(error, &mut self.output_handle())
    }

    /// Emit the legacy **text**-format terminal failure line.
    ///
    /// `-p` with the default output format does not print a JSON envelope:
    /// `src/cli/print.ts:935-956` writes one of four fixed sentences to stdout
    /// (no trailing newline) and exits 1. Keeping this next to
    /// [`Self::write_failure`] means both output shapes live behind one
    /// classifier, so the two can never disagree about the subtype.
    pub fn write_text_failure(&self, error: &str, out: &mut impl Write) -> Result<()> {
        let line = classify_text(error).text_line(error);
        out.write_all(line.as_bytes())?;
        Ok(())
    }

    /// Which legacy `result.subtype` this writer would report for `error`.
    /// Exposed so a caller (and its tests) can assert the discriminator
    /// without parsing an envelope.
    pub fn failure_kind(&self, error: &str) -> FailureKind {
        classify_text(error)
    }

    /// Finalize a streamed turn after a verified completed status and all tool
    /// work. This intentionally accepts the partial/hook flags: only a caller
    /// with actual event sources should invoke it. The legacy `write_answer`
    /// retains its original fail-closed behavior for those flags.
    pub fn write_final_result(&self, answer: &str, out: &mut impl Write) -> Result<()> {
        self.write_result_to(answer, out)
    }

    /// Finalize a validated StructuredOutput call after the caller has emitted
    /// the assistant `tool_use` block. In stream-json mode this closes the
    /// trajectory with the synthetic tool's user `tool_result`; json/text keep
    /// their historical terminal-only shape. The call is validated and the
    /// block is built before the first byte is written.
    pub fn write_structured_tool_result(
        &self,
        call: &ToolCall,
        out: &mut impl Write,
    ) -> Result<()> {
        self.write_structured_tool_result_with_metadata(call, OutputMetadata::default(), out)
    }

    /// Metadata-aware structured-output finalizer for the shared rich loop.
    /// The caller must already have emitted the assistant tool-use block.
    pub fn write_structured_tool_result_with_metadata(
        &self,
        call: &ToolCall,
        metadata: OutputMetadata,
        out: &mut impl Write,
    ) -> Result<()> {
        self.write_structured_tool_result_with_metadata_and_stats(
            call,
            metadata,
            &RunStats::default(),
            out,
        )
    }

    /// The same finalizer with the caller's run statistics on the terminal
    /// envelope. Validation is unchanged: schema, tool definition and call are
    /// all checked before the first byte, and the `tool_result` block is
    /// validated before the message that carries it.
    pub fn write_structured_tool_result_with_metadata_and_stats(
        &self,
        call: &ToolCall,
        metadata: OutputMetadata,
        stats: &RunStats,
        out: &mut impl Write,
    ) -> Result<()> {
        let encoded = self.structured_tool_encoded(call)?;
        if self.format == OutputFormat::StreamJson {
            self.write_message(
                &structured_tool_result_message(call, &encoded, metadata),
                out,
            )?;
        }
        self.write_final_result_with_stats(&encoded, stats, out)
    }

    /// Validate a `StructuredOutput` call against `--json-schema` and return
    /// its compact encoding, before any byte is written.
    ///
    /// Shared by the stream-json/json finalizer above and the
    /// [`OutputTransaction`] `json` + verbose array, so the message and the
    /// result envelope can never encode different values.
    pub fn structured_tool_encoded(&self, call: &ToolCall) -> Result<String> {
        let raw = self
            .schema
            .as_deref()
            .context("StructuredOutput requires --json-schema")?;
        let schema = OutputSchema::parse(raw)?;
        schema.tool_definition()?;
        let value = schema.validate_tool_call(call)?;
        Ok(crate::json::stringify_js(&value))
    }

    /// Emit a complete synthetic-output trajectory for SDK consumers.
    /// Integration must use this instead of writing the turn separately.
    pub fn write_structured_tool_trajectory(
        &self,
        call: &ToolCall,
        metadata: OutputMetadata,
        out: &mut impl Write,
    ) -> Result<()> {
        let raw = self
            .schema
            .as_deref()
            .context("StructuredOutput requires --json-schema")?;
        let schema = OutputSchema::parse(raw)?;
        schema.tool_definition()?;
        let value = schema.validate_tool_call(call)?;
        let encoded = crate::json::stringify_js(&value);
        let assistant = json!({
            "type": "tool_use",
            "id": call.id,
            "name": call.name,
            "input": value,
        });
        let tool_result = json!({
            "type": "tool_result",
            "tool_use_id": call.id,
            "content": encoded,
            "is_error": false,
        });
        // Validate both blocks before writing either one.
        validate_content_block(&assistant, false)?;
        validate_content_block(&tool_result, true)?;
        self.write_message(
            &StructuredMessage::Assistant {
                content: vec![assistant],
                metadata: metadata.clone(),
            },
            out,
        )?;
        self.write_message(
            &StructuredMessage::User {
                content: vec![tool_result],
                metadata: OutputMetadata {
                    parent_tool_use_id: Some(call.id.clone()),
                    ..metadata
                },
            },
            out,
        )?;
        self.write_final_result(&encoded, out)
    }

    fn write_to(&self, answer: &str, out: &mut impl Write) -> Result<()> {
        if self.include_hooks {
            bail!("--include-hook-events is unavailable: no hook event source exists");
        }
        if self.include_partial {
            bail!("--include-partial-messages is unavailable: no partial event source exists");
        }
        self.write_result_to(answer, out)
    }

    /// Finalize a result with the caller's statistics. Same validation as
    /// [`Self::write_final_result`] — the schema is checked before any byte —
    /// and the same fail-closed behaviour when it does not pass.
    pub fn write_final_result_with_stats(
        &self,
        answer: &str,
        stats: &RunStats,
        out: &mut impl Write,
    ) -> Result<()> {
        self.write_result_to_with_stats(answer, stats, out)
    }

    fn write_result_to(&self, answer: &str, out: &mut impl Write) -> Result<()> {
        self.write_result_to_with_stats(answer, &RunStats::default(), out)
    }

    /// Print mode reserves stdout for the answer, including --json-schema.
    /// A closed diagnostics pipe must preserve the original exit status.
    fn write_text_diagnostics(&self, stats: &RunStats, err: &mut impl Write) {
        if self.text_renderer.is_some() {
            return;
        }
        let verification = stats
            .verification
            .as_ref()
            .or(self.stats.verification.as_ref());
        let reasoning = stats.reasoning.as_ref().or(self.stats.reasoning.as_ref());
        if let Some(line) = verification.and_then(verification_summary) {
            let _ = writeln!(err, "{line}");
        }
        if let Some(line) = reasoning.and_then(reasoning_summary) {
            let _ = writeln!(err, "{line}");
        }
    }

    fn write_result_to_with_stats(
        &self,
        answer: &str,
        stats: &RunStats,
        out: &mut impl Write,
    ) -> Result<()> {
        match self.format {
            OutputFormat::Text => self.write_text_result(answer, stats, out, &mut io::stderr()),
            OutputFormat::Json | OutputFormat::StreamJson => {
                write_ndjson(out, &self.result_envelope(answer, stats)?)
            }
        }
    }

    fn write_text_result(
        &self,
        answer: &str,
        stats: &RunStats,
        out: &mut impl Write,
        err: &mut impl Write,
    ) -> Result<()> {
        // Validate before writing either the answer or diagnostics.
        let _ = self.validated_structured(answer)?;
        if self.schema.is_none()
            && let Some(render) = self.text_renderer
        {
            render(answer, out)?;
            return Ok(());
        }
        out.write_all(answer.as_bytes())?;
        if !answer.ends_with('\n') {
            out.write_all(b"\n")?;
        }
        self.write_text_diagnostics(stats, err);
        Ok(())
    }

    /// Validate `answer` against `--json-schema`, when present.
    fn validated_structured(&self, answer: &str) -> Result<Option<Value>> {
        self.schema
            .as_ref()
            .map(|raw| OutputSchema::parse(raw)?.validate(answer))
            .transpose()
    }

    /// The terminal success envelope, validated but not written.
    ///
    /// [`Self::write_result_to_with_stats`] writes it as the only line;
    /// the JSON verbose path ([`OutputTransaction::finish_success`])
    /// appends it as the last element of the full message array
    /// (`print.ts:922-924`), so both shapes carry the identical result.
    fn result_envelope(&self, answer: &str, stats: &RunStats) -> Result<Value> {
        let structured = self.validated_structured(answer)?;
        let mut result = json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "result": answer,
        });
        if let Some(value) = structured {
            result["structured_output"] = value;
        }
        // Legacy's success envelope carries the same run statistics as
        // its error one (`QueryEngine.ts:1135-1155` vs `:1083-1116`), so
        // both go through `effective_stats` and neither can drift.
        self.effective_stats(stats).merge_into(&mut result);
        Ok(result)
    }

    /// `isNotEmptyMessage` (`src/utils/messages.ts:689-720`) for the
    /// structured message this writer is about to emit: `true` means "emit".
    ///
    /// Legacy runs the predicate on every message its `normalizeMessage`
    /// generator yields (`src/utils/queryHelpers.ts:107`, `:129`), so a
    /// suppressed message never reaches an output surface at all. This gate
    /// therefore sits in front of the streaming writer ([`Self::write_message`],
    /// which also backs [`Self::write_turn_message`]) and of the `json` +
    /// verbose accumulator (`OutputTransaction::emit_turn` /
    /// `emit_message`).
    ///
    /// Only the assistant arm can fail it: legacy filters the assistant arm of
    /// that generator, and every other variant here is a shape legacy keeps
    /// outright (`progress`/`attachment`/`system`) or never puts through this
    /// predicate at all. An empty block list is deliberately left to
    /// [`Self::message_value`], whose rejection is a caller contract rather
    /// than something this predicate may silently drop.
    pub fn message_is_not_empty(&self, message: &StructuredMessage) -> bool {
        match message {
            StructuredMessage::Assistant { content, .. } if !content.is_empty() => {
                crate::messages::content_blocks_are_not_empty(content)
            }
            _ => true,
        }
    }

    /// Emit one provider-neutral structured message on the public NDJSON wire.
    ///
    /// This is the output-side equivalent of the legacy `SDKMessage` stream:
    /// assistant/user messages carry content blocks, partials carry the raw
    /// provider event, and hook messages carry a stable system subtype. The
    /// method never writes to stdout itself, making it suitable for the main
    /// loop's single output writer.
    pub fn write_message(&self, message: &StructuredMessage, out: &mut impl Write) -> Result<()> {
        if self.format != OutputFormat::StreamJson {
            bail!("structured messages require --output-format stream-json");
        }
        // Legacy `src/cli/print.ts:884-885`: on the **print** path,
        // per-message lines go out only in verbose mode. A non-verbose
        // print stream writes no message lines at all (the terminal
        // `result` envelope is a separate path and is not gated here).
        // The stream-input / SDK path has no such gate: it writes every
        // message unconditionally, which is why the check is scoped to
        // `print_mode` (see the `verbose` field note).
        if self.print_mode && !self.verbose {
            return Ok(());
        }
        // An empty assistant message (single `(no content)` / interrupt
        // text block) is not an output surface error: legacy drops it before
        // the wire, so this writer does too.
        if !self.message_is_not_empty(message) {
            return Ok(());
        }
        let value = self.message_value(message)?;
        write_ndjson(out, &value)
    }

    /// Serialize one message to its NDJSON value without writing it.
    ///
    /// [`Self::write_message`] is the format/verbose-gated writer; this is
    /// the shared serializer the JSON verbose accumulator
    /// ([`OutputTransaction`]) uses, because legacy's `json` + verbose mode
    /// keeps every message in memory and prints the array at the end
    /// (`print.ts:851`, `:922-924`) instead of streaming it.
    pub fn message_value(&self, message: &StructuredMessage) -> Result<Value> {
        let value = match message {
            StructuredMessage::Assistant { content, metadata } => {
                if content.is_empty() {
                    bail!("assistant message requires at least one content block");
                }
                for block in content {
                    validate_content_block(block, false)?;
                }
                message_envelope("assistant", "assistant", content, metadata)
            }
            StructuredMessage::User { content, metadata } => {
                if content.is_empty() {
                    bail!("user message requires at least one content block");
                }
                for block in content {
                    validate_user_content_block(block)?;
                }
                message_envelope("user", "user", content, metadata)
            }
            StructuredMessage::Partial { event, metadata } => {
                if !self.include_partial {
                    bail!("partial messages require --include-partial-messages");
                }
                if event
                    .get("type")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
                {
                    bail!("partial stream event requires a nonempty type");
                }
                let mut value = json!({
                    "type": "stream_event", "event": event,
                    "parent_tool_use_id": metadata.parent_tool_use_id,
                });
                add_metadata(&mut value, metadata);
                value
            }
            StructuredMessage::Hook {
                subtype,
                fields,
                metadata,
            } => {
                // `ALWAYS_EMITTED_HOOK_EVENTS` (`hookEvents.ts:18`): SessionStart
                // and Setup stream without `--include-hook-events`.
                let always_emitted = matches!(
                    fields.get("hook_event").and_then(Value::as_str),
                    Some("SessionStart" | "Setup")
                );
                if !self.include_hooks && !always_emitted {
                    bail!("hook messages require --include-hook-events");
                }
                if !matches!(
                    subtype.as_str(),
                    "hook_started" | "hook_progress" | "hook_response"
                ) {
                    bail!("unsupported hook event subtype: {subtype}");
                }
                if fields
                    .keys()
                    .any(|key| matches!(key.as_str(), "type" | "subtype" | "uuid" | "session_id"))
                {
                    bail!("hook fields cannot override envelope identifiers");
                }
                for key in ["hook_id", "hook_name", "hook_event"] {
                    if fields
                        .get(key)
                        .and_then(Value::as_str)
                        .is_none_or(str::is_empty)
                    {
                        bail!("hook event requires nonempty {key}");
                    }
                }
                match subtype.as_str() {
                    "hook_progress" => {
                        for key in ["stdout", "stderr", "output"] {
                            if fields.get(key).and_then(Value::as_str).is_none() {
                                bail!("hook_progress requires string {key}");
                            }
                        }
                    }
                    "hook_response" => {
                        for key in ["stdout", "stderr", "output"] {
                            if fields.get(key).and_then(Value::as_str).is_none() {
                                bail!("hook_response requires string {key}");
                            }
                        }
                        if !matches!(
                            fields.get("outcome").and_then(Value::as_str),
                            Some("success" | "error" | "cancelled")
                        ) {
                            bail!("hook_response requires a valid outcome");
                        }
                    }
                    _ => {}
                }
                let mut value = json!({"type": "system", "subtype": subtype});
                if let Value::Object(object) = &mut value {
                    object.extend(fields.clone());
                }
                add_metadata(&mut value, metadata);
                value
            }
            StructuredMessage::ToolProgress { frame, metadata } => {
                validate_tool_progress(frame)?;
                let mut value = json!({
                    "type": "tool_progress",
                    "tool_use_id": frame.tool_use_id.clone(),
                    "tool_name": frame.tool_name.clone(),
                    "elapsed_time_seconds": frame.elapsed_time_seconds,
                });
                value["parent_tool_use_id"] = match &frame.parent_tool_use_id {
                    Some(id) => Value::String(id.clone()),
                    None => Value::Null,
                };
                if let Some(task_id) = &frame.task_id {
                    value["task_id"] = Value::String(task_id.clone());
                }
                if let Some(mcp) = &frame.mcp {
                    value["mcp"] = mcp.clone();
                }
                add_metadata(&mut value, metadata);
                value
            }
            StructuredMessage::RateLimitEvent { limits, metadata } => {
                let info = crate::messages::to_sdk_rate_limit_info(Some(limits))
                    .context("rate limit event requires rate limit info")?;
                let mut value = json!({
                    "type": "rate_limit_event",
                    "rate_limit_info": info,
                });
                add_metadata(&mut value, metadata);
                value
            }
            StructuredMessage::Replay { value } => {
                if !value.is_object() {
                    bail!("replay frame must be an object");
                }
                if value
                    .get("type")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
                {
                    bail!("replay frame requires a nonempty type");
                }
                value.clone()
            }
            // Unlike every other arm, nothing here depends on writer state: no
            // `--include-*` gate and no content-block validation, because
            // legacy's `buildSystemInitMessage` has no such switch — it is
            // yielded unconditionally on the stream-json path. The format gate
            // above still applies, so a `-p` text run cannot sprout an init
            // line, and the payload was validated when
            // [`build_system_init`] built it.
            StructuredMessage::Init(fields) => Value::Object(fields.clone()),
            // Legacy `createSystemMessage` (`messages.ts:4340-4357`) mints the
            // timestamp and uuid on the message itself: `{type:'system',
            // subtype:'informational', content, isMeta:false, timestamp,
            // uuid, level}`. There is no `--include-*` gate: a `'warning'`
            // level is visible without verbose mode (`query.ts:945-948`
            // comment). `add_metadata` layers session/uuid on top.
            StructuredMessage::SystemInformational {
                content,
                level,
                metadata,
            } => {
                let mut value = json!({
                    "type": "system",
                    "subtype": "informational",
                    "content": content,
                    "isMeta": false,
                    "timestamp": crate::api::new_uuid_iso(),
                    "uuid": crate::api::new_uuid(),
                    "level": level,
                });
                add_metadata(&mut value, metadata);
                value
            }
        };
        Ok(value)
    }

    /// Emit a versioned assistant block from an actual provider event source.
    /// Tool calls remain requests, not successful tool executions.
    pub fn write_assistant_block(&self, block: &Value, out: &mut impl Write) -> Result<()> {
        self.write_message(
            &StructuredMessage::Assistant {
                content: vec![block.clone()],
                metadata: OutputMetadata::default(),
            },
            out,
        )
    }

    /// Emit an actual tool result, preserving the tool-use identifier and error bit.
    pub fn write_tool_result(&self, block: &Value, out: &mut impl Write) -> Result<()> {
        self.write_message(
            &StructuredMessage::User {
                content: vec![block.clone()],
                metadata: OutputMetadata::default(),
            },
            out,
        )
    }

    /// Emit a provider partial event when the caller has opted into partials.
    pub fn write_partial_event(
        &self,
        event: &Value,
        metadata: OutputMetadata,
        out: &mut impl Write,
    ) -> Result<()> {
        self.write_message(
            &StructuredMessage::Partial {
                event: event.clone(),
                metadata,
            },
            out,
        )
    }

    /// Emit a hook lifecycle event when the caller has opted into hook events.
    pub fn write_hook_event(
        &self,
        subtype: impl Into<String>,
        fields: Map<String, Value>,
        metadata: OutputMetadata,
        out: &mut impl Write,
    ) -> Result<()> {
        self.write_message(
            &StructuredMessage::Hook {
                subtype: subtype.into(),
                fields,
                metadata,
            },
            out,
        )
    }

    /// Emit one `tool_progress` frame for a tool call that is still running.
    ///
    /// The caller owns throttling and ordering: legacy emits at most one frame
    /// per parent tool use per 30 s (see `tty::ToolProgressState::should_emit`).
    /// This never emits a terminal result, so it may be followed by further
    /// assistant/user messages or the final `result` envelope.
    pub fn write_tool_progress(
        &self,
        frame: &ToolProgressFrame,
        metadata: OutputMetadata,
        out: &mut impl Write,
    ) -> Result<()> {
        self.write_message(
            &StructuredMessage::ToolProgress {
                frame: frame.clone(),
                metadata,
            },
            out,
        )
    }

    /// Emit the SDK `rate_limit_event` for one internal limits snapshot.
    ///
    /// The caller owns the status-change source and dedup (legacy's
    /// `statusListeners` and `emitStatusChange`); this method owns the wire
    /// mapping, which unlike every other event is not a straight copy: the SDK
    /// shape drops internal-only keys (`mappers.ts:221-252`).
    #[allow(dead_code)]
    pub fn write_rate_limit_event(
        &self,
        limits: &Value,
        metadata: OutputMetadata,
        out: &mut impl Write,
    ) -> Result<()> {
        self.write_message(
            &StructuredMessage::RateLimitEvent {
                limits: limits.clone(),
                metadata,
            },
            out,
        )
    }

    /// Build and emit the `system/init` line in one call.
    ///
    /// Kept as a single step so the ordering rule that matters to a consumer —
    /// init is the **first** message of the turn — cannot be separated from the
    /// assembly by a caller that forgot to hold the message somewhere. The
    /// caller may also build first and route the message through
    /// [`OutputWriter::write_message`] / [`OutputTransaction::emit_message`]
    /// when it needs to inspect the payload.
    ///
    /// `#[allow(dead_code)]` stays, and the reason is now measured rather than
    /// prospective: all four call sites (`:3043`, `:3166`, `:3182`, `:3190`) are
    /// inside this file's `#[cfg(test)]` module, which starts at `:1885`. The
    /// production path uses [`Self::write_system_init_stdout`], which needed no
    /// such annotation because `main.rs:3874` calls it. `settings_diagnostics`
    /// in this impl block has 0 callers and keeps its annotation too.
    #[allow(dead_code)]
    pub fn write_system_init(
        &self,
        inputs: &SystemInitInputs<'_>,
        out: &mut impl Write,
    ) -> Result<StructuredMessage> {
        let message = build_system_init(inputs)?;
        self.write_message(&message, out)?;
        Ok(message)
    }

    /// [`Self::write_system_init`] against stdout, matching the
    /// `write_*_stdout` helpers other envelopes use.
    ///
    /// No `#[allow(dead_code)]`: the production call site landed at
    /// `main.rs:3874` (`let _ = writer.write_system_init_stdout(&inputs);`), so
    /// the annotation that used to sit here was a claim the tree had outgrown.
    /// [`Self::write_system_init`] KEEPS its annotation on purpose — every one of
    /// its callers is inside this file's `#[cfg(test)]` module (which starts at
    /// `:1885`), so it is genuinely test-only. `settings_diagnostics` likewise
    /// has 0 callers. The two are different facts and are now annotated as such.
    pub fn write_system_init_stdout(&self, inputs: &SystemInitInputs<'_>) -> Result<()> {
        let message = build_system_init(inputs)?;
        self.write_message(&message, &mut self.output_handle())
    }

    #[allow(dead_code)]
    pub fn settings_diagnostics(settings: &Settings) -> Value {
        json!({"api_format": format!("{:?}", settings.api_format), "base_url": settings.base_url, "model": settings.model, "max_tokens": settings.effective_max_tokens(), "api_key_configured": !settings.api_key.is_empty()})
    }
}

/// The synthetic tool's user `tool_result` message that closes a
/// `StructuredOutput` trajectory. Shared by the stream-json line writer
/// and the `json` + verbose array, so both carry the identical block
/// (validation happens in [`OutputWriter::message_value`]).
fn structured_tool_result_message(
    call: &ToolCall,
    encoded: &str,
    metadata: OutputMetadata,
) -> StructuredMessage {
    let tool_result = json!({
        "type": "tool_result",
        "tool_use_id": call.id,
        "content": encoded,
        "is_error": false,
    });
    StructuredMessage::User {
        content: vec![tool_result],
        metadata: OutputMetadata {
            parent_tool_use_id: Some(call.id.clone()),
            ..metadata
        },
    }
}

fn message_envelope(
    message_type: &str,
    role: &str,
    content: &[Value],
    metadata: &OutputMetadata,
) -> Value {
    // Assistant: the complete provider API message when the caller had a real
    // turn (`metadata.api_message`), else legacy's minimal role/content object.
    // User: legacy's `APIUserMessage` is `{role, content}`; the tool_result
    // block key order is aligned with the measured wire capture.
    let message = if role == "assistant" {
        metadata
            .api_message
            .clone()
            .unwrap_or_else(|| json!({"role": role, "content": content}))
    } else {
        json!({"role": role, "content": legacy_user_content(content)})
    };
    // `normalizeMessage` hardcodes `parent_tool_use_id: null` for the assistant
    // and user arms (`src/utils/queryHelpers.ts:113`, `:208`); only the
    // progress-embedded arms carry a parent.
    let mut value = json!({
        "type": message_type,
        "message": message,
        "parent_tool_use_id": Value::Null,
    });
    add_metadata(&mut value, metadata);
    if role == "user" {
        // Legacy `timestamp: _.timestamp` (`queryHelpers.ts:211`): every user
        // message carries one, minted when the message is created.
        value["timestamp"] = json!(
            metadata
                .timestamp
                .clone()
                .unwrap_or_else(crate::attachments::now_iso8601)
        );
        if let Some(result) = &metadata.tool_use_result {
            value["tool_use_result"] = result.clone();
        }
    }
    value
}

/// Re-emit one user content block in the key order legacy's tool mappers build
/// (`ToolResultBlockParam`): `tool_use_id, type, content, is_error`
/// (`probes/proto/legacy-stream.jsonl`). Non-`tool_result` blocks are copied
/// verbatim; the provider request path does not go through this function.
fn legacy_user_content(content: &[Value]) -> Vec<Value> {
    content
        .iter()
        .map(|block| {
            if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                return block.clone();
            }
            let mut object = Map::new();
            for key in ["tool_use_id", "type", "content", "is_error"] {
                if let Some(value) = block.get(key) {
                    object.insert(key.to_owned(), value.clone());
                }
            }
            // Any key outside the four legacy writes (none today) keeps its
            // relative position at the end rather than being dropped.
            if let Some(source) = block.as_object() {
                for (key, value) in source {
                    object.entry(key.clone()).or_insert_with(|| value.clone());
                }
            }
            Value::Object(object)
        })
        .collect()
}

/// Fill a `modelUsage` entry's model limits the way `getModelUsage()` does
/// (`src/cost-tracker.ts:272-274`): `getContextWindowForModel(model,
/// getSdkBetas())` and `getModelMaxOutputTokens(model).default`.
///
/// Only a zero or absent value is replaced, so a caller that already knows a
/// real limit keeps it. [`crate::compact::model_context_window`] and
/// [`crate::compact::model_max_output_tokens`] are the port's transcriptions of
/// the two legacy lookups, so an override (`[1m]`, `CLAUDE_CODE_MAX_OUTPUT_TOKENS`)
/// is honoured. Key position is preserved because the key already exists.
fn with_model_limits(
    model: &str,
    usage: &Value,
    limits: Option<&(Option<u64>, Option<u64>)>,
) -> Value {
    let mut usage = usage.clone();
    let Some(object) = usage.as_object_mut() else {
        return usage;
    };
    let missing_or_zero = |value: Option<&Value>| {
        value.is_none_or(|value| value.as_u64().is_none_or(|number| number == 0))
    };
    if missing_or_zero(object.get("contextWindow")) {
        // No dispatch observation means this caller-provided usage entry has
        // no deployment-scoped limit to apply. Preserve the historical
        // model-catalog fallback for that case. An observed tuple with a
        // missing value is different: it represents unknown or conflicting
        // deployment data and must not be guessed from the model name alone.
        let context_window = match limits {
            Some((context_window, _)) => *context_window,
            None => crate::compact::model_context_window(model)
                .and_then(|value| u64::try_from(value).ok()),
        };
        if let Some(context_window) = context_window {
            object.insert("contextWindow".into(), json!(context_window));
        }
    }
    if missing_or_zero(object.get("maxOutputTokens")) {
        let max_output_tokens = match limits {
            Some((_, max_output_tokens)) => *max_output_tokens,
            None => u64::try_from(crate::compact::model_max_output_tokens(model)).ok(),
        };
        if let Some(max_output_tokens) = max_output_tokens {
            object.insert("maxOutputTokens".into(), json!(max_output_tokens));
        }
    }
    usage
}

#[cfg(test)]
mod result_diagnostics_tests {
    use super::*;

    fn writer(format: OutputFormat) -> OutputWriter {
        let (mut options, _) =
            crate::cli_args::parse_with_explicit(&["codeness".into(), "-p".into()]).unwrap();
        options.output_format = format;
        OutputWriter::new(&options)
    }

    fn stream_frames(events: &[RichEvent], usage: Option<Value>, partial: bool) -> Vec<Value> {
        let mut writer = writer(OutputFormat::StreamJson);
        writer.verbose = true;
        writer.include_partial = partial;
        let mut out = Vec::new();
        let mut tx = OutputTransaction::new(&writer, &mut out);
        for event in events {
            tx.emit_event(event, OutputMetadata::default()).unwrap();
        }
        let turn = ProviderTurn {
            content: vec![ContentBlock::Text("done".into())],
            tool_calls: vec![],
            usage,
            stop_reason: Some("end_turn".into()),
            status: TurnStatus::Completed,
            message_id: Some("final".into()),
        };
        tx.emit_turn(&turn, OutputMetadata::default()).unwrap();
        serde_json::Deserializer::from_slice(&out)
            .into_iter()
            .collect::<serde_json::Result<_>>()
            .unwrap()
    }

    #[test]
    fn stream_json_fallback_discards_usage_and_pending_stop_from_failed_attempt() {
        let events = [
            RichEvent::Start,
            RichEvent::Usage(json!({"input_tokens":12,"output_tokens":1})),
            RichEvent::FirstToken,
            RichEvent::Text("interrupted".into()),
            RichEvent::StopReason("max_tokens".into()),
            RichEvent::StreamingFallback,
        ];
        let usage = json!({"input_tokens":210,"output_tokens":8});
        for partial in [false, true] {
            let frames = stream_frames(&events, Some(usage.clone()), partial);
            let assistant = frames.last().unwrap();
            assert_eq!(assistant["type"], "assistant");
            let message = &assistant["message"];
            assert_eq!(message["content"][0]["text"], "done");
            assert_eq!(message["usage"], usage);
            assert_eq!(message["stop_reason"], "end_turn");
        }
        let frames = stream_frames(&events, None, false);
        assert_eq!(frames[0]["message"]["usage"], Value::Null);
    }

    #[test]
    fn stream_json_assistant_prefers_final_usage_and_preserves_partial_updates() {
        let initial = json!({"input_tokens":12,"output_tokens":1});
        let latest = json!({"input_tokens":12,"output_tokens":5});
        let completed = json!({"input_tokens":12,"output_tokens":8});
        let events = [
            RichEvent::Start,
            RichEvent::Usage(initial.clone()),
            RichEvent::FirstToken,
            RichEvent::Text("done".into()),
            RichEvent::Usage(latest.clone()),
        ];
        let frames = stream_frames(&events, Some(completed.clone()), true);
        assert_eq!(frames[0]["event"]["type"], "message_start");
        assert_eq!(frames[0]["event"]["message"]["usage"], initial);
        assert_eq!(frames[3]["event"]["type"], "message_delta");
        assert_eq!(frames[3]["event"]["usage"], latest);
        let message = &frames.last().unwrap()["message"];
        assert_eq!(message["usage"], completed);
        assert_eq!(message["stop_reason"], Value::Null);

        let frames = stream_frames(&events, None, false);
        assert_eq!(frames[0]["message"]["usage"], latest);
    }

    fn reports() -> RunStats {
        RunStats {
            verification: Some(json!({
                "status": "pending", "reason": "partial",
                "changes": [
                    {"path": "add.py", "version": 1, "status": "passed"},
                    {"path": "new.py", "version": 2, "status": "pending"}
                ],
                "checks": [{
                    "kind": "test", "command": "python check.py", "status": "passed",
                    "reason": "checks_passed", "exit_code": 0,
                    "scope": [{"path": "add.py", "version": 1}]
                }]
            })),
            reasoning: Some(json!({
                "protocol": "openai", "model": "fixture", "source": "cli",
                "requested_effort": "max", "sent_effort": "high", "max_output_tokens": 4096,
                "thinking_budget_tokens": null, "retry_reason": "invalid_value"
            })),
            ..RunStats::default()
        }
    }

    #[test]
    fn absent_reports_are_omitted_and_reports_alone_are_nonempty() {
        let mut stats = RunStats::default();
        assert!(stats.is_empty());
        let mut envelope = json!({});
        stats.merge_into(&mut envelope);
        assert_eq!(envelope, json!({}));
        stats.verification = reports().verification;
        assert!(!stats.is_empty());
        stats.verification = None;
        stats.reasoning = reports().reasoning;
        assert!(!stats.is_empty());
    }

    #[test]
    fn json_blocked_edit_preserves_transport_success_and_structured_answer() {
        let mut writer = writer(OutputFormat::Json).with_run_stats(reports());
        writer.schema = Some(r#"{"type":"object"}"#.into());
        let stats = RunStats {
            verification: Some(json!({"status":"blocked", "reason":"permission_denied",
                "denied_paths":["add.py"], "changes":[], "checks":[]})),
            permission_denials: Some(vec![PermissionDenial {
                tool_name: "Edit".into(),
                tool_use_id: "edit1".into(),
                tool_input: json!({}),
            }]),
            ..RunStats::default()
        };
        let mut out = Vec::new();
        writer
            .write_final_result_with_stats(r#"{"answer":1}"#, &stats, &mut out)
            .unwrap();
        let result: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(result["subtype"], "success");
        assert_eq!(result["is_error"], false);
        assert_eq!(result["permission_denials"][0]["tool_use_id"], "edit1");
        assert_eq!(result["verification"], stats.verification.unwrap());
        assert_eq!(result["reasoning"], reports().reasoning.unwrap());
        assert_eq!(result["structured_output"], json!({"answer": 1}));
        assert_eq!(
            verification_summary(&result["verification"]).unwrap(),
            "Verification: blocked (permission_denied) · denied: add.py"
        );
    }

    #[test]
    fn verbose_json_and_stream_json_attach_reports_only_to_final_result() {
        for format in [OutputFormat::Json, OutputFormat::StreamJson] {
            let mut writer = writer(format);
            writer.verbose = true;
            let mut out = Vec::new();
            let mut tx = OutputTransaction::with_stats(&writer, &mut out, reports());
            let turn = ProviderTurn {
                content: vec![ContentBlock::Text("done".into())],
                tool_calls: vec![],
                usage: None,
                stop_reason: Some("end_turn".into()),
                status: TurnStatus::Completed,
                message_id: Some("turn1".into()),
            };
            tx.emit_turn(&turn, OutputMetadata::default()).unwrap();
            tx.finish_success(&turn).unwrap();
            let frames: Vec<Value> = if format == OutputFormat::Json {
                serde_json::from_slice(&out).unwrap()
            } else {
                serde_json::Deserializer::from_slice(&out)
                    .into_iter()
                    .collect::<serde_json::Result<_>>()
                    .unwrap()
            };
            assert_eq!(frames.len(), 2);
            assert_eq!(frames[0]["type"], "assistant");
            assert!(frames[0].get("verification").is_none());
            assert!(frames[0].get("reasoning").is_none());
            assert_eq!(frames[1]["type"], "result");
            assert_eq!(frames[1]["verification"], reports().verification.unwrap());
            assert_eq!(frames[1]["reasoning"], reports().reasoning.unwrap());
        }
    }

    #[test]
    fn stream_json_failure_keeps_reports_and_error_subtype() {
        let writer = writer(OutputFormat::StreamJson);
        let mut out = Vec::new();
        writer
            .write_failure_with_stats("Reached max turns (2)", &reports(), &mut out)
            .unwrap();
        let result: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(result["subtype"], "error_max_turns");
        assert_eq!(result["is_error"], true);
        assert_eq!(result["verification"], reports().verification.unwrap());
        assert_eq!(result["reasoning"], reports().reasoning.unwrap());
    }

    #[test]
    fn text_uses_stderr_for_the_current_revision_and_wire_values() {
        let writer = writer(OutputFormat::Text);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        writer
            .write_text_result("done", &reports(), &mut out, &mut err)
            .unwrap();
        assert_eq!(out, b"done\n");
        let lines = String::from_utf8(err).unwrap();
        assert_eq!(lines.lines().count(), 2);
        assert!(lines.starts_with("Verification: pending (partial) · add.py@1 passed, new.py@2 pending · python check.py passed [add.py@1]\n"));
        assert!(
            lines.contains("Reasoning: openai fixture · source: cli · requested: max · sent: high")
        );
        assert!(
            lines.contains("max output: 4096 · thinking budget: not sent · retry: invalid_value")
        );
    }

    #[test]
    fn server_default_and_sensitive_fields_are_handled_in_both_formats() {
        let mut stats = reports();
        stats.reasoning = Some(json!({
            "protocol": "openai-responses", "model": "fixture\n\u{1b}[31mBearer private-token",
            "source": "provider_default", "requested_effort": null, "sent_effort": null,
            "thinking_budget_tokens": null, "max_output_tokens": 8192,
            "retry_reason": {"message":"private body"}, "prompt": "private prompt",
            "reasoning_content": "private reasoning", "headers": {"x-key":"private key"}
        }));
        let mut envelope = json!({});
        stats.merge_into(&mut envelope);
        assert_eq!(envelope["reasoning"].get("sent_effort"), Some(&Value::Null));
        let line = reasoning_summary(stats.reasoning.as_ref().unwrap()).unwrap();
        assert!(line.contains("sent: server default"));
        assert_eq!(line.lines().count(), 1);
        assert!(!line.contains('\u{1b}'));
        assert!(!line.contains("private"));
        assert!(!envelope.to_string().contains("private"));
    }
}

#[cfg(test)]
mod model_usage_limit_consensus_tests {
    use super::*;

    const MODEL: &str = "vendor/same-model";

    fn model_usage() -> Map<String, Value> {
        Map::from_iter([(
            MODEL.to_owned(),
            json!({
                "inputTokens": 11,
                "outputTokens": 7,
                "cacheReadInputTokens": 0,
                "cacheCreationInputTokens": 0,
                "webSearchRequests": 0,
                "costUSD": 0.25,
                "contextWindow": 0,
                "maxOutputTokens": 0
            }),
        )])
    }

    fn stats_with_limits(limits: Option<(Option<u64>, Option<u64>)>) -> RunStats {
        RunStats {
            model_usage: Some(model_usage()),
            provider_model_limits: Some(
                limits
                    .into_iter()
                    .map(|limits| (MODEL.to_owned(), limits))
                    .collect(),
            ),
            ..RunStats::default()
        }
    }

    fn envelope(stats: RunStats) -> Value {
        let mut result = json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "result": "done"
        });
        stats.merge_into(&mut result);
        result
    }

    #[test]
    fn result_envelope_emits_matching_gateway_limits_without_internal_fields() {
        let result = envelope(stats_with_limits(Some((Some(65_536), Some(16_384)))));
        let model = &result["modelUsage"][MODEL];
        assert_eq!(model["contextWindow"], 65_536);
        assert_eq!(model["maxOutputTokens"], 16_384);
        assert_eq!(model["inputTokens"], 11);
        assert_eq!(model["outputTokens"], 7);
        assert_eq!(result.as_object().unwrap().len(), 5);
        assert!(!result.to_string().contains("provider_model_limits"));
        assert!(!result.to_string().contains("deployment_origin"));
    }

    #[test]
    fn result_envelope_omits_explicitly_unknown_gateway_limits() {
        let unknown = envelope(stats_with_limits(Some((None, None))));
        let model = &unknown["modelUsage"][MODEL];
        assert_eq!(model["contextWindow"], 0);
        assert_eq!(model["maxOutputTokens"], 0);
        assert_eq!(model["inputTokens"], 11);
        assert_eq!(model["outputTokens"], 7);
        assert_eq!(model.as_object().unwrap().len(), 8);
        assert_eq!(unknown.as_object().unwrap().len(), 5);
        assert!(!unknown.to_string().contains("provider_model_limits"));
        assert!(!unknown.to_string().contains("deployment_origin"));
    }

    #[test]
    fn no_observed_deployment_uses_legacy_model_only_fallback() {
        // Some(empty map) is produced when a caller supplies modelUsage but
        // the current process has not dispatched a provider request. That is
        // lack of an observation, so keep the historical model-only lookup.
        let result = envelope(stats_with_limits(None));
        let model = &result["modelUsage"][MODEL];
        let expected_context = crate::compact::model_context_window(MODEL)
            .and_then(|value| u64::try_from(value).ok())
            .unwrap_or(0);
        let expected_output =
            u64::try_from(crate::compact::model_max_output_tokens(MODEL)).unwrap_or(0);
        assert_eq!(model["contextWindow"], expected_context);
        assert_eq!(model["maxOutputTokens"], expected_output);
        assert_eq!(model["inputTokens"], 11);
        assert_eq!(model["outputTokens"], 7);
    }

    #[test]
    fn partial_observation_does_not_fill_unknown_field_from_model_name() {
        let result = envelope(stats_with_limits(Some((Some(98_765), None))));
        let model = &result["modelUsage"][MODEL];
        assert_eq!(model["contextWindow"], 98_765);
        assert_eq!(model["maxOutputTokens"], 0);
        assert_eq!(model["inputTokens"], 11);
        assert_eq!(model["outputTokens"], 7);
        assert_eq!(result.as_object().unwrap().len(), 5);
        assert!(!result.to_string().contains("provider_model_limits"));
        assert!(!result.to_string().contains("deployment_origin"));
    }
}

fn add_metadata(value: &mut Value, metadata: &OutputMetadata) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    // Legacy envelope order: `session_id` before `uuid`
    // (`queryHelpers.ts:114-115`, `:209-210`).
    if let Some(session_id) = &metadata.session_id {
        object.insert("session_id".into(), Value::String(session_id.clone()));
    }
    if let Some(uuid) = &metadata.uuid {
        object.insert("uuid".into(), Value::String(uuid.clone()));
    }
}

/// Legacy `sdkCompatToolName` (`src/utils/messages/systemInit.ts:23-25`): the
/// wire name was renamed `Task` → `Agent`, but emitting `Agent` in `init`/
/// `result` events broke SDK consumers on a patch-level release, so both
/// messages keep printing `Task` until the next minor. Applied here rather
/// than at every call site so no registry path can forget it.
pub fn sdk_compat_tool_name(name: &str) -> &str {
    if name == AGENT_TOOL_NAME {
        LEGACY_AGENT_TOOL_NAME
    } else {
        name
    }
}

/// The RUNTIME set `getAnthropicApiKeyWithSource().source` can return
/// (`src/utils/auth.ts:209-213`) — this is what legacy actually puts on the
/// wire in `system/init` (`src/utils/messages/systemInit.ts:72`). The
/// `as ApiKeySource` cast there is a lie: `ApiKeySourceSchema`
/// (`coreSchemas.ts:57-59`: user/project/org/temporary/oauth) is DISJOINT from
/// the runtime set, and no legacy execution can ever emit one of its five
/// values on this path (probed 2026-10-15:
/// `.tmp-vim-probe/system-init-oracle2.mts` prints `apiKeySource:
/// "CODENESS_API_KEY"`). Validating against the schema instead of the behavior
/// would make every real run bail, so the builder validates the set the source
/// code can produce. A value outside it is still a bug worth failing closed on.
const API_KEY_SOURCES: [&str; 4] = [
    "CODENESS_API_KEY",
    "apiKeyHelper",
    "/login managed key",
    "none",
];

/// `FastModeStateSchema` (`coreSchemas.ts:1883-1889`).
const FAST_MODE_STATES: [&str; 3] = ["off", "cooldown", "on"];

/// Legacy's headless surface places the four skill commands before its
/// non-skill commands. `context-search` is a regular slash command immediately
/// after `batch`; additional environment-discovered skills remain in `skills`.
pub const HEADLESS_BUNDLED_SKILLS: [&str; 4] = ["update-config", "debug", "simplify", "batch"];

pub const HEADLESS_CONTEXT_SEARCH_COMMAND: &str = "context-search";

pub const HEADLESS_BUILTIN_COMMANDS: [&str; 10] = [
    "compact",
    "context",
    "cost",
    "heapdump",
    "init",
    "pr-comments",
    "release-notes",
    "review",
    "security-review",
    "insights",
];

/// Resolve system/init discovery with the session's explicit command setting.
/// The caller supplies the parsed option rather than relying on process state,
/// since init facts are collected before the slash runtime is installed.
pub fn system_init_discovery_with_disabled_commands(
    project: &Path,
    disable_slash_commands: bool,
) -> SystemInitDiscovery {
    let skills = if disable_slash_commands {
        Vec::new()
    } else {
        crate::skills::bundled_skills()
            .into_iter()
            .filter(|skill| skill.user_invocable && skill.is_enabled_now())
            .map(|skill| skill.name.to_owned())
            .chain(
                crate::skills::discover(&crate::skills::skill_roots(project))
                    .into_iter()
                    .filter(|skill| {
                        skill.metadata.user_invocable
                            && (skill.metadata.has_user_specified_description
                                || skill.metadata.when_to_use.is_some())
                    })
                    .map(|skill| skill.metadata.name),
            )
            .collect()
    };
    let slash_commands = HEADLESS_BUNDLED_SKILLS
        .iter()
        // These names are bundled skills, not regular built-in commands.
        // Respect both --disable-slash-commands and an explicit bundled
        // catalog; leave the independent built-in command list untouched.
        .filter(|name| !disable_slash_commands && crate::skills::bundled_skill(**name).is_some())
        .chain(
            (!disable_slash_commands)
                .then_some(&HEADLESS_CONTEXT_SEARCH_COMMAND)
                .into_iter(),
        )
        .chain(HEADLESS_BUILTIN_COMMANDS.iter())
        .map(|name| (*name).to_owned())
        .collect();
    SystemInitDiscovery {
        skills,
        slash_commands,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemInitDiscovery {
    pub skills: Vec<String>,
    pub slash_commands: Vec<String>,
}

fn bounded_error_entry(error: &str) -> String {
    if error.len() <= MAX_ERROR_ENTRY_BYTES {
        return error.to_owned();
    }
    let mut end = MAX_ERROR_ENTRY_BYTES - ERROR_TRUNCATION_SUFFIX.len();
    while end > 0 && !error.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{ERROR_TRUNCATION_SUFFIX}", &error[..end])
}

/// Assemble the legacy `system/init` payload, key-for-key and in
/// `SDKSystemMessageSchema`'s required set. This is a pure formatter over
/// [`SystemInitInputs`]: it reads no config, no registry and no clock, so the
/// caller (which owns all three) cannot be blamed later for a value it never
/// passed, and this module cannot be blamed for one it invented.
///
/// The result is already the complete NDJSON object — `type`/`subtype` included
/// — so [`OutputWriter::write_message`] serializes it without touching a single
/// key. That is deliberate: legacy's `buildSystemInitMessage` likewise returns
/// a finished `SDKMessage` rather than handing parts to its writer.
///
/// `messaging_socket_path`, the ant-only `feature('UDS_INBOX')` key
/// (`systemInit.ts:88-93`), is not emitted: there is no UDS messaging socket in
/// this tree, and the legacy schema does not require it.
pub fn build_system_init(inputs: &SystemInitInputs<'_>) -> Result<StructuredMessage> {
    if !API_KEY_SOURCES.contains(&inputs.api_key_source) {
        bail!(
            "system/init apiKeySource must be one of {} (got {:?})",
            API_KEY_SOURCES.join(", "),
            inputs.api_key_source,
        );
    }
    if inputs
        .fast_mode_state
        .is_some_and(|state| !FAST_MODE_STATES.contains(&state))
    {
        bail!(
            "system/init fast_mode_state must be one of {} (got {:?})",
            FAST_MODE_STATES.join(", "),
            inputs.fast_mode_state.unwrap_or_default(),
        );
    }
    if inputs.session_id.is_empty() {
        bail!("system/init requires a session_id");
    }
    if inputs.uuid.is_empty() {
        bail!("system/init requires a uuid");
    }

    let mut fields = Map::new();
    fields.insert("type".into(), json!("system"));
    fields.insert("subtype".into(), json!("init"));
    // `agents`/`betas` are `.optional()` in the schema. Legacy always assigns
    // `agents` (`systemInit.ts:76`), so that key is always emitted. `betas` is
    // `getSdkBetas()`, which is `undefined` whenever the filtered `--betas`
    // list is empty (`betas.ts:64-72,88`); assigning `undefined` keeps the key
    // out of `JSON.stringify`, so `None` must emit no key at all rather than
    // `[]` (PROTO-010 measured the redundant empty array).
    fields.insert(
        "agents".into(),
        Value::Array(inputs.agents.iter().cloned().map(Value::String).collect()),
    );
    fields.insert("apiKeySource".into(), json!(inputs.api_key_source));
    if let Some(betas) = inputs.betas {
        fields.insert(
            "betas".into(),
            Value::Array(betas.iter().cloned().map(Value::String).collect()),
        );
    }
    fields.insert(
        "claude_code_version".into(),
        json!(inputs.claude_code_version),
    );
    fields.insert("cwd".into(), json!(inputs.cwd));
    fields.insert(
        "tools".into(),
        Value::Array(
            inputs
                .tools
                .iter()
                .map(|name| Value::String(sdk_compat_tool_name(name).to_owned()))
                .collect(),
        ),
    );
    fields.insert(
        "mcp_servers".into(),
        Value::Array(
            inputs
                .mcp_servers
                .iter()
                .map(|server| {
                    let mut entry = Map::new();
                    entry.insert("name".into(), json!(server.name));
                    entry.insert("status".into(), json!(server.status));
                    Value::Object(entry)
                })
                .collect(),
        ),
    );
    fields.insert("model".into(), json!(inputs.model));
    fields.insert(
        "permissionMode".into(),
        json!(inputs.permission_mode.as_str()),
    );
    fields.insert(
        "slash_commands".into(),
        Value::Array(
            inputs
                .slash_commands
                .iter()
                .cloned()
                .map(Value::String)
                .collect(),
        ),
    );
    fields.insert("output_style".into(), json!(inputs.output_style));
    fields.insert(
        "skills".into(),
        Value::Array(inputs.skills.iter().cloned().map(Value::String).collect()),
    );
    fields.insert(
        "plugins".into(),
        Value::Array(
            inputs
                .plugins
                .iter()
                .map(|plugin| {
                    let mut entry = Map::new();
                    entry.insert("name".into(), json!(plugin.name));
                    entry.insert("path".into(), json!(plugin.path));
                    // `source` is `.optional()` in the schema; legacy maps it
                    // straight through, so an absent one serializes as `null`
                    // only when the caller had no value — never an empty string.
                    entry.insert(
                        "source".into(),
                        match plugin.source {
                            Some(source) => Value::String(source.to_owned()),
                            None => Value::Null,
                        },
                    );
                    Value::Object(entry)
                })
                .collect(),
        ),
    );
    if let Some(state) = inputs.fast_mode_state {
        fields.insert("fast_mode_state".into(), json!(state));
    }
    fields.insert("uuid".into(), json!(inputs.uuid));
    fields.insert("session_id".into(), json!(inputs.session_id));
    Ok(StructuredMessage::Init(fields))
}

/// Reject malformed progress frames before any byte is written. An empty
/// identifier or a non-finite elapsed time would make the NDJSON envelope
/// unusable for SDK consumers, so the write fails closed instead.
fn validate_tool_progress(frame: &ToolProgressFrame) -> Result<()> {
    if frame.tool_use_id.is_empty() {
        bail!("tool_progress requires a tool_use_id");
    }
    if frame.tool_name.is_empty() {
        bail!("tool_progress requires a tool_name");
    }
    if !frame.elapsed_time_seconds.is_finite() || frame.elapsed_time_seconds < 0.0 {
        bail!("tool_progress requires a non-negative finite elapsed_time_seconds");
    }
    if frame.task_id.as_deref().is_some_and(str::is_empty) {
        bail!("tool_progress task_id must not be empty");
    }
    Ok(())
}

fn validate_content_block(block: &Value, tool_result: bool) -> Result<()> {
    let kind = block
        .get("type")
        .and_then(Value::as_str)
        .context("content block requires type")?;
    if tool_result {
        if kind != "tool_result"
            || block
                .get("tool_use_id")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
            || block
                .get("is_error")
                .is_some_and(|value| !value.is_boolean())
            || block.get("content").is_none()
        {
            bail!("tool_result requires tool_use_id, content, and boolean is_error when present");
        }
        return Ok(());
    }
    match kind {
        "text" if block.get("text").and_then(Value::as_str).is_some() => Ok(()),
        "thinking" if block.get("thinking").and_then(Value::as_str).is_some() => Ok(()),
        "redacted_thinking" if block.get("data").and_then(Value::as_str).is_some() => Ok(()),
        "tool_use"
            if block
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| !id.is_empty())
                && block.get("name").and_then(Value::as_str).is_some()
                && block.get("input").is_some() =>
        {
            Ok(())
        }
        _ => bail!("unsupported or malformed assistant content block: {kind}"),
    }
}

fn validate_user_content_block(block: &Value) -> Result<()> {
    if block.get("type").and_then(Value::as_str) == Some("tool_result") {
        validate_content_block(block, true)
    } else {
        validate_content_block(block, false)
    }
}

fn reject_external_refs(value: &Value) -> Result<()> {
    match value {
        Value::Object(object) => {
            if let Some(reference) = object.get("$ref").and_then(Value::as_str)
                && !reference.starts_with('#')
            {
                bail!("external JSON Schema references are unavailable: {reference}");
            }
            for nested in object.values() {
                reject_external_refs(nested)?;
            }
        }
        Value::Array(items) => {
            for nested in items {
                reject_external_refs(nested)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn write_ndjson(out: &mut impl Write, value: &Value) -> Result<()> {
    let encoded = crate::json::stringify_js(value)
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");
    writeln!(out, "{encoded}")?;
    Ok(())
}

#[cfg(test)]
mod system_init_skill_command_tests {
    use super::*;
    use std::sync::Mutex;

    static CATALOG_TEST_LOCK: Mutex<()> = Mutex::new(());

    struct SlashRuntimeGuard(crate::commands::SlashRuntime);

    impl SlashRuntimeGuard {
        fn new(disabled: bool) -> Self {
            Self(crate::commands::install_slash_runtime(
                crate::commands::SlashRuntime {
                    disable_slash_commands: disabled,
                    ..crate::commands::SlashRuntime::default()
                },
            ))
        }
    }

    impl Drop for SlashRuntimeGuard {
        fn drop(&mut self) {
            crate::commands::install_slash_runtime(self.0.clone());
        }
    }

    struct BundledCatalogReset;

    impl Drop for BundledCatalogReset {
        fn drop(&mut self) {
            crate::skills::install_bundled_skill_catalog(None).unwrap();
        }
    }

    fn with_slash_commands_disabled(disabled: bool, f: impl FnOnce()) {
        let _runtime = SlashRuntimeGuard::new(disabled);
        f();
    }

    fn assert_builtin_commands_remain(discovery: &SystemInitDiscovery) {
        for name in HEADLESS_BUILTIN_COMMANDS {
            assert!(
                discovery
                    .slash_commands
                    .iter()
                    .any(|entry| entry.as_str() == name),
                "{name}"
            );
        }
    }

    #[test]
    fn disabled_mode_omits_bundled_skills_but_keeps_regular_slash_commands() {
        let _serial = CATALOG_TEST_LOCK.lock().unwrap();
        crate::skills::install_bundled_skill_catalog(None).unwrap();
        let _reset_catalog = BundledCatalogReset;
        let project = tempfile::tempdir().unwrap();
        let discovery = system_init_discovery_with_disabled_commands(project.path(), true);
        assert!(discovery.skills.is_empty());
        for name in HEADLESS_BUNDLED_SKILLS {
            assert!(
                !discovery
                    .slash_commands
                    .iter()
                    .any(|entry| entry.as_str() == name),
                "{name}"
            );
        }
        assert!(
            !discovery
                .slash_commands
                .iter()
                .any(|entry| entry.as_str() == HEADLESS_CONTEXT_SEARCH_COMMAND)
        );
        assert_builtin_commands_remain(&discovery);
    }

    #[test]
    fn explicit_bundled_catalog_exclusions_are_not_advertised_as_slash_commands() {
        let _serial = CATALOG_TEST_LOCK.lock().unwrap();
        let _reset_catalog = BundledCatalogReset;
        let temp = tempfile::tempdir().unwrap();
        let catalog = temp.path().join("bundled-skills.json");
        std::fs::write(&catalog, "[]").unwrap();
        crate::skills::install_bundled_skill_catalog(Some(&catalog)).unwrap();
        let project = tempfile::tempdir().unwrap();
        with_slash_commands_disabled(false, || {
            let discovery = system_init_discovery_with_disabled_commands(project.path(), false);
            for name in HEADLESS_BUNDLED_SKILLS {
                assert!(
                    !discovery
                        .slash_commands
                        .iter()
                        .any(|entry| entry.as_str() == name),
                    "{name}"
                );
            }
            assert!(
                discovery
                    .slash_commands
                    .iter()
                    .any(|entry| entry.as_str() == HEADLESS_CONTEXT_SEARCH_COMMAND)
            );
            assert_builtin_commands_remain(&discovery);
        });
    }

    #[test]
    fn context_search_is_a_regular_headless_command_not_a_bundled_skill() {
        let _serial = CATALOG_TEST_LOCK.lock().unwrap();
        crate::skills::install_bundled_skill_catalog(None).unwrap();
        let _reset_catalog = BundledCatalogReset;
        let project = tempfile::tempdir().unwrap();
        let discovery = system_init_discovery_with_disabled_commands(project.path(), false);

        assert!(!HEADLESS_BUNDLED_SKILLS.contains(&HEADLESS_CONTEXT_SEARCH_COMMAND));
        assert!(
            discovery
                .slash_commands
                .iter()
                .any(|entry| entry.as_str() == HEADLESS_CONTEXT_SEARCH_COMMAND)
        );
    }
}
