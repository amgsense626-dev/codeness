//! The general (non-MCP) tool-result offload.
//!
//! Ported from `src/utils/toolResultStorage.ts:94-356`: when a built-in tool
//! result exceeds its declared `maxResultSizeChars`, the whole result is
//! written to `<projectDir>/<sessionId>/tool-results/<tool_use_id>.<ext>` and
//! the model receives a [`crate::mcp::PERSISTED_OUTPUT_TAG`] message with a
//! 2000-unit preview instead of the original content.
//!
//! This is the *per-result* mechanism. Its sibling, the per-message aggregate
//! budget (`enforceToolResultBudget`), lives in
//! [`crate::tools::tool_result_budget`] and already shares the persist/build
//! primitives with the MCP large-output path in [`crate::mcp`]. Nothing here
//! modifies that path: MCP results never reach [`super::LocalTools`] (they are
//! executed by `McpRegistry::call` in `rust/mcp.rs`), and
//! [`is_mcp_tool_name`] additionally keeps a caller that does hand one over
//! from double-persisting it.
//!
//! Legacy issues no token-counting request on this path. `persistToolResult`
//! only writes the file and logs `tengu_tool_result_persisted` (analytics,
//! `toolResultStorage.ts:324-331`); the counting request belongs to the MCP
//! ladder (`mcp.rs`, `count_messages_tokens`). So the only I/O here is the
//! file write, and any failure keeps the original result (fail closed).

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::mcp::{
    PersistenceThreshold, build_large_tool_result_message, persist_tool_result,
    persistence_threshold, tool_completed_with_no_output,
};
use crate::session_memory::utf16_len;

use super::{ToolResult, canonical_tool_name};

/// `BashTool.maxResultSizeChars` (`src/tools/BashTool/BashTool.tsx:424`).
pub const BASH_MAX_RESULT_SIZE_CHARS: usize = 30_000;
/// `PowerShellTool.maxResultSizeChars`
/// (`src/tools/PowerShellTool/PowerShellTool.tsx:275`).
pub const POWERSHELL_MAX_RESULT_SIZE_CHARS: usize = 30_000;
/// `GrepTool.maxResultSizeChars` (`src/tools/GrepTool/GrepTool.ts:164`).
pub const GREP_MAX_RESULT_SIZE_CHARS: usize = 20_000;
/// The declaration every other built-in template carries: 100 000 for
/// `AgentTool.tsx:229`, `TaskOutputTool.tsx:147`, `ToolSearchTool.ts:315`, …
/// (`grep -rn "maxResultSizeChars:" src/tools/`). Unlike `Read`'s `Infinity`
/// this is then clamped to the global 50 000 by
/// [`crate::mcp::persistence_threshold`].
pub const DECLARED_MAX_RESULT_SIZE_CHARS: usize = 100_000;

/// The declared cap of `tool_name`, in legacy's `PersistenceThreshold` shape.
///
/// Only three declaration values exist in `src/tools/`: `Infinity` for `Read`
/// (`FileReadTool.ts:342`), 30 000 for the two shell tools, 20 000 for `Grep`,
/// and 100 000 for every other tool. The 10 000 `McpAuth` declaration belongs
/// to the MCP path this module never handles. `canonical_tool_name` resolves
/// the transcript aliases (`KillShell`, `AgentOutputTool`, …) before the
/// lookup so an old resumed call still finds its tool's cap.
pub fn declared_max_result_size_chars(tool_name: &str) -> PersistenceThreshold {
    match canonical_tool_name(tool_name) {
        "Read" => PersistenceThreshold::Never,
        "Bash" => PersistenceThreshold::Chars(BASH_MAX_RESULT_SIZE_CHARS),
        "PowerShell" => PersistenceThreshold::Chars(POWERSHELL_MAX_RESULT_SIZE_CHARS),
        "Grep" => PersistenceThreshold::Chars(GREP_MAX_RESULT_SIZE_CHARS),
        _ => PersistenceThreshold::Chars(DECLARED_MAX_RESULT_SIZE_CHARS),
    }
}

/// `getPersistenceThreshold(tool.name, tool.maxResultSizeChars)`
/// (`toolResultStorage.ts:55-78`) with legacy's GrowthBook override map
/// (`tengu_satin_quoll`) absent — its default is `{}`, "no overrides ==
/// behavior unchanged", so this is the flag-off answer without a settings
/// dependency.
pub fn tool_result_threshold(tool_name: &str) -> PersistenceThreshold {
    persistence_threshold(declared_max_result_size_chars(tool_name))
}

/// The names that belong to the MCP large-output ladder
/// (`src/utils/mcpOutputStorage.ts`, `rust/mcp.rs`).
///
/// Legacy `maybePersistLargeToolResult` would also run for an MCP result, but
/// this port's MCP path already persists over-cap results with its own
/// read-back instructions and its own `mcp-…-<ms>` ids (`mcp.rs`,
/// `mcp_large_result_message`). Running both would write a second file under
/// the tool_use id and replace the MCP-specific instructions with the generic
/// preview, which is the MCP path change the lane must not make. The built-in
/// executor never dispatches these names today; the check is the guard that
/// keeps that true.
pub fn is_mcp_tool_name(tool_name: &str) -> bool {
    let tool_name = canonical_tool_name(tool_name);
    tool_name.starts_with("mcp__")
        || matches!(
            tool_name,
            crate::mcp::LIST_MCP_RESOURCES_TOOL_NAME | crate::mcp::READ_MCP_RESOURCE_TOOL_NAME
        )
        || tool_name == crate::mcp::MCP_TOOL_NAME
}

/// `hasImageBlock` (`toolResultStorage.ts:505-514`): an image block means the
/// content must reach the model as-is, so it is never persisted.
fn has_image_block(blocks: &[Value]) -> bool {
    blocks
        .iter()
        .any(|block| block.get("type").and_then(Value::as_str) == Some("image"))
}

/// `isToolResultContentEmpty` (`toolResultStorage.ts:250-265`) over a borrowed
/// result, so the common small case does not have to clone its content into a
/// [`Value`] first. Same arms as `crate::mcp::is_tool_result_content_empty`,
/// including the `'text' in block` nuance: a text block with no `text` key is
/// NOT empty, a present non-string `text` is.
fn content_is_empty(result: &ToolResult) -> bool {
    match &result.content_blocks {
        Some(blocks) => {
            if blocks.is_empty() {
                return true;
            }
            blocks.iter().all(|block| {
                block.get("type").and_then(Value::as_str) == Some("text")
                    && match block.get("text") {
                        None => false,
                        Some(Value::String(text)) => {
                            crate::session_memory::js_trim(text).is_empty()
                        }
                        Some(_) => true,
                    }
            })
        }
        None => crate::session_memory::js_trim(&result.content).is_empty(),
    }
}

/// `contentSize` (`toolResultStorage.ts:518-529`): a string's UTF-16 length,
/// or the sum of the `text` lengths of a block array — deliberately *not* the
/// JSON serialization, so an array is measured ~46 framing characters lighter
/// than the file it lands in.
fn content_size(result: &ToolResult) -> usize {
    match &result.content_blocks {
        Some(blocks) => blocks
            .iter()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .map(utf16_len)
            .sum(),
        None => utf16_len(&result.content),
    }
}

/// Move the wire payload into the value required by `persist_tool_result`.
fn take_wire_content(result: &mut ToolResult) -> Value {
    match result.content_blocks.take() {
        Some(blocks) => Value::Array(blocks),
        None => Value::String(std::mem::take(&mut result.content)),
    }
}

/// Both offload paths need the original payload on failure. The aggregate
/// budget also applies successful replacements in a separate pass, so put
/// the same buffers back before returning either outcome.
pub(super) fn persist_result_preview(result: &mut ToolResult, directory: &Path) -> Option<String> {
    let content = take_wire_content(result);
    let preview = persist_tool_result(&content, &result.id, directory)
        .ok()
        .map(|persisted| build_persisted_result_message(&content, &persisted));
    match content {
        Value::Array(blocks) => result.content_blocks = Some(blocks),
        Value::String(text) => result.content = text,
        _ => unreachable!("tool result content is a string or block array"),
    }
    preview
}

fn build_persisted_result_message(
    content: &Value,
    persisted: &crate::mcp::PersistedToolResult,
) -> String {
    let message = build_large_tool_result_message(persisted);
    if !content
        .as_str()
        .is_some_and(|text| text.starts_with(super::shell_tools::INCOMPLETE_CAPTURE_NOTICE))
    {
        return message;
    }
    message
        .replacen(
            "Full output saved to:",
            "Captured tool-result text saved to:",
            1,
        )
        .replacen(
            crate::mcp::PERSISTED_OUTPUT_TAG,
            &format!(
                "{}\n{}\nRaw process output is incomplete; this file contains only the captured tool-result text.",
                crate::mcp::PERSISTED_OUTPUT_TAG,
                super::shell_tools::INCOMPLETE_CAPTURE_NOTICE,
            ),
            1,
        )
}

/// `maybePersistLargeToolResult` (`toolResultStorage.ts:272-334`) as a pure
/// transform over one result.
///
/// Order matters and is legacy's:
///   1. empty content becomes `(<tool> completed with no output)` — inc-4586,
///      which is checked before the size gate so a silent-success result never
///      reaches the model as empty content;
///   2. image-bearing content is returned untouched;
///   3. `size <= threshold` is returned untouched (strictly-greater persists);
///   4. otherwise persist and replace with the preview message.
///
/// `resolve_directory` is called only at step 4, after the size gate: most
/// results are small and legacy does no async work for them either. It answers
/// `getToolResultsDir()`; `None` (no legacy home, no readable cwd) is treated
/// as an unwritable directory. Any persist error returns the original result,
/// exactly `isPersistError(result) -> return toolResultBlock`
/// (`toolResultStorage.ts:316-319`), so a failed write never loses the model's
/// data.
pub fn maybe_persist_large_tool_result(
    tool_name: &str,
    mut result: ToolResult,
    resolve_directory: impl FnOnce() -> Option<PathBuf>,
) -> ToolResult {
    if is_mcp_tool_name(tool_name) {
        return result;
    }

    if content_is_empty(&result) {
        result.content = tool_completed_with_no_output(canonical_tool_name(tool_name));
        // Legacy replaces `content` with the marker string; the wire value is
        // no longer the block array.
        result.content_blocks = None;
        return result;
    }
    let threshold = tool_result_threshold(tool_name);
    if threshold == PersistenceThreshold::Never {
        return result;
    }
    if result
        .content_blocks
        .as_deref()
        .is_some_and(has_image_block)
    {
        return result;
    }
    if !crate::mcp::should_persist_tool_result(content_size(&result), threshold) {
        return result;
    }

    let Some(directory) = resolve_directory() else {
        return result;
    };
    if let Some(preview) = persist_result_preview(&mut result, &directory) {
        result.content = preview;
        result.content_blocks = None;
    }
    result
}

/// `getToolResultsDir()` (`toolResultStorage.ts:104-106`) for this process:
/// `getProjectDir(originalCwd)/getSessionId()/tool-results`.
///
/// `cwd` is the executor's workspace root, which [`super::Workspace::new`]
/// canonicalized — the same realpath spelling `getOriginalCwd()` reports. The
/// session id is the executor's bound id (the persisted session,
/// `main.rs:1198`) or the lazily minted process id that legacy's `getSessionId`
/// always has (`state.ts:331`, `crate::api::process_session_id`).
pub fn tool_results_dir_for(cwd: &Path, session_id: &str) -> Option<PathBuf> {
    let home = crate::session::legacy_config_home().ok()?;
    Some(crate::mcp::tool_results_dir(
        &crate::session::legacy_project_dir(&home, cwd),
        session_id,
    ))
}

/// `reconstructForSubagentResume` (`toolResultStorage.ts:1001-1010`): rebuild
/// a subagent's replacement state from its sidechain records, filling the gaps
/// that a fork inherited from its parent at first run.
///
/// A fork's original run received the parent's already-replaced results through
/// `mustReapply`, which is never a `newlyReplaced` record and therefore never
/// persisted to the sidechain. On resume the sidechain has the original result
/// content but no record, so records alone would freeze it as "seen,
/// unreplaced" and the wire prefix would differ from the first run. The parent's
/// live state still has those exact preview strings, so they are copied for the
/// ids present in the resumed messages that no sidechain record covers.
///
/// Order and gating are legacy's: records win (applied first), inherited values
/// only fill an id still absent, and both are restricted to ids that are
/// candidates in `resumed_messages` — `reconstruct_content_replacement_state`
/// computes that candidate set as `seen_ids`, and an inherited id outside it is
/// skipped exactly like an orphan record. `None` parent state means the budget
/// feature is off, so this returns `None` and the caller enforces nothing.
///
/// Production caller: `tools::agent_tool::LocalTools::try_resume_in_process_agent`
/// → `api::subagent_runner::SubagentRunnerImpl::resume_background`, the port of
/// `SendMessage`'s in-process resume branch
/// (`src/tools/SendMessageTool/SendMessageTool.ts:790-885`). The parent map is
/// read from the session transcript's persisted `content-replacement` records
/// (the live state's provision source) and the sidechain records from the
/// agent's own JSONL, exactly as `getAgentTranscript` returns them.
pub fn reconstruct_for_subagent_resume(
    parent_state: Option<&super::tool_result_budget::ContentReplacementState>,
    resumed_messages: &[crate::api::RichMessage],
    sidechain_records: &[super::tool_result_budget::ToolResultReplacementRecord],
) -> Option<super::tool_result_budget::ContentReplacementState> {
    let parent_state = parent_state?;
    let mut state = super::tool_result_budget::reconstruct_content_replacement_state(
        resumed_messages,
        sidechain_records,
    );
    for (tool_use_id, replacement) in &parent_state.replacements {
        if state.seen_ids.contains(tool_use_id) && !state.replacements.contains_key(tool_use_id) {
            state
                .replacements
                .insert(tool_use_id.clone(), replacement.clone());
        }
    }
    Some(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn wire_content_reuses_the_original_buffers() {
        let mut text = ToolResult::success("text", "output");
        let text_ptr = text.content.as_ptr();
        let wire = take_wire_content(&mut text);
        assert_eq!(wire.as_str().unwrap().as_ptr(), text_ptr);

        let blocks = vec![json!({"type": "text", "text": "output"})];
        let blocks_ptr = blocks.as_ptr();
        let mut result = ToolResult::blocks("blocks", "summary", blocks);
        let wire = take_wire_content(&mut result);
        assert_eq!(wire.as_array().unwrap().as_ptr(), blocks_ptr);
        assert_eq!(result.content, "summary");
    }

    #[test]
    fn offload_preserves_utf16_boundary_and_restores_failed_text() {
        let text = "🦀".repeat(GREP_MAX_RESULT_SIZE_CHARS / 2);
        let result = ToolResult::sent("grep", text, true);
        let mut result = maybe_persist_large_tool_result("Grep", result, || panic!("at cap"));
        result.content.push('x');
        let original = result.clone();
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut attempted = false;
        let result = maybe_persist_large_tool_result("Grep", result, || {
            attempted = true;
            Some(file.path().to_owned())
        });
        assert!(attempted);
        assert_eq!(result, original);
    }
}
