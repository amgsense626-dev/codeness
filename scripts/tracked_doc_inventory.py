#!/usr/bin/env python3
"""Inventory publication docs, local guidance, and named Rust prompt sources.

The default publication scope verifies every tracked file against the source
manifest. Working-tree scope includes selected local guidance. Repository scope
includes all document and rule filenames outside the reported directory
exclusions, with optional archive discovery. Named embedded Rust prompt symbols
are listed separately from file prose. Semantic review imports verify the
reviewed source hashes and line ranges. Keyword labels and full-line indexes
remain discovery aids with an explicit pending semantic-review status.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import stat
import subprocess
import sys
from datetime import datetime, timezone
from pathlib import Path, PurePosixPath
from typing import Any

MANIFEST = "SOURCE-MANIFEST.json"
DOC_SUFFIXES = {".md", ".markdown", ".mdc", ".mdx", ".adoc", ".txt", ".rst", ".rules"}
RULE_NAMES = {".cursorrules", ".clinerules", ".windsurfrules"}
DOCUMENT_NAMES = {"license"}
CLAIM_CATEGORIES = {"restates_code", "mechanically_enforceable", "judgment"}
TEMPLATE_SUFFIXES = {".json", ".toml", ".yaml", ".yml"}
RUST_PROMPT_ROOTS = ("rust/prompts/",)
# Rust source is not scanned for prose. This registry names only prompt symbols
# known to be sent to an agent at runtime. Each row records the containing source
# file as provenance. Claim classes are human-reviewed, source-level judgments
# that prompt-policy assertions are a mix of executable contract candidates and
# irreducible behavioral guidance. They are not extracted or verified here.
EMBEDDED_AGENT_PROMPT_SOURCES = (
    {
        "path": "rust/agents.rs",
        "symbols": (
            {"name": "GENERAL_PURPOSE_GUIDELINES", "kind": "agent_prompt_fragment", "classification": "irreducible_judgment_with_mechanical_runtime_gates", "basis": "task-quality guidance is judgment; available tools and agent lifecycle are executable"},
            {"name": "explore_system_prompt", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "read-only capability claims need runtime enforcement; exploration strategy is judgment"},
            {"name": "plan_system_prompt", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "read-only capability claims need runtime enforcement; planning strategy is judgment"},
            {"name": "claude_code_guide_base_prompt", "kind": "agent_prompt_builder", "classification": "irreducible_judgment_with_mechanical_rendering", "basis": "setup guidance is judgment; prompt composition is executable"},
            {"name": "STATUSLINE_SYSTEM_PROMPT", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "settings format and tool behavior can be validated; conversion decisions are judgment"},
        ),
    },
    {
        "path": "rust/system_prompt.rs",
        "symbols": (
            {"name": "DEFAULT_AGENT_PROMPT", "classification": "irreducible_judgment_with_mechanical_rendering", "basis": "task-quality guidance is judgment; prompt composition is executable"},
            {"name": "ENHANCE_SYSTEM_PROMPT_NOTES", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "path and formatting rules need behavior probes; communication choices are judgment"},
            {"name": "ARTIFACT_GUIDANCE", "classification": "irreducible_judgment", "basis": "artifact quality guidance requires evaluation"},
        ),
    },
    {
        "path": "rust/tools/bash_prompt.rs",
        "symbols": (
            {"name": "function_description", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "git and shell safety claims need dispatch checks; command-use advice is judgment"},
            {"name": "PROMPT_HEAD", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "shell capability and timeout facts can be tested; usage advice is judgment"},
            {"name": "PROMPT_BULLETS", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "advertised execution behavior can be compared to tool options; usage advice is judgment"},
            {"name": "GIT_HEAD", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "git mutation policy needs enforcement; workflow tradeoffs are judgment"},
            {"name": "GIT_BODY", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "git mutation policy needs enforcement; review heuristics are judgment"},
        ),
    },
    {
        "path": "rust/tools/mod.rs",
        "symbols": (
            {"name": "POWERSHELL_TOOL_DESCRIPTION", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "command semantics and permission boundaries can be tested; interaction advice is judgment"},
        ),
    },
    {
        "path": "rust/tools/team.rs",
        "symbols": (
            {"name": "DESCRIPTION_CREATE", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "agent capability claims need enforcement; collaboration guidance is judgment"},
            {"name": "DESCRIPTION_DELETE", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "deletion scope can be validated at dispatch; task selection is judgment"},
            {"name": "DESCRIPTION_SEND_MESSAGE", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "tool schema and delivery boundaries are executable; message content is judgment"},
        ),
    },
    {
        "path": "rust/tools/brief_tool.rs",
        "symbols": (
            {"name": "BRIEF_TOOL_PROMPT", "kind": "tool_description", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "message schema is executable; communication choices are judgment"},
        ),
    },
    {
        "path": "rust/tools/discover_skills.rs",
        "symbols": (
            {"name": "DESCRIPTION", "kind": "tool_description", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "skill discovery gates are executable; discovery advice is judgment"},
        ),
    },
    {
        "path": "rust/tools/lsp_tool.rs",
        "symbols": (
            {"name": "DESCRIPTION", "kind": "tool_description", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "tool schema and invocation are executable; diagnostic prioritization is judgment"},
        ),
    },
    {
        "path": "rust/tools/remote_trigger.rs",
        "symbols": (
            {"name": "PROMPT", "kind": "tool_description", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "action routes are code-defined; action selection is judgment"},
        ),
    },
    {
        "path": "rust/tools/synthetic_output.rs",
        "symbols": (
            {"name": "PROMPT", "kind": "tool_description", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "output schema and call-count contract are enforceable; response content is task-dependent"},
        ),
    },
    {
        "path": "rust/tools/background_tasks.rs",
        "symbols": (
            {"name": "TASK_STOP_DESCRIPTION", "kind": "tool_description", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "task actions are schema-defined; cancellation choices are judgment"},
            {"name": "TASK_OUTPUT_DESCRIPTION", "kind": "tool_description", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "output retrieval path is code-defined; use of results is judgment"},
        ),
    },
    {
        "path": "rust/tools/config_tool.rs",
        "symbols": (
            {"name": "CONFIG_PROMPT", "kind": "tool_description", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "configuration schema and writes are executable; setting choices are judgment"},
        ),
    },
    {
        "path": "rust/tools/sleep_tool.rs",
        "symbols": (
            {"name": "PROMPT", "kind": "tool_description", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "duration and interruption behavior are executable; wait decisions are judgment"},
        ),
    },
    {
        "path": "rust/tools/tungsten.rs",
        "symbols": (
            {"name": "PROMPT", "kind": "tool_description", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "tool availability is gated; fallback choice depends on task context"},
        ),
    },
    {
        "path": "rust/tools/send_user_file.rs",
        "symbols": (
            {"name": "DESCRIPTION", "kind": "tool_description", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "attachment types and transfer path are executable; sharing decisions are judgment"},
        ),
    },
    {
        "path": "rust/tools/cron.rs",
        "symbols": (
            {"name": "build_cron_create_prompt", "kind": "tool_description_builder", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "schedule schema and feature gates are executable; scheduling decisions are judgment"},
            {"name": "build_cron_delete_prompt", "kind": "tool_description_builder", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "delete contract is executable; deciding when to cancel is judgment"},
            {"name": "build_cron_list_prompt", "kind": "tool_description_builder", "classification": "mechanically_enforceable", "basis": "listing fields and feature gates are code-defined"},
        ),
    },
    {
        "path": "rust/tools/web_search.rs",
        "symbols": (
            {"name": "web_search_prompt", "kind": "tool_description_builder", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "date and search limits are code-defined; source selection is judgment"},
        ),
    },
    {
        "path": "rust/skills.rs",
        "symbols": (
            {"name": "VERIFY_PROMPT", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "verification request shape is testable; assessment quality is judgment"},
            {"name": "SIMPLIFY_PROMPT", "classification": "irreducible_judgment_with_mechanical_runtime_gates", "basis": "review choices are judgment; skill registration and gating are executable"},
            {"name": "REMEMBER_PROMPT", "classification": "irreducible_judgment_with_mechanical_runtime_gates", "basis": "memory relevance is judgment; storage and rendering behavior are executable"},
            {"name": "SKILLIFY_PROMPT", "classification": "irreducible_judgment_with_mechanical_runtime_gates", "basis": "skill authoring choices are judgment; output parsing and registration are executable"},
            {"name": "UPDATE_CONFIG_PROMPT", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "settings schema and writes are executable; configuration choices are judgment"},
            {"name": "BASE_CHROME_PROMPT", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "tool activation and capability claims are testable; interaction choices are judgment"},
            {"name": "CLAUDE_API_PROMPT", "classification": "irreducible_judgment_with_mechanical_runtime_gates", "basis": "task routing is guidance; SDK detection is executable"},
            {"name": "CLAUDE_IN_CHROME_ACTIVATION_MESSAGE", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "activation availability and initial tool names are executable; browser task decisions are judgment"},
            {"name": "KEYBINDINGS_INTRO", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "file write rules can be enforced; binding choices are judgment"},
            {"name": "KEYBINDINGS_KEYSTROKE_SYNTAX", "classification": "mechanically_enforceable", "basis": "syntax examples can be checked against the keybinding parser"},
            {"name": "KEYBINDINGS_INTERACTION", "classification": "mechanically_enforceable", "basis": "merge and override semantics can be tested against keybinding resolution"},
            {"name": "SETTINGS_EXAMPLES_DOCS", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "paths and setting keys are checkable; choice explanations are judgment"},
            {"name": "HOOKS_DOCS", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "schema and execution facts are testable; hook design advice is judgment"},
            {"name": "HOOK_VERIFICATION_FLOW", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "verification sequence and evidence fields are testable; reviewing outcomes is judgment"},
        ),
    },
    {
        "path": "rust/extract_memories.rs",
        "symbols": (
            {"name": "DEFAULT_EXTRACT_SYSTEM_PROMPT", "classification": "irreducible_judgment_with_mechanical_runtime_gates", "basis": "memory selection and writing are judgment; turn limits and tool availability are executable"},
            {"name": "SELECT_MEMORIES_SYSTEM_PROMPT", "classification": "irreducible_judgment_with_mechanical_runtime_gates", "basis": "relevance ranking is judgment; candidate loading is executable"},
        ),
    },
    {
        "path": "rust/auto_mode.rs",
        "symbols": (
            {"name": "default_external_classifier_prompt", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "classifier input/output shape is testable; permission judgment is semantic"},
            {"name": "CRITIQUE_SYSTEM_PROMPT", "classification": "irreducible_judgment_with_mechanical_runtime_gates", "basis": "review quality is judgment; structured output validation is executable"},
        ),
    },
    {
        "path": "rust/auto_dream.rs",
        "symbols": (
            {"name": "build_consolidation_prompt", "classification": "irreducible_judgment_with_mechanical_runtime_gates", "basis": "memory consolidation is judgment; input scope and result parsing are executable"},
        ),
    },
    {
        "path": "rust/agent_summary.rs",
        "symbols": (
            {"name": "build_summary_prompt", "classification": "irreducible_judgment_with_mechanical_runtime_gates", "basis": "summary selection is judgment; transcript boundaries are executable"},
        ),
    },
    {
        "path": "rust/compact.rs",
        "symbols": (
            {"name": "BASE_COMPACT_PROMPT", "classification": "irreducible_judgment_with_mechanical_runtime_gates", "basis": "summarization quality is judgment; summary input boundaries are executable"},
            {"name": "PARTIAL_COMPACT_PROMPT", "classification": "irreducible_judgment_with_mechanical_runtime_gates", "basis": "partial summary quality is judgment; retained-context boundaries are executable"},
            {"name": "PARTIAL_COMPACT_UP_TO_PROMPT", "classification": "irreducible_judgment_with_mechanical_runtime_gates", "basis": "partial summary quality is judgment; stopping-point boundaries are executable"},
        ),
    },
    {
        "path": "rust/hooks.rs",
        "symbols": (
            {"name": "AGENT_HOOK_SYSTEM_PROMPT", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "structured result schema and tool boundary are executable; stop-condition decision is judgment"},
            {"name": "PROMPT_HOOK_SYSTEM_PROMPT", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "JSON result schema is executable; condition assessment is judgment"},
        ),
    },
    {
        "path": "rust/session_memory.rs",
        "symbols": (
            {"name": "DEFAULT_UPDATE_PROMPT", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "note schema and file bounds are executable; session summary choices are judgment"},
        ),
    },
    {
        "path": "rust/prompt_suggestion.rs",
        "symbols": (
            {"name": "SUGGESTION_PROMPT", "classification": "irreducible_judgment_with_mechanical_runtime_gates", "basis": "suggestion relevance is judgment; variant selection is executable"},
        ),
    },
    {
        "path": "rust/insights_facets.rs",
        "symbols": (
            {"name": "FACET_EXTRACTION_PROMPT", "classification": "irreducible_judgment_with_mechanical_runtime_gates", "basis": "facet selection is judgment; output parsing is executable"},
        ),
    },
    {
        "path": "rust/main.rs",
        "symbols": (
            {"name": "DEFAULT_DREAM_SYSTEM_PROMPT", "classification": "irreducible_judgment_with_mechanical_runtime_gates", "basis": "dream content is judgment; consolidation limits and triggers are executable"},
        ),
    },
    {
        "path": "rust/agents.rs",
        "symbols": (
            {"name": "general_purpose_system_prompt", "kind": "system_prompt_builder", "classification": "irreducible_judgment_with_mechanical_runtime_gates", "basis": "agent behavior is judgment; available tools and request context are assembled by code"},
            {"name": "claude_code_guide_system_prompt", "kind": "system_prompt_builder", "classification": "irreducible_judgment_with_mechanical_runtime_gates", "basis": "guide content is judgment; context-derived limits and tool visibility are code-driven"},
            {"name": "MEMORY_INSTRUCTION_PROMPT", "kind": "instruction_constant", "classification": "irreducible_judgment", "basis": "instruction precedence is behavioral guidance; attachment loading uses typed content blocks"},
        ),
    },
    {
        "path": "rust/chrome.rs",
        "symbols": (
            {"name": "chrome_system_prompt", "kind": "system_prompt_builder", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "advertised browser tool availability is code-driven; browsing strategy is judgment"},
        ),
    },
    {
        "path": "rust/command_registry.rs",
        "symbols": (
            {"name": "review_prompt", "kind": "slash_command_prompt", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "argument handling and tool access can be tested; review findings are judgment"},
            {"name": "security_review_prompt", "kind": "slash_command_prompt", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "included security prompt structure is linted; vulnerability assessment is judgment"},
            {"name": "statusline_prompt", "kind": "slash_command_prompt", "classification": "irreducible_judgment_with_mechanical_runtime_gates", "basis": "conversion decisions are judgment; settings writes and tools are runtime mediated"},
            {"name": "init_verifiers_prompt", "kind": "slash_command_prompt", "classification": "irreducible_judgment_with_mechanical_runtime_gates", "basis": "verification choices are judgment; filesystem and command capabilities are mediated"},
            {"name": "init_prompt", "kind": "slash_command_prompt", "classification": "irreducible_judgment_with_mechanical_runtime_gates", "basis": "setup decisions are judgment; actions pass through tools and permissions"},
        ),
    },
    {
        "path": "rust/commands.rs",
        "symbols": (
            {"name": "COMMIT_TEMPLATE", "kind": "slash_command_template", "classification": "irreducible_judgment_with_mechanical_runtime_gates", "basis": "commit message quality is judgment; git operations pass permission gates"},
            {"name": "COMMIT_PUSH_PR_TEMPLATE", "kind": "slash_command_template", "classification": "irreducible_judgment_with_mechanical_runtime_gates", "basis": "release communication is judgment; git operations pass permission gates"},
            {"name": "build_ultraplan_prompt", "kind": "slash_command_prompt_builder", "classification": "irreducible_judgment_with_mechanical_runtime_gates", "basis": "planning choices are judgment; mode and task context are assembled by code"},
            {"name": "pr_comments_prompt", "kind": "slash_command_prompt_builder", "classification": "irreducible_judgment_with_mechanical_runtime_gates", "basis": "review and reply choices are judgment; parameters and dispatch are code-driven"},
        ),
    },
    {
        "path": "rust/prompt_environment.rs",
        "symbols": (
            {"name": "MODEL_FAMILY_DESCRIPTION", "kind": "environment_prompt_fragment", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "model identifiers can be checked against catalog; recommendations are judgment"},
            {"name": "PRODUCT_DESCRIPTION", "kind": "environment_prompt_fragment", "classification": "mechanically_enforceable", "basis": "product identity and implementation language can be checked against metadata"},
            {"name": "FAST_MODE_DESCRIPTION", "kind": "environment_prompt_fragment", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "feature availability can be tested; use advice is judgment"},
            {"name": "WORKTREE_DESCRIPTION", "kind": "environment_prompt_fragment", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "worktree context is observable; command choice is judgment"},
        ),
    },
    {
        "path": "rust/permissions.rs",
        "symbols": (
            {"name": "DENIAL_WORKAROUND_GUIDANCE", "kind": "permission_message_fragment", "classification": "irreducible_judgment_with_mechanical_runtime_gates", "basis": "reasonable alternatives are judgment; denied actions are decided by permission code"},
        ),
    },
    {
        "path": "rust/session_memory.rs",
        "symbols": (
            {"name": "OVER_BUDGET_REMINDER", "kind": "session_memory_instruction", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "budget state is computed; summary and retention choices are judgment"},
        ),
    },
    {
        "path": "rust/tools/agent_tool.rs",
        "symbols": (
            {"name": "AGENT_PROMPT_HEAD", "kind": "tool_description_fragment", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "subagent capability/lifecycle can be checked; task decomposition is judgment"},
            {"name": "AGENT_PROMPT_TAIL_BEFORE_CONCURRENCY", "kind": "tool_description_fragment", "classification": "irreducible_judgment_with_mechanical_runtime_gates", "basis": "delegation quality is judgment; launch and wait semantics are runtime code"},
            {"name": "AGENT_PROMPT_CONCURRENCY_BULLET", "kind": "tool_description_fragment", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "concurrency limits are code-derived; task independence is judgment"},
            {"name": "AGENT_PROMPT_TAIL_AFTER_CONCURRENCY", "kind": "tool_description_fragment", "classification": "irreducible_judgment_with_mechanical_runtime_gates", "basis": "collaboration advice is judgment; launch and stop state are gated"},
        ),
    },
    {
        "path": "rust/tools/file_tools.rs",
        "symbols": (
            {"name": "WRITE_DESCRIPTION", "kind": "tool_description", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "file operation semantics and bounds are testable; edit strategy is judgment"},
            {"name": "EDIT_DESCRIPTION", "kind": "tool_description", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "edit schema and failure behavior are testable; patch strategy is judgment"},
            {"name": "READ_DESCRIPTION", "kind": "tool_description", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "read bounds and outputs are testable; relevance decisions are judgment"},
        ),
    },
    {
        "path": "rust/tools/ask_user.rs",
        "symbols": (
            {"name": "ASK_USER_QUESTION_PROMPT", "kind": "tool_description", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "question limits and choice schema are executable; question quality is judgment"},
        ),
    },
    {
        "path": "rust/tools/plan_mode.rs",
        "symbols": (
            {"name": "ENTER_PLAN_MODE_DESCRIPTION", "kind": "tool_description", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "mode transitions and approval gate are executable; what merits a plan is judgment"},
            {"name": "EXIT_PLAN_MODE_DESCRIPTION", "kind": "tool_description", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "mode transition is executable; plan adequacy is judgment"},
        ),
    },
    {
        "path": "rust/tools/search_tools.rs",
        "symbols": (
            {"name": "GLOB_DESCRIPTION", "kind": "tool_description", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "search inputs and outputs are testable; search strategy is judgment"},
            {"name": "GREP_DESCRIPTION", "kind": "tool_description", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "search options and bounds are testable; relevance choices are judgment"},
        ),
    },
    {
        "path": "rust/tools/tool_search.rs",
        "symbols": (
            {"name": "PROMPT_HEAD", "kind": "tool_description_fragment", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "deferred-tool availability is code-driven; tool selection is judgment"},
            {"name": "TOOL_LOCATION_HINT_DELTA", "kind": "tool_description_fragment", "classification": "mechanically_enforceable", "basis": "announcement mode is selected by a runtime gate"},
            {"name": "TOOL_LOCATION_HINT_PREPENDED", "kind": "tool_description_fragment", "classification": "mechanically_enforceable", "basis": "announcement mode is selected by a runtime gate"},
            {"name": "PROMPT_TAIL", "kind": "tool_description_fragment", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "query/result format can be checked against schemas; query selection is judgment"},
            {"name": "TOOL_SEARCH_PROMPT", "kind": "tool_description", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "deferred schema retrieval is code-driven; query selection is judgment"},
        ),
    },
    {
        "path": "rust/tools/skill.rs",
        "symbols": (
            {"name": "SKILL_DESCRIPTION", "kind": "tool_description", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "skill input/discovery constraints are executable; skill choice is judgment"},
        ),
    },
    {
        "path": "rust/tools/task_store.rs",
        "symbols": (
            {"name": "CREATE_PROMPT", "kind": "tool_description", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "task schema is executable; task decomposition is judgment"},
            {"name": "CREATE_PROMPT_SWARMS", "kind": "tool_description", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "task schema is executable; swarm decomposition is judgment"},
            {"name": "GET_PROMPT", "kind": "tool_description", "classification": "mechanically_enforceable", "basis": "task ID and retrieval semantics are schema-defined"},
            {"name": "UPDATE_PROMPT", "kind": "tool_description", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "task transitions are executable; status choice reflects work judgment"},
            {"name": "LIST_PROMPT", "kind": "tool_description", "classification": "mechanically_enforceable", "basis": "listing shape is schema-defined"},
            {"name": "LIST_PROMPT_SWARMS", "kind": "tool_description", "classification": "mechanically_enforceable", "basis": "listing shape is schema-defined"},
        ),
    },
    {
        "path": "rust/tools/todo.rs",
        "symbols": (
            {"name": "TODO_WRITE_DESCRIPTION", "kind": "tool_description", "classification": "irreducible_judgment_with_mechanical_runtime_gates", "basis": "task tracking is advice; state changes follow typed operations"},
        ),
    },
    {
        "path": "rust/tools/worktree_session.rs",
        "symbols": (
            {"name": "ENTER_WORKTREE_DESCRIPTION", "kind": "tool_description", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "worktree creation and switching are testable; when to use it is judgment"},
            {"name": "EXIT_WORKTREE_DESCRIPTION", "kind": "tool_description", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "return behavior is testable; task timing is judgment"},
        ),
    },
    {
        "path": "rust/tools/web_fetch.rs",
        "symbols": (
            {"name": "WEB_FETCH_DESCRIPTION", "kind": "tool_description", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "URL, size and deadline contracts can be tested; source choice is judgment"},
        ),
    },
    {
        "path": "rust/tools/notebook.rs",
        "symbols": (
            {"name": "definition", "kind": "tool_definition_builder", "classification": "mechanically_enforceable_and_irreducible_judgment", "basis": "tool schema and edit modes are executable; notebook editing choices are judgment"},
        ),
    },
)
INSTRUCTION_NAMES = {"agents.md", "claude.md", "claude.local.md", "codex.md", "gemini.md", "skill.md", "copilot-instructions.md"}
LOCAL_DOCUMENT_NAMES = {"architecture.md", "rules.md", "spec.md"}
INSTRUCTION_TREES = {
    ".claude": {"agents", "commands", "rules", "skills"},
    ".codeness": {"agents", "commands", "rules", "skills"},
    ".agents": {"runtime", "skills", "state"},
    ".github": {"instructions"},
}
SCOPED_INSTRUCTION_ROOTS = {".codeness", ".agents"}
EXCLUDED_DIRECTORIES = {
    ".git", ".svn", ".hg", "target", "node_modules", "__pycache__", "dist", "build",
    "coverage", ".cache", ".turbo", "cargo-target", "cargo-home", "rustup-home", "sccache", "artifacts",
    ".claude-home", ".claudex-home", ".codeness-home", ".doge",
    "worktrees", ".iteration", ".lane", "results",
}
DOC_DIRECTORY_EXCLUSION_OVERRIDES = {"target", "dist", "build", "coverage", "results", "artifacts"}
CLAIM_SCAN_BYTES = 1024 * 1024
CLAIM_LIMIT = 100
CLAIM_PATTERNS = {
    "capability": re.compile(r"\b(?:supports?|provides?|allows?|can|implements?|features?)\b|支持|提供|能够|可以", re.I),
    "requirement": re.compile(r"\b(?:must|requires?|required|prerequisites?|only)\b|必须|需要|仅限|要求", re.I),
    "guarantee": re.compile(r"\b(?:always|never|guarantees?|secure|safe|atomic|thread.safe|bounded)\b|保证|始终|绝不|安全|原子", re.I),
    "validation": re.compile(r"\b(?:tests?|verified|checks?|benchmarks?|coverage|CI)\b|测试|验证|覆盖率|基准", re.I),
    "version_or_platform": re.compile(r"\b(?:version|Windows|Linux|macOS|MSRV|Rust\s+\d|\d+\.\d+\.\d+)\b|版本|平台", re.I),
    "agent_instruction": re.compile(r"\b(?:you (?:must|should|are)|do not|don't|before|after|use|run)\b|禁止|请|执行|使用|不得", re.I),
}


def checked_path(root: Path, name: str) -> Path:
    if not isinstance(name, str):
        raise ValueError("source paths must be strings")
    relative = PurePosixPath(name)
    if (not relative.parts or relative.is_absolute() or relative.as_posix() != name
            or ".." in relative.parts or "\\" in name or ":" in name):
        raise ValueError(f"unsafe source path: {name!r}")
    path = root / relative
    for entry in (path, *path.parents):
        info = entry.lstat()
        if stat.S_ISLNK(info.st_mode) or getattr(info, "st_file_attributes", 0) & 0x400:
            raise ValueError(f"linked source path: {name!r}")
        if entry == root:
            break
    if not path.is_file() or not path.resolve().is_relative_to(root):
        raise ValueError(f"missing or escaped source path: {name!r}")
    return path


def write_output(path: Path, text: str) -> None:
    path = path.absolute()
    for entry in (path, *path.parents):
        try:
            info = entry.lstat()
        except FileNotFoundError as error:
            if entry == path:
                continue
            raise ValueError(f"missing output parent: {entry}") from error
        except OSError as error:
            raise ValueError(f"could not inspect output path: {error}") from error
        if stat.S_ISLNK(info.st_mode) or getattr(info, "st_file_attributes", 0) & getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0x400):
            raise ValueError("output path must not traverse a symbolic link or reparse point")
        if entry == path and not stat.S_ISREG(info.st_mode):
            raise ValueError(f"output path is not a regular file: {path}")
        if entry != path and not stat.S_ISDIR(info.st_mode):
            raise ValueError(f"output parent is not a directory: {entry}")
    path.write_text(text, encoding="utf-8")


def tracked_files(root: Path, supplied: Path | None) -> set[str]:
    if supplied is not None:
        values = supplied.read_text(encoding="utf-8").splitlines()
    else:
        values = subprocess.check_output(["git", "-C", str(root), "ls-files", "-z"]).decode("utf-8").split("\0")
    return {value.replace("\\", "/") for value in values if value}


def _unique_json_object(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    result: dict[str, Any] = {}
    for key, value in pairs:
        if key in result:
            raise ValueError(f"duplicate JSON object key: {key!r}")
        result[key] = value
    return result


def load_manifest(root: Path) -> dict[str, str]:
    record: Any = json.loads(
        (root / MANIFEST).read_text(encoding="utf-8"), object_pairs_hook=_unique_json_object
    )
    files = record.get("files") if isinstance(record, dict) else None
    if not isinstance(record, dict) or record.get("schema_version") != 1 or not isinstance(files, dict) or not files:
        raise ValueError("invalid source manifest")
    out: dict[str, str] = {}
    for name, digest in files.items():
        if not isinstance(name, str) or not isinstance(digest, str) or not re.fullmatch(r"[0-9a-f]{64}", digest):
            raise ValueError(f"unsafe manifest path: {name!r}")
        checked_path(root, name)
        out[name] = digest
    return out


def verify_boundary(root: Path, tracked: set[str], manifest: dict[str, str]) -> None:
    expected = set(manifest) | {MANIFEST}
    if tracked != expected:
        missing = sorted(expected - tracked)
        extra = sorted(tracked - expected)
        raise ValueError(f"tracked source boundary differs from manifest (missing={missing}, extra={extra})")
    for name, digest in manifest.items():
        path = checked_path(root, name)
        if hashlib.sha256(path.read_bytes().replace(b"\r\n", b"\n")).hexdigest() != digest:
            raise ValueError(f"manifest hash mismatch: {name}")


def classify(name: str) -> tuple[str, str] | None:
    rel = PurePosixPath(name)
    if name == MANIFEST:
        return None
    suffix = rel.suffix.lower()
    # Rust is executable source, even when it embeds prompts or templates.
    if suffix == ".rs":
        return None
    if any(name.startswith(prefix) for prefix in RUST_PROMPT_ROOTS):
        return ("runtime_prompt_asset", "embedded runtime prompt/catalog asset; documentation suffixes receive prose claim review")
    if suffix in DOC_SUFFIXES or rel.name.lower() in RULE_NAMES | DOCUMENT_NAMES:
        return ("prose_document", "human-readable documentation/instruction text")
    if suffix in TEMPLATE_SUFFIXES:
        return ("template_or_config", "structured template/config asset; not prose")
    return None


def local_agent_file(name: str) -> bool:
    rel = PurePosixPath(name)
    parts = tuple(part.lower() for part in rel.parts)
    if rel.as_posix().lower() == ".agents/state/current.json":
        return True
    # A README or explicit instruction/document basename must not admit runtime state outside these trees.
    for index, part in enumerate(parts[:-1]):
        # The production loader also probes this direct file in each project root.
        if part == ".codeness" and parts[index + 1:] == ("claude.md",):
            continue
        if part in SCOPED_INSTRUCTION_ROOTS and parts[index + 1] not in INSTRUCTION_TREES[part]:
            return False
    lower = rel.name.lower()
    return (lower in INSTRUCTION_NAMES or lower in LOCAL_DOCUMENT_NAMES or lower in RULE_NAMES
            or (lower.startswith("readme") and rel.suffix.lower() in DOC_SUFFIXES)
            or lower.endswith(".instructions.md")
            or rel.suffix.lower() in {".mdc", ".rules"}
            or (rel.suffix.lower() in DOC_SUFFIXES and (
                parts[0] == "docs"
                or (len(parts) > 2 and parts[1] in INSTRUCTION_TREES.get(parts[0], ()))
            )) or (name.startswith(RUST_PROMPT_ROOTS) and rel.suffix.lower() in DOC_SUFFIXES | TEMPLATE_SUFFIXES))


def audience_metadata(name: str, kind: str) -> dict[str, Any]:
    """Describe likely audience and consumer without claiming runtime exposure."""
    rel = PurePosixPath(name)
    lower = rel.as_posix().lower()
    if lower == ".agents/runtime/iteration-prompt.md":
        return {"audience": ["local_worker"], "consumer_surface": ["local_supervisor_prompt"],
                "exposure_mode": "direct_runtime",
                "exposure_evidence": "autonomous.py reads iteration-prompt.md before worker launch",
                "scope": "ignored_local"}
    if lower.startswith(".agents/"):
        return {"audience": ["developer"], "consumer_surface": ["local_supervisor_state"],
                "exposure_mode": "historical_only",
                "exposure_evidence": "no independent runtime consumer established",
                "scope": "ignored_local"}
    if lower.startswith("docs/claim-reviews/") or lower.startswith("docs/field-reviews/"):
        return {"audience": ["developer", "test_runner"], "consumer_surface": ["audit_metadata"],
                "exposure_mode": "test_only", "exposure_evidence": "review sidecar loaded only by explicit inventory CLI argument",
                "scope": "untracked"}
    if lower == "rust/prompts/security_review.md":
        return {"audience": ["model", "developer"], "consumer_surface": ["slash_command_prompt"],
                "exposure_mode": "gated_runtime",
                "exposure_evidence": "include_str! consumer and /security-review dispatch",
                "scope": "published"}
    if lower in {"rust/prompts/source_sections.json", "rust/prompts/memory_sections.json"}:
        return {"audience": ["model"], "consumer_surface": ["system_prompt"],
                "exposure_mode": "gated_runtime",
                "exposure_evidence": "runtime include_str! consumer and conditional builder",
                "scope": "published"}
    if lower in {"rust/prompts/top_level_help.txt", "rust/prompts/top_level_print_help.txt"}:
        return {"audience": ["end_user"], "consumer_surface": ["cli_help"],
                "exposure_mode": "direct_runtime",
                "exposure_evidence": "commands.rs include and source-workflow byte comparison",
                "scope": "published"}
    if lower == "rust/prompts/output_styles.json":
        return {"audience": ["end_user"], "consumer_surface": ["style_catalog"],
                "exposure_mode": "gated_runtime",
                "exposure_evidence": "output_styles built-in loader", "scope": "published"}
    if lower == "rust/prompts/ultraplan.txt":
        return {"audience": ["model"], "consumer_surface": ["slash_command_prompt"],
                "exposure_mode": "gated_runtime",
                "exposure_evidence": "commands.rs include with remote-planning gate", "scope": "published"}
    if lower.startswith("rust/prompts/team_memory_prompt_") or lower == "rust/prompts/team_memory_sections.json":
        return {"audience": ["test_runner", "developer"], "consumer_surface": ["test_fixture"],
                "exposure_mode": "test_only",
                "exposure_evidence": "parked team-memory builder or byte-exact fixture", "scope": "tracked_only"}
    if lower == "rust/prompts/source_cases.json":
        return {"audience": ["developer"], "consumer_surface": ["unclassified_local_data"],
                "exposure_mode": "historical_only", "exposure_evidence": "no repository consumer found",
                "scope": "ignored_local"}
    if (rel.name.lower() in INSTRUCTION_NAMES | RULE_NAMES
            or lower.endswith(".instructions.md")
            or lower.endswith("/skills.md")
            or rel.suffix.lower() in {".mdc", ".rules"}
            or any(part in {"rules", "skills"} for part in lower.split("/"))):
        return {"audience": ["model"], "consumer_surface": ["project_instruction_or_skill"],
                "exposure_mode": "gated_runtime",
                "exposure_evidence": "recognized instruction/skill source; actual load is configuration- and path-dependent",
                "scope": "tracked_only"}
    if lower == "license":
        return {"audience": ["human_operator", "developer"], "consumer_surface": ["license_metadata"],
                "exposure_mode": "documentation_only", "exposure_evidence": "exported license file; no model consumer",
                "scope": "published"}
    if lower.startswith("docs/") or lower.startswith("tests/") or lower == "readme.md":
        return {"audience": ["human_operator", "developer"], "consumer_surface": ["human_documentation"],
                "exposure_mode": "documentation_only",
                "exposure_evidence": "repository documentation; runtime model exposure not collected",
                "scope": "untracked" if kind != "runtime_prompt_asset" else "tracked_only"}
    return {"audience": ["developer", "test_runner"], "consumer_surface": ["repository_metadata"],
            "exposure_mode": "documentation_only",
            "exposure_evidence": "static inventory only; runtime exposure not collected",
            "scope": "tracked_only"}


def local_agent_files(
    root: Path, *, all_documents: bool = False, include_archives: bool = False
) -> tuple[set[str], list[str]]:
    found: set[str] = set()
    skipped: list[str] = []
    pending = [root]
    while pending:
        directory = pending.pop()
        with os.scandir(directory) as entries:
            for entry in entries:
                relative = Path(entry.path).relative_to(root).as_posix()
                info = entry.stat(follow_symlinks=False)
                if stat.S_ISLNK(info.st_mode) or getattr(info, "st_file_attributes", 0) & 0x400:
                    skipped.append(relative)
                    continue
                if entry.is_dir(follow_symlinks=False):
                    lower = entry.name.lower()
                    parent = directory.name.lower()
                    if not all_documents and directory != root and parent in SCOPED_INSTRUCTION_ROOTS and lower not in INSTRUCTION_TREES[parent]:
                        continue
                    docs_override = (relative.lower().startswith("docs/")
                                     and lower in DOC_DIRECTORY_EXCLUSION_OVERRIDES)
                    archive_override = include_archives and relative.lower() in {".iteration", ".claude/worktrees"}
                    if (lower not in EXCLUDED_DIRECTORIES or docs_override or archive_override) and not lower.startswith(("target-", "cargo-target-", ".tmp-", ".scratch-", "scratch-", ".lane-")):
                        pending.append(Path(entry.path))
                elif entry.is_file(follow_symlinks=False) and (local_agent_file(relative) or (
                    all_documents and (Path(relative).suffix.lower() in DOC_SUFFIXES
                                       or entry.name.lower() in RULE_NAMES | DOCUMENT_NAMES)
                )):
                    found.add(relative)
    return found, sorted(skipped)


def claim_review(data: bytes, kind: str, name: str = "") -> dict[str, Any]:
    prose = kind == "prose_document" or (kind == "runtime_prompt_asset"
                                        and PurePosixPath(name).suffix.lower() in DOC_SUFFIXES)
    if not prose:
        return {"status": "excluded_non_prose", "candidates": []}
    candidates = []
    limit_reached = False
    for number, line in enumerate(decode_source_text(data[:CLAIM_SCAN_BYTES])[0].splitlines(), 1):
        labels = [name for name, pattern in CLAIM_PATTERNS.items() if pattern.search(line)]
        if labels:
            if len(candidates) == CLAIM_LIMIT:
                limit_reached = True
                break
            candidates.append({"line": number, "labels": labels, "excerpt": line.strip()[:240]})
    return {"status": "draft_requires_human_review", "scan_truncated": len(data) > CLAIM_SCAN_BYTES,
            "candidate_limit_reached": limit_reached, "candidates": candidates}


def decode_source_text(data: bytes) -> tuple[str, str, bool]:
    """Decode BOM-marked Unicode sources while keeping hashes over raw bytes."""
    if data.startswith((b"\xff\xfe\x00\x00", b"\x00\x00\xfe\xff")):
        encoding = "utf-32"
    elif data.startswith((b"\xff\xfe", b"\xfe\xff")):
        encoding = "utf-16"
    else:
        encoding = "utf-8-sig" if data.startswith(b"\xef\xbb\xbf") else "utf-8"
    try:
        return data.decode(encoding), encoding, True
    except UnicodeDecodeError:
        return data.decode(encoding, errors="replace"), encoding, False


def inventory_embedded_agent_prompt_sources(
    root: Path, tracked: set[str], manifest: dict[str, str], *, include_untracked: bool
) -> list[dict[str, Any]]:
    """Return metadata for explicitly registered prompt-bearing Rust symbols.

    This records the containing source file's byte size and hash, plus the
    symbol's declaration line. It deliberately does not parse or hash rendered
    prompt text, which may be dynamically assembled.
    """
    rows = []
    for source in EMBEDDED_AGENT_PROMPT_SOURCES:
        name = source["path"]
        if name not in tracked and not include_untracked:
            continue
        if not (root / name).is_file():
            continue
        path = checked_path(root, name)
        data = path.read_bytes()
        text = data.decode("utf-8")
        lines = text.splitlines()
        for symbol in source["symbols"]:
            declaration = re.compile(
                rf"^\s*(?:(?:pub(?:\([^)]*\))?)\s+)?(?:const|fn)\s+{re.escape(symbol['name'])}\b"
            )
            line_number = next(
                (index for index, line in enumerate(lines, start=1) if declaration.search(line)),
                None,
            )
            if line_number is None:
                raise ValueError(f"registered embedded prompt symbol is missing: {name}::{symbol['name']}")
            rows.append(
                {
                    "source_path": name,
                    "symbol": symbol["name"],
                    "kind": symbol.get("kind", "runtime_prompt_source"),
                    "source_bytes": len(data),
                    "source_sha256": hashlib.sha256(data).hexdigest(),
                    "declaration_line": line_number,
                    "class": "embedded_agent_prompt_source",
                    "audience": ["model"],
                    "consumer_surface": [symbol.get("kind", "runtime_prompt_source")],
                    "exposure_mode": "potential_runtime_source",
                    "exposure_evidence": "registered Rust declaration only; call-site, gate, and rendered-text coverage are incomplete",
                    "runtime_exposure_observed": False,
                    "claim_classification": symbol["classification"],
                    "classification_basis": symbol["basis"],
                    "tracked": name in tracked,
                    "publication_member": name in manifest,
                    "manifest_hash_matches": (
                        hashlib.sha256(data.replace(b"\r\n", b"\n")).hexdigest() == manifest[name]
                        if name in manifest
                        else None
                    ),
                    "claim_review": {
                        "status": "source_level_manual_classification",
                        "evidence_scope": "containing Rust source bytes and registered symbol declaration only; rendered prompt claims are not extracted",
                    },
                }
            )
    return rows


def load_claim_reviews(root: Path, review_paths: list[Path]) -> dict[str, dict[str, Any]]:
    """Validate review provenance and combine independent per-file reviews."""
    reviews: dict[str, dict[str, Any]] = {}
    for review_path in review_paths:
        review = json.loads(review_path.read_text(encoding="utf-8-sig"), object_pairs_hook=_unique_json_object)
        if not isinstance(review, dict) or review.get("schema_version") not in {1, 2} or not isinstance(review.get("files"), list):
            raise ValueError(f"invalid claim review schema: {review_path}")
        for row in review["files"]:
            if not isinstance(row, dict):
                raise ValueError(f"claim review file entry must be an object: {review_path}")
            name = row.get("path")
            data = checked_path(root, name).read_bytes()
            digest = hashlib.sha256(data).hexdigest()
            if row.get("source_sha256") != digest:
                raise ValueError(f"stale claim review source hash: {name}")
            if row.get("review_status") not in {"complete", "partial"}:
                raise ValueError(f"invalid semantic review status: {name}")
            claims = row.get("claims")
            if not isinstance(claims, list):
                raise ValueError(f"claim review claims must be a list: {name}")
            non_claims = row.get("non_claims", [])
            if not isinstance(non_claims, list):
                raise ValueError(f"claim review non_claims must be a list: {name}")
            source_text, _, decode_valid = decode_source_text(data)
            if not decode_valid:
                raise ValueError(f"claim review source text cannot be decoded: {name}")
            source_lines = source_text.splitlines()
            line_count = len(source_lines)
            seen: set[tuple[int, int, str]] = set()
            claim_ranges: list[tuple[int, int]] = []
            for claim in claims:
                if not isinstance(claim, dict):
                    raise ValueError(f"claim must be an object: {name}")
                start, end = claim.get("line"), claim.get("end_line")
                if type(start) is not int or type(end) is not int or not 1 <= start <= end <= line_count:
                    raise ValueError(f"invalid claim line range: {name}")
                if claim.get("category") not in CLAIM_CATEGORIES:
                    raise ValueError(f"invalid claim category: {name}:{start}")
                claim_text = claim.get("claim")
                evidence = claim.get("evidence")
                recommendation = claim.get("recommendation", claim.get("classification_reason"))
                if not isinstance(claim_text, str) or not claim_text.strip():
                    raise ValueError(f"empty claim text: {name}:{start}")
                source_excerpt = claim.get("source_excerpt")
                expected_excerpt = "\n".join(source_lines[start - 1:end])
                if not isinstance(source_excerpt, str) or source_excerpt != expected_excerpt:
                    raise ValueError(f"claim source excerpt does not match reviewed lines: {name}:{start}")
                if not isinstance(evidence, list) or any(not isinstance(item, str) or not item.strip() for item in evidence):
                    raise ValueError(f"claim evidence must be a string list: {name}:{start}")
                if not isinstance(recommendation, str) or not recommendation.strip():
                    raise ValueError(f"missing claim recommendation: {name}:{start}")
                identity = (start, end, claim_text)
                if identity in seen:
                    raise ValueError(f"duplicate claim: {name}:{start}")
                if any(start <= prior_end and prior_start <= end for prior_start, prior_end in claim_ranges):
                    raise ValueError(f"overlapping claim coverage: {name}:{start}")
                seen.add(identity)
                claim_ranges.append((start, end))
            seen_non_claims: set[tuple[int, int, str]] = set()
            for disposition in non_claims:
                if not isinstance(disposition, dict):
                    raise ValueError(f"non-claim disposition must be an object: {name}")
                start, end = disposition.get("line"), disposition.get("end_line")
                reason = disposition.get("reason")
                if type(start) is not int or type(end) is not int or not 1 <= start <= end <= line_count:
                    raise ValueError(f"invalid non-claim line range: {name}")
                if not isinstance(reason, str) or not reason.strip():
                    raise ValueError(f"missing non-claim disposition reason: {name}:{start}")
                identity = (start, end, reason)
                if identity in seen_non_claims:
                    raise ValueError(f"duplicate non-claim disposition: {name}:{start}")
                seen_non_claims.add(identity)
            if name in reviews:
                raise ValueError(f"duplicate file review must be reconciled: {name}")
            reviews[name] = {**row, "review_source": str(review_path),
                             "reviewer": review.get("reviewer"),
                             "reviewed_at_utc": review.get("generated_at_utc")}
    return reviews


def semantic_claim_inventory(
    root: Path, result: dict[str, Any], review_paths: list[Path]
) -> dict[str, Any]:
    """Index every nonempty prose line and attach fresh semantic reviews.

    Review units include headings and code examples so keyword selection cannot
    silently remove a possible claim. Only imported reviewer classifications
    establish semantic coverage. The units themselves remain unclassified.
    """
    root = root.resolve()
    reviews = load_claim_reviews(root, review_paths)
    sources = {row["path"]: row for row in result["prose_or_template_files"]
               if row["class"] in {"prose_document", "runtime_prompt_asset"}
               or row.get("agent_facing")}
    for row in result["embedded_agent_prompt_sources"]:
        sources.setdefault(row["source_path"], {"class": "embedded_agent_prompt_source",
                                                 "sha256": row["source_sha256"],
                                                 "tracked": row.get("tracked", False),
                                                 "publication_member": row.get("publication_member", False)})
    for name in reviews:
        if name.endswith(".rs"):
            sources.setdefault(name, {"class": "reviewed_rust_source"})
        if name not in sources:
            raise ValueError(f"review file is outside the inventoried text sources: {name}")
    files = []
    counts = {category: 0 for category in sorted(CLAIM_CATEGORIES)}
    for name, source in sorted(sources.items()):
        data = checked_path(root, name).read_bytes()
        digest = hashlib.sha256(data).hexdigest()
        if source.get("sha256", digest) != digest:
            raise ValueError(f"source changed during inventory: {name}")
        decoded, encoding, decode_valid = decode_source_text(data)
        lines = decoded.splitlines()
        units = []
        prose = source["class"] == "prose_document" or (
            source["class"] == "runtime_prompt_asset" and PurePosixPath(name).suffix.lower() in DOC_SUFFIXES
        )
        if prose:
            units = [{"line": line_number, "text": line,
                      "text_sha256": hashlib.sha256(line.encode("utf-8")).hexdigest()}
                     for line_number, line in enumerate(lines, 1) if line.strip()]
        review = reviews.get(name, {})
        if review and review["source_sha256"] != digest:
            raise ValueError(f"claim review source changed during inventory: {name}")
        claims = review.get("claims", [])
        non_claims = review.get("non_claims", [])
        for claim in claims:
            counts[claim["category"]] += 1
        declared_status = review.get("review_status", "unreviewed")
        claimed_lines: set[int] = set()
        for claim in claims:
            claimed_lines.update(range(claim["line"], claim["end_line"] + 1))
        non_claim_lines: set[int] = set()
        for disposition in non_claims:
            disposition_lines = set(range(disposition["line"], disposition["end_line"] + 1))
            if non_claim_lines & disposition_lines or claimed_lines & disposition_lines:
                raise ValueError(f"overlapping claim and non-claim coverage: {name}:{disposition['line']}")
            non_claim_lines.update(disposition_lines)
        covered_lines = claimed_lines | non_claim_lines
        if prose:
            unclassified_lines = [unit["line"] for unit in units if unit["line"] not in covered_lines]
            coverage_status = (
                "complete_empty" if not units else
                "complete" if not unclassified_lines else
                "incomplete"
            )
        else:
            unclassified_lines = []
            coverage_status = "unsupported_unit_scope"
        effective_status = declared_status
        if declared_status == "complete" and coverage_status not in {"complete", "complete_empty"}:
            effective_status = "incomplete_coverage"
        audience = audience_metadata(name, source["class"])
        audience["scope"] = (
            "published" if source.get("publication_member") else
            "tracked_only" if source.get("tracked") else
            "ignored_local" if name.startswith(".agents/") or name == "rust/prompts/source_cases.json" else
            "untracked"
        )
        audience["agent_facing_candidate"] = local_agent_file(name)
        audience["runtime_exposure_observed"] = False
        files.append({"path": name, "source_sha256": digest, "bytes": len(data),
                      "source_kind": source["class"], "line_count": len(lines),
                      "utf8_decode_valid": encoding.startswith("utf-8") and decode_valid,
                      "text_encoding": encoding, "text_decode_valid": decode_valid,
                      "review_unit_scope": ("all_nonempty_lines" if prose else
                                               "reviewed_claim_ranges_only" if source["class"] == "reviewed_rust_source" else
                                               "requires_symbol_or_field_review"),
                      "review_units": units, "review_status": effective_status,
                      "declared_review_status": declared_status,
                      "coverage_status": coverage_status,
                      "unclassified_lines": unclassified_lines,
                      "non_claims": non_claims,
                      "review_source": review.get("review_source"), "reviewer": review.get("reviewer"),
                      "reviewed_at_utc": review.get("reviewed_at_utc"),
                      "review_scope": review.get("review_scope"),
                      "source_role": review.get("source_role"),
                      "role_evidence": review.get("role_evidence"),
                      "review_provenance": review.get("review_provenance"), "claims": claims,
                      **audience})
    complete = sum(row["review_status"] == "complete" for row in files)
    partial = sum(row["review_status"] == "partial" for row in files)
    return {"schema_version": 1, "generated_at_utc": datetime.now(timezone.utc).isoformat(),
            "source_root": str(root), "inventory_scope": result["inventory_scope"],
            "classification_categories": sorted(CLAIM_CATEGORIES),
            "classification_basis": "reviewer-attested semantic classification with automated source coverage and provenance checks; category correctness is not independently verified",
            "category_semantics_independently_verified": False,
            "completion_basis": "for prose, every nonempty line must have a claim category or an explicit non-claim disposition; structured and embedded sources remain incomplete until their fields or prompt symbols are indexed",
            "summary": {"file_count": len(files), "complete_file_count": complete,
                        "partial_file_count": partial,
                        "incomplete_coverage_file_count": sum(row["review_status"] == "incomplete_coverage" for row in files),
                        "empty_reviewed_file_count": sum(row["review_status"] == "complete" and row["coverage_status"] == "complete_empty" for row in files),
                        "unreviewed_file_count": sum(row["review_status"] == "unreviewed" for row in files),
                        "claim_count": sum(counts.values()), "claims_by_category": counts,
                        "review_unit_count": sum(len(row["review_units"]) for row in files),
                        "semantic_review_complete": bool(files) and complete == len(files)},
            "files": files}


def inventory(
    root: Path, tracked: set[str] | None = None, scope: str = "publication", *, include_archives: bool = False
) -> dict[str, Any]:
    root = root.resolve()
    manifest = load_manifest(root)
    tracked = tracked if tracked is not None else tracked_files(root, None)
    if scope not in {"publication", "working-tree", "repository"}:
        raise ValueError(f"unknown inventory scope: {scope}")
    if include_archives and scope != "repository":
        raise ValueError("archive discovery requires repository scope")
    if scope == "publication":
        verify_boundary(root, tracked, manifest)
    local, skipped = local_agent_files(
        root, all_documents=scope == "repository", include_archives=include_archives
    ) if scope != "publication" else (set(), [])
    expected = set(manifest) | {MANIFEST}
    rows = []
    for name in sorted(tracked | local):
        kind = classify(name)
        if kind is None:
            continue
        data = checked_path(root, name).read_bytes()
        digest = hashlib.sha256(data).hexdigest()
        audience = audience_metadata(name, kind[0])
        audience["scope"] = ("published" if name in manifest else
                              "tracked_only" if name in tracked else
                              "ignored_local" if name.startswith(".agents/") or name == "rust/prompts/source_cases.json" else
                              "untracked")
        audience["agent_facing_candidate"] = local_agent_file(name)
        audience["runtime_exposure_observed"] = False
        rows.append({"path": name, "bytes": len(data), "sha256": digest,
                     "class": kind[0], "basis": kind[1], "tracked": name in tracked,
                     "publication_member": name in manifest,
                     "manifest_hash_matches": (hashlib.sha256(data.replace(b"\r\n", b"\n")).hexdigest() == manifest[name]
                                               if name in manifest else None),
                     "agent_facing": local_agent_file(name),
                     "agent_facing_semantics": "path/name discovery candidate only; not observed model exposure",
                     "source_mtime_ns": checked_path(root, name).stat().st_mtime_ns,
                     "semantic_review_status": "unreviewed" if kind[0] in {"prose_document", "runtime_prompt_asset"} or local_agent_file(name) else "excluded_non_prose",
                     "claim_review": claim_review(data, kind[0], name),
                     **audience})
    embedded_prompts = inventory_embedded_agent_prompt_sources(
        root, tracked, manifest, include_untracked=scope != "publication"
    )
    scan_boundary = {
        "publication": "tracked publication inputs only; no local-only documents or archives",
        "working-tree": "repository root only; selected docs/instruction/prompt files including docs/target and generated-name docs subdirectories; .codeness limited to CLAUDE.md and agents/commands/rules/skills and .agents to runtime/skills/state including state/current.json; no parent/user-home scan, no general Rust parsing beyond the named embedded-prompt registry, or linked-directory traversal",
        "repository": "repository-root tracked and local document/rule filename scan; all document suffixes and named rules; archive traversal is opt-in for .iteration and .claude/worktrees; excludes listed generated/cache/VCS directories, parent/user-home paths, and linked paths; Rust prompt sources remain limited to the explicit symbol registry",
    }[scope]
    return {"schema_version": 1, "manifest_file_count": len(manifest),
            "tracked_file_count": len(tracked), "inventory_scope": scope,
            "publication_hashes_verified": scope == "publication",
            "tracked_boundary_matches_manifest": tracked == expected,
            "tracked_files_outside_manifest": sorted(tracked - expected),
            "manifest_files_not_tracked": sorted(expected - tracked),
            "local_only_file_count": sum(not row["tracked"] for row in rows),
            "inventory_file_count": len(rows), "inventory_bytes": sum(row["bytes"] for row in rows),
            "includes_archives": include_archives,
            "document_discovery": "all_document_and_rule_filenames" if scope == "repository" else "selected_publication_and_local_guidance",
            "agent_facing_file_count": sum(row["agent_facing_candidate"] for row in rows),
            "agent_facing_candidate_file_count": sum(row["agent_facing_candidate"] for row in rows),
            "agent_facing_file_count_semantics": "candidate input paths by name/location; not a count of observed model exposures",
            "model_or_local_worker_candidate_file_count": sum(
                "model" in row["audience"] or "local_worker" in row["audience"] for row in rows
            ),
            "runtime_exposure_evidence": "not collected; registry/file discovery indicates potential sources only",
            "external_inputs_not_scanned": [
                {"kind": "managed_user_project_plugin_instructions_and_skills",
                 "consumer": "agents.rs and tools/skill.rs runtime discovery", "reason": "roots depend on external configuration and are outside repository scope"},
                {"kind": "dynamic_mcp_plugin_tool_descriptions",
                 "consumer": "runtime tool registries", "reason": "content is supplied by configured external servers/plugins"},
            ],
            "local_supervisor_inputs": [
                {"path": ".agents/runtime/iteration-prompt.md",
                 "consumer": ".agents/runtime/autonomous.py", "evidence": "loaded immediately before local worker launch"},
                {"path_prefix": ".agents/state/",
                 "consumer": "local worker instructions", "evidence": "discovered local state; individual reads not observed"},
            ],
            "claim_classification": "heuristic draft; labels do not establish truth, correctness, or completeness",
            "discovery_evidence": "file discovery only; does not prove prompt exposure or semantic correctness",
            "local_scan_boundary": scan_boundary,
            "excluded_directory_names": sorted(EXCLUDED_DIRECTORIES), "skipped_linked_paths": skipped,
            "prose_or_template_files": rows,
            "embedded_agent_prompt_sources": embedded_prompts,
            "embedded_prompt_discovery": "explicit symbol registry only; no arbitrary Rust parsing, rendered prompt reconstruction, or input/output schema enumeration; dynamic MCP/plugin descriptions and external managed/user/project/plugin skills or rules are outside static inventory"}


def git_snapshot(root: Path) -> tuple[dict[str, Any], dict[str, str]]:
    """Capture the current tracked/worktree state used by a CLI report."""
    if not (root / ".git").exists():
        return {"available": False}, {}
    head = subprocess.check_output(["git", "-C", str(root), "rev-parse", "HEAD"]).decode("ascii").strip()
    raw = subprocess.check_output(["git", "-C", str(root), "status", "--porcelain=v1", "-z", "--untracked-files=all"])
    entries = iter(raw.decode("utf-8").split("\0"))
    statuses = {}
    counts: dict[str, int] = {}
    for entry in entries:
        if not entry:
            continue
        code, name = entry[:2], entry[3:]
        statuses[name] = code
        counts[code] = counts.get(code, 0) + 1
        if "R" in code or "C" in code:
            next(entries)
    return {"available": True, "head": head, "status_sha256": hashlib.sha256(raw).hexdigest(),
            "status_entry_count": sum(counts.values()), "status_counts": counts}, statuses


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path.cwd())
    parser.add_argument("--tracked-list", type=Path)
    parser.add_argument("--scope", choices=("publication", "working-tree", "repository"), default="publication")
    parser.add_argument("--include-archives", action="store_true", help="include .iteration and .claude/worktrees in repository scope")
    parser.add_argument("--claim-reviews", type=Path, action="append", default=[], help="merge a per-file semantic claim review JSON file")
    parser.add_argument("--claims-output", type=Path, help="write a complete prose line index and verified semantic reviews")
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    result = inventory(args.root, tracked_files(args.root, args.tracked_list) if args.tracked_list else None,
                       args.scope, include_archives=args.include_archives)
    result["generated_at_utc"] = datetime.now(timezone.utc).isoformat()
    result["source_root"] = str(args.root.resolve())
    result["tracking_source"] = "supplied_tracked_list" if args.tracked_list else "git_ls_files"
    if not args.tracked_list:
        result["git_snapshot"], statuses = git_snapshot(args.root.resolve())
        for row in result["prose_or_template_files"]:
            row["git_status"] = statuses.get(row["path"], "  " if row["tracked"] else "ignored_or_untracked")
    if args.claims_output or args.claim_reviews:
        claims = semantic_claim_inventory(args.root, result, args.claim_reviews)
        result["semantic_claim_review"] = claims["summary"]
        statuses = {row["path"]: row["review_status"] for row in claims["files"]}
        for row in result["prose_or_template_files"]:
            row["semantic_review_status"] = statuses.get(row["path"], "excluded_non_prose")
        if args.claims_output:
            write_output(args.claims_output, json.dumps(claims, ensure_ascii=False, indent=2, sort_keys=True) + "\n")
        else:
            result["semantic_claim_inventory"] = claims
    text = json.dumps(result, ensure_ascii=False, indent=2, sort_keys=True) + "\n"
    if args.output:
        write_output(args.output, text)
    else:
        # JSON is UTF-8 regardless of the Windows console's legacy code page.
        # Inventory excerpts may contain text outside that code page.
        if hasattr(sys.stdout, "reconfigure"):
            sys.stdout.reconfigure(encoding="utf-8")
        print(text, end="")


if __name__ == "__main__":
    main()
