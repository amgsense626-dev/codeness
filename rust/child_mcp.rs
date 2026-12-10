//! Per-subagent MCP ownership. No client is borrowed from the parent registry.
use crate::{
    api::CancellationToken,
    mcp::{self, McpRegistry, McpServerEntry},
    tools::{ToolCall, ToolDefinition, ToolResult},
};
use anyhow::{Result, bail};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

/// Bridges the existing cancellation probe into in-flight provider/MCP work.
/// Drop wakes/joins the monitor; no monitor survives its owning agent run.
pub struct RunCancellation {
    pub flag: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    monitor: Option<thread::JoinHandle<()>>,
}
impl RunCancellation {
    pub fn new(
        probe: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
        token: Option<CancellationToken>,
    ) -> Self {
        let flag = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let monitor = probe.map(|probe| {
            let flag = flag.clone();
            let done = done.clone();
            thread::spawn(move || {
                while !done.load(Ordering::Acquire) {
                    if probe() {
                        flag.store(true, Ordering::Release);
                        if let Some(token) = &token {
                            token.cancel();
                        }
                        break;
                    }
                    thread::park_timeout(Duration::from_millis(20));
                }
            })
        });
        Self {
            flag,
            done,
            monitor,
        }
    }

    pub fn watch_token(token: &CancellationToken) -> Self {
        let token = token.clone();
        Self::new(Some(Arc::new(move || token.is_cancelled())), None)
    }
}
impl Drop for RunCancellation {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Release);
        if let Some(thread) = self.monitor.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

pub struct ChildMcp {
    registry: McpRegistry,
    pub definitions: Vec<ToolDefinition>,
    pub deferred: HashSet<String>,
    /// Parent-advertised name -> the name this child's registry has installed.
    ///
    /// A qualified parent name (`mcp__my_srv_2__tool`) can normalize to the
    /// bare name when the sibling that caused the qualifier did not connect in
    /// this child. Definitions still use the name the caller sent; execution
    /// translates through this map.
    request_names: BTreeMap<String, String>,
}
impl ChildMcp {
    pub fn connect(
        entries: &[McpServerEntry],
        allowed: &[String],
        cancelled: &AtomicBool,
        headers_helper: crate::mcp::HeadersHelperContext,
    ) -> Result<Self> {
        let family_requested = allowed.iter().any(|name| {
            matches!(
                name.as_str(),
                mcp::LIST_MCP_RESOURCES_TOOL_NAME | mcp::READ_MCP_RESOURCE_TOOL_NAME
            )
        });
        let allowed_segments: HashSet<String> = allowed
            .iter()
            .filter_map(|name| mcp::mcp_info_from_string(name).map(|(server, _)| server))
            .collect();
        // The parent may qualify a server that shares its normalized prefix
        // with another (`my.srv` / `my_srv` -> `my_srv` / `my_srv_2`). Accept
        // either the resolved qualifier or the bare segment, since a sibling
        // may have been unavailable before the parent assigned qualifiers.
        let candidates = server_candidate_segments(entries);
        let mut child = Self {
            registry: McpRegistry::new(),
            definitions: Vec::new(),
            deferred: HashSet::new(),
            request_names: BTreeMap::new(),
        };
        for entry in entries {
            // Resource-family-only agents need the servers too. Otherwise open
            // only a server for which the resolved child tool set has a name.
            //
            // The comparison is against the server's NORMALIZED name, not its
            // raw config key. A child's tool names are built by
            // `buildMcpToolName` (`src/services/mcp/mcpStringUtils.ts:50-52`),
            // whose prefix is `mcp__${normalizeNameForMCP(serverName)}__`, so a
            // server configured as `my.srv` advertises `mcp__my_srv__tool`. A
            // raw `entry.name()` comparison never matched those, so the child
            // silently dropped the server AND its tools (legacy connects the
            // server: `runAgent.ts:135-192` looks the config up by the agent's
            // own spec and connects it regardless of the shape of its name).
            let relevant = family_requested
                || candidates.get(entry.name()).is_some_and(|segments| {
                    segments
                        .iter()
                        .any(|segment| allowed_segments.contains(segment))
                });
            if !relevant {
                continue;
            }
            if cancelled.load(Ordering::Acquire) {
                bail!("subagent MCP discovery cancelled");
            }
            let discovered = child.registry.register_cancelable(
                entry.name().to_owned(),
                entry.connect(headers_helper)?,
                cancelled,
            )?;
            for tool in discovered {
                let advertised_name = if allowed.contains(&tool.name) {
                    tool.name.clone()
                } else {
                    let Some(candidates) = candidates.get(entry.name()) else {
                        continue;
                    };
                    let Some(advertised) =
                        allowed_name_for_native(allowed, candidates, &tool.native_name)
                    else {
                        continue;
                    };
                    advertised
                };
                if advertised_name != tool.name {
                    child
                        .request_names
                        .insert(advertised_name.clone(), tool.name.clone());
                }
                if mcp::is_deferred_mcp_tool(&tool) {
                    child.deferred.insert(advertised_name.clone());
                }
                // The child host advertises the same model-facing description the
                // parent does — legacy's truncated `prompt()`
                // (`client.ts:1784-1789`), not the raw `description()`.
                let description = tool.prompt_description();
                let mut definition =
                    ToolDefinition::new(advertised_name, description, tool.input_schema);
                if let Some(hint) = tool.search_hint.filter(|hint| !hint.trim().is_empty()) {
                    definition = definition.with_search_hint(hint);
                }
                child.definitions.push(definition);
            }
        }
        for tool in child.registry.family_tool_definitions() {
            if allowed.contains(&tool.name) {
                if mcp::family_tool_should_defer(&tool.name) {
                    child.deferred.insert(tool.name.clone());
                }
                child.definitions.push(tool);
            }
        }
        Ok(child)
    }
    pub fn execute(&mut self, call: &ToolCall, cancelled: &AtomicBool) -> Option<ToolResult> {
        if !self.definitions.iter().any(|tool| tool.name == call.name) {
            return None;
        }
        if cancelled.load(Ordering::Acquire) {
            return Some(ToolResult::failure(&call.id, "subagent MCP call cancelled"));
        }
        if let Some(result) = self
            .registry
            .call_family_tool(&call.name, call.input.clone())
        {
            return Some(match result {
                Ok(content) => ToolResult::success(&call.id, content),
                Err(error) => ToolResult::failure(&call.id, error),
            });
        }
        let registry_name = self
            .request_names
            .get(&call.name)
            .map(String::as_str)
            .unwrap_or(&call.name);
        Some(
            match self.registry.call_cancelable(
                &call.id,
                registry_name,
                call.input.clone(),
                cancelled,
            ) {
                // Same rule as the parent MCP path (`main.rs`): the array a
                // server's `content` produces must reach the wire as an array —
                // see `ToolResult::mcp`.
                Ok(result) => ToolResult::mcp(call.id.clone(), &result.content, result.is_error),
                Err(error) => ToolResult::failure(&call.id, error),
            },
        )
    }
}

/// The normalized server segment the parent registry assigns to every entry.
///
/// This mirrors `McpRegistry::rebuild_tools`'s group walk. The child receives
/// the parent's advertised names, which may contain `_2`/`_3` qualifiers, so
/// looking only at `normalize_name_for_mcp(entry.name())` drops the qualified
/// server and every tool it owns.
fn resolved_server_segments(entries: &[McpServerEntry]) -> BTreeMap<String, String> {
    let mut order = Vec::new();
    let mut seen = HashSet::new();
    for entry in entries {
        if seen.insert(entry.name().to_owned()) {
            order.push(entry.name().to_owned());
        }
    }
    let mut shared_bases: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for server in &order {
        shared_bases
            .entry(mcp::normalize_name_for_mcp(server))
            .or_default()
            .push(server.clone());
    }
    let unique_bases: BTreeSet<String> = shared_bases
        .iter()
        .filter(|(_, servers)| servers.len() == 1)
        .map(|(base, _)| base.clone())
        .collect();
    let mut used = BTreeSet::new();
    let mut segments = BTreeMap::new();
    for servers in shared_bases.values() {
        if servers.len() == 1 {
            let server = &servers[0];
            segments.insert(server.clone(), mcp::normalize_name_for_mcp(server));
            continue;
        }
        for server in servers {
            let base = mcp::normalize_name_for_mcp(server);
            let mut segment = base.clone();
            let mut counter = 2;
            while used.contains(&segment) || unique_bases.contains(&segment) {
                segment = format!("{base}_{counter}");
                counter += 1;
            }
            used.insert(segment.clone());
            segments.insert(server.clone(), segment);
        }
    }
    segments
}

/// Every public server segment a parent could have used for one configured
/// entry: the bare normalized name and its resolved collision qualifier.
fn server_candidate_segments(entries: &[McpServerEntry]) -> BTreeMap<String, BTreeSet<String>> {
    let resolved = resolved_server_segments(entries);
    entries
        .iter()
        .map(|entry| {
            let mut segments = BTreeSet::from([mcp::normalize_name_for_mcp(entry.name())]);
            if let Some(segment) = resolved.get(entry.name()) {
                segments.insert(segment.clone());
            }
            (entry.name().to_owned(), segments)
        })
        .collect()
}

fn allowed_name_for_native(
    allowed: &[String],
    server_segments: &BTreeSet<String>,
    native_name: &str,
) -> Option<String> {
    let native_name = mcp::normalize_name_for_mcp(native_name);
    allowed
        .iter()
        .find(|name| {
            mcp::mcp_info_from_string(name).is_some_and(|(server, tool)| {
                server_segments.contains(&server) && tool.as_deref() == Some(native_name.as_str())
            })
        })
        .cloned()
}










































































































































































































































































































































 

impl Drop for ChildMcp {
    fn drop(&mut self) {
        let _ = self.registry.close();
    }
}
