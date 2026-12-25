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
mod call_scheduling;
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
pub(crate) mod powershell_mode_validation;
pub(crate) mod powershell_path_validation;
#[cfg(test)]
mod powershell_readonly_corpus;
pub(crate) mod powershell_readonly_validation;
mod powershell_security;
mod powershell_shared_commands;
pub(crate) mod progress;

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
pub(crate) mod worktree_safety;
mod worktree_session;

// These re-exports are the cross-domain handoff surface for the integration
// layer (tool names, schemas and the structured outputs of each tool). Some of
// them are only consumed by other domains, so silence the unused-import lint
// rather than trimming the documented surface.
#[allow(unused_imports)]
pub use agent_tool::{
    AGENT_TOOL_DESCRIPTION, AGENT_TOOL_NAME, AgentRefusal, AgentRun, AgentRunContext, RunnerHandle,
    SWARM_FIELDS, agent_prompt_description, agent_prompt_roster, agent_tool_definition,
    agent_tool_definition_for, run_agent_tool, swarms_enabled_from_env,
};
pub(crate) use agent_tool::{set_agent_tool_roster, try_child_instruction_block};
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
pub use call_scheduling::{
    can_execute_on_local_fork, is_concurrency_safe, is_concurrency_safe_call, is_parallel_batchable,
};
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
pub(crate) use workspace::MAX_EDIT_FILE_BYTES;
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

use crate::permission_mode::PermissionMode;
use crate::plan_mode_state::PlanModeState;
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
    /// Optional concise model instructions. Keep the full description in the
    /// registry for local search and the MCP server's tools/list response.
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

    /// Project only the text that will be sent. Cloning both descriptions first
    /// would copy several large prompts on every turn and compaction retry.
    pub(crate) fn for_request(&self, defer_loading: bool) -> Self {
        let description = self
            .function_description
            .as_deref()
            .filter(|brief| {
                !crate::mcp::is_mcp_tool_name(&self.name)
                    && brief.len() < self.description.len()
                    && !brief.trim().is_empty()
            })
            .unwrap_or(&self.description);
        Self {
            name: self.name.clone(),
            description: description.to_owned(),
            function_description: None,
            input_schema: self.input_schema.clone(),
            defer_loading,
            search_hint: self.search_hint.clone(),
        }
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

#[cfg(test)]
mod powershell_readonly_corpus_tests {
    use super::powershell_ast::{
        derive_security_flags, get_all_command_names, get_all_redirections, get_file_redirections,
        is_single_command,
    };
    use super::powershell_readonly_corpus::{PLATFORM_WINDOWS, PS_CASES, USER_TYPE_IS_ANT};
    use super::powershell_readonly_validation::{has_sync_security_concerns, is_read_only_command};
    use super::{
        PsParsed, powershell_command_is_safe, powershell_read_only_auto_allow_with_parsed,
    };
    use serde_json::{Value, from_str, to_value};

    #[test]
    fn captured_powershell_cases_replay_production_classifiers() {
        for case in PS_CASES {
            let parsed: PsParsed = from_str(case.parsed_json).unwrap_or_else(|error| {
                panic!("{}: captured parsed AST is invalid: {error}", case.command)
            });
            let expected_flags: Value = from_str(case.flags_json).expect("valid flags fixture");
            assert_eq!(
                to_value(derive_security_flags(&parsed)).expect("serializable flags"),
                expected_flags,
                "{}: security flags",
                case.command
            );

            let expected_names: Value = from_str(case.names_json).expect("valid names fixture");
            assert_eq!(
                to_value(get_all_command_names(&parsed)).expect("serializable names"),
                expected_names,
                "{}: command names",
                case.command
            );

            let expected_file_redirections: Value =
                from_str(case.file_redirects_json).expect("valid redirections fixture");
            // The capture stores each redirection as [operator, target, isMerging].
            let actual_file_redirections: Vec<_> = get_file_redirections(&parsed)
                .into_iter()
                .map(|redirection| {
                    (
                        redirection.operator.as_str(),
                        redirection.target.as_str(),
                        redirection.is_merging,
                    )
                })
                .collect();
            assert_eq!(
                to_value(actual_file_redirections).expect("serializable redirections"),
                expected_file_redirections,
                "{}: file redirections",
                case.command
            );
            assert_eq!(
                get_all_redirections(&parsed).len(),
                case.redirect_count,
                "{}: redirection count",
                case.command
            );
            assert_eq!(
                is_single_command(&parsed),
                case.single,
                "{}: single-command result",
                case.command
            );

            let actual_read_only = is_read_only_command(
                case.command,
                Some(&parsed),
                PLATFORM_WINDOWS,
                USER_TYPE_IS_ANT,
            );
            assert_eq!(
                actual_read_only, case.read_only,
                "{}: read-only result",
                case.command
            );

            let expected_security: Value =
                from_str(case.security_json).expect("valid security fixture");
            let actual_security = powershell_command_is_safe(case.command, &parsed);
            assert_eq!(
                to_value(&actual_security).expect("serializable security result"),
                expected_security,
                "{}: security result",
                case.command
            );
            let expected_auto_allow = !has_sync_security_concerns(case.command)
                && ((actual_read_only
                    && actual_security.behavior
                        == super::powershell_security::PsSecurityBehavior::Passthrough
                    && !parsed.has_using_statements.unwrap_or(false)
                    && !parsed.has_script_requirements.unwrap_or(false))
                    || super::powershell_readonly_validation::is_simple_read_only_command(
                        case.command,
                    ));
            assert_eq!(
                powershell_read_only_auto_allow_with_parsed(
                    case.command,
                    Some(&parsed),
                    PLATFORM_WINDOWS,
                    USER_TYPE_IS_ANT,
                ),
                expected_auto_allow,
                "{}: composed read-only auto-allow",
                case.command
            );
        }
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
                .map_or_default(|home| home.to_string_lossy().into_owned()),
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
        // The historical wire fixture referenced by earlier comments is not present in
        // this checkout, so byte equality is not currently enforced by a repository test.
        agent_tool::session_tool_definition(swarms_enabled),
        ToolDefinition::new(
            "Read",
            // Legacy advertises `tool.prompt()` (`src/utils/api.ts:171`, from
            // `FileReadTool.ts:347` through `renderPromptTemplate`,
            // `FileReadTool/prompt.ts:27-58`). The literal here — "Read a UTF-8
            // file under the workspace", 37 bytes against legacy's 1680 — was a
            // hand-written abbreviation with no decision behind it, so the binary
            // UNDER-CLAIMED to the model: none of the image / PDF / notebook /
            // screenshot bullets reached it. `READ_DESCRIPTION` is the runtime text
            // supplied to the tool schema. The historical fixture referenced by earlier
            // comments is not present in this checkout, so byte equality is not enforced.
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
                    "type":{"description":"File type to search (rg --type). Common types: js, py, rust, go, java, etc. Selects ripgrep's standard file-type filters.","type":"string"},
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
        if definition.function_description.is_none() {
            definition.function_description =
                builtin_function_description(&definition.name).map(Into::into);
        }
    }
    definitions
}

/// Attach static summaries while constructing built-ins, before external tools
/// are merged. A custom tool with the same name keeps its own instructions.
/// Tools with session-specific text supply their own summary at construction.
fn builtin_function_description(name: &str) -> Option<&'static str> {
    Some(match name {
        "Read" => concat!(
            "Read a file by absolute path, including images, screenshots, PDFs and Jupyter notebooks. ",
            "Text has 1-based line numbers and defaults to 2000 lines. Use offset and limit for large ",
            "files. For PDFs over 10 pages, supply pages (at most 20 per call)."
        ),
        "Edit" => concat!(
            "Read the file first, then replace exact text. Match indentation excluding Read's line ",
            "number and tab prefix. Include enough context to match once or set replace_all. ",
            "Prefer editing existing files. Add emojis only when requested."
        ),
        "Write" => concat!(
            "Create a file or overwrite it entirely. Read existing files first and prefer Edit for ",
            "partial changes. Create documentation or include emojis only when explicitly requested."
        ),
        "Glob" => "Find file paths by glob pattern, sorted by modification time.",
        "Grep" => concat!(
            "Search file contents with ripgrep regexes. Use this instead of shell grep or rg. ",
            "Escape literal braces. Results default to matching file paths. Use content for lines, ",
            "count for totals and multiline for cross-line patterns."
        ),
        "PowerShell" => concat!(
            "Run a noninteractive Windows PowerShell 5.1 command. The working directory persists, ",
            "variables and functions do not. Use dedicated file and search tools. Check the parent ",
            "before creating files, quote paths and specify UTF-8 for output. Use if ($?) for ",
            "dependent commands. Avoid &&, ||, ternary, ?? and native stderr redirection. ",
            "Use run_in_background for long operations. Diagnose failures before retrying. ",
            "Prefer new commits, avoid destructive Git commands and preserve hooks and signing ",
            "unless the user explicitly authorizes an exception."
        ),
        NOTEBOOK_EDIT_TOOL_NAME => concat!(
            "Replace or delete a Jupyter notebook cell by cell_id. To insert, supply cell_type ",
            "and optionally the preceding cell_id. Omit cell_id to insert at the start."
        ),
        WEB_FETCH_TOOL_NAME => concat!(
            "Fetch a public URL and extract information using the prompt. Prefer an available MCP ",
            "fetcher, especially for private or authenticated pages, and gh for GitHub. HTTP upgrades ",
            "to HTTPS. Cross-host redirects require a separate request. Large results may be summarized."
        ),
        TASK_OUTPUT_TOOL_NAME => concat!(
            "Retrieve a background task's status and output by task_id. Prefer Read on its output ",
            "file when available. Set block=false for an immediate status check."
        ),
        TASK_CREATE_TOOL_NAME => concat!(
            "Track multi-step work, plan steps or explicitly requested tasks. Skip trivial requests. ",
            "Check TaskList for duplicates. Use an imperative subject, actionable description and ",
            "present-continuous activeForm. New tasks are pending and unassigned. Use TaskUpdate ",
            "for ownership, dependencies and status."
        ),
        TASK_GET_TOOL_NAME => {
            "Retrieve task details and dependencies by ID. Resolve blockers before starting work."
        }
        TASK_UPDATE_TOOL_NAME => concat!(
            "Read the current task with TaskGet before updating fields, dependencies or ownership. ",
            "Mark work in_progress when starting and completed only when fully done. Keep unfinished ",
            "work open and record blockers. The deleted status permanently removes the task."
        ),
        TASK_LIST_TOOL_NAME => concat!(
            "List task IDs, subjects, statuses, owners and open dependencies. After completing work, ",
            "look for pending unassigned tasks with no blockers, preferring the lowest ID. Claim ",
            "with TaskUpdate and use TaskGet for details."
        ),
        ENTER_WORKTREE_TOOL_NAME => concat!(
            "Only when the user explicitly requests a worktree, create or resume an isolated Git ",
            "worktree and switch this session into it. Requires a Git repository or configured ",
            "worktree hooks and no active worktree. Use ExitWorktree to leave."
        ),
        EXIT_WORKTREE_TOOL_NAME => concat!(
            "Only when the user requests it, leave this session's EnterWorktree and restore the ",
            "original directory. Use keep to preserve the worktree and branch. remove deletes both. ",
            "If changes or unique commits block removal, obtain explicit user confirmation before ",
            "retrying with discard_changes=true."
        ),
        TEAM_CREATE_TOOL_NAME => concat!(
            "Create a team and shared task list for requested collaboration or complex parallel ",
            "work. Spawn named teammates with Agent and team_name. Match their tools to the task, ",
            "reserving implementation for agents with write access. Assign unblocked tasks by name ",
            "with TaskUpdate, communicate via SendMessage and report blockers to the team lead. ",
            "Idle teammates can receive messages and notify you automatically."
        ),
        TEAM_DELETE_TOOL_NAME => concat!(
            "Remove the current team, shared task list and session bindings when work is complete. ",
            "Gracefully shut down all teammates first."
        ),
        SEND_MESSAGE_TOOL_NAME => concat!(
            "Message a teammate by name. Only broadcast when everyone needs the message. Ordinary ",
            "output is private and incoming messages arrive automatically. Use TaskUpdate for status. ",
            "Reply to shutdown or plan approval requests with the matching response type, request_id ",
            "and approve flag. Approving shutdown ends your process. Request shutdown only when asked."
        ),
        _ => return None,
    })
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

/// Remove the model-invoked Skill tool when slash commands are disabled.
/// Apply this to the completed tool pool so later MCP/LSP additions cannot
/// reintroduce a `Skill` schema into the request.
pub fn remove_skill_tool_when_slash_commands_disabled(
    definitions: &mut Vec<ToolDefinition>,
    disabled: bool,
) {
    if disabled {
        definitions.retain(|definition| definition.name != SKILL_TOOL_NAME);
    }
}

#[cfg(test)]
mod disable_slash_command_tests {
    use super::*;

    #[test]
    fn disabled_session_does_not_send_the_skill_schema() {
        let mut enabled = definitions_for_session(false, false);
        assert!(
            enabled
                .iter()
                .any(|definition| definition.name == SKILL_TOOL_NAME)
        );
        remove_skill_tool_when_slash_commands_disabled(&mut enabled, false);
        assert!(
            enabled
                .iter()
                .any(|definition| definition.name == SKILL_TOOL_NAME)
        );

        remove_skill_tool_when_slash_commands_disabled(&mut enabled, true);
        assert!(
            !enabled
                .iter()
                .any(|definition| definition.name == SKILL_TOOL_NAME)
        );
        assert!(enabled.iter().any(|definition| definition.name == "Bash"));

        // Exercise the actual request projection too: a disabled session's
        // request must not carry Skill's input schema.
        let request = crate::tool_discovery::request_tools(
            &enabled,
            &std::collections::HashSet::new(),
            &[],
            &std::collections::HashSet::new(),
            false,
            &crate::permissions::Permissions::default(),
        );
        assert!(
            !request
                .iter()
                .any(|definition| definition.name == SKILL_TOOL_NAME)
        );
    }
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
    for definition in &mut definitions {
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
    /// `CODENESS_CONFIG_DIR` or `~/.codeness`. This state uses the writable
    /// home, not the separate `CLAUDE_CONFIG_DIR` override; old task lists
    /// are not imported implicitly.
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
    /// sources on first use. Forks share this snapshot, including the system
    /// prompts, until the executor installs a new roster.
    agent_roster: Option<Arc<[crate::agents::AgentDefinition]>>,
    /// `allowedHttpHookUrls`-style session facts the Agent guards need: the
    /// session's own team (legacy `appState.teamContext.teamName`, mirrored by
    /// `team_context`), plus the `Agent(x,y)` cap and `Agent(type)` deny rules
    /// from the permission context.
    agent_allowed_types: Option<Vec<String>>,
    agent_denied_types: Vec<String>,
    /// Keep CLI provenance for refusal messages when settings also deny types.
    agent_cli_denied_types: Vec<String>,
    agent_prompt_current: bool,
    /// Tool names removed from a child's pool by inherited CLI deny rules.
    agent_denied_tool_names: Vec<String>,
    /// Enforce that inherited deny list as pool absence inside a child agent.
    subagent_enforce_tool_pool: bool,
    /// The session's tool names (built-ins + MCP) for the Agent tool's
    /// `tools:`/`requiredMcpServers` resolution. `None` falls back to
    /// [`definitions`], which under-reports MCP tools.
    advertised_tools: Option<Arc<[String]>>,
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
            agent_cli_denied_types: Vec::new(),
            agent_prompt_current: false,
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
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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
    /// legacy-shaped config home (`CLAUDE_CONFIG_DIR` or `~/.codeness`), the canonicalized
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
        self.invalidate_agent_prompt();
        self.agent_roster = Some(roster.into());
    }

    fn dispatch_roster(&mut self) -> Arc<[crate::agents::AgentDefinition]> {
        self.agent_roster
            .get_or_insert_with(|| agent_tool::default_roster().into())
            .clone()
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
        self.invalidate_agent_prompt();
        self.advertised_tools = Some(names.into());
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
        self.invalidate_agent_prompt();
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
        self.invalidate_agent_prompt();
        self.agent_cli_denied_types = denied.clone();
        self.agent_denied_types = denied;
    }

    /// A skill can restore the original definitions independently of the
    /// executor's tool names. Rebuild Agent on the next request in that case.
    pub(crate) fn invalidate_agent_prompt(&mut self) {
        self.agent_prompt_current = false;
    }

    /// Share the live tool pool and merged policy between Agent's description
    /// and dispatch. Include deferred tools before ToolSearch hides schemas.
    pub(crate) fn refresh_agent_tools(
        &mut self,
        definitions: &mut [ToolDefinition],
        permissions: &crate::permissions::Permissions,
    ) {
        let denied = permissions.denied_agent_types();
        let names = definitions
            .iter()
            .filter(|tool| !permissions.is_blanket_denied(&tool.name))
            .map(|tool| &tool.name);
        if self.agent_prompt_current
            && self.agent_denied_types == denied
            && self
                .advertised_tools
                .as_deref()
                .is_some_and(|previous| previous.iter().eq(names.clone()))
        {
            return;
        }
        let names: Vec<_> = names.cloned().collect();
        self.agent_denied_types = denied;
        if let Some(roster) = self.agent_roster.as_deref()
            && let Some(agent) = definitions
                .iter_mut()
                .find(|tool| tool.name == AGENT_TOOL_NAME)
        {
            let visible = agent_prompt_roster(
                roster,
                &agent_tool::mcp_servers_with_tools(&names),
                self.agent_allowed_types.as_deref(),
                &self.agent_denied_types,
            );
            set_agent_tool_roster(agent, &visible);
        }
        self.advertised_tools = Some(names.into());
        self.agent_prompt_current = true;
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

    fn advertised_tool_names(&self) -> Arc<[String]> {
        match &self.advertised_tools {
            Some(names) => Arc::clone(names),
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
        let roster = self.dispatch_roster();
        let advertised = self.advertised_tool_names();
        let requested_type = call.input["subagent_type"]
            .as_str()
            .unwrap_or("general-purpose");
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
            denied_agent_rule_source: self
                .agent_cli_denied_types
                .iter()
                .any(|name| name == requested_type)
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
                        .map_or_default(|code| format!("Exit code {code}"))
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
        let result = fork.execute_with_cancel(call, cancelled);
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
                    cancel: api_cancel,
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
                let cwd = self.workspace.root().to_path_buf();
                let session_id = self.session_id_label();
                let mut shared = self
                    .team_context
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let mut tasks = TaskStore::new(
                    store.home(),
                    shared.resolve_task_list_id(&self.team_identity, &session_id),
                );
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
            lsp_tool::LSP_TOOL_NAME => lsp_tool::execute_shared(
                self.lsp_pool.as_deref(),
                &call.input,
                self.workspace.root(),
                cancelled,
            ),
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
        for name in self.advertised_tool_names().iter() {
            if name == tool_search::TOOL_SEARCH_TOOL_NAME {
                continue;
            }
            let definition = local_definitions
                .iter()
                .find(|definition| definition.name == *name);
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

    /// Rebuild workspace-derived Skill discovery roots after a successful
    /// workspace-root switch while retaining explicit and plugin roots.
    pub fn refresh_skill_roots_for_workspace(&mut self) {
        self.skills.rebuild_for_workspace(self.workspace.root());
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
    /// pool within one deadline, including time waiting for the pool lock.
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
        lsp_tool::shutdown_shared(shared, deadline)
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
/// This writable state does not use the `CLAUDE_CONFIG_DIR` override or import
/// old task lists implicitly. A shared default spelling does not change the
/// explicit writable-home selection policy.
fn default_config_home() -> Result<PathBuf> {
    match std::env::var_os("CODENESS_CONFIG_DIR") {
        Some(value) if !value.is_empty() => Ok(PathBuf::from(value)),
        _ => crate::config::home_dir()
            .context("cannot locate the home directory; set CODENESS_CONFIG_DIR")
            .map(|home| home.join(".codeness")),
    }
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
/// * `powershell_readonly_corpus.rs` — included as a test-only sibling module
///   below. Its 145 captured cases replay the production AST-derived flags,
///   read-only classifier, security validators, and composed auto-allow gate.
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
    /// Included as a test-only sibling module below.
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
mod local_tools_snapshot_tests {
    use super::LocalTools;
    use std::sync::Arc;

    #[test]
    fn agent_denied_default_preserves_custom_text() {
        let mut roster = crate::agents::built_in_agents_for(crate::agents::BuiltinAgentGates::all());
        roster.truncate(1);
        let quote = "Reviewer. If omitted, the general-purpose agent is used.";
        roster[0].agent_type = "reviewer".into();
        roster[0].when_to_use = quote.into();
        let detailed = super::agent_tool::agent_prompt_description_for(&roster, false);
        assert!(detailed.contains(quote));
        let default_hint = "If omitted, the general-purpose agent is used.";
        assert_eq!(detailed.matches(default_hint).count(), 1);
        let mut tool = super::agent_tool_definition_for("", false);
        super::agent_tool::set_agent_tool_roster(&mut tool, &roster);
        let brief = tool.function_description.as_deref().unwrap();
        assert!(brief.contains(quote));
        assert!(brief.contains("Specify subagent_type"));
    }

    #[test]
    fn agent_roster_restores_custom_default_after_mcp_or_policy_changes() {
        use crate::permissions::Permissions;
        use crate::tools::{ToolDefinition, agent_tool_definition_for};

        let root = tempfile::tempdir().unwrap();
        let mut local = LocalTools::new_with_config_home(root.path(), &[], root.path()).unwrap();
        let mut roster = crate::agents::built_in_agents_for(crate::agents::BuiltinAgentGates::all());
        let mut default = roster[0].clone();
        default.agent_type = "general-purpose".into();
        default.source = crate::agents::AgentSource::Flag;
        default.when_to_use = "Custom default".into();
        default.required_mcp_servers = vec!["fixture".into()];
        roster.push(default);
        local.set_agent_roster(crate::agents::active_agents(&roster));
        let agent = agent_tool_definition_for("", false);
        let mut tools = vec![agent.clone()];
        let base = Permissions::default();
        let blocked = Permissions::with_tool_filters(None::<[&str; 0]>, ["Task(general-purpose)"]);
        let check = |local: &mut LocalTools, tools: &mut [ToolDefinition], policy: &Permissions, visible: bool| {
            local.refresh_agent_tools(tools, policy);
            let text = tools[0].function_description.as_deref().unwrap();
            assert!(text.contains("- Plan:"));
            assert_eq!(text.contains("- general-purpose: Custom default"), visible);
            assert_eq!(text.matches("- general-purpose:").count(), usize::from(visible));
            assert_eq!(text.contains("selects general-purpose."), visible);
            assert_eq!(tools[0].description.contains("If omitted, the general-purpose agent is used."), visible);
        };
        check(&mut local, &mut tools, &base, false);
        let mcp = ToolDefinition::new("mcp__fixture__read", "read", serde_json::json!({}));
        tools.push(mcp.clone());
        check(&mut local, &mut tools, &base, true);
        check(&mut local, &mut tools, &blocked, false);
        check(&mut local, &mut tools, &base, true);
        tools.pop();
        check(&mut local, &mut tools, &base, false);
        tools.push(mcp);
        check(&mut local, &mut tools, &base, true);
        tools[0] = agent;
        local.invalidate_agent_prompt();
        check(&mut local, &mut tools, &base, true);
        roster.last_mut().unwrap().when_to_use = "Updated default".into();
        local.set_agent_roster(crate::agents::active_agents(&roster));
        local.refresh_agent_tools(&mut tools, &base);
        let text = tools[0].function_description.as_deref().unwrap();
        assert!(text.contains("- general-purpose: Updated default"));
        assert!(!text.contains("Custom default"));
    }

    #[test]
    fn agent_roster_tracks_effective_denials_and_live_mcp_tools() {
        use crate::permissions::{PermissionRuleBehavior, PermissionRuleSource, Permissions};
        use crate::tools::{ToolDefinition, agent_tool_definition_for};

        let root = tempfile::tempdir().unwrap();
        let mut local = LocalTools::new_with_config_home(root.path(), &[], root.path()).unwrap();
        let mut roster = crate::agents::built_in_agents_for(crate::agents::BuiltinAgentGates::all());
        let mut custom = roster[0].clone();
        custom.agent_type = "reviewer".into();
        custom.when_to_use = "Check changes".into();
        custom.required_mcp_servers = vec!["Docs".into()];
        roster.push(custom);
        local.set_agent_roster(roster);
        local.set_agent_type_rules(None, vec!["Explore".into()]);
        let mut tools = vec![agent_tool_definition_for("", false)];
        let mut policy = Permissions::with_tool_filters(None::<[&str; 0]>, ["Task(Explore)"])
            .with_settings_sources([(
                PermissionRuleSource::UserSettings,
                serde_json::json!({"permissions": {
                    "deny": ["Agent(Plan)"], "allow": ["Agent(Explore)"],
                    "ask": ["Agent(reviewer)"]
                }}),
            )]);
        let check = |local: &mut LocalTools,
                     tools: &mut [ToolDefinition],
                     policy: &Permissions,
                     docs: bool,
                     plan: bool| {
            local.refresh_agent_tools(tools, policy);
            let text = tools[0].function_description.as_deref().unwrap();
            assert!(!text.contains("- Explore:"));
            assert_eq!(text.contains("- Plan:"), plan);
            assert_eq!(text.contains("- reviewer: Check changes"), docs);
            assert_eq!(local.agent_denied_types.iter().any(|name| name == "Plan"), !plan);
            assert!(local.agent_denied_types.iter().any(|name| name == "Explore"));
        };
        check(&mut local, &mut tools, &policy, false, false);
        tools.push(ToolDefinition::new(
            "mcp__docs__read",
            "read",
            serde_json::json!({}),
        ));
        check(&mut local, &mut tools, &policy, true, false);
        let snapshot = local.advertised_tool_names();
        tools[1].description = "updated without a name change".into();
        check(&mut local, &mut tools, &policy, true, false);
        assert!(Arc::ptr_eq(&snapshot, &local.advertised_tool_names()));
        assert_eq!(tools[1].description, "updated without a name change");
        let restricted = policy.with_settings_sources([(
            PermissionRuleSource::Session,
            serde_json::json!({"permissions": {"deny": ["mcp__docs__read"]}}),
        )]);
        check(&mut local, &mut tools, &restricted, false, false);
        policy.remove_source_rules(
            PermissionRuleSource::UserSettings,
            PermissionRuleBehavior::Deny,
            None,
        );
        check(&mut local, &mut tools, &policy, true, true);
        tools.pop();
        check(&mut local, &mut tools, &policy, false, true);
        let denied_default = Permissions::with_tool_filters(
            None::<[&str; 0]>,
            ["Agent(general-purpose)"],
        );
        local.refresh_agent_tools(&mut tools, &denied_default);
        let text = tools[0].function_description.as_deref().unwrap();
        assert!(text.contains("Specify subagent_type"));
        assert!(!text.contains("selects general-purpose"));
    }

    #[test]
    fn fork_shares_agent_and_tool_snapshots_until_replacement() {
        let root = tempfile::tempdir().unwrap();
        let mut local = LocalTools::new_with_config_home(root.path(), &[], root.path()).unwrap();
        local.set_agent_roster(crate::agents::built_in_agents());
        local.set_advertised_tools(vec!["Read".into(), "mcp__docs__find".into()]);
        let mut fork = local.fork();

        assert!(Arc::ptr_eq(
            &local.dispatch_roster(),
            &fork.dispatch_roster()
        ));
        assert!(Arc::ptr_eq(
            &local.advertised_tool_names(),
            &fork.advertised_tool_names()
        ));

        local.set_agent_roster(Vec::new());
        local.set_advertised_tools(vec!["Write".into()]);
        assert!(local.dispatch_roster().is_empty());
        assert_eq!(&*local.advertised_tool_names(), &["Write"]);
        assert!(!fork.agent_type_names().is_empty());
        assert_eq!(&*fork.advertised_tool_names(), &["Read", "mcp__docs__find"]);
    }
}

#[cfg(test)]
mod schema_description_inventory_tests {
    use super::{
        TOOL_OUTPUT_SCHEMAS, ToolDefinition, definitions_advertised_for_gated_with_tool_search,
        output_schema_for,
    };
    use serde_json::Value;
    use sha2::{Digest, Sha256};
    use std::collections::HashSet;

    #[derive(Debug)]
    struct DescriptionRow {
        profile: &'static str,
        tool: String,
        pointer: String,
        value_kind: &'static str,
        value_preview: String,
        bytes: usize,
        sha256: String,
    }

    fn pointer_part(part: &str) -> String {
        part.replace('~', "~0").replace('/', "~1")
    }

    fn push_description(
        rows: &mut Vec<DescriptionRow>,
        profile: &'static str,
        tool: &str,
        pointer: &str,
        text: &str,
    ) {
        assert!(
            !text.trim().is_empty(),
            "empty description at {tool}{pointer}"
        );
        rows.push(DescriptionRow {
            profile,
            tool: tool.to_owned(),
            pointer: pointer.to_owned(),
            value_kind: "string",
            value_preview: text.to_owned(),
            bytes: text.len(),
            sha256: format!("{:x}", Sha256::digest(text.as_bytes())),
        });
    }

    fn json_value_kind(value: &Value) -> &'static str {
        match value {
            Value::Null => "null",
            Value::Bool(_) => "boolean",
            Value::Number(_) => "number",
            Value::String(_) => "string",
            Value::Array(_) => "array",
            Value::Object(_) => "object",
        }
    }

    fn collect_descriptions(
        value: &Value,
        pointer: &str,
        rows: &mut Vec<DescriptionRow>,
        profile: &'static str,
        tool: &str,
    ) {
        match value {
            Value::Object(object) => {
                for (key, child) in object {
                    let child_pointer = format!("{pointer}/{}", pointer_part(key));
                    if key == "description" {
                        if let Some(text) = child.as_str() {
                            push_description(rows, profile, tool, &child_pointer, text);
                        } else {
                            // Preserve non-text description values as counterexamples instead
                            // of silently dropping them from the inventory.
                            let serialized = child.to_string();
                            rows.push(DescriptionRow {
                                profile,
                                tool: tool.to_owned(),
                                pointer: child_pointer.clone(),
                                value_kind: json_value_kind(child),
                                value_preview: serialized.clone(),
                                bytes: serialized.len(),
                                sha256: format!("{:x}", Sha256::digest(serialized.as_bytes())),
                            });
                        }
                    }
                    collect_descriptions(child, &child_pointer, rows, profile, tool);
                }
            }
            Value::Array(array) => {
                for (index, child) in array.iter().enumerate() {
                    collect_descriptions(child, &format!("{pointer}/{index}"), rows, profile, tool);
                }
            }
            _ => {}
        }
    }

    fn collect_provider_descriptions(
        profile: &'static str,
        definitions: Vec<ToolDefinition>,
        rows: &mut Vec<DescriptionRow>,
    ) {
        for definition in definitions {
            let effective_description = definition
                .function_description
                .as_deref()
                .unwrap_or(&definition.description);
            push_description(
                rows,
                profile,
                &definition.name,
                "/description",
                effective_description,
            );
            collect_descriptions(
                &definition.input_schema,
                "/input_schema",
                rows,
                profile,
                &definition.name,
            );
        }
    }

    fn collect_mcp_output_descriptions(rows: &mut Vec<DescriptionRow>) {
        for (tool, raw_schema) in TOOL_OUTPUT_SCHEMAS {
            let schema = output_schema_for(tool).expect("registered MCP output schema parses");
            let parsed: Value = serde_json::from_str(raw_schema).expect("schema string is JSON");
            assert_eq!(schema, parsed);
            collect_descriptions(&schema, "/output_schema", rows, "mcp-output", tool);
        }
    }

    #[test]
    fn builtin_request_descriptions_preserve_preview_format_and_worktree_consent() {
        use super::{PreviewFormat, ask_user, definitions};

        for format in [
            PreviewFormat::None,
            PreviewFormat::Markdown,
            PreviewFormat::Html,
        ] {
            let text = ask_user::definition_for(format)
                .for_request(false)
                .description;
            assert_eq!(text.contains("Markdown"), format == PreviewFormat::Markdown);
            assert_eq!(text.contains("HTML"), format == PreviewFormat::Html);
            assert_eq!(
                text.contains("single-select"),
                format != PreviewFormat::None
            );
        }
        let registry = definitions();
        let description = |name: &str| {
            registry
                .iter()
                .find(|tool| tool.name == name)
                .unwrap()
                .for_request(false)
                .description
        };
        assert!(description("EnterWorktree").contains("explicitly requests a worktree"));
        let exit = description("ExitWorktree");
        assert!(exit.contains("explicit user confirmation"));
        assert!(exit.contains("discard_changes=true"));
    }

    #[test]
    fn advertised_tool_schema_descriptions_have_stable_inventory_keys() {
        let mut rows = Vec::new();
        collect_provider_descriptions(
            "baseline",
            definitions_advertised_for_gated_with_tool_search(
                false, false, None, false, false, false,
            ),
            &mut rows,
        );
        collect_provider_descriptions(
            "all-gates-enabled",
            definitions_advertised_for_gated_with_tool_search(
                true,
                true,
                Some("true".to_owned()),
                true,
                true,
                true,
            ),
            &mut rows,
        );
        collect_mcp_output_descriptions(&mut rows);

        let keys: HashSet<(&str, &str, &str)> = rows
            .iter()
            .map(|row| (row.profile, row.tool.as_str(), row.pointer.as_str()))
            .collect();
        assert_eq!(
            keys.len(),
            rows.len(),
            "description inventory keys must be unique"
        );
        assert!(
            rows.len() > 100,
            "expected broad provider/MCP schema prose coverage"
        );
        assert!(
            rows.iter()
                .all(|row| row.bytes > 0 && row.sha256.len() == 64)
        );
        let non_text: Vec<_> = rows
            .iter()
            .filter(|row| row.value_kind != "string")
            .collect();
        println!("non-string schema description counterexamples: {non_text:?}");
        assert!(non_text.iter().all(|row| !row.value_preview.is_empty()));
        assert!(rows.iter().any(|row| {
            row.profile == "baseline" && row.tool == "Bash" && row.pointer == "/description"
        }));
        assert!(rows.iter().any(|row| {
            row.profile == "mcp-output"
                && row.tool == "AskUserQuestion"
                && row.pointer.starts_with("/output_schema/")
        }));
    }
}
