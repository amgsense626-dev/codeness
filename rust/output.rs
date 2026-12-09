use std::cell::RefCell;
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
            .map(|tool| tool.definition())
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
        Some("user" | "message") => prompt_from_envelope(value).map(StreamInput::Prompt),
        Some("assistant") => Ok(StreamInput::Assistant(value.clone())),
        Some("system") => Ok(StreamInput::System),
        Some("control_response") => Ok(StreamInput::ControlResponse(value.clone())),
        Some("keep_alive" | "ping" | "update_environment_variables") => Ok(StreamInput::Ignore),
        Some(_) => bail!("unsupported stream-json input type"),
        None => prompt_from_envelope(value).map(StreamInput::Prompt),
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
    if let Some(block) = content.as_object() {
        if block.get("type").and_then(Value::as_str) == Some("text") {
            return block
                .get("text")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .context("stream-json text block requires text");
        }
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
        .take_while(|character| character.is_ascii_digit())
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
    let remote = remote.is_some_and(|value| crate::config::is_env_truthy(value));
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
    /// Legacy `permission_denials: this.permissionDenials`, pushed for every
    /// non-`allow` decision (`QueryEngine.ts:261-268`). `None` omits the field
    /// because the caller has no denial list to hand over; `Some(vec![])` is the
    /// affirmative "the run denied nothing" that legacy emits.
    pub permission_denials: Option<Vec<PermissionDenial>>,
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
            for (model, usage) in accounting.models {
                object.insert(model, usage.to_legacy_json());
            }
            self.model_usage = Some(object);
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
            // Legacy's `getModelUsage()` reports the model's own limits
            // (`cost-tracker.ts:272-274`). The transport records token counts but
            // leaves `contextWindow`/`maxOutputTokens` at 0 (`api.rs:1097-1113`),
            // so fill them here from the same model table legacy reads.
            let mut models = Map::new();
            for (model, usage) in value {
                models.insert(model.clone(), with_model_limits(usage, model));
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
            && self.session_id.is_none()
            && self.fast_mode_state.is_none()
            && self.uuid.is_none()
    }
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
            RichEvent::Reasoning(_) => {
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
            // Legacy has no `stream_event` for a fallback: it is an
            // `options.onStreamingFallback` callback (`api.rs:814-818`), used to
            // discard the failed attempt's streaming tool batch, not a frame.
            RichEvent::StreamingFallback => {}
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
    sink: Option<std::sync::Mutex<Box<dyn Write>>>,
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
    partial: RefCell<PartialStreamState>,
    /// Per-turn bookkeeping for the assistant frame's API-message payload.
    ///
    /// Legacy builds the streamed assistant message at `content_block_stop`
    /// from the `message_start` skeleton, so the frame it forwards carries the
    /// message_start `usage` and a `null` `stop_reason`; the final values are
    /// only written back afterwards (`src/services/api/claude.ts:2367-2386`),
    /// after the frame has already been yielded. Rust emits the turn once it is
    /// complete, so the writer records what the stream revealed first and uses
    /// it when [`Self::assistant_api_message`] is built.
    ///
    /// `RefCell` for the same reason as [`Self::partial`]: every writer method
    /// takes `&self` and this is per-stream state, not configuration.
    turn_frame: RefCell<TurnFrameState>,
}

/// The `message_start` facts legacy's assistant frame was built from.
#[derive(Default)]
struct TurnFrameState {
    /// A streamed attempt started, so the frame is the message_start skeleton.
    streamed: bool,
    /// The first `usage` the attempt reported (Anthropic's `message_start`).
    message_start_usage: Option<Value>,
}

impl TurnFrameState {
    /// Fold one forwarded provider event into this attempt's frame state.
    fn observe(&mut self, event: &RichEvent) {
        match event {
            // One per provider attempt (`api.rs:4499-4501`).
            RichEvent::Start => {
                self.streamed = true;
                self.message_start_usage = None;
            }
            // The stream failed and the retry is non-streaming: legacy's
            // fallback yields a message built from the complete response, so
            // the final turn values are the right source again.
            RichEvent::StreamingFallback => {
                self.streamed = false;
                self.message_start_usage = None;
            }
            // `message_start.message.usage` arrives before any content; the
            // later `message_delta` usage must not replace it for this frame.
            RichEvent::Usage(usage) if self.streamed && self.message_start_usage.is_none() => {
                self.message_start_usage = Some(usage.clone());
            }
            _ => {}
        }
    }

    /// The `(usage, stop_reason)` pair the assistant API message reports, and
    /// reset for the next turn.
    fn take(&mut self, turn: &ProviderTurn) -> (Option<Value>, Option<String>) {
        let values = if self.streamed {
            (self.message_start_usage.take(), None)
        } else {
            (turn.usage.clone(), turn.stop_reason.clone())
        };
        *self = Self::default();
        values
    }
}

/// One borrowed writer over the process stdout or an installed
/// [`OutputWriter`] sink. See [`OutputWriter::output_handle`].
pub enum OutputHandle<'a> {
    Stdout(io::StdoutLock<'static>),
    Sink(&'a std::sync::Mutex<Box<dyn Write>>),
}

impl Write for OutputHandle<'_> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        match self {
            OutputHandle::Stdout(lock) => lock.write(buffer),
            OutputHandle::Sink(mutex) => mutex
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .write(buffer),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            OutputHandle::Stdout(lock) => lock.flush(),
            OutputHandle::Sink(mutex) => mutex
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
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
            partial: RefCell::new(PartialStreamState::default()),
            turn_frame: RefCell::new(TurnFrameState::default()),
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
    pub fn with_sink(mut self, sink: Box<dyn Write>) -> Self {
        self.install_sink(sink);
        self
    }

    /// [`Self::with_sink`] for a writer that is already borrowed.
    pub fn install_sink(&mut self, sink: Box<dyn Write>) {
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
        // Recorded regardless of `--include-partial-messages`: the assistant
        // frame carries the message_start skeleton either way, and legacy
        // forwards it with or without the partial family.
        self.turn_frame.borrow_mut().observe(event);
        let boundary: Vec<Value> = if self.include_partial {
            self.partial.borrow_mut().pre_frames(event)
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
            RichEvent::Reasoning(text) if self.include_partial => self.write_stream_frame(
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
            let mut state = self.partial.borrow_mut();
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
    /// A streamed attempt reports the `message_start` usage and `null`
    /// stop_reason for this frame; a non-streaming or fallback turn reports its
    /// final values. See [`TurnFrameState`].
    fn assistant_api_message(
        &self,
        turn: &ProviderTurn,
        content: &[Value],
        model: Option<&str>,
    ) -> Value {
        let (usage, stop_reason) = self.turn_frame.borrow_mut().take(turn);
        let mut message = Map::new();
        message.insert(
            "id".into(),
            turn.message_id
                .clone()
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        message.insert("type".into(), json!("message"));
        message.insert("role".into(), json!("assistant"));
        message.insert("model".into(), json!(model));
        message.insert("content".into(), Value::Array(content.to_vec()));
        message.insert(
            "stop_reason".into(),
            stop_reason.map(Value::String).unwrap_or(Value::Null),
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
            if merged.permission_denials.is_none() {
                merged.permission_denials = base.permission_denials;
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
        if merged.duration_ms.is_none() {
            if let Some(started) = self.run_started {
                merged.duration_ms = Some(started.elapsed().as_millis() as u64);
            }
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

    fn write_result_to_with_stats(
        &self,
        answer: &str,
        stats: &RunStats,
        out: &mut impl Write,
    ) -> Result<()> {
        match self.format {
            OutputFormat::Text => {
                // Validate before writing even a single byte; text may not
                // report a successful answer when structured output was invalid.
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
            }
            OutputFormat::Json | OutputFormat::StreamJson => {
                write_ndjson(out, &self.result_envelope(answer, stats)?)?;
            }
        }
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
fn with_model_limits(usage: &Value, model: &str) -> Value {
    let mut usage = usage.clone();
    let Some(object) = usage.as_object_mut() else {
        return usage;
    };
    let missing_or_zero = |value: Option<&Value>| {
        value.is_none_or(|value| value.as_u64().is_none_or(|number| number == 0))
    };
    if missing_or_zero(object.get("contextWindow")) {
        object.insert(
            "contextWindow".into(),
            json!(crate::compact::model_context_window(model)),
        );
    }
    if missing_or_zero(object.get("maxOutputTokens")) {
        object.insert(
            "maxOutputTokens".into(),
            json!(crate::compact::model_max_output_tokens(model)),
        );
    }
    usage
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
/// "DOGE_API_KEY"`). Validating against the schema instead of the behavior
/// would make every real run bail, so the builder validates the set the source
/// code can produce. A value outside it is still a bug worth failing closed on.
const API_KEY_SOURCES: [&str; 4] = ["DOGE_API_KEY", "apiKeyHelper", "/login managed key", "none"];

/// `FastModeStateSchema` (`coreSchemas.ts:1883-1889`).
const FAST_MODE_STATES: [&str; 3] = ["off", "cooldown", "on"];

/// Legacy's headless surface places the five skill commands before its
/// non-skill builtin commands. `context-search` sits immediately after `batch`;
/// additional environment-discovered skills remain in the `skills` array.
pub const HEADLESS_BUNDLED_SKILLS: [&str; 5] = [
    "update-config",
    "debug",
    "simplify",
    "batch",
    "context-search",
];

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

/// Resolve the system/init discovery fields against the live environment.
/// Skill roots deliberately come from `skills::skill_roots`, not from a
/// fixture-specific list, so a fixture HOME cannot manufacture omissions.
pub fn system_init_discovery(project: &Path) -> SystemInitDiscovery {
    let skills = crate::skills::bundled_skills()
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
        .collect();
    let slash_commands = HEADLESS_BUNDLED_SKILLS
        .iter()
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

#[cfg(test)]
static INIT_DISCOVERY_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
struct InitDiscoveryEnv {
    previous: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

#[cfg(test)]
impl InitDiscoveryEnv {
    fn isolated(home: &Path) -> Self {
        const VARIABLES: [&str; 5] = [
            "HOME",
            "USERPROFILE",
            "CODENESS_CONFIG_DIR",
            "CLAUDE_CONFIG_DIR",
            "CLAUDE_CODE_DISABLE_POLICY_SKILLS",
        ];
        let previous = VARIABLES
            .iter()
            .map(|name| (*name, std::env::var_os(name)))
            .collect();
        unsafe {
            std::env::set_var("HOME", home);
            std::env::set_var("USERPROFILE", home);
            std::env::set_var("CODENESS_CONFIG_DIR", home.join(".codeness"));
            std::env::set_var("CLAUDE_CONFIG_DIR", home.join(".doge"));
            std::env::remove_var("CLAUDE_CODE_DISABLE_POLICY_SKILLS");
        }
        Self { previous }
    }
}

#[cfg(test)]
impl Drop for InitDiscoveryEnv {
    fn drop(&mut self) {
        for (name, value) in self.previous.drain(..) {
            unsafe {
                if let Some(value) = value {
                    std::env::set_var(name, value);
                } else {
                    std::env::remove_var(name);
                }
            }
        }
    }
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
            if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
                if !reference.starts_with('#') {
                    bail!("external JSON Schema references are unavailable: {reference}");
                }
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
mod tests {
    use super::*;
    use clap::Parser;

    fn writer(args: &[&str]) -> OutputWriter {
        let options =
            Options::try_parse_from(std::iter::once("codeness").chain(args.iter().copied()))
                .unwrap();
        OutputWriter::new(&options)
    }

    #[test]
    fn interactive_text_renderer_is_opt_in_and_does_not_change_structured_results() {
        fn render_text(_text: &str, out: &mut dyn Write) -> io::Result<()> {
            writeln!(out, "rendered answer")
        }

        let answer = "# 中文\n\n```text\n你好\n```";
        let mut plain = Vec::new();
        writer(&[]).write_to(answer, &mut plain).unwrap();
        assert_eq!(String::from_utf8(plain).unwrap(), format!("{answer}\n"));

        let mut interactive = writer(&[]);
        interactive.set_text_renderer(render_text);
        let mut rendered = Vec::new();
        interactive.write_to(answer, &mut rendered).unwrap();
        assert_eq!(rendered, b"rendered answer\n");

        for format in ["json", "stream-json"] {
            let mut wire = writer(&["--output-format", format]);
            wire.set_text_renderer(render_text);
            let mut encoded = Vec::new();
            wire.write_to(answer, &mut encoded).unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&encoded).unwrap()["result"],
                answer
            );
        }

        let mut structured = writer(&["--json-schema", r#"{"type":"object"}"#]);
        structured.set_text_renderer(render_text);
        let mut encoded = Vec::new();
        structured.write_to("{}", &mut encoded).unwrap();
        assert_eq!(encoded, b"{}\n");
    }

    /// A `Write` whose bytes stay inspectable after the writer is consumed;
    /// the `--sdk-url` sink contract needs that because `with_sink` takes the
    /// writer by value.
    #[derive(Clone, Default)]
    struct SharedBytes(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl SharedBytes {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    impl Write for SharedBytes {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// `with_sink` redirects every `write_*_stdout` helper, including the
    /// terminal result, to the installed writer. This is the seam
    /// `main.rs::run_sdk_remote` uses to send the SDK message stream over the
    /// WebSocket instead of the local stdout.
    #[test]
    fn installed_sink_receives_the_stdout_family() {
        let sink = SharedBytes::default();
        let writer = writer(&["--output-format", "stream-json", "--verbose"])
            .with_sink(Box::new(sink.clone()));

        writer.write_answer("hello").unwrap();
        writer
            .write_message_stdout(&StructuredMessage::User {
                content: vec![json!({"type": "text", "text": "replay"})],
                metadata: OutputMetadata::default(),
            })
            .unwrap();
        writer.write_failure_stdout("boom").unwrap();

        let lines: Vec<Value> = sink
            .text()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 3, "{}", sink.text());
        assert_eq!(lines[0]["type"], "result");
        assert_eq!(lines[0]["result"], "hello");
        assert_eq!(lines[1]["type"], "user");
        assert_eq!(lines[1]["message"]["content"][0]["text"], "replay");
        assert_eq!(lines[2]["type"], "result");
        assert_eq!(lines[2]["is_error"], true);
    }

    /// The raw-envelope escape hatch (`tool_use_summary`) writes through the
    /// same `OutputTransaction` output, so it can neither bypass the SDK sink
    /// nor take a second lock on it.
    #[test]
    fn output_transaction_raw_value_uses_the_transaction_output() {
        let writer = writer(&["--output-format", "stream-json", "--verbose"]);
        let mut bytes = Vec::new();
        let mut transaction = OutputTransaction::new(&writer, &mut bytes);
        transaction
            .emit_raw_value(&json!({"type": "tool_use_summary", "summary": "s"}))
            .unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.ends_with('\n'), "one NDJSON line: {text}");
        let value: Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(value["type"], "tool_use_summary");
        assert_eq!(value["summary"], "s");
    }

    #[test]
    fn output_transaction_emits_one_terminal_result_after_real_partial_and_turn() {
        let writer = writer(&[
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
        ]);
        let turn = ProviderTurn {
            message_id: None,
            content: vec![
                ContentBlock::Reasoning("thinking".into()),
                ContentBlock::Text("ok".into()),
            ],
            tool_calls: vec![],
            usage: None,
            stop_reason: Some("end_turn".into()),
            status: TurnStatus::Completed,
        };
        let mut bytes = Vec::new();
        let mut transaction = OutputTransaction::new(&writer, &mut bytes);
        transaction
            .emit_event(&RichEvent::Text("ok".into()), OutputMetadata::default())
            .unwrap();
        transaction
            .emit_turn(&turn, OutputMetadata::default())
            .unwrap();
        transaction.finish_success(&turn).unwrap();
        assert!(transaction.terminal_attempted());
        assert!(transaction.finish_success(&turn).is_err());
        let lines: Vec<Value> = String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["type"], "stream_event");
        assert_eq!(lines[1]["message"]["content"][0]["thinking"], "thinking");
        assert_eq!(lines[2]["subtype"], "success");
    }

    /// `isNotEmptyMessage` (`src/utils/messages.ts:689-720`) on the streaming
    /// writer: a single `(no content)` / interrupt / blank text block produces
    /// no line at all, a real message still streams, and a shape the predicate
    /// keeps unconditionally (multi-block, non-text) is untouched.
    #[test]
    fn stream_json_drops_empty_assistant_messages() {
        let writer = writer(&["--output-format", "stream-json", "--verbose"]);
        let mut bytes = Vec::new();
        let metadata = OutputMetadata::default();
        for text in [
            crate::tool_pairing::NO_CONTENT_MESSAGE,
            crate::bridge_init::INTERRUPT_MESSAGE_FOR_TOOL_USE,
            "  \n\t",
        ] {
            writer
                .write_message(
                    &StructuredMessage::Assistant {
                        content: vec![json!({"type": "text", "text": text})],
                        metadata: metadata.clone(),
                    },
                    &mut bytes,
                )
                .unwrap();
            assert!(
                !writer.message_is_not_empty(&StructuredMessage::Assistant {
                    content: vec![json!({"type": "text", "text": text})],
                    metadata: metadata.clone(),
                }),
                "{text:?} must be suppressed"
            );
        }
        assert!(bytes.is_empty(), "{}", String::from_utf8_lossy(&bytes));
        // A single non-text block and a multi-block message both stream.
        for content in [
            vec![json!({"type": "tool_use", "id": "t", "name": "Bash", "input": {}})],
            vec![
                json!({"type": "text", "text": "(no content)"}),
                json!({"type": "text", "text": "tail"}),
            ],
        ] {
            writer
                .write_message(
                    &StructuredMessage::Assistant {
                        content,
                        metadata: metadata.clone(),
                    },
                    &mut bytes,
                )
                .unwrap();
        }
        let lines: Vec<Value> = String::from_utf8_lossy(&bytes)
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 2, "{}", String::from_utf8_lossy(&bytes));
        assert_eq!(lines[0]["message"]["content"][0]["type"], "tool_use");
        assert_eq!(lines[1]["message"]["content"][1]["text"], "tail");
        // A user message carrying the interrupt marker is a real message
        // (legacy's generator has no gate on the user arm).
        let mut bytes = Vec::new();
        writer
            .write_message(
                &StructuredMessage::User {
                    content: vec![json!({
                        "type": "text",
                        "text": crate::bridge_init::INTERRUPT_MESSAGE_FOR_TOOL_USE,
                    })],
                    metadata,
                },
                &mut bytes,
            )
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&bytes).lines().count(),
            1,
            "{}",
            String::from_utf8_lossy(&bytes)
        );
    }

    /// The same gate reaches the non-streaming turn writer, so an empty turn
    /// writes nothing while a real turn keeps its one line.
    #[test]
    fn write_turn_message_drops_a_no_content_turn() {
        let writer = writer(&["--output-format", "stream-json", "--verbose"]);
        let mut bytes = Vec::new();
        for text in [
            crate::tool_pairing::NO_CONTENT_MESSAGE,
            crate::bridge_init::INTERRUPT_MESSAGE_FOR_TOOL_USE,
        ] {
            let mut turn = completed_text_turn();
            turn.content = vec![ContentBlock::Text(text.into())];
            writer
                .write_turn_message(&turn, OutputMetadata::default(), &mut bytes)
                .unwrap();
        }
        assert!(bytes.is_empty(), "{}", String::from_utf8_lossy(&bytes));
        let turn = completed_text_turn();
        writer
            .write_turn_message(&turn, OutputMetadata::default(), &mut bytes)
            .unwrap();
        let lines: Vec<Value> = String::from_utf8_lossy(&bytes)
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["message"]["content"][0]["text"], "answer");
    }

    /// The `json` + verbose accumulator applies the same gate, so a suppressed
    /// message never joins the terminal array on either entry point
    /// (`emit_turn` and `emit_message`).
    #[test]
    fn json_verbose_array_skips_empty_assistant_messages() {
        let writer = writer(&["--output-format", "json", "--verbose"]);
        let mut bytes = Vec::new();
        let mut transaction = OutputTransaction::new(&writer, &mut bytes);
        let mut empty = completed_text_turn();
        empty.content = vec![ContentBlock::Text(
            crate::tool_pairing::NO_CONTENT_MESSAGE.into(),
        )];
        transaction
            .emit_turn(&empty, OutputMetadata::default())
            .unwrap();
        transaction
            .emit_message(&StructuredMessage::Assistant {
                content: vec![json!({
                    "type": "text",
                    "text": crate::bridge_init::INTERRUPT_MESSAGE_FOR_TOOL_USE,
                })],
                metadata: OutputMetadata::default(),
            })
            .unwrap();
        // The user arm is not gated, so its message stays in the array.
        transaction
            .emit_message(&StructuredMessage::User {
                content: vec![json!({"type": "text", "text": "tool output"})],
                metadata: OutputMetadata::default(),
            })
            .unwrap();
        let real = completed_text_turn();
        transaction
            .emit_turn(&real, OutputMetadata::default())
            .unwrap();
        transaction.finish_success(&real).unwrap();
        let text = String::from_utf8(bytes).unwrap();
        let array: Vec<Value> = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(array.len(), 3, "{text}");
        // The gate is what this test pins: no assistant row may carry either
        // legacy sentinel, and the real turn still emits. Row order is left to
        // the turn/transaction contract (`emit_turn` writes its user half
        // first), so the assertions are on the set of rows, not their indices.
        let assistant_texts: Vec<&str> = array
            .iter()
            .filter(|row| row["type"] == "assistant")
            .filter_map(|row| row["message"]["content"][0]["text"].as_str())
            .collect();
        assert!(
            !assistant_texts.contains(&crate::tool_pairing::NO_CONTENT_MESSAGE),
            "{text}"
        );
        assert!(
            !assistant_texts.contains(&crate::bridge_init::INTERRUPT_MESSAGE_FOR_TOOL_USE),
            "{text}"
        );
        assert!(assistant_texts.contains(&"answer"), "{text}");
        assert!(
            array.iter().any(|row| row["type"] == "user"
                && row["message"]["content"][0]["text"] == "tool output"),
            "the user arm is not gated: {text}"
        );
        assert_eq!(array[array.len() - 1]["type"], "result");
    }

    /// The plain text result path is not a message surface, so the gate cannot
    /// touch it.
    #[test]
    fn text_output_is_unaffected_by_the_empty_message_gate() {
        let sink = SharedBytes::default();
        let writer = writer(&["--output-format", "text"]).with_sink(Box::new(sink.clone()));
        writer.write_answer("hello").unwrap();
        assert_eq!(sink.text(), "hello\n");
    }

    fn completed_text_turn() -> ProviderTurn {
        ProviderTurn {
            message_id: None,
            content: vec![ContentBlock::Text("answer".into())],
            tool_calls: vec![],
            usage: None,
            stop_reason: Some("end_turn".into()),
            status: TurnStatus::Completed,
        }
    }

    #[test]
    fn stream_json_without_verbose_emits_no_per_message_lines() {
        // Legacy `src/cli/print.ts:884-885`: on the print path, per-message
        // lines go out only in verbose mode. The terminal result envelope is a separate path
        // and is not gated by verbose.
        let writer = writer(&["--print", "--output-format", "stream-json"]);
        assert!(!writer.verbose());
        let turn = completed_text_turn();
        let mut bytes = Vec::new();
        writer
            .write_turn_message(&turn, OutputMetadata::default(), &mut bytes)
            .unwrap();
        writer
            .write_message(
                &StructuredMessage::User {
                    content: vec![json!({"type": "text", "text": "tool output"})],
                    metadata: OutputMetadata::default(),
                },
                &mut bytes,
            )
            .unwrap();
        writer
            .write_rich_event(
                &RichEvent::Complete(turn.clone()),
                OutputMetadata::default(),
                &mut bytes,
            )
            .unwrap();
        assert!(bytes.is_empty());
        writer.write_final_result("answer", &mut bytes).unwrap();
        let line: Value =
            serde_json::from_str(String::from_utf8(bytes).unwrap().trim_end()).unwrap();
        assert_eq!(line["type"], "result");
        assert_eq!(line["subtype"], "success");
    }

    #[test]
    fn stream_input_without_verbose_still_emits_per_message_lines() {
        // The stream-input / SDK path has no verbose gate: without `--print`
        // every message line goes out, verbose or not (pinned end-to-end by
        // `tests/integration_main.rs` `stream_input_envelope`).
        let writer = writer(&["--output-format", "stream-json"]);
        assert!(!writer.verbose());
        let turn = completed_text_turn();
        let mut bytes = Vec::new();
        writer
            .write_turn_message(&turn, OutputMetadata::default(), &mut bytes)
            .unwrap();
        let lines: Vec<Value> = String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["type"], "assistant");
    }

    #[test]
    fn stream_json_with_verbose_emits_per_message_lines() {
        // The verbose half of the same gate (`print.ts:884-885`): one line
        // per message, in emission order.
        let writer = writer(&["--output-format", "stream-json", "--verbose"]);
        assert!(writer.verbose());
        let turn = completed_text_turn();
        let mut bytes = Vec::new();
        writer
            .write_turn_message(&turn, OutputMetadata::default(), &mut bytes)
            .unwrap();
        let lines: Vec<Value> = String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["type"], "assistant");
        assert_eq!(lines[0]["message"]["content"][0]["text"], "answer");
    }

    #[test]
    fn json_verbose_prints_the_full_message_array() {
        // Legacy `src/cli/print.ts:851` + `:922-924`: `json` + verbose
        // accumulates every message and prints the array (result last)
        // instead of only the final result message.
        let writer = writer(&["--output-format", "json", "--verbose"]);
        let turn = completed_text_turn();
        let mut bytes = Vec::new();
        let mut transaction = OutputTransaction::new(&writer, &mut bytes);
        transaction
            .emit_turn(&turn, OutputMetadata::default())
            .unwrap();
        transaction
            .emit_message(&StructuredMessage::User {
                content: vec![json!({"type": "text", "text": "tool output"})],
                metadata: OutputMetadata::default(),
            })
            .unwrap();
        // `Partial` is the `stream_event` family, which legacy's array
        // filter (`print.ts:904`) excludes.
        transaction
            .emit_message(&StructuredMessage::Partial {
                event: json!({"type": "content_block_delta"}),
                metadata: OutputMetadata::default(),
            })
            .unwrap();
        transaction.finish_success(&turn).unwrap();
        assert!(transaction.terminal_attempted());
        let text = String::from_utf8(bytes).unwrap();
        assert_eq!(text.lines().count(), 1, "the array is one line");
        let array: Value = serde_json::from_str(text.trim_end()).unwrap();
        let array = array.as_array().unwrap();
        assert_eq!(array.len(), 3);
        assert_eq!(array[0]["type"], "assistant");
        assert_eq!(array[0]["message"]["content"][0]["text"], "answer");
        assert_eq!(array[1]["type"], "user");
        assert_eq!(array[1]["message"]["content"][0]["text"], "tool output");
        assert_eq!(array[2]["type"], "result");
        assert_eq!(array[2]["subtype"], "success");
        assert_eq!(array[2]["result"], "answer");
    }

    #[test]
    fn json_without_verbose_prints_only_the_final_result() {
        // The non-verbose half (`print.ts:926`): accumulated messages are
        // dropped and only the result message is printed.
        let writer = writer(&["--output-format", "json"]);
        assert!(!writer.verbose());
        let turn = completed_text_turn();
        let mut bytes = Vec::new();
        let mut transaction = OutputTransaction::new(&writer, &mut bytes);
        transaction
            .emit_turn(&turn, OutputMetadata::default())
            .unwrap();
        transaction.finish_success(&turn).unwrap();
        let line: Value =
            serde_json::from_str(String::from_utf8(bytes).unwrap().trim_end()).unwrap();
        assert!(line.is_object(), "not an array: {line}");
        assert_eq!(line["type"], "result");
        assert_eq!(line["subtype"], "success");
        assert_eq!(line["result"], "answer");
    }

    #[test]
    fn output_transaction_keeps_provider_root_when_error_envelope_write_fails() {
        struct BrokenWriter;
        impl Write for BrokenWriter {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "sink disconnected",
                ))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let writer = writer(&[
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
        ]);
        let mut broken = BrokenWriter;
        let mut transaction = OutputTransaction::new(&writer, &mut broken);
        let partial_error = transaction
            .emit_event(
                &RichEvent::Text("partial".into()),
                OutputMetadata::default(),
            )
            .unwrap_err();
        assert!(partial_error.to_string().contains("sink disconnected"));
        let error = transaction.finish_failure(anyhow::anyhow!("SSE stream dropped mid-frame"));
        assert!(error.to_string().contains("SSE stream dropped mid-frame"));
        assert!(error.to_string().contains("stdout previously failed"));
        assert!(transaction.terminal_attempted());
        assert!(
            transaction
                .emit_event(&RichEvent::Text("again".into()), OutputMetadata::default())
                .is_err()
        );
        let mut broken = BrokenWriter;
        let mut transaction = OutputTransaction::new(&writer, &mut broken);
        let error = transaction.finish_failure(anyhow::anyhow!("provider HTTP 503"));
        assert!(error.to_string().contains("provider HTTP 503"));
        assert!(error.to_string().contains("error envelope write failed"));
        assert!(transaction.terminal_attempted());
    }

    #[test]
    fn failed_stream_closes_under_the_current_turn_session() {
        let writer = writer(&[
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
        ])
        .with_run_stats(RunStats {
            session_id: Some("previous".into()),
            ..Default::default()
        });
        let mut bytes = Vec::new();
        let current = RunStats {
            session_id: Some("current".into()),
            ..Default::default()
        };
        writer
            .write_rich_event(
                &RichEvent::StopReason("end_turn".into()),
                OutputMetadata {
                    session_id: current.session_id.clone(),
                    ..Default::default()
                },
                &mut bytes,
            )
            .unwrap();
        writer
            .write_failure_kind_with_stats(
                FailureKind::Execution,
                "turn failed",
                &current,
                &mut bytes,
            )
            .unwrap();
        let frames: Vec<Value> = String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(frames[frames.len() - 2]["event"]["type"], "message_stop");
        assert_eq!(frames.last().unwrap()["is_error"], true);
        assert!(frames.iter().all(|f| f["session_id"] == "current"));
    }

    #[test]
    fn terminal_failure_subtypes_split_by_legacy_discriminator() {
        // Legacy `SDKResultErrorSchema` admits exactly four subtypes, and it
        // writes two different sentences per subtype: the `-p` stdout line from
        // `print.ts:935-956` and the `result.errors[0]` string from
        // `QueryEngine.ts`. All three columns are pinned.
        for (error, subtype, text, envelope_entry) in [
            (
                "Error: Reached max turns (3)",
                "error_max_turns",
                "Error: Reached max turns (3)",
                "Reached maximum number of turns (3)",
            ),
            (
                "provider turn failed: connection reset",
                "error_during_execution",
                "Execution error",
                "provider turn failed: connection reset",
            ),
            (
                "Error: Exceeded USD budget (0.05)",
                "error_max_budget_usd",
                "Error: Exceeded USD budget (0.05)",
                "Reached maximum budget ($0.05)",
            ),
            (
                "Failed to provide valid structured output after 5 attempts",
                "error_max_structured_output_retries",
                "Error: Failed to provide valid structured output after maximum retries",
                "Failed to provide valid structured output after 5 attempts",
            ),
        ] {
            let kind = classify_text(error);
            assert_eq!(kind.as_legacy_str(), subtype, "{error}");
            assert_eq!(kind.text_line(error), text, "{error}");
            assert_eq!(kind.legacy_error_entry(error), envelope_entry, "{error}");
            // Re-classifying the derived envelope string is stable, so a caller
            // that wraps an already-reported error keeps the same subtype.
            assert_eq!(classify_text(envelope_entry), kind, "{envelope_entry}");

            let writer = writer(&["--output-format", "stream-json", "--verbose"]);
            let mut bytes = Vec::new();
            writer.write_failure(error, &mut bytes).unwrap();
            let envelope: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(envelope["type"], "result", "{error}");
            assert_eq!(envelope["subtype"], subtype, "{error}");
            assert_eq!(envelope["is_error"], true, "{error}");
            assert_eq!(envelope["errors"][0], envelope_entry, "{error}");
        }
    }

    #[test]
    fn a_retry_exhaustion_without_a_stated_ceiling_is_not_given_an_invented_number() {
        // main.rs currently bails with the fixed `-p` sentence, which carries no
        // count. The envelope must pass that through rather than fabricating
        // "after 5 attempts".
        let kind = FailureKind::MaxStructuredOutputRetries;
        let sentence = "Error: Failed to provide valid structured output after maximum retries";
        assert_eq!(kind.legacy_error_entry(sentence), sentence);
        assert_eq!(kind.text_line(sentence), sentence);
        // With a numeric ceiling it maps exactly.
        assert_eq!(
            kind.legacy_error_entry(
                "Error: Failed to provide valid structured output after 12 attempts"
            ),
            "Failed to provide valid structured output after 12 attempts"
        );
    }

    #[test]
    fn failure_envelopes_bound_oversized_errors_on_a_utf8_boundary() {
        let writer = writer(&["--output-format", "stream-json", "--verbose"]);
        let error = format!("provider body: {}", "界".repeat(MAX_ERROR_ENTRY_BYTES));
        let mut bytes = Vec::new();
        writer.write_failure(&error, &mut bytes).unwrap();
        let envelope: Value = serde_json::from_slice(&bytes).unwrap();
        let entry = envelope["errors"][0].as_str().unwrap();
        assert!(entry.len() <= MAX_ERROR_ENTRY_BYTES);
        assert!(entry.ends_with(ERROR_TRUNCATION_SUFFIX));
        assert!(entry.starts_with("provider body: "));
        assert!(std::str::from_utf8(entry.as_bytes()).is_ok());
    }

    #[test]
    fn text_format_reports_the_legacy_failure_sentence_on_stdout() {
        // `-p` with no --output-format never writes a JSON envelope: the four
        // sentences go to stdout with no trailing newline and the process exits
        // nonzero. The envelope-only writer must keep failing closed for this
        // format so a caller cannot silently pick the wrong shape.
        let writer = writer(&["--output-format", "text"]);
        let mut bytes = Vec::new();
        assert!(writer.write_failure("boom", &mut bytes).is_err());
        assert!(bytes.is_empty());
        writer
            .write_text_failure("Error: Reached max turns (2)", &mut bytes)
            .unwrap();
        assert_eq!(bytes, b"Error: Reached max turns (2)");
        let mut bytes = Vec::new();
        writer
            .write_text_failure("structured output schema mismatch: /count", &mut bytes)
            .unwrap();
        assert_eq!(bytes, b"Execution error");
    }

    #[test]
    fn an_explicit_failure_kind_overrides_the_substring_classifier() {
        let writer = writer(&["--output-format", "json"]);
        let mut bytes = Vec::new();
        writer
            .write_failure_kind(
                FailureKind::MaxTurns,
                "the loop stopped because the ceiling was hit",
                &mut bytes,
            )
            .unwrap();
        let envelope: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(envelope["subtype"], "error_max_turns");
        // A schema mismatch is an execution error, not a retry exhaustion, even
        // though both mention structured output.
        assert_eq!(
            writer.failure_kind("structured output schema mismatch: /count: expected integer"),
            FailureKind::Execution
        );
        assert_eq!(
            classify_failure(&anyhow::anyhow!(
                "tool loop stopped: Error: Failed to provide valid structured output after maximum retries"
            )),
            FailureKind::MaxStructuredOutputRetries
        );
    }

    #[test]
    fn the_transaction_terminal_carries_the_classified_subtype() {
        // `main.rs` funnels every failure through `finish_failure`, so this is
        // the one path that decides what a real CLI run emits. The subtype must
        // come from the error, not be hardcoded, and the returned error must
        // stay the caller's own message (it goes to stderr and sets the exit
        // code) even though the envelope carries legacy's error string.
        for (root, subtype, envelope_entry) in [
            (
                anyhow::anyhow!("Error: Reached max turns (2)"),
                "error_max_turns",
                "Reached maximum number of turns (2)",
            ),
            (
                anyhow::anyhow!("provider HTTP 503"),
                "error_during_execution",
                "provider HTTP 503",
            ),
        ] {
            let message = root.to_string();
            let writer = writer(&["--output-format", "json"]);
            let mut bytes = Vec::new();
            let mut transaction = OutputTransaction::new(&writer, &mut bytes);
            let returned = transaction.finish_failure(root);
            assert_eq!(returned.to_string(), message, "{subtype}");
            let envelope: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(envelope["subtype"], subtype, "{returned}");
            assert_eq!(envelope["errors"][0], envelope_entry, "{returned}");
        }
    }

    #[test]
    fn output_transaction_rejects_invalid_success_without_terminal_attempt() {
        let writer = writer(&[
            "--output-format",
            "stream-json",
            "--verbose",
            "--json-schema",
            r#"{"type":"integer"}"#,
        ]);
        let turn = ProviderTurn {
            message_id: None,
            content: vec![ContentBlock::Text("invalid".into())],
            tool_calls: vec![],
            usage: None,
            stop_reason: None,
            status: TurnStatus::Completed,
        };
        let mut bytes = Vec::new();
        let mut transaction = OutputTransaction::new(&writer, &mut bytes);
        let error = transaction.finish_success(&turn).unwrap_err();
        assert!(error.to_string().contains("structured output"));
        assert!(!transaction.terminal_attempted());
        transaction.finish_failure(error);
        let line: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(line["subtype"], "error_during_execution");
        assert_eq!(line["is_error"], true);
    }

    /// `isResultSuccessful`'s completed-end_turn carve-out
    /// (`queryHelpers.ts:83-94`) reaches the terminal output gate: an empty
    /// turn is still an error without the stop reason, and a success envelope
    /// with an empty `result` when the provider said `end_turn`.
    #[test]
    fn an_empty_end_turn_is_a_valid_terminal_success_but_an_empty_turn_is_not() {
        let empty = |stop_reason: Option<&str>| ProviderTurn {
            message_id: None,
            content: Vec::new(),
            tool_calls: Vec::new(),
            usage: None,
            stop_reason: stop_reason.map(str::to_owned),
            status: TurnStatus::Completed,
        };

        let writer = writer(&["--output-format", "json"]);
        let mut bytes = Vec::new();
        let mut transaction = OutputTransaction::new(&writer, &mut bytes);
        let error = transaction.finish_success(&empty(None)).unwrap_err();
        assert!(error.to_string().contains("no final text"), "{error}");
        assert!(!transaction.terminal_attempted());

        let mut bytes = Vec::new();
        let mut transaction = OutputTransaction::new(&writer, &mut bytes);
        transaction
            .finish_success(&empty(Some("end_turn")))
            .unwrap();
        let line: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(line["type"], "result");
        assert_eq!(line["subtype"], "success");
        assert_eq!(line["is_error"], false);
        assert_eq!(line["result"], "");
    }

    #[test]
    fn output_transaction_structured_tool_finalizes_once_and_validates_first() {
        let writer = writer(&[
            "--output-format",
            "stream-json",
            "--verbose",
            "--json-schema",
            r#"{"type":"object","properties":{"count":{"type":"integer"}},"required":["count"]}"#,
        ]);
        let valid = ToolCall {
            id: "structured-1".into(),
            name: "StructuredOutput".into(),
            input: json!({"count": 7}),
        };
        let mut bytes = Vec::new();
        let mut transaction = OutputTransaction::new(&writer, &mut bytes);
        let invalid = ToolCall {
            input: json!({"count": "bad"}),
            ..valid.clone()
        };
        assert!(
            transaction
                .finish_structured_tool(&invalid, OutputMetadata::default())
                .is_err()
        );
        assert!(!transaction.terminal_attempted());
        transaction
            .finish_structured_tool(&valid, OutputMetadata::default())
            .unwrap();
        assert!(
            transaction
                .finish_structured_tool(&valid, OutputMetadata::default())
                .is_err()
        );
        let lines: Vec<Value> = String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(
            lines[0]["message"]["content"][0]["tool_use_id"],
            "structured-1"
        );
        assert_eq!(lines[1]["structured_output"]["count"], 7);
    }

    #[test]
    fn json_verbose_structured_tool_prints_the_trajectory_array() {
        // `finish_structured_tool` on the `json` + verbose path: the same
        // full message array as `finish_success` (`print.ts:922-924`),
        // with the synthetic tool's user `tool_result` appended before the
        // result envelope that carries `structured_output`.
        let writer = writer(&[
            "--output-format",
            "json",
            "--verbose",
            "--json-schema",
            r#"{"type":"object","properties":{"count":{"type":"integer"}},"required":["count"]}"#,
        ]);
        let call = ToolCall {
            id: "structured-1".into(),
            name: "StructuredOutput".into(),
            input: json!({"count": 7}),
        };
        let turn = ProviderTurn {
            message_id: None,
            content: vec![ContentBlock::ToolUse(call.clone())],
            tool_calls: vec![call.clone()],
            usage: None,
            stop_reason: Some("tool_use".into()),
            status: TurnStatus::Completed,
        };
        let mut bytes = Vec::new();
        let mut transaction = OutputTransaction::new(&writer, &mut bytes);
        transaction
            .emit_turn(&turn, OutputMetadata::default())
            .unwrap();
        transaction
            .finish_structured_tool(&call, OutputMetadata::default())
            .unwrap();
        assert!(transaction.terminal_attempted());
        assert!(
            transaction
                .finish_structured_tool(&call, OutputMetadata::default())
                .is_err()
        );
        let text = String::from_utf8(bytes).unwrap();
        assert_eq!(text.lines().count(), 1, "the array is one line");
        let array: Value = serde_json::from_str(text.trim_end()).unwrap();
        let array = array.as_array().unwrap();
        assert_eq!(array.len(), 3);
        assert_eq!(array[0]["type"], "assistant");
        assert_eq!(
            array[0]["message"]["content"][0]["name"],
            "StructuredOutput"
        );
        assert_eq!(array[1]["type"], "user");
        assert_eq!(
            array[1]["message"]["content"][0]["tool_use_id"],
            "structured-1"
        );
        assert_eq!(
            array[1]["message"]["content"][0]["content"],
            "{\"count\":7}"
        );
        assert_eq!(array[2]["type"], "result");
        assert_eq!(array[2]["subtype"], "success");
        assert_eq!(array[2]["structured_output"]["count"], 7);
    }

    #[test]
    fn json_without_verbose_structured_tool_prints_only_the_envelope() {
        // The non-verbose half: no accumulated messages, only the result
        // envelope (`print.ts:926`).
        let writer = writer(&[
            "--output-format",
            "json",
            "--json-schema",
            r#"{"type":"object","properties":{"count":{"type":"integer"}},"required":["count"]}"#,
        ]);
        let call = ToolCall {
            id: "structured-1".into(),
            name: "StructuredOutput".into(),
            input: json!({"count": 7}),
        };
        let mut bytes = Vec::new();
        let mut transaction = OutputTransaction::new(&writer, &mut bytes);
        transaction
            .finish_structured_tool(&call, OutputMetadata::default())
            .unwrap();
        let line: Value =
            serde_json::from_str(String::from_utf8(bytes).unwrap().trim_end()).unwrap();
        assert!(line.is_object(), "not an array: {line}");
        assert_eq!(line["type"], "result");
        assert_eq!(line["structured_output"]["count"], 7);
    }

    #[test]
    fn schema_checks_meta_schema_and_instance_with_path() {
        assert!(OutputSchema::parse(r#"{"type":"not-a-type"}"#).is_err());
        assert!(OutputSchema::parse(r#"{"$ref":"https://example.com/schema"}"#).is_err());
        let schema = OutputSchema::parse(
            r#"{"type":"object","properties":{"count":{"type":"integer"}},"required":["count"]}"#,
        )
        .unwrap();
        assert_eq!(schema.validate(r#"{"count":2}"#).unwrap()["count"], 2);
        let error = schema
            .validate(r#"{"count":"bad"}"#)
            .unwrap_err()
            .to_string();
        assert!(error.contains("/count"), "{error}");
        assert!(schema.validate("not json").is_err());
    }

    #[test]
    fn object_schema_uses_legacy_draft_seven_and_all_error_diagnostics() {
        let schema = OutputSchema::parse(
            r#"{"type":"object","required":["a","b"],"properties":{"a":{"type":"string"}}}"#,
        )
        .unwrap();
        assert_eq!(
            schema
                .validate_value(&json!({"a":1}))
                .unwrap_err()
                .to_string(),
            "Output does not match required schema: root: must have required property 'b', /a: must be string"
        );
        let dependency =
            OutputSchema::parse(r#"{"type":"object","dependencies":{"a":["b"]}}"#).unwrap();
        assert!(dependency.validate_value(&json!({"b":1})).is_ok());
        assert!(dependency.validate_value(&json!({"a":1})).is_err());
        // Ajv draft-07 rejects this newer-draft keyword in strict mode.
        assert!(
            OutputSchema::parse(r#"{"type":"array","prefixItems":[{"type":"number"}]}"#).is_err()
        );
    }

    #[test]
    fn invalid_schema_or_answer_never_writes_success() {
        let writer = writer(&[
            "--output-format",
            "json",
            "--json-schema",
            r#"{"type":"integer"}"#,
        ]);
        let mut bytes = Vec::new();
        assert!(writer.write_to("\"wrong\"", &mut bytes).is_err());
        assert!(bytes.is_empty());
        let invalid_writer = OutputWriter::new(
            &Options::try_parse_from(["codeness", "--output-format", "text", "--json-schema", "{"])
                .unwrap(),
        );
        assert!(invalid_writer.write_to("hello", &mut bytes).is_err());
        assert!(bytes.is_empty());
    }

    #[test]
    fn json_and_stream_json_are_single_line_and_escape_separators() {
        for mode in ["json", "stream-json"] {
            let writer = writer(&["--output-format", mode]);
            let mut bytes = Vec::new();
            writer
                .write_to("one\n\u{2028}\u{2029}", &mut bytes)
                .unwrap();
            let line = String::from_utf8(bytes).unwrap();
            assert_eq!(line.lines().count(), 1);
            assert!(line.contains("\\u2028\\u2029"));
            assert_eq!(
                serde_json::from_str::<Value>(line.trim()).unwrap()["result"],
                "one\n\u{2028}\u{2029}"
            );
        }
    }

    #[test]
    fn tool_reference_output_allows_omitted_error_flag_but_not_invalid_flag() {
        let reference = json!({"type":"tool_result","tool_use_id":"s1","content":[{"type":"tool_reference","tool_name":"Read"}]});
        assert!(validate_user_content_block(&reference).is_ok());
        let mut invalid = reference;
        invalid["is_error"] = json!("false");
        assert!(validate_user_content_block(&invalid).is_err());
    }

    #[test]
    fn assistant_and_tool_blocks_keep_identity_and_errors() {
        let writer = writer(&["--output-format", "stream-json", "--verbose"]);
        let mut bytes = Vec::new();
        writer
            .write_assistant_block(
                &json!({"type":"tool_use","id":"call-1","name":"Read","input":{"file_path":"x"}}),
                &mut bytes,
            )
            .unwrap();
        writer
            .write_assistant_block(&json!({"type":"thinking","thinking":"reason"}), &mut bytes)
            .unwrap();
        writer.write_tool_result(&json!({"type":"tool_result","tool_use_id":"call-1","content":"denied","is_error":true}), &mut bytes).unwrap();
        let lines: Vec<Value> = String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["message"]["content"][0]["id"], "call-1");
        assert_eq!(lines[1]["message"]["content"][0]["thinking"], "reason");
        assert_eq!(lines[2]["message"]["content"][0]["tool_use_id"], "call-1");
        assert_eq!(lines[2]["message"]["content"][0]["is_error"], true);
        let mut invalid = Vec::new();
        assert!(
            writer
                .write_tool_result(
                    &json!({"type":"tool_result","content":"missing id"}),
                    &mut invalid
                )
                .is_err()
        );
        assert!(invalid.is_empty());
    }

    #[test]
    fn structured_output_tool_definition_and_call_share_the_validated_schema() {
        let schema = OutputSchema::parse(r#"{"type":"object","required":["count"],"properties":{"count":{"type":"integer"}},"additionalProperties":false}"#).unwrap();
        let definition = schema.tool_definition().unwrap();
        assert_eq!(definition.name, "StructuredOutput");
        assert_eq!(definition.input_schema["required"], json!(["count"]));
        let call = ToolCall {
            id: "call-1".into(),
            name: "StructuredOutput".into(),
            input: json!({"count": 2}),
        };
        assert_eq!(
            schema.validate_tool_call(&call).unwrap(),
            json!({"count": 2})
        );
        assert_eq!(
            schema.validate(&call.input.to_string()).unwrap(),
            call.input
        );
        let invalid = ToolCall {
            input: json!({"count": "two"}),
            ..call.clone()
        };
        assert!(
            schema
                .validate_tool_call(&invalid)
                .unwrap_err()
                .to_string()
                .contains("/count")
        );
        let wrong = ToolCall {
            name: "Read".into(),
            ..call.clone()
        };
        assert!(schema.validate_tool_call(&wrong).is_err());
        let missing_id = ToolCall {
            id: String::new(),
            ..call
        };
        assert!(schema.validate_tool_call(&missing_id).is_err());
        assert!(
            OutputSchema::parse("true")
                .unwrap()
                .tool_definition()
                .is_err()
        );
    }

    #[test]
    fn structured_output_tool_result_writes_only_validated_terminal_success() {
        let writer = writer(&[
            "--output-format",
            "stream-json",
            "--verbose",
            "--json-schema",
            r#"{"type":"object","required":["count"],"properties":{"count":{"type":"integer"}}}"#,
        ]);
        let call = ToolCall {
            id: "output-1".into(),
            name: "StructuredOutput".into(),
            input: json!({"count": 3}),
        };
        let mut bytes = Vec::new();
        writer
            .write_structured_tool_result(&call, &mut bytes)
            .unwrap();
        let lines: Vec<Value> = String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["type"], "user");
        assert_eq!(lines[0]["message"]["content"][0]["tool_use_id"], "output-1");
        assert_eq!(lines[1]["subtype"], "success");
        assert_eq!(lines[1]["result"], r#"{"count":3}"#);
        assert_eq!(lines[1]["structured_output"], json!({"count": 3}));
        let mut bytes = Vec::new();
        let invalid = ToolCall {
            input: json!({"count": "invalid"}),
            ..call.clone()
        };
        writer
            .write_structured_tool_result(&invalid, &mut bytes)
            .unwrap_err();
        assert!(bytes.is_empty());
        let no_schema = OutputWriter::new(
            &Options::try_parse_from(["codeness", "--output-format", "stream-json", "--verbose"])
                .unwrap(),
        );
        no_schema
            .write_structured_tool_result(&invalid, &mut bytes)
            .unwrap_err();
        assert!(bytes.is_empty());
    }

    #[test]
    fn structured_tool_result_keeps_metadata_and_nonstream_formats_compatible() {
        let schema =
            r#"{"type":"object","required":["ok"],"properties":{"ok":{"type":"boolean"}}}"#;
        let call = ToolCall {
            id: "structured-call".into(),
            name: "StructuredOutput".into(),
            input: json!({"ok": true}),
        };
        let stream_writer = writer(&[
            "--output-format",
            "stream-json",
            "--verbose",
            "--json-schema",
            schema,
        ]);
        let mut bytes = Vec::new();
        stream_writer
            .write_structured_tool_result_with_metadata(
                &call,
                OutputMetadata {
                    session_id: Some("session-structured".into()),
                    uuid: Some("result-uuid".into()),
                    parent_tool_use_id: None,
                    ..Default::default()
                },
                &mut bytes,
            )
            .unwrap();
        let lines: Vec<Value> = String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines[0]["session_id"], "session-structured");
        assert_eq!(lines[0]["uuid"], "result-uuid");
        // PROTO-012: a user frame's parent is always null (`queryHelpers.ts:208`).
        assert_eq!(lines[0]["parent_tool_use_id"], Value::Null);
        assert_eq!(lines[1]["structured_output"], json!({"ok": true}));

        for format in ["json", "text"] {
            let writer = writer(&["--output-format", format, "--json-schema", schema]);
            let mut bytes = Vec::new();
            writer
                .write_structured_tool_result(&call, &mut bytes)
                .unwrap();
            if format == "json" {
                let result: Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(result["structured_output"], json!({"ok": true}));
            } else {
                assert_eq!(bytes, b"{\"ok\":true}\n");
            }
        }
    }

    #[test]
    fn structured_output_trajectory_preserves_tool_identity_before_result() {
        let writer = writer(&[
            "--output-format",
            "stream-json",
            "--verbose",
            "--json-schema",
            r#"{"type":"object","required":["count"],"properties":{"count":{"type":"integer"}}}"#,
        ]);
        let call = ToolCall {
            id: "output-trajectory-1".into(),
            name: "StructuredOutput".into(),
            input: json!({"count": 4}),
        };
        let mut bytes = Vec::new();
        writer
            .write_structured_tool_trajectory(
                &call,
                OutputMetadata {
                    uuid: Some("assistant-1".into()),
                    session_id: Some("session-1".into()),
                    ..Default::default()
                },
                &mut bytes,
            )
            .unwrap();
        let lines: Vec<Value> = String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["type"], "assistant");
        assert_eq!(lines[0]["message"]["content"][0]["id"], call.id);
        assert_eq!(lines[0]["uuid"], "assistant-1");
        assert_eq!(lines[1]["type"], "user");
        // PROTO-012: a user frame's parent is always null (`queryHelpers.ts:208`).
        assert_eq!(lines[1]["parent_tool_use_id"], Value::Null);
        assert_eq!(lines[1]["message"]["content"][0]["is_error"], false);
        assert_eq!(lines[2]["subtype"], "success");
        assert_eq!(lines[2]["structured_output"]["count"], 4);
    }

    #[test]
    fn structured_result_keeps_validated_value() {
        let writer = writer(&[
            "--output-format",
            "stream-json",
            "--verbose",
            "--json-schema",
            r#"{"type":"integer"}"#,
        ]);
        let mut bytes = Vec::new();
        writer.write_to("42", &mut bytes).unwrap();
        let result: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(result["structured_output"], 42);
        assert_eq!(result["result"], "42");
    }

    /// The NDJSON writer is the single-writer ordering boundary: frames are
    /// emitted in call order, numbers use JS spelling, and U+2028/U+2029 are
    /// escaped so a line-oriented receiver cannot split a frame.
    /// Replay the real legacy writer's bytes. The oracle is generated by
    /// `tests/golden/ndjson_order_oracle_probe.ts` under bun, which calls the
    /// production `ndjsonSafeStringify` over a scripted multi-producer stream.
    #[test]
    fn ndjson_stream_matches_the_legacy_writer_oracle() {
        let oracle = include_str!("../tests/golden/ndjson_order_oracle.jsonl");
        let mut rows = 0;
        for line in oracle.lines().filter(|line| !line.trim().is_empty()) {
            let row: Value = serde_json::from_str(line).expect("oracle row is JSON");
            let mut bytes = Vec::new();
            for event in row["events"].as_array().expect("oracle events") {
                write_ndjson(&mut bytes, event).unwrap();
            }
            assert_eq!(
                String::from_utf8(bytes).unwrap(),
                row["bytes"].as_str().expect("oracle bytes"),
                "row {} diverged",
                row["name"].as_str().unwrap_or("?")
            );
            rows += 1;
        }
        assert_eq!(rows, 3, "expected every oracle row");
    }

    /// The other half of the ordering contract: concurrent producers cannot
    /// tear a frame even when they share one writer. Order is whatever the
    /// serializing lock grants; this pins atomicity, which is what the
    /// single-writer oracle above cannot see.
    #[test]
    fn concurrent_producers_never_tear_an_ndjson_frame() {
        use std::sync::{Arc, Mutex};

        let sink = Arc::new(Mutex::new(Vec::<u8>::new()));
        let mut workers = Vec::new();
        for producer in 0..4 {
            let sink = Arc::clone(&sink);
            workers.push(std::thread::spawn(move || {
                for index in 0..50 {
                    let frame = serde_json::json!({
                        "producer": producer,
                        "index": index,
                        "payload": "x".repeat(200),
                    });
                    let mut line = Vec::new();
                    write_ndjson(&mut line, &frame).unwrap();
                    sink.lock().unwrap().extend_from_slice(&line);
                }
            }));
        }
        for worker in workers {
            worker.join().unwrap();
        }
        let bytes = sink.lock().unwrap().clone();
        let text = String::from_utf8(bytes).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 200);
        let mut seen = std::collections::HashSet::new();
        for line in lines {
            let frame: Value = serde_json::from_str(line).expect("every line is one frame");
            let key = (
                frame["producer"].as_u64().unwrap(),
                frame["index"].as_u64().unwrap(),
            );
            assert!(seen.insert(key), "frame {key:?} was written twice");
        }
    }

    #[test]
    fn ndjson_frames_keep_call_order_and_js_escaping() {
        let mut bytes = Vec::new();
        write_ndjson(&mut bytes, &serde_json::json!({"b": 2.0, "a": "x\u{2028}"})).unwrap();
        write_ndjson(&mut bytes, &serde_json::json!({"b": 3.0})).unwrap();
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            "{\"b\":2,\"a\":\"x\\u2028\"}\n{\"b\":3}\n"
        );
    }

    #[test]
    fn structured_messages_keep_order_identity_and_block_semantics() {
        let writer = writer(&["--output-format", "stream-json", "--verbose"]);
        let metadata = OutputMetadata {
            uuid: Some("message-1".into()),
            session_id: Some("session-1".into()),
            parent_tool_use_id: None,
            ..Default::default()
        };
        let mut bytes = Vec::new();
        writer.write_message(&StructuredMessage::Assistant {
            content: vec![
                json!({"type": "text", "text": "opening"}),
                json!({"type": "tool_use", "id": "call-1", "name": "Read", "input": {"file_path": "x"}}),
            ],
            metadata: metadata.clone(),
        }, &mut bytes).unwrap();
        writer.write_message(&StructuredMessage::User {
            content: vec![json!({"type": "tool_result", "tool_use_id": "call-1", "content": "ok", "is_error": false})],
            metadata: OutputMetadata { parent_tool_use_id: Some("call-1".into()), ..metadata },
        }, &mut bytes).unwrap();
        let lines: Vec<Value> = String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["message"]["role"], "assistant");
        assert_eq!(lines[0]["message"]["content"][1]["id"], "call-1");
        assert_eq!(lines[0]["uuid"], "message-1");
        assert_eq!(lines[1]["message"]["role"], "user");
        // PROTO-012: legacy's user arm hardcodes `parent_tool_use_id: null`
        // (`queryHelpers.ts:208`) even when the transcript message knows the
        // tool_use id, so the metadata parent must not leak onto the frame.
        assert_eq!(lines[1]["parent_tool_use_id"], Value::Null);
        assert_eq!(lines[1]["message"]["content"][0]["tool_use_id"], "call-1");
    }

    #[test]
    fn partial_events_are_opt_in_and_failures_never_finish_as_success() {
        let writer = writer(&[
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
        ]);
        let mut bytes = Vec::new();
        let meta = OutputMetadata {
            session_id: Some("s".into()),
            ..Default::default()
        };
        writer.write_partial_event(&json!({"type": "content_block_delta", "delta": {"type": "text_delta", "text": "hi"}}), meta, &mut bytes).unwrap();
        writer
            .write_failure("connection closed mid-stream", &mut bytes)
            .unwrap();
        let lines: Vec<Value> = String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["type"], "stream_event");
        assert_eq!(lines[0]["event"]["delta"]["text"], "hi");
        assert_eq!(lines[1]["subtype"], "error_during_execution");
        assert_eq!(lines[1]["is_error"], true);
        let mut rejected = Vec::new();
        writer
            .write_partial_event(
                &json!({"delta": {}}),
                OutputMetadata::default(),
                &mut rejected,
            )
            .unwrap_err();
        assert!(rejected.is_empty());
        let disabled = OutputWriter::new(
            &Options::try_parse_from(["codeness", "--output-format", "stream-json", "--verbose"])
                .unwrap(),
        );
        disabled
            .write_partial_event(
                &json!({"type": "message_start"}),
                OutputMetadata::default(),
                &mut rejected,
            )
            .unwrap_err();
        assert!(rejected.is_empty());
    }

    #[test]
    fn hook_events_validate_before_writing_and_cannot_override_identity() {
        let writer = writer(&[
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-hook-events",
        ]);
        let mut bytes = Vec::new();
        let fields = serde_json::from_value(json!({
            "hook_id": "id", "hook_name": "check", "hook_event": "PreToolUse",
            "stdout": "", "stderr": "", "output": "ok", "outcome": "success"
        }))
        .unwrap();
        writer
            .write_hook_event(
                "hook_response",
                fields,
                OutputMetadata::default(),
                &mut bytes,
            )
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["subtype"],
            "hook_response"
        );
        let bad = serde_json::from_value(json!({
            "hook_id": "id", "hook_name": "check", "hook_event": "PreToolUse", "type": "assistant"
        }))
        .unwrap();
        let mut rejected = Vec::new();
        writer
            .write_hook_event(
                "hook_started",
                bad,
                OutputMetadata::default(),
                &mut rejected,
            )
            .unwrap_err();
        assert!(rejected.is_empty());
    }

    #[test]
    fn final_turn_gate_rejects_pending_tools_and_noncompleted_turns() {
        use crate::api::{ContentBlock, ProviderTurn, TurnStatus};
        let writer = writer(&["--output-format", "stream-json", "--verbose"]);
        let mut turn = ProviderTurn {
            message_id: None,
            content: vec![ContentBlock::Text("finished".into())],
            tool_calls: vec![],
            usage: None,
            stop_reason: Some("end_turn".into()),
            status: TurnStatus::Completed,
        };
        let mut bytes = Vec::new();
        writer.write_completed_turn(&turn, &mut bytes).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["result"],
            "finished"
        );
        bytes.clear();
        turn.status = TurnStatus::Incomplete("max tokens".into());
        writer.write_completed_turn(&turn, &mut bytes).unwrap_err();
        assert!(bytes.is_empty());
        turn.status = TurnStatus::Completed;
        turn.tool_calls.push(crate::tools::ToolCall {
            id: "id".into(),
            name: "Read".into(),
            input: json!({}),
        });
        writer.write_completed_turn(&turn, &mut bytes).unwrap_err();
        assert!(bytes.is_empty());
    }

    #[test]
    fn final_result_can_follow_real_partials_and_keeps_text_result() {
        let writer = writer(&[
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            "--json-schema",
            r#"{"type":"integer"}"#,
        ]);
        let mut bytes = Vec::new();
        writer
            .write_partial_event(
                &json!({"type":"content_block_delta", "delta":{"type":"text_delta", "text":"42"}}),
                OutputMetadata::default(),
                &mut bytes,
            )
            .unwrap();
        writer.write_final_result("42", &mut bytes).unwrap();
        let values: Vec<Value> = String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(values.len(), 2);
        assert_eq!(values[1]["result"], "42");
        assert_eq!(values[1]["structured_output"], 42);
        let mut invalid = Vec::new();
        writer
            .write_final_result("not-json", &mut invalid)
            .unwrap_err();
        assert!(invalid.is_empty());
    }

    #[test]
    fn completed_rich_events_emit_one_ordered_assistant_message_without_tool_duplication() {
        let writer = writer(&[
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
        ]);
        let call = crate::tools::ToolCall {
            id: "call-1".into(),
            name: "Read".into(),
            input: json!({"file_path": "a.txt"}),
        };
        let turn = ProviderTurn {
            message_id: None,
            content: vec![
                ContentBlock::Reasoning("consider".into()),
                ContentBlock::Text("reading now".into()),
                ContentBlock::ToolUse(call.clone()),
            ],
            tool_calls: vec![call.clone()],
            usage: None,
            stop_reason: Some("tool_calls".into()),
            status: TurnStatus::Completed,
        };
        let metadata = OutputMetadata {
            session_id: Some("session-1".into()),
            uuid: Some("message-1".into()),
            ..Default::default()
        };
        let mut bytes = Vec::new();
        writer
            .write_rich_event(
                &RichEvent::Reasoning("consider".into()),
                metadata.clone(),
                &mut bytes,
            )
            .unwrap();
        writer
            .write_rich_event(&RichEvent::ToolUse(call), metadata.clone(), &mut bytes)
            .unwrap();
        writer
            .write_rich_event(&RichEvent::Complete(turn), metadata, &mut bytes)
            .unwrap();
        let lines: Vec<Value> = String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        // Two provider frames plus the message: the reasoning delta, the
        // `content_block_stop` for the `tool_use` block the provider closed
        // (`providers.rs:3637-3650` emits `RichEvent::ToolUse` at exactly that
        // boundary), then the assistant message legacy also yields there
        // (`src/services/api/claude.ts:2309-2372`).
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["type"], "stream_event");
        assert_eq!(lines[0]["event"]["delta"]["thinking"], "consider");
        assert_eq!(lines[1]["type"], "stream_event");
        assert_eq!(
            lines[1]["event"],
            json!({"type": "content_block_stop", "index": 0})
        );
        assert_eq!(lines[2]["type"], "assistant");
        assert_eq!(lines[2]["uuid"], "message-1");
        assert_eq!(lines[2]["session_id"], "session-1");
        assert_eq!(
            lines[2]["message"]["content"],
            json!([
                {"type": "thinking", "thinking": "consider"},
                {"type": "text", "text": "reading now"},
                {"type": "tool_use", "id": "call-1", "name": "Read", "input": {"file_path": "a.txt"}},
            ])
        );
    }

    #[test]
    fn completed_text_and_reasoning_turn_has_assistant_blocks_before_final_result() {
        let writer = writer(&["--output-format", "stream-json", "--verbose"]);
        let turn = ProviderTurn {
            message_id: None,
            content: vec![
                ContentBlock::Reasoning("trace".into()),
                ContentBlock::Text("done".into()),
            ],
            tool_calls: vec![],
            usage: None,
            stop_reason: None,
            status: TurnStatus::Completed,
        };
        let mut bytes = Vec::new();
        writer
            .write_rich_event(
                &RichEvent::Complete(turn.clone()),
                OutputMetadata::default(),
                &mut bytes,
            )
            .unwrap();
        writer.write_completed_turn(&turn, &mut bytes).unwrap();
        let lines: Vec<Value> = String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["message"]["content"][0]["thinking"], "trace");
        assert_eq!(lines[0]["message"]["content"][1]["text"], "done");
        assert_eq!(lines[1]["result"], "done");
    }

    #[test]
    fn invalid_assistant_turn_and_incomplete_turn_write_no_assistant_message() {
        let writer = writer(&["--output-format", "stream-json", "--verbose"]);
        let mut turn = ProviderTurn {
            message_id: None,
            content: vec![ContentBlock::Image("https://example.com/a.png".into())],
            tool_calls: vec![],
            usage: None,
            stop_reason: None,
            status: TurnStatus::Completed,
        };
        let mut bytes = Vec::new();
        writer
            .write_turn_message(&turn, OutputMetadata::default(), &mut bytes)
            .unwrap_err();
        assert!(bytes.is_empty());
        turn.status = TurnStatus::Incomplete("max_tokens".into());
        writer
            .write_turn_message(&turn, OutputMetadata::default(), &mut bytes)
            .unwrap_err();
        assert!(bytes.is_empty());
        turn.content.clear();
        turn.status = TurnStatus::Completed;
        writer
            .write_turn_message(&turn, OutputMetadata::default(), &mut bytes)
            .unwrap_err();
        assert!(bytes.is_empty());
    }

    #[test]
    fn text_output_preserves_one_trailing_newline() {
        let writer = writer(&["--output-format", "text"]);
        let mut bytes = Vec::new();
        writer.write_to("hello\n", &mut bytes).unwrap();
        assert_eq!(bytes, b"hello\n");
        bytes.clear();
        writer.write_to("hello", &mut bytes).unwrap();
        assert_eq!(bytes, b"hello\n");
    }

    #[test]
    fn rich_events_forward_deltas_and_incomplete_is_never_success() {
        use crate::api::{ProviderTurn, RichEvent, TurnStatus};
        let writer = writer(&[
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
        ]);
        let mut bytes = Vec::new();
        writer
            .write_rich_event(
                &RichEvent::Text("hello".into()),
                OutputMetadata::default(),
                &mut bytes,
            )
            .unwrap();
        writer
            .write_rich_event(
                &RichEvent::ToolUseDelta {
                    index: 2,
                    id: Some("call-2".into()),
                    name: Some("Read".into()),
                    arguments: "{\"file_path\":".into(),
                },
                OutputMetadata::default(),
                &mut bytes,
            )
            .unwrap();
        writer
            .write_rich_event(
                &RichEvent::Complete(ProviderTurn {
                    message_id: None,
                    content: vec![],
                    tool_calls: vec![],
                    usage: None,
                    stop_reason: Some("max_tokens".into()),
                    status: TurnStatus::Incomplete("max_tokens".into()),
                }),
                OutputMetadata::default(),
                &mut bytes,
            )
            .unwrap();
        let values: Vec<Value> = String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(values.len(), 3);
        assert_eq!(values[0]["event"]["delta"]["text"], "hello");
        assert_eq!(
            values[1]["event"]["delta"]["partial_json"],
            "{\"file_path\":"
        );
        assert_eq!(values[2]["subtype"], "error_during_execution");
    }

    #[test]
    fn structured_schema_is_checked_before_success_even_after_streamed_events() {
        let writer = writer(&[
            "--output-format",
            "stream-json",
            "--verbose",
            "--json-schema",
            r#"{"type":"integer"}"#,
        ]);
        let mut bytes = Vec::new();
        writer
            .write_assistant_block(&json!({"type": "text", "text": "partial"}), &mut bytes)
            .unwrap();
        let before = bytes.len();
        writer.write_to("not json", &mut bytes).unwrap_err();
        assert_eq!(bytes.len(), before);
        writer.write_failure("schema mismatch", &mut bytes).unwrap();
        let last: Value =
            serde_json::from_str(String::from_utf8(bytes).unwrap().lines().last().unwrap())
                .unwrap();
        assert_eq!(last["is_error"], true);
    }

    #[test]
    fn tool_progress_frames_match_the_sdk_envelope_and_validate_before_writing() {
        let writer = writer(&["--output-format", "stream-json", "--verbose"]);
        let frame = ToolProgressFrame {
            tool_use_id: "toolu-1".into(),
            tool_name: "Bash".into(),
            parent_tool_use_id: Some("toolu-parent".into()),
            elapsed_time_seconds: 42.5,
            task_id: Some("task-7".into()),
            mcp: None,
        };
        let mut bytes = Vec::new();
        writer
            .write_tool_progress(
                &frame,
                OutputMetadata {
                    uuid: Some("progress-1".into()),
                    session_id: Some("session-1".into()),
                    parent_tool_use_id: None,
                    ..Default::default()
                },
                &mut bytes,
            )
            .unwrap();
        let line: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(line["type"], "tool_progress");
        assert_eq!(line["tool_use_id"], "toolu-1");
        assert_eq!(line["tool_name"], "Bash");
        assert_eq!(line["parent_tool_use_id"], "toolu-parent");
        assert_eq!(line["elapsed_time_seconds"], 42.5);
        assert_eq!(line["task_id"], "task-7");
        assert_eq!(line["uuid"], "progress-1");
        assert_eq!(line["session_id"], "session-1");
        assert_eq!(String::from_utf8(bytes).unwrap().lines().count(), 1);

        // A top-level tool call keeps parent_tool_use_id as an explicit null.
        let mut bytes = Vec::new();
        writer
            .write_tool_progress(
                &ToolProgressFrame {
                    parent_tool_use_id: None,
                    task_id: None,
                    ..frame.clone()
                },
                OutputMetadata::default(),
                &mut bytes,
            )
            .unwrap();
        let line: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(line["parent_tool_use_id"], Value::Null);
        assert!(line.get("task_id").is_none());

        for invalid in [
            ToolProgressFrame {
                tool_use_id: String::new(),
                ..frame.clone()
            },
            ToolProgressFrame {
                tool_name: String::new(),
                ..frame.clone()
            },
            ToolProgressFrame {
                elapsed_time_seconds: -1.0,
                ..frame.clone()
            },
            ToolProgressFrame {
                elapsed_time_seconds: f64::NAN,
                ..frame.clone()
            },
            ToolProgressFrame {
                task_id: Some(String::new()),
                ..frame.clone()
            },
        ] {
            let mut rejected = Vec::new();
            writer
                .write_tool_progress(&invalid, OutputMetadata::default(), &mut rejected)
                .unwrap_err();
            assert!(rejected.is_empty(), "no bytes may precede validation");
        }
    }

    /// The MCP payload rides the frame only when the call produced one, so the
    /// default `tool_progress` envelope keeps exactly the legacy keys.
    #[test]
    fn tool_progress_serializes_the_mcp_payload_only_when_present() {
        let writer = writer(&["--output-format", "stream-json", "--verbose"]);
        let payload = json!({
            "type": "mcp_progress",
            "status": "progress",
            "serverName": "remote",
            "toolName": "slow",
            // The stream writer emits JS number spelling (`to_string_js`), so an
            // integral 2.0 arrives as `2`; the payload is built with integers to
            // compare against the parsed wire value.
            "progress": 2,
            "total": 5,
            "progressMessage": "halfway",
        });
        let frame = ToolProgressFrame {
            tool_use_id: "toolu-mcp".into(),
            tool_name: "mcp__remote__slow".into(),
            parent_tool_use_id: None,
            elapsed_time_seconds: 0.5,
            task_id: None,
            mcp: Some(payload.clone()),
        };
        let mut bytes = Vec::new();
        writer
            .write_tool_progress(&frame, OutputMetadata::default(), &mut bytes)
            .unwrap();
        let line: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(line["type"], "tool_progress");
        assert_eq!(line["mcp"], payload);

        let mut bytes = Vec::new();
        writer
            .write_tool_progress(
                &ToolProgressFrame { mcp: None, ..frame },
                OutputMetadata::default(),
                &mut bytes,
            )
            .unwrap();
        let line: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(
            line.get("mcp").is_none(),
            "the disabled default must not add a key"
        );
        let mut keys: Vec<&str> = line
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "elapsed_time_seconds",
                "parent_tool_use_id",
                "tool_name",
                "tool_use_id",
                "type",
            ]
        );
    }

    /// `permissionMode` is `PermissionModeSchema()` — the five *external* modes
    /// (`coreSchemas.ts:337-348`, `src/types/permissions.ts:16-24`). Rust
    /// additionally reaches `Auto` from `--permission-mode auto`, which legacy
    /// gates behind `feature('TRANSCRIPT_CLASSIFIER')`
    /// (`src/types/permissions.ts:33-36`); the value passed through is the
    /// truthful one and matches legacy's own `mode as PermissionMode` cast
    /// (`QueryEngine.ts:544-545`), so this builder does not reject it.
    #[test]
    fn system_init_emits_the_legacy_envelope_with_the_compat_tool_name() {
        let writer = writer(&["--output-format", "stream-json", "--verbose"]);
        let inputs = SystemInitInputs {
            tools: &["Read".into(), "Agent".into(), "PowerShell".into()],
            mcp_servers: &[
                InitMcpServer {
                    name: "github",
                    status: "connected",
                },
                InitMcpServer {
                    name: "sentry",
                    status: "failed",
                },
            ],
            model: "claude-opus-5",
            permission_mode: crate::permissions::PermissionMode::AcceptEdits,
            slash_commands: &["commit".into()],
            api_key_source: "apiKeyHelper",
            betas: Some(&["context-1m-2025-08-07".into()]),
            cwd: "E:/agent/doge-code-main",
            session_id: "session-1",
            agents: &["Explore".into()],
            skills: &["pdf".into()],
            plugins: &[
                InitPlugin {
                    name: "code-review",
                    path: "/plugins/cr",
                    source: Some("code-review@builtin"),
                },
                InitPlugin {
                    name: "inline-one",
                    path: "/plugins/inline",
                    source: None,
                },
            ],
            claude_code_version: "1.2.3",
            output_style: "default",
            fast_mode_state: Some("cooldown"),
            uuid: "init-uuid",
        };
        let mut bytes = Vec::new();
        writer.write_system_init(&inputs, &mut bytes).unwrap();
        let line: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(line["type"], "system");
        assert_eq!(line["subtype"], "init");
        // Task, not Agent: the wire rename stays hidden from SDK consumers.
        assert_eq!(
            line["tools"],
            json!(["Read", "Task", "PowerShell"]),
            "Agent must map through sdkCompatToolName"
        );
        assert_eq!(
            line["mcp_servers"],
            json!([{"name": "github", "status": "connected"}, {"name": "sentry", "status": "failed"}])
        );
        assert_eq!(line["model"], "claude-opus-5");
        assert_eq!(line["permissionMode"], "acceptEdits");
        assert_eq!(line["slash_commands"], json!(["commit"]));
        assert_eq!(line["apiKeySource"], "apiKeyHelper");
        assert_eq!(line["betas"], json!(["context-1m-2025-08-07"]));
        assert_eq!(line["claude_code_version"], "1.2.3");
        assert_eq!(line["cwd"], "E:/agent/doge-code-main");
        assert_eq!(line["output_style"], "default");
        assert_eq!(line["agents"], json!(["Explore"]));
        assert_eq!(line["skills"], json!(["pdf"]));
        assert_eq!(
            line["plugins"],
            json!([{"name": "code-review", "path": "/plugins/cr", "source": "code-review@builtin"},
                    {"name": "inline-one", "path": "/plugins/inline", "source": null}])
        );
        assert_eq!(line["fast_mode_state"], "cooldown");
        assert_eq!(line["uuid"], "init-uuid");
        assert_eq!(line["session_id"], "session-1");
        assert_eq!(String::from_utf8(bytes).unwrap().lines().count(), 1);
    }

    #[test]
    fn system_init_discovery_preserves_legacy_command_and_fixture_skill_order() {
        let _guard = INIT_DISCOVERY_ENV_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        crate::skills::init_bundled_skills();
        let fixture = tempfile::tempdir().unwrap();
        let _env = InitDiscoveryEnv::isolated(fixture.path());
        let project = fixture.path().join("project");
        std::fs::create_dir_all(project.join(".claude/skills/fixture-tail")).unwrap();
        std::fs::create_dir_all(fixture.path().join(".claude/skills/context-search")).unwrap();
        std::fs::write(
            fixture.path().join(".claude/skills/context-search/SKILL.md"),
            "---\nname: context-search\ndescription: Search past workspace sessions.\n---\nSearch.\n",
        )
        .unwrap();
        std::fs::write(
            project.join(".claude/skills/fixture-tail/SKILL.md"),
            "---\nname: fixture-tail\ndescription: Discovered in the fixture environment.\n---\nUse it.\n",
        )
        .unwrap();
        let facts = system_init_discovery(&project);
        // The context-search skill is provided by the user's skill root rather
        // than the bundled command registry. Discovery below is authoritative.
        let bundled: Vec<&str> = crate::skills::bundled_skills()
            .into_iter()
            .filter(|skill| skill.user_invocable && skill.is_enabled_now())
            .map(|skill| skill.name)
            .collect();
        assert_eq!(
            facts.slash_commands,
            HEADLESS_BUNDLED_SKILLS
                .iter()
                .chain(HEADLESS_BUILTIN_COMMANDS.iter())
                .copied()
                .collect::<Vec<_>>()
        );
        assert_eq!(facts.slash_commands[4..6], ["context-search", "compact"]);
        assert_eq!(
            &facts.skills[bundled.len()..],
            ["context-search", "fixture-tail"]
        );
        assert_eq!(facts.slash_commands.len(), 15);
    }

    #[test]
    fn system_init_serializes_discovered_arrays_without_sorting() {
        let _guard = INIT_DISCOVERY_ENV_LOCK
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        crate::skills::init_bundled_skills();
        let fixture = tempfile::tempdir().unwrap();
        let _env = InitDiscoveryEnv::isolated(fixture.path());
        let project = fixture.path().join("project");
        std::fs::create_dir_all(project.join(".claude/skills/fixture-tail")).unwrap();
        std::fs::create_dir_all(fixture.path().join(".claude/skills/context-search")).unwrap();
        std::fs::write(
            project.join(".claude/skills/fixture-tail/SKILL.md"),
            "---\nname: fixture-tail\ndescription: Discovered in the fixture environment.\n---\nUse it.\n",
        )
        .unwrap();
        std::fs::write(
            fixture.path().join(".claude/skills/context-search/SKILL.md"),
            "---\nname: context-search\ndescription: Search past workspace sessions.\n---\nSearch.\n",
        )
        .unwrap();
        let facts = system_init_discovery(&project);
        let inputs = SystemInitInputs {
            tools: &[],
            mcp_servers: &[],
            model: "fixture",
            permission_mode: crate::permissions::PermissionMode::Default,
            slash_commands: &facts.slash_commands,
            api_key_source: "DOGE_API_KEY",
            betas: None,
            cwd: "fixture",
            session_id: "session",
            agents: &[],
            skills: &facts.skills,
            plugins: &[],
            claude_code_version: "1.0.0",
            output_style: "default",
            fast_mode_state: None,
            uuid: "uuid",
        };
        let writer = writer(&["--output-format", "stream-json", "--verbose"]);
        let mut bytes = Vec::new();
        writer.write_system_init(&inputs, &mut bytes).unwrap();
        let line = String::from_utf8(bytes).unwrap();
        let skills = serde_json::to_string(&facts.skills).unwrap();
        let commands = serde_json::to_string(&facts.slash_commands).unwrap();
        assert!(line.contains(&format!("\"skills\":{skills}")), "{line}");
        assert!(
            line.contains(&format!("\"slash_commands\":{commands}")),
            "{line}"
        );
        assert!(
            line.contains("batch\",\"context-search\",\"compact"),
            "{line}"
        );
    }

    #[test]
    fn system_init_requires_every_schema_key_and_no_invented_extras() {
        let writer = writer(&["--output-format", "stream-json", "--verbose"]);
        let inputs = SystemInitInputs {
            tools: &[],
            mcp_servers: &[],
            model: "m",
            permission_mode: crate::permissions::PermissionMode::Default,
            slash_commands: &[],
            api_key_source: "none",
            betas: Some(&[]),
            cwd: "/w",
            session_id: "s",
            agents: &[],
            skills: &[],
            plugins: &[],
            claude_code_version: "0.0.1",
            output_style: "default",
            fast_mode_state: None,
            uuid: "u",
        };
        let message = build_system_init(&inputs).unwrap();
        let mut bytes = Vec::new();
        writer.write_message(&message, &mut bytes).unwrap();
        let line: Value = serde_json::from_slice(&bytes).unwrap();
        let object = line.as_object().unwrap();
        // Every key `SDKSystemMessageSchema` (`coreSchemas.ts:1457-1494`)
        // declares — 18 in total, of which `fast_mode_state` is optional and so
        // absent here — and nothing else. `messaging_socket_path` is the 19th
        // key legacy may add under `feature('UDS_INBOX')`; it is never emitted.
        let expected: Vec<&str> = vec![
            "agents",
            "apiKeySource",
            "betas",
            "claude_code_version",
            "cwd",
            "mcp_servers",
            "model",
            "output_style",
            "permissionMode",
            "plugins",
            "session_id",
            "slash_commands",
            "skills",
            "subtype",
            "tools",
            "type",
            "uuid",
        ];
        let mut expected = expected;
        expected.sort();
        let mut actual: Vec<&str> = object.keys().map(String::as_str).collect();
        actual.sort();
        assert_eq!(actual, expected, "exact key set, fast_mode_state omitted");
        // Empty registries are `[]`, never dropped: legacy always assigns them.
        assert_eq!(object["tools"], json!([]));
        assert_eq!(object["betas"], json!([]));
        assert!(
            !object.contains_key("fast_mode_state"),
            "an unknown fast mode is omitted, not guessed as off"
        );
    }

    /// PROTO-010: a run with no allowlisted `--betas` has NO `betas` key.
    /// `filterAllowedSdkBetas` answers `undefined`, and legacy's
    /// `JSON.stringify` drops an undefined property; the Rust envelope used to
    /// serialise `betas: []`.
    #[test]
    fn system_init_omits_the_betas_key_when_there_are_none() {
        let writer = writer(&["--output-format", "stream-json", "--verbose"]);
        let inputs = SystemInitInputs {
            tools: &[],
            mcp_servers: &[],
            model: "m",
            permission_mode: crate::permissions::PermissionMode::Default,
            slash_commands: &[],
            api_key_source: "none",
            betas: None,
            cwd: "/w",
            session_id: "s",
            agents: &[],
            skills: &[],
            plugins: &[],
            claude_code_version: "0.0.1",
            output_style: "default",
            fast_mode_state: None,
            uuid: "u",
        };
        let message = build_system_init(&inputs).unwrap();
        let mut bytes = Vec::new();
        writer.write_message(&message, &mut bytes).unwrap();
        let line: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(
            line.get("betas").is_none(),
            "undefined getSdkBetas() must not serialize a key: {line}"
        );
        // The rest of the optional/required set is unaffected.
        assert_eq!(line["type"], "system");
        assert_eq!(line["subtype"], "init");
    }

    #[test]
    fn system_init_is_gated_to_stream_json_and_rejects_bad_schema_values() {
        let text_writer = writer(&["--output-format", "text"]);
        let json_writer = writer(&["--output-format", "json"]);
        let base = SystemInitInputs {
            tools: &["Agent".into()],
            mcp_servers: &[],
            model: "m",
            permission_mode: crate::permissions::PermissionMode::Plan,
            slash_commands: &[],
            api_key_source: "DOGE_API_KEY",
            betas: Some(&[]),
            cwd: "/w",
            session_id: "s",
            agents: &[],
            skills: &[],
            plugins: &[],
            claude_code_version: "0.0.1",
            output_style: "default",
            fast_mode_state: Some("on"),
            uuid: "u",
        };
        for writer in [&text_writer, &json_writer] {
            let mut bytes = Vec::new();
            let error = writer
                .write_system_init(&base, &mut bytes)
                .unwrap_err()
                .to_string();
            assert!(error.contains("stream-json"), "{error}");
            assert!(bytes.is_empty(), "no bytes may precede the format gate");
        }

        // "", a schema value legacy can never emit on this wire path, and
        // "AUTO": all outside the RUNTIME set (auth.ts:209-213).
        for bad_source in ["", "user", "AUTO"] {
            let mut bytes = Vec::new();
            let inputs = SystemInitInputs {
                api_key_source: bad_source,
                ..base.clone()
            };
            let error = writer(&["--output-format", "stream-json", "--verbose"])
                .write_system_init(&inputs, &mut bytes)
                .unwrap_err()
                .to_string();
            assert!(error.contains("apiKeySource"), "{error}");
            assert!(bytes.is_empty(), "validation precedes any byte");
        }
        let mut bytes = Vec::new();
        let error = writer(&["--output-format", "stream-json", "--verbose"])
            .write_system_init(
                &SystemInitInputs {
                    fast_mode_state: Some("warming"),
                    ..base.clone()
                },
                &mut bytes,
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains("fast_mode_state"), "{error}");
        assert!(bytes.is_empty(), "validation precedes any byte");

        for (session_id, uuid, expected) in [("", "u", "session_id"), ("s", "", "uuid")] {
            let error = build_system_init(&SystemInitInputs {
                session_id,
                uuid,
                ..base.clone()
            })
            .unwrap_err()
            .to_string();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn system_init_can_be_emitted_first_through_a_transaction() {
        let writer = writer(&["--output-format", "stream-json", "--verbose"]);
        let mut bytes = Vec::new();
        let mut transaction = OutputTransaction::new(&writer, &mut bytes);
        let inputs = SystemInitInputs {
            tools: &["Task".into()],
            mcp_servers: &[],
            model: "m",
            permission_mode: crate::permissions::PermissionMode::Default,
            slash_commands: &[],
            api_key_source: "/login managed key",
            betas: Some(&[]),
            cwd: "/w",
            session_id: "s",
            agents: &[],
            skills: &[],
            plugins: &[],
            claude_code_version: "0.0.1",
            output_style: "default",
            fast_mode_state: Some("off"),
            uuid: "u",
        };
        let message = build_system_init(&inputs).unwrap();
        transaction.emit_message(&message).unwrap();
        let turn = ProviderTurn {
            message_id: None,
            content: vec![ContentBlock::Text("ok".into())],
            tool_calls: vec![],
            usage: None,
            stop_reason: Some("end_turn".into()),
            status: TurnStatus::Completed,
        };
        transaction
            .emit_turn(
                &turn,
                OutputMetadata {
                    uuid: Some("a-1".into()),
                    session_id: Some("s".into()),
                    parent_tool_use_id: None,
                    ..Default::default()
                },
            )
            .unwrap();
        let lines: Vec<Value> = String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines[0]["subtype"], "init", "init is the first line");
        assert_eq!(lines[1]["type"], "assistant");
        // A non-`Agent` name is passed through untouched, so a registry that
        // already carries the legacy wire name is not rewritten twice.
        assert_eq!(lines[0]["tools"], json!(["Task"]));
    }

    #[test]
    fn sdk_compat_tool_name_matches_legacy_translation() {
        assert_eq!(sdk_compat_tool_name("Agent"), "Task");
        assert_eq!(sdk_compat_tool_name("Task"), "Task");
        assert_eq!(sdk_compat_tool_name("PowerShell"), "PowerShell");
        assert_eq!(sdk_compat_tool_name(""), "");
    }

    #[test]
    fn tool_progress_requires_stream_json_and_never_masks_the_provider_error() {
        let text_writer = writer(&["--output-format", "text"]);
        let frame = ToolProgressFrame {
            tool_use_id: "toolu-1".into(),
            tool_name: "PowerShell".into(),
            parent_tool_use_id: None,
            elapsed_time_seconds: 1.0,
            task_id: None,
            // PROTO-014 gates a *shell* frame in a local session, so this
            // writer-path test uses an MCP payload frame, which still reaches
            // the writer. The gate rule itself is covered by
            // `shell_tool_progress_is_dropped_unless_remote`.
            mcp: Some(json!({"type": "mcp_progress", "status": "progress"})),
        };
        let mut bytes = Vec::new();
        assert!(
            text_writer
                .write_tool_progress(&frame, OutputMetadata::default(), &mut bytes)
                .is_err()
        );
        assert!(bytes.is_empty());

        struct BrokenWriter;
        impl Write for BrokenWriter {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let writer = writer(&["--output-format", "stream-json", "--verbose"]);
        let mut broken = BrokenWriter;
        let mut transaction = OutputTransaction::new(&writer, &mut broken);
        let progress_error = transaction
            .emit_tool_progress(&frame, OutputMetadata::default())
            .unwrap_err();
        assert!(progress_error.to_string().contains("pipe closed"));
        // The provider's own failure stays the root cause of the exit code.
        let error = transaction.finish_failure(anyhow::anyhow!("provider HTTP 500"));
        assert!(error.to_string().contains("provider HTTP 500"));
        assert!(error.to_string().contains("stdout previously failed"));
        assert!(transaction.terminal_attempted());
    }

    /// Legacy `SDKResultSuccessSchema`/`SDKResultErrorSchema`
    /// (`src/entrypoints/sdk/coreSchemas.ts:1407-1451`) require the run
    /// statistics on BOTH terminal shapes, with these exact key spellings. The
    /// execution-error envelope reports legacy's hardcoded zero family
    /// (`src/cli/print.ts:2428-2445`); the success and ceiling-error shapes
    /// carry the run's real values. The writer previously had no test naming
    /// `RunStats` at all, so a rename or a dropped key could only have been
    /// caught by a consumer.
    ///
    /// The values are set through `with_run_stats` (the run-level source) while
    /// the per-call stats stay empty, which is the main.rs shape for a run whose
    /// identity is known before the turn.
    #[test]
    fn run_stats_reach_success_and_failure_envelopes_with_legacy_keys() {
        let mut models = Map::new();
        models.insert(
            "claude-sonnet-test".into(),
            json!({"input_tokens": 7, "output_tokens": 3}),
        );
        let run_stats = RunStats {
            duration_ms: Some(1_500),
            duration_api_ms: Some(700),
            num_turns: Some(2),
            stop_reason: Some(Some("end_turn".into())),
            total_cost_usd: Some(0.125),
            usage: Some(json!({"input_tokens": 7, "output_tokens": 3})),
            model_usage: Some(models),
            permission_denials: Some(vec![PermissionDenial {
                tool_name: "Bash".into(),
                tool_use_id: "toolu_test_1".into(),
                tool_input: json!({"command": "echo hi"}),
            }]),
            session_id: Some("session-test".into()),
            fast_mode_state: Some("cooldown".into()),
            uuid: Some("uuid-test".into()),
        };
        let writer = writer(&["--output-format", "json"]).with_run_stats(run_stats);

        let mut success = Vec::new();
        writer
            .write_final_result_with_stats("done", &RunStats::default(), &mut success)
            .unwrap();
        let success: Value = serde_json::from_slice(&success).unwrap();
        assert_eq!(success["type"], "result");
        assert_eq!(success["subtype"], "success");
        assert_eq!(success["duration_ms"], 1_500);
        assert_eq!(success["duration_api_ms"], 700);
        assert_eq!(success["num_turns"], 2);
        assert_eq!(success["stop_reason"], "end_turn");
        assert_eq!(success["total_cost_usd"], 0.125);
        assert_eq!(success["usage"]["input_tokens"], 7);
        assert_eq!(
            success["modelUsage"]["claude-sonnet-test"]["output_tokens"],
            3
        );
        assert_eq!(
            success["permission_denials"],
            json!([{
                "tool_name": "Bash",
                "tool_use_id": "toolu_test_1",
                "tool_input": {"command": "echo hi"}
            }])
        );
        assert_eq!(success["session_id"], "session-test");
        assert_eq!(success["uuid"], "uuid-test");
        // Legacy `fast_mode_state: getFastModeState(...)`
        // (`src/QueryEngine.ts:1147-1150`), one of the schema's three values
        // (`coreSchemas.ts:1422`).
        assert_eq!(success["fast_mode_state"], "cooldown");

        let mut failure = Vec::new();
        writer
            .write_failure_with_stats("provider exploded", &RunStats::default(), &mut failure)
            .unwrap();
        let failure: Value = serde_json::from_slice(&failure).unwrap();
        assert_eq!(failure["type"], "result");
        assert_eq!(failure["subtype"], "error_during_execution");
        assert_eq!(failure["is_error"], true);
        // Legacy's catch envelope hardcodes the zero family
        // (`src/cli/print.ts:2428-2445`): the execution-error result never
        // reports the run's counters, even when the run had progressed.
        assert_eq!(failure["duration_ms"], 0);
        assert_eq!(failure["duration_api_ms"], 0);
        assert_eq!(failure["num_turns"], 0);
        assert_eq!(failure["stop_reason"], serde_json::Value::Null);
        assert_eq!(failure["total_cost_usd"], 0);
        assert_eq!(failure["usage"]["output_tokens"], 0);
        assert_eq!(failure["usage"]["input_tokens"], 0);
        assert_eq!(failure["modelUsage"], json!({}));
        assert_eq!(failure["permission_denials"], json!([]));
        assert_eq!(failure["session_id"], "session-test");
        assert_eq!(failure["uuid"], "uuid-test");
        // Legacy's catch envelope (`src/cli/print.ts:2428-2445`) is the one
        // result shape that does not carry `fast_mode_state`; the envelopes
        // `QueryEngine` builds do (`QueryEngine.ts:994`, `:1037`, `:1096`,
        // `:1150`).
        assert!(
            !failure.as_object().unwrap().contains_key("fast_mode_state"),
            "the print.ts catch envelope reports no fast-mode state: {failure:?}"
        );
    }

    /// The run-level value is a FIELD-WISE fallback: a per-turn stats value
    /// overrides only the fields it carries, and every unset field still comes
    /// from `with_run_stats`. This is what lets a sub-agent report its own turn
    /// count without losing the process-wide session id.
    #[test]
    fn per_call_stats_override_run_stats_field_by_field() {
        let writer = writer(&["--output-format", "json"]).with_run_stats(RunStats {
            duration_ms: Some(1_000),
            num_turns: Some(1),
            session_id: Some("run-session".into()),
            ..RunStats::default()
        });
        let per_call = RunStats {
            num_turns: Some(5),
            uuid: Some("per-call-uuid".into()),
            ..RunStats::default()
        };
        let mut bytes = Vec::new();
        writer
            .write_final_result_with_stats("done", &per_call, &mut bytes)
            .unwrap();
        let envelope: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(envelope["num_turns"], 5, "per-call value must win");
        assert_eq!(
            envelope["duration_ms"], 1_000,
            "unset per-call field must fall back to the run value"
        );
        assert_eq!(envelope["session_id"], "run-session");
        assert_eq!(envelope["uuid"], "per-call-uuid");
    }

    /// `None` is "the caller has no source for this field" and OMITS the key;
    /// `Some(None)` is legacy's literal `stop_reason: null` for a run whose
    /// first turn never completed. The two must not collapse.
    #[test]
    fn an_unknown_run_stat_is_omitted_but_a_null_stop_reason_is_reported() {
        let default_writer = writer(&["--output-format", "json"]);
        assert!(
            default_writer.run_stats().is_empty(),
            "a fresh writer must not invent zeroes"
        );
        let mut bytes = Vec::new();
        default_writer
            .write_final_result_with_stats("done", &RunStats::default(), &mut bytes)
            .unwrap();
        let envelope: Value = serde_json::from_slice(&bytes).unwrap();
        for absent in [
            "duration_ms",
            "num_turns",
            "stop_reason",
            "permission_denials",
            "session_id",
        ] {
            assert!(
                envelope.get(absent).is_none(),
                "{absent} must be omitted when no source exists: {envelope}"
            );
        }
        // The four process-global totals are reported even at zero, because a
        // run that made no request really did spend nothing (`print.ts:2438`).
        assert!(envelope["duration_api_ms"].is_number());
        assert!(envelope["total_cost_usd"].is_number());
        assert!(envelope["usage"].is_object());
        assert!(envelope["modelUsage"].is_object());
        assert!(
            envelope["uuid"]
                .as_str()
                .is_some_and(|value| !value.is_empty()),
            "legacy's result carries a fresh uuid"
        );

        let null_writer = writer(&["--output-format", "json"]).with_run_stats(RunStats {
            stop_reason: Some(None),
            ..RunStats::default()
        });
        let mut bytes = Vec::new();
        null_writer
            .write_final_result_with_stats("done", &RunStats::default(), &mut bytes)
            .unwrap();
        let envelope: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(envelope["stop_reason"], Value::Null);
    }

    /// `with_run_clock` is the run-level wall-clock source: legacy arms
    /// `startTime` once per query (`QueryEngine.ts:241`) and reports
    /// `Date.now() - startTime` when the envelope is built. A caller that never
    /// sets `duration_ms` still gets the measured elapsed time.
    #[test]
    fn the_run_clock_supplies_duration_ms_when_the_caller_does_not() {
        let started = std::time::Instant::now() - std::time::Duration::from_millis(25);
        let writer = writer(&["--output-format", "json"]).with_run_clock(started);
        let mut bytes = Vec::new();
        writer
            .write_final_result_with_stats("done", &RunStats::default(), &mut bytes)
            .unwrap();
        let envelope: Value = serde_json::from_slice(&bytes).unwrap();
        let duration = envelope["duration_ms"]
            .as_u64()
            .unwrap_or_else(|| panic!("no duration_ms in {envelope}"));
        assert!(
            duration >= 25,
            "run clock must measure the elapsed time, got {duration}"
        );
    }

    /// `toSDKRateLimitInfo` (`mappers.ts:221-252`) is the wire mapping for the
    /// SDK `rate_limit_event`: every optional field is presence-based, an
    /// explicit `null` rides through, and internal-only keys such as
    /// `unifiedRateLimitFallbackAvailable` never leak.
    #[test]
    fn rate_limit_event_matches_the_sdk_envelope_and_drops_internal_fields() {
        let writer = writer(&["--output-format", "stream-json", "--verbose"]);
        let metadata = OutputMetadata {
            session_id: Some("session-r154".into()),
            uuid: Some("uuid-r154".into()),
            parent_tool_use_id: None,
            ..Default::default()
        };
        let mut bytes = Vec::new();
        writer
            .write_message(
                &StructuredMessage::RateLimitEvent {
                    limits: json!({
                        "status": "allowed_warning",
                        "resetsAt": "2026-11-14T12:00:00Z",
                        "utilization": 0.82,
                        "overageStatus": "disabled",
                        "overageResetsAt": Value::Null,
                        "surpassedThreshold": true,
                        "unifiedRateLimitFallbackAvailable": true,
                    }),
                    metadata,
                },
                &mut bytes,
            )
            .unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["type"], "rate_limit_event");
        assert_eq!(value["session_id"], "session-r154");
        assert_eq!(value["uuid"], "uuid-r154");
        let info = value["rate_limit_info"].as_object().unwrap();
        assert_eq!(info["status"], "allowed_warning");
        assert_eq!(info["resetsAt"], "2026-11-14T12:00:00Z");
        assert_eq!(info["utilization"], 0.82);
        assert_eq!(info["overageStatus"], "disabled");
        assert!(info.contains_key("overageResetsAt"));
        assert_eq!(info["overageResetsAt"], Value::Null);
        assert_eq!(info["surpassedThreshold"], true);
        assert!(
            !info.contains_key("unifiedRateLimitFallbackAvailable"),
            "internal fallback flag must be stripped: {info:?}"
        );
        assert!(
            !info.contains_key("rateLimitType"),
            "an absent optional field must stay omitted: {info:?}"
        );
    }

    /// Legacy's listener enqueues nothing when `toSDKRateLimitInfo` returns
    /// `undefined`, so a null/falsy limits object cannot produce a frame.
    #[test]
    fn rate_limit_event_requires_mapped_limits() {
        let writer = writer(&["--output-format", "stream-json", "--verbose"]);
        for limits in [Value::Null, json!(false), json!("")] {
            let mut bytes = Vec::new();
            assert!(
                writer
                    .write_message(
                        &StructuredMessage::RateLimitEvent {
                            limits,
                            metadata: OutputMetadata::default(),
                        },
                        &mut bytes,
                    )
                    .is_err(),
                "falsy limits must not emit a rate_limit_event"
            );
            assert!(bytes.is_empty());
        }
    }

    /// `print.ts:4019-4052`: history frames are not prompts. `assistant` and
    /// `system` replay into history, `control_response` echoes only in replay
    /// mode, transport bookkeeping is skipped, and every other type (including
    /// `control_request`, which has its own handling seam) stays rejected.
    #[test]
    fn stream_input_separates_prompts_history_and_ignored_frames() {
        let prompt = stream_input(&json!({
            "type": "user",
            "message": {"role": "user", "content": [{"type": "text", "text": "hello"}]},
        }))
        .unwrap();
        assert!(matches!(prompt, StreamInput::Prompt(text) if text == "hello"));

        let assistant = json!({
            "type": "assistant",
            "message": {"role": "assistant", "content": [{"type": "text", "text": "prior"}]},
            "uuid": "assistant-uuid",
        });
        assert!(
            matches!(stream_input(&assistant).unwrap(), StreamInput::Assistant(value) if value == assistant)
        );

        let system = json!({
            "type": "system",
            "subtype": "compact_boundary",
            "compact_metadata": {"trigger": "manual"},
        });
        assert!(matches!(
            stream_input(&system).unwrap(),
            StreamInput::System
        ));

        let control = json!({"type": "control_response", "response": {"subtype": "success"}});
        assert!(
            matches!(stream_input(&control).unwrap(), StreamInput::ControlResponse(value) if value == control)
        );

        for ignored in [
            json!({"type": "keep_alive"}),
            json!({"type": "update_environment_variables", "variables": {}}),
        ] {
            assert!(matches!(
                stream_input(&ignored).unwrap(),
                StreamInput::Ignore
            ));
        }

        for rejected in [
            json!({"type": "control_request", "request_id": "r"}),
            json!({"type": "result", "subtype": "success"}),
        ] {
            let error = stream_input(&rejected).unwrap_err().to_string();
            assert!(
                error.contains("unsupported stream-json input type"),
                "expected the legacy refusal, got {error}"
            );
        }
    }

    /// The history half of `toInternalMessages` plus `mutableMessages.push`:
    /// an assistant frame becomes one text-track turn and one rich turn that
    /// `history_alignment` can still match. Tool-bearing frames are not
    /// alignment-safe and are left out rather than corrupting the rich
    /// transcript on the next request.
    #[test]
    fn replay_assistant_message_returns_an_alignment_safe_rich_turn() {
        let (message, rich) = replay_assistant_message(&json!({
            "type": "assistant",
            "message": {
                "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "plan", "signature": "sig"},
                    {"type": "text", "text": "prior answer"},
                ],
            },
            "uuid": "replay-uuid",
        }))
        .unwrap();
        assert_eq!(message.role, "assistant");
        assert_eq!(message.content, "prior answer");
        assert_eq!(rich.role, "assistant");
        assert_eq!(rich.content.len(), 2);
        assert!(
            matches!(&rich.content[0], ContentBlock::Thinking { thinking, signature } if thinking == "plan" && signature == "sig")
        );
        assert!(matches!(&rich.content[1], ContentBlock::Text(text) if text == "prior answer"));

        assert!(
            replay_assistant_message(&json!({
                "type": "assistant",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "tool_use", "id": "t1", "name": "Read", "input": {}}],
                },
            }))
            .is_none(),
            "a tool-only assistant frame cannot join the text track"
        );
        assert!(
            replay_assistant_message(&json!({
                "type": "system",
                "subtype": "compact_boundary",
            }))
            .is_none()
        );
    }

    /// The echoed history frame is the SDK's own object, unchanged — legacy
    /// `output.enqueue(message)` does not rebuild it.
    #[test]
    fn replay_frames_serialize_verbatim_on_the_stream() {
        let writer = writer(&["--output-format", "stream-json", "--verbose"]);
        let frame = json!({
            "type": "assistant",
            "message": {"role": "assistant", "content": [{"type": "text", "text": "prior"}]},
            "session_id": "sdk-session",
            "parent_tool_use_id": Value::Null,
            "uuid": "frame-uuid",
        });
        let mut bytes = Vec::new();
        writer
            .write_message(
                &StructuredMessage::Replay {
                    value: frame.clone(),
                },
                &mut bytes,
            )
            .unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value, frame);
    }

    /// Legacy forwards the provider's raw event for **every** kind as a
    /// `stream_event` frame (`src/QueryEngine.ts:816-824`), so an SDK consumer
    /// sees the whole family (`message_start`, `content_block_start`, the
    /// deltas, `content_block_stop`, `message_delta`, `message_stop`) and can
    /// rebuild the assistant blocks and the turn's usage itself. The port used
    /// to emit only `content_block_delta`.
    #[test]
    fn partial_messages_forward_the_whole_legacy_stream_event_family() {
        use crate::api::{ProviderTurn, RichEvent, TurnStatus};
        let writer = writer(&[
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
        ]);
        let turn = ProviderTurn {
            message_id: Some("msg_1".into()),
            content: vec![ContentBlock::Text("hi".into())],
            tool_calls: vec![],
            usage: Some(json!({"input_tokens": 7, "output_tokens": 2})),
            stop_reason: Some("end_turn".into()),
            status: TurnStatus::Completed,
        };
        let mut bytes = Vec::new();
        let mut emit = |event: &RichEvent| {
            writer
                .write_rich_event(
                    event,
                    OutputMetadata {
                        session_id: Some("stream-session".into()),
                        uuid: Some("assistant-frame".into()),
                        ..Default::default()
                    },
                    &mut bytes,
                )
                .unwrap();
        };
        // The order a provider attempt produces them in: `message_start` data
        // first, then the block, then the closing `message_delta`/usage.
        emit(&RichEvent::Start);
        emit(&RichEvent::MessageId("msg_1".into()));
        emit(&RichEvent::Usage(
            json!({"input_tokens": 7, "output_tokens": 0}),
        ));
        emit(&RichEvent::FirstToken);
        emit(&RichEvent::Text("hi".into()));
        emit(&RichEvent::StopReason("end_turn".into()));
        emit(&RichEvent::Usage(
            json!({"input_tokens": 7, "output_tokens": 2}),
        ));
        emit(&RichEvent::Complete(turn));
        let lines: Vec<Value> = String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let kinds: Vec<&str> = lines
            .iter()
            .map(|line| {
                line["event"]["type"]
                    .as_str()
                    .or_else(|| line["type"].as_str())
                    .expect("every line is a stream_event or the assistant message")
            })
            .collect();
        // `message_stop` closes the family *after* the assistant message, which
        // legacy yields at `content_block_stop`
        // (`src/services/api/claude.ts:2309-2372`).
        assert_eq!(
            kinds,
            [
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_delta",
                "assistant",
                "message_stop",
            ]
        );
        assert_eq!(lines[0]["event"]["message"]["id"], "msg_1");
        assert_eq!(lines[0]["event"]["message"]["role"], "assistant");
        assert_eq!(lines[0]["event"]["message"]["usage"]["input_tokens"], 7);
        assert_eq!(
            lines[1]["event"]["content_block"],
            json!({"type": "text", "text": ""})
        );
        assert_eq!(lines[1]["event"]["index"], 0);
        assert_eq!(lines[3]["event"]["index"], 0);
        assert_eq!(lines[4]["event"]["delta"]["stop_reason"], "end_turn");
        assert!(lines[4]["event"]["delta"]["stop_sequence"].is_null());
        assert_eq!(lines[5]["event"]["usage"]["output_tokens"], 2);
        assert_eq!(lines[7]["event"], json!({"type": "message_stop"}));
        let mut ids = std::collections::HashSet::new();
        for frame in &lines {
            assert_eq!(frame["session_id"], "stream-session");
            assert!(ids.insert(frame["uuid"].as_str().unwrap()));
        }
        assert_eq!(lines[6]["uuid"], "assistant-frame");
    }

    /// The `tool_use` block boundaries. The adapter's `content_block_start`
    /// reaches this writer as a delta that carries the block's identity and no
    /// arguments (`providers.rs:3547-3550`; a real `input_json_delta` repeats
    /// neither, `:3579-3585`), and the completed call closes the block
    /// (`providers.rs:3637-3650`). `StreamingFallback` is an
    /// `options.onStreamingFallback` callback, not a wire event, so it emits
    /// nothing.
    #[test]
    fn partial_messages_wrap_a_streamed_tool_use_block() {
        use crate::api::RichEvent;
        let writer = writer(&[
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
        ]);
        let call = crate::tools::ToolCall {
            id: "call-1".into(),
            name: "Read".into(),
            input: json!({"file_path": "a.txt"}),
        };
        let mut bytes = Vec::new();
        let mut emit = |event: &RichEvent| {
            writer
                .write_rich_event(event, OutputMetadata::default(), &mut bytes)
                .unwrap();
        };
        emit(&RichEvent::Start);
        emit(&RichEvent::FirstToken);
        emit(&RichEvent::ToolUseDelta {
            index: 0,
            id: Some("call-1".into()),
            name: Some("Read".into()),
            arguments: String::new(),
        });
        emit(&RichEvent::ToolUseDelta {
            index: 0,
            id: None,
            name: None,
            arguments: "{\"file_path\":".into(),
        });
        emit(&RichEvent::StreamingFallback);
        emit(&RichEvent::ToolUse(call));
        let lines: Vec<Value> = String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let kinds: Vec<&str> = lines
            .iter()
            .map(|line| line["event"]["type"].as_str().unwrap())
            .collect();
        assert_eq!(
            kinds,
            [
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_delta",
                "content_block_stop",
            ],
            "a fallback emits no frame and the block closes once"
        );
        let start = &lines[1]["event"]["content_block"];
        assert_eq!(start["type"], "tool_use");
        assert_eq!(start["id"], "call-1");
        assert_eq!(start["name"], "Read");
        assert_eq!(start["input"], json!({}));
        assert_eq!(lines[1]["event"]["index"], 0);
        assert_eq!(
            lines[4]["event"],
            json!({"type": "content_block_stop", "index": 0})
        );
    }

    // ── PROTO-011..014: stream-json frame field parity ───────────────────────

    /// PROTO-011: legacy forwards the complete provider API message on the
    /// assistant frame (`normalizeMessage`, `queryHelpers.ts:110-117`). Keys and
    /// order are the measured capture
    /// (`probes/proto/legacy-stream.jsonl`): `id,type,role,model,content,
    /// stop_reason,stop_sequence,usage,context_management`. A streamed turn's
    /// assistant message is built at `content_block_stop` from the
    /// `message_start` skeleton, so its `usage` is the message_start usage and
    /// its `stop_reason` is still `null` (`claude.ts:2367-2386` writes the
    /// final values back only after the frame was yielded).
    #[test]
    fn assistant_frame_carries_the_full_legacy_api_message_in_order() {
        let writer = writer(&["--output-format", "stream-json", "--verbose"]);
        let metadata = OutputMetadata {
            uuid: Some("uuid-a".into()),
            session_id: Some("session-a".into()),
            model: Some("claude-sonnet-4-6".into()),
            ..Default::default()
        };
        let turn = ProviderTurn {
            message_id: Some("msg_probe".into()),
            content: vec![ContentBlock::Text("probe done".into())],
            tool_calls: vec![],
            usage: Some(json!({"input_tokens": 5, "output_tokens": 1})),
            stop_reason: Some("end_turn".into()),
            status: TurnStatus::Completed,
        };
        let mut bytes = Vec::new();
        let mut transaction = OutputTransaction::new(&writer, &mut bytes);
        transaction
            .emit_event(&RichEvent::Start, metadata.clone())
            .unwrap();
        transaction
            .emit_event(
                &RichEvent::Usage(json!({"input_tokens": 5, "output_tokens": 0})),
                metadata.clone(),
            )
            .unwrap();
        transaction
            .emit_event(&RichEvent::Text("probe done".into()), metadata.clone())
            .unwrap();
        transaction
            .emit_event(&RichEvent::StopReason("end_turn".into()), metadata.clone())
            .unwrap();
        transaction.emit_turn(&turn, metadata).unwrap();

        let raw = String::from_utf8(bytes).unwrap();
        let line = raw
            .lines()
            .find(|line| line.contains("\"type\":\"assistant\""))
            .expect("an assistant frame must be written");
        let expected = json!({
            "type": "assistant",
            "message": {
                "id": "msg_probe",
                "type": "message",
                "role": "assistant",
                "model": "claude-sonnet-4-6",
                "content": [{"type": "text", "text": "probe done"}],
                "stop_reason": null,
                "stop_sequence": null,
                "usage": {"input_tokens": 5, "output_tokens": 0},
                "context_management": null
            },
            "parent_tool_use_id": null,
            "session_id": "session-a",
            "uuid": "uuid-a"
        });
        assert_eq!(line, crate::json::stringify_js(&expected));
    }

    /// PROTO-012: legacy's user frame carries `timestamp` and the tool's
    /// structured `tool_use_result`, keeps `parent_tool_use_id: null` (the
    /// `normalizeMessage` user arm hardcodes it), and orders the tool_result
    /// block `tool_use_id,type,content,is_error` (`queryHelpers.ts:203-217`).
    #[test]
    fn user_tool_result_frame_carries_timestamp_and_tool_use_result_in_order() {
        let writer = writer(&["--output-format", "stream-json", "--verbose"]);
        let metadata = OutputMetadata {
            uuid: Some("uuid-u".into()),
            session_id: Some("session-u".into()),
            // Legacy ignores the transcript parent id on a user frame.
            parent_tool_use_id: Some("tu_probe_0".into()),
            timestamp: Some("2026-11-24T16:56:06.305Z".into()),
            tool_use_result: Some(json!({
                "stdout": "line1\nline2\nline3",
                "stderr": "",
                "interrupted": false,
                "isImage": false,
                "noOutputExpected": false
            })),
            ..Default::default()
        };
        let mut bytes = Vec::new();
        writer
            .write_message(
                &StructuredMessage::User {
                    content: vec![json!({
                        "type": "tool_result",
                        "tool_use_id": "tu_probe_0",
                        "content": "line1\nline2\nline3",
                        "is_error": false
                    })],
                    metadata,
                },
                &mut bytes,
            )
            .unwrap();

        let raw = String::from_utf8(bytes).unwrap();
        let expected = json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": [{
                    "tool_use_id": "tu_probe_0",
                    "type": "tool_result",
                    "content": "line1\nline2\nline3",
                    "is_error": false
                }]
            },
            "parent_tool_use_id": null,
            "session_id": "session-u",
            "uuid": "uuid-u",
            "timestamp": "2026-11-24T16:56:06.305Z",
            "tool_use_result": {
                "stdout": "line1\nline2\nline3",
                "stderr": "",
                "interrupted": false,
                "isImage": false,
                "noOutputExpected": false
            }
        });
        assert_eq!(raw.trim_end(), crate::json::stringify_js(&expected));
    }

    /// PROTO-013: the result envelope always carries `permission_denials`, and
    /// `modelUsage` reports the model's real limits instead of the placeholder
    /// zeros (`contextWindow: 200000`, `maxOutputTokens: 32000` for
    /// `claude-sonnet-4-6`, `cost-tracker.ts:272-274`).
    #[test]
    fn result_envelope_carries_permission_denials_and_real_model_limits() {
        let writer = writer(&["--output-format", "stream-json", "--verbose"]);
        let mut models = Map::new();
        models.insert(
            "claude-sonnet-4-6".to_owned(),
            json!({
                "inputTokens": 10,
                "outputTokens": 2,
                "cacheReadInputTokens": 0,
                "cacheCreationInputTokens": 0,
                "webSearchRequests": 0,
                "costUSD": 0.00006,
                "contextWindow": 0,
                "maxOutputTokens": 0
            }),
        );
        let mut stats = RunStats::default();
        stats.num_turns = Some(2);
        stats.session_id = Some("session-r".into());
        stats.model_usage = Some(models);
        stats.permission_denials = Some(Vec::new());

        let mut bytes = Vec::new();
        writer
            .write_final_result_with_stats("probe done", &stats, &mut bytes)
            .unwrap();
        let line: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(line["permission_denials"], json!([]));
        // The values are the same lookups legacy's `getModelUsage()` makes
        // (`cost-tracker.ts:272-274`), so the assertion compares against them
        // rather than pinning a number an env override would legitimately move.
        assert_eq!(
            line["modelUsage"]["claude-sonnet-4-6"]["contextWindow"],
            json!(crate::compact::model_context_window("claude-sonnet-4-6"))
        );
        assert_eq!(
            line["modelUsage"]["claude-sonnet-4-6"]["maxOutputTokens"],
            json!(crate::compact::model_max_output_tokens("claude-sonnet-4-6"))
        );
        // The probe measured the un-overridden default for this model.
        assert_eq!(
            crate::compact::model_output_token_limits("claude-sonnet-4-6").0,
            32_000
        );
    }

    /// PROTO-014: legacy forwards `tool_progress` only for a remote or
    /// container session (`queryHelpers.ts:161-168`). A plain shell frame is
    /// dropped; an MCP progress frame carries a payload the in-process legacy
    /// channel delivers, so it stays.
    #[test]
    fn shell_tool_progress_is_dropped_unless_remote() {
        let frame = ToolProgressFrame {
            tool_use_id: "tu_probe_0".into(),
            tool_name: "Bash".into(),
            parent_tool_use_id: None,
            elapsed_time_seconds: 0.0,
            task_id: None,
            mcp: None,
        };
        assert!(!tool_progress_is_forwardable(&frame, None, None));
        assert!(!tool_progress_is_forwardable(&frame, Some(""), None));
        assert!(!tool_progress_is_forwardable(&frame, Some("0"), None));
        assert!(tool_progress_is_forwardable(&frame, Some("1"), None));
        assert!(tool_progress_is_forwardable(&frame, Some("true"), None));
        assert!(tool_progress_is_forwardable(
            &frame,
            None,
            Some("container-1")
        ));
        assert!(!tool_progress_is_forwardable(&frame, None, Some("")));

        let mcp = ToolProgressFrame {
            mcp: Some(json!({"type": "mcp_progress", "status": "progress"})),
            ..frame
        };
        assert!(tool_progress_is_forwardable(&mcp, None, None));
    }
}
