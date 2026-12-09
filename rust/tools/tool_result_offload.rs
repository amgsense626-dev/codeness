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

/// The wire value of a result (`ToolResultBlockParam['content']`'s
/// string-or-blocks union), which is what legacy hands `persistToolResult`.
/// Built only after the size gate, so an under-cap result is never copied.
fn wire_content(result: &ToolResult) -> Value {
    match &result.content_blocks {
        Some(blocks) => Value::Array(blocks.clone()),
        None => Value::String(result.content.clone()),
    }
}

pub(super) fn build_persisted_result_message(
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
    if result
        .content_blocks
        .as_deref()
        .is_some_and(has_image_block)
    {
        return result;
    }
    if !crate::mcp::should_persist_tool_result(
        content_size(&result),
        tool_result_threshold(tool_name),
    ) {
        return result;
    }

    let Some(directory) = resolve_directory() else {
        return result;
    };
    let content = wire_content(&result);
    match persist_tool_result(&content, &result.id, &directory) {
        Ok(persisted) => {
            result.content = build_persisted_result_message(&content, &persisted);
            // The persisted message is a single string, so a block-array result
            // is no longer an array on the wire (legacy's `content: message`).
            result.content_blocks = None;
            result
        }
        Err(_) => result,
    }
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
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;

    use super::*;
    use crate::mcp::{
        PERSISTED_OUTPUT_CLOSING_TAG, PERSISTED_OUTPUT_TAG, PREVIEW_SIZE_BYTES,
        build_large_tool_result_message, persist_tool_result,
    };

    static FIXTURE_COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// A fresh directory under this crate's build target, never the real home.
    fn fixture_dir(tag: &str) -> PathBuf {
        let dir = crate::test_support::root()
            .join("tool-result-offload-tests")
            .join(format!(
                "{}-{}-{tag}",
                std::process::id(),
                FIXTURE_COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("fixture dir");
        dir
    }

    fn text_result(id: &str, text: &str) -> ToolResult {
        ToolResult::success(id, text)
    }

    fn called_never() -> Option<PathBuf> {
        panic!("the offload must not resolve a directory for this result")
    }

    #[test]
    fn borrowed_checks_agree_with_the_shared_mcp_helpers() {
        let shapes = [
            text_result("id", ""),
            text_result("id", "  \n\t "),
            text_result("id", "text"),
            ToolResult::blocks("id", "summary", Vec::new()),
            ToolResult::blocks("id", "summary", vec![json!({"type": "text", "text": " "})]),
            // `'text' in block` is required: a text block with no `text` key is
            // not empty.
            ToolResult::blocks("id", "summary", vec![json!({"type": "text"})]),
            // A present non-string `text` is the empty arm (`typeof !== 'string'`).
            ToolResult::blocks("id", "summary", vec![json!({"type": "text", "text": 5})]),
            ToolResult::blocks(
                "id",
                "summary",
                vec![json!({"type": "image", "source": {"type": "base64", "data": "AA=="}})],
            ),
        ];
        for result in shapes {
            let value = wire_content(&result);
            assert_eq!(
                content_is_empty(&result),
                crate::mcp::is_tool_result_content_empty(Some(&value)),
                "{result:?}"
            );
        }
    }

    #[test]
    fn size_counts_utf16_units_and_array_text_only() {
        assert_eq!(content_size(&text_result("id", "abcd")), 4);
        // A BMP CJK character is one UTF-16 unit; an astral one is two.
        assert_eq!(content_size(&text_result("id", "漢")), 1);
        assert_eq!(content_size(&text_result("id", "\u{1f600}")), 2);
        let blocks = ToolResult::blocks(
            "id",
            "summary is not counted",
            vec![
                json!({"type": "text", "text": "12345"}),
                json!({"type": "text", "text": "67"}),
                json!({"type": "image", "source": {"type": "base64", "data": "AAA"}}),
            ],
        );
        assert_eq!(content_size(&blocks), 7);
    }

    #[test]
    fn thresholds_match_the_legacy_declarations() {
        assert_eq!(
            tool_result_threshold("Bash"),
            PersistenceThreshold::Chars(30_000)
        );
        assert_eq!(
            tool_result_threshold("PowerShell"),
            PersistenceThreshold::Chars(30_000)
        );
        assert_eq!(
            tool_result_threshold("Grep"),
            PersistenceThreshold::Chars(20_000)
        );
        assert_eq!(tool_result_threshold("Read"), PersistenceThreshold::Never);
        // 100k declared, clamped by the global 50k
        // (`DEFAULT_MAX_RESULT_SIZE_CHARS`, `toolLimits.ts:13`).
        assert_eq!(
            tool_result_threshold("Glob"),
            PersistenceThreshold::Chars(50_000)
        );
        assert_eq!(
            tool_result_threshold("AnUnknownTool"),
            PersistenceThreshold::Chars(50_000)
        );
    }

    #[test]
    fn alias_names_resolve_to_their_canonical_tool() {
        // `KillShell` is TaskStopTool's deprecated name; it declares 100k.
        assert_eq!(
            tool_result_threshold("KillShell"),
            PersistenceThreshold::Chars(50_000)
        );
    }

    #[test]
    fn an_under_cap_result_is_returned_unchanged_without_touching_the_filesystem() {
        let result = text_result("toolu_small", &"a".repeat(30_000));
        let out = maybe_persist_large_tool_result("Bash", result.clone(), called_never);
        assert_eq!(out, result);
        // Exactly at the cap is still under it: legacy persists strictly above.
        let at_cap = text_result("toolu_at_cap", &"a".repeat(50_000));
        assert_eq!(
            maybe_persist_large_tool_result("Glob", at_cap.clone(), called_never),
            at_cap
        );
    }

    #[test]
    fn a_result_over_its_tool_cap_is_persisted_with_a_preview_and_tag() {
        let dir = fixture_dir("bash-over");
        let text = "a".repeat(40_000);
        let result = text_result("toolu_bash_big", &text);
        let out = maybe_persist_large_tool_result("Bash", result, || Some(dir.clone()));

        let saved = dir.join("toolu_bash_big.txt");
        assert_eq!(std::fs::read_to_string(&saved).expect("saved"), text);
        assert!(
            out.content.starts_with(PERSISTED_OUTPUT_TAG),
            "{}",
            out.content
        );
        assert!(
            out.content.contains("Output too large (39.1KB)"),
            "{}",
            out.content
        );
        assert!(
            out.content
                .contains(&format!("Full output saved to: {}", saved.display())),
            "{}",
            out.content
        );
        assert!(
            out.content.contains("Preview (first and last 2KB):"),
            "{}",
            out.content
        );
        assert!(out.content.ends_with(PERSISTED_OUTPUT_CLOSING_TAG));
        assert!(out.content.contains("\n...\n"));
        assert!(out.content_blocks.is_none());
        assert!(!out.is_error);
        // The preview is exactly the 2000-unit window.
        let preview = out
            .content
            .split("Preview (first and last 2KB):\n")
            .nth(1)
            .expect("preview header")
            .split("\n...\n")
            .next()
            .expect("preview body");
        assert_eq!(preview.len(), PREVIEW_SIZE_BYTES);
    }

    #[test]
    fn grep_persists_strictly_above_twenty_thousand() {
        let dir = fixture_dir("grep-cap");
        let at_cap = text_result("toolu_grep_at", &"g".repeat(20_000));
        assert_eq!(
            maybe_persist_large_tool_result("Grep", at_cap.clone(), || Some(dir.clone())),
            at_cap
        );
        let over = text_result("toolu_grep_over", &"g".repeat(20_001));
        let out = maybe_persist_large_tool_result("Grep", over, || Some(dir.clone()));
        assert!(out.content.starts_with(PERSISTED_OUTPUT_TAG));
        assert!(dir.join("toolu_grep_over.txt").exists());
    }

    #[test]
    fn powershell_persists_strictly_above_thirty_thousand() {
        let dir = fixture_dir("powershell-cap");
        let at_cap = text_result("toolu_ps_at", &"p".repeat(30_000));
        assert_eq!(
            maybe_persist_large_tool_result("PowerShell", at_cap.clone(), || Some(dir.clone())),
            at_cap
        );
        let over = text_result("toolu_ps_over", &"p".repeat(30_001));
        let out = maybe_persist_large_tool_result("PowerShell", over, || Some(dir.clone()));
        assert!(out.content.starts_with(PERSISTED_OUTPUT_TAG));
        assert!(dir.join("toolu_ps_over.txt").exists());
    }

    /// A large Bash result's replacement is the shared template byte for byte,
    /// including the newline-aware 2000-unit preview and the size formatting.
    #[test]
    fn a_large_bash_result_matches_the_legacy_message_exactly() {
        let dir = fixture_dir("bash-exact-message");
        let text = "line of output\n".repeat(3_000);
        let out =
            maybe_persist_large_tool_result("Bash", text_result("toolu_bash_exact", &text), || {
                Some(dir.clone())
            });
        let persisted =
            persist_tool_result(&serde_json::json!(text.clone()), "toolu_bash_exact", &dir)
                .expect("persist");
        assert_eq!(out.content, build_large_tool_result_message(&persisted));
        assert_eq!(
            std::fs::read_to_string(dir.join("toolu_bash_exact.txt")).expect("saved"),
            text
        );
    }

    #[test]
    fn incomplete_shell_capture_offload_keeps_the_warning_and_error_flag() {
        let dir = fixture_dir("incomplete-shell");
        for name in ["Bash", "PowerShell"] {
            for failed in [false, true] {
                let id = format!("capture-{name}-{failed}");
                let text = format!(
                    "{}\nOnly bounded inline capture is available.\n{}{}",
                    super::super::shell_tools::INCOMPLETE_CAPTURE_NOTICE,
                    if failed { "Exit code 7\n" } else { "" },
                    "available prefix\n".repeat(4_000),
                );
                let original = ToolResult::sent(&id, &text, failed);
                let result = maybe_persist_large_tool_result(name, original, || Some(dir.clone()));
                assert_eq!(result.is_error, failed);
                assert_eq!(result.error_flag, Some(failed));
                assert!(result.content.starts_with(PERSISTED_OUTPUT_TAG));
                assert!(result.content.contains("Raw process output is incomplete"));
                assert!(
                    result
                        .content
                        .contains("Captured tool-result text saved to:")
                );
                assert!(!result.content.contains("Full output saved to:"));
                assert_eq!(result.content.contains("Exit code 7"), failed);
                assert_eq!(
                    std::fs::read_to_string(dir.join(format!("{id}.txt"))).unwrap(),
                    text
                );
                assert_eq!(
                    maybe_persist_large_tool_result(name, result.clone(), called_never),
                    result
                );
            }
        }
    }

    #[test]
    fn incomplete_shell_capture_offload_failure_preserves_available_inline_evidence() {
        let dir = fixture_dir("incomplete-shell-failed-write");
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, "preserve blocker").unwrap();
        let text = format!(
            "{}\nExit code 7\n{}",
            super::super::shell_tools::INCOMPLETE_CAPTURE_NOTICE,
            "captured prefix\n".repeat(4_000)
        );
        let original = ToolResult::sent("capture-failed", text, true);
        let result =
            maybe_persist_large_tool_result("Bash", original.clone(), || Some(blocker.clone()));
        assert_eq!(result, original);
        assert_eq!(
            std::fs::read_to_string(blocker).unwrap(),
            "preserve blocker"
        );
    }

    #[test]
    fn read_never_persists() {
        let result = text_result("toolu_read", &"r".repeat(500_000));
        assert_eq!(
            maybe_persist_large_tool_result("Read", result.clone(), called_never),
            result
        );
    }

    #[test]
    fn an_mcp_result_is_left_untouched() {
        let dir = fixture_dir("mcp-untouched");
        for name in [
            "mcp__slack__search",
            crate::mcp::LIST_MCP_RESOURCES_TOOL_NAME,
            crate::mcp::READ_MCP_RESOURCE_TOOL_NAME,
        ] {
            let result = text_result("mcp-slack-search-1", &"m".repeat(200_000));
            let out = maybe_persist_large_tool_result(name, result.clone(), called_never);
            assert_eq!(out, result, "{name} must not be offloaded here");
        }
        assert_eq!(std::fs::read_dir(&dir).expect("dir").count(), 0);
    }

    #[test]
    fn a_block_array_result_is_persisted_as_pretty_json_and_replaced_with_the_preview_string() {
        let dir = fixture_dir("blocks");
        let text = "b".repeat(60_000);
        let result = ToolResult::blocks(
            "toolu_blocks",
            "summary",
            vec![json!({"type": "text", "text": text})],
        );
        let out = maybe_persist_large_tool_result("Grep", result, || Some(dir.clone()));

        let saved = std::fs::read_to_string(dir.join("toolu_blocks.json")).expect("saved");
        let expected = serde_json::to_string_pretty(&json!([{"type": "text", "text":
            "b".repeat(60_000)}]))
        .expect("json");
        assert_eq!(saved, expected);
        assert!(out.content.starts_with(PERSISTED_OUTPUT_TAG));
        assert!(out.content_blocks.is_none());
        // `originalSize` is the UTF-16 length of the serialization, which is
        // the array JSON, not the 60k text payload.
        assert!(out.content.contains(&format!(
            "Output too large ({})",
            crate::mcp::format_file_size(utf16_len(&expected))
        )));
    }

    #[test]
    fn a_non_text_block_refusal_keeps_the_original_result() {
        let dir = fixture_dir("non-text");
        // A large text block puts the array over the cap; the sibling document
        // block is not an image, so it reaches `persistToolResult`, which
        // refuses any non-text block (`toolResultStorage.ts:143-151`).
        let result = ToolResult::blocks(
            "toolu_doc",
            "summary",
            vec![
                json!({"type": "text", "text": "t".repeat(60_000)}),
                json!({"type": "document", "source": {"type": "text", "data": "x"}}),
            ],
        );
        let out = maybe_persist_large_tool_result("Glob", result.clone(), || Some(dir.clone()));
        assert_eq!(out, result);
        assert_eq!(std::fs::read_dir(&dir).expect("dir").count(), 0);
    }

    #[test]
    fn an_image_block_is_never_persisted() {
        let dir = fixture_dir("image");
        let result = ToolResult::blocks(
            "toolu_image",
            "[image]",
            vec![
                json!({"type": "image", "source": {"type": "base64", "data": "A".repeat(100_000)}}),
            ],
        );
        let out = maybe_persist_large_tool_result("Read", result.clone(), called_never);
        assert_eq!(out, result);
        let out = maybe_persist_large_tool_result("Bash", result.clone(), called_never);
        assert_eq!(out, result);
        assert_eq!(std::fs::read_dir(&dir).expect("dir").count(), 0);
    }

    #[test]
    fn empty_results_take_the_marker_instead_of_being_persisted() {
        for (name, result) in [
            ("Bash", text_result("toolu_empty", "")),
            ("Grep", text_result("toolu_ws", "  \n\t ")),
            (
                "Bash",
                ToolResult::blocks("toolu_empty_blocks", "summary", Vec::new()),
            ),
        ] {
            let out = maybe_persist_large_tool_result(name, result, called_never);
            assert_eq!(out.content, format!("({name} completed with no output)"));
            assert!(out.content_blocks.is_none());
            assert!(!out.is_error);
        }
    }

    #[test]
    fn a_missing_directory_keeps_the_original_result() {
        let result = text_result("toolu_big", &"a".repeat(250_000));
        let out = maybe_persist_large_tool_result("Bash", result.clone(), || None);
        assert_eq!(out, result);
    }

    #[test]
    fn an_io_failure_keeps_the_original_result() {
        let dir = fixture_dir("io-failure");
        // A regular file where the tool-results directory should be: every
        // `create_dir_all` (and therefore every persist) fails.
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, "not a directory").expect("blocker");
        let result = text_result("toolu_big", &"a".repeat(250_000));
        let out = maybe_persist_large_tool_result("Bash", result.clone(), || Some(blocker.clone()));
        assert_eq!(out, result, "a failed persist must not lose the result");
        assert!(blocker.is_file());
    }

    #[test]
    fn an_existing_file_is_not_rewritten_and_the_preview_still_renders() {
        let dir = fixture_dir("eexist");
        let first = text_result("toolu_shared", &"a".repeat(60_000));
        let first_out = maybe_persist_large_tool_result("Bash", first, || Some(dir.clone()));
        let saved = std::fs::read_to_string(dir.join("toolu_shared.txt")).expect("saved");
        assert_eq!(saved, "a".repeat(60_000));

        // Same id, different content: `wx` fails with EEXIST, which legacy
        // treats as success and renders the preview from the NEW content.
        let second = text_result("toolu_shared", &"b".repeat(60_000));
        let second_out = maybe_persist_large_tool_result("Bash", second, || Some(dir.clone()));
        let still = std::fs::read_to_string(dir.join("toolu_shared.txt")).expect("saved");
        assert_eq!(still, "a".repeat(60_000), "the first write wins");
        assert!(second_out.content.starts_with(PERSISTED_OUTPUT_TAG));
        assert!(
            second_out.content.contains("bbbb"),
            "preview is the new content"
        );
        assert_ne!(first_out.content, second_out.content);
        assert_eq!(std::fs::read_dir(&dir).expect("dir").count(), 1);
    }

    #[test]
    fn an_error_result_is_offloaded_with_its_flag_intact() {
        let dir = fixture_dir("error-result");
        let result = ToolResult::failure("toolu_failed", "e".repeat(40_000));
        let out = maybe_persist_large_tool_result("Bash", result, || Some(dir.clone()));
        assert!(out.is_error);
        assert_eq!(out.error_flag, Some(true));
        assert!(out.content.starts_with(PERSISTED_OUTPUT_TAG));
        assert!(dir.join("toolu_failed.txt").exists());
    }

    #[test]
    fn the_resolved_directory_is_the_legacy_project_session_tool_results_path() {
        // Pure shape check against the same helper the MCP installer uses.
        let cwd = Path::new("C:/work/app");
        let dir = tool_results_dir_for(cwd, "session-1").expect("legacy home");
        assert!(dir.ends_with("session-1/tool-results"), "{}", dir.display());
        assert!(
            dir.to_string_lossy().contains("projects"),
            "{}",
            dir.display()
        );
    }

    fn assistant_tool_use(id: &str) -> crate::api::RichMessage {
        crate::api::RichMessage {
            role: "assistant".into(),
            content: vec![crate::api::ContentBlock::ToolUse(crate::tools::ToolCall {
                id: id.to_owned(),
                name: "Bash".into(),
                input: json!({}),
            })],
            is_meta: None,
        }
    }

    fn result_message(results: Vec<ToolResult>) -> crate::api::RichMessage {
        crate::api::RichMessage::tool_results(results)
    }

    fn replacement_texts(messages: &[crate::api::RichMessage]) -> Vec<(String, String)> {
        messages
            .iter()
            .flat_map(|message| message.content.iter())
            .filter_map(|block| match block {
                crate::api::ContentBlock::ToolResult(result) => {
                    Some((result.id.clone(), result.content.clone()))
                }
                _ => None,
            })
            .collect()
    }

    /// `reconstructForSubagentResume` (`toolResultStorage.ts:1001-1010`): a
    /// fork-inherited replacement with no sidechain record must be filled from
    /// the parent's live state, and the re-applied bytes must equal what the
    /// original run sent. Records still win, and the enforcement pass must not
    /// write a file or make a new decision.
    #[test]
    fn subagent_resume_gap_fill_reapplies_parent_replacements_byte_identically() {
        let dir = fixture_dir("subagent-resume-reapply");
        let parent_replacement =
            "<persisted-output>\nOutput too large (244.1KB). Full output saved to: parent.txt\n\nPreview (first and last 2KB):\nparent-preview\n...\n</persisted-output>".to_owned();
        let sidechain_replacement =
            "<persisted-output>\nOutput too large (97.7KB). Full output saved to: sidechain.txt\n\nPreview (first and last 2KB):\nsidechain-preview\n...\n</persisted-output>".to_owned();

        let mut parent = crate::tools::tool_result_budget::ContentReplacementState::default();
        parent.seen_ids.insert("toolu_parent".into());
        parent
            .replacements
            .insert("toolu_parent".into(), parent_replacement.clone());
        // The sidechain record is authoritative for an id both states cover.
        parent
            .replacements
            .insert("toolu_record".into(), "stale-parent-value".into());
        // Not a candidate in the resumed messages: must be dropped.
        parent
            .replacements
            .insert("toolu_absent".into(), "orphan".into());

        // The sidechain's own record shape, read through the legacy wire codec.
        let record =
            crate::tools::tool_result_budget::ToolResultReplacementRecord::from_wire(&json!({
                "kind": "tool-result",
                "toolUseId": "toolu_record",
                "replacement": sidechain_replacement,
            }))
            .expect("tool-result record");

        let mut resumed = vec![
            assistant_tool_use("toolu_parent"),
            assistant_tool_use("toolu_record"),
            assistant_tool_use("toolu_frozen"),
            result_message(vec![
                ToolResult::success("toolu_parent", "p".repeat(250_000)),
                ToolResult::success("toolu_record", "r".repeat(100_000)),
                ToolResult::success("toolu_frozen", "f".repeat(1_000)),
            ]),
        ];
        let mut state = reconstruct_for_subagent_resume(Some(&parent), &resumed, &[record.clone()])
            .expect("parent state enables the feature");

        assert!(state.seen_ids.contains("toolu_parent"));
        assert!(state.seen_ids.contains("toolu_record"));
        assert!(state.seen_ids.contains("toolu_frozen"));
        assert_eq!(
            state.replacements.get("toolu_parent"),
            Some(&parent_replacement)
        );
        assert_eq!(
            state.replacements.get("toolu_record"),
            Some(&record.replacement),
            "a sidechain record outranks the parent's inherited value"
        );
        assert!(!state.replacements.contains_key("toolu_absent"));
        assert!(!state.replacements.contains_key("toolu_frozen"));

        let report = crate::tools::tool_result_budget::enforce_tool_result_budget(
            &mut resumed,
            &mut state,
            &std::collections::BTreeSet::new(),
            crate::tools::tool_result_budget::get_per_message_budget_limit(None),
            Some(dir.as_path()),
        );
        assert!(report.newly_replaced.is_empty());
        assert_eq!(report.reapplied, 2);
        let contents = replacement_texts(&resumed);
        assert_eq!(contents[0].1, parent_replacement);
        assert_eq!(contents[1].1, record.replacement);
        assert_eq!(contents[2].1, "f".repeat(1_000));
        assert_eq!(
            std::fs::read_dir(&dir).expect("dir").count(),
            0,
            "re-applying inherited replacements must not write a new file"
        );
    }

    /// The feature-off arm and the candidate filter: no parent state means no
    /// reconstruction at all, and an inherited id the child transcript does not
    /// contain is inert rather than injected.
    #[test]
    fn subagent_resume_gap_fill_respects_the_gate_and_the_candidate_set() {
        assert!(
            reconstruct_for_subagent_resume(None, &[], &[]).is_none(),
            "undefined parent state is legacy's feature-off answer"
        );

        let mut parent = crate::tools::tool_result_budget::ContentReplacementState::default();
        parent
            .replacements
            .insert("toolu_absent".into(), "orphan".into());
        let resumed = vec![
            assistant_tool_use("toolu_live"),
            result_message(vec![ToolResult::success("toolu_live", "x")]),
        ];
        let state = reconstruct_for_subagent_resume(Some(&parent), &resumed, &[])
            .expect("parent state enables the feature");
        assert!(state.seen_ids.contains("toolu_live"));
        assert!(
            state.replacements.is_empty(),
            "an inherited id outside the child's messages is not a candidate"
        );
    }
}
