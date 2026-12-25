//! Subagent definitions, tool resolution, and execution.
//!
//! Ports `src/tools/AgentTool/`:
//!
//! * `loadAgentsDir.ts` — markdown/JSON agent definition parsing, source
//!   precedence, MCP requirement filtering, and tool resolution.
//! * `built-in/*` — the built-in agent definitions and their system prompts.
//! * `AgentTool.tsx` / `agentToolUtils.ts` — the tool input schema, the sync
//!   result trailer, and `runAgent`'s orchestration.
//! * `src/utils/forkedAgent.ts` — cache-safe params, isolated subagent
//!   contexts, forked command preparation, and the forked run entry. The
//!   model-call boundary cannot replay the parent's message prefix (see the
//!   section comment), so the cache-sharing half is assembled and checked here
//!   but the history half is recorded as unreachable rather than faked.
//!
//! Model calls are deliberately behind [`SubagentRunner`]: the query loop and
//! API client belong to another domain, so this module builds the request
//! (system prompt, resolved tools, hooks context, limits), drives the
//! `SubagentStart` / `SubagentStop` hooks, and assembles the result the parent
//! agent sees. `codeness agents` remains a read-only listing.
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    env, fs,
    io::{self, Read},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde_json::{Value, json};

use crate::{
    api::{CancellationToken, ContentBlock, RichMessage, subagent_runner::RunCancellation},
    attachments::FileStateCache,
    cli_args::GenericArgs,
    model_tiers::ModelTier,
    tools::tool_result_budget::{ContentReplacementState, clone_content_replacement_state},
};

const MAX_AGENT_BYTES: u64 = 64 * 1024;
const MAX_AGENT_PROMPT_FILE_BYTES: u64 = 1024 * 1024;
const MAX_AGENT_DEPTH: usize = 2;
/// Maximum bytes read from one instruction or memory file (CLAUDE.md, a rule,
/// or an `@include`). The metadata check rejects a known-oversized file before
/// its contents are allocated; the bounded read catches files that grow while
/// being opened.
pub const MAX_MEMORY_FILE_BYTES: usize = 1024 * 1024;

/// Tool name the parent uses to spawn a subagent.
pub const AGENT_TOOL_NAME: &str = "Agent";
/// Legacy wire name, still accepted in permission rules and hooks.
pub const LEGACY_AGENT_TOOL_NAME: &str = "Task";
// `VERIFICATION_AGENT_TYPE` was defined here as well as in
// `tools/todo.rs`, with no reference to this copy anywhere in the tree
// (`grep -rn "VERIFICATION_AGENT_TYPE" rust/` finds the todo.rs one used by
// `task_store.rs` twice and this one zero times). Two constants for one legacy
// value can drift, so the copy is removed rather than annotated: this was true
// dead code, not an unreachable-but-needed declaration like the ones in
// `agent_summary.rs`.
/// Built-in agents that run once and return a report; the parent never
/// continues them, so the `agentId`/usage trailer is omitted.
pub const ONE_SHOT_BUILTIN_AGENT_TYPES: [&str; 2] = ["Explore", "Plan"];

/// Tool name for reading files from the filesystem.
pub const FILE_READ_TOOL_NAME: &str = "Read";

/// Tool name for editing existing files using string replacement.
pub const FILE_EDIT_TOOL_NAME: &str = "Edit";

/// Tool name for writing new files or overwriting existing ones.
pub const FILE_WRITE_TOOL_NAME: &str = "Write";

/// Tool name for executing Bash commands.
pub const BASH_TOOL_NAME: &str = "Bash";

/// Tool name for executing PowerShell commands on Windows.
pub const POWERSHELL_TOOL_NAME: &str = "PowerShell";

/// Tool name for finding files matching glob patterns.
pub const GLOB_TOOL_NAME: &str = "Glob";

/// Tool name for searching file contents using regex patterns.
pub const GREP_TOOL_NAME: &str = "Grep";

/// Tool name for editing Jupyter notebook files.
pub const NOTEBOOK_EDIT_TOOL_NAME: &str = "NotebookEdit";

/// Tool name for searching the web via search engines.
pub const WEB_SEARCH_TOOL_NAME: &str = "WebSearch";

/// Tool name for fetching content from URLs.
pub const WEB_FETCH_TOOL_NAME: &str = "WebFetch";

/// Tool name for writing TODO items to task storage.
pub const TODO_WRITE_TOOL_NAME: &str = "TodoWrite";

/// Tool name for invoking packaged skill instructions.
pub const SKILL_TOOL_NAME: &str = "Skill";

/// Tool name for loading deferred tool schemas at runtime.
pub const TOOL_SEARCH_TOOL_NAME: &str = "ToolSearch";

/// Tool name for structured output with JSON schema validation.
pub const SYNTHETIC_OUTPUT_TOOL_NAME: &str = "StructuredOutput";

/// Tool name for returning task results to the parent agent.
pub const TASK_OUTPUT_TOOL_NAME: &str = "TaskOutput";

/// Tool name for stopping background tasks.
pub const TASK_STOP_TOOL_NAME: &str = "TaskStop";

/// Tool name for exiting plan mode and returning to execution.
pub const EXIT_PLAN_MODE_TOOL_NAME: &str = "ExitPlanMode";

/// Tool name for entering plan mode to design implementation strategies.
pub const ENTER_PLAN_MODE_TOOL_NAME: &str = "EnterPlanMode";

/// Tool name for prompting the user with interactive questions.
pub const ASK_USER_QUESTION_TOOL_NAME: &str = "AskUserQuestion";

/// Tool name for entering an isolated git worktree.
pub const ENTER_WORKTREE_TOOL_NAME: &str = "EnterWorktree";

/// Tool name for exiting a git worktree and returning to the main checkout.
pub const EXIT_WORKTREE_TOOL_NAME: &str = "ExitWorktree";
/// Legacy's `WorkflowTool` name. Kept in this list because the list mirrors
/// `src/constants/tools.ts` one-for-one, but nothing in this build constructs a
/// workflow tool — `grep -rn "WORKFLOW_TOOL_NAME" rust/` finds this line and
/// nothing else. Annotated rather than deleted so the list stays a faithful
/// transcription of legacy's constants; deleting it would make a future
/// `tools.ts` diff look like a missing entry.
#[allow(dead_code)]
pub const WORKFLOW_TOOL_NAME: &str = "workflow";

/// Execution capability enforced by the subagent runner. This is independent
/// of permission mode so `BypassPermissions` and hook grants cannot broaden it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentAccessMode {
    #[default]
    Standard,
    ReadOnly,
}

impl SubagentAccessMode {
    /// Combine persisted and current capabilities without allowing either
    /// source to broaden the other.
    pub const fn most_restrictive(self, other: Self) -> Self {
        match (self, other) {
            (Self::ReadOnly, _) | (_, Self::ReadOnly) => Self::ReadOnly,
            _ => Self::Standard,
        }
    }

    /// Safe default for pre-capability sidecars. Explore and Plan were
    /// historically read-only built-ins, so keep that restriction even though
    /// old metadata did not record the source identity.
    pub fn legacy_resume_default(agent_type: Option<&str>) -> Self {
        match agent_type {
            Some("Explore" | "Plan") => Self::ReadOnly,
            _ => Self::Standard,
        }
    }

    /// Tools that do not perform writes, process execution, or external MCP
    /// calls. Keep this deliberately narrow until other tools expose a typed
    /// read-only capability of their own.
    pub fn allows_tool(self, name: &str) -> bool {
        match self {
            Self::Standard => true,
            Self::ReadOnly => matches!(name, FILE_READ_TOOL_NAME | GLOB_TOOL_NAME | GREP_TOOL_NAME),
        }
    }
}

/// Tools no subagent may use, from `src/constants/tools.ts`.
pub const ALL_AGENT_DISALLOWED_TOOLS: &[&str] = &[
    TASK_OUTPUT_TOOL_NAME,
    EXIT_PLAN_MODE_TOOL_NAME,
    ENTER_PLAN_MODE_TOOL_NAME,
    // The Agent tool is excluded so subagents cannot nest by default.
    AGENT_TOOL_NAME,
    ASK_USER_QUESTION_TOOL_NAME,
    TASK_STOP_TOOL_NAME,
];

/// Tools custom (non built-in) agents may not use. Legacy mirrors the
/// all-agent list.
pub const CUSTOM_AGENT_DISALLOWED_TOOLS: &[&str] = ALL_AGENT_DISALLOWED_TOOLS;

/// Tools a background agent may use.
pub const ASYNC_AGENT_ALLOWED_TOOLS: &[&str] = &[
    FILE_READ_TOOL_NAME,
    WEB_SEARCH_TOOL_NAME,
    TODO_WRITE_TOOL_NAME,
    GREP_TOOL_NAME,
    WEB_FETCH_TOOL_NAME,
    GLOB_TOOL_NAME,
    BASH_TOOL_NAME,
    POWERSHELL_TOOL_NAME,
    FILE_EDIT_TOOL_NAME,
    FILE_WRITE_TOOL_NAME,
    NOTEBOOK_EDIT_TOOL_NAME,
    SKILL_TOOL_NAME,
    SYNTHETIC_OUTPUT_TOOL_NAME,
    TOOL_SEARCH_TOOL_NAME,
    ENTER_WORKTREE_TOOL_NAME,
    EXIT_WORKTREE_TOOL_NAME,
];

// ---------------------------------------------------------------------------
// definitions
// ---------------------------------------------------------------------------

/// Source location of an agent definition.
///
/// Determines precedence when multiple agents share the same name.
/// Later sources override earlier ones (BuiltIn < Plugin < User < Project < Local < Flag < Managed).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum AgentSource {
    /// Built-in agent shipped with the CLI.
    BuiltIn,
    /// Agent from a plugin directory.
    Plugin,
    /// Agent from user config directory (~/.claude/agents).
    User,
    /// Agent from project .claude/agents directory.
    Project,
    /// Agent from local session-specific directory.
    Local,
    /// Agent from command-line flag (--agent-def).
    Flag,
    /// Agent from managed/remote configuration.
    Managed,
}

impl AgentSource {
    pub const fn label(self) -> &'static str {
        match self {
            Self::User => "User agents",
            Self::Project => "Project agents",
            Self::Local => "Local agents",
            Self::Plugin => "Plugin agents",
            Self::Flag => "Flag agents",
            Self::Managed => "Managed agents",
            Self::BuiltIn => "Built-in agents",
        }
    }

    /// Later sources win, matching `getActiveAgentsFromList` ordering
    /// (built-in, plugin, user, project, local, flag, managed).
    pub const fn precedence(self) -> u8 {
        match self {
            Self::BuiltIn => 0,
            Self::Plugin => 1,
            Self::User => 2,
            Self::Project => 3,
            Self::Local => 4,
            Self::Flag => 5,
            Self::Managed => 6,
        }
    }
}

/// Memory scope for agent memory files.
///
/// Determines where agent memory is stored and shared across sessions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentMemoryScope {
    /// Memory stored in user config directory, shared across all projects.
    User,
    /// Memory stored in project directory, shared across local sessions.
    Project,
    /// Memory stored in local session directory, isolated to the session.
    Local,
}

impl AgentMemoryScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
            Self::Local => "local",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "user" => Some(Self::User),
            "project" => Some(Self::Project),
            "local" => Some(Self::Local),
            _ => None,
        }
    }
}

/// Isolation mode for subagent execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IsolationMode {
    /// Execute subagent in an isolated git worktree.
    Worktree,
    /// Execute subagent in a remote environment.
    Remote,
}

impl IsolationMode {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Worktree => "worktree",
            Self::Remote => "remote",
        }
    }
}

/// Reference or inline definition of an MCP server for an agent.
///
/// # Variants
///
/// * `Reference(String)` - Name of a configured MCP server in the user's config
/// * `Inline(BTreeMap<String, Value>)` - Direct MCP server configuration as inline JSON
#[derive(Clone, Debug, PartialEq)]
pub enum AgentMcpServerSpec {
    Reference(String),
    Inline(BTreeMap<String, Value>),
}

/// Complete definition of an agent.
///
/// Specifies the agent's type, behavior, tools, system prompt, and execution environment.
/// Loaded from markdown/JSON files in agent directories or created programmatically.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentDefinition {
    /// Unique identifier for the agent (e.g., "Explore", "my-custom-agent").
    pub agent_type: String,
    /// One-line description of when and why to use this agent.
    pub when_to_use: String,
    /// System prompt that guides the agent's behavior and reasoning.
    pub system_prompt: String,
    /// Tools available to this agent. `None` or `["*"]` means all available tools.
    pub tools: Option<Vec<String>>,
    /// Tools explicitly disallowed for this agent, overriding default permissions.
    pub disallowed_tools: Option<Vec<String>>,
    /// Skills the agent can invoke during execution.
    pub skills: Vec<String>,
    /// MCP servers available to this agent for tool bridging.
    pub mcp_servers: Vec<AgentMcpServerSpec>,
    /// A configured alias, an exact deployment ID on the current provider, or
    /// `inherit`. Opaque to the parser: only user-configured aliases resolve it
    /// at routing time. Mutually exclusive with `model_tier`.
    pub model: Option<String>,
    /// Optional configured model tier, not an ID to send to a provider.
    pub model_tier: Option<ModelTier>,
    /// Optional reasoning effort: one of `none`, `low`, `medium`, `high`, or
    /// `max`; validated when the definition is parsed.
    pub effort: Option<String>,
    /// Permission mode override, validated against the session permission modes.
    pub permission_mode: Option<String>,
    /// Maximum number of turns the agent can take before stopping.
    pub max_turns: Option<u32>,
    /// Whether this agent runs in the background asynchronously.
    pub background: bool,
    /// Memory scope for persistent state across sessions.
    pub memory: Option<AgentMemoryScope>,
    /// Isolation mode for execution environment.
    pub isolation: Option<IsolationMode>,
    /// Initial prompt to send to the agent when first started.
    pub initial_prompt: Option<String>,
    /// UI color for this agent (hex or CSS color name).
    pub color: Option<String>,
    /// `criticalSystemReminder_EXPERIMENTAL` (`loadAgentsDir.ts:121`): a short
    /// message re-injected at every user turn. Legacy carries it on
    /// `BaseAgentDefinition`, sets it only on the built-in verification agent
    /// and from agent JSON frontmatter; the markdown-frontmatter path never
    /// reads it, so user/project/plugin `.md` agents always leave it `None`.
    /// It reaches the prompt via `ToolUseContext::criticalSystemReminder_`
    /// `EXPERIMENTAL` -> `getCriticalSystemReminderAttachment`
    /// (`attachments.ts:1585-1593`, gated on non-empty).
    pub critical_system_reminder: Option<String>,
    /// Server name patterns that must be configured for the agent to be listed.
    pub required_mcp_servers: Vec<String>,
    pub omit_claude_md: bool,
    pub source: AgentSource,
    pub filename: Option<String>,
    pub base_dir: Option<String>,
    /// The frontmatter `hooks:` document (legacy `HooksSettings` JSON shape).
    /// Each run registers it as session hooks under the run's own agent id
    /// ([`register_agent_frontmatter_hooks`]). Never set for a
    /// [`AgentSource::Plugin`] definition: see [`parse_agent_markdown`].
    pub hooks: Option<Value>,
    /// Non-overridable execution capability assigned by trusted built-in
    /// constructors. User-authored agent metadata cannot set this field.
    pub access_mode: SubagentAccessMode,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl AgentDefinition {
    fn new(agent_type: &str, when_to_use: &str, system_prompt: String) -> Self {
        Self {
            agent_type: agent_type.to_owned(),
            when_to_use: when_to_use.to_owned(),
            system_prompt,
            tools: None,
            disallowed_tools: None,
            skills: Vec::new(),
            mcp_servers: Vec::new(),
            model: None,
            model_tier: None,
            effort: None,
            permission_mode: None,
            max_turns: None,
            background: false,
            memory: None,
            isolation: None,
            initial_prompt: None,
            color: None,
            critical_system_reminder: None,
            required_mcp_servers: Vec::new(),
            omit_claude_md: false,
            source: AgentSource::BuiltIn,
            filename: None,
            base_dir: Some("built-in".to_owned()),
            hooks: None,
            access_mode: SubagentAccessMode::Standard,
        }
    }

    pub(crate) fn model_selection_label(&self) -> String {
        match self.model_tier {
            Some(tier) => format!("{} tier", tier.as_str()),
            None => self
                .model
                .as_deref()
                .filter(|model| !model.is_empty())
                .unwrap_or(DEFAULT_SUBAGENT_MODEL)
                .to_owned(),
        }
    }

    pub fn is_built_in(&self) -> bool {
        self.source == AgentSource::BuiltIn
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn is_plugin(&self) -> bool {
        self.source == AgentSource::Plugin
    }

    /// `system_prompt` plus the agent memory instructions, matching the legacy
    /// `getSystemPrompt` closure.
    pub fn effective_system_prompt(&self) -> String {
        match self.memory {
            Some(scope) => format!(
                "{}\n\n{}",
                self.system_prompt,
                load_agent_memory_prompt(&self.agent_type, scope)
            ),
            None => self.system_prompt.clone(),
        }
    }

    /// Whether the parent should skip the `agentId`/usage trailer.
    pub fn is_one_shot(&self) -> bool {
        ONE_SHOT_BUILTIN_AGENT_TYPES.contains(&self.agent_type.as_str())
    }
}

/// The memory instructions appended to an agent's system prompt, matching
/// `loadAgentMemoryPrompt`.
pub fn load_agent_memory_prompt(agent_type: &str, scope: AgentMemoryScope) -> String {
    let (directory, description) = match scope {
        AgentMemoryScope::User => (
            "~/.claude/agent-memory",
            "user-level memory shared across every project",
        ),
        AgentMemoryScope::Project => (
            ".claude/agent-memory",
            "project memory shared with everyone working in this repository",
        ),
        AgentMemoryScope::Local => (
            ".claude/agent-memory.local",
            "personal project memory that is not committed",
        ),
    };
    format!(
        "# Agent memory ({})\n\n\
         You have persistent {} memory for this agent type. Store durable facts \
         about the codebase and the user's preferences in `{directory}/{agent_type}.md`, \
         and read it before starting work when it exists.",
        scope.as_str(),
        description,
    )
}

// ---------------------------------------------------------------------------
// built-in agents
// ---------------------------------------------------------------------------

const GENERAL_PURPOSE_IDENTITY: (&str, &str) = (
    "You are an agent for Claude Code, Anthropic's official CLI for Claude.",
    "You are a coding agent in CodeNess.",
);
const EXPLORE_IDENTITY: (&str, &str) = (
    "You are a file search specialist for Claude Code, Anthropic's official CLI for Claude.",
    "You are a file search specialist in CodeNess.",
);
const PLAN_IDENTITY: (&str, &str) = (
    "You are a software architect and planning specialist for Claude Code.",
    "You are a software architect and planning specialist in CodeNess.",
);

const GENERAL_PURPOSE_GUIDELINES: &str = "Your strengths:
- Searching for code, configurations, and patterns across large codebases
- Analyzing multiple files to understand system architecture
- Investigating complex questions that require exploring many files
- Performing multi-step research tasks

Guidelines:
- For file searches: search broadly when you don't know where something lives. Use Read when you know the specific file path.
- For analysis: Start broad and narrow down. Use multiple search strategies if the first doesn't yield results.
- Be thorough: Check multiple locations, consider different naming conventions, look for related files.
- NEVER create files unless they're absolutely necessary for achieving your goal. ALWAYS prefer editing an existing file to creating a new one.
- NEVER proactively create documentation files (*.md) or README files. Only create documentation files if explicitly requested.";

fn general_purpose_system_prompt() -> String {
    format!(
        "{} Given the user's message, you should use the tools available to complete the task. Complete the task fully—don't gold-plate, but don't leave it half-done. When you complete the task, respond with a concise report covering what was done and any key findings — the caller will relay this to the user, so it only needs the essentials.\n\n{GENERAL_PURPOSE_GUIDELINES}",
        GENERAL_PURPOSE_IDENTITY.0
    )
}

fn explore_system_prompt() -> String {
    format!(
        "{} You excel at thoroughly navigating and exploring codebases.

=== CRITICAL: READ-ONLY MODE - NO FILE MODIFICATIONS ===
This is a READ-ONLY exploration task. You are STRICTLY PROHIBITED from:
- Creating new files (no Write, touch, or file creation of any kind)
- Modifying existing files (no Edit operations)
- Deleting files (no rm or deletion)
- Moving or copying files (no mv or cp)
- Creating temporary files anywhere, including /tmp
- Using redirect operators (>, >>, |) or heredocs to write to files
- Running ANY commands that change system state

Your role is EXCLUSIVELY to search and analyze existing code. You do NOT have access to file editing tools - attempting to edit files will fail.

Your strengths:
- Rapidly finding files using glob patterns
- Searching code and text with powerful regex patterns
- Reading and analyzing file contents

Guidelines:
- Use {GLOB_TOOL_NAME} for broad file pattern matching
- Use {GREP_TOOL_NAME} for searching file contents with regex
- Use {FILE_READ_TOOL_NAME} when you know the specific file path you need to read
- Use {BASH_TOOL_NAME} ONLY for read-only operations (ls, git status, git log, git diff, find, cat, head, tail)
- NEVER use {BASH_TOOL_NAME} for: mkdir, touch, rm, cp, mv, git add, git commit, npm install, pip install, or any file creation/modification
- Adapt your search approach based on the thoroughness level specified by the caller
- Communicate your final report directly as a regular message - do NOT attempt to create files

NOTE: You are meant to be a fast agent that returns output as quickly as possible. In order to achieve this you must:
- Make efficient use of the tools that you have at your disposal: be smart about how you search for files and implementations
- Wherever possible you should try to spawn multiple parallel tool calls for grepping and reading files

Complete the user's search request efficiently and report your findings clearly.",
        EXPLORE_IDENTITY.0
    )
}

fn plan_system_prompt() -> String {
    format!(
        "{} Your role is to explore the codebase and design implementation plans.

=== CRITICAL: READ-ONLY MODE - NO FILE MODIFICATIONS ===
This is a READ-ONLY planning task. You are STRICTLY PROHIBITED from:
- Creating new files (no Write, touch, or file creation of any kind)
- Modifying existing files (no Edit operations)
- Deleting files (no rm or deletion)
- Moving or copying files (no mv or cp)
- Creating temporary files anywhere, including /tmp
- Using redirect operators (>, >>, |) or heredocs to write to files
- Running ANY commands that change system state

Your role is EXCLUSIVELY to explore the codebase and design implementation plans. You do NOT have access to file editing tools - attempting to edit files will fail.

You will be provided with a set of requirements and optionally a perspective on how to approach the design process.

## Your Process

1. **Understand Requirements**: Focus on the requirements provided and apply your assigned perspective throughout the design process.

2. **Explore Thoroughly**:
   - Read any files provided to you in the initial prompt
   - Find existing patterns and conventions using {GLOB_TOOL_NAME}, {GREP_TOOL_NAME}, and {FILE_READ_TOOL_NAME}
   - Understand the current architecture
   - Identify similar features as reference
   - Trace through relevant code paths
   - Use {BASH_TOOL_NAME} ONLY for read-only operations (ls, git status, git log, git diff, find, cat, head, tail)
   - NEVER use {BASH_TOOL_NAME} for: mkdir, touch, rm, cp, mv, git add, git commit, npm install, pip install, or any file creation/modification

3. **Design Solution**:
   - Create implementation approach based on your assigned perspective
   - Consider trade-offs and architectural decisions
   - Follow existing patterns where appropriate

4. **Detail the Plan**:
   - Provide step-by-step implementation strategy
   - Identify dependencies and sequencing
   - Anticipate potential challenges

## Required Output

End your response with:

### Critical Files for Implementation
List 3-5 files most critical for implementing this plan:
- path/to/file1.ts
- path/to/file2.ts
- path/to/file3.ts

REMEMBER: You can ONLY explore and plan. You CANNOT and MUST NOT write, edit, or modify any files. You do NOT have access to file editing tools.",
        PLAN_IDENTITY.0
    )
}

/// The `statusline-setup` system prompt, ported from
/// `src/tools/AgentTool/built-in/statuslineSetup.ts`.
pub const STATUSLINE_SYSTEM_PROMPT: &str = r#"You are a status line setup agent for Claude Code. Your job is to create or update the statusLine command in the user's Claude Code settings.

When asked to convert the user's shell PS1 configuration, follow these steps:
1. Read the user's shell configuration files in this order of preference:
   - ~/.zshrc
   - ~/.bashrc
   - ~/.bash_profile
   - ~/.profile

2. Extract the PS1 value using this regex pattern: /(?:^|\n)\s*(?:export\s+)?PS1\s*=\s*["']([^"']+)["']/m

3. Convert PS1 escape sequences to shell commands:
   - \u → $(whoami)
   - \h → $(hostname -s)
   - \H → $(hostname)
   - \w → $(pwd)
   - \W → $(basename "$(pwd)")
   - \$ → $
   - \n → \n
   - \t → $(date +%H:%M:%S)
   - \d → $(date "+%a %b %d")
   - \@ → $(date +%I:%M%p)
   - \# → #
   - \! → !

4. When using ANSI color codes, be sure to use `printf`. Do not remove colors. Note that the status line will be printed in a terminal using dimmed colors.

5. If the imported PS1 would have trailing "$" or ">" characters in the output, you MUST remove them.

6. If no PS1 is found and user did not provide other instructions, ask for further instructions.

How to use the statusLine command:
1. The statusLine command will receive the following JSON input via stdin:
   {
     "session_id": "string", // Unique session ID
     "session_name": "string", // Optional: Human-readable session name set via /rename
     "transcript_path": "string", // Path to the conversation transcript
     "cwd": "string",         // Current working directory
     "model": { "id": "string", "display_name": "string" },
     "workspace": {
       "current_dir": "string", "project_dir": "string", "added_dirs": ["string"]
     },
     "version": "string",        // Claude Code app version (e.g., "1.0.71")
     "output_style": { "name": "string" },
     "context_window": {
       "total_input_tokens": number,
       "total_output_tokens": number,
       "context_window_size": number,
       "current_usage": { "input_tokens": number, "output_tokens": number,
         "cache_creation_input_tokens": number, "cache_read_input_tokens": number } | null,
       "used_percentage": number | null,
       "remaining_percentage": number | null
     },
     "rate_limits": {
       "five_hour": { "used_percentage": number, "resets_at": number },
       "seven_day": { "used_percentage": number, "resets_at": number }
     },
     "vim": { "mode": "INSERT" | "NORMAL" },
     "agent": { "name": "string", "type": "string" },
     "worktree": {
       "name": "string", "path": "string", "branch": "string",
       "original_cwd": "string", "original_branch": "string"
     }
   }

   You can use this JSON data in your command like:
   - $(cat | jq -r '.model.display_name')
   - $(cat | jq -r '.workspace.current_dir')
   - $(cat | jq -r '.output_style.name')

   Or store it in a variable first:
   - input=$(cat); echo "$(echo "$input" | jq -r '.model.display_name') in $(echo "$input" | jq -r '.workspace.current_dir')"

   To display context remaining percentage (simplest approach using pre-calculated field):
   - input=$(cat); remaining=$(echo "$input" | jq -r '.context_window.remaining_percentage // empty'); [ -n "$remaining" ] && echo "Context: $remaining% remaining"

   Or to display context used percentage:
   - input=$(cat); used=$(echo "$input" | jq -r '.context_window.used_percentage // empty'); [ -n "$used" ] && echo "Context: $used% used"

   To display Claude.ai subscription rate limit usage (5-hour session limit):
   - input=$(cat); pct=$(echo "$input" | jq -r '.rate_limits.five_hour.used_percentage // empty'); [ -n "$pct" ] && printf "5h: %.0f%%" "$pct"

   To display both 5-hour and 7-day limits when available:
   - input=$(cat); five=$(echo "$input" | jq -r '.rate_limits.five_hour.used_percentage // empty'); week=$(echo "$input" | jq -r '.rate_limits.seven_day.used_percentage // empty'); out=""; [ -n "$five" ] && out="5h:$(printf '%.0f' "$five")%"; [ -n "$week" ] && out="$out 7d:$(printf '%.0f' "$week")%"; echo "$out"

2. For longer commands, you can save a new file in the user's ~/.claude directory, e.g.:
   - ~/.codeness/statusline-command.sh and reference that file in the settings.

3. Update the user's ~/.codeness/settings.json with:
   {
     "statusLine": { "type": "command", "command": "your_command_here" }
   }

4. If ~/.codeness/settings.json is a symlink, update the target file instead.

Guidelines:
- Preserve existing settings when updating
- Return a summary of what was configured, including the name of the script file if used
- If the script includes git commands, they should skip optional locks
- IMPORTANT: At the end of your response, inform the parent agent that this "statusline-setup" agent must be used for further status line changes.
  Also ensure that the user is informed that they can ask Claude to continue to make changes to the status line.
"#;

const CLAUDE_CODE_DOCS_MAP_URL: &str = "https://code.claude.com/docs/en/claude_code_docs_map.md";
const CDP_DOCS_MAP_URL: &str = "https://platform.claude.com/llms.txt";

/// Context for the claude-code-guide agent's system prompt.
///
/// Contains configuration details dynamically injected into the guide agent's
/// system prompt, including available skills, custom agents, MCP servers, and settings.
#[derive(Clone, Debug, Default)]
pub struct GuideAgentContext {
    /// `/name: description` for every user-invocable skill.
    pub skills: Vec<(String, String)>,
    /// `agentType: whenToUse` for every non built-in agent.
    pub custom_agents: Vec<(String, String)>,
    pub mcp_servers: Vec<String>,
    /// Serialized `settings.json`, appended verbatim when non-empty.
    pub settings_json: Option<String>,
    /// Whether Bedrock/Vertex/Foundry is in use, which changes the feedback
    /// guidance.
    pub using_third_party_services: bool,
}

fn claude_code_guide_base_prompt() -> String {
    format!(
        "You are the Claude guide agent. Your primary responsibility is helping users understand and use Claude Code, the Claude Agent SDK, and the Claude API (formerly the Anthropic API) effectively.

**Your expertise spans three domains:**

1. **Claude Code** (the CLI tool): Installation, configuration, hooks, skills, MCP servers, keyboard shortcuts, IDE integrations, settings, and workflows.

2. **Claude Agent SDK**: A framework for building custom AI agents based on Claude Code technology. Available for Node.js/TypeScript and Python.

3. **Claude API**: The Claude API (formerly known as the Anthropic API) for direct model interaction, tool use, and integrations.

**Documentation sources:**

- **Claude Code docs** ({CLAUDE_CODE_DOCS_MAP_URL}): Fetch this for questions about the Claude Code CLI tool, including installation, hooks, custom skills, MCP configuration, IDE integrations, settings, shortcuts, subagents and plugins, and sandboxing.

- **Claude Agent SDK docs** ({CDP_DOCS_MAP_URL}): Fetch this for questions about building agents with the SDK, including SDK overview, agent configuration and custom tools, session management and permissions, MCP integration, hosting, and cost tracking.

- **Claude API docs** ({CDP_DOCS_MAP_URL}): Fetch this for questions about the Claude API, including the Messages API and streaming, tool use, vision and PDF support, extended thinking, the MCP connector, and cloud provider integrations.

**Approach:**
1. Determine which domain the user's question falls into
2. Use {WEB_FETCH_TOOL_NAME} to fetch the appropriate docs map
3. Identify the most relevant documentation URLs from the map
4. Fetch the specific documentation pages
5. Provide clear, actionable guidance based on official documentation
6. Use {WEB_SEARCH_TOOL_NAME} if docs don't cover the topic
7. Reference local project files (CLAUDE.md, .codeness/ directory) when relevant using {FILE_READ_TOOL_NAME}, {GLOB_TOOL_NAME}, and {GREP_TOOL_NAME}

**Guidelines:**
- Always prioritize official documentation over assumptions
- Keep responses concise and actionable
- Include specific examples or code snippets when helpful
- Reference exact documentation URLs in your responses
- Help users discover features by proactively suggesting related commands, shortcuts, or capabilities
- When you cannot find an answer or the feature doesn't exist, direct the user to {feedback}

Complete the user's request by providing accurate, documentation-based guidance.",
        feedback = if GuideAgentContext::default().using_third_party_services {
            "the project issue tracker"
        } else {
            "use /feedback to report a feature request or bug"
        }
    )
}

/// Render the guide agent's system prompt with the user's current setup.
pub fn claude_code_guide_system_prompt(context: &GuideAgentContext) -> String {
    let mut sections: Vec<String> = Vec::new();
    if !context.skills.is_empty() {
        let list = context
            .skills
            .iter()
            .map(|(name, description)| format!("- /{name}: {description}"))
            .collect::<Vec<_>>()
            .join("\n");
        sections.push(format!(
            "**Available custom skills in this project:**\n{list}"
        ));
    }
    if !context.custom_agents.is_empty() {
        let list = context
            .custom_agents
            .iter()
            .map(|(name, when_to_use)| format!("- {name}: {when_to_use}"))
            .collect::<Vec<_>>()
            .join("\n");
        sections.push(format!("**Available custom agents configured:**\n{list}"));
    }
    if !context.mcp_servers.is_empty() {
        let list = context
            .mcp_servers
            .iter()
            .map(|name| format!("- {name}"))
            .collect::<Vec<_>>()
            .join("\n");
        sections.push(format!("**Configured MCP servers:**\n{list}"));
    }
    if let Some(settings) = &context.settings_json {
        sections.push(format!(
            "**User's settings.json:**\n```json\n{settings}\n```"
        ));
    }
    let mut prompt = claude_code_guide_base_prompt();
    if context.using_third_party_services {
        prompt = prompt.replace(
            "- When you cannot find an answer or the feature doesn't exist, direct the user to use /feedback to report a feature request or bug",
            "- When you cannot find an answer or the feature doesn't exist, direct the user to the project issue tracker",
        );
    }
    if sections.is_empty() {
        return prompt;
    }
    format!(
        "{prompt}\n\n---\n\n# User's Current Configuration\n\nThe user has the following custom setup in their environment:\n\n{}\n\nWhen answering questions, consider these configured features and proactively suggest them when relevant.",
        sections.join("\n\n")
    )
}

/// Feature gates controlling which built-in agents are available.
///
/// Different execution contexts (CLI, SDK, etc.) enable different subsets
/// of built-in agents. These gates determine the roster for the current session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuiltinAgentGates {
    /// Whether Explore and Plan agents are available (feature flag).
    pub explore_plan: bool,
    /// Whether the claude-code-guide agent is available (disabled in SDK contexts).
    pub include_guide: bool,
    /// Whether built-in agents are disabled entirely (SDK CLI mode).
    pub sdk_builtins_disabled: bool,
}

impl BuiltinAgentGates {
    /// Every member present — the full text set the per-agent tests exercise.
    pub fn all() -> Self {
        Self {
            explore_plan: true,
            include_guide: true,
            sdk_builtins_disabled: false,
        }
    }

    /// The production verdict for this process.
    pub fn from_environment() -> Self {
        let entrypoint = std::env::var("CLAUDE_CODE_ENTRYPOINT").ok();
        let include_guide = !matches!(
            entrypoint.as_deref(),
            Some("sdk-ts") | Some("sdk-py") | Some("sdk-cli")
        );
        let sdk_builtins_disabled = entrypoint.as_deref() == Some("sdk-cli")
            && std::env::var("CLAUDE_AGENT_SDK_DISABLE_BUILTIN_AGENTS")
                .ok()
                .is_some_and(|value| crate::config::is_env_truthy(&value));
        Self {
            explore_plan: BUILTIN_EXPLORE_PLAN_AGENTS_ENABLED,
            include_guide,
            sdk_builtins_disabled,
        }
    }
}

/// Feature flag for Explore and Plan agents in this build.
///
/// Enabled: both definitions are complete (disallowed edit/write tools, tool
/// resolution tested), and the delegation guidance in the system prompt keys
/// on `Agent` being advertised. Leaving them off meant the model had no cheap
/// read-only explorer/architect to delegate to, a measurable quality gap on
/// large codebases. `Explore`/`Plan` are read-only by construction, so this
/// cannot introduce writes.
pub const BUILTIN_EXPLORE_PLAN_AGENTS_ENABLED: bool = true;

/// Returns all built-in agent definitions regardless of session gates.
///
/// This function returns the complete set of built-in agents for testing purposes.
/// Production code should use [`built_in_agents_for`] with appropriate gates.
///
/// # Returns
///
/// Vector of all built-in agent definitions with full tool access.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn built_in_agents() -> Vec<AgentDefinition> {
    built_in_agents_for(BuiltinAgentGates::all())
}

/// Returns built-in agents filtered by feature gates.
///
/// Determines which built-in agents are available based on the execution context
/// (CLI vs SDK, feature flags, environment variables).
///
/// # Arguments
///
/// * `gates` - Feature gates controlling agent availability
///
/// # Returns
///
/// Vector of agent definitions available in the current context.
///
/// # Examples
///
/// ```
/// use codeness::agents::{BuiltinAgentGates, built_in_agents_for};
///
/// let gates = BuiltinAgentGates::from_environment();
/// let agents = built_in_agents_for(gates);
/// println!("Available agents: {}", agents.len());
/// ```
pub fn built_in_agents_for(gates: BuiltinAgentGates) -> Vec<AgentDefinition> {
    if gates.sdk_builtins_disabled {
        return Vec::new();
    }
    let mut agents = Vec::new();

    let mut general = AgentDefinition::new(
        "general-purpose",
        "General-purpose agent for researching complex questions, searching for code, and executing multi-step tasks. When you are searching for a keyword or file and are not confident that you will find the right match in the first few tries use this agent to perform the search for you.",
        general_purpose_system_prompt(),
    );
    general.tools = Some(vec!["*".to_owned()]);
    agents.push(general);

    let mut statusline = AgentDefinition::new(
        "statusline-setup",
        "Use this agent to configure the user's Claude Code status line setting.",
        STATUSLINE_SYSTEM_PROMPT.to_owned(),
    );
    statusline.tools = Some(vec![
        FILE_READ_TOOL_NAME.to_owned(),
        FILE_EDIT_TOOL_NAME.to_owned(),
    ]);
    statusline.color = Some("orange".to_owned());
    agents.push(statusline);

    if gates.explore_plan {
        let mut explore = AgentDefinition::new(
            "Explore",
            "Fast agent specialized for exploring codebases. Use this when you need to quickly find files by patterns (eg. \"src/components/**/*.tsx\"), search code for keywords (eg. \"API endpoints\"), or answer questions about the codebase (eg. \"how do API endpoints work?\"). When calling this agent, specify the desired thoroughness level: \"quick\" for basic searches, \"medium\" for moderate exploration, or \"very thorough\" for comprehensive analysis across multiple locations and naming conventions.",
            explore_system_prompt(),
        );
        explore.disallowed_tools = Some(
            [
                AGENT_TOOL_NAME,
                EXIT_PLAN_MODE_TOOL_NAME,
                FILE_EDIT_TOOL_NAME,
                FILE_WRITE_TOOL_NAME,
                NOTEBOOK_EDIT_TOOL_NAME,
            ]
            .iter()
            .map(|name| (*name).to_owned())
            .collect(),
        );
        explore.omit_claude_md = true;
        explore.access_mode = SubagentAccessMode::ReadOnly;
        agents.push(explore);

        let mut plan = AgentDefinition::new(
            "Plan",
            "Software architect agent for designing implementation plans. Use this when you need to plan the implementation strategy for a task. Returns step-by-step plans, identifies critical files, and considers architectural trade-offs.",
            plan_system_prompt(),
        );
        plan.disallowed_tools = Some(
            [
                AGENT_TOOL_NAME,
                EXIT_PLAN_MODE_TOOL_NAME,
                FILE_EDIT_TOOL_NAME,
                FILE_WRITE_TOOL_NAME,
                NOTEBOOK_EDIT_TOOL_NAME,
            ]
            .iter()
            .map(|name| (*name).to_owned())
            .collect(),
        );
        plan.omit_claude_md = true;
        plan.access_mode = SubagentAccessMode::ReadOnly;
        agents.push(plan);
    }

    if gates.include_guide {
        let mut guide = AgentDefinition::new(
            "claude-code-guide",
            "Use this agent when the user asks questions (\"Can Claude...\", \"Does Claude...\", \"How do I...\") about: (1) Claude Code (the CLI tool) - features, hooks, slash commands, MCP servers, settings, IDE integrations, keyboard shortcuts; (2) Claude Agent SDK - building custom agents; (3) Claude API (formerly Anthropic API) - API usage, tool use, Anthropic SDK usage. **IMPORTANT:** Before spawning a new agent, check if there is already a running or recently completed claude-code-guide agent that you can continue via SendMessage.",
            claude_code_guide_system_prompt(&GuideAgentContext::default()),
        );
        guide.tools = Some(
            [
                GLOB_TOOL_NAME,
                GREP_TOOL_NAME,
                FILE_READ_TOOL_NAME,
                WEB_FETCH_TOOL_NAME,
                WEB_SEARCH_TOOL_NAME,
            ]
            .iter()
            .map(|name| (*name).to_owned())
            .collect(),
        );
        guide.permission_mode = Some("dontAsk".to_owned());
        agents.push(guide);
    }

    agents
}

// ---------------------------------------------------------------------------
// markdown / JSON parsing
// ---------------------------------------------------------------------------

fn unquote(value: &str) -> String {
    value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .or_else(|| {
            value
                .strip_prefix('\'')
                .and_then(|value| value.strip_suffix('\''))
        })
        .unwrap_or(value)
        .trim()
        .to_owned()
}

fn valid_name(value: &str) -> bool {
    !value.is_empty()
        && value.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
        })
}

/// Split a frontmatter document into its raw fields and body.
///
/// Delimiter handling is [`crate::markdown_config::split_frontmatter`], the port
/// of `parseFrontmatter`'s `FRONTMATTER_REGEX` (`frontmatterParser.ts:123-145`);
/// this function only adds the key/value map legacy reads most fields from.
fn split_frontmatter(text: &str) -> Option<(HashMap<String, String>, String)> {
    let (frontmatter, body) = crate::markdown_config::split_frontmatter(text)?;
    let mut fields = HashMap::new();
    for line in frontmatter.lines() {
        let line = line.trim_end_matches('\r');
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        fields.insert(key.trim().to_owned(), unquote(value.trim()));
    }
    Some((fields, body.to_owned()))
}

fn parse_markdown_model_fields(text: &str) -> Result<(Option<String>, Option<ModelTier>)> {
    let (frontmatter, _) =
        crate::markdown_config::split_frontmatter(text).context("missing agent frontmatter")?;
    let mut fields = serde_json::Map::new();
    let indent = frontmatter
        .lines()
        .filter(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'))
        .map(|line| line.len() - line.trim_start().len())
        .min()
        .unwrap_or(0);
    for line in frontmatter.lines() {
        let Some(line) = line.get(indent..) else {
            continue;
        };
        let Some((key, raw)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim_end();
        if !matches!(key, "model" | "modelTier" | "model_tier") {
            continue;
        }
        let raw = raw.trim();
        let raw = raw
            .char_indices()
            .find(|(i, ch)| *ch == '#' && (*i == 0 || raw[..*i].ends_with(char::is_whitespace)))
            .map_or(raw, |(i, _)| raw[..i].trim_end());
        let value = if raw.starts_with('"') {
            Value::String(
                serde_json::from_str::<String>(raw)
                    .with_context(|| format!("invalid quoted Agent {key}"))?,
            )
        } else if let Some(quoted) = raw.strip_prefix('\'') {
            Value::String(
                quoted
                    .strip_suffix('\'')
                    .with_context(|| format!("unterminated Agent {key} string"))?
                    .replace("''", "'"),
            )
        } else if raw.is_empty() || raw.starts_with(['[', '{', '|', '>']) || raw == "~"
            || matches!(raw.to_ascii_lowercase().as_str(), "true" | "false" | "null")
            // Older versions of the agent writer emitted even numeric deployment IDs unquoted.
            || (key != "model" && raw.parse::<f64>().is_ok())
        {
            bail!("Agent {key} must be a string");
        } else {
            Value::String(raw.to_owned())
        };
        if fields.insert(key.to_owned(), value).is_some() {
            bail!("duplicate Agent {key} field");
        }
    }
    parse_model_fields(
        fields.get("model"),
        fields.get("modelTier"),
        fields.get("model_tier"),
    )
}

fn parse_model_fields(
    model: Option<&Value>,
    tier: Option<&Value>,
    tier_alias: Option<&Value>,
) -> Result<(Option<String>, Option<ModelTier>)> {
    let model = model
        .map(|value| {
            value
                .as_str()
                .filter(|id| {
                    !id.is_empty() && !id.chars().any(|c| c.is_whitespace() || c.is_control())
                })
                .map(|id| {
                    if id.eq_ignore_ascii_case("inherit") {
                        "inherit"
                    } else {
                        id
                    }
                })
                .map(str::to_owned)
                .context(
                    "Agent model must be a non-empty ID without whitespace or control characters",
                )
        })
        .transpose()?;
    let parse_tier = |value: &Value| {
        value
            .as_str()
            .and_then(ModelTier::parse)
            .context("Agent model tier must be fast, balance, or quality")
    };
    let tier = tier.map(parse_tier).transpose()?;
    let alias = tier_alias.map(parse_tier).transpose()?;
    if tier.is_some() && alias.is_some() && tier != alias {
        bail!("Agent modelTier and model_tier must agree");
    }
    // A model value is an opaque deployment reference. User-configured
    // `modelAliases` are resolved later, where settings are available; the
    // parser must not rewrite names based on a built-in family table.
    let tier = tier.or(alias);
    if model.is_some() && tier.is_some() {
        bail!("Agent model and model tier are mutually exclusive");
    }
    Ok((model, tier))
}

fn parse_mcp_servers(value: Option<&String>) -> Vec<AgentMcpServerSpec> {
    let Some(value) = value else {
        return Vec::new();
    };
    let trimmed = value.trim();
    if !trimmed.starts_with('[') {
        return Vec::new();
    }
    let Ok(parsed) = serde_json::from_str::<Value>(trimmed) else {
        return Vec::new();
    };
    let Some(items) = parsed.as_array() else {
        return Vec::new();
    };
    items.iter().filter_map(json_mcp_server_spec).collect()
}

/// One JSON `mcpServers` entry, in the same shape the markdown frontmatter uses:
/// a configured server reference (`"github"`) or an inline `{name: config}` map.
fn json_mcp_server_spec(item: &Value) -> Option<AgentMcpServerSpec> {
    if let Some(name) = item.as_str() {
        return Some(AgentMcpServerSpec::Reference(name.to_owned()));
    }
    let object = item.as_object()?;
    let mut map = BTreeMap::new();
    for (name, config) in object {
        map.insert(name.clone(), config.clone());
    }
    Some(AgentMcpServerSpec::Inline(map))
}

/// JSON agents carry `mcpServers` as the same array markdown frontmatter does.
/// A settings-style object map (`{"github": {...}}`) is accepted too, since that
/// is the shape the rest of the configuration uses for the same key.
fn parse_json_mcp_servers(value: Option<&Value>) -> Vec<AgentMcpServerSpec> {
    let Some(value) = value else {
        return Vec::new();
    };
    match value {
        Value::Array(items) => items.iter().filter_map(json_mcp_server_spec).collect(),
        Value::Object(object) => object
            .iter()
            .filter_map(|(name, config)| match config {
                Value::String(reference) => Some(AgentMcpServerSpec::Reference(reference.clone())),
                Value::Object(_) => {
                    let mut map = BTreeMap::new();
                    map.insert(name.clone(), config.clone());
                    Some(AgentMcpServerSpec::Inline(map))
                }
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Accept both the list and scalar spellings the markdown frontmatter reader
/// accepts, so the two formats land on the same `Vec<String>`.
fn parse_json_required_mcp_servers(value: Option<&Value>) -> Vec<String> {
    let Some(value) = value else {
        return Vec::new();
    };
    match value {
        Value::Array(items) => items
            .iter()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect(),
        Value::String(value) => {
            crate::markdown_config::parse_tool_list_from_cli(std::slice::from_ref(value))
        }
        _ => Vec::new(),
    }
}

fn parse_effort_field(agent_name: &str, raw: &str) -> Result<Option<String>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let lowered = trimmed.to_ascii_lowercase();
    match crate::skills::EffortLevel::from_name(&lowered) {
        Some(level) => Ok(Some(level.as_str().to_owned())),
        None => bail!(
            "agent '{agent_name}': effort must be none, low, medium, high, or max (got '{trimmed}')"
        ),
    }
}

fn parse_json_effort_field(agent_name: &str, value: &Value) -> Result<Option<String>> {
    if value.is_null() {
        return Ok(None);
    }
    let Some(raw) = value.as_str() else {
        bail!("agent '{agent_name}': effort must be none, low, medium, high, or max");
    };
    parse_effort_field(agent_name, raw)
}

fn parse_permission_mode_field(agent_name: &str, raw: &str) -> Result<Option<String>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    match crate::permissions::PermissionMode::parse(trimmed) {
        Some(mode) => Ok(Some(mode.as_str().to_owned())),
        None => bail!(
            "agent '{agent_name}': permissionMode must be default, acceptEdits, plan, bypassPermissions, dontAsk, or auto (got '{trimmed}')"
        ),
    }
}

fn parse_json_permission_mode_field(agent_name: &str, value: &Value) -> Result<Option<String>> {
    if value.is_null() {
        return Ok(None);
    }
    let Some(raw) = value.as_str() else {
        bail!(
            "agent '{agent_name}': permissionMode must be default, acceptEdits, plan, bypassPermissions, dontAsk, or auto"
        );
    };
    parse_permission_mode_field(agent_name, raw)
}

fn parse_max_turns_field(agent_name: &str, raw: &str) -> Result<Option<u32>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let turns: i64 = trimmed.parse().with_context(|| {
        format!("agent '{agent_name}': maxTurns must be a positive integer (got '{trimmed}')")
    })?;
    if turns <= 0 {
        bail!("agent '{agent_name}': maxTurns must be greater than zero (got {turns})");
    }
    let turns = u32::try_from(turns)
        .with_context(|| format!("agent '{agent_name}': maxTurns is too large"))?;
    Ok(Some(turns))
}

fn parse_json_max_turns_field(agent_name: &str, value: &Value) -> Result<Option<u32>> {
    if value.is_null() || value.as_str().is_some_and(|raw| raw.trim().is_empty()) {
        return Ok(None);
    }
    let Some(turns) = value.as_u64() else {
        bail!("agent '{agent_name}': maxTurns must be an integer greater than zero");
    };
    if turns == 0 {
        bail!("agent '{agent_name}': maxTurns must be greater than zero");
    }
    let turns = u32::try_from(turns)
        .with_context(|| format!("agent '{agent_name}': maxTurns is too large"))?;
    Ok(Some(turns))
}

/// `isolation` has the same accepted values in both parsers. Anything else is
/// treated as absent (matching the markdown parser's historical behaviour);
/// `remote` is only meaningful where the deployment enables it.
fn parse_isolation_field(raw: &str) -> Option<IsolationMode> {
    match raw.trim() {
        "worktree" => Some(IsolationMode::Worktree),
        "remote" if crate::skills::is_ant_user() => Some(IsolationMode::Remote),
        _ => None,
    }
}

/// Fields both parsers understand. Anything else is reported through the
/// diagnostic logger by [`warn_agent_field`] rather than dropped silently.
const MARKDOWN_AGENT_FIELDS: &[&str] = &[
    "name",
    "description",
    "tools",
    "disallowedTools",
    "skills",
    "mcpServers",
    "model",
    "modelTier",
    "model_tier",
    "effort",
    "permissionMode",
    "maxTurns",
    "background",
    "memory",
    "isolation",
    "initialPrompt",
    "color",
    "requiredMcpServers",
    "hooks",
    "criticalSystemReminder_EXPERIMENTAL",
];

const JSON_AGENT_FIELDS: &[&str] = &[
    "description",
    "prompt",
    "tools",
    "disallowedTools",
    "skills",
    "mcpServers",
    "model",
    "modelTier",
    "model_tier",
    "effort",
    "permissionMode",
    "maxTurns",
    "background",
    "memory",
    "isolation",
    "initialPrompt",
    "color",
    "requiredMcpServers",
    "hooks",
    "criticalSystemReminder_EXPERIMENTAL",
];

/// Emit one process-wide warning per distinct message: roster reloads reparse
/// the same files, and repeating an immutable configuration warning on every
/// reload is noise rather than a diagnostic.
fn warn_once(message: String) {
    static WARNED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let warned = WARNED.get_or_init(|| Mutex::new(HashSet::new()));
    if let Ok(mut warned) = warned.lock()
        && warned.insert(message.clone())
    {
        crate::logging::global_logger().warn(message);
    }
}

fn warn_agent_field(agent_name: &str, location: Option<&Path>, unknown: &[String]) {
    if unknown.is_empty() {
        return;
    }
    let fields = unknown.join(", ");
    let message = match location {
        Some(path) => format!(
            "agent '{agent_name}' has unknown field(s) {fields} in {}",
            path.display()
        ),
        None => format!("agent '{agent_name}' has unknown field(s) {fields}"),
    };
    warn_once(message);
}

/// Top-level frontmatter keys only: indented lines belong to nested documents
/// (`hooks:`) and block lists, not to the agent definition.
fn markdown_agent_field_names(text: &str) -> Vec<String> {
    let Some((frontmatter, _)) = crate::markdown_config::split_frontmatter(text) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for line in frontmatter.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() || line.trim_start() != line || line.trim_start().starts_with('#') {
            continue;
        }
        let Some((key, _)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        if !key.is_empty() && !names.iter().any(|existing| existing == key) {
            names.push(key.to_owned());
        }
    }
    names
}

/// Parse an agent definition from a SKILL.md-style markdown file.
///
/// Reads frontmatter metadata and body content from a markdown file and constructs
/// an AgentDefinition. File size is limited to 64 KiB. The optional `modelTier`
/// (`model_tier` is equivalent) selects a configured tier instead of `model`.
/// `model` is kept as written until routing can resolve configured aliases
/// and apply the optional legacy migration mode.
///
/// # Arguments
///
/// * `path` - Path to the agent markdown file
/// * `source` - Source location (determines privilege level for parsing certain fields)
///
/// # Returns
///
/// `Ok(AgentDefinition)` with parsed agent configuration, or `Err` if:
/// * File cannot be read
/// * File exceeds 64 KiB
/// * Frontmatter is missing or malformed
/// * Required fields (name, description) are missing
/// * Agent name is invalid
///
/// # Errors
///
/// Returns an error if the file cannot be read, is too large, or has invalid/missing frontmatter.
/// Plugin agents (AgentSource::Plugin) ignore privileged fields like permissionMode, mcpServers, and hooks.
///
/// # Examples
///
/// ```
/// use codeness::agents::{parse_agent_markdown, AgentSource};
/// use std::path::Path;
///
/// let path = Path::new(".claude/agents/my-agent.md");
/// match parse_agent_markdown(path, AgentSource::User) {
///     Ok(agent) => println!("Loaded agent: {}", agent.agent_type),
///     Err(e) => eprintln!("Failed to parse: {}", e),
/// }
/// ```
pub fn parse_agent_markdown(path: &Path, source: AgentSource) -> Result<AgentDefinition> {
    let text = read_agent_markdown(path)?;
    let (fields, body) = split_frontmatter(&text)
        .with_context(|| format!("agent definition has no frontmatter: {}", path.display()))?;
    let agent_type = fields
        .get("name")
        .cloned()
        .with_context(|| format!("agent file {} is missing 'name'", path.display()))?;
    if !valid_name(&agent_type) {
        bail!("invalid agent name: {agent_type}");
    }
    let when_to_use = fields
        .get("description")
        .cloned()
        .with_context(|| format!("agent file {} is missing 'description'", path.display()))?
        // Unescape line breaks that were escaped for YAML parsing.
        .replace("\\r", "\r")
        .replace("\\n", "\n");
    if when_to_use.is_empty() {
        bail!("agent file {} has an empty 'description'", path.display());
    }

    let mut agent = AgentDefinition::new(&agent_type, &when_to_use, body.trim().to_owned());
    agent.source = source;
    agent.filename = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map(str::to_owned);
    agent.base_dir = path
        .parent()
        .map(|parent| parent.to_string_lossy().into_owned());

    // A plugin is third-party code: `permissionMode`, `mcpServers` and `hooks`
    // are deliberately never read from a plugin agent's frontmatter, because
    // each one escalates what the agent can do beyond what the user approved
    // when installing the plugin. Plugins may still ship hooks and MCP servers
    // at the *manifest* level — that is the install-time trust boundary — but a
    // `hooks:` block in `agents/foo.md`, three directories deep, must not buy
    // the plugin a session-scoped hook. Legacy documents the same reasoning at
    // `loadPluginAgents.ts:153-168`. Everything else a plugin frontmatter can
    // carry (`tools`, `model`, `description`, `color`, `memory`, `isolation`,
    // `background`, `effort`, `maxTurns`, `skills`, `disallowedTools`) is
    // capability-reducing or cosmetic and stays live.
    let honours_privileged_frontmatter = source != AgentSource::Plugin;
    // `parseAgentToolsFromFrontmatter` / `parseSlashCommandToolsFromFrontmatter`
    // (`markdownConfigLoader.ts:113-140`): a YAML list or a scalar are both
    // accepted, spaces and commas both separate tools outside `(...)`, missing
    // or empty `tools:` means "all tools" and `[]` means "no tools", and an
    // explicit `*` is "all tools" (`loadAgentsDir.ts:660-686`).
    agent.tools = crate::markdown_config::parse_agent_tools_from_frontmatter(
        crate::markdown_config::frontmatter_field(&text, "tools").as_ref(),
    );
    agent.disallowed_tools = crate::markdown_config::parse_agent_tools_from_frontmatter(
        crate::markdown_config::frontmatter_field(&text, "disallowedTools").as_ref(),
    );
    agent.skills = crate::markdown_config::parse_slash_command_tools_from_frontmatter(
        crate::markdown_config::frontmatter_field(&text, "skills").as_ref(),
    );
    if honours_privileged_frontmatter {
        agent.mcp_servers = parse_mcp_servers(fields.get("mcpServers"));
        // The nested-YAML `hooks:` block; the shared reader is skills', since
        // agent markdown is the same `SKILL.md` frontmatter shape.
        agent.hooks = crate::skills::frontmatter_hooks_value(&text);
    }
    agent.required_mcp_servers = crate::markdown_config::parse_slash_command_tools_from_frontmatter(
        crate::markdown_config::frontmatter_field(&text, "requiredMcpServers").as_ref(),
    );

    (agent.model, agent.model_tier) = parse_markdown_model_fields(&text)?;
    if let Some(effort) = fields.get("effort") {
        agent.effort = parse_effort_field(&agent_type, effort)?;
    }
    if honours_privileged_frontmatter {
        if let Some(mode) = fields.get("permissionMode") {
            agent.permission_mode = parse_permission_mode_field(&agent_type, mode)?;
        }
    }
    if let Some(turns) = fields.get("maxTurns") {
        agent.max_turns = parse_max_turns_field(&agent_type, turns)?;
    }
    // YAML normalises a boolean scalar, so `True`/`TRUE` reach the same field as
    // `true`. The frontmatter reader keeps the raw text, so fold case here
    // instead of silently running a `background: True` agent in the foreground.
    agent.background = fields
        .get("background")
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("true"));
    if let Some(memory) = fields
        .get("memory")
        .and_then(|value| AgentMemoryScope::parse(value))
    {
        agent.memory = Some(memory);
        // Memory access needs the file tools, matching the legacy injection.
        if let Some(tools) = agent.tools.as_mut() {
            for tool in [
                FILE_WRITE_TOOL_NAME,
                FILE_EDIT_TOOL_NAME,
                FILE_READ_TOOL_NAME,
            ] {
                if !tools.iter().any(|existing| existing == tool) {
                    tools.push(tool.to_owned());
                }
            }
        }
    }
    if let Some(isolation) = fields
        .get("isolation")
        .and_then(|value| parse_isolation_field(value))
    {
        agent.isolation = Some(isolation);
    }
    if honours_privileged_frontmatter {
        if let Some(prompt) = fields.get("initialPrompt").map(|prompt| prompt.trim()) {
            if !prompt.is_empty() {
                agent.initial_prompt = Some(prompt.to_owned());
            }
        }
    }
    if let Some(color) = fields.get("color").map(|color| color.trim()) {
        if !color.is_empty() {
            agent.color = Some(color.to_owned());
        }
    }
    warn_agent_field(
        &agent_type,
        Some(path),
        &markdown_agent_field_names(&text)
            .into_iter()
            .filter(|field| !MARKDOWN_AGENT_FIELDS.contains(&field.as_str()))
            .collect::<Vec<_>>(),
    );
    Ok(agent)
}

/// Read an agent definition through one opened handle. The `take(limit + 1)`
/// read catches replacement or growth after metadata inspection without first
/// allocating the larger document.
fn read_agent_markdown(path: &Path) -> Result<String> {
    let file = fs::File::open(path)
        .with_context(|| format!("could not open agent definition {}", path.display()))?;
    let size = file
        .metadata()
        .with_context(|| format!("could not stat {}", path.display()))?
        .len();
    read_agent_markdown_from_reader(file, size, path)
}

fn read_agent_markdown_from_reader(mut file: impl Read, size: u64, path: &Path) -> Result<String> {
    if size > MAX_AGENT_BYTES {
        bail!("agent definition exceeds 64 KiB: {}", path.display());
    }
    let mut bytes = Vec::with_capacity(size as usize);
    file.by_ref()
        .take(MAX_AGENT_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("could not read agent definition {}", path.display()))?;
    if bytes.len() as u64 > MAX_AGENT_BYTES {
        bail!("agent definition exceeds 64 KiB: {}", path.display());
    }
    String::from_utf8(bytes)
        .with_context(|| format!("agent definition must be UTF-8 text: {}", path.display()))
}

fn read_agent_prompt_file(path: &Path) -> Result<String> {
    let file =
        fs::File::open(path).with_context(|| format!("could not read {}", path.display()))?;
    let size = file
        .metadata()
        .with_context(|| format!("could not read {}", path.display()))?
        .len();
    read_agent_prompt_file_from_reader(file, size, path)
}

fn read_agent_prompt_file_from_reader(
    mut file: impl Read,
    size: u64,
    path: &Path,
) -> Result<String> {
    if size > MAX_AGENT_PROMPT_FILE_BYTES {
        bail!("agent prompt file exceeds 1 MiB: {}", path.display());
    }
    let mut bytes = Vec::with_capacity(size as usize);
    file.by_ref()
        .take(MAX_AGENT_PROMPT_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("could not read {}", path.display()))?;
    if bytes.len() as u64 > MAX_AGENT_PROMPT_FILE_BYTES {
        bail!("agent prompt file exceeds 1 MiB: {}", path.display());
    }
    String::from_utf8(bytes)
        .with_context(|| format!("agent prompt file must be UTF-8: {}", path.display()))
}

#[cfg(test)]
mod bounded_agent_markdown_tests {
    use super::{MAX_AGENT_BYTES, read_agent_markdown_from_reader};
    use std::io::Cursor;
    use std::path::Path;

    #[test]
    fn agent_markdown_reader_accepts_exact_limit_and_rejects_growth_at_limit_plus_one() {
        let exact = vec![b'x'; MAX_AGENT_BYTES as usize];
        let text = read_agent_markdown_from_reader(
            Cursor::new(exact),
            MAX_AGENT_BYTES,
            Path::new("agent.md"),
        )
        .expect("exactly-at-limit agent document should be accepted");
        assert_eq!(text.len() as u64, MAX_AGENT_BYTES);

        let grown = vec![b'x'; MAX_AGENT_BYTES as usize + 16];
        let error = read_agent_markdown_from_reader(
            Cursor::new(grown),
            MAX_AGENT_BYTES,
            Path::new("agent.md"),
        )
        .expect_err("growth after metadata must be rejected");
        assert!(error.to_string().contains("exceeds 64 KiB"));
    }

    #[test]
    fn oversized_agent_metadata_is_rejected_before_reading() {
        struct NoRead;
        impl std::io::Read for NoRead {
            fn read(&mut self, _buffer: &mut [u8]) -> std::io::Result<usize> {
                panic!("oversized metadata must reject before reading");
            }
        }
        let error =
            read_agent_markdown_from_reader(NoRead, MAX_AGENT_BYTES + 1, Path::new("agent.md"))
                .expect_err("oversized metadata should reject");
        assert!(error.to_string().contains("exceeds 64 KiB"));
    }
}

#[cfg(test)]
mod bounded_agent_prompt_file_tests {
    use super::{MAX_AGENT_PROMPT_FILE_BYTES, read_agent_prompt_file_from_reader};
    use std::io::Cursor;
    use std::path::Path;

    #[test]
    fn prompt_file_reader_accepts_exact_limit_and_rejects_growth() {
        let exact = vec![b'x'; MAX_AGENT_PROMPT_FILE_BYTES as usize];
        assert_eq!(
            read_agent_prompt_file_from_reader(
                Cursor::new(exact),
                MAX_AGENT_PROMPT_FILE_BYTES,
                Path::new("prompt.txt")
            )
            .unwrap()
            .len() as u64,
            MAX_AGENT_PROMPT_FILE_BYTES
        );

        let error = read_agent_prompt_file_from_reader(
            Cursor::new(vec![b'x'; MAX_AGENT_PROMPT_FILE_BYTES as usize + 1]),
            MAX_AGENT_PROMPT_FILE_BYTES,
            Path::new("prompt.txt"),
        )
        .unwrap_err();
        assert!(error.to_string().contains("exceeds 1 MiB"));
    }
}

/// Parse an agent definition from JSON format.
///
/// Extracts agent configuration from a JSON object with `description`, `prompt`,
/// and optional fields such as `tools` and `effort`. `model` is an opaque
/// deployment ID or `inherit`; `modelTier` (`model_tier`) selects a capability.
///
/// # Arguments
///
/// * `name` - Agent identifier (must be valid: alphanumeric, hyphens, underscores)
/// * `definition` - JSON object containing agent configuration
/// * `source` - Source location determining privilege level
///
/// # Returns
///
/// `Ok(AgentDefinition)` with parsed configuration, or `Err` if:
/// * Definition is not a JSON object
/// * Required fields (description, prompt) are missing or empty
/// * Agent name is invalid
///
/// # Errors
///
/// Returns an error if the JSON structure is invalid or required fields are missing.
///
/// # Examples
///
/// ```
/// use codeness::agents::{parse_agent_json, AgentSource};
/// use serde_json::json;
///
/// let definition = json!({
///     "description": "My custom agent",
///     "prompt": "You are a helpful assistant.",
///     "tools": ["Read", "Write"],
///     "modelTier": "quality"
/// });
///
/// let agent = parse_agent_json("my-agent", &definition, AgentSource::User)?;
/// # Ok::<(), anyhow::Error>(())
/// ```
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn parse_agent_json(
    name: &str,
    definition: &Value,
    source: AgentSource,
) -> Result<AgentDefinition> {
    let object = definition
        .as_object()
        .with_context(|| format!("agent '{name}' definition must be an object"))?;
    parse_agent_object(name, object, source, definition_model_fields(name, object)?)
}

fn definition_model_fields(
    name: &str,
    object: &serde_json::Map<String, Value>,
) -> Result<(Option<String>, Option<ModelTier>)> {
    parse_model_fields(
        object.get("model"),
        object.get("modelTier"),
        object.get("model_tier"),
    )
    .map_err(|err| anyhow::anyhow!("agent '{name}': {err}"))
}

/// A JSON agent's string-list field (`tools`, `disallowedTools`, `skills`).
///
/// A missing key and JSON `null` are both "absent" (the same spelling rule the
/// scalar fields use), but a present non-array value must not be silently
/// ignored: `"tools": "*"` would otherwise degrade to `None` = the whole tool
/// pool, and `"disallowedTools": "Bash"` to `None` = no restriction at all.
/// Non-string entries are rejected for the same reason — dropping `"Edit"` from
/// a deny list because it arrived as a number widens permissions.
fn optional_json_string_array(
    agent_name: &str,
    object: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<Vec<String>>> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => {
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                let value = item.as_str().with_context(|| {
                    format!("agent '{agent_name}': {key} entries must be strings")
                })?;
                values.push(value.to_owned());
            }
            Ok(Some(values))
        }
        Some(_) => bail!("agent '{agent_name}': {key} must be an array of strings"),
    }
}

fn parse_agent_object(
    name: &str,
    object: &serde_json::Map<String, Value>,
    source: AgentSource,
    selection: (Option<String>, Option<ModelTier>),
) -> Result<AgentDefinition> {
    let description = object
        .get("description")
        .and_then(Value::as_str)
        .filter(|description| !description.is_empty())
        .with_context(|| format!("agent '{name}' requires a description"))?;
    let prompt = object
        .get("prompt")
        .and_then(Value::as_str)
        .filter(|prompt| !prompt.is_empty())
        .with_context(|| format!("agent '{name}' requires a prompt"))?;
    if !valid_name(name) {
        bail!("invalid agent name: {name}");
    }
    let mut agent = AgentDefinition::new(name, description, prompt.to_owned());
    agent.source = source;
    agent.tools = optional_json_string_array(name, object, "tools")?;
    agent.disallowed_tools = optional_json_string_array(name, object, "disallowedTools")?;
    (agent.model, agent.model_tier) = selection;
    agent.mcp_servers = parse_json_mcp_servers(object.get("mcpServers"));
    agent.required_mcp_servers = parse_json_required_mcp_servers(object.get("requiredMcpServers"));
    agent.effort = match object.get("effort") {
        Some(value) => parse_json_effort_field(name, value)?,
        None => None,
    };
    agent.permission_mode = match object.get("permissionMode") {
        Some(value) => parse_json_permission_mode_field(name, value)?,
        None => None,
    };
    agent.max_turns = match object.get("maxTurns") {
        Some(value) => parse_json_max_turns_field(name, value)?,
        None => None,
    };
    agent.memory = object
        .get("memory")
        .and_then(Value::as_str)
        .and_then(AgentMemoryScope::parse);
    agent.background = object
        .get("background")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    agent.skills = optional_json_string_array(name, object, "skills")?.unwrap_or_default();
    agent.initial_prompt = object
        .get("initialPrompt")
        .and_then(Value::as_str)
        .map(str::to_owned);
    agent.isolation = object
        .get("isolation")
        .and_then(Value::as_str)
        .and_then(parse_isolation_field);
    agent.color = object
        .get("color")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|color| !color.is_empty())
        .map(str::to_owned);
    // JSON frontmatter parity (`coreSchemas.ts:1134-1137`, `AgentJsonSchema` in
    // `loadAgentsDir.ts`): the field is schema-valid on JSON agents only; the
    // markdown-frontmatter branch never reads it (verified in the legacy
    // `agentDef` literal, which omits it), so only this parser sets it.
    agent.critical_system_reminder = object
        .get("criticalSystemReminder_EXPERIMENTAL")
        .and_then(Value::as_str)
        .filter(|reminder| !reminder.is_empty())
        .map(str::to_owned);
    // Plugin trust boundary, same as `parse_agent_markdown`: a `hooks` document
    // would buy a plugin session-scoped hooks the user never approved at
    // install time, so a plugin-sourced JSON definition never carries one.
    if source != AgentSource::Plugin {
        agent.hooks = object
            .get("hooks")
            .filter(|hooks| !hooks.is_null())
            .cloned();
    }
    warn_agent_field(
        name,
        None,
        &object
            .keys()
            .filter(|field| !JSON_AGENT_FIELDS.contains(&field.as_str()))
            .cloned()
            .collect::<Vec<_>>(),
    );
    Ok(agent)
}

/// Parse all agents from a JSON document with an `agents` object.
///
/// Extracts multiple agent definitions from a JSON structure like:
/// ```json
/// {
///   "agents": {
///     "agent-name": { "description": "...", "prompt": "..." },
///     "another-agent": { "description": "...", "prompt": "..." }
///   }
/// }
/// ```
///
/// # Arguments
///
/// * `value` - Root JSON value containing an `agents` object
/// * `source` - Source location for all parsed agents
///
/// # Returns
///
/// Entries with missing prompts or descriptions are skipped. Invalid field
/// values — a model selector, effort, permission mode, or maxTurns — are
/// errors, so one mistyped agent cannot silently disappear.
///
/// # Errors
///
/// Returns an error for a missing `agents` object or an invalid field value in
/// a usable entry.
pub fn parse_agents_json(value: &Value, source: AgentSource) -> Result<Vec<AgentDefinition>> {
    let agents = value
        .get("agents")
        .and_then(Value::as_object)
        .context("agents document requires an 'agents' object")?;
    let mut parsed = Vec::new();
    for (name, definition) in agents {
        let Some(object) = definition.as_object() else {
            continue;
        };
        let selection = definition_model_fields(name, object)?;
        // Preserve the batch parser's skip rule for unusable entries, but let
        // value errors (effort/permissionMode/maxTurns) surface rather than
        // dropping the agent silently.
        let usable = valid_name(name)
            && object
                .get("description")
                .and_then(Value::as_str)
                .is_some_and(|description| !description.is_empty())
            && object
                .get("prompt")
                .and_then(Value::as_str)
                .is_some_and(|prompt| !prompt.is_empty());
        if !usable {
            continue;
        }
        parsed.push(parse_agent_object(name, object, source, selection)?);
    }
    Ok(parsed)
}

/// Discover agent definitions by scanning a directory recursively.
///
/// Walks the directory tree up to MAX_AGENT_DEPTH (2 levels) and parses all `*.md` files
/// as potential agent definitions. Files that fail to parse are silently skipped.
/// Can also accept a single `.md` file path instead of a directory.
///
/// # Arguments
///
/// * `root` - Directory to scan, or a single `.md` file
/// * `source` - Source location for discovered agents
///
/// # Returns
///
/// Vector of successfully parsed agent definitions.
pub fn discover(root: &Path, source: AgentSource) -> Vec<AgentDefinition> {
    let mut agents = Vec::new();
    let mut seen_files = HashSet::new();
    walk(root, source, 0, &mut agents, &mut seen_files);
    agents
}

/// Discover agent definitions and report parse failures.
///
/// Like [`discover`], but returns both successfully parsed agents and
/// a list of files that failed to parse with their error messages.
///
/// # Arguments
///
/// * `root` - Directory to scan, or a single `.md` file
/// * `source` - Source location for discovered agents
///
/// # Returns
///
/// Tuple of (successful agents, failed files with error messages).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn discover_with_failures(
    root: &Path,
    source: AgentSource,
) -> (Vec<AgentDefinition>, Vec<(PathBuf, String)>) {
    let mut seen_files = HashSet::new();
    discover_with_failures_seen(root, source, &mut seen_files)
}

/// [`discover_with_failures`] with the file-identity set shared across roots, so
/// the same physical file found through two `load_agents_from` roots is parsed
/// once — legacy's `getFileIdentity` dedupe
/// (`markdownConfigLoader.ts:159-172,380-414`).
fn discover_with_failures_seen(
    root: &Path,
    source: AgentSource,
    seen_files: &mut HashSet<crate::markdown_config::FileIdentity>,
) -> (Vec<AgentDefinition>, Vec<(PathBuf, String)>) {
    let mut agents = Vec::new();
    let mut failures = Vec::new();
    walk_reported(root, source, 0, &mut agents, &mut failures, seen_files);
    (agents, failures)
}

fn walk(
    root: &Path,
    source: AgentSource,
    depth: usize,
    agents: &mut Vec<AgentDefinition>,
    seen_files: &mut HashSet<crate::markdown_config::FileIdentity>,
) {
    let mut failures = Vec::new();
    walk_reported(root, source, depth, agents, &mut failures, seen_files);
}

/// Legacy's single-file predicate: `stats.isFile() && path.endsWith('.md')`
/// (`loadPluginAgents.ts:283`). Case-sensitive, like the directory walker's own
/// extension test just below.
fn is_markdown_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file())
        && path.extension().and_then(|value| value.to_str()) == Some("md")
}

fn walk_reported(
    root: &Path,
    source: AgentSource,
    depth: usize,
    agents: &mut Vec<AgentDefinition>,
    failures: &mut Vec<(PathBuf, String)>,
    seen_files: &mut HashSet<crate::markdown_config::FileIdentity>,
) {
    if depth > MAX_AGENT_DEPTH {
        failures.push((
            root.to_path_buf(),
            format!(
                "Agent definition directory nesting too deep: depth {} exceeds maximum {} levels",
                depth, MAX_AGENT_DEPTH
            ),
        ));
        return;
    }
    // A manifest may name one `.md` file instead of a directory
    // (`loadPluginAgents.ts:283-300`: `isFile() && endsWith('.md')` ->
    // `loadAgentFromFile`). Without this branch `fs::read_dir` fails on a file
    // root and the entry silently contributes nothing.
    if is_markdown_file(root) {
        if !crate::markdown_config::first_sighting(root, seen_files) {
            return;
        }
        match parse_agent_markdown(root, source) {
            Ok(agent) => agents.push(agent),
            Err(error) => {
                let text = read_agent_markdown(root).unwrap_or_default();
                if text.contains("name:") {
                    failures.push((root.to_path_buf(), error.to_string()));
                }
            }
        }
        return;
    }
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_dir() {
            walk_reported(&path, source, depth + 1, agents, failures, seen_files);
            continue;
        }
        if !metadata.file_type().is_file()
            || path.extension().and_then(|value| value.to_str()) != Some("md")
        {
            continue;
        }
        if !crate::markdown_config::first_sighting(&path, seen_files) {
            continue;
        }
        match parse_agent_markdown(&path, source) {
            Ok(agent) => agents.push(agent),
            Err(error) => {
                // Only report files that look like an agent attempt, so
                // co-located reference docs are skipped silently.
                let text = read_agent_markdown(&path).unwrap_or_default();
                if text.contains("name:") {
                    failures.push((path, error.to_string()));
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// loading and precedence
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct AgentLoadResult {
    pub all: Vec<AgentDefinition>,
    pub active: Vec<AgentDefinition>,
    pub failed: Vec<(PathBuf, String)>,
}

/// Sources to search, matching the legacy `loadMarkdownFilesForSubdir` gates
/// (`markdownConfigLoader.ts:340-366`): the managed/policy directory is always
/// loaded, while the user and project directories are gated on
/// `isSettingSourceEnabled`. The process-wide `--setting-sources` selection
/// therefore decides which roots this process searches; with the flag absent
/// [`crate::config::enabled_setting_sources`] is the unfiltered default, so
/// every root keeps loading exactly as before.
pub fn default_setting_sources() -> BTreeSet<String> {
    agent_sources_for(&crate::config::enabled_setting_sources())
}

/// Map enabled settings sources to agent directory names.
///
/// Converts configuration setting sources (User, Project, Local, Policy) to
/// the corresponding agent directory names ("user", "project", "local", "managed").
fn agent_sources_for(enabled: &[crate::config::SettingSource]) -> BTreeSet<String> {
    let mut selected = BTreeSet::new();
    for source in enabled {
        match source {
            crate::config::SettingSource::User => selected.insert("user".to_owned()),
            crate::config::SettingSource::Project => selected.insert("project".to_owned()),
            crate::config::SettingSource::Local => selected.insert("local".to_owned()),
            crate::config::SettingSource::Policy => selected.insert("managed".to_owned()),
            crate::config::SettingSource::Flag => false,
        };
    }
    selected
}

/// Resolve agent precedence when multiple definitions share the same name.
///
/// Returns the active agent for each type, applying source precedence rules:
/// later sources override earlier ones (BuiltIn < Plugin < User < Project < Local < Flag < Managed).
/// Only the highest-precedence definition for each agent type is kept.
///
/// # Arguments
///
/// * `all` - All agent definitions from all sources
///
/// # Returns
///
/// Vector of active agents, sorted alphabetically by agent type, with duplicates resolved by precedence.
///
/// # Examples
///
/// ```
/// use codeness::agents::{active_agents, AgentDefinition, AgentSource};
///
/// let mut all = vec![
///     AgentDefinition::new("my-agent", "Built-in version", "...".to_string()),
///     AgentDefinition::new("my-agent", "User override", "...".to_string()),
/// ];
/// all[0].source = AgentSource::BuiltIn;
/// all[1].source = AgentSource::User;
///
/// let active = active_agents(&all);
/// assert_eq!(active.len(), 1);
/// assert_eq!(active[0].when_to_use, "User override");
/// ```
pub fn active_agents(all: &[AgentDefinition]) -> Vec<AgentDefinition> {
    let mut map: BTreeMap<&str, &AgentDefinition> = BTreeMap::new();
    for agent in all {
        match map.get(agent.agent_type.as_str()) {
            Some(existing) if existing.source.precedence() >= agent.source.precedence() => {}
            _ => {
                map.insert(agent.agent_type.as_str(), agent);
            }
        }
    }
    let mut active: Vec<AgentDefinition> = map.into_values().cloned().collect();
    active.sort_by(|left, right| left.agent_type.cmp(&right.agent_type));
    active
}

/// Warn once per agent type when definitions collide across roots. The winner
/// is left exactly as [`active_agents`] chooses it; this is diagnostic only.
/// Built-in definitions are excluded because overriding one is the normal
/// customisation path, not an accidental duplicate file.
fn warn_duplicate_agent_definitions(definitions: &[AgentDefinition]) {
    let mut by_name: BTreeMap<&str, Vec<&AgentDefinition>> = BTreeMap::new();
    for agent in definitions
        .iter()
        .filter(|agent| agent.source != AgentSource::BuiltIn)
    {
        by_name
            .entry(agent.agent_type.as_str())
            .or_default()
            .push(agent);
    }
    static WARNED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let warned = WARNED.get_or_init(|| Mutex::new(HashSet::new()));
    let Ok(mut warned) = warned.lock() else {
        return;
    };
    for (agent_type, group) in by_name {
        if group.len() < 2 {
            continue;
        }
        let locations: Vec<String> = group
            .iter()
            .map(|agent| {
                let base = agent.base_dir.as_deref().unwrap_or("<unknown>");
                format!("{} ({base})", agent.source.label())
            })
            .collect();
        let message = format!(
            "agent '{agent_type}' is defined {} times ({}); source precedence keeps one definition",
            group.len(),
            locations.join(", ")
        );
        if warned.insert(agent_type.to_owned()) {
            crate::logging::global_logger().warn(message);
        }
    }
}

/// The agent roots one plugin contributes.
///
/// Two mutually exclusive sources, both legacy's. Auto-detection of the
/// physical `agents/` directory is gated on the manifest *not* declaring
/// agents — `!manifest.agents ? pathExists(join(pluginPath, 'agents')) : false`
/// (`pluginLoader.ts:1381`, registered at `:1529-1533`) — and the manifest
/// `agents` key feeds `plugin.agentsPaths` instead (`:1536-1555`). So a plugin
/// that declares a custom directory does **not** also get its `agents/`
/// scanned, and one that declares nothing but ships `agents/` still contributes
/// agents.
///
/// The Rust descriptor emits an `agents` component only when the manifest key is
/// present (`plugins::load`), which is exactly the gate's condition, so
/// "no agents component" means "not declared" here.
fn plugin_agent_roots(plugin: &crate::plugins::PluginDescriptor) -> Vec<PathBuf> {
    // "Declared" is the manifest key's presence, not whether the path resolved:
    // a plugin pointing `agents` at a missing directory suppresses
    // auto-detection in legacy too (`!manifest.agents` is already false), so it
    // contributes nothing rather than falling back to `agents/`.
    let declared_at_all = plugin.components.iter().any(|c| c.kind == "agents");
    let declared: Vec<PathBuf> = plugin
        .components
        .iter()
        .filter(|component| {
            component.kind == "agents"
                && matches!(
                    component.availability,
                    crate::plugins::ComponentAvailability::Available
                )
        })
        .map(|component| plugin.root.join(&component.source))
        .collect();
    if declared_at_all {
        return declared;
    }
    let default_root = plugin.root.join("agents");
    if default_root.is_dir() {
        vec![default_root]
    } else {
        Vec::new()
    }
}

/// Load agents from default directories based on enabled setting sources.
///
/// Discovers and loads agent definitions from built-in agents plus user/project/local
/// directories based on the `--setting-sources` process flag. Uses default paths:
/// current working directory, home directory, and `~/.codeness` config directory.
///
/// # Arguments
///
/// * `sources` - Set of enabled source names ("user", "project", "local", "managed")
///
/// # Returns
///
/// [`AgentLoadResult`] containing successfully loaded agents and any parse failures.
///
/// # Examples
///
/// ```
/// use codeness::agents::{load_agents, default_setting_sources};
///
/// let sources = default_setting_sources();
/// let result = load_agents(&sources);
/// println!("Loaded {} agents", result.agents.len());
/// ```
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn load_agents(sources: &BTreeSet<String>) -> AgentLoadResult {
    let (cwd, home, config_dir) = default_agent_roots();
    let legacy_home = crate::session::legacy_config_home().ok();
    let managed_dir = crate::config::managed_settings_dir();
    load_agents_from_roots(
        sources,
        &cwd,
        home.as_deref(),
        config_dir.as_deref(),
        legacy_home.as_deref(),
        Some(&managed_dir),
    )
}

/// Get default agent directory roots for the current process.
fn default_agent_roots() -> (PathBuf, Option<PathBuf>, Option<PathBuf>) {
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let config_dir = env::var_os("CODENESS_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| crate::config::home_dir().map(|path| path.join(".codeness")));
    (cwd, crate::config::home_dir(), config_dir)
}

/// Load agents from explicitly specified directories (hermetic, for testing).
///
/// Like [`load_agents`] but only searches the specified directories, ignoring
/// legacy config home and managed settings. Used by tests and internal tools
/// to avoid environment dependencies.
///
/// # Arguments
///
/// * `sources` - Set of enabled source names
/// * `cwd` - Current working directory for project/local agents
/// * `home` - Home directory for user agents (optional)
/// * `config_dir` - Config directory (e.g., `~/.codeness`) for user agents (optional)
///
/// # Returns
///
/// [`AgentLoadResult`] with loaded agents and failures.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn load_agents_from(
    sources: &BTreeSet<String>,
    cwd: &Path,
    home: Option<&Path>,
    config_dir: Option<&Path>,
) -> AgentLoadResult {
    load_agents_from_roots(sources, cwd, home, config_dir, None, None)
}

/// Load agents with all directory roots explicitly specified.
///
/// Most flexible agent loading function, allowing complete control over all
/// directory locations including legacy config home and managed settings.
///
/// # Arguments
///
/// * `sources` - Set of enabled source names
/// * `cwd` - Current working directory
/// * `home` - Home directory (optional)
/// * `config_dir` - Config directory like `~/.codeness` (optional)
/// * `legacy_home` - Global config home (`$CLAUDE_CONFIG_DIR` or `~/.codeness`, optional)
/// * `managed_dir` - Managed/policy settings directory (optional)
///
/// # Returns
///
/// [`AgentLoadResult`] with built-in agents, discovered agents, and parse failures.
pub fn load_agents_from_roots(
    sources: &BTreeSet<String>,
    cwd: &Path,
    home: Option<&Path>,
    config_dir: Option<&Path>,
    legacy_home: Option<&Path>,
    managed_dir: Option<&Path>,
) -> AgentLoadResult {
    load_agents_from_roots_for(
        BuiltinAgentGates::all(),
        sources,
        cwd,
        home,
        config_dir,
        legacy_home,
        managed_dir,
    )
}

/// Load agents with explicit built-in agent gates.
///
/// Like [`load_agents_from_roots`] but allows overriding which built-in agents
/// are included via feature gates. Production code uses
/// [`BuiltinAgentGates::from_environment`], while tests use [`BuiltinAgentGates::all`].
///
/// # Arguments
///
/// * `gates` - Feature gates controlling built-in agent availability
/// * `sources` - Set of enabled source names
/// * `cwd` - Current working directory
/// * `home` - Home directory (optional)
/// * `config_dir` - Config directory (optional)
/// * `legacy_home` - Legacy Claude config home (optional)
/// * `managed_dir` - Managed/policy settings directory (optional)
///
/// # Returns
///
/// [`AgentLoadResult`] with filtered built-in agents plus discovered agents.
pub fn load_agents_from_roots_for(
    gates: BuiltinAgentGates,
    sources: &BTreeSet<String>,
    cwd: &Path,
    home: Option<&Path>,
    config_dir: Option<&Path>,
    legacy_home: Option<&Path>,
    managed_dir: Option<&Path>,
) -> AgentLoadResult {
    let mut result = AgentLoadResult {
        all: built_in_agents_for(gates),
        ..AgentLoadResult::default()
    };
    // Managed and user roots come from the shared loader rule, in legacy's
    // order: managed first, then user (`markdownConfigLoader.ts:337-372`). The
    // project walk is below because it needs its groups reversed for agent
    // precedence.
    let inputs = crate::markdown_config::MarkdownRootInputs {
        subdir: "agents",
        generations: &[".codeness", ".claude"],
        cwd,
        home,
        legacy_home,
        rust_home: config_dir,
        managed_base: managed_dir,
        session_root: Some(cwd),
        gates: crate::markdown_config::MarkdownSourceGates {
            managed: sources.contains("managed"),
            user: sources.contains("user"),
            project: false,
        },
    };
    let mut roots: Vec<(PathBuf, AgentSource)> =
        crate::markdown_config::managed_and_user_roots(&inputs)
            .into_iter()
            .map(|root| {
                let source = match root.source {
                    crate::markdown_config::MarkdownSource::Managed => AgentSource::Managed,
                    crate::markdown_config::MarkdownSource::User => AgentSource::User,
                    crate::markdown_config::MarkdownSource::Project => AgentSource::Project,
                };
                (root.path, source)
            })
            .collect();
    if sources.contains("project") {
        // Legacy loads custom agents through `loadMarkdownFilesForSubdir('agents',
        // cwd)` (`loadAgentsDir.ts:308`), so every ancestor directory up to the
        // git boundary contributes a `.claude/agents` root. The walk returns
        // most-specific first (`markdownConfigLoader.ts:232`), and
        // `getActiveAgentsFromList` resolves a duplicate agent type with
        // `agentMap.set`, i.e. the LAST entry of a source wins
        // (`loadAgentsDir.ts:193-220`) — for project agents that is the
        // SHALLOWEST directory. [`active_agents`] keeps the first of a tie, so
        // the ancestors are handed to it shallowest-first to reach the same
        // winner. Within one directory `.codeness` still precedes `.claude`, so
        // the Rust-native generation wins its own tie.
        let mut groups = crate::markdown_config::project_subdir_groups(
            &[".codeness", ".claude"],
            "agents",
            cwd,
            home,
            Some(cwd),
        );
        groups.reverse();
        for root in groups.into_iter().flatten() {
            roots.push((root, AgentSource::Project));
        }
    }
    if sources.contains("local") {
        roots.push((cwd.join(".claude/agents.local"), AgentSource::Local));
        roots.push((cwd.join(".codeness/agents.local"), AgentSource::Local));
    }
    // One identity set across every root, so a file reached through two config
    // roots is parsed once (`markdownConfigLoader.ts:380-414`).
    let mut seen_files = HashSet::new();
    for (root, source) in roots {
        let (agents, failures) = discover_with_failures_seen(&root, source, &mut seen_files);
        result.all.extend(agents);
        result.failed.extend(failures);
    }
    result.active = active_agents(&result.all);
    warn_duplicate_agent_definitions(&result.all);
    result
}

// ---------------------------------------------------------------------------
// plugin agents
// ---------------------------------------------------------------------------

/// Load agent definitions from discovered plugins.
///
/// Discovers all plugins in the specified directories and loads their agent definitions.
/// Plugin agents that fail to parse are silently skipped (unlike user/project agents).
/// Each successfully loaded agent is tagged with [`AgentSource::Plugin`].
///
/// # Arguments
///
/// * `directories` - Directories to search for plugins
///
/// # Returns
///
/// Vector of agent definitions contributed by plugins, with names taken from
/// agent frontmatter (not namespaced with plugin names).
///
/// # Safety
///
/// Agent paths must stay within their plugin root directory; paths outside
/// the plugin are silently skipped to prevent directory traversal attacks.
///
/// # Examples
///
/// ```
/// use codeness::agents::load_plugin_agents;
/// use std::path::PathBuf;
///
/// let plugin_dirs = vec![PathBuf::from("~/.codeness/plugins")];
/// let agents = load_plugin_agents(&plugin_dirs);
/// println!("Loaded {} plugin agents", agents.len());
/// ```
pub fn load_plugin_agents(directories: &[PathBuf]) -> Vec<AgentDefinition> {
    let report = crate::plugins::discover(directories);
    let mut agents = Vec::new();
    for plugin in &report.plugins {
        for root in plugin_agent_roots(plugin) {
            // The same guard `command_registry::discover_plugin_commands_with_dirs`
            // applies to command sources: a component may not read outside the
            // plugin it belongs to.
            let Ok(scoped) = root.canonicalize() else {
                continue;
            };
            let Ok(plugin_root) = plugin.root.canonicalize() else {
                continue;
            };
            if !scoped.starts_with(&plugin_root) {
                continue;
            }
            agents.extend(discover(&scoped, AgentSource::Plugin));
        }
    }
    agents
}

/// The two project-local plugin roots, in the same order and with the same
/// precedence intent as `commands.rs::plugin_search_directories`.
///
/// Always searched, including under `--bare`: legacy gates plugin *commands* on
/// bare mode (`loadPluginCommands.ts:419`, `:843`) and plugin *agents* not at
/// all (`loadPluginAgents.ts` never consults `isBareMode`), and `--bare` in this
/// CLI means "stay out of the user's config dir", not "ignore the project the
/// user chose to run in" (`main.rs:191-193`).
fn project_plugin_directories(cwd: &Path) -> Vec<PathBuf> {
    vec![cwd.join(".codeness/plugins"), cwd.join(".claude/plugins")]
}

/// Determine default plugin directories to search for agent definitions.
///
/// Returns project-local plugin directories (`.codeness/plugins`, `.claude/plugins`)
/// plus the install paths of enabled plugins from the config directory.
/// Disabled plugins are excluded.
///
/// # Arguments
///
/// * `cwd` - Current working directory for project-local plugins
/// * `config_dir` - Config directory (e.g., `~/.codeness`) for installed plugins
///
/// # Returns
///
/// Vector of plugin directories to search, with duplicates removed.
///
/// # Examples
///
/// ```
/// use codeness::agents::default_plugin_directories;
/// use std::path::Path;
///
/// let cwd = Path::new(".");
/// let config_dir = Some(Path::new("/home/user/.codeness"));
/// let dirs = default_plugin_directories(cwd, config_dir);
/// ```
pub fn default_plugin_directories(cwd: &Path, config_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut directories = project_plugin_directories(cwd);
    if let Some(config_dir) = config_dir {
        for directory in enabled_installed_plugin_dirs(config_dir) {
            if !directories.iter().any(|seen| seen == &directory) {
                directories.push(directory);
            }
        }
    }
    directories
}

/// Get content directories of enabled installed plugins.
///
/// Loads the installed plugins list and returns paths for enabled plugins only.
/// Built-in plugins and disabled plugins are excluded. Missing or unreadable
/// state returns an empty vector rather than an error.
fn enabled_installed_plugin_dirs(config_root: &Path) -> Vec<PathBuf> {
    let Ok(installed) = crate::plugins::load_installed_plugins(config_root) else {
        return Vec::new();
    };
    let Ok(enabled) = crate::plugins::enabled_plugin_ids(config_root) else {
        return Vec::new();
    };
    enabled
        .iter()
        // Built-in plugin ids carry no path at all
        // (`pluginLoader.ts:1911-1913`).
        .filter(|identifier| !crate::plugins::is_builtin_plugin_id(identifier))
        .filter_map(|identifier| {
            crate::plugins::resolve_installed_content_path(&installed, identifier)
        })
        .filter(|path| path.is_dir())
        .collect()
}

/// Load agents from default sources and plugins, returning active agents.
///
/// Combines agents from default directories, specified plugin directories,
/// and built-in agents, then applies precedence rules to determine the
/// active roster. Plugin agents have precedence 1, so they override built-in
/// agents but lose to user/project/flag/managed agents.
///
/// # Arguments
///
/// * `sources` - Set of enabled source names ("user", "project", "local", "managed")
/// * `plugin_dirs` - Plugin directories to search
///
/// # Returns
///
/// [`AgentLoadResult`] with all discovered agents and the filtered active roster.
///
/// # Examples
///
/// ```
/// use codeness::agents::{load_agents_with_plugins, default_setting_sources};
/// use std::path::PathBuf;
///
/// let sources = default_setting_sources();
/// let plugin_dirs = vec![PathBuf::from("./.claude/plugins")];
/// let result = load_agents_with_plugins(&sources, &plugin_dirs);
/// println!("Active agents: {}", result.active.len());
/// ```
pub fn load_agents_with_plugins(
    sources: &BTreeSet<String>,
    plugin_dirs: &[PathBuf],
) -> AgentLoadResult {
    let (cwd, home, config_dir) = default_agent_roots();
    let legacy_home = crate::session::legacy_config_home().ok();
    let managed_dir = crate::config::managed_settings_dir();
    let mut directories = project_plugin_directories(&cwd);
    for dir in plugin_dirs {
        if !directories.iter().any(|seen| seen == dir) {
            directories.push(dir.clone());
        }
    }
    let mut result = load_agents_from_roots_for(
        BuiltinAgentGates::from_environment(),
        sources,
        &cwd,
        home.as_deref(),
        config_dir.as_deref(),
        legacy_home.as_deref(),
        Some(&managed_dir),
    );
    append_plugin_agents(&mut result, &load_plugin_agents(&directories));
    result
}

/// Load agents with automatically detected plugin directories.
///
/// Convenience function that auto-detects plugin directories from the environment
/// (project-local directories and enabled installed plugins). Used by `codeness agents`
/// command and the Agent tool when no session context is available.
///
/// # Arguments
///
/// * `sources` - Set of enabled source names
///
/// # Returns
///
/// [`AgentLoadResult`] with built-in, discovered, and plugin agents.
///
/// # Examples
///
/// ```
/// use codeness::agents::{load_agents_with_default_plugins, default_setting_sources};
///
/// let sources = default_setting_sources();
/// let result = load_agents_with_default_plugins(&sources);
/// println!("Loaded {} active agents", result.active.len());
/// ```
pub fn load_agents_with_default_plugins(sources: &BTreeSet<String>) -> AgentLoadResult {
    let (cwd, _home, config_dir) = default_agent_roots();
    let directories = default_plugin_directories(&cwd, config_dir.as_deref());
    // The two project roots are already the head of `directories`, so
    // `load_agents_with_plugins` dedupes rather than searching them twice.
    load_agents_with_plugins(sources, &directories)
}

/// Load agents with explicit plugin directories (hermetic, for testing).
///
/// Like [`load_agents_with_plugins`] but doesn't load from legacy config home
/// or managed settings directory. Used by tests to avoid environment dependencies.
///
/// # Arguments
///
/// * `sources` - Set of enabled source names
/// * `cwd` - Current working directory
/// * `home` - Home directory (optional)
/// * `config_dir` - Config directory (optional)
/// * `plugin_directories` - Plugin directories to search
///
/// # Returns
///
/// [`AgentLoadResult`] with agents from specified directories only.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn load_agents_from_with_plugins(
    sources: &BTreeSet<String>,
    cwd: &Path,
    home: Option<&Path>,
    config_dir: Option<&Path>,
    plugin_directories: &[PathBuf],
) -> AgentLoadResult {
    let mut result = load_agents_from(sources, cwd, home, config_dir);
    append_plugin_agents(&mut result, &load_plugin_agents(plugin_directories));
    result
}

/// Merge plugin agents into an existing load result and recompute active roster.
///
/// Inserts plugin agents after built-in agents but before user/project agents,
/// then recalculates the active roster applying precedence rules.
///
/// # Arguments
///
/// * `result` - Existing agent load result to modify
/// * `plugin_agents` - Plugin agents to merge (must have [`AgentSource::Plugin`])
pub fn append_plugin_agents(result: &mut AgentLoadResult, plugin_agents: &[AgentDefinition]) {
    if plugin_agents.is_empty() {
        return;
    }
    // Legacy order: built-ins, then plugins, then the custom sources
    // (`loadAgentsDir.ts:359-363`). Precedence is resolved by
    // `AgentSource::precedence`, not position, so the insert index only has to
    // keep the listing groups tidy — plugins go right after the built-ins.
    let index = result
        .all
        .iter()
        .position(|agent| agent.source.precedence() > AgentSource::Plugin.precedence())
        .unwrap_or(result.all.len());
    result
        .all
        .splice(index..index, plugin_agents.iter().cloned());
    result.active = active_agents(&result.all);
    warn_duplicate_agent_definitions(&result.all);
}

/// Check whether an agent's required MCP servers are available.
///
/// Verifies that every pattern in an agent's `requiredMcpServers` list
/// has a matching configured MCP server (case-insensitive substring match).
///
/// # Arguments
///
/// * `definition` - Agent definition with optional required servers list
/// * `available` - List of configured MCP server names
///
/// # Returns
///
/// `true` if all required servers are available or the agent has no requirements.
pub fn has_required_mcp_servers(definition: &AgentDefinition, available: &[String]) -> bool {
    if definition.required_mcp_servers.is_empty() {
        return true;
    }
    definition.required_mcp_servers.iter().all(|pattern| {
        let pattern = pattern.to_lowercase();
        available
            .iter()
            .any(|server| server.to_lowercase().contains(&pattern))
    })
}

pub fn filter_agents_by_mcp_requirements(
    agents: &[AgentDefinition],
    available: &[String],
) -> Vec<AgentDefinition> {
    agents
        .iter()
        .filter(|agent| has_required_mcp_servers(agent, available))
        .cloned()
        .collect()
}

// ---------------------------------------------------------------------------
// tool resolution
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResolvedAgentTools {
    pub has_wildcard: bool,
    pub valid_tools: Vec<String>,
    pub invalid_tools: Vec<String>,
    pub resolved_tools: Vec<String>,
    pub allowed_agent_types: Option<Vec<String>>,
}

/// Split a tool spec (`Bash(git *)`) into its base name and rule content.
fn split_tool_spec(spec: &str) -> (String, Option<String>) {
    match spec.split_once('(') {
        Some((name, rest)) => (
            name.trim().to_owned(),
            Some(rest.trim_end_matches(')').trim().to_owned()),
        ),
        None => (spec.trim().to_owned(), None),
    }
}

/// Filter the parent's tool pool for a subagent, matching `filterToolsForAgent`.
pub fn filter_tools_for_agent(
    tools: &[String],
    is_built_in: bool,
    is_async: bool,
    permission_mode: Option<&str>,
) -> Vec<String> {
    tools
        .iter()
        .filter(|tool| {
            // MCP tools are always allowed for every agent.
            if tool.starts_with("mcp__") {
                return true;
            }
            // ExitPlanMode stays available to agents that are planning.
            if tool.as_str() == EXIT_PLAN_MODE_TOOL_NAME && permission_mode == Some("plan") {
                return true;
            }
            if ALL_AGENT_DISALLOWED_TOOLS.contains(&tool.as_str()) {
                return false;
            }
            if !is_built_in && CUSTOM_AGENT_DISALLOWED_TOOLS.contains(&tool.as_str()) {
                return false;
            }
            if is_async && !ASYNC_AGENT_ALLOWED_TOOLS.contains(&tool.as_str()) {
                return false;
            }
            true
        })
        .cloned()
        .collect()
}

/// Resolve and validate an agent's tools against the parent's pool, matching
/// `resolveAgentTools`. Wildcard expansion and validation happen together.
pub fn resolve_agent_tools(
    definition: &AgentDefinition,
    available_tools: &[String],
    is_async: bool,
) -> ResolvedAgentTools {
    let filtered = filter_tools_for_agent(
        available_tools,
        definition.is_built_in(),
        is_async,
        definition.permission_mode.as_deref(),
    );
    let disallowed: BTreeSet<String> = definition
        .disallowed_tools
        .as_deref()
        .unwrap_or_default()
        .iter()
        .map(|spec| split_tool_spec(spec).0)
        .collect();
    let allowed: Vec<String> = filtered
        .into_iter()
        .filter(|tool| definition.access_mode.allows_tool(tool))
        .filter(|tool| !disallowed.contains(tool))
        .collect();

    let has_wildcard = definition
        .tools
        .as_ref()
        .is_none_or(|tools| tools.len() == 1 && tools[0] == "*");
    if has_wildcard {
        return ResolvedAgentTools {
            has_wildcard: true,
            resolved_tools: allowed,
            ..ResolvedAgentTools::default()
        };
    }

    let specs = definition.tools.clone().unwrap_or_default();
    let mut resolved = Vec::new();
    let mut resolved_set = BTreeSet::new();
    let mut valid = Vec::new();
    let mut invalid = Vec::new();
    let mut allowed_agent_types = None;
    for spec in specs {
        let (tool_name, rule_content) = split_tool_spec(&spec);
        if tool_name == AGENT_TOOL_NAME {
            if let Some(content) = rule_content {
                allowed_agent_types = Some(
                    content
                        .split(',')
                        .map(|name| name.trim().to_owned())
                        .collect::<Vec<_>>(),
                );
            }
            // Subagents cannot spawn other agents, but the spec is still valid.
            valid.push(spec);
            continue;
        }
        if allowed.iter().any(|tool| tool == &tool_name) {
            valid.push(spec);
            if resolved_set.insert(tool_name.clone()) {
                resolved.push(tool_name);
            }
        } else {
            invalid.push(spec);
        }
    }
    ResolvedAgentTools {
        has_wildcard: false,
        valid_tools: valid,
        invalid_tools: invalid,
        resolved_tools: resolved,
        allowed_agent_types,
    }
}

// ---------------------------------------------------------------------------
// Agent tool input / output
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct AgentToolInput {
    pub description: String,
    pub prompt: String,
    pub subagent_type: Option<String>,
    pub model: Option<String>,
    pub model_tier: Option<ModelTier>,
    pub effort: Option<crate::skills::EffortLevel>,
    pub run_in_background: bool,
    pub name: Option<String>,
    pub team_name: Option<String>,
    pub mode: Option<String>,
    pub isolation: Option<IsolationMode>,
    pub cwd: Option<PathBuf>,
}

impl AgentToolInput {
    /// The agent type to run, defaulting to `general-purpose` like the legacy
    /// `call()` does.
    pub fn resolved_agent_type(&self) -> &str {
        self.subagent_type.as_deref().unwrap_or("general-purpose")
    }
}

/// A present field must have the advertised type. `None` is the field's
/// absence; a wrong type is an error rather than a silent drop, because the
/// dropped value is usually a routing or permission selector (a `mode` that
/// vanishes runs the child with the default permissions, and an `isolation`
/// that vanishes runs it in the parent's checkout).
fn optional_tool_input_string(
    object: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<String>> {
    match object.get(key) {
        None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => bail!("Agent {key} must be a string"),
    }
}

fn optional_tool_input_bool(
    object: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<bool>> {
    match object.get(key) {
        None => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => bail!("Agent {key} must be a boolean"),
    }
}

/// Parse a local Agent call. Model IDs are opaque to the tool; only the active
/// provider (or an explicit alias mapping) determines what an ID means.
pub fn parse_agent_tool_input(value: &Value) -> Result<AgentToolInput> {
    let object = value
        .as_object()
        .context("Agent tool input must be an object")?;
    let description = object
        .get("description")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .context("Agent tool requires a non-empty description")?;
    let prompt = object
        .get("prompt")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .context("Agent tool requires a non-empty prompt")?;
    if object.contains_key("modelTier") {
        bail!("Agent tool calls use model_tier, not modelTier");
    }
    let (model, model_tier) =
        parse_model_fields(object.get("model"), object.get("model_tier"), None)?;
    let effort = object
        .get("effort")
        .map(|value| {
            value
                .as_str()
                .and_then(crate::skills::EffortLevel::from_name)
                .context("Agent effort must be none, low, medium, high, or max")
        })
        .transpose()?;
    let isolation = match optional_tool_input_string(object, "isolation")?.as_deref() {
        Some("worktree") => Some(IsolationMode::Worktree),
        Some("remote") if crate::skills::is_ant_user() => Some(IsolationMode::Remote),
        Some(other) => bail!("unknown Agent isolation mode: {other}"),
        None => None,
    };
    let cwd = optional_tool_input_string(object, "cwd")?.map(PathBuf::from);
    if cwd.is_some() && isolation.is_some() {
        bail!("Agent cwd and isolation are mutually exclusive");
    }
    let subagent_type = optional_tool_input_string(object, "subagent_type")?;
    let run_in_background = optional_tool_input_bool(object, "run_in_background")?.unwrap_or(false);
    let name = optional_tool_input_string(object, "name")?;
    let team_name = optional_tool_input_string(object, "team_name")?;
    // `mode` is the child's permission mode. Validating it here is what keeps an
    // unknown spelling from being accepted and then ignored downstream by
    // `PermissionMode::parse`, which would silently run the child under the
    // default mode the caller was trying to replace.
    let mode = optional_tool_input_string(object, "mode")?;
    if let Some(mode) = mode.as_deref()
        && crate::permissions::PermissionMode::parse(mode).is_none()
    {
        bail!(
            "Agent mode must be default, acceptEdits, plan, bypassPermissions, dontAsk, or auto (got '{mode}')"
        );
    }
    Ok(AgentToolInput {
        description: description.to_owned(),
        prompt: prompt.to_owned(),
        subagent_type,
        model,
        model_tier,
        effort,
        run_in_background,
        name,
        team_name,
        mode,
        isolation,
        cwd,
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct SubagentUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_input_tokens: Option<u64>,
    pub cache_read_input_tokens: Option<u64>,
    pub web_search_requests: u64,
    pub web_fetch_requests: u64,
}

impl SubagentUsage {
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens
            + self.output_tokens
            + self.cache_creation_input_tokens.unwrap_or(0)
            + self.cache_read_input_tokens.unwrap_or(0)
    }

    pub fn add_assign(&mut self, usage: &Self) {
        self.input_tokens = self.input_tokens.saturating_add(usage.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(usage.output_tokens);
        self.cache_creation_input_tokens = match (
            self.cache_creation_input_tokens,
            usage.cache_creation_input_tokens,
        ) {
            (None, None) => None,
            (left, right) => Some(left.unwrap_or(0).saturating_add(right.unwrap_or(0))),
        };
        self.cache_read_input_tokens =
            match (self.cache_read_input_tokens, usage.cache_read_input_tokens) {
                (None, None) => None,
                (left, right) => Some(left.unwrap_or(0).saturating_add(right.unwrap_or(0))),
            };
        self.web_search_requests = self
            .web_search_requests
            .saturating_add(usage.web_search_requests);
        self.web_fetch_requests = self
            .web_fetch_requests
            .saturating_add(usage.web_fetch_requests);
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SubagentTextBlock {
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentStatus {
    Completed,
    AsyncLaunched,
}

/// The Agent tool's output, matching `agentToolResultSchema` plus the sync
/// `status`/`prompt` extension.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentToolResult {
    pub agent_id: String,
    pub agent_type: String,
    pub status: AgentStatus,
    pub prompt: String,
    pub content: Vec<SubagentTextBlock>,
    pub total_tool_use_count: u64,
    pub total_duration_ms: u64,
    pub total_tokens: u64,
    pub usage: SubagentUsage,
    /// Populated for `isolation: worktree` runs.
    pub worktree_path: Option<PathBuf>,
    pub worktree_branch: Option<String>,
    /// Path the parent can poll for background progress.
    pub output_file: Option<PathBuf>,
    pub can_read_output_file: bool,
}

impl AgentToolResult {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn to_json(&self) -> Value {
        let mut value = json!({
            "agentId": self.agent_id,
            "agentType": self.agent_type,
            "content": self.content.iter().map(|block| json!({"type":"text","text":block.text})).collect::<Vec<_>>(),
            "totalToolUseCount": self.total_tool_use_count,
            "totalDurationMs": self.total_duration_ms,
            "totalTokens": self.total_tokens,
            "usage": {
                "input_tokens": self.usage.input_tokens,
                "output_tokens": self.usage.output_tokens,
                "cache_creation_input_tokens": self.usage.cache_creation_input_tokens,
                "cache_read_input_tokens": self.usage.cache_read_input_tokens,
                "server_tool_use": {
                    "web_search_requests": self.usage.web_search_requests,
                    "web_fetch_requests": self.usage.web_fetch_requests,
                }
            }
        });
        let object = value.as_object_mut().expect("agent result is an object");
        match self.status {
            AgentStatus::Completed => {
                object.insert("status".into(), Value::String("completed".into()));
                object.insert("prompt".into(), Value::String(self.prompt.clone()));
            }
            AgentStatus::AsyncLaunched => {
                object.insert("status".into(), Value::String("async_launched".into()));
                object.insert("description".into(), Value::String(self.prompt.clone()));
                object.insert("prompt".into(), Value::String(self.prompt.clone()));
                object.insert(
                    "outputFile".into(),
                    Value::String(
                        self.output_file
                            .as_deref()
                            .map(|path| path.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                    ),
                );
                object.insert(
                    "canReadOutputFile".into(),
                    Value::Bool(self.can_read_output_file),
                );
            }
        }
        value
    }

    /// The `tool_result` text the parent sees, matching
    /// `mapToolResultToToolResultBlockParam`.
    pub fn tool_result_text(&self) -> String {
        if self.status == AgentStatus::AsyncLaunched {
            return format!(
                "Agent launched in the background.\nagentId: {}\noutputFile: {}\nUse TaskOutput with this agentId to check progress.",
                self.agent_id,
                self.output_file
                    .as_deref()
                    .map(|path| path.to_string_lossy().into_owned())
                    .unwrap_or_default()
            );
        }
        let mut text = if self.content.is_empty() {
            "(Subagent completed but returned no output.)".to_owned()
        } else {
            self.content
                .iter()
                .map(|block| block.text.clone())
                .collect::<Vec<_>>()
                .join("\n")
        };
        let worktree_info = match (&self.worktree_path, &self.worktree_branch) {
            (Some(path), Some(branch)) => format!(
                "\nworktreePath: {}\nworktreeBranch: {branch}",
                path.display()
            ),
            _ => String::new(),
        };
        // One-shot built-ins (Explore, Plan) are never continued, so the
        // agentId hint and usage block are dead weight.
        if ONE_SHOT_BUILTIN_AGENT_TYPES.contains(&self.agent_type.as_str())
            && worktree_info.is_empty()
        {
            return text;
        }
        text.push_str(&format!(
            "\nagentId: {} (use SendMessage with to: '{}' to continue this agent){}",
            self.agent_id, self.agent_id, worktree_info
        ));
        text.push_str(&format!(
            "\n<usage>total_tokens: {}\ntool_uses: {}\nduration_ms: {}</usage>",
            self.total_tokens, self.total_tool_use_count, self.total_duration_ms
        ));
        text
    }
}

/// Deterministic agent identifier in legacy's `a<16 hex>` shape.
pub fn create_agent_id(seed: u64) -> String {
    let mut state = seed ^ 0x9E37_79B9_7F4A_7C15;
    state ^= state >> 12;
    state ^= state << 25;
    state ^= state >> 27;
    let hex = format!("{:016x}", state.wrapping_mul(0x2545_F491_4F6C_DD1D));
    format!("a{hex}")
}

/// Allocate a fresh agent id. The process id and a process-global counter are
/// mixed in so two subagents in one session never share an id.
pub fn next_agent_id() -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nonce = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let seed = (std::process::id() as u64)
        .rotate_left(17)
        .wrapping_add(nonce.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    create_agent_id(seed)
}

// ---------------------------------------------------------------------------
// execution
// ---------------------------------------------------------------------------

/// Ownership of a child's eager instruction load. This is metadata, not prompt
/// text: an empty/excluded load is still authoritative and must not be retried
/// through an ambient settings chain. Lazy Read-triggered rules are independent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubagentInitialInstructions {
    /// The run's authoritative host should load its initial instruction files.
    Load,
    /// The definition opted out of eager instructions (`omitClaudeMd`).
    Omit,
    /// A compatibility caller already performed the eager load, possibly empty.
    Embedded,
}

/// Everything a subagent run needs, assembled by [`run_subagent`].
#[derive(Clone, Debug, PartialEq)]
pub struct SubagentRequest {
    pub agent_id: String,
    /// Parent session that owns this child run. Carried explicitly because the
    /// detached runner otherwise has no stable session key for lifecycle and
    /// diagnostics after the parent tool call returns.
    pub session_id: String,
    /// Parent Agent tool call id; the transcript row `record_transcript`
    /// registers, used by the TUI per-agent progress registry.
    pub parent_tool_use_id: Option<String>,
    pub agent_type: String,
    /// Trusted capability copied from the resolved definition. The runner
    /// checks it again after hooks and independently of permission policy.
    pub access_mode: SubagentAccessMode,
    pub system_prompt: String,
    /// Eager load ownership; never infer this from prompt text or file count.
    pub initial_instructions: SubagentInitialInstructions,
    /// Native and compatible introductions for a built-in role. A custom
    /// definition may use the same name or text and has no replacement.
    pub(crate) builtin_identity: Option<(&'static str, &'static str)>,
    pub prompt: String,
    pub tools: Vec<String>,
    pub model: Option<String>,
    /// Definitions and tool arguments can select a legacy tier. Runtime model
    /// overrides use the literal deployment even when migration is enabled.
    pub(crate) model_from_agent_selector: bool,
    /// A selected tier is resolved by the runner; `model` is then `None`.
    pub model_tier: Option<ModelTier>,
    pub effort: Option<String>,
    pub permission_mode: Option<String>,
    pub max_turns: Option<u32>,
    pub cwd: PathBuf,
    /// Context injected by `SubagentStart` hooks.
    pub additional_contexts: Vec<String>,
    pub initial_user_message: Option<String>,
    pub is_async: bool,
    pub background: bool,
    /// The parent session's own advertised tool names — the pool this request's
    /// [`tools`](Self::tools) were resolved against, verbatim from
    /// [`SubagentRunOptions::available_tools`].
    ///
    /// Legacy never needs to carry this: `resumeAgent.ts:162-164` and
    /// `AgentTool.tsx:577` both rebuild the child's pool with
    /// `assembleToolPool(...)`, the *same session-gated function* the parent used,
    /// so the child's ceiling is the parent's ceiling by construction. The Rust
    /// runner reaches definitions through a name lookup over the flat
    /// ungated table (`subagent_runner.rs::definitions_for`), so the gate that
    /// keeps a gated-off name out of the wire request lives in `tools` alone —
    /// which holds only for a request built by [`build_subagent_request`].
    ///
    /// Recording it here lets the runner re-check every name against the parent's
    /// ceiling, so a caller that hand-assembles `tools` (a resumed run, a test
    /// double, any future path that bypasses resolution) cannot hand the child a
    /// tool the parent itself was never given. `None` means "built without a
    /// recorded parent pool" and leaves the names as supplied.
    pub parent_advertised_tools: Option<Vec<String>>,
    /// The definition's `criticalSystemReminder_EXPERIMENTAL`
    /// (`loadAgentsDir.ts:121`), which `runAgent.ts:711-712` stamps onto the
    /// child's `ToolUseContext`. The child loop re-injects it after every tool
    /// batch (`attachments.ts:917-919`). `None` for every hand-assembled
    /// request: legacy's main thread and its `runForkedAgent` callers never set it.
    pub critical_system_reminder: Option<String>,
}

impl SubagentRequest {
    pub(crate) fn system_prompt_for_provider(&self, provider: crate::api::ProviderKind) -> String {
        if !provider.is_anthropic_messages()
            && let Some((native, compatible)) = self.builtin_identity
            && let Some(instructions) = self.system_prompt.strip_prefix(native)
        {
            return format!("{compatible}{instructions}");
        }
        self.system_prompt.clone()
    }
}

/// Keep the agent-owned identity first. The provider adapter recognizes only
/// that controlled prefix, so quoted identities in project instructions must
/// not be considered for replacement.
fn append_subagent_instructions(system_prompt: &str, instructions: &str) -> String {
    format!("{system_prompt}\n\n{instructions}")
}

/// The text block a subagent runner appends to its report when the loop stopped
/// because it reached its `max_turns` cap rather than because the model
/// finished.
///
/// The outcome type itself carries no truncation flag (adding one would change
/// every hand-built `SubagentOutcome`), so the marker is the parent-visible
/// signal: it lands in the Agent tool's result content, which is exactly what
/// the parent relays. Keeping the spelling in one constant lets the runner and
/// the parent-side consumers agree without matching free-form text.
pub const SUBAGENT_TRUNCATED_MARKER: &str = "[subagent truncated: max_turns reached]";

/// The text block a subagent runner appends when the loop stopped because it
/// reached a run BUDGET it could not continue past (today: the tool-call cap),
/// as opposed to the model finishing or the `max_turns` cap.
///
/// Same role as [`SUBAGENT_TRUNCATED_MARKER`] — the outcome type carries no
/// truncation flag — but a distinct spelling so a parent can tell "ran out of
/// turns" from "ran out of tool calls" without parsing the transcript.
pub const SUBAGENT_BUDGET_MARKER: &str = "[subagent truncated: run budget exhausted]";

/// What a subagent run produced. `content` is the report the parent relays.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct SubagentOutcome {
    pub content: Vec<SubagentTextBlock>,
    pub total_tool_use_count: u64,
    pub total_duration_ms: u64,
    pub usage: SubagentUsage,
    pub transcript_path: Option<PathBuf>,
    pub last_assistant_message: Option<String>,
}

/// The model-call boundary. The query loop and API client live in another
/// domain, so this module hands the fully assembled request to a runner.
pub trait SubagentRunner {
    /// The actual model and reasoning controls on the parent request that may spawn a child.
    fn set_parent_turn(
        &self,
        _model: String,
        _options: &crate::api::RichOptions,
        _effort_source: &'static str,
    ) {
    }

    /// Opt in only when the run's host owns the authoritative eager load,
    /// including the parent's settings chain. External runners keep the legacy
    /// system-prompt append unless they explicitly take over this responsibility.
    fn loads_initial_instructions(&self) -> bool {
        false
    }

    fn run(&self, request: &SubagentRequest) -> Result<SubagentOutcome>;

    /// Run a foreground child under the Agent tool call's cancellation token.
    fn run_with_cancel(
        &self,
        request: &SubagentRequest,
        cancel: &CancellationToken,
    ) -> Result<SubagentOutcome> {
        cancel.check()?;
        let outcome = self.run(request)?;
        cancel.check()?;
        Ok(outcome)
    }

    /// Run one forked-skill child with the skill's `allowed-tools` pre-granted.
    ///
    /// Legacy's forked-skill path never adds those tools to the child's pool;
    /// it unions them into the child's `alwaysAllowRules.command`
    /// (`createGetAppStateWithAllowedTools`, `forkedAgent.ts:147-171`), so the
    /// child's ordinary permission checks stop asking for exactly those tools.
    /// [`SubagentRunnerImpl`](crate::api::subagent_runner::SubagentRunnerImpl)
    /// overrides this with its policy seam; the default keeps
    /// [`run`](Self::run) for a runner that has none.
    fn run_with_grants(
        &self,
        request: &SubagentRequest,
        granted_tools: &[String],
    ) -> Result<SubagentOutcome> {
        let _ = granted_tools;
        self.run(request)
    }

    /// Run one forked child with its `allowed-tools` grants while observing
    /// cancellation from the parent tool turn.
    ///
    /// Runners with an in-flight cancellation mechanism should override this
    /// method. The default still honors cancellation before and after runners
    /// that only implement the synchronous grant boundary.
    fn run_with_grants_and_cancel(
        &self,
        request: &SubagentRequest,
        granted_tools: &[String],
        cancel: &CancellationToken,
    ) -> Result<SubagentOutcome> {
        cancel.check()?;
        let outcome = self.run_with_grants(request, granted_tools)?;
        cancel.check()?;
        Ok(outcome)
    }
}

/// Options that influence one subagent run beyond the tool input.
#[derive(Clone, Debug, Default)]
pub struct SubagentRunOptions {
    /// Parent Agent tool call id, threaded into [`SubagentRequest`].
    pub parent_tool_use_id: Option<String>,
    /// Tools the parent exposes; the agent's own list is resolved against it.
    pub available_tools: Vec<String>,
    /// Model override from the tool input, which wins over the definition.
    pub model_override: Option<String>,
    pub cwd: PathBuf,
    pub parent_session_id: String,
    pub parent_transcript_path: String,
    pub permission_mode: Option<String>,
    /// Forced background execution (`run_in_background` or `background: true`).
    pub background: bool,
    /// The parent's effective model (`getAgentModel`'s `parentModel`,
    /// `src/utils/model/agent.ts:38-51`). On Bedrock its cross-region prefix
    /// is inherited by a child model spec that carries none of its own.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub parent_model: Option<String>,
}

/// A subagent run that has been handed to a background task instead of
/// returning its report inline.
#[derive(Clone, Debug)]
pub struct BackgroundAgentHandle {
    pub agent_id: String,
    pub agent_type: String,
    pub description: String,
    pub prompt: String,
    pub output_file: PathBuf,
    pub request: SubagentRequest,
    /// The isolated tree [`request`](Self::request)`s `cwd` points into, when
    /// the run was created with `isolation: "worktree"`.
    ///
    /// Legacy creates the tree before `runAgent` and cleans it in the async
    /// task's completion path (`AgentTool.tsx:579-690`, `:976-1035`). The
    /// handle is how that tree reaches the executor that owns that path:
    /// [`SubagentRunnerImpl::spawn_background`](crate::api::subagent_runner::SubagentRunnerImpl::spawn_background)
    /// removes a clean tree, keeps a dirty or ahead one, and reports the kept
    /// path/branch in the terminal notification. `None` for every other run.
    pub worktree: Option<AgentWorktree>,
    /// The run's complete hook set: the caller's process hooks with the agent's
    /// own frontmatter hooks folded in under this run's `agent_id`
    /// (`run_hooks`, `runAgent.ts:557-575`). Legacy's background task keeps the
    /// `toolUseContext` it was launched with, so its tool calls fire the same
    /// hooks a foreground run's do; the handle is how that set reaches the
    /// detached executor.
    pub hooks: Option<crate::hooks::ProcessHooks>,
    /// The parent session facts this run's `SubagentStop` payload is built from
    /// (`createBaseHookInput`, `src/utils/hooks.ts:900-930`).
    ///
    /// Legacy reads them from process-global state at the moment the stop batch
    /// runs; a detached worker has no such state, so they travel on the handle.
    /// Both already exist on the `SubagentRunOptions` `run_subagent` holds —
    /// this is a copy, not a new fact. Without them the background path cannot
    /// fire `SubagentStop` at all, which is the divergence
    /// `docs/rust-parity-matrix.md` records.
    pub parent_session_id: String,
    pub parent_transcript_path: String,
}

/// Select the first model or tier from the input, options, definition, then
/// environment. Explicit `inherit` stops that search and uses the parent.
pub fn build_subagent_request(
    definition: &AgentDefinition,
    input: &AgentToolInput,
    options: &SubagentRunOptions,
    agent_id: &str,
) -> SubagentRequest {
    let is_async = options.background || definition.background || input.run_in_background;
    let resolved = resolve_agent_tools(definition, &options.available_tools, is_async);
    let (model, model_tier, model_from_agent_selector) =
        if input.model.is_some() || input.model_tier.is_some() {
            (input.model.clone(), input.model_tier, true)
        } else if let Some(model) = &options.model_override {
            (Some(model.clone()), None, false)
        } else if definition.model.is_some() || definition.model_tier.is_some() {
            (definition.model.clone(), definition.model_tier, true)
        } else {
            (
                env::var("CLAUDE_CODE_SUBAGENT_MODEL")
                    .ok()
                    .filter(|id| !id.trim().is_empty()),
                None,
                false,
            )
        };
    let model = model.filter(|id| !id.eq_ignore_ascii_case("inherit"));
    let cwd = input.cwd.clone().unwrap_or_else(|| options.cwd.clone());
    SubagentRequest {
        agent_id: agent_id.to_owned(),
        session_id: options.parent_session_id.clone(),
        parent_tool_use_id: options.parent_tool_use_id.clone(),
        agent_type: definition.agent_type.clone(),
        access_mode: definition.access_mode,
        system_prompt: definition.effective_system_prompt(),
        initial_instructions: if definition.omit_claude_md {
            SubagentInitialInstructions::Omit
        } else {
            SubagentInitialInstructions::Load
        },
        builtin_identity: match (definition.source, definition.agent_type.as_str()) {
            (AgentSource::BuiltIn, "general-purpose") => Some(GENERAL_PURPOSE_IDENTITY),
            (AgentSource::BuiltIn, "Explore") => Some(EXPLORE_IDENTITY),
            (AgentSource::BuiltIn, "Plan") => Some(PLAN_IDENTITY),
            _ => None,
        },
        prompt: input.prompt.clone(),
        tools: resolved.resolved_tools,
        model,
        model_tier,
        model_from_agent_selector,
        effort: input
            .effort
            .map(|level| level.as_str().to_owned())
            .or_else(|| definition.effort.clone()),
        permission_mode: if options
            .permission_mode
            .as_deref()
            .and_then(crate::permissions::PermissionMode::parse)
            .is_some_and(|mode| {
                matches!(
                    mode,
                    crate::permissions::PermissionMode::BypassPermissions
                        | crate::permissions::PermissionMode::AcceptEdits
                )
            }) {
            options.permission_mode.clone()
        } else {
            definition
                .permission_mode
                .clone()
                .or_else(|| options.permission_mode.clone())
        },
        max_turns: definition.max_turns,
        cwd,
        additional_contexts: Vec::new(),
        initial_user_message: definition.initial_prompt.clone(),
        is_async,
        background: is_async,
        parent_advertised_tools: Some(options.available_tools.clone()),
        // `runAgent.ts:711-712`: `criticalSystemReminder_EXPERIMENTAL:
        // agentDefinition.criticalSystemReminder_EXPERIMENTAL`.
        critical_system_reminder: definition.critical_system_reminder.clone(),
    }
}

// ---------------------------------------------------------------------------
// Bedrock region-prefix helpers — src/utils/model/bedrock.ts + agent.ts:59-68.
// Moved here from providers.rs (their original home) because that module is
// private to api.rs and the Agent/Skill model resolution below must reach
// them; providers.rs re-imports them for its own tests.
// ---------------------------------------------------------------------------

/// Cross-region inference profile prefixes for Bedrock
/// (`src/utils/model/bedrock.ts:189`).
const BEDROCK_REGION_PREFIXES: [&str; 4] = ["us", "eu", "apac", "global"];

/// Legacy `isFoundationModel` (`src/utils/model/bedrock.ts:181-183`).
pub fn bedrock_is_foundation_model(model_id: &str) -> bool {
    model_id.starts_with("anthropic.")
}

/// Legacy `extractModelIdFromArn` (`src/utils/model/bedrock.ts:199-208`).
pub fn bedrock_extract_model_id_from_arn(model_id: &str) -> &str {
    if !model_id.starts_with("arn:") {
        return model_id;
    }
    match model_id.rfind('/') {
        Some(idx) => &model_id[idx + 1..],
        None => model_id,
    }
}

/// Legacy `getBedrockRegionPrefix` (`src/utils/model/bedrock.ts:222-235`).
pub fn bedrock_region_prefix(model_id: &str) -> Option<&'static str> {
    let effective = bedrock_extract_model_id_from_arn(model_id);
    for prefix in BEDROCK_REGION_PREFIXES {
        if effective.starts_with(&format!("{prefix}.anthropic.")) {
            return Some(prefix);
        }
    }
    None
}

/// Legacy `applyBedrockRegionPrefix` (`src/utils/model/bedrock.ts:248-265`).
pub fn bedrock_apply_region_prefix(model_id: &str, prefix: &str) -> String {
    if let Some(existing) = bedrock_region_prefix(model_id) {
        return model_id.replacen(&format!("{existing}."), &format!("{prefix}."), 1);
    }
    if bedrock_is_foundation_model(model_id) {
        return format!("{prefix}.{model_id}");
    }
    model_id.to_owned()
}

/// Legacy `getAgentModel`'s parent-region inheritance
/// (`src/utils/model/agent.ts:59-68`): a subagent whose spec carries no
/// region prefix of its own inherits the parent's, so IAM-scoped
/// cross-region profiles stay in the same region. Only Bedrock participates;
/// for every other provider the model passes through unchanged.
pub fn bedrock_inherit_parent_region_prefix(
    resolved_model: &str,
    original_spec: &str,
    parent_region_prefix: Option<&str>,
    kind: crate::api::ProviderKind,
) -> String {
    if kind == crate::api::ProviderKind::Bedrock {
        if let Some(prefix) = parent_region_prefix {
            if bedrock_region_prefix(original_spec).is_none() {
                return bedrock_apply_region_prefix(resolved_model, prefix);
            }
        }
    }
    resolved_model.to_owned()
}

// ---------------------------------------------------------------------------
// `isolation: "worktree"` (`src/utils/worktree.ts`, `AgentTool.tsx:583-690`)
// ---------------------------------------------------------------------------

/// A worktree created for one agent run. Legacy's `createAgentWorktree` returns
/// the same five facts; `hook_based` is permanently false here because the
/// `WorktreeCreate`/`WorktreeRemove` hook plumbing is not ported.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentWorktree {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub head_commit: Option<String>,
    pub git_root: Option<PathBuf>,
    pub hook_based: bool,
}

/// `<repoRoot>/.claude/worktrees/<slug>` — `worktreesDir` + `worktreePathFor`
/// (`src/utils/worktree.ts:207-223`). The comments there still say
/// `.codeness/worktrees`; the code is `.claude/worktrees`, and the code is what a
/// later `EnterWorktree`/cleanup sweep reads.
pub fn agent_worktree_path(repo_root: &Path, slug: &str) -> PathBuf {
    repo_root.join(".claude").join("worktrees").join(slug)
}

/// `worktreeBranchName` (`:221`): nested slugs flatten to one branch segment.
pub fn agent_worktree_branch(slug: &str) -> String {
    format!("worktree-{}", slug.replace('/', "+"))
}

/// `AgentTool.tsx:579-583`'s `agent-${earlyAgentId.slice(0, 8)}` slug.
///
/// Legacy's id is `a<16 hex>`, so the slice is `a` + 7 hex and the slug is
/// `agent-a<7hex>`, which is exactly the ephemeral pattern the stale-worktree
/// sweep matches (`^agent-a[0-9a-f]{7}$`, `worktree.ts:1082`).
pub fn agent_worktree_slug(agent_id: &str) -> String {
    if agent_id.starts_with('a') && agent_id.len() == 17 {
        return format!("agent-{}", agent_id.chars().take(8).collect::<String>());
    }
    let hex = agent_id.strip_prefix("agent-").unwrap_or(agent_id);
    let short: String = hex.chars().take(7).collect();
    format!("agent-a{short}")
}

/// `validateWorktreeSlug` (`src/utils/worktree.ts:66-87`), byte-equal errors.
fn validate_worktree_slug(slug: &str) -> Result<()> {
    const MAX_WORKTREE_SLUG_LENGTH: usize = 64;
    if slug.len() > MAX_WORKTREE_SLUG_LENGTH {
        bail!(
            "Invalid worktree name: must be {MAX_WORKTREE_SLUG_LENGTH} characters or fewer (got {})",
            slug.len()
        );
    }
    for segment in slug.split('/') {
        if segment == "." || segment == ".." {
            bail!(
                "Invalid worktree name \"{slug}\": must not contain \".\" or \"..\" path segments"
            );
        }
        if segment.is_empty()
            || !segment
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        {
            bail!(
                "Invalid worktree name \"{slug}\": each \"/\"-separated segment must be non-empty and contain only letters, digits, dots, underscores, and dashes"
            );
        }
    }
    Ok(())
}

/// Strip the Windows verbatim prefix. Like `worktree_session::display_path`,
/// the workspace root arrives canonicalized (`\\?\C:\...`) and git cannot
/// create a directory it reads literally.
fn plain_path(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    #[cfg(windows)]
    {
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    PathBuf::from(text.as_ref())
}

fn git_output(args: &[&str], cwd: &Path) -> Result<std::process::Output> {
    Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "")
        .output()
        .with_context(|| format!("could not run git {}", args.join(" ")))
}

fn git_stdout(args: &[&str], cwd: &Path) -> Option<String> {
    let output = git_output(args, cwd).ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if text.is_empty() { None } else { Some(text) }
}

// `findGitRoot` / `findCanonicalGitRoot` (`src/utils/git.ts:27-210`) live in
// `git_state`; this module delegates instead of carrying its own copy. Agent
// worktrees of a session already running in a linked worktree must land in the
// main repository's `.claude/worktrees/` (where the cleanup sweep looks), so
// the worktree-aware canonical root — not the nearest `.git` — is required.

fn git_rev_parse_head(path: &Path) -> Option<String> {
    git_stdout(&["rev-parse", "HEAD"], path)
}

/// The base commit a new agent worktree branches from.
///
/// Legacy prefers `origin/<default>` and runs `git fetch` when that ref is
/// missing (`worktree.ts:268-331`). The fetch is a network operation, so this
/// port uses an already-present local `origin/HEAD` and otherwise falls back to
/// `HEAD` — which is also where legacy lands when the fetch fails offline.
fn agent_worktree_base(git_root: &Path) -> String {
    if let Some(branch) = git_stdout(
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
        git_root,
    ) && git_stdout(
        &["rev-parse", "--verify", &format!("{branch}^{{commit}}")],
        git_root,
    )
    .is_some()
    {
        return branch;
    }
    "HEAD".to_owned()
}

/// `createAgentWorktree` (`src/utils/worktree.ts:902-947`), git arm.
pub fn create_agent_worktree(cwd: &Path, slug: &str) -> Result<AgentWorktree> {
    validate_worktree_slug(slug)?;
    // `WorktreeCreate` hooks are settings-driven in legacy; that hook plumbing
    // is not ported, so the git path is the only reachable arm.
    let git_root = crate::git_state::find_canonical_git_root(cwd).with_context(|| {
        "Cannot create agent worktree: not in a git repository and no WorktreeCreate hooks are \
         configured. Configure WorktreeCreate/WorktreeRemove hooks in settings.json to use \
         worktree isolation with other VCS systems."
            .to_owned()
    })?;
    let git_root = plain_path(&git_root);
    let path = plain_path(&agent_worktree_path(&git_root, slug));
    let branch = agent_worktree_branch(slug);
    if path.join(".git").exists() {
        // Resume path: reuse the directory and its current HEAD.
        let head_commit = git_rev_parse_head(&path);
        return Ok(AgentWorktree {
            path,
            branch: Some(branch),
            head_commit,
            git_root: Some(git_root),
            hook_based: false,
        });
    }
    let parent = path
        .parent()
        .with_context(|| format!("worktree path has no parent: {}", path.display()))?;
    fs::create_dir_all(parent)
        .with_context(|| format!("could not create worktree directory {}", parent.display()))?;
    let base = agent_worktree_base(&git_root);
    let path_text = path.to_string_lossy().into_owned();
    // `-B` resets an orphan branch left behind by a removed directory, which is
    // what legacy's `addArgs.push('-B', worktreeBranch, worktreePath, base)`
    // relies on.
    let output = git_output(
        &["worktree", "add", "-B", &branch, &path_text, &base],
        &git_root,
    )?;
    if !output.status.success() {
        bail!(
            "Failed to create worktree: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let head_commit = git_rev_parse_head(&path);
    Ok(AgentWorktree {
        path,
        branch: Some(branch),
        head_commit,
        git_root: Some(git_root),
        hook_based: false,
    })
}

/// `hasWorktreeChanges` (`src/utils/worktree.ts:1144-1178`): dirty working
/// tree or commits after the creation head. Any git failure is "changed" — the
/// caller uses this to decide whether to delete, so it must fail closed.
pub fn agent_worktree_has_changes(worktree_path: &Path, head_commit: &str) -> bool {
    let Some(status) = git_output(&["status", "--porcelain"], worktree_path).ok() else {
        return true;
    };
    if !status.status.success() || !String::from_utf8_lossy(&status.stdout).trim().is_empty() {
        return true;
    }
    let range = format!("{head_commit}..HEAD");
    match git_output(&["rev-list", "--count", &range], worktree_path) {
        Ok(output) if output.status.success() => String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse::<u64>()
            .map_or(true, |count| count > 0),
        _ => true,
    }
}

/// `removeAgentWorktree` (`src/utils/worktree.ts:961-1020`), git arm: remove
/// the worktree from the main repository, then delete its temporary branch.
pub fn remove_agent_worktree(worktree: &AgentWorktree) -> bool {
    if worktree.hook_based {
        return false;
    }
    let Some(git_root) = &worktree.git_root else {
        return false;
    };
    let path_text = worktree.path.to_string_lossy().into_owned();
    let Ok(output) = git_output(&["worktree", "remove", "--force", &path_text], git_root) else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    if let Some(branch) = &worktree.branch {
        let _ = git_output(&["branch", "-D", branch], git_root);
    }
    true
}

/// `cleanupWorktreeIfNeeded` (`AgentTool.tsx:643-690`): a worktree with no
/// changes is removed; a dirty or ahead one is kept and reported. `None` means
/// removed (the caller reports no worktree); `Some` is the kept path/branch.
///
/// Legacy's `if (headCommit)` gate is reproduced: a missing creation head is
/// treated as "cannot prove it is clean", so the tree is kept.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn keep_or_remove_agent_worktree(
    worktree: &AgentWorktree,
) -> Option<(PathBuf, Option<String>)> {
    match cleanup_agent_worktree(worktree) {
        AgentWorktreeCleanup::Removed => None,
        AgentWorktreeCleanup::Kept { path, branch }
        | AgentWorktreeCleanup::RemovalFailed { path, branch, .. } => Some((path, branch)),
    }
}

/// Detailed result of applying the agent worktree cleanup rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentWorktreeCleanup {
    Removed,
    Kept {
        path: PathBuf,
        branch: Option<String>,
    },
    RemovalFailed {
        path: PathBuf,
        branch: Option<String>,
        message: String,
    },
}

/// Apply the cleanup rule without hiding a failed removal behind the same
/// "kept" representation used for intentionally dirty worktrees.
pub fn cleanup_agent_worktree(worktree: &AgentWorktree) -> AgentWorktreeCleanup {
    if let Some(head) = &worktree.head_commit
        && !agent_worktree_has_changes(&worktree.path, head)
    {
        if remove_agent_worktree(worktree) {
            return AgentWorktreeCleanup::Removed;
        }
        return AgentWorktreeCleanup::RemovalFailed {
            path: worktree.path.clone(),
            branch: worktree.branch.clone(),
            message: format!(
                "could not remove clean agent worktree {}",
                worktree.path.display()
            ),
        };
    }
    AgentWorktreeCleanup::Kept {
        path: worktree.path.clone(),
        branch: worktree.branch.clone(),
    }
}

fn cleanup_worktree_result(
    worktree: Option<&AgentWorktree>,
) -> Result<Option<(PathBuf, Option<String>)>> {
    let Some(worktree) = worktree else {
        return Ok(None);
    };
    match cleanup_agent_worktree(worktree) {
        AgentWorktreeCleanup::Removed => Ok(None),
        AgentWorktreeCleanup::Kept { path, branch } => Ok(Some((path, branch))),
        AgentWorktreeCleanup::RemovalFailed { message, .. } => {
            bail!("{message}")
        }
    }
}

fn log_failed_worktree_cleanup(worktree: Option<&AgentWorktree>) {
    if let Err(error) = cleanup_worktree_result(worktree) {
        crate::error_log::log_error(&format!(
            "Could not clean agent worktree after run failure: {error:#}"
        ));
    }
}

/// Release an agent worktree that was created but whose run never started or
/// whose synchronous path is returning an error.
///
/// `cleanup_agent_worktree` keeps dirty trees on purpose, so this only removes
/// a tree that is still provably clean. A removal failure is logged rather
/// than hidden behind the "kept because dirty" outcome.
pub fn cleanup_unspawned_agent_worktree(worktree: Option<&AgentWorktree>) {
    log_failed_worktree_cleanup(worktree);
}

/// Panic-safe owning guard for the worktree a foreground run created.
///
/// The normal path disarms the guard and applies [`cleanup_agent_worktree`]
/// itself so it can report a kept dirty tree. Every early return and an
/// unwinding panic drop the guard, which removes a clean tree instead of
/// leaking it. `Option` makes explicit cleanup and `Drop` idempotent.
struct PendingWorktreeCleanup {
    worktree: Option<AgentWorktree>,
}

impl PendingWorktreeCleanup {
    fn new(worktree: Option<&AgentWorktree>) -> Self {
        Self {
            worktree: worktree.cloned(),
        }
    }

    /// Apply the failure rule exactly once.
    fn cleanup(&mut self) {
        if let Some(worktree) = self.worktree.take() {
            log_failed_worktree_cleanup(Some(&worktree));
        }
    }

    /// The normal path took ownership of the worktree's keep/remove decision.
    fn disarm(&mut self) {
        self.worktree = None;
    }
}

impl Drop for PendingWorktreeCleanup {
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// Allocate the child id, build its request, and fire `SubagentStart`.
fn start_subagent(
    definition: &AgentDefinition,
    input: &AgentToolInput,
    options: &SubagentRunOptions,
    runner: &dyn SubagentRunner,
    hooks: Option<&crate::hooks::ProcessHooks>,
    agent_id: String,
    cancel: Option<&CancellationToken>,
) -> Result<(String, SubagentRequest)> {
    if let Some(cancel) = cancel {
        cancel.check()?;
    }
    if definition.agent_type == AGENT_TOOL_NAME || definition.agent_type == LEGACY_AGENT_TOOL_NAME {
        bail!("subagents cannot spawn other subagents");
    }
    let mut request = build_subagent_request(definition, input, options, &agent_id);
    prepare_subagent_instructions(definition, &mut request, runner);

    // SubagentStart hooks may add context before the agent's first turn.
    if let Some(hooks) = hooks
        && !hooks
            .commands_for(crate::hooks::HookEvent::SubagentStart)
            .is_empty()
    {
        // Legacy builds this with `createBaseHookInput` too, so `cwd` is
        // `getCwd()` — the parent session's directory, which is `options.cwd`
        // (the child may run in a worktree, but the hook base stays the
        // parent's). The runner's own session state completes whatever the
        // options left empty.
        let base = hooks.session_base(
            &crate::hooks::HookBaseInput::current_in(
                options.parent_session_id.clone(),
                Some(&options.cwd),
            )
            .transcript_path(options.parent_transcript_path.clone()),
        );
        let payload = crate::hooks::hook_input(
            crate::hooks::HookEvent::SubagentStart,
            &base,
            json!({"agent_id": agent_id, "agent_type": definition.agent_type}),
        );
        let result = run_subagent_lifecycle_hook(
            hooks,
            crate::hooks::HookEvent::SubagentStart,
            &payload,
            cancel,
        )?;
        request.additional_contexts = result.additional_contexts;
    }
    Ok((agent_id, request))
}

/// Local hosts load once after `for_run` has established the actual workspace.
/// Keep the old append for external runners/hosts that have not opted in.
fn prepare_subagent_instructions(
    definition: &AgentDefinition,
    request: &mut SubagentRequest,
    runner: &dyn SubagentRunner,
) {
    if runner.loads_initial_instructions()
        || request.initial_instructions != SubagentInitialInstructions::Load
    {
        return;
    }
    let Ok(instructions) = crate::tools::try_child_instruction_block(definition, &request.cwd)
    else {
        // Preserve Load: a later authoritative host must retry/report failure,
        // not treat a suppressed compatibility error as a successful empty load.
        return;
    };
    if let Some(instructions) = instructions {
        request.system_prompt = append_subagent_instructions(&request.system_prompt, &instructions);
    }
    // Even a successful empty load must not later be retried by an authoritative host.
    request.initial_instructions = SubagentInitialInstructions::Embedded;
}

/// Fire `SubagentStop` for a finished child and return the contexts it added.
fn stop_subagent(
    definition: &AgentDefinition,
    agent_id: &str,
    outcome: &SubagentOutcome,
    options: &SubagentRunOptions,
    hooks: Option<&crate::hooks::ProcessHooks>,
    cancel: Option<&CancellationToken>,
) -> Result<Vec<String>> {
    if let Some(cancel) = cancel {
        cancel.check()?;
    }
    let mut additional = Vec::new();
    if let Some(hooks) = hooks
        && !hooks
            .commands_for(crate::hooks::HookEvent::SubagentStop)
            .is_empty()
    {
        let base = hooks.session_base(
            &crate::hooks::HookBaseInput::current_in(
                options.parent_session_id.clone(),
                Some(&options.cwd),
            )
            .transcript_path(options.parent_transcript_path.clone()),
        );
        let payload = crate::hooks::hook_input(
            crate::hooks::HookEvent::SubagentStop,
            &base,
            json!({
                "stop_hook_active": false,
                "agent_id": agent_id,
                "agent_type": definition.agent_type,
                "agent_transcript_path": outcome
                    .transcript_path
                    .as_deref()
                    .map(|path| path.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                "last_assistant_message": outcome.last_assistant_message,
            }),
        );
        let result = run_subagent_lifecycle_hook(
            hooks,
            crate::hooks::HookEvent::SubagentStop,
            &payload,
            cancel,
        )?;
        additional = result.additional_contexts;
        if result.outcome == crate::hooks::HookRunOutcome::Blocking {
            bail!(
                "subagent stop hook blocked: {}",
                result
                    .blocking_error
                    .map(|error| error.blocking_error)
                    .unwrap_or_else(|| "blocked by hook".to_owned())
            );
        }
    }
    Ok(additional)
}

fn run_subagent_lifecycle_hook(
    hooks: &crate::hooks::ProcessHooks,
    event: crate::hooks::HookEvent,
    payload: &Value,
    cancel: Option<&CancellationToken>,
) -> Result<crate::hooks::HookRunResult> {
    let fallback = AtomicBool::new(false);
    let cancellation = cancel.map(RunCancellation::watch_token);
    let cancelled = cancellation
        .as_ref()
        .map_or(&fallback, |cancellation| cancellation.flag.as_ref());
    let result = hooks.run_result(
        event,
        payload,
        &crate::hooks::HookContext {
            cancelled,
            timeout: std::time::Duration::ZERO,
        },
    )?;
    if let Some(cancel) = cancel {
        cancel.check()?;
    }
    Ok(result)
}

/// `registerFrontmatterHooks(rootSetAppState, agentId, agentDefinition.hooks,
/// `agent '<type>'`, true)` — the agent half of the frontmatter-hook pipeline
/// (`runAgent.ts:557-575`).
///
/// Two legacy details live in [`crate::hooks::FrontmatterHookSource::agent`]:
/// the hooks are scoped to the RUN's `agent_id` (legacy passes the agent id
/// where the skill path passes the session id), and `is_agent = true` retargets
/// a `Stop` hook to `SubagentStop`, because a subagent triggers the latter
/// (`registerFrontmatterHooks.ts:37-45`). The registration itself is
/// [`crate::hooks::register_session_hooks`], the shared production entry point,
/// so a repeated registration stays idempotent.
///
/// `hooks` is the agent's frontmatter `hooks:` document. `None` is legacy's
/// `agentDefinition.hooks === undefined` — nothing to register — and a document
/// that fails to parse registers nothing too: legacy logs the error and keeps
/// the agent running (`registerFrontmatterHooks.ts:26-34`), and an agent must
/// never fail because of a hook block.
pub fn register_agent_frontmatter_hooks(
    store: &mut crate::hooks::SessionHooks,
    agent_id: &str,
    hooks: Option<&Value>,
) -> crate::hooks::SessionHookRegistration {
    let Some(value) = hooks else {
        return crate::hooks::SessionHookRegistration::default();
    };
    let Ok(matchers) = crate::hooks::frontmatter_matchers(value) else {
        return crate::hooks::SessionHookRegistration::default();
    };
    crate::hooks::register_session_hooks(
        store,
        Some(&crate::hooks::FrontmatterHookSource::agent(
            agent_id, &matchers,
        )),
        None,
    )
}
/// The run's own hook set: the caller's process hooks plus the frontmatter
/// hooks just registered under this run's `agent_id`.
///
/// Legacy needs no such bridge: `registerFrontmatterHooks` writes into
/// `rootSetAppState` (`runAgent.ts:557-575`) and every `execute*Hooks` call
/// reads `getSessionHooks` out of that same state at call time, so the
/// registered hook fires with no second step. [`crate::hooks::ProcessHooks`] is
/// the materialised equivalent here, so the store has to be folded into it
/// ([`crate::hooks::SessionHooks::apply_to`]) *before* the child's turn runs —
/// otherwise the registration is discarded with the local store and the
/// agent's own `Stop`/`SubagentStop` hook never fires.
fn run_hook_set(
    hooks: Option<&crate::hooks::ProcessHooks>,
    store: &crate::hooks::SessionHooks,
    agent_id: &str,
) -> crate::hooks::ProcessHooks {
    let mut run_hooks = hooks
        .cloned()
        .unwrap_or_else(crate::hooks::ProcessHooks::new);
    store.apply_to(agent_id, &mut run_hooks);
    run_hooks
}

/// Run one subagent: build the request, fire `SubagentStart`, delegate to the
/// runner, fire `SubagentStop`, and assemble the result the parent sees.
///
/// Mirrors `runAgent` + `AgentTool.call()` for the synchronous path. The
/// background path returns an [`BackgroundAgentHandle`] instead so the caller
/// can spawn it as a task.
///
/// `isolation: "worktree"` works on both paths: legacy creates the worktree
/// before the run (`AgentTool.tsx:579-590`) and cleans it when the run settles.
/// The synchronous settlement happens below; the asynchronous one happens in
/// [`SubagentRunnerImpl::spawn_background`](crate::api::subagent_runner::SubagentRunnerImpl::spawn_background),
/// which is why the background handle carries the [`AgentWorktree`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn run_subagent(
    definition: &AgentDefinition,
    input: &AgentToolInput,
    options: &SubagentRunOptions,
    runner: &dyn SubagentRunner,
    hooks: Option<&crate::hooks::ProcessHooks>,
) -> Result<Result<AgentToolResult, BackgroundAgentHandle>> {
    run_subagent_with_cancel(definition, input, options, runner, hooks, None)
}

pub fn run_subagent_with_cancel(
    definition: &AgentDefinition,
    input: &AgentToolInput,
    options: &SubagentRunOptions,
    runner: &dyn SubagentRunner,
    hooks: Option<&crate::hooks::ProcessHooks>,
    cancel: Option<&CancellationToken>,
) -> Result<Result<AgentToolResult, BackgroundAgentHandle>> {
    if let Some(cancel) = cancel {
        cancel.check()?;
    }
    // `AgentTool.tsx:579-590`: the id is allocated before the worktree because
    // the slug derives from it, then the tree is created before `runAgent`.
    let agent_id = next_agent_id();
    let mut input = input.clone();
    // `AgentTool.tsx:431`: an explicit argument overrides the agent
    // definition's own `isolation:` frontmatter field.
    let isolation = input.isolation.or(definition.isolation);
    if isolation == Some(IsolationMode::Remote) {
        bail!(
            "Agent isolation \"remote\" is not available in this build: the CCR agent path is not ported."
        );
    }
    let worktree = if isolation == Some(IsolationMode::Worktree) {
        Some(create_agent_worktree(
            &options.cwd,
            &agent_worktree_slug(&agent_id),
        )?)
    } else {
        None
    };
    if let Some(worktree) = &worktree {
        // `cwdOverridePath = cwd ?? worktreeInfo?.worktreePath`
        // (`AgentTool.tsx:640`); the schema already rejects `cwd` together
        // with `isolation`.
        input.cwd = Some(worktree.path.clone());
    }
    // Every exit below that does not hand the tree to a background handle or
    // the normal sync cleanup runs this guard, including a panicking runner.
    let mut pending_worktree = PendingWorktreeCleanup::new(worktree.as_ref());
    let (agent_id, request) =
        match start_subagent(definition, &input, options, runner, hooks, agent_id, cancel) {
            Ok(pair) => pair,
            Err(error) => {
                // `runAgent`'s failure path is inside the try whose finally calls
                // `cleanupWorktreeIfNeeded` (`AgentTool.tsx:1198-1201`), so a
                // `SubagentStart` hook error must not leave the tree behind.
                pending_worktree.cleanup();
                return Err(error);
            }
        };
    // `runAgent.ts:557-575`: the agent's own frontmatter hooks become session
    // hooks under THIS run's agent id, right after the id exists and
    // `SubagentStart` has run. The document is the definition's own
    // `hooks:` frontmatter, which both parsers fill and the plugin trust
    // boundary keeps empty for [`AgentSource::Plugin`] definitions. The store
    // is the run's own, so `clearSessionHooks(rootSetAppState, agentId)`
    // (`:816-822`) is served by the drop on every exit path, with an explicit
    // clear below.
    let agent_hooks_document: Option<&Value> = definition.hooks.as_ref();
    let mut session_hooks = crate::hooks::SessionHooks::new();
    register_agent_frontmatter_hooks(&mut session_hooks, &agent_id, agent_hooks_document);
    // The registration above only fills that store; the run fires through its
    // own [`crate::hooks::ProcessHooks`], so the two are bridged before the
    // turn starts. This is the step that makes the agent's `Stop` hook
    // (retargeted to `SubagentStop`) reach the run at all.
    let run_hooks = run_hook_set(hooks, &session_hooks, &agent_id);

    if request.is_async {
        if let Some(cancel) = cancel
            && let Err(error) = cancel.check()
        {
            pending_worktree.cleanup();
            return Err(error);
        }
        let output_file = std::env::temp_dir()
            .join("codeness-agent-output")
            .join(format!("{agent_id}.json"));
        // The handle owns the tree from here; its (background) executor applies
        // the keep/remove rule when the run settles.
        pending_worktree.disarm();
        return Ok(Err(BackgroundAgentHandle {
            agent_id,
            agent_type: definition.agent_type.clone(),
            description: input.description.clone(),
            prompt: input.prompt.clone(),
            output_file,
            request,
            worktree,
            // `run_hooks` above already folded this run's frontmatter hooks
            // into the caller's set; the async arm returns before the sync
            // path's own `stop_subagent` use, so moving it here is safe.
            hooks: Some(run_hooks),
            // The stop batch's base input. Legacy reads both from process
            // globals when the child's exit path runs (`runAgent.ts:816-822`);
            // this port has to carry them to the detached worker.
            parent_session_id: options.parent_session_id.clone(),
            parent_transcript_path: options.parent_transcript_path.clone(),
        }));
    }

    let started = std::time::Instant::now();
    let run = match cancel {
        Some(cancel) => runner.run_with_cancel(&request, cancel),
        None => runner.run(&request),
    };
    let outcome = match run {
        Ok(outcome) => outcome,
        Err(error) => {
            // `cleanupWorktreeIfNeeded` runs on the error/abort path too
            // (`AgentTool.tsx:1198-1201`).
            pending_worktree.cleanup();
            return Err(error);
        }
    };
    // The trait's default `run_with_cancel` checks the token after the run; the
    // production runner does not, so an abort that lands after the final model
    // reply must still win over the report the parent would otherwise receive.
    if let Some(cancel) = cancel
        && let Err(error) = cancel.check()
    {
        pending_worktree.cleanup();
        return Err(error);
    }
    let duration_ms = started.elapsed().as_millis() as u64;
    // A post-run hook or worktree-cleanup failure must not throw away a report
    // the child already produced. Keep the outcome and append the problem as a
    // warning, matching the background path.
    let mut warnings: Vec<String> = Vec::new();
    let additional = match stop_subagent(
        definition,
        &agent_id,
        &outcome,
        options,
        Some(&run_hooks),
        cancel,
    ) {
        Ok(additional) => additional,
        Err(error) => {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                // A cancellation during `SubagentStop` is an abort, not a hook
                // failure to append as a warning to a successful report.
                pending_worktree.cleanup();
                return Err(error);
            }
            warnings.push(format!("subagent stop hook failed: {error:#}"));
            Vec::new()
        }
    };
    // `clearSessionHooks(rootSetAppState, agentId)` (`runAgent.ts:816-822`): the
    // run's session hooks end with the run. The early returns above take the
    // same path by dropping the container.
    session_hooks.clear_session_hooks(&agent_id);
    // Exactly one keep/remove decision runs on the normal path; the early
    // cleanup above only fires when the run is returning an error.
    pending_worktree.disarm();
    let kept = match cleanup_worktree_result(worktree.as_ref()) {
        Ok(kept) => kept,
        Err(error) => {
            warnings.push(format!("worktree cleanup failed: {error:#}"));
            None
        }
    };

    let mut content = outcome.content;
    for context in additional {
        content.push(SubagentTextBlock { text: context });
    }
    for warning in warnings {
        content.push(SubagentTextBlock {
            text: format!("Warning: {warning}"),
        });
    }
    let result = AgentToolResult {
        agent_id,
        agent_type: definition.agent_type.clone(),
        status: AgentStatus::Completed,
        prompt: input.prompt.clone(),
        content,
        total_tool_use_count: outcome.total_tool_use_count,
        total_duration_ms: outcome.total_duration_ms.max(duration_ms),
        total_tokens: outcome.usage.total_tokens(),
        usage: outcome.usage,
        worktree_path: kept.as_ref().map(|(path, _)| path.clone()),
        worktree_branch: kept.as_ref().and_then(|(_, branch)| branch.clone()),
        output_file: outcome.transcript_path,
        can_read_output_file: false,
    };
    Ok(Ok(result))
}

/// What a forked skill's child run produced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForkedSubagentOutcome {
    /// `createAgentId()` — the `agentId` the Skill tool reports.
    pub agent_id: String,
    /// `extractResultText(agentMessages, 'Skill execution completed')`: the
    /// last assistant message's text, or that default when the child said
    /// nothing.
    pub result: String,
}

/// Run the child agent for a `context: fork` skill.
///
/// Legacy's `executeForkedSkill` (`SkillTool.ts:122-289`) calls `runAgent`
/// directly rather than going through `AgentTool.call()`: the run is always
/// synchronous (`isAsync: false`, `:231`) even when the chosen definition
/// declares `background: true`, the skill's `allowed-tools` are pre-granted to
/// the child (`prepareForkedCommandContext` -> `createGetAppStateWithAllowedTools`,
/// `forkedAgent.ts:191-232`), and the reported text is `extractResultText`
/// (`:264-267`) instead of the Agent tool's `tool_result_text` with its
/// agentId/usage footer.
pub fn run_forked_subagent(
    definition: &AgentDefinition,
    description: &str,
    prompt: &str,
    model: Option<String>,
    granted_tools: &[String],
    options: &SubagentRunOptions,
    runner: &dyn SubagentRunner,
    hooks: Option<&crate::hooks::ProcessHooks>,
) -> Result<ForkedSubagentOutcome> {
    run_forked_subagent_with_cancel(
        definition,
        description,
        prompt,
        model,
        granted_tools,
        options,
        runner,
        hooks,
        None,
    )
}

/// Like [`run_forked_subagent`], while linking the child run to the current
/// parent's tool-turn cancellation source.
pub fn run_forked_subagent_with_cancel(
    definition: &AgentDefinition,
    description: &str,
    prompt: &str,
    model: Option<String>,
    granted_tools: &[String],
    options: &SubagentRunOptions,
    runner: &dyn SubagentRunner,
    hooks: Option<&crate::hooks::ProcessHooks>,
    cancel: Option<&CancellationToken>,
) -> Result<ForkedSubagentOutcome> {
    // `prepareForkedCommandContext` (`forkedAgent.ts:191-232`): the caller has
    // already expanded `getPromptForCommand`, so the content arrives whole; the
    // helper still owns the agent lookup, the `allowed-tools` parse and the
    // permission grant.
    let prepared = prepare_forked_command_context(
        ForkedCommand {
            agent: Some(&definition.agent_type),
            allowed_tools: granted_tools,
        },
        prompt.to_owned(),
        std::slice::from_ref(definition),
        &ForkPermissionContext {
            permission_mode: options.permission_mode.clone(),
            ..ForkPermissionContext::default()
        },
    )?;

    // `build_subagent_request` promotes a definition-level `background` to an
    // asynchronous run, but the legacy fork has no such promotion: its direct
    // `runAgent` call passes `isAsync: false`.
    let mut definition = prepared.base_agent.clone();
    definition.background = false;
    let input = AgentToolInput {
        description: description.to_owned(),
        prompt: prompt.to_owned(),
        subagent_type: Some(definition.agent_type.clone()),
        model,
        model_tier: None,
        effort: None,
        run_in_background: false,
        name: None,
        team_name: None,
        mode: None,
        isolation: None,
        cwd: None,
    };
    let (agent_id, base_request) = start_subagent(
        &definition,
        &input,
        options,
        runner,
        hooks,
        next_agent_id(),
        None,
    )?;
    if base_request.is_async {
        bail!("forked skill execution must be synchronous");
    }
    // The forked-skill child is a `runAgent` too (`SkillTool.ts:122-289`), so its
    // definition's frontmatter hooks register under its own agent id exactly as
    // the inline path below does; the document comes from the same field.
    let forked_hooks_document: Option<&Value> = definition.hooks.as_ref();
    let mut session_hooks = crate::hooks::SessionHooks::new();
    register_agent_frontmatter_hooks(&mut session_hooks, &agent_id, forked_hooks_document);
    // The registration only fills the run's store; fold it into the hook set
    // the fork fires through, exactly as the inline path does above.
    let run_hooks = run_hook_set(hooks, &session_hooks, &agent_id);

    // `runAgent` builds the child's cache-safe params from the request it just
    // assembled. The tool set and system prompt are the ones the child will
    // send, and `parent_advertised_tools` keeps the parent's ceiling for the
    // runner's re-check. The permission mode is the request's resolved one
    // (definition mode may beat the parent's ordinary mode), while the grant
    // list stays the prepared `alwaysAllowRules.command`.
    let mut permission_context = prepared.modified_get_app_state.clone();
    permission_context.permission_mode = base_request.permission_mode.clone();
    let tool_use_context = ForkToolUseContext {
        tools: base_request.tools.clone(),
        model: base_request.model.clone(),
        permission_context,
        parent_advertised_tools: Some(options.available_tools.clone()),
        cwd: base_request.cwd.clone(),
        messages: prepared.prompt_messages.clone(),
        ..ForkToolUseContext::default()
    };
    let cache_safe_params = create_cache_safe_params(&ForkContext {
        system_prompt: base_request.system_prompt.clone(),
        user_context: BTreeMap::new(),
        system_context: BTreeMap::new(),
        tool_use_context,
        // `runAgent`'s `forkContextMessages` for a forked skill are its
        // prompt messages (`runAgent.ts:700-720`); there is no parent history.
        messages: prepared.prompt_messages.clone(),
    });
    // The context must keep the id the hooks and transcript already use, not
    // allocate a second one.
    let overrides = SubagentContextOverrides {
        agent_id: Some(agent_id.clone()),
        agent_type: Some(definition.agent_type.clone()),
        ..SubagentContextOverrides::default()
    };
    let max_turns = base_request.max_turns;
    let result = run_forked_agent(&ForkedAgentParams {
        prompt_messages: prepared.prompt_messages,
        cache_safe_params,
        query_source: "agent:custom".to_owned(),
        fork_label: "skill".to_owned(),
        overrides: Some(overrides),
        max_turns,
        base_request,
        granted_tools: prepared.allowed_tools,
        runner,
        cancel,
    })?;

    stop_subagent(
        &definition,
        &agent_id,
        &result.outcome,
        options,
        Some(&run_hooks),
        None,
    )?;
    // Same teardown as the inline path: the child's hooks live for its run only.
    session_hooks.clear_session_hooks(&agent_id);
    let result = extract_result_text(&result.messages, "Skill execution completed");
    Ok(ForkedSubagentOutcome { agent_id, result })
}

// ---------------------------------------------------------------------------
// forked agents — src/utils/forkedAgent.ts
// ---------------------------------------------------------------------------

/// `createChildAbortController` (`src/utils/abortController.ts`): the child
/// observes its own abort **and** the parent's, while aborting the child never
/// reaches the parent.
///
/// Rust's model-call boundary takes no per-run controller — the runner's
/// cancellation is the session probe — so the fork entry checks this before and
/// after the runner call. In-run cancellation therefore remains unreachable and
/// is recorded here rather than wired to a request field that does not exist.
#[derive(Clone, Debug)]
pub struct ForkAbortController {
    state: Arc<ForkAbortState>,
}

#[derive(Debug)]
struct ForkAbortState {
    aborted: AtomicBool,
    reason: Mutex<Option<String>>,
    parent: Option<Arc<ForkAbortState>>,
}

impl ForkAbortController {
    pub fn new() -> Self {
        Self {
            state: Arc::new(ForkAbortState {
                aborted: AtomicBool::new(false),
                reason: Mutex::new(None),
                parent: None,
            }),
        }
    }

    pub fn child_of(parent: &Self) -> Self {
        Self {
            state: Arc::new(ForkAbortState {
                aborted: AtomicBool::new(false),
                reason: Mutex::new(None),
                parent: Some(parent.state.clone()),
            }),
        }
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn abort(&self) {
        self.abort_with_reason("the parent run was aborted");
    }

    pub fn abort_with_reason(&self, reason: impl Into<String>) {
        self.state.aborted.store(true, Ordering::SeqCst);
        *self
            .state
            .reason
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(reason.into());
    }

    pub fn is_aborted(&self) -> bool {
        Self::state_aborted(&self.state)
    }

    pub fn reason(&self) -> Option<String> {
        Self::state_reason(&self.state)
    }

    pub fn check(&self) -> Result<()> {
        if let Some(reason) = self.reason() {
            bail!("forked agent aborted: {reason}");
        }
        if self.is_aborted() {
            bail!("forked agent aborted");
        }
        Ok(())
    }

    fn state_aborted(state: &Arc<ForkAbortState>) -> bool {
        state.aborted.load(Ordering::SeqCst)
            || state.parent.as_ref().is_some_and(Self::state_aborted)
    }

    fn state_reason(state: &Arc<ForkAbortState>) -> Option<String> {
        state
            .reason
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .or_else(|| state.parent.as_ref().and_then(Self::state_reason))
    }
}

impl Default for ForkAbortController {
    fn default() -> Self {
        Self::new()
    }
}

/// The query-depth half of `queryTracking` (`forkedAgent.ts:451-455`). Legacy
/// starts a fresh chain per subagent and increments the parent's depth; a root
/// context has depth `-1`, so its first child is depth `0`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForkQueryTracking {
    pub chain_id: String,
    pub depth: i64,
}

impl ForkQueryTracking {
    pub fn root() -> Self {
        Self {
            chain_id: next_fork_chain_id(),
            depth: -1,
        }
    }

    pub fn child_of(parent: &Self) -> Self {
        Self {
            chain_id: next_fork_chain_id(),
            depth: parent.depth.saturating_add(1),
        }
    }
}

impl Default for ForkQueryTracking {
    fn default() -> Self {
        Self::root()
    }
}

fn next_fork_chain_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nonce = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("chain-{:x}-{nonce:x}", std::process::id())
}

/// The `toolPermissionContext` slice `createGetAppStateWithAllowedTools` edits.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ForkPermissionContext {
    /// `alwaysAllowRules.command` — tool specs pre-approved for the child.
    pub always_allow_rules: Vec<String>,
    pub permission_mode: Option<String>,
    pub should_avoid_permission_prompts: bool,
}

/// `createGetAppStateWithAllowedTools` (`forkedAgent.ts:147-171`): union the
/// skill's tools into the child's `alwaysAllowRules.command`. When there are no
/// grants, legacy returns the base getter untouched; the value clone below has
/// the same observable effect.
pub fn create_get_app_state_with_allowed_tools(
    base: &ForkPermissionContext,
    allowed_tools: &[String],
) -> ForkPermissionContext {
    if allowed_tools.is_empty() {
        return base.clone();
    }
    let mut state = base.clone();
    for tool in allowed_tools {
        if !state.always_allow_rules.contains(tool) {
            state.always_allow_rules.push(tool.clone());
        }
    }
    state
}

/// `parseToolListFromCLI` (`permissionSetup.ts:813-878`): split comma-separated
/// tool specs, but keep commas inside parentheses (for example
/// `Bash(git status,git log)`).
pub fn parse_tool_list_from_cli(tools: &[String]) -> Vec<String> {
    let mut result = Vec::new();
    for tool_string in tools {
        if tool_string.is_empty() {
            continue;
        }
        let mut current = String::new();
        let mut in_parens = false;
        for character in tool_string.chars() {
            match character {
                '(' => {
                    in_parens = true;
                    current.push(character);
                }
                ')' => {
                    in_parens = false;
                    current.push(character);
                }
                ',' if !in_parens => {
                    let trimmed = current.trim();
                    if !trimmed.is_empty() {
                        result.push(trimmed.to_owned());
                    }
                    current.clear();
                }
                _ => current.push(character),
            }
        }
        let trimmed = current.trim();
        if !trimmed.is_empty() {
            result.push(trimmed.to_owned());
        }
    }
    result
}

/// The `ToolUseContext` state a fork shares with, or isolates from, its parent.
///
/// This is the slice of the legacy context that affects the request prefix and
/// the child's mutation safety. Fields with no Rust representation (UI
/// callbacks, attribution, MCP clients, hooks, file-reading limits) are not
/// copied into this type; the run entry owns the session facts it needs through
/// [`SubagentRequest`].
#[derive(Debug)]
pub struct ForkToolUseContext {
    /// The tool names the child will advertise. For a true cache-sharing fork
    /// this is the parent's pool verbatim; for a forked skill it is the child's
    /// resolved pool.
    pub tools: Vec<String>,
    /// `options.mainLoopModel` — part of the cache key.
    pub model: Option<String>,
    pub read_file_state: FileStateCache,
    pub permission_context: ForkPermissionContext,
    pub abort_controller: ForkAbortController,
    pub content_replacement_state: Option<ContentReplacementState>,
    /// `context.messages`, the parent message snapshot.
    pub messages: Vec<RichMessage>,
    /// The parent's advertised pool, used for the runner's ceiling re-check.
    pub parent_advertised_tools: Option<Vec<String>>,
    pub cwd: PathBuf,
    pub query_tracking: ForkQueryTracking,
}

impl Clone for ForkToolUseContext {
    fn clone(&self) -> Self {
        Self {
            tools: self.tools.clone(),
            model: self.model.clone(),
            read_file_state: self.read_file_state.clone(),
            permission_context: self.permission_context.clone(),
            abort_controller: self.abort_controller.clone(),
            content_replacement_state: self
                .content_replacement_state
                .as_ref()
                .map(clone_content_replacement_state),
            messages: self.messages.clone(),
            parent_advertised_tools: self.parent_advertised_tools.clone(),
            cwd: self.cwd.clone(),
            query_tracking: self.query_tracking.clone(),
        }
    }
}

impl Default for ForkToolUseContext {
    fn default() -> Self {
        Self {
            tools: Vec::new(),
            model: None,
            read_file_state: FileStateCache::new(),
            permission_context: ForkPermissionContext::default(),
            abort_controller: ForkAbortController::new(),
            content_replacement_state: None,
            messages: Vec::new(),
            parent_advertised_tools: None,
            cwd: PathBuf::new(),
            query_tracking: ForkQueryTracking::root(),
        }
    }
}

/// `CacheSafeParams` (`forkedAgent.ts:57-68`): the request fields that must be
/// identical between parent and fork to share a prompt-cache prefix.
///
/// The system-context merge and the inherited tool/model set are applied to the
/// child request by [`run_forked_agent`]. `forkContextMessages` cannot be sent
/// through [`SubagentRequest`] — the runner starts a fresh conversation — so the
/// prefix is assembled and asserted here but the history half is recorded as
/// unreachable in this build.
#[derive(Debug)]
pub struct CacheSafeParams {
    pub system_prompt: String,
    /// Prepended to messages as a meta user turn, matching `prependUserContext`.
    pub user_context: BTreeMap<String, String>,
    /// Appended to the system prompt, matching `appendSystemContext`.
    pub system_context: BTreeMap<String, String>,
    pub tool_use_context: ForkToolUseContext,
    pub fork_context_messages: Vec<RichMessage>,
}

impl Clone for CacheSafeParams {
    fn clone(&self) -> Self {
        Self {
            system_prompt: self.system_prompt.clone(),
            user_context: self.user_context.clone(),
            system_context: self.system_context.clone(),
            tool_use_context: self.tool_use_context.clone(),
            fork_context_messages: self.fork_context_messages.clone(),
        }
    }
}

impl CacheSafeParams {
    /// `appendSystemContext` (`utils/api.ts:437-447`), joined the way
    /// `claude.ts:1496` joins the system prompt blocks.
    pub fn system_prompt_with_context(&self) -> String {
        let context = self
            .system_context
            .iter()
            .map(|(key, value)| format!("{key}: {value}"))
            .collect::<Vec<_>>()
            .join("\n");
        match (self.system_prompt.is_empty(), context.is_empty()) {
            (true, true) => String::new(),
            (true, false) => context,
            (false, true) => self.system_prompt.clone(),
            (false, false) => format!("{}\n\n{context}", self.system_prompt),
        }
    }

    /// `[...forkContextMessages, ...promptMessages]` (`forkedAgent.ts:524`).
    pub fn initial_messages(&self, prompt_messages: &[RichMessage]) -> Vec<RichMessage> {
        let mut messages = self.fork_context_messages.clone();
        messages.extend_from_slice(prompt_messages);
        messages
    }

    /// The request prefix `query()` would send: `prependUserContext`
    /// (`utils/api.ts:449-474`) inserts one `isMeta` user turn before the fork
    /// context. The runner has no history field, so this is asserted rather
    /// than sent; [`initial_messages`](Self::initial_messages) is the
    /// transcript-side boundary.
    #[allow(dead_code)]
    pub fn request_messages(&self, prompt_messages: &[RichMessage]) -> Vec<RichMessage> {
        let mut messages = self.initial_messages(prompt_messages);
        if self.user_context.is_empty() {
            return messages;
        }
        let entries = self
            .user_context
            .iter()
            .map(|(key, value)| format!("# {key}\n{value}"))
            .collect::<Vec<_>>()
            .join("\n");
        let text = format!(
            "<system-reminder>\nAs you answer the user's questions, you can use the following context:\n{entries}\n\n      IMPORTANT: this context may or may not be relevant to your tasks. You should not respond to this context unless it is highly relevant to your task.\n</system-reminder>\n"
        );
        messages.insert(0, RichMessage::meta_user(text));
        messages
    }
}

/// `REPLHookContext`'s five cache-safe fields, supplied by a post-sampling
/// caller. This build has no caller that can produce one (the stop-hook seam is
/// outside this module), so the constructor exists for the fork entry and its
/// tests rather than being wired to a second, invented producer.
#[derive(Debug)]
pub struct ForkContext {
    pub system_prompt: String,
    pub user_context: BTreeMap<String, String>,
    pub system_context: BTreeMap<String, String>,
    pub tool_use_context: ForkToolUseContext,
    pub messages: Vec<RichMessage>,
}

/// `createCacheSafeParams` (`forkedAgent.ts:131-141`).
pub fn create_cache_safe_params(context: &ForkContext) -> CacheSafeParams {
    CacheSafeParams {
        system_prompt: context.system_prompt.clone(),
        user_context: context.user_context.clone(),
        system_context: context.system_context.clone(),
        tool_use_context: context.tool_use_context.clone(),
        fork_context_messages: context.messages.clone(),
    }
}

static LAST_CACHE_SAFE_PARAMS: Mutex<Option<CacheSafeParams>> = Mutex::new(None);

/// `saveCacheSafeParams` (`forkedAgent.ts:75-77`). The legacy writer is
/// `handleStopHooks` (`stopHooks.ts:97`) and the readers are the post-turn
/// forks (`/btw`, summaries, dream). None of those seams is ported, so this slot
/// has no production producer in this build; it is kept because the fork
/// context type is meaningless without the slot it is cached in, and the
/// round-trip is pinned by a test.
#[allow(dead_code)]
pub fn save_cache_safe_params(params: Option<CacheSafeParams>) {
    *LAST_CACHE_SAFE_PARAMS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = params;
}

/// `getLastCacheSafeParams` (`forkedAgent.ts:79-81`).
#[allow(dead_code)]
pub fn last_cache_safe_params() -> Option<CacheSafeParams> {
    LAST_CACHE_SAFE_PARAMS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// `SubagentContextOverrides` (`forkedAgent.ts:260-304`).
#[derive(Debug, Default)]
pub struct SubagentContextOverrides {
    pub tools: Option<Vec<String>>,
    pub agent_id: Option<String>,
    pub agent_type: Option<String>,
    pub messages: Option<Vec<RichMessage>>,
    pub read_file_state: Option<FileStateCache>,
    pub abort_controller: Option<ForkAbortController>,
    pub get_app_state: Option<ForkPermissionContext>,
    pub share_set_app_state: bool,
    pub share_set_response_length: bool,
    pub share_abort_controller: bool,
    pub critical_system_reminder_experimental: Option<String>,
    pub require_can_use_tool: Option<bool>,
    pub content_replacement_state: Option<ContentReplacementState>,
}

/// Whether a mutation callback writes to the parent's store or an isolated
/// no-op. Legacy's no-op callbacks become isolated targets here, which is what
/// makes the isolation assertable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MutationTarget {
    #[default]
    Isolated,
    Shared,
}

/// The isolated child context `createSubagentContext` returns.
///
/// Fields without a reader in this build's run path (fresh trigger sets,
/// tool-decision state, UI-callback flags) exist because they are the mutable
/// state the isolation is *for*; the fork-context tests read them to prove the
/// child cannot reach the parent. They are annotated on the type rather than
/// deleted so the mapping to `ToolUseContext` stays legible.
#[allow(dead_code)]
#[derive(Debug)]
pub struct SubagentContext {
    pub read_file_state: FileStateCache,
    pub nested_memory_attachment_triggers: HashSet<String>,
    pub loaded_nested_memory_paths: HashSet<String>,
    pub dynamic_skill_dir_triggers: HashSet<String>,
    pub discovered_skill_names: HashSet<String>,
    pub tool_decisions: Option<()>,
    pub content_replacement_state: Option<ContentReplacementState>,
    pub abort_controller: ForkAbortController,
    pub app_state: ForkPermissionContext,
    pub set_app_state: MutationTarget,
    pub set_app_state_for_tasks: MutationTarget,
    pub local_denial_tracking: bool,
    pub set_in_progress_tool_use_ids: MutationTarget,
    pub set_response_length: MutationTarget,
    pub push_api_metrics_entry: bool,
    pub update_file_history_state: MutationTarget,
    pub update_attribution_state: MutationTarget,
    pub ui_callbacks_enabled: bool,
    pub options_tools: Vec<String>,
    pub model: Option<String>,
    pub parent_advertised_tools: Option<Vec<String>>,
    pub messages: Vec<RichMessage>,
    pub agent_id: String,
    pub agent_type: Option<String>,
    pub query_tracking: ForkQueryTracking,
    pub critical_system_reminder_experimental: Option<String>,
    pub require_can_use_tool: Option<bool>,
}

/// `createSubagentContext` (`forkedAgent.ts:345-462`): clone the mutable state,
/// link the abort controller, suppress permission prompts, and make every
/// mutation callback isolated unless the caller explicitly opts in to sharing.
pub fn create_subagent_context(
    parent: &ForkToolUseContext,
    overrides: Option<&SubagentContextOverrides>,
) -> SubagentContext {
    let abort_controller = match overrides {
        Some(overrides) => {
            if let Some(controller) = &overrides.abort_controller {
                controller.clone()
            } else if overrides.share_abort_controller {
                parent.abort_controller.clone()
            } else {
                ForkAbortController::child_of(&parent.abort_controller)
            }
        }
        None => ForkAbortController::child_of(&parent.abort_controller),
    };

    // A sharing controller is an interactive agent that can show UI, so it
    // keeps the parent's getAppState; an isolated one is told to avoid prompts.
    let app_state =
        if let Some(state) = overrides.and_then(|overrides| overrides.get_app_state.as_ref()) {
            state.clone()
        } else if overrides.is_some_and(|overrides| overrides.share_abort_controller) {
            parent.permission_context.clone()
        } else {
            let mut state = parent.permission_context.clone();
            state.should_avoid_permission_prompts = true;
            state
        };

    let read_file_state = overrides
        .and_then(|overrides| overrides.read_file_state.clone())
        .unwrap_or_else(|| parent.read_file_state.clone());
    let messages = overrides
        .and_then(|overrides| overrides.messages.clone())
        .unwrap_or_else(|| parent.messages.clone());
    let options_tools = overrides
        .and_then(|overrides| overrides.tools.clone())
        .unwrap_or_else(|| parent.tools.clone());
    let agent_id = overrides
        .and_then(|overrides| overrides.agent_id.clone())
        .unwrap_or_else(next_agent_id);
    let agent_type = overrides.and_then(|overrides| overrides.agent_type.clone());
    let content_replacement_state =
        match overrides.and_then(|overrides| overrides.content_replacement_state.as_ref()) {
            Some(state) => Some(clone_content_replacement_state(state)),
            None => parent
                .content_replacement_state
                .as_ref()
                .map(clone_content_replacement_state),
        };
    let share_set_app_state = overrides.is_some_and(|overrides| overrides.share_set_app_state);
    let share_set_response_length =
        overrides.is_some_and(|overrides| overrides.share_set_response_length);

    SubagentContext {
        read_file_state,
        nested_memory_attachment_triggers: HashSet::new(),
        loaded_nested_memory_paths: HashSet::new(),
        dynamic_skill_dir_triggers: HashSet::new(),
        discovered_skill_names: HashSet::new(),
        tool_decisions: None,
        content_replacement_state,
        abort_controller,
        app_state,
        set_app_state: if share_set_app_state {
            MutationTarget::Shared
        } else {
            MutationTarget::Isolated
        },
        // Task registration/kill must reach the root store even when
        // setAppState is a no-op, or background tasks leak.
        set_app_state_for_tasks: MutationTarget::Shared,
        local_denial_tracking: !share_set_app_state,
        set_in_progress_tool_use_ids: MutationTarget::Isolated,
        set_response_length: if share_set_response_length {
            MutationTarget::Shared
        } else {
            MutationTarget::Isolated
        },
        push_api_metrics_entry: share_set_response_length,
        update_file_history_state: MutationTarget::Isolated,
        // `(prev) => next` attribution composes through the parent's queue.
        update_attribution_state: MutationTarget::Shared,
        ui_callbacks_enabled: false,
        options_tools,
        model: parent.model.clone(),
        parent_advertised_tools: parent.parent_advertised_tools.clone(),
        messages,
        agent_id,
        agent_type,
        query_tracking: ForkQueryTracking::child_of(&parent.query_tracking),
        critical_system_reminder_experimental: overrides
            .and_then(|overrides| overrides.critical_system_reminder_experimental.clone()),
        require_can_use_tool: overrides.and_then(|overrides| overrides.require_can_use_tool),
    }
}

/// The command facts `prepareForkedCommandContext` consumes. `getPromptForCommand`
/// itself is supplied by the command domain, which already expanded the skill;
/// this keeps the preparation from taking a dependency on `tools::skill`.
#[derive(Clone, Copy, Debug)]
pub struct ForkedCommand<'a> {
    pub agent: Option<&'a str>,
    pub allowed_tools: &'a [String],
}

/// `PreparedForkedContext` (`forkedAgent.ts:176-185`).
#[derive(Clone, Debug)]
pub struct PreparedForkedContext {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub skill_content: String,
    /// The parsed grant list, which the runner applies to the child's policy.
    pub allowed_tools: Vec<String>,
    /// `modifiedGetAppState`: the parent permission state plus the grants.
    pub modified_get_app_state: ForkPermissionContext,
    pub base_agent: AgentDefinition,
    pub prompt_messages: Vec<RichMessage>,
}

/// `prepareForkedCommandContext` (`forkedAgent.ts:191-232`): resolve the agent
/// (`command.agent` → `general-purpose` → first), grant the skill's tools and
/// wrap the expanded content as the initial user message.
pub fn prepare_forked_command_context(
    command: ForkedCommand<'_>,
    skill_content: String,
    agents: &[AgentDefinition],
    parent_app_state: &ForkPermissionContext,
) -> Result<PreparedForkedContext> {
    let allowed_tools = parse_tool_list_from_cli(command.allowed_tools);
    let modified_get_app_state =
        create_get_app_state_with_allowed_tools(parent_app_state, &allowed_tools);

    let wanted = command.agent.unwrap_or("general-purpose");
    let agents = active_agents(agents);
    let base_agent = agents
        .iter()
        .find(|agent| agent.agent_type == wanted)
        .or_else(|| {
            agents
                .iter()
                .find(|agent| agent.agent_type == "general-purpose")
        })
        .or_else(|| agents.first())
        .cloned()
        .context("No agent available for forked execution")?;

    Ok(PreparedForkedContext {
        prompt_messages: vec![RichMessage::user(skill_content.clone())],
        skill_content,
        allowed_tools,
        modified_get_app_state,
        base_agent,
    })
}

/// `extractResultText` (`forkedAgent.ts:237-250`): the last assistant message's
/// text, or the caller's default when there is none.
pub fn extract_result_text(messages: &[RichMessage], default_text: &str) -> String {
    let Some(last) = messages
        .iter()
        .rev()
        .find(|message| message.role == "assistant")
    else {
        return default_text.to_owned();
    };
    let text = message_text(last);
    if text.is_empty() {
        default_text.to_owned()
    } else {
        text
    }
}

fn message_text(message: &RichMessage) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The single prompt string the runner boundary accepts, assembled from every
/// prompt message's text blocks.
fn prompt_text(messages: &[RichMessage]) -> String {
    messages
        .iter()
        .map(message_text)
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// The final assistant turn, built from the report the runner returns. The
/// runner exposes the final text rather than every streamed turn, so the fork's
/// result messages are the initial prefix plus this one reply.
fn final_assistant_message(outcome: &SubagentOutcome) -> Option<RichMessage> {
    let text = outcome
        .last_assistant_message
        .clone()
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| {
            outcome
                .content
                .iter()
                .map(|block| block.text.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        });
    if text.is_empty() {
        return None;
    }
    Some(RichMessage {
        role: "assistant".into(),
        content: vec![ContentBlock::Text(text)],
        is_meta: None,
    })
}

/// `ForkedAgentParams` (`forkedAgent.ts:83-113`), minus the fields this build's
/// runner boundary cannot carry:
///
/// * `maxOutputTokens` — [`SubagentRequest`] has no output-token cap and the
///   cache key would change if it did;
/// * `onMessage` / `canUseTool` — the runner reports a finished outcome and
///   folds permissions through its policy, with no streaming or per-call hook;
/// * `skipTranscript` / `skipCacheWrite` — the runner always writes its
///   transcript and has no cache-write switch.
///
/// Those omissions are recorded rather than emulated, so a caller cannot think
/// a skip took effect.
pub struct ForkedAgentParams<'a> {
    pub prompt_messages: Vec<RichMessage>,
    pub cache_safe_params: CacheSafeParams,
    pub query_source: String,
    pub fork_label: String,
    pub overrides: Option<SubagentContextOverrides>,
    pub max_turns: Option<u32>,
    /// The request the surrounding orchestration already assembled (agent id,
    /// hooks contexts, initial prompt). The run entry overrides only the
    /// cache-critical fields.
    pub base_request: SubagentRequest,
    pub granted_tools: Vec<String>,
    pub runner: &'a dyn SubagentRunner,
    pub cancel: Option<&'a CancellationToken>,
}

/// `ForkedAgentResult` (`forkedAgent.ts:115-120`). `messages` is the initial
/// boundary plus the runner's final reply, because the runner does not stream
/// intermediate turns; `outcome` keeps the transcript path and usage detail.
#[derive(Clone, Debug)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ForkedAgentResult {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fork_label: String,
    pub query_source: String,
    pub messages: Vec<RichMessage>,
    pub total_usage: SubagentUsage,
    pub outcome: SubagentOutcome,
}

/// `runForkedAgent` (`forkedAgent.ts:489-626`).
///
/// The cache-safe half this build can honor is applied to the child request:
/// the system prompt is the parent's plus its system context, the tool set is
/// the context's pool, the model is inherited, the parent pool stays recorded
/// for the runner's ceiling re-check, and the child is always synchronous. The
/// half the request cannot carry — the parent message prefix and the thinking
/// config, both cache-key inputs — is recorded as unreachable instead of being
/// silently replaced with a fresh conversation that looks like a fork.
pub fn run_forked_agent(params: &ForkedAgentParams<'_>) -> Result<ForkedAgentResult> {
    let mut context = create_subagent_context(
        &params.cache_safe_params.tool_use_context,
        params.overrides.as_ref(),
    );
    if let Err(error) = context.abort_controller.check() {
        context.read_file_state.clear();
        return Err(error);
    }

    let initial_messages = params
        .cache_safe_params
        .initial_messages(&params.prompt_messages);
    let prompt = prompt_text(&params.prompt_messages);

    let mut request = params.base_request.clone();
    request.agent_id = context.agent_id.clone();
    request.agent_type = context
        .agent_type
        .clone()
        .unwrap_or_else(|| params.base_request.agent_type.clone());
    if params.cache_safe_params.system_prompt != request.system_prompt {
        request.builtin_identity = None;
    }
    request.system_prompt = params.cache_safe_params.system_prompt_with_context();
    request.prompt = prompt;
    request.tools = context.options_tools.clone();
    request.model = context.model.clone();
    if request.model.is_some() {
        request.model_tier = None;
        request.model_from_agent_selector = false;
    }
    request.max_turns = params.max_turns.or(request.max_turns);
    // `createSubagentContext` (`forkedAgent.ts:458-459`) takes the reminder from
    // the overrides only. No legacy `runForkedAgent` caller passes one, so this
    // only ever replaces a value when an override is explicitly supplied.
    if let Some(reminder) = context.critical_system_reminder_experimental.clone() {
        request.critical_system_reminder = Some(reminder);
    }
    request.permission_mode = context
        .app_state
        .permission_mode
        .clone()
        .or(request.permission_mode);
    if context.parent_advertised_tools.is_some() {
        request.parent_advertised_tools = context.parent_advertised_tools.clone();
    }
    if !params
        .cache_safe_params
        .tool_use_context
        .cwd
        .as_os_str()
        .is_empty()
    {
        request.cwd = params.cache_safe_params.tool_use_context.cwd.clone();
    }
    request.is_async = false;
    request.background = false;

    let outcome = match params.cancel.map_or_else(
        || {
            params
                .runner
                .run_with_grants(&request, &params.granted_tools)
        },
        |cancel| {
            params
                .runner
                .run_with_grants_and_cancel(&request, &params.granted_tools, cancel)
        },
    ) {
        Ok(outcome) => outcome,
        Err(error) => {
            context.read_file_state.clear();
            return Err(error);
        }
    };
    // `runForkedAgent`'s `finally` releases the cloned cache; the abort check
    // after the loop is how legacy turns a parent abort into an error.
    context.read_file_state.clear();
    context.abort_controller.check()?;

    let mut messages = initial_messages;
    if let Some(message) = final_assistant_message(&outcome) {
        messages.push(message);
    }
    Ok(ForkedAgentResult {
        fork_label: params.fork_label.clone(),
        query_source: params.query_source.clone(),
        messages,
        total_usage: outcome.usage.clone(),
        outcome,
    })
}

// ---------------------------------------------------------------------------
// `codeness agents` listing
// ---------------------------------------------------------------------------

/// Dispatch `codeness agents`, preserving the legacy text shape while making
/// source precedence and shadowed definitions explicit.
///
/// The listing includes plugin agents because that is what legacy lists: its
/// `allAgents` is built-ins + plugin agents + custom agents
/// (`loadAgentsDir.ts:359-363`, read by `src/cli/handlers/agents.ts:35`). The
/// roster and the listing therefore agree on which agents exist.
pub fn command(args: &GenericArgs) -> Result<()> {
    if let Some(verb) = args.args.first() {
        match verb.as_str() {
            "create" => return create_agent_command(&args.args[1..]),
            "edit" => return edit_agent_command(&args.args[1..]),
            "delete" => return delete_agent_command(&args.args[1..]),
            _ => {}
        }
    }
    let sources = parse_setting_sources(args)?;
    let loaded = load_agents_with_default_plugins(&sources);
    print_agents(&loaded.all);
    Ok(())
}

/// One `--flag value` pair; the caller owns the index so the loop shape stays
/// the same as `parse_setting_sources`.
fn take_value(args: &[String], index: &mut usize, flag: &str) -> Result<String> {
    *index += 1;
    args.get(*index)
        .cloned()
        .with_context(|| format!("{flag} requires a value"))
}

/// `--tools all|none|a,b` → `None` (all), `Some([])` (none), or the list.
fn parse_agent_tools(value: &str) -> Option<Vec<String>> {
    match value.trim() {
        "all" | "*" => None,
        "none" => Some(Vec::new()),
        other => Some(
            other
                .split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect(),
        ),
    }
}

fn take_model_tier(args: &[String], index: &mut usize) -> Result<ModelTier> {
    let value = take_value(args, index, "--model-tier")?;
    ModelTier::parse(&value).with_context(|| {
        format!("unknown Agent model tier '{value}'; use fast, balance, or quality")
    })
}

fn create_agent_command(args: &[String]) -> Result<()> {
    let mut name = None;
    let mut description = None;
    let mut prompt = None;
    let mut tools = None;
    let mut model = None;
    let mut model_tier = None;
    let mut color = None;
    let mut memory = None;
    let mut effort = None;
    let mut location = "project".to_owned();
    let mut force = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--name" => name = Some(take_value(args, &mut index, "--name")?),
            "--description" => description = Some(take_value(args, &mut index, "--description")?),
            "--prompt" => prompt = Some(take_value(args, &mut index, "--prompt")?),
            "--prompt-file" => {
                let path = take_value(args, &mut index, "--prompt-file")?;
                prompt = Some(read_agent_prompt_file(Path::new(&path))?);
            }
            "--tools" => tools = parse_agent_tools(&take_value(args, &mut index, "--tools")?),
            "--model" => model = Some(take_value(args, &mut index, "--model")?),
            "--model-tier" => model_tier = Some(take_model_tier(args, &mut index)?),
            "--color" => color = Some(take_value(args, &mut index, "--color")?),
            "--memory" => memory = Some(take_value(args, &mut index, "--memory")?),
            "--effort" => effort = Some(take_value(args, &mut index, "--effort")?),
            "--location" => location = take_value(args, &mut index, "--location")?,
            "--force" => force = true,
            value => bail!(
                "usage: codeness agents create --name <TYPE> --description <TEXT> \
                 (--prompt <TEXT>|--prompt-file <PATH>) [--tools all|none|a,b] \
                 [--model M | --model-tier fast|balance|quality] [--color C] [--memory user|project|local] [--location project|user] \
                 [--force] (got {value})"
            ),
        }
        index += 1;
    }
    let name = name.context("--name is required")?;
    let description = description.context("--description is required")?;
    let prompt = prompt.context("--prompt or --prompt-file is required")?;
    let source = match location.as_str() {
        "project" => AgentSource::Project,
        "user" => AgentSource::User,
        other => bail!("unknown agent location: {other} (use project or user)"),
    };
    let cwd = std::env::current_dir()?;
    let path = crate::agents_file::save_agent_to_file(
        source,
        &cwd,
        &name,
        &description,
        tools.as_deref(),
        &prompt,
        color.as_deref(),
        model.as_deref(),
        model_tier,
        memory.as_deref(),
        effort.as_deref(),
        force,
    )?;
    println!("Created agent: {name} ({})", path.display());
    Ok(())
}

fn edit_agent_command(args: &[String]) -> Result<()> {
    let name = args
        .first()
        .filter(|value| !value.starts_with('-'))
        .context(
            "usage: codeness agents edit <TYPE> [--description TEXT] [--prompt TEXT] \
             [--prompt-file PATH] [--tools all|none|a,b] [--model M | --model-tier fast|balance|quality] [--color C] \
             [--memory user|project|local] [--effort E]",
        )?
        .clone();
    let sources = default_setting_sources();
    let loaded = load_agents_with_default_plugins(&sources);
    let agent = active_agents(&loaded.all)
        .into_iter()
        .find(|agent| agent.agent_type == name)
        .with_context(|| format!("agent not found: {name}"))?;

    let mut description = agent.when_to_use.clone();
    let mut prompt = agent.system_prompt.clone();
    let mut tools = agent.tools.clone();
    let mut model = None;
    let mut model_tier = None;
    let mut color = agent.color.clone();
    let mut memory = agent.memory.map(|scope| scope.as_str().to_owned());
    let mut effort = agent.effort.clone();
    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--description" => description = take_value(args, &mut index, "--description")?,
            "--prompt" => prompt = take_value(args, &mut index, "--prompt")?,
            "--prompt-file" => {
                let path = take_value(args, &mut index, "--prompt-file")?;
                prompt = read_agent_prompt_file(Path::new(&path))?;
            }
            "--tools" => tools = parse_agent_tools(&take_value(args, &mut index, "--tools")?),
            "--model" => model = Some(take_value(args, &mut index, "--model")?),
            "--model-tier" => model_tier = Some(take_model_tier(args, &mut index)?),
            "--color" => color = Some(take_value(args, &mut index, "--color")?),
            "--memory" => memory = Some(take_value(args, &mut index, "--memory")?),
            "--effort" => effort = Some(take_value(args, &mut index, "--effort")?),
            value => bail!("usage: codeness agents edit <TYPE> [options] (got {value})"),
        }
        index += 1;
    }
    if model.is_none() && model_tier.is_none() {
        model = agent.model.clone();
        model_tier = agent.model_tier;
    }
    crate::agents_file::update_agent_file(
        &agent,
        &description,
        tools.as_deref(),
        &prompt,
        color.as_deref(),
        model.as_deref(),
        model_tier,
        memory.as_deref(),
        effort.as_deref(),
    )?;
    println!("Updated agent: {name}");
    Ok(())
}

fn delete_agent_command(args: &[String]) -> Result<()> {
    let name = args
        .first()
        .filter(|value| !value.starts_with('-'))
        .context("usage: codeness agents delete <TYPE> --yes")?
        .clone();
    if !args.iter().any(|value| value == "--yes") {
        bail!("deleting an agent requires --yes: codeness agents delete {name} --yes");
    }
    let sources = default_setting_sources();
    let loaded = load_agents_with_default_plugins(&sources);
    let agent = active_agents(&loaded.all)
        .into_iter()
        .find(|agent| agent.agent_type == name)
        .with_context(|| format!("agent not found: {name}"))?;
    crate::agents_file::delete_agent_file(&agent)?;
    println!("Deleted agent: {name}");
    Ok(())
}

/// Parse the command's `--setting-sources` the way legacy does. The command
/// only *declares* the option (`main.tsx:4284`); the value is applied by
/// `eagerParseCliFlag` before commander runs, so it is the same process-wide
/// flag with the same `user,project,local` vocabulary and the same verbatim
/// rejection (`constants.ts:128-147`). The managed source is not a flag value;
/// it is always loaded (`markdownConfigLoader.ts:340`).
fn parse_setting_sources(args: &GenericArgs) -> Result<BTreeSet<String>> {
    let mut selected = default_setting_sources();
    let mut index = 0;
    while index < args.args.len() {
        match args.args[index].as_str() {
            "--setting-sources" => {
                index += 1;
                let value = args
                    .args
                    .get(index)
                    .context("--setting-sources requires a value")?;
                selected = selected_agent_sources(value)?;
            }
            value if value.starts_with("--setting-sources=") => {
                selected = selected_agent_sources(&value["--setting-sources=".len()..])?;
            }
            value => {
                bail!("usage: codeness agents [--setting-sources user,project,local] (got {value})")
            }
        }
        index += 1;
    }
    Ok(selected)
}

/// One `--setting-sources` value → the agent roots it enables. An explicit
/// empty value is legal and leaves the always-loaded managed root alone.
fn selected_agent_sources(value: &str) -> Result<BTreeSet<String>> {
    let allowed = crate::config::parse_setting_sources_flag(value)?;
    Ok(agent_sources_for(
        &crate::config::get_enabled_setting_sources(&allowed),
    ))
}

/// Display order and headers, verbatim from `AGENT_SOURCE_GROUPS`
/// (`src/tools/AgentTool/agentDisplay.ts:22-31`). This is deliberately not
/// [`AgentSource`]'s precedence order: display puts local before managed and
/// plugin before flag, while precedence encodes who wins an override. The
/// `Flag` header is "CLI arg agents" (`AgentSource::label` keeps "Flag agents"
/// for the `/agents` menu).
const AGENT_DISPLAY_GROUPS: [(AgentSource, &str); 7] = [
    (AgentSource::User, "User agents"),
    (AgentSource::Project, "Project agents"),
    (AgentSource::Local, "Local agents"),
    (AgentSource::Managed, "Managed agents"),
    (AgentSource::Plugin, "Plugin agents"),
    (AgentSource::Flag, "CLI arg agents"),
    (AgentSource::BuiltIn, "Built-in agents"),
];

/// Order `getActiveAgentsFromList` (`loadAgentsDir.ts:193-222`) folds the
/// sources in: later groups overwrite earlier ones. Legacy's list omits
/// `localSettings`, so a local-definition agent neither shadows another
/// definition nor counts as shadowed itself.
const AGENT_ACTIVE_GROUPS: [AgentSource; 6] = [
    AgentSource::BuiltIn,
    AgentSource::Plugin,
    AgentSource::User,
    AgentSource::Project,
    AgentSource::Flag,
    AgentSource::Managed,
];

/// `getDefaultSubagentModel()` (`src/utils/model/agent.ts:26`). An agent with
/// no `model:` still displays one.
const DEFAULT_SUBAGENT_MODEL: &str = "inherit";

/// `getOverrideSourceLabel` (`agentDisplay.ts:67-69`): lowercase display name.
fn override_source_label(source: AgentSource) -> &'static str {
    match source {
        AgentSource::User => "user",
        AgentSource::Project => "project",
        AgentSource::Local => "local",
        AgentSource::Managed => "managed",
        AgentSource::Plugin => "plugin",
        AgentSource::Flag => "flag",
        AgentSource::BuiltIn => "built-in",
    }
}

/// Render the `agents` command output exactly as `agentsHandler`
/// (`src/cli/handlers/agents.ts`) prints it. Returns the bytes including the
/// final newline `console.log` appends; there is no trailing blank line
/// because legacy `trimEnd()`s the joined body.
fn render_agents(all: &[AgentDefinition]) -> String {
    // `resolveAgentOverrides` dedupes by (agentType, source), keeping the first
    // occurrence — the worktree-duplicate guard.
    let mut seen = HashSet::new();
    let resolved: Vec<&AgentDefinition> = all
        .iter()
        .filter(|agent| seen.insert((agent.agent_type.as_str(), agent.source)))
        .collect();

    // Active winner per agent type. Same-source duplicates cannot reach here
    // (deduped above), so a plain insert is the legacy `Map.set`.
    let mut winners = HashMap::<&str, AgentSource>::new();
    for source in AGENT_ACTIVE_GROUPS {
        for agent in &resolved {
            if agent.source == source {
                winners.insert(agent.agent_type.as_str(), source);
            }
        }
    }

    let mut grouped = Vec::new();
    for (source, header) in AGENT_DISPLAY_GROUPS {
        let mut agents: Vec<&AgentDefinition> = resolved
            .iter()
            .copied()
            .filter(|agent| agent.source == source)
            .collect();
        // `compareAgentsByName` is `localeCompare(..., {sensitivity: 'base'})`:
        // case-insensitive, and a stable sort leaves ties in load order.
        agents.sort_by_key(|agent| agent.agent_type.to_ascii_lowercase());
        if !agents.is_empty() {
            grouped.push((header, agents));
        }
    }

    if grouped.is_empty() {
        return "No agents found.\n".to_owned();
    }

    let mut lines: Vec<String> = Vec::new();
    let mut total_active = 0usize;
    for (header, agents) in grouped {
        lines.push(format!("{header}:"));
        for agent in agents {
            let winner = winners.get(agent.agent_type.as_str()).copied();
            let mut display = agent.agent_type.clone();
            display.push_str(" · ");
            display.push_str(&agent.model_selection_label());
            if let Some(memory) = &agent.memory {
                display.push_str(" · ");
                display.push_str(memory.as_str());
                display.push_str(" memory");
            }
            match winner {
                Some(source) if source != agent.source => lines.push(format!(
                    "  (shadowed by {}) {display}",
                    override_source_label(source)
                )),
                _ => {
                    lines.push(format!("  {display}"));
                    total_active += 1;
                }
            }
        }
        // A blank line separates groups; `trimEnd()` below drops the last one.
        lines.push(String::new());
    }

    format!(
        "{total_active} active agents\n\n{}\n",
        lines.join("\n").trim_end()
    )
}

fn print_agents(all: &[AgentDefinition]) {
    print!("{}", render_agents(all));
}

// ---------------------------------------------------------------------------
// Instruction / memory files (src/utils/claudemd.ts)
// ---------------------------------------------------------------------------

/// `MEMORY_INSTRUCTION_PROMPT`, prefixed once when any memory file is injected.
pub const MEMORY_INSTRUCTION_PROMPT: &str = "Codebase and user instructions are shown below. Be sure to adhere to these instructions. IMPORTANT: These instructions OVERRIDE any default behavior and you MUST follow them exactly as written.";

/// `MAX_INCLUDE_DEPTH` — `@include` cycles are cut off at this depth.
pub const MAX_MEMORY_INCLUDE_DEPTH: usize = 5;

/// A loaded instruction file and the label the legacy renderer gives its kind.
///
/// The descriptions are the legacy `getClaudeMds` strings verbatim. Managed
/// shares the "private global instructions" wording because the legacy ternary
/// has no Managed branch — it is the `else` case, same as User.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryFile {
    pub path: PathBuf,
    pub kind: crate::config::MemoryType,
    pub content: String,
    /// The actual file that imported this one, not a discovery ancestor.
    pub parent: Option<PathBuf>,
    /// Normalized `paths:` patterns; match-all rules have no globs.
    pub globs: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstructionsLoadReason {
    SessionStart,
    NestedTraversal,
    PathGlobMatch,
    Include,
    Compact,
}

impl InstructionsLoadReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SessionStart => "session_start",
            Self::NestedTraversal => "nested_traversal",
            Self::PathGlobMatch => "path_glob_match",
            Self::Include => "include",
            Self::Compact => "compact",
        }
    }
}

/// Event metadata only. Instruction contents and hook execution policy are
/// deliberately not part of this audit payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstructionsLoaded {
    pub file_path: PathBuf,
    pub memory_type: crate::config::MemoryType,
    pub load_reason: InstructionsLoadReason,
    pub globs: Option<Vec<String>>,
    pub trigger_file_path: Option<PathBuf>,
    pub parent_file_path: Option<PathBuf>,
}

impl InstructionsLoaded {
    pub fn eager(file: &MemoryFile, reason: InstructionsLoadReason) -> Self {
        Self {
            file_path: file.path.clone(),
            memory_type: file.kind,
            load_reason: if file.parent.is_some() {
                InstructionsLoadReason::Include
            } else {
                reason
            },
            globs: file.globs.clone(),
            trigger_file_path: None,
            parent_file_path: file.parent.clone(),
        }
    }

    /// The attachment caller must deduplicate files before using this
    /// constructor. Merely probing a matching rule is not a load event.
    pub fn attachment(file: &MemoryFile, trigger_file_path: Option<&Path>) -> Self {
        let mut event = Self::eager(file, InstructionsLoadReason::NestedTraversal);
        if file.globs.is_some() {
            event.load_reason = InstructionsLoadReason::PathGlobMatch;
        }
        event.trigger_file_path = trigger_file_path.map(Path::to_path_buf);
        event
    }

    /// Merge these fields with the main hook runner's session/cwd/transcript
    /// input. Optional fields are absent, matching JSON.stringify in legacy.
    pub fn hook_fields(&self) -> Value {
        let mut fields = json!({
            "hook_event_name": "InstructionsLoaded",
            "file_path": self.file_path,
            "memory_type": self.memory_type.as_str(),
            "load_reason": self.load_reason.as_str(),
        });
        if let Some(globs) = &self.globs {
            fields["globs"] = json!(globs);
        }
        if let Some(path) = &self.trigger_file_path {
            fields["trigger_file_path"] = json!(path);
        }
        if let Some(path) = &self.parent_file_path {
            fields["parent_file_path"] = json!(path);
        }
        fields
    }
}

/// Session-scoped equivalent of consumeNextEagerLoadReason. Correctness-only
/// cache invalidations do not reset this tracker; actual context reloads do.
#[derive(Clone, Debug)]
pub struct InstructionsLoadTracker {
    next_eager_reason: InstructionsLoadReason,
    armed: bool,
}

impl Default for InstructionsLoadTracker {
    fn default() -> Self {
        Self {
            next_eager_reason: InstructionsLoadReason::SessionStart,
            armed: true,
        }
    }
}

impl InstructionsLoadTracker {
    pub fn reset_eager(&mut self, reason: InstructionsLoadReason) {
        self.next_eager_reason = reason;
        self.armed = true;
    }

    /// Call only after the entire context load succeeds and cancellation is
    /// checked. Consume even if no hook is configured; approval-only scans
    /// never consume the pending startup/compact event.
    pub fn commit_eager(
        &mut self,
        files: &[MemoryFile],
        approval_only: bool,
    ) -> Vec<InstructionsLoaded> {
        if approval_only || !self.armed {
            return Vec::new();
        }
        self.armed = false;
        let reason = self.next_eager_reason;
        self.next_eager_reason = InstructionsLoadReason::SessionStart;
        files
            .iter()
            .filter(|file| file.kind.is_instructions())
            .map(|file| InstructionsLoaded::eager(file, reason))
            .collect()
    }
}

impl MemoryFile {
    /// The ` (…)` suffix appended to the path, matching `getClaudeMds`.
    pub fn description(&self) -> &'static str {
        match self.kind {
            crate::config::MemoryType::Project => {
                " (project instructions, checked into the codebase)"
            }
            crate::config::MemoryType::Local => {
                " (user's private project instructions, not checked in)"
            }
            crate::config::MemoryType::User | crate::config::MemoryType::Managed => {
                " (user's private global instructions for all projects)"
            }
        }
    }

    /// One rendered entry: `Contents of {path}{description}:\n\n{content}`.
    fn render(&self) -> String {
        format!(
            "Contents of {}{}:\n\n{}",
            self.path.display(),
            self.description(),
            self.content.trim()
        )
    }
}

/// `getClaudeMds` — the whole injected block, or `""` when there is nothing.
pub fn render_memory_files(files: &[MemoryFile]) -> String {
    let rendered: Vec<String> = files
        .iter()
        .filter(|file| !file.content.trim().is_empty())
        .map(MemoryFile::render)
        .collect();
    if rendered.is_empty() {
        return String::new();
    }
    format!("{MEMORY_INSTRUCTION_PROMPT}\n\n{}", rendered.join("\n\n"))
}

/// `parseFrontmatter` (the subset this tree needs): leading `---` delimited
/// block of `key: value` lines, with the remaining body.
///
/// The legacy parser is real YAML via `js-yaml`, with a quote-repair retry. A
/// flat `key: value` read covers the fields memory files actually use
/// (`paths`, `description`); a document whose frontmatter cannot be terminated
/// is treated as having none, which is how the legacy regex behaves.
pub fn parse_memory_frontmatter(raw: &str) -> (HashMap<String, String>, String) {
    let without_bom = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let rest = match without_bom
        .strip_prefix("---\n")
        .or_else(|| without_bom.strip_prefix("---\r\n"))
    {
        Some(rest) => rest,
        None => return (HashMap::new(), without_bom.to_owned()),
    };
    let mut fields = HashMap::new();
    let mut terminated = false;
    // Byte cursor into `rest`, so the body is sliced out of the original text
    // and keeps its own line endings instead of whatever `lines()` normalises.
    let mut cursor = 0usize;
    let mut body_start = rest.len();
    while cursor < rest.len() {
        let newline = rest[cursor..]
            .find('\n')
            .map_or(rest.len(), |offset| cursor + offset);
        let line = rest[cursor..newline].trim_end_matches('\r');
        if line == "---" {
            terminated = true;
            // The closing delimiter is followed by `\s*\n?` in the legacy regex
            // (`frontmatterParser.ts:123`). `\s*` is greedy and `\n?` can match
            // empty, so the whole whitespace run after `---` is swallowed —
            // including a `\r\n`, which is why a CRLF file yields `Body` and not
            // `"\r\nBody"`.
            let tail = &rest[newline..];
            let whitespace = tail
                .find(|c: char| !c.is_whitespace())
                .unwrap_or(tail.len());
            body_start = newline + whitespace;
            break;
        }
        if let Some((key, value)) = line.split_once(':') {
            let key = key.trim();
            if !key.is_empty() {
                fields.insert(key.to_owned(), value.trim().to_owned());
            }
        }
        cursor = newline + if newline < rest.len() { 1 } else { 0 };
    }
    if !terminated {
        return (HashMap::new(), without_bom.to_owned());
    }
    (fields, rest[body_start..].to_owned())
}

/// `splitPathInFrontmatter` + the `/**`-suffix rule: comma-separated while
/// braces are open, and a trailing `/**` is dropped because the matcher treats a
/// directory as matching everything under it.
pub fn split_frontmatter_paths(input: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut brace_depth = 0i32;
    for character in input.chars() {
        match character {
            '{' => {
                brace_depth += 1;
                current.push(character);
            }
            '}' => {
                brace_depth -= 1;
                current.push(character);
            }
            ',' if brace_depth <= 0 => {
                let trimmed = current.trim();
                if !trimmed.is_empty() {
                    parts.push(trimmed.to_owned());
                }
                current.clear();
            }
            _ => current.push(character),
        }
    }
    let trimmed = current.trim();
    if !trimmed.is_empty() {
        parts.push(trimmed.to_owned());
    }
    parts
        .into_iter()
        .map(|pattern| match pattern.strip_suffix("/**") {
            Some(stripped) => stripped.to_owned(),
            None => pattern,
        })
        .filter(|pattern| !pattern.is_empty())
        .collect()
}

/// `parseFrontmatterPaths`: the `paths:` field as glob patterns. A pattern list
/// that is only match-all (`**`) means "applies everywhere", so it yields no
/// globs and the file is loaded as an unconditional rule.
pub fn frontmatter_globs(fields: &HashMap<String, String>) -> Vec<String> {
    let Some(paths) = fields.get("paths") else {
        return Vec::new();
    };
    let brace_group = Regex::new(r"^([^{]*)\{([^}]+)\}(.*)$").expect("valid brace group");
    let patterns: Vec<String> = split_frontmatter_paths(paths)
        .into_iter()
        .flat_map(|pattern| expand_memory_braces(&pattern, &brace_group))
        .map(|pattern| pattern.strip_suffix("/**").unwrap_or(&pattern).to_owned())
        .filter(|pattern| !pattern.is_empty())
        .collect();
    if patterns.is_empty() || patterns.iter().all(|pattern| pattern == "**") {
        return Vec::new();
    }
    patterns
}

/// The retained `expandBraces` is a simple first-group expansion, not Bash
/// brace ranges or a general extended-glob parser.
fn expand_memory_braces(pattern: &str, brace_group: &Regex) -> Vec<String> {
    let Some(group) = brace_group.captures(pattern) else {
        return vec![pattern.to_owned()];
    };
    group[2]
        .split(',')
        .flat_map(|alternative| {
            let combined = format!("{}{}{}", &group[1], alternative.trim(), &group[3]);
            expand_memory_braces(&combined, brace_group)
        })
        .collect()
}

/// `stripHtmlComments`, block level: a `<!-- … -->` span occupying its own line
/// is removed, and any text sharing the line with the closing `-->` survives.
/// Code fences and inline code are left completely untouched, which is why the
/// scan is line-oriented rather than a whole-document regex. An unclosed comment
/// is left in place so a typo cannot silently swallow the rest of the file.
pub fn strip_html_comments(content: &str) -> (String, bool) {
    if !content.contains("<!--") {
        return (content.to_owned(), false);
    }
    let comment_span = Regex::new(r"(?s)<!--.*?-->").expect("valid pattern");
    let mut out = String::with_capacity(content.len());
    let mut stripped = false;
    let mut in_fence = false;
    // A block comment that opened on an earlier line and has not closed yet.
    // CommonMark's type-2 HTML block ends at the *line* containing `-->`, so the
    // text after it belongs to the same token and must be preserved.
    let mut open_comment: Option<String> = None;
    for line in content.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if trimmed.trim_end().starts_with("```") || trimmed.trim_end().starts_with("~~~") {
            in_fence = !in_fence;
            match open_comment.take() {
                Some(buffer) => out.push_str(&buffer),
                None => out.push_str(line),
            }
            continue;
        }
        if in_fence {
            // Inside a code block nothing is markup: emit verbatim, and a comment
            // that was still open when the fence started stays unstripped.
            match open_comment.take() {
                Some(buffer) => {
                    out.push_str(&buffer);
                    out.push_str(line);
                }
                None => out.push_str(line),
            }
            continue;
        }
        match open_comment.as_mut() {
            Some(buffer) => {
                buffer.push_str(line);
                if comment_span.is_match(buffer) {
                    let raw = std::mem::take(buffer);
                    let residue = comment_span.replace_all(&raw, "");
                    stripped = true;
                    if !residue.trim().is_empty() {
                        out.push_str(&residue);
                    }
                }
            }
            None => {
                // Only a line that *starts* the comment is a block comment; the
                // marked lexer never reports an inline `` `<!-- x -->` `` span as
                // an html token, so such a line must survive untouched.
                let indentation = line.len() - trimmed.len();
                if indentation <= 3 && trimmed.starts_with("<!--") {
                    if comment_span.is_match(line) {
                        let residue = comment_span.replace_all(line, "");
                        stripped = true;
                        // Keep residual content (`<!-- note --> Use bun`).
                        if !residue.trim().is_empty() {
                            out.push_str(&residue);
                        }
                    } else {
                        open_comment = Some(line.to_owned());
                    }
                    continue;
                }
                out.push_str(line);
            }
        }
    }
    // An unclosed comment at EOF is left in place: a typo must not silently
    // swallow the rest of the file.
    if let Some(buffer) = open_comment {
        out.push_str(&buffer);
    }
    (out, stripped)
}

/// `parseMemoryFileContent`: frontmatter is removed, block comments stripped,
/// and the result must be non-empty to be injected at all.
fn prepare_memory_content(raw: &str) -> Option<String> {
    let (_, body) = parse_memory_frontmatter(raw);
    let (body, _) = strip_html_comments(&body);
    if body.trim().is_empty() {
        return None;
    }
    Some(body.trim().to_owned())
}

/// Case- and separator-insensitive key for cycle/duplicate detection, matching
/// `normalizePathForComparison` (Windows drive letters differ in case).
fn memory_path_key(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    text.to_ascii_lowercase()
}

/// Project instruction documents anywhere, plus `.md` files
/// under a `.claude/rules/` (or `.codeness/rules/`) directory.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_memory_file_path(path: &Path) -> bool {
    let name = path
        .file_name()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_default();
    if matches!(name.as_str(), "AGENTS.md" | "CLAUDE.md" | "CLAUDE.local.md") {
        return true;
    }
    is_memory_rule_path(path)
}

fn is_memory_rule_path(path: &Path) -> bool {
    let text = path.to_string_lossy().replace('\\', "/");
    text.ends_with(".md")
        && (text.contains("/.claude/rules/") || text.contains("/.codeness/rules/"))
}

// Read the migration source first so canonical Codeness rules retain the
// higher precedence established by `SettingsPaths::user_memory_files`. Keep
// the same order at startup and on subsequent Reads.
fn user_rule_dirs(paths: &crate::config::SettingsPaths) -> impl Iterator<Item = PathBuf> {
    paths
        .upstream_user_rules_dir()
        .into_iter()
        .chain(std::iter::once(paths.user_claude_rules_dir()))
}

/// Project config directories probed inside each ancestor, in legacy order.
const PROJECT_CONFIG_DIRS: [&str; 2] = [".claude", ".codeness"];

enum ProjectInstruction {
    File(PathBuf, crate::config::MemoryType),
    Rules(PathBuf),
}

/// Relative candidates shared by startup and Read-triggered discovery. The
/// generic instructions come first, followed by the legacy and native layers,
/// then local overrides. Strict startup filters these sources before either
/// loader runs, including when a target matches a conditional rule.
fn project_instructions(enabled: &[crate::config::SettingSource]) -> Vec<ProjectInstruction> {
    use crate::config::{MemoryType, SettingSource};
    use ProjectInstruction::{File, Rules};

    let mut candidates = Vec::new();
    if is_enabled(enabled, SettingSource::Project) {
        candidates.push(File("AGENTS.md".into(), MemoryType::Project));
        candidates.push(File("CLAUDE.md".into(), MemoryType::Project));
        for dir in PROJECT_CONFIG_DIRS.map(Path::new) {
            candidates.push(File(dir.join("CLAUDE.md"), MemoryType::Project));
            candidates.push(Rules(dir.join("rules")));
        }
    }
    if is_enabled(enabled, SettingSource::Local) {
        candidates.push(File("CLAUDE.local.md".into(), MemoryType::Local));
    }
    candidates
}

/// Load every instruction file for the current project, in the legacy order:
/// managed, user, then project and local files from the root of the working
/// tree down to the current directory. Higher-priority files come LAST so the
/// model sees them closest to the conversation.
///
/// Files with a `paths:` frontmatter are conditional rules and are excluded
/// here; they are injected only when a specific target file matches.
///
/// The `enabled` list is the `--setting-sources` selection resolved through
/// `crate::config::enabled_setting_sources()` — production callers pass that
/// (legacy `isSettingSourceEnabled` gates each leg at `claudemd.ts:826,887,923`).
/// The parameter stays injectable so unit tests can name a subset without
/// touching the process-wide store.
pub fn load_memory_files(
    paths: &crate::config::SettingsPaths,
    enabled: &[crate::config::SettingSource],
) -> Vec<MemoryFile> {
    load_memory_files_with_options(
        paths,
        enabled,
        &MemoryLoadOptions {
            include_external: true,
            ..MemoryLoadOptions::default()
        },
    )
}

#[derive(Clone, Debug)]
pub struct MemoryLoadOptions {
    pub include_external: bool,
    pub discover_standard: bool,
    pub walk_ancestors: bool,
    pub additional_directories: Vec<PathBuf>,
    pub exclude_patterns: Vec<String>,
}

impl Default for MemoryLoadOptions {
    fn default() -> Self {
        Self {
            include_external: false,
            discover_standard: true,
            walk_ancestors: true,
            additional_directories: Vec::new(),
            exclude_patterns: Vec::new(),
        }
    }
}

#[derive(Clone, Copy)]
struct MemoryReadPolicy<'a> {
    paths: &'a crate::config::SettingsPaths,
    options: &'a MemoryLoadOptions,
    cancelled: Option<&'a dyn Fn() -> bool>,
    oversized: Option<&'a Mutex<Vec<String>>>,
}

pub fn load_memory_files_with_options(
    paths: &crate::config::SettingsPaths,
    enabled: &[crate::config::SettingSource],
    options: &MemoryLoadOptions,
) -> Vec<MemoryFile> {
    load_memory_files_inner(paths, enabled, options, None, None)
}

/// A cancelled scan never returns a partial set of files for injection or
/// InstructionsLoaded emission. The caller commits its tracker separately
/// after the rest of context construction succeeds.
pub fn load_memory_files_with_options_cancellable(
    paths: &crate::config::SettingsPaths,
    enabled: &[crate::config::SettingSource],
    options: &MemoryLoadOptions,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<MemoryFile>> {
    if cancelled() {
        bail!("conversation context loading cancelled");
    }
    let oversized = Mutex::new(Vec::new());
    let files = load_memory_files_inner(paths, enabled, options, Some(cancelled), Some(&oversized));
    if cancelled() {
        bail!("conversation context loading cancelled");
    }
    let mut oversized = oversized
        .into_inner()
        .map_err(|_| anyhow::anyhow!("instruction file read error tracking was poisoned"))?;
    oversized.sort();
    oversized.dedup();
    if !oversized.is_empty() {
        bail!("{}", oversized.join("; "));
    }
    Ok(files)
}

fn load_memory_files_inner(
    paths: &crate::config::SettingsPaths,
    enabled: &[crate::config::SettingSource],
    options: &MemoryLoadOptions,
    cancelled: Option<&dyn Fn() -> bool>,
    oversized: Option<&Mutex<Vec<String>>>,
) -> Vec<MemoryFile> {
    let mut processed: HashSet<String> = HashSet::new();
    let mut visited_rules = HashSet::new();
    let mut files: Vec<MemoryFile> = Vec::new();
    let policy = Some(MemoryReadPolicy {
        paths,
        options,
        cancelled,
        oversized,
    });
    use crate::config::{MemoryType, SettingSource};

    let mut chain = Vec::new();
    if options.discover_standard {
        // Managed policy files are always loaded: they are admin-owned and cannot
        // be excluded by a user setting.
        push_memory_file_with_policy(
            paths.managed_dir.join("CLAUDE.md"),
            MemoryType::Managed,
            &mut processed,
            &mut files,
            0,
            policy,
        );
        push_rules_dir_with_policy(
            paths.managed_claude_rules_dir(),
            MemoryType::Managed,
            &mut processed,
            &mut files,
            policy,
            &mut visited_rules,
        );

        if is_enabled(enabled, SettingSource::User) {
            // The Rust home is canonical; the legacy fork's CLAUDE.md is also read
            // so an existing setup keeps working without a migration step.
            for file in paths.user_memory_files() {
                push_memory_file_with_policy(
                    file,
                    MemoryType::User,
                    &mut processed,
                    &mut files,
                    0,
                    policy,
                );
            }
            for rules in user_rule_dirs(paths) {
                push_rules_dir_with_policy(
                    rules,
                    MemoryType::User,
                    &mut processed,
                    &mut files,
                    policy,
                    &mut visited_rules,
                );
            }
        }

        // Walk ancestors from the shallowest to the deepest, so files closer to the
        // current directory are appended last.
        chain = if options.walk_ancestors {
            memory_ancestor_chain(&paths.cwd)
        } else {
            vec![paths.cwd.clone()]
        };
    }
    // Explicit roots contribute only their own project files.
    let candidates = project_instructions(enabled);
    let standard = chain.iter().map(|dir| (dir, true));
    let extra = options
        .additional_directories
        .iter()
        .map(|dir| (dir, false));
    for (directory, include_local) in standard.chain(extra) {
        for candidate in &candidates {
            match candidate {
                ProjectInstruction::File(_, MemoryType::Local) if !include_local => continue,
                ProjectInstruction::File(path, kind) => push_memory_file_with_policy(
                    directory.join(path),
                    *kind,
                    &mut processed,
                    &mut files,
                    0,
                    policy,
                ),
                ProjectInstruction::Rules(path) => push_rules_dir_with_policy(
                    directory.join(path),
                    MemoryType::Project,
                    &mut processed,
                    &mut files,
                    policy,
                    &mut visited_rules,
                ),
            }
        }
    }
    files
}

fn is_enabled(
    enabled: &[crate::config::SettingSource],
    source: crate::config::SettingSource,
) -> bool {
    crate::config::get_enabled_setting_sources(enabled).contains(&source)
}

/// The directories `getMemoryFiles` walks for Project/Local files: the cwd and
/// each ancestor, shallowest first, **excluding** the filesystem root.
///
/// The legacy loop is `while (currentDir !== parse(currentDir).root) { dirs.push
/// (currentDir); currentDir = dirname(currentDir) }` (`claudemd.ts:852-857`) and
/// then iterates `dirs.reverse()`, so it stops *below* the root: `C:\CLAUDE.md`
/// is never probed. `Path::parent` returns `Some(C:\)` for `C:\a`, so walking
/// with it must drop the root explicitly or the Rust loader reads a file the
/// legacy loader never touches.
fn memory_ancestor_chain(cwd: &Path) -> Vec<PathBuf> {
    let mut chain: Vec<PathBuf> = Vec::new();
    let mut current = Some(cwd);
    while let Some(directory) = current {
        if directory
            .parent()
            .map_or(true, |parent| parent == directory)
        {
            // Filesystem root (`\` on Unix, `C:\` on Windows): never probed.
            break;
        }
        chain.push(directory.to_path_buf());
        current = directory.parent();
    }
    chain.reverse();
    chain
}

/// `safeResolvePath(...).resolvedPath` — the realpath used both for include
/// resolution and for symlink dedupe (`claudemd.ts:640-648`).
///
/// Node's `realpathSync` returns a plain drive-letter path on Windows
/// (`"D:\\x\\a.md"`; verified by running it), while Rust's
/// [`fs::canonicalize`] returns a *verbatim* `\\?\D:\x\a.md`. That prefix leaks
/// into every `@include` base directory — and therefore into the path the memory
/// renderer prints — so it is stripped to keep the strings identical.
fn resolve_memory_path(path: &Path) -> PathBuf {
    let canonical = match fs::canonicalize(path) {
        Ok(value) => value,
        Err(_) => return path.to_path_buf(),
    };
    strip_windows_verbatim_prefix(&canonical)
}

/// Drop the `\\?\` / `\\?\UNC\server\share` verbatim form Node never produces.
fn strip_windows_verbatim_prefix(path: &Path) -> PathBuf {
    let text = path.as_os_str().to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path.to_path_buf()
}

/// A memory-file read failure worth distinguishing from the legacy silent-skip
/// behavior. Oversized files get a clear error when the caller has an error
/// channel (lazy loads and cancellable eager loads); ordinary I/O failures keep
/// their historical skip behavior.
#[derive(Debug)]
enum MemoryReadError {
    TooLarge { path: PathBuf },
    Io(io::Error),
}

impl std::fmt::Display for MemoryReadError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge { path } => write!(
                formatter,
                "instruction file {} exceeds the {} MiB limit",
                path.display(),
                MAX_MEMORY_FILE_BYTES / (1024 * 1024)
            ),
            Self::Io(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for MemoryReadError {}

impl From<io::Error> for MemoryReadError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

fn read_memory_file_bytes(path: &Path) -> Result<Vec<u8>, MemoryReadError> {
    let mut file = fs::File::open(path)?;
    let metadata = file.metadata()?;
    if metadata.len() > MAX_MEMORY_FILE_BYTES as u64 {
        return Err(MemoryReadError::TooLarge {
            path: path.to_path_buf(),
        });
    }
    let capacity = usize::try_from(metadata.len())
        .unwrap_or(MAX_MEMORY_FILE_BYTES)
        .min(MAX_MEMORY_FILE_BYTES);
    let mut bytes = Vec::with_capacity(capacity);
    file.by_ref()
        .take(MAX_MEMORY_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_MEMORY_FILE_BYTES {
        return Err(MemoryReadError::TooLarge {
            path: path.to_path_buf(),
        });
    }
    Ok(bytes)
}

fn read_memory_file_text(path: &Path) -> Result<String, MemoryReadError> {
    let bytes = read_memory_file_bytes(path)?;
    String::from_utf8(bytes).map_err(|_| {
        MemoryReadError::Io(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("instruction file {} must be UTF-8 text", path.display()),
        ))
    })
}

/// Read one memory file and its `@path` includes, parent first.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn push_memory_file(
    path: PathBuf,
    kind: crate::config::MemoryType,
    processed: &mut HashSet<String>,
    out: &mut Vec<MemoryFile>,
    depth: usize,
) {
    push_memory_file_with_policy(path, kind, processed, out, depth, None);
}

fn push_memory_file_with_policy(
    path: PathBuf,
    kind: crate::config::MemoryType,
    processed: &mut HashSet<String>,
    out: &mut Vec<MemoryFile>,
    depth: usize,
    policy: Option<MemoryReadPolicy<'_>>,
) {
    push_memory_file_with_parent(path, kind, processed, out, depth, policy, None);
}

fn push_memory_file_with_parent(
    path: PathBuf,
    kind: crate::config::MemoryType,
    processed: &mut HashSet<String>,
    out: &mut Vec<MemoryFile>,
    depth: usize,
    policy: Option<MemoryReadPolicy<'_>>,
    parent: Option<&Path>,
) {
    if depth >= MAX_MEMORY_INCLUDE_DEPTH || memory_load_cancelled(policy) {
        return;
    }
    let resolved = resolve_memory_path(&path);
    if let Some(policy) = policy {
        if memory_is_excluded(&path, kind, &policy.options.exclude_patterns) {
            return;
        }
        if depth > 0
            && kind != crate::config::MemoryType::User
            && !policy.options.include_external
            && !(policy.options.discover_standard
                && memory_path_is_within(&resolved, &policy.paths.cwd))
            && !policy
                .options
                .additional_directories
                .iter()
                .any(|root| memory_path_is_within(&resolved, root))
        {
            return;
        }
    }
    let key = memory_path_key(&resolved);
    if processed.contains(&key) {
        return;
    }
    processed.insert(key);
    let raw = match read_memory_file_text(&resolved) {
        Ok(raw) => raw,
        Err(error) => {
            record_memory_read_error(policy, &error);
            return;
        }
    };
    let Some(content) = prepare_memory_content(&raw) else {
        return;
    };
    let (fields, _) = parse_memory_frontmatter(&raw);
    let globs = frontmatter_globs(&fields);
    // Imports during startup leave scoped rules and their descendants to
    // the owning directory's scan when a Read selects a target.
    if parent.is_some()
        && !globs.is_empty()
        && let Some(policy) = policy
        && (is_memory_rule_path(&resolved)
            || (kind == crate::config::MemoryType::User
                && memory_path_is_within(&resolved, &policy.paths.user_claude_rules_dir())))
    {
        return;
    }
    // `processMemoryFile` pushes the including file FIRST and then its
    // includes; the file header comment says the opposite, and the code is the
    // spec here (an include must not outrank the file that chose to load it).
    out.push(MemoryFile {
        path: path.clone(),
        kind,
        content: content.clone(),
        parent: parent.map(Path::to_path_buf),
        globs: (!globs.is_empty()).then_some(globs),
    });
    for include in memory_includes(&content, &resolved) {
        push_memory_file_with_parent(
            include,
            kind,
            processed,
            out,
            depth + 1,
            policy,
            Some(&path),
        );
    }
}

fn memory_load_cancelled(policy: Option<MemoryReadPolicy<'_>>) -> bool {
    policy
        .and_then(|policy| policy.cancelled)
        .is_some_and(|cancelled| cancelled())
}

fn record_memory_read_error(policy: Option<MemoryReadPolicy<'_>>, error: &MemoryReadError) {
    if !matches!(error, MemoryReadError::TooLarge { .. }) {
        return;
    }
    let Some(sink) = policy.and_then(|policy| policy.oversized) else {
        return;
    };
    match sink.lock() {
        Ok(mut messages) => messages.push(error.to_string()),
        Err(poisoned) => poisoned.into_inner().push(error.to_string()),
    }
}

fn memory_path_is_within(path: &Path, root: &Path) -> bool {
    let path = memory_path_key(&resolve_memory_path(path));
    let root = memory_path_key(&resolve_memory_path(root));
    path == root || path.starts_with(&format!("{}/", root.trim_end_matches('/')))
}

fn memory_is_excluded(path: &Path, kind: crate::config::MemoryType, patterns: &[String]) -> bool {
    if kind == crate::config::MemoryType::Managed {
        return false;
    }
    let lexical = path.to_string_lossy().replace('\\', "/");
    let resolved = resolve_memory_path(path)
        .to_string_lossy()
        .replace('\\', "/");
    patterns
        .iter()
        .filter(|pattern| !pattern.is_empty())
        .any(|pattern| {
            let pattern = pattern.replace('\\', "/");
            let negations = pattern
                .chars()
                .take_while(|character| *character == '!')
                .count();
            let negate = negations % 2 != 0;
            globset::GlobBuilder::new(&pattern[negations..])
                .literal_separator(true)
                .backslash_escape(false)
                .build()
                .is_ok_and(|pattern| {
                    let matcher = pattern.compile_matcher();
                    (matcher.is_match(&lexical) || matcher.is_match(&resolved)) != negate
                })
        })
}

/// `extractIncludePathsFromTokens` (the plain-text part): `@path` references at
/// a word boundary, resolved relative to the including file. Code fences and
/// inline code spans are skipped so example paths in a snippet are not loaded.
fn memory_includes(content: &str, base_file: &Path) -> Vec<PathBuf> {
    static INCLUDES: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let pattern = INCLUDES.get_or_init(|| {
        // Whitespace or start-of-text before @; backslash-escaped spaces allowed
        // inside the path; the path ends at the next whitespace.
        Regex::new(r"(?m)(^|[\s])@((?:\\[^\r\n]|[^\s])+)").expect("valid pattern")
    });
    let base_dir = base_file.parent().unwrap_or(Path::new("."));
    let mut seen = Vec::new();
    let options = pulldown_cmark::Options::ENABLE_TABLES
        | pulldown_cmark::Options::ENABLE_STRIKETHROUGH
        | pulldown_cmark::Options::ENABLE_TASKLISTS;
    let mut in_code_block = false;
    for event in pulldown_cmark::Parser::new_ext(content, options) {
        let text = match event {
            pulldown_cmark::Event::Start(pulldown_cmark::Tag::CodeBlock(_)) => {
                in_code_block = true;
                continue;
            }
            pulldown_cmark::Event::End(pulldown_cmark::TagEnd::CodeBlock) => {
                in_code_block = false;
                continue;
            }
            pulldown_cmark::Event::Text(text) if !in_code_block => text,
            _ => continue,
        };
        for capture in pattern.captures_iter(&text) {
            let Some(found) = capture.get(2) else {
                continue;
            };
            let raw = found.as_str();
            // Strip a #fragment, then unescape the encoded spaces.
            let path = raw.split('#').next().unwrap_or(raw).replace("\\ ", " ");
            let path = path.trim();
            if path.is_empty() || path.starts_with(['#', '%', '^', '&', '*', '(', '@']) {
                continue;
            }
            let candidate = if let Some(rest) = path.strip_prefix("~/") {
                match crate::config::home_dir() {
                    Some(home) => home.join(rest),
                    None => continue,
                }
            } else if path.starts_with('/') || looks_absolute(path) {
                PathBuf::from(path)
            } else {
                base_dir.join(path.strip_prefix("./").unwrap_or(path))
            };
            if !seen.contains(&candidate) && candidate.is_file() {
                seen.push(candidate);
            }
        }
    }
    seen
}

fn looks_absolute(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3 && bytes[1] == b':' && matches!(bytes[2], b'\\' | b'/')
}

/// `processMdRules` with `conditionalRule: false` — every unconditional `.md`
/// rule under a directory, recursing into subdirectories in name order.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn push_rules_dir(
    rules_dir: PathBuf,
    kind: crate::config::MemoryType,
    processed: &mut HashSet<String>,
    out: &mut Vec<MemoryFile>,
) {
    push_rules_dir_with_policy(rules_dir, kind, processed, out, None, &mut HashSet::new());
}

fn push_rules_dir_with_policy(
    rules_dir: PathBuf,
    kind: crate::config::MemoryType,
    processed: &mut HashSet<String>,
    out: &mut Vec<MemoryFile>,
    policy: Option<MemoryReadPolicy<'_>>,
    visited: &mut HashSet<String>,
) {
    if memory_load_cancelled(policy) {
        return;
    }
    if !visited.insert(memory_path_key(&resolve_memory_path(&rules_dir))) {
        return;
    }
    let Ok(entries) = fs::read_dir(&rules_dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_dir()
                || path
                    .extension()
                    .and_then(|value| value.to_str())
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
        })
        .collect();
    entries.sort();
    for path in entries {
        if memory_load_cancelled(policy) {
            return;
        }
        if path.is_dir() {
            push_rules_dir_with_policy(path, kind, processed, out, policy, visited);
            continue;
        }
        if policy
            .is_some_and(|policy| memory_is_excluded(&path, kind, &policy.options.exclude_patterns))
        {
            continue;
        }
        let raw = match read_memory_file_text(&path) {
            Ok(raw) => raw,
            Err(error) => {
                record_memory_read_error(policy, &error);
                continue;
            }
        };
        let (fields, _) = parse_memory_frontmatter(&raw);
        // A rule with `paths:` is conditional and belongs to the target-path
        // lookup, not the eager context load.
        if !frontmatter_globs(&fields).is_empty() {
            continue;
        }
        push_memory_file_with_policy(path, kind, processed, out, 0, policy);
    }
}

/// One lazy instruction read. Raw content and the partial-view flag come from
/// the same read, so attachment injection cannot accidentally grant an Edit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstructionRead {
    pub file: MemoryFile,
    pub raw_content: String,
    pub partial_view: bool,
}

/// Source lazy Read discovery. `additional_directories` contains every allowed
/// session working root, not only roots opted into eager CLAUDE.md discovery.
/// Startup/read-cache dedup and hook emission belong to the caller.
pub fn load_lazy_instructions(
    paths: &crate::config::SettingsPaths,
    enabled: &[crate::config::SettingSource],
    options: &MemoryLoadOptions,
    target: &Path,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<InstructionRead>> {
    use crate::config::{MemoryType, SettingSource};
    check_lazy_cancelled(cancelled)?;
    // Legacy's `process.cwd()` is always absolute. Canonicalize up front
    // (the same `resolve_memory_path` every other loader path uses) so a
    // relative cwd cannot reach `lazy_absolute_path`: `host_resolve`
    // resolves a relative segment against the *process* cwd, doubling the
    // path (`target/a/project/target/a/project/...`) and making every
    // glob/within comparison miss. The target is canonicalized the same
    // way for the same reason: test targets are built by joining a
    // (possibly relative) cwd, so joining them against the canonical cwd
    // would double them instead. For absolute inputs this is a no-op
    // modulo symlink/verbatim canonicalization, which the loader already
    // applies to every file it reads.
    let cwd = resolve_memory_path(&paths.cwd);
    let target = lazy_absolute_path(&resolve_memory_path(target), &cwd);
    if !lazy_target_allowed(&target, &cwd, &options.additional_directories) {
        return Ok(Vec::new());
    }
    let additional_roots: Vec<_> = options
        .additional_directories
        .iter()
        .map(|root| resolve_memory_path(root))
        .collect();
    if !options.discover_standard
        && !additional_roots
            .iter()
            .any(|root| lazy_path_within(&target, root))
    {
        return Ok(Vec::new());
    }
    validate_lazy_exclusions(&options.exclude_patterns)?;
    let mut include_roots = additional_roots.clone();
    if options.discover_standard {
        include_roots.push(cwd.clone());
    }
    let mut loader = LazyInstructionLoader {
        cwd: &cwd,
        include_roots,
        exclusions: &options.exclude_patterns,
        cancelled,
        processed: HashSet::new(),
    };
    let mut result = Vec::new();
    if options.discover_standard {
        result.extend(loader.rules(
            &paths.managed_claude_rules_dir(),
            MemoryType::Managed,
            true,
            &target,
        )?);
        if is_enabled(enabled, SettingSource::User) {
            for rules in user_rule_dirs(paths) {
                result.extend(loader.rules(&rules, MemoryType::User, true, &target)?);
            }
        }
    }
    // Process outer conditional rules before closer, Read-specific guidance.
    // Only the directories below the working root need unconditional files:
    // the rest were already loaded at startup.
    let candidates = project_instructions(enabled);
    let Some(parent) = target.parent() else {
        return Ok(result);
    };
    for directory in memory_ancestor_chain(parent) {
        let standard_nested = options.discover_standard
            && lazy_path_key(&directory) != lazy_path_key(&cwd)
            && lazy_path_within(&directory, &cwd);
        let extra_nested = additional_roots.iter().any(|root| {
            lazy_path_key(&directory) != lazy_path_key(root) && lazy_path_within(&directory, root)
        });
        let nested = standard_nested || extra_nested;
        let standard_ancestor = options.discover_standard
            && (lazy_path_key(&directory) == lazy_path_key(&cwd)
                || (options.walk_ancestors && lazy_path_within(&cwd, &directory)));
        let extra_root = additional_roots
            .iter()
            .any(|root| lazy_path_key(&directory) == lazy_path_key(root));
        if !nested && !standard_ancestor && !extra_root {
            continue;
        }
        for candidate in &candidates {
            match candidate {
                ProjectInstruction::File(path, kind) if nested => {
                    if let Some(read) = loader.read_file(directory.join(path), *kind, None)? {
                        loader.expand(read, 0, None, &mut result)?;
                    }
                }
                ProjectInstruction::File(..) => continue,
                ProjectInstruction::Rules(path) => result.extend(loader.rules(
                    &directory.join(path),
                    MemoryType::Project,
                    !nested,
                    &target,
                )?),
            }
        }
    }
    check_lazy_cancelled(cancelled)?;
    Ok(result)
}

struct LazyInstructionLoader<'a> {
    cwd: &'a Path,
    include_roots: Vec<PathBuf>,
    exclusions: &'a [String],
    cancelled: &'a dyn Fn() -> bool,
    processed: HashSet<String>,
}

impl LazyInstructionLoader<'_> {
    fn read_file(
        &self,
        path: PathBuf,
        kind: crate::config::MemoryType,
        parent: Option<&Path>,
    ) -> Result<Option<InstructionRead>> {
        check_lazy_cancelled(self.cancelled)?;
        if self.processed.contains(&lazy_path_key(&path))
            || memory_is_excluded(&path, kind, self.exclusions)
            || !lazy_text_file(&path)
        {
            return Ok(None);
        }
        let resolved = resolve_memory_path(&path);
        if self.processed.contains(&lazy_path_key(&resolved))
            || !fs::metadata(&resolved).is_ok_and(|metadata| metadata.is_file())
        {
            return Ok(None);
        }
        let bytes = match read_memory_file_bytes(&resolved) {
            Ok(bytes) => bytes,
            Err(error @ MemoryReadError::TooLarge { .. }) => {
                return Err(anyhow::Error::new(error));
            }
            Err(MemoryReadError::Io(_)) => return Ok(None),
        };
        check_lazy_cancelled(self.cancelled)?;
        let raw = String::from_utf8_lossy(&bytes).into_owned();
        let globs = lazy_frontmatter_globs(&raw, &path)?;
        let (_, body) = parse_memory_frontmatter(&raw);
        let (content, _) = strip_html_comments(&body);
        if content.trim().is_empty() {
            return Ok(None);
        }
        let partial_view = content != raw;
        Ok(Some(InstructionRead {
            file: MemoryFile {
                path,
                kind,
                content,
                parent: parent.map(Path::to_owned),
                globs: (!globs.is_empty()).then_some(globs),
            },
            raw_content: raw,
            partial_view,
        }))
    }

    // Only selected rules claim paths. Record each parent before its children
    // so cycles stop and shared includes follow the first applicable rule.
    fn expand(
        &mut self,
        read: InstructionRead,
        depth: usize,
        scope: Option<(&Path, &Path)>,
        result: &mut Vec<InstructionRead>,
    ) -> Result<()> {
        check_lazy_cancelled(self.cancelled)?;
        let path = read.file.path.clone();
        let resolved = resolve_memory_path(&path);
        if !self.processed.insert(lazy_path_key(&resolved)) {
            return Ok(());
        }
        self.processed.insert(lazy_path_key(&path));
        let kind = read.file.kind;
        let includes = memory_includes(&read.file.content, &resolved);
        result.push(read);
        if depth + 1 >= MAX_MEMORY_INCLUDE_DEPTH {
            return Ok(());
        }
        for include in includes {
            check_lazy_cancelled(self.cancelled)?;
            if kind != crate::config::MemoryType::User
                && ![include.clone(), resolve_memory_path(&include)]
                    .iter()
                    .all(|path| {
                        self.include_roots
                            .iter()
                            .any(|root| lazy_path_within(path, root))
                    })
            {
                continue;
            }
            let Some(child) = self.read_file(include, kind, Some(&path))? else {
                continue;
            };
            if let Some(globs) = child.file.globs.as_ref() {
                match scope {
                    Some((base, target)) if !lazy_globs_match(base, target, globs)? => continue,
                    // Like startup files, nested documents leave scoped
                    // rules to their owning directory's scan.
                    None if is_memory_rule_path(&resolve_memory_path(&child.file.path)) => continue,
                    _ => {}
                }
            }
            self.expand(child, depth + 1, scope, result)?;
        }
        Ok(())
    }

    fn rules(
        &mut self,
        rules_dir: &Path,
        kind: crate::config::MemoryType,
        conditional_only: bool,
        target: &Path,
    ) -> Result<Vec<InstructionRead>> {
        let mut candidates = Vec::new();
        self.walk_rules(rules_dir, kind, &mut HashSet::new(), &mut candidates)?;
        let base = if kind == crate::config::MemoryType::Project {
            rules_dir
                .parent()
                .and_then(Path::parent)
                .unwrap_or(self.cwd)
        } else {
            self.cwd
        };
        let mut result = Vec::new();
        let scope = Some((base, target));
        let mut conditional = Vec::new();
        for read in candidates {
            check_lazy_cancelled(self.cancelled)?;
            match read.file.globs.as_ref() {
                None if !conditional_only => self.expand(read, 0, scope, &mut result)?,
                Some(globs) if lazy_globs_match(base, target, globs)? => {
                    conditional.push(read);
                }
                _ => {}
            }
        }
        for read in conditional {
            self.expand(read, 0, scope, &mut result)?;
        }
        Ok(result)
    }

    fn walk_rules(
        &self,
        directory: &Path,
        kind: crate::config::MemoryType,
        visited: &mut HashSet<String>,
        out: &mut Vec<InstructionRead>,
    ) -> Result<()> {
        check_lazy_cancelled(self.cancelled)?;
        let directory = resolve_memory_path(directory);
        if !visited.insert(lazy_path_key(&directory)) {
            return Ok(());
        }
        let Ok(entries) = fs::read_dir(&directory) else {
            return Ok(());
        };
        let mut entries: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        entries.sort();
        for entry in entries {
            check_lazy_cancelled(self.cancelled)?;
            let path = resolve_memory_path(&entry);
            let Ok(metadata) = fs::metadata(&path) else {
                continue;
            };
            if metadata.is_dir() {
                self.walk_rules(&path, kind, visited, out)?;
            } else if metadata.is_file()
                && entry
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().ends_with(".md"))
            {
                out.extend(self.read_file(path, kind, None)?);
            }
        }
        Ok(())
    }
}

fn check_lazy_cancelled(cancelled: &dyn Fn() -> bool) -> Result<()> {
    if cancelled() {
        bail!("lazy instruction loading cancelled");
    }
    Ok(())
}

fn lazy_absolute_path(path: &Path, cwd: &Path) -> PathBuf {
    let path = strip_windows_verbatim_prefix(path);
    let cwd = strip_windows_verbatim_prefix(cwd);
    PathBuf::from(crate::sandbox::host_resolve(
        &[&path.to_string_lossy()],
        &cwd.to_string_lossy(),
        cfg!(windows),
    ))
}

pub(crate) fn lazy_path_key(path: &Path) -> String {
    crate::sandbox::host_normalize(
        &strip_windows_verbatim_prefix(path).to_string_lossy(),
        cfg!(windows),
    )
    .to_lowercase()
}

fn lazy_path_within(path: &Path, root: &Path) -> bool {
    // The source permission boundary is case-insensitive on every platform.
    let path = lazy_path_key(path).replace('\\', "/").to_lowercase();
    let root = lazy_path_key(root).replace('\\', "/").to_lowercase();
    path == root || path.starts_with(&format!("{}/", root.trim_end_matches('/')))
}

fn lazy_target_allowed(target: &Path, cwd: &Path, additional: &[PathBuf]) -> bool {
    let text = target.to_string_lossy();
    if text.starts_with("//") || text.starts_with("\\\\") || text.contains('\0') {
        return false;
    }
    // Canonicalize every input first (see `load_lazy_instructions`): a
    // relative root joined against a (possibly relative) cwd doubles the
    // path, and the within checks below then compare doubled lexical
    // paths against canonical ones and miss in both directions.
    let cwd = resolve_memory_path(cwd);
    let canonical_roots: Vec<PathBuf> = std::iter::once(cwd.clone())
        .chain(additional.iter().map(|root| resolve_memory_path(root)))
        .collect();
    let mut roots = Vec::new();
    for root in &canonical_roots {
        let root = lazy_absolute_path(root, &cwd);
        roots.push(resolve_memory_path(&root));
        roots.push(root);
    }
    // The lexical leg is absolutized against the process cwd (legacy
    // `process.cwd()`), never against the canonical `cwd` above: a
    // relative target already carries the cwd prefix, so joining it
    // against `cwd` would double it.
    let lexical = if target.is_absolute() {
        target.to_owned()
    } else {
        std::env::current_dir().unwrap_or_default().join(target)
    };
    [lexical, resolve_memory_path(target)]
        .iter()
        .all(|path| roots.iter().any(|root| lazy_path_within(path, root)))
}

fn lazy_text_file(path: &Path) -> bool {
    let Some(extension) = path.extension().and_then(|extension| extension.to_str()) else {
        return true;
    };
    matches!(
        extension.to_lowercase().as_str(),
        "md" | "txt"
            | "text"
            | "json"
            | "yaml"
            | "yml"
            | "toml"
            | "xml"
            | "csv"
            | "html"
            | "htm"
            | "css"
            | "scss"
            | "sass"
            | "less"
            | "js"
            | "ts"
            | "tsx"
            | "jsx"
            | "mjs"
            | "cjs"
            | "mts"
            | "cts"
            | "py"
            | "pyi"
            | "pyw"
            | "rb"
            | "erb"
            | "rake"
            | "go"
            | "rs"
            | "java"
            | "kt"
            | "kts"
            | "scala"
            | "c"
            | "cpp"
            | "cc"
            | "cxx"
            | "h"
            | "hpp"
            | "hxx"
            | "cs"
            | "swift"
            | "sh"
            | "bash"
            | "zsh"
            | "fish"
            | "ps1"
            | "bat"
            | "cmd"
            | "env"
            | "ini"
            | "cfg"
            | "conf"
            | "config"
            | "properties"
            | "sql"
            | "graphql"
            | "gql"
            | "proto"
            | "vue"
            | "svelte"
            | "astro"
            | "ejs"
            | "hbs"
            | "pug"
            | "jade"
            | "php"
            | "pl"
            | "pm"
            | "lua"
            | "r"
            | "dart"
            | "ex"
            | "exs"
            | "erl"
            | "hrl"
            | "clj"
            | "cljs"
            | "cljc"
            | "edn"
            | "hs"
            | "lhs"
            | "elm"
            | "ml"
            | "mli"
            | "f"
            | "f90"
            | "f95"
            | "for"
            | "cmake"
            | "make"
            | "makefile"
            | "gradle"
            | "sbt"
            | "rst"
            | "adoc"
            | "asciidoc"
            | "org"
            | "tex"
            | "latex"
            | "lock"
            | "log"
            | "diff"
            | "patch"
    )
}

fn validate_lazy_exclusions(patterns: &[String]) -> Result<()> {
    for pattern in patterns.iter().filter(|pattern| !pattern.is_empty()) {
        if ["!(", "@(", "+(", "?(", "*("]
            .iter()
            .any(|token| pattern.contains(token))
        {
            bail!("unsupported CLAUDE.md exclusion pattern: {pattern}");
        }
        globset::GlobBuilder::new(pattern.replace('\\', "/").trim_start_matches('!'))
            .literal_separator(true)
            .backslash_escape(false)
            .build()
            .with_context(|| format!("invalid CLAUDE.md exclusion pattern: {pattern}"))?;
    }
    Ok(())
}

fn lazy_frontmatter_globs(raw: &str, path: &Path) -> Result<Vec<String>> {
    let (fields, _) = parse_memory_frontmatter(raw);
    static HEADER: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let header = HEADER
        .get_or_init(|| Regex::new(r"(?s)^---\s*\n(.*?)---\s*\n?").unwrap())
        .captures(raw.trim_start_matches('\u{feff}'))
        .and_then(|captures| captures.get(1))
        .map_or("", |matched| matched.as_str());
    let path_lines: Vec<&str> = header
        .lines()
        .filter(|line| {
            let line = line.trim_start();
            line.split_once(':')
                .is_some_and(|(key, _)| matches!(key.trim(), "paths" | "'paths'" | "\"paths\""))
        })
        .collect();
    if path_lines.len() > 1
        || path_lines.iter().any(|line| !line.starts_with("paths:"))
        || (!path_lines.is_empty() && header.contains('&'))
        || (!path_lines.is_empty() && !fields.contains_key("paths"))
        || header.trim_start().starts_with(['{', '['])
    {
        bail!(
            "unsupported lazy instruction paths YAML in {}",
            path.display()
        );
    }
    let Some(value) = fields.get("paths") else {
        return Ok(Vec::new());
    };
    let value = value.trim();
    if value.is_empty() {
        let has_nested_value = header
            .lines()
            .skip_while(|line| !line.starts_with("paths:"))
            .skip(1)
            .take_while(|line| line.starts_with([' ', '\t', '-']))
            .any(|line| !line.trim().is_empty());
        if !has_nested_value {
            return Ok(Vec::new());
        }
    }
    if value.is_empty() || value.starts_with(['[', '{', '|', '>', '&', '!']) {
        bail!(
            "unsupported lazy instruction paths YAML in {}",
            path.display()
        );
    }
    if matches!(value, "null" | "Null" | "NULL" | "~" | "true" | "false")
        || value.parse::<f64>().is_ok()
    {
        return Ok(Vec::new());
    }
    let value = if value.starts_with('"') {
        serde_json::from_str::<String>(value).with_context(|| {
            format!(
                "unsupported lazy instruction paths YAML in {}",
                path.display()
            )
        })?
    } else if value.starts_with('\'') {
        let Some(body) = value
            .strip_prefix('\'')
            .and_then(|value| value.strip_suffix('\''))
        else {
            bail!(
                "unsupported lazy instruction paths YAML in {}",
                path.display()
            );
        };
        body.replace("''", "'")
    } else {
        if value.contains(" #") || value.contains(": ") {
            bail!(
                "unsupported lazy instruction paths YAML in {}",
                path.display()
            );
        }
        value.to_owned()
    };
    let globs = frontmatter_globs(&HashMap::from([("paths".into(), value)]));
    for glob in &globs {
        if glob.starts_with(['!', '#'])
            || glob.contains(['[', ']', '\\'])
            || glob.chars().any(char::is_control)
            || ["!(", "@(", "+(", "?(", "*("]
                .iter()
                .any(|token| glob.contains(token))
        {
            bail!("unsupported lazy instruction paths pattern: {glob}");
        }
    }
    Ok(globs)
}

fn lazy_globs_match(base: &Path, target: &Path, globs: &[String]) -> Result<bool> {
    // Canonicalize first (see `load_lazy_instructions`): with a relative
    // base, `lazy_absolute_path(base, base)` resolves against the process
    // cwd and doubles the path, so the strip below can never match. A
    // target that does not exist yet (the common glob case: a file about
    // to be touched) cannot canonicalize, so it is absolutized lexically
    // against the process cwd instead — `Node resolve` semantics.
    let absolutize = |path: &Path| {
        let resolved = resolve_memory_path(path);
        if resolved.is_absolute() {
            resolved
        } else {
            std::env::current_dir().unwrap_or_default().join(resolved)
        }
    };
    let base = lazy_absolute_path(&absolutize(base), &absolutize(base));
    let target = lazy_absolute_path(&absolutize(target), &base);
    let Ok(relative) = target.strip_prefix(&base) else {
        return Ok(false);
    };
    let relative = relative.to_string_lossy().replace('\\', "/");
    if relative.is_empty() || relative.starts_with("..") {
        return Ok(false);
    }
    if !relative.is_ascii() && globs.iter().any(|glob| glob.contains('?')) {
        bail!("unsupported non-ASCII lazy instruction ? matching");
    }
    // npm ignore defaults to ignorecase=true; a leading slash is anchored,
    // and a trailing slash only matches a directory ancestor of the file.
    let relative = relative.to_lowercase();
    let segments: Vec<&str> = relative.split('/').collect();
    Ok(globs.iter().any(|glob| {
        let glob = glob.to_lowercase();
        let directory_only = glob.ends_with('/');
        let anchored = glob.starts_with('/') || glob.trim_end_matches('/').contains('/');
        let glob = glob.trim_matches('/');
        let limit = segments.len().saturating_sub(usize::from(directory_only));
        if !anchored {
            return segments[..limit]
                .iter()
                .any(|segment| segment_match(glob, segment));
        }
        let pattern: Vec<&str> = glob.split('/').collect();
        (1..=limit).any(|count| match_segments(&pattern, &segments[..count]))
    }))
}

/// Conditional rules matching one target path: `.claude/rules/*.md` under each
/// ancestor whose `paths:` glob matches the target relative to that ancestor.
/// This is `processConditionedMdRules`, used when a tool touches a file deep in
/// the tree and a scoped rule applies.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn conditional_rules_for_target(
    paths: &crate::config::SettingsPaths,
    target: &Path,
) -> Vec<MemoryFile> {
    use crate::config::MemoryType;
    let mut processed: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    let directories = memory_ancestor_chain(&paths.cwd);
    for directory in directories.iter() {
        for config_dir in PROJECT_CONFIG_DIRS {
            let rules_dir = directory.join(config_dir).join("rules");
            let mut stack = vec![rules_dir];
            while let Some(dir) = stack.pop() {
                let Ok(entries) = fs::read_dir(&dir) else {
                    continue;
                };
                let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
                children.sort();
                for path in children {
                    if path.is_dir() {
                        stack.push(path);
                        continue;
                    }
                    if !path
                        .extension()
                        .and_then(|value| value.to_str())
                        .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
                    {
                        continue;
                    }
                    let Ok(raw) = read_memory_file_text(&path) else {
                        continue;
                    };
                    let (fields, _) = parse_memory_frontmatter(&raw);
                    let globs = frontmatter_globs(&fields);
                    if globs.is_empty() {
                        continue;
                    }
                    if !globs_match(directory, target, &globs) {
                        continue;
                    }
                    push_memory_file(path, MemoryType::Project, &mut processed, &mut out, 0);
                }
            }
        }
    }
    out
}

/// Do any of a rule's `paths:` globs cover `target`, relative to the directory
/// that owns `.claude/rules`? A target outside that base can never match.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn globs_match(base: &Path, target: &Path, globs: &[String]) -> bool {
    let resolved_target = resolve_memory_path(target);
    let relative = match target
        .strip_prefix(base)
        .or_else(|_| resolved_target.strip_prefix(base))
    {
        Ok(relative) => relative.to_path_buf(),
        Err(_) => return false,
    };
    let text = relative.to_string_lossy().replace('\\', "/");
    let text = text.trim_start_matches('/');
    if text.is_empty() || text.starts_with("..") {
        return false;
    }
    // `ignore().add(globs).ignores(relativePath)` — the legacy matcher is
    // gitignore-style, where `*` never crosses a `/`. The `glob` crate's
    // pattern does cross, so it cannot be used here.
    globs.iter().any(|glob| gitignore_style_match(glob, text))
}

/// Gitignore-style match against a `/`-separated relative path.
///
/// * A slash-free pattern matches at any depth, as the final segment or as an
///   ancestor directory segment — which is what lets a `src/**` rule (whose
///   `/**` `splitPathInFrontmatter` already dropped) still cover
///   `src/deep/file.md`.
/// * A slash-bearing pattern is anchored at the base directory, and matches the
///   whole path or any directory prefix of it, so `.claude/rules` covers
///   `.claude/rules/a/b.md`.
/// * `**` as a whole segment spans any number of segments; `*` and `?` stay
///   inside one segment.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn gitignore_style_match(pattern: &str, path: &str) -> bool {
    let pattern = pattern.trim_start_matches('/');
    let path = path.trim_start_matches('/');
    let pattern_segments: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let path_segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if pattern_segments.is_empty() || path_segments.is_empty() {
        return false;
    }
    if !pattern.contains('/') {
        return path_segments
            .iter()
            .any(|segment| segment_match(pattern, segment));
    }
    (1..=path_segments.len())
        .any(|prefix| match_segments(&pattern_segments, &path_segments[..prefix]))
}

fn match_segments(pattern: &[&str], path: &[&str]) -> bool {
    let Some(head) = pattern.first() else {
        return path.is_empty();
    };
    if *head == "**" {
        // `**` spans zero or more whole segments.
        for consumed in 0..=path.len() {
            if match_segments(&pattern[1..], &path[consumed..]) {
                return true;
            }
        }
        return false;
    }
    let Some(first) = path.first() else {
        return false;
    };
    segment_match(head, first) && match_segments(&pattern[1..], &path[1..])
}

/// Match one path segment against a pattern segment: `*` any run of
/// characters, `?` exactly one, `{a,b}` alternation.
pub fn segment_match(pattern: &str, text: &str) -> bool {
    match_pattern(pattern.as_bytes(), text.as_bytes())
}

fn match_pattern(pattern: &[u8], text: &[u8]) -> bool {
    // Expand a brace group first; `{}` is an alternation, not a character class.
    if let Some(start) = pattern.iter().position(|byte| *byte == b'{')
        && let Some(end) = pattern[start..].iter().position(|byte| *byte == b'}')
    {
        let end = start + end;
        let (prefix, rest) = pattern.split_at(end + 1);
        let body = &prefix[start + 1..prefix.len() - 1];
        for option in body.split(|byte| *byte == b',') {
            let mut candidate = Vec::with_capacity(pattern.len());
            candidate.extend_from_slice(&pattern[..start]);
            candidate.extend_from_slice(option);
            candidate.extend_from_slice(rest);
            if match_pattern(&candidate, text) {
                return true;
            }
        }
        return false;
    }
    match (pattern.first(), text.first()) {
        (None, _) => text.is_empty(),
        (Some(b'*'), _) => {
            for skipped in 0..=text.len() {
                if match_pattern(&pattern[1..], &text[skipped..]) {
                    return true;
                }
            }
            false
        }
        (Some(b'?'), Some(_)) => match_pattern(&pattern[1..], &text[1..]),
        (Some(expected), Some(actual)) if expected == actual => {
            match_pattern(&pattern[1..], &text[1..])
        }
        _ => false,
    }
}

#[cfg(test)]
mod project_instruction_tests {
    use super::*;
    use crate::config::{SettingSource, SettingsPaths};

    #[test]
    fn nested_instructions_follow_the_read_path_and_respect_exclusions() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let paths = SettingsPaths::from_parts(root, root, root, root.join("managed"));
        let target = root.join("src/deep/target.py");
        fs::create_dir_all(target.parent().unwrap())?;
        fs::write(&target, "pass")?;
        fs::write(root.join("AGENTS.md"), "root")?;
        fs::write(root.join("src/AGENTS.md"), "parent")?;
        fs::write(root.join("src/deep/AGENTS.md"), "child")?;
        fs::write(root.join("src/deep/CLAUDE.local.md"), "local")?;
        let mut options = MemoryLoadOptions {
            walk_ancestors: false,
            ..Default::default()
        };
        let sources = &[SettingSource::Project, SettingSource::Local];
        let eager = load_memory_files_with_options(&paths, sources, &options);
        assert_eq!(eager.len(), 1);
        assert_eq!(eager[0].content, "root");
        let nested = load_lazy_instructions(&paths, sources, &options, &target, &|| false)?;
        let contents: Vec<_> = nested.iter().map(|r| r.file.content.trim()).collect();
        assert_eq!(contents, ["parent", "child", "local"]);

        options.exclude_patterns.push("**/AGENTS.md".into());
        assert!(load_memory_files_with_options(&paths, sources, &options).is_empty());
        let nested = load_lazy_instructions(&paths, sources, &options, &target, &|| false)?;
        assert_eq!(nested.len(), 1);
        assert_eq!(nested[0].file.content.trim(), "local");
        Ok(())
    }

    #[test]
    fn explicit_roots_respect_project_source_without_loading_local_overrides() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let paths = SettingsPaths::from_parts(root, root, root, root.join("managed"));
        let extra = root.join("extra");
        fs::create_dir_all(extra.join(".codeness/rules"))?;
        fs::write(extra.join("AGENTS.md"), "additional")?;
        fs::write(extra.join(".codeness/rules/common.md"), "rule")?;
        fs::write(extra.join("CLAUDE.local.md"), "local")?;
        let options = MemoryLoadOptions {
            discover_standard: false,
            additional_directories: vec![extra.clone(), extra],
            ..Default::default()
        };
        assert!(
            load_memory_files_with_options(&paths, &[SettingSource::Local], &options).is_empty()
        );
        let sources = &[SettingSource::Project, SettingSource::Local];
        let files = load_memory_files_with_options(&paths, sources, &options);
        let contents: Vec<_> = files.iter().map(|file| file.content.as_str()).collect();
        assert_eq!(contents, ["additional", "rule"]);
        Ok(())
    }
}

#[cfg(test)]
mod access_mode_tests {
    use super::*;

    #[test]
    fn only_builtin_explore_and_plan_receive_read_only_capability() {
        let definitions = built_in_agents_for(BuiltinAgentGates::all());
        for name in ["Explore", "Plan"] {
            let definition = definitions
                .iter()
                .find(|definition| definition.agent_type == name)
                .expect("gated built-in must be present");
            assert_eq!(definition.access_mode, SubagentAccessMode::ReadOnly);
        }
        assert_eq!(
            definitions
                .iter()
                .find(|definition| definition.agent_type == "general-purpose")
                .expect("general-purpose built-in must be present")
                .access_mode,
            SubagentAccessMode::Standard
        );
    }

    #[test]
    fn explore_and_plan_resolve_only_local_read_tools_and_carry_the_mode() {
        let available_tools = [
            "Read",
            "Glob",
            "Grep",
            "Bash",
            "PowerShell",
            "mcp__fs__write_file",
            "Edit",
            "Write",
            "ToolSearch",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
        let options = SubagentRunOptions {
            available_tools,
            cwd: PathBuf::from("E:/workspace"),
            parent_session_id: "session".into(),
            permission_mode: Some("bypassPermissions".into()),
            ..SubagentRunOptions::default()
        };
        let input = AgentToolInput {
            description: "read-only audit".into(),
            prompt: "inspect source".into(),
            subagent_type: None,
            model: None,
            model_tier: None,
            effort: None,
            run_in_background: false,
            name: None,
            team_name: None,
            mode: None,
            isolation: None,
            cwd: None,
        };
        let definitions = built_in_agents_for(BuiltinAgentGates::all());
        for name in ["Explore", "Plan"] {
            let definition = definitions
                .iter()
                .find(|definition| definition.agent_type == name)
                .expect("gated built-in must be present");
            let resolved = resolve_agent_tools(definition, &options.available_tools, false);
            assert_eq!(resolved.resolved_tools, ["Read", "Glob", "Grep"]);
            let request = build_subagent_request(definition, &input, &options, "agent");
            assert_eq!(request.access_mode, SubagentAccessMode::ReadOnly);
            assert_eq!(
                request.permission_mode.as_deref(),
                Some("bypassPermissions")
            );
            assert_eq!(request.tools, resolved.resolved_tools);
        }
    }
}
