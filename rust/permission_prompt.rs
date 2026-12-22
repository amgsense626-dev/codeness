//! `--permission-prompt-tool`: routing a would-ask permission decision to a
//! connected MCP tool.
//!
//! This is the decision path of `src/cli/print.ts:4147-4330` plus the result
//! schema at `src/utils/permissions/PermissionPromptToolResultSchema.ts`.
//!
//! # What is ported here
//!
//! * **Prompt-tool selection** — [`select_permission_prompt_tool`] reproduces
//!   `getCanUseToolFn`'s three-way split (`print.ts:4267-4293`) together with
//!   the SDK-URL override (`print.ts:802-805`): an SDK socket always routes
//!   through `'stdio'`; an absent *or empty* name means policy only; anything
//!   else names an MCP tool.
//! * **Lazy resolution by name** — [`LazyMcpPromptTool`] is the port of the
//!   per-call closure at `print.ts:4294-4324`. MCP servers connect
//!   incrementally in print mode, so the tool list is read on the *first*
//!   permission prompt and the resolved name is cached for the rest of the
//!   session. [`resolve_permission_prompt_tool`] does the lookup with
//!   [`tool_matches_name`] (the port of `Tool.ts:348-353`, name or alias) and
//!   produces the two fatal error strings of `print.ts:4311-4322` verbatim.
//! * **The exact prompt payload** — [`PromptToolRequest`] is the object
//!   `permissionPromptTool.call({ tool_name, input, tool_use_id })` receives
//!   (`print.ts:4211-4216`).
//! * **Reply parsing** — [`parse_permission_prompt_reply`] is
//!   `safeParseJSON` (`src/utils/json.ts:45-55`) followed by the zod union
//!   (`PermissionPromptToolResultSchema.ts:44-77`), reusing
//!   [`crate::structured_io::parse_permission_prompt_result`] rather than
//!   declaring a second result type. `updatedPermissions` entries are
//!   validated against `PermissionUpdateSchema.ts:44-74` and the whole array
//!   degrades to absent on the first malformed entry, matching the
//!   `.catch(undefined)` at `:50-59`.
//! * **Result → decision mapping** — [`permission_prompt_reply_to_decision`]
//!   reproduces `permissionPromptToolResultToPermissionDecision`
//!   (`PermissionPromptToolResultSchema.ts:84-127`): allow carries
//!   `updatedInput` and permission updates, an empty `updatedInput` object
//!   falls back to the original input (`:107-111`), and deny carries the
//!   host's message plus `interrupt` (`:117-122`).
//! * **Abort handling** — the two deny-with-`'Permission prompt was
//!   aborted.'` returns (`print.ts:4192-4203`, `:4225-4235`) are preserved as
//!   [`CanUseToolAnswer::Aborted`], checked before and after the invocation.
//! * **Result-block validation** — [`reply_text_from_tool_data`] ports
//!   `print.ts:4240-4252`, including the exact user-visible error string.
//! * **Advertised-pool exclusion** — [`excludes_permission_prompt_tool`] is
//!   the filter at `print.ts:827-832` and `:1487-1491`.
//!
//! # The invocation seam
//!
//! A live MCP server is modelled by [`PermissionPromptInvoker`]:
//!
//! * [`PermissionPromptInvoker::name`] is legacy `tool.name` — the prompt
//!   tool's own name, which is what `decisionReason.permissionPromptToolName`
//!   records (`PermissionPromptToolResultSchema.ts:92`).
//! * [`PermissionPromptInvoker::call`] receives the [`PromptToolRequest`] and
//!   returns the tool result's `data` (`print.ts:4241`): for an MCP tool that
//!   is the MCP content-block array, whose first block must be
//!   `{ "type": "text", "text": "<json>" }`. An `Err` is legacy's rejected
//!   `call` promise and is surfaced as [`CanUseToolError::ToolCall`]. The
//!   implementation must not consult process globals; every decision the port
//!   makes is a function of the arguments, which is what makes
//!   [`can_use_tool_with_permission_prompt`] testable without a server.
//!
//! # Deliberate divergences (all visible to callers)
//!
//! * **Abort cannot interrupt a blocked call.** Legacy races the tool promise
//!   against `combinedSignal` (`print.ts:4188-4222`). This port is
//!   synchronous: `is_aborted` is consulted before and after `call`, so an
//!   invocation that blocks forever still blocks. The abort *outcome* (deny
//!   with the legacy message) is identical once the check runs.
//! * **`permissionPromptTool` decision reasons are carried, not typed.** The
//!   Rust [`crate::permissions::DecisionReason`] has no
//!   `permissionPromptTool` variant (and this lane may not edit
//!   `permissions.rs`), so [`CanUseToolAnswer`] carries `prompt_tool` (the
//!   legacy `permissionPromptToolName`) itself. For a prompt-tool denial the
//!   model-facing text is [`CanUseToolAnswer::message`], **not**
//!   `PermissionDecision::message`, which would render the generic
//!   `Permission to use … has been denied.` sentence.
//! * **Applying permission updates stays caller-side.** Legacy mutates
//!   `toolPermissionContext` and calls `persistPermissionUpdates`
//!   (`PermissionPromptToolResultSchema.ts:96-106`). [`CanUseToolAnswer::Allow`]
//!   returns the raw updates; the orchestrator applies/persists them.
//! * **`decisionClassification` / `toolUseID`** are parsed and returned as
//!   metadata (`PermissionPromptToolResultSchema.ts:60-61`, `:70-71`). A
//!   malformed classification degrades to `None` (legacy `.catch(undefined)`);
//!   a non-string `toolUseID` rejects, as the zod schema does.
//! * **Key order** in [`PromptToolRequest::to_value`] is serde_json's map
//!   order, not legacy's insertion order; JSON object order is not semantic.
//! * **The `'stdio'` path** reuses [`crate::structured_io`] directly
//!   ([`can_use_tool_via_structured_io`] over [`CanUseToolRoundTrip`]); the
//!   legacy hook-vs-SDK race inside `createCanUseTool`
//!   (`src/cli/structuredIO.ts:561-657`) stays caller-side, exactly as
//!   `structured_io`'s header already documents. Round 144 supplied the
//!   turn-loop caller: `tool_loop::dispatch_call_via_sdk_permission` builds the
//!   payload and honours the host's allow/deny under `--sdk-url`.

use crate::permissions::{PermissionDecision, PermissionOutcome};
use crate::structured_io::{
    CanUseToolRequest, CanUseToolRoundTrip, PermissionPromptResult, RequestFailure,
};
use serde_json::{Map, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// `print.ts:4196` / `:4228`.
pub const ABORTED_MESSAGE: &str = "Permission prompt was aborted.";

/// `print.ts:4250`.
pub const INVALID_RESULT_MESSAGE: &str = "Permission prompt tool returned an invalid result. Expected a single text block param with type=\"text\" and a string text value.";

/// A permission reply is a small control payload, never a document. Reject a
/// pathological tool response before it can be parsed into an unbounded value;
/// the caller treats this like every other invalid reply and denies safely.
pub const MAX_PERMISSION_PROMPT_REPLY_BYTES: usize = 256 * 1024;

/// Prompt tools are interactive and must not use the much longer general MCP
/// tools/call deadline.
const PERMISSION_PROMPT_TIMEOUT: Duration = Duration::from_secs(30);
const PERMISSION_PROMPT_CANCELLED_OR_TIMED_OUT: &str =
    "MCP permission prompt was cancelled or timed out";

/// The sentinel that selects the SDK stdio round-trip (`print.ts:4273`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const STDIO_TOOL_NAME: &str = "stdio";

// ---------------------------------------------------------------------------
// Tool name matching (`src/Tool.ts:348-353`)
// ---------------------------------------------------------------------------

/// Port of `toolMatchesName` (`src/Tool.ts:348-353`): a tool answers to its
/// primary name or any alias it advertises. Legacy's `aliases?.includes(name)`
/// is exactly a membership test, so an empty slice never matches.
pub fn tool_matches_name(name: &str, aliases: &[String], target: &str) -> bool {
    name == target || aliases.iter().any(|alias| alias == target)
}

// ---------------------------------------------------------------------------
// Selection (`print.ts:802-805`, `:4267-4293`)
// ---------------------------------------------------------------------------

/// Which prompting strategy `--permission-prompt-tool` selects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum PermissionPromptStrategy<'a> {
    /// `permissionPromptToolName === 'stdio'`: delegate to the SDK host
    /// through [`crate::structured_io`] (`print.ts:4273-4275`).
    Stdio,
    /// No flag (or the empty string, which is falsy in JS): run the policy
    /// check only (`print.ts:4276-4293`).
    PolicyOnly,
    /// A connected MCP tool, resolved lazily on the first prompt
    /// (`print.ts:4294-4324`).
    Mcp(&'a str),
}

/// `print.ts:802-805` then `:4273-4293`.
///
/// `sdk_url` is `options.sdkUrl`: when set, legacy forces `'stdio'` before the
/// three-way split. An empty string is treated as absent because legacy's
/// second test is `if (!permissionPromptToolName)`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn select_permission_prompt_tool<'a>(
    sdk_url: bool,
    permission_prompt_tool_name: Option<&'a str>,
) -> PermissionPromptStrategy<'a> {
    if sdk_url {
        return PermissionPromptStrategy::Stdio;
    }
    match permission_prompt_tool_name {
        None | Some("") => PermissionPromptStrategy::PolicyOnly,
        Some(STDIO_TOOL_NAME) => PermissionPromptStrategy::Stdio,
        Some(name) => PermissionPromptStrategy::Mcp(name),
    }
}

// ---------------------------------------------------------------------------
// MCP tool descriptors and lazy resolution (`print.ts:4294-4324`)
// ---------------------------------------------------------------------------

/// One entry of `getMcpTools()` (`print.ts:4307`) as the selection needs it.
///
/// `is_mcp_tool` models `inputJSONSchema !== undefined` (`print.ts:4317`): MCP
/// tools always carry one, built-in tools never do. The schema's *content* is
/// irrelevant here — legacy tests truthiness, and `{}` is truthy.
#[derive(Clone, Debug, PartialEq)]
pub struct PromptToolDescriptor {
    pub name: String,
    pub aliases: Vec<String>,
    pub is_mcp_tool: bool,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl PromptToolDescriptor {
    /// A connected MCP tool (the normal case).
    pub fn mcp(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            aliases: Vec::new(),
            is_mcp_tool: true,
        }
    }

    /// A built-in tool: reachable by [`tool_matches_name`], but the second
    /// validation at `print.ts:4317-4322` refuses it.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn builtin(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            aliases: Vec::new(),
            is_mcp_tool: false,
        }
    }

    pub fn with_aliases<I, S>(mut self, aliases: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.aliases = aliases.into_iter().map(Into::into).collect();
        self
    }
}

/// Why resolving `--permission-prompt-tool` failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CanUseToolError {
    /// `print.ts:4311-4316`: the named tool is not among the connected MCP
    /// tools. Legacy writes this to stderr and calls `gracefulShutdownSync(1)`.
    ToolNotFound(String),
    /// `print.ts:4317-4322`: the name matched a tool, but not an MCP tool.
    /// Also fatal at startup.
    NotMcpTool(String),
    /// `print.ts:4249-4251`: the tool result was not one text block.
    InvalidToolResult,
    /// `permissionToolOutputSchema().parse` rejected the reply
    /// (`print.ts:4254-4256`). Legacy throws a ZodError; this text is ours.
    InvalidReply(String),
    /// The prompt tool's own `call` rejected (`print.ts:4211-4222`).
    ToolCall(String),
    /// The `'stdio'` round-trip failed (`structured_io::request_can_use_tool`).
    Stdio(RequestFailure),
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl CanUseToolError {
    /// The user-visible text. For the two fatal resolution errors this is
    /// byte-identical to the legacy template; [`Self::stderr_line`] adds the
    /// trailing newline legacy writes.
    pub fn message(&self) -> String {
        self.to_string()
    }

    /// `process.stderr.write(\`${error}\n\`)` (`print.ts:4313`, `:4319`).
    /// `None` for errors legacy never writes itself.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn stderr_line(&self) -> Option<String> {
        match self {
            Self::ToolNotFound(message) | Self::NotMcpTool(message) => Some(format!("{message}\n")),
            _ => None,
        }
    }

    /// `gracefulShutdownSync(1)` follows the stderr write at
    /// `print.ts:4314`/`:4320`; the orchestrator owns that call.
    pub fn requires_process_shutdown(&self) -> bool {
        matches!(self, Self::ToolNotFound(_) | Self::NotMcpTool(_))
    }
}

impl std::fmt::Display for CanUseToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ToolNotFound(message) | Self::NotMcpTool(message) => f.write_str(message),
            Self::InvalidToolResult => f.write_str(INVALID_RESULT_MESSAGE),
            Self::InvalidReply(detail) => {
                write!(
                    f,
                    "permission prompt tool returned an invalid reply: {detail}"
                )
            }
            Self::ToolCall(detail) => f.write_str(detail),
            Self::Stdio(failure) => write!(f, "permission prompt request failed: {failure:?}"),
        }
    }
}

impl std::error::Error for CanUseToolError {}

/// `mcpTools.find(t => toolMatchesName(t, name))` (`print.ts:4308-4310`), then
/// the two validations at `:4311-4322`.
///
/// The "Available MCP tools" list is every connected tool's primary name
/// joined with `", "`, and the literal `none` when the list is empty — legacy's
/// `join(', ') || 'none'`.
pub fn resolve_permission_prompt_tool<'a>(
    requested: &str,
    mcp_tools: &'a [PromptToolDescriptor],
) -> Result<&'a PromptToolDescriptor, CanUseToolError> {
    let Some(tool) = mcp_tools
        .iter()
        .find(|tool| tool_matches_name(&tool.name, &tool.aliases, requested))
    else {
        let available = if mcp_tools.is_empty() {
            "none".to_string()
        } else {
            mcp_tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        return Err(CanUseToolError::ToolNotFound(format!(
            "Error: MCP tool {requested} (passed via --permission-prompt-tool) not found. Available MCP tools: {available}"
        )));
    };
    if !tool.is_mcp_tool {
        return Err(CanUseToolError::NotMcpTool(format!(
            "Error: tool {requested} (passed via --permission-prompt-tool) must be an MCP tool"
        )));
    }
    Ok(tool)
}

/// The first-call resolution closure at `print.ts:4297-4324`.
///
/// Legacy caches the constructed `CanUseToolFn` (`resolved`); caching the
/// resolved *name* carries the same semantics: `get_mcp_tools` is consulted
/// exactly once, on the first permission prompt, and a later prompt never
/// re-reads the (still-growing) connect list.
///
/// A failed first resolution returns `Err` and leaves the cache empty, exactly
/// as legacy leaves `resolved` null — but legacy then shuts the process down,
/// so the retry is unreachable in practice.
#[derive(Clone, Debug, Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct LazyMcpPromptTool {
    requested: String,
    resolved: Option<String>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl LazyMcpPromptTool {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(requested: impl Into<String>) -> Self {
        Self {
            requested: requested.into(),
            resolved: None,
        }
    }

    pub fn requested(&self) -> &str {
        &self.requested
    }

    /// `Some` once the first prompt has resolved the tool.
    pub fn resolved_name(&self) -> Option<&str> {
        self.resolved.as_deref()
    }

    /// Resolve on first call; return the cached name afterwards.
    pub fn resolve_first_call(
        &mut self,
        get_mcp_tools: &mut dyn FnMut() -> Vec<PromptToolDescriptor>,
    ) -> Result<String, CanUseToolError> {
        if let Some(name) = &self.resolved {
            return Ok(name.clone());
        }
        let tools = get_mcp_tools();
        let name = resolve_permission_prompt_tool(&self.requested, &tools)?
            .name
            .clone();
        self.resolved = Some(name.clone());
        Ok(name)
    }
}

// ---------------------------------------------------------------------------
// Advertised-pool exclusion (`print.ts:827-832`, `:1487-1491`)
// ---------------------------------------------------------------------------

/// Whether a tool must be removed from the advertised pool because it is the
/// permission-prompt tool. Legacy only filters when the option is truthy, so
/// `None`/`""` exclude nothing.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn excludes_permission_prompt_tool(
    name: &str,
    aliases: &[String],
    permission_prompt_tool_name: Option<&str>,
) -> bool {
    match permission_prompt_tool_name {
        Some(requested) if !requested.is_empty() => tool_matches_name(name, aliases, requested),
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// The invocation seam
// ---------------------------------------------------------------------------

/// The resolved MCP permission-prompt tool.
///
/// Implementors stand in for a connected MCP server. See the module header for
/// the contract; the short version is: [`Self::call`] gets the exact
/// `{tool_name, input, tool_use_id}` object legacy builds at `print.ts:4211-4216`
/// and returns the tool result's `data` (`print.ts:4241`), i.e. the MCP
/// content-block array.
pub trait PermissionPromptInvoker {
    /// The prompt tool's primary name (`tool.name`).
    fn name(&self) -> &str;

    /// `tool.call(request, …)`. `Err` is legacy's rejected promise and is
    /// surfaced verbatim as [`CanUseToolError::ToolCall`].
    fn call(
        &mut self,
        request: &PromptToolRequest,
        is_aborted: &(dyn Fn() -> bool + Sync),
    ) -> Result<Value, String>;
}

/// The payload object at `print.ts:4211-4216`.
#[derive(Clone, Debug, PartialEq)]
pub struct PromptToolRequest {
    /// The tool *being checked* (`tool.name`), not the prompt tool.
    pub tool_name: String,
    pub input: Value,
    /// `toolUseId`; `None` is legacy's `undefined`, which `JSON.stringify`
    /// drops from the wire object.
    pub tool_use_id: Option<String>,
}

impl PromptToolRequest {
    pub fn new(tool_name: impl Into<String>, input: Value, tool_use_id: Option<&str>) -> Self {
        Self {
            tool_name: tool_name.into(),
            input,
            tool_use_id: tool_use_id.map(str::to_string),
        }
    }

    /// Serialize to the object legacy passes to `call`.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert(
            "tool_name".to_string(),
            Value::String(self.tool_name.clone()),
        );
        map.insert("input".to_string(), self.input.clone());
        if let Some(tool_use_id) = &self.tool_use_id {
            map.insert(
                "tool_use_id".to_string(),
                Value::String(tool_use_id.clone()),
            );
        }
        Value::Object(map)
    }
}

// ---------------------------------------------------------------------------
// Reply parsing (`src/utils/json.ts:45-55`,
// `PermissionPromptToolResultSchema.ts:34-77`)
// ---------------------------------------------------------------------------

/// `decisionClassification` (`PermissionPromptToolResultSchema.ts:37-42`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecisionClassification {
    UserTemporary,
    UserPermanent,
    UserReject,
}

impl DecisionClassification {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "user_temporary" => Some(Self::UserTemporary),
            "user_permanent" => Some(Self::UserPermanent),
            "user_reject" => Some(Self::UserReject),
            _ => None,
        }
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UserTemporary => "user_temporary",
            Self::UserPermanent => "user_permanent",
            Self::UserReject => "user_reject",
        }
    }
}

/// A validated reply: the shared [`PermissionPromptResult`] plus the two
/// optional metadata fields legacy spreads onto the decision
/// (`PermissionPromptToolResultSchema.ts:60-61`, `:70-71`).
#[derive(Clone, Debug, PartialEq)]
pub struct PermissionPromptReply {
    pub result: PermissionPromptResult,
    pub tool_use_id: Option<String>,
    pub decision_classification: Option<DecisionClassification>,
}

impl PermissionPromptReply {
    /// The `'stdio'` path's reply, which does not carry the host-only extras.
    pub fn from_result(result: PermissionPromptResult) -> Self {
        Self {
            result,
            tool_use_id: None,
            decision_classification: None,
        }
    }
}

/// `safeParseJSON` (`src/utils/json.ts:45-55`): falsy input is `null`, a parse
/// failure is `null`, and a BOM is stripped first. `None` is that `null`.
fn safe_parse_json(text: &str) -> Option<Value> {
    if text.is_empty() {
        return None;
    }
    let stripped = text.strip_prefix('\u{feff}').unwrap_or(text);
    serde_json::from_str(stripped).ok()
}

/// One `PermissionUpdate` (`PermissionUpdateSchema.ts:44-74`).
///
/// Validation only — the caller applies updates. Entries are validated because
/// the zod array schema at `PermissionPromptToolResultSchema.ts:50-59` is
/// wrapped in `.catch(undefined)`: one malformed entry drops the *whole* array
/// rather than rejecting the allow.
pub(crate) fn permission_update_is_valid(update: &Value) -> bool {
    const DESTINATIONS: [&str; 5] = [
        "userSettings",
        "projectSettings",
        "localSettings",
        "session",
        "cliArg",
    ];
    const MODES: [&str; 5] = [
        "acceptEdits",
        "bypassPermissions",
        "default",
        "dontAsk",
        "plan",
    ];
    fn in_list(list: &[&str], value: Option<&Value>) -> bool {
        value
            .and_then(Value::as_str)
            .is_some_and(|text| list.contains(&text))
    }
    fn rules_valid(rules: Option<&Value>) -> bool {
        let Some(rules) = rules.and_then(Value::as_array) else {
            return false;
        };
        rules.iter().all(|rule| {
            rule.get("toolName").and_then(Value::as_str).is_some()
                && match rule.get("ruleContent") {
                    None | Some(Value::Null) => true,
                    Some(Value::String(_)) => true,
                    Some(_) => false,
                }
        })
    }

    let Some(kind) = update.get("type").and_then(Value::as_str) else {
        return false;
    };
    match kind {
        "addRules" | "replaceRules" | "removeRules" => {
            rules_valid(update.get("rules"))
                && in_list(&["allow", "deny", "ask"], update.get("behavior"))
                && in_list(&DESTINATIONS, update.get("destination"))
        }
        "setMode" => {
            in_list(&MODES, update.get("mode")) && in_list(&DESTINATIONS, update.get("destination"))
        }
        "addDirectories" | "removeDirectories" => {
            update
                .get("directories")
                .and_then(Value::as_array)
                .is_some_and(|dirs| dirs.iter().all(Value::is_string))
                && in_list(&DESTINATIONS, update.get("destination"))
        }
        _ => false,
    }
}

/// Parse the text block a permission-prompt tool answered with
/// (`print.ts:4253-4256`): `safeParseJSON` followed by the union schema.
///
/// Validation is delegated to
/// [`crate::structured_io::parse_permission_prompt_result`], the same parser
/// the `'stdio'` path uses; this function adds the two host-only fields and the
/// `updatedPermissions` element check described on
/// [`permission_update_is_valid`].
pub fn parse_permission_prompt_reply(text: &str) -> Result<PermissionPromptReply, CanUseToolError> {
    if text.len() > MAX_PERMISSION_PROMPT_REPLY_BYTES {
        return Err(CanUseToolError::InvalidReply(format!(
            "reply is {} bytes; the maximum is {MAX_PERMISSION_PROMPT_REPLY_BYTES}",
            text.len()
        )));
    }
    let value = safe_parse_json(text).ok_or_else(|| {
        CanUseToolError::InvalidReply(
            "reply text is empty, has a BOM-only body, or is not valid JSON".to_string(),
        )
    })?;
    let mut result = crate::structured_io::parse_permission_prompt_result(&value)
        .map_err(CanUseToolError::InvalidReply)?;

    if let PermissionPromptResult::Allow {
        updated_permissions,
        ..
    } = &mut result
    {
        let malformed = updated_permissions
            .as_ref()
            .is_some_and(|updates| !updates.iter().all(permission_update_is_valid));
        if malformed {
            *updated_permissions = None;
        }
    }

    // `interrupt: z.boolean().optional()` on the deny branch — a non-boolean
    // rejects there, while the key is merely stripped on the allow branch
    // (`PermissionPromptToolResultSchema.ts:60-70`). The shared parser is
    // lenient (`as_bool().unwrap_or(false)`), so the strictness lives here.
    if matches!(result, PermissionPromptResult::Deny { .. })
        && value
            .get("interrupt")
            .is_some_and(|interrupt| !interrupt.is_boolean())
    {
        return Err(CanUseToolError::InvalidReply(
            "interrupt must be a boolean when present".to_string(),
        ));
    }

    // `toolUseID: z.string().optional()` — a non-string rejects.
    let tool_use_id = match value.get("toolUseID") {
        None | Some(Value::Null) => None,
        Some(Value::String(id)) => Some(id.clone()),
        Some(_) => {
            return Err(CanUseToolError::InvalidReply(
                "toolUseID must be a string when present".to_string(),
            ));
        }
    };
    // `.enum([...]).optional().catch(undefined)` — a bad value degrades.
    let decision_classification = value
        .get("decisionClassification")
        .and_then(Value::as_str)
        .and_then(DecisionClassification::parse);

    Ok(PermissionPromptReply {
        result,
        tool_use_id,
        decision_classification,
    })
}

/// `print.ts:4240-4252`: the tool result's `data` must be an array whose first
/// element is `{ type: "text", text: <string> }`.
pub fn reply_text_from_tool_data(data: &Value) -> Result<&str, CanUseToolError> {
    let block = data
        .as_array()
        .and_then(|blocks| blocks.first())
        .ok_or(CanUseToolError::InvalidToolResult)?;
    if block.get("type").and_then(Value::as_str) != Some("text") {
        return Err(CanUseToolError::InvalidToolResult);
    }
    match block.get("text") {
        Some(Value::String(text)) => Ok(text),
        _ => Err(CanUseToolError::InvalidToolResult),
    }
}

// ---------------------------------------------------------------------------
// Result → decision (`PermissionPromptToolResultSchema.ts:84-127`)
// ---------------------------------------------------------------------------

/// The outcome of a `CanUseToolFn` call.
///
/// [`CanUseToolAnswer::Policy`] is legacy's early `return mainPermissionResult`
/// (`print.ts:4170-4176`); the other variants are the prompt tools' answers.
#[derive(Clone, Debug, PartialEq)]
pub enum CanUseToolAnswer {
    /// The policy check already decided (allow, deny, or an unknown tool).
    Policy(PermissionDecision),
    Allow {
        /// `Some` only for a non-empty `updatedInput`; `None` is legacy's
        /// "empty object ⇒ use the original input"
        /// (`PermissionPromptToolResultSchema.ts:107-111`).
        updated_input: Option<Value>,
        /// Raw `PermissionUpdate` values. Legacy applies them to
        /// `toolPermissionContext` and persists them (`:96-106`); that stays
        /// with the orchestrator.
        updated_permissions: Vec<Value>,
        tool_use_id: Option<String>,
        decision_classification: Option<DecisionClassification>,
        /// Legacy `decisionReason.permissionPromptToolName`.
        prompt_tool: String,
    },
    Deny {
        /// The model-facing denial text the host supplied.
        message: String,
        /// `interrupt` also aborts the session controller (`:117-122`); see
        /// [`CanUseToolAnswer::aborts_session`].
        interrupt: bool,
        tool_use_id: Option<String>,
        decision_classification: Option<DecisionClassification>,
        prompt_tool: String,
    },
    /// The prompt was aborted before or during the call
    /// (`print.ts:4192-4203`, `:4225-4235`).
    Aborted { prompt_tool: String },
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl CanUseToolAnswer {
    /// The decision to record. Prompt-tool denials use the host's message, so
    /// render [`Self::message`] instead of `PermissionDecision::message`.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn decision(&self) -> PermissionDecision {
        match self {
            Self::Policy(decision) => *decision,
            Self::Allow { .. } => PermissionDecision::Allow,
            Self::Deny { .. } | Self::Aborted { .. } => PermissionDecision::Deny,
        }
    }

    /// The legacy `PermissionResult.message`: the host's deny text, the abort
    /// text, or — for a policy passthrough — the policy's own text.
    pub fn message(&self, tool_name: &str, input: &Value) -> Option<String> {
        match self {
            Self::Policy(decision) => decision.message(tool_name, Some(input)),
            Self::Allow { .. } => None,
            Self::Deny { message, .. } => Some(message.clone()),
            Self::Aborted { .. } => Some(ABORTED_MESSAGE.to_string()),
        }
    }

    /// `Some` means "replace the call's input with this object"; `None` means
    /// "run with the original input".
    pub fn updated_input(&self) -> Option<&Value> {
        match self {
            Self::Allow { updated_input, .. } => updated_input.as_ref(),
            _ => None,
        }
    }

    pub fn updated_permissions(&self) -> &[Value] {
        match self {
            Self::Allow {
                updated_permissions,
                ..
            } => updated_permissions,
            _ => &[],
        }
    }

    pub fn interrupt(&self) -> bool {
        matches!(
            self,
            Self::Deny {
                interrupt: true,
                ..
            }
        )
    }

    /// Legacy calls `toolUseContext.abortController.abort()` on a deny with
    /// `interrupt` (`PermissionPromptToolResultSchema.ts:117-122`).
    pub fn aborts_session(&self) -> bool {
        self.interrupt()
    }

    pub fn prompt_tool(&self) -> Option<&str> {
        match self {
            Self::Policy(_) => None,
            Self::Allow { prompt_tool, .. }
            | Self::Deny { prompt_tool, .. }
            | Self::Aborted { prompt_tool } => Some(prompt_tool),
        }
    }
}

/// Normalize a validated reply to a [`CanUseToolAnswer`]
/// (`PermissionPromptToolResultSchema.ts:84-127`).
///
/// `input` is the original tool input; it is only read by the caller through
/// [`CanUseToolAnswer::updated_input`] returning `None`.
pub fn permission_prompt_reply_to_decision(
    reply: &PermissionPromptReply,
    prompt_tool_name: &str,
) -> CanUseToolAnswer {
    match &reply.result {
        PermissionPromptResult::Allow {
            updated_input,
            updated_permissions,
        } => CanUseToolAnswer::Allow {
            updated_input: if updated_input.is_empty() {
                None
            } else {
                Some(Value::Object(updated_input.clone()))
            },
            updated_permissions: updated_permissions.clone().unwrap_or_default(),
            tool_use_id: reply.tool_use_id.clone(),
            decision_classification: reply.decision_classification,
            prompt_tool: prompt_tool_name.to_string(),
        },
        PermissionPromptResult::Deny { message, interrupt } => CanUseToolAnswer::Deny {
            message: message.clone(),
            interrupt: *interrupt,
            tool_use_id: reply.tool_use_id.clone(),
            decision_classification: reply.decision_classification,
            prompt_tool: prompt_tool_name.to_string(),
        },
    }
}

// ---------------------------------------------------------------------------
// The decision path (`print.ts:4149-4263`, `:4298-4330`)
// ---------------------------------------------------------------------------

/// Everything one `CanUseToolFn` invocation receives that the port needs.
#[derive(Clone, Copy, Debug)]
pub struct CanUseToolParams<'a> {
    /// The tool being checked (`tool.name`).
    pub tool_name: &'a str,
    pub input: &'a Value,
    /// `toolUseId` (`print.ts:4157`).
    pub tool_use_id: Option<&'a str>,
    /// `forceDecision` (`print.ts:4158`, `:4160-4168`). When `Some`, the policy
    /// check is not consulted at all — legacy's `??` short-circuit.
    pub force_decision: Option<PermissionDecision>,
}

/// `createCanUseToolWithPermissionPrompt` (`print.ts:4149-4263`).
///
/// Order of operations, with the legacy lines:
///
/// 1. `force_decision` or `check_permissions()` (`:4160-4168`). Allow, deny and
///    an unknown tool are returned untouched (`:4170-4176`); only an ask
///    (`NeedsApproval`) reaches the prompt tool.
/// 2. If already aborted, deny with [`ABORTED_MESSAGE`] without invoking
///    anything (`:4192-4203`).
/// 3. Invoke the tool with [`PromptToolRequest`] (`:4211-4216`).
/// 4. If aborted after the call, the same deny (`:4225-4235`).
/// 5. Validate/parse the reply (`:4240-4256`) and map it (`:4253-4260`).
pub fn can_use_tool_with_permission_prompt(
    invoker: &mut dyn PermissionPromptInvoker,
    params: &CanUseToolParams<'_>,
    check_permissions: &mut dyn FnMut() -> PermissionDecision,
    is_aborted: impl Fn() -> bool + Sync,
) -> Result<CanUseToolAnswer, CanUseToolError> {
    let base = match params.force_decision {
        Some(decision) => decision,
        None => check_permissions(),
    };
    // `print.ts:4170-4176` returns allow/deny unchanged; `NeedsApproval` is
    // legacy's `ask`. `Unknown` is a Rust-only outcome (leadership of the
    // "no such tool" path) and has no legacy analogue to prompt for, so it is
    // returned as-is rather than guessed at.
    if base.outcome() != PermissionOutcome::NeedsApproval {
        return Ok(CanUseToolAnswer::Policy(base));
    }

    let prompt_tool = invoker.name().to_string();
    // The abort branch records the SUBJECT tool name: `print.ts:4199`/`:4231`
    // read `permissionPromptToolName: tool.name`, and `tool` is the tool being
    // checked on this closure, not the prompt tool. (The result branch below
    // is the inconsistent one: it passes `permissionPromptTool` to the mapper,
    // so the two branches genuinely disagree in legacy.)
    let aborted = || CanUseToolAnswer::Aborted {
        prompt_tool: params.tool_name.to_string(),
    };
    if is_aborted() {
        return Ok(aborted());
    }

    let request =
        PromptToolRequest::new(params.tool_name, params.input.clone(), params.tool_use_id);
    let data = invoker.call(&request, &is_aborted);
    // Cancellation wins over both a transport error and a late Allow reply.
    if is_aborted() {
        return Ok(aborted());
    }
    let data = data.map_err(CanUseToolError::ToolCall)?;

    let text = reply_text_from_tool_data(&data)?;
    let reply = parse_permission_prompt_reply(text)?;
    Ok(permission_prompt_reply_to_decision(&reply, &prompt_tool))
}

/// The `'stdio'` arm of `getCanUseToolFn` (`print.ts:4273-4275`) — the
/// `StructuredIO.createCanUseTool` round-trip
/// (`src/cli/structuredIO.ts:533-657`).
///
/// The caller supplies the full [`CanUseToolRequest`] because the optional
/// fields (`permission_suggestions`, `blocked_path`, `decision_reason`,
/// `agent_id`) come from the policy result, which
/// [`PermissionDecision`] intentionally does not carry. The policy check and
/// the allow/deny passthrough are identical to
/// [`can_use_tool_with_permission_prompt`]; the hook-vs-SDK race stays in the
/// caller, per `structured_io`'s documented seam.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn can_use_tool_via_structured_io(
    io: &mut dyn CanUseToolRoundTrip,
    request: &CanUseToolRequest,
    force_decision: Option<PermissionDecision>,
    check_permissions: &mut dyn FnMut() -> PermissionDecision,
    request_id: Option<&str>,
) -> Result<CanUseToolAnswer, CanUseToolError> {
    can_use_tool_via_round_trip(
        &mut |request, request_id| io.request_can_use_tool(request, request_id),
        request,
        force_decision,
        check_permissions,
        request_id,
    )
}

/// The transport-free half of [`can_use_tool_via_structured_io`].
///
/// The turn loop owns a shared `RemoteIo` behind a mutex. Calling
/// `can_use_tool_via_structured_io` directly would hold that mutex across the
/// tool's execution (the answer includes the execute closure), so the loop
/// passes a callback that locks, round-trips and unlocks. Behaviour is
/// otherwise identical; the `'stdio'` arm's subject-tool naming is shared.
pub fn can_use_tool_via_round_trip(
    round_trip: &mut dyn FnMut(
        &CanUseToolRequest,
        Option<&str>,
    ) -> Result<PermissionPromptResult, RequestFailure>,
    request: &CanUseToolRequest,
    force_decision: Option<PermissionDecision>,
    check_permissions: &mut dyn FnMut() -> PermissionDecision,
    request_id: Option<&str>,
) -> Result<CanUseToolAnswer, CanUseToolError> {
    let base = match force_decision {
        Some(decision) => decision,
        None => check_permissions(),
    };
    if base.outcome() != PermissionOutcome::NeedsApproval {
        return Ok(CanUseToolAnswer::Policy(base));
    }
    let result = round_trip(request, request_id).map_err(CanUseToolError::Stdio)?;
    // Legacy passes the *subject* tool to
    // `permissionPromptToolResultToPermissionDecision` in this arm
    // (`src/cli/structuredIO.ts:623-628`, `:633-636`).
    Ok(permission_prompt_reply_to_decision(
        &PermissionPromptReply::from_result(result),
        &request.tool_name,
    ))
}

// ---------------------------------------------------------------------------
// Live MCP-registry invocation (`print.ts:4294-4324` over `McpRegistry`)
// ---------------------------------------------------------------------------

use std::sync::{Arc, Mutex};

use crate::mcp::{McpRegistry, McpToolDefinition, McpToolResult};

/// Bridges [`can_use_tool_with_permission_prompt`] to the live
/// [`crate::mcp::McpRegistry`].
///
/// The rest of this module is deliberately server-free (see the header), so
/// this is the one place the *live* registry the turn loop already drives is
/// touched. It reproduces legacy's per-call closure against that registry:
///
/// * **Descriptor lookup** — [`PermissionPromptInvoker::name`] is the resolved
///   prompt tool's own `tool.name`. The resolution itself is the caller's:
///   legacy resolves lazily on the first prompt (`getCanUseToolFn`,
///   `print.ts:4294-4324`), which is [`resolve_permission_prompt_tool`] +
///   [`LazyMcpPromptTool`] over [`Self::descriptors`].
/// * **The call** — [`PermissionPromptInvoker::call`] maps the
///   [`PromptToolRequest`] to the legacy payload and routes it through
///   [`McpRegistry::call`], returning the tool result's `data`
///   (`print.ts:4241`). A registry error is [`CanUseToolError::ToolCall`],
///   exactly as a rejected `call` promise is in legacy.
pub struct McpRegistryPermissionPrompt {
    registry: Arc<Mutex<McpRegistry>>,
    prompt_tool_name: String,
}

impl McpRegistryPermissionPrompt {
    /// `prompt_tool_name` is the prompt tool's own legacy `tool.name` (the
    /// registry's public `mcp__{server}__{tool}` spelling).
    pub fn new(registry: Arc<Mutex<McpRegistry>>, prompt_tool_name: impl Into<String>) -> Self {
        Self {
            registry,
            prompt_tool_name: prompt_tool_name.into(),
        }
    }

    /// Every connected MCP tool as a [`PromptToolDescriptor`] — the input to
    /// [`resolve_permission_prompt_tool`] / [`LazyMcpPromptTool`], the port of
    /// `getMcpTools()` (`print.ts:4307`). The public registry name is legacy's
    /// `tool.name`; MCP tools carry no aliases (see [`prompt_tool_descriptor`]),
    /// so only the public spelling matches. `is_mcp_tool` is always true — an
    /// MCP registry holds only MCP tools, which is exactly what the second
    /// validation at `print.ts:4317-4322` admits.
    pub fn descriptors(registry: &Mutex<McpRegistry>) -> Vec<PromptToolDescriptor> {
        registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .definitions()
            .into_iter()
            .map(|tool| prompt_tool_descriptor(&tool))
            .collect()
    }
}

/// One registry [`McpToolDefinition`] as a [`PromptToolDescriptor`].
///
/// No aliases: legacy's `MCPTool` declares none (`src/tools/MCPTool/MCPTool.ts`
/// has no `aliases` field, and the per-tool spread at
/// `src/services/mcp/client.ts:1764-1767` sets only `name`/`mcpInfo`/`isMcp`),
/// so `toolMatchesName` for an MCP tool is the public `mcp__{server}__{tool}`
/// name only — the native name does **not** match, and advertising it would
/// resolve names legacy rejects.
pub fn prompt_tool_descriptor(tool: &McpToolDefinition) -> PromptToolDescriptor {
    PromptToolDescriptor::mcp(tool.name.clone())
}

impl PermissionPromptInvoker for McpRegistryPermissionPrompt {
    fn name(&self) -> &str {
        &self.prompt_tool_name
    }

    fn call(
        &mut self,
        request: &PromptToolRequest,
        is_aborted: &(dyn Fn() -> bool + Sync),
    ) -> Result<Value, String> {
        let deadline = Instant::now() + PERMISSION_PROMPT_TIMEOUT;
        // `permissionPromptTool.call({ tool_name, input, tool_use_id })`
        // (`print.ts:4211-4216`): the legacy payload keys are snake_case, and
        // an absent `tool_use_id` is dropped from the wire object (legacy
        // `JSON.stringify` of `undefined`), never forwarded as `null`.
        let mut arguments = Map::new();
        arguments.insert(
            "tool_name".to_string(),
            Value::String(request.tool_name.clone()),
        );
        arguments.insert("input".to_string(), request.input.clone());
        if let Some(tool_use_id) = &request.tool_use_id {
            arguments.insert(
                "tool_use_id".to_string(),
                Value::String(tool_use_id.clone()),
            );
        }
        let mut registry = lock_before_deadline(&self.registry, deadline, is_aborted)?;
        let cancelled = AtomicBool::new(false);
        let watcher_done = AtomicBool::new(false);
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || is_aborted() {
            return Err(PERMISSION_PROMPT_CANCELLED_OR_TIMED_OUT.to_owned());
        }
        let result = std::thread::scope(|scope| {
            let monitor = scope.spawn(|| {
                while !watcher_done.load(Ordering::Acquire) {
                    if is_aborted() || Instant::now() >= deadline {
                        cancelled.store(true, Ordering::Release);
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            });
            let result = registry.call_cancelable_with_timeout(
                "permission-prompt",
                &self.prompt_tool_name,
                Value::Object(arguments),
                remaining,
                &cancelled,
            );
            watcher_done.store(true, Ordering::Release);
            let _ = monitor.join();
            result
        });
        if is_aborted() || Instant::now() >= deadline {
            return Err(PERMISSION_PROMPT_CANCELLED_OR_TIMED_OUT.to_owned());
        }
        let result: McpToolResult = result.map_err(|error| error.to_string())?;
        if result.is_error {
            return Err(format!(
                "MCP permission prompt tool failed: {}",
                crate::mcp::tool_call_error_details(&serde_json::json!({
                    "content": result.content,
                }))
            ));
        }
        Ok(result.content)
    }
}

fn lock_before_deadline<'a, T>(
    mutex: &'a Mutex<T>,
    deadline: Instant,
    is_aborted: impl Fn() -> bool,
) -> Result<std::sync::MutexGuard<'a, T>, String> {
    loop {
        if is_aborted() || Instant::now() >= deadline {
            return Err(PERMISSION_PROMPT_CANCELLED_OR_TIMED_OUT.to_owned());
        }
        match mutex.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => return Ok(poisoned.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                std::thread::sleep(Duration::from_millis(10).min(remaining));
            }
        }
    }
}

#[cfg(test)]
mod cancellation_tests {
    use super::*;
    use std::{
        sync::{Arc, atomic::AtomicBool, mpsc},
        thread,
        time::Duration,
    };

    struct BlockingInvoker {
        started: mpsc::Sender<()>,
    }

    impl PermissionPromptInvoker for BlockingInvoker {
        fn name(&self) -> &str {
            "mcp__approver__prompt"
        }

        fn call(
            &mut self,
            _: &PromptToolRequest,
            is_aborted: &(dyn Fn() -> bool + Sync),
        ) -> Result<Value, String> {
            self.started.send(()).expect("test receiver remains alive");
            let deadline = Instant::now() + Duration::from_secs(2);
            while !is_aborted() {
                if Instant::now() >= deadline {
                    return Err("prompt did not receive cancellation".to_owned());
                }
                thread::sleep(Duration::from_millis(2));
            }
            Err("transport cancelled".to_owned())
        }
    }

    #[test]
    fn transport_cancel_error_is_reported_as_aborted() {
        let (started_tx, started_rx) = mpsc::channel();
        let aborted = Arc::new(AtomicBool::new(false));
        let worker_abort = Arc::clone(&aborted);
        let worker = thread::spawn(move || {
            let mut invoker = BlockingInvoker {
                started: started_tx,
            };
            let input = serde_json::json!({"file_path":"synthetic.txt"});
            let params = CanUseToolParams {
                tool_name: "Write",
                input: &input,
                tool_use_id: Some("synthetic-call"),
                force_decision: Some(PermissionDecision::NeedsApproval),
            };
            can_use_tool_with_permission_prompt(
                &mut invoker,
                &params,
                &mut || PermissionDecision::NeedsApproval,
                || worker_abort.load(Ordering::Acquire),
            )
        });
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("prompt invocation started");
        aborted.store(true, Ordering::Release);
        let answer = worker
            .join()
            .expect("prompt worker did not panic")
            .expect("abort maps to a permission answer");
        assert!(matches!(answer, CanUseToolAnswer::Aborted { .. }));
    }

    #[test]
    fn registry_mutex_wait_is_bounded_by_the_prompt_deadline() {
        let registry = Arc::new(Mutex::new(0u8));
        let guard = registry.lock().unwrap();
        let deadline = Instant::now() + Duration::from_millis(40);
        let started = Instant::now();
        let result = lock_before_deadline(&registry, deadline, || false);
        assert_eq!(
            result.expect_err("a held registry lock must time out"),
            PERMISSION_PROMPT_CANCELLED_OR_TIMED_OUT
        );
        assert!(started.elapsed() < Duration::from_secs(1));
        drop(guard);

        assert_eq!(
            *lock_before_deadline(&registry, Instant::now() + Duration::from_secs(1), || false)
                .unwrap(),
            0
        );
    }

    #[test]
    fn registry_mutex_wait_can_be_aborted_before_the_prompt_deadline() {
        let registry = Arc::new(Mutex::new(()));
        let guard = registry.lock().unwrap();
        let aborted = Arc::new(AtomicBool::new(false));
        let worker_aborted = Arc::clone(&aborted);
        let aborter = thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            worker_aborted.store(true, Ordering::Release);
        });

        let started = Instant::now();
        let result = lock_before_deadline(&registry, started + Duration::from_secs(2), || {
            aborted.load(Ordering::Acquire)
        });
        assert_eq!(
            result.expect_err("a held registry lock must observe cancellation"),
            PERMISSION_PROMPT_CANCELLED_OR_TIMED_OUT
        );
        assert!(aborted.load(Ordering::Acquire));
        assert!(started.elapsed() < Duration::from_secs(1));
        aborter.join().expect("aborter did not panic");
        drop(guard);
    }

    #[test]
    fn registry_mutex_is_not_acquired_after_the_deadline_even_if_unlocked() {
        let registry = Mutex::new(());
        let deadline = Instant::now();

        let result = lock_before_deadline(&registry, deadline, || false);
        assert_eq!(
            result.expect_err("an expired prompt must not enter the registry"),
            PERMISSION_PROMPT_CANCELLED_OR_TIMED_OUT
        );
        assert!(
            registry.try_lock().is_ok(),
            "helper must not retain the lock"
        );
    }

    #[test]
    fn registry_mutex_is_not_acquired_after_cancellation_even_if_unlocked() {
        let registry = Mutex::new(());
        let aborted = AtomicBool::new(true);

        let result =
            lock_before_deadline(&registry, Instant::now() + Duration::from_secs(1), || {
                aborted.load(Ordering::Acquire)
            });
        assert_eq!(
            result.expect_err("an aborted prompt must not enter the registry"),
            PERMISSION_PROMPT_CANCELLED_OR_TIMED_OUT
        );
        assert!(
            registry.try_lock().is_ok(),
            "helper must not retain the lock"
        );
    }

    #[test]
    fn registry_mutex_wait_recovers_a_poisoned_registry() {
        let registry = Arc::new(Mutex::new(7u8));
        let poison_target = Arc::clone(&registry);
        let poisoner = thread::spawn(move || {
            let _guard = poison_target.lock().unwrap();
            panic!("poison the synthetic registry mutex");
        });
        assert!(poisoner.join().is_err());

        let guard =
            lock_before_deadline(&registry, Instant::now() + Duration::from_secs(1), || false)
                .expect("poisoned registry keeps legacy recovery behavior");
        assert_eq!(*guard, 7);
    }
}

/// The whole MCP-routed decision, driven against the live registry.
///
/// This is the one function `main.rs`'s tool-dispatch closure calls once a
/// `--permission-prompt-tool` name has been selected and resolved
/// (`print.ts:4273-4324`): it builds the [`McpRegistryPermissionPrompt`] bridge
/// and runs [`can_use_tool_with_permission_prompt`]. `resolved_prompt_tool` is
/// the resolved public name (`tool.name`), so an MCP name that answered a
/// `tool_matches_name` lookup reaches the registry unchanged.
pub fn can_use_tool_with_registry(
    registry: &Arc<Mutex<McpRegistry>>,
    resolved_prompt_tool: &str,
    params: &CanUseToolParams<'_>,
    check_permissions: &mut dyn FnMut() -> PermissionDecision,
    is_aborted: impl Fn() -> bool + Sync,
) -> Result<CanUseToolAnswer, CanUseToolError> {
    let mut invoker = McpRegistryPermissionPrompt::new(Arc::clone(registry), resolved_prompt_tool);
    can_use_tool_with_permission_prompt(&mut invoker, params, check_permissions, is_aborted)
}
