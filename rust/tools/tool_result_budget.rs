//! The per-message aggregate tool-result budget.
//!
//! Ported from `src/utils/toolResultStorage.ts:365-1010`: the replacement
//! state (`ContentReplacementState`), its provisioning/reconstruction, the
//! per-message limit resolver, and the enforcement itself
//! (`enforceToolResultBudget` / `applyToolResultBudget`).
//!
//! The enforcement is wired into the rich turn loop in `main.rs`
//! (`ask_rich`'s request assembly): every request is built from a CLONE of the
//! transcript, the budget mutates that clone exactly as legacy mutates its
//! `messagesForQuery` copy, and the persisted rich history keeps the original
//! tool results. Legacy records the decisions separately as
//! `content-replacement` transcript entries (`recordContentReplacement`); this
//! port writes the same entries through `Session::record_content_replacements`
//! and reads them back into `BudgetSession::provision` on resume, so a resumed
//! thread re-applies the byte-identical preview from its first run. Stale
//! entries after `/clear`, rewind or compact are never looked up (tool_use ids
//! are UUIDs, and reconstruction prunes records whose id is no longer a
//! candidate in the loaded messages).
//!
//! GrowthBook is resolved from the merged settings' `cachedGrowthBookFeatures`
//! by the caller (`main.rs`, same mechanism as `auto_dream`):
//! `tengu_hawthorn_steeple` gates provisioning and `tengu_hawthorn_window`
//! overrides the limit. The module itself takes the resolved values as
//! parameters so it stays testable without a settings document.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use serde_json::{Value, json};

use crate::{
    api::{ContentBlock, RichMessage},
    mcp::{MAX_TOOL_RESULTS_PER_MESSAGE_CHARS, PERSISTED_OUTPUT_TAG, persist_tool_result},
    session_memory::utf16_len,
    tools::ToolResult,
};

/// Legacy `ContentReplacementState` (`toolResultStorage.ts:390-393`): the ids
/// already considered for replacement plus the replacement text applied to
/// each of them.
///
/// Legacy uses `Set`/`Map`; the Rust port uses ordered collections so that
/// iteration over either map is deterministic. A fork must reach the same
/// replacement decisions as its source, and a hash-order iteration would make
/// that a property of the process rather than of the state.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ContentReplacementState {
    pub seen_ids: BTreeSet<String>,
    pub replacements: BTreeMap<String, String>,
}

/// Legacy `createContentReplacementState` (`toolResultStorage.ts:395-397`):
/// an empty state, as a cold-started thread begins with.
pub fn create_content_replacement_state() -> ContentReplacementState {
    ContentReplacementState::default()
}

/// Legacy `cloneContentReplacementState` (`toolResultStorage.ts:399-412`).
///
/// The fork (e.g. `agentSummary`) starts with state identical to its source so
/// that `enforceToolResultBudget` makes the same choices, producing the same
/// wire prefix and therefore a prompt-cache hit. Both collections own their
/// `String`s, so cloning them copies the contents: mutating either side
/// afterwards leaves the other unchanged in both directions.
///
/// No Rust caller yet: the subagent/fork paths that need a cache-sharing
/// clone are not wired (`runForkedAgent`, `createSubagentContext`). Kept
/// because the decision-identity property is what the state type exists for.
#[allow(dead_code)]
pub fn clone_content_replacement_state(
    source: &ContentReplacementState,
) -> ContentReplacementState {
    ContentReplacementState {
        seen_ids: source.seen_ids.clone(),
        replacements: source.replacements.clone(),
    }
}

/// Legacy `getPerMessageBudgetLimit` (`toolResultStorage.ts:414-434`).
///
/// The legacy function reads the GrowthBook flag `tengu_hawthorn_window` and
/// prefers it when it is a finite positive number, else falls back to
/// `MAX_TOOL_RESULTS_PER_MESSAGE_CHARS`. GrowthBook is not wired in Rust, so
/// the caller passes whatever it resolved — or `None` — as
/// `growthbook_override_chars`, and the defensive check stays here: a flag
/// cached as `null`/`NaN`/`Infinity`/a non-positive number must not become the
/// budget. A finite positive value truncates toward zero on the way to
/// `usize`, which can only lower the budget by less than one character.
///
/// A non-integral override below `1.0` therefore yields an empty budget, the
/// same effective limit legacy's `0.x`-character budget gives.
pub fn get_per_message_budget_limit(growthbook_override_chars: Option<f64>) -> usize {
    match growthbook_override_chars {
        Some(override_chars) if override_chars.is_finite() && override_chars > 0.0 => {
            override_chars as usize
        }
        _ => MAX_TOOL_RESULTS_PER_MESSAGE_CHARS,
    }
}

/// The tools that declare `maxResultSizeChars: Infinity` and therefore never
/// participate in this budget (`toolResultStorage.ts:812-818`).
///
/// Legacy derives the set from `toolUseContext.options.tools.filter(t =>
/// !Number.isFinite(t.maxResultSizeChars))`. `FileReadTool.ts:342` is the only
/// declaration of `Infinity` in `src/` (grep), and the Rust tool definitions
/// carry no `maxResultSizeChars` field, so the names are pinned here. A tool
/// that starts declaring `Infinity` must be added to this list.
pub const UNBOUNDED_RESULT_TOOL_NAMES: &[&str] = &["Read"];

/// `new Set(options.tools.filter(...).map(t => t.name))` (`query.ts:392-396`),
/// restricted to the tools this port advertises.
pub fn skip_tool_names(advertised: &[&str]) -> BTreeSet<String> {
    advertised
        .iter()
        .filter(|name| UNBOUNDED_RESULT_TOOL_NAMES.contains(name))
        .map(|name| (*name).to_owned())
        .collect()
}

/// One content-replacement decision (`toolResultStorage.ts:488-493`). Only the
/// `tool-result` kind exists today.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolResultReplacementRecord {
    pub tool_use_id: String,
    pub replacement: String,
}

impl ToolResultReplacementRecord {
    /// The `kind` discriminator of a `tool-result` record
    /// (`ContentReplacementRecord`, `toolResultStorage.ts:488-493`). Legacy
    /// writes it so future replacement mechanisms can share the entry type;
    /// [`Self::from_wire`] applies the same discriminator on read, exactly like
    /// `reconstructContentReplacementState`'s `r.kind === 'tool-result'`.
    pub const KIND: &'static str = "tool-result";

    /// The legacy transcript shape of one record:
    /// `{ kind, toolUseId, replacement }`. `replacement` is the exact string
    /// the model saw, stored rather than derived so preview-template changes
    /// cannot silently break prompt cache (`toolResultStorage.ts:474-482`).
    pub fn to_wire(&self) -> Value {
        json!({
            "kind": Self::KIND,
            "toolUseId": self.tool_use_id,
            "replacement": self.replacement,
        })
    }

    /// Parse one legacy record. Returns `None` for another `kind` (a future
    /// replacement mechanism this build does not apply), for a missing
    /// `toolUseId`/`replacement`, or for a non-string value. Legacy would
    /// index the malformed object and insert `undefined` into the map; a
    /// native session produced by this port never contains that shape, and a
    /// non-string cannot be a wire replacement message, so dropping it is the
    /// safe arm.
    pub fn from_wire(value: &Value) -> Option<Self> {
        if value.get("kind").and_then(Value::as_str) != Some(Self::KIND) {
            return None;
        }
        Some(Self {
            tool_use_id: value.get("toolUseId")?.as_str()?.to_owned(),
            replacement: value.get("replacement")?.as_str()?.to_owned(),
        })
    }
}

/// What one [`enforce_tool_result_budget`] call did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EnforcementReport {
    /// Replacements made THIS call (not re-applies), in selection order —
    /// legacy's `newlyReplaced`.
    pub newly_replaced: Vec<ToolResultReplacementRecord>,
    /// Previously-replaced results whose cached preview was re-applied.
    pub reapplied: usize,
    /// Messages whose fresh results crossed the limit and were persisted.
    pub messages_over_budget: usize,
    /// Selected results whose persist failed. Legacy logs the error in
    /// `persistToolResult` and treats the candidate as frozen-but-unreplaced;
    /// the original content is kept, so the model loses nothing.
    pub failed_persists: usize,
}

/// A candidate tool_result block, addressed by position so that unselected
/// history never has to be cloned. Legacy carries the content object itself;
/// the size and the persist read follow the same block either way.
#[derive(Clone, Debug)]
struct ToolResultCandidate {
    tool_use_id: String,
    message_index: usize,
    block_index: usize,
    size: usize,
}

/// `hasImageBlock` (`toolResultStorage.ts:505-514`).
fn has_image_block(blocks: &[Value]) -> bool {
    blocks
        .iter()
        .any(|block| block.get("type").and_then(Value::as_str) == Some("image"))
}

/// The wire value of a tool_result block's `content` (`ToolResultBlockParam`'s
/// string-or-blocks union).
fn wire_content(result: &ToolResult) -> Value {
    match &result.content_blocks {
        Some(blocks) => Value::Array(blocks.clone()),
        None => Value::String(result.content.clone()),
    }
}

/// `collectCandidatesFromMessage` (`toolResultStorage.ts:558-577`): non-empty,
/// non-image, not-already-compacted tool_result blocks of one user message.
///
/// Sized from the block itself, never from a cloned `content` value: a large
/// block-array result in history is examined on every turn, and legacy only
/// holds a reference here.
fn collect_candidates_from_message(
    message_index: usize,
    message: &RichMessage,
) -> Vec<ToolResultCandidate> {
    if message.role != "user" {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (block_index, block) in message.content.iter().enumerate() {
        let ContentBlock::ToolResult(result) = block else {
            continue;
        };
        let size = match &result.content_blocks {
            Some(blocks) => {
                // `!block.content` is JS truthiness: `''` is empty, `[]` is
                // NOT, so an empty array is still a zero-sized candidate.
                if has_image_block(blocks) {
                    continue;
                }
                blocks
                    .iter()
                    .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                    .filter_map(|block| block.get("text").and_then(Value::as_str))
                    .map(utf16_len)
                    .sum()
            }
            None => {
                if result.content.is_empty() || result.content.starts_with(PERSISTED_OUTPUT_TAG) {
                    continue;
                }
                utf16_len(&result.content)
            }
        };
        out.push(ToolResultCandidate {
            tool_use_id: result.id.clone(),
            message_index,
            block_index,
            size,
        });
    }
    out
}

/// `collectCandidatesByMessage` (`toolResultStorage.ts:597-651`).
///
/// A group is a maximal run of non-assistant messages; only an assistant
/// message creates a wire boundary. Legacy additionally keeps one group when
/// the SAME assistant `message.id` re-appears (streaming fragments,
/// interleaved coordinator streams). Rust appends exactly one `RichMessage`
/// per provider turn and carries no message id, so every assistant message is
/// a boundary here; the fragment case cannot occur in this transcript shape.
fn collect_candidates_by_message(messages: &[RichMessage]) -> Vec<Vec<ToolResultCandidate>> {
    let mut groups: Vec<Vec<ToolResultCandidate>> = Vec::new();
    let mut current: Vec<ToolResultCandidate> = Vec::new();
    for (message_index, message) in messages.iter().enumerate() {
        if message.role == "user" {
            current.extend(collect_candidates_from_message(message_index, message));
        } else if message.role == "assistant" {
            if !current.is_empty() {
                groups.push(std::mem::take(&mut current));
            }
        }
    }
    if !current.is_empty() {
        groups.push(current);
    }
    groups
}

/// The ids whose tool name is in `skip_tool_names`, with `Map.set` overwrite
/// semantics for duplicate ids.
///
/// `buildToolNameMap` builds the whole id → name map, but this budget only
/// ever asks whether an id resolves to a skipped tool. Recording just those ids
/// avoids cloning every tool name in a long transcript; a later duplicate id
/// with a non-skipped name removes the entry, matching the last-set name.
fn collect_skipped_tool_ids(
    messages: &[RichMessage],
    skip_tool_names: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut skipped = BTreeSet::new();
    for message in messages {
        if message.role != "assistant" {
            continue;
        }
        for block in &message.content {
            if let ContentBlock::ToolUse(call) = block {
                if skip_tool_names.contains(&call.name) {
                    skipped.insert(call.id.clone());
                } else {
                    skipped.remove(&call.id);
                }
            }
        }
    }
    skipped
}

#[derive(Default)]
struct CandidatePartition {
    must_reapply: Vec<ToolResultCandidate>,
    frozen: Vec<ToolResultCandidate>,
    fresh: Vec<ToolResultCandidate>,
}

/// `partitionByPriorDecision` (`toolResultStorage.ts:653-680`).
fn partition_by_prior_decision(
    candidates: Vec<ToolResultCandidate>,
    state: &ContentReplacementState,
) -> CandidatePartition {
    let mut partition = CandidatePartition::default();
    for candidate in candidates {
        match state.replacements.get(&candidate.tool_use_id) {
            Some(_) => partition.must_reapply.push(candidate),
            None if state.seen_ids.contains(&candidate.tool_use_id) => {
                partition.frozen.push(candidate);
            }
            None => partition.fresh.push(candidate),
        }
    }
    partition
}

/// `selectFreshToReplace` (`toolResultStorage.ts:682-700`): largest first,
/// stopping as soon as `frozen + remaining fresh` is at or under budget. Ties
/// keep encounter order (`Array.prototype.sort` is stable since ES2019 and
/// `slice().sort_by` is stable here).
fn select_fresh_to_replace(
    fresh: &[ToolResultCandidate],
    frozen_size: usize,
    limit: usize,
) -> Vec<ToolResultCandidate> {
    let mut sorted = fresh.to_vec();
    sorted.sort_by(|a, b| b.size.cmp(&a.size));
    let mut selected = Vec::new();
    let mut remaining = frozen_size + fresh.iter().map(|c| c.size).sum::<usize>();
    for candidate in sorted {
        if remaining <= limit {
            break;
        }
        remaining = remaining.saturating_sub(candidate.size);
        selected.push(candidate);
    }
    selected
}

/// Legacy `buildReplacement` (`toolResultStorage.ts:733-742`) over the ported
/// persist/build pair in `mcp.rs`.
fn build_replacement(content: &Value, tool_use_id: &str, directory: &Path) -> Option<String> {
    persist_tool_result(content, tool_use_id, directory)
        .ok()
        .map(|persisted| {
            super::tool_result_offload::build_persisted_result_message(content, &persisted)
        })
}

/// `enforceToolResultBudget` (`toolResultStorage.ts:769-904`).
///
/// For each API-level user message whose tool_result blocks together exceed
/// `limit`, the largest FRESH (never-before-seen) results in THAT message are
/// persisted to disk and replaced with previews. `state` is mutated in place:
/// once a result is seen its fate is frozen for the conversation.
///
/// `tool_results_dir` is `getToolResultsDir()`; `None` (no legacy home or no
/// readable cwd) makes every persist fail the way an unwritable directory does
/// — the original results are kept and the ids are frozen.
pub fn enforce_tool_result_budget(
    messages: &mut [RichMessage],
    state: &mut ContentReplacementState,
    skip_tool_names: &BTreeSet<String>,
    limit: usize,
    tool_results_dir: Option<&Path>,
) -> EnforcementReport {
    let candidates_by_message = collect_candidates_by_message(messages);
    let skipped_tool_ids = if skip_tool_names.is_empty() {
        None
    } else {
        Some(collect_skipped_tool_ids(messages, skip_tool_names))
    };
    let should_skip = |id: &str| -> bool {
        skipped_tool_ids
            .as_ref()
            .is_some_and(|ids| ids.contains(id))
    };

    let mut replacement_map: BTreeMap<String, String> = BTreeMap::new();
    let mut to_persist: Vec<ToolResultCandidate> = Vec::new();
    let mut report = EnforcementReport::default();

    for candidates in candidates_by_message {
        let partition = partition_by_prior_decision(candidates, state);

        // Re-apply: pure map lookups. No file I/O, byte-identical, cannot fail.
        for candidate in &partition.must_reapply {
            if let Some(replacement) = state.replacements.get(&candidate.tool_use_id) {
                replacement_map.insert(candidate.tool_use_id.clone(), replacement.clone());
            }
            state.seen_ids.insert(candidate.tool_use_id.clone());
        }
        for candidate in &partition.frozen {
            state.seen_ids.insert(candidate.tool_use_id.clone());
        }
        report.reapplied += partition.must_reapply.len();

        if partition.fresh.is_empty() {
            continue;
        }

        // Tools whose result must never persist (`Read`) are marked seen so the
        // decision sticks, and do not count toward freshSize.
        let mut eligible: Vec<ToolResultCandidate> = Vec::new();
        for candidate in partition.fresh {
            if should_skip(&candidate.tool_use_id) {
                state.seen_ids.insert(candidate.tool_use_id.clone());
            } else {
                eligible.push(candidate);
            }
        }

        let frozen_size: usize = partition.frozen.iter().map(|c| c.size).sum();
        let fresh_size: usize = eligible.iter().map(|c| c.size).sum();
        let selected = if frozen_size + fresh_size > limit {
            select_fresh_to_replace(&eligible, frozen_size, limit)
        } else {
            Vec::new()
        };

        // Every candidate NOT selected becomes seen NOW, atomically with the
        // decision; selected ids are added after the persist, next to
        // `replacements.set`, so no reader ever sees seen-without-replacement.
        {
            let selected_ids: BTreeSet<&str> = selected
                .iter()
                .map(|candidate| candidate.tool_use_id.as_str())
                .collect();
            for candidate in &eligible {
                if !selected_ids.contains(candidate.tool_use_id.as_str()) {
                    state.seen_ids.insert(candidate.tool_use_id.clone());
                }
            }
        }

        if selected.is_empty() {
            continue;
        }
        report.messages_over_budget += 1;
        to_persist.extend(selected);
    }

    if replacement_map.is_empty() && to_persist.is_empty() {
        return report;
    }

    // Legacy runs these concurrently (`Promise.all`); persistence is
    // independent per id, so sequential order cannot change the bytes.
    for candidate in to_persist {
        let content = match &messages[candidate.message_index].content[candidate.block_index] {
            ContentBlock::ToolResult(result) => wire_content(result),
            _ => continue,
        };
        let replacement = tool_results_dir
            .and_then(|directory| build_replacement(&content, &candidate.tool_use_id, directory));
        // Mark seen post-persist, atomically with replacements.set for success.
        // A failed persist is seen-but-unreplaced: the original content was
        // sent to the model, so freezing it going forward is correct.
        state.seen_ids.insert(candidate.tool_use_id.clone());
        let Some(replacement) = replacement else {
            report.failed_persists += 1;
            continue;
        };
        replacement_map.insert(candidate.tool_use_id.clone(), replacement.clone());
        state
            .replacements
            .insert(candidate.tool_use_id.clone(), replacement.clone());
        report.newly_replaced.push(ToolResultReplacementRecord {
            tool_use_id: candidate.tool_use_id,
            replacement,
        });
    }

    if replacement_map.is_empty() {
        return report;
    }

    // `replaceToolResultContents` (`toolResultStorage.ts:703-731`): only blocks
    // whose id has a replacement are touched; every other block is unchanged.
    for message in messages.iter_mut() {
        if message.role != "user" {
            continue;
        }
        for block in message.content.iter_mut() {
            let ContentBlock::ToolResult(result) = block else {
                continue;
            };
            let Some(replacement) = replacement_map.get(&result.id) else {
                continue;
            };
            // Legacy replaces `content` with the preview string and keeps the
            // rest of the block. A block-array result therefore becomes a
            // string, which is why `content_blocks` is cleared here.
            result.content = replacement.clone();
            result.content_blocks = None;
        }
    }

    report
}

/// `applyToolResultBudget` (`toolResultStorage.ts:924-936`): the query-loop
/// gateway. `state` `None` means the feature is disabled → no-op.
pub fn apply_tool_result_budget(
    messages: &mut [RichMessage],
    state: Option<&mut ContentReplacementState>,
    skip_tool_names: &BTreeSet<String>,
    limit: usize,
    tool_results_dir: Option<&Path>,
) -> EnforcementReport {
    let Some(state) = state else {
        return EnforcementReport::default();
    };
    enforce_tool_result_budget(messages, state, skip_tool_names, limit, tool_results_dir)
}

/// `provisionContentReplacementState` (`toolResultStorage.ts:447-461`).
///
/// `enabled` is the resolved `tengu_hawthorn_steeple` gate: off → `None`, and
/// `apply_tool_result_budget` is then a no-op. With initial messages present,
/// the state is reconstructed (freeze everything already sent);
/// [`reconstruct_content_replacement_state`] over an empty slice is exactly
/// `createContentReplacementState`.
pub fn provision_content_replacement_state(
    enabled: bool,
    initial_messages: &[RichMessage],
    records: &[ToolResultReplacementRecord],
) -> Option<ContentReplacementState> {
    if !enabled {
        return None;
    }
    Some(reconstruct_content_replacement_state(
        initial_messages,
        records,
    ))
}

/// `reconstructContentReplacementState` (`toolResultStorage.ts:960-985`) minus
/// the `inheritedReplacements` gap-fill, which lives in its own wrapper
/// (`tool_result_offload::reconstruct_for_subagent_resume`) so the resume path
/// keeps legacy's ordering: records first, inherited values fill only gaps.
/// Every candidate in the loaded messages is marked seen — being in the
/// transcript means it was sent to the model — and records populate the
/// replacement map for byte-identical re-apply. Records for ids not present in
/// the messages are skipped.
pub fn reconstruct_content_replacement_state(
    messages: &[RichMessage],
    records: &[ToolResultReplacementRecord],
) -> ContentReplacementState {
    let mut state = create_content_replacement_state();
    for candidate in collect_candidates_by_message(messages)
        .into_iter()
        .flatten()
    {
        state.seen_ids.insert(candidate.tool_use_id);
    }
    for record in records {
        if state.seen_ids.contains(&record.tool_use_id) {
            state
                .replacements
                .insert(record.tool_use_id.clone(), record.replacement.clone());
        }
    }
    state
}

/// The per-conversation budget session held on `ToolRegistry`.
///
/// Legacy keeps one `ContentReplacementState` per conversation thread
/// (`ToolUseContext.contentReplacementState`), provisioned once by the REPL
/// (`REPL.tsx:1535-1537`) and never reset — stale entries after `/clear`,
/// rewind, resume or compact are never looked up because tool_use ids are
/// unique. `main.rs` mirrors that lifecycle: the struct is created at registry
/// open, `provision` runs once at the top of `ask_rich`, and `apply_to` mutates
/// the request copy on every round.
///
/// `enabled` is the resolved `tengu_hawthorn_steeple` gate and
/// `limit_override` the resolved `tengu_hawthorn_window`; both come from the
/// merged settings' cached GrowthBook features. `tool_results_dir` is resolved
/// lazily (the process session id is only bound after registry open) and
/// `None` when there is no legacy home or readable cwd.
#[derive(Debug, Default)]
pub struct BudgetSession {
    pub enabled: bool,
    pub limit_override: Option<f64>,
    pub tool_results_dir: Option<PathBuf>,
    pub state: Option<ContentReplacementState>,
}

impl BudgetSession {
    /// Provision the state once for this conversation thread. Prior messages
    /// are frozen; with an empty transcript this is a fresh state. `records`
    /// are the `content-replacement` decisions already persisted in the
    /// session transcript (`Session::content_replacement_records`), which
    /// populate the replacement map so a resumed thread re-applies the exact
    /// preview bytes from its first run. No-op when the feature is off or the
    /// thread was already provisioned.
    pub fn provision(
        &mut self,
        initial_messages: &[RichMessage],
        records: &[ToolResultReplacementRecord],
    ) {
        if !self.enabled || self.state.is_some() {
            return;
        }
        self.state = provision_content_replacement_state(true, initial_messages, records);
    }

    /// `applyToolResultBudget` at the query loop: no-op while the state is
    /// absent (feature off / not provisioned).
    pub fn apply_to(
        &mut self,
        messages: &mut [RichMessage],
        skip_tool_names: &BTreeSet<String>,
    ) -> EnforcementReport {
        apply_tool_result_budget(
            messages,
            self.state.as_mut(),
            skip_tool_names,
            get_per_message_budget_limit(self.limit_override),
            self.tool_results_dir.as_deref(),
        )
    }
}






















































































































































































































































































































































































































































































































































































































































































































































































































 
