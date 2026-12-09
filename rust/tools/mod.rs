//! Protocol-neutral tool definitions, calls, results and the local executor.
//!
//! This module deliberately does not know about CLI options, providers, hooks,
//! or prompts. It owns:
//!
//! * the [`ToolDefinition`] / [`ToolCall`] / [`ToolResult`] value types,
//! * [`LocalTools`], the workspace-scoped executor for every built-in tool,
//! * the session state those tools need (todo list, plan mode, question
//!   answers, skill sources, network configuration).
//!
//! Each tool lives in its own submodule so the remaining tools can be migrated
//! in parallel without touching this file's public surface.
mod agent_tool;
mod ask_user;
mod background_tasks;
mod bash_prompt;
mod bash_security;
#[cfg(test)]
mod bash_security_corpus;
pub(crate) mod bash_semantics;
pub(crate) mod shell_mutations;

// r119-7 orphan-registration audit (measured triage; see .lane/REPORT.md):
// bash_sandbox_gate was fully written (1,199 lines) but had zero mod
// declarations and zero production callers. It is a port of
// src/tools/BashTool/shouldUseSandbox.ts (the useSandbox decision consumed by
// Shell.ts, BashTool.tsx and the permission gates) — a legacy-gated park that
// compiles only when registered, exactly like cron and remote_trigger above.
// This registers it so the crate type-checks it; it is deliberately NOT added
// to definitions() (no new advertised tool).
#[allow(dead_code)]
// PARK: port of shouldUseSandbox.ts; registered for type-checking, never advertised in definitions()
mod bash_sandbox_gate;
mod config_tool;
// r120-orphans: the five `bun:bundle`-gated tools, each present as a file but
// never declared, so they compiled into nothing. Every gate is measured off in
// this build (probe `.tmp-vim-probe/r120-orphans-gate-probe.ts`, all FALSE;
// `USER_TYPE` unset), so all five are PARKS: compiled and type-checked, never
// advertised by `definitions()` and with no dispatch arm — exactly the shape
// `cron`/`remote_trigger` already use for their off gates.
//
// * `brief_tool` — `SendUserMessage`/`Brief`. Legacy gate
//   `src/tools/BriefTool/BriefTool.ts:131`
//   (`feature('KAIROS') || feature('KAIROS_BRIEF')`, both FALSE) reached from
//   the unconditional `BriefTool` entry at `src/tools.ts:238`, whose
//   `isEnabled()` is that same predicate (`BriefTool.ts:150-152`).
// * `sleep_tool` — legacy gate `src/tools.ts:25-27`
//   (`feature('PROACTIVE') || feature('KAIROS')`, both FALSE); the tool can only
//   enter the pool through the null-guarded spread at `src/tools.ts:234`.
// * `send_user_file` — legacy gate `src/tools.ts:42` (`feature('KAIROS')`,
//   FALSE), spread at `src/tools.ts:239`.
// * `discover_skills` — legacy gate `src/constants/prompts.ts:87`
//   (`feature('EXPERIMENTAL_SKILL_SEARCH')`, FALSE). Not in `src/tools.ts` at
//   all: the name and its guidance are gated at `prompts.ts:332-342` and
//   `:777-784`, so nothing can advertise it in this build.
// * `tungsten` — legacy gate `src/tools.ts:215`
//   (`process.env.USER_TYPE === 'ant'`, unset here) AND the tool's own literal
//   `isEnabled() { return false }` at `src/tools/TungstenTool/TungstenTool.ts:32-33`.
#[allow(dead_code)]
// PARK: gated by feature('KAIROS')/feature('KAIROS_BRIEF'), never advertised in definitions()
mod brief_tool;
#[allow(dead_code)]
// PARK: gated by feature('EXPERIMENTAL_SKILL_SEARCH'), never advertised in definitions()
mod discover_skills;
#[allow(dead_code)] // PARK: gated by feature('KAIROS'), never advertised in definitions()
mod send_user_file;
#[allow(dead_code)]
// PARK: gated by feature('PROACTIVE')/feature('KAIROS'), never advertised in definitions()
mod sleep_tool;
#[allow(dead_code)]
// PARK: gated by USER_TYPE === 'ant' plus a literal isEnabled() { return false }, never advertised
mod tungsten;
// Registered (type-checked by the real crate) but deliberately NOT added to
// definitions(): cron is gated by feature('AGENT_TRIGGERS'), a bun:bundle
// BUILD-TIME flag that is off in this build — getAllBaseTools() returns 24 tools
// and none of Cron*. Advertising it would manufacture a phantom the parity matrix
// then counts as migrated. Dispatch-capable, unadvertised; see PROGRESS wave-4.
//
// 2026-11-22: the "never advertise Cron*" half of that note was falsified. The
// gate is `feature('AGENT_TRIGGERS')`, which is a *build* flag, not a frozen
// constant: `bun --feature=AGENT_TRIGGERS` moves the legacy oracle from 24 to 27
// tools with the trio present, and the GrowthBook arm (`tengu_kairos_cron`)
// defaults TRUE (`.loop/24h-100/docs/REACHABILITY_VERDICT.md` §2). So legacy
// *does* serve them and the trio is now advertised through
// [`cron::append_advertised`] at session build, the same post-table append shape
// the `LSP` push uses. The module stays `pub(crate)` so `main.rs` can reach that
// entry point and the three name constants. `definitions()` still never carries
// them: its 28-entry contract is asserted in four places.
pub(crate) mod cron;
mod file_tools;
mod html;
// `pub(crate)` because `plugins.rs` needs `lsp_tool::LspServerConfig` for the plugin
// LSP-config port, and `json_ordered`/`ordered_json` are widened for the same reason
// below. Widening privacy is not an API decision: the crate still has no public surface
// (`main.rs` is a bin), so this only lets sibling modules reach types they already name.
// Verified by two independent lanes: with these declared private, every cross-module use
// is `error[E0603]: module is private`; with `pub(crate)` it compiles and runs. That
// privacy wall is ALSO why the duplicate `Json` stayed invisible — see
// docs/rust-rewrite/SWARM_WAVE4_VERDICT.md and lane jsonunify's control run.
pub(crate) mod json_ordered;
pub(crate) mod lsp_tool;
mod notebook;
pub(crate) mod ordered_json;
mod path_validation;
mod plan_mode;
mod powershell_ast;
mod powershell_clm_types;
mod powershell_common_parameters;
mod powershell_destructive_warning;
pub(crate) mod powershell_readonly_validation;
mod powershell_security;
mod powershell_shared_commands;
pub(crate) mod progress;
#[cfg(test)]
mod readonly_corpus;
mod readonly_validation;
// Registered (type-checked by the main crate) but intentionally NOT added to
// definitions(): gated by the AGENT_TRIGGERS_REMOTE bun:bundle feature() flag,
// OFF in this build (verified against getAllBaseTools() under bun), so advertising
// it would create a phantom tool the matrix counts as migrated. The dispatch arms
// route to it the moment a gate can exist. `cron` gets the same intent but is NOT
// registered: its delivered module has 5 chrono type errors against the real crate
// and it is gated off too, so registering it reddens the build for zero gain.
pub mod remote_trigger;
mod search_tools;
pub(crate) mod shell_tools;
mod skill;
pub(crate) mod synthetic_output;
mod task_store;
mod team;
mod todo;
pub(crate) mod tool_result_budget;
pub(crate) mod tool_result_offload;
pub(crate) mod tool_search;
mod web_fetch;
mod web_search;
mod workspace;
mod worktree_session;

// These re-exports are the cross-domain handoff surface for the integration
// layer (tool names, schemas and the structured outputs of each tool). Some of
// them are only consumed by other domains, so silence the unused-import lint
// rather than trimming the documented surface.
pub(crate) use agent_tool::set_agent_tool_roster;
#[allow(unused_imports)]
pub use agent_tool::{
    AGENT_TOOL_DESCRIPTION, AGENT_TOOL_NAME, AgentRefusal, AgentRun, AgentRunContext, RunnerHandle,
    SWARM_FIELDS, agent_prompt_description, agent_prompt_roster, agent_tool_definition,
    agent_tool_definition_for, build_request_with_instructions, child_instruction_block,
    run_agent_tool, swarms_enabled_from_env,
};
#[allow(unused_imports)]
pub use ask_user::{
    ASK_USER_QUESTION_TOOL_CHIP_WIDTH, ASK_USER_QUESTION_TOOL_NAME, Annotation, PreviewFormat,
    QUESTION_PREVIEW_FORMAT_ENV, Question, QuestionAnswers, QuestionOption, QuestionResponder,
    format_answers, outcome_json, set_session_preview_format,
};
pub(crate) use background_tasks::EphemeralAgentSession;
#[allow(unused_imports)]
pub use background_tasks::{
    BackgroundTasks, RunningTask, TASK_OUTPUT_TOOL_NAME, TASK_STOP_TOOL_NAME,
    TerminalTaskNotification, shell_task_notification_message,
};
pub use bash_prompt::set_session_model;
#[allow(unused_imports)]
pub use config_tool::{CONFIG_TOOL_NAME, ConfigStore, ConfigValidator};
#[allow(unused_imports)]
pub use notebook::{NOTEBOOK_EDIT_TOOL_NAME, parse_cell_id};
#[allow(unused_imports)]
pub use plan_mode::{
    ENTER_PLAN_MODE_TOOL_NAME, EXIT_PLAN_MODE_TOOL_NAME, EnterPlanOutcome, ExitPlanOutcome,
};
#[allow(unused_imports)]
pub use skill::{
    SKILL_TOOL_NAME, SkillContext, SkillDefinition, SkillForkContext, SkillInvocation,
    SkillOutcome, SkillSources, SkillStatus, execute, execute_with_fork,
};
#[allow(unused_imports)]
pub use task_store::{
    DEFAULT_TASKS_MODE_TASK_LIST_ID, TASK_CREATE_TOOL_NAME, TASK_GET_TOOL_NAME,
    TASK_LIST_TOOL_NAME, TASK_STATUSES, TASK_UPDATE_TOOL_NAME, TaskData, TaskPatch, TaskStatus,
    TaskStore, TaskToolsContext,
};
#[allow(unused_imports)]
pub use team::{
    MailboxMessage, SEND_MESSAGE_TOOL_NAME, TEAM_CREATE_TOOL_NAME, TEAM_DELETE_TOOL_NAME,
    TEAM_LEAD_NAME, TeamContext, TeamIdentity, TeamStore,
};
#[allow(unused_imports)]
pub use todo::{TODO_WRITE_TOOL_NAME, TodoItem, TodoStatus, TodoStore, TodoWriteOutcome};
#[allow(unused_imports)]
pub use web_fetch::{
    AnthropicDomainGate, DomainGate, FetchOutcome, FetchedContent, MAX_MARKDOWN_LENGTH,
    PassthroughProcessor, PromptProcessor, RedirectInfo, WEB_FETCH_TOOL_NAME, WebConfig,
    WebFetcher, WebSettings,
};
#[allow(unused_imports)]
pub use web_search::{BingBackend, SearchBackend, SearchHit, WEB_SEARCH_TOOL_NAME};
#[allow(unused_imports)]
pub use workspace::Workspace;
#[allow(unused_imports)]
pub use worktree_session::{
    ENTER_WORKTREE_TOOL_NAME, EXIT_WORKTREE_TOOL_NAME, WorktreeSession, WorktreeStateChange,
    find_git_root,
};

// The Bash permission surface (wave 3): the two validators ported in wave 2
// were not reachable outside their own modules. [`check_bash_permission`] is
// the wired entry point; the individual validators and their value types are
// re-exported so the permission layer can compose them further without
// reaching into private modules.
#[allow(unused_imports)]
pub use bash_security::{
    BashSecurityResult, bash_command_is_safe_behavior, bash_command_is_safe_deprecated,
    get_destructive_bash_warning, has_safe_heredoc_substitution, strip_safe_heredoc_substitutions,
    take_pending_destructive_bash_warnings,
};
#[allow(unused_imports)]
pub use bash_semantics::{
    BashInput, PermissionBehavior, PermissionDecisionReason, PermissionResult, PermissionRule,
    PermissionRuleValue,
};
#[allow(unused_imports)]
pub use path_validation::{
    ANT_ONLY_SAFE_ENV_VARS, AstRedirect, FileOperationType, PathValidationDeps,
    ResolvedPathCheckResult, SAFE_ENV_VARS, SimpleCommandArgv, ToolPermissionContext,
    check_path_constraints, expand_tilde, format_directory_list, js_dirname, js_is_absolute,
    js_resolve,
};
#[allow(unused_imports)]
pub use powershell_ast::PsParsed;
#[allow(unused_imports)]
pub use powershell_ast::parse_power_shell_command;
#[allow(unused_imports)]
pub use powershell_destructive_warning::{
    get_destructive_ps_warning, take_pending_destructive_ps_warnings,
};
#[allow(unused_imports)]
pub use powershell_readonly_validation::{has_sync_security_concerns, is_read_only_command};
#[allow(unused_imports)]
pub use powershell_security::{PsSecurityBehavior, PsSecurityResult, powershell_command_is_safe};
#[allow(unused_imports)]
pub use readonly_validation::{ReadOnlyDeps, check_read_only_constraints};
#[allow(unused_imports)]
pub(crate) use shell_tools::{BoundedOutput, run_bounded};

use crate::permissions::{PermissionMode, PlanModeState};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

#[derive(Clone, Debug, PartialEq)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    /// Function-calling APIs can use a concise description supplied by the tool itself.
    /// MCP and other externally supplied definitions use their original description.
    pub(crate) function_description: Option<std::borrow::Cow<'static, str>>,
    pub input_schema: Value,
    pub defer_loading: bool,
    /// Legacy `Tool.searchHint` (`src/Tool.ts:378`), the curated capability
    /// phrase `ToolSearch` scores at +4 (`ToolSearchTool.ts:282-285`). It is
    /// model-search metadata, never part of the API tool block, so
    /// [`ToolDefinition::as_json`] omits it.
    pub search_hint: Option<String>,
}

impl ToolDefinition {
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        input_schema: Value,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            function_description: None,
            input_schema,
            defer_loading: false,
            search_hint: None,
        }
    }

    pub fn with_search_hint(mut self, hint: impl Into<String>) -> Self {
        self.search_hint = Some(hint.into());
        self
    }

    pub(crate) fn with_function_description(
        mut self,
        description: impl Into<std::borrow::Cow<'static, str>>,
    ) -> Self {
        self.function_description = Some(description.into());
        self
    }

    /// Provider adapters can encode this stable definition for their wire format.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_json(&self) -> Value {
        json!({
            "name": self.name,
            "description": self.description,
            "input_schema": self.input_schema,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub input: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    pub id: String,
    pub content: String,
    pub is_error: bool,
    /// Whether legacy actually puts `is_error` on the wire for this result.
    ///
    /// Legacy does not have a blanket "always send false" rule: each tool's
    /// `mapToolResultToToolResultBlockParam` decides. Most mappers return
    /// `{tool_use_id, type, content}` with no flag at all
    /// (`src/tools/MCPTool/MCPTool.ts:70-76`, `ConfigTool.ts:411-424`,
    /// `NotebookEditTool.ts:144-160`), the error paths in
    /// `src/services/tools/toolExecution.ts:402/481/671/724/1034` add
    /// `is_error: true`, and Bash/PowerShell return `is_error: interrupted`
    /// (`src/tools/BashTool/BashTool.tsx:621`,
    /// `src/tools/PowerShellTool/PowerShellTool.tsx:434`) — so a *completed*
    /// shell command does send the key, with `false`.
    ///
    /// Invariant: `error_flag == Some(b)` exactly when the request carries
    /// `"is_error": b`, `None` when it omits the key; `is_error` is therefore
    /// always `error_flag.unwrap_or(false)`. The constructors maintain it; a
    /// hand-built literal must set both consistently. [`ToolResult::wire_error_flag`]
    /// is what the encoder reads, and it forces `true` whenever `is_error` is
    /// true, so a stale or absent `error_flag` can never hide an error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_flag: Option<bool>,
    /// Structured `content` for the tools whose legacy mapper sends an ARRAY of
    /// content blocks rather than a string.
    ///
    /// Today that is exactly one arm: `FileReadTool`'s `case 'image'`
    /// (`src/tools/FileReadTool/FileReadTool.ts:656-668`), which puts
    /// `content: [{type:'image', source:{type:'base64', data, media_type}}]` on
    /// the wire so the model sees pixels. `content: String` alone cannot carry
    /// that, which is the wall r56-imgread and r57-imageblock measured and could
    /// not cross from their own ownership.
    ///
    /// `None` — the value every other tool and every other arm uses — keeps the
    /// existing string form, so this field is purely additive: no result that
    /// exists today changes wire shape. When `Some`, [`ToolResult::anthropic_block`]
    /// sends the array and `content` is NOT on the wire; keep `content` a
    /// truthful summary anyway, because transcript readers
    /// (`rust/session_jsonl.rs`), `--output-format json` and the TUI all read it.
    ///
    /// Chosen over an enum/variant for `content` deliberately: a variant compiles
    /// CLEAN here (`cargo check --all-targets` rc=0, zero errors) because
    /// `main.rs`, `output.rs` and `session.rs` match on catch-alls and would
    /// silently DROP the new case rather than reject it — the
    /// `tool-search-results-are-a-second-variant` failure mode, which produced
    /// live 400s in this project. A field cannot be silently dropped: the
    /// compiler enumerated every construction site (E0063, 9 of them, all
    /// updated in this change) and no consumer of `content` needed touching.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_blocks: Option<Vec<serde_json::Value>>,
    /// Legacy's structured `data` payload for the call, when the tool has one.
    ///
    /// `BashTool.tsx:599-617` and `PowerShellTool.tsx:410-427` return
    /// `{ ...Out }` from `call()`; `mapToolResultToToolResultBlockParam` reads
    /// `data.backgroundTaskId`/`data.interrupted` from it and
    /// `BashToolResultMessage.tsx:156` renders `returnCodeInterpretation`
    /// `|| (noOutputExpected ? "Done" : "(No output)")` — so the payload is a
    /// UI/consumer contract, never wire content. The shape is exactly what
    /// `BASH_OUTPUT_SCHEMA` advertises.
    ///
    /// Today only the shell arms produce one
    /// (`shell_tools::execute_with_background_data` →
    /// `ShellResultData::to_json`); every other tool leaves it `None`, which is
    /// legacy's `undefined` and keeps such a result byte-identical to what it
    /// was before the field existed.
    ///
    /// `#[serde(skip)]`: the payload is not part of the transcript or the
    /// provider request — legacy's `tool_result` block carries only `content`
    /// and `is_error` — so a persisted session re-reads as `None`.
    #[serde(skip)]
    pub data: Option<Value>,
    // ── WALL STATUS ────────────────────────────────────────────────────────────
    // The wall this struct used to be is now crossed for `Read` of an image:
    // `content_blocks` carries the block, `anthropic_block()` emits the array, and
    // `LocalTools::execute_with_cancel` threads the blocks up from the image arm
    // (`rust/tools/file_tools.rs`) past the second wall — `try_execute`'s
    // `Result<String>` — via `try_execute_blocks`.
}

/// One `!`-mode shell execution, after the same per-tool offload legacy runs
/// (`processBashCommand.tsx:118-124`). `stdout` may be a `<persisted-output>`
/// wrapper; `stderr` is the raw stderr half on success or the failure text.
pub struct BashModeResult {
    pub stdout: String,
    pub stderr: String,
    pub is_error: bool,
}

impl ToolResult {
    pub fn success(id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            content: content.into(),
            content_blocks: None,
            data: None,
            is_error: false,
            // Legacy's tool mappers omit the flag on success; the shell tools
            // are the exception and get it from [`ToolResult::sent`].
            error_flag: None,
        }
    }

    /// A successful result whose `content` on the wire is an ARRAY of blocks.
    ///
    /// Only `Read` of an image uses this today. `summary` is the truthful text
    /// kept in `content` for the readers that cannot render blocks (transcript,
    /// `--output-format json`, the TUI).
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn blocks(id: impl Into<String>, summary: impl Into<String>, blocks: Vec<Value>) -> Self {
        Self {
            id: id.into(),
            content: summary.into(),
            content_blocks: Some(blocks),
            data: None,
            is_error: false,
            // Same rule as `success`: the legacy mappers that send an array of
            // blocks omit `is_error` entirely (`FileReadTool.ts:656-668`,
            // `MCPTool.ts:70-76`), so nothing here carries the key.
            error_flag: None,
        }
    }

    /// A result whose `is_error` key is sent to the provider with the given
    /// value. Used by the tools whose legacy mapper returns a boolean rather
    /// than omitting the key (Bash/PowerShell `is_error: interrupted`).
    pub fn sent(id: impl Into<String>, content: impl Into<String>, is_error: bool) -> Self {
        Self {
            id: id.into(),
            content: content.into(),
            content_blocks: None,
            data: None,
            is_error,
            error_flag: Some(is_error),
        }
    }

    /// Attach legacy's structured `data` payload (`BashTool.tsx:599-617`).
    ///
    /// Only the shell arms have one; see [`ToolResult::data`]. The text half is
    /// untouched, so callers that never call this keep the old result exactly.
    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }

    pub fn failure(id: impl Into<String>, error: impl std::fmt::Display) -> Self {
        Self {
            id: id.into(),
            // Alternate Display: for anyhow errors this renders the full
            // context+cause chain instead of only the outermost context, so
            // the model sees the root cause (e.g. the io error under a
            // "could not read file" context). For plain Display types the
            // alternate form is identical to the plain form.
            content: format!("{error:#}"),
            content_blocks: None,
            data: None,
            is_error: true,
            // Every legacy failure path writes `is_error: true` explicitly.
            error_flag: Some(true),
        }
    }

    pub fn is_success(&self) -> bool {
        !self.is_error
    }

    /// The value to put on the wire, if any.
    ///
    /// Derived rather than read directly so an inconsistent or older value can
    /// never make an error look like a success: a result the executor marks
    /// failed always sends `is_error: true`, even if `error_flag` was left at
    /// `None`. That is also the resume path for a session file written before
    /// this field existed — serde gives it `None`, and such a file's
    /// `is_error: true` blocks must keep carrying the flag.
    fn wire_error_flag(&self) -> Option<bool> {
        if self.is_error {
            Some(true)
        } else {
            self.error_flag
        }
    }

    /// Compatibility encoding for the existing Anthropic request path.
    ///
    /// New provider adapters should encode `ToolResult` themselves rather than
    /// depending on this provider-specific helper.
    pub fn anthropic_block(&self) -> Value {
        // Structured arm: legacy's `case 'image'` sends `content` as an ARRAY of
        // blocks (`FileReadTool.ts:656-668`), so the string form below cannot
        // represent it. The `is_error` key stays derived from `wire_error_flag()`
        // rather than being hard-dropped, because the legacy mapper for this arm
        // returns `{tool_use_id, type, content}` with no flag and a successful
        // image read therefore has `error_flag == None` → no key: byte-equal to
        // the captured golden (`tests/golden/read_image_legacy_oracle.jsonl`).
        // An errored image read can never reach this branch as an array anyway
        // (legacy throws, and the port's error path builds a plain string result),
        // and if one ever did, `wire_error_flag()` forces `is_error: true` so a
        // failure cannot masquerade as a success on the array path either.
        if let Some(blocks) = &self.content_blocks {
            let mut block = json!({
                "type": "tool_result",
                "tool_use_id": self.id,
                "content": blocks,
            });
            if let Some(is_error) = self.wire_error_flag() {
                block["is_error"] = json!(is_error);
            }
            return block;
        }
        let mut block = json!({
            "type": "tool_result",
            "tool_use_id": self.id,
            "content": self.content,
        });
        if let Some(is_error) = self.wire_error_flag() {
            block["is_error"] = json!(is_error);
        }
        block
    }

    /// The MCP tool result: legacy's mapper passes its `content` through
    /// UNCHANGED (`src/tools/MCPTool/MCPTool.ts:70-76`), and the value it is
    /// handed is an ARRAY of blocks whenever the server answered with a
    /// `content` array (`src/services/mcp/client.ts:2683-2690` builds
    /// `content: transformedContent`, `processMCPResult` returns it at
    /// `:3165`, and the tool's `data` is that array — `client.ts:1887`
    /// `data: mcpResult.content`). So the wire `content` for an MCP tool is
    /// either that array or a string, decided by which arm produced it.
    ///
    /// Both this port's MCP call sites previously wrote
    /// `value.content.to_string()`, which flattened an ALREADY-correct array
    /// into a JSON string and shipped the string. The model read
    /// `"[{\"type\":\"text\",\"text\":\"hi\"}]"` where legacy sends an array, and
    /// a server's image — which `mcp::transform_result_content` had already
    /// decoded into a real `{type:"image",source:{…}}` block (`rust/mcp.rs`, the
    /// `"image"` arm) — arrived as escaped text with no pixels in it. Correct at
    /// construction, destroyed at use.
    ///
    /// `is_error` keeps the tri-state rule the call sites documented: legacy's
    /// mapper omits the key, and an MCP `isError` reply is *thrown*
    /// (`client.ts:3118-3143`) and re-emitted by the toolExecution catch with
    /// `is_error: true` (`src/services/tools/toolExecution.ts:481`) — so the flag
    /// is sent only when true, never `false`.
    pub fn mcp(id: impl Into<String>, content: &Value, is_error: bool) -> Self {
        match content {
            Value::Array(blocks) => Self {
                id: id.into(),
                // The text half stays truthful for the readers that cannot
                // render blocks (transcript, TUI, `--output-format json`), using
                // the SAME projection the transcript flattener uses
                // (`session_jsonl::flatten_tool_result`'s `[image]`/`[document]`
                // markers) so the two paths describe a non-text block
                // identically.
                content: flatten_blocks_to_text(blocks),
                content_blocks: Some(blocks.clone()),
                data: None,
                is_error,
                error_flag: is_error.then_some(true),
            },
            // The `toolResult` shorthand and `structuredContent` really are
            // strings in legacy (`client.ts:2664` `String(result.toolResult)`,
            // `:2674` `jsonStringify(structuredContent)`), and the transform
            // already hands us their TEXT as a `Value::String`
            // (`rust/mcp.rs:2277`, `:2286`). Legacy's mapper then puts that
            // string into `content` unescaped (`MCPTool.ts:69-75`), so this arm
            // must USE the string, not re-serialize it: `to_string()` on a
            // `Value::String` emits a JSON string LITERAL — quotes and
            // backslash-escapes included — which encodes the payload twice, so
            // the model read `"{\"note\":\"done\"}"` where legacy sends
            // `{"note":"done"}`. A genuinely non-string value keeps its JSON
            // text, byte-identically to the base arm: the routed transform
            // cannot produce one, because both string shells are stringified
            // upstream (`mcp.rs:2277`, `:2286`, via `value_to_display_string`
            // at `:2312`), so this fallback is reachable only from a caller
            // that bypasses the transform — e.g. the
            // `McpClient::call_tool_normalized` trait default `mcp.rs`
            // deliberately does not route.
            Value::String(text) => Self {
                id: id.into(),
                content: text.as_str().to_owned(),
                content_blocks: None,
                data: None,
                is_error,
                error_flag: is_error.then_some(true),
            },
            other => Self {
                id: id.into(),
                content: other.to_string(),
                content_blocks: None,
                data: None,
                is_error,
                error_flag: is_error.then_some(true),
            },
        }
    }
}

/// The text projection of an array of wire content blocks — see
/// [`ToolResult::mcp`].
fn flatten_blocks_to_text(blocks: &[Value]) -> String {
    let mut text = String::new();
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(
                    block
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                );
            }
            Some("image") => text.push_str("[image]"),
            Some("document") => text.push_str("[document]"),
            _ => {}
        }
    }
    text
}

/// Tools the batch dispatcher may actually run on worker threads.
///
/// This is narrower than [`is_concurrency_safe`]: `AskUserQuestion`,
/// `EnterPlanMode` and `ExitPlanMode` are declared concurrency-safe by the
/// legacy tools, but they mutate session state (plan mode, answer collection),
/// so running them on a fork would silently discard that mutation. They break a
/// parallel group and execute sequentially in model order instead.
///
/// The same reasoning excludes everything added for the task/team/worktree
/// waves, even where legacy marks the tool `isConcurrencySafe()`:
///
/// * `TaskCreate`/`TaskUpdate` allocate ids and rewrite files under a lock whose
///   safety depends on the caller ordering them, and `TaskUpdate` also reads
///   back the whole list for the verification nudge.
/// * `TeamCreate`/`TeamDelete` rebind the session's task list and team context.
/// * `Config` writes the settings file and reports the value it read first.
/// * `SendMessage`/`TaskStop` mutate the shared mailbox/registry, and a fork's
///   child handle could not be reaped by the owner.
/// * `EnterWorktree`/`ExitWorktree` move the workspace root.
///
/// `TaskGet`, `TaskList` and `Config` (read-only, i.e. no `value`) *are* pure
/// reads of on-disk state, but they read through the same `TaskStore`/
/// `ConfigStore` handles the writes use, so they stay sequential too: a batch
/// that mixes one of them with a write must not see the write half-applied.
pub fn is_parallel_batchable(name: &str) -> bool {
    matches!(name, "Read" | "Glob" | "Grep" | "WebFetch" | "WebSearch")
}

/// Whether an allowed call can be executed on a private `LocalTools` worker
/// fork. This is deliberately narrower than [`is_concurrency_safe_call`]: a
/// tool can overlap in the streaming scheduler while still requiring the owner
/// `ToolRegistry` for dispatch (for example ToolSearch and MCP resource reads).
/// `input` is the final post-hook input so a permission-affecting hook rewrite
/// cannot reuse the safety classification of the original model call.
pub fn can_execute_on_local_fork(name: &str, input: &Value, allowed: bool) -> bool {
    let name = canonical_tool_name(name);
    allowed && is_parallel_batchable(name) && is_concurrency_safe_call(name, input)
}

/// Tools the legacy tools report as read-only (`isReadOnly()`), extended with
/// the migrated wave's share: the task-list readers, a `Config` GET, and
/// `TaskOutput`/`SendMessage`'s plain-text send.
///
/// `Config` and `SendMessage` are read-only *conditionally* in legacy
/// (`isReadOnly(input)` inspects the input), so use
/// [`is_read_only_call`] when the input is available.
///
/// `Agent` is read-only unconditionally — `AgentTool.tsx:1264-1266` returns
/// `true` with the comment "delegates permission checks to its underlying
/// tools", and `checkPermissions` (`:1281-1297`) allows every spawn in a
/// non-ant build.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_read_only(name: &str) -> bool {
    let name = canonical_tool_name(name);
    matches!(
        name,
        "Read"
            | "Glob"
            | "Grep"
            | "WebFetch"
            | "WebSearch"
            | "AskUserQuestion"
            | "EnterPlanMode"
            | "TaskGet"
            | "TaskList"
            | "TaskOutput"
            | AGENT_TOOL_NAME
            | lsp_tool::LSP_TOOL_NAME
            | tool_search::TOOL_SEARCH_TOOL_NAME
            | synthetic_output::SYNTHETIC_OUTPUT_TOOL_NAME
            | "CronList"
            | crate::mcp::LIST_MCP_RESOURCES_TOOL_NAME
            | crate::mcp::READ_MCP_RESOURCE_TOOL_NAME
    )
}

/// `isReadOnly(input)` for the tools whose answer depends on the input: a
/// `Config` GET reads, a `Config` SET writes; `SendMessage` with a string
/// `message` is a plain mailbox append that legacy marks read-only, while a
/// structured `message` drives the shutdown/plan-approval protocol.
///
/// Takes a canonical name. A call name from the model may be an alias
/// ([`canonical_tool_name`]); the executor resolves it before dispatch, and a
/// caller routing by raw name should resolve it here too.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_read_only_call(name: &str, input: &Value) -> bool {
    match canonical_tool_name(name) {
        CONFIG_TOOL_NAME => config_tool::is_read_only(input),
        SEND_MESSAGE_TOOL_NAME => input.get("message").is_some_and(Value::is_string),
        remote_trigger::REMOTE_TRIGGER_TOOL_NAME => remote_trigger::is_read_only(input),
        // This arm used to hold a SECOND, strictly more permissive copy of the
        // auto-allow: it omitted both `parsed.valid` and the battery's
        // `Passthrough` verdict, so calling this helper — which its own docs
        // invite — would have loosened a security decision with nothing failing
        // and nothing warning. It is the shared predicate now.
        "PowerShell" => input
            .get("command")
            .and_then(Value::as_str)
            .is_some_and(|command| powershell_read_only_auto_allow(command, cfg!(windows), false)),
        other => is_read_only(other),
    }
}

/// Informational destructive-command warning for a `Bash` or `PowerShell` call.
pub fn destructive_warning_for_call(name: &str, input: &Value) -> Option<String> {
    let command = input.get("command").and_then(Value::as_str)?;
    match canonical_tool_name(name) {
        "Bash" => bash_security::get_destructive_bash_warning(command),
        "PowerShell" => powershell_destructive_warning::get_destructive_ps_warning(command),
        _ => None,
    }
}

/// The single implementation of the PowerShell read-only auto-allow.
///
/// Legacy's answer is not a predicate — it is a REDUCE over a `decisions[]`
/// array: `powershellToolHasPermission` (`powershellPermissions.ts:639+`) pushes
/// the read-only allow when `isReadOnlyCommand(command, parsed)` holds (`:1322`)
/// and pushes the security battery's `ask` as a SEPARATE entry, then reduces
/// `deny > ask > allow > passthrough`, first of each winning (`:1354-1368`). So
/// "read-only AND no security concern" is what legacy computes, but it computes
/// it as two entries with a precedence rule, not as one conjunction.
///
/// This port has one decision site instead of an array, so the conjunction IS
/// the reduce: every ask source that can co-occur with a read-only command —
/// `has_sync_security_concerns` (`PowerShellTool.tsx:300-316`), a
/// non-`Passthrough` battery verdict (`:909-930`), and the `using` /
/// `#Requires` statements (`:932-963`) — forces false here. That list was
/// MEASURED, not assumed: the composed-predicate differential over the
/// 145-case corpus (`composed_read_only_predicate_replays_every_captured_case`)
/// fails in both directions if a source is missing from it — which is exactly
/// how the using/#Requires pair was found (round 27). Recording that mapping
/// here because the port previously had THREE implementations of this decision
/// and they disagreed — `permissions.rs` (live), `is_read_only_call` and
/// `check_powershell_permission` (both dead, both strictly more permissive).
/// `is_read_only_call` now delegates here and the composed
/// `check_powershell_permission` was deleted in round 148: it had no caller,
/// and its allow arm was one more restatement of this predicate. See
/// `docs/rust-rewrite/DEFECT-powershell-readonly-divergence.md`.
pub fn powershell_read_only_auto_allow(
    command: &str,
    platform_windows: bool,
    user_type_is_ant: bool,
) -> bool {
    powershell_read_only_auto_allow_with_parsed(
        command,
        parse_power_shell_command(command).as_ref(),
        platform_windows,
        user_type_is_ant,
    )
}

/// [`powershell_read_only_auto_allow`] against a caller-supplied AST. The
/// production wrapper above is this function plus `parse_power_shell_command`,
/// nothing else — the corpus differential runs the SAME composition over the
/// captured ASTs (`powershell_readonly_corpus.rs`) instead of re-spawning a
/// host parser per case.
fn powershell_read_only_auto_allow_with_parsed(
    command: &str,
    parsed: Option<&PsParsed>,
    platform_windows: bool,
    user_type_is_ant: bool,
) -> bool {
    if powershell_readonly_validation::has_sync_security_concerns(command) {
        return false;
    }
    let ast_read_only = parsed.is_some_and(|parsed| {
        if !parsed.valid {
            return false;
        }
        // The using/#Requires asks (`powershellPermissions.ts:932-963`) outrank
        // the read-only allow in legacy's reduce, and `isReadOnlyCommand` does
        // NOT reject them — legacy's own comment at `:938-939` says the check
        // exists because a decoy cmdlet makes it auto-allow. Measured on the
        // corpus, not assumed: `using module X\nGet-Process` captures
        // read_only=true plus a passthrough battery; without this gate the
        // predicate allowed it where the reduce asks. `unwrap_or(false)`
        // matches legacy reading an absent flag as falsy (raw output from
        // hosts predating the keys omits them).
        if parsed.has_using_statements.unwrap_or(false)
            || parsed.has_script_requirements.unwrap_or(false)
        {
            return false;
        }
        let security = powershell_security::powershell_command_is_safe(command, parsed);
        security.behavior == powershell_security::PsSecurityBehavior::Passthrough
            && powershell_readonly_validation::is_read_only_command(
                command,
                Some(parsed),
                platform_windows,
                user_type_is_ant,
            )
    });
    ast_read_only || powershell_readonly_validation::is_simple_read_only_command(command)
}

/// `isConcurrencySafe()` for each built-in tool: these may run in parallel with
/// one another inside a single assistant turn.
///
/// `buildTool` defaults this to `false` (`src/Tool.ts`), so only the tools that
/// declare `isConcurrencySafe() { return true }` — or derive it from
/// `isReadOnly`, like `TaskOutput` — belong here. `TeamCreate`, `TeamDelete`,
/// `SendMessage`, `EnterWorktree` and `ExitWorktree` do not declare it, so they
/// stay out even though they touch only on-disk state.
///
/// Whether the batch dispatcher may actually fork them is the narrower
/// [`is_parallel_batchable`] question.
///
/// `Agent` declares it (`AgentTool.tsx:1273-1275`): several subagents may run in
/// one turn. It is *not* in [`is_parallel_batchable`], because a run mutates
/// this executor (the background-task registry, the roster memo) and a fork's
/// child handle could not be reaped by the owner.
pub fn is_concurrency_safe(name: &str) -> bool {
    let name = canonical_tool_name(name);
    matches!(
        name,
        "Read"
            | "Glob"
            | "Grep"
            | "WebFetch"
            | "WebSearch"
            | "AskUserQuestion"
            | "EnterPlanMode"
            | "ExitPlanMode"
            | "TaskCreate"
            | "TaskGet"
            | "TaskList"
            | "TaskUpdate"
            | "TaskStop"
            | "TaskOutput"
            | "Config"
            | AGENT_TOOL_NAME
            | lsp_tool::LSP_TOOL_NAME
            | tool_search::TOOL_SEARCH_TOOL_NAME
            | synthetic_output::SYNTHETIC_OUTPUT_TOOL_NAME
            | "CronList"
            | remote_trigger::REMOTE_TRIGGER_TOOL_NAME
            | crate::mcp::LIST_MCP_RESOURCES_TOOL_NAME
            | crate::mcp::READ_MCP_RESOURCE_TOOL_NAME
    )
}

/// Input-aware concurrency safety for the streaming executor's scheduling:
/// the legacy declaration ([`is_concurrency_safe`]) minus the mutating
/// task-list writers this port keeps sequential (they allocate ids and
/// rewrite shared on-disk state under caller-ordered locks, and a
/// read-back must never observe a half-applied write), and minus a
/// `Config` write (`value` present). This widens *scheduling* overlap
/// (Agent fan-out, LSP, ToolSearch, task/MCP reads) without touching
/// fork-execution safety, which stays gated by [`is_parallel_batchable`].
pub fn is_concurrency_safe_call(name: &str, input: &Value) -> bool {
    if !is_concurrency_safe(name) {
        return false;
    }
    match canonical_tool_name(name) {
        "TaskCreate" | "TaskUpdate" | "TaskStop" => false,
        "Config" => input.get("value").is_none(),
        _ => true,
    }
}

// ============================================================================
// Bash permission entry — wiring for the wave-2 read-only / path validators.
// ============================================================================

/// The process facts the Bash validators read. [`BashRuntime::from_process`]
/// derives them the way legacy does; the differential corpus fixes them for
/// tests so parity assertions are host-independent.
#[derive(Clone, Debug)]
pub struct BashRuntime {
    /// `getPlatform() === 'windows'` (`src/utils/platform.js`).
    pub platform_windows: bool,
    /// `process.env.USER_TYPE === 'ant'` (the ant-only env-var and command
    /// allowlists in both validators).
    pub user_type_is_ant: bool,
    /// `homedir()` (`os.homedir`), used by `expandTilde` / the `cd` extractor.
    pub homedir: String,
    /// `SandboxManager.isSandboxingEnabled()`. Defaults to `false`: the Bash
    /// runner in this layer (`shell_tools::execute`) spawns the command
    /// directly with no sandbox wrapper, so "sandboxing off" is this runtime's
    /// actual state — the same state the wave-2 corpus was captured in. The
    /// sandbox lane swaps this for its settings-aware manager once Bash runs
    /// sandboxed.
    pub sandboxing_enabled: bool,
}

impl BashRuntime {
    /// The production wiring: platform via `cfg!(windows)`, user type from
    /// `USER_TYPE`, home via `crate::config::home_dir()`, sandboxing off (see the field
    /// docs).
    pub fn from_process() -> Self {
        Self {
            platform_windows: cfg!(windows),
            user_type_is_ant: std::env::var("USER_TYPE").is_ok_and(|value| value == "ant"),
            homedir: crate::config::home_dir()
                .map(|home| home.to_string_lossy().into_owned())
                .unwrap_or_default(),
            sandboxing_enabled: false,
        }
    }
}

/// The collaborators of the two wave-2 validators.
///
/// `bash_command_is_safe` is ported now ([`bash_security`],
/// `bashCommandIsSafe_DEPRECATED` at `src/tools/BashTool/bashSecurity.ts:2257`),
/// so [`BashPermissionSeams::with_bash_security`] wires it in without the
/// caller naming it. The three remaining collaborators are **not ported yet**:
///
/// * `validate_path` — `validatePath(path, cwd, context, operationType)`
///   (`src/utils/permissions/pathValidation.ts`).
/// * `get_directory_for_path` — `getDirectoryForPath(path)`
///   (`src/utils/path.ts:109`).
/// * `create_read_rule_suggestion` — `createReadRuleSuggestion(dir)`
///   (`src/utils/permissions/PermissionUpdate.ts:361`).
pub struct BashPermissionSeams<'a> {
    /// `bashCommandIsSafe_DEPRECATED(command).behavior` — the regex/quote
    /// security battery behind the read-only gate (`bashSecurity.ts:2257`);
    /// see [`bash_command_is_safe_behavior`].
    pub bash_command_is_safe: &'a dyn Fn(&str) -> PermissionBehavior,
    /// `validatePath` — the rule/working-directory check behind the path
    /// validator (`utils/permissions/pathValidation.ts`).
    pub validate_path: &'a dyn Fn(
        &str,
        &str,
        &ToolPermissionContext,
        FileOperationType,
    ) -> ResolvedPathCheckResult,
    /// `getDirectoryForPath` — suggestion directory for an `ask` result.
    pub get_directory_for_path: &'a dyn Fn(&str) -> String,
    /// `createReadRuleSuggestion` — read-rule suggestion for an `ask` result.
    pub create_read_rule_suggestion: &'a dyn Fn(&str) -> Option<Value>,
    /// The auto-mode classifier's verdict for this command
    /// (`src/utils/permissions/permissions.ts:688-704`), or `None` when no
    /// classifier ran.
    ///
    /// Legacy gates the step on `feature('TRANSCRIPT_CLASSIFIER')`
    /// (`permissions.ts:518-521`), which is OFF in this build
    /// ([`bash_semantics::TRANSCRIPT_CLASSIFIER_FEATURE`]), so
    /// [`BashPermissionSeams::with_bash_security`] — the production wiring —
    /// leaves this `None` and the step is inert exactly as legacy's
    /// dead-code-eliminated branch is. A build that wires a classifier provider
    /// injects the verdict here; it is caller-owned for the same reason
    /// [`crate::messages::build_yolo_rejection_message`] takes its
    /// `bash_classifier` flag as an argument.
    pub auto_mode_verdict: Option<AutoModeVerdict>,
    /// Legacy's bundle-time `feature('TRANSCRIPT_CLASSIFIER')` gate
    /// (`permissions.ts:518`). The shipped wiring sets it to
    /// [`bash_semantics::TRANSCRIPT_CLASSIFIER_FEATURE`] (`false`), so the step
    /// is inert; it is a caller-owned field rather than a constant read for the
    /// same reason [`crate::messages::build_yolo_rejection_message`] takes its
    /// `bash_classifier` flag as an argument — the enabled arm must stay
    /// executable and testable.
    pub transcript_classifier: bool,
    /// `tengu_iron_gate_closed` (`permissions.ts:845-868`), whose GrowthBook
    /// default is `true`: an unreachable classifier denies (`fail closed`)
    /// rather than falling back to the manual prompt.
    pub classifier_fail_closed: bool,
}

impl<'a> BashPermissionSeams<'a> {
    /// The production wiring for the ported half: `bash_command_is_safe` is the
    /// real [`bash_command_is_safe_behavior`]; the three still-unported
    /// collaborators come from the caller.
    pub fn with_bash_security(
        validate_path: &'a dyn Fn(
            &str,
            &str,
            &ToolPermissionContext,
            FileOperationType,
        ) -> ResolvedPathCheckResult,
        get_directory_for_path: &'a dyn Fn(&str) -> String,
        create_read_rule_suggestion: &'a dyn Fn(&str) -> Option<Value>,
    ) -> Self {
        static BASH_COMMAND_IS_SAFE: fn(&str) -> PermissionBehavior = bash_command_is_safe_behavior;
        Self {
            bash_command_is_safe: &BASH_COMMAND_IS_SAFE,
            validate_path,
            get_directory_for_path,
            create_read_rule_suggestion,
            // The shipped build has no classifier provider: legacy's
            // `feature('TRANSCRIPT_CLASSIFIER')` is false, so no verdict exists.
            auto_mode_verdict: None,
            transcript_classifier: bash_semantics::TRANSCRIPT_CLASSIFIER_FEATURE,
            classifier_fail_closed: true,
        }
    }
}

/// The auto-mode classifier's answer for one `ask`, as `classifyYoloAction`
/// returns it (`src/utils/permissions/permissions.ts:688-704`).
///
/// The payloads are `&'static str` because this build ships the classifier OFF
/// ([`bash_semantics::TRANSCRIPT_CLASSIFIER_FEATURE`]), so the only verdicts
/// that can exist today are caller-supplied (tests, and a future provider
/// seam); a provider-backed build must give these owned carriers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum AutoModeVerdict {
    /// `shouldBlock === false`: the action may proceed
    /// (`permissions.ts:914-926`). `reason` is the classifier's own reason.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Allow { reason: &'static str },
    /// `shouldBlock === true` with a reason (`permissions.ts:903-911`).
    Blocked { reason: &'static str },
    /// The classifier call failed (`permissions.ts:845-869`). `model` is the
    /// classifier model name the unavailable message interpolates.
    Unavailable { model: &'static str },
    /// The transcript exceeded the classifier's context window
    /// (`permissions.ts:822-842`), which falls back to normal prompting rather
    /// than denying.
    TranscriptTooLong,
}

/// Legacy's auto-mode classifier step (`src/utils/permissions/permissions.ts`
/// `:518-926`) over the composed Bash permission result.
///
/// It runs only when the bundle-time `feature('TRANSCRIPT_CLASSIFIER')` is on
/// (`transcript_classifier`; the shipped wiring passes
/// [`bash_semantics::TRANSCRIPT_CLASSIFIER_FEATURE`]) and the session mode is
/// `auto` (`:518-521`), and only over an `ask` — legacy
/// converts a `passthrough` to an `ask` first (`:1298-1312`). The four verdict
/// arms are:
///
/// * [`AutoModeVerdict::Allow`] → an `allow` carrying the classifier reason
///   (`:914-926`);
/// * [`AutoModeVerdict::Blocked`] → a `deny` whose message is
///   [`crate::messages::build_yolo_rejection_message`] (`:903-911`);
/// * [`AutoModeVerdict::Unavailable`] with the iron gate closed → a `deny`
///   whose message is
///   [`crate::messages::build_classifier_unavailable_message`] (`:845-868`);
///   with the gate open the result falls through to normal handling (`:870-875`);
/// * [`AutoModeVerdict::TranscriptTooLong`] → normal handling (`:834-842`).
///
/// The plan-mode-plus-auto-active arm (`:522-524`) has no runtime source in
/// this build: `isAutoModeActive()` itself sits behind the same false flag (see
/// `rust/main.rs`'s note on `auto_mode_active`), so only `mode == "auto"` is
/// reproduced.
pub fn apply_auto_mode_classifier(
    result: PermissionResult,
    tool_name: &str,
    mode: &str,
    verdict: Option<AutoModeVerdict>,
    transcript_classifier: bool,
    fail_closed: bool,
) -> PermissionResult {
    let Some(verdict) = verdict else {
        return result;
    };
    if !transcript_classifier || mode != "auto" {
        return result;
    }
    if !matches!(
        result.behavior,
        PermissionBehavior::Ask | PermissionBehavior::Passthrough
    ) {
        return result;
    }
    let classifier_reason = |reason: &str| PermissionDecisionReason::Classifier {
        classifier: "auto-mode".to_owned(),
        reason: reason.to_owned(),
    };
    match verdict {
        // `permissions.ts:918-926`.
        AutoModeVerdict::Allow { reason } => PermissionResult {
            behavior: PermissionBehavior::Allow,
            message: None,
            decision_reason: Some(classifier_reason(reason)),
            suggestions: result.suggestions,
            updated_input: result.updated_input,
            blocked_path: None,
        },
        // `permissions.ts:903-911`: the reason is interpolated into the prefix
        // and the whole `DENIAL_WORKAROUND_GUIDANCE` + rule hint follows.
        AutoModeVerdict::Blocked { reason } => PermissionResult {
            behavior: PermissionBehavior::Deny,
            message: Some(crate::messages::build_yolo_rejection_message(
                reason,
                bash_semantics::BASH_CLASSIFIER_FEATURE,
            )),
            decision_reason: Some(classifier_reason(reason)),
            suggestions: None,
            updated_input: None,
            blocked_path: None,
        },
        // `permissions.ts:857-868`: `reason` is the literal legacy string.
        AutoModeVerdict::Unavailable { model } => {
            if !fail_closed {
                // `:870-875` — fail open, fall back to normal permission handling.
                return result;
            }
            PermissionResult {
                behavior: PermissionBehavior::Deny,
                message: Some(crate::messages::build_classifier_unavailable_message(
                    tool_name, model,
                )),
                decision_reason: Some(classifier_reason("Classifier unavailable")),
                suggestions: None,
                updated_input: None,
                blocked_path: None,
            }
        }
        // `:834-842` — deterministic once the transcript has grown, so legacy
        // falls back to manual approval instead of retrying.
        AutoModeVerdict::TranscriptTooLong => result,
    }
}

/// The composed Bash permission check behind `bashToolCheckPermission`
/// (`src/tools/BashTool/bashPermissions.ts:1050`): runs the wave-2 validators
/// over one command — read-only first (`BashTool.isReadOnly`, the
/// concurrency/auto-allow classifier), path constraints second — with the
/// legacy precedence: a path `ask`/`deny` precedes the read-only auto-allow
/// (`bashPermissions.ts:1106-1163`), and the read-only `ask` (UNC path) wins
/// over a `passthrough`.
///
/// `compound_command_has_cd` is computed here with the ported `commandHasAnyCd`
/// so the caller cannot re-derive it per subcommand (the documented
/// `bashPermissions.ts:2205-2208` bypass). The tree-sitter AST is not ported
/// (and is out of lane), so the path check runs legacy's documented fallback:
/// the shell-quote re-parse path, which `check_path_constraints(None, None, …)`
/// models.
pub fn check_bash_permission(
    command: &str,
    cwd: &str,
    context: &ToolPermissionContext,
    runtime: &BashRuntime,
    seams: &BashPermissionSeams<'_>,
) -> PermissionResult {
    let input = BashInput::from_command(command);
    let compound_command_has_cd =
        bash_semantics::command_has_any_cd(command, runtime.user_type_is_ant);

    let homedir = || runtime.homedir.clone();
    let is_git = |subcommand: &str| {
        bash_semantics::is_normalized_git_command(subcommand, runtime.user_type_is_ant)
    };
    let bare_git_repo = || bash_semantics::is_current_directory_bare_git_repo(cwd);
    let sandboxing = || runtime.sandboxing_enabled;
    let get_cwd = || cwd.to_string();
    let get_original_cwd = || context.original_cwd.clone();

    let read_only_deps = ReadOnlyDeps {
        platform_windows: runtime.platform_windows,
        user_type_is_ant: runtime.user_type_is_ant,
        bash_command_is_safe: seams.bash_command_is_safe,
        is_normalized_git_command: &is_git,
        is_current_directory_bare_git_repo: &bare_git_repo,
        is_sandboxing_enabled: &sandboxing,
        get_cwd: &get_cwd,
        get_original_cwd: &get_original_cwd,
    };

    // 1. Read-only classification first (`BashTool.isReadOnly(input)`).
    let read_only_result =
        check_read_only_constraints(&input, compound_command_has_cd, &read_only_deps);

    let path_deps = PathValidationDeps {
        platform_windows: runtime.platform_windows,
        user_type_is_ant: runtime.user_type_is_ant,
        homedir: &homedir,
        validate_path: seams.validate_path,
        get_directory_for_path: seams.get_directory_for_path,
        create_read_rule_suggestion: seams.create_read_rule_suggestion,
    };

    // 2. Path constraints over the ORIGINAL command (legacy step 3; output
    // redirections are stripped by the splitter, so this must see the whole
    // input — `bashPermissions.ts:2268-2283`).
    let path_result = check_path_constraints(
        &input,
        cwd,
        context,
        Some(compound_command_has_cd),
        None,
        None,
        &path_deps,
    );

    // 3. Legacy precedence: explicit path `ask`/`deny` before the read-only
    // auto-allow; then the read-only `ask` (UNC) or `allow`; else passthrough.
    //
    // The composed answer then goes through the caller-injected auto-mode
    // classifier step (`permissions.ts:518-926`), which is `None` in the
    // shipped build because `feature('TRANSCRIPT_CLASSIFIER')` is off. It is
    // applied here, at the Bash tool's permission entry, because legacy's
    // classifier runs on the tool result this function returns (its `ask`
    // verdict is the classifier's input, `permissions.ts:518-704`).
    let finish = |result: PermissionResult| {
        apply_auto_mode_classifier(
            result,
            "Bash",
            context.mode.as_str(),
            seams.auto_mode_verdict,
            seams.transcript_classifier,
            seams.classifier_fail_closed,
        )
    };
    if matches!(
        path_result.behavior,
        PermissionBehavior::Ask | PermissionBehavior::Deny
    ) {
        return finish(path_result);
    }
    if matches!(
        read_only_result.behavior,
        PermissionBehavior::Ask | PermissionBehavior::Allow
    ) {
        return finish(read_only_result);
    }
    finish(path_result)
}

/// The full built-in tool set, in the order it is presented to the model.
///
/// `Agent` leads because `getAllBaseTools()` opens with `AgentTool`
/// (`src/tools/AgentTool/AgentTool.tsx`, mounted at `src/tools.ts:195`).
///
/// The Agent entry carries the **swarm-filtered** schema, because
/// `isAgentSwarmsEnabled()` (`src/utils/agentSwarmsEnabled.ts`) is false unless
/// this is an ant build or the session opted in with `--agent-teams` /
/// `CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS`; legacy drops `name`, `team_name` and
/// `mode` from `properties` in exactly that case
/// (`src/utils/api.ts:163-167`). Use [`definitions_with_swarms`] when the
/// session did opt in. Input *validation* is unaffected either way: Agent is a
/// `z.object` rather than a `z.strictObject`, so it claims no closed key set
/// here (see [`agent_tool::input_fields`]) and a `team_name` that arrives
/// anyway reaches legacy's own "not yet available on your plan" throw instead of
/// a generic unknown-field error.
///
/// This is the **static, ToolSearch-less** projection of `getAllBaseTools()`
/// (28 entries): the `ToolSearch` spread (`src/tools.ts:249`) is a runtime
/// decision, so it is not part of this table. Use [`definitions_for_session`]
/// for the advertised set a session actually receives — it threads the live
/// [`tool_search_enabled_optimistic_for`] verdict through — or
/// [`definitions_with_swarms_and_tool_search`] to state the ToolSearch gate
/// explicitly.
pub fn definitions() -> Vec<ToolDefinition> {
    definitions_with_swarms_and_tool_search(false, false)
}

/// [`definitions`] with the agent-swarms gate stated explicitly, ToolSearch
/// off. The 28-entry contract this keeps is pinned by
/// `advertised_set::definitions_advertises_exactly_the_full_built_in_table`;
/// it is the ToolSearch-less projection above, not a session verdict.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn definitions_with_swarms(swarms_enabled: bool) -> Vec<ToolDefinition> {
    definitions_with_swarms_and_tool_search(swarms_enabled, false)
}

/// [`definitions_with_swarms`] with the ToolSearch gate stated explicitly.
///
/// `tool_search_enabled` is the session's verdict of
/// [`tool_search_enabled_optimistic_for`] (`isToolSearchEnabledOptimistic()`,
/// `src/utils/toolSearch.ts:270-323`): `true` appends `ToolSearch` last, in
/// the position legacy's spread holds (`src/tools.ts:249` — the final entry
/// of `getAllBaseTools()`), `false` returns the 28-entry table. The caller
/// owns the verdict; this function never reads the environment, so it is a
/// pure function of two booleans and cannot go flaky under test.
pub fn definitions_with_swarms_and_tool_search(
    swarms_enabled: bool,
    tool_search_enabled: bool,
) -> Vec<ToolDefinition> {
    let definitions = vec![
        // `src/tools.ts:195` — `getAllBaseTools()` begins with `AgentTool`, so
        // it is first in declaration order (the advertised order is still
        // partition-sorted later, in `main.rs::sort_advertised_tools`).
        // The description is legacy's `prompt()`, not its `description()` getter:
        // `toolToAPISchema` sends `description: await tool.prompt({ agents, tools, … })`
        // (`src/utils/api.ts:171-176`), and `AgentTool.prompt()` renders the roster
        // inline (`src/tools/AgentTool/prompt.ts:66-287`). Before this line passed
        // [`agent_tool::AGENT_TOOL_DESCRIPTION`] the advertised text was 18 bytes where
        // legacy sends 5599 for a five-agent roster — the same
        // getter-vs-prompt defect lane r62-toolface fixed at five other sites.
        // Byte-equality with the legacy capture is pinned by
        // `tests/agent_description_fixture.rs`, against a golden captured WITH a roster
        // (the shared `tool_descriptions_legacy.txt` `Agent` row was captured with an
        // empty one and is not a valid oracle for this text).
        agent_tool::session_tool_definition(swarms_enabled),
        ToolDefinition::new(
            "Read",
            // Legacy advertises `tool.prompt()` (`src/utils/api.ts:171`, from
            // `FileReadTool.ts:347` through `renderPromptTemplate`,
            // `FileReadTool/prompt.ts:27-58`). The literal here — "Read a UTF-8
            // file under the workspace", 37 bytes against legacy's 1680 — was a
            // hand-written abbreviation with no decision behind it, so the binary
            // UNDER-CLAIMED to the model: none of the image / PDF / notebook /
            // screenshot bullets reached it. `READ_DESCRIPTION` is the verbatim
            // capture (proven byte-equal by
            // `tests/tool_description_fixture.rs`, which compares the wire text,
            // not this constant).
            file_tools::READ_DESCRIPTION,
            json!({
                "type": "object",
                "properties": {
                    "file_path": {"type": "string", "description": "The absolute path to the file to read"},
                    // Legacy's wire schema carries `minimum: 0` for `offset` —
                    // `z.number().int().nonnegative()` (`FileReadTool.ts:230`)
                    // through `zodToJsonSchema` (`src/utils/api.ts:160`),
                    // captured in `.tmp-r50l1-schema.json`. It was `minimum:1`
                    // here, which advertised the legal `offset:0` as an error;
                    // and `limit` is `.positive()`, which converts to
                    // `exclusiveMinimum:0` — the same set in another spelling.
                    // Key ORDER is legacy's too: zod emits `description` first,
                    // then `type`, then the numeric bounds, so these three are
                    // description-first (probe: `.loop/inschema-probe/inschema2`).
                    "offset": {"description": "The line number to start reading from. Only provide if the file is too large to read at once", "type": "integer", "minimum": 0, "maximum": 9007199254740991i64},
                    "limit": {"description": "The number of lines to read. Only provide if the file is too large to read at once.", "type": "integer", "exclusiveMinimum": 0, "maximum": 9007199254740991i64},
                    "pages": {"description": "Page range for PDF files (e.g., \"1-5\", \"3\", \"10-20\"). Only applicable to PDF files. Maximum 20 pages per request.", "type": "string"}
                },
                "required": ["file_path"],
                "additionalProperties": false
            }),
        ),
        ToolDefinition::new(
            "Edit",
            // Same defect as `Read` above: a 38-byte abbreviation of legacy's
            // 1095-byte `tool.prompt()`. [`file_tools::EDIT_DESCRIPTION`] is the
            // verbatim capture (including legacy's trailing space on the
            // pre-read bullet).
            file_tools::EDIT_DESCRIPTION,
            json!({
                "type": "object",
                "properties": {
                    "file_path": {"type": "string", "description": "The absolute path to the file to modify"},
                    "old_string": {"type": "string", "description": "The text to replace"},
                    "new_string": {"type": "string", "description": "The text to replace it with (must be different from old_string)"},
                    "replace_all": {"description": "Replace all occurrences of old_string (default false)", "default": false, "type": "boolean"}
                },
                "required": ["file_path", "old_string", "new_string"],
                "additionalProperties": false
            }),
        ),
        ToolDefinition::new(
            "Write",
            // See `Read` above: 50 bytes of hand-written abbreviation against
            // legacy's 620-byte `tool.prompt()`.
            file_tools::WRITE_DESCRIPTION,
            json!({
                "type": "object",
                "properties": {
                    "file_path": {"type": "string", "description": "The absolute path to the file to write (must be absolute, not relative)"},
                    "content": {"type": "string", "description": "The content to write to the file"}
                },
                "required": ["file_path", "content"],
                "additionalProperties": false
            }),
        ),
        ToolDefinition::new(
            "Glob",
            // Legacy's `tool.prompt()` output, byte-for-byte — see
            // [`search_tools::GLOB_DESCRIPTION`] for how it was captured and
            // why porting it required `--sort=modified` in the executor.
            search_tools::GLOB_DESCRIPTION,
            json!({"type":"object", "properties": {
                "pattern":{"type":"string", "description":"The glob pattern to match files against"},
                "path":{"description":"The directory to search in. If not specified, the current working directory will be used. IMPORTANT: Omit this field to use the default directory. DO NOT enter \"undefined\" or \"null\" - simply omit it for the default behavior. Must be a valid directory path if provided.","type":"string"}
            }, "required":["pattern"], "additionalProperties":false}),
        ),
        ToolDefinition::new(
            "Grep",
            // Same class of defect as `Read`: a 63-byte abbreviation of legacy's
            // 866-byte `tool.prompt()`, so the model was never told to prefer this
            // tool over `grep`/`rg` in Bash, nor about the output modes or the
            // ripgrep escaping rule. [`search_tools::GREP_DESCRIPTION`] is the
            // verbatim capture, already pinned by a unit test in that module.
            search_tools::GREP_DESCRIPTION,
            json!({"type":"object", "properties": {
                    "pattern":{"type":"string","description":"The regular expression pattern to search for in file contents"},
                    "path":{"description":"File or directory to search in (rg PATH). Defaults to current working directory.","type":"string"},
                    "glob":{"description":"Glob pattern to filter files (e.g. \"*.js\", \"*.{ts,tsx}\") - maps to rg --glob","type":"string"},
                    "output_mode":{"description":"Output mode: \"content\" shows matching lines (supports -A/-B/-C context, -n line numbers, head_limit), \"files_with_matches\" shows file paths (supports head_limit), \"count\" shows match counts (supports head_limit). Defaults to \"files_with_matches\".","type":"string","enum":["content", "files_with_matches", "count"]},
                    "-B":{"description":"Number of lines to show before each match (rg -B). Requires output_mode: \"content\", ignored otherwise.","type":"number"},
                    "-A":{"description":"Number of lines to show after each match (rg -A). Requires output_mode: \"content\", ignored otherwise.","type":"number"},
                    "-C":{"description":"Alias for context.","type":"number"},
                    "context":{"description":"Number of lines to show before and after each match (rg -C). Requires output_mode: \"content\", ignored otherwise.","type":"number"},
                    "-n":{"description":"Show line numbers in output (rg -n). Requires output_mode: \"content\", ignored otherwise. Defaults to true.","type":"boolean"},
                    "-i":{"description":"Case insensitive search (rg -i)","type":"boolean"},
                    "type":{"description":"File type to search (rg --type). Common types: js, py, rust, go, java, etc. More efficient than include for standard file types.","type":"string"},
                    "head_limit":{"description":"Limit output to first N lines/entries, equivalent to \"| head -N\". Works across all output modes: content (limits output lines), files_with_matches (limits file paths), count (limits count entries). Defaults to 250 when unspecified. Pass 0 for unlimited (use sparingly — large result sets waste context).","type":"number"},
                    "offset":{"description":"Skip first N lines/entries before applying head_limit, equivalent to \"| tail -n +N | head -N\". Works across all output modes. Defaults to 0.","type":"number"},
                    "multiline":{"description":"Enable multiline mode where . matches newlines and patterns can span lines (rg -U --multiline-dotall). Default: false.","type":"boolean"}
            }, "required":["pattern"], "additionalProperties":false}),
        ),
        bash_prompt::definition(
            json!({"type":"object", "properties":{    "command":{"type":"string", "description":"The command to execute"},    "timeout":{"description":"Optional timeout in milliseconds (max 600000)","type":"number"},    "description":{"description":"Clear, concise description of what this command does in active voice. Never use words like \"complex\" or \"risk\" in the description - just describe what it does.\n\nFor simple commands (git, npm, standard CLI tools), keep it brief (5-10 words):\n- ls → \"List files in current directory\"\n- git status → \"Show working tree status\"\n- npm install → \"Install package dependencies\"\n\nFor commands that are harder to parse at a glance (piped commands, obscure flags, etc.), add enough context to clarify what it does:\n- find . -name \"*.tmp\" -exec rm {} \\; → \"Find and delete all .tmp files recursively\"\n- git reset --hard origin/main → \"Discard all local changes and match remote main\"\n- curl -s url | jq '.data[]' → \"Fetch JSON from URL and extract data array elements\"","type":"string"},    "run_in_background":{"description":"Set to true to run this command in the background. Use Read to read the output later.","type":"boolean"},    "dangerouslyDisableSandbox":{"description":"Set this to true to dangerously override sandbox mode and run commands without sandboxing.","type":"boolean"}
            }, "required":["command"], "additionalProperties":false}),
        ),
        ToolDefinition::new(
            "PowerShell",
            POWERSHELL_TOOL_DESCRIPTION,
            json!({"type":"object", "properties":{    "command":{"type":"string", "description":"The PowerShell command to execute"},    "timeout":{"description":"Optional timeout in milliseconds (max 600000)","type":"number"},    "description":{"description":"Clear, concise description of what this command does in active voice.","type":"string"},    "run_in_background":{"description":"Set to true to run this command in the background. Use Read to read the output later.","type":"boolean"},    "dangerouslyDisableSandbox":{"description":"Set this to true to dangerously override sandbox mode and run commands without sandboxing.","type":"boolean"}
            }, "required":["command"], "additionalProperties":false}),
        ),
        notebook::definition(),
        web_fetch::definition(),
        web_search::definition(),
        todo::definition(),
        ask_user::definition(),
        plan_mode::enter_definition(),
        plan_mode::exit_definition(),
        skill::definition(),
    ];
    // The migrated task/team/worktree/config tools, appended in the order
    // `src/tools.ts` lists them: `TaskOutputTool`, `TaskStopTool`,
    // `ConfigTool`, `TaskCreateTool`, `TaskGetTool`, `TaskUpdateTool`,
    // `TaskListTool`, `EnterWorktreeTool`, `ExitWorktreeTool`,
    // `SendMessageTool`, `TeamCreateTool`, `TeamDeleteTool`. The base list
    // above already differs from legacy's absolute order (legacy begins with
    // `AgentTool`, which is not in this module yet), so these are appended
    // rather than interleaved into the existing entries.
    let mut definitions = definitions;
    definitions.extend(background_tasks::definitions());
    definitions.push(config_tool::definition());
    definitions.extend(task_store::definitions(swarms_enabled));
    definitions.extend(worktree_session::definitions());
    // `src/tools.ts` lists `getSendMessageTool()` before the
    // `isAgentSwarmsEnabled()` team pair, so SendMessage is hoisted ahead of
    // TeamCreate/TeamDelete rather than following them.
    let mut team_definitions = team::definitions();
    if let Some(index) = team_definitions
        .iter()
        .position(|definition| definition.name == SEND_MESSAGE_TOOL_NAME)
    {
        let send_message = team_definitions.remove(index);
        definitions.push(send_message);
    }
    definitions.extend(team_definitions);
    // `ToolSearchTool` is appended here only when the caller states the
    // runtime verdict is on — legacy does the same spread in `getAllBaseTools()`
    // (`src/tools.ts:249`). That predicate is not a constant:
    // `.tmp-vim-probe/tools-oracle.ts` (run under bun, `ANTHROPIC_BASE_URL`
    // unset in the base cell) returns 24 base tools WITH ToolSearch; with a
    // proxy `ANTHROPIC_BASE_URL` exported it returns 23 without, with
    // `ENABLE_TOOL_SEARCH=true` the proxy guard is bypassed (24 again), with
    // `ENABLE_TOOL_SEARCH=false` it is 23, with
    // `CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS=1` it is 23, and on a bedrock
    // provider it stays 24 despite the proxy. Those are the two halves of
    // `isToolSearchEnabledOptimistic()` (`src/utils/toolSearch.ts:270-323`):
    // the `getToolSearchMode()` cascade and the `firstParty` proxy guard.
    //
    // The verdict is threaded in by the caller, never read here: reading global
    // env inside this pure builder would make every test env-dependent and
    // flaky. That is also why `tool_search_mode_for` /
    // `tool_search_enabled_optimistic_for` delegate to
    // `tool_search::tool_search_mode` /
    // `tool_search::tool_search_enabled_optimistic` rather than reimplementing
    // the cascade: there is one cascade, in the leaf.
    //
    // The `ToolSearch` insertion is not the only gate on the tool, but it is the
    // only one over its *advertisement* — `tool_discovery::enabled` additionally
    // requires a deferred tool in the pool (the `-p` path defers MCP tools behind
    // `ToolSearch`), and `request_tools` drops the tool from the request when that
    // is false. So a bare `Read`-only pool legitimately carries no `ToolSearch` row.
    //
    // The default `delta_announce=false` prompt remains the measured capture in
    // `tool_search::TOOL_SEARCH_PROMPT` and `is_builtin_tool` still answers true for
    // the name, so a host layer that does push it needs no other change.
    if tool_search_enabled {
        definitions.push(tool_search::definition(false));
    }
    // Legacy declares `searchHint` on the tool object (`src/Tool.ts:378`) and
    // `ToolSearch` scores it at +4 (`ToolSearchTool.ts:282-285`). Apply the
    // table after every provider has appended its definitions, so a module
    // that builds its own `ToolDefinition` cannot forget the hint; a
    // constructor that already set one keeps it.
    for definition in &mut definitions {
        if definition.search_hint.is_none() {
            definition.search_hint = tool_search_hint(&definition.name).map(str::to_owned);
        }
    }
    definitions
}

/// The legacy `searchHint` values (`src/Tool.ts:378`), keyed by the advertised
/// tool name and transcribed from the declaring tool object. `ToolSearch`
/// scores a hint match at +4 (`ToolSearchTool.ts:282-285`) and counts it as a
/// match for `+required` terms (`:244-251`); the pool builder in
/// [`LocalTools::execute_tool_search`] copies it onto
/// [`tool_search::SearchableTool`].
///
/// The five modules that already export a `SEARCH_HINT` constant contribute it
/// directly, so their hint has one definition. `Brief` is legacy's alias for
/// [`brief_tool::BRIEF_TOOL_NAME`]; aliases are never advertised, so only the
/// primary name is listed.
///
/// Every key must be a name a provider here actually advertises — the lookup is
/// exact and case-sensitive, so a mismatch is a silent drop. Where the provider
/// exports its name as a constant the row uses it, which is why the two MCP
/// resource rows read `crate::mcp`'s `…Tool` constants instead of the unprefixed
/// legacy component names. `every_search_hint_key_names_an_advertised_tool`
/// pins the whole table against the union of the providers' name sets.
pub const TOOL_SEARCH_HINTS: [(&str, &str); 38] = [
    // `AgentTool.tsx:227`
    (AGENT_TOOL_NAME, "delegate work to a subagent"),
    // `AskUserQuestionTool.tsx:111`
    (
        ask_user::ASK_USER_QUESTION_TOOL_NAME,
        "prompt the user with a multiple-choice question",
    ),
    // `BashTool.tsx:422`
    ("Bash", "execute shell commands"),
    // `BriefTool.ts:139`
    (brief_tool::BRIEF_TOOL_NAME, brief_tool::SEARCH_HINT),
    // `ConfigTool.ts:69`
    (
        config_tool::CONFIG_TOOL_NAME,
        "get or set Claude Code settings (theme, model)",
    ),
    // `EnterPlanModeTool.ts:38`
    (
        plan_mode::ENTER_PLAN_MODE_TOOL_NAME,
        "switch to plan mode to design an approach before coding",
    ),
    // `EnterWorktreeTool.ts:54`
    (
        worktree_session::ENTER_WORKTREE_TOOL_NAME,
        "create an isolated git worktree and switch into it",
    ),
    // `ExitPlanModeV2Tool.ts:149`
    (
        plan_mode::EXIT_PLAN_MODE_TOOL_NAME,
        "present plan for approval and start coding (plan mode only)",
    ),
    // `ExitWorktreeTool.ts:150`
    (
        worktree_session::EXIT_WORKTREE_TOOL_NAME,
        "exit a worktree session and return to the original directory",
    ),
    // `FileEditTool.ts:88`
    ("Edit", "modify file contents in place"),
    // `FileReadTool.ts:339`
    ("Read", "read files, images, PDFs, notebooks"),
    // `FileWriteTool.ts:96`
    ("Write", "create or overwrite files"),
    // `GlobTool.ts:59`
    ("Glob", "find files by name pattern or wildcard"),
    // `GrepTool.ts:162`
    ("Grep", "search file contents with regex (ripgrep)"),
    // `ListMcpResourcesTool.ts:52`. Keyed by `mcp`'s own constant, the name
    // `family_tool_definitions` advertises (`mcp.rs:15382`): the row used to say
    // `ListMcpResources`, so the exact-match lookup in
    // [`definitions_with_swarms_and_tool_search`] never found it.
    (
        crate::mcp::LIST_MCP_RESOURCES_TOOL_NAME,
        "list resources from connected MCP servers",
    ),
    // `LSPTool.ts:129`
    (lsp_tool::LSP_TOOL_NAME, lsp_tool::SEARCH_HINT),
    // `NotebookEditTool.ts:92`
    (
        notebook::NOTEBOOK_EDIT_TOOL_NAME,
        "edit Jupyter notebook cells (.ipynb)",
    ),
    // `PowerShellTool.tsx:274`
    ("PowerShell", "execute Windows PowerShell commands"),
    // `ReadMcpResourceTool.ts:61`, same keying as the row above.
    (
        crate::mcp::READ_MCP_RESOURCE_TOOL_NAME,
        "read a specific MCP resource by URI",
    ),
    // `RemoteTriggerTool.ts:48`
    (
        remote_trigger::REMOTE_TRIGGER_TOOL_NAME,
        remote_trigger::SEARCH_HINT,
    ),
    // `CronCreateTool.ts:58`
    (
        cron::CRON_CREATE_TOOL_NAME,
        "schedule a recurring or one-shot prompt",
    ),
    // `CronDeleteTool.ts:37`
    (cron::CRON_DELETE_TOOL_NAME, "cancel a scheduled cron job"),
    // `CronListTool.ts:39`
    (cron::CRON_LIST_TOOL_NAME, "list active cron jobs"),
    // `SendMessageTool.ts:523`
    (
        team::SEND_MESSAGE_TOOL_NAME,
        "send messages to agent teammates (swarm protocol)",
    ),
    // `SkillTool.ts:333`
    (skill::SKILL_TOOL_NAME, "invoke a slash-command skill"),
    // `SyntheticOutputTool.ts:45`
    (
        synthetic_output::SYNTHETIC_OUTPUT_TOOL_NAME,
        synthetic_output::SEARCH_HINT,
    ),
    // `TaskCreateTool.ts:50`
    (
        task_store::TASK_CREATE_TOOL_NAME,
        "create a task in the task list",
    ),
    // `TaskGetTool.ts:40`
    (task_store::TASK_GET_TOOL_NAME, "retrieve a task by ID"),
    // `TaskListTool.ts:35`
    (task_store::TASK_LIST_TOOL_NAME, "list all tasks"),
    // `TaskOutputTool.tsx:146`
    (
        background_tasks::TASK_OUTPUT_TOOL_NAME,
        "read output/logs from a background task",
    ),
    // `TaskStopTool.ts:41`
    (
        background_tasks::TASK_STOP_TOOL_NAME,
        "kill a running background task",
    ),
    // `TaskUpdateTool.ts:90`
    (task_store::TASK_UPDATE_TOOL_NAME, "update a task"),
    // `TeamCreateTool.ts:76`
    (
        team::TEAM_CREATE_TOOL_NAME,
        "create a multi-agent swarm team",
    ),
    // `TeamDeleteTool.ts:34`
    (
        team::TEAM_DELETE_TOOL_NAME,
        "disband a swarm team and clean up",
    ),
    // `TodoWriteTool.ts:33`
    (
        todo::TODO_WRITE_TOOL_NAME,
        "manage the session task checklist",
    ),
    // `WebFetchTool.ts:68`
    (
        web_fetch::WEB_FETCH_TOOL_NAME,
        "fetch and extract content from a URL",
    ),
    // `WebSearchTool.ts:67`
    (
        web_search::WEB_SEARCH_TOOL_NAME,
        "search the web for current information",
    ),
    // `discover_skills` prompt module (`src/constants/prompts.ts`), carried in
    // `discover_skills.rs:57`
    (
        discover_skills::DISCOVER_SKILLS_TOOL_NAME,
        discover_skills::SEARCH_HINT,
    ),
];

/// The legacy `searchHint` for an advertised tool name, if the tool declares
/// one. Exact, case-sensitive match: the table is keyed by the advertised name,
/// the same lookup [`crate::tools::tool_search::execute`] performs over the
/// pool's own names.
pub fn tool_search_hint(name: &str) -> Option<&'static str> {
    TOOL_SEARCH_HINTS
        .iter()
        .find(|(tool, _)| *tool == name)
        .map(|(_, hint)| *hint)
}

// ---------------------------------------------------------------------------
// legacy `outputSchema` — the other half of a `serve` `tools/list` row
// ---------------------------------------------------------------------------
//
// `src/entrypoints/mcp.ts:83-92` advertises `{...tool, description, inputSchema,
// outputSchema}`, so a `tools/list` row carries an `outputSchema` exactly when the
// tool declares one AND `zodToJsonSchema(tool.outputSchema)` has root
// `type: "object"` (`:68-82`; the SDK rejects `anyOf`/`oneOf` roots, `:71-81`).
// `ToolDefinition` has no field for it, and adding one is blocked from this
// module: `rust/api.rs:11325`, `rust/providers.rs:4403`,
// `rust/tools/task_store.rs:1488-1500` and `rust/computer_use/golden.rs:191`
// build the struct with a struct literal, so a new field is a compile error in
// files this lane does not own. The capture therefore lives in a name-keyed
// table — the shape [`TOOL_SEARCH_HINTS`] already uses for the sibling leaked
// property — and `serve_advertise_tool` reads it through
// [`output_schema_for`].

/// Legacy's `outputSchema` for `Glob`, verbatim as `tools/list` carries it.
///
/// **Captured, not transcribed.** The document is what
/// `zodToJsonSchema(GlobTool.outputSchema)` returns, i.e.
/// `toJSONSchema` from zod 4.3.6 (`src/utils/zodToJsonSchema.ts:17-23`, the exact
/// converter `src/entrypoints/mcp.ts:70` calls) applied to
/// `GlobTool.outputSchema` (`src/tools/GlobTool/GlobTool.ts:39-52`), serialised
/// with sorted keys. Sorted is also what this build emits: `serde_json::Value`
/// backs objects with a `BTreeMap`, so [`output_schema_for`]'s round-trip is
/// byte-identical to the capture. The root `$schema` zod stamps is part of it —
/// `mcp.ts:80` casts the converted document straight to `ToolOutput`, so the key
/// really is on the wire.
///
/// 563 bytes, sha256
/// `0ea0ad25a0a042b1b51bed4f80a651339c8040513ad34ef137b2a1396a359ff4`, pinned by
/// `output_schema_rows_match_the_legacy_capture`.
pub const GLOB_OUTPUT_SCHEMA: &str = r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","additionalProperties":false,"properties":{"durationMs":{"description":"Time taken to execute the search in milliseconds","type":"number"},"filenames":{"description":"Array of file paths that match the pattern","items":{"type":"string"},"type":"array"},"numFiles":{"description":"Total number of files found","type":"number"},"truncated":{"description":"Whether results were truncated (limited to 100 files)","type":"boolean"}},"required":["durationMs","numFiles","filenames","truncated"],"type":"object"}"#;

/// Legacy's `outputSchema` for `NotebookEdit`, same provenance as
/// [`GLOB_OUTPUT_SCHEMA`] and from `NotebookEditTool.outputSchema`
/// (`src/tools/NotebookEditTool/NotebookEditTool.ts:60-85`). It also shows the
/// one detail the schema's own text does not: `cell_id` and `error` are
/// `.optional()`, so they are absent from `required` — the array order is zod's
/// declaration order, not sorted, and arrays are the one place the capture's
/// ordering survives `serde_json` untouched.
///
/// 1012 bytes, sha256
/// `1e680f4adf6d8f38f9769764328e3cace27113e6259b9290464bc29c8c463c5d`, pinned by
/// `output_schema_rows_match_the_legacy_capture`.
pub const NOTEBOOK_EDIT_OUTPUT_SCHEMA: &str = r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","additionalProperties":false,"properties":{"cell_id":{"description":"The ID of the cell that was edited","type":"string"},"cell_type":{"description":"The type of the cell","enum":["code","markdown"],"type":"string"},"edit_mode":{"description":"The edit mode that was used","type":"string"},"error":{"description":"Error message if the operation failed","type":"string"},"language":{"description":"The programming language of the notebook","type":"string"},"new_source":{"description":"The new source code that was written to the cell","type":"string"},"notebook_path":{"description":"The path to the notebook file","type":"string"},"original_file":{"description":"The original notebook content before modification","type":"string"},"updated_file":{"description":"The updated notebook content after modification","type":"string"}},"required":["new_source","cell_type","language","edit_mode","notebook_path","original_file","updated_file"],"type":"object"}"#;

/// Legacy's `outputSchema` for six more pool rows. Provenance is identical to
/// [`GLOB_OUTPUT_SCHEMA`]'s (same converter, same sorted-key serialisation, same
/// root-object filter); only the declaring file differs, cited per row:
///
/// * `EnterPlanMode` — `src/tools/EnterPlanModeTool/EnterPlanModeTool.ts:28-33`
/// * `EnterWorktree` — `src/tools/EnterWorktreeTool/EnterWorktreeTool.ts:42-49`
/// * `ExitWorktree` — `src/tools/ExitWorktreeTool/ExitWorktreeTool.ts:47-59`
/// * `Grep` — `src/tools/GrepTool/GrepTool.ts:144-156`
/// * `TaskStop` — `src/tools/TaskStopTool/TaskStopTool.ts:22`
/// * `ToolSearch` — `src/tools/ToolSearchTool/ToolSearchTool.ts:37`
///
/// `TaskStop`'s row is the one that shows why these must be captures: the port's
/// own `mapToolResultToToolResultBlockParam` sends `message`/`task_id`/`task_type`
/// (plus `command` when it has one), and only legacy's schema says which of those
/// are REQUIRED.
/// 225 bytes, sha256
/// `a3d61c43e17761158ad9a4fd03fd0e500e85d55d23b07674853db2ea712c1ea5`.
pub const ENTER_PLAN_MODE_OUTPUT_SCHEMA: &str = r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","additionalProperties":false,"properties":{"message":{"description":"Confirmation that plan mode was entered","type":"string"}},"required":["message"],"type":"object"}"#;

/// 252 bytes, sha256
/// `4fa19d4e4123e3987fe1cb9bd61014df2e6a0801dd78430daa66cd2d63194847`. Note
/// `required` is `["worktreePath","message"]` while `worktreeBranch` is optional —
/// zod's declaration order, not sorted, and not something to "tidy".
pub const ENTER_WORKTREE_OUTPUT_SCHEMA: &str = r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","additionalProperties":false,"properties":{"message":{"type":"string"},"worktreeBranch":{"type":"string"},"worktreePath":{"type":"string"}},"required":["worktreePath","message"],"type":"object"}"#;

/// 467 bytes, sha256
/// `fe4fec8544de6cc2f9676885c146f049dcedbd12b0ad714f3aa89236997b9650`.
pub const EXIT_WORKTREE_OUTPUT_SCHEMA: &str = r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","additionalProperties":false,"properties":{"action":{"enum":["keep","remove"],"type":"string"},"discardedCommits":{"type":"number"},"discardedFiles":{"type":"number"},"message":{"type":"string"},"originalCwd":{"type":"string"},"tmuxSessionName":{"type":"string"},"worktreeBranch":{"type":"string"},"worktreePath":{"type":"string"}},"required":["action","originalCwd","worktreePath","message"],"type":"object"}"#;

/// 466 bytes, sha256
/// `b57a7e2d220fb3f4374acd18f4472a2d8b4b1339982e5c5b3829165248c2588e`.
pub const GREP_OUTPUT_SCHEMA: &str = r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","additionalProperties":false,"properties":{"appliedLimit":{"type":"number"},"appliedOffset":{"type":"number"},"content":{"type":"string"},"filenames":{"items":{"type":"string"},"type":"array"},"mode":{"enum":["content","files_with_matches","count"],"type":"string"},"numFiles":{"type":"number"},"numLines":{"type":"number"},"numMatches":{"type":"number"}},"required":["numFiles","filenames"],"type":"object"}"#;

/// 497 bytes, sha256
/// `7b98afccc859185afc6c77e78da460ea0da1356a66eeb9a307ecccd5f05bd61d`.
pub const TASK_STOP_OUTPUT_SCHEMA: &str = r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","additionalProperties":false,"properties":{"command":{"description":"The command or description of the stopped task","type":"string"},"message":{"description":"Status message about the operation","type":"string"},"task_id":{"description":"The ID of the task that was stopped","type":"string"},"task_type":{"description":"The type of the task that was stopped","type":"string"}},"required":["message","task_id","task_type"],"type":"object"}"#;

/// 357 bytes, sha256
/// `c8a9da99d15b311fa999cdbbbeca21f39693b3bd22d242e126914e9d21ed1660`. The only
/// row here whose tool the `-p` cell gates out — `ToolSearch` is advertised only
/// when [`tool_search_enabled_optimistic_for`] says so (`src/tools.ts:249`), so the
/// capture comes from `getAllBaseTools()`, not from the gated pool.
pub const TOOL_SEARCH_OUTPUT_SCHEMA: &str = r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","additionalProperties":false,"properties":{"matches":{"items":{"type":"string"},"type":"array"},"pending_mcp_servers":{"items":{"type":"string"},"type":"array"},"query":{"type":"string"},"total_deferred_tools":{"type":"number"}},"required":["matches","query","total_deferred_tools"],"type":"object"}"#;

/// Legacy's `outputSchema` for the other eight pool rows. Provenance is
/// identical to [`GLOB_OUTPUT_SCHEMA`]'s — same converter
/// (`src/utils/zodToJsonSchema.ts:17-23`), same sorted-key serialisation, same
/// root-object filter (`src/entrypoints/mcp.ts:68-82`) — with each row's
/// declaring site cited on its own doc:
///
/// * `AskUserQuestion` — `src/tools/AskUserQuestionTool/AskUserQuestionTool.tsx:69-73`
/// * `Bash` — `src/tools/BashTool/BashTool.tsx:279-294`
/// * `Edit` — `src/tools/FileEditTool/types.ts:63-80`
/// * `Write` — `src/tools/FileWriteTool/FileWriteTool.ts:68-88`
/// * `WebSearch` — `src/tools/WebSearchTool/WebSearchTool.ts:45-55`
/// * `TodoWrite` — `src/tools/TodoWriteTool/TodoWriteTool.ts:20-26`
/// * `ExitPlanMode` — `src/tools/ExitPlanModeTool/ExitPlanModeV2Tool.ts:110-142`
/// * `WebFetch` — `src/tools/WebFetchTool/WebFetchTool.ts:32-45`
///
/// These are the rows a hand-written port would get wrong the way `TaskStop`
/// was: `AskUserQuestion`'s `answers`/`annotations` are `z.record(...)`, so zod
/// stamps `propertyNames` plus an `additionalProperties` SCHEMA where a
/// transcription would put `true`, and only `required: ["questions","answers"]`
/// says `annotations` is optional. Nothing here is inferred.
/// 2717 bytes, sha256
/// `34ea57afac8716bcced861601882bc9f8996371108a58d8cb13bb13cd5dbaf4f`.
pub const ASK_USER_QUESTION_OUTPUT_SCHEMA: &str = r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","additionalProperties":false,"properties":{"annotations":{"additionalProperties":{"additionalProperties":false,"properties":{"notes":{"description":"Free-text notes the user added to their selection.","type":"string"},"preview":{"description":"The preview content of the selected option, if the question used previews.","type":"string"}},"type":"object"},"description":"Optional per-question annotations from the user (e.g., notes on preview selections). Keyed by question text.","propertyNames":{"type":"string"},"type":"object"},"answers":{"additionalProperties":{"type":"string"},"description":"The answers provided by the user (question text -> answer string; multi-select answers are comma-separated)","propertyNames":{"type":"string"},"type":"object"},"questions":{"description":"The questions that were asked","items":{"additionalProperties":false,"properties":{"header":{"description":"Very short label displayed as a chip/tag (max 12 chars). Examples: \"Auth method\", \"Library\", \"Approach\".","type":"string"},"multiSelect":{"default":false,"description":"Set to true to allow the user to select multiple options instead of just one. Use when choices are not mutually exclusive.","type":"boolean"},"options":{"description":"The available choices for this question. Must have 2-4 options. Each option should be a distinct, mutually exclusive choice (unless multiSelect is enabled). There should be no 'Other' option, that will be provided automatically.","items":{"additionalProperties":false,"properties":{"description":{"description":"Explanation of what this option means or what will happen if chosen. Useful for providing context about trade-offs or implications.","type":"string"},"label":{"description":"The display text for this option that the user will see and select. Should be concise (1-5 words) and clearly describe the choice.","type":"string"},"preview":{"description":"Optional preview content rendered when this option is focused. Use for mockups, code snippets, or visual comparisons that help users compare options. See the tool description for the expected content format.","type":"string"}},"required":["label","description"],"type":"object"},"maxItems":4,"minItems":2,"type":"array"},"question":{"description":"The complete question to ask the user. Should be clear, specific, and end with a question mark. Example: \"Which library should we use for date formatting?\" If multiSelect is true, phrase it accordingly, e.g. \"Which features do you want to enable?\"","type":"string"}},"required":["question","header","options","multiSelect"],"type":"object"},"type":"array"}},"required":["questions","answers"],"type":"object"}"#;

/// 1707 bytes, sha256
/// `009f3fda41684ccbc7f2d7a8b0e2c549de7c5e1374fc558d951895a26b95cca2`. The
/// `structuredContent` node is `z.array(z.any())`, so zod emits a bare
/// `"items":{}` — an empty subschema, not `"items":{"type":"object"}`.
pub const BASH_OUTPUT_SCHEMA: &str = r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","additionalProperties":false,"properties":{"assistantAutoBackgrounded":{"description":"True if assistant-mode auto-backgrounded a long-running blocking command","type":"boolean"},"backgroundTaskId":{"description":"ID of the background task if command is running in background","type":"string"},"backgroundedByUser":{"description":"True if the user manually backgrounded the command with Ctrl+B","type":"boolean"},"dangerouslyDisableSandbox":{"description":"Flag to indicate if sandbox mode was overridden","type":"boolean"},"interrupted":{"description":"Whether the command was interrupted","type":"boolean"},"isImage":{"description":"Flag to indicate if stdout contains image data","type":"boolean"},"noOutputExpected":{"description":"Whether the command is expected to produce no output on success","type":"boolean"},"persistedOutputPath":{"description":"Path to the persisted full output in tool-results dir (set when output is too large for inline)","type":"string"},"persistedOutputSize":{"description":"Total size of the output in bytes (set when output is too large for inline)","type":"number"},"rawOutputPath":{"description":"Path to raw output file for large MCP tool outputs","type":"string"},"returnCodeInterpretation":{"description":"Semantic interpretation for non-error exit codes with special meaning","type":"string"},"stderr":{"description":"The standard error output of the command","type":"string"},"stdout":{"description":"The standard output of the command","type":"string"},"structuredContent":{"description":"Structured content blocks","items":{},"type":"array"}},"required":["stdout","stderr","interrupted"],"type":"object"}"#;

/// 1575 bytes, sha256
/// `f0472e096d47094ac159aba319b8463a2bac616707d6562fefb8c52bc150d719`. Only
/// three of the seven required keys are the edit itself; `gitDiff` is optional
/// but its `repository` is `z.string().nullable()`, hence the `anyOf` with
/// `{"type":"null"}` inside an otherwise `additionalProperties: false` object.
pub const EDIT_OUTPUT_SCHEMA: &str = r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","additionalProperties":false,"properties":{"filePath":{"description":"The file path that was edited","type":"string"},"gitDiff":{"additionalProperties":false,"properties":{"additions":{"type":"number"},"changes":{"type":"number"},"deletions":{"type":"number"},"filename":{"type":"string"},"patch":{"type":"string"},"repository":{"anyOf":[{"type":"string"},{"type":"null"}],"description":"GitHub owner/repo when available"},"status":{"enum":["modified","added"],"type":"string"}},"required":["filename","status","additions","deletions","changes","patch"],"type":"object"},"newString":{"description":"The new string that replaced it","type":"string"},"oldString":{"description":"The original string that was replaced","type":"string"},"originalFile":{"description":"The original file contents before editing","type":"string"},"replaceAll":{"description":"Whether all occurrences were replaced","type":"boolean"},"structuredPatch":{"description":"Diff patch showing the changes","items":{"additionalProperties":false,"properties":{"lines":{"items":{"type":"string"},"type":"array"},"newLines":{"type":"number"},"newStart":{"type":"number"},"oldLines":{"type":"number"},"oldStart":{"type":"number"}},"required":["oldStart","oldLines","newStart","newLines","lines"],"type":"object"},"type":"array"},"userModified":{"description":"Whether the user modified the proposed changes","type":"boolean"}},"required":["filePath","oldString","newString","originalFile","structuredPatch","userModified","replaceAll"],"type":"object"}"#;

/// 1469 bytes, sha256
/// `c1288e0d1217c09b910d1622e4afe03906d438f09f469899438c643cc502a004`.
/// `originalFile` is REQUIRED and nullable (`z.string().nullable()`), which is
/// the `Write` counterpart of `Edit`'s optional `gitDiff`: `required` says the
/// key is always present, the `anyOf` says its value can be `null`.
pub const WRITE_OUTPUT_SCHEMA: &str = r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","additionalProperties":false,"properties":{"content":{"description":"The content that was written to the file","type":"string"},"filePath":{"description":"The path to the file that was written","type":"string"},"gitDiff":{"additionalProperties":false,"properties":{"additions":{"type":"number"},"changes":{"type":"number"},"deletions":{"type":"number"},"filename":{"type":"string"},"patch":{"type":"string"},"repository":{"anyOf":[{"type":"string"},{"type":"null"}],"description":"GitHub owner/repo when available"},"status":{"enum":["modified","added"],"type":"string"}},"required":["filename","status","additions","deletions","changes","patch"],"type":"object"},"originalFile":{"anyOf":[{"type":"string"},{"type":"null"}],"description":"The original file content before the write (null for new files)"},"structuredPatch":{"description":"Diff patch showing the changes","items":{"additionalProperties":false,"properties":{"lines":{"items":{"type":"string"},"type":"array"},"newLines":{"type":"number"},"newStart":{"type":"number"},"oldLines":{"type":"number"},"oldStart":{"type":"number"}},"required":["oldStart","oldLines","newStart","newLines","lines"],"type":"object"},"type":"array"},"type":{"description":"Whether a new file was created or an existing file was updated","enum":["create","update"],"type":"string"}},"required":["type","filePath","content","structuredPatch","originalFile"],"type":"object"}"#;

/// 1028 bytes, sha256
/// `de29474ee20999dff7d0b6dfb1d1871616cf4d41f4f5d838c095b8e3f531918c`. Its
/// `results` items are `z.union([<search result>, z.string()])`, so the wire
/// carries an `anyOf` — legal only because `mcp.ts:74-79` filters on the ROOT
/// node's `type`, never on nested ones.
pub const WEB_SEARCH_OUTPUT_SCHEMA: &str = r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","additionalProperties":false,"properties":{"durationSeconds":{"description":"Time taken to complete the search operation","type":"number"},"query":{"description":"The search query that was executed","type":"string"},"results":{"description":"Search results and/or text commentary from the model","items":{"anyOf":[{"additionalProperties":false,"properties":{"content":{"description":"Array of search hits","items":{"additionalProperties":false,"properties":{"snippet":{"description":"A short description of the search result","type":"string"},"title":{"description":"The title of the search result","type":"string"},"url":{"description":"The URL of the search result","type":"string"}},"required":["title","url"],"type":"object"},"type":"array"},"tool_use_id":{"description":"ID of the tool use","type":"string"}},"required":["tool_use_id","content"],"type":"object"},{"type":"string"}]},"type":"array"}},"required":["query","results","durationSeconds"],"type":"object"}"#;

/// 897 bytes, sha256
/// `ec82e6db1f5b340724db18cf269de5ea1325d044d68f054c732c96fa3e532c50`.
/// `verificationNudgeNeeded` is `.optional()`, so it is the one property absent
/// from `required`; `oldTodos`/`newTodos` share the same item shape and zod
/// inlines it twice rather than emitting a `$defs`/`$ref` pair.
pub const TODO_WRITE_OUTPUT_SCHEMA: &str = r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","additionalProperties":false,"properties":{"newTodos":{"description":"The todo list after the update","items":{"additionalProperties":false,"properties":{"activeForm":{"minLength":1,"type":"string"},"content":{"minLength":1,"type":"string"},"status":{"enum":["pending","in_progress","completed"],"type":"string"}},"required":["content","status","activeForm"],"type":"object"},"type":"array"},"oldTodos":{"description":"The todo list before the update","items":{"additionalProperties":false,"properties":{"activeForm":{"minLength":1,"type":"string"},"content":{"minLength":1,"type":"string"},"status":{"enum":["pending","in_progress","completed"],"type":"string"}},"required":["content","status","activeForm"],"type":"object"},"type":"array"},"verificationNudgeNeeded":{"type":"boolean"}},"required":["oldTodos","newTodos"],"type":"object"}"#;

/// 876 bytes, sha256
/// `08e4aaac64ced96a1c5cf9733faa24c1e1d8151b0ee51933000b5ef7d6d324e2`.
/// `plan` is required and nullable, `isAgent` is required and bare (no
/// `description` — `ExitPlanModeV2Tool.ts:116` declares neither), and the five
/// descriptive extras are optional.
pub const EXIT_PLAN_MODE_OUTPUT_SCHEMA: &str = r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","additionalProperties":false,"properties":{"awaitingLeaderApproval":{"description":"When true, the teammate has sent a plan approval request to the team leader","type":"boolean"},"filePath":{"description":"The file path where the plan was saved","type":"string"},"hasTaskTool":{"description":"Whether the Agent tool is available in the current context","type":"boolean"},"isAgent":{"type":"boolean"},"plan":{"anyOf":[{"type":"string"},{"type":"null"}],"description":"The plan that was presented to the user"},"planWasEdited":{"description":"True when the user edited the plan (CCR web UI or Ctrl+G); determines whether the plan is echoed back in tool_result","type":"boolean"},"requestId":{"description":"Unique identifier for the plan approval request","type":"string"}},"required":["plan","isAgent"],"type":"object"}"#;

/// 649 bytes, sha256
/// `dfab3d9383b6902c737345efee32272cff801c7f259245285b461cc5ad67ec0b`. Every
/// property is required — no `.optional()` in `WebFetchTool.ts:32-45` — so
/// `required` lists all six, in zod's declaration order.
pub const WEB_FETCH_OUTPUT_SCHEMA: &str = r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","additionalProperties":false,"properties":{"bytes":{"description":"Size of the fetched content in bytes","type":"number"},"code":{"description":"HTTP response code","type":"number"},"codeText":{"description":"HTTP response code text","type":"string"},"durationMs":{"description":"Time taken to fetch and process the content","type":"number"},"result":{"description":"Processed result from applying the prompt to the content","type":"string"},"url":{"description":"The URL that was fetched","type":"string"}},"required":["bytes","code","codeText","result","durationMs","url"],"type":"object"}"#;

/// The captured legacy `outputSchema` rows, keyed by advertised tool name.
///
/// Legacy carries one on 16 of its 20 pool rows (absent on `Agent`, `TaskOutput`,
/// `Read` and `Skill`, which declare none —
/// `.loop/r115-briefs/SERVEMETA-ORDER.json` `rows_20.<name>.has_outputSchema`),
/// and all sixteen are captured here: eight from the first sweep plus the eight
/// above, none larger than `AskUserQuestion`'s 2717 bytes. `ToolSearch` is in
/// the table even though the `-p` cell gates it out of the pool
/// ([`tool_search_enabled_optimistic_for`], `src/tools.ts:249`), because the
/// capture is `getAllBaseTools()`'s schema, not the gated pool's. No row is
/// guessed.
pub const TOOL_OUTPUT_SCHEMAS: [(&str, &str); 16] = [
    ("AskUserQuestion", ASK_USER_QUESTION_OUTPUT_SCHEMA),
    ("Bash", BASH_OUTPUT_SCHEMA),
    ("Edit", EDIT_OUTPUT_SCHEMA),
    ("EnterPlanMode", ENTER_PLAN_MODE_OUTPUT_SCHEMA),
    ("EnterWorktree", ENTER_WORKTREE_OUTPUT_SCHEMA),
    ("ExitPlanMode", EXIT_PLAN_MODE_OUTPUT_SCHEMA),
    ("ExitWorktree", EXIT_WORKTREE_OUTPUT_SCHEMA),
    ("Glob", GLOB_OUTPUT_SCHEMA),
    ("Grep", GREP_OUTPUT_SCHEMA),
    ("NotebookEdit", NOTEBOOK_EDIT_OUTPUT_SCHEMA),
    ("TaskStop", TASK_STOP_OUTPUT_SCHEMA),
    ("TodoWrite", TODO_WRITE_OUTPUT_SCHEMA),
    ("ToolSearch", TOOL_SEARCH_OUTPUT_SCHEMA),
    ("WebFetch", WEB_FETCH_OUTPUT_SCHEMA),
    ("WebSearch", WEB_SEARCH_OUTPUT_SCHEMA),
    ("Write", WRITE_OUTPUT_SCHEMA),
];

/// Legacy's captured `outputSchema` for an advertised tool, parsed ready for the
/// `tools/list` row.
///
/// `None` means legacy declares no `outputSchema` for the name, or the name is
/// not a pool row at all. `None` for `Agent`/`TaskOutput`/`Read`/`Skill` is
/// legacy-accurate — they declare none — and every other row of the 20 has a
/// capture in [`TOOL_OUTPUT_SCHEMAS`]. Callers must omit the key rather than
/// emit an empty object.
pub fn output_schema_for(name: &str) -> Option<Value> {
    TOOL_OUTPUT_SCHEMAS
        .iter()
        .find(|(tool, _)| *tool == name)
        .map(|(_, schema)| {
            serde_json::from_str(schema).expect("captured outputSchema rows are JSON")
        })
}

/// The JSON-Schema dialect URI zod v4's `toJSONSchema` stamps at the root of
/// every object schema it converts (`src/utils/zodToJsonSchema.ts:20`), and
/// therefore the FIRST key of every legacy `tools/list` row's `inputSchema`
/// (`src/entrypoints/mcp.ts:90`).
///
/// Captured, not assumed: `.loop/inschema-probe/tools-list.json` is the real
/// legacy server (`bun run ./src/bootstrap-entry.ts mcp serve`, generator
/// `.loop/inschema-probe/probe.mjs`) answering a `tools/list` request, and all 20
/// rows carry `$schema` at index 0 of `inputSchema`, ahead of `type`. The
/// `outputSchema` half of the same row has carried it since those captures were
/// transcribed ([`TOOL_OUTPUT_SCHEMAS`]); the advertised `inputSchema` did not.
pub const LEGACY_JSON_SCHEMA_DIALECT: &str = "https://json-schema.org/draft/2020-12/schema";

/// Stamp [`LEGACY_JSON_SCHEMA_DIALECT`] onto a schema body in zod's position —
/// first key, ahead of `type`.
///
/// `serde_json` is built with `preserve_order` (`Cargo.toml:42`), so the rebuilt
/// map serialises as `{"$schema":…,` followed by the body's own key order, which
/// is the byte shape `zodToJsonSchema` produces and the capture records. A body
/// that already carries `$schema` is returned untouched (idempotent), and a
/// non-object body is passed through rather than wrapped, because a wrapper would
/// change its meaning.
pub fn with_legacy_root_schema(schema: Value) -> Value {
    match schema {
        Value::Object(map) if !map.contains_key("$schema") => {
            let mut stamped = serde_json::Map::with_capacity(map.len() + 1);
            stamped.insert("$schema".to_owned(), json!(LEGACY_JSON_SCHEMA_DIALECT));
            for (key, value) in map {
                stamped.insert(key, value);
            }
            Value::Object(stamped)
        }
        other => other,
    }
}

/// Move the listed keys to the front without adding, removing, or changing any
/// schema content. Unlisted keys retain their original relative order.
fn reorder_schema_keys(value: &mut Value, keys: &[&str]) {
    let Some(map) = value.as_object_mut() else {
        return;
    };
    let mut original = std::mem::take(map);
    for key in keys {
        if let Some(value) = original.remove(*key) {
            map.insert((*key).to_owned(), value);
        }
    }
    map.extend(original);
}

fn reorder_schema_at(schema: &mut Value, pointer: &str, keys: &[&str]) {
    if let Some(value) = schema.pointer_mut(pointer) {
        reorder_schema_keys(value, keys);
    }
}

/// `zodToJsonSchema` keeps JavaScript insertion order. In these thirteen tools,
/// `.describe()`/`.optional()`/`.default()` place property metadata in a
/// different order from the Rust literals, although the parsed schemas are
/// equal. Apply only the orders measured in the F-12 request captures; a global
/// description-first rule would corrupt tools whose legacy schema is type-first.
fn with_legacy_zod_property_order(name: &str, mut schema: Value) -> Value {
    let description_first: &[&str] = match name {
        "AskUserQuestion" => &["answers", "annotations", "metadata"],
        "EnterWorktree" => &["name"],
        "ExitPlanMode" => &["allowedPrompts"],
        "ExitWorktree" => &["discard_changes"],
        "NotebookEdit" => &["cell_id", "cell_type", "edit_mode"],
        "Skill" => &["args"],
        "TaskOutput" => &["block"],
        "TaskStop" => &["task_id", "shell_id"],
        "TaskCreate" => &["activeForm", "metadata"],
        "TaskUpdate" => &[
            "subject",
            "description",
            "activeForm",
            "status",
            "addBlocks",
            "addBlockedBy",
            "owner",
            "metadata",
        ],
        "SendMessage" => &["summary"],
        "TeamCreate" => &["description", "agent_type"],
        // `TodoWrite` differs in an array's `items` position, not by a
        // description-first property.
        "TodoWrite" => &[],
        _ => return schema,
    };
    for property in description_first {
        let pointer = format!("/properties/{property}");
        reorder_schema_at(&mut schema, &pointer, &["description"]);
    }
    match name {
        "AskUserQuestion" => {
            for pointer in [
                "/properties/questions",
                "/properties/questions/items/properties/options",
            ] {
                reorder_schema_at(
                    &mut schema,
                    pointer,
                    &["minItems", "maxItems", "type", "items", "description"],
                );
            }
            reorder_schema_at(
                &mut schema,
                "/properties/questions/items/properties/multiSelect",
                &["default", "description", "type"],
            );
            for pointer in [
                "/properties/questions/items/properties/options/items/properties/preview",
                "/properties/annotations/additionalProperties/properties/preview",
                "/properties/annotations/additionalProperties/properties/notes",
                "/properties/metadata/properties/source",
            ] {
                reorder_schema_at(&mut schema, pointer, &["description"]);
            }
            for property in ["answers", "annotations"] {
                let pointer = format!("/properties/{property}");
                reorder_schema_at(
                    &mut schema,
                    &pointer,
                    &[
                        "description",
                        "type",
                        "propertyNames",
                        "additionalProperties",
                    ],
                );
            }
            reorder_schema_at(
                &mut schema,
                "/properties/metadata",
                &["description", "type", "properties", "additionalProperties"],
            );
        }
        "ExitWorktree" => reorder_schema_at(
            &mut schema,
            "/properties/action",
            &["type", "enum", "description"],
        ),
        "NotebookEdit" => {
            for property in ["cell_type", "edit_mode"] {
                let pointer = format!("/properties/{property}");
                reorder_schema_at(&mut schema, &pointer, &["description", "type", "enum"]);
            }
        }
        "TaskOutput" => {
            reorder_schema_at(
                &mut schema,
                "/properties/block",
                &["description", "default", "type"],
            );
            reorder_schema_at(
                &mut schema,
                "/properties/timeout",
                &["default", "description", "type", "minimum", "maximum"],
            );
        }
        "TodoWrite" => reorder_schema_at(
            &mut schema,
            "/properties/todos",
            &["type", "items", "description"],
        ),
        _ => {}
    }
    schema
}

/// Provider-facing schema conversion: the root dialect and nested insertion
/// order both come from legacy's `zodToJsonSchema` (`src/utils/api.ts:160`).
pub fn with_legacy_wire_schema(name: &str, schema: Value) -> Value {
    with_legacy_zod_property_order(name, with_legacy_root_schema(schema))
}

/// Legacy `isDeferredTool` (`src/tools/ToolSearchTool/prompt.ts:62-108`) for a
/// built-in tool name.
///
/// The legacy set is not a caller-supplied accumulator: `claude.ts:1134-1140`
/// scans the whole tool table with `isDeferredTool`, which defers exactly the
/// tools whose declaration says `shouldDefer: true` (MCP tools and the
/// `FORK_SUBAGENT` / `BRIEF` / `SendUserFile` exceptions are separate arms).
/// Rust's request-time accumulator (`main.rs:11441-11498`) only learns the
/// MCP/LSP/Cron names, so a pool built solely from it left every built-in
/// `shouldDefer` tool inline and made `tool_discovery::enabled` see an empty
/// deferred set (F-09). This classifier is the missing half, kept next to the
/// advertised table so the two cannot drift.
///
/// The 20-row `serve_tool_metadata` table already records the measured
/// `shouldDefer` flag for the tools in legacy's `getTools()` pool; the names
/// below it are the ones that pool does not reach (gated, MCP-family, cron,
/// swarm, task quartet, remote trigger). Both halves are transcribed from the
/// legacy declarations cited beside each row.
pub fn is_deferred_tool_name(name: &str) -> bool {
    // `prompt.ts:71`: the model needs ToolSearch itself to load everything else.
    if name == tool_search::TOOL_SEARCH_TOOL_NAME {
        return false;
    }
    // Measured rows: `TaskOutput`, `ExitPlanMode`, `NotebookEdit`, `WebFetch`,
    // `TodoWrite`, `WebSearch`, `TaskStop`, `AskUserQuestion`, `EnterPlanMode`,
    // `EnterWorktree`, `ExitWorktree` (see `serve_tool_metadata`).
    if crate::mcp::serve_tool_metadata(name).is_some_and(|metadata| metadata.should_defer) {
        return true;
    }
    matches!(
        name,
        // `ConfigTool.ts:86`
        config_tool::CONFIG_TOOL_NAME
            // `LSPTool.ts:136`
            | lsp_tool::LSP_TOOL_NAME
            // `ListMcpResourcesTool.ts:50`, `ReadMcpResourceTool.ts:59`
            | crate::mcp::LIST_MCP_RESOURCES_TOOL_NAME
            | crate::mcp::READ_MCP_RESOURCE_TOOL_NAME
            // `RemoteTriggerTool.ts:50`
            | remote_trigger::REMOTE_TRIGGER_TOOL_NAME
            // `Cron*Tool.ts:39/41/60`
            | cron::CRON_CREATE_TOOL_NAME
            | cron::CRON_DELETE_TOOL_NAME
            | cron::CRON_LIST_TOOL_NAME
            // `SendMessageTool.ts:533`, `TeamCreateTool.ts:78`, `TeamDeleteTool.ts:36`
            | team::SEND_MESSAGE_TOOL_NAME
            | team::TEAM_CREATE_TOOL_NAME
            | team::TEAM_DELETE_TOOL_NAME
            // `Task*Tool.ts:67/57/52/107` — the quartet
            | task_store::TASK_CREATE_TOOL_NAME
            | task_store::TASK_GET_TOOL_NAME
            | task_store::TASK_LIST_TOOL_NAME
            | task_store::TASK_UPDATE_TOOL_NAME
    )
}

/// The effective `isDeferredTool` verdict shared by request filtering and the
/// executor's search pool. The caller tracks MCP/LSP/Cron runtime state; the
/// built-in declarations supply the other half.
pub fn is_deferred_tool(name: &str, caller_deferred: bool) -> bool {
    caller_deferred || is_deferred_tool_name(name)
}

/// Build the [`tool_search::SearchableTool`] projection of one advertised
/// definition.
///
/// `deferred` is the caller's `isDeferredTool` verdict for the names it tracks
/// (MCP, LSP, Cron). It is OR-ed with [`is_deferred_tool_name`] because the
/// built-in `shouldDefer` flags live on the declarations, and a caller that
/// only accumulates runtime-discovered names must not erase them — that is
/// what left the `-p` search pool with no deferred built-ins (F-09). The
/// legacy `searchHint` rides along whenever the definition carries one
/// ([`ToolDefinition::search_hint`]), so every host that builds a search pool —
/// the interactive turn loop, a subagent run, and
/// [`LocalTools::execute_tool_search`] — scores hint-only queries at legacy's
/// +4 instead of silently dropping the phrase.
pub fn searchable_tool(definition: &ToolDefinition, deferred: bool) -> tool_search::SearchableTool {
    let mut searchable =
        tool_search::SearchableTool::new(&definition.name, &definition.description)
            .with_deferred(is_deferred_tool(&definition.name, deferred));
    if let Some(hint) = &definition.search_hint {
        searchable = searchable.with_search_hint(hint.clone());
    }
    searchable
}

/// `getToolSearchMode()` (`src/utils/toolSearch.ts:178-206`) as the legacy
/// string tag, kept as a thin delegation to [`tool_search::tool_search_mode`]
/// so there is exactly one cascade implementation. The cascade covers
/// `CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS` (kill switch → `standard`), the
/// `auto:N` edge cases (`0`→`tst`, `100`→`standard`, `1..99`→`tst-auto`), the
/// `auto`/`auto:N` mode, and the `isEnvTruthy` / `isEnvDefinedFalsy` fallbacks
/// with `tst` as the unset default.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn tool_search_mode_for(
    disable_betas_env: Option<&str>,
    enable_tool_search_env: Option<&str>,
) -> &'static str {
    match tool_search::tool_search_mode(disable_betas_env, enable_tool_search_env) {
        tool_search::ToolSearchMode::Tst => "tst",
        tool_search::ToolSearchMode::TstAuto => "tst-auto",
        tool_search::ToolSearchMode::Standard => "standard",
    }
}

/// `isToolSearchEnabledOptimistic()` (`src/utils/toolSearch.ts:270-323`), a thin
/// delegation to [`tool_search::tool_search_enabled_optimistic`] so the mode
/// half and the proxy half stay in one place. The proxy-host guard disables the
/// tool only when `ENABLE_TOOL_SEARCH` is unset/empty *and* the provider is
/// `firstParty` with a non-first-party `ANTHROPIC_BASE_URL`; any non-empty
/// `ENABLE_TOOL_SEARCH` value bypasses it.
pub(crate) fn tool_search_enabled_optimistic_for(
    disable_betas_env: Option<&str>,
    enable_tool_search_env: Option<&str>,
    api_provider: &str,
    anthropic_base_url: Option<&str>,
    user_type_env: Option<&str>,
) -> bool {
    tool_search::tool_search_enabled_optimistic(
        disable_betas_env,
        enable_tool_search_env,
        api_provider,
        anthropic_base_url,
        user_type_env,
    )
}

/// [`tool_search_enabled_optimistic_for`] bound to the live process
/// environment: every input the legacy predicate reads, from `process.env`
/// plus legacy's own provider resolution (`getAPIProvider()`,
/// `src/utils/model/providers.ts:6-14`). This is the one place the session
/// layer asks the question, so the advertised set and the push site cannot
/// drift apart — `main.rs` used to compute the same verdict by calling
/// `tool_search::tool_search_advertised_from_env()` beside the table, which
/// produced a duplicate when both were on.
pub fn tool_search_enabled_for_session() -> bool {
    tool_search_enabled_optimistic_for(
        std::env::var(tool_search::DISABLE_EXPERIMENTAL_BETAS_ENV)
            .ok()
            .as_deref(),
        std::env::var(tool_search::ENABLE_TOOL_SEARCH_ENV)
            .ok()
            .as_deref(),
        &tool_search::api_provider_from_env(),
        std::env::var("ANTHROPIC_BASE_URL").ok().as_deref(),
        std::env::var("USER_TYPE").ok().as_deref(),
    )
}

/// The four tools behind legacy's `isTodoV2Enabled()` spread
/// (`src/tools.ts:218-220`: `...(isTodoV2Enabled() ? [TaskCreateTool,
/// TaskGetTool, TaskUpdateTool, TaskListTool] : [])`).
///
/// They are also behind each tool's own `isEnabled()` — `TaskCreateTool.ts:68-70`,
/// `TaskGetTool.ts:58-60`, `TaskUpdateTool.ts:108-110`, `TaskListTool.ts:53-55`,
/// all `return isTodoV2Enabled()` — so a gated-off quartet is missing from the
/// candidate pool *and* from the advertised pool.
const TODO_V2_TOOL_NAMES: [&str; 4] = [
    task_store::TASK_CREATE_TOOL_NAME,
    task_store::TASK_GET_TOOL_NAME,
    task_store::TASK_UPDATE_TOOL_NAME,
    task_store::TASK_LIST_TOOL_NAME,
];

/// The two tools behind legacy's `isAgentSwarmsEnabled()` spread
/// (`src/tools.ts:228-230`: `...(isAgentSwarmsEnabled() ?
/// [getTeamCreateTool(), getTeamDeleteTool()] : [])`).
///
/// Both carry a matching `isEnabled()` gate as well
/// (`TeamCreateTool.ts:88-90`, `TeamDeleteTool.ts:46-48`).
const SWARM_TEAM_TOOL_NAMES: [&str; 2] = [team::TEAM_CREATE_TOOL_NAME, team::TEAM_DELETE_TOOL_NAME];

/// Everything the agent-swarms axis removes from the pool *advertised to the
/// model*: the [`SWARM_TEAM_TOOL_NAMES`] pair **plus `SendMessage`**.
///
/// `SendMessage` is listed unconditionally in `getAllBaseTools()`
/// (`src/tools.ts:226`), which is why it survives into the candidate pool — but
/// `SendMessageTool.isEnabled()` returns `isAgentSwarmsEnabled()`
/// (`src/tools/SendMessageTool/SendMessageTool.ts:535-537`), and
/// `getTools()` applies `isEnabled()` to that pool (`src/tools.ts:325-326`).
/// Measured: with `CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS` unset, `SendMessage` is
/// in `getAllBaseTools()` and *not* in `assembleToolPool()` — see
/// `.tmp-toolpool-probe/pool4.ts`, which reports `hasSendMessage: false` in both
/// swarms-off cells. So a swarms-off session advertises neither the pair nor
/// `SendMessage`.
const SWARM_ADVERTISED_TOOL_NAMES: [&str; 3] = [
    team::SEND_MESSAGE_TOOL_NAME,
    team::TEAM_CREATE_TOOL_NAME,
    team::TEAM_DELETE_TOOL_NAME,
];

/// The todo-list tool, i.e. the other half of the `isTodoV2Enabled()` split.
///
/// `TodoWriteTool.isEnabled()` returns `!isTodoV2Enabled()`
/// (`src/tools/TodoWriteTool/TodoWriteTool.ts:52-54`), so `TodoWrite` and the
/// [`TODO_V2_TOOL_NAMES`] quartet are **mutually exclusive**: legacy has a
/// TodoWrite world and a Task world and never both. Measured in the same probe:
/// the only cell in a headless run that carries `TodoWrite`
/// (`hasTodoWrite: true`) is the one that carries no quartet, and every cell
/// with the quartet has `hasTodoWrite: false`.
const TODO_V1_TOOL_NAMES: [&str; 1] = [todo::TODO_WRITE_TOOL_NAME];

/// The tool behind legacy's `USER_TYPE === 'ant'` spread
/// (`src/tools.ts:214`: `...(process.env.USER_TYPE === 'ant' ? [ConfigTool] : [])`).
///
/// `ConfigTool` carries **no `isEnabled()` of its own** (grep over
/// `src/tools/ConfigTool/ConfigTool.ts` finds none, so `buildTool`'s default
/// applies), which is why it is filtered identically in the candidate pool and
/// the advertised pool — the membership decision is made once, inline in
/// `getAllBaseTools()`.
const ANT_ONLY_TOOL_NAMES: [&str; 1] = [config_tool::CONFIG_TOOL_NAME];

/// The tool behind legacy's `getPowerShellTool()` spread
/// (`src/tools.ts:242`: `...(getPowerShellTool() ? [getPowerShellTool()] : [])`,
/// and `getPowerShellTool()` returns `null` unless `isPowerShellToolEnabled()`).
///
/// `PowerShellTool.isEnabled()` returns a literal `true`
/// (`src/tools/PowerShellTool/PowerShellTool.tsx:349-351`), so — same as
/// [`ANT_ONLY_TOOL_NAMES`] — the gate exists only in the list-building spread and
/// applies to the candidate pool as well as the advertised one.
const POWERSHELL_TOOL_NAMES: [&str; 1] = ["PowerShell"];

/// Legacy `PowerShellTool.prompt()` (`src/tools/PowerShellTool/prompt.ts:73-144`),
/// spliced byte-for-byte from the running module.
///
/// The edition-dependent block is the one legacy renders on THIS host: no
/// `pwsh` 7 on `PATH`, so `getPowerShellEdition()` resolves to Windows
/// PowerShell 5.1 and the `&&`/`||` / ternary / `2>&1` bullets are the 5.1 set.
/// The timeout and output figures are the external defaults
/// (`getMaxTimeoutMs()` 600000, `getDefaultTimeoutMs()` 120000,
/// `getMaxOutputLength()` 30000), and `getBackgroundUsageNote()` and
/// `getSleepGuidance()` are both empty in this build (background tasks enabled,
/// `feature('MONITOR_TOOL')` off) — so the lines they would contribute are
/// absent, matching the capture.
pub const POWERSHELL_TOOL_DESCRIPTION: &str = r#"Executes a given PowerShell command with optional timeout. Working directory persists between commands; shell state (variables, functions) does not.

IMPORTANT: This tool is for terminal operations via PowerShell: git, npm, docker, and PS cmdlets. DO NOT use it for file operations (reading, writing, editing, searching, finding files) - use the specialized tools for this instead.

PowerShell edition: Windows PowerShell 5.1 (powershell.exe)
   - Pipeline chain operators `&&` and `||` are NOT available — they cause a parser error. To run B only if A succeeds: `A; if ($?) { B }`. To chain unconditionally: `A; B`.
   - Ternary (`?:`), null-coalescing (`??`), and null-conditional (`?.`) operators are NOT available. Use `if/else` and explicit `$null -eq` checks instead.
   - Avoid `2>&1` on native executables. In 5.1, redirecting a native command's stderr inside PowerShell wraps each line in an ErrorRecord (NativeCommandError) and sets `$?` to `$false` even when the exe returned exit code 0. stderr is already captured for you — don't redirect it.
   - Default file encoding is UTF-16 LE (with BOM). When writing files other tools will read, pass `-Encoding utf8` to `Out-File`/`Set-Content`.
   - `ConvertFrom-Json` returns a PSCustomObject, not a hashtable. `-AsHashtable` is not available.

Before executing the command, please follow these steps:

1. Directory Verification:
   - If the command will create new directories or files, first use `Get-ChildItem` (or `ls`) to verify the parent directory exists and is the correct location

2. Command Execution:
   - Always quote file paths that contain spaces with double quotes
   - Capture the output of the command.

PowerShell Syntax Notes:
   - Variables use $ prefix: $myVar = "value"
   - Escape character is backtick (`), not backslash
   - Use Verb-Noun cmdlet naming: Get-ChildItem, Set-Location, New-Item, Remove-Item
   - Common aliases: ls (Get-ChildItem), cd (Set-Location), cat (Get-Content), rm (Remove-Item)
   - Pipe operator | works similarly to bash but passes objects, not text
   - Use Select-Object, Where-Object, ForEach-Object for filtering and transformation
   - String interpolation: "Hello $name" or "Hello $($obj.Property)"
   - Registry access uses PSDrive prefixes: `HKLM:\SOFTWARE\...`, `HKCU:\...` — NOT raw `HKEY_LOCAL_MACHINE\...`
   - Environment variables: read with `$env:NAME`, set with `$env:NAME = "value"` (NOT `Set-Variable` or bash `export`)
   - Call native exe with spaces in path via call operator: `& "C:\Program Files\App\app.exe" arg1 arg2`

Interactive and blocking commands (will hang — this tool runs with -NonInteractive):
   - NEVER use `Read-Host`, `Get-Credential`, `Out-GridView`, `$Host.UI.PromptForChoice`, or `pause`
   - Destructive cmdlets (`Remove-Item`, `Stop-Process`, `Clear-Content`, etc.) may prompt for confirmation. Add `-Confirm:$false` when you intend the action to proceed. Use `-Force` for read-only/hidden items.
   - Never use `git rebase -i`, `git add -i`, or other commands that open an interactive editor

Passing multiline strings (commit messages, file content) to native executables:
   - Use a single-quoted here-string so PowerShell does not expand `$` or backticks inside. The closing `'@` MUST be at column 0 (no leading whitespace) on its own line — indenting it is a parse error:
<example>
git commit -m @'
Commit message here.
Second line with $literal dollar signs.
'@
</example>
   - Use `@'...'@` (single-quoted, literal) not `@"..."@` (double-quoted, interpolated) unless you need variable expansion
   - For arguments containing `-`, `@`, or other characters PowerShell parses as operators, use the stop-parsing token: `git log --% --format=%H`

Usage notes:
  - The command argument is required.
  - You can specify an optional timeout in milliseconds (up to 600000ms / 10 minutes). If not specified, commands will timeout after 120000ms (2 minutes).
  - It is very helpful if you write a clear, concise description of what this command does.
  - If the output exceeds 30000 characters, output will be truncated before being returned to you.
  - You can use the `run_in_background` parameter to run the command in the background. Only use this if you don't need the result immediately and are OK being notified when the command completes later. You do not need to check the output right away - you'll be notified when it finishes.
  - Avoid using PowerShell to run commands that have dedicated tools, unless explicitly instructed:
    - File search: Use Glob (NOT Get-ChildItem -Recurse)
    - Content search: Use Grep (NOT Select-String)
    - Read files: Use Read (NOT Get-Content)
    - Edit files: Use Edit
    - Write files: Use Write (NOT Set-Content/Out-File)
    - Communication: Output text directly (NOT Write-Output/Write-Host)
  - When issuing multiple commands:
    - If the commands are independent and can run in parallel, make multiple PowerShell tool calls in a single message.
    - If the commands depend on each other and must run sequentially, chain them in a single PowerShell call (see edition-specific chaining syntax above).
    - Use `;` only when you need to run commands sequentially but don't care if earlier commands fail.
    - DO NOT use newlines to separate commands (newlines are ok in quoted strings and here-strings)
  - Do NOT prefix commands with `cd` or `Set-Location` -- the working directory is already set to the correct project directory automatically.
  - Avoid unnecessary `Start-Sleep` commands:
    - Do not sleep between commands that can run immediately — just run them.
    - If your command is long running and you would like to be notified when it finishes — simply run your command using `run_in_background`. There is no need to sleep in this case.
    - Do not retry failing commands in a sleep loop — diagnose the root cause or consider an alternative approach.
    - If waiting for a background task you started with `run_in_background`, you will be notified when it completes — do not poll.
    - If you must poll an external process, use a check command rather than sleeping first.
    - If you must sleep, keep the duration short (1-5 seconds) to avoid blocking the user.
  - For git commands:
    - Prefer to create a new commit rather than amending an existing commit.
    - Before running destructive operations (e.g., git reset --hard, git push --force, git checkout --), consider whether there is a safer alternative that achieves the same goal. Only use destructive operations when they are truly the best approach.
    - Never skip hooks (--no-verify) or bypass signing (--no-gpg-sign, -c commit.gpgsign=false) unless the user has explicitly asked for it. If a hook fails, investigate and fix the underlying issue."#;

/// The environment variable carrying the ant user-type marker, i.e.
/// `process.env.USER_TYPE` in `src/tools.ts:214`.
pub const USER_TYPE_ENV: &str = "USER_TYPE";

/// The exact value `USER_TYPE` must hold. The legacy comparison is `=== 'ant'`,
/// so it is **case-sensitive**: measured with
/// `USER_TYPE=ANT bun .tmp-r50l1-ps.ts` → `enabled:false`.
pub const ANT_USER_TYPE: &str = "ant";

/// The environment variable carrying the PowerShell opt-in, i.e.
/// `process.env.CLAUDE_CODE_USE_POWERSHELL_TOOL`
/// (`src/utils/shell/shellToolUtils.ts:19-21`).
pub const USE_POWERSHELL_TOOL_ENV: &str = "CLAUDE_CODE_USE_POWERSHELL_TOOL";

/// `process.env.USER_TYPE === 'ant' ? [ConfigTool] : []`
/// (`src/tools.ts:214`), with the env value pinned so it is testable without
/// mutating process state.
pub fn config_tool_enabled_for(user_type_env: Option<&str>) -> bool {
    user_type_env == Some(ANT_USER_TYPE)
}

/// `isPowerShellToolEnabled()` (`src/utils/shell/shellToolUtils.ts:17-22`),
/// input-for-input:
///
/// ```ts
/// if (getPlatform() !== 'windows') return false
/// return process.env.USER_TYPE === 'ant'
///   ? !isEnvDefinedFalsy(process.env.CLAUDE_CODE_USE_POWERSHELL_TOOL)
///   : isEnvTruthy(process.env.CLAUDE_CODE_USE_POWERSHELL_TOOL)
/// ```
///
/// The two branches are genuinely different, not two spellings of one test: an
/// ant build **defaults on** (only a defined-falsy value switches it off) while
/// an external build **defaults off** (only a truthy value switches it on). The
/// asymmetry shows up at a value that is defined but in neither allowlist —
/// measured with `bun .tmp-r50l1-ps.ts`:
///
/// | `USER_TYPE` | `CLAUDE_CODE_USE_POWERSHELL_TOOL` | `enabled` |
/// |---|---|---|
/// | unset | unset | `false` |
/// | unset | `1` | `true` |
/// | unset | `nope` | `false` (not truthy) |
/// | `ant` | unset | `true` (default on) |
/// | `ant` | `nope` | `true` (**not** defined-falsy) |
/// | `ant` | `0` / `off` | `false` |
///
/// `platform_windows` is `getPlatform() === 'windows'`, which is exactly
/// `process.platform === 'win32'` (`src/utils/platform.ts:17-19`) and therefore
/// Rust's `cfg!(windows)`.
pub fn powershell_tool_enabled_for(
    platform_windows: bool,
    user_type_env: Option<&str>,
    powershell_tool_env: Option<&str>,
) -> bool {
    if !platform_windows {
        return false;
    }
    if config_tool_enabled_for(user_type_env) {
        !is_env_defined_falsy_string(powershell_tool_env)
    } else {
        is_env_truthy_string(powershell_tool_env)
    }
}

/// The same decision against the live process environment.
pub fn powershell_tool_enabled_from_process() -> bool {
    powershell_tool_enabled_for(
        cfg!(windows),
        std::env::var(USER_TYPE_ENV).ok().as_deref(),
        std::env::var(USE_POWERSHELL_TOOL_ENV).ok().as_deref(),
    )
}

/// The environment variable carrying the forced task-tool opt-in, i.e.
/// `process.env.CLAUDE_CODE_ENABLE_TASKS` in `src/utils/tasks.ts:135`.
pub const ENABLE_TASKS_ENV: &str = "CLAUDE_CODE_ENABLE_TASKS";

/// `isTodoV2Enabled()` (`src/utils/tasks.ts:133-139`), with both inputs named so
/// it is testable without mutating process state:
///
/// ```ts
/// if (isEnvTruthy(process.env.CLAUDE_CODE_ENABLE_TASKS)) return true
/// return !getIsNonInteractiveSession()
/// ```
///
/// So the quartet is advertised whenever the env var is truthy, and otherwise
/// exactly when the session is *interactive* — a `-p`/headless run drops all
/// four, which is what the captured oracle shows
/// (`.tmp-vim-probe/tools-oracle-default.json` lists no `Task*` CRUD tool).
///
/// This one boolean drives **two complementary filters**, not one: the quartet
/// is in only when it is true ([`TODO_V2_TOOL_NAMES`]) and `TodoWrite` is in only
/// when it is false ([`TODO_V1_TOOL_NAMES`]). See
/// [`definitions_advertised_for`].
pub fn todo_v2_enabled_for(interactive: bool, enable_tasks_env: Option<String>) -> bool {
    is_env_truthy_string(enable_tasks_env.as_deref()) || interactive
}

/// [`todo_v2_enabled_for`]'s decision for the current process environment.
pub fn todo_v2_enabled_for_session(interactive: bool) -> bool {
    todo_v2_enabled_for(interactive, std::env::var(ENABLE_TASKS_ENV).ok())
}

/// The advertised built-in set for *this* session, applying the gates legacy
/// applies while building the list.
///
/// [`definitions`] and [`definitions_with_swarms`] keep returning the full flat
/// 28-tool table — several callers and tests are built against that contract, so
/// narrowing happens here instead of in them. This is the function a CLI layer
/// should call when it knows whether the session opted in to swarms and whether
/// it is interactive; with both axes at their opt-in values *and* the todo-v2
/// flag on, the result is identical to [`definitions_with_swarms`].
///
/// Three independent axes, and they must not be conflated:
///
/// * **mode axis** — `interactive` (the negation of legacy's
///   `getIsNonInteractiveSession()`) plus `CLAUDE_CODE_ENABLE_TASKS`, together
///   `isTodoV2Enabled()`. When true: the [`TODO_V2_TOOL_NAMES`] quartet is in and
///   `TodoWrite` is out. When false: exactly the reverse.
///   `src/tools.ts:218-220` + each tool's `isEnabled()`.
/// * **swarms axis** — `swarms_enabled` (`src/utils/agentSwarmsEnabled.ts:24-43`,
///   env/ant/argv only, *mode independent*). When false, the
///   [`SWARM_ADVERTISED_TOOL_NAMES`] trio (`TeamCreate`, `TeamDelete` **and
///   `SendMessage`**) is out.
/// * **tool-search axis** — `isToolSearchEnabledOptimistic()`
///   (`src/tools.ts:249`, `src/utils/toolSearch.ts:270-323`), the live verdict
///   of [`tool_search_enabled_for_session`]. When true, `ToolSearch` is in.
///
/// Every gate is a pure name removal (or, for ToolSearch, a single append at
/// legacy's position), so the surviving entries keep the declaration order
/// [`definitions_with_swarms`] documents at its tail.
pub fn definitions_for_session(swarms_enabled: bool, interactive: bool) -> Vec<ToolDefinition> {
    definitions_advertised_for(
        swarms_enabled,
        interactive,
        std::env::var(ENABLE_TASKS_ENV).ok(),
    )
}

/// [`definitions_for_session`] with the todo-v2 env input pinned, so the
/// advertised set is a function of arguments alone. The tool-search verdict
/// still comes from the live process — the fully-pinned form is
/// [`definitions_advertised_for_gated`].
pub fn definitions_advertised_for(
    swarms_enabled: bool,
    interactive: bool,
    enable_tasks_env: Option<String>,
) -> Vec<ToolDefinition> {
    definitions_advertised_for_with_tool_search(
        swarms_enabled,
        interactive,
        enable_tasks_env,
        tool_search_enabled_for_session(),
    )
}

/// [`definitions_advertised_for`] with the tool-search verdict stated
/// explicitly, so the whole set is a function of arguments alone. The
/// `Config`/`PowerShell` pair still comes from the live process; use
/// [`definitions_advertised_for_gated`] for those too.
pub fn definitions_advertised_for_with_tool_search(
    swarms_enabled: bool,
    interactive: bool,
    enable_tasks_env: Option<String>,
    tool_search_enabled: bool,
) -> Vec<ToolDefinition> {
    let (config_enabled, powershell_enabled) = optional_tool_gates_from_process();
    definitions_advertised_for_gated_with_tool_search(
        swarms_enabled,
        interactive,
        enable_tasks_env,
        config_enabled,
        powershell_enabled,
        tool_search_enabled,
    )
}

/// Every gate stated as an argument — the only place in this family where all
/// five axes are simultaneously controllable, which is what makes the
/// `Config`/`PowerShell` wiring testable without touching `USER_TYPE`.
#[allow(dead_code)] // test-only wrapper: the live path calls the _with_tool_search form
pub fn definitions_advertised_for_gated(
    swarms_enabled: bool,
    interactive: bool,
    enable_tasks_env: Option<String>,
    config_enabled: bool,
    powershell_enabled: bool,
) -> Vec<ToolDefinition> {
    definitions_advertised_for_gated_with_tool_search(
        swarms_enabled,
        interactive,
        enable_tasks_env,
        config_enabled,
        powershell_enabled,
        tool_search_enabled_for_session(),
    )
}

/// [`definitions_advertised_for_gated`] with the tool-search verdict stated
/// explicitly: the single implementation of the advertised set. Every wrapper
/// above delegates here, so the gate cannot drift between entry points.
pub fn definitions_advertised_for_gated_with_tool_search(
    swarms_enabled: bool,
    interactive: bool,
    enable_tasks_env: Option<String>,
    config_enabled: bool,
    powershell_enabled: bool,
    tool_search_enabled: bool,
) -> Vec<ToolDefinition> {
    let mut definitions = gate_optional_tools(
        definitions_with_swarms_and_tool_search(swarms_enabled, tool_search_enabled),
        config_enabled,
        powershell_enabled,
    );
    if !swarms_enabled {
        definitions
            .retain(|definition| !SWARM_ADVERTISED_TOOL_NAMES.contains(&definition.name.as_str()));
    }
    if todo_v2_enabled_for(interactive, enable_tasks_env) {
        // Task world: the quartet is in, `TodoWrite` is filtered out by its own
        // `isEnabled()` — `TodoWriteTool.ts:52-54`.
        definitions.retain(|definition| !TODO_V1_TOOL_NAMES.contains(&definition.name.as_str()));
    } else {
        // TodoWrite world: `getAllBaseTools()` never adds the quartet
        // (`src/tools.ts:218-220`) and each of them fails `isEnabled()` too.
        definitions.retain(|definition| !TODO_V2_TOOL_NAMES.contains(&definition.name.as_str()));
    }
    // Legacy's `tools/list` row carries `zodToJsonSchema(tool.inputSchema)`
    // (`src/entrypoints/mcp.ts:90`), whose root is
    // `$schema: "https://json-schema.org/draft/2020-12/schema"` — the key the
    // bare bodies above do not have. Stamping it here, in the single
    // implementation every advertised wrapper funnels through, is what makes the
    // served row match instead of 20 literal edits drifting apart
    // ([`with_legacy_root_schema`]). The base table
    // [`definitions_with_swarms_and_tool_search`] stays bare on purpose: the
    // `wire_parity` digest pins in this file were captured without it.
    // Evidence and the 20-row position of the key:
    // `.loop/inschema-probe/tools-list.json`.
    for definition in definitions.iter_mut() {
        let name = definition.name.clone();
        let body = std::mem::replace(&mut definition.input_schema, Value::Null);
        definition.input_schema = with_legacy_wire_schema(&name, body);
    }
    definitions
}

/// The **candidate** set for a session — the projection of
/// `getAllBaseTools()` (`src/tools.ts:193-251`) onto the migrated table, before
/// `getTools()` applies each tool's `isEnabled()`.
///
/// Kept separate from [`definitions_advertised_for`] because the two differ, and
/// the difference is load-bearing for `--tools`: `SendMessage` is listed
/// unconditionally at `src/tools.ts:226` so it *is* a candidate even when swarms
/// is off, and `TodoWrite` is listed unconditionally at `src/tools.ts:208` so it
/// is a candidate in both worlds. Legacy validates `--tools` against neither pool
/// (it never validates `--tools` at all — see
/// `.loop/handoff/lane18-tool-pool-model.md`), but a caller that wants the
/// "which names could this session have at all" answer should use this rather
/// than the advertised set.
// Measured, not assumed (r72-deadcode), under both `cargo check --bin codeness`
// and `cargo check --tests`: 0 callers anywhere. The reason this used to carry
// — "consumed by the CLI layer per handoff" — was false; no such call site
// exists. It is the process-environment wrapper around
// `definitions_candidate_for_gated`, which is itself test-only, so the pair is a
// recorded candidate-pool projection rather than live wiring. Kept as parity
// documentation; see NOTES.md.
#[allow(dead_code)]
pub fn definitions_candidate_for(
    swarms_enabled: bool,
    interactive: bool,
    enable_tasks_env: Option<String>,
) -> Vec<ToolDefinition> {
    definitions_candidate_for_with_tool_search(
        swarms_enabled,
        interactive,
        enable_tasks_env,
        tool_search_enabled_for_session(),
    )
}

/// [`definitions_candidate_for`] with the tool-search verdict stated
/// explicitly. `ToolSearch` is a list-building spread (`src/tools.ts:249`),
/// not an `isEnabled()` filter, so it is present in the candidate pool
/// exactly when the optimistic gate is on.
pub fn definitions_candidate_for_with_tool_search(
    swarms_enabled: bool,
    interactive: bool,
    enable_tasks_env: Option<String>,
    tool_search_enabled: bool,
) -> Vec<ToolDefinition> {
    let (config_enabled, powershell_enabled) = optional_tool_gates_from_process();
    definitions_candidate_for_gated_with_tool_search(
        swarms_enabled,
        interactive,
        enable_tasks_env,
        config_enabled,
        powershell_enabled,
        tool_search_enabled,
    )
}

/// [`definitions_candidate_for`] with both `Config`/`PowerShell` gate inputs
/// pinned.
#[allow(dead_code)] // test-only wrapper: the live path calls the _with_tool_search form
pub fn definitions_candidate_for_gated(
    swarms_enabled: bool,
    interactive: bool,
    enable_tasks_env: Option<String>,
    config_enabled: bool,
    powershell_enabled: bool,
) -> Vec<ToolDefinition> {
    definitions_candidate_for_gated_with_tool_search(
        swarms_enabled,
        interactive,
        enable_tasks_env,
        config_enabled,
        powershell_enabled,
        tool_search_enabled_for_session(),
    )
}

/// [`definitions_candidate_for_gated`] with the tool-search verdict stated
/// explicitly: the single implementation of the candidate set.
pub fn definitions_candidate_for_gated_with_tool_search(
    swarms_enabled: bool,
    interactive: bool,
    enable_tasks_env: Option<String>,
    config_enabled: bool,
    powershell_enabled: bool,
    tool_search_enabled: bool,
) -> Vec<ToolDefinition> {
    let mut definitions = gate_optional_tools(
        definitions_with_swarms_and_tool_search(swarms_enabled, tool_search_enabled),
        config_enabled,
        powershell_enabled,
    );
    if !swarms_enabled {
        definitions.retain(|definition| !SWARM_TEAM_TOOL_NAMES.contains(&definition.name.as_str()));
    }
    if !todo_v2_enabled_for(interactive, enable_tasks_env) {
        definitions.retain(|definition| !TODO_V2_TOOL_NAMES.contains(&definition.name.as_str()));
    }
    definitions
}

/// `PR_ACTIVITY_TOOL_SUFFIXES` (`src/utils/toolPool.ts:11-14`): the MCP
/// actions the coordinator calls directly instead of delegating to a worker.
/// Matched by suffix because the MCP server-name prefix varies.
const PR_ACTIVITY_TOOL_SUFFIXES: [&str; 2] = ["subscribe_pr_activity", "unsubscribe_pr_activity"];

/// `isPrActivitySubscriptionTool` (`src/utils/toolPool.ts:16-18`): suffix
/// match, case-sensitive, so `mcp__<any>__subscribe_pr_activity` qualifies.
pub fn is_pr_activity_subscription_tool(name: &str) -> bool {
    PR_ACTIVITY_TOOL_SUFFIXES
        .iter()
        .any(|suffix| name.ends_with(suffix))
}

/// `COORDINATOR_MODE_ALLOWED_TOOLS` (`src/constants/tools.ts:107-112`): only
/// output and agent-management tools survive the coordinator filter.
const COORDINATOR_MODE_ALLOWED_TOOLS: [&str; 4] = [
    AGENT_TOOL_NAME,
    TASK_STOP_TOOL_NAME,
    SEND_MESSAGE_TOOL_NAME,
    synthetic_output::SYNTHETIC_OUTPUT_TOOL_NAME,
];

/// `applyCoordinatorToolFilter` (`src/utils/toolPool.ts:35-41`). Subscription
/// management is orchestration, so the PR-activity pair is always allowed.
pub fn apply_coordinator_tool_filter(tools: Vec<ToolDefinition>) -> Vec<ToolDefinition> {
    tools
        .into_iter()
        .filter(|tool| {
            COORDINATOR_MODE_ALLOWED_TOOLS.contains(&tool.name.as_str())
                || is_pr_activity_subscription_tool(&tool.name)
        })
        .collect()
}

/// `mergeAndFilterTools` (`src/utils/toolPool.ts:55-79`).
///
/// `initial` takes deduplication precedence (legacy's
/// `uniqBy([...initialTools, ...assembled], 'name')` keeps the first
/// occurrence). Built-ins stay a contiguous sorted prefix and MCP tools a
/// separately sorted suffix, because the server's system-prompt cache policy
/// places a breakpoint after the last built-in. `coordinator_mode` is the
/// caller's `feature('COORDINATOR_MODE') && isCoordinatorMode()` verdict, so
/// this function never reads the environment and cannot go flaky under test.
///
/// `isMcpTool` also accepts a tool-level `isMcp` flag; [`ToolDefinition`] has
/// no such field because every MCP tool in this registry is name-prefixed, so
/// [`crate::mcp::is_mcp_tool_name`] is the complete test here.
pub fn merge_and_filter_tools(
    initial: Vec<ToolDefinition>,
    assembled: Vec<ToolDefinition>,
    coordinator_mode: bool,
) -> Vec<ToolDefinition> {
    let mut seen: Vec<String> = Vec::new();
    let mut built_in = Vec::new();
    let mut mcp = Vec::new();
    for tool in initial.into_iter().chain(assembled) {
        if seen.contains(&tool.name) {
            continue;
        }
        seen.push(tool.name.clone());
        if crate::mcp::is_mcp_tool_name(&tool.name) {
            mcp.push(tool);
        } else {
            built_in.push(tool);
        }
    }
    // Legacy sorts with `a.name.localeCompare(b.name)`. Tool names are ASCII
    // here, so an ordinal comparison orders them identically.
    built_in.sort_by(|a, b| a.name.cmp(&b.name));
    mcp.sort_by(|a, b| a.name.cmp(&b.name));
    built_in.append(&mut mcp);
    if coordinator_mode {
        apply_coordinator_tool_filter(built_in)
    } else {
        built_in
    }
}

/// Drop the two tools legacy never puts in `getAllBaseTools()` for this process.
///
/// Both are list-building spreads, not `isEnabled()` checks, so unlike the swarms
/// and todo axes this removal is **identical for the candidate pool and the
/// advertised pool**: `Config` is `src/tools.ts:214` and `PowerShell` is
/// `src/tools.ts:242`, each decided before `getTools()` ever runs. The two
/// booleans are taken as arguments rather than read here so the wiring is
/// testable without mutating `USER_TYPE` — a process-global that
/// `commands.rs::snapshot` already locks under a *different* mutex, so an
/// env-pinning test in this module would race with it.
fn gate_optional_tools(
    definitions: Vec<ToolDefinition>,
    config_enabled: bool,
    powershell_enabled: bool,
) -> Vec<ToolDefinition> {
    let mut definitions = definitions;
    if !config_enabled {
        definitions.retain(|definition| !ANT_ONLY_TOOL_NAMES.contains(&definition.name.as_str()));
    }
    if !powershell_enabled {
        definitions.retain(|definition| !POWERSHELL_TOOL_NAMES.contains(&definition.name.as_str()));
    }
    definitions
}

/// The two gate inputs for the live process, in one place so
/// [`definitions_advertised_for`] and [`definitions_candidate_for`] cannot drift.
fn optional_tool_gates_from_process() -> (bool, bool) {
    let user_type = std::env::var(USER_TYPE_ENV).ok();
    let powershell_tool = std::env::var(USE_POWERSHELL_TOOL_ENV).ok();
    (
        config_tool_enabled_for(user_type.as_deref()),
        powershell_tool_enabled_for(
            cfg!(windows),
            user_type.as_deref(),
            powershell_tool.as_deref(),
        ),
    )
}

/// `isEnvTruthy` (`src/utils/envUtils.ts`) over a `String`-ish value: the
/// allowlist is `1|true|yes|on` after lowercase + trim. Duplicated rather than
/// widened from `agent_tool::env_truthy` so this module owns no cross-file
/// visibility change.
fn is_env_truthy_string(raw: Option<&str>) -> bool {
    raw.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// `isEnvDefinedFalsy` (`src/utils/envUtils.ts:41-49`): the denylist is
/// `0|false|no|off` after lowercase + trim, and — the half that matters for
/// [`powershell_tool_enabled_for`] — an **undefined** value is *not* falsy, while
/// a defined-but-unrecognised one (`"nope"`) is neither truthy nor falsy.
fn is_env_defined_falsy_string(raw: Option<&str>) -> bool {
    raw.is_some_and(|value| {
        !value.is_empty()
            && matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            )
    })
}

/// Stable, provider-neutral definitions for the locally executable tools.
pub fn definitions_for_tools() -> Vec<ToolDefinition> {
    definitions()
}

/// JSON definitions retained for callers of the original internal API.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn schemas() -> Vec<Value> {
    definitions().iter().map(ToolDefinition::as_json).collect()
}

/// Resolve a call name to the tool that handles it, following legacy's alias
/// tables.
///
/// Legacy resolves aliases when *matching a call* (`toolMatchesName`, e.g.
/// `AgentTool.tsx:207-214` and the permission checks), never when advertising —
/// so aliases dispatch but are not in [`definitions`], and
/// [`is_builtin_tool`] correctly reports only real names.
///
/// Public so callers that route by name — [`is_read_only_call`], the permission
/// checks, a hook matcher — can agree with the executor instead of treating the
/// alias as some unknown tool.
pub fn canonical_tool_name(name: &str) -> &str {
    match name {
        crate::agents::LEGACY_AGENT_TOOL_NAME => AGENT_TOOL_NAME,
        // TaskOutput renamed twice in the legacy tree; old SDK transcripts
        // still send these aliases and `toolMatchesName` resolves them at
        // call time without advertising duplicate schemas.
        "AgentOutputTool" | "BashOutputTool" => TASK_OUTPUT_TOOL_NAME,
        // KillShell is the deprecated name retained by TaskStopTool.
        "KillShell" => TASK_STOP_TOOL_NAME,
        other => other,
    }
}

/// The required and optional input keys for each tool, or `None` when the tool
/// accepts arbitrary additional properties (`ExitPlanMode`, `SendMessage`).
fn input_fields(name: &str) -> Option<(&'static [&'static str], &'static [&'static str])> {
    if let Some(fields) = task_store::input_fields(name) {
        return Some(fields);
    }
    if let Some(fields) = background_tasks::input_fields(name) {
        return Some(fields);
    }
    if let Some(fields) = team::input_fields(name) {
        return Some(fields);
    }
    Some(match name {
        // Agent is advertised first (`src/tools.ts:195`), so it must be reachable
        // by name, and its keys are the measured ones (see
        // `agent_tool::input_schema` for how they were obtained).
        AGENT_TOOL_NAME => return agent_tool::input_fields(name),
        "Read" => (&["file_path"], &["offset", "limit", "pages"]),
        "Edit" => (&["file_path", "old_string", "new_string"], &["replace_all"]),
        "Write" => (&["file_path", "content"], &[]),
        "Glob" => (&["pattern"], &["path"]),
        "Grep" => (
            &["pattern"],
            &[
                "path",
                "glob",
                "output_mode",
                "-B",
                "-A",
                "-C",
                "context",
                "-n",
                "-i",
                "type",
                "head_limit",
                "offset",
                "multiline",
            ],
        ),
        "Bash" | "PowerShell" => (
            &["command"],
            &[
                "timeout",
                "description",
                "run_in_background",
                "dangerouslyDisableSandbox",
            ],
        ),
        "NotebookEdit" => (
            &["notebook_path", "new_source"],
            &["cell_id", "cell_type", "edit_mode"],
        ),
        "WebFetch" => (&["url", "prompt"], &[]),
        "WebSearch" => (&["query"], &["allowed_domains", "blocked_domains"]),
        "TodoWrite" => (&["todos"], &[]),
        "AskUserQuestion" => (&["questions"], &["answers", "annotations", "metadata"]),
        "EnterPlanMode" => (&[], &[]),
        "Skill" => (&["skill"], &["args"]),
        // `ToolSearchTool.ts:28-32` — `max_results` carries a zod default, so
        // only `query` is runtime-required (see `tool_search::REQUIRED_FIELDS`).
        tool_search::TOOL_SEARCH_TOOL_NAME => {
            (tool_search::REQUIRED_FIELDS, tool_search::OPTIONAL_FIELDS)
        }
        CONFIG_TOOL_NAME => (&["setting"], &["value"]),
        ENTER_WORKTREE_TOOL_NAME => (&[], &["name"]),
        EXIT_WORKTREE_TOOL_NAME => (&["action"], &["discard_changes"]),
        // `cron::input_fields` is the single table for the trio; it already
        // returns the `z.strictObject` key sets (`CronCreateTool.ts:27-42`,
        // `CronDeleteTool.ts:20-24`, `CronListTool.ts:17`). Same delegation
        // shape as `tool_search` above, so no cron name is duplicated here.
        _ if cron::input_fields(name).is_some() => return cron::input_fields(name),
        "ExitPlanMode" => return None,
        // `SendMessage` is `z.object` (not strict), so extra keys are kept.
        SEND_MESSAGE_TOOL_NAME => return None,
        _ => return None,
    })
}

/// Whether a tool name is one of the built-in tools this executor handles.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_builtin_tool(name: &str) -> bool {
    name == lsp_tool::LSP_TOOL_NAME
        // Same reason as `ToolSearch` below: the cron trio is gated at
        // advertisement time (`cron::append_advertised`), never in
        // `definitions()`, but it IS dispatchable, so name routing must agree.
        || cron::input_fields(name).is_some()
        // `ToolSearch` is not part of the 28-entry `definitions()` table — its
        // advertisement is the session's runtime verdict
        // (`tool_search_enabled_for_session`, `src/tools.ts:249`) threaded
        // through [`definitions_advertised_for_with_tool_search`] — but it must
        // still report as a real, dispatchable built-in here, or name-routing
        // callers treat an advertised tool as unknown while `try_execute` bails
        // "unavailable" for it.
        || name == tool_search::TOOL_SEARCH_TOOL_NAME
        || definitions()
            .iter()
            .any(|definition| definition.name == name)
}

/// `HOOK_TIMING_DISPLAY_THRESHOLD_MS` (`toolExecution.ts:134`): the total
/// hook duration above which the inline timing summary is shown.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const HOOK_TIMING_DISPLAY_THRESHOLD_MS: u64 = 500;

/// `classifyToolError` (`toolExecution.ts:150-171`): a telemetry-safe tag for a
/// tool failure. `None` stands for legacy's non-`Error` `unknown` arm.
///
/// The telemetry-safe branch is [`synthetic_output::SyntheticOutputError`],
/// this port's only error carrying a `telemetryMessage` (`errors.ts:93-101`).
/// Node errno codes are recovered from the [`std::io::Error`] in the chain; the
/// remaining types share legacy's generic `Error` name because a Rust type
/// name is not telemetry-safe.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn classify_tool_error(error: Option<&anyhow::Error>) -> String {
    let Some(error) = error else {
        return "UnknownError".to_owned();
    };
    if let Some(safe) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<synthetic_output::SyntheticOutputError>())
    {
        return safe.telemetry_message.chars().take(200).collect();
    }
    if let Some(code) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<std::io::Error>().and_then(errno_code))
    {
        return format!("Error:{code}");
    }
    "Error".to_owned()
}

/// `getErrnoCode` (`errors.ts:128-133`) for [`std::io::ErrorKind`]: the Node
/// `code` string of the errno families a tool can hit.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn errno_code(error: &std::io::Error) -> Option<&'static str> {
    use std::io::ErrorKind;
    Some(match error.kind() {
        ErrorKind::NotFound => "ENOENT",
        ErrorKind::PermissionDenied => "EACCES",
        ErrorKind::AlreadyExists => "EEXIST",
        ErrorKind::ConnectionRefused => "ECONNREFUSED",
        ErrorKind::ConnectionReset => "ECONNRESET",
        ErrorKind::ConnectionAborted => "ECONNABORTED",
        ErrorKind::NotConnected => "ENOTCONN",
        ErrorKind::AddrInUse => "EADDRINUSE",
        ErrorKind::AddrNotAvailable => "EADDRNOTAVAIL",
        ErrorKind::BrokenPipe => "EPIPE",
        ErrorKind::WouldBlock => "EAGAIN",
        ErrorKind::TimedOut => "ETIMEDOUT",
        ErrorKind::Interrupted => "EINTR",
        _ => return None,
    })
}

/// `isToolSearchToolAvailable` (`toolSearch.ts:330-334`): `ToolSearch` is in
/// the pool API-visible to this session.
pub fn is_tool_search_tool_available<'a>(names: impl IntoIterator<Item = &'a str>) -> bool {
    names
        .into_iter()
        .any(|name| name == tool_search::TOOL_SEARCH_TOOL_NAME)
}

/// `buildSchemaNotSentHint` (`toolExecution.ts:578-597`): a deferred tool whose
/// schema never reached the API explains the typed-parameter rejection and
/// names the exact `ToolSearch` query that loads it.
///
/// `deferred` is the caller's `isDeferredTool` verdict (the same boolean
/// [`searchable_tool`] takes), `tool_search_enabled` is
/// [`tool_search_enabled_for_session`] or an explicit session verdict, and
/// `discovered` is `extractDiscoveredToolNames(messages)` (`toolSearch.ts:545`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn build_schema_not_sent_hint(
    tool_name: &str,
    deferred: bool,
    tool_search_enabled: bool,
    available_tools: &[&str],
    discovered: &std::collections::HashSet<String>,
) -> Option<String> {
    if !tool_search_enabled || !is_tool_search_tool_available(available_tools.iter().copied()) {
        return None;
    }
    if !deferred || discovered.contains(tool_name) {
        return None;
    }
    Some(format!(
        "\n\nThis tool's schema was not sent to the API — it was not in the discovered-tool set derived from message history. Without the schema in your prompt, typed parameters (arrays, numbers, booleans) get emitted as strings and the client-side parser rejects them. Load the tool first: call {} with query \"select:{tool_name}\", then retry this call.",
        tool_search::TOOL_SEARCH_TOOL_NAME
    ))
}

/// Legacy `validateInput` rejects with `<tool_use_error>{message}</tool_use_error>`
/// (`toolExecution.ts:687-728`), while `call()` exceptions are passed through
/// `formatError` without that wrapper (`toolExecution.ts:1589-1726`). The Rust
/// executor has one `Result<String>` path for both, so retain the distinction at
/// the result boundary. Only the measured validation messages below are wrapped;
/// shell failures, successful results and unrelated errors keep their old bytes.
fn legacy_tool_error_content(name: &str, error: &anyhow::Error) -> String {
    let message = error.to_string();
    let validation_error = match name {
        "ExitPlanMode" => message.starts_with("You are not in plan mode."),
        "ExitWorktree" => {
            message.starts_with("No-op: there is no active EnterWorktree session to exit.")
        }
        "TaskOutput" => {
            message == "Task ID is required" || message.starts_with("No task found with ID: ")
        }
        "TaskStop" => {
            message == "Missing required parameter: task_id"
                || message.starts_with("No task found with ID: ")
                || (message.starts_with("Task ")
                    && message.contains(" is not running (status: ")
                    && message.ends_with(')'))
        }
        "WebSearch" => {
            message == "Error: Missing query"
                || message
                    == "Error: Cannot specify both allowed_domains and blocked_domains in the same request"
        }
        _ => false,
    };
    if validation_error {
        format!("<tool_use_error>{message}</tool_use_error>")
    } else {
        // Non-validation errors keep the anyhow cause chain ({:#}): the model
        // debugging a failed tool call needs the root cause, not just the
        // outermost context line. Validation matching above intentionally
        // stays on the plain to_string() form.
        format!("{error:#}")
    }
}

/// The local executor: workspace, session state and the built-in tools.
#[derive(Clone)]
pub struct LocalTools {
    workspace: Workspace,
    todos: TodoStore,
    plan: PlanModeState,
    responder: Option<Arc<dyn QuestionResponder>>,
    preview_format: PreviewFormat,
    plan_interview_phase: bool,
    has_task_tool: bool,
    skills: SkillSources,
    fetcher: WebFetcher,
    search: Arc<dyn SearchBackend>,
    last_skill: Option<SkillInvocation>,
    /// `<home>` for the file-backed session state: the task list (`tasks/`),
    /// teams (`teams/`) and `Config`. `None` resolves it on first use from
    /// `CODENESS_CONFIG_DIR` or `~/.codeness`. Legacy uses
    /// `CLAUDE_CONFIG_DIR`/`~/.doge`; CodeNess never reads that state
    /// implicitly, so an old task list is not picked up by accident.
    config_home: Option<PathBuf>,
    /// Session id, which is the task-list id a standalone session falls back to.
    session_id: Option<String>,
    /// The `<projectDir>/<sessionId>/tool-results` directory over-cap built-in
    /// results are persisted into (legacy `getToolResultsDir()`,
    /// `toolResultStorage.ts:104-106`).
    ///
    /// `None` resolves the legacy path lazily on the first over-cap result
    /// ([`LocalTools::tool_results_directory`]); tests bind a temp directory
    /// with [`LocalTools::set_tool_results_dir`] so no unit test can write under
    /// the user's real legacy home.
    tool_results_dir: Option<PathBuf>,
    /// The wire blocks the last `try_execute` produced, if any.
    ///
    /// Exists only because the second wall r56-imgread named is still standing:
    /// [`LocalTools::try_execute`] returns `Result<String>`, so an arm that has
    /// more to say than text has to hand it over beside the return value. Only
    /// `Read`'s image arm ever sets it (`FileReadTool.ts:656-668`), and only
    /// [`LocalTools::execute_with_cancel`] ever reads it, immediately, so its
    /// lifetime is one call. `execute_with_cancel_text` clears it on entry and
    /// [`LocalTools::merge_from`] clears it again, so neither a fork's leftover
    /// nor a parent's earlier block can attach to the wrong result.
    pending_content_blocks: Option<Vec<Value>>,
    /// The legacy `data` payload the last `try_execute` produced, if any.
    ///
    /// The same side channel, for the same reason: `try_execute` returns
    /// `Result<String>`, while the shell arms compute legacy's `Out` object
    /// beside their text (`shell_tools::execute_with_background_data`). Only
    /// `Bash`/`PowerShell` set it, and
    /// [`LocalTools::execute_with_cancel_text`] drains it into the
    /// [`ToolResult::data`] of the result it builds for that same call.
    /// Cleared on entry and by [`LocalTools::merge_from`], so neither a fork's
    /// leftover nor a parent's earlier payload can attach to the wrong result.
    pending_result_data: Option<Value>,
    /// The `isMeta` user messages this tool batch produced, in call order.
    ///
    /// Legacy's `newMessages` side channel, the same one `SkillTool` uses: the
    /// value is not part of the tool result, it is a SEPARATE user turn the loop
    /// appends after the results (`toolExecution.ts:1566-1570`). Three `Read`
    /// arms produce one, and the element is a whole content array because
    /// legacy's messages are not all plain text:
    ///
    /// * image arm — one `text` block, the `[Image: …]` coordinate note
    ///   (`FileReadTool.ts:879-890`);
    /// * `.pdf` + `pages` — one `image` block per extracted page
    ///   (`:916-945`, `newMessages: [createUserMessage({content: imageBlocks})]`);
    /// * whole-document `.pdf` — one `document` block (`:999-1016`).
    ///
    /// The queue is drained by [`LocalTools::take_meta_notes`] right after each
    /// call, and reset on entry to `execute_with_cancel_text` and by
    /// [`LocalTools::merge_from`], so a fork's message cannot leak into the
    /// parent's next batch.
    pending_meta_notes: Vec<Vec<crate::api::ContentBlock>>,
    /// Background-task registry, built on first use so constructing an
    /// executor creates no directories. Its task map is shared by clones, so a
    /// backgrounded shell survives the batch that started it.
    background: Option<BackgroundTasks>,
    ephemeral_agent_root: Option<PathBuf>,
    /// Live team binding shared with child host templates, without sharing
    /// agent-local workspace observations or locking the parent executor.
    team_context: Arc<Mutex<TeamContext>>,
    team_lead_model: Option<String>,
    team_identity: TeamIdentity,
    config_validator: Option<Arc<dyn ConfigValidator>>,
    task_context: TaskToolsContext,
    /// The `EnterWorktree` session record, which `ExitWorktree` requires.
    worktree: Option<WorktreeSession>,
    /// The worktree record this call wrote, drained by the host after the
    /// result is yielded. One-call lifetime like `pending_meta_notes`: cleared
    /// on entry to every execution and by `merge_from`.
    worktree_change: Option<worktree_session::WorktreeStateChange>,
    /// The model-call boundary the `Agent` tool drives. Injected by the
    /// transport domain; `None` makes the tool fail loudly rather than report a
    /// run that never happened. Shared so a forked executor can spawn too.
    subagent_runner: Option<agent_tool::RunnerHandle>,
    /// The detached executor the Agent tool's `async_launched` path needs
    /// (`registerAsyncAgent` then `runAsyncAgentLifecycle`, AgentTool.tsx).
    /// Injected by the transport domain next to [`LocalTools::set_subagent_runner`];
    /// `None` leaves the handle registered but not running.
    background_spawner: Option<Arc<dyn crate::api::subagent_runner::BackgroundAgentSpawner>>,
    /// The roster `Agent` resolves `subagent_type` against, i.e.
    /// `appState.agentDefinitions.activeAgents`. `None` loads the default
    /// sources on first use.
    agent_roster: Option<Vec<crate::agents::AgentDefinition>>,
    /// `allowedHttpHookUrls`-style session facts the Agent guards need: the
    /// session's own team (legacy `appState.teamContext.teamName`, mirrored by
    /// `team_context`), plus the `Agent(x,y)` cap and `Agent(type)` deny rules
    /// from the permission context.
    agent_allowed_types: Option<Vec<String>>,
    agent_denied_types: Vec<String>,
    /// Tool names removed from a child's pool by inherited CLI deny rules.
    agent_denied_tool_names: Vec<String>,
    /// Enforce that inherited deny list as pool absence inside a child agent.
    subagent_enforce_tool_pool: bool,
    /// The session's tool names (built-ins + MCP) for the Agent tool's
    /// `tools:`/`requiredMcpServers` resolution. `None` falls back to
    /// [`definitions`], which under-reports MCP tools.
    advertised_tools: Option<Vec<String>>,
    /// `isInForkChild()` — a fork child must not fork again.
    agent_fork_worker: bool,
    /// `isAgentSwarmsEnabled()` for this session: an ant build, or the
    /// `--agent-teams` / `CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS` opt-in. Off by
    /// default, which is what an external build without the opt-in gets.
    agent_swarms_enabled: bool,
    /// `appState`'s hooks, which `runAgent` fires as `SubagentStart` /
    /// `SubagentStop` around the child loop. `Arc` because `ProcessHooks` is
    /// not `Clone` and this executor is.
    agent_hooks: Option<Arc<crate::hooks::ProcessHooks>>,
    agent_parent_transcript: String,
    lsp_pool: Option<Arc<Mutex<lsp_tool::LspServerPool>>>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl LocalTools {
    pub fn new(root: &Path) -> Result<Self> {
        Self::new_with_roots(root, &[])
    }

    pub fn new_with_roots(root: &Path, additional: &[PathBuf]) -> Result<Self> {
        Self::build(root, additional, None, WebSettings::default())
    }

    /// An executor whose file-backed session state (task list, teams, `Config`)
    /// lives under an explicit home. Tests and any caller that wants an
    /// isolated state directory use this instead of the ambient home.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new_with_config_home(
        root: &Path,
        additional: &[PathBuf],
        config_home: &Path,
    ) -> Result<Self> {
        Self::build(
            root,
            additional,
            Some(config_home.to_path_buf()),
            WebSettings::default(),
        )
    }

    /// The session entry point: the executor built with the WebFetch verdicts
    /// the settings chain resolved (`skipWebFetchPreflight` plus the loopback
    /// upgrade override). [`LocalTools::new_with_roots`] is the same executor
    /// with legacy's defaults.
    pub fn new_with_web_settings(
        root: &Path,
        additional: &[PathBuf],
        config_home: Option<PathBuf>,
        web: WebSettings,
    ) -> Result<Self> {
        Self::build(root, additional, config_home, web)
    }

    #[cfg(test)]
    fn new_with_web_settings_allowing_private(
        root: &Path,
        additional: &[PathBuf],
        config_home: Option<PathBuf>,
        web: WebSettings,
    ) -> Result<Self> {
        Self::build_with_web_config(root, additional, config_home, web, true)
    }

    fn build(
        root: &Path,
        additional: &[PathBuf],
        config_home: Option<PathBuf>,
        web: WebSettings,
    ) -> Result<Self> {
        Self::build_with_web_config(root, additional, config_home, web, false)
    }

    fn build_with_web_config(
        root: &Path,
        additional: &[PathBuf],
        config_home: Option<PathBuf>,
        web: WebSettings,
        allow_private_networks: bool,
    ) -> Result<Self> {
        let workspace = Workspace::new(root, additional)?;
        let mut web_config = WebConfig::with_settings(web);
        web_config.allow_private_networks = allow_private_networks;
        let fetcher = WebFetcher::with_anthropic_gate(web_config, web.skip_preflight)?;
        let search = web_search::factory(std::time::Duration::from_secs(30))
            .context("could not build the WebSearch backend")?;
        Ok(Self {
            skills: SkillSources::default_for(workspace.root()),
            workspace,
            todos: TodoStore::default(),
            plan: PlanModeState::default(),
            responder: None,
            preview_format: PreviewFormat::None,
            plan_interview_phase: false,
            has_task_tool: false,
            fetcher,
            search,
            last_skill: None,
            background: None,
            ephemeral_agent_root: None,
            config_home,
            session_id: None,
            tool_results_dir: None,
            pending_content_blocks: None,
            pending_result_data: None,
            pending_meta_notes: Vec::new(),
            team_context: Arc::new(Mutex::new(TeamContext::default())),
            team_lead_model: None,
            team_identity: TeamIdentity::from_env(),
            config_validator: None,
            task_context: TaskToolsContext::default(),
            worktree: None,
            worktree_change: None,
            subagent_runner: None,
            background_spawner: None,
            agent_roster: None,
            agent_allowed_types: None,
            agent_denied_types: Vec::new(),
            agent_denied_tool_names: Vec::new(),
            subagent_enforce_tool_pool: false,
            advertised_tools: None,
            agent_fork_worker: false,
            agent_swarms_enabled: false,
            agent_hooks: None,
            agent_parent_transcript: String::new(),
            lsp_pool: None,
        })
    }

    /// A shallow copy sharing the network configuration and caches, used to run
    /// concurrency-safe calls on worker threads. Read snapshots recorded by the
    /// copy are folded back with [`LocalTools::merge_from`].
    pub fn fork(&self) -> Self {
        let mut fork = self.clone();
        fork.workspace.set_cwd_updates_enabled(false);
        fork
    }

    /// A replacement runner must not retain the entire previous runner chain
    /// through its template executor.
    pub fn clear_subagent_runner(&mut self) {
        self.subagent_runner = None;
        self.background_spawner = None;
    }

    /// Adopt the read snapshots another instance recorded.
    pub fn merge_from(&mut self, other: &LocalTools) {
        self.workspace.merge_reads(&other.workspace);
        // A worker fork's blocks belong to the result already handed back, never
        // to whatever the parent runs next. `execute_on_fork` clones this
        // executor, so clearing here (and on entry to every execution) is what
        // keeps a fold-in from smuggling a stale image into a later result.
        self.pending_content_blocks = None;
        // A fork's `Out` payload rode out in the result it already returned, so
        // it must not be re-attached to a later parent call either.
        self.pending_result_data = None;
        // A fork's note was emitted with its result inside the fork's own
        // `take_meta_notes` drain, so nothing of it may survive the merge.
        self.pending_meta_notes.clear();
        // Same for the worktree record: it rode out in the fork's attachment,
        // so the parent must not re-apply it to a later batch.
        self.worktree_change = None;
    }

    pub fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    pub fn workspace_mut(&mut self) -> &mut Workspace {
        &mut self.workspace
    }

    /// [`check_bash_permission`] with this executor's workspace as the cwd:
    /// the Bash runner spawns in the workspace root (`shell_tools::execute`),
    /// so that root is the `getCwd()` value the validators must resolve
    /// relative paths against. The permission layer calls this after rule
    /// matching; the unported collaborators come in through `seams`.
    #[allow(dead_code)] // wired up by the permissions lane; exercised by this module's tests.
    pub fn check_bash_permission(
        &self,
        command: &str,
        context: &ToolPermissionContext,
        seams: &BashPermissionSeams<'_>,
    ) -> PermissionResult {
        let cwd = self.workspace.root().to_string_lossy().into_owned();
        check_bash_permission(command, &cwd, context, &BashRuntime::from_process(), seams)
    }

    /// The resolved home for the file-backed session state.
    pub fn config_home(&self) -> Result<PathBuf> {
        match &self.config_home {
            Some(home) => Ok(home.clone()),
            None => default_config_home(),
        }
    }

    /// Override the home. Only meaningful for tests and for a caller that keeps
    /// its own state directory.
    pub fn set_config_home(&mut self, home: impl Into<PathBuf>) {
        self.config_home = Some(home.into());
        // The registry's directory follows the home, so drop it and let the next
        // use rebuild it. The task map is rebuilt with it, which is acceptable
        // for a home override (nothing was legitimately running under the old
        // one).
        self.background = None;
    }

    /// The task-list id this session writes to: `CLAUDE_CODE_TASK_LIST_ID` >
    /// teammate team env > the leader's `TeamCreate` binding > the session id
    /// (or `"tasklist"`, legacy's tasks-mode default, when no session exists).
    pub fn task_list_id(&self) -> String {
        self.team_context()
            .resolve_task_list_id(&self.team_identity, &self.session_id_label())
    }

    fn session_id_label(&self) -> String {
        self.session_id
            .clone()
            .unwrap_or_else(|| DEFAULT_TASKS_MODE_TASK_LIST_ID.to_owned())
    }

    /// The file-backed task list for the current id and home.
    pub fn task_store(&self) -> Result<TaskStore> {
        Ok(TaskStore::new(self.config_home()?, self.task_list_id()))
    }

    fn team_store(&self) -> Result<TeamStore> {
        Ok(TeamStore::new(self.config_home()?))
    }

    pub(crate) fn begin_ephemeral_agent_session(
        &mut self,
    ) -> Result<background_tasks::EphemeralAgentSession> {
        if self.background.is_some() && self.ephemeral_agent_root.is_none() {
            anyhow::bail!("Agent storage must be bound before initializing background tasks");
        }
        let (tasks, session) = BackgroundTasks::new_ephemeral(&self.task_list_id())?;
        self.set_tool_results_dir(session.path().join("tool-results"));
        self.ephemeral_agent_root = Some(session.path().to_owned());
        self.background = Some(tasks);
        Ok(session)
    }

    pub(crate) fn agent_transcript_root<'a>(&'a self, persistent: &'a Path) -> &'a Path {
        self.ephemeral_agent_root.as_deref().unwrap_or(persistent)
    }

    /// The background-task registry, created on first use so building an
    /// executor touches no files. Its directory tracks the current task-list id,
    /// which is how a `TeamCreate` re-bind lands new output in the team's list;
    /// the task map itself is preserved across that move.
    pub fn background_tasks(&mut self) -> Result<BackgroundTasks> {
        let home = match &self.ephemeral_agent_root {
            Some(root) => root.clone(),
            None => self.config_home()?,
        };
        let wanted = home
            .join("tasks")
            .join(task_store::sanitize_path_component(&self.task_list_id()));
        match &mut self.background {
            Some(existing) if wanted == existing.tasks_dir() => Ok(existing.clone()),
            Some(existing) => {
                existing.set_tasks_dir(&wanted)?;
                Ok(existing.clone())
            }
            None => {
                let created = BackgroundTasks::new(&wanted)?;
                self.background = Some(created.clone());
                Ok(created)
            }
        }
    }

    /// A detached live snapshot; the lock must not outlive a caller's lookup,
    /// especially an Agent run that can create or delete the same team.
    pub fn team_context(&self) -> TeamContext {
        self.team_context
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn team_identity(&self) -> &TeamIdentity {
        &self.team_identity
    }

    pub fn worktree_session(&self) -> Option<&WorktreeSession> {
        self.worktree.as_ref()
    }

    /// Seed the tool-level worktree record for a session that was already put
    /// inside a worktree before its first tool call.
    ///
    /// Only `EnterWorktree` otherwise sets [`LocalTools::worktree`], so a
    /// `--worktree` launch (or `--resume` into a recorded worktree) reaches
    /// `ExitWorktree` with no record and gets the no-op refusal — the session
    /// really is inside a worktree, it just never told the tool layer. Legacy
    /// sets the same value at creation (`createWorktreeForSession`,
    /// `src/utils/worktree.ts:708-775`) and on resume
    /// (`restoreWorktreeSession`, `src/utils/sessionRestore.ts:359`).
    ///
    /// The caller owns the session-level record and picks the moment: this
    /// writes no `Session` metadata and queues no [`WorktreeStateChange`], so
    /// the host has nothing to apply afterwards. The caller must have put the
    /// workspace root where the record says the worktree is
    /// (`enter`/`switch_root`), which is what makes the seeded record truthful.
    pub fn set_worktree_session(&mut self, session: WorktreeSession) {
        self.worktree = Some(session);
    }

    /// Drop the tool-level record without touching the session's persisted
    /// state — legacy's `restoreWorktreeSession(null)`
    /// (`src/utils/sessionRestore.ts:384`). A mid-session `/resume` into a
    /// session that is not inside a worktree must not leave the previous
    /// session's ownership behind, or `ExitWorktree` would operate on a
    /// worktree the current transcript does not own.
    ///
    /// The caller owns the cwd moves and the session write; this only removes
    /// the record and queues nothing.
    pub fn clear_worktree_session(&mut self) {
        self.worktree = None;
    }

    pub fn set_session_id(&mut self, session_id: impl Into<String>) {
        let session_id = session_id.into();
        self.task_context.session_id = Some(session_id.clone());
        self.session_id = Some(session_id);
    }

    /// Bind the `tool-results` directory for the general result offload. The
    /// value is the final directory (legacy `getToolResultsDir()`), not the
    /// project directory above it. Tests pass a temp directory so the legacy
    /// home is never touched; production leaves it unset.
    pub fn set_tool_results_dir(&mut self, directory: impl Into<PathBuf>) {
        self.tool_results_dir = Some(directory.into());
    }

    /// The directory over-cap built-in results are persisted into.
    ///
    /// A caller-bound directory always wins. Otherwise this resolves legacy
    /// `getProjectDir(getOriginalCwd())/getSessionId()/tool-results` from the
    /// legacy config home (`CLAUDE_CONFIG_DIR` or `~/.doge`), the canonicalized
    /// workspace root (the port's `getOriginalCwd()`) and the bound session id,
    /// falling back to the lazily minted process id — the same inputs the MCP
    /// large-output installer resolves in `main.rs`.
    ///
    /// `cfg!(test)` answers `None` for an unbound directory: `cargo test --bin
    /// codeness` must never create files under the user's real home. Every unit
    /// test that wants the offload binds a temp directory; integration tests
    /// compile this crate without `cfg(test)` and exercise the production path.
    fn tool_results_directory(&self) -> Option<PathBuf> {
        if let Some(directory) = &self.tool_results_dir {
            return Some(directory.clone());
        }
        if cfg!(test) {
            return None;
        }
        let session_id = self
            .session_id
            .clone()
            .unwrap_or_else(crate::api::process_session_id);
        tool_result_offload::tool_results_dir_for(self.workspace.root(), &session_id)
    }

    /// The per-message tool-result budget a fresh child run inherits from this
    /// executor.
    ///
    /// Legacy's child runs the same `query()` the parent does, so it reads the
    /// same `getToolResultsDir()` and the same per-message limit. The runner
    /// cannot resolve either on its own (it owns no workspace or session id),
    /// so [`crate::api::subagent_runner::LocalToolsHost`] forwards this answer
    /// to [`crate::api::subagent_runner::SubagentToolHost::tool_result_budget`].
    ///
    /// `None` when no tool-results directory resolves (an unbound unit-test
    /// executor): without a persist destination the budget could only freeze
    /// ids, so the child stays unbudgeted rather than half-enabled.
    pub(crate) fn subagent_tool_result_budget(
        &self,
    ) -> Option<crate::api::subagent_runner::ResumeBudget> {
        let tool_results_dir = self.tool_results_directory()?;
        Some(crate::api::subagent_runner::ResumeBudget {
            limit: tool_result_budget::get_per_message_budget_limit(None),
            skip_tool_names: tool_result_budget::skip_tool_names(&["Read"]),
            tool_results_dir: Some(tool_results_dir),
        })
    }

    /// The teammate identity (`CLAUDE_CODE_AGENT_NAME`/`_TEAM_NAME`/`_AGENT_ID`
    /// /`_AGENT_COLOR`) this process was spawned with.
    pub fn set_team_identity(&mut self, identity: TeamIdentity) {
        self.task_context.agent_name = identity.agent_name.clone();
        self.task_context.agent_id = identity.agent_id.clone();
        self.task_context.team_name = identity.team_name.clone();
        self.task_context.teammate_color = identity.color.clone();
        self.team_identity = identity;
    }

    /// `getTeammateContext()?.agentId` for this process: the in-process
    /// teammate's id, or `None` for the team lead.
    ///
    /// Legacy reads an `AsyncLocalStorage` context; the Rust process carries the
    /// same fact as [`TeamIdentity`] (`CLAUDE_CODE_AGENT_ID` / `_AGENT_NAME`).
    /// This is the single accessor, so `cron.rs`'s own rule (id first, then the
    /// name only when the identity really is a teammate) is applied once rather
    /// than re-derived at each dispatch site.
    fn teammate_agent_id(&self) -> Option<String> {
        cron::teammate_agent_id(&self.team_identity)
    }

    /// Legacy gates the `TaskUpdate` auto-owner and teammate hint on
    /// `isAgentSwarmsEnabled()`, and the verification nudge on the
    /// `VERIFICATION_AGENT` feature plus `tengu_hive_evidence`; both default off.
    pub fn set_task_tools_context(&mut self, context: TaskToolsContext) {
        self.task_context = context;
    }

    /// Inject the provider-backed validator legacy uses for `Config`'s
    /// `model` write (`validateModel`). Without one, option membership is the
    /// only check, which is what legacy does when the API probe is unavailable.
    pub fn set_config_validator(&mut self, validator: Arc<dyn ConfigValidator>) {
        self.config_validator = Some(validator);
    }

    // --- Agent tool wiring -------------------------------------------------

    /// Inject the model-call boundary the `Agent` tool drives. Without one the
    /// tool refuses (`agent_tool::AgentRefusal::NoRunner`) instead of reporting
    /// a subagent run that never happened.
    pub fn set_subagent_runner(&mut self, runner: agent_tool::RunnerHandle) {
        self.subagent_runner = Some(runner);
    }

    /// Run a narrowly-scoped fork request owned by a caller such as
    /// session-memory extraction. This keeps the runner behind the same
    /// injected seam used by the Agent tool without manufacturing a nested
    /// Agent tool call.
    pub fn run_subagent_request(
        &self,
        request: &crate::agents::SubagentRequest,
    ) -> Result<crate::agents::SubagentOutcome> {
        let runner = self
            .subagent_runner
            .as_ref()
            .context("subagent runner is not installed")?;
        runner.run(request)
    }

    /// Inject the detached executor for backgrounded agents
    /// (`AgentTool.tsx`'s `async_launched` path). `SubagentRunnerImpl`
    /// (`rust/subagent_runner.rs`) implements the trait, so one instance can
    /// fill both this and [`LocalTools::set_subagent_runner`].
    pub fn set_background_spawner(
        &mut self,
        spawner: Arc<dyn crate::api::subagent_runner::BackgroundAgentSpawner>,
    ) {
        self.background_spawner = Some(spawner);
    }

    /// Override the roster `subagent_type` resolves against (legacy
    /// `appState.agentDefinitions.activeAgents`). Left unset, the tool loads the
    /// default setting sources once and caches them here.
    pub fn set_agent_roster(&mut self, roster: Vec<crate::agents::AgentDefinition>) {
        self.agent_roster = Some(roster);
    }

    /// The `agentType` of every active agent, in the roster's own order.
    ///
    /// Read-only projection for `@agent`-mention expansion
    /// (`attachments::PromptAttachmentHooks::agent_types`), which is legacy's
    /// `toolUseContext.options.agentDefinitions.activeAgents`
    /// (`attachments.ts:785`) — the SAME resolved list the `Agent` tool
    /// dispatches against, not a second load of the setting sources. That is why
    /// this reads `agent_roster` and does not call
    /// [`crate::agents::active_agents`] itself: doing so would let the mention
    /// list and the dispatchable list drift apart.
    ///
    /// Unlike [`Self::execute_agent`], this never populates the roster: an unset
    /// roster means no `@name` has a target yet, and expanding attachments must
    /// not trigger a settings load as a side effect of being asked a question.
    pub fn agent_type_names(&self) -> Vec<String> {
        self.agent_roster
            .as_ref()
            .map(|roster| {
                roster
                    .iter()
                    .map(|agent| agent.agent_type.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// `(agent_type, memory_scope)` pairs for relevant-memory directory
    /// routing: an @-mentioned agent with a memory scope narrows recall to
    /// that agent's memory directory. Scope strings are
    /// [`crate::agents::AgentMemoryScope::as_str`] values.
    pub fn agent_memory_defs(&self) -> Vec<(String, Option<String>)> {
        self.agent_roster
            .as_ref()
            .map(|roster| {
                roster
                    .iter()
                    .map(|agent| {
                        (
                            agent.agent_type.clone(),
                            agent.memory.map(|scope| scope.as_str().to_owned()),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The session's tool names — built-ins *plus* MCP — which is what legacy
    /// resolves an agent's `tools:` list against and mines for
    /// `requiredMcpServers`. Unset, the executor falls back to its own
    /// definitions, which under-reports MCP servers; the registry in `main.rs`
    /// has the complete list and should inject it.
    pub fn set_advertised_tools(&mut self, names: Vec<String>) {
        self.advertised_tools = Some(names);
    }

    /// Assemble the advertised set from legacy's two pools
    /// (`mergeAndFilterTools`, `src/utils/toolPool.ts:55-79`) and store the
    /// resulting names. `initial` takes deduplication precedence; the
    /// coordinator verdict is passed in because it is build-gated in legacy.
    pub fn set_advertised_tool_pool(
        &mut self,
        initial: Vec<ToolDefinition>,
        assembled: Vec<ToolDefinition>,
        coordinator_mode: bool,
    ) {
        self.advertised_tools = Some(
            merge_and_filter_tools(initial, assembled, coordinator_mode)
                .into_iter()
                .map(|definition| definition.name)
                .collect(),
        );
    }

    /// The `Agent(x,y)` cap and the `Agent(type)` deny-rule contents from the
    /// session's permission context (`AgentTool.tsx:340-344`,
    /// `permissions.ts:325-341`).
    pub fn set_agent_type_rules(&mut self, allowed: Option<Vec<String>>, denied: Vec<String>) {
        self.agent_allowed_types = allowed;
        self.agent_denied_types = denied;
    }

    /// Filter the child agent's available pool by inherited `--disallowed-tools`.
    pub fn set_agent_denied_tool_names(&mut self, denied: Vec<String>) {
        self.agent_denied_tool_names = denied;
    }

    /// `isInForkChild()` (`src/tools/AgentTool/forkSubagent.ts`).
    pub fn set_agent_fork_worker(&mut self, enabled: bool) {
        self.agent_fork_worker = enabled;
    }

    /// `isAgentSwarmsEnabled()`. [`agent_tool::swarms_enabled_from_env`] covers
    /// the environment half; the `--agent-teams` half comes from argv and the
    /// killswitch from analytics, so the orchestrator passes what it combines.
    pub fn set_agent_swarms_enabled(&mut self, enabled: bool) {
        self.task_context.swarms_enabled = Some(enabled);
        self.agent_swarms_enabled = enabled;
    }

    /// Deployment of the client executing this tool run, not its CLI selection.
    pub(crate) fn set_team_lead_model(&mut self, model: String) {
        self.team_lead_model = Some(model);
    }

    /// Per-run child state starts from a session snapshot, never the mutable
    /// state left by another child. The root session, task registry and skill
    /// project roots stay shared; only agent-local observations are reset.
    pub fn for_subagent(&self, cwd: &Path, agent_id: &str) -> Result<Self> {
        let mut child = self.clone();
        let additional: Vec<_> = self.workspace.roots().iter().cloned().collect();
        child.workspace = Workspace::new(cwd, &additional)?;
        child.workspace.set_cwd_updates_enabled(false);
        child.team_lead_model = None;
        child.todos = TodoStore::default();
        child.last_skill = None;
        child.worktree = None;
        // getPlanFilePath(agentId) retains the session's plans directory and
        // slug, adding an agent suffix rather than changing session identity.
        let plan_slug = self
            .plan
            .plan_slug()
            .map(str::to_owned)
            .unwrap_or_else(|| self.session_id_label());
        child
            .plan
            .set_plan_slug(Some(format!("{plan_slug}-agent-{agent_id}")));
        child.plan.set_in_agent_context(true);
        child.subagent_enforce_tool_pool = true;
        Ok(child)
    }

    pub fn set_agent_parent_transcript(&mut self, path: String) {
        self.agent_parent_transcript = path;
    }

    /// The `SubagentStart`/`SubagentStop` hooks around the child loop.
    pub fn set_agent_hooks(&mut self, hooks: Arc<crate::hooks::ProcessHooks>) {
        self.task_context.hooks = Some(hooks.clone());
        self.agent_hooks = Some(hooks);
    }

    fn advertised_tool_names(&self) -> Vec<String> {
        match &self.advertised_tools {
            Some(names) => names.clone(),
            // The fallback is legacy's merge with an empty `initialTools`
            // pool: dedupe and partition-sort are no-ops on the built-in
            // table, while the ordering matches what the Agent prompt sees
            // from `getTools()`. Coordinator mode is build-gated off in this
            // tree (`skills::build_feature_enabled`), so the gate is false.
            None => merge_and_filter_tools(Vec::new(), definitions(), false)
                .into_iter()
                .map(|definition| definition.name)
                .collect(),
        }
    }

    /// The `Agent` tool's dispatch: rebuild legacy's call-time context from this
    /// executor's state, then run it.
    fn execute_agent(
        &mut self,
        call: &ToolCall,
        cancel: Option<&crate::api::CancellationToken>,
    ) -> Result<String> {
        let roster = match &self.agent_roster {
            Some(roster) => roster.clone(),
            None => {
                let loaded = agent_tool::default_roster();
                self.agent_roster = Some(loaded.clone());
                loaded
            }
        };
        let advertised = self.advertised_tool_names();
        let context = agent_tool::AgentRunContext {
            tool_use_id: Some(call.id.clone()),
            // `resolveTeamName`'s `appState.teamContext?.teamName` fallback.
            session_team_name: self.team_context().team_name,
            // Legacy's `isTeammate()` is the env-driven identity; the
            // in-process case is an AsyncLocalStorage context, which has no
            // sibling in a single Rust process, so both read the same fact.
            is_teammate: self.team_identity.is_teammate(),
            in_process_teammate: self.team_identity.is_teammate(),
            fork_worker: self.agent_fork_worker,
            allowed_agent_types: self.agent_allowed_types.clone(),
            denied_agent_types: self.agent_denied_types.clone(),
            denied_agent_rule_source: (!self.agent_denied_types.is_empty())
                .then(|| "cliArg".to_owned()),
            mcp_servers_with_tools: agent_tool::mcp_servers_with_tools(&advertised),
            available_tool_names: advertised
                .iter()
                .filter(|name| {
                    !self
                        .agent_denied_tool_names
                        .iter()
                        .any(|denied| denied == &canonical_tool_name(name))
                })
                .cloned()
                .collect(),
            cwd: self.workspace.root().to_path_buf(),
            parent_session_id: self.session_id.clone().unwrap_or_default(),
            parent_transcript_path: self.agent_parent_transcript.clone(),
            permission_mode: Some(self.plan_mode().as_str().to_owned()),
            swarms_enabled: self.agent_swarms_enabled,
        };
        // `Arc<dyn ... + Send + Sync>` relaxes to the bare trait object the
        // Agent tool takes through an explicit unsize coercion.
        let runner: Option<&dyn crate::agents::SubagentRunner> = match &self.subagent_runner {
            Some(handle) => Some(&**handle),
            None => None,
        };
        match agent_tool::run_agent_tool_with_cancel(
            &call.input,
            &context,
            &roster,
            runner,
            self.agent_hooks.as_deref(),
            cancel,
        ) {
            Ok(agent_tool::AgentRun::Completed(result)) => {
                self.pending_content_blocks =
                    Some(agent_tool::completed_tool_result_blocks(&result));
                Ok(result.tool_result_text())
            }
            Ok(agent_tool::AgentRun::Background(mut handle)) => {
                let Some(spawner) = self.background_spawner.clone() else {
                    crate::agents::cleanup_unspawned_agent_worktree(handle.worktree.as_ref());
                    bail!("background agent spawner is not configured");
                };
                // A handle owns its isolated tree until the worker is launched.
                // Any failure before `spawn_background` (which applies its own
                // cleanup) must not strand a clean worktree.
                let background = match self.background_tasks() {
                    Ok(background) => background,
                    Err(error) => {
                        crate::agents::cleanup_unspawned_agent_worktree(handle.worktree.as_ref());
                        return Err(error);
                    }
                };
                // The Agent builder has no task-list context and starts with a
                // process-temp output placeholder. TaskOutput and the legacy
                // Read/Bash progress path resolve output through the current
                // task list, so bind the handle before launching the worker.
                handle.output_file = background.output_path(&handle.agent_id);
                let mut task = background_tasks::RunningTask::new(
                    handle.agent_id.clone(),
                    "local_agent",
                    &handle.description,
                    &handle.prompt,
                );
                task.prompt = Some(handle.prompt.clone());
                task.output_file = Some(handle.output_file.clone());
                if let Err(error) = background.attach(task).with_context(|| {
                    format!("could not register background agent {}", handle.agent_id)
                }) {
                    crate::agents::cleanup_unspawned_agent_worktree(handle.worktree.as_ref());
                    return Err(error);
                }
                if let Err(error) = spawner.spawn_background(&handle, &background) {
                    // Registration precedes launch to match legacy lifecycle;
                    // remove it when launch fails so callers can retry cleanly.
                    let _ = background.remove(&handle.agent_id);
                    // The production spawner applies this rule itself before
                    // returning; repeating it is idempotent and keeps a custom
                    // spawner from leaking the handle's tree.
                    crate::agents::cleanup_unspawned_agent_worktree(handle.worktree.as_ref());
                    return Err(error.context("could not launch background agent"));
                }
                let can_read = agent_tool::can_read_output_file(&advertised);
                Ok(agent_tool::async_launched_text(
                    &handle.agent_id,
                    &handle.output_file.to_string_lossy(),
                    can_read,
                ))
            }
            Err(refusal) => bail!("{}", refusal.message()),
        }
    }

    /// Where `Config` persists its keys. `CODENESS_CONFIG_TOOL_FILE` wins, then
    /// `<config home>/config-tool.json` — including an home set through
    /// [`LocalTools::set_config_home`], so a test that isolates the session state
    /// also isolates the settings writes.
    pub fn config_store(&self) -> Result<ConfigStore> {
        if let Ok(explicit) = std::env::var("CODENESS_CONFIG_TOOL_FILE") {
            if !explicit.trim().is_empty() {
                return Ok(ConfigStore::at(PathBuf::from(explicit)));
            }
        }
        Ok(ConfigStore::at(
            self.config_home()?.join("config-tool.json"),
        ))
    }

    pub fn execute(&mut self, call: &ToolCall) -> ToolResult {
        self.execute_with_cancel(call, || false)
    }

    /// Check cancellation while waiting for a search or shell child. The caller
    /// owns the cancellation source; no provider-specific token is required here.
    ///
    /// This is the only path that can produce a block-shaped result
    /// ([`ToolResult::content_blocks`]): [`LocalTools::try_execute`] returns
    /// `Result<String>` — the SECOND WALL r56-imgread named, and unchanged here on
    /// purpose, because replacing its `String` would touch every tool arm and the
    /// ~108 consumers of `.content` for one arm's benefit. Instead the image arm
    /// hands its blocks to a per-executor holding field on the way out and this
    /// function attaches them, which is why the two are paired methods on the same
    /// object rather than a parameter threaded through 20 match arms.
    ///
    /// The pairing is sound under the batch dispatcher because
    /// [`LocalTools::execute_on_fork`] clones this executor and runs
    /// `execute_with_cancel` on the clone, so a fork's leftover blocks die with it;
    /// [`LocalTools::merge_from`] additionally clears the holding field so a stale
    /// block cannot be attached to the next sequential call on the parent.
    pub fn execute_with_cancel(
        &mut self,
        call: &ToolCall,
        cancelled: impl Fn() -> bool,
    ) -> ToolResult {
        self.execute_with_cancel_progress(call, cancelled, &mut || {})
    }

    /// [`LocalTools::execute_with_cancel`] with an in-flight progress callback.
    ///
    /// Only the shell arm reports: its poll loop calls `progress` on every
    /// iteration while the child is alive, which is the one place this executor
    /// has a real liveness signal to report. Everything else runs exactly as
    /// [`LocalTools::execute_with_cancel`] does. The callback is invoked from
    /// the thread running this call, so the caller owns throttling; the
    /// streaming executor hands in its [`crate::streaming_tool_executor::ProgressReporter`].
    pub fn execute_with_cancel_progress(
        &mut self,
        call: &ToolCall,
        cancelled: impl Fn() -> bool,
        progress: &mut dyn FnMut(),
    ) -> ToolResult {
        self.execute_with_progress_inner(call, cancelled, None, Some(progress))
    }

    pub fn execute_with_turn_cancellation(
        &mut self,
        call: &ToolCall,
        cancel: &crate::api::CancellationToken,
        progress: Option<&mut dyn FnMut()>,
    ) -> ToolResult {
        self.execute_with_progress_inner(call, || cancel.is_cancelled(), Some(cancel), progress)
    }

    fn execute_with_progress_inner(
        &mut self,
        call: &ToolCall,
        cancelled: impl Fn() -> bool,
        api_cancel: Option<&crate::api::CancellationToken>,
        progress: Option<&mut dyn FnMut()>,
    ) -> ToolResult {
        let result = self.execute_with_cancel_text(call, cancelled, api_cancel, progress);
        let result = match self.pending_content_blocks.take() {
            // The image arm produced blocks: rebuild the same result with the
            // array content attached. `is_error` is false by construction for the
            // only arm that sets this, and a failure path never reaches here
            // because a failed image read `bail`s before setting the field.
            Some(blocks) if result.is_success() => ToolResult {
                content_blocks: Some(blocks),
                ..result
            },
            // Belt and braces: a block-shaped ERROR is legacy's string result
            // with `is_error: true` (`toolExecution.ts:402`), so an arm that set
            // blocks and still failed would be a bug in that arm, not a shape to
            // honour. Drop the blocks and keep the error.
            Some(_) | None => result,
        };
        // `addToolResult`'s `processToolResultBlock`
        // (`toolExecution.ts:1403-1415` → `toolResultStorage.ts:205-226`): the
        // per-tool cap is applied to the FINAL result, after the image arm has
        // attached its blocks and before the result reaches the transcript.
        // Doing it here (not at request assembly) preserves legacy's order: the
        // aggregate budget in `tool_result_budget.rs` then sees the rendered
        // preview, whose `<persisted-output>` prefix marks it as already
        // compacted.
        tool_result_offload::maybe_persist_large_tool_result(&call.name, result, || {
            self.tool_results_directory()
        })
    }

    /// Legacy `processBashCommand`'s execution half
    /// (`processBashCommand.tsx:98-139`): `!` input runs the shell tool
    /// directly, outside the model loop, and its result is formatted into
    /// `<bash-stdout>/<bash-stderr>` by the caller.
    ///
    /// The per-tool offload is applied to the success stdout exactly where
    /// legacy's `processToolResultBlock(shellTool, {...data, stderr: ''}, uuid)`
    /// applies it. A result the shell arm already persisted is skipped: its
    /// content is the `<persisted-output>` wrapper and re-persisting it would
    /// replace the wrapper with a preview of the wrapper.
    pub fn run_bash_mode(&mut self, command: &str, cancelled: impl Fn() -> bool) -> BashModeResult {
        let directory = self.tool_results_directory();
        match shell_tools::run_bash_mode(
            &mut self.workspace,
            command,
            &cancelled,
            directory.as_deref(),
        ) {
            Ok(run) if !run.is_error => {
                // The shell arm's content is the `<persisted-output>` wrapper
                // when its output file outgrew `getMaxOutputLength()`; using
                // the raw prefix here instead would bypass the file the model
                // was told to read.
                let persisted = run.persisted_output_path.is_some();
                let mut stdout = if persisted { run.content } else { run.stdout };
                if !persisted {
                    let id = crate::api::new_uuid();
                    stdout = tool_result_offload::maybe_persist_large_tool_result(
                        "Bash",
                        ToolResult::success(id, stdout),
                        || directory.clone(),
                    )
                    .content;
                }
                BashModeResult {
                    stdout,
                    stderr: run.stderr,
                    is_error: false,
                }
            }
            Ok(run) => {
                // Legacy's `ShellError` carries the MERGED output — every byte
                // the child wrote to either descriptor — in `stderr`, and leaves
                // `stdout` empty. `run.content` is exactly that merged,
                // exit-code-prefixed text (`bash_tool_result` /
                // `powershell_tool_result`); reconstructing it from `run.stderr`
                // alone silently dropped whatever a failing command printed to
                // stdout (`echo why-it-failed; exit 1` produced only
                // `Exit code 1`). Keep the documented shape; fall back to the
                // exit code only if a mapper ever hands back empty text.
                let stderr = if run.content.trim().is_empty() {
                    run.exit_code
                        .map(|code| format!("Exit code {code}"))
                        .unwrap_or_default()
                } else {
                    run.content
                };
                BashModeResult {
                    stdout: String::new(),
                    stderr,
                    is_error: true,
                }
            }
            Err(error) => BashModeResult {
                stdout: String::new(),
                stderr: format!("{error:#}"),
                is_error: true,
            },
        }
    }

    /// [`LocalTools::execute_with_cancel`] minus the block attachment, for callers
    /// that genuinely want the text result alone. Every production caller wants
    /// the blocks, and should call `execute_with_cancel`.
    fn execute_with_cancel_text(
        &mut self,
        call: &ToolCall,
        cancelled: impl Fn() -> bool,
        api_cancel: Option<&crate::api::CancellationToken>,
        progress: Option<&mut dyn FnMut()>,
    ) -> ToolResult {
        // One-call lifetime for the side channel: whatever the previous execution
        // left behind is not this call's content.
        self.pending_content_blocks = None;
        // The legacy `Out` payload has the same one-call lifetime: the shell arm
        // sets it and the shell result below drains it.
        self.pending_result_data = None;
        // Same one-call lifetime for the note queue: a note belongs to the call
        // that produced it, and `take_meta_notes` is what hands it to the loop.
        self.pending_meta_notes.clear();
        // And for the worktree record the call wrote: the host drains it with
        // `take_worktree_change` right after the result is yielded.
        self.worktree_change = None;
        if cancelled() {
            return ToolResult::failure(&call.id, "tool execution cancelled");
        }
        match self.try_execute(call, &cancelled, api_cancel, progress) {
            // Legacy's Bash/PowerShell mappers return `is_error: interrupted`
            // (`src/tools/BashTool/BashTool.tsx:621`,
            // `src/tools/PowerShellTool/PowerShellTool.tsx:434`), so a shell
            // command that ran to completion still carries the key with
            // `false`. Every other tool's mapper omits it, which is what
            // [`ToolResult::success`] models. An aborted shell call never
            // reaches here: the port's cancel path bails, and
            // [`ToolResult::failure`] sends `is_error: true` like legacy's
            // `interrupted === true` branch.
            Ok(content) if matches!(canonical_tool_name(&call.name), "Bash" | "PowerShell") => {
                let result = ToolResult::sent(call.id.clone(), content, false);
                // Legacy's shell mappers answer the model with `{...Out}`
                // (`BashTool.tsx:599-617`, `PowerShellTool.tsx:410-427`); the
                // arm stashed that object on the way out of `try_execute`.
                match self.pending_result_data.take() {
                    Some(data) => result.with_data(data),
                    None => result,
                }
            }
            Ok(content) => ToolResult::success(call.id.clone(), content),
            Err(error) => ToolResult::failure(
                call.id.clone(),
                legacy_tool_error_content(canonical_tool_name(&call.name), &error),
            ),
        }
    }

    /// Execute a batchable call on a private fork of this executor.
    ///
    /// The returned fork owns any read snapshot the call recorded; the caller
    /// must fold it back with [`LocalTools::merge_from`] after the worker
    /// finishes, otherwise a later `Edit` would report a stale snapshot.
    pub fn execute_on_fork(
        &self,
        call: &ToolCall,
        cancelled: &(dyn Fn() -> bool + Send + Sync),
    ) -> (ToolResult, LocalTools) {
        if !is_parallel_batchable(&call.name) {
            return (
                ToolResult::failure(
                    &call.id,
                    format!("tool {} cannot run on a worker fork", call.name),
                ),
                self.clone(),
            );
        }
        let mut fork = self.clone();
        fork.workspace.set_cwd_updates_enabled(false);
        let result = fork.execute_with_cancel(call, || cancelled());
        (result, fork)
    }

    fn try_execute(
        &mut self,
        call: &ToolCall,
        cancelled: &impl Fn() -> bool,
        api_cancel: Option<&crate::api::CancellationToken>,
        mut progress: Option<&mut dyn FnMut()>,
    ) -> Result<String> {
        // Legacy matches a call to a tool through `toolMatchesName`, which
        // resolves aliases; `Task` is `Agent`'s legacy wire name. Every other
        // name passes through unchanged, and the advertised list is untouched
        // (aliases are never advertised).
        let name = canonical_tool_name(&call.name);
        if self.subagent_enforce_tool_pool
            && self
                .agent_denied_tool_names
                .iter()
                .any(|denied| denied == name)
        {
            bail!("<tool_use_error>Error: No such tool available: {name}</tool_use_error>");
        }
        match input_fields(name) {
            Some((required, optional)) => {
                Workspace::validate_input(&call.input, required, optional)?;
            }
            None => {
                // `ExitPlanMode` accepts injected fields (`.passthrough()`).
                Workspace::validate_input_allow_extra(&call.input, &[])?;
            }
        }
        match name {
            "Read" | "Edit" | "Write" => {
                // The `&mut`s are disjoint fields of `self`, which is why the
                // blocks and the metadata note can be collected straight into the
                // executor here instead of being returned: `try_execute`'s
                // `Result<String>` is unchanged.
                file_tools::execute_capturing_blocks(
                    &mut self.workspace,
                    &call.name,
                    &call.input,
                    cancelled,
                    &mut self.pending_content_blocks,
                    &mut self.pending_meta_notes,
                )
            }
            "Glob" | "Grep" => {
                search_tools::execute(&self.workspace, &call.name, &call.input, cancelled)
            }
            "Bash" | "PowerShell" => {
                // Only touch the task registry when the call actually asks for
                // a background spawn; every other shell call keeps the
                // file-free fast path.
                let background = if Workspace::optional_bool(&call.input, "run_in_background")?
                    .unwrap_or(false)
                {
                    Some(self.background_tasks()?)
                } else {
                    None
                };
                // The shell-specific copy (`BashTool.tsx:735-751`,
                // `PowerShellTool.tsx:599-614`) lands in the same
                // `tool-results/` directory as the generic offload below, but
                // runs first and replaces the content with a ~2 KB persisted
                // preview, so the 30 000-char per-tool gate never sees the
                // original bytes and cannot persist them a second time.
                let tool_results_dir = self.tool_results_directory();
                // The data half is legacy's `Out` (`BashTool.tsx:803-816`),
                // which the mapper answers with and the result row renders
                // from; it rides out through `pending_result_data` because this
                // arm's `Result<String>` has no room for it.
                let (content, data) = shell_tools::execute_with_background_data(
                    &mut self.workspace,
                    &call.name,
                    &call.input,
                    cancelled,
                    background.as_ref(),
                    tool_results_dir.as_deref(),
                    progress,
                )?;
                self.pending_result_data = Some(data.to_json());
                Ok(content)
            }
            "NotebookEdit" => notebook::execute(&mut self.workspace, &call.input),
            "WebFetch" | "WebSearch" => self.try_execute_network(call, cancelled),
            "TodoWrite" => {
                let outcome = self.todos.apply(&call.input)?;
                Ok(outcome.message)
            }
            "AskUserQuestion" => {
                ask_user::execute(self.responder.as_ref(), self.preview_format, &call.input)
            }
            "EnterPlanMode" => {
                let outcome =
                    plan_mode::enter(&mut self.plan, self.plan_interview_phase, &call.input)?;
                Ok(outcome.message)
            }
            "ExitPlanMode" => {
                let outcome = plan_mode::exit(&mut self.plan, self.has_task_tool, &call.input)?;
                Ok(outcome.message)
            }
            "Skill" => {
                // `context: fork` needs the same session facts the Agent tool
                // uses; `execute` keeps its old no-runner refusal for callers
                // that cannot supply them. An unset roster stays `None` so an
                // inline skill never triggers a settings load; the fork arm
                // resolves the default roster itself.
                let advertised = self.advertised_tool_names();
                let runner: Option<&dyn crate::agents::SubagentRunner> = match &self.subagent_runner
                {
                    Some(handle) => Some(&**handle),
                    None => None,
                };
                let context = skill::SkillForkContext {
                    runner,
                    definitions: self.agent_roster.as_deref(),
                    available_tools: &advertised,
                    cwd: self.workspace.root().to_path_buf(),
                    parent_session_id: self.session_id.clone().unwrap_or_default(),
                    parent_transcript_path: self.agent_parent_transcript.clone(),
                    permission_mode: Some(self.plan_mode().as_str().to_owned()),
                    // `getAgentModel`'s parentModel (agent.ts:51) for the
                    // forked skill's Bedrock region inheritance.
                    parent_model: bash_prompt::session_model(),
                    hooks: self.agent_hooks.as_deref(),
                };
                let outcome = skill::execute_with_fork(&mut self.skills, &call.input, &context)?;
                // `executeForkedSkill` does not inject the skill prompt into
                // the parent conversation; only the inline arm does. Recording
                // a forked invocation here would both push the prompt as a
                // user turn (main.rs:12270) and merge its grants into the
                // parent's policy, while legacy grants them to the child only.
                if outcome.invocation.status == SkillStatus::Inline {
                    self.last_skill = Some(outcome.invocation.clone());
                }
                Ok(outcome.message)
            }
            // The Agent tool: roster + runner come from the injected state, and
            // a missing runner is an error, never an empty success.
            AGENT_TOOL_NAME => self.execute_agent(call, api_cancel),
            TASK_CREATE_TOOL_NAME => task_store::create_with_context(
                &self.task_store()?,
                &call.input,
                &self.task_context,
            ),
            TASK_GET_TOOL_NAME => task_store::get(&self.task_store()?, &call.input),
            TASK_LIST_TOOL_NAME => task_store::list(&self.task_store()?, &call.input),
            TASK_UPDATE_TOOL_NAME => {
                task_store::update(&self.task_store()?, &call.input, &self.task_context)
            }
            TASK_STOP_TOOL_NAME => {
                let background = self.background_tasks()?;
                background_tasks::stop(&background, &call.input)
            }
            TASK_OUTPUT_TOOL_NAME => {
                let background = self.background_tasks()?;
                // Legacy emits one `waiting_for_task` progress message before
                // the blocking wait and none for a non-blocking read
                // (`TaskOutputTool.tsx:214-250`). The callback is payload-less,
                // so the payload is published for the host to drain on this
                // thread (`progress.rs`); a host that ignores it loses only the
                // row, never the result.
                if let Some(callback) = progress.as_mut() {
                    let block = match call.input.get("block") {
                        None => true,
                        Some(serde_json::Value::Bool(block)) => *block,
                        Some(serde_json::Value::String(text)) => text != "false",
                        Some(_) => true,
                    };
                    // Legacy resolves the task first and throws before ever
                    // reporting progress (`TaskOutputTool.tsx:214-216`), so an
                    // unknown id must not emit a `waiting_for_task` row.
                    let task_id = Workspace::input_str(&call.input, "task_id")
                        .unwrap_or_default()
                        .to_owned();
                    if block {
                        if let Some(task) = background.get(&task_id) {
                            let data = progress::WaitingForTask {
                                task_description: task.description,
                                task_type: task.task_type,
                                task_id,
                            };
                            progress::publish_thread_payload(progress::Payload::WaitingForTask(
                                data,
                            ));
                            callback();
                            progress::clear_thread_payload();
                        }
                    }
                }
                background_tasks::output(&background, &call.input, cancelled)
            }
            TEAM_CREATE_TOOL_NAME => {
                let store = self.team_store()?;
                let mut tasks = self.task_store()?;
                let cwd = self.workspace.root().to_path_buf();
                let session_id = self.session_id_label();
                let mut shared = self
                    .team_context
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let mut context = shared.clone();
                let message = team::create(
                    &store,
                    &mut context,
                    &mut tasks,
                    &call.input,
                    &session_id,
                    &cwd,
                    self.team_lead_model.as_deref(),
                )?;
                *shared = context;
                Ok(message)
            }
            TEAM_DELETE_TOOL_NAME => {
                let store = self.team_store()?;
                let mut tasks = self.task_store()?;
                let session_id = self.session_id_label();
                let mut shared = self
                    .team_context
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let mut context = shared.clone();
                let message = team::delete(&store, &mut context, &mut tasks, &session_id)?;
                *shared = context;
                Ok(message)
            }
            SEND_MESSAGE_TOOL_NAME => {
                // `SendMessageTool.ts:790-885`'s in-process-subagent route runs
                // before the teammate mailbox. A plain name, a broadcast, or an
                // agent that is still running falls through unchanged.
                if let Some(result) = self.try_resume_in_process_agent(call) {
                    return Ok(result.content);
                }
                let store = self.team_store()?;
                let identity = self.team_identity.clone();
                let context = self.team_context();
                team::send_message(&store, &context, &identity, &call.input)
            }
            CONFIG_TOOL_NAME => {
                let store = self.config_store()?;
                let outcome =
                    config_tool::execute(&store, self.config_validator.as_deref(), &call.input)?;
                let result = outcome.tool_result(&call.id);
                if result.is_error {
                    // Legacy sets `is_error: true` on the failed Config result,
                    // so the dispatcher must not mark it successful.
                    bail!("{}", result.content);
                }
                Ok(result.content)
            }
            ENTER_WORKTREE_TOOL_NAME => {
                // Legacy's fallback is `getPlanSlug()`, a word slug. A
                // timestamped default keeps the generated name unique without
                // depending on the plan-directory owner.
                let fallback = format!("session-{}", task_store::now_millis());
                let message = worktree_session::enter(
                    &mut self.workspace,
                    &mut self.worktree,
                    &call.input,
                    &fallback,
                )?;
                // `saveWorktreeState(worktreeSession)` (`:97`): only a
                // successful enter writes the record.
                self.worktree_change = self
                    .worktree
                    .clone()
                    .map(worktree_session::WorktreeStateChange::Entered);
                Ok(message)
            }
            EXIT_WORKTREE_TOOL_NAME => {
                // `exit` clears `self.worktree` before returning, so the
                // record the session left is taken first. It only clears on
                // success — every refusal `bail!`s before mutating.
                let previous = self.worktree.clone();
                let message =
                    worktree_session::exit(&mut self.workspace, &mut self.worktree, &call.input)?;
                // `saveWorktreeState(null)` (`ExitWorktreeTool.ts:142`).
                self.worktree_change =
                    previous.map(|record| worktree_session::WorktreeStateChange::Exited {
                        original_cwd: record.original_cwd,
                    });
                Ok(message)
            }
            lsp_tool::LSP_TOOL_NAME => {
                let root = self.workspace.root().to_path_buf();
                match self.lsp_pool.as_ref() {
                    Some(shared) => {
                        let mut pool = shared
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        lsp_tool::execute_from_process(Some(&mut *pool), &call.input, &root)
                    }
                    None => lsp_tool::execute_from_process(None, &call.input, &root),
                }
            }
            // `ToolSearchTool.call` (`ToolSearchTool.ts:328-434`): the search
            // runs over this session's own advertised pool. The host layers
            // (`main.rs`, `subagent_runner.rs`) intercept the call first to
            // convert the matches into `tool_reference` blocks; direct
            // `LocalTools` callers get the same search as result text — the
            // `map_tool_result_to_block` seam documented in `tool_search.rs`
            // stays with the host, exactly as it does on those paths.
            tool_search::TOOL_SEARCH_TOOL_NAME => self.execute_tool_search(call),
            // `src/tools.ts:29-35`: the trio is a `feature('AGENT_TRIGGERS')`
            // spread, so it is dispatchable exactly when the gate holds. The gate
            // is re-checked here and not only at advertisement time, because a
            // transcript recorded while it was on can arrive after it flips off
            // (`CLAUDE_CODE_DISABLE_CRON` is a live kill switch, `prompt.ts:38`):
            // a disabled tool must be neither advertised nor runnable.
            //
            // Constants, not identifiers: a bare `CRON_CREATE_TOOL_NAME` in a
            // pattern binds a new variable and matches everything (`E0408`), so
            // the arms spell the names out. They cannot drift from `cron.rs`
            // because `cron::input_fields` is the single table for the schemas and
            // `cron::append_advertised` the single source for the definitions; a
            // rename there reddens `the_cron_append_moves_the_count_by_exactly_three`.
            "CronCreate" | "CronDelete" | "CronList" if cron::cron_enabled() => {
                let mut store = cron::CronStore::for_root(self.workspace.root());
                match name {
                    "CronCreate" => {
                        let context = cron::CronContext {
                            durable_enabled: cron::durable_cron_enabled(),
                            agent_id: self.teammate_agent_id(),
                            now_ms: cron::now_millis(),
                            zone: None,
                        };
                        Ok(cron::create(&mut store, &call.input, &context)?.message)
                    }
                    "CronDelete" => Ok(cron::delete(
                        &mut store,
                        &call.input,
                        self.teammate_agent_id().as_deref(),
                    )?
                    .message),
                    _ => {
                        Ok(cron::list_scoped(&store, self.teammate_agent_id().as_deref())?.message)
                    }
                }
            }
            other => bail!("tool {other} is unavailable"),
        }
    }

    fn try_execute_network(
        &self,
        call: &ToolCall,
        cancelled: &impl Fn() -> bool,
    ) -> Result<String> {
        // WebFetch/WebSearch run on blocking HTTP clients with no cancel
        // API: without a worker thread, Esc (or a subagent tool timeout,
        // which flips the same cancelled flag) cannot take effect until
        // the 60s/30s client timeout expires. Run the call on a detached
        // worker and poll the flag at frame cadence; on cancel the worker
        // is abandoned to its own client timeout and its result dropped.
        if cancelled() {
            bail!("tool execution cancelled");
        }
        let (tx, rx) = std::sync::mpsc::channel::<Result<String>>();
        let input = call.input.clone();
        let spawned = match call.name.as_str() {
            "WebFetch" => {
                let fetcher = self.fetcher.clone();
                std::thread::Builder::new()
                    .name("codeness-web-fetch".into())
                    .spawn(move || {
                        let _ = tx.send(fetcher.execute(&input));
                    })
            }
            "WebSearch" => {
                let backend = self.search.clone();
                std::thread::Builder::new()
                    .name("codeness-web-search".into())
                    .spawn(move || {
                        let _ = tx.send(web_search::execute(backend.as_ref(), &input));
                    })
            }
            other => bail!("tool {other} is unavailable"),
        };
        match spawned {
            Err(error) => bail!("failed to start network tool worker: {error}"),
            Ok(_) => {}
        }
        loop {
            match rx.recv_timeout(std::time::Duration::from_millis(25)) {
                Ok(result) => return result,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if cancelled() {
                        bail!("tool execution cancelled");
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    bail!("network tool worker exited without a result");
                }
            }
        }
    }

    /// `ToolSearchTool.call` over this executor's advertised pool.
    ///
    /// Legacy scores `options.tools` filtered by `isDeferredTool`
    /// (`prompt.ts:62-108`): MCP tools defer, `shouldDefer` tools defer, and
    /// `ToolSearch` itself never does (`prompt.ts:71`). This executor knows
    /// only names ([`LocalTools::advertised_tool_names`]) plus its own
    /// definitions, so the deferral verdict is derived from those:
    ///
    /// * a local definition's `defer_loading` (today only `LSP`, whose
    ///   `SHOULD_DEFER` is `true`);
    /// * an `mcp__` name with no local definition — an MCP tool, deferred
    ///   by the same rule the MCP layer applies;
    /// * anything else is already-loaded and searchable only by `select:`.
    ///
    /// Descriptions and `searchHint`s come from the local definitions; an MCP
    /// name carries none here, so it scores on its name parts alone — the
    /// scoring fallback `search_tools_with_keywords` already implements.
    /// Pending MCP servers are the host's `appState` fact and stay empty here.
    fn execute_tool_search(&self, call: &ToolCall) -> Result<String> {
        let mut local_definitions = definitions();
        local_definitions.push(lsp_tool::definition());
        // The cron trio is appended to the advertised set AFTER `definitions()`
        // by `cron::append_advertised` (`main.rs`), so it is absent from the
        // base table above. Without this lookup every cron name fell through
        // the `definition == None` arm: empty description, `deferred == false`,
        // and therefore invisible to keyword search even though the tool
        // declares `shouldDefer: true`. Selecting one by exact name still
        // worked, which is what hid the gap.
        local_definitions.extend(cron::advertised_definitions());
        let mut pool: Vec<tool_search::SearchableTool> = Vec::new();
        for name in self.advertised_tool_names() {
            if name == tool_search::TOOL_SEARCH_TOOL_NAME {
                continue;
            }
            let definition = local_definitions
                .iter()
                .find(|definition| definition.name == name);
            let deferred = match definition {
                Some(definition) => definition.defer_loading,
                None => name.starts_with("mcp__"),
            };
            let searchable = match definition {
                Some(definition) => searchable_tool(definition, deferred),
                None => {
                    tool_search::SearchableTool::new(name, String::new()).with_deferred(deferred)
                }
            };
            pool.push(searchable);
        }
        let deferred: Vec<&tool_search::SearchableTool> =
            pool.iter().filter(|tool| tool.deferred).collect();
        tool_search::execute(&call.input, &pool, &deferred, &[])
            .map_err(|error| anyhow::Error::msg(error))
    }

    // --- session state accessors -------------------------------------------

    pub fn todos(&self) -> &[TodoItem] {
        self.todos.items()
    }

    pub fn todo_store_mut(&mut self) -> &mut TodoStore {
        &mut self.todos
    }

    pub fn plan_state(&self) -> &PlanModeState {
        &self.plan
    }

    pub fn plan_state_mut(&mut self) -> &mut PlanModeState {
        &mut self.plan
    }

    /// The permission mode implied by the current plan-mode state. Callers
    /// should mirror it onto `Permissions` with `Permissions::apply_mode`.
    pub fn plan_mode(&self) -> PermissionMode {
        self.plan.mode()
    }

    pub fn set_question_responder(&mut self, responder: Arc<dyn QuestionResponder>) {
        self.responder = Some(responder);
    }

    pub fn clear_question_responder(&mut self) {
        self.responder = None;
    }

    pub fn set_preview_format(&mut self, format: PreviewFormat) {
        self.preview_format = format;
    }

    pub fn set_plan_interview_phase(&mut self, enabled: bool) {
        self.plan_interview_phase = enabled;
    }

    pub fn set_has_task_tool(&mut self, enabled: bool) {
        self.has_task_tool = enabled;
    }

    pub fn set_verification_nudge(&mut self, enabled: bool) {
        self.todos.set_verification_nudge(enabled);
    }

    pub fn skill_sources(&self) -> &SkillSources {
        &self.skills
    }

    pub fn skill_sources_mut(&mut self) -> &mut SkillSources {
        &mut self.skills
    }

    /// The most recent skill invocation, so the caller can inject the expanded
    /// prompt into the conversation.
    pub fn last_skill_invocation(&self) -> Option<&SkillInvocation> {
        self.last_skill.as_ref()
    }

    pub fn take_last_skill_invocation(&mut self) -> Option<SkillInvocation> {
        self.last_skill.take()
    }

    /// Drain the `isMeta` user messages the last tool batch produced.
    ///
    /// Each element is the content array of one message. Legacy's `newMessages`
    /// are separate user turns pushed AFTER the tool-results message
    /// (`toolExecution.ts:1566-1570`), never result text: the image arm's
    /// `[Image: …]` coordinate note (`FileReadTool.ts:879-890`) is a one-text
    /// array, and the two PDF arms deliver image / document blocks this way.
    /// Same shape as [`LocalTools::take_last_skill_invocation`] because it is the
    /// same side channel — the tool hands the value out beside its `String`
    /// result and the loop turns it into turns.
    pub fn take_meta_notes(&mut self) -> Vec<Vec<crate::api::ContentBlock>> {
        std::mem::take(&mut self.pending_meta_notes)
    }

    /// Drain the worktree record the last call wrote, if any.
    pub fn take_worktree_change(&mut self) -> Option<worktree_session::WorktreeStateChange> {
        self.worktree_change.take()
    }

    pub fn web_config(&self) -> &WebConfig {
        self.fetcher.config()
    }

    pub fn set_lsp_pool(&mut self, pool: lsp_tool::LspServerPool) {
        self.lsp_pool = Some(Arc::new(Mutex::new(pool)));
    }

    /// Stop every running language server through the protocol and clear the
    /// pool, bounding each `shutdown` handshake.
    ///
    /// Legacy runs `shutdownLspServerManager()` from its cleanup registry
    /// (`src/entrypoints/init.ts:189`) and shuts the old manager down
    /// fire-and-forget during a plugin reload (`manager.ts:250-256`); both
    /// callers pass [`lsp_tool::DEFAULT_SHUTDOWN_DEADLINE`] so a wedged server
    /// cannot pin the CLI. Errors are the aggregate legacy logs and never decide
    /// an exit code.
    pub fn shutdown_lsp_pool(&self, deadline: std::time::Duration) -> Result<()> {
        let Some(shared) = self.lsp_pool.as_ref() else {
            return Ok(());
        };
        let mut pool = shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        pool.shutdown_with_deadline(Some(deadline))
    }

    pub fn is_lsp_connected(&self) -> bool {
        self.lsp_pool.as_ref().is_some_and(|shared| {
            shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_lsp_connected()
        })
    }

    /// The live pool handle, so the session owner can shut the old pool down
    /// before a rebuild replaces it (legacy `reinitializeLspServerManager`'s
    /// best-effort shutdown, `src/services/lsp/manager.ts:250-256`).
    pub fn lsp_pool_handle(&self) -> Option<Arc<Mutex<lsp_tool::LspServerPool>>> {
        self.lsp_pool.clone()
    }

    pub fn set_prompt_processor(&mut self, processor: Arc<dyn PromptProcessor>) {
        self.fetcher.set_prompt_processor(processor);
    }

    pub fn set_domain_gate(&mut self, gate: Arc<dyn DomainGate>) {
        let fetcher = self.fetcher.clone();
        self.fetcher = fetcher.with_gate(gate);
    }

    pub fn set_search_backend(&mut self, backend: Arc<dyn SearchBackend>) {
        self.search = backend;
    }

    pub fn clear_web_cache(&self) {
        self.fetcher.clear_cache();
    }
}

/// The home for CodeNess's own file-backed session state:
/// `CODENESS_CONFIG_DIR`, else `~/.codeness`.
///
/// Deliberately *not* the legacy `CLAUDE_CONFIG_DIR`/`~/.doge`: the Rust CLI
/// keeps its task lists, teams and `Config` keys separate from the TypeScript
/// fork's, so an old `~/.doge/tasks` is never picked up implicitly.
fn default_config_home() -> Result<PathBuf> {
    match std::env::var_os("CODENESS_CONFIG_DIR") {
        Some(value) if !value.is_empty() => Ok(PathBuf::from(value)),
        _ => crate::config::home_dir()
            .context("cannot locate the home directory; set CODENESS_CONFIG_DIR")
            .map(|home| home.join(".codeness")),
    }
}

/// The path-lock registry lives with the workspace helpers; the tool modules
/// share that single implementation.
#[cfg(test)]
fn definition_named(name: &str) -> Option<ToolDefinition> {
    definitions().into_iter().find(|tool| tool.name == name)
}

/// r119-7 orphan-registration audit (measured triage; see .lane/REPORT.md).
///
/// These tables record, per orphaned module, the legacy consumer status that
/// decided its classification. Measurement (this round, at HEAD 15b557d):
/// * `bash_sandbox_gate.rs` (1,199 lines) — a complete port of
///   `src/tools/BashTool/shouldUseSandbox.ts`, with zero `mod` declarations
///   and zero production callers. Legacy consumers: `src/utils/Shell.ts:171`,
///   `BashTool.tsx:896`, `bashPermissions.ts:1834`,
///   `permissions.ts:1098,1193`, `BashPermissionRequest.tsx:276`. Class (b)
///   legacy-gated park: now registered in `mod`, deliberately NOT in
///   `definitions()`; wiring the `useSandbox` call sites is a follow-up lane.
/// * `powershell_readonly_corpus.rs` — actually registered, via a `#[path]`
///   self-registration in `powershell_ast.rs:1535` (test-only differential
///   corpus). Class (c) wire candidate with an existing #[path] wire; the
///   canonical `tools/mod.rs` home is documented there, not this round.
/// * `brief_tool`, `discover_skills`, `send_user_file`, `sleep_tool`,
///   `tungsten` — measured again in r120-orphans: the files DO exist now (they
///   were delivered after 15b557d) and each is registered as a park at the top
///   of this file, with its gate's `file:line` quoted there. The gates are still
///   off in this build (`PROACTIVE`, `KAIROS`, `KAIROS_BRIEF`,
///   `EXPERIMENTAL_SKILL_SEARCH` all FALSE by probe; `USER_TYPE` unset and
///   `TungstenTool.isEnabled()` a literal `false`), so the classification stands
///   and the earlier "NOTHING in the tree" wording is superseded, not the verdict.
pub mod orphan_audit {
    /// Files present at HEAD with no `mod` declaration in `tools/mod.rs` and
    /// no non-marker caller, by classification.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub const LEGACY_GATED_PARK: &[&str] = &["bash_sandbox_gate"];
    /// Registered via `#[path]` elsewhere; recorded, not re-registered.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub const WIRED_VIA_PATH: &[&str] = &["powershell_readonly_corpus"];
    /// No file in the tree at all; gated off in legacy (`src/tools.ts`).
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub const NO_LEGACY_CONSUMER: &[&str] = &[
        "brief_tool",
        "discover_skills",
        "send_user_file",
        "sleep_tool",
        "tungsten",
    ];
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The text-arm Read result as `execute` now returns it: the numbered body
    /// plus legacy's 340-byte cyber-risk reminder on a non-exempt model
    /// (`FileReadTool.ts:698-702,729-739`). Computed through the same gate the
    /// executor uses so an operator model env cannot make the expectation
    /// disagree with the run.
    fn expected_read(text: &str) -> String {
        let mut output = text.to_owned();
        if super::file_tools::file_read_mitigation_included(
            super::file_tools::mitigation_model().as_deref(),
        ) {
            output.push_str(super::file_tools::CYBER_RISK_MITIGATION_REMINDER);
        }
        output
    }
    use serde_json::json;
    use std::fs;

    fn call(id: &str, name: &str, input: Value) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: name.into(),
            input,
        }
    }

    fn tools() -> (tempfile::TempDir, LocalTools) {
        let dir = tempfile::tempdir().unwrap();
        let tools = LocalTools::new(dir.path()).unwrap();
        (dir, tools)
    }

    mod tool_execution_helpers {
        use super::*;

        /// `classifyToolError` (`toolExecution.ts:150-171`): errno codes win
        /// over the generic name, a telemetry-safe error contributes its own
        /// capped message, and a value that is not an error is `UnknownError`.
        #[test]
        fn classify_tool_error_follows_the_legacy_cascade() {
            let not_found =
                anyhow::Error::new(std::io::Error::new(std::io::ErrorKind::NotFound, "missing"));
            assert_eq!(classify_tool_error(Some(&not_found)), "Error:ENOENT");
            let denied = anyhow::Error::new(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "denied",
            ));
            assert_eq!(classify_tool_error(Some(&denied)), "Error:EACCES");
            let plain = anyhow::anyhow!("tool failed");
            assert_eq!(classify_tool_error(Some(&plain)), "Error");
            assert_eq!(classify_tool_error(None), "UnknownError");
            let safe = anyhow::Error::new(synthetic_output::SyntheticOutputError {
                message: "full message".to_owned(),
                telemetry_message: "s".repeat(240),
            });
            let classified = classify_tool_error(Some(&safe));
            assert_eq!(classified.chars().count(), 200);
            assert_eq!(classified, "s".repeat(200));
        }

        /// `buildSchemaNotSentHint` (`toolExecution.ts:578-597`): every gate
        /// must be open, and the hint names the exact `select:` query.
        #[test]
        fn schema_not_sent_hint_requires_every_legacy_gate() {
            let discovered = |names: &[&str]| {
                names
                    .iter()
                    .map(|name| (*name).to_owned())
                    .collect::<std::collections::HashSet<String>>()
            };
            let available = [tool_search::TOOL_SEARCH_TOOL_NAME];
            assert_eq!(
                build_schema_not_sent_hint(
                    "mcp__slack__send",
                    true,
                    false,
                    &available,
                    &discovered(&[]),
                ),
                None
            );
            assert_eq!(
                build_schema_not_sent_hint("mcp__slack__send", true, true, &[], &discovered(&[])),
                None
            );
            assert_eq!(
                build_schema_not_sent_hint("Read", false, true, &available, &discovered(&[]),),
                None
            );
            assert_eq!(
                build_schema_not_sent_hint(
                    "mcp__slack__send",
                    true,
                    true,
                    &available,
                    &discovered(&["mcp__slack__send"]),
                ),
                None
            );
            let hint = build_schema_not_sent_hint(
                "mcp__slack__send",
                true,
                true,
                &available,
                &discovered(&[]),
            )
            .expect("every gate is open");
            assert!(hint.starts_with("\n\nThis tool's schema was not sent to the API"));
            assert!(hint.contains(
                "call ToolSearch with query \"select:mcp__slack__send\", then retry this call."
            ));
        }

        #[test]
        fn hook_timing_threshold_matches_legacy() {
            assert_eq!(HOOK_TIMING_DISPLAY_THRESHOLD_MS, 500);
        }
    }

    /// `src/utils/toolPool.ts` — the pool merge and coordinator filter.
    mod tool_pool {
        use super::*;

        fn definition(name: &str, description: &str) -> ToolDefinition {
            ToolDefinition::new(name, description, json!({"type": "object"}))
        }

        fn names(tools: &[ToolDefinition]) -> Vec<&str> {
            tools.iter().map(|tool| tool.name.as_str()).collect()
        }

        #[test]
        fn pr_activity_subscription_matches_the_legacy_suffixes() {
            assert!(is_pr_activity_subscription_tool(
                "mcp__github__subscribe_pr_activity"
            ));
            assert!(is_pr_activity_subscription_tool(
                "mcp__github__unsubscribe_pr_activity"
            ));
            assert!(is_pr_activity_subscription_tool("subscribe_pr_activity"));
            assert!(!is_pr_activity_subscription_tool(
                "mcp__github__subscribe_pr_activity_extra"
            ));
            assert!(!is_pr_activity_subscription_tool(
                "mcp__github__Subscribe_PR_Activity"
            ));
            assert!(!is_pr_activity_subscription_tool("Read"));
        }

        #[test]
        fn coordinator_filter_keeps_the_allowlist_and_pr_activity_tools() {
            let tools = vec![
                definition(AGENT_TOOL_NAME, ""),
                definition("Read", ""),
                definition(TASK_STOP_TOOL_NAME, ""),
                definition(SEND_MESSAGE_TOOL_NAME, ""),
                definition(synthetic_output::SYNTHETIC_OUTPUT_TOOL_NAME, ""),
                definition("mcp__github__subscribe_pr_activity", ""),
                definition("mcp__github__list_pull_requests", ""),
                definition("Bash", ""),
            ];
            assert_eq!(
                names(&apply_coordinator_tool_filter(tools)),
                [
                    AGENT_TOOL_NAME,
                    TASK_STOP_TOOL_NAME,
                    SEND_MESSAGE_TOOL_NAME,
                    synthetic_output::SYNTHETIC_OUTPUT_TOOL_NAME,
                    "mcp__github__subscribe_pr_activity",
                ]
            );
        }

        #[test]
        fn merge_keeps_initial_on_duplicates_and_partitions_builtins_before_mcp() {
            let initial = vec![
                definition("Bash", "initial"),
                definition("mcp__z__b", ""),
                definition("Read", ""),
            ];
            let assembled = vec![
                definition("Bash", "assembled"),
                definition(AGENT_TOOL_NAME, ""),
                definition("mcp__a__a", ""),
                definition("mcp__z__b", ""),
            ];
            let merged = merge_and_filter_tools(initial, assembled, false);
            assert_eq!(
                names(&merged),
                [AGENT_TOOL_NAME, "Bash", "Read", "mcp__a__a", "mcp__z__b"]
            );
            assert_eq!(merged[1].description, "initial");
        }

        #[test]
        fn merge_applies_the_coordinator_filter_only_when_the_gate_is_on() {
            let initial = vec![definition("Read", ""), definition(AGENT_TOOL_NAME, "")];
            let assembled = vec![
                definition("mcp__github__subscribe_pr_activity", ""),
                definition("Bash", ""),
            ];
            assert_eq!(
                names(&merge_and_filter_tools(
                    initial.clone(),
                    assembled.clone(),
                    false
                )),
                [
                    AGENT_TOOL_NAME,
                    "Bash",
                    "Read",
                    "mcp__github__subscribe_pr_activity"
                ]
            );
            assert_eq!(
                names(&merge_and_filter_tools(initial, assembled, true)),
                [AGENT_TOOL_NAME, "mcp__github__subscribe_pr_activity"]
            );
        }

        #[test]
        fn local_tools_advertised_pool_uses_the_merge_assembly() {
            let (_dir, mut tools) = tools();
            tools.set_advertised_tool_pool(
                vec![definition("Read", "")],
                vec![
                    definition(AGENT_TOOL_NAME, ""),
                    definition("mcp__github__subscribe_pr_activity", ""),
                    definition("Bash", ""),
                ],
                true,
            );
            assert_eq!(
                tools.advertised_tool_names(),
                [AGENT_TOOL_NAME, "mcp__github__subscribe_pr_activity"]
            );
        }
    }

    /// The general result offload at the execution boundary
    /// (`toolResultStorage.ts:205-226`, wired from
    /// `toolExecution.ts:1403-1415`): an over-cap built-in result is written
    /// into the bound `tool-results` directory and the caller receives the
    /// `<persisted-output>` preview.
    #[test]
    fn execute_persists_an_over_cap_result_into_the_bound_tool_results_dir() {
        let root = tempfile::tempdir().unwrap();
        let results = tempfile::tempdir().unwrap();
        let filler = "n".repeat(200);
        let mut body = String::new();
        // 200 lines × ~210 chars ≈ 42KB: above Grep's 20k offload cap, below the
        // 64KB per-stream capture limit (`STREAM_LIMIT`, `shell_tools.rs:38`),
        // so the persisted file is the complete 200-line result.
        for index in 0..200 {
            body.push_str(&format!("needle-{index} {filler}\n"));
        }
        fs::write(root.path().join("matches.txt"), &body).unwrap();
        let mut tools = LocalTools::new(root.path()).unwrap();
        tools.set_tool_results_dir(results.path());

        let result = tools.execute(&call(
            "toolu_grep_big",
            "Grep",
            json!({"pattern": "needle-", "output_mode": "content", "head_limit": 250, "-n": false}),
        ));

        assert!(!result.is_error, "{}", result.content);
        assert!(
            result.content.starts_with(crate::mcp::PERSISTED_OUTPUT_TAG),
            "{}",
            result.content
        );
        assert!(
            result.content.contains("Full output saved to:"),
            "{result:?}"
        );
        let saved = results.path().join("toolu_grep_big.txt");
        let saved_text = fs::read_to_string(&saved).expect("persisted grep result");
        assert!(
            saved_text.contains("needle-199"),
            "the whole result is saved"
        );
        assert!(saved_text.len() > 20_000, "the fixture must cross the cap");
    }

    /// Exactly 40 000 bytes from a POSIX shell, above the 30 000 default
    /// `getMaxOutputLength()`; the loop keeps the fixture independent of
    /// `seq`/`yes` being installed in the discovered shell.
    fn big_bash_output_command() -> &'static str {
        "i=0; while [ $i -lt 1000 ]; do printf '0123456789012345678901234567890123456789'; i=$((i+1)); done"
    }

    fn saved_output_path(content: &str) -> std::path::PathBuf {
        let path = content
            .lines()
            .find_map(|line| {
                line.split_once("Full output saved to: ")
                    .map(|(_, path)| path)
            })
            .unwrap_or_else(|| panic!("no persisted-output path in {content}"));
        std::path::PathBuf::from(path.trim_end())
    }

    /// `BashTool.tsx:733-751`: an over-`getMaxOutputLength()` output file is
    /// copied to `tool-results/<generateTaskId('local_bash')>.txt` and the tool
    /// content becomes the persisted preview. The generic 30 000-char offload
    /// must not fire a second time (that would write a `<tool_use_id>.txt`).
    #[test]
    fn bash_over_threshold_copies_the_output_file_and_returns_the_preview() {
        let _guard = crate::tools::background_tasks::env_test_lock();
        unsafe { std::env::remove_var("BASH_MAX_OUTPUT_LENGTH") };
        let root = tempfile::tempdir().unwrap();
        let results = tempfile::tempdir().unwrap();
        let mut tools = LocalTools::new(root.path()).unwrap();
        tools.set_tool_results_dir(results.path());

        let result = tools.execute(&call(
            "toolu_bash_shell_big",
            "Bash",
            json!({"command": big_bash_output_command()}),
        ));

        assert!(!result.is_error, "{}", result.content);
        assert!(
            result.content.starts_with(crate::mcp::PERSISTED_OUTPUT_TAG),
            "{}",
            result.content
        );
        assert!(
            result.content.contains("Output too large (39.1KB)"),
            "{}",
            result.content
        );
        assert!(
            result.content.contains("Preview (first and last 2KB):"),
            "{}",
            result.content
        );
        let saved = saved_output_path(&result.content);
        assert_eq!(
            saved.parent().unwrap(),
            results.path(),
            "the copy lands in the bound tool-results dir"
        );
        let name = saved.file_name().unwrap().to_str().unwrap();
        assert!(
            name.len() == 13 && name.starts_with('b') && name.ends_with(".txt"),
            "legacy names the copy <generateTaskId('local_bash')>.txt: {name}"
        );
        assert_eq!(
            fs::read(&saved).unwrap().len(),
            40_000,
            "the full output, not the 30 000-byte inline prefix"
        );
        assert_eq!(
            fs::read_dir(results.path()).unwrap().count(),
            1,
            "the .output sink is removed and the generic offload wrote nothing"
        );
    }

    /// `TaskOutput.getStdout` -> `outputFileRedundant`: an output that fits the
    /// inline budget is returned exactly as before and leaves no file.
    #[test]
    fn bash_under_threshold_keeps_the_inline_result_and_writes_no_file() {
        let _guard = crate::tools::background_tasks::env_test_lock();
        unsafe { std::env::remove_var("BASH_MAX_OUTPUT_LENGTH") };
        let root = tempfile::tempdir().unwrap();
        let results = tempfile::tempdir().unwrap();
        let mut tools = LocalTools::new(root.path()).unwrap();
        tools.set_tool_results_dir(results.path());

        let result = tools.execute(&call(
            "toolu_bash_shell_small",
            "Bash",
            json!({"command": "printf 'small-marker\\n'"}),
        ));

        assert!(!result.is_error, "{}", result.content);
        assert_eq!(result.content, "small-marker");
        assert_eq!(fs::read_dir(results.path()).unwrap().count(), 0);
    }

    /// r11-bash-surface: legacy's `data` (`BashTool.tsx:803-816`) rides on the
    /// result beside the unchanged text. The exact-text assertion repeats
    /// `bash_under_threshold_keeps_the_inline_result_and_writes_no_file` on
    /// purpose: adding the payload must not touch the model-facing bytes.
    #[test]
    fn bash_result_carries_the_legacy_data_payload_and_the_same_text() {
        let _guard = crate::tools::background_tasks::env_test_lock();
        unsafe { std::env::remove_var("BASH_MAX_OUTPUT_LENGTH") };
        let root = tempfile::tempdir().unwrap();
        let results = tempfile::tempdir().unwrap();
        let mut tools = LocalTools::new(root.path()).unwrap();
        tools.set_tool_results_dir(results.path());

        let result = tools.execute(&call(
            "toolu_bash_data",
            "Bash",
            json!({"command": "printf 'data-marker\\n'"}),
        ));

        assert!(!result.is_error, "{}", result.content);
        assert_eq!(result.content, "data-marker");
        let data = result
            .data
            .as_ref()
            .expect("a completed Bash call carries legacy's Out");
        assert_eq!(
            data["stdout"].as_str().unwrap().trim_end(),
            "data-marker",
            "{data}"
        );
        assert_eq!(data["stderr"], "");
        assert_eq!(data["interrupted"], false);
        assert_eq!(data["noOutputExpected"], false);
        for absent in [
            "returnCodeInterpretation",
            "backgroundTaskId",
            "backgroundedByUser",
            "assistantAutoBackgrounded",
            "persistedOutputPath",
            "persistedOutputSize",
        ] {
            assert_eq!(
                data.get(absent),
                None,
                "{absent} must be dropped, exactly as legacy's undefined is: {data}"
            );
        }
        // A renderer contract, not wire content: serde must not emit it.
        assert_eq!(serde_json::to_value(&result).unwrap().get("data"), None);
    }

    /// `BashTool.tsx:809`: a silent command carries `noOutputExpected`, which
    /// `BashToolResultMessage.tsx:156` turns into the "Done" row. The text is
    /// still the empty-content marker the offload already applied.
    #[test]
    fn bash_result_data_marks_a_silent_command() {
        let _guard = crate::tools::background_tasks::env_test_lock();
        unsafe { std::env::remove_var("BASH_MAX_OUTPUT_LENGTH") };
        let root = tempfile::tempdir().unwrap();
        let mut tools = LocalTools::new(root.path()).unwrap();

        let result = tools.execute(&call(
            "toolu_bash_silent",
            "Bash",
            json!({"command": "mkdir -p silent-dir"}),
        ));

        assert!(!result.is_error, "{}", result.content);
        assert_eq!(result.content, "(Bash completed with no output)");
        let data = result
            .data
            .as_ref()
            .expect("a completed Bash call carries legacy's Out");
        assert_eq!(data["stdout"], "");
        assert_eq!(data["stderr"], "");
        assert_eq!(data["noOutputExpected"], true);
        assert_eq!(data["interrupted"], false);
        assert_eq!(data.get("returnCodeInterpretation"), None);
    }

    /// Legacy builds `Out` only after the `ShellError` throw, so a failed shell
    /// call has no `data` at all — not an empty object
    /// (`BashTool.tsx:599-617`).
    #[test]
    fn failed_bash_call_has_no_data_payload() {
        let _guard = crate::tools::background_tasks::env_test_lock();
        unsafe { std::env::remove_var("BASH_MAX_OUTPUT_LENGTH") };
        let root = tempfile::tempdir().unwrap();
        let mut tools = LocalTools::new(root.path()).unwrap();

        let result = tools.execute(&call(
            "toolu_bash_data_fail",
            "Bash",
            json!({"command": "exit 3"}),
        ));

        assert!(result.is_error, "{}", result.content);
        assert!(result.content.contains("Exit code 3"), "{}", result.content);
        assert_eq!(result.data, None);
    }

    /// The other shell tool produces the same payload
    /// (`PowerShellTool.tsx:410-427`, `:599-614`). Legacy's PowerShell `Out`
    /// has no `noOutputExpected` selector, and the shared schema field reports
    /// it as `false` here.
    #[cfg(windows)]
    #[test]
    fn powershell_result_carries_the_legacy_data_payload() {
        let (_root, mut tools) = tools();

        let result = tools.execute(&call(
            "toolu_ps_data",
            "PowerShell",
            json!({"command": "Write-Output 'ps-data'"}),
        ));

        assert!(!result.is_error, "{}", result.content);
        // The capture may carry the platform line terminator; compare the text.
        assert_eq!(result.content.trim(), "ps-data");
        let data = result
            .data
            .as_ref()
            .expect("a completed PowerShell call carries legacy's Out");
        assert_eq!(
            data["stdout"].as_str().unwrap().trim_end(),
            "ps-data",
            "{data}"
        );
        assert_eq!(data["interrupted"], false);
        assert_eq!(data["noOutputExpected"], false);
        assert_eq!(data.get("backgroundTaskId"), None);
    }

    #[cfg(windows)]
    #[test]
    fn powershell_over_threshold_copies_the_output_file_and_returns_the_preview() {
        let _guard = crate::tools::background_tasks::env_test_lock();
        unsafe { std::env::remove_var("BASH_MAX_OUTPUT_LENGTH") };
        let root = tempfile::tempdir().unwrap();
        let results = tempfile::tempdir().unwrap();
        let mut tools = LocalTools::new(root.path()).unwrap();
        tools.set_tool_results_dir(results.path());

        let result = tools.execute(&call(
            "toolu_ps_shell_big",
            "PowerShell",
            json!({"command": "'x' * 40000"}),
        ));

        assert!(!result.is_error, "{}", result.content);
        assert!(
            result.content.starts_with(crate::mcp::PERSISTED_OUTPUT_TAG),
            "{}",
            result.content
        );
        let saved = saved_output_path(&result.content);
        assert_eq!(saved.parent().unwrap(), results.path());
        // PowerShell appends a line terminator to the 40 000-character string.
        let saved_bytes = fs::read(&saved).unwrap();
        assert!(saved_bytes.len() >= 40_000, "{}", saved_bytes.len());
        assert_eq!(
            String::from_utf8_lossy(&saved_bytes).trim_end().len(),
            40_000
        );
        assert_eq!(fs::read_dir(results.path()).unwrap().count(), 1);
    }

    /// `processBashCommand.tsx:98-124`: `!` mode runs the shell tool directly
    /// with `dangerouslyDisableSandbox: true`, applies the per-tool offload to
    /// stdout and returns both streams.
    #[test]
    fn bang_bash_mode_runs_the_command_and_offloads_large_output() {
        let _guard = crate::tools::background_tasks::env_test_lock();
        unsafe { std::env::remove_var("BASH_MAX_OUTPUT_LENGTH") };
        let root = tempfile::tempdir().unwrap();
        let results = tempfile::tempdir().unwrap();
        let mut tools = LocalTools::new(root.path()).unwrap();
        tools.set_tool_results_dir(results.path());

        let small = tools.run_bash_mode("echo bang-probe", || false);
        assert!(!small.is_error, "{}", small.stderr);
        assert_eq!(small.stdout.trim(), "bang-probe");
        assert!(small.stderr.trim().is_empty(), "{}", small.stderr);

        let large = tools.run_bash_mode(big_bash_output_command(), || false);
        assert!(!large.is_error, "{}", large.stderr);
        assert!(
            large.stdout.starts_with(crate::mcp::PERSISTED_OUTPUT_TAG),
            "{}",
            large.stdout
        );
        assert!(saved_output_path(&large.stdout).is_file());
        assert_eq!(fs::read_dir(results.path()).unwrap().count(), 1);
    }

    #[test]
    fn bang_bash_mode_failure_reports_the_exit_code_in_stderr() {
        let (_root, mut tools) = tools();
        let failure = tools.run_bash_mode("exit 7", || false);
        assert!(failure.is_error);
        assert!(failure.stderr.contains("Exit code 7"), "{}", failure.stderr);
        assert!(failure.stdout.trim().is_empty(), "{}", failure.stdout);
    }

    #[test]
    fn bang_bash_mode_failure_keeps_stdout_in_the_merged_stderr() {
        // Legacy's `ShellError` carries the MERGED stream in `stderr` and an
        // empty `stdout`. A failing command whose explanation is on stdout
        // therefore has to survive in `stderr` — reconstructing it from the
        // stderr descriptor alone dropped it entirely.
        let (_root, mut tools) = tools();
        let failure = tools.run_bash_mode("echo stdout-explains; exit 3", || false);
        assert!(failure.is_error);
        assert!(
            failure.stdout.is_empty(),
            "legacy ShellError leaves stdout empty: {:?}",
            failure.stdout
        );
        assert!(
            failure.stderr.contains("stdout-explains"),
            "stdout text must reach the merged stderr: {:?}",
            failure.stderr
        );
        assert!(failure.stderr.contains("Exit code 3"), "{}", failure.stderr);
    }

    #[test]
    fn execute_leaves_an_under_cap_result_untouched() {
        let root = tempfile::tempdir().unwrap();
        let results = tempfile::tempdir().unwrap();
        fs::write(root.path().join("small.txt"), "needle here\n").unwrap();
        let mut tools = LocalTools::new(root.path()).unwrap();
        tools.set_tool_results_dir(results.path());

        let result = tools.execute(&call(
            "toolu_grep_small",
            "Grep",
            json!({"pattern": "needle", "output_mode": "content"}),
        ));

        // Measured on this tree: `output_mode:"content"` keeps ripgrep's
        // relative path prefix and the matching line number, even without an
        // explicit `-n` request. The earlier guess (`small.txt:needle here`)
        // was not a legacy oracle; this pins the port's actual under-cap
        // result and still proves it was not replaced by a preview.
        assert_eq!(result.content, ".\\small.txt:1:needle here");
        assert_eq!(fs::read_dir(results.path()).unwrap().count(), 0);
    }

    #[test]
    fn execute_never_offloads_read_results() {
        let root = tempfile::tempdir().unwrap();
        let results = tempfile::tempdir().unwrap();
        // 60,000 ASCII chars is ~15,000 tokens, under Read's 25,000-token cap
        // (`file_tools.rs:333`). A 200,000-char file would exceed that cap and
        // return an error, which would prove nothing about offload. 60k is
        // still above the generic 50,000-char threshold, so Read's `Never`
        // threshold is what keeps it untouched.
        fs::write(root.path().join("big.txt"), "a".repeat(60_000)).unwrap();
        let mut tools = LocalTools::new(root.path()).unwrap();
        tools.set_tool_results_dir(results.path());

        let result = tools.execute(&call(
            "toolu_read_big",
            "Read",
            json!({"file_path": root.path().join("big.txt")}),
        ));

        assert!(!result.is_error, "{}", result.content);
        assert!(!result.content.starts_with(crate::mcp::PERSISTED_OUTPUT_TAG));
        assert!(result.content.len() > 50_000);
        assert_eq!(fs::read_dir(results.path()).unwrap().count(), 0);
    }

    /// End-to-end through the production dispatcher arm, not just
    /// `ask_user::execute`: the executor answers through an installed
    /// [`QuestionResponder`] and the result is legacy's
    /// `mapToolResultToToolResultBlockParam` text
    /// (`AskUserQuestionTool.tsx:224-244`), including an annotation.
    #[test]
    fn ask_user_question_executes_through_an_installed_responder() {
        struct Fixed;

        impl QuestionResponder for Fixed {
            fn answer(&self, questions: &[Question]) -> anyhow::Result<QuestionAnswers> {
                Ok(QuestionAnswers {
                    answers: questions
                        .iter()
                        .map(|question| {
                            (question.question.clone(), question.options[0].label.clone())
                        })
                        .collect(),
                    annotations: vec![(
                        questions[0].question.clone(),
                        Annotation {
                            preview: Some("<div>ok</div>".into()),
                            notes: Some("prefer small".into()),
                        },
                    )],
                })
            }
        }

        let (_dir, mut tools) = tools();
        tools.set_question_responder(Arc::new(Fixed));
        let result = tools.execute(&call(
            "q1",
            "AskUserQuestion",
            json!({
                "questions": [{
                    "question": "Which library?",
                    "header": "Library",
                    "options": [
                        {"label": "date-fns", "description": "Small", "preview": "<div>ok</div>"},
                        {"label": "moment", "description": "Large"}
                    ]
                }]
            }),
        ));
        assert!(!result.is_error, "{}", result.content);
        assert_eq!(
            result.content,
            "User has answered your questions: \"Which library?\"=\"date-fns\" selected preview:\n<div>ok</div> user notes: prefer small. You can now continue with the user's answers in mind."
        );
    }

    /// The same executor without a responder keeps the headless contract: a
    /// tool error, not an empty answer.
    #[test]
    fn ask_user_question_without_a_responder_still_reports_the_missing_source() {
        let (_dir, mut tools) = tools();
        let result = tools.execute(&call(
            "q1",
            "AskUserQuestion",
            json!({
                "questions": [{
                    "question": "Which library?",
                    "header": "Library",
                    "options": [
                        {"label": "date-fns", "description": "Small"},
                        {"label": "moment", "description": "Large"}
                    ]
                }]
            }),
        ));
        assert!(result.is_error);
        assert!(
            result
                .content
                .contains("requires an interactive answer source"),
            "{}",
            result.content
        );
    }

    /// `LocalTools::build` must hand the session's WebFetch verdicts to the
    /// production `WebFetcher`: with the preflight skipped and the upgrade off,
    /// a plaintext loopback page is fetched directly. If either flag were
    /// ignored this would reach `api.anthropic.com` (preflight) or try TLS
    /// against a plaintext socket (upgrade) and fail.
    #[test]
    fn web_settings_drive_the_production_fetcher_construction() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 2048];
            let read = socket.read(&mut buffer).unwrap();
            assert!(read > 0, "the page request never arrived");
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 15\r\nConnection: close\r\n\r\nwebfetch-wired!",
                )
                .unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let mut tools = LocalTools::new_with_web_settings_allowing_private(
            dir.path(),
            &[],
            None,
            WebSettings {
                skip_preflight: true,
                upgrade_http_to_https: false,
            },
        )
        .unwrap();
        let result = tools.execute(&call(
            "webfetch_settings",
            "WebFetch",
            json!({"url": format!("http://{address}/page"), "prompt": "p"}),
        ));
        assert!(!result.is_error, "{}", result.content);
        assert_eq!(result.content, "webfetch-wired!");
        server.join().unwrap();
    }

    #[test]
    fn definitions_expose_optional_ranges_and_replace_all() {
        let definitions = definitions_for_tools();
        assert_eq!(definitions.len(), 28);
        let read = definitions.iter().find(|tool| tool.name == "Read").unwrap();
        assert_eq!(read.input_schema["properties"]["offset"]["type"], "integer");
        assert_eq!(read.input_schema["properties"]["pages"]["type"], "string");
        // `offset` is `int().nonnegative()` and `limit` is `int().positive()` in
        // legacy (`FileReadTool.ts:230`, `:233`), so the advertised minimums
        // differ. Pinned because a single `positive_usize` executor used to cover
        // both and made legal `offset: 0` an error.
        assert_eq!(
            read.input_schema["properties"]["offset"]["minimum"],
            serde_json::json!(0),
            "Read offset must advertise non-negative, per legacy's wire schema"
        );
        // `limit` is `.positive()`, which `zodToJsonSchema` renders as
        // `exclusiveMinimum: 0` — the same set as `minimum: 1`, in the spelling
        // legacy sends (measured: `.tmp-r89-wire.json`).
        assert_eq!(
            read.input_schema["properties"]["limit"]["exclusiveMinimum"],
            serde_json::json!(0)
        );
        assert!(
            read.input_schema["properties"]["limit"]
                .get("minimum")
                .is_none()
        );
        let edit = definitions.iter().find(|tool| tool.name == "Edit").unwrap();
        assert_eq!(
            edit.input_schema["properties"]["replace_all"]["type"],
            "boolean"
        );
        let grep = definitions.iter().find(|tool| tool.name == "Grep").unwrap();
        for property in [
            "-A",
            "-B",
            "-C",
            "context",
            "-n",
            "-i",
            "type",
            "offset",
            "multiline",
        ] {
            assert!(
                grep.input_schema["properties"].get(property).is_some(),
                "Grep is missing {property}"
            );
        }
        // Legacy's six numeric Grep fields are all bare
        // `semanticNumber(z.number().optional())`, i.e. `{"type":"number"}` with
        // **no** `minimum`, `maximum` or `integer` narrowing. Measured in
        // `.tmp-r50l1-schema.json`; `-1`, `2.5` and `100000` all parse
        // (`.tmp-r50l1-parse.ts`).
        for property in ["-A", "-B", "-C", "context", "head_limit", "offset"] {
            let schema = &grep.input_schema["properties"][property];
            assert_eq!(
                schema["type"], "number",
                "Grep {property} must be `number`, not `integer`"
            );
            assert!(
                schema.get("minimum").is_none() && schema.get("maximum").is_none(),
                "Grep {property} must advertise no bounds: {schema}"
            );
        }
        // ExitPlanMode advertises only `allowedPrompts`: `plan` / `planFilePath`
        // are `_sdkInputSchema` extras (`ExitPlanModeV2Tool.ts:97-108`) that
        // never reach the wire schema.
        let exit_plan = definitions
            .iter()
            .find(|tool| tool.name == "ExitPlanMode")
            .unwrap();
        let advertised_exit_props = exit_plan.input_schema["properties"]
            .as_object()
            .expect("ExitPlanMode properties");
        assert_eq!(
            advertised_exit_props.keys().collect::<Vec<_>>(),
            vec!["allowedPrompts"],
            "ExitPlanMode must not advertise the SDK-only plan fields"
        );
        // AskUserQuestion item `required` includes `multiSelect` (a `.default()`
        // key renders as required through `zodToJsonSchema`).
        let ask_user = definitions
            .iter()
            .find(|tool| tool.name == "AskUserQuestion")
            .unwrap();
        assert_eq!(
            ask_user.input_schema["properties"]["questions"]["items"]["required"],
            serde_json::json!(["question", "header", "options", "multiSelect"]),
        );
        assert_eq!(
            grep.input_schema["properties"]["output_mode"]["enum"][2],
            "count"
        );
        for name in ["Bash", "PowerShell"] {
            let shell = definitions.iter().find(|tool| tool.name == name).unwrap();
            for property in [
                "timeout",
                "description",
                "run_in_background",
                "dangerouslyDisableSandbox",
            ] {
                assert!(
                    shell.input_schema["properties"].get(property).is_some(),
                    "{name} is missing {property}"
                );
            }
        }
        for name in [
            "TodoWrite",
            "WebFetch",
            "WebSearch",
            "NotebookEdit",
            "AskUserQuestion",
            "EnterPlanMode",
            "ExitPlanMode",
            "Skill",
        ] {
            assert!(
                definitions.iter().any(|tool| tool.name == name),
                "missing {name}"
            );
        }
        assert_eq!(schemas().len(), 28);
        assert_eq!(definition_named("Skill").unwrap().name, "Skill");
    }

    /// Every migrated tool must be reachable from the public list, in the order
    /// `src/tools.ts` appends them, and each one must dispatch.
    #[test]
    fn the_migrated_tools_are_registered_in_legacy_order() {
        let definitions = definitions_for_tools();
        let names: Vec<&str> = definitions
            .iter()
            .map(|definition| definition.name.as_str())
            .collect();
        // `src/tools.ts:195` — `getAllBaseTools()` opens with `AgentTool`.
        assert_eq!(names[0], "Agent", "Agent must lead the list");
        assert_eq!(
            &names[16..],
            [
                "TaskOutput",
                "TaskStop",
                "Config",
                "TaskCreate",
                "TaskGet",
                "TaskUpdate",
                "TaskList",
                "EnterWorktree",
                "ExitWorktree",
                "SendMessage",
                "TeamCreate",
                "TeamDelete",
            ]
        );
        for name in &names[16..] {
            assert!(is_builtin_tool(name), "{name} is not dispatchable");
        }
    }

    /// Wire parity for the tool SURFACE: the advertised schemas and the
    /// advertised `description` text, compared against legacy measured off the
    /// running module rather than transcribed from source.
    ///
    /// Why digests: the JSON bodies total ~30 KB and the prompt texts another
    /// ~40 KB. A literal copy of each would be a second source of truth that
    /// drifts silently; a digest fails the moment a byte moves, and the failure
    /// names the tool and the capture it came from. The capture files are the
    /// oracle; there is no committed golden here on purpose, because a golden
    /// regenerated from this table would be a tautology.
    ///
    /// Captures, all produced under bun from this `src/` on this box:
    ///
    /// * `.tmp-r89-wire.json` — `zodToJsonSchema(tool.inputSchema)` for every
    ///   `getAllBaseTools()` entry.
    /// * `.tmp-r89-gatedwire.json` — the same for the four tools
    ///   `getAllBaseTools()` does not list in this build (`Config`,
    ///   `PowerShell`, `TeamCreate`, `TeamDelete`).
    /// * `.tmp-r89-prompts.json` / `.tmp-r89-prompts2.json` — `tool.prompt()`,
    ///   the text `toolToAPISchema` sends as `description`
    ///   (`src/utils/api.ts:169-178`).
    /// * `.tmp-r89-prompts-gated.json` — the gated four's prompts.
    /// * `.tmp-r89-swarmprompts.json` — `TaskCreate`/`TaskList` with
    ///   `CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS=1`, the arms that interpolate
    ///   teammate prose.
    ///
    /// `Agent` is absent from the description table on purpose: its body is
    /// roster-dependent (`src/tools/AgentTool/prompt.ts:198-200`) and is pinned
    /// against a FIXED roster in `tests/agent_description_fixture.rs`. Its
    /// schema IS in the table, in the swarms-on cell where
    /// `filterSwarmFieldsFromSchema` (`src/utils/api.ts:163-167`) is a no-op.
    mod wire_parity {
        use super::super::*;
        use sha2::{Digest, Sha256};

        fn digest(text: &str) -> String {
            format!("{:x}", Sha256::digest(text.as_bytes()))
        }

        fn definition(name: &str, swarms: bool) -> ToolDefinition {
            definitions_with_swarms(swarms)
                .into_iter()
                .find(|definition| definition.name == name)
                .unwrap_or_else(|| panic!("{name} is not in the registry"))
        }

        /// F-12: the whole serialized schema, including every nested property's
        /// key order, is compared with the running legacy CLI's request captures.
        /// Nine rows are from `probes/legacy-base-proxy.jsonl`, the task pair from
        /// `probes/legacy-tasks.jsonl`, and the swarm pair from
        /// `probes/legacy-teams.jsonl` (all through `zodToJsonSchema`, api.ts:160).
        const LEGACY_ORDERED_SCHEMA_SHA256: [(&str, &str); 13] = [
            (
                "AskUserQuestion",
                "b5b34e964b80ebd9d2f809368daae05c538bfb16ce496d9d28ae64432dbd9176",
            ),
            (
                "EnterWorktree",
                "99305a79fb5363db0fd199683417a1e1fe65f0eb0f267b9ea87d745140000848",
            ),
            (
                "ExitPlanMode",
                "1694142577240591c6d0492384be18990d532bea6536799d5d9877c38f6cffd8",
            ),
            (
                "ExitWorktree",
                "2f3bafc50c24c8a13ec2991782bb6db3f7bd81b2b96699778c9199c17956e164",
            ),
            (
                "NotebookEdit",
                "88e3dc80af5c06c2bed82378939f660b04fa8ae42770314dcdd50f2ecb2ae6cc",
            ),
            (
                "SendMessage",
                "900c4b5645dc8f2049dfa66123e95c6035bd65ef67a5c3dee2f7d5b051fa64e0",
            ),
            (
                "Skill",
                "35820d653cc620bcf4d744bc318d42bf0351668f4fdd41ce68a356d77546d426",
            ),
            (
                "TaskCreate",
                "561780fea8b3fd735d37fb19d7476bc99dbdeff65bb5416171c0815be85a468d",
            ),
            (
                "TaskOutput",
                "9e956b6534108d49885ae14e6b2d1fc5574c95abfd5dc0ee7c187a2e81c77ab2",
            ),
            (
                "TaskStop",
                "ef093179a53233e9f1f0bb755077114a8a4b604a77fb364688750ed734876eaa",
            ),
            (
                "TaskUpdate",
                "bf8904eabaaa54336adc05419294b66d4bd69b22ddd2463cb29d4d244f4404c2",
            ),
            (
                "TeamCreate",
                "31e34ea7a2f010414358feeb5247acc4c69f1c19749db1338c0cd3bfaedc186f",
            ),
            (
                "TodoWrite",
                "f61053ff20155de9536e44da8d92512d51ade3e59debdfea55b0c66f44d72c4b",
            ),
        ];

        #[test]
        fn f12_schema_serialization_matches_legacy_key_order() {
            for (name, want) in LEGACY_ORDERED_SCHEMA_SHA256 {
                let definition = definition(name, true);
                let schema = with_legacy_wire_schema(name, definition.input_schema);
                let bytes = serde_json::to_string(&schema).unwrap();
                assert_eq!(
                    digest(&bytes),
                    want,
                    "{name}: nested schema key order differs from legacy: {bytes}"
                );
            }
        }

        #[test]
        fn f12_advertised_wire_path_preserves_legacy_key_order() {
            // Task CRUD and TodoWrite are mutually exclusive in legacy, so one
            // real request cannot contain all thirteen. Cover the union through
            // the same provider-facing function in its two gate configurations.
            let advertised: Vec<ToolDefinition> = [
                definitions_advertised_for(true, true, Some("1".to_owned())),
                definitions_advertised_for(true, false, None),
            ]
            .concat();
            for (name, want) in LEGACY_ORDERED_SCHEMA_SHA256 {
                let definition = advertised
                    .iter()
                    .find(|definition| definition.name == name)
                    .unwrap_or_else(|| panic!("{name} must be advertised in the swarm/task world"));
                let json = serde_json::to_string(&definition.as_json()).unwrap();
                let schema: Value = serde_json::from_str(&json).unwrap();
                assert_eq!(
                    digest(&serde_json::to_string(&schema["input_schema"]).unwrap()),
                    want,
                    "{name}: the advertised provider path changed nested key order: {}",
                    serde_json::to_string_pretty(&schema["input_schema"]).unwrap()
                );
            }
        }

        /// `zodToJsonSchema` output per tool, swarms ON.
        ///
        /// Key order is not part of the digest: `serde_json::Map` is a
        /// `BTreeMap` here, so both sides go through the same sort before
        /// hashing. `$schema` is dropped exactly as the capture drops it — every
        /// definition in this module carries the bare JSON-Schema body.
        const LEGACY_SCHEMA_SHA256: [(&str, &str); 28] = [
            (
                "Agent",
                "9b11f98a600cd4517edf339a7f30b078c61e8eb7dcfb52f69ddfc1dd5e728fd4",
            ),
            (
                "Read",
                "698e39ab87ded12051e6471e85674c58646c1bf898b787da64af950c0c8fd011",
            ),
            (
                "Edit",
                "be9afaf8721246e46eae8e886b415c2c27f64254779bd0b6477b19b588ccbbb8",
            ),
            (
                "Write",
                "549a81a3f00582be0cb2a3b269469aec7856951d1c1e9ec15b990e4e14a46bca",
            ),
            (
                "Glob",
                "d2b118934fecacbc9b5acecff49a2be31c5e942140e2cbb90e0d2093ddcf5868",
            ),
            (
                "Grep",
                "ea4a8c2a55a685ef61b797f1200ec57d07138fc6188df435ad8416a001d74b06",
            ),
            (
                "Bash",
                "91cc099fa83d268a99de0fa7d38f66163ad36f14ce0aedf1419454999a11c240",
            ),
            (
                "PowerShell",
                "a2b34a71c5b328e5cc91f563e097d0a54ee0a3ba52d74b8a2e149f9c11dc1cfb",
            ),
            (
                "NotebookEdit",
                "292ac140e730f3b28fc75f8d0fb8e67df85b624788247b94a1e8c36b12ca31e4",
            ),
            (
                "WebFetch",
                "b7df1d8f44949c88e1cb0b149ef3a6ffec8ae427fd323681aac19580ebdf8517",
            ),
            (
                "WebSearch",
                "5d8376c2fcede42e93621a1fabfbbb008c903b417a40512df46f7c97256e4fd1",
            ),
            (
                "TodoWrite",
                "c559ba665626cf5e2b8e4d441e5559117c3b9e1fd466cf0b57aa3d0385c7a0b6",
            ),
            (
                "AskUserQuestion",
                "4319c2165db3ce87aa065aa6d10a0c341f1c3d5ca6115c8ad1ce355aa693f535",
            ),
            (
                "EnterPlanMode",
                "99334726611ccf58a148b0814696bfa6fe08c1b2d027e946beccf5a74331c9aa",
            ),
            (
                "ExitPlanMode",
                "ad3fa5f70907f0823eb652bcd0a61d075a87d5ff5fafae3b3f340e4a318f9fb1",
            ),
            (
                "Skill",
                "2fdeb622519ccee44c91ec3bcfb4f938a30a00c6161a8b42f6063b161a517d71",
            ),
            (
                "TaskOutput",
                "a86be534e8e73ab84aba121f2abc7f865be037e1b1a77604169ef35598c0ec48",
            ),
            (
                "TaskStop",
                "c2abb60ffe960e7504c978355c1da2f8fe0d803706d0567b0628f8b9cb054773",
            ),
            (
                "Config",
                "4431980c46137592d0eec6ecd81a95ae86e8f18e033b4403b7dc77611dd695d1",
            ),
            (
                "TaskCreate",
                "d7eccd8e1206228b634b8362d44f3d7c270ff6029ba837446164f79beaf910a7",
            ),
            (
                "TaskGet",
                "f6410bd8f58468aac1f74fd13b9697b534c5a460936822ac286f96bf00af3fd9",
            ),
            (
                "TaskUpdate",
                "841a865eb190d6dd11fc0d870c212eec1fb86f0cd95007687de0a36504fb7799",
            ),
            (
                "TaskList",
                "99334726611ccf58a148b0814696bfa6fe08c1b2d027e946beccf5a74331c9aa",
            ),
            (
                "EnterWorktree",
                "1f630b354afe95d45830e24f08add0de2dc956d724c9ee2a2a845d01c9a855af",
            ),
            (
                "ExitWorktree",
                "9e8952d8b9ee43b7eda437a55369a2a420c0ab169c448c489bf70ca86bb30e49",
            ),
            (
                "SendMessage",
                "4e63ea206d377d979f92d544b7c27beacd88f5f4bb64facd5c3cd741b8443f2b",
            ),
            (
                "TeamCreate",
                "6143041c0de3e6402ec2f7513d1a5d0cbbc130efd54d60a4c2bbf32ac6a77e2f",
            ),
            (
                "TeamDelete",
                "99334726611ccf58a148b0814696bfa6fe08c1b2d027e946beccf5a74331c9aa",
            ),
        ];

        /// `Bash` is the one advertised tool whose text is faithful but is
        /// deliberately NOT byte-compared here: it carries two attribution
        /// slots legacy fills from session state —
        /// `Co-Authored-By: <model> <noreply@anthropic.com>` at two sites
        /// (`src/tools/BashTool/prompt.ts:107`, `:122`) and the
        /// `🤖 Generated with [Claude Code](...)` trailer at `:150`. The commit
        /// slot's model name is session state; the PR slot is not, so it is kept
        /// in the comparison rather than normalized. Both are asserted
        /// structurally by `bash_matches_legacy_apart_from_the_attribution_slots`
        /// below, and byte-equality of the normalised forms by
        /// `tests/tool_description_fixture.rs`.
        ///

        /// Legacy's advertised `prompt()` text per tool.
        const LEGACY_DESCRIPTION_SHA256: [(&str, &str); 26] = [
            (
                "Read",
                "5c903c060a6d4f7f191ba7a5fc8553b28fcae15c302e7d143a073332821640fd",
            ),
            (
                "Edit",
                "50a851ce06c2e219aa83c30ead8f0a70693dcc9bfec417d0355aa7fe948a3833",
            ),
            (
                "Write",
                "70103362310e68e4354843200e7d54db8cd08aefd058617ac9ddd98fc5b8eae0",
            ),
            (
                "Glob",
                "6194aea168bb308f0fd6801bc938a35d3160a8f5339d5d5170ab688990239f80",
            ),
            (
                "Grep",
                "b51741096735333cfc72878140e2313c0acc9f73226149fc1855ac348df91df4",
            ),
            (
                "PowerShell",
                "8e58da22ae19d2844100ecef593b49a93fac147ae9d0b7d1e3376a14a1654a6e",
            ),
            (
                "NotebookEdit",
                "348e820c2a610e6c339d1aa067884f0aea292e9aa21ac19bb9ca181a9a18e067",
            ),
            (
                "WebFetch",
                "83996f4e628a4d0ecf8e355c90106e4d8a20b6e31e1fd31db552eac00f0de732",
            ),
            (
                "WebSearch",
                "1ad65327bd54cee3106cf0a1bb23aa94cadaf7ea964e1f68387fecc8db5dc245",
            ),
            (
                "TodoWrite",
                "a973f0bb257fc19d2a303adf8172323ac3da6dc4da051466f53af0daa18a36a0",
            ),
            (
                // This in-process table pins the interactive-CLI cell: with no
                // session verdict stamped, `definition()` falls back to
                // `PreviewFormat::for_cli_session` and advertises `prompt()`'s
                // 1763-byte markdown arm (`src/main.tsx:841-849`). The headless
                // `-p` cell is the SDK no-format arm (1074 bytes) and is pinned
                // end-to-end by `tests/tool_description_fixture.rs` +
                // `tests/golden/tool_descriptions_legacy.txt::AskUserQuestion`.
                "AskUserQuestion",
                "087c9167ab5cff16b2718dae94e60a0a3e3264816e659da57911284c25d7413b",
            ),
            (
                "EnterPlanMode",
                "da6247581299df00293c939487513c190e840f591ce516f12abc5576dbaa74de",
            ),
            (
                "ExitPlanMode",
                "9a76355a2730e9d3e96eef6683a5e7003c94f615b815e391454a1d38a660b2f0",
            ),
            (
                "Skill",
                "b7b5734f7a750d891f67b0cff9c2b44cd948f199a53ad185403087794a6ec702",
            ),
            (
                "TaskOutput",
                "3c22d2149a4d61be32d29c5984dd66b1f33db597be0bd70ca28e96c97fdcc89b",
            ),
            (
                "TaskStop",
                "049769e0c50d66f60158a425be924ca357ec1c9e17147aa7360f31027bb7a62c",
            ),
            (
                "Config",
                "357e04b17fb05b297689ea867312b51756c21e14226ecbd989560eb6b7903e1a",
            ),
            (
                "EnterWorktree",
                "79421473708d9c5aece43422206d1cc468baeaeec0c7c64fbcfe72d36b21ba89",
            ),
            (
                "ExitWorktree",
                "63e763304c955ebf3f58ec48bffa71fcf54b87ad4ef8319cf3bf284fe7e19411",
            ),
            (
                "SendMessage",
                "5c687cb6a0938af203815a10816af1a70a19fc3222cbca05c1a5b92b8c491bca",
            ),
            (
                "TeamCreate",
                "8679227cf7728b565d61833446eace11033c539958171e4118027649325969c6",
            ),
            (
                "TeamDelete",
                "bb6778033248103d69485918795b226f7ea4f2498f373f6945b9d66588931839",
            ),
            (
                "TaskCreate",
                "995575dbea8fdf0b41cbdab23e6735e9442cc95e36b730d20d836e904b61695b",
            ),
            (
                "TaskGet",
                "55bdb174a3bcc65305f3a4ab6dcd525eec51257930cc1bf1cf60061808a88d3a",
            ),
            (
                "TaskUpdate",
                "f7d5cbed53a841835f4fd6ea477c1977872f9994d65da77d0a93287e10fc7ff1",
            ),
            (
                "TaskList",
                "e179dcc4c7554a22438e499de2dde3431501029a5378709e51fc3555a3fbd26d",
            ),
        ];

        /// `TaskCreate`/`TaskList` with `isAgentSwarmsEnabled()` true.
        const LEGACY_SWARM_DESCRIPTION_SHA256: [(&str, &str); 2] = [
            (
                "TaskCreate",
                "076f629c98413f4f86999e530aef8a19bb33acd0ced876eedc3a8dd7a4460950",
            ),
            (
                "TaskList",
                "5df0178d877fdfeb3ac2f566a4d86779618172d2fb30ef1a777e3e804859fb98",
            ),
        ];

        fn canonical(value: &serde_json::Value) -> serde_json::Value {
            match value {
                serde_json::Value::Object(map) => {
                    let mut sorted = serde_json::Map::new();
                    let mut keys: Vec<&String> = map.keys().collect();
                    keys.sort();
                    for key in keys {
                        sorted.insert(key.clone(), canonical(&map[key]));
                    }
                    serde_json::Value::Object(sorted)
                }
                serde_json::Value::Array(items) => {
                    serde_json::Value::Array(items.iter().map(canonical).collect())
                }
                other => other.clone(),
            }
        }

        fn project_agent_schema_to_legacy(schema: &mut Value) {
            assert_eq!(
                schema.as_object_mut().unwrap().remove("not"),
                Some(json!({"required": ["model", "model_tier"]}))
            );
            let fields = schema["properties"].as_object_mut().unwrap();
            let legacy_model = json!({
                "type": "string",
                "description": "Optional model override for this agent. Takes precedence over the agent definition's model frontmatter. If omitted, uses the agent definition's model, or inherits from the parent.",
                "enum": ["sonnet", "opus", "haiku"]
            });
            assert_eq!(
                fields.insert("model".into(), legacy_model),
                Some(json!({
                    "type": "string",
                    "description": "Optional exact model ID on the current provider, instead of model_tier. Use 'inherit' to select the parent explicitly. Use model_tier for a configured tier, even if a model ID has the same spelling.",
                    "minLength": 1,
                    "pattern": r"^[^\s\u0000-\u001f\u007f-\u009f]+$"
                }))
            );
            assert_eq!(
                fields.remove("model_tier"),
                Some(json!({
                    "type": "string",
                    "description": "Optional configured model tier on the current provider, instead of an exact model. Do not combine with model. Omit both to use the definition or parent selection.",
                    "enum": ["fast", "balance", "quality"]
                }))
            );
            assert_eq!(
                fields.remove("effort"),
                Some(json!({
                    "type": "string",
                    "description": "Optional reasoning effort for this run. Omit to use the agent definition's effort or the parent's selection. Cannot enable thinking when the parent has turned it off.",
                    "enum": ["none", "low", "medium", "high", "xhigh", "max"]
                }))
            );
        }

        fn web_search_description_at_capture() -> String {
            use chrono::{Datelike, Local, NaiveDate};

            let (_, capture) = super::legacy_description_rows()
                .into_iter()
                .find(|(name, _)| name == "WebSearch")
                .expect("WebSearch description in the October wire capture");
            let (prefix, suffix) = capture.split_once("October 2026").unwrap();
            assert!(!suffix.contains("October 2026"));
            let current_month = || {
                let date = std::env::var("CLAUDE_CODE_OVERRIDE_DATE")
                    .ok()
                    .and_then(|s| NaiveDate::parse_from_str(&s, "%Y-%m-%d").ok())
                    .unwrap_or_else(|| Local::now().date_naive());
                format!("{} {}", date.format("%B"), date.year())
            };
            let before = current_month();
            let text = definition("WebSearch", false).description;
            let month = text
                .strip_prefix(prefix)
                .and_then(|rest| rest.strip_suffix(suffix))
                .expect("WebSearch changed outside the legacy month/year slot");
            assert!(
                month == before || month == current_month(),
                "unexpected WebSearch month: {month}"
            );
            format!("{prefix}November 2026{suffix}")
        }

        /// Non-vacuity: the table covers every name in the registry.
        #[test]
        fn the_tables_cover_the_whole_registry() {
            let advertised: Vec<String> = definitions_with_swarms(true)
                .into_iter()
                .map(|definition| definition.name)
                .collect();
            assert_eq!(advertised.len(), 28);
            for (name, _) in LEGACY_SCHEMA_SHA256 {
                assert!(
                    advertised.iter().any(|entry| entry == name),
                    "{name} has a schema row but is not advertised"
                );
            }
            assert_eq!(LEGACY_SCHEMA_SHA256.len(), 28, "one schema row per tool");
            // Every advertised tool has a description row. `Agent` and `Bash`
            // are the two no-row tools: the roster-dependent Agent description
            // and Bash's session-dependent attribution slots are asserted
            // structurally instead.
            assert_eq!(
                LEGACY_DESCRIPTION_SHA256.len(),
                26,
                "one description row per tool except the roster-dependent Agent and \
                 the attribution-varying Bash"
            );
        }

        #[test]
        fn every_advertised_schema_matches_the_legacy_wire_shape() {
            for (name, want) in LEGACY_SCHEMA_SHA256 {
                let mut schema = definition(name, true).input_schema;
                if name == "Agent" {
                    project_agent_schema_to_legacy(&mut schema);
                }
                let got = digest(&canonical(&schema).to_string());
                assert_eq!(
                    got, want,
                    "{name}: input schema diverged from the captured legacy wire schema. Property descriptions, enums, bounds and the `required`/`additionalProperties` pair are all in this digest; re-derive against .tmp-r89-wire.json rather than editing the digest."
                );
            }
        }

        #[test]
        fn advertised_descriptions_are_legacys_prompt_text() {
            // The captured table is the interactive CLI wire. Other tests in this
            // process open headless registries and stamp `None`, so pin the
            // Markdown cell before reading the shared definition table.
            set_session_preview_format(crate::tools::PreviewFormat::Markdown);
            assert_eq!(
                ask_user::session_preview_format(),
                crate::tools::PreviewFormat::Markdown
            );
            for (name, want) in LEGACY_DESCRIPTION_SHA256 {
                let definition = definition(name, false);
                if name == "Skill" {
                    // CodeNess advertises its skill selection and opt-out rules.
                    assert_eq!(definition.description, skill::SKILL_DESCRIPTION);
                    continue;
                }
                let description = if name == "WebSearch" {
                    web_search_description_at_capture()
                } else {
                    definition.description
                };
                assert_eq!(
                    digest(&description),
                    want,
                    "{name}: the advertised text is legacy's `prompt()`, and this is not it. The `description()`-getter defect this guards is silent on the wire (`src/utils/api.ts:169-178` sends the prompt body)."
                );
            }
        }

        /// `Bash` is excluded from the byte table only because the commit
        /// trailer's model name is session state. This pins the rest: after
        /// collapsing the two `Co-Authored-By` sites — the only normalization —
        /// the text must equal legacy's captured prompt exactly, and the site
        /// counts must be structural (2 commit trailers, 1 PR trailer). The PR
        /// trailer is NOT normalized away: both sides must carry it verbatim.
        #[test]
        fn bash_matches_legacy_apart_from_the_attribution_slots() {
            const LEGACY_NORMALIZED_SHA256: &str =
                "f3e318eb90107546274ad138c93f166e27a4a507f8244f982a6c3e7b7bd8ec9f";
            let advertised = definition("Bash", false).description;
            fn normalize(text: &str) -> (String, usize, usize) {
                let mut trailers = 0;
                let mut pr_lines = 0;
                let mut kept: Vec<&str> = Vec::new();
                for line in text.split('\n') {
                    let trimmed = line.trim();
                    if trimmed.starts_with("Co-Authored-By: ")
                        && trimmed.ends_with("<noreply@anthropic.com>")
                    {
                        trailers += 1;
                        kept.push("@@COMMIT_TRAILER@@");
                        continue;
                    }
                    if trimmed.starts_with("\u{1f916} Generated with [Claude Code](")
                        && trimmed.ends_with(')')
                    {
                        pr_lines += 1;
                    }
                    kept.push(line);
                }
                (kept.join("\n"), trailers, pr_lines)
            }
            let (normalized, trailers, pr) = normalize(&advertised);
            assert_eq!(
                trailers, 2,
                "Rust must interpolate the commit trailer at both legacy sites"
            );
            assert_eq!(
                pr, 1,
                "Rust must interpolate the PR attribution trailer at `prompt.ts:150`"
            );
            assert_eq!(
                digest(&normalized),
                LEGACY_NORMALIZED_SHA256,
                "Bash differs from legacy beyond the commit trailer's model name"
            );
        }

        /// `TaskCreate`/`TaskList` interpolate teammate prose on the swarms
        /// axis in legacy, so the advertised text must follow the axis rather
        /// than being constant across both cells.
        #[test]
        fn the_task_prompts_interpolate_the_swarms_axis() {
            for (name, want) in LEGACY_SWARM_DESCRIPTION_SHA256 {
                let with_swarms = definition(name, true);
                let without = definition(name, false);
                assert_ne!(
                    with_swarms.description, without.description,
                    "{name}: the swarms axis must change the advertised prompt"
                );
                assert_eq!(
                    digest(&with_swarms.description),
                    want,
                    "{name}: the swarms-on text diverged from legacy's capture"
                );
            }
        }
    }

    /// The advertised-set checks: this is the repo's automated "is it advertised"
    /// answer for the two gates legacy applies inline in `getAllBaseTools()`.
    ///
    /// Every case names the exact set rather than a count, because a count only
    /// says the size moved while a set says *which* tool did or did not reach the
    /// model. `.tmp-vim-probe/tools-oracle-default.json` is the captured bun
    /// oracle and confirms `TaskCreate`/`TaskGet`/`TaskUpdate`/`TaskList`,
    /// `TeamCreate` and `TeamDelete` appear in neither `getAllBaseTools` (23
    /// names) nor `defaultPreset`, in a non-interactive external process.
    mod advertised_set {
        use super::super::task_store;
        use super::super::team;
        use super::super::*;

        /// The full table [`definitions`] is contracted to return, in order.
        const ALL_ADVERTISED: [&str; 28] = [
            "Agent",
            "Read",
            "Edit",
            "Write",
            "Glob",
            "Grep",
            "Bash",
            "PowerShell",
            "NotebookEdit",
            "WebFetch",
            "WebSearch",
            "TodoWrite",
            "AskUserQuestion",
            "EnterPlanMode",
            "ExitPlanMode",
            "Skill",
            "TaskOutput",
            "TaskStop",
            "Config",
            "TaskCreate",
            "TaskGet",
            "TaskUpdate",
            "TaskList",
            "EnterWorktree",
            "ExitWorktree",
            "SendMessage",
            "TeamCreate",
            "TeamDelete",
        ];

        fn names(definitions: &[ToolDefinition]) -> Vec<&'static str> {
            definitions
                .iter()
                .map(|definition| {
                    ALL_ADVERTISED
                        .iter()
                        .copied()
                        .find(|&known| known == definition.name.as_str())
                        .unwrap_or_else(|| {
                            panic!(
                                "advertised tool {} is not in ALL_ADVERTISED",
                                definition.name
                            )
                        })
                })
                .collect()
        }

        fn without(excluded: &[&'static str]) -> Vec<&'static str> {
            ALL_ADVERTISED
                .iter()
                .copied()
                .filter(|&name| !excluded.iter().any(|&dropped| dropped == name))
                .collect()
        }

        /// The names from `pool` that are in `wanted`, in `wanted`'s order — so
        /// two calls compare as a set independent of declaration order.
        fn subset(pool: &[&'static str], wanted: &[&'static str]) -> Vec<&'static str> {
            wanted
                .iter()
                .copied()
                .filter(|name| pool.contains(name))
                .collect()
        }

        /// The advertised pool with the two list-building gates pinned ON, so
        /// this module keeps testing *only* the swarms and todo axes: every
        /// expected set below is derived from [`ALL_ADVERTISED`], which contains
        /// `Config` and `PowerShell`. The gates themselves have their own tests
        /// in `optional_tool_gates`. The tool-search verdict is pinned OFF,
        /// because `ALL_ADVERTISED` is the 28-entry table and `ToolSearch` has
        /// its own test module below.
        fn advertised(
            swarms: bool,
            interactive: bool,
            enable_tasks: Option<String>,
        ) -> Vec<ToolDefinition> {
            definitions_advertised_for_gated_with_tool_search(
                swarms,
                interactive,
                enable_tasks,
                true,
                true,
                false,
            )
        }

        /// [`advertised]'s candidate-pool counterpart, same two gates pinned ON
        /// and the tool-search verdict pinned OFF.
        fn candidate(
            swarms: bool,
            interactive: bool,
            enable_tasks: Option<String>,
        ) -> Vec<ToolDefinition> {
            definitions_candidate_for_gated_with_tool_search(
                swarms,
                interactive,
                enable_tasks,
                true,
                true,
                false,
            )
        }

        fn table() -> Vec<&'static str> {
            names(&definitions())
        }

        /// Guards the existing contract: `definitions()` still advertises all 28
        /// built-ins in this exact order, so a future narrowing edit cannot
        /// silently change what the untouched callers see.
        #[test]
        fn definitions_advertises_exactly_the_full_built_in_table() {
            assert_eq!(table(), ALL_ADVERTISED.as_slice());
            assert_eq!(
                names(&definitions_with_swarms(true)),
                ALL_ADVERTISED.as_slice()
            );
            assert_eq!(
                names(&definitions_with_swarms(false)),
                ALL_ADVERTISED.as_slice()
            );
            // `definitions_for_tools` is built on it too.
            assert_eq!(names(&definitions_for_tools()), ALL_ADVERTISED.as_slice());
        }

        /// (a) The widest legacy gets — swarms opted in **and** the Task world —
        /// is the full table minus `TodoWrite`. It is never the whole 28: legacy
        /// has a TodoWrite world and a Task world, so one of the two is always
        /// filtered (`TodoWriteTool.ts:52-54`, `src/tools.ts:218-220`).
        #[test]
        fn advertised_set_is_the_full_table_minus_todo_write_in_the_task_world() {
            assert_eq!(
                names(&advertised(true, true, None)),
                without(&[todo::TODO_WRITE_TOOL_NAME])
            );
        }

        /// (b) The TodoWrite world: non-interactive with no
        /// `CLAUDE_CODE_ENABLE_TASKS`. Drops the quartet (and, with swarms off,
        /// the team trio) and *keeps* `TodoWrite`.
        #[test]
        fn advertised_set_drops_exactly_the_task_quartet_when_non_interactive() {
            let expected = without(&[
                task_store::TASK_CREATE_TOOL_NAME,
                task_store::TASK_GET_TOOL_NAME,
                task_store::TASK_UPDATE_TOOL_NAME,
                task_store::TASK_LIST_TOOL_NAME,
                team::SEND_MESSAGE_TOOL_NAME,
                team::TEAM_CREATE_TOOL_NAME,
                team::TEAM_DELETE_TOOL_NAME,
            ]);
            let session = advertised(false, false, None);
            assert_eq!(names(&session), expected);
            // `TodoWrite` is the other half of the split, so it is in.
            assert!(
                names(&session).contains(&todo::TODO_WRITE_TOOL_NAME),
                "the non-interactive pool must be the TodoWrite world"
            );
            // Ordering survives the removals.
            let got = names(&session);
            assert_eq!(got.first().copied(), Some("Agent"));
            assert_eq!(got.last().copied(), Some("ExitWorktree"));
        }

        /// (c) The swarms axis removes `TeamCreate`, `TeamDelete` **and
        /// `SendMessage`** from what is advertised.
        ///
        /// The earlier model here was wrong: `src/tools.ts:226` lists
        /// `getSendMessageTool()` unconditionally, but only in the *candidate*
        /// pool — `SendMessageTool.isEnabled()` returns
        /// `isAgentSwarmsEnabled()` (`SendMessageTool.ts:535-537`) and
        /// `getTools()` applies `isEnabled()` (`src/tools.ts:325-326`). Measured
        /// with `.tmp-toolpool-probe/pool4.ts`: `hasSendMessage: false` in both
        /// swarms-off cells.
        #[test]
        fn advertised_set_drops_the_team_pair_and_send_message_when_swarms_off() {
            // Interactive (Task world) so the mode axis cannot mask the result.
            let team_off = advertised(false, true, None);
            assert_eq!(
                names(&team_off),
                without(&[
                    todo::TODO_WRITE_TOOL_NAME,
                    team::SEND_MESSAGE_TOOL_NAME,
                    team::TEAM_CREATE_TOOL_NAME,
                    team::TEAM_DELETE_TOOL_NAME,
                ])
            );
            let got = names(&team_off);
            assert!(!got.contains(&team::SEND_MESSAGE_TOOL_NAME));
            assert!(!got.contains(&team::TEAM_CREATE_TOOL_NAME));
            assert!(!got.contains(&team::TEAM_DELETE_TOOL_NAME));
            // ...and with swarms on all three are back.
            let team_on = names(&advertised(true, true, None));
            for name in [
                team::SEND_MESSAGE_TOOL_NAME,
                team::TEAM_CREATE_TOOL_NAME,
                team::TEAM_DELETE_TOOL_NAME,
            ] {
                assert!(team_on.contains(&name), "{name} must return with swarms on");
            }
        }

        /// (d) `CLAUDE_CODE_ENABLE_TASKS` moves a headless run into the Task
        /// world — the env check precedes the interactivity check in
        /// `isTodoV2Enabled()` — and that simultaneously evicts `TodoWrite`.
        #[test]
        fn advertised_set_restores_the_task_quartet_via_enable_tasks_env() {
            let task_world = without(&[
                todo::TODO_WRITE_TOOL_NAME,
                team::SEND_MESSAGE_TOOL_NAME,
                team::TEAM_CREATE_TOOL_NAME,
                team::TEAM_DELETE_TOOL_NAME,
            ]);
            for value in ["1", "true", "TRUE", " yes ", "on"] {
                assert_eq!(
                    names(&advertised(false, false, Some(value.to_string()))),
                    task_world,
                    "CLAUDE_CODE_ENABLE_TASKS={value} must force the quartet back"
                );
            }
            // The `isEnvTruthy` allowlist (`envUtils.ts:32-37`), not a general
            // "non-empty" test.
            for value in ["0", "false", "no", "off", "maybe", ""] {
                assert_eq!(
                    names(&advertised(false, false, Some(value.to_string()))),
                    without(&[
                        task_store::TASK_CREATE_TOOL_NAME,
                        task_store::TASK_GET_TOOL_NAME,
                        task_store::TASK_UPDATE_TOOL_NAME,
                        task_store::TASK_LIST_TOOL_NAME,
                        team::SEND_MESSAGE_TOOL_NAME,
                        team::TEAM_CREATE_TOOL_NAME,
                        team::TEAM_DELETE_TOOL_NAME,
                    ]),
                    "CLAUDE_CODE_ENABLE_TASKS={value} is falsey in legacy"
                );
            }
        }

        /// (e) The mutual exclusion, stated as an invariant rather than a set:
        /// no configuration of the two axes ever advertises `TodoWrite` together
        /// with any of the quartet, and none omits both.
        #[test]
        fn todo_write_and_the_task_quartet_are_neither_both_nor_neither() {
            for &swarms in &[true, false] {
                for &interactive in &[true, false] {
                    for env in [None, Some("1".to_string()), Some("0".to_string())] {
                        let got = names(&advertised(swarms, interactive, env.clone()));
                        let has_todo = got.contains(&todo::TODO_WRITE_TOOL_NAME);
                        let quartet: Vec<_> = TODO_V2_TOOL_NAMES
                            .iter()
                            .filter(|name| got.contains(name))
                            .collect();
                        assert!(
                            !(has_todo && !quartet.is_empty()),
                            "swarms={swarms} interactive={interactive} env={env:?} advertised         TodoWrite with {quartet:?}; legacy has one world or the other"
                        );
                        assert!(
                            has_todo != !quartet.is_empty(),
                            "swarms={swarms} interactive={interactive} env={env:?} advertised         TodoWrite={has_todo} and {}/4 of the quartet;         exactly one world must be present",
                            quartet.len()
                        );
                        assert_eq!(
                            quartet.len(),
                            if has_todo { 0 } else { 4 },
                            "the quartet is all-or-nothing behind one boolean"
                        );
                    }
                }
            }
        }

        /// The two axes are independent: the swarms axis moves only the trio, and
        /// the mode axis never touches it. Conflating them (one `interactive` bool
        /// driving both) is exactly what the previous model did.
        #[test]
        fn the_mode_and_swarms_axes_do_not_leak_into_each_other() {
            const TRIO: [&str; 3] = [
                team::SEND_MESSAGE_TOOL_NAME,
                team::TEAM_CREATE_TOOL_NAME,
                team::TEAM_DELETE_TOOL_NAME,
            ];

            for &interactive in &[true, false] {
                let on = names(&advertised(true, interactive, None));
                let off = names(&advertised(false, interactive, None));
                // The swarms axis is exactly the trio: all three present on, all
                // three absent off.
                assert_eq!(
                    subset(&on, &TRIO),
                    TRIO.to_vec(),
                    "interactive={interactive}: swarms on must advertise all three"
                );
                assert!(
                    subset(&off, &TRIO).is_empty(),
                    "interactive={interactive}: swarms off must advertise none of the trio, got {:?}",
                    subset(&off, &TRIO)
                );
                // ...and it moves nothing else.
                let without_trio = |pool: &[&'static str]| -> Vec<&'static str> {
                    pool.iter().copied().filter(|n| !TRIO.contains(n)).collect()
                };
                assert_eq!(
                    without_trio(&on),
                    without_trio(&off),
                    "interactive={interactive}: the swarms axis moved something outside the trio"
                );
            }

            for &swarms in &[true, false] {
                let task_world = names(&advertised(swarms, true, None));
                let todo_world = names(&advertised(swarms, false, None));
                // The mode axis never touches the trio.
                assert_eq!(
                    subset(&task_world, &TRIO),
                    subset(&todo_world, &TRIO),
                    "swarms={swarms}: the mode axis moved the trio"
                );
                // Interactive is the Task world: all four, and not TodoWrite.
                assert_eq!(
                    subset(&task_world, &TODO_V2_TOOL_NAMES),
                    TODO_V2_TOOL_NAMES.to_vec(),
                    "swarms={swarms}: interactive must advertise the whole quartet"
                );
                assert!(
                    !task_world.contains(&todo::TODO_WRITE_TOOL_NAME),
                    "swarms={swarms}: the Task world must not advertise TodoWrite"
                );
                // Headless is the TodoWrite world: none of the four, TodoWrite in.
                assert!(
                    subset(&todo_world, &TODO_V2_TOOL_NAMES).is_empty(),
                    "swarms={swarms}: headless must not advertise the quartet, got {:?}",
                    subset(&todo_world, &TODO_V2_TOOL_NAMES)
                );
                assert!(
                    todo_world.contains(&todo::TODO_WRITE_TOOL_NAME),
                    "swarms={swarms}: headless must advertise TodoWrite"
                );
            }
        }

        /// `SendMessage` is a *candidate* in every mode (legacy lists it
        /// unconditionally at `src/tools.ts:226`) but only *advertised* with
        /// swarms on. `TodoWrite` is a candidate in both worlds
        /// (`src/tools.ts:208`) but advertised in only one
        /// (`TodoWriteTool.ts:52-54`). The two pools genuinely differ, so a
        /// caller that validates `--tools` names must not confuse them.
        #[test]
        fn the_candidate_pool_is_wider_than_the_advertised_pool() {
            let candidate_pool = names(&candidate(false, true, None));
            let advertised_pool = names(&advertised(false, true, None));
            assert_eq!(
                candidate_pool,
                without(&[team::TEAM_CREATE_TOOL_NAME, team::TEAM_DELETE_TOOL_NAME,]),
                "the candidate pool is the full table minus the team pair only"
            );
            // The two names the swarms/mode gates drop from the advertisement
            // but keep as candidates.
            assert!(
                candidate_pool.contains(&team::SEND_MESSAGE_TOOL_NAME),
                "SendMessage is unconditional in getAllBaseTools()"
            );
            assert!(
                !advertised_pool.contains(&team::SEND_MESSAGE_TOOL_NAME),
                "isEnabled() gates it out of the model-facing pool"
            );
            // TodoWrite is a candidate in the Task world too, where it is never
            // advertised.
            assert!(candidate_pool.contains(&todo::TODO_WRITE_TOOL_NAME));
            assert!(!advertised_pool.contains(&todo::TODO_WRITE_TOOL_NAME));
            // In the TodoWrite world the candidate list also lacks the quartet —
            // `src/tools.ts:218-220` is inside `getAllBaseTools()`, so a gated-off
            // name is absent from the candidates, not merely from the preset.
            let candidate_v1 = names(&candidate(false, false, None));
            assert!(candidate_v1.contains(&todo::TODO_WRITE_TOOL_NAME));
            assert_eq!(
                subset(&candidate_v1, &TODO_V2_TOOL_NAMES),
                Vec::<&str>::new()
            );
            assert_eq!(
                candidate_v1,
                without(&[
                    task_store::TASK_CREATE_TOOL_NAME,
                    task_store::TASK_GET_TOOL_NAME,
                    task_store::TASK_UPDATE_TOOL_NAME,
                    task_store::TASK_LIST_TOOL_NAME,
                    team::TEAM_CREATE_TOOL_NAME,
                    team::TEAM_DELETE_TOOL_NAME,
                ])
            );
        }

        /// The predicate itself, with both inputs named — no process state.
        #[test]
        fn todo_v2_predicate_matches_is_todo_v2_enabled() {
            assert!(todo_v2_enabled_for(true, None));
            assert!(!todo_v2_enabled_for(false, None));
            assert!(todo_v2_enabled_for(false, Some("1".into())));
            assert!(!todo_v2_enabled_for(false, Some("0".into())));
            assert!(todo_v2_enabled_for(true, Some("0".into())));
        }
    }

    /// The two inline `getAllBaseTools()` spreads that decide whether `Config`
    /// and `PowerShell` exist in this process at all.
    ///
    /// Every expectation below is a measured number or a measured row, not a
    /// reading of the TypeScript. The bun oracle is
    /// `assembleToolPool(defaultContext, [])` with `NODE_ENV` and
    /// `CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS` cleared:
    ///
    /// ```text
    /// LEN=19
    /// Agent AskUserQuestion Bash Edit EnterPlanMode EnterWorktree ExitPlanMode
    /// ExitWorktree Glob Grep NotebookEdit Read Skill TaskOutput TaskStop
    /// TodoWrite WebFetch WebSearch Write
    /// ```
    ///
    /// and `CLAUDE_CODE_USE_POWERSHELL_TOOL=1` on the same call gives `LEN=20`
    /// with `PowerShell` as the only addition (`Config` stays out). That 19 is
    /// the whole point of this module: before these gates existed the Rust
    /// binary advertised **21**, and the two extras were exactly `Config` and
    /// `PowerShell`.
    mod optional_tool_gates {
        use super::super::*;

        /// Legacy's measured default pool, verbatim from the probe above.
        const LEGACY_DEFAULT_POOL: [&str; 19] = [
            "Agent",
            "AskUserQuestion",
            "Bash",
            "Edit",
            "EnterPlanMode",
            "EnterWorktree",
            "ExitPlanMode",
            "ExitWorktree",
            "Glob",
            "Grep",
            "NotebookEdit",
            "Read",
            "Skill",
            "TaskOutput",
            "TaskStop",
            "TodoWrite",
            "WebFetch",
            "WebSearch",
            "Write",
        ];

        fn pool_names(
            swarms: bool,
            interactive: bool,
            config: bool,
            powershell: bool,
        ) -> Vec<String> {
            definitions_advertised_for_gated_with_tool_search(
                swarms,
                interactive,
                None,
                config,
                powershell,
                false,
            )
            .into_iter()
            .map(|definition| definition.name)
            .collect()
        }

        /// `process.env.USER_TYPE === 'ant'` (`src/tools.ts:214`) — exact string
        /// equality, so the casing is part of the contract.
        #[test]
        fn config_predicate_is_an_exact_ant_match() {
            assert!(config_tool_enabled_for(Some("ant")));
            assert!(!config_tool_enabled_for(None));
            assert!(
                !config_tool_enabled_for(Some("ANT")),
                "legacy compares with `===`"
            );
            assert!(
                !config_tool_enabled_for(Some("Ant")),
                "case-sensitive, measured"
            );
            assert!(
                !config_tool_enabled_for(Some(" ant")),
                "no trim in the legacy compare"
            );
            assert!(!config_tool_enabled_for(Some("anything-else")));
        }

        /// `isPowerShellToolEnabled()` (`src/utils/shell/shellToolUtils.ts:17-22`).
        /// Each row is a real bun measurement of the function
        /// (`.tmp-r50l1-ps.ts` on `win32`), including the two that are easy to
        /// get wrong: `"nope"` means **different things** on the two branches
        /// (off for external, on for ant, because only a *defined-falsy* value
        /// opts an ant build out), and `USER_TYPE=ANT` is not `ant`.
        #[test]
        fn powershell_predicate_matches_every_measured_row() {
            // External build (windows, not ant): default OFF, opt-in by truthy.
            assert!(!powershell_tool_enabled_for(true, None, None));
            assert!(powershell_tool_enabled_for(true, None, Some("1")));
            assert!(!powershell_tool_enabled_for(true, None, Some("0")));
            assert!(!powershell_tool_enabled_for(true, None, Some("nope")));
            // Ant build: default ON, opt-out by defined-falsy only.
            assert!(powershell_tool_enabled_for(true, Some("ant"), None));
            assert!(powershell_tool_enabled_for(true, Some("ant"), Some("nope")));
            assert!(powershell_tool_enabled_for(true, Some("ant"), Some("1")));
            assert!(!powershell_tool_enabled_for(true, Some("ant"), Some("0")));
            assert!(!powershell_tool_enabled_for(true, Some("ant"), Some("off")));
            assert!(!powershell_tool_enabled_for(true, Some("ANT"), None));
            // Truthy spellings of `isEnvTruthy`, then whitespace/case handling.
            assert!(powershell_tool_enabled_for(true, None, Some("TRUE")));
            assert!(powershell_tool_enabled_for(true, None, Some(" yes ")));
            // `" No "` on the ant branch is OFF, not on: `isEnvDefinedFalsy`
            // lowercases *and trims* first, so it normalises to `"no"` — one of
            // its four denylist values. Measured with
            // `USER_TYPE=ant CLAUDE_CODE_USE_POWERSHELL_TOOL=" No " bun
            // .tmp-r50l1-ps.ts` → `enabled:false`.
            assert!(!powershell_tool_enabled_for(
                true,
                Some("ant"),
                Some(" No ")
            ));
            assert!(!powershell_tool_enabled_for(true, Some("ant"), Some("NO")));
            assert!(!powershell_tool_enabled_for(true, None, Some("")));
            // An **empty** string on the ant branch is ON, because legacy's
            // `isEnvDefinedFalsy` returns `false` for `!envVar` before it ever
            // consults the denylist — so `""` is neither truthy nor "defined
            // falsy". Measured: `USER_TYPE=ant CLAUDE_CODE_USE_POWERSHELL_TOOL=
            // bun .tmp-r50l1-ps.ts` → `enabled:true`. This is the row the
            // `!value.is_empty()` guard in `is_env_defined_falsy_string` exists
            // for.
            assert!(powershell_tool_enabled_for(true, Some("ant"), Some("")));
            // `getPlatform() !== 'windows'` short-circuits before any env read.
            assert!(!powershell_tool_enabled_for(false, Some("ant"), Some("1")));
            assert!(!powershell_tool_enabled_for(false, None, Some("1")));
        }

        /// The measurement the whole task is about: with both gates off — which
        /// is an external build on any platform with no opt-in — the advertised
        /// set **is** legacy's 19-name pool, name for name.
        #[test]
        fn both_tools_absent_in_the_default_configuration() {
            let mut got = pool_names(false, false, false, false);
            assert_eq!(got.len(), 19, "got {got:?}");
            got.sort();
            let mut expected: Vec<String> = LEGACY_DEFAULT_POOL
                .iter()
                .map(|name| (*name).to_owned())
                .collect();
            expected.sort();
            assert_eq!(
                got, expected,
                "the gated Rust pool must be exactly legacy's measured default pool"
            );
        }

        /// The two gates are independent: turning only the PowerShell one on
        /// reproduces the measured `LEN=20` with `PowerShell` as the sole
        /// addition, and turning only `Config` on adds only `Config`.
        #[test]
        fn the_two_gates_are_independent_and_additively_correct() {
            let base = pool_names(false, false, false, false);
            let ps_only = pool_names(false, false, false, true);
            let config_only = pool_names(false, false, true, false);
            let both = pool_names(false, false, true, true);
            let has = |pool: &[String], name: &str| pool.iter().any(|entry| entry == name);
            assert!(!has(&base, "PowerShell") && !has(&base, "Config"));
            assert_eq!(ps_only.len(), base.len() + 1, "measured 19 -> 20");
            assert!(has(&ps_only, "PowerShell") && !has(&ps_only, "Config"));
            assert_eq!(config_only.len(), base.len() + 1);
            assert!(has(&config_only, "Config") && !has(&config_only, "PowerShell"));
            assert_eq!(both.len(), base.len() + 2);
            // Each gated-on pool is the 19-name legacy set plus exactly one name.
            let mut sorted = ps_only.clone();
            sorted.sort();
            sorted.retain(|name| name != "PowerShell");
            let mut expected: Vec<String> = LEGACY_DEFAULT_POOL
                .iter()
                .map(|name| (*name).to_owned())
                .collect();
            expected.sort();
            assert_eq!(
                sorted, expected,
                "gating PowerShell on must add nothing else"
            );
        }

        /// The gates are list-building spreads in `getAllBaseTools()`, not
        /// `isEnabled()` checks, so — unlike the swarms and todo axes — they
        /// remove from the **candidate** pool too. `ConfigTool` declares no
        /// `isEnabled()` and `PowerShellTool.isEnabled()` returns a literal
        /// `true` (`PowerShellTool.tsx:349-351`).
        #[test]
        fn the_gates_apply_to_the_candidate_pool_as_well_as_the_advertised_one() {
            let for_pool = |gated: bool| {
                definitions_candidate_for_gated_with_tool_search(
                    false, false, None, gated, gated, false,
                )
                .into_iter()
                .map(|definition| definition.name)
                .collect::<Vec<_>>()
            };
            let off = for_pool(false);
            let on = for_pool(true);
            for name in ["Config", "PowerShell"] {
                assert!(
                    !off.iter().any(|candidate| candidate == name),
                    "{name} leaked into the gated-off candidate pool"
                );
                assert!(
                    on.iter().any(|candidate| candidate == name),
                    "{name} missing when the gate is satisfied"
                );
            }
            assert_eq!(on.len(), off.len() + 2);
        }

        /// The full table itself is **not** narrowed: `definitions()` still
        /// returns all 28 entries, because `LocalTools::execute` and
        /// `resolve_call` dispatch off it and `Bash`/`PowerShell` share an
        /// executor arm. So a `Config`/`PowerShell` call that arrives anyway
        /// still runs — which is legacy's shape too, where a directly-supplied
        /// tool name is not re-checked against the pool.
        #[test]
        fn the_full_table_keeps_both_entries_for_dispatch() {
            let names: Vec<String> = definitions()
                .into_iter()
                .map(|definition| definition.name)
                .collect();
            assert!(names.iter().any(|name| name == "Config"));
            assert!(names.iter().any(|name| name == "PowerShell"));
            assert!(is_builtin_tool("PowerShell"));
            assert!(is_builtin_tool("Config"));
        }

        /// The env-reading wrappers must agree with the pure predicates for
        /// whatever environment the test binary actually runs in, so a change to
        /// how `definitions_advertised_for` derives the two booleans cannot
        /// silently disconnect it from `config_tool_enabled_for` /
        /// `powershell_tool_enabled_for`.
        #[test]
        fn the_process_env_wrappers_use_the_same_predicates() {
            let (config, powershell) = optional_tool_gates_from_process();
            assert_eq!(
                config,
                config_tool_enabled_for(std::env::var(USER_TYPE_ENV).ok().as_deref())
            );
            assert_eq!(
                powershell,
                powershell_tool_enabled_for(
                    cfg!(windows),
                    std::env::var(USER_TYPE_ENV).ok().as_deref(),
                    std::env::var(USE_POWERSHELL_TOOL_ENV).ok().as_deref(),
                )
            );
            let got = definitions_advertised_for(false, false, None)
                .into_iter()
                .map(|definition| definition.name)
                .collect::<Vec<_>>();
            assert_eq!(got.iter().any(|name| name == "Config"), config);
            assert_eq!(got.iter().any(|name| name == "PowerShell"), powershell);
            assert_eq!(
                got.iter()
                    .any(|name| name == tool_search::TOOL_SEARCH_TOOL_NAME),
                tool_search_enabled_for_session(),
                "the pinned wrapper must thread the tool-search verdict through, not the 28-entry table"
            );
            // And on a plain developer machine — no `USER_TYPE`, no opt-in, which
            // is the ambient state of this repo's test runs — that is the
            // 19-name legacy set, plus `ToolSearch` when the optimistic gate is on
            // (legacy's 24th base tool in the clean cell; the published count is
            // over `getAllBaseTools()`, not over the advertised set after the
            // todo/swarm partitions, so the set is the 19 names with the tool
            // appended when the gate is on and omitted when it is off).
            if !config && !powershell {
                let expected = 19 + usize::from(tool_search_enabled_for_session());
                assert_eq!(got.len(), expected, "{got:?}");
            }
        }
    }

    /// The `ToolSearch` axis: the last spread of legacy's `getAllBaseTools()`
    /// (`src/tools.ts:249`), decided by `isToolSearchEnabledOptimistic()`
    /// (`src/utils/toolSearch.ts:270-323`). The verdict is threaded in as a
    /// boolean; every cell below passes the verdict through
    /// [`tool_search_enabled_optimistic_for`] first, so the two halves — the
    /// `getToolSearchMode()` cascade and the `firstParty` proxy guard — are
    /// pinned against the measured bun cells (`.tmp-vim-probe/tools-oracle.ts`:
    /// 24 with the tool on a clean env, 23 with a proxy base URL, 24 again with
    /// `ENABLE_TOOL_SEARCH=true`, 23 with `ENABLE_TOOL_SEARCH=false`, 23 with
    /// the betas kill switch, 24 on bedrock despite the proxy).
    mod tool_search_axis {
        use super::super::*;

        fn advertised(swarms: bool, tool_search_enabled: bool) -> Vec<ToolDefinition> {
            definitions_advertised_for_gated_with_tool_search(
                swarms,
                false,
                None,
                true,
                true,
                tool_search_enabled,
            )
        }

        fn verdict(
            disable_betas_env: Option<&str>,
            enable_tool_search_env: Option<&str>,
            api_provider: &str,
            anthropic_base_url: Option<&str>,
            user_type_env: Option<&str>,
        ) -> bool {
            tool_search_enabled_optimistic_for(
                disable_betas_env,
                enable_tool_search_env,
                api_provider,
                anthropic_base_url,
                user_type_env,
            )
        }

        fn has_tool_search(definitions: &[ToolDefinition]) -> bool {
            definitions
                .iter()
                .any(|definition| definition.name == tool_search::TOOL_SEARCH_TOOL_NAME)
        }

        /// The clean default cell of the oracle (no proxy, no overrides):
        /// the tool is present, and it is last — legacy's spread is the final
        /// entry of `getAllBaseTools()`.
        #[test]
        fn clean_env_verdict_is_on_and_the_tool_is_last() {
            assert!(verdict(None, None, "firstParty", None, None));
            let definitions = advertised(false, true);
            assert!(has_tool_search(&definitions));
            assert_eq!(
                definitions
                    .last()
                    .map(|definition| definition.name.as_str()),
                Some(tool_search::TOOL_SEARCH_TOOL_NAME),
                "ToolSearch is the last entry of getAllBaseTools() (src/tools.ts:249)"
            );
            // The swarms axis is independent: it must not evict the tool.
            assert!(has_tool_search(&advertised(true, true)));
        }

        /// With the verdict off the table is exactly the 28-entry table, in
        /// order, and the tool is absent from both pools.
        #[test]
        fn verdict_off_returns_the_28_entry_table() {
            let definitions = advertised(false, false);
            assert!(!has_tool_search(&definitions));
            // `advertised(false, false)` is: 28 minus the swarm trio (3) minus
            // the task quartet (4, because interactive=false and no
            // CLAUDE_CODE_ENABLE_TASKS puts the session in the TodoWrite world),
            // verdict off. The todo axis removes the quartet, not TodoWrite.
            assert_eq!(
                definitions.len(),
                21,
                "28 minus 3 swarm minus 4 task quartet, verdict off"
            );
            let all = definitions_with_swarms_and_tool_search(false, false);
            assert_eq!(all.len(), 28);
            assert!(
                !all.iter()
                    .any(|definition| definition.name == tool_search::TOOL_SEARCH_TOOL_NAME)
            );
            let all_on = definitions_with_swarms_and_tool_search(false, true);
            assert_eq!(all_on.len(), 29);
            assert_eq!(
                all_on.last().map(|definition| definition.name.as_str()),
                Some(tool_search::TOOL_SEARCH_TOOL_NAME)
            );
            let candidate = definitions_candidate_for_gated_with_tool_search(
                false, false, None, true, true, false,
            );
            assert!(!has_tool_search(&candidate));
            let candidate_on = definitions_candidate_for_gated_with_tool_search(
                false, false, None, true, true, true,
            );
            assert!(has_tool_search(&candidate_on));
        }

        /// The proxy half: a first-party provider with a non-first-party base
        /// URL drops the tool, and any non-empty `ENABLE_TOOL_SEARCH` bypasses
        /// the guard.
        #[test]
        fn proxy_guard_and_explicit_override_match_the_oracle() {
            assert!(!verdict(
                None,
                None,
                "firstParty",
                Some("https://proxy.example.com"),
                None
            ));
            assert!(!has_tool_search(&advertised(
                false,
                verdict(
                    None,
                    None,
                    "firstParty",
                    Some("https://proxy.example.com"),
                    None
                )
            )));
            assert!(verdict(
                None,
                Some("true"),
                "firstParty",
                Some("https://proxy.example.com"),
                None
            ));
        }

        /// The mode half: `ENABLE_TOOL_SEARCH=false` and the betas kill switch
        /// force `standard` and therefore off, and a non-first-party provider
        /// keeps the tool despite a proxy base URL.
        #[test]
        fn standard_mode_and_non_first_party_match_the_oracle() {
            assert!(!verdict(None, Some("false"), "firstParty", None, None));
            assert!(!verdict(Some("1"), None, "firstParty", None, None));
            assert!(verdict(
                None,
                None,
                "bedrock",
                Some("https://proxy.example.com"),
                None
            ));
            assert!(verdict(None, Some("auto:50"), "firstParty", None, None));
        }

        /// The session wrapper must agree with the pinned pure function for
        /// whatever environment the test binary actually runs in — the two
        /// must not drift apart.
        #[test]
        fn the_session_wrapper_matches_the_pinned_function() {
            let pinned = tool_search_enabled_optimistic_for(
                std::env::var(tool_search::DISABLE_EXPERIMENTAL_BETAS_ENV)
                    .ok()
                    .as_deref(),
                std::env::var(tool_search::ENABLE_TOOL_SEARCH_ENV)
                    .ok()
                    .as_deref(),
                &tool_search::api_provider_from_env(),
                std::env::var("ANTHROPIC_BASE_URL").ok().as_deref(),
                std::env::var("USER_TYPE").ok().as_deref(),
            );
            assert_eq!(tool_search_enabled_for_session(), pinned);
        }

        /// The two `_with_tool_search` wrappers promise that the verdict is a
        /// function of their arguments alone. They used to drop the argument
        /// and re-read the session environment through the `_gated` helpers, so
        /// an explicit `false` still advertised `ToolSearch` when the process
        /// verdict was on (and an explicit `true` omitted it when off). Asking
        /// for both spellings in one process makes the defect deterministic
        /// regardless of the ambient environment.
        #[test]
        fn explicit_tool_search_wrappers_honour_their_argument() {
            for (off, on) in [
                (
                    definitions_advertised_for_with_tool_search(false, false, None, false),
                    definitions_advertised_for_with_tool_search(false, false, None, true),
                ),
                (
                    definitions_candidate_for_with_tool_search(false, false, None, false),
                    definitions_candidate_for_with_tool_search(false, false, None, true),
                ),
            ] {
                assert!(
                    !has_tool_search(&off),
                    "explicit false must omit ToolSearch"
                );
                assert!(
                    has_tool_search(&on),
                    "explicit true must advertise ToolSearch"
                );
            }
        }
    }

    /// The Agent tool must be reachable through the executor's own surface, not
    /// just declared: advertised, validated against the measured keys, marked
    /// with legacy's predicates, and dispatched.
    #[test]
    fn the_agent_tool_is_wired_end_to_end() {
        let agent = definition_named(AGENT_TOOL_NAME).expect("Agent must be advertised");
        // The advertised text must be the ROSTER-RENDERED prompt, not the 18-byte
        // getter string. Asserted against the renderer itself rather than a literal,
        // because the renderer's output depends on the session roster
        // (`default_roster()` reads config + plugins) and no fixed length is honest
        // here; `tests/agent_description_fixture.rs` pins the bytes against legacy's
        // capture for a fixed roster. What this assertion does guarantee is that the
        // wiring passes the PROMPT through: the old form
        // `assert_eq!(agent.description, agent_tool::AGENT_TOOL_DESCRIPTION)` would
        // have stayed green while the binary under-claimed to the model, which is
        // precisely the defect class this replaces.
        assert_eq!(
            agent.description,
            agent_tool::agent_prompt_description_default(),
            "the advertised Agent description must be getPrompt()'s output"
        );
        assert!(
            agent.description.len() > 1_000,
            "Agent description is {} bytes — an under-claim like the 18-byte \
             `AGENT_TOOL_DESCRIPTION` getter string is back",
            agent.description.len()
        );
        assert_ne!(
            agent.description, AGENT_TOOL_DESCRIPTION,
            "the getter string must not reach the wire"
        );
        assert_eq!(
            agent.input_schema,
            agent_tool::input_schema_without_swarm_fields(),
            "the default advertisement is the swarm-filtered schema"
        );
        // `z.object` rather than `z.strictObject`, so the executor does not
        // enforce a closed key set — see `agent_tool::input_fields`. Required
        // fields are still enforced, inside `parse_agent_tool_input`.
        assert!(
            input_fields(AGENT_TOOL_NAME).is_none(),
            "Agent must not claim a strict key set"
        );
        assert!(
            is_builtin_tool(AGENT_TOOL_NAME),
            "Agent must be dispatchable"
        );
        // `AgentTool.tsx:1264-1275`.
        assert!(is_read_only(AGENT_TOOL_NAME));
        assert!(is_concurrency_safe(AGENT_TOOL_NAME));
        assert!(
            !is_parallel_batchable(AGENT_TOOL_NAME),
            "an agent run mutates this executor, so a fork must not run one"
        );
    }

    /// Without a runner the call must fail with the injection message, never
    /// return an empty or successful result.
    #[test]
    fn agent_call_without_a_runner_is_an_error() {
        let (_dir, mut tools) = tools();
        let result = tools.execute(&call(
            "a1",
            AGENT_TOOL_NAME,
            json!({"description": "d", "prompt": "p"}),
        ));
        assert!(result.is_error, "{}", result.content);
        assert!(
            result.content.contains("set_subagent_runner"),
            "{}",
            result.content
        );
    }

    struct StaticRunner;

    impl crate::agents::SubagentRunner for StaticRunner {
        fn run(
            &self,
            _request: &crate::agents::SubagentRequest,
        ) -> anyhow::Result<crate::agents::SubagentOutcome> {
            Ok(crate::agents::SubagentOutcome {
                content: vec![crate::agents::SubagentTextBlock {
                    text: "subagent said ok".to_owned(),
                }],
                total_tool_use_count: 1,
                total_duration_ms: 3,
                ..crate::agents::SubagentOutcome::default()
            })
        }
    }

    /// With a runner installed, `try_execute` really drives `run_subagent` and
    /// the report reaches the model as legacy's `tool_result` text.
    #[test]
    fn agent_call_runs_a_subagent_once_a_runner_is_injected() {
        let root = tempfile::tempdir().unwrap();
        let mut tools = LocalTools::new(root.path()).unwrap();
        tools.set_agent_roster(crate::agents::built_in_agents());
        let runner: agent_tool::RunnerHandle = Arc::new(StaticRunner);
        tools.set_subagent_runner(runner);
        let result = tools.execute(&call(
            "a2",
            AGENT_TOOL_NAME,
            json!({"description": "check", "prompt": "read the readme", "subagent_type": "general-purpose"}),
        ));
        assert!(!result.is_error, "{}", result.content);
        assert!(
            result.content.contains("subagent said ok"),
            "{}",
            result.content
        );
        assert!(
            result.content.contains("agentId:"),
            "the legacy trailer must be present: {}",
            result.content
        );
        assert!(result.content.contains("<usage>"), "{}", result.content);
    }

    #[test]
    fn agent_dispatch_passes_the_parent_tool_pool_and_session_context_to_the_runner() {
        let root = tempfile::tempdir().unwrap();
        let mut roster = crate::agents::built_in_agents();
        let general = roster
            .iter_mut()
            .find(|definition| definition.agent_type == "general-purpose")
            .expect("the general-purpose agent must be available");
        general.tools = Some(vec![
            "Read".to_owned(),
            "Write".to_owned(),
            "Bash".to_owned(),
        ]);

        let mut tools = LocalTools::new(root.path()).unwrap();
        tools.set_session_id("parent-session");
        tools.set_agent_parent_transcript("parent-transcript.jsonl".to_owned());
        tools.set_advertised_tools(vec![
            "Read".to_owned(),
            "Grep".to_owned(),
            "Write".to_owned(),
        ]);
        tools.set_agent_denied_tool_names(vec!["Write".to_owned()]);
        tools.set_agent_roster(roster);
        let runner = Arc::new(DispatchRunner {
            seen: std::sync::Mutex::new(Vec::new()),
        });
        tools.set_subagent_runner(runner.clone());

        let entered_plan = tools.execute(&call("enter-plan", "EnterPlanMode", json!({})));
        assert!(!entered_plan.is_error, "{}", entered_plan.content);

        let result = tools.execute(&call(
            "parent-agent-tool-use",
            AGENT_TOOL_NAME,
            json!({
                "description": "Inspect the project",
                "prompt": "Check the requested files",
                "subagent_type": "general-purpose"
            }),
        ));
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("fork report"), "{}", result.content);

        let seen = runner
            .seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(
            seen.len(),
            1,
            "the real Agent dispatch must call the runner"
        );
        let request = &seen[0];
        assert_eq!(
            request.parent_tool_use_id.as_deref(),
            Some("parent-agent-tool-use")
        );
        assert_eq!(request.session_id, "parent-session");
        assert_eq!(request.cwd, root.path().canonicalize().unwrap());
        assert_eq!(
            request
                .parent_advertised_tools
                .as_ref()
                .unwrap()
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["Read", "Grep"]
        );
        assert_eq!(request.tools, vec!["Read"]);
        assert_eq!(request.permission_mode.as_deref(), Some("plan"));
    }

    #[test]
    fn ephemeral_agent_roots_are_shared_only_within_one_live_parent() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        let data = dir.path().join("data");
        let mut parent = LocalTools::new_with_config_home(dir.path(), &[], &config).unwrap();
        let mut other = parent.clone();
        assert_eq!(parent.agent_transcript_root(&data), data);
        let one = parent.begin_ephemeral_agent_session().unwrap();
        let two = other.begin_ephemeral_agent_session().unwrap();
        let child = parent.for_subagent(dir.path(), "child").unwrap();
        assert_eq!(child.config_home().unwrap(), config);
        assert_eq!(child.agent_transcript_root(&data), one.path());
        assert_eq!(
            child.tool_results_directory(),
            Some(one.path().join("tool-results"))
        );
        assert_ne!(one.path(), two.path());
        let path = parent.background_tasks().unwrap().output_path("agent");
        assert!(path.starts_with(one.path()));
        std::fs::write(&path, "private output").unwrap();
        assert_eq!(other.background_tasks().unwrap().read_output("agent"), "");
        drop(two);
        assert!(path.is_file());
        drop(one);
        assert!(!path.exists());
    }

    /// A wrong `subagent_type` through the executor is legacy's throw, and the
    /// injected roster is the one consulted.
    #[test]
    fn agent_call_reports_an_unknown_type_from_the_injected_roster() {
        let root = tempfile::tempdir().unwrap();
        let mut tools = LocalTools::new(root.path()).unwrap();
        tools.set_agent_roster(vec![]);
        tools.set_subagent_runner(Arc::new(StaticRunner));
        let result = tools.execute(&call(
            "a3",
            AGENT_TOOL_NAME,
            json!({"description": "d", "prompt": "p", "subagent_type": "ghost"}),
        ));
        assert!(result.is_error, "{}", result.content);
        assert!(
            result
                .content
                .starts_with("Agent type 'ghost' not found. Available agents: "),
            "{}",
            result.content
        );
        assert!(
            result.content.ends_with("Available agents: "),
            "an empty roster must be reported as empty: {:?}",
            result.content
        );
    }

    /// `Agent(x)` deny rules and the `--agent-teams` gate both reach the tool
    /// through the setters rather than being re-derived inside it.
    #[test]
    fn agent_gates_are_configurable_from_the_session() {
        let root = tempfile::tempdir().unwrap();
        let mut tools = LocalTools::new(root.path()).unwrap();
        tools.set_agent_roster(crate::agents::built_in_agents());
        tools.set_subagent_runner(Arc::new(StaticRunner));

        tools.set_agent_type_rules(None, vec!["Explore".to_owned()]);
        let denied = tools.execute(&call(
            "a4",
            AGENT_TOOL_NAME,
            json!({"description": "d", "prompt": "p", "subagent_type": "Explore"}),
        ));
        assert!(denied.is_error);
        assert!(
            denied
                .content
                .contains("has been denied by permission rule 'Agent(Explore)'"),
            "{}",
            denied.content
        );

        tools.set_agent_type_rules(Some(vec!["Plan".to_owned()]), Vec::new());
        let capped = tools.execute(&call(
            "a5",
            AGENT_TOOL_NAME,
            json!({"description": "d", "prompt": "p", "subagent_type": "Explore"}),
        ));
        assert!(capped.is_error, "{}", capped.content);
        assert!(capped.content.contains("not found"), "{}", capped.content);

        // `team_name` without the opt-in is legacy's plan error.
        tools.set_agent_type_rules(None, Vec::new());
        tools.set_agent_swarms_enabled(false);
        let teams = tools.execute(&call(
            "a6",
            AGENT_TOOL_NAME,
            json!({"description": "d", "prompt": "p", "team_name": "core"}),
        ));
        assert_eq!(
            teams.content,
            "Agent Teams is not yet available on your plan."
        );
        assert!(teams.is_error);
    }

    #[test]
    fn inherited_denied_tool_is_absent_from_the_child_pool() {
        let dir = tempfile::tempdir().unwrap();
        let mut parent = LocalTools::new(dir.path()).unwrap();
        parent.set_agent_denied_tool_names(vec!["Write".to_owned()]);
        let mut child = parent.for_subagent(dir.path(), "deny-write").unwrap();
        let result = child.execute(&call("w1", "Write", json!({"file_path":"x","content":"x"})));
        assert!(result.is_error);
        assert_eq!(
            result.content,
            "<tool_use_error>Error: No such tool available: Write</tool_use_error>"
        );
    }

    #[test]
    fn live_team_binding_reaches_preexisting_children_without_mutating_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let child_dir = dir.path().join("child");
        fs::create_dir(&child_dir).unwrap();
        let mut parent =
            LocalTools::new_with_config_home(dir.path(), &[], &dir.path().join("config")).unwrap();
        parent.set_session_id("root-session");
        parent.set_team_identity(TeamIdentity::default());
        let mut child = parent.for_subagent(&child_dir, "ordinary-agent").unwrap();
        let detached = child.team_context();
        let root_task = parent.execute(&call(
            "root-create",
            "TaskCreate",
            json!({"subject": "root-task", "description": "root"}),
        ));
        assert!(!root_task.is_error, "{}", root_task.content);
        let created = parent.execute(&call(
            "team-create",
            "TeamCreate",
            json!({"team_name": "live-team"}),
        ));
        assert!(!created.is_error, "{}", created.content);
        assert_eq!(detached, TeamContext::default());
        assert_eq!(child.team_context(), parent.team_context());
        assert_eq!(child.task_list_id(), "live-team");
        assert_eq!(child.session_id_label(), "root-session");
        assert!(!child.team_identity().is_teammate());
        assert_eq!(child.workspace().root(), child_dir.canonicalize().unwrap());
        assert_eq!(
            parent.workspace().root(),
            dir.path().canonicalize().unwrap()
        );
        let team_task = parent.execute(&call(
            "team-task",
            "TaskCreate",
            json!({"subject": "team-task", "description": "team"}),
        ));
        assert!(!team_task.is_error, "{}", team_task.content);
        let list = child.execute(&call("team-list", "TaskList", json!({})));
        assert!(!list.is_error, "{}", list.content);
        assert!(list.content.contains("team-task"));
        assert!(!list.content.contains("root-task"));
        let deleted = child.execute(&call("child-delete", "TeamDelete", json!({})));
        assert!(!deleted.is_error, "{}", deleted.content);
        assert_eq!(parent.team_context(), TeamContext::default());
        assert_eq!(child.task_list_id(), "root-session");
        assert_eq!(parent.task_list_id(), "root-session");
        let root_list = parent.execute(&call("root-list", "TaskList", json!({})));
        assert!(!root_list.is_error, "{}", root_list.content);
        assert!(root_list.content.contains("root-task"));
        assert!(!root_list.content.contains("team-task"));
    }

    #[test]
    fn failed_team_create_and_refused_delete_preserve_the_shared_binding() {
        let dir = tempfile::tempdir().unwrap();
        let mut parent =
            LocalTools::new_with_config_home(dir.path(), &[], &dir.path().join("config")).unwrap();
        parent.set_session_id("root-session");
        parent.set_team_identity(TeamIdentity::default());
        let mut child = parent.for_subagent(dir.path(), "ordinary-agent").unwrap();
        let created = parent.execute(&call(
            "team-create",
            "TeamCreate",
            json!({"team_name": "live-team"}),
        ));
        assert!(!created.is_error, "{}", created.content);
        let binding = parent.team_context();
        let duplicate = child.execute(&call(
            "duplicate",
            "TeamCreate",
            json!({"team_name": "other-team"}),
        ));
        assert!(duplicate.is_error, "{}", duplicate.content);
        assert_eq!(child.team_context(), binding);
        let store = parent.team_store().unwrap();
        let mut file = store.read_team_file_json("live-team").unwrap();
        if let Some(json_ordered::Json::Array(members)) = file.get_mut("members") {
            members.push(
                json_ordered::Json::parse(r#"{"name":"busy-member","isActive":true}"#).unwrap(),
            );
        } else {
            panic!("team file must contain members");
        }
        store.write_team_file("live-team", &file).unwrap();
        let refused = child.execute(&call("refused-delete", "TeamDelete", json!({})));
        assert!(!refused.is_error, "{}", refused.content);
        let outcome: Value = serde_json::from_str(&refused.content).unwrap();
        assert_eq!(outcome["success"], false);
        assert_eq!(parent.team_context(), binding);
        assert_eq!(child.team_context(), binding);
        assert_eq!(parent.task_list_id(), "live-team");
        assert!(store.team_exists("live-team"));
    }

    #[test]
    fn agent_dispatch_uses_live_team_snapshot_for_the_teammate_guard() {
        let dir = tempfile::tempdir().unwrap();
        let mut parent =
            LocalTools::new_with_config_home(dir.path(), &[], &dir.path().join("config")).unwrap();
        parent.set_session_id("root-session");
        parent.set_team_identity(TeamIdentity::default());
        parent.set_agent_roster(crate::agents::built_in_agents());
        parent.set_agent_swarms_enabled(true);
        parent.set_subagent_runner(Arc::new(StaticRunner));
        let mut child = parent.for_subagent(dir.path(), "ordinary-agent").unwrap();
        let created = parent.execute(&call(
            "team-create",
            "TeamCreate",
            json!({"team_name": "live-team"}),
        ));
        assert!(!created.is_error, "{}", created.content);
        let named = call(
            "named-agent",
            "Agent",
            json!({"name": "named-child", "description": "check", "prompt": "check", "subagent_type": "general-purpose"}),
        );
        let team_guard = child.execute(&named);
        assert!(team_guard.is_error, "{}", team_guard.content);
        assert_eq!(
            team_guard.content,
            agent_tool::AgentRefusal::TeammateSpawnNeedsTeamDomain.message()
        );
        let deleted = parent.execute(&call("parent-delete", "TeamDelete", json!({})));
        assert!(!deleted.is_error, "{}", deleted.content);
        let ordinary = child.execute(&named);
        assert!(!ordinary.is_error, "{}", ordinary.content);
        assert!(ordinary.content.contains("subagent said ok"));
    }

    struct TeamDeletingRunner {
        child: Mutex<LocalTools>,
    }

    impl crate::agents::SubagentRunner for TeamDeletingRunner {
        fn run(
            &self,
            request: &crate::agents::SubagentRequest,
        ) -> anyhow::Result<crate::agents::SubagentOutcome> {
            let mut child = self.child.lock().unwrap();
            {
                let _binding = child
                    .team_context
                    .try_lock()
                    .map_err(|_| anyhow::anyhow!("Agent held the live team lock during the run"))?;
            }
            assert_eq!(child.session_id_label(), "root-session");
            assert_eq!(request.cwd, child.workspace().root());
            assert!(!child.team_identity().is_teammate());
            let result = child.execute(&call("child-delete", "TeamDelete", json!({})));
            assert!(!result.is_error, "{}", result.content);
            Ok(crate::agents::SubagentOutcome {
                content: vec![crate::agents::SubagentTextBlock {
                    text: "child deleted team".to_owned(),
                }],
                ..crate::agents::SubagentOutcome::default()
            })
        }
    }

    #[test]
    fn agent_dispatch_releases_live_team_lock_before_running_a_child() {
        let dir = tempfile::tempdir().unwrap();
        let mut parent =
            LocalTools::new_with_config_home(dir.path(), &[], &dir.path().join("config")).unwrap();
        parent.set_session_id("root-session");
        parent.set_team_identity(TeamIdentity::default());
        parent.set_agent_roster(crate::agents::built_in_agents());
        parent.set_agent_swarms_enabled(true);
        let child = parent.for_subagent(dir.path(), "ordinary-agent").unwrap();
        parent.set_subagent_runner(Arc::new(TeamDeletingRunner {
            child: Mutex::new(child),
        }));
        let created = parent.execute(&call(
            "team-create",
            "TeamCreate",
            json!({"team_name": "live-team"}),
        ));
        assert!(!created.is_error, "{}", created.content);
        let result = parent.execute(&call(
            "agent",
            "Agent",
            json!({"description": "delete", "prompt": "delete the team", "subagent_type": "general-purpose"}),
        ));
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("child deleted team"));
        assert_eq!(parent.team_context(), TeamContext::default());
        assert_eq!(parent.task_list_id(), "root-session");
    }

    struct CompletingBackgroundSpawner;

    impl crate::api::subagent_runner::BackgroundAgentSpawner for CompletingBackgroundSpawner {
        fn spawn_background(
            &self,
            handle: &crate::agents::BackgroundAgentHandle,
            tasks: &BackgroundTasks,
        ) -> Result<crate::api::subagent_runner::BackgroundAgentRun> {
            tasks.set_status(&handle.agent_id, "completed", None)?;
            Ok(
                crate::api::subagent_runner::BackgroundAgentRun::completed_for_test(
                    &handle.agent_id,
                    handle.output_file.clone(),
                ),
            )
        }
    }

    #[test]
    fn background_agent_call_without_spawner_does_not_register_a_task() {
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let mut tools = LocalTools::new_with_config_home(root.path(), &[], home.path()).unwrap();
        tools.set_agent_roster(crate::agents::built_in_agents());
        tools.set_subagent_runner(Arc::new(StaticRunner));
        let result = tools.execute(&call(
            "a7-no-spawner",
            AGENT_TOOL_NAME,
            json!({"description": "d", "prompt": "p", "subagent_type": "general-purpose", "run_in_background": true}),
        ));
        assert!(result.is_error, "{}", result.content);
        assert!(
            result
                .content
                .contains("background agent spawner is not configured")
        );
        assert!(tools.background_tasks().unwrap().ids().is_empty());
    }

    /// `run_in_background` registers the task before invoking the spawner and
    /// reports the launch only after the spawner accepts it.
    #[test]
    fn background_agent_call_registers_a_task_and_reports_the_launch() {
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let mut tools = LocalTools::new_with_config_home(root.path(), &[], home.path()).unwrap();
        tools.set_agent_roster(crate::agents::built_in_agents());
        tools.set_subagent_runner(Arc::new(StaticRunner));
        tools.set_background_spawner(Arc::new(CompletingBackgroundSpawner));
        let result = tools.execute(&call(
            "a7",
            AGENT_TOOL_NAME,
            json!({"description": "d", "prompt": "p", "subagent_type": "general-purpose", "run_in_background": true}),
        ));
        assert!(!result.is_error, "{}", result.content);
        assert!(
            result
                .content
                .starts_with("Async agent launched successfully."),
            "{}",
            result.content
        );
        // The agent is in the registry the other task tools read.
        let background = tools.background_tasks().expect("registry");
        assert_eq!(background.ids().len(), 1, "{:?}", background.ids());
        let task = background.get(&background.ids()[0]).expect("task");
        assert_eq!(task.task_type, "local_agent");
        assert_eq!(task.status, "completed");
        assert_eq!(task.prompt.as_deref(), Some("p"));
    }

    #[test]
    fn legacy_task_output_and_kill_shell_aliases_dispatch() {
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let mut tools = LocalTools::new_with_config_home(root.path(), &[], home.path()).unwrap();
        let background = tools.background_tasks().unwrap();
        let (task, _) = background
            .spawn_shell("echo alias-output", "alias", root.path(), false)
            .unwrap();
        let output = tools.execute(&call(
            "alias-output",
            "BashOutputTool",
            json!({"task_id": task.id, "block": false}),
        ));
        assert!(!output.is_error, "{}", output.content);
        assert!(output.content.contains("<task_type>local_bash</task_type>"));

        let slow = if cfg!(windows) {
            "ping -n 6 127.0.0.1 > NUL"
        } else {
            "sleep 3"
        };
        let (running, _) = background
            .spawn_shell(slow, "alias-stop", root.path(), false)
            .unwrap();
        let stopped = tools.execute(&call(
            "alias-stop",
            "KillShell",
            json!({"task_id": running.id}),
        ));
        assert!(!stopped.is_error, "{}", stopped.content);
        assert!(stopped.content.contains("Successfully stopped task"));
    }

    /// `aliases: [LEGACY_AGENT_TOOL_NAME]` (`AgentTool.tsx:228`): legacy's `Task`
    /// dispatches to Agent, but is never advertised — `toolMatchesName` is a
    /// call-time matcher, not a schema source.
    #[test]
    fn the_legacy_task_alias_dispatches_without_being_advertised() {
        assert!(
            definitions()
                .iter()
                .all(|definition| definition.name != "Task"),
            "aliases must not appear in the advertised list"
        );
        assert!(
            !is_builtin_tool("Task"),
            "is_builtin_tool reports advertised names only"
        );
        // The canonicalizer is the bridge a name-routing caller needs: `Task`
        // resolves to the same predicates as `Agent`.
        assert_eq!(canonical_tool_name("Task"), AGENT_TOOL_NAME);
        assert_eq!(canonical_tool_name(AGENT_TOOL_NAME), AGENT_TOOL_NAME);
        assert_eq!(
            canonical_tool_name("AgentOutputTool"),
            TASK_OUTPUT_TOOL_NAME
        );
        assert_eq!(canonical_tool_name("BashOutputTool"), TASK_OUTPUT_TOOL_NAME);
        assert_eq!(canonical_tool_name("KillShell"), TASK_STOP_TOOL_NAME);
        for alias in ["AgentOutputTool", "BashOutputTool", "KillShell"] {
            assert!(!is_builtin_tool(alias), "aliases are not advertised");
        }
        assert_eq!(canonical_tool_name("Read"), "Read");
        assert!(is_read_only(canonical_tool_name("Task")));
        assert!(is_concurrency_safe(canonical_tool_name("Task")));
        let root = tempfile::tempdir().unwrap();
        let mut tools = LocalTools::new(root.path()).unwrap();
        tools.set_agent_roster(crate::agents::built_in_agents());
        tools.set_subagent_runner(Arc::new(StaticRunner));
        let aliased = tools.execute(&call(
            "t1",
            "Task",
            json!({"description": "d", "prompt": "p", "subagent_type": "general-purpose"}),
        ));
        assert!(!aliased.is_error, "{}", aliased.content);
        assert!(
            aliased.content.contains("subagent said ok"),
            "{}",
            aliased.content
        );
        let canonical = tools.execute(&call(
            "t2",
            AGENT_TOOL_NAME,
            json!({"description": "d", "prompt": "p", "subagent_type": "general-purpose"}),
        ));
        assert!(!canonical.is_error, "{}", canonical.content);
        // Same report body; the agentId trailer differs per run by design.
        for text in [&canonical.content, &aliased.content] {
            assert!(text.contains("subagent said ok"), "{text}");
            assert!(text.contains("<usage>"), "{text}");
        }
    }

    /// Legacy's validateInput rejection envelope for tool-009/010/023/024/031.
    /// The fixture bytes are captured on the real legacy request path in
    /// `.loop/parity-loop/probes/verify-r8-tool-error-wrap/*.result.json`.
    #[test]
    fn r8_validation_failures_match_legacy_tool_use_error_bytes() {
        let cases = [
            (
                "ExitPlanMode",
                json!({}),
                "You are not in plan mode. This tool is only for exiting plan mode after writing a plan. If your plan was already approved, continue with implementation.",
            ),
            (
                "ExitWorktree",
                json!({"action": "keep"}),
                "No-op: there is no active EnterWorktree session to exit. This tool only operates on worktrees created by EnterWorktree in the current session — it will not touch worktrees created manually or in a previous session. No filesystem changes were made.",
            ),
            (
                "TaskOutput",
                json!({"task_id": "r8-missing", "block": false}),
                "No task found with ID: r8-missing",
            ),
            (
                "TaskStop",
                json!({"task_id": "r8-missing"}),
                "No task found with ID: r8-missing",
            ),
            (
                "WebSearch",
                json!({"query": "r8 probe", "allowed_domains": ["example.com"], "blocked_domains": ["example.org"]}),
                "Error: Cannot specify both allowed_domains and blocked_domains in the same request",
            ),
            ("TaskStop", json!({}), "Missing required parameter: task_id"),
        ];
        for (index, (name, input, expected)) in cases.into_iter().enumerate() {
            let (_dir, mut tools) = tools();
            let id = format!("r8-{index}");
            let result = tools.execute(&call(&id, name, input));
            assert!(result.is_error, "{name}: {}", result.content);
            assert_eq!(
                result.content.as_bytes(),
                format!("<tool_use_error>{expected}</tool_use_error>").as_bytes(),
                "{name} validation envelope"
            );
            assert_eq!(
                result.anthropic_block(),
                json!({
                    "type": "tool_result",
                    "tool_use_id": id,
                    "content": format!("<tool_use_error>{expected}</tool_use_error>"),
                    "is_error": true,
                }),
                "{name} request block"
            );
        }
    }

    /// A validation envelope is not a blanket error formatter: task execution
    /// success, shell exit errors and a different tool's call error stay bare.
    #[test]
    fn r8_tool_use_error_envelope_does_not_leak_to_success_or_other_errors() {
        struct EmptySearch;
        impl SearchBackend for EmptySearch {
            fn search(
                &self,
                _query: &str,
                _allowed_domains: &[String],
                _blocked_domains: &[String],
            ) -> Result<Vec<SearchHit>> {
                Ok(Vec::new())
            }
        }

        let (_dir, mut tools) = tools();
        let entered = tools.execute(&call("enter-success", "EnterPlanMode", json!({})));
        assert!(!entered.is_error, "{}", entered.content);
        assert!(entered.content.starts_with("Entered plan mode."));
        assert!(!entered.content.contains("<tool_use_error>"));
        let exited = tools.execute(&call("exit-success", "ExitPlanMode", json!({})));
        assert!(!exited.is_error, "{}", exited.content);
        assert_eq!(
            exited.content,
            "User has approved exiting plan mode. You can now proceed."
        );

        tools.set_search_backend(Arc::new(EmptySearch));
        let searched = tools.execute(&call(
            "search-success",
            "WebSearch",
            json!({"query": "r8 probe"}),
        ));
        assert!(!searched.is_error, "{}", searched.content);
        assert_eq!(
            searched.content,
            "Web search results for query: \"r8 probe\"\n\nNo search results found.\n\n\nREMINDER: You MUST include the sources above in your response to the user using markdown hyperlinks."
        );

        let shell = tools.execute(&call("shell-failure", "Bash", json!({"command": "exit 3"})));
        assert!(shell.is_error);
        assert!(shell.content.contains("Exit code 3"), "{}", shell.content);
        assert!(
            !shell.content.contains("<tool_use_error>"),
            "{}",
            shell.content
        );

        let unrelated = tools.execute(&call(
            "other-error",
            "Read",
            json!({"file_path": "missing-r8"}),
        ));
        assert!(unrelated.is_error);
        assert!(
            !unrelated.content.contains("<tool_use_error>"),
            "{}",
            unrelated.content
        );
    }

    /// Esc (the cancelled flag) must abandon a slow WebSearch backend at
    /// frame cadence instead of waiting out its blocking HTTP timeout.
    #[test]
    fn web_search_cancellation_abandons_a_slow_backend() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        struct SlowSearch;
        impl SearchBackend for SlowSearch {
            fn search(
                &self,
                _query: &str,
                _allowed_domains: &[String],
                _blocked_domains: &[String],
            ) -> Result<Vec<SearchHit>> {
                std::thread::sleep(Duration::from_secs(10));
                Ok(Vec::new())
            }
        }

        let (_dir, mut tools) = tools();
        tools.set_search_backend(Arc::new(SlowSearch));
        let flag = Arc::new(AtomicBool::new(false));
        let flip = Arc::clone(&flag);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            flip.store(true, Ordering::SeqCst);
        });
        let started = Instant::now();
        let call = call("cancel-search", "WebSearch", json!({"query": "slow probe"}));
        let error = tools
            .try_execute_network(&call, &|| flag.load(Ordering::SeqCst))
            .unwrap_err();
        assert!(error.to_string().contains("cancelled"), "{error}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "cancellation took {:?}",
            started.elapsed()
        );
    }

    /// The same validation refusals through legacy's deprecated tool names.
    #[test]
    fn r8_task_aliases_use_the_canonical_validation_envelope() {
        let (_dir, mut tools) = tools();
        for (name, input) in [
            (
                "BashOutputTool",
                json!({"task_id": "r8-missing", "block": false}),
            ),
            ("KillShell", json!({"task_id": "r8-missing"})),
        ] {
            let result = tools.execute(&call("r8-alias", name, input));
            assert_eq!(
                result.content,
                "<tool_use_error>No task found with ID: r8-missing</tool_use_error>"
            );
            assert!(result.is_error);
        }
    }

    /// `ToolSearch` is advertised by the host layers (`main.rs` pushes
    /// `tool_search::definition(false)` when the mode gate is on,
    /// `src/tools.ts:249`), but until this arm it was registered nowhere in
    /// the tools layer: not in `definitions()`, not `is_builtin_tool`, and
    /// `try_execute` fell through to `bail!("tool ToolSearch is
    /// unavailable")` — an advertised tool the executor refused. Legacy
    /// dispatches it like any other tool (`ToolSearchTool.ts:304`,
    /// `isEnabled` = the same optimistic gate as the list spread), with
    /// `isReadOnly`/`isConcurrencySafe` both `true` (`:308-313`).
    #[test]
    fn tool_search_is_builtin_and_dispatches_through_local_tools() {
        assert!(is_builtin_tool(tool_search::TOOL_SEARCH_TOOL_NAME));
        assert!(is_read_only(tool_search::TOOL_SEARCH_TOOL_NAME));
        assert!(is_concurrency_safe(tool_search::TOOL_SEARCH_TOOL_NAME));
        // The 28-entry table is untouched: `definitions()` has no ToolSearch axis.
        // The gate (`isToolSearchEnabledOptimistic`) is environment-dependent, so
        // pushing it from a static table would be right in one shell and wrong in
        // another; see the comment at the push site.
        assert!(
            definitions()
                .iter()
                .all(|definition| definition.name != tool_search::TOOL_SEARCH_TOOL_NAME),
            "definitions() must keep its 28-entry contract"
        );
        let (_dir, mut tools) = tools();
        // `LSP` covers the `shouldDefer` built-in, the `mcp__` name the
        // deferred-MCP rule, and `Read` the already-loaded `select:` path.
        tools.set_advertised_tools(vec![
            "Read".to_owned(),
            lsp_tool::LSP_TOOL_NAME.to_owned(),
            "mcp__slack__post_message".to_owned(),
        ]);
        let selected = tools.execute(&call(
            "s1",
            tool_search::TOOL_SEARCH_TOOL_NAME,
            json!({"query": "select:LSP", "max_results": 5}),
        ));
        assert!(!selected.is_error, "{}", selected.content);
        let selected: Value = serde_json::from_str(&selected.content).unwrap();
        assert_eq!(selected["matches"], json!(["LSP"]));
        // Keyword search scores the deferred set: `slack` matches the MCP
        // name part even with no local description to score against.
        let keyword = tools.execute(&call(
            "s2",
            tool_search::TOOL_SEARCH_TOOL_NAME,
            json!({"query": "slack", "max_results": 5}),
        ));
        assert!(!keyword.is_error, "{}", keyword.content);
        let keyword: Value = serde_json::from_str(&keyword.content).unwrap();
        assert_eq!(keyword["matches"], json!(["mcp__slack__post_message"]));
        // `searchHint` (`LSPTool.ts:129`) is the only place the plural word
        // "definitions" appears: the description says "Find where a symbol is
        // defined", and the name parts are just `lsp`. A word-boundary query on
        // "definitions" therefore proves the hint reached the pool and scored
        // its legacy +4 (`ToolSearchTool.ts:282-285`).
        let hinted = tools.execute(&call(
            "s2b",
            tool_search::TOOL_SEARCH_TOOL_NAME,
            json!({"query": "definitions", "max_results": 5}),
        ));
        assert!(!hinted.is_error, "{}", hinted.content);
        let hinted: Value = serde_json::from_str(&hinted.content).unwrap();
        assert_eq!(hinted["matches"], json!(["LSP"]));
        // A missing `query` is a validation error, never "unavailable".
        let invalid = tools.execute(&call("s3", tool_search::TOOL_SEARCH_TOOL_NAME, json!({})));
        assert!(invalid.is_error);
        assert!(
            !invalid.content.contains("unavailable"),
            "ToolSearch must dispatch, not bail: {}",
            invalid.content
        );
    }

    /// The cron trio reaches the advertised pool through
    /// `cron::append_advertised`, not through `definitions()`. The local
    /// executor builds its search pool from `definitions()` plus LSP, so a cron
    /// name used to land in the `definition == None` arm with an empty
    /// description and `deferred == false`: keyword search (which only scans
    /// deferred tools) could never find it, although `select:` could. The tool
    /// declares `shouldDefer: true`, so the hint/description must be in the
    /// pool too.
    #[test]
    fn cron_tools_are_keyword_searchable_through_local_tools() {
        let (_dir, mut tools) = tools();
        tools.set_advertised_tools(vec![
            "Read".to_owned(),
            cron::CRON_CREATE_TOOL_NAME.to_owned(),
        ]);
        let result = tools.execute(&call(
            "cron",
            tool_search::TOOL_SEARCH_TOOL_NAME,
            json!({"query": "cron", "max_results": 5}),
        ));
        assert!(!result.is_error, "{}", result.content);
        let result: Value = serde_json::from_str(&result.content).unwrap();
        assert_eq!(
            result["matches"],
            json!([cron::CRON_CREATE_TOOL_NAME]),
            "the deferred cron tool must be keyword-searchable: {}",
            result["matches"]
        );
        assert_eq!(result["total_deferred_tools"], json!(1));
    }

    /// `searchHint` (`src/Tool.ts:378`) is the curated capability phrase
    /// `ToolSearch` scores at +4 (`ToolSearchTool.ts:282-285`). It rides on the
    /// advertised definition, is copied onto the searchable pool, and is absent
    /// exactly where legacy declares none (`ToolSearchTool` itself,
    /// `_meta`-less MCP tools).
    #[test]
    fn search_hints_are_carried_on_definitions_and_the_pool() {
        assert_eq!(tool_search_hint("LSP"), Some(lsp_tool::SEARCH_HINT));
        assert_eq!(
            tool_search_hint("Read"),
            Some("read files, images, PDFs, notebooks")
        );
        assert_eq!(tool_search_hint("NoSuchTool"), None);
        // The two MCP resource tools advertise the `…Tool` suffix legacy's
        // `prompt.ts:1` / `ReadMcpResourceTool.ts:60` use, so those are the keys
        // the table must answer for (`ListMcpResourcesTool.ts:52`,
        // `ReadMcpResourceTool.ts:61`). The unprefixed component names never
        // reach `family_tool_definitions`.
        assert_eq!(
            tool_search_hint(crate::mcp::LIST_MCP_RESOURCES_TOOL_NAME),
            Some("list resources from connected MCP servers")
        );
        assert_eq!(
            tool_search_hint(crate::mcp::READ_MCP_RESOURCE_TOOL_NAME),
            Some("read a specific MCP resource by URI")
        );
        assert_eq!(
            lsp_tool::definition().search_hint.as_deref(),
            Some(lsp_tool::SEARCH_HINT)
        );

        let advertised = definitions();
        let read = advertised
            .iter()
            .find(|definition| definition.name == "Read")
            .expect("Read is advertised");
        assert_eq!(
            read.search_hint.as_deref(),
            Some("read files, images, PDFs, notebooks")
        );
        let task_create = advertised
            .iter()
            .find(|definition| definition.name == task_store::TASK_CREATE_TOOL_NAME)
            .expect("TaskCreate is advertised");
        assert_eq!(
            task_create.search_hint.as_deref(),
            Some("create a task in the task list")
        );
        assert_eq!(
            tool_search::definition(false).search_hint,
            None,
            "ToolSearchTool.ts declares no searchHint"
        );
        // The hint is model-search metadata, not part of the API tool block.
        assert!(
            read.as_json().get("search_hint").is_none(),
            "as_json must not leak the hint to the provider"
        );

        // The table is the single lookup: duplicate rows would make the result
        // depend on order, and a padded value would never match a word-boundary
        // term the way legacy's trimmed literal does.
        let mut names: Vec<&str> = TOOL_SEARCH_HINTS.iter().map(|(name, _)| *name).collect();
        let rows = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), rows, "duplicate search hint rows");
        for (name, hint) in TOOL_SEARCH_HINTS {
            assert!(!hint.is_empty(), "{name}");
            assert_eq!(hint.trim(), hint, "{name}: legacy values have no padding");
        }
    }

    /// Every key in [`TOOL_SEARCH_HINTS`] must be a name a provider here
    /// actually advertises. The lookup at
    /// [`definitions_with_swarms_and_tool_search`] is an exact, case-sensitive
    /// comparison, so one wrong character is a silent drop with no compile error
    /// and no failing test unless the table itself is checked — which is how the
    /// two MCP resource hints went missing: the rows said
    /// `ListMcpResources`/`ReadMcpResource` while `mcp::family_tool_definitions`
    /// advertises `ListMcpResourcesTool`/`ReadMcpResourceTool`.
    ///
    /// The name pool is a union, not [`definitions`]: `LSP`, the cron trio,
    /// `RemoteTrigger`, `StructuredOutput`, `SendUserMessage`, `discover_skills`
    /// and the MCP resource pair are appended by their own gates, and some of
    /// those gates are off in this build. Their keys are still legitimate —
    /// legacy declares the `searchHint` on the tool object, not on the enabled
    /// instance — so the assertion is against every name a provider can hand the
    /// host, gated or not.
    #[test]
    fn every_search_hint_key_names_an_advertised_tool() {
        let mut advertised: Vec<String> = definitions_with_swarms_and_tool_search(true, true)
            .into_iter()
            .map(|definition| definition.name)
            .collect();
        advertised.extend(
            cron::advertised_definitions()
                .into_iter()
                .map(|definition| definition.name),
        );
        advertised.extend(
            [
                lsp_tool::LSP_TOOL_NAME,
                remote_trigger::REMOTE_TRIGGER_TOOL_NAME,
                brief_tool::BRIEF_TOOL_NAME,
                discover_skills::DISCOVER_SKILLS_TOOL_NAME,
                synthetic_output::SYNTHETIC_OUTPUT_TOOL_NAME,
                crate::mcp::LIST_MCP_RESOURCES_TOOL_NAME,
                crate::mcp::READ_MCP_RESOURCE_TOOL_NAME,
            ]
            .into_iter()
            .map(str::to_owned),
        );
        for (name, _) in TOOL_SEARCH_HINTS {
            assert!(
                advertised
                    .iter()
                    .any(|candidate| candidate.as_str() == name),
                "{name} is not a name any provider advertises, so its `searchHint` \
                 can never attach (`tool_search_hint` matches exactly)"
            );
        }
    }

    /// Every host builds its deferred index from [`searchable_tool`], so the
    /// legacy hint must survive that projection. The query below is the
    /// observable difference: LSP's description never contains the plural word
    /// "definitions", so a match can only come from the `searchHint`
    /// (`LSPTool.ts:129`) scoring its legacy +4
    /// (`ToolSearchTool.ts:282-285`).
    #[test]
    fn every_measured_builtin_should_defer_name_is_classified() {
        // Measured through the real legacy getAllBaseTools() table under bun
        // with ENABLE_TOOL_SEARCH=1 and CLAUDE_CODE_ENABLE_TASKS=1. The
        // tool_search prompt's ToolSearch exception must remain unloaded.
        let deferred = [
            "TaskOutput",
            "ExitPlanMode",
            "NotebookEdit",
            "WebFetch",
            "TodoWrite",
            "WebSearch",
            "TaskStop",
            "AskUserQuestion",
            "EnterPlanMode",
            "TaskCreate",
            "TaskGet",
            "TaskUpdate",
            "TaskList",
            "EnterWorktree",
            "ExitWorktree",
            "SendMessage",
            "ListMcpResourcesTool",
            "ReadMcpResourceTool",
        ];
        for name in deferred {
            assert!(is_deferred_tool(name, false), "{name} must defer");
            assert!(searchable_tool(&ToolDefinition::new(name, "", json!({})), false).deferred);
        }
        for name in ["Agent", "Bash", "Read", "Skill", "ToolSearch"] {
            assert!(!is_deferred_tool(name, false), "{name} must stay loaded");
        }
        // `alwaysLoad` belongs to the caller's MCP verdict, never to a lossy
        // name rewrite. No escaped-name or plugin-scoping aliases are created.
        assert!(!is_deferred_tool("mcp__one__read", false));
        assert!(is_deferred_tool("mcp__one__read", true));
    }

    #[test]
    fn the_deferred_search_projection_carries_the_legacy_hint() {
        let definition = lsp_tool::definition();
        assert!(
            !definition
                .description
                .to_lowercase()
                .contains("definitions"),
            "the hint-only query must not be satisfiable from the description"
        );
        let searchable = searchable_tool(&definition, true);
        assert_eq!(searchable.name, lsp_tool::LSP_TOOL_NAME);
        assert!(searchable.deferred);
        assert_eq!(
            searchable.search_hint.as_deref(),
            Some(lsp_tool::SEARCH_HINT)
        );
        let result = tool_search::execute(
            &json!({"query": "definitions"}),
            std::slice::from_ref(&searchable),
            &[&searchable],
            &[],
        )
        .expect("tool search runs");
        let result: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(result["matches"], json!([lsp_tool::LSP_TOOL_NAME]));
    }

    /// `AgentTool` is a `z.object`, not a `z.strictObject`, so unknown fields are
    /// stripped rather than rejected — and `cwd` in particular is a real field
    /// legacy's `AgentToolInput` always declares even though the advertised
    /// schema omits it under `KAIROS=false`.
    #[test]
    fn agent_input_accepts_extra_fields_and_cwd() {
        let root = tempfile::tempdir().unwrap();
        let mut tools = LocalTools::new(root.path()).unwrap();
        tools.set_agent_roster(crate::agents::built_in_agents());
        tools.set_subagent_runner(Arc::new(StaticRunner));
        let result = tools.execute(&call(
            "a8",
            AGENT_TOOL_NAME,
            json!({"description": "d", "prompt": "p", "cwd": root.path().display().to_string()}),
        ));
        assert!(!result.is_error, "{}", result.content);
        // A missing required field is still an error, with the parser's text.
        let missing = tools.execute(&call("a9", AGENT_TOOL_NAME, json!({"description": "d"})));
        assert!(missing.is_error, "{}", missing.content);
        assert!(
            missing.content.contains("non-empty prompt"),
            "{}",
            missing.content
        );
        assert!(agent_tool::ACCEPTED_FIELDS.contains(&"cwd"));
        assert!(
            !agent_tool::OPTIONAL_FIELDS.contains(&"cwd"),
            "cwd is omitted from the advertised schema by KAIROS=false"
        );
    }

    #[test]
    fn read_range_and_replace_all_keep_snapshot_and_ids() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.txt"), "one\ntwo\ntwo\n").unwrap();
        let mut tools = LocalTools::new(root.path()).unwrap();
        let ranged = tools.execute(&call(
            "read-1",
            "Read",
            json!({"file_path":"a.txt", "offset":2, "limit":1}),
        ));
        assert_eq!(ranged.content, expected_read("2\ttwo"));
        let edit = tools.execute(&call("edit-1", "Edit", json!({"file_path":"a.txt", "old_string":"two", "new_string":"TWO", "replace_all":true})));
        assert!(!edit.is_error);
        assert_eq!(
            fs::read_to_string(root.path().join("a.txt")).unwrap(),
            "one\nTWO\nTWO\n"
        );
    }

    #[test]
    fn read_edit_write_conflicts_and_results_keep_ids() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.txt"), "hello").unwrap();
        let mut tools = LocalTools::new(root.path()).unwrap();
        let edit = call(
            "edit-1",
            "Edit",
            json!({"file_path":"a.txt","old_string":"hello","new_string":"world"}),
        );
        assert!(tools.execute(&edit).is_error);
        assert_eq!(
            tools
                .execute(&call("read-1", "Read", json!({"file_path":"a.txt"})))
                .content,
            expected_read("1\thello")
        );
        fs::write(root.path().join("a.txt"), "changed externally").unwrap();
        assert!(tools.execute(&edit).is_error);
        tools.execute(&call("read-2", "Read", json!({"file_path":"a.txt"})));
        let edit = call(
            "edit-2",
            "Edit",
            json!({"file_path":"a.txt","old_string":"changed externally","new_string":"world"}),
        );
        let result = tools.execute(&edit);
        assert!(!result.is_error);
        assert_eq!(result.anthropic_block()["tool_use_id"], "edit-2");
        assert_eq!(
            fs::read_to_string(root.path().join("a.txt")).unwrap(),
            "world"
        );
        let bad = tools.execute(&call("bad", "NoSuchTool", json!({})));
        assert!(bad.is_error);
        assert_eq!(bad.anthropic_block()["tool_use_id"], "bad");
    }

    /// The dispatcher half of the image wire shape, proven INSIDE the crate: the
    /// call goes through the same `execute_with_cancel` → `try_execute` →
    /// `file_tools::execute_capturing_blocks` chain the CLI drives, so the
    /// one-call side channel is exercised rather than assumed. `tests/read_image_
    /// wire_fixture.rs` proves the same thing black-box against a mock endpoint;
    /// this is the half that names the mechanism, so a regression here points at
    /// the plumbing and not at the transport.
    #[test]
    fn read_of_an_image_returns_a_result_whose_wire_block_is_an_array() {
        use base64::Engine;
        let root = tempfile::tempdir().unwrap();
        // The 8x8 golden PNG — 163 bytes and not valid UTF-8, which is the whole
        // reason this arm exists.
        let png = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/golden/read_image_oracle_tiny.png");
        let bytes = fs::read(&png).expect("the golden PNG is in the tree");
        fs::write(root.path().join("pic.png"), &bytes).unwrap();
        let mut tools = LocalTools::new(root.path()).unwrap();
        let result = tools.execute(&call("pic1", "Read", json!({"file_path": "pic.png"})));
        assert!(!result.is_error, "{}", result.content);
        let blocks = result
            .content_blocks
            .as_ref()
            .unwrap_or_else(|| panic!("THE SIDE CHANNEL DROPPED THE BLOCKS: {:?}", result.content));
        assert_eq!(blocks.len(), 1, "{blocks:?}");
        assert_eq!(blocks[0]["type"], "image", "{blocks:?}");
        assert_eq!(blocks[0]["source"]["type"], "base64", "{blocks:?}");
        assert_eq!(blocks[0]["source"]["media_type"], "image/png", "{blocks:?}");
        // The payload is the FILE'S OWN base64, not a description of it. This is
        // the assertion that fails if the producer or the plumbing regressed.
        assert_eq!(
            blocks[0]["source"]["data"].as_str().unwrap(),
            base64::engine::general_purpose::STANDARD.encode(&bytes),
            "the delivered pixels are not the file's bytes"
        );
        // And `anthropic_block` — the one place the wire shape is decided — emits
        // the ARRAY, not the string.
        let block = result.anthropic_block();
        assert_eq!(block["content"], json!(blocks), "{block}");
        assert_eq!(block.get("is_error"), None, "{block}");
        assert_eq!(block["tool_use_id"], "pic1", "{block}");
    }

    /// The one-call lifetime of that side channel: a text call immediately after
    /// an image call must NOT inherit its blocks. Without the clear-on-entry this
    /// is the bug that would send the same picture for every following tool.
    #[test]
    fn a_text_result_following_an_image_read_carries_no_inherited_blocks() {
        let root = tempfile::tempdir().unwrap();
        let png = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/golden/read_image_oracle_tiny.png");
        fs::write(root.path().join("pic.png"), fs::read(&png).unwrap()).unwrap();
        fs::write(root.path().join("a.txt"), "plain text").unwrap();
        let mut tools = LocalTools::new(root.path()).unwrap();
        let image = tools.execute(&call("i1", "Read", json!({"file_path": "pic.png"})));
        assert!(
            image.content_blocks.is_some(),
            "precondition: the image carried blocks"
        );
        let text = tools.execute(&call("t1", "Read", json!({"file_path": "a.txt"})));
        assert_eq!(
            text.content_blocks, None,
            "a stale image leaked into the next result"
        );
        assert_eq!(
            text.content,
            expected_read("1\tplain text"),
            "{}",
            text.content
        );
        // And a WRITE after an image is text-shaped too.
        let written = tools.execute(&call(
            "w1",
            "Write",
            json!({"file_path":"b.txt","content":"made"}),
        ));
        assert_eq!(written.content_blocks, None);
    }

    /// `ToolResult::mcp` — the array stays an array, the string stays a string.
    #[test]
    fn an_mcp_array_content_keeps_the_array_wire_shape() {
        let array = json!([{"type":"text","text":"one"},{"type":"text","text":"two"}]);
        let result = ToolResult::mcp("m1", &array, false);
        let block = result.anthropic_block();
        assert_eq!(
            block["content"], array,
            "the array was flattened again: {block}"
        );
        assert_eq!(block.get("is_error"), None, "{block}");
        // The text half is the projection, for the readers that cannot render it.
        assert_eq!(result.content, "one\ntwo");

        // A server's IMAGE block, which is the case that used to lose its pixels.
        let with_image = json!([{"type":"image","source":{"type":"base64","data":"AAAA","media_type":"image/png"}}]);
        let image_result = ToolResult::mcp("m2", &with_image, false);
        assert_eq!(image_result.anthropic_block()["content"], with_image);
        assert_eq!(image_result.content, "[image]");

        // Non-array content is legacy's string arm and must stay a plain string:
        // the `toolResult` shorthand is `String(...)` and `structuredContent` is
        // `jsonStringify(...)`, and `transform_mcp_result` has ALREADY made those
        // into text (`rust/mcp.rs:2277`, `:2286`), so `content` arrives here as a
        // `Value::String` whose TEXT is the payload.
        //
        // This assertion used to read `assert_eq!(text.content, "\"hello\"")`
        // with the message "byte-identical to the old to_string()". It was
        // written while `content` was still the RAW REPLY OBJECT — the
        // pre-transform port at `main.rs`, where `to_string()` of an object has
        // no quoting to lose — and so it pinned the refactor's equivalence to
        // the OLD behaviour rather than to legacy. Once r58-mcpnorm routed the
        // transform, that equivalence became the double-encode bug
        // (`tests/mcp_content_normalization_fixture.rs`
        // header, "Still open" item 2 and the UNAPPLIED-HUNK section): a quoted
        // string on the wire means the payload is JSON-encoded twice and the
        // model reads `"{\"note\":\"done\"}"` where legacy
        // (`MCPTool.ts:69-75` + `client.ts:2664`) sends `{"note":"done"}`.
        let text = ToolResult::mcp("m3", &json!("hello"), false);
        assert_eq!(
            text.content, "hello",
            "a string content must not be re-quoted (`to_string()` of a \
             `Value::String` adds a JSON string layer legacy never sends)"
        );
        assert_eq!(text.content_blocks, None);
        assert_eq!(text.anthropic_block()["content"], "hello");
        // The fallback arm, for a value the routed transform cannot produce (both
        // string shells are already stringified at `mcp.rs:2277`/`:2286`). It keeps
        // the base arm's JSON text; note this is NOT a claim that legacy's
        // `String(result.toolResult)` yields JSON for an object — in JS it yields
        // `"[object Object]"` — it pins that the only shape this arm can receive
        // here reaches the wire unchanged from before the string arm was split out.
        let object = ToolResult::mcp("m3b", &json!({"a": 1}), false);
        assert_eq!(object.content, "{\"a\":1}");
        assert_eq!(object.content_blocks, None);
        // The `is_error` tri-state survives both non-array arms.
        let failed_text = ToolResult::mcp("m3c", &json!("boom"), true);
        assert_eq!(failed_text.anthropic_block()["content"], "boom");
        assert_eq!(failed_text.anthropic_block()["is_error"], json!(true));

        // The error rule survives the refactor: only ever `true`, never `false`.
        let failed = ToolResult::mcp("m4", &array, true);
        assert_eq!(failed.anthropic_block()["is_error"], json!(true));
        let not_failed = ToolResult::mcp("m5", &array, false);
        assert_eq!(not_failed.anthropic_block().get("is_error"), None);
    }

    #[test]
    fn search_and_shell_execute_and_preserve_ids() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("sample.txt"), "unique needle\n").unwrap();
        let mut tools = LocalTools::new(root.path()).unwrap();
        let glob = tools.execute(&call("glob-id", "Glob", json!({"pattern":"*.txt"})));
        assert_eq!(glob.id, "glob-id");
        assert!(!glob.is_error, "{}", glob.content);
        assert!(glob.content.contains("sample.txt"));
        let grep = tools.execute(&call("grep-id", "Grep", json!({"pattern":"unique needle"})));
        assert!(!grep.is_error, "{}", grep.content);
        assert!(grep.content.contains("sample.txt"));
        // `pwd`, not bare `cd`: the discovery contract made Bash a POSIX shell
        // on Windows at r102 (34fc29c, bashProvider.ts:200), and bare `cd` under
        // git-bash means $HOME with no output, so the split here must follow
        // the shell, not the host. Pre-r102 Windows ran `cmd /C`, where bare
        // `cd` prints the cwd with no arg.
        // The command's cwd is the workspace root: prove it by name, not by
        // comparing a `pwd` string, which Git Bash spells POSIX-ly (`/tmp/…`)
        // and Windows never resolves through `Path::canonicalize`. The sample
        // file the shell writes there is the same proof
        // `shell_tools::runs_commands_in_the_workspace…` uses.
        let probe = tools.execute(&call(
            "shell-id",
            "Bash",
            json!({"command":"echo cwd-probe > codeness-cwd-probe.txt"}),
        ));
        assert!(!probe.is_error, "{}", probe.content);
        // The shell arm returns empty text; `maybe_persist_large_tool_result`
        // then applies legacy's empty-content marker (`toolResultStorage.ts:283-295`).
        assert_eq!(probe.content, "(Bash completed with no output)");
        assert_eq!(
            std::fs::read_to_string(root.path().join("codeness-cwd-probe.txt"))
                .unwrap()
                .trim(),
            "cwd-probe",
            "{}",
            probe.content
        );
        if cfg!(windows) {
            let ps = tools.execute(&call(
                "powershell-id",
                "PowerShell",
                json!({"command":"Write-Output cwd-probe-ps"}),
            ));
            assert_eq!(ps.id, "powershell-id");
            assert!(!ps.is_error, "{}", ps.content);
            // r141/powerfollow replaced the labelled `exit code:/stdout:/stderr:`
            // body with legacy's merged-stream mapper
            // (`PowerShellTool.tsx:399-436`): success text is the command's
            // output and only a semantic failure carries `Exit code N`. The
            // command writes a real marker because `Get-Location` produced no
            // capturable text under this runner; the old `exit code: 0` came
            // from the synthesised label, not from the child.
            assert!(
                ps.content.contains("cwd-probe-ps"),
                "PowerShell output: {}",
                ps.content
            );
            assert!(
                !ps.content.contains("Exit code"),
                "success carried error text: {}",
                ps.content
            );
        }
    }

    #[test]
    fn process_failure_preserves_exit_code_and_marks_tool_error() {
        let (_dir, mut tools) = tools();
        // `exit 7`, not `exit /b 7`: the Bash tool is the discovered POSIX shell
        // on Windows (see the `pwd` note above), and `exit /b` is cmd syntax
        // that bash rejects with exit 2. The cmd spelling still belongs to
        // `BackgroundTasks::spawn_shell`'s Windows `cmd /C` arm, whose test
        // keeps its own `exit /b 7`.
        let result = tools.execute(&call("failed", "Bash", json!({"command":"exit 7"})));
        assert!(result.is_error);
        assert_eq!(result.id, "failed");
        assert_eq!(result.content, "Exit code 7");
    }

    #[test]
    fn additional_workspace_roots_allow_tools_without_escape() {
        let root = tempfile::tempdir().unwrap();
        let extra = tempfile::tempdir().unwrap();
        fs::write(extra.path().join("outside.txt"), "extra root").unwrap();
        let mut tools =
            LocalTools::new_with_roots(root.path(), &[extra.path().to_path_buf()]).unwrap();
        let result = tools.execute(&call(
            "extra-read",
            "Read",
            json!({"file_path": extra.path().join("outside.txt").to_string_lossy()}),
        ));
        assert!(!result.is_error, "{}", result.content);
        // PROTO-008: a non-opus-4-6 Read result carries legacy's 340 B malware
        // reminder (`FileReadTool.ts:730`), so the focused assertion keeps it.
        assert_eq!(
            result.content,
            format!(
                "1\textra root{}",
                file_tools::CYBER_RISK_MITIGATION_REMINDER
            )
        );
        let denied = tools.execute(&call(
            "denied-read",
            "Read",
            json!({"file_path": extra.path().join("missing").join("..").join("secret.txt").to_string_lossy()}),
        ));
        assert!(denied.is_error);
    }

    /// The other half of the `search_limits_are_rejected_before_spawning_rg`
    /// pair that this used to be. Only the *pattern* guards survive on the Grep
    /// path; the `head_limit > 250` bail was removed because it is not legacy
    /// behaviour (see `search_tools::head_limit_above_the_old_cap_is_accepted_and_only_slices`),
    /// so what is asserted here is that an over-cap value now runs instead of
    /// erroring, and that the Glob pattern cap is still enforced.
    #[test]
    fn search_pattern_guards_still_reject_before_spawning_rg() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("sample.txt"), "needle\n").unwrap();
        let mut tools = LocalTools::new(root.path()).unwrap();
        let result = tools.execute(&call(
            "limit",
            "Grep",
            json!({"pattern":"needle", "head_limit":251}),
        ));
        assert!(
            !result.is_error,
            "251 is ordinary input now, not a refusal: {}",
            result.content
        );
        let oversize = tools.execute(&call(
            "oversize-pattern",
            "Grep",
            json!({"pattern": "a".repeat(4097)}),
        ));
        assert!(oversize.is_error);
        assert!(
            oversize
                .content
                .contains("pattern must be a nonempty string")
        );
    }

    #[test]
    fn grep_content_and_nested_search_remain_workspace_relative() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("nested")).unwrap();
        fs::write(
            root.path().join("nested").join("entry.txt"),
            "unique needle\n",
        )
        .unwrap();
        let mut tools = LocalTools::new(root.path()).unwrap();
        let result = tools.execute(&call(
            "search",
            "Grep",
            json!({
                "pattern":"unique needle", "path":"nested", "output_mode":"content"
            }),
        ));
        assert!(!result.is_error, "{}", result.content);
        assert!(
            result.content.contains("entry.txt:1:unique needle"),
            "{}",
            result.content
        );
        assert!(
            !result.content.contains(&root.path().display().to_string()),
            "{}",
            result.content
        );
    }

    #[test]
    fn searches_reject_workspace_escape_and_cancel() {
        let root = tempfile::tempdir().unwrap();
        let child = root.path().join("child");
        fs::create_dir(&child).unwrap();
        let mut tools = LocalTools::new(&child).unwrap();
        for name in ["Glob", "Grep"] {
            let result = tools.execute(&call("escape", name, json!({"pattern":"*", "path":".."})));
            assert!(result.is_error);
            assert!(result.content.contains("outside the workspace"));
        }
        let result =
            tools.execute_with_cancel(&call("cancel", "Bash", json!({"command":"pwd"})), || true);
        assert!(result.is_error);
        assert!(result.content.contains("cancelled"));
    }

    #[test]
    fn escaping_parent_is_denied() {
        let root = tempfile::tempdir().unwrap();
        let child = root.path().join("child");
        fs::create_dir(&child).unwrap();
        let mut tools = LocalTools::new(&child).unwrap();
        let result = tools.execute(&call("escape", "Read", json!({"file_path":"../outside"})));
        assert!(result.is_error);
        assert!(result.content.contains("outside the workspace"));
    }

    #[test]
    fn session_tools_dispatch_through_the_executor() {
        let (_dir, mut tools) = tools();
        let todo = tools.execute(&call(
            "todo",
            "TodoWrite",
            json!({"todos":[{"content":"a","status":"pending","activeForm":"a"}]}),
        ));
        assert!(!todo.is_error, "{}", todo.content);
        assert!(
            todo.content
                .starts_with("Todos have been modified successfully.")
        );
        assert_eq!(tools.todos().len(), 1);

        let enter = tools.execute(&call("enter", "EnterPlanMode", json!({})));
        assert!(!enter.is_error, "{}", enter.content);
        assert_eq!(tools.plan_mode(), PermissionMode::Plan);

        let exit = tools.execute(&call("exit", "ExitPlanMode", json!({})));
        assert!(!exit.is_error, "{}", exit.content);
        assert_eq!(tools.plan_mode(), PermissionMode::Default);
        assert!(
            exit.content
                .contains("User has approved exiting plan mode.")
        );

        let questions = tools.execute(&call(
            "ask",
            "AskUserQuestion",
            json!({
                "questions": [{"question":"Q?","header":"h","options":[
                    {"label":"a","description":"a"},{"label":"b","description":"b"}]}],
                "answers": {"Q?": "a"}
            }),
        ));
        assert!(!questions.is_error, "{}", questions.content);
        assert!(questions.content.contains("\"Q?\"=\"a\""));

        let unknown_skill = tools.execute(&call("skill", "Skill", json!({"skill":"nope"})));
        assert!(unknown_skill.is_error);
        assert!(unknown_skill.content.contains("Unknown skill"));
    }

    struct DispatchRunner {
        seen: std::sync::Mutex<Vec<crate::agents::SubagentRequest>>,
    }

    impl crate::agents::SubagentRunner for DispatchRunner {
        fn run(
            &self,
            request: &crate::agents::SubagentRequest,
        ) -> anyhow::Result<crate::agents::SubagentOutcome> {
            self.seen
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(request.clone());
            Ok(crate::agents::SubagentOutcome {
                content: vec![crate::agents::SubagentTextBlock {
                    text: "fork report".to_owned(),
                }],
                last_assistant_message: Some("fork report".into()),
                ..Default::default()
            })
        }
    }

    #[test]
    fn forked_skill_dispatch_uses_the_injected_runner_without_parent_injection() {
        let (dir, mut tools) = tools();
        let root = dir.path().join(".codeness").join("skills");
        let skill = root.join("forked");
        fs::create_dir_all(&skill).unwrap();
        fs::write(
            skill.join("SKILL.md"),
            "---\ndescription: d\ncontext: fork\nallowed-tools: [Read]\n---\nFork body\n",
        )
        .unwrap();
        tools.skill_sources_mut().add_dir(root);
        tools.set_agent_roster(crate::agents::built_in_agents());
        let runner = Arc::new(DispatchRunner {
            seen: std::sync::Mutex::new(Vec::new()),
        });
        tools.set_subagent_runner(runner.clone());

        let result = tools.execute(&call("fork", "Skill", json!({"skill": "forked"})));
        assert!(!result.is_error, "{}", result.content);
        assert_eq!(
            result.content,
            "Skill \"forked\" completed (forked execution).\n\nResult:\nfork report"
        );
        let seen = runner
            .seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(seen.len(), 1, "the injected runner must receive the fork");
        assert_eq!(seen[0].agent_type, "general-purpose");
        assert!(seen[0].prompt.contains("Fork body"));
        assert!(!seen[0].is_async);
        // `executeForkedSkill` reports only the child's result; its prompt is
        // not a parent user turn and its grants are not parent grants.
        assert!(
            tools.last_skill_invocation().is_none(),
            "a forked skill must not be injected into the parent conversation"
        );
    }

    #[test]
    fn input_validation_rejects_unknown_and_missing_keys() {
        let (_dir, mut tools) = tools();
        let unknown = tools.execute(&call("u", "TodoWrite", json!({"todos":[], "extra":1})));
        assert!(unknown.is_error);
        let missing = tools.execute(&call("m", "WebFetch", json!({"url":"https://x.com"})));
        assert!(missing.is_error);
        assert!(missing.content.contains("prompt"), "{}", missing.content);
        // ExitPlanMode is a passthrough schema, so injected fields are accepted.
        let passthrough = tools.execute(&call(
            "p",
            "ExitPlanMode",
            json!({"planFilePath":"/tmp/x.md"}),
        ));
        assert!(passthrough.is_error);
        assert!(passthrough.content.contains("not in plan mode"));
    }

    #[test]
    fn concurrency_and_read_only_classification_matches_legacy() {
        for name in [
            "Read",
            "Glob",
            "Grep",
            "WebFetch",
            "WebSearch",
            "AskUserQuestion",
            "EnterPlanMode",
            "ExitPlanMode",
        ] {
            assert!(is_concurrency_safe(name), "{name}");
        }
        for name in [
            "Edit",
            "Write",
            "Bash",
            "PowerShell",
            "NotebookEdit",
            "TodoWrite",
            "Skill",
        ] {
            assert!(!is_concurrency_safe(name), "{name}");
        }
        assert!(is_read_only("Read"));
        assert!(is_read_only("WebFetch"));
        assert!(is_read_only("AskUserQuestion"));
        assert!(is_read_only("EnterPlanMode"));
        assert!(!is_read_only("TodoWrite"));
        assert!(!is_read_only("Write"));
        assert!(!is_read_only("ExitPlanMode"));
        assert!(!is_read_only("Skill"));
    }

    /// The read-only answer's *unwired* half, stated as a measurement rather
    /// than a claim.
    ///
    /// `is_read_only_call` has no production caller. The lane that asked
    /// whether one should exist concluded "no" for the Bash/MCP sites, because
    /// those answers are input-dependent or carried by
    /// `McpToolDefinition.read_only`, and this predicate returns a literal
    /// `false` for them. PowerShell is the exception whose answer IS the
    /// input-dependent read-only predicate, delegated to the one shared
    /// implementation (`powershell_read_only_auto_allow`). The `Config` arm is
    /// the other exception whose legacy consumer genuinely differs:
    /// `ConfigTool.checkPermissions` (`ConfigTool.ts:98-107`) allows a GET and
    /// asks a SET, while the port's `Permissions::decide_rule` reaches the mode
    /// baseline and asks BOTH, because `builtin_kind`
    /// (`permissions.rs:1082`) classifies neither `Config` nor `SendMessage`.
    ///
    /// This test drives both seams so the note's claim cannot quietly rot:
    /// the predicate's per-arm answers on one side, and the policy's actual
    /// outcome for the same calls on the other. If `Config` is later wired
    /// through `is_read_only_call` (NOTES.md handoff H3), the second half of
    /// this test is what must change.
    #[test]
    fn read_only_call_arms_and_the_policy_disagree_only_where_legacy_does() {
        // --- the predicate's own arms -------------------------------------
        // Input-dependent arms: these are the three names for which the
        // answer can differ from `is_read_only(name)`.
        assert!(is_read_only_call(
            CONFIG_TOOL_NAME,
            &json!({"setting": "theme"})
        ));
        assert!(!is_read_only_call(
            CONFIG_TOOL_NAME,
            &json!({"setting": "theme", "value": "dark"})
        ));
        assert!(is_read_only_call(
            SEND_MESSAGE_TOOL_NAME,
            &json!({"to": "peer", "message": "hi"})
        ));
        assert!(!is_read_only_call(
            SEND_MESSAGE_TOOL_NAME,
            &json!({"to": "peer", "message": {"type": "shutdown_request"}})
        ));
        // PowerShell delegates to the one shared predicate, so a read-only
        // call answers true and a splice does not. `Get-Location` is also in
        // the lexical fallback, so this does not depend on a host parser.
        assert!(is_read_only_call(
            "PowerShell",
            &json!({"command": "Get-Location"})
        ));
        assert!(!is_read_only_call(
            "PowerShell",
            &json!({"command": "Get-Location; Remove-Item x"})
        ));
        // Bash and every MCP tool stay input-free `false` here; Read is the
        // input-free positive. That is the whole reason no legacy consumer can
        // be wired to this predicate for those names.
        assert!(!is_read_only_call("Bash", &json!({"command": "ls"})));
        assert!(is_read_only_call("Read", &json!({"file_path": "a"})));
        // `is_read_only` is canonicalising, so an alias answers the same.
        assert!(is_read_only_call("Task", &json!({})));

        // --- the policy's outcome for the same calls ----------------------
        // `Config` is ant-only advertised (`mod.rs:1211`), so it is absent
        // from the default preset but still a known name once registered the
        // way `main.rs:6698` registers every advertised definition.
        use crate::permissions::{PermissionContext, PermissionDecision, Permissions};
        let mut policy = Permissions::default();
        policy.register_tools([
            CONFIG_TOOL_NAME.to_owned(),
            SEND_MESSAGE_TOOL_NAME.to_owned(),
        ]);
        let context = PermissionContext::default();
        let decide = |name: &str, input: Value| {
            policy.decide_call(
                &ToolCall {
                    id: "c".into(),
                    name: name.into(),
                    input,
                },
                &context,
            )
        };
        // The gap H3 records: legacy allows a Config GET, the port asks.
        assert_eq!(
            decide(CONFIG_TOOL_NAME, json!({"setting": "theme"})),
            PermissionDecision::NeedsApproval,
            "if this now allows, H3 has landed and this test must be updated"
        );
        // And the SET agrees with legacy (ask), so only the GET arm differs.
        assert_eq!(
            decide(
                CONFIG_TOOL_NAME,
                json!({"setting": "theme", "value": "dark"})
            ),
            PermissionDecision::NeedsApproval
        );
    }

    #[test]
    fn forked_executors_share_reads_and_report_concurrency_misuse() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.txt"), "shared").unwrap();
        let mut tools = LocalTools::new(root.path()).unwrap();
        let (read, fork) =
            tools.execute_on_fork(&call("r", "Read", json!({"file_path":"a.txt"})), &|| false);
        assert!(!read.is_error, "{}", read.content);
        assert_eq!(read.content, expected_read("1\tshared"));
        tools.merge_from(&fork);
        assert_eq!(
            tools
                .workspace()
                .snapshot(&root.path().join("a.txt").canonicalize().unwrap()),
            Some("shared")
        );
        let (denied, _) = tools.execute_on_fork(
            &call("w", "Write", json!({"file_path":"a.txt","content":"x"})),
            &|| false,
        );
        assert!(denied.is_error);
        assert!(denied.content.contains("cannot run on a worker fork"));
    }

    #[test]
    fn parallel_batchable_set_is_the_stateless_read_set() {
        for name in ["Read", "Glob", "Grep", "WebFetch", "WebSearch"] {
            assert!(is_parallel_batchable(name), "{name}");
        }
        // Concurrency-safe but stateful: they must break a parallel group.
        for name in ["AskUserQuestion", "EnterPlanMode", "ExitPlanMode"] {
            assert!(is_concurrency_safe(name), "{name}");
            assert!(!is_parallel_batchable(name), "{name}");
        }
        for name in [
            "Edit",
            "Write",
            "Bash",
            "PowerShell",
            "NotebookEdit",
            "TodoWrite",
            "Skill",
        ] {
            assert!(!is_parallel_batchable(name), "{name}");
        }
    }

    #[test]
    fn local_forks_exclude_tools_that_require_owner_registry_dispatch() {
        for name in [
            tool_search::TOOL_SEARCH_TOOL_NAME,
            crate::mcp::LIST_MCP_RESOURCES_TOOL_NAME,
            crate::mcp::READ_MCP_RESOURCE_TOOL_NAME,
            "Config",
        ] {
            assert!(
                is_concurrency_safe_call(name, &json!({})),
                "{name} remains overlap-safe in the streaming scheduler"
            );
            assert!(
                !can_execute_on_local_fork(name, &json!({}), true),
                "{name} needs owner-thread ToolRegistry dispatch"
            );
        }

        for name in ["Read", "Glob", "Grep", "WebFetch", "WebSearch"] {
            assert!(can_execute_on_local_fork(name, &json!({}), true), "{name}");
            assert!(
                !can_execute_on_local_fork(name, &json!({}), false),
                "a denied call must never be sent to a fork: {name}"
            );
        }

        // The original GET is scheduler-safe; a PreToolUse rewrite to a SET
        // stays non-forkable when the final input is classified.
        let get = json!({"key":"model"});
        let set = json!({"key":"model","value":"updated"});
        assert!(is_concurrency_safe_call("Config", &get));
        assert!(!is_concurrency_safe_call("Config", &set));
        assert!(!can_execute_on_local_fork("Config", &set, true));
    }

    #[test]
    fn shell_stage_is_cancellable_and_bounded() {
        let (_dir, mut tools) = tools();
        let result = tools.execute_with_cancel(
            &call(
                "c",
                "Bash",
                json!({"command": if cfg!(windows) {"cd"} else {"pwd"}}),
            ),
            || true,
        );
        assert!(result.is_error);
        assert!(result.content.contains("cancelled"));
    }

    /// The wired Bash permission entry (wave 3). Differential expectations come
    /// from `readonly_corpus` — the same tables the two validators' own suites
    /// use — so these tests pin the composition rule, not new behaviour.
    mod bash_permission {
        use super::super::bash_semantics;
        use super::super::readonly_corpus::*;
        use super::super::*;
        use serde_json::Value;
        use std::fs;

        fn behavior_of(name: &str) -> PermissionBehavior {
            match name {
                "allow" => PermissionBehavior::Allow,
                "ask" => PermissionBehavior::Ask,
                "deny" => PermissionBehavior::Deny,
                _ => PermissionBehavior::Passthrough,
            }
        }

        fn safe_behavior(command: &str) -> PermissionBehavior {
            // `bashCommandIsSafe_DEPRECATED` was captured for the original
            // command and for every split subcommand.
            if let Some(case) = READ_ONLY_CASES
                .iter()
                .chain(BARE_CASES.iter())
                .chain(ANT_CASES.iter())
                .find(|case| case.command == command)
            {
                return behavior_of(case.safe);
            }
            SUBCOMMAND_SAFE
                .iter()
                .find(|(sub, _)| *sub == command)
                .map(|(_, behavior)| behavior_of(behavior))
                .unwrap_or(PermissionBehavior::Passthrough)
        }

        fn validate_stub(
            path: &str,
            _cwd: &str,
            _context: &ToolPermissionContext,
            operation_type: FileOperationType,
        ) -> ResolvedPathCheckResult {
            let op_name = match operation_type {
                FileOperationType::Read => "read",
                FileOperationType::Write => "write",
                FileOperationType::Create => "create",
            };
            let Some((_, _, result_json)) = VALIDATE_TABLE
                .iter()
                .find(|(captured_path, op, _)| *captured_path == path && *op == op_name)
            else {
                panic!("no captured validatePath result for ({path:?}, {op_name})");
            };
            let value: Value =
                serde_json::from_str(result_json).expect("parse captured validatePath result");
            let decision_reason = match value.get("decisionReason") {
                None | Some(Value::Null) => None,
                Some(reason) => Some(match reason.get("type").and_then(|t| t.as_str()) {
                    Some("other") => PermissionDecisionReason::Other {
                        reason: reason["reason"].as_str().unwrap_or_default().to_string(),
                    },
                    Some("safetyCheck") => PermissionDecisionReason::SafetyCheck {
                        reason: reason["reason"].as_str().unwrap_or_default().to_string(),
                        classifier_approvable: reason["classifierApprovable"]
                            .as_bool()
                            .unwrap_or(false),
                    },
                    other => panic!("unsupported captured decisionReason {other:?}"),
                }),
            };
            ResolvedPathCheckResult {
                allowed: value["allowed"].as_bool().unwrap_or(false),
                resolved_path: value["resolvedPath"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                decision_reason,
            }
        }

        fn get_directory_for_path_stub(path: &str) -> String {
            GETDIR_TABLE
                .iter()
                .find(|(input, _)| *input == path)
                .map(|(_, output)| (*output).to_string())
                .unwrap_or_else(|| panic!("no captured getDirectoryForPath result for {path:?}"))
        }

        fn create_read_rule_suggestion_stub(dir: &str) -> Option<Value> {
            READ_RULE_TABLE
                .iter()
                .find(|(input, _)| *input == dir)
                .map(|(_, suggestion)| {
                    suggestion.map(|json| serde_json::from_str(json).expect("parse read rule"))
                })
                .unwrap_or_else(|| {
                    panic!("no captured createReadRuleSuggestion result for {dir:?}")
                })
        }

        fn permissive_validate(
            path: &str,
            _cwd: &str,
            _context: &ToolPermissionContext,
            _operation_type: FileOperationType,
        ) -> ResolvedPathCheckResult {
            ResolvedPathCheckResult {
                allowed: true,
                resolved_path: path.to_string(),
                decision_reason: None,
            }
        }

        type ValidateFn =
            fn(&str, &str, &ToolPermissionContext, FileOperationType) -> ResolvedPathCheckResult;

        /// Holds the corpus-backed seams so the `&dyn Fn` borrows live long
        /// enough for the entry call.
        struct Seams {
            bash_command_is_safe: fn(&str) -> PermissionBehavior,
            validate_path: ValidateFn,
            get_directory_for_path: fn(&str) -> String,
            create_read_rule_suggestion: fn(&str) -> Option<Value>,
        }

        impl Seams {
            fn corpus() -> Self {
                Self {
                    bash_command_is_safe: safe_behavior,
                    validate_path: validate_stub,
                    get_directory_for_path: get_directory_for_path_stub,
                    create_read_rule_suggestion: create_read_rule_suggestion_stub,
                }
            }

            /// Everything allowed: exercises the read-only half on paths the
            /// path corpus never captured.
            fn permissive_path() -> Self {
                Self {
                    bash_command_is_safe: safe_behavior,
                    validate_path: permissive_validate,
                    get_directory_for_path: get_directory_for_path_stub,
                    create_read_rule_suggestion: create_read_rule_suggestion_stub,
                }
            }

            fn as_seams(&self) -> BashPermissionSeams<'_> {
                BashPermissionSeams {
                    bash_command_is_safe: &self.bash_command_is_safe,
                    validate_path: &self.validate_path,
                    get_directory_for_path: &self.get_directory_for_path,
                    create_read_rule_suggestion: &self.create_read_rule_suggestion,
                    auto_mode_verdict: None,
                    transcript_classifier: bash_semantics::TRANSCRIPT_CLASSIFIER_FEATURE,
                    classifier_fail_closed: true,
                }
            }
        }

        fn runtime() -> BashRuntime {
            BashRuntime {
                platform_windows: PLATFORM_WINDOWS,
                user_type_is_ant: USER_TYPE_IS_ANT,
                homedir: HOMEDIR.to_string(),
                sandboxing_enabled: false,
            }
        }

        fn context() -> ToolPermissionContext {
            ToolPermissionContext {
                mode: "default".to_string(),
                additional_working_directories: Vec::new(),
                original_cwd: ORIGINAL_CWD.to_string(),
            }
        }

        fn entry(command: &str) -> PermissionResult {
            let seams = Seams::corpus();
            check_bash_permission(command, CWD, &context(), &runtime(), &seams.as_seams())
        }

        /// The read-only validator called exactly the way the entry calls it:
        /// real ported helpers, corpus-injected safety/git seams.
        fn read_only_result(command: &str) -> PermissionResult {
            let runtime = runtime();
            let context = context();
            let is_git_dep = |subcommand: &str| {
                bash_semantics::is_normalized_git_command(subcommand, runtime.user_type_is_ant)
            };
            let bare_git_repo = || bash_semantics::is_current_directory_bare_git_repo(CWD);
            let sandboxing = || runtime.sandboxing_enabled;
            let get_cwd = || CWD.to_string();
            let get_original_cwd = || context.original_cwd.clone();
            let deps = ReadOnlyDeps {
                platform_windows: runtime.platform_windows,
                user_type_is_ant: runtime.user_type_is_ant,
                bash_command_is_safe: &safe_behavior,
                is_normalized_git_command: &is_git_dep,
                is_current_directory_bare_git_repo: &bare_git_repo,
                is_sandboxing_enabled: &sandboxing,
                get_cwd: &get_cwd,
                get_original_cwd: &get_original_cwd,
            };
            check_read_only_constraints(
                &BashInput::from_command(command),
                bash_semantics::command_has_any_cd(command, runtime.user_type_is_ant),
                &deps,
            )
        }

        fn assert_matches(actual: &PermissionResult, expected_json: &str, label: &str) {
            let actual_json = serde_json::to_value(actual).expect("serialize PermissionResult");
            let expected: Value =
                serde_json::from_str(expected_json).expect("parse captured PermissionResult");
            assert_eq!(actual_json, expected, "result mismatch for {label}");
        }

        #[test]
        fn entry_reaches_the_read_only_validator() {
            // Commands whose path check is a passthrough (or an empty-command
            // passthrough) and whose read-only expectation is the allow.
            for command in ["", " ", "ls", "ls -la", "cat foo.txt", "git status"] {
                let case = READ_ONLY_CASES
                    .iter()
                    .find(|case| case.command == command)
                    .unwrap_or_else(|| panic!("{command:?} missing from READ_ONLY_CASES"));
                assert_eq!(
                    behavior_of_spec(case.result_json),
                    PermissionBehavior::Allow,
                    "spot check expects the read-only allow for {command:?}"
                );
                assert_matches(&entry(command), case.result_json, command);
            }
        }

        fn behavior_of_spec(result_json: &str) -> PermissionBehavior {
            let value: Value = serde_json::from_str(result_json).expect("parse expected result");
            behavior_of(value["behavior"].as_str().unwrap_or_default())
        }

        #[test]
        fn entry_path_constraints_dominate_the_read_only_allow() {
            // "cd /tmp" is read-only ALLOW in the read-only corpus and a path
            // ASK in the path corpus: the entry must return the path ask, the
            // legacy precedence (`bashPermissions.ts:1106-1163`).
            for command in [
                "cd /tmp",
                "rm -rf /",
                "ls -la /tmp",
                "echo x > out.txt",
                "mkdir a b",
                "timeout 10 rm -rf /",
                "cd sub && rm f",
            ] {
                let expected = PATH_CASES
                    .iter()
                    .find(|(case_command, _)| *case_command == command)
                    .unwrap_or_else(|| panic!("{command:?} missing from PATH_CASES"))
                    .1;
                assert_eq!(
                    behavior_of_spec(expected),
                    PermissionBehavior::Ask,
                    "spot check expects a path ask for {command:?}"
                );
                assert_matches(&entry(command), expected, command);
            }
        }

        #[test]
        fn entry_composes_both_validators_over_the_path_corpus() {
            for (command, path_json) in PATH_CASES {
                let result = entry(command);
                if matches!(
                    behavior_of_spec(path_json),
                    PermissionBehavior::Ask | PermissionBehavior::Deny
                ) {
                    assert_matches(&result, path_json, command);
                    continue;
                }
                let read_only = read_only_result(command);
                if matches!(
                    read_only.behavior,
                    PermissionBehavior::Ask | PermissionBehavior::Allow
                ) {
                    assert_eq!(
                        serde_json::to_value(&result).expect("serialize entry result"),
                        serde_json::to_value(&read_only).expect("serialize read-only result"),
                        "read-only half must decide {command:?}"
                    );
                } else {
                    assert_matches(&result, path_json, command);
                }
            }
        }

        #[test]
        fn entry_reports_the_read_only_unc_ask_with_the_platform_flag() {
            let seams = Seams::permissive_path();
            let result = check_bash_permission(
                "cat \\\\server\\share\\x",
                CWD,
                &context(),
                &runtime(),
                &seams.as_seams(),
            );
            assert_eq!(result.behavior, PermissionBehavior::Ask);
            assert!(
                result
                    .message
                    .as_deref()
                    .unwrap_or_default()
                    .contains("UNC path"),
                "{:?}",
                result.message
            );
        }

        #[test]
        fn with_bash_security_plugs_in_the_ported_function() {
            // The production seam wiring for the now-ported
            // `bashCommandIsSafe_DEPRECATED` (`rust/tools/bash_security.rs`);
            // the three still-unported collaborators are stubbed.
            let seams = BashPermissionSeams::with_bash_security(
                &permissive_validate,
                &get_directory_for_path_stub,
                &create_read_rule_suggestion_stub,
            );
            for command in ["ls", "\tls", "echo $(x)", "git commit -m 'x'"] {
                assert_eq!(
                    (seams.bash_command_is_safe)(command),
                    bash_command_is_safe_behavior(command),
                    "with_bash_security must plug in the ported function"
                );
            }
            // The corpus captured the legacy function's verdicts, so the port
            // and the corpus seam must agree wherever both have an answer.
            for command in ["ls", "ls `id`", "ls $VAR"] {
                assert_eq!(
                    (seams.bash_command_is_safe)(command),
                    safe_behavior(command),
                    "the port and the corpus seam must agree for {command:?}"
                );
            }
            let result = check_bash_permission("ls", CWD, &context(), &runtime(), &seams);
            assert_eq!(result.behavior, PermissionBehavior::Allow);
        }

        #[test]
        fn workspace_entry_passes_the_workspace_root_as_cwd() {
            use std::cell::RefCell;
            let (dir, tools) = super::tools();
            let seen = RefCell::new(Vec::<String>::new());
            let validate = |path: &str,
                            cwd: &str,
                            _context: &ToolPermissionContext,
                            _op: FileOperationType| {
                seen.borrow_mut().push(format!("{path}|{cwd}"));
                ResolvedPathCheckResult {
                    allowed: true,
                    resolved_path: path.to_string(),
                    decision_reason: None,
                }
            };
            let seams = BashPermissionSeams {
                bash_command_is_safe: &safe_behavior,
                validate_path: &validate,
                get_directory_for_path: &get_directory_for_path_stub,
                create_read_rule_suggestion: &create_read_rule_suggestion_stub,
                auto_mode_verdict: None,
                transcript_classifier: bash_semantics::TRANSCRIPT_CLASSIFIER_FEATURE,
                classifier_fail_closed: true,
            };
            let result = tools.check_bash_permission("ls -la", &context(), &seams);
            assert_eq!(result.behavior, PermissionBehavior::Allow);
            let root = tools.workspace().root().canonicalize().unwrap();
            assert_eq!(root, dir.path().canonicalize().unwrap());
            let calls = seen.borrow().clone();
            assert!(!calls.is_empty(), "the path validator must be reached");
            assert!(
                calls.iter().all(|call| {
                    let cwd = call.split('|').nth(1).unwrap_or_default();
                    std::path::Path::new(cwd)
                        .canonicalize()
                        .is_ok_and(|resolved| resolved == root)
                }),
                "{calls:?}"
            );
        }

        #[test]
        fn ported_normalizers_match_the_corpus() {
            for (subcommand, expected) in SUBCOMMAND_GIT {
                assert_eq!(
                    bash_semantics::is_normalized_git_command(subcommand, USER_TYPE_IS_ANT),
                    *expected,
                    "isNormalizedGitCommand mismatch for {subcommand:?}"
                );
            }
            for case in READ_ONLY_CASES {
                assert_eq!(
                    bash_semantics::command_has_any_cd(case.command, USER_TYPE_IS_ANT),
                    case.has_cd,
                    "commandHasAnyCd mismatch for {:?}",
                    case.command
                );
                assert_eq!(
                    bash_semantics::is_normalized_git_command(case.command, USER_TYPE_IS_ANT),
                    case.is_git,
                    "isNormalizedGitCommand mismatch for {:?}",
                    case.command
                );
            }
        }

        #[test]
        fn bare_git_repo_probe_matches_the_legacy_git_directory_rules() {
            let dir = tempfile::tempdir().unwrap();
            let plain = dir.path().join("plain");
            fs::create_dir(&plain).unwrap();
            assert!(!bash_semantics::is_current_directory_bare_git_repo(
                plain.to_str().unwrap()
            ));

            // Any bare-repo indicator without a valid .git/HEAD is flagged.
            let planted_head = dir.path().join("planted-head");
            fs::create_dir(&planted_head).unwrap();
            fs::write(planted_head.join("HEAD"), "ref: refs/heads/main").unwrap();
            assert!(bash_semantics::is_current_directory_bare_git_repo(
                planted_head.to_str().unwrap()
            ));

            let planted_objects = dir.path().join("planted-objects");
            fs::create_dir_all(planted_objects.join("objects")).unwrap();
            assert!(bash_semantics::is_current_directory_bare_git_repo(
                planted_objects.to_str().unwrap()
            ));

            let planted_refs = dir.path().join("planted-refs");
            fs::create_dir_all(planted_refs.join("refs")).unwrap();
            assert!(bash_semantics::is_current_directory_bare_git_repo(
                planted_refs.to_str().unwrap()
            ));

            // A normal repo has a valid .git/HEAD file: not flagged.
            let repo = dir.path().join("repo");
            fs::create_dir_all(repo.join(".git")).unwrap();
            fs::write(repo.join(".git").join("HEAD"), "ref: refs/heads/main").unwrap();
            assert!(!bash_semantics::is_current_directory_bare_git_repo(
                repo.to_str().unwrap()
            ));

            // A .git FILE (worktree/submodule) short-circuits: not flagged even
            // with bare-repo indicators present.
            let worktree = dir.path().join("worktree");
            fs::create_dir_all(worktree.join("objects")).unwrap();
            fs::write(worktree.join(".git"), "gitdir: ../repo/.git/worktrees/w").unwrap();
            assert!(!bash_semantics::is_current_directory_bare_git_repo(
                worktree.to_str().unwrap()
            ));

            // .git/HEAD as a DIRECTORY is invalid for git, so the cwd fallback
            // applies and the indicators are flagged.
            let evil_head = dir.path().join("evil-head");
            fs::create_dir_all(evil_head.join(".git").join("HEAD")).unwrap();
            fs::create_dir_all(evil_head.join("objects")).unwrap();
            assert!(bash_semantics::is_current_directory_bare_git_repo(
                evil_head.to_str().unwrap()
            ));
        }

        // ------------------------------------------------------------------
        // Auto-mode classifier step — the producers of rust/messages.rs.
        //
        // Legacy `src/utils/permissions/permissions.ts:903-911` returns
        // `{behavior:'deny', message: buildYoloRejectionMessage(reason)}`, and
        // `:857-868` returns the classifier-unavailable denial. Both texts are
        // pinned here as literal bytes captured from the legacy message
        // builders (`rust/messages.rs`'s tests pin the builders themselves).
        // ------------------------------------------------------------------

        /// `buildYoloRejectionMessage('rm -rf /')` with
        /// `feature('BASH_CLASSIFIER')` false — the branch this build keeps.
        const LEGACY_YOLO_REJECTION: &str = "Permission for this action has been denied. Reason: rm -rf /. If you have other tasks that don't depend on this action, continue working on those. IMPORTANT: You *may* attempt to accomplish this action using other tools that might naturally be used to accomplish this goal, e.g. using head instead of cat. But you *should not* attempt to work around this denial in malicious ways, e.g. do not use your ability to run tests to execute non-test actions. You should only try to work around this restriction in reasonable ways that do not attempt to bypass the intent behind this denial. If you believe this capability is essential to complete the user's request, STOP and explain to the user what you were trying to do and why you need this permission. Let the user decide how to proceed. To allow this type of action in the future, the user can add a Bash permission rule to their settings.";

        /// `buildClassifierUnavailableMessage('Bash', 'claude-haiku-4-5')`.
        const LEGACY_CLASSIFIER_UNAVAILABLE: &str = "claude-haiku-4-5 is temporarily unavailable, so auto mode cannot determine the safety of Bash right now. Wait briefly and then try this action again. If it keeps failing, continue with other tasks that don't require this action and come back to it later. Note: reading files, searching code, and other read-only operations do not require the classifier and can still be used.";

        fn seams_with_verdict(verdict: AutoModeVerdict) -> BashPermissionSeams<'static> {
            BashPermissionSeams {
                bash_command_is_safe: &safe_behavior,
                validate_path: &permissive_validate,
                get_directory_for_path: &get_directory_for_path_stub,
                create_read_rule_suggestion: &create_read_rule_suggestion_stub,
                auto_mode_verdict: Some(verdict),
                // The enabled arm: a provider-backed build has the flag on.
                transcript_classifier: true,
                classifier_fail_closed: true,
            }
        }

        fn auto_context() -> ToolPermissionContext {
            ToolPermissionContext {
                mode: "auto".to_string(),
                ..context()
            }
        }

        /// `permissions.ts:518-704`, `:903-911`: the classifier's `ask` input is
        /// `rm -rf /` (a path-validator ask, `PATH_CASES`), and a blocking
        /// verdict makes the tool result a `deny` carrying legacy's exact
        /// rejection message in the `message` field the model sees.
        #[test]
        fn auto_mode_classifier_denial_emits_the_legacy_rejection_message() {
            let seams = seams_with_verdict(AutoModeVerdict::Blocked { reason: "rm -rf /" });
            let result =
                check_bash_permission("rm -rf /", CWD, &auto_context(), &runtime(), &seams);
            assert_eq!(result.behavior, PermissionBehavior::Deny);
            assert_eq!(result.message.as_deref(), Some(LEGACY_YOLO_REJECTION));
            // The structured carrier is legacy's
            // `{type:'classifier', classifier:'auto-mode', reason}`.
            assert_eq!(
                result.decision_reason,
                Some(PermissionDecisionReason::Classifier {
                    classifier: "auto-mode".to_string(),
                    reason: "rm -rf /".to_string(),
                })
            );
            // `UserToolErrorMessage.tsx:73` recognises the text by this prefix;
            // the same predicate from `rust/messages.rs` must agree with the
            // bytes this path emits.
            assert!(crate::messages::is_classifier_denial(
                result.message.as_deref().unwrap()
            ));
        }

        /// `permissions.ts:857-868`: an unreachable classifier with the iron
        /// gate closed (default `true`) denies with the retry guidance.
        #[test]
        fn auto_mode_classifier_unavailable_fails_closed_with_the_legacy_text() {
            let seams = seams_with_verdict(AutoModeVerdict::Unavailable {
                model: "claude-haiku-4-5",
            });
            let result =
                check_bash_permission("rm -rf /", CWD, &auto_context(), &runtime(), &seams);
            assert_eq!(result.behavior, PermissionBehavior::Deny);
            assert_eq!(
                result.message.as_deref(),
                Some(LEGACY_CLASSIFIER_UNAVAILABLE)
            );
        }

        /// The shipped build's flag value: `TRANSCRIPT_CLASSIFIER` is false, so
        /// legacy's DCE leaves the classifier branch out. A caller-injected
        /// verdict must therefore change nothing — the same inertness
        /// `main.rs`'s `auto_mode_is_inert_behind_the_transcript_classifier_flag`
        /// pins for the attachments producers.
        #[test]
        fn auto_mode_classifier_step_is_inert_without_the_feature_flag() {
            assert!(
                !bash_semantics::TRANSCRIPT_CLASSIFIER_FEATURE,
                "this build ships TRANSCRIPT_CLASSIFIER off; if that flipped, the \
                 gate-open assertions in this module are the live ones"
            );
            let seams = BashPermissionSeams {
                bash_command_is_safe: &safe_behavior,
                validate_path: &permissive_validate,
                get_directory_for_path: &get_directory_for_path_stub,
                create_read_rule_suggestion: &create_read_rule_suggestion_stub,
                auto_mode_verdict: Some(AutoModeVerdict::Blocked { reason: "rm -rf /" }),
                transcript_classifier: bash_semantics::TRANSCRIPT_CLASSIFIER_FEATURE,
                classifier_fail_closed: true,
            };
            let result =
                check_bash_permission("rm -rf /", CWD, &auto_context(), &runtime(), &seams);
            assert_eq!(
                result.behavior,
                PermissionBehavior::Ask,
                "the flag-off build must keep the tool's own ask: {:?}",
                result.message
            );
            assert!(!crate::messages::is_classifier_denial(
                result.message.as_deref().unwrap_or_default()
            ));
        }

        /// The two gates legacy applies before it calls the classifier: the mode
        /// must be `auto` (`permissions.ts:522-524`), and the result must be an
        /// `ask` (`:503`). Neither holds here, so a blocking verdict is ignored.
        #[test]
        fn auto_mode_classifier_only_runs_on_an_auto_ask() {
            let seams = seams_with_verdict(AutoModeVerdict::Blocked { reason: "rm -rf /" });
            // Default mode: the gate is closed.
            let result = check_bash_permission("rm -rf /", CWD, &context(), &runtime(), &seams);
            assert_eq!(result.behavior, PermissionBehavior::Ask);

            // Auto mode, but `ls` is a read-only ALLOW: the classifier answers
            // asks only, so the verdict is never consulted.
            let allowed = check_bash_permission("ls", CWD, &auto_context(), &runtime(), &seams);
            assert_eq!(allowed.behavior, PermissionBehavior::Allow);
        }
    }

    /// Cases whose composed answer does NOT match the legacy reduce. Same
    /// contract as the markdown oracles' `KNOWN_*_DIVERGENCES`: the test asserts
    /// this set equals the set that actually diverges — in either direction —
    /// so a new divergence fails and a repair fails until its name is removed.
    ///
    /// The three using/#Requires decoys that lived here (empty since the fix
    /// commit of round 27) are what the both-direction contract caught: the
    /// corpus extension found them, the fix removed them, and a regression
    /// would have to remove this list entry's replacement to pass.
    const KNOWN_COMPOSED_DIVERGENCES: &[&str] = &[];

    /// The composed PowerShell read-only auto-allow
    /// (`powershell_read_only_auto_allow_with_parsed`), driven over the captured
    /// corpus with the CAPTURED ASTs instead of a host spawn. The expected value
    /// is the decision legacy's reduce computes for a read-only command:
    /// `isReadOnlyCommand` holds AND no ask outranks it. The ask sources a
    /// read-only command can co-occur with are the sync-concerns pre-filter
    /// (`PowerShellTool.tsx:300-316`), the AST security battery
    /// (`powershellPermissions.ts:909-930`) and the `using`/`#Requires`
    /// statements (`:932-963`). The last pair is why this test exists: they
    /// were the open question in
    /// `docs/rust-rewrite/DEFECT-powershell-readonly-divergence.md`'s RESIDUAL,
    /// namely whether the lexical `is_simple_read_only_command` arm can fire
    /// where the AST path declines. The three feeds are themselves
    /// legacy-captured replays (`powershell_readonly_validation` tests,
    /// `powershell_security` tests, `SYNC_CONCERNS_CASES`), so a mismatch here
    /// is the COMPOSITION diverging, not one of the verdicts.
    ///
    /// Boundary, stated rather than implied: this model has no term for ask
    /// sources that are not a pure function of the command string (prefix-ask
    /// rules, the cwd-dependent git gates, permission mode) — on the captured
    /// cases those cannot fire where this model says allow, because the shapes
    /// they gate (cd compounds, git in a bare repo) are not read-only to begin
    /// with.
    #[test]
    fn composed_read_only_predicate_replays_every_captured_case() {
        use crate::tools::powershell_ast::powershell_readonly_corpus as corpus;
        let mut diverged: Vec<&str> = Vec::new();
        let mut allowed = 0usize;
        let mut lexical_arm_fires = 0usize;
        for case in corpus::PS_CASES {
            let parsed = corpus::parsed_of(case.parsed_json);
            let got = powershell_read_only_auto_allow_with_parsed(
                case.command,
                Some(&parsed),
                corpus::PLATFORM_WINDOWS,
                corpus::USER_TYPE_IS_ANT,
            );
            let security: Value = serde_json::from_str(case.security_json).unwrap_or_else(|e| {
                panic!("captured security JSON must parse ({}): {e}", case.command)
            });
            let want = case.read_only
                && security["behavior"] == "passthrough"
                && !powershell_readonly_validation::has_sync_security_concerns(case.command)
                && !parsed.has_using_statements.unwrap_or(false)
                && !parsed.has_script_requirements.unwrap_or(false);
            if got != want {
                diverged.push(case.command);
            }
            if got {
                allowed += 1;
            }
            if powershell_readonly_validation::is_simple_read_only_command(case.command) {
                lexical_arm_fires += 1;
            }
        }
        let mut got_sorted = diverged.clone();
        got_sorted.sort_unstable();
        let mut want_sorted = KNOWN_COMPOSED_DIVERGENCES.to_vec();
        want_sorted.sort_unstable();
        assert_eq!(
            got_sorted, want_sorted,
            "composed-predicate divergences (got vs known)"
        );
        // Non-vacuity: both arms are exercised by the corpus. The lexical list
        // has 13 names and the corpus carries each one as a bare row.
        assert_eq!(
            lexical_arm_fires, 13,
            "the corpus must exercise the lexical arm on every one of its names"
        );
        assert!(
            allowed > 0,
            "no case auto-allows; comparison would be empty"
        );
    }

    /// The `parsed.valid` half of the old divergence, isolated from the lexical
    /// fallback: `Get-ChildItem -Force` has two tokens, so
    /// `is_simple_read_only_command` cannot rescue an invalid AST. The dead
    /// copies omitted this gate; the live predicate must reject the AST arm.
    #[test]
    #[cfg(windows)]
    fn invalid_powershell_ast_blocks_the_multi_token_read_only_arm() {
        let command = "Get-ChildItem -Force";
        let valid = parse_power_shell_command(command).expect("host PowerShell parser");
        assert!(valid.valid);
        assert!(powershell_read_only_auto_allow_with_parsed(
            command,
            Some(&valid),
            true,
            false
        ));
        let invalid = powershell_ast::PsParsed::invalid(command, "synthetic", "Synthetic");
        assert!(!powershell_read_only_auto_allow_with_parsed(
            command,
            Some(&invalid),
            true,
            false
        ));
    }

    /// The two deleted copies were strictly more permissive than the live
    /// predicate: they omitted `parsed.valid` and the battery's `Passthrough`
    /// verdict. Collapsing them is only safe if the survivor never denies a
    /// case legacy's reduce allows. This test pins that direction over the
    /// captured corpus and records the exact cases where the dead pair would
    /// have granted and the survivor does not — all three are the
    /// `using`/`#Requires` asks that outrank the read-only allow.
    ///
    /// The dead copy without the lexical fallback is the stricter of the two,
    /// so "both copies accepted" is that condition; the other dead copy was
    /// the same condition plus `is_simple_read_only_command`, a superset by
    /// construction.
    ///
    /// Boundary: the production lexical arm can still grant a literal
    /// single-word cmdlet when the host parser is absent, where legacy's
    /// no-AST path answers false. No captured case reaches that shape, so this
    /// contract does not certify it; it proves the collapse neither lost a
    /// legacy allow nor added a grant class the dead copies did not have.
    #[test]
    fn former_permissive_powershell_copies_and_the_live_path_agree_on_the_corpus() {
        use crate::tools::powershell_ast::powershell_readonly_corpus as corpus;
        let mut agreed = 0usize;
        let mut tightened: Vec<&str> = Vec::new();
        for case in corpus::PS_CASES {
            let parsed = corpus::parsed_of(case.parsed_json);
            // Copy 3: `!has_sync_security_concerns && is_read_only_command`,
            // with no `parsed.valid` and no `Passthrough` requirement.
            let former_ast_copy =
                !powershell_readonly_validation::has_sync_security_concerns(case.command)
                    && powershell_readonly_validation::is_read_only_command(
                        case.command,
                        Some(&parsed),
                        corpus::PLATFORM_WINDOWS,
                        corpus::USER_TYPE_IS_ANT,
                    );
            // Copy 2: the same condition plus the lexical fallback.
            let former_lexical_copy = former_ast_copy
                || powershell_readonly_validation::is_simple_read_only_command(case.command);
            let former_both_accept = former_ast_copy && former_lexical_copy;
            let got = powershell_read_only_auto_allow_with_parsed(
                case.command,
                Some(&parsed),
                corpus::PLATFORM_WINDOWS,
                corpus::USER_TYPE_IS_ANT,
            );
            // No live allow may come from outside the class both dead copies
            // accepted: the collapse must not have widened the decision.
            assert!(
                !got || former_both_accept,
                "{:?}: the live path allows but neither dead copy's read-only class did",
                case.command
            );
            if !former_both_accept {
                continue;
            }
            let security: Value = serde_json::from_str(case.security_json).unwrap_or_else(|e| {
                panic!("captured security JSON must parse ({}): {e}", case.command)
            });
            let legacy_allows = security["behavior"] == "passthrough"
                && !parsed.has_using_statements.unwrap_or(false)
                && !parsed.has_script_requirements.unwrap_or(false);
            if legacy_allows {
                assert!(
                    got,
                    "{:?}: legacy's reduce allows and both dead copies accepted it; \
                     the live path must not deny it",
                    case.command
                );
                agreed += 1;
            } else {
                assert!(
                    !got,
                    "{:?}: an ask outranks the read-only allow, so the live path \
                     must not grant it",
                    case.command
                );
                tightened.push(case.command);
            }
        }
        assert!(agreed > 0, "the agreement half was vacuous");
        tightened.sort_unstable();
        assert_eq!(
            tightened,
            vec![
                "#Requires -Modules Evil\nGet-Process",
                "using module Microsoft.PowerShell.Utility\nGet-Process",
                "using namespace System.IO\nGet-Process",
            ],
            "the dead copies were looser on exactly the using/#Requires asks"
        );
    }

    // -----------------------------------------------------------------
    // legacy `outputSchema` (the `serve` `tools/list` row's other half)
    // -----------------------------------------------------------------

    /// Byte pins for [`TOOL_OUTPUT_SCHEMAS`], transcribed from the capture: the
    /// byte length of the compact serialisation and its sha256. Both, not one:
    /// a length alone lets a same-size edit through, and a digest alone does not
    /// say which row drifted when the table grows.
    const OUTPUT_SCHEMA_PINS: [(&str, usize, &str); 16] = [
        (
            "AskUserQuestion",
            2717,
            "34ea57afac8716bcced861601882bc9f8996371108a58d8cb13bb13cd5dbaf4f",
        ),
        (
            "Bash",
            1707,
            "009f3fda41684ccbc7f2d7a8b0e2c549de7c5e1374fc558d951895a26b95cca2",
        ),
        (
            "Edit",
            1575,
            "f0472e096d47094ac159aba319b8463a2bac616707d6562fefb8c52bc150d719",
        ),
        (
            "EnterPlanMode",
            225,
            "a3d61c43e17761158ad9a4fd03fd0e500e85d55d23b07674853db2ea712c1ea5",
        ),
        (
            "EnterWorktree",
            252,
            "4fa19d4e4123e3987fe1cb9bd61014df2e6a0801dd78430daa66cd2d63194847",
        ),
        (
            "ExitPlanMode",
            876,
            "08e4aaac64ced96a1c5cf9733faa24c1e1d8151b0ee51933000b5ef7d6d324e2",
        ),
        (
            "ExitWorktree",
            467,
            "fe4fec8544de6cc2f9676885c146f049dcedbd12b0ad714f3aa89236997b9650",
        ),
        (
            "Glob",
            563,
            "0ea0ad25a0a042b1b51bed4f80a651339c8040513ad34ef137b2a1396a359ff4",
        ),
        (
            "Grep",
            466,
            "b57a7e2d220fb3f4374acd18f4472a2d8b4b1339982e5c5b3829165248c2588e",
        ),
        (
            "NotebookEdit",
            1012,
            "1e680f4adf6d8f38f9769764328e3cace27113e6259b9290464bc29c8c463c5d",
        ),
        (
            "TaskStop",
            497,
            "7b98afccc859185afc6c77e78da460ea0da1356a66eeb9a307ecccd5f05bd61d",
        ),
        (
            "TodoWrite",
            897,
            "ec82e6db1f5b340724db18cf269de5ea1325d044d68f054c732c96fa3e532c50",
        ),
        (
            "ToolSearch",
            357,
            "c8a9da99d15b311fa999cdbbbeca21f39693b3bd22d242e126914e9d21ed1660",
        ),
        (
            "WebFetch",
            649,
            "dfab3d9383b6902c737345efee32272cff801c7f259245285b461cc5ad67ec0b",
        ),
        (
            "WebSearch",
            1028,
            "de29474ee20999dff7d0b6dfb1d1871616cf4d41f4f5d838c095b8e3f531918c",
        ),
        (
            "Write",
            1469,
            "c1288e0d1217c09b910d1622e4afe03906d438f09f469899438c643cc502a004",
        ),
    ];

    /// Every captured `outputSchema` row must still be the legacy bytes, and must
    /// round-trip through `serde_json` unchanged so what
    /// [`output_schema_for`] hands the wire IS the capture.
    ///
    /// The round-trip is the load-bearing half: `serde_json::Value` re-sorts every
    /// object with a `BTreeMap`, so a row whose keys were transcribed in zod's
    /// declaration order instead of sorted would still pass a sha256 of its own
    /// literal but serialise differently, and the frame would differ from legacy's.
    #[test]
    fn output_schema_rows_match_the_legacy_capture() {
        use sha2::Digest;
        assert_eq!(
            TOOL_OUTPUT_SCHEMAS.len(),
            OUTPUT_SCHEMA_PINS.len(),
            "every captured row needs its pin, and every pin its row"
        );
        for (name, schema) in TOOL_OUTPUT_SCHEMAS {
            let pin = OUTPUT_SCHEMA_PINS
                .iter()
                .find(|(pinned, _, _)| *pinned == name)
                .unwrap_or_else(|| panic!("{name}: captured row has no byte pin"));
            let bytes = schema.as_bytes();
            assert_eq!(
                bytes.len(),
                pin.1,
                "{name}: the captured outputSchema changed size"
            );
            let digest: String = sha2::Sha256::digest(bytes)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            assert_eq!(
                digest, pin.2,
                "{name}: the captured outputSchema is no longer legacy's bytes"
            );
            let parsed: Value = serde_json::from_str(schema)
                .unwrap_or_else(|error| panic!("{name}: capture must parse ({error})"));
            assert_eq!(
                serde_json::to_string(&parsed).unwrap(),
                schema,
                "{name}: the capture is not in the key order this build serialises, so \
                 the wire bytes would differ from legacy's even though the value is equal"
            );
            // `mcp.ts:71-81` advertises the converted schema only when its root is
            // `type: "object"`, and `:80` passes it through with zod's `$schema`
            // still on it — both are properties of the legacy capture, not choices
            // made here.
            assert_eq!(
                parsed["type"], "object",
                "{name}: a non-object root would be dropped by the MCP SDK rule and \
                 must not be in this table"
            );
            assert_eq!(
                parsed["$schema"], "https://json-schema.org/draft/2020-12/schema",
                "{name}: zod's root `$schema` is part of the advertisement"
            );
        }
    }

    /// [`output_schema_for`] must answer for exactly the captured rows, and its
    /// `None` must not be read as legacy's `None`: `Agent`, `TaskOutput`, `Read`
    /// and `Skill` genuinely declare no `outputSchema`
    /// (`.loop/r115-briefs/SERVEMETA-ORDER.json`), while the other sixteen pool
    /// rows now all have a capture this module owns. Only the first group may be
    /// conflated with a capture, so the four are asserted individually against
    /// the pool.
    #[test]
    fn output_schema_lookup_covers_only_captured_rows() {
        for (name, schema) in TOOL_OUTPUT_SCHEMAS {
            let parsed = output_schema_for(name)
                .unwrap_or_else(|| panic!("{name}: captured row is not reachable"));
            assert_eq!(
                serde_json::to_string(&parsed).unwrap(),
                schema,
                "{name}: accessor does not return the captured bytes"
            );
        }
        for name in ["Agent", "TaskOutput", "Read", "Skill"] {
            assert!(
                output_schema_for(name).is_none(),
                "{name}: legacy declares no outputSchema, so this must stay None"
            );
        }
        assert!(
            output_schema_for("NoSuchTool").is_none(),
            "an unknown tool must not get a schema"
        );
        // Vacuity guard: the captured names must actually be advertised, or the
        // table is dead weight that no `tools/list` frame can ever show. The gate
        // is stated explicitly because `ToolSearch` only joins the pool when
        // `tool_search_enabled_optimistic_for` says so (`src/tools.ts:249`), and it
        // is one of the rows captured here.
        let advertised = definitions_with_swarms_and_tool_search(false, true)
            .into_iter()
            .map(|definition| definition.name)
            .collect::<Vec<String>>();
        for (name, _) in TOOL_OUTPUT_SCHEMAS {
            assert!(
                advertised.iter().any(|advertised| advertised == name),
                "{name}: carries a captured outputSchema but is not in the advertised pool"
            );
        }
    }

    /// Legacy's `tools/list` row carries `zodToJsonSchema(tool.inputSchema)`
    /// (`src/entrypoints/mcp.ts:90`), and zod v4 stamps its dialect URI at the
    /// root of every object schema it converts (`src/utils/zodToJsonSchema.ts:20`).
    ///
    /// The capture this pins is `.loop/inschema-probe/tools-list.json`, generated
    /// by `.loop/inschema-probe/probe.mjs` — the REAL legacy server
    /// (`bun run ./src/bootstrap-entry.ts mcp serve`) answering `tools/list` over
    /// stdio. All 20 rows put `$schema` at index 0 of `inputSchema`, ahead of
    /// `type`, which is why [`with_legacy_root_schema`] rebuilds the map instead
    /// of appending. Before this pin the port dropped the key on every row.
    ///
    /// Residual `inputSchema` deltas, re-MEASURED in the INSECHEMA-2 lane with a
    /// bun probe against the in-repo zod v4 converter (`toJSONSchema` wrapped by
    /// `src/utils/zodToJsonSchema.ts:17-23`, the exact function
    /// `src/entrypoints/mcp.ts:90` calls) applied to each tool's `inputSchema`
    /// and diffed structurally against the rows this module advertises — not the
    /// PowerShell walker the previous lane used. Probe artefacts:
    /// `.loop/inschema-probe/inschema2/` — `inschema-legacy-zod.json` (the 24
    /// default-cell tools) and `inschema-legacy-zod-extra.json` (the legacy-gated
    /// four) are legacy's OWN converted documents, so the diff can be re-run
    /// without trusting this file. The generator lives in the lane's scratch dir
    /// and was deleted after the run because nothing outside the workspace is
    /// readable by bun (`EPERM`).
    ///
    /// The probe's own control: on all 20 rows the fresh `zodToJsonSchema(...)`
    /// document is byte-identical to `.loop/inschema-probe/tools-list.json`, the
    /// REAL server's `tools/list` capture (`capture_drift_rows=0`), so the
    /// comparison is against legacy itself and not a re-transcription.
    ///
    /// Result — **0 value deltas on all 21 shared rows**. Every class the brief
    /// anticipated is absent: no missing nested `$schema` (zod stamps the
    /// dialect only at the root), no `additionalProperties` disagreement (the
    /// `false` this table emits on strict objects is legacy's), no
    /// `minimum`/`exclusiveMinimum` split (`Read.limit` already spells
    /// `.positive()` as `exclusiveMinimum: 0`), no null-vs-absent union drift
    /// and no enum reordering. The only delta class is nested KEY ORDER, which
    /// `preserve_order` (`Cargo.toml:42`) puts on the wire even though the
    /// meaning is identical.
    ///
    /// * **Closed in this lane — 25 sites, 6 rows, now 0**: `Read` 3
    ///   (`offset`, `limit`, `pages` — description first, then `type`, then the
    ///   bounds), `Edit` 1 (`replace_all`: description, default, type), `Glob` 1
    ///   (`path`), `Bash` 4 and `PowerShell` 4 (`timeout`, `description`,
    ///   `run_in_background`, `dangerouslyDisableSandbox`), `Grep` 12 of its 13.
    ///   `Grep.pattern` is NOT one of them and stays `type` first: legacy's own
    ///   `pattern` serialises `[type,description]` while its twelve siblings
    ///   serialise `[description,type]` — reordering it to "match the pattern"
    ///   would have created a delta.
    /// * **Left, because the schema literal is not in this file** (27 sites, 12
    ///   rows — all modules this lane does not own): `AskUserQuestion` 10 →
    ///   `ask_user.rs`, `NotebookEdit` 3 → `notebook.rs`, `TaskOutput` 2 and
    ///   `TaskStop` 2 → `background_tasks.rs`, `WebSearch` 2 → `web_search.rs`,
    ///   `TodoWrite` 1 → `todo.rs`, `ExitPlanMode` 1 → `plan_mode.rs`,
    ///   `EnterWorktree` 1 and `ExitWorktree` 1 → `worktree_session.rs`,
    ///   `Skill` 1 → `skill.rs`, `SendMessage` 1 and `TeamCreate` 2 →
    ///   `team.rs` (`TeamCreate` is only advertised with swarms on).
    /// * **Not comparable at all**: `ListMcpResourcesTool`,
    ///   `ReadMcpResourceTool` and `SendUserMessage` are legacy rows
    ///   (`src/tools.ts:226,245-246`) with no advertised row in this module, so
    ///   there is no `inputSchema` to diff; `Tungsten`'s restored module exposes
    ///   no `inputSchema` (`zodToJsonSchema` throws on `undefined`), so nothing
    ///   to convert. `Config` and `TeamDelete` were converted and diffed: 0
    ///   deltas. `PowerShell` is compared from the ant cell
    ///   (`isPowerShellToolEnabled()`, `src/utils/shell/shellToolUtils.ts`) and
    ///   its row is pinned like the other five.
    /// * **Root key order is NOT among them** — 0 deltas at the root of all 21
    ///   rows, which is exactly what this test pins.
    /// * Byte equality for the six closed rows is pinned by
    ///   `fixed_input_schema_rows_are_byte_identical_to_legacy`; the other rows
    ///   cannot be pinned to legacy's bytes until their literals move here.
    #[test]
    fn every_advertised_row_carries_legacys_root_schema() {
        let mut rows = 0;
        for (swarms, tool_search) in [(false, false), (false, true), (true, false), (true, true)] {
            for definition in definitions_advertised_for_gated_with_tool_search(
                swarms,
                false,
                None,
                true,
                true,
                tool_search,
            ) {
                let map = definition
                    .input_schema
                    .as_object()
                    .unwrap_or_else(|| panic!("{}: inputSchema is not an object", definition.name));
                let keys: Vec<&str> = map.keys().map(String::as_str).collect();
                assert_eq!(
                    keys.first().copied(),
                    Some("$schema"),
                    "{}: zod's `$schema` must be the FIRST key of the advertised \
                     inputSchema — the capture has it at index 0 on all 20 rows \
                     ({keys:?})",
                    definition.name
                );
                assert_eq!(
                    map["$schema"],
                    json!(LEGACY_JSON_SCHEMA_DIALECT),
                    "{}: the dialect URI must be zod's, verbatim",
                    definition.name
                );
                assert_eq!(
                    keys.get(1).copied(),
                    Some("type"),
                    "{}: legacy puts `type` immediately after `$schema` ({keys:?})",
                    definition.name
                );
                assert_eq!(
                    keys.iter().filter(|key| **key == "$schema").count(),
                    1,
                    "{}: exactly one root `$schema`, never repeated or nested",
                    definition.name
                );
                rows += 1;
            }
        }
        // Vacuity guard: four gate combinations over a table this size must visit
        // real rows, or the loop above proves nothing.
        assert!(rows >= 19 * 4, "visited only {rows} advertised rows");
    }

    /// Legacy's OWN bytes for the six `inputSchema` rows INSECHEMA-2 brought to
    /// byte equality: `name`, compact byte length, sha256 of that serialisation.
    ///
    /// Each row is `zodToJsonSchema(tool.inputSchema)` — the document
    /// `src/utils/zodToJsonSchema.ts:17-23` returns and
    /// `src/entrypoints/mcp.ts:90` advertises — serialised with the key order
    /// zod emitted (`JSON.stringify` in the probe, which preserves insertion
    /// order exactly as `serde_json::to_string` does here because
    /// `preserve_order` is on). Generated in
    /// `.loop/inschema-probe/inschema2/`: `inschema-legacy-zod.json` for the
    /// five default-cell rows, `inschema-legacy-zod-extra.json` for
    /// `PowerShell`, which legacy gates behind `USER_TYPE=ant`
    /// (`isPowerShellToolEnabled()`, `src/utils/shell/shellToolUtils.ts`).
    /// Re-derive from those captures; never edit a digest to make a run pass.
    const LEGACY_INPUT_SCHEMA_BYTES: [(&str, usize, &str); 6] = [
        (
            "Bash",
            1440,
            "ed492e53fc4f2f479f54e2fcd837f2fd6ccb1e78011991a30b61c6452d056f44",
        ),
        (
            "Edit",
            552,
            "4110f100efa152694f4429a96a5aa2910483ba97577f75735b36823dd59735b7",
        ),
        (
            "Glob",
            539,
            "0f5615a860ecc94376f1d9584cf056a142851a6582bcc53f3ccaefab5ec8aac5",
        ),
        (
            "Grep",
            2444,
            "7c75a318af323b7a9b7008535bc96d5e4e4d2905ce4534c76c11b98cedffa6b5",
        ),
        (
            "PowerShell",
            722,
            "4ab1ad0cf35e8c079395d727c6486836d0b551edf23f2a1fc6c62adcbfd219d2",
        ),
        (
            "Read",
            740,
            "2b622e6c74a856b0703b49eadd8a034c5ec135b7c2e1233bf27f65e8481741a5",
        ),
    ];

    /// The advertised bytes of those six rows must stay legacy's, key order
    /// included.
    ///
    /// `every_advertised_row_carries_legacys_root_schema` pins the root
    /// `$schema` position; this pins the whole document for the rows whose
    /// literals live in this file. Length AND digest, because a length alone
    /// lets a same-size reorder through and a digest alone hides how far a row
    /// drifted when it fails.
    #[test]
    fn fixed_input_schema_rows_are_byte_identical_to_legacy() {
        use sha2::Digest;

        let advertised = definitions_advertised_for_gated_with_tool_search(
            false, false, None, true, true, false,
        );
        let mut compared = 0;
        for (name, bytes, pin) in LEGACY_INPUT_SCHEMA_BYTES {
            let definition = advertised
                .iter()
                .find(|definition| definition.name == name)
                .unwrap_or_else(|| panic!("{name}: not advertised in the default cell"));
            let serialised =
                serde_json::to_string(&definition.input_schema).unwrap_or_else(|error| {
                    panic!("{name}: inputSchema is not serialisable ({error})")
                });
            assert_eq!(
                serialised.len(),
                bytes,
                "{name}: the advertised inputSchema is not legacy's byte length — its key \
                 order or a value drifted; re-derive against \
                 `.loop/inschema-probe/inschema2/inschema-legacy-zod.json`"
            );
            assert_eq!(
                format!("{:x}", sha2::Sha256::digest(serialised.as_bytes())),
                pin,
                "{name}: the advertised inputSchema is no longer legacy's bytes"
            );
            compared += 1;
        }
        assert_eq!(
            compared,
            LEGACY_INPUT_SCHEMA_BYTES.len(),
            "a pinned row stopped resolving, so the loop compared fewer than it claims"
        );
    }

    // -----------------------------------------------------------------
    // `description` — the `tools/list` field a client model conditions on
    // -----------------------------------------------------------------

    /// Legacy's `description` for every tool the headless default cell
    /// advertises, as MEASURED on the wire (`assembleToolPool` +
    /// `toolToAPISchema(...).description`, which is `await tool.prompt({...})`,
    /// `src/utils/api.ts:169-178`) — the same field
    /// [`ToolDefinition::description`] forwards. One row per tool,
    /// `NAME<TAB>utf8_bytes<TAB>JSON-quoted description`; its own header records
    /// the capture cell. Read here rather than duplicated so the table and the
    /// capture cannot drift apart: this is the definition-side half of the wire
    /// pin in `tests/tool_description_fixture.rs`.
    const LEGACY_DESCRIPTIONS: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/golden/tool_descriptions_legacy.txt"
    ));

    /// Rows this file cannot compare byte-for-byte, because legacy's own text
    /// carries a value that depends on the machine, the clock or mutable session
    /// state rather than on a porting decision. Each is reported, not skipped
    /// silently, and each is pinned elsewhere against a capture taken in a fixed cell:
    ///
    /// * `Agent` — legacy renders `effectiveAgents.map(formatAgentLine).join('\n')`
    ///   into the prompt (`src/tools/AgentTool/prompt.ts:198-200`), so the text
    ///   varies with the roster; byte equality lives in
    ///   `tests/agent_description_fixture.rs`.
    /// * `Bash` — both commit-trailer sites interpolate
    ///   `getPublicModelName(getMainLoopModel())` (`src/tools/BashTool/prompt.ts:107`,
    ///   `:122`), i.e. the session's model; `tests/tool_description_fixture.rs`
    ///   normalizes exactly those two slots and compares the rest.
    /// * `WebSearch` — the prompt embeds `getLocalMonthYear()`
    ///   (`src/tools/WebSearchTool/prompt.ts:6,31`); the capture was taken while it
    ///   read "October 2026", and the wire fixture pins the clock with
    ///   `CLAUDE_CODE_OVERRIDE_DATE` instead of moving the process' date.
    /// * `AskUserQuestion` — the advertised arm is chosen at call time from mutable
    ///   session state: legacy's `prompt()` appends
    ///   `PREVIEW_FEATURE_PROMPT[getQuestionPreviewFormat()]` only when the entrypoint
    ///   opted in (`src/tools/AskUserQuestionTool/AskUserQuestionTool.tsx:117-125`,
    ///   `src/bootstrap/state.ts:1120-1126`), and the port mirrors that with
    ///   `ask_user::definition()` → `definition_for(session_preview_format())`
    ///   (`rust/tools/ask_user.rs:621-634`), whose unset case falls through to
    ///   `PreviewFormat::for_cli_session()` (`:318-325`) — the CLI/TTY cell, not the
    ///   `-p`/`mcp` cell the capture was taken in. Measured while adding this test:
    ///   the port renders the 1763-byte markdown arm where the capture holds the
    ///   1074-byte SDK arm. Both arms are pinned by `ask_user`'s own unit tests;
    ///   making a `serve` frame cell-aware is an `ask_user.rs`/`mcp.rs` change.
    const DESCRIPTION_ENVIRONMENT_DEPENDENT: [&str; 4] =
        ["Agent", "AskUserQuestion", "Bash", "WebSearch"];

    /// Parse the golden into `name -> description`, asserting each row's recorded
    /// byte count against its own text so a truncated row fails here rather than
    /// comparing equal to nothing.
    fn legacy_description_rows() -> Vec<(String, String)> {
        let mut rows = Vec::new();
        for line in LEGACY_DESCRIPTIONS.lines() {
            let line = line.trim_end_matches('\r');
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut fields = line.splitn(3, '\t');
            let name = fields.next().expect("golden row has a name").to_owned();
            let bytes: usize = fields
                .next()
                .unwrap_or_else(|| panic!("{name}: golden row has no byte count"))
                .parse()
                .unwrap_or_else(|error| panic!("{name}: bad byte count ({error})"));
            let quoted = fields
                .next()
                .unwrap_or_else(|| panic!("{name}: golden row has no description"));
            let description: String = serde_json::from_str(quoted)
                .unwrap_or_else(|error| panic!("{name}: golden row is not JSON ({error})"));
            assert_eq!(
                description.as_bytes().len(),
                bytes,
                "{name}: golden row was truncated or re-encoded"
            );
            rows.push((name, description));
        }
        rows
    }

    /// Compare the native descriptions with the legacy capture and the CodeNess Skill prompt.
    ///
    /// This is the definition-side twin of `tests/tool_description_fixture.rs`:
    /// that fixture proves the bytes reach the request body, this one proves the
    /// table has not reverted to an abbreviation — a regression class this tree has
    /// hit six times (`rust/tools/mod.rs` `Read`/`Edit`/`Write` once carried 37/38/50
    /// bytes against legacy's 1680/1095/620, `Grep` 63 against 866, and five
    /// `description()`-getter strings sat where `prompt()` belongs).
    #[test]
    fn advertised_descriptions_equal_the_legacy_capture() {
        let rows = legacy_description_rows();
        assert!(
            rows.len() >= 19,
            "the capture has {} rows; the default cell advertises 19, so a truncated \
             capture would make this test compare nothing",
            rows.len()
        );
        let advertised = definitions();
        let mut mismatched: Vec<String> = Vec::new();
        let mut compared = 0;
        for (name, legacy) in &rows {
            let Some(definition) = advertised
                .iter()
                .find(|definition| definition.name == *name)
            else {
                panic!("{name}: golden row has no definition in the pool");
            };
            if DESCRIPTION_ENVIRONMENT_DEPENDENT.contains(&name.as_str()) {
                continue;
            }
            compared += 1;
            let expected = if name == "Skill" {
                skill::SKILL_DESCRIPTION
            } else {
                legacy.as_str()
            };
            if definition.description != expected {
                mismatched.push(format!(
                    "{name}: advertised {} bytes, expected {}",
                    definition.description.as_bytes().len(),
                    expected.len()
                ));
            }
        }
        assert!(
            mismatched.is_empty(),
            "advertised descriptions are not legacy's captured prompt:\n{}",
            mismatched.join("\n")
        );
        assert!(
            compared >= 15,
            "only {compared} rows were compared; the capture has 19 and 4 are \
             environment-dependent, so fewer means rows stopped resolving"
        );
        for name in DESCRIPTION_ENVIRONMENT_DEPENDENT {
            assert!(
                advertised.iter().any(|definition| definition.name == name),
                "{name}: listed as environment-dependent but is not advertised at all"
            );
        }
    }
}
