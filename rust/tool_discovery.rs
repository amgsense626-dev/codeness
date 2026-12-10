//! Request-time ToolSearch selection. Anthropic uses native reference blocks;
//! OpenAI adapters explicitly encode them as JSON text like the restored fork.
//! Other providers retain inline schemas until their wire paths are verified.
use crate::{
    api::{ApiClient, ContentBlock, ProviderKind, RichMessage},
    mcp,
    permissions::Permissions,
    tools::ToolDefinition,
};
use std::collections::HashSet;

/// Chat templates commonly extract an initial system message. Other adapters
/// lift system instructions into a separate field during serialization.
pub fn insert_catalog(
    history: &mut Vec<RichMessage>,
    pool: &[crate::tools::tool_search::SearchableTool],
    provider: ProviderKind,
) {
    let mut names: Vec<_> = pool
        .iter()
        .filter(|tool| tool.deferred)
        .map(|tool| tool.name.as_str())
        .collect();
    names.sort_unstable();
    let index = if provider == ProviderKind::OpenAiChat {
        history.iter().take_while(|m| m.role == "system").count()
    } else {
        0
    };
    let list = names.join("\n");
    history.insert(
        index,
        RichMessage::meta_user(format!(
            "<available-deferred-tools>\n{list}\n</available-deferred-tools>"
        )),
    );
}

pub fn discovered(messages: &[RichMessage]) -> HashSet<String> {
    messages
        .iter()
        .filter(|message| message.role == "user")
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            ContentBlock::ToolReferences { names, .. } => Some(names),
            _ => None,
        })
        .flatten()
        .cloned()
        .collect()
}

pub fn session_discovered(session: &crate::session::Session) -> HashSet<String> {
    let mut names = discovered(&session.rich_history);
    for entry in &session.transcript {
        if entry.subtype.as_deref() == Some("compact_boundary") {
            if let Some(tools) = entry
                .compact_metadata
                .as_ref()
                .and_then(|meta| meta.get("preCompactDiscoveredTools"))
                .and_then(serde_json::Value::as_array)
            {
                names.extend(
                    tools
                        .iter()
                        .filter_map(|name| name.as_str().map(str::to_owned)),
                );
            }
        }
    }
    names
}

pub fn enabled(
    client: &ApiClient,
    definitions: &[ToolDefinition],
    deferred: &HashSet<String>,
    permissions: &Permissions,
) -> bool {
    enabled_with_mode(
        client,
        definitions,
        deferred,
        permissions,
        std::env::var("ENABLE_TOOL_SEARCH").ok().as_deref(),
        mcp::tool_search_mode_from_env(),
    )
}

/// Request gate with its two environment inputs explicit, so the built-in-only
/// case is testable without process-global environment mutation.
fn enabled_with_mode(
    client: &ApiClient,
    definitions: &[ToolDefinition],
    deferred: &HashSet<String>,
    permissions: &Permissions,
    enable_tool_search: Option<&str>,
    mode: mcp::ToolSearchMode,
) -> bool {
    if !matches!(
        client.provider(),
        ProviderKind::Anthropic
            | ProviderKind::OpenAiChat
            | ProviderKind::OpenAiResponses
            | ProviderKind::Gemini
            | ProviderKind::Vertex
            | ProviderKind::Bedrock
    ) || !model_supports_tool_search(&client.model(), client.provider())
    {
        return false;
    }
    if !definitions.iter().any(|tool| tool.name == "ToolSearch")
        || permissions.is_blanket_denied("ToolSearch")
    {
        return false;
    }
    // Legacy's set is `isDeferredTool` over the whole table
    // (`claude.ts:1134-1140`), not the caller's runtime accumulator, so a
    // built-in `shouldDefer` tool counts even when `deferred` names only
    // MCP/LSP/Cron. Reading the accumulator alone made this `eligible` empty on
    // a `-p` run and disabled tool search (F-09).
    let eligible: Vec<_> = definitions
        .iter()
        .filter(|tool| is_deferred(&tool.name, deferred))
        .filter(|tool| !permissions.is_blanket_denied(&tool.name))
        .collect();
    if eligible.is_empty() {
        return false;
    }
    let value = enable_tool_search;
    if value.as_deref().is_none_or(str::is_empty)
        && !matches!(
            client.provider(),
            ProviderKind::Vertex | ProviderKind::Bedrock
        )
        && !client.is_first_party_endpoint()
    {
        return false;
    }
    match mode {
        mcp::ToolSearchMode::Standard => false,
        mcp::ToolSearchMode::Tst => true,
        mcp::ToolSearchMode::TstAuto => {
            // Source fallback: name+prompt+schema UTF-16 chars, 2.5 chars/token.
            // No token-count API is implemented here, so use its documented
            // fallback rather than making an external paid counting request.
            let percent = value
                .as_deref()
                .and_then(mcp::parse_auto_percentage)
                .unwrap_or(10) as u64;
            let chars: usize = eligible
                .iter()
                .map(|tool| {
                    tool.name.encode_utf16().count()
                        + tool.description.encode_utf16().count()
                        + tool.input_schema.to_string().encode_utf16().count()
                })
                .sum();
            chars as u64 >= context_window(&client.model()).saturating_mul(percent) / 100 * 5 / 2
        }
    }
}

/// Catalog-first tool-search model gate. Legacy disabled ToolSearch for any
/// model id containing `haiku`; the catalogue encodes that as `tool_search`.
/// An unknown id keeps the legacy lowercase-substring branch.
fn model_supports_tool_search(model: &str, provider: ProviderKind) -> bool {
    crate::model_catalog::capability_or_else(
        model,
        provider,
        crate::model_catalog::ModelCapability::ToolSearch,
        || legacy_model_supports_tool_search(model),
    )
}

/// Pre-catalog gate: `!model.to_ascii_lowercase().contains("haiku")`.
/// Retained as the unknown-id fallback and the differential-test oracle.
fn legacy_model_supports_tool_search(model: &str) -> bool {
    !model.to_ascii_lowercase().contains("haiku")
}

fn context_window(model: &str) -> u64 {
    // One resolver for the footer, the context panel and tool-search
    // budgeting. The previous local copy mirrored the env override and the
    // `[1m]` suffix but omitted deployment discovery, so a gateway that
    // published 1M still budgeted tool search against 200k.
    crate::compact::model_context_window(model).max(0) as u64
}

/// The effective `isDeferredTool` verdict: the caller's runtime set (MCP, LSP,
/// Cron, and any always-load-filtered exceptions it already applied) OR the
/// built-in `shouldDefer` classification. `enabled` and `request_tools` use
/// this; the search pool combines the same built-in predicate with its caller
/// verdict through `tools::is_deferred_tool`.
fn is_deferred(name: &str, deferred: &HashSet<String>) -> bool {
    deferred.contains(name) || crate::tools::is_deferred_tool_name(name)
}

pub fn request_tools(
    definitions: &[ToolDefinition],
    deferred: &HashSet<String>,
    history: &[RichMessage],
    carried: &HashSet<String>,
    enabled: bool,
    permissions: &Permissions,
) -> Vec<ToolDefinition> {
    let mut found = discovered(history);
    found.extend(carried.iter().cloned());
    definitions
        .iter()
        .filter(|tool| !permissions.is_blanket_denied(&tool.name))
        .filter(|tool| {
            if enabled {
                !is_deferred(&tool.name, deferred) || found.contains(&tool.name)
            } else {
                tool.name != "ToolSearch"
            }
        })
        .map(|tool| {
            let mut tool = tool.clone();
            tool.defer_loading = enabled && is_deferred(&tool.name, deferred);
            tool
        })
        .collect()
}

/// A model switch or explicit kill switch must not send old beta blocks to a
/// provider that cannot interpret them. Keep persisted originals unchanged.
pub fn request_history(history: &[RichMessage], enabled: bool) -> Vec<RichMessage> {
    let mut messages = history.to_vec();
    if !enabled {
        for message in &mut messages {
            for block in &mut message.content {
                if let ContentBlock::ToolReferences { id, .. } = block {
                    *block = ContentBlock::ToolResult(crate::tools::ToolResult::success(
                        id.clone(),
                        "[Tool references removed - tool search not enabled]",
                    ));
                }
            }
        }
    }
    messages
}


































































































































































































































































































































































































































 
