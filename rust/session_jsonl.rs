//! Legacy JSONL transcript model, read-only discovery, and loss-aware import.
//!
//! Three entry points share one parser:
//!
//! * [`read_transcript`] / [`discover`] are strictly read-only. They never
//!   write, rename, delete, or migrate the legacy file, and they never touch
//!   credentials. A malformed line is isolated into
//!   [`LegacyTranscript::quarantine`] instead of aborting the whole read, so a
//!   single corrupt append cannot hide an otherwise valid conversation.
//! * [`import`] materializes a Rust-native [`Session`] on explicit request. It
//!   preserves the `parentUuid` chain, tool_use / tool_result / thinking
//!   blocks, and every session-scoped metadata entry it understands. Anything
//!   it cannot represent is reported in `metadata.migration_warnings`; the
//!   source file is left byte-identical.
//! * [`convert`] is the older text-only importer, retained for
//!   `--migrate-session` with its fail-closed contract. It now streams the
//!   source line by line instead of buffering the whole file.

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::{BufRead, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::api::{ContentBlock, Message, RichMessage};
use crate::command_queue::{QueueAuditSink, QueueAuditSinkMetrics, QueueOperation};
use crate::commit_attribution::{AttributionSnapshotMessage, FileAttributionState};
use crate::fs_atomic::{WriteOptions, write_atomic};
use crate::session::{Session, validate_session_id};
use crate::tools::{ToolCall, ToolResult};

/// Legacy `type` discriminator of a transcript line.
///
/// Mirrors the legacy `Entry` union in `src/types/logs.ts`. Unknown types are
/// preserved as [`EntryKind::Other`] instead of being dropped, so a future
/// legacy release cannot silently change what an import reports.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EntryKind {
    User,
    Assistant,
    System,
    Attachment,
    /// UI-only progress ticks. Never part of the persisted chain.
    Progress,
    Summary,
    CustomTitle,
    AiTitle,
    LastPrompt,
    TaskSummary,
    Tag,
    AgentName,
    AgentColor,
    AgentSetting,
    PrLink,
    Mode,
    WorktreeState,
    FileHistorySnapshot,
    AttributionSnapshot,
    ContentReplacement,
    SpeculationAccept,
    ContextCollapseCommit,
    ContextCollapseSnapshot,
    QueueOperation,
    /// Any entry type this build does not model yet. Preserved verbatim.
    Other(String),
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl EntryKind {
    /// Parse a legacy `"type"` string. Never fails: unknown values round-trip
    /// through [`EntryKind::Other`].
    pub fn from_legacy(kind: &str) -> Self {
        match kind {
            "user" => Self::User,
            "assistant" => Self::Assistant,
            "system" => Self::System,
            "attachment" => Self::Attachment,
            "progress" => Self::Progress,
            "summary" => Self::Summary,
            "custom-title" => Self::CustomTitle,
            "ai-title" => Self::AiTitle,
            "last-prompt" => Self::LastPrompt,
            "task-summary" => Self::TaskSummary,
            "tag" => Self::Tag,
            "agent-name" => Self::AgentName,
            "agent-color" => Self::AgentColor,
            "agent-setting" => Self::AgentSetting,
            "pr-link" => Self::PrLink,
            "mode" => Self::Mode,
            "worktree-state" => Self::WorktreeState,
            "file-history-snapshot" => Self::FileHistorySnapshot,
            "attribution-snapshot" => Self::AttributionSnapshot,
            "content-replacement" => Self::ContentReplacement,
            "speculation-accept" => Self::SpeculationAccept,
            "marble-origami-commit" => Self::ContextCollapseCommit,
            "marble-origami-snapshot" => Self::ContextCollapseSnapshot,
            "queue-operation" => Self::QueueOperation,
            other => Self::Other(other.to_owned()),
        }
    }

    pub fn as_legacy(&self) -> &str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::System => "system",
            Self::Attachment => "attachment",
            Self::Progress => "progress",
            Self::Summary => "summary",
            Self::CustomTitle => "custom-title",
            Self::AiTitle => "ai-title",
            Self::LastPrompt => "last-prompt",
            Self::TaskSummary => "task-summary",
            Self::Tag => "tag",
            Self::AgentName => "agent-name",
            Self::AgentColor => "agent-color",
            Self::AgentSetting => "agent-setting",
            Self::PrLink => "pr-link",
            Self::Mode => "mode",
            Self::WorktreeState => "worktree-state",
            Self::FileHistorySnapshot => "file-history-snapshot",
            Self::AttributionSnapshot => "attribution-snapshot",
            Self::ContentReplacement => "content-replacement",
            Self::SpeculationAccept => "speculation-accept",
            Self::ContextCollapseCommit => "marble-origami-commit",
            Self::ContextCollapseSnapshot => "marble-origami-snapshot",
            Self::QueueOperation => "queue-operation",
            Self::Other(other) => other,
        }
    }

    /// Single source of truth for what constitutes a transcript message.
    /// `progress` is deliberately excluded: it is ephemeral UI state and must
    /// not anchor a resume chain.
    pub fn is_transcript_message(&self) -> bool {
        matches!(
            self,
            Self::User | Self::Assistant | Self::Attachment | Self::System
        )
    }

    /// Entries that participate in the `parentUuid` chain.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn is_chain_participant(&self) -> bool {
        !matches!(self, Self::Progress)
    }

    /// Whether this entry is a session-scoped metadata record rather than a
    /// conversation turn.
    pub fn is_metadata(&self) -> bool {
        !self.is_transcript_message() && !matches!(self, Self::Progress)
    }
}

/// One content block inside a transcript message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TranscriptBlock {
    #[serde(rename = "codeness_responses_reasoning")]
    ResponsesReasoning {
        payload: crate::api::ResponsesReasoningItem,
    },
    Text {
        text: String,
    },
    Thinking {
        thinking: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    /// A legacy `redacted_thinking` block. It shares no field with `Thinking`:
    /// its only content is the opaque `data`, which the provider requires back
    /// verbatim. Folding it into `Thinking` lost the payload outright — the
    /// block imported as empty text and replayed as nothing.
    RedactedThinking {
        data: String,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        tool_use_id: String,
        is_error: bool,
        content: String,
    },
    Image {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        media_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
    },
    Document {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        media_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<String>,
    },
    /// A block type this build does not model. Kept verbatim.
    Other {
        block_type: String,
        raw: Value,
    },
}

impl TranscriptBlock {
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text { text } => Some(text),
            _ => None,
        }
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn tool_result_id(&self) -> Option<&str> {
        match self {
            Self::ToolResult { tool_use_id, .. } => Some(tool_use_id),
            _ => None,
        }
    }

    pub fn is_tool_use(&self) -> bool {
        matches!(self, Self::ToolUse { .. })
    }

    pub fn is_tool_result(&self) -> bool {
        matches!(self, Self::ToolResult { .. })
    }
}

/// `forkedFrom` traceability written on every entry a `/branch` fork copies
/// (`src/commands/branch/branch.ts:26-31,126-133`): the source session and the
/// source entry's uuid.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForkedFrom {
    pub session_id: String,
    pub message_uuid: String,
}

/// A single legacy transcript line, modelled in full.
///
/// `raw` keeps the original JSON object so a reader can round-trip fields this
/// build does not know about without inventing them.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TranscriptEntry {
    pub kind: EntryKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_uuid: Option<String>,
    /// Preserves the logical parent when `parent_uuid` was nullified for a
    /// session break (compact boundaries use this).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logical_parent_uuid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entrypoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    #[serde(default)]
    pub is_sidechain: bool,
    #[serde(default)]
    pub is_meta: bool,
    #[serde(default)]
    pub is_compact_summary: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtype: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// `message.id` — groups streaming siblings of one API response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    /// Branch provenance: set on entries copied by `/branch`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from: Option<ForkedFrom>,
    /// `compactMetadata` on a `system` / `compact_boundary` entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compact_metadata: Option<Value>,
    /// Parsed `message.content` blocks. Empty for metadata entries.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocks: Vec<TranscriptBlock>,
    /// The original JSON object, unmodified.
    #[serde(default)]
    pub raw: Value,
}

impl TranscriptEntry {
    pub fn is_compact_boundary(&self) -> bool {
        self.kind == EntryKind::System && self.subtype.as_deref() == Some("compact_boundary")
    }

    /// Concatenated visible text. Tool-only and thinking-only turns yield "".
    pub fn text_content(&self) -> String {
        self.blocks
            .iter()
            .filter_map(TranscriptBlock::as_text)
            .collect::<String>()
    }

    pub fn has_tool_result(&self) -> bool {
        self.blocks.iter().any(TranscriptBlock::is_tool_result)
    }

    pub fn has_tool_use(&self) -> bool {
        self.blocks.iter().any(TranscriptBlock::is_tool_use)
    }

    fn carries_replay_state(&self) -> bool {
        self.blocks.iter().any(|block| {
            matches!(
                block,
                TranscriptBlock::ToolUse { .. }
                    | TranscriptBlock::ToolResult { .. }
                    | TranscriptBlock::Thinking { .. }
                    | TranscriptBlock::RedactedThinking { .. }
                    | TranscriptBlock::ResponsesReasoning { .. }
                    | TranscriptBlock::Image { .. }
                    | TranscriptBlock::Document { .. }
            )
        })
    }

    fn mirror_format(&self) -> Option<crate::config::ApiFormat> {
        serde_json::from_value(self.raw.get("codenessApiFormat")?.clone()).ok()
    }

    fn mirror_replay_role(&self) -> Result<&str> {
        let Some(role) = self.raw.get("codenessRole") else {
            return Ok(self.kind.as_legacy());
        };
        if role != "system"
            || self.kind != EntryKind::User
            || self.mirror_format().is_none()
            || self.blocks.is_empty()
            || !self.blocks.iter().all(|block| matches!(block, TranscriptBlock::Text { .. }))
        {
            bail!("invalid native JSONL mirror role metadata");
        }
        Ok("system")
    }

    /// Legacy `hasVisibleUserContent`: text or media, not a bare tool_result,
    /// and never a meta message.
    pub fn has_visible_user_content(&self) -> bool {
        if self.kind != EntryKind::User || self.is_meta {
            return false;
        }
        self.blocks.iter().any(|block| {
            matches!(
                block,
                TranscriptBlock::Text { .. }
                    | TranscriptBlock::Image { .. }
                    | TranscriptBlock::Document { .. }
            )
        })
    }

    /// Legacy `hasVisibleAssistantContent`: a non-blank text block.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn has_visible_assistant_content(&self) -> bool {
        self.kind == EntryKind::Assistant
            && self
                .blocks
                .iter()
                .any(|block| block.as_text().is_some_and(|text| !text.trim().is_empty()))
    }

    /// Convert parsed blocks into provider-neutral replay blocks. Returns the
    /// blocks together with the list of legacy block types that had no Rust
    /// representation (used for migration warnings).
    pub fn replay_blocks(&self) -> (Vec<ContentBlock>, Vec<String>) {
        let mut blocks = Vec::new();
        let mut dropped = Vec::new();
        for block in &self.blocks {
            match block {
                TranscriptBlock::ResponsesReasoning { payload } => {
                    blocks.push(ContentBlock::ResponsesReasoning(payload.clone()));
                }
                TranscriptBlock::Text { text } => {
                    blocks.push(ContentBlock::Text(text.clone()));
                }
                TranscriptBlock::Thinking {
                    thinking,
                    signature,
                } => match signature {
                    // A signed block carries its replay credential, so it
                    // imports as the same block the live stream produced and a
                    // resumed session can send it back to Anthropic.
                    Some(signature) => blocks.push(ContentBlock::Thinking {
                        thinking: thinking.clone(),
                        signature: signature.clone(),
                    }),
                    None => blocks.push(ContentBlock::Reasoning(thinking.clone())),
                },
                TranscriptBlock::RedactedThinking { data } => {
                    blocks.push(ContentBlock::RedactedThinking { data: data.clone() })
                }
                TranscriptBlock::ToolUse { id, name, input } => {
                    blocks.push(ContentBlock::ToolUse(ToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        input: input.clone(),
                    }));
                }
                TranscriptBlock::ToolResult {
                    tool_use_id,
                    is_error,
                    content,
                } => {
                    // The legacy parser's text projection flattens content.
                    // Recover pure ToolSearch reference arrays from the retained
                    // raw entry rather than guessing from a JSON-looking string.
                    let raw_block = self
                        .raw
                        .pointer("/message/content")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .find(|item| {
                            item["type"] == "tool_result"
                                && item["tool_use_id"].as_str() == Some(tool_use_id)
                        });
                    // The same raw block answers a second question: whether the
                    // `is_error` KEY was on it at all. The parsed
                    // `TranscriptBlock` folds "absent" and "present but false"
                    // together (`:1180` defaults to `false`), and legacy produces
                    // both — a completed Bash call writes `"is_error":false`
                    // (`BashTool.tsx:621`) while every other tool's mapper omits
                    // the key. Reading the raw JSON restores the difference for a
                    // resumed session, so the replayed wire bytes match.
                    let error_flag = raw_block
                        .and_then(|item| item.get("is_error"))
                        .and_then(Value::as_bool)
                        .or_else(|| is_error.then_some(true));
                    let references = raw_block
                        .and_then(|item| item.get("content"))
                        .and_then(Value::as_array)
                        .filter(|items| {
                            !items.is_empty()
                                && items.iter().all(|item| {
                                    item["type"] == "tool_reference"
                                        && item["tool_name"].is_string()
                                })
                        })
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(|item| item["tool_name"].as_str().map(str::to_owned))
                                .collect()
                        });
                    if !*is_error && let Some(names) = references {
                        blocks.push(ContentBlock::ToolReferences {
                            id: tool_use_id.clone(),
                            names,
                        });
                    } else {
                        // A native mirror can replay the original structured
                        // payload, including text-only MCP results. Legacy text
                        // arrays retain their historical string projection.
                        let native_mirror = self.mirror_format().is_some();
                        let content_blocks = raw_block
                            .as_ref()
                            .and_then(|item| item.get("content"))
                            .and_then(Value::as_array)
                            .filter(|items| {
                                native_mirror
                                    || items.iter().any(|item| {
                                        matches!(
                                            item["type"].as_str(),
                                            Some("image") | Some("document")
                                        )
                                    })
                            })
                            .cloned();
                        blocks.push(ContentBlock::ToolResult(ToolResult {
                            id: tool_use_id.clone(),
                            content: content.clone(),
                            content_blocks,
                            data: None,
                            is_error: *is_error,
                            error_flag,
                        }));
                    }
                }
                TranscriptBlock::Image { data, url, .. } => {
                    if let Some(source) = url.clone().or_else(|| data.clone()) {
                        blocks.push(ContentBlock::Image(source));
                    } else {
                        dropped.push("image".to_owned());
                    }
                }
                TranscriptBlock::Document { .. } => dropped.push("document".to_owned()),
                TranscriptBlock::Other { block_type, .. } => dropped.push(block_type.clone()),
            }
        }
        (blocks, dropped)
    }
}

// ---------------------------------------------------------------------------
// Branch-fork entry rewriting (`/branch`, src/commands/branch/branch.ts)
// ---------------------------------------------------------------------------

/// Rebuild the transcript a legacy `/branch` fork carries (`createFork`,
/// `src/commands/branch/branch.ts:89-158`).
///
/// Keep only the entries that are transcript messages and not sidechains, in
/// file order, re-chain them parent-by-parent (each copy is parented to the
/// previous survivor's original uuid) and stamp every copy with `forkedFrom`
/// back to the source entry. A `content-replacement` carry-over entry for the
/// fork's `sessionId` is appended last when the source recorded any.
///
/// `progress` entries never survive the filter (`isTranscriptMessage` excludes
/// them), so the legacy `entry.type !== 'progress'` guard on the parent pointer
/// has no effect here. An entry without a uuid cannot be an anchor or a fork
/// source (legacy's `TranscriptMessage.uuid` is mandatory), so it is skipped.
pub fn branch_transcript(
    entries: &[TranscriptEntry],
    fork_session_id: &str,
    original_session_id: &str,
) -> Vec<TranscriptEntry> {
    let mut parent_uuid: Option<String> = None;
    let mut forked: Vec<TranscriptEntry> = Vec::new();
    for entry in entries {
        if !entry.kind.is_transcript_message() || entry.is_sidechain {
            continue;
        }
        let Some(uuid) = entry.uuid.clone() else {
            continue;
        };
        forked.push(rebranch_entry(
            entry,
            fork_session_id,
            original_session_id,
            &uuid,
            parent_uuid.as_deref(),
        ));
        parent_uuid = Some(uuid);
    }
    let replacements = content_replacements_for_session(entries, original_session_id);
    if !replacements.is_empty() {
        forked.push(content_replacement_entry(fork_session_id, replacements));
    }
    forked
}

/// One entry copied into a fork (`branch.ts:122-146`), with the fork's
/// `sessionId`, the running re-chain parent, `isSidechain: false` and
/// `forkedFrom` written both on the typed fields and inside `raw`, because the
/// legacy line is the raw object plus those four rewrites.
fn rebranch_entry(
    entry: &TranscriptEntry,
    fork_session_id: &str,
    original_session_id: &str,
    uuid: &str,
    parent_uuid: Option<&str>,
) -> TranscriptEntry {
    let mut forked = entry.clone();
    forked.session_id = Some(fork_session_id.to_owned());
    forked.parent_uuid = parent_uuid.map(ToOwned::to_owned);
    forked.is_sidechain = false;
    forked.forked_from = Some(ForkedFrom {
        session_id: original_session_id.to_owned(),
        message_uuid: uuid.to_owned(),
    });
    if let Some(object) = forked.raw.as_object_mut() {
        object.insert(
            "sessionId".to_owned(),
            Value::String(fork_session_id.to_owned()),
        );
        object.insert(
            "parentUuid".to_owned(),
            parent_uuid.map_or(Value::Null, |parent| Value::String(parent.to_owned())),
        );
        object.insert("isSidechain".to_owned(), Value::Bool(false));
        object.insert(
            "forkedFrom".to_owned(),
            json!({"sessionId": original_session_id, "messageUuid": uuid}),
        );
    }
    forked
}

/// Every `content-replacement` entry that belongs to `session_id`, flattened in
/// file order (`src/commands/branch/branch.ts:105-111`). The lookup keys on the
/// entry's own `sessionId`, which is why the fork rewrites it before writing.
///
/// Only the main-thread (`agentId`-less) records match on that key. An entry
/// carrying an `agentId` is keyed by the agent in
/// `loadTranscriptFile` (`src/utils/sessionStorage.ts:3728-3739`: `if
/// (entry.agentId)` routes to `agentContentReplacements`), so it is never
/// returned by `loadFullLog`'s sessionId lookup (`:3084-3086`) — the records
/// `--fork-session` seeds in `sessionRestore.ts:452-462`, or `/branch` carries
/// in `branch.ts:105-111` (whose filter tests `sessionId` alone but whose
/// write produces no `agentId` either). Rust keeps the same split: the borrow
/// carries the shared sessionId test, while the seed reads carry the
/// `agentId`-less restriction here. Subagent-side replacements are keyed by
/// their agent, exactly as `ContentReplacementEntry` documents
/// (`src/types/logs.ts:175-186`).
pub fn content_replacements_for_session(
    entries: &[TranscriptEntry],
    session_id: &str,
) -> Vec<Value> {
    entries
        .iter()
        .filter(|entry| {
            entry.kind == EntryKind::ContentReplacement
                && entry.session_id.as_deref() == Some(session_id)
                && entry.agent_id.as_deref().is_none_or(str::is_empty)
        })
        .filter_map(|entry| entry.raw.get("replacements").and_then(Value::as_array))
        .flatten()
        .cloned()
        .collect()
}

/// The single combined `content-replacement` entry legacy appends to a fork
/// (`src/commands/branch/branch.ts:148-158`), carrying the fork's `sessionId`
/// so a resume keys the replacements to the branch instead of the source.
pub fn content_replacement_entry(session_id: &str, replacements: Vec<Value>) -> TranscriptEntry {
    TranscriptEntry {
        kind: EntryKind::ContentReplacement,
        uuid: None,
        parent_uuid: None,
        logical_parent_uuid: None,
        session_id: Some(session_id.to_owned()),
        cwd: None,
        timestamp: None,
        git_branch: None,
        version: None,
        user_type: None,
        entrypoint: None,
        slug: None,
        is_sidechain: false,
        is_meta: false,
        is_compact_summary: false,
        level: None,
        subtype: None,
        agent_id: None,
        message_id: None,
        forked_from: None,
        compact_metadata: None,
        blocks: Vec::new(),
        raw: json!({
            "type": "content-replacement",
            "sessionId": session_id,
            "replacements": replacements,
        }),
    }
}

pub(crate) fn branch_prompt_from_entry(entry: &TranscriptEntry) -> Option<String> {
    if entry.kind != EntryKind::User
        || entry.is_meta
        || entry.is_compact_summary
        || entry.has_tool_result()
    {
        return None;
    }
    if let Some(content) = entry
        .raw
        .get("message")
        .and_then(|message| message.get("content"))
        .or_else(|| entry.raw.get("content"))
    {
        return (!content_has_tool_result(Some(content)))
            .then(|| visible_branch_prompt(content_text_blocks(Some(content))))
            .flatten();
    }
    visible_branch_prompt(
        entry
            .blocks
            .iter()
            .filter_map(TranscriptBlock::as_text)
            .collect(),
    )
}

pub(crate) const PROMPT_WRAPPERS: [(&str, &str); 4] = [
    ("<system-reminder>", "</system-reminder>"),
    ("<local-command-caveat>", "</local-command-caveat>"),
    ("<ide_selection>", "</ide_selection>"),
    ("<ide_opened_file>", "</ide_opened_file>"),
];

fn prompt_wrapper_ends(text: &str) -> HashMap<usize, usize> {
    let mut pairs = HashMap::new();
    let mut pending = PROMPT_WRAPPERS.map(|_| Vec::new());
    for (at, _) in text.match_indices('<') {
        let rest = &text[at..];
        for ((open, close), stack) in PROMPT_WRAPPERS.iter().zip(&mut pending) {
            if rest.starts_with(open) {
                stack.push(at);
                break;
            }
            if rest.starts_with(close) {
                if let Some(start) = stack.pop() {
                    pairs.insert(start, at + close.len());
                }
                break;
            }
        }
    }
    pairs
}

/// Filter one message at a time. Only a block prefix or the suffix of a
/// removed wrapper is structural. Return slices of the original blocks: a
/// preview joins them, whereas a title can stop at the first meaningful one.
pub(crate) fn visible_prompt_blocks(parts: Vec<&str>) -> Vec<&str> {
    if !parts.iter().any(|part| part.contains('<')) {
        return parts;
    }
    let text = parts.concat();
    let mut pairs = None;
    let mut visible = Vec::new();
    let mut cursor = 0;
    let mut ends = Vec::with_capacity(parts.len());
    let mut end = 0;
    for part in &parts {
        end += part.len();
        ends.push(end);
    }
    for (part, &end) in parts.iter().zip(&ends) {
        if cursor >= end {
            continue;
        }
        while cursor < end {
            let start = end - text[cursor..end].trim_start().len();
            let wrapper = PROMPT_WRAPPERS
                .iter()
                .find(|(open, _)| start < end && text[start..].starts_with(open));
            let Some((open, _)) = wrapper else {
                visible.push(&part[part.len() - (end - cursor)..]);
                cursor = end;
                continue;
            };
            if let Some(&after) = pairs
                .get_or_insert_with(|| prompt_wrapper_ends(&text))
                .get(&start)
            {
                cursor = after;
                if text[cursor..].starts_with("\r\n") {
                    cursor += 2;
                } else if text[cursor..].starts_with('\n') {
                    cursor += 1;
                }
            } else {
                // An unclosed wrapper hides only the text block where its
                // opening delimiter finishes, not later independent blocks.
                cursor = ends[ends.partition_point(|&end| end < start + open.len())];
            }
        }
    }
    visible
}

fn content_text_blocks(content: Option<&Value>) -> Vec<&str> {
    match content {
        Some(Value::String(text)) => vec![text],
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect(),
        _ => Vec::new(),
    }
}

fn content_has_tool_result(content: Option<&Value>) -> bool {
    content.and_then(Value::as_array).is_some_and(|blocks| {
        blocks
            .iter()
            .any(|block| block.get("type").and_then(Value::as_str) == Some("tool_result"))
    })
}

/// Legacy `deriveFirstPrompt` uses the first meaningful visible text, collapses
/// whitespace and cuts the title at 100 UTF-16 code units.
pub(crate) fn visible_branch_prompt(parts: Vec<&str>) -> Option<String> {
    let mut command_fallback = None;
    let text =
        listed_user_prompt(parts, &|_| false, true, &mut command_fallback).or(command_fallback)?;
    Some(slice_utf16_units(&collapse_js_whitespace(&text), 100))
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn derive_first_prompt(content: Option<&Value>) -> String {
    let prompt = (!content_has_tool_result(content))
        .then(|| visible_branch_prompt(content_text_blocks(content)))
        .flatten();
    prompt.unwrap_or_else(|| "Branched conversation".to_owned())
}

/// `/\s+/g` with JS semantics: each maximal run of ECMAScript whitespace
/// becomes one space.
fn collapse_js_whitespace(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut in_run = false;
    for character in text.chars() {
        if is_js_whitespace(character) {
            if !in_run {
                output.push(' ');
                in_run = true;
            }
        } else {
            output.push(character);
            in_run = false;
        }
    }
    output
}

/// The ECMAScript `WhiteSpace` + `LineTerminator` set, which `\s` and
/// `String.prototype.trim` share.
fn is_js_whitespace(character: char) -> bool {
    matches!(
        character,
        '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// `String.prototype.slice(0, max_units)`: cut at a UTF-16 code-unit count.
///
/// A cut landing inside a surrogate pair drops the unpaired half; a Rust string
/// cannot hold the lone surrogate JavaScript would keep.
fn slice_utf16_units(text: &str, max_units: usize) -> String {
    let mut units = 0usize;
    for (index, character) in text.char_indices() {
        if units + character.len_utf16() > max_units {
            return text[..index].to_owned();
        }
        units += character.len_utf16();
    }
    text.to_owned()
}

/// A line that could not be turned into a [`TranscriptEntry`]. The raw text is
/// kept so a caller can surface or re-inspect it; nothing is rewritten.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct QuarantinedEntry {
    /// 1-based line number in the source file.
    pub line: usize,
    pub reason: String,
    pub raw: String,
}

/// Session-scoped metadata recovered from a legacy transcript.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LegacyMetadata {
    pub session_id: Option<String>,
    pub cwd: Option<String>,
    pub git_branch: Option<String>,
    pub version: Option<String>,
    pub custom_title: Option<String>,
    pub ai_title: Option<String>,
    pub tag: Option<String>,
    pub agent_name: Option<String>,
    pub agent_color: Option<String>,
    pub agent_setting: Option<String>,
    pub mode: Option<String>,
    pub worktree_state: Option<Value>,
    pub pr_number: Option<i64>,
    pub pr_url: Option<String>,
    pub pr_repository: Option<String>,
    pub last_prompt: Option<String>,
    /// `marble-origami-commit` entries in file order. Commit order matters:
    /// a later collapse may reference an earlier commit's summary message
    /// (`src/utils/sessionStorage.ts:1585-1606`, `:3740-3742`).
    pub context_collapse_commits: Vec<Value>,
    /// The last `marble-origami-snapshot` entry. Later entries supersede, so
    /// the loader keeps only the newest (`sessionStorage.ts:1616-1626`,
    /// `:3743-3744`).
    pub context_collapse_snapshot: Option<Value>,
    /// `leafUuid` → summary text, in file order.
    pub summaries: Vec<(String, String)>,
    /// `type` strings seen in the file, in first-seen order.
    pub entry_types: Vec<String>,
}

impl LegacyMetadata {
    /// Title preference: an explicit user rename always wins over the
    /// regeneratable AI title.
    pub fn title(&self) -> Option<&str> {
        self.custom_title.as_deref().or(self.ai_title.as_deref())
    }
}

// ---------------------------------------------------------------------------
// Load-time normalization — `conversationRecovery.ts:77-184`
// ---------------------------------------------------------------------------

/// What [`normalize_loaded_transcript`] changed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TranscriptNormalization {
    /// Attachment entries rewritten or backfilled.
    pub migrated_attachments: usize,
    /// The `permissionMode` values removed from user entries, in entry order.
    pub stripped_permission_modes: Vec<String>,
}

/// `relative(getCwd(), <legacy path>)` for a transcript-recorded path.
///
/// Node's `path.relative` resolves both arguments against the process working
/// directory, so a relative recorded path is joined onto `cwd` first. The
/// legacy transcript fields this reads are written absolute by the tools that
/// produce them; the join only keeps a hand-edited or old transcript honest.
fn legacy_display_path(cwd: &Path, recorded: &str, is_windows: bool) -> String {
    // Node's `path.relative` normalizes both separators on Windows; the Rust
    // helper splits on `\` only, so a transcript that recorded `C:/x/y` would
    // otherwise compare as one opaque segment.
    let normalized = if is_windows {
        recorded.replace('/', "\\")
    } else {
        recorded.to_owned()
    };
    let recorded = Path::new(&normalized);
    let resolved = if recorded.is_absolute() {
        recorded.to_path_buf()
    } else {
        cwd.join(recorded)
    };
    crate::attachments::display_path(cwd, &resolved, is_windows)
}

/// `migrateLegacyAttachmentTypes` (`src/utils/conversationRecovery.ts:77-132`)
/// for one `attachment` transcript entry.
///
/// The three arms are legacy's, in its order:
///
/// * `new_file` → `file`, with `displayPath` from `filename`;
/// * `new_directory` → `directory`, with `displayPath` from `path`;
/// * any other attachment without a `displayPath` key gets one backfilled from
///   `filename`, then `path`, then `skillDir`.
///
/// `displayPath` is `relative(getCwd(), …)` over the process working directory
/// (legacy reads `getCwd()`, not the session's recorded `cwd`). Returns whether
/// the entry changed, so a caller can report the migration without diffing.
///
/// Unlike legacy, a `new_file`/`new_directory` attachment with no path field is
/// still renamed but gets no `displayPath`; legacy would throw a `TypeError`
/// out of `path.relative` and abort the whole resume, which is not a behaviour
/// worth reproducing for a malformed line.
pub fn migrate_legacy_attachment_entry(
    entry: &mut TranscriptEntry,
    cwd: &Path,
    is_windows: bool,
) -> bool {
    if entry.kind != EntryKind::Attachment {
        return false;
    }
    let Some(attachment) = entry
        .raw
        .get_mut("attachment")
        .and_then(Value::as_object_mut)
    else {
        return false;
    };
    let kind = attachment
        .get("type")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let filename = attachment
        .get("filename")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let recorded_path = attachment
        .get("path")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let skill_dir = attachment
        .get("skillDir")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let has_display_path = attachment.contains_key("displayPath");
    match kind.as_deref() {
        Some("new_file") => {
            attachment.insert("type".into(), json!("file"));
            if let Some(filename) = filename {
                let display = legacy_display_path(cwd, &filename, is_windows);
                attachment.insert("displayPath".into(), json!(display));
            }
            true
        }
        Some("new_directory") => {
            attachment.insert("type".into(), json!("directory"));
            if let Some(path) = recorded_path {
                let display = legacy_display_path(cwd, &path, is_windows);
                attachment.insert("displayPath".into(), json!(display));
            }
            true
        }
        _ => {
            if has_display_path {
                return false;
            }
            let path = filename.or(recorded_path).or(skill_dir);
            let Some(path) = path else {
                return false;
            };
            let display = legacy_display_path(cwd, &path, is_windows);
            attachment.insert("displayPath".into(), json!(display));
            true
        }
    }
}

/// The invalid-`permissionMode` strip in
/// `deserializeMessagesWithInterruptDetection`
/// (`src/utils/conversationRecovery.ts:173-184`).
///
/// The field is unvalidated JSON from disk and may name a mode from another
/// build. Legacy deletes it from **user** messages when it is not a member of
/// `PERMISSION_MODES`; a valid mode is left untouched. Returns the removed value
/// when one was stripped.
pub fn strip_invalid_permission_mode(
    entry: &mut TranscriptEntry,
    valid_modes: &[&str],
) -> Option<String> {
    if entry.kind != EntryKind::User {
        return None;
    }
    let object = entry.raw.as_object_mut()?;
    let value = object.get("permissionMode")?;
    if value
        .as_str()
        .is_some_and(|mode| valid_modes.contains(&mode))
    {
        return None;
    }
    let removed = value
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| value.to_string());
    object.remove("permissionMode");
    Some(removed)
}

/// Run both load-time transforms over a transcript's entries.
///
/// This is the migration half of
/// `deserializeMessagesWithInterruptDetection`; the filtering half lives in
/// `session::deserialize_messages_for_resume`. `cwd` is the process working
/// directory legacy reads through `getCwd()`, and `valid_modes` is
/// `PERMISSION_MODES`.
///
/// Idempotent: a migrated attachment no longer carries a legacy type and has a
/// `displayPath`, and a stripped mode is gone.
pub fn normalize_loaded_transcript(
    entries: &mut [TranscriptEntry],
    cwd: &Path,
    is_windows: bool,
    valid_modes: &[&str],
) -> TranscriptNormalization {
    let mut report = TranscriptNormalization::default();
    for entry in entries {
        if migrate_legacy_attachment_entry(entry, cwd, is_windows) {
            report.migrated_attachments += 1;
        }
        if let Some(mode) = strip_invalid_permission_mode(entry, valid_modes) {
            report.stripped_permission_modes.push(mode);
        }
    }
    report
}

/// One attribution snapshot line parsed leniently.
///
/// `AttributionSnapshotMessage` requires every field, but legacy's counters are
/// optional on the wire (`src/types/logs.ts:213-218`) and
/// `restoreAttributionStateFromSnapshots` reads them with `?? 0`
/// (`commitAttribution.ts:920-926`). File states get the same treatment for a
/// damaged value: the restore path copies them verbatim and never reads them
/// again, so a missing counter is zero rather than a dropped snapshot.
fn parse_attribution_snapshot(entry: &TranscriptEntry) -> Option<AttributionSnapshotMessage> {
    let raw = entry.raw.as_object()?;
    // The map key is `entry.messageId` (`sessionStorage.ts:3721`); a line
    // without one cannot participate in the snapshot chain.
    let message_id = raw.get("messageId")?.as_str()?.to_owned();
    let string = |key: &str| {
        raw.get(key)
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or_default()
    };
    let number = |key: &str| {
        raw.get(key)
            .and_then(Value::as_i64)
            .or_else(|| {
                raw.get(key)
                    .and_then(Value::as_f64)
                    .map(|value| value as i64)
            })
            .unwrap_or(0)
    };
    let mut file_states = BTreeMap::new();
    if let Some(states) = raw.get("fileStates").and_then(Value::as_object) {
        for (path, state) in states {
            let Some(state) = state.as_object() else {
                continue;
            };
            let number = |key: &str| {
                state
                    .get(key)
                    .and_then(Value::as_i64)
                    .or_else(|| state.get(key).and_then(Value::as_f64).map(|v| v as i64))
                    .unwrap_or(0)
            };
            file_states.insert(
                path.clone(),
                FileAttributionState {
                    content_hash: state
                        .get("contentHash")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    claude_contribution: number("claudeContribution"),
                    mtime: number("mtime"),
                },
            );
        }
    }
    Some(AttributionSnapshotMessage {
        kind: "attribution-snapshot".to_owned(),
        message_id,
        surface: string("surface"),
        file_states,
        prompt_count: number("promptCount"),
        prompt_count_at_last_commit: number("promptCountAtLastCommit"),
        permission_prompt_count: number("permissionPromptCount"),
        permission_prompt_count_at_last_commit: number("permissionPromptCountAtLastCommit"),
        escape_count: number("escapeCount"),
        escape_count_at_last_commit: number("escapeCountAtLastCommit"),
    })
}

/// Legacy `buildAttributionSnapshotChain` (`src/utils/sessionStorage.ts:2321-2329`).
///
/// The reader is a `Map` keyed by `messageId` (`:3721`): a repeated id replaces
/// the value **in place**, so "the last snapshot" is the one whose first
/// occurrence is latest in file order carrying its last write. This reproduces
/// that, which differs from simply taking the last line only for a transcript
/// that rewrites a snapshot id.
pub fn attribution_snapshots_from_entries(
    entries: &[TranscriptEntry],
) -> Vec<AttributionSnapshotMessage> {
    let mut snapshots: Vec<AttributionSnapshotMessage> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for entry in entries {
        if entry.kind != EntryKind::AttributionSnapshot {
            continue;
        }
        let Some(snapshot) = parse_attribution_snapshot(entry) else {
            continue;
        };
        match index.get(&snapshot.message_id) {
            Some(&at) => snapshots[at] = snapshot,
            None => {
                index.insert(snapshot.message_id.clone(), snapshots.len());
                snapshots.push(snapshot);
            }
        }
    }
    snapshots
}

/// A fully parsed legacy transcript. Read-only: constructing one never writes.
#[derive(Clone, Debug)]
pub struct LegacyTranscript {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub path: PathBuf,
    pub metadata: LegacyMetadata,
    /// Parsed entries in file order, with quarantined lines removed.
    pub entries: Vec<TranscriptEntry>,
    /// Malformed lines, isolated rather than fatal.
    pub quarantine: Vec<QuarantinedEntry>,
    /// Bounded-read accounting for callers that need to distinguish a clean
    /// transcript from one whose corrupt or oversized records were skipped.
    pub stats: TranscriptReadStats,
}

/// Accounting for one JSONL read.
///
/// `quarantined` counts every malformed record, while `oversized_lines` is the
/// subset rejected before decoding or JSON parsing. `truncated` is set only by
/// readers that deliberately stop at a byte window (currently the resume
/// preview); the full readers return an error instead.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TranscriptReadStats {
    pub bytes_read: u64,
    pub lines_read: usize,
    pub entries: usize,
    pub quarantined: usize,
    pub oversized_lines: usize,
    pub truncated: bool,
}

/// One `*.jsonl` file found under a legacy projects directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacySessionFile {
    pub path: PathBuf,
    pub session_id: String,
    pub project_dir: PathBuf,
    /// Modification time in milliseconds since the Unix epoch, when available.
    pub modified_ms: Option<u64>,
    /// Creation (birth) time in milliseconds since the Unix epoch, when the
    /// filesystem reports one. Legacy's `ctime` for this path is
    /// `stat.birthtime` (`getSessionFilesWithMtime`,
    /// `src/utils/sessionStorage.ts:4605`) and becomes `LogOption.created`,
    /// the tie breaker in `sortLogs`.
    pub created_ms: Option<u64>,
    pub size: u64,
}

/// What `session list` shows for one legacy transcript, recovered from a bounded
/// head+tail read instead of a full parse.
///
/// Mirrors legacy `readLiteMetadata` + `convertToLogOption`: a 64 KiB head and a
/// 64 KiB tail are scanned with string search, so a 150 MB session costs 128 KiB
/// of I/O. `is_sidechain` transcripts and teammate sessions are filtered out of
/// the legacy list by `enrichLogs`; the caller decides whether to apply that.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiteSessionMetadata {
    /// `firstPrompt` in legacy field order; `""` when nothing meaningful found.
    pub first_prompt: String,
    pub git_branch: Option<String>,
    pub is_sidechain: bool,
    pub project_path: Option<String>,
    pub team_name: Option<String>,
    pub custom_title: Option<String>,
    pub summary: Option<String>,
    pub tag: Option<String>,
    pub agent_setting: Option<String>,
    pub pr_number: Option<i64>,
    pub pr_url: Option<String>,
    pub pr_repository: Option<String>,
    /// `createdAt` in legacy `listSessionsImpl.parseSessionInfoFromLite`
    /// (`src/utils/listSessionsImpl.ts:107-111`): the first entry's ISO
    /// `timestamp`, parsed with `Date.parse` (epoch milliseconds). Unlike
    /// `LegacySessionFile.created_ms` (stat birth time), this is the
    /// transcript's own first-entry timestamp, so a copied or restored
    /// file keeps its original creation time. `None` when the head carries
    /// no parseable timestamp.
    pub created_at: Option<u64>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl LiteSessionMetadata {
    /// Legacy `extractFirstPrompt` fallback for a chain whose first message is
    /// not usable text (`'No prompt'` in `sessionStorage.ts:1785`).
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn first_prompt_or_placeholder(&self) -> &str {
        if self.first_prompt.is_empty() {
            "No prompt"
        } else {
            &self.first_prompt
        }
    }

    /// Legacy `enrichLog` fallback title, applied when neither a first prompt
    /// nor a custom title survived the tail scan.
    pub fn display_title(&self) -> Option<&str> {
        if self.custom_title.is_some() {
            return self.custom_title.as_deref();
        }
        if !self.first_prompt.is_empty() {
            return Some(&self.first_prompt);
        }
        Some("(session)")
    }

    /// Legacy `enrichLog` resume filter (`src/utils/sessionStorage.ts:5101`)
    /// drops a transcript from the `/resume` list — and therefore from the
    /// `--continue` target — when the head window flags it as a sidechain or
    /// carries a non-empty `teamName`. Note that an empty `teamName` is falsy
    /// in legacy, so it does not filter.
    pub fn is_filtered_from_resume(&self) -> bool {
        self.is_sidechain
            || self
                .team_name
                .as_deref()
                .is_some_and(|name| !name.is_empty())
    }
}

// ---------------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------------

/// One session file read as a bounded head+tail window, with the stat that
/// came back from the same handle.
///
/// Port of `LiteSessionFile` (`src/utils/sessionStoragePortable.ts:244-249`),
/// the input of `listSessionsImpl.parseSessionInfoFromLite`
/// (`src/utils/listSessionsImpl.ts:79-149`). Unlike [`LiteSessionMetadata`]
/// this is the raw window: the caller decides how to fold it, because the SDK
/// listing and `session list` do not apply the same precedence rules.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LiteSessionFile {
    /// Modification time in milliseconds since the Unix epoch.
    pub mtime: u64,
    pub size: u64,
    /// First [`LITE_READ_BUF_SIZE`] bytes, lossily decoded.
    pub head: String,
    /// Last [`LITE_READ_BUF_SIZE`] bytes (equal to `head` for a small file).
    pub tail: String,
}

/// Legacy `MAX_TRANSCRIPT_READ_BYTES` in `src/utils/sessionStorage.ts:229`:
/// session JSONL can grow to multiple gigabytes (inc-3930), so a caller that
/// reads the raw transcript must bail out above this threshold rather than
/// allocate. Exceeded → `Err`, and the file is left untouched.
pub const MAX_TRANSCRIPT_READ_BYTES: u64 = 50 * 1024 * 1024;

/// Legacy `LITE_READ_BUF_SIZE` in `src/utils/sessionStoragePortable.ts:17`: the
/// bounded head/tail window that `readLiteMetadata` scans for the resume list.
pub const LITE_READ_BUF_SIZE: u64 = 64 * 1024;

/// Largest JSONL record this reader will decode and hand to `serde_json`.
///
/// A tool result carrying an image or document can exceed 8 MiB; that line was
/// previously quarantined while the rest of the session loaded, losing a real
/// result on resume. This 32 MiB ceiling covers large attachments while
/// remaining below the whole-file cap, so one pathological record is still
/// consumed and skipped without rejecting its valid neighbours. The record is
/// bounded independently of the total read rather than allocating the file cap
/// for every picker/stat scan.
pub const MAX_TRANSCRIPT_LINE_BYTES: usize = 32 * 1024 * 1024;

/// Upper bound on the raw text retained for a quarantined record. Diagnostics
/// keep a useful prefix without copying an attacker-sized malformed line.
pub const MAX_QUARANTINE_RAW_BYTES: usize = 512;

/// Byte window used when a resume picker wants a preview rather than the full
/// transcript. The loader stops at the last complete record inside this window.
pub const TRANSCRIPT_PREVIEW_READ_BYTES: u64 = 2 * 1024 * 1024;

/// Read and parse a legacy transcript without modifying it.
///
/// Unreadable file → error. Malformed *lines* → quarantined.
///
/// The file is parsed one line at a time from a `BufReader`: the raw JSONL is
/// never held as one whole-file `String` on top of the parsed entries. The
/// 50 MiB cap is checked against the stat size before the file is opened, and
/// again against the bytes actually consumed so a file that grows under the
/// reader cannot turn into an unbounded allocation. The resulting transcript
/// is identical to [`parse_transcript`] over the same (lossily decoded) bytes,
/// including the leading-BOM strip, CRLF handling, duplicate-uuid quarantine
/// and line numbering.
pub fn read_transcript(path: &Path) -> Result<LegacyTranscript> {
    read_transcript_with_encoding(path, false)
}

/// Read the complete transcript with the bounded streaming parser while
/// retaining the strict UTF-8 contract of child-agent resume. This deliberately
/// does not apply the main-resume compact-window optimization: replacement
/// records and sidechain entries before a boundary must remain available.
/// Invalid UTF-8 is rejected even inside an oversized, quarantined record.
pub fn read_transcript_strict(path: &Path) -> Result<LegacyTranscript> {
    read_transcript_with_encoding(path, true)
}

fn read_transcript_with_encoding(path: &Path, strict_utf8: bool) -> Result<LegacyTranscript> {
    let metadata = fs::metadata(path)
        .with_context(|| format!("could not read legacy JSONL transcript {}", path.display()))?;
    if metadata.len() > MAX_TRANSCRIPT_READ_BYTES {
        bail!(
            "legacy JSONL transcript {} is {} bytes, above the {MAX_TRANSCRIPT_READ_BYTES}-byte read limit; it was not read",
            path.display(),
            metadata.len()
        );
    }
    let file = fs::File::open(path)
        .with_context(|| format!("could not read legacy JSONL transcript {}", path.display()))?;
    read_transcript_stream(path, file, MAX_TRANSCRIPT_READ_BYTES, strict_utf8)
}

fn read_transcript_stream<R: Read>(
    path: &Path,
    source: R,
    max_bytes: u64,
    strict_utf8: bool,
) -> Result<LegacyTranscript> {
    // Bound the raw reader before buffering/decoding so growth and even one
    // unterminated oversized record cannot cause unbounded reads. Validation
    // happens below the capped-line reader, including bytes it discards.
    let mut reader = std::io::BufReader::new(Utf8CheckedRead {
        inner: source.take(max_bytes.saturating_add(1)),
        max_bytes,
        consumed: 0,
        utf8: strict_utf8.then(Utf8Pending::default),
    });
    let mut parser = TranscriptParser::new(path);
    let mut line = Vec::new();
    let mut consumed = 0u64;
    loop {
        let (outcome, line_bytes) =
            read_line_capped(&mut reader, MAX_TRANSCRIPT_LINE_BYTES, &mut line).with_context(
                || format!("could not read legacy JSONL transcript {}", path.display()),
            )?;
        if outcome == LineOutcome::Eof {
            break;
        }
        consumed = consumed.saturating_add(line_bytes as u64);
        if consumed > max_bytes {
            bail!(
                "legacy JSONL transcript {} grew past the {max_bytes}-byte read limit; reading stopped",
                path.display()
            );
        }
        match outcome {
            LineOutcome::Line => parser.push_encoded_line(&line),
            LineOutcome::Oversized => {
                parser.lines_read += 1;
                parser.bytes_read = parser.bytes_read.saturating_add(line_bytes as u64);
                // `line` was cleared when the cap was crossed, so the retained
                // buffer is empty here; `line_bytes` is the record's consumed
                // size (newline included) and is what the diagnostic reports.
                parser.push_oversized_line(line_bytes);
            }
            LineOutcome::Eof => unreachable!(),
        }
    }
    parser.bytes_read = consumed;
    Ok(parser.finish())
}

/// A UTF-8 character may cross raw-read boundaries. Retain only its incomplete
/// suffix (at most three bytes), never a copy of the transcript payload.
#[derive(Default)]
struct Utf8Pending {
    bytes: [u8; 4],
    len: usize,
}

impl Utf8Pending {
    fn invalid() -> std::io::Error {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "stream did not contain valid UTF-8",
        )
    }

    fn push(&mut self, mut bytes: &[u8]) -> std::io::Result<()> {
        if self.len > 0 {
            // The retained suffix came from an otherwise-valid UTF-8 prefix,
            // so its first byte is a valid two-, three- or four-byte leader.
            let width = match self.bytes[0] {
                0xc2..=0xdf => 2,
                0xe0..=0xef => 3,
                _ => 4,
            };
            let take = bytes.len().min(width - self.len);
            self.bytes[self.len..self.len + take].copy_from_slice(&bytes[..take]);
            self.len += take;
            bytes = &bytes[take..];
            match std::str::from_utf8(&self.bytes[..self.len]) {
                Ok(_) => self.len = 0,
                Err(error) if error.error_len().is_some() => return Err(Self::invalid()),
                Err(_) => return Ok(()),
            }
        }
        if let Err(error) = std::str::from_utf8(bytes) {
            if error.error_len().is_some() {
                return Err(Self::invalid());
            }
            let suffix = &bytes[error.valid_up_to()..];
            self.bytes[..suffix.len()].copy_from_slice(suffix);
            self.len = suffix.len();
        }
        Ok(())
    }

    fn finish(&self) -> std::io::Result<()> {
        if self.len == 0 {
            Ok(())
        } else {
            Err(Self::invalid())
        }
    }
}

struct Utf8CheckedRead<R> {
    inner: R,
    max_bytes: u64,
    consumed: u64,
    utf8: Option<Utf8Pending>,
}

impl<R: Read> Read for Utf8CheckedRead<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let count = self.inner.read(buffer)?;
        self.consumed = self.consumed.saturating_add(count as u64);
        // The take() sentinel can split a valid character. Diagnose the raw
        // budget before UTF-8 validation/EOF so that artificial boundary is
        // never mistaken for an invalid or truncated source character.
        if self.consumed > self.max_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "grew past the {}-byte read limit; reading stopped",
                    self.max_bytes
                ),
            ));
        }
        if let Some(utf8) = &mut self.utf8 {
            if count == 0 {
                utf8.finish()?;
            } else {
                utf8.push(&buffer[..count])?;
            }
        }
        Ok(count)
    }
}

/// Read a bounded prefix of a transcript for a resume preview.
///
/// Unlike [`read_transcript`], a file larger than `max_bytes` is intentionally
/// accepted: the reader stops at the last complete record inside the window and
/// sets [`TranscriptReadStats::truncated`]. A record that crosses the window is
/// discarded rather than parsed as a torn JSON object.
pub fn read_transcript_preview(path: &Path, max_bytes: u64) -> Result<LegacyTranscript> {
    let metadata = fs::metadata(path)
        .with_context(|| format!("could not read legacy JSONL transcript {}", path.display()))?;
    let mut truncated = metadata.len() > max_bytes;
    let file = fs::File::open(path)
        .with_context(|| format!("could not read legacy JSONL transcript {}", path.display()))?;
    let mut reader = std::io::BufReader::new(file.take(max_bytes.saturating_add(1)));
    let mut parser = TranscriptParser::new(path);
    let mut line = Vec::new();
    let mut consumed = 0u64;
    loop {
        let (outcome, line_bytes) =
            read_line_capped(&mut reader, MAX_TRANSCRIPT_LINE_BYTES, &mut line).with_context(
                || format!("could not read legacy JSONL transcript {}", path.display()),
            )?;
        if outcome == LineOutcome::Eof {
            break;
        }
        if consumed.saturating_add(line_bytes as u64) > max_bytes {
            truncated = true;
            break;
        }
        consumed = consumed.saturating_add(line_bytes as u64);
        match outcome {
            LineOutcome::Line => parser.push_encoded_line(&line),
            LineOutcome::Oversized => {
                parser.lines_read += 1;
                parser.bytes_read = parser.bytes_read.saturating_add(line_bytes as u64);
                parser.push_oversized_line(line_bytes);
            }
            LineOutcome::Eof => unreachable!(),
        }
    }
    parser.bytes_read = consumed;
    let mut transcript = parser.finish();
    transcript.stats.truncated = truncated;
    Ok(transcript)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LineOutcome {
    Eof,
    Line,
    Oversized,
}

/// Read one physical line while retaining at most `limit` bytes.
///
/// `BufRead::read_until` grows its buffer to the size of the line, so a corrupt
/// 40 MiB record inside an otherwise-small session would still be allocated in
/// full. On overflow this helper clears the retained prefix and consumes the
/// remainder through the next newline; the caller can then count and skip the
/// record without parsing it.
fn read_line_capped<R: BufRead>(
    reader: &mut R,
    limit: usize,
    buffer: &mut Vec<u8>,
) -> std::io::Result<(LineOutcome, usize)> {
    buffer.clear();
    let mut oversized = false;
    let mut read_any = false;
    let mut consumed = 0usize;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if !read_any {
                return Ok((LineOutcome::Eof, 0));
            }
            return Ok((
                if oversized {
                    LineOutcome::Oversized
                } else {
                    LineOutcome::Line
                },
                consumed,
            ));
        }
        read_any = true;
        let newline = available.iter().position(|byte| *byte == b'\n');
        let take = newline.map_or(available.len(), |index| index + 1);
        if !oversized && buffer.len().saturating_add(take) > limit {
            oversized = true;
            buffer.clear();
        }
        if !oversized {
            buffer.extend_from_slice(&available[..take]);
        }
        reader.consume(take);
        consumed = consumed.saturating_add(take);
        if newline.is_some() {
            return Ok((
                if oversized {
                    LineOutcome::Oversized
                } else {
                    LineOutcome::Line
                },
                consumed,
            ));
        }
    }
}

/// Read a transcript only when the file is at or below `max_bytes`.
///
/// Legacy caps raw transcript reads at 50 MiB for exactly this reason: an
/// unbounded `fs::read` of a multi-GB session file is an OOM, and a crash here
/// would take the whole CLI down rather than just this one resume candidate.
/// Check the opened file's size before buffering and cap the bytes actually
/// read as well: an append after the metadata check must not bypass the limit.
/// The error is a diagnostic the caller can surface, not a silent empty read.
///
/// Decoding is lossy because legacy decodes each line with
/// `Buffer.toString('utf8')` (`src/utils/json.ts:147-154`) and then skips a
/// line that does not parse. A crash-truncated append can end in the middle of
/// a multi-byte character on Windows, where the legacy file would resume with
/// one skipped tail line; `read_to_string` would instead fail the whole
/// transcript and make the session unrecoverable.
pub fn read_transcript_bounded(path: &Path, max_bytes: u64) -> Result<String> {
    let file = fs::File::open(path)
        .with_context(|| format!("could not read legacy JSONL transcript {}", path.display()))?;
    let metadata = file
        .metadata()
        .with_context(|| format!("could not read legacy JSONL transcript {}", path.display()))?;
    if metadata.len() > max_bytes {
        bail!(
            "legacy JSONL transcript {} is {} bytes, above the {max_bytes}-byte read limit; it was not read",
            path.display(),
            metadata.len()
        );
    }
    read_transcript_bytes_bounded(path, file, max_bytes)
}

fn read_transcript_bytes_bounded(
    path: &Path,
    source: impl Read,
    max_bytes: u64,
) -> Result<String> {
    // The extra byte distinguishes exactly-at-limit EOF from a growing file.
    // Do not trust a pre-read size for the read buffer's capacity.
    let mut bytes = Vec::new();
    source
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .with_context(|| format!("could not read legacy JSONL transcript {}", path.display()))?;
    if bytes.len() as u64 > max_bytes {
        bail!(
            "legacy JSONL transcript {} grew past the {max_bytes}-byte read limit; reading stopped",
            path.display()
        );
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The size-gated resume reader for [`import`].
///
/// Legacy `loadTranscriptFile` (`src/utils/sessionStorage.ts:3582-3630`) reads a
/// transcript above [`SKIP_PRECOMPACT_THRESHOLD`] with
/// [`read_transcript_for_load`] and recovers session-scoped metadata from a
/// forward scan of `[0, boundary_start_offset)`. Below the threshold it reads
/// the whole file, which is exactly [`read_transcript`]. A preserved-segment
/// boundary leaves the offset at zero and needs no scan (`:3595-3601`).
pub fn read_transcript_for_resume(path: &Path) -> Result<LegacyTranscript> {
    let Some(scan) = read_transcript_for_load_if_large(path)? else {
        return read_transcript(path);
    };
    // Parse the compact-boundary window directly instead of rebuilding the
    // synthetic `String` the first implementation used: the post-boundary
    // buffer is already owned, and a second full-size copy would defeat the
    // streaming reader. The window semantics are unchanged — metadata lines
    // recovered from `[0, boundary_start_offset)` are parsed first, then
    // everything from the last real boundary onward.
    let mut parser = TranscriptParser::new(path);
    if scan.boundary_start_offset > 0 {
        for line in scan_pre_boundary_metadata(path, scan.boundary_start_offset)? {
            parser.push_line(&line);
        }
    }
    parser.push_bytes(&scan.post_boundary_buf);
    Ok(parser.finish())
}

/// The session-scoped entry types legacy still loads from before a compact
/// boundary (`METADATA_TYPE_MARKERS`, `src/utils/sessionStorage.ts:3158-3169`).
const PRE_BOUNDARY_METADATA_TYPES: [&str; 9] = [
    "summary",
    "custom-title",
    "tag",
    "agent-name",
    "agent-color",
    "agent-setting",
    "mode",
    "worktree-state",
    "pr-link",
];

/// Forward scan of `[0, end_offset)` keeping only metadata-entry lines
/// (`scanPreBoundaryMetadata`, `src/utils/sessionStorage.ts:3195-3260`).
fn scan_pre_boundary_metadata(path: &Path, end_offset: u64) -> Result<Vec<String>> {
    let file = fs::File::open(path)
        .with_context(|| format!("could not open legacy JSONL transcript {}", path.display()))?;
    let mut reader = std::io::BufReader::new(file.take(end_offset));
    let mut lines = Vec::new();
    let mut buffer = Vec::new();
    loop {
        let (outcome, _) = read_line_capped(&mut reader, MAX_TRANSCRIPT_LINE_BYTES, &mut buffer)?;
        if outcome == LineOutcome::Eof {
            break;
        }
        if outcome == LineOutcome::Oversized {
            continue;
        }
        let line = String::from_utf8_lossy(&buffer);
        let line = line.trim_end_matches(|character| character == '\r' || character == '\n');
        if is_pre_boundary_metadata_line(line) {
            lines.push(line.to_owned());
        }
    }
    Ok(lines)
}

fn is_pre_boundary_metadata_line(line: &str) -> bool {
    let Some(rest) = line.trim_start().strip_prefix('{') else {
        return false;
    };
    let Some(rest) = rest.trim_start().strip_prefix("\"type\"") else {
        return false;
    };
    let Some(rest) = rest.trim_start().strip_prefix(':') else {
        return false;
    };
    let Some(rest) = rest.trim_start().strip_prefix('"') else {
        return false;
    };
    let Some(end) = rest.find('"') else {
        return false;
    };
    PRE_BOUNDARY_METADATA_TYPES.contains(&&rest[..end])
}

/// Legacy `TRANSCRIPT_READ_CHUNK_SIZE` (`src/utils/sessionStoragePortable.ts:473`):
/// the forward reader's chunk size. 1 MiB balances I/O calls against buffer
/// growth.
pub const TRANSCRIPT_READ_CHUNK_SIZE: usize = 1024 * 1024;

/// Legacy `SKIP_PRECOMPACT_THRESHOLD` (`src/utils/sessionStoragePortable.ts:480`):
/// a transcript larger than this almost always carries a compact boundary — it
/// got big because many turns triggered auto-compact. `loadTranscriptFile`
/// (`src/utils/sessionStorage.ts:3584`) compares strictly (`>`), so a file of
/// exactly 5 MiB stays on the whole-file read path.
pub const SKIP_PRECOMPACT_THRESHOLD: u64 = 5 * 1024 * 1024;

/// Legacy `readTranscriptForLoad` result (`src/utils/sessionStoragePortable.ts:717-724`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TranscriptLoadScan {
    /// File offset of the last non-preserved `compact_boundary` line, or 0 when
    /// the load was not truncated. A nonzero value tells `loadTranscriptFile`
    /// to recover session-scoped metadata from `[0, boundary_start_offset)`
    /// (`src/utils/sessionStorage.ts:3588-3600`).
    pub boundary_start_offset: u64,
    /// Bytes to parse: everything from the last non-preserved boundary line
    /// onward, with `attribution-snapshot` lines removed except the last one,
    /// which is appended at EOF.
    pub post_boundary_buf: Vec<u8>,
    /// The last boundary seen carried `compactMetadata.preservedSegment`, so the
    /// load was NOT truncated there: preserved messages stay physically
    /// pre-boundary and are re-linked after the parse.
    pub has_preserved_segment: bool,
}

/// Marker bytes searched for when locating a boundary. Quoted to reduce (but
/// not eliminate) matches inside user content; [`parse_boundary_line`] is the
/// real gate.
const COMPACT_BOUNDARY_MARKER: &[u8] = b"\"compact_boundary\"";

/// Prefix that identifies an attribution-snapshot line at the fd level
/// (`sessionStoragePortable.ts:551`).
const ATTR_SNAP_PREFIX: &[u8] = b"{\"type\":\"attribution-snapshot\"";

/// Prefix that gates the cheaper in-stream boundary parse
/// (`sessionStoragePortable.ts:552`).
const SYSTEM_PREFIX: &[u8] = b"{\"type\":\"system\"";

/// Legacy `BOUNDARY_SEARCH_BOUND` (`sessionStoragePortable.ts:555`): a real
/// boundary puts the marker a few dozen bytes into the line; 256 is slack. A
/// line whose marker appears later is content, not a boundary.
const BOUNDARY_SEARCH_BOUND: usize = 256;

#[derive(Default)]
struct TranscriptLoadState {
    out: Vec<u8>,
    boundary_start_offset: u64,
    has_preserved_segment: bool,
    /// Most recent attribution snapshot, held back for EOF (legacy
    /// `lastSnapSrc`/`lastSnapLen`).
    last_snap: Option<Vec<u8>>,
    /// File offset of `buf[0]` in `scan_chunk_lines`.
    buf_file_off: u64,
    /// Trailing bytes of a line that continues in the next chunk.
    carry: Vec<u8>,
    /// Attribution snapshot whose line spans the current chunk seam
    /// (`straddleSnapCarryLen`/`straddleSnapTailEnd`).
    straddle_snap: Option<Vec<u8>>,
}

/// Legacy `readTranscriptForLoad` (`src/utils/sessionStoragePortable.ts:717-793`):
/// one forward chunked read for the `--resume` load path.
///
/// A single pass over `file_size` bytes in [`TRANSCRIPT_READ_CHUNK_SIZE`]
/// chunks, never re-reading the file:
///
/// * `attribution-snapshot` lines are skipped at the fd level (they can be 84%
///   of a long session by bytes, `src/utils/sessionStorage.ts:3566-3575`). The
///   last one survives because `restoreAttributionStateFromSnapshots` reads
///   only `[length-1]`; it is appended at EOF instead of in place, and an LF is
///   inserted first when the kept bytes end mid-line (`sessionStoragePortable.ts:699-715`).
/// * A real `system` / `compact_boundary` line resets the sink, so only the
///   post-boundary transcript is returned. The boundary line itself is part of
///   `post_boundary_buf` (`runStart = lineStart` at `:649`); the caller that
///   slices messages after it must skip that entry. `compactMetadata.preservedSegment`
///   truthy means no reset at that boundary, because preserved messages are
///   physically pre-boundary; the flag still tells the caller to skip the
///   pre-parse chain walk (`src/utils/sessionStorage.ts:3609-3617`).
/// * Lines are processed whole. A trailing partial line is carried across the
///   chunk seam; at EOF it is emitted as raw bytes (unless it is the last
///   snapshot), so a crash-truncated multibyte tail survives as bytes rather
///   than being decoded or rejected (`:689-697`, `:699-708`).
///
/// `file_size` is the stat size the caller already took; only that many bytes
/// are read, matching legacy. Missing and unreadable files are `Err`, matching
/// the legacy throw that `loadTranscriptFile`'s surrounding `try` turns into an
/// empty session. The returned buffer is bytes, not text, because the caller
/// parses JSONL and a torn tail must be allowed to fail line-by-line.
pub fn read_transcript_for_load(path: &Path, file_size: u64) -> Result<TranscriptLoadScan> {
    // The chunked reader streams from the fd, so without this gate a multi-GB
    // transcript would pass the 5 MiB "large" check and be read to EOF. The
    // stat size is checked before any chunk is buffered; the compact-boundary
    // post-window is still preserved for every file at or below the cap.
    if file_size > MAX_TRANSCRIPT_READ_BYTES {
        bail!(
            "legacy JSONL transcript {} is {file_size} bytes, above the {MAX_TRANSCRIPT_READ_BYTES}-byte read limit; it was not read",
            path.display()
        );
    }
    let mut file = fs::File::open(path)
        .with_context(|| format!("could not open legacy JSONL transcript {}", path.display()))?;
    let mut state = TranscriptLoadState {
        // Legacy sizes the sink for the output it expects, capped so a bogus
        // multi-GB stat does not allocate up front.
        out: Vec::with_capacity(file_size.min(8 * 1024 * 1024) as usize),
        ..TranscriptLoadState::default()
    };
    let mut chunk = vec![0u8; TRANSCRIPT_READ_CHUNK_SIZE];
    let mut file_pos = 0u64;
    while file_pos < file_size {
        let want = TRANSCRIPT_READ_CHUNK_SIZE.min((file_size - file_pos) as usize);
        let bytes_read = file.read(&mut chunk[..want]).with_context(|| {
            format!("could not read legacy JSONL transcript {}", path.display())
        })?;
        if bytes_read == 0 {
            break;
        }
        file_pos += bytes_read as u64;

        let chunk = &chunk[..bytes_read];
        let chunk_off = process_straddle(&mut state, chunk);
        let buf = if state.carry.is_empty() {
            Cow::Borrowed(&chunk[chunk_off..])
        } else {
            let mut joined = Vec::with_capacity(state.carry.len() + chunk.len() - chunk_off);
            joined.extend_from_slice(&state.carry);
            joined.extend_from_slice(&chunk[chunk_off..]);
            Cow::Owned(joined)
        };

        let (last_snap, trail_start) = scan_chunk_lines(&mut state, &buf);
        capture_snap(&mut state, &buf, last_snap);
        capture_carry(&mut state, &buf, trail_start);
        state.buf_file_off += trail_start as u64;
    }
    finalize_output(&mut state);

    Ok(TranscriptLoadScan {
        boundary_start_offset: state.boundary_start_offset,
        post_boundary_buf: state.out,
        has_preserved_segment: state.has_preserved_segment,
    })
}

/// The size gate `loadTranscriptFile` applies before calling
/// [`read_transcript_for_load`] (`src/utils/sessionStorage.ts:3582-3587`):
/// `Some(scan)` only when the stat size is strictly greater than
/// [`SKIP_PRECOMPACT_THRESHOLD`], `None` when legacy would `readFile` the whole
/// transcript instead.
///
/// This is the seam a resume loader in `session.rs` needs: on `None` it reads
/// the file whole and applies the later chain pre-filter; on `Some` it parses
/// `post_boundary_buf` and scans `[0, boundary_start_offset)` for metadata. The
/// `CLAUDE_CODE_DISABLE_PRECOMPACT_SKIP` kill switch is deliberately not read
/// here — legacy checks it at the call site (`:3582`) and it disables both this
/// reader and the chain walk, so the owner of the load keeps that decision.
pub fn read_transcript_for_load_if_large(path: &Path) -> Result<Option<TranscriptLoadScan>> {
    let size = fs::metadata(path)
        .with_context(|| format!("could not stat legacy JSONL transcript {}", path.display()))?
        .len();
    if size > SKIP_PRECOMPACT_THRESHOLD {
        read_transcript_for_load(path, size).map(Some)
    } else {
        Ok(None)
    }
}

/// Legacy `processStraddle` (`sessionStoragePortable.ts:571-611`): resolve the
/// line spanning the previous chunk seam.
///
/// Returns how many bytes of `chunk` belong to that resolved line (0 when the
/// caller must concatenate the carry with the whole chunk instead). An
/// attribution-snapshot seam line is held back for the EOF re-append; a
/// `{"type":"system"` seam line is parsed as a possible boundary. Any other
/// completed seam line is written through.
fn process_straddle(state: &mut TranscriptLoadState, chunk: &[u8]) -> usize {
    // Per-chunk state: an in-buffer snapshot in this chunk is later in the file
    // than a seam snapshot and wins in `capture_snap` (`:663`).
    state.straddle_snap = None;
    if state.carry.is_empty() {
        return 0;
    }
    let Some(first_nl) = find_byte(chunk, 0, b'\n') else {
        return 0;
    };
    let tail_end = first_nl + 1;
    if has_prefix(&state.carry, ATTR_SNAP_PREFIX, 0, state.carry.len()) {
        let mut snap = Vec::with_capacity(state.carry.len() + tail_end);
        snap.extend_from_slice(&state.carry);
        snap.extend_from_slice(&chunk[..tail_end]);
        state.straddle_snap = Some(snap);
        // This line is later than every snapshot already captured.
        state.last_snap = None;
    } else if state.carry.len() < ATTR_SNAP_PREFIX.len() {
        // Too short to rule out a seam attribution snapshot; let the caller
        // concatenate so the whole line is visible at once.
        return 0;
    } else {
        if has_prefix(&state.carry, SYSTEM_PREFIX, 0, state.carry.len()) {
            let line = format!(
                "{}{}",
                String::from_utf8_lossy(&state.carry),
                String::from_utf8_lossy(&chunk[..first_nl])
            );
            match parse_boundary_line(&line) {
                Some(true) => state.has_preserved_segment = true,
                Some(false) => {
                    state.out.clear();
                    state.boundary_start_offset = state.buf_file_off;
                    state.has_preserved_segment = false;
                    state.last_snap = None;
                }
                None => {}
            }
        }
        state.out.extend_from_slice(&state.carry);
        state.out.extend_from_slice(&chunk[..tail_end]);
    }
    state.buf_file_off += (state.carry.len() + tail_end) as u64;
    state.carry.clear();
    tail_end
}

/// Legacy `scanChunkLines` (`sessionStoragePortable.ts:613-661`): strip
/// attribution snapshots and truncate at the last real compact boundary.
///
/// Returns the last in-buffer snapshot range (if any) and the start of the
/// incomplete trailing line, which becomes the next carry.
fn scan_chunk_lines(
    state: &mut TranscriptLoadState,
    buf: &[u8],
) -> (Option<(usize, usize)>, usize) {
    let mut boundary_at = find_slice(buf, 0, COMPACT_BOUNDARY_MARKER);
    let mut run_start = 0usize;
    let mut line_start = 0usize;
    let mut last_snap = None;
    let mut newline = find_byte(buf, 0, b'\n');
    while let Some(nl) = newline {
        let line_end = nl + 1;
        if boundary_at.is_some_and(|at| at < line_start) {
            boundary_at = find_slice(buf, line_start, COMPACT_BOUNDARY_MARKER);
        }
        if has_prefix(buf, ATTR_SNAP_PREFIX, line_start, line_end) {
            state.out.extend_from_slice(&buf[run_start..line_start]);
            last_snap = Some((line_start, line_end));
            run_start = line_end;
        } else if let Some(at) = boundary_at {
            if at >= line_start && at < line_end.min(line_start + BOUNDARY_SEARCH_BOUND) {
                let line = String::from_utf8_lossy(&buf[line_start..nl]);
                match parse_boundary_line(&line) {
                    Some(true) => {
                        // Preserved messages are already in the output; do not
                        // truncate (`:640-641`).
                        state.has_preserved_segment = true;
                    }
                    Some(false) => {
                        state.out.clear();
                        state.boundary_start_offset = state.buf_file_off + line_start as u64;
                        state.has_preserved_segment = false;
                        state.last_snap = None;
                        // A seam snapshot captured earlier in this chunk is
                        // pre-boundary and must not survive (`:643-649`).
                        state.straddle_snap = None;
                        last_snap = None;
                        run_start = line_start;
                    }
                    None => {}
                }
                boundary_at = find_slice(
                    buf,
                    at + COMPACT_BOUNDARY_MARKER.len(),
                    COMPACT_BOUNDARY_MARKER,
                );
            }
        }
        line_start = line_end;
        newline = find_byte(buf, line_start, b'\n');
    }
    state.out.extend_from_slice(&buf[run_start..line_start]);
    (last_snap, line_start)
}

/// Legacy `captureSnap` (`sessionStoragePortable.ts:663-687`): remember the most
/// recent attribution snapshot for the EOF re-append. An in-buffer snapshot is
/// later in the file than one spanning the seam, so it wins.
fn capture_snap(state: &mut TranscriptLoadState, buf: &[u8], in_buf: Option<(usize, usize)>) {
    if let Some((start, end)) = in_buf {
        state.last_snap = Some(buf[start..end].to_vec());
        state.straddle_snap = None;
    } else if let Some(snap) = state.straddle_snap.take() {
        state.last_snap = Some(snap);
    }
}

/// Legacy `captureCarry` (`sessionStoragePortable.ts:689-697`): keep the bytes
/// of a line that continues in the next chunk.
fn capture_carry(state: &mut TranscriptLoadState, buf: &[u8], trail_start: usize) {
    state.carry.clear();
    state.carry.extend_from_slice(&buf[trail_start..]);
}

/// Legacy `finalizeOutput` (`sessionStoragePortable.ts:699-715`): flush the last
/// partial line and re-append the surviving attribution snapshot at EOF.
fn finalize_output(state: &mut TranscriptLoadState) {
    if !state.carry.is_empty() {
        let carry = std::mem::take(&mut state.carry);
        if has_prefix(&carry, ATTR_SNAP_PREFIX, 0, carry.len()) {
            state.last_snap = Some(carry);
        } else {
            state.out.extend_from_slice(&carry);
        }
    }
    if let Some(snap) = state.last_snap.take() {
        // A crash-truncated file can end without LF; the snapshot still needs
        // its own line so the caller's JSONL parse sees a whole entry.
        if state.out.last().is_some_and(|&byte| byte != b'\n') {
            state.out.push(b'\n');
        }
        state.out.extend_from_slice(&snap);
    }
}

/// Legacy `parseBoundaryLine` (`sessionStoragePortable.ts:489-511`): a byte
/// match for `"compact_boundary"` can sit inside user content, so the line must
/// parse as `type: "system"` / `subtype: "compact_boundary"`. Returns
/// `Boolean(compactMetadata?.preservedSegment)` — JS truthiness, hence
/// [`crate::ide::js_truthy`]; an empty object counts as true.
fn parse_boundary_line(line: &str) -> Option<bool> {
    let parsed: Value = serde_json::from_str(line).ok()?;
    if parsed.get("type").and_then(Value::as_str) != Some("system")
        || parsed.get("subtype").and_then(Value::as_str) != Some("compact_boundary")
    {
        return None;
    }
    Some(
        parsed
            .get("compactMetadata")
            .and_then(|metadata| metadata.get("preservedSegment"))
            .is_some_and(crate::ide::js_truthy),
    )
}

fn has_prefix(buf: &[u8], prefix: &[u8], at: usize, end: usize) -> bool {
    end.saturating_sub(at) >= prefix.len()
        && buf
            .get(at..at + prefix.len())
            .is_some_and(|window| window == prefix)
}

fn find_byte(haystack: &[u8], from: usize, byte: u8) -> Option<usize> {
    haystack
        .get(from..)?
        .iter()
        .position(|&candidate| candidate == byte)
        .map(|offset| from + offset)
}

fn find_slice(haystack: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return None;
    }
    haystack
        .get(from..)?
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|offset| from + offset)
}

/// True when `name` is a legacy session file name: `<uuid>.jsonl`.
///
/// Legacy `getSessionFilesWithMtime` (`src/utils/sessionStorage.ts:4593`) runs
/// the stem through `validateUuid` and skips anything else, so a stray JSONL
/// in a project directory is not offered as a resume candidate. Rust mirrors
/// that: the resume picker must not list a file the legacy CLI would ignore.
pub fn is_legacy_session_file_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".jsonl") else {
        return false;
    };
    is_legacy_uuid(stem)
}

/// Legacy `validateUuid` (`src/utils/sessionStoragePortable.ts:26`): the 8-4-4-4-12
/// hex form, case-insensitively. Anything else (including a bare hex string of
/// the right length) is not a session id.
pub fn is_legacy_uuid(value: &str) -> bool {
    let groups: [usize; 5] = [8, 4, 4, 4, 12];
    let parts: Vec<&str> = value.split('-').collect();
    parts.len() == groups.len()
        && parts.iter().zip(groups).all(|(part, length)| {
            part.len() == length && part.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
}

/// Legacy `sessionIdExists`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn session_id_exists(projects_dir: &Path, cwd: &Path, session_id: &str) -> bool {
    let home = match projects_dir.parent() {
        Some(parent) => parent.to_path_buf(),
        None => return false,
    };
    let Some(project) = crate::session::find_legacy_project_dir(&home, cwd) else {
        return false;
    };
    project.join(format!("{session_id}.jsonl")).is_file()
}

/// Legacy `stripBOM` (`src/utils/jsonRead.ts`): drop a single leading UTF-8
/// BOM (U+FEFF) from the whole document. `parseJSONL` strips it before
/// splitting lines (its String path via `stripBOM(data)`; its Buffer path by
/// skipping the 3 BOM bytes up front), so a BOM-prefixed transcript — e.g.
/// written by PowerShell 5.x `Out-File`, which emits UTF-8 with BOM by
/// default — parses its first entry instead of quarantining it as
/// `invalid JSON`. Only the very first character is stripped: a BOM
/// mid-document (start of a later line) is NOT removed per line, and that
/// line stays malformed, matching the probe of the legacy parser. Quoting
/// rule: `&str::strip_prefix('\u{FEFF}')`.
fn strip_document_bom(contents: &str) -> &str {
    contents.strip_prefix('\u{FEFF}').unwrap_or(contents)
}

/// Incremental JSONL parser shared by the whole-file and streaming readers.
///
/// Keeping the state in one place is what makes the two read paths agree: the
/// document BOM is stripped from the first physical line only, blank lines are
/// skipped, duplicate uuids are quarantined rather than replacing the first
/// entry, and `absorb_metadata` sees entries in file order.
struct TranscriptParser<'a> {
    path: &'a Path,
    entries: Vec<TranscriptEntry>,
    quarantine: Vec<QuarantinedEntry>,
    metadata: LegacyMetadata,
    seen_uuids: HashSet<String>,
    /// Number of physical lines fed so far, 1-based for the next call.
    lines_read: usize,
    oversized_lines: usize,
    bytes_read: u64,
}

impl<'a> TranscriptParser<'a> {
    fn new(path: &'a Path) -> Self {
        Self {
            path,
            entries: Vec::new(),
            quarantine: Vec::new(),
            metadata: LegacyMetadata::default(),
            seen_uuids: HashSet::new(),
            lines_read: 0,
            oversized_lines: 0,
            bytes_read: 0,
        }
    }

    /// Feed one decoded line with no trailing line ending.
    fn push_line(&mut self, line: &str) {
        self.lines_read += 1;
        if line.len() > MAX_TRANSCRIPT_LINE_BYTES {
            self.push_oversized_line(line.len());
            return;
        }
        let line = if self.lines_read == 1 {
            strip_document_bom(line)
        } else {
            line
        };
        if line.trim().is_empty() {
            return;
        }
        match parse_entry(line, self.lines_read) {
            Ok(entry) => {
                if let Some(uuid) = &entry.uuid {
                    if !self.seen_uuids.insert(uuid.clone()) {
                        self.quarantine.push(QuarantinedEntry {
                            line: self.lines_read,
                            reason: format!("duplicate uuid {uuid}"),
                            raw: quarantine_prefix(line),
                        });
                        return;
                    }
                }
                absorb_metadata(&mut self.metadata, &entry);
                self.entries.push(entry);
            }
            Err(reason) => self.quarantine.push(QuarantinedEntry {
                line: self.lines_read,
                reason,
                raw: quarantine_prefix(line),
            }),
        }
    }

    /// `line_bytes` is the record's size as consumed from the file (its line
    /// ending included). The streamed callers pass [`read_line_capped`]'s byte
    /// count because the retained buffer is cleared the moment the cap is
    /// crossed — measuring `buffer.len()` there reports every oversized record
    /// as 0 bytes.
    fn push_oversized_line(&mut self, line_bytes: usize) {
        self.oversized_lines += 1;
        self.quarantine.push(QuarantinedEntry {
            line: self.lines_read,
            reason: format!(
                "line is {line_bytes} bytes, above the {MAX_TRANSCRIPT_LINE_BYTES}-byte record limit; it was skipped"
            ),
            raw: String::new(),
        });
    }

    /// Feed one physical line including its `\n`/`\r\n` ending, if any.
    ///
    /// Only a `\r` immediately before `\n` is removed, exactly like
    /// `str::lines`; a lone trailing `\r` at EOF stays content.
    fn push_encoded_line(&mut self, bytes: &[u8]) {
        self.bytes_read = self.bytes_read.saturating_add(bytes.len() as u64);
        if bytes.len() > MAX_TRANSCRIPT_LINE_BYTES.saturating_add(2) {
            self.lines_read += 1;
            self.push_oversized_line(bytes.len());
            return;
        }
        let mut line = bytes;
        if let Some(rest) = line.strip_suffix(b"\n") {
            line = rest;
            if let Some(rest) = line.strip_suffix(b"\r") {
                line = rest;
            }
        }
        let decoded = String::from_utf8_lossy(line);
        self.push_line(&decoded);
    }

    /// Feed a byte buffer, splitting it the way `str::lines` does.
    fn push_bytes(&mut self, bytes: &[u8]) {
        let mut start = 0usize;
        for (index, byte) in bytes.iter().enumerate() {
            if *byte == b'\n' {
                self.push_encoded_line(&bytes[start..=index]);
                start = index + 1;
            }
        }
        if start < bytes.len() {
            self.push_encoded_line(&bytes[start..]);
        }
    }

    fn finish(self) -> LegacyTranscript {
        LegacyTranscript {
            path: self.path.to_path_buf(),
            metadata: self.metadata,
            stats: TranscriptReadStats {
                bytes_read: self.bytes_read,
                lines_read: self.lines_read,
                entries: self.entries.len(),
                quarantined: self.quarantine.len(),
                oversized_lines: self.oversized_lines,
                truncated: false,
            },
            entries: self.entries,
            quarantine: self.quarantine,
        }
    }
}

/// Parse transcript text already in memory. Kept separate from I/O so the
/// quarantine rules are testable without touching the filesystem.
pub fn parse_transcript(path: &Path, contents: &str) -> LegacyTranscript {
    let mut parser = TranscriptParser::new(path);
    parser.bytes_read = contents.len() as u64;
    for line in contents.lines() {
        parser.push_line(line);
    }
    parser.finish()
}

fn quarantine_prefix(line: &str) -> String {
    let mut end = line.len().min(MAX_QUARANTINE_RAW_BYTES);
    while end > 0 && !line.is_char_boundary(end) {
        end -= 1;
    }
    line[..end].to_owned()
}

fn absorb_metadata(metadata: &mut LegacyMetadata, entry: &TranscriptEntry) {
    if entry.is_compact_boundary() {
        // `sessionStorage.ts:3693-3703`: commits collected before a compact
        // boundary reference messages that are not in the post-boundary chain.
        metadata.context_collapse_commits.clear();
        metadata.context_collapse_snapshot = None;
    }
    if let Some(session_id) = &entry.session_id {
        metadata.session_id.get_or_insert(session_id.clone());
    }
    if let Some(cwd) = &entry.cwd {
        metadata.cwd.get_or_insert(cwd.clone());
    }
    if let Some(branch) = &entry.git_branch {
        metadata.git_branch = Some(branch.clone());
    }
    if let Some(version) = &entry.version {
        metadata.version.get_or_insert(version.clone());
    }
    let kind = entry.kind.as_legacy();
    if !metadata.entry_types.iter().any(|seen| seen == kind) {
        metadata.entry_types.push(kind.to_owned());
    }
    let field = |name: &str| {
        entry
            .raw
            .get(name)
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    };
    match &entry.kind {
        EntryKind::Summary => {
            if let (Some(leaf), Some(summary)) = (
                entry.raw.get("leafUuid").and_then(Value::as_str),
                entry.raw.get("summary").and_then(Value::as_str),
            ) {
                metadata
                    .summaries
                    .push((leaf.to_owned(), summary.to_owned()));
            }
        }
        EntryKind::CustomTitle => {
            if let Some(title) = field("customTitle") {
                metadata.custom_title = Some(title);
            }
        }
        EntryKind::AiTitle => {
            if let Some(title) = field("aiTitle") {
                metadata.ai_title = Some(title);
            }
        }
        EntryKind::Tag => {
            if let Some(tag) = field("tag") {
                metadata.tag = Some(tag);
            }
        }
        EntryKind::AgentName => {
            if let Some(name) = field("agentName") {
                metadata.agent_name = Some(name);
            }
        }
        EntryKind::AgentColor => {
            if let Some(color) = field("agentColor") {
                metadata.agent_color = Some(color);
            }
        }
        EntryKind::AgentSetting => {
            if let Some(setting) = field("agentSetting") {
                metadata.agent_setting = Some(setting);
            }
        }
        EntryKind::Mode => {
            if let Some(mode) = field("mode") {
                metadata.mode = Some(mode);
            }
        }
        EntryKind::WorktreeState => {
            metadata.worktree_state = entry.raw.get("worktreeSession").cloned();
        }
        EntryKind::PrLink => {
            metadata.pr_number = entry.raw.get("prNumber").and_then(Value::as_i64);
            metadata.pr_url = field("prUrl");
            metadata.pr_repository = field("prRepository");
        }
        EntryKind::LastPrompt => {
            if let Some(prompt) = field("lastPrompt") {
                metadata.last_prompt = Some(prompt);
            }
        }
        EntryKind::ContextCollapseCommit => {
            metadata.context_collapse_commits.push(entry.raw.clone());
        }
        EntryKind::ContextCollapseSnapshot => {
            metadata.context_collapse_snapshot = Some(entry.raw.clone());
        }
        _ => {}
    }
}

/// Parse one line. `Err` is a quarantine reason, never a hard failure.
fn parse_entry(line: &str, line_number: usize) -> std::result::Result<TranscriptEntry, String> {
    let value: Value =
        serde_json::from_str(line).map_err(|error| format!("invalid JSON: {error}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| "line is not a JSON object".to_owned())?;
    let kind_text = object
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| "line has no string \"type\"".to_owned())?;
    let kind = EntryKind::from_legacy(kind_text);

    let string = |key: &str| {
        object
            .get(key)
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    };

    let mut entry = TranscriptEntry {
        kind: kind.clone(),
        uuid: string("uuid"),
        parent_uuid: string("parentUuid"),
        logical_parent_uuid: string("logicalParentUuid"),
        session_id: string("sessionId"),
        cwd: string("cwd"),
        timestamp: string("timestamp"),
        git_branch: string("gitBranch"),
        version: string("version"),
        user_type: string("userType"),
        entrypoint: string("entrypoint"),
        slug: string("slug"),
        is_sidechain: object
            .get("isSidechain")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        is_meta: object
            .get("isMeta")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        is_compact_summary: object
            .get("isCompactSummary")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        level: string("level"),
        subtype: string("subtype"),
        agent_id: string("agentId"),
        message_id: object
            .get("message")
            .and_then(|message| message.get("id"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        forked_from: object
            .get("forkedFrom")
            .and_then(|value| serde_json::from_value(value.clone()).ok()),
        compact_metadata: object.get("compactMetadata").cloned(),
        blocks: Vec::new(),
        raw: value.clone(),
    };

    if matches!(kind, EntryKind::User | EntryKind::Assistant) {
        if entry.parent_uuid.is_some() && entry.uuid.is_none() {
            return Err("parentUuid without uuid".to_owned());
        }
        let content = object
            .get("message")
            .and_then(|message| message.get("content"))
            .or_else(|| object.get("content"))
            .ok_or_else(|| format!("line {line_number} has no message content"))?;
        entry.blocks = parse_blocks(content);
        if entry.blocks.is_empty() {
            return Err("conversation message has no content blocks".to_owned());
        }
    } else if kind.is_transcript_message() {
        // `system` and `attachment` entries legitimately carry no message
        // content (turn-duration markers, attachment payloads). Parse blocks
        // when present and otherwise keep the entry with an empty block list.
        if let Some(content) = object
            .get("message")
            .and_then(|message| message.get("content"))
            .or_else(|| object.get("content"))
        {
            entry.blocks = parse_blocks(content);
        }
    }
    // A transcript message with no uuid cannot participate in the chain.
    if entry.kind.is_transcript_message() && entry.uuid.is_none() {
        entry.uuid = Some(format!("unlinked-{line_number}"));
    }
    Ok(entry)
}

fn parse_blocks(content: &Value) -> Vec<TranscriptBlock> {
    if let Some(text) = content.as_str() {
        if text.is_empty() {
            return Vec::new();
        }
        return vec![TranscriptBlock::Text {
            text: text.to_owned(),
        }];
    }
    let Some(items) = content.as_array() else {
        return Vec::new();
    };
    let mut blocks = Vec::new();
    for item in items {
        let block_type = item.get("type").and_then(Value::as_str).unwrap_or_default();
        match block_type {
            "codeness_responses_reasoning" => {
                match crate::api::ResponsesReasoningItem::from_storage(item) {
                    Ok(payload) => blocks.push(TranscriptBlock::ResponsesReasoning { payload }),
                    Err(_) => blocks.push(TranscriptBlock::ResponsesReasoning {
                        payload: crate::api::ResponsesReasoningItem::unusable(),
                    }),
                }
            }
            "text" => {
                let text = item
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                if !text.is_empty() {
                    blocks.push(TranscriptBlock::Text { text });
                }
            }
            "thinking" => {
                let thinking = item
                    .get("thinking")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                blocks.push(TranscriptBlock::Thinking {
                    thinking,
                    signature: item
                        .get("signature")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                });
            }
            "redacted_thinking" => {
                // Its only content is the opaque `data`; there is no
                // `thinking`/`signature` pair to read.
                let data = item
                    .get("data")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                blocks.push(TranscriptBlock::RedactedThinking { data });
            }
            "tool_use" => {
                blocks.push(TranscriptBlock::ToolUse {
                    id: item
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    name: item
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    input: item.get("input").cloned().unwrap_or(Value::Null),
                });
            }
            "tool_result" => {
                blocks.push(TranscriptBlock::ToolResult {
                    tool_use_id: item
                        .get("tool_use_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    is_error: item
                        .get("is_error")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    content: flatten_tool_result(item.get("content")),
                });
            }
            "image" => {
                let source = item.get("source");
                blocks.push(TranscriptBlock::Image {
                    media_type: source
                        .and_then(|source| source.get("media_type"))
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    data: source
                        .and_then(|source| source.get("data"))
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    url: item
                        .get("url")
                        .and_then(Value::as_str)
                        .or_else(|| {
                            source
                                .and_then(|source| source.get("url"))
                                .and_then(Value::as_str)
                        })
                        .map(ToOwned::to_owned),
                });
            }
            "document" => {
                let source = item.get("source");
                blocks.push(TranscriptBlock::Document {
                    media_type: source
                        .and_then(|source| source.get("media_type"))
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    data: source
                        .and_then(|source| source.get("data"))
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                });
            }
            other => blocks.push(TranscriptBlock::Other {
                block_type: other.to_owned(),
                raw: item.clone(),
            }),
        }
    }
    blocks
}

/// Flatten a legacy `tool_result.content` (string, or array of text/image
/// blocks) into plain text. Media becomes a readable marker, matching the
/// legacy compaction behaviour of replacing it with `[image]`.
fn flatten_tool_result(content: Option<&Value>) -> String {
    let Some(content) = content else {
        return String::new();
    };
    if let Some(text) = content.as_str() {
        return text.to_owned();
    }
    let Some(items) = content.as_array() else {
        return content.to_string();
    };
    let mut output = String::new();
    for item in items {
        match item.get("type").and_then(Value::as_str) {
            Some("text") => {
                output.push_str(item.get("text").and_then(Value::as_str).unwrap_or_default());
            }
            Some("image") => output.push_str("[image]"),
            Some("document") => output.push_str("[document]"),
            _ => {}
        }
    }
    output
}

/// The effective `messages` map the legacy read path ends up with before leaf
/// computation: `applyPreservedSegmentRelinks` then `applySnipRemovals`
/// (`src/utils/sessionStorage.ts:1885-2085`, invoked at `:3750-3751`). Legacy
/// mutates its map in place — relinked `parentUuid`s, compact-pruned prefixes
/// and replayed snip removals. The parsed entries stay immutable here; this
/// view is the same effective state, keyed by uuid.
struct ChainView {
    /// Survivor entry indices, in file order.
    live: Vec<usize>,
    /// Survivor uuid → entry index.
    by_uuid: HashMap<String, usize>,
    /// Survivor uuid → effective parentUuid. A parent that names a
    /// non-survivor resolves to nothing during a walk, exactly like a failed
    /// `messages.get()` in legacy.
    parent: HashMap<String, Option<String>>,
}

/// `compactMetadata.preservedSegment` on a compact boundary
/// (`annotateBoundaryWithPreservedSegment`,
/// `src/services/compact/compact.ts:349-367`). Fields stay optional: a
/// segment object missing a field is still "present" in legacy, which only
/// matters when deciding whether the absolute-last boundary carries one.
struct PreservedSegment {
    head_uuid: Option<String>,
    anchor_uuid: Option<String>,
    tail_uuid: Option<String>,
}

fn preserved_segment(entry: &TranscriptEntry) -> Option<PreservedSegment> {
    let segment = entry.compact_metadata.as_ref()?.get("preservedSegment")?;
    if segment.is_null() {
        return None;
    }
    let field = |name: &str| {
        segment
            .get(name)
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    };
    Some(PreservedSegment {
        head_uuid: field("headUuid"),
        anchor_uuid: field("anchorUuid"),
        tail_uuid: field("tailUuid"),
    })
}

/// Legacy `resolve` inside `applySnipRemovals` (`sessionStorage.ts:2060-2073`):
/// walk backward through removed entries to the first surviving ancestor,
/// path-compressing the map as it goes. A removed uuid that was already absent
/// from the map resolves to none, like legacy's `deletedParent.get(cur) ===
/// undefined` branch.
fn resolve_removed_parent(
    start: &str,
    removed: &HashSet<String>,
    deleted_parent: &mut HashMap<String, Option<String>>,
) -> Option<String> {
    let mut path: Vec<String> = Vec::new();
    let mut visited = HashSet::new();
    let mut cursor = Some(start.to_owned());
    loop {
        let Some(uuid) = cursor.clone() else { break };
        if !removed.contains(&uuid) {
            break;
        }
        if !visited.insert(uuid.clone()) {
            cursor = None;
            break;
        }
        path.push(uuid.clone());
        match deleted_parent.get(&uuid) {
            Some(next) => cursor = next.clone(),
            None => {
                cursor = None;
                break;
            }
        }
    }
    for uuid in path {
        deleted_parent.insert(uuid, cursor.clone());
    }
    cursor
}

#[cfg(test)]
mod snip_parent_cycle_tests {
    use super::*;

    #[test]
    fn removed_parent_cycles_resolve_to_no_parent_and_compress_the_path() {
        let removed = HashSet::from(["A".to_owned(), "B".to_owned()]);
        let mut parents = HashMap::from([
            ("A".to_owned(), Some("B".to_owned())),
            ("B".to_owned(), Some("A".to_owned())),
        ]);
        assert_eq!(resolve_removed_parent("A", &removed, &mut parents), None);
        assert_eq!(parents["A"], None);
        assert_eq!(parents["B"], None);
        parents.insert("A".to_owned(), Some("A".to_owned()));
        assert_eq!(resolve_removed_parent("A", &removed, &mut parents), None);
        parents.insert("A".to_owned(), Some("live".to_owned()));
        assert_eq!(
            resolve_removed_parent("A", &removed, &mut parents).as_deref(),
            Some("live")
        );
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl LegacyTranscript {
    /// Build the effective chain state. Mirrors the legacy sequence exactly:
    /// the progress bridge is applied while the map is built, then
    /// `applyPreservedSegmentRelinks`, then `applySnipRemovals`.
    fn chain_view(&self) -> ChainView {
        // The legacy map holds only transcript messages (`isTranscriptMessage`),
        // in file order, so progress and metadata entries are never members.
        let mut live: Vec<usize> = Vec::new();
        let mut by_uuid: HashMap<String, usize> = HashMap::new();
        for (index, entry) in self.entries.iter().enumerate() {
            if !entry.kind.is_transcript_message() {
                continue;
            }
            let Some(uuid) = entry.uuid.as_deref() else {
                continue;
            };
            live.push(index);
            by_uuid.insert(uuid.to_owned(), index);
        }

        // Legacy `progressBridge` (`sessionStorage.ts:3669-3691`): a transcript
        // entry whose parentUuid names a progress entry is re-pointed at that
        // entry's nearest non-progress ancestor (or null).
        let progress_parent: HashMap<&str, Option<&str>> = self
            .entries
            .iter()
            .filter(|entry| entry.kind == EntryKind::Progress)
            .filter_map(|entry| {
                entry
                    .uuid
                    .as_deref()
                    .map(|uuid| (uuid, entry.parent_uuid.as_deref()))
            })
            .collect();
        let mut parent: HashMap<String, Option<String>> = HashMap::new();
        for &index in &live {
            let entry = &self.entries[index];
            let Some(uuid) = entry.uuid.as_deref() else {
                continue;
            };
            let mut cursor = entry.parent_uuid.as_deref();
            let mut hops = 0usize;
            let effective = loop {
                let Some(current) = cursor else { break None };
                let Some(next) = progress_parent.get(current) else {
                    break Some(current.to_owned());
                };
                hops += 1;
                if hops > self.entries.len() {
                    // A corrupt progress cycle; legacy's append-ordered bridge
                    // cannot build one, so terminating is the safe reading.
                    break None;
                }
                cursor = *next;
            };
            parent.insert(uuid.to_owned(), effective);
        }

        // --- applyPreservedSegmentRelinks (sessionStorage.ts:1885-2002) ----
        //
        // The absolute-last boundary and the last segment-carrying boundary
        // can differ (manual /compact after a reactive compact leaves a stale
        // segment). Only the last one relinks; everything physically before
        // the absolute-last boundary and not preserved is pruned.
        let mut absolute_last_boundary: Option<usize> = None;
        let mut last_segment: Option<(usize, PreservedSegment)> = None;
        for (position, &index) in live.iter().enumerate() {
            let entry = &self.entries[index];
            if !entry.is_compact_boundary() {
                continue;
            }
            absolute_last_boundary = Some(position);
            if let Some(segment) = preserved_segment(entry) {
                last_segment = Some((position, segment));
            }
        }
        let mut preserved: HashSet<String> = HashSet::new();
        // None means "no prune": no segment at all, or a broken tail → head
        // walk — both of which return before the prune in legacy.
        // (`applySnipRemovals` still runs afterwards, so this cannot be an
        // early return from the whole view.)
        let mut prune_before: Option<usize> = None;
        if let Some((segment_position, segment)) = last_segment {
            // A segment boundary is itself a boundary, so the absolute
            // position exists whenever a segment was found.
            let absolute = absolute_last_boundary.unwrap_or(segment_position);
            if segment_position == absolute {
                // Validate tail → head BEFORE mutating: a broken walk (a uuid
                // that is not in the transcript) makes the pass a no-op, prune
                // included (`sessionStorage.ts:1918-1947`).
                let mut seen: HashSet<String> = HashSet::new();
                let mut reached_head = false;
                let mut cursor = segment.tail_uuid.clone();
                while let Some(uuid) = cursor {
                    if !by_uuid.contains_key(&uuid) {
                        break;
                    }
                    if !seen.insert(uuid.clone()) {
                        break;
                    }
                    preserved.insert(uuid.clone());
                    if segment.head_uuid.as_deref() == Some(uuid.as_str()) {
                        reached_head = true;
                        break;
                    }
                    cursor = parent.get(&uuid).cloned().flatten();
                }
                if reached_head {
                    // Endpoints only: head → anchor, and the anchor's other
                    // children → tail. The preserved segment's internal links
                    // stay intact.
                    if let Some(head_uuid) = segment.head_uuid.clone() {
                        if by_uuid.contains_key(&head_uuid) {
                            parent.insert(head_uuid, segment.anchor_uuid.clone());
                        }
                    }
                    if let Some(anchor_uuid) = segment.anchor_uuid.as_deref() {
                        // Walk `live` in place. The previous form collected every
                        // uuid in the transcript into a scratch `Vec<String>`
                        // (a full O(n) clone) on every `chain_view()` call, which
                        // the resume and leaf-tip paths each perform.
                        for &index in &live {
                            let Some(uuid) = self.entries[index].uuid.as_deref() else {
                                continue;
                            };
                            if Some(uuid) == segment.head_uuid.as_deref() {
                                continue;
                            }
                            if parent.get(uuid).and_then(|parent| parent.as_deref())
                                != Some(anchor_uuid)
                            {
                                continue;
                            }
                            parent.insert(uuid.to_owned(), segment.tail_uuid.clone());
                        }
                    }
                    // Legacy also zeroes the stale token usage on preserved
                    // assistant messages (`sessionStorage.ts:1969-1985`); Rust
                    // does not model `message.usage`, so nothing to rewrite.
                    prune_before = Some(absolute);
                }
            } else {
                // Stale segment (a no-segment boundary came after): no
                // relink, but the absolute-last boundary still prunes.
                prune_before = Some(absolute);
            }
        }
        if let Some(absolute) = prune_before {
            // Prune everything physically before the absolute-last boundary
            // that is not preserved. An empty preserved set (stale segment)
            // prunes the whole prefix.
            let mut survivors: Vec<usize> = Vec::new();
            for (position, &index) in live.iter().enumerate() {
                let uuid = self.entries[index].uuid.as_deref().unwrap_or_default();
                if position >= absolute || preserved.contains(uuid) {
                    survivors.push(index);
                }
            }
            live = survivors;
        }

        // --- applySnipRemovals (sessionStorage.ts:2028-2085) ----------------
        let mut removed: HashSet<String> = HashSet::new();
        for &index in &live {
            let Some(removed_uuids) = self.entries[index]
                .raw
                .get("snipMetadata")
                .and_then(|metadata| metadata.get("removedUuids"))
                .and_then(Value::as_array)
            else {
                continue;
            };
            for uuid in removed_uuids.iter().filter_map(Value::as_str) {
                removed.insert(uuid.to_owned());
            }
        }
        if !removed.is_empty() {
            // Capture each removed entry's own parent before deleting so a
            // survivor can walk backward through a contiguous removed range.
            let mut deleted_parent: HashMap<String, Option<String>> = HashMap::new();
            for &index in &live {
                let Some(uuid) = self.entries[index].uuid.as_deref() else {
                    continue;
                };
                if removed.contains(uuid) {
                    deleted_parent.insert(uuid.to_owned(), parent.get(uuid).cloned().flatten());
                }
            }
            live.retain(|index| {
                !self.entries[*index]
                    .uuid
                    .as_deref()
                    .is_some_and(|uuid| removed.contains(uuid))
            });
            let live_uuids: Vec<String> = live
                .iter()
                .filter_map(|index| self.entries[*index].uuid.clone())
                .collect();
            for uuid in &live_uuids {
                let Some(current) = parent.get(uuid).cloned().flatten() else {
                    continue;
                };
                if !removed.contains(&current) {
                    continue;
                }
                let resolved = resolve_removed_parent(&current, &removed, &mut deleted_parent);
                parent.insert(uuid.clone(), resolved);
            }
        }

        by_uuid = live
            .iter()
            .filter_map(|index| {
                self.entries[*index]
                    .uuid
                    .as_deref()
                    .map(|uuid| (uuid.to_owned(), *index))
            })
            .collect();
        parent.retain(|uuid, _| by_uuid.contains_key(uuid));
        ChainView {
            live,
            by_uuid,
            parent,
        }
    }

    /// UUIDs of the messages that terminate a chain, walked back to the nearest
    /// user/assistant ancestor. Mirrors the legacy leaf computation over the
    /// post-rewrite map (relinked parents, pruned compact prefixes, replayed
    /// snip removals).
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn leaf_uuids(&self) -> Vec<String> {
        self.leaf_uuids_in(&self.chain_view())
    }

    fn leaf_uuids_in(&self, view: &ChainView) -> Vec<String> {
        // Terminal messages are the survivors nobody parents to; legacy builds
        // the same set from the map's current parentUuid values.
        let parents: HashSet<&str> = view
            .parent
            .values()
            .filter_map(|parent| parent.as_deref())
            .collect();
        let mut leaves = Vec::new();
        for &index in &view.live {
            let entry = &self.entries[index];
            let Some(uuid) = entry.uuid.as_deref() else {
                continue;
            };
            if parents.contains(uuid) {
                continue;
            }
            let mut cursor = Some(index);
            let mut seen = HashSet::new();
            while let Some(current) = cursor {
                let entry = &self.entries[current];
                let Some(uuid) = entry.uuid.as_deref() else {
                    break;
                };
                if !seen.insert(uuid.to_owned()) {
                    break;
                }
                if matches!(entry.kind, EntryKind::User | EntryKind::Assistant) {
                    leaves.push(uuid.to_owned());
                    break;
                }
                cursor = view
                    .parent
                    .get(uuid)
                    .and_then(|parent| parent.as_deref())
                    .and_then(|parent| view.by_uuid.get(parent))
                    .copied();
            }
        }
        leaves
    }

    /// The leaf with the newest `timestamp` (ties broken by file order).
    pub fn latest_leaf_uuid(&self) -> Option<String> {
        self.latest_leaf_uuid_in(&self.chain_view())
    }

    fn latest_leaf_uuid_in(&self, view: &ChainView) -> Option<String> {
        let mut best: Option<(Option<i64>, usize, String)> = None;
        for leaf in self.leaf_uuids_in(view) {
            let index = view.by_uuid.get(leaf.as_str()).copied().unwrap_or(0);
            let timestamp = self
                .entries
                .get(index)
                .and_then(|entry| entry.timestamp.as_deref())
                .and_then(parse_timestamp_ms);
            let candidate = (timestamp, index, leaf);
            if best
                .as_ref()
                .is_none_or(|current| (candidate.0, candidate.1) >= (current.0, current.1))
            {
                best = Some(candidate);
            }
        }
        best.map(|(_, _, leaf)| leaf)
    }

    /// Indices of the conversation chain, root first.
    ///
    /// Follows the legacy rules over the post-rewrite map: `progress` entries
    /// are bridged rather than dropped, preserved segments are relinked in,
    /// snip removals are replayed, cycles truncate instead of looping, and
    /// sibling assistant messages / tool results orphaned by a single-parent
    /// walk are recovered.
    pub fn conversation_chain(&self) -> Vec<usize> {
        let view = self.chain_view();
        let leaf = self.latest_leaf_uuid_in(&view);
        let chain = match leaf {
            Some(_) => self.chain_from_leaf_in(&view, leaf.as_deref()),
            None => view.live.clone(),
        };
        self.recover_orphaned_parallel_tool_results(&view, chain)
    }

    /// The main conversation's chain, matching the resume path's tip rule
    /// instead of the all-leaves rule.
    ///
    /// Legacy `getLastSessionLog` (`src/utils/sessionStorage.ts:3937`) takes
    /// `findLatestMessage(messages.values(), m => !m.isSidechain)` and then
    /// walks parents from that message (`:3955`). The raw leaf set is wrong
    /// here: a subagent's `isSidechain` turn is appended to the same
    /// transcript and can be the newest entry, but resuming must not follow a
    /// sidechain message back into the child conversation. An explicit
    /// `--resume <file.jsonl>` uses the same non-sidechain rule over chain
    /// tips (`conversationRecovery.ts:416-439`).
    ///
    /// A transcript whose messages carry no parseable timestamp (pre-v1 flat
    /// files) falls back to the last non-sidechain message in file order, so
    /// the import path stays usable for those files instead of returning no
    /// chain the way legacy's `Date.parse` tip search does.
    pub fn main_conversation_chain(&self) -> Vec<usize> {
        let view = self.chain_view();
        let Some(leaf) = self.latest_non_sidechain_message_in(&view) else {
            return Vec::new();
        };
        let chain = self.chain_from_leaf_in(&view, Some(&leaf));
        self.recover_orphaned_parallel_tool_results(&view, chain)
    }

    fn chain_from_leaf_in(&self, view: &ChainView, leaf: Option<&str>) -> Vec<usize> {
        let mut chain = Vec::new();
        let mut cursor = leaf.and_then(|leaf| view.by_uuid.get(leaf)).copied();
        let mut seen = HashSet::new();
        while let Some(index) = cursor {
            let entry = &self.entries[index];
            let Some(uuid) = entry.uuid.as_deref() else {
                break;
            };
            if !seen.insert(uuid.to_owned()) {
                // Cycle: keep the partial transcript, like legacy.
                break;
            }
            chain.push(index);
            cursor = view
                .parent
                .get(uuid)
                .and_then(|parent| parent.as_deref())
                .and_then(|parent| view.by_uuid.get(parent))
                .copied();
        }
        chain.reverse();
        chain
    }

    fn latest_non_sidechain_message_in(&self, view: &ChainView) -> Option<String> {
        let mut best: Option<(i64, String)> = None;
        let mut last_in_file_order: Option<String> = None;
        for &index in &view.live {
            let entry = &self.entries[index];
            if entry.is_sidechain {
                continue;
            }
            let Some(uuid) = entry.uuid.as_deref() else {
                continue;
            };
            last_in_file_order = Some(uuid.to_owned());
            let Some(timestamp) = entry.timestamp.as_deref().and_then(parse_timestamp_ms) else {
                continue;
            };
            // Legacy keeps the first message on equal timestamps.
            if best.as_ref().is_none_or(|(best, _)| timestamp > *best) {
                best = Some((timestamp, uuid.to_owned()));
            }
        }
        best.map(|(_, uuid)| uuid).or(last_in_file_order)
    }

    /// Re-attach sibling assistant blocks and their tool results that the
    /// single-parent walk orphaned (parallel tool calls share `message.id`).
    /// The recovery scans the effective map's survivors, like the legacy post
    /// pass, so a compact-pruned or snip-removed sibling stays gone.
    fn recover_orphaned_parallel_tool_results(
        &self,
        view: &ChainView,
        chain: Vec<usize>,
    ) -> Vec<usize> {
        let chain_assistants: Vec<usize> = chain
            .iter()
            .copied()
            .filter(|index| self.entries[*index].kind == EntryKind::Assistant)
            .collect();
        if chain_assistants.is_empty() {
            return chain;
        }

        let mut siblings: HashMap<String, Vec<usize>> = HashMap::new();
        let mut tool_results: HashMap<String, Vec<usize>> = HashMap::new();
        for &index in &view.live {
            let entry = &self.entries[index];
            match &entry.kind {
                EntryKind::Assistant => {
                    if let Some(id) = &entry.message_id {
                        siblings.entry(id.clone()).or_default().push(index);
                    }
                }
                EntryKind::User => {
                    if let (Some(parent), true) = (&entry.parent_uuid, entry.has_tool_result()) {
                        tool_results.entry(parent.clone()).or_default().push(index);
                    }
                }
                _ => {}
            }
        }

        let mut seen: HashSet<usize> = chain.iter().copied().collect();
        let mut processed: HashSet<String> = HashSet::new();
        let mut inserts: HashMap<usize, Vec<usize>> = HashMap::new();
        // Anchor = the last on-chain member of each sibling group.
        let mut anchor_by_message_id: HashMap<String, usize> = HashMap::new();
        for index in &chain_assistants {
            if let Some(id) = &self.entries[*index].message_id {
                anchor_by_message_id.insert(id.clone(), *index);
            }
        }

        for index in &chain_assistants {
            let Some(message_id) = self.entries[*index].message_id.clone() else {
                continue;
            };
            if !processed.insert(message_id.clone()) {
                continue;
            }
            let group = siblings
                .get(&message_id)
                .cloned()
                .unwrap_or_else(|| vec![*index]);
            let mut recovered: Vec<usize> = group
                .iter()
                .copied()
                .filter(|candidate| !seen.contains(candidate))
                .collect();
            for member in &group {
                if let Some(uuid) = self.entries[*member].uuid.as_deref() {
                    if let Some(results) = tool_results.get(uuid) {
                        recovered.extend(results.iter().copied().filter(|c| !seen.contains(c)));
                    }
                }
            }
            if recovered.is_empty() {
                continue;
            }
            recovered.sort_by(|left, right| {
                self.entries[*left]
                    .timestamp
                    .cmp(&self.entries[*right].timestamp)
                    .then_with(|| left.cmp(right))
            });
            for candidate in &recovered {
                seen.insert(*candidate);
            }
            if let Some(anchor) = anchor_by_message_id.get(&message_id) {
                inserts.entry(*anchor).or_default().extend(recovered);
            }
        }

        if inserts.is_empty() {
            return chain;
        }
        let mut result = Vec::with_capacity(chain.len());
        for index in chain {
            result.push(index);
            if let Some(extra) = inserts.get(&index) {
                result.extend(extra.iter().copied());
            }
        }
        result
    }

    /// Summary text recorded for a leaf, if any.
    pub fn summary_for(&self, leaf_uuid: &str) -> Option<&str> {
        self.metadata
            .summaries
            .iter()
            .find(|(leaf, _)| leaf == leaf_uuid)
            .map(|(_, summary)| summary.as_str())
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

fn parse_timestamp_ms(timestamp: &str) -> Option<i64> {
    let parsed = time::OffsetDateTime::parse(
        timestamp.trim(),
        &time::format_description::well_known::Rfc3339,
    )
    .ok()?;
    parsed
        .unix_timestamp_nanos()
        .div_euclid(1_000_000)
        .try_into()
        .ok()
}

// ---------------------------------------------------------------------------
// Bounded head/tail scan — the legacy `session list` read path
// ---------------------------------------------------------------------------

/// Legacy `SKIP_FIRST_PROMPT_PATTERN`: skip anything that starts with a
/// lowercase XML-like tag (IDE context, hook output, task notifications) or a
/// synthetic `[Request interrupted by user …]` marker.
pub(crate) fn starts_with_skippable_marker(text: &str) -> bool {
    let trimmed = text.trim_start();
    if let Some(rest) = trimmed.strip_prefix('[') {
        return rest
            .split_once(']')
            .is_some_and(|(head, _)| head.starts_with("Request interrupted by user"));
    }
    let Some(rest) = trimmed.strip_prefix('<') else {
        return false;
    };
    let mut chars = rest.chars();
    match chars.next() {
        Some(first) if first.is_ascii_lowercase() => {}
        _ => return false,
    }
    for character in chars {
        match character {
            '>' | ' ' | '\t' => return true,
            c if c.is_ascii_alphanumeric() || c == '_' || c == '-' => continue,
            _ => return false,
        }
    }
    false
}

/// Legacy `unescapeJsonString`: only the escapes that appear inside a JSON
/// string value. A malformed tail is returned verbatim, matching the legacy
/// `catch { return raw }`.
fn unescape_json_string(raw: &str) -> String {
    if !raw.contains('\\') {
        return raw.to_owned();
    }
    let mut output = String::with_capacity(raw.len());
    let mut escaped = false;
    for character in raw.chars() {
        if escaped {
            let resolved = match character {
                'n' => Some('\n'),
                't' => Some('\t'),
                'r' => Some('\r'),
                'b' => Some('\u{8}'),
                'f' => Some('\u{c}'),
                '"' => Some('"'),
                '\\' => Some('\\'),
                '/' => Some('/'),
                _ => None,
            };
            match resolved {
                Some(character) => output.push(character),
                // \uXXXX needs four more hex digits; a truncated escape keeps
                // the backslash so the caller still sees the raw bytes.
                None => {
                    output.push('\\');
                    output.push(character);
                }
            }
            escaped = false;
            continue;
        }
        if character == '\\' {
            escaped = true;
            continue;
        }
        output.push(character);
    }
    if escaped {
        output.push('\\');
    }
    output
}

/// Value of the *first* `"key":"value"` or `"key": "value"` in `text`.
///
/// Legacy `extractJsonStringField` (`src/utils/sessionStoragePortable.ts:53`):
/// a byte scan rather than a JSON parse, so it still works when the 64 KiB
/// window truncates the line. An occurrence whose value never closes is not a
/// match, so a truncated tail yields `None` instead of half a value.
pub fn extract_json_string_field(text: &str, key: &str) -> Option<String> {
    let bytes = text.as_bytes();
    // Legacy probes each pattern once, at its first occurrence: an occurrence
    // whose value was truncated by the read window ends that pattern's search
    // rather than falling through to a later match.
    for pattern in value_patterns(key) {
        let Some(offset) = text.find(&pattern) else {
            continue;
        };
        let value_start = offset + pattern.len();
        if let Some(end) = scan_value_end(bytes, value_start) {
            return Some(unescape_json_string(slice_str(text, value_start..end)));
        }
    }
    None
}

/// Value of the *last* occurrence, for fields the CLI appends and re-appends
/// (`customTitle`, `tag`, `lastPrompt`, `summary`, `gitBranch`). Mirrors legacy
/// `extractLastJsonStringField`, which likewise ignores a trailing value that
/// was cut off by the read window.
pub fn extract_last_json_string_field(text: &str, key: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut last: Option<String> = None;
    for pattern in value_patterns(key) {
        let mut from = 0usize;
        while let Some(offset) = find_at(text, &pattern, from) {
            let value_start = offset + pattern.len();
            match scan_value_end(bytes, value_start) {
                Some(end) => {
                    last = Some(unescape_json_string(slice_str(text, value_start..end)));
                    from = end + 1;
                }
                // Truncated value: legacy stops scanning this pattern here.
                None => break,
            }
        }
    }
    last
}

/// The two key patterns legacy probes, in its order: compact JSON first, then
/// the space variant a hand-edited or prettified writer would produce.
fn value_patterns(key: &str) -> [String; 2] {
    [format!("\"{key}\":\""), format!("\"{key}\": \"")]
}

/// Index of the closing quote of a value that starts at `from`, skipping
/// `\"`-style escape pairs. `None` when the value is unterminated.
fn scan_value_end(bytes: &[u8], from: usize) -> Option<usize> {
    let mut index = from;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            b'"' => return Some(index),
            _ => index += 1,
        }
    }
    None
}

/// Byte-indexed `find`, so a search loop can resume after a match without
/// re-scanning the prefix. Returns `None` when `from` is out of range.
fn find_at(text: &str, needle: &str, from: usize) -> Option<usize> {
    let tail = text.get(from..)?;
    tail.find(needle).map(|offset| from + offset)
}

/// Byte-range slice that is guaranteed to be on a UTF-8 boundary for the
/// ASCII-delimited value regions this module scans.
fn slice_str(text: &str, range: std::ops::Range<usize>) -> &str {
    let end = range.end.min(text.len());
    let start = range.start.min(end);
    match text.get(start..end) {
        Some(found) => found,
        // A boundary landed inside a multi-byte character (only possible when
        // an escape pair skipped across it). Fall back to the widest valid
        // prefix instead of panicking on a foreign transcript.
        None => {
            let mut shrink = end;
            while shrink > start && !text.is_char_boundary(shrink) {
                shrink -= 1;
            }
            text.get(start..shrink).unwrap_or("")
        }
    }
}

/// Like [`extract_json_string_field`] but tolerates a closing quote that never
/// arrived: returns the first `max_len` characters of the value. Retained for
/// callers that explicitly read a JSON string prefix.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn extract_json_string_field_prefix(text: &str, key: &str, max_len: usize) -> String {
    let quoted_key = format!("\"{key}\"");
    for pattern in [format!("{quoted_key}:\""), format!("{quoted_key}: \"")] {
        let Some(index) = text.find(&pattern) else {
            continue;
        };
        let value_start = index + pattern.len();
        let bytes = text.as_bytes();
        let mut cursor = value_start;
        let mut collected = 0usize;
        while cursor < bytes.len() && collected < max_len {
            match bytes[cursor] {
                // An escape pair counts as one character, exactly as legacy does.
                b'\\' => {
                    cursor += 2;
                    collected += 1;
                }
                b'"' => break,
                _ => {
                    cursor += 1;
                    collected += 1;
                }
            }
        }
        return slice_str(text, value_start..cursor.min(bytes.len()))
            .replace("\\n", " ")
            .replace("\\t", " ")
            .trim()
            .to_owned();
    }
    String::new()
}

/// First meaningful user prompt in a JSONL chunk, with the legacy skip rules:
/// tool results, `isMeta`, `isCompactSummary`, built-in slash commands (kept as
/// a fallback), `<bash-input>` (formatted with `!`), and skippable XML markers.
/// Truncated to 200 characters with an ellipsis.
///
/// `built_in_commands` is the legacy `builtInCommandNames()` set: a bare
/// built-in command says nothing about the session, while a custom command with
/// arguments is kept verbatim (`/review fix the parser`).
pub fn extract_first_prompt_from_head(
    head: &str,
    built_in_commands: &impl std::ops::Fn(&str) -> bool,
) -> String {
    let mut command_fallback = None;
    for line in strip_document_bom(head).lines() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if value["type"] != "user" || value["isMeta"] == true || value["isCompactSummary"] == true {
            continue;
        }
        let content = value
            .get("message")
            .and_then(|message| message.get("content"))
            .or_else(|| value.get("content"));
        if content_has_tool_result(content) {
            continue;
        }
        if let Some(prompt) = listed_user_prompt(
            content_text_blocks(content),
            built_in_commands,
            false,
            &mut command_fallback,
        ) {
            return prompt;
        }
    }
    command_fallback.unwrap_or_default()
}

pub(crate) fn listed_user_prompt(
    parts: Vec<&str>,
    built_in_commands: &impl Fn(&str) -> bool,
    keep_tick: bool,
    command_fallback: &mut Option<String>,
) -> Option<String> {
    let visible = visible_prompt_blocks(parts);
    let first = visible
        .iter()
        .map(|part| part.trim())
        .find(|part| !part.is_empty())?;
    let is_command = first.starts_with("<command-name>") || first.starts_with("<command-message>");
    let is_bash = first.starts_with("<bash-input>");
    if is_command || is_bash {
        let text = visible.concat().replace('\n', " ");
        let text = text.trim();
        if is_command && let Some(name) = extract_tag(text, "command-name") {
            let bare = name.trim_start_matches('/');
            let args = extract_tag(text, "command-args").unwrap_or_default();
            let args = args.trim();
            if !bare.is_empty() && !args.is_empty() && !built_in_commands(bare) {
                return Some(format!("{name} {args}"));
            }
            command_fallback.get_or_insert(name);
        } else if is_bash
            && let Some(input) = text
                .strip_prefix("<bash-input>")
                .and_then(|s| s.strip_suffix("</bash-input>"))
        {
            return Some(format!("! {}", input.trim()));
        }
        return None;
    }
    if keep_tick && first.starts_with("<tick>") {
        return Some(first.to_owned());
    }
    if starts_with_skippable_marker(first) {
        return None;
    }
    // A plain prompt keeps its text but not its line breaks: the one-line
    // session summary flattens them the same way the command branch does.
    let first = first.replace(['\n', '\r'], " ");
    if let Some((cut, _)) = first.char_indices().nth(200) {
        return Some(format!("{}…", first[..cut].trim()));
    }
    Some(first)
}

/// Legacy `extractTag` for the plain, non-nested case the transcript markers
/// actually use (`<command-name>…</command-name>`, `<bash-input>…</bash-input>`).
pub fn extract_tag(text: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}");
    let start = text.find(&open)?;
    let after_open = &text[start + open.len()..];
    // Attributes are allowed on the open tag; the body starts after its '>'.
    let relative = after_open.find('>')?;
    let body_start = start + open.len() + relative + 1;
    let end = text[body_start..].find(&format!("</{tag}>"))?;
    Some(text[body_start..body_start + end].to_owned())
}

/// Legacy `parseSessionInfoFromLite` tag extraction
/// (`src/utils/listSessionsImpl.ts:132-135`): the last `{"type":"tag"` line in
/// the tail window, then its `tag` field.
///
/// The line-type scope matters: an unscoped `extract_last_json_string_field`
/// would also match a `"tag"` key inside a `tool_use` input (a git/Docker
/// tag), which legacy deliberately ignores — the probe case
/// `{"type":"assistant",…,"input":{"tag":"docker"}}` must not win over a real
/// `{"type":"tag","tag":"release-1"}` line. An empty `tag` is falsy (`||`),
/// so it yields `None` rather than a blank tag.
pub(crate) fn extract_session_tag(tail: &str) -> Option<String> {
    let line = tail
        .lines()
        .rev()
        .find(|line| line.starts_with("{\"type\":\"tag\""))?;
    extract_last_json_string_field(line, "tag").filter(non_empty)
}

/// Read exactly the first and last [`LITE_READ_BUF_SIZE`] bytes of a transcript.
///
/// Small files return the same text for both (`tail == head`), matching legacy
/// `readHeadAndTail`. A missing or unreadable file yields two empty strings so
/// the caller lists the session with no metadata rather than failing the whole
/// listing.
pub fn read_head_and_tail(path: &Path) -> Result<(String, String)> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((String::new(), String::new()));
        }
        Err(error) => {
            return Err(error).with_context(|| format!("could not open {}", path.display()));
        }
    };
    let size = file
        .metadata()
        .with_context(|| format!("could not stat {}", path.display()))?
        .len();
    if size == 0 {
        return Ok((String::new(), String::new()));
    }
    let mut reader = std::io::BufReader::new(file);
    let head = read_window(&mut reader, 0, size)
        .with_context(|| format!("could not read head of {}", path.display()))?;
    if size <= LITE_READ_BUF_SIZE {
        return Ok((head.clone(), head));
    }
    let tail = read_window(&mut reader, size - LITE_READ_BUF_SIZE, size)
        .with_context(|| format!("could not read tail of {}", path.display()))?;
    Ok((head, tail))
}

/// Legacy `readSessionLite` (`src/utils/sessionStoragePortable.ts:256-282`):
/// stat the file and read the same head/tail window `readLiteMetadata` uses,
/// returning `None` on **any** error.
///
/// The empty-head rule is the one that matters for the resume list: a missing
/// file, a directory, an unreadable file and a zero-byte file all yield
/// `None`, so a truncated copy of a session cannot shadow a readable one in a
/// sibling project directory. `read_head_and_tail` already reports the missing
/// and unreadable cases as an empty window rather than an error; this function
/// turns that into the legacy `null`.
pub fn read_session_lite(path: &Path) -> Option<LiteSessionFile> {
    let metadata = fs::metadata(path).ok()?;
    let (head, tail) = read_head_and_tail(path).ok()?;
    if head.is_empty() {
        return None;
    }
    Some(LiteSessionFile {
        mtime: stat_millis(metadata.modified()).unwrap_or(0),
        size: metadata.len(),
        head,
        tail,
    })
}

/// Read `min(LITE_READ_BUF_SIZE, size - offset)` bytes at `offset`, lossily
/// decoded the way legacy's `buf.toString('utf8', …)` does — a window that
/// starts mid-character yields U+FFFD rather than an error.
fn read_window<R>(reader: &mut R, offset: u64, size: u64) -> std::io::Result<String>
where
    R: std::io::Read + std::io::Seek,
{
    std::io::Seek::seek(reader, std::io::SeekFrom::Start(offset))?;
    let want = LITE_READ_BUF_SIZE.min(size - offset) as usize;
    let mut buffer = vec![0u8; want];
    let mut filled = 0usize;
    while filled < want {
        match reader.read(&mut buffer[filled..])? {
            0 => break,
            read => filled += read,
        }
    }
    buffer.truncate(filled);
    Ok(String::from_utf8_lossy(&buffer).into_owned())
}

/// Recover the `session list` metadata of one legacy transcript from a bounded
/// head+tail scan — 128 KiB of I/O regardless of file size.
///
/// Field precedence is legacy's: `lastPrompt` (tail) beats the head prompt scan,
/// a user `customTitle` beats an `aiTitle`, and the tail's last occurrence wins
/// for appended fields.
pub fn read_lite_metadata(
    path: &Path,
    built_in_commands: &impl Fn(&str) -> bool,
) -> Result<LiteSessionMetadata> {
    let (head, tail) = read_head_and_tail(path)?;
    Ok(lite_metadata_from_window(&head, &tail, built_in_commands))
}

/// Whether `session list` / `--continue` would offer this transcript.
///
/// Legacy `enrichLog` (`src/utils/sessionStorage.ts:5069`) reads the head
/// window and returns `null` for a sidechain transcript or a teammate session,
/// so the resume picker skips it and `--continue` takes the next candidate.
/// Only the two filtered fields are recovered here — the rest of the lite
/// metadata is not needed to make that decision.
///
/// An empty or unreadable head leaves the transcript listable, exactly like
/// legacy, where `readLiteMetadata` returns `{ firstPrompt: '', isSidechain:
/// false }` and `enrichLog` keeps the log. I/O errors are therefore reported
/// as `Ok(true)` rather than failing the whole listing.
pub fn legacy_transcript_is_listable(path: &Path) -> Result<bool> {
    let head = match read_head_and_tail(path) {
        Ok((head, _tail)) => head,
        Err(_) => return Ok(true),
    };
    let metadata = LiteSessionMetadata {
        is_sidechain: head_is_sidechain(&head),
        team_name: extract_json_string_field(&head, "teamName"),
        ..LiteSessionMetadata::default()
    };
    Ok(!metadata.is_filtered_from_resume())
}

/// The first file in `files` that the legacy resume list would offer.
///
/// [`discover_project`] returns files newest-first and legacy `--continue`
/// takes the first *enriched* log, so a sidechain transcript or teammate
/// session at the top of the list is skipped rather than resumed.
pub fn first_listable_session(files: Vec<LegacySessionFile>) -> Option<LegacySessionFile> {
    files
        .into_iter()
        .find(|file| legacy_transcript_is_listable(&file.path).unwrap_or(true))
}

/// Legacy `readLiteMetadata` sidechain probe: the literal `isSidechain:true`
/// bytes on the **first line** of the head window, in either the compact or
/// the spaced spelling.
///
/// `listSessionsImpl.ts:86-94` is explicit about the first line. Scanning the
/// whole 64 KiB window would misclassify an ordinary session that later
/// appended a subagent's sidechain entry: the picker would hide it and
/// `--continue` would skip it, even though its first line is the main user
/// turn.
pub(crate) fn head_is_sidechain(head: &str) -> bool {
    let first_line = head.split('\n').next().unwrap_or(head);
    first_line.contains("\"isSidechain\":true") || first_line.contains("\"isSidechain\": true")
}

/// [`read_lite_metadata`] without the I/O, so the precedence rules are testable
/// on a synthetic window.
pub fn lite_metadata_from_window(
    head: &str,
    tail: &str,
    built_in_commands: &impl Fn(&str) -> bool,
) -> LiteSessionMetadata {
    let is_sidechain = head_is_sidechain(head);
    // Legacy joins the first-prompt sources with `||`, so both `undefined` and
    // `''` are falsy and the next source is tried. `non_empty` keeps that
    // behaviour instead of letting a zero-length `lastPrompt` clear the chain.
    let first_prompt = extract_last_json_string_field(tail, "lastPrompt")
        .filter(non_empty)
        .unwrap_or_else(|| extract_first_prompt_from_head(head, built_in_commands));
    // The title chain is joined with `??`, not `||`: an empty `customTitle` the
    // SDK wrote to *clear* a title still beats falling back to an AI title, so
    // the first present value wins even when it is zero-length.
    let custom_title = [
        extract_last_json_string_field(tail, "customTitle"),
        extract_last_json_string_field(head, "customTitle"),
        extract_last_json_string_field(tail, "aiTitle"),
        extract_last_json_string_field(head, "aiTitle"),
    ]
    .into_iter()
    .flatten()
    .next();
    let pr_number = extract_last_json_string_field(tail, "prNumber")
        .and_then(|value| value.parse::<i64>().ok())
        .or_else(|| {
            // `prNumber` is a JSON number, so the string scan above can miss it.
            let marker = tail.rfind("\"prNumber\":")?;
            let after = &tail[marker + "\"prNumber\":".len()..];
            let digits: String = after
                .chars()
                .take_while(|character| character.is_ascii_digit())
                .collect();
            digits.parse::<i64>().ok().filter(|value| *value > 0)
        });
    LiteSessionMetadata {
        first_prompt,
        git_branch: extract_last_json_string_field(tail, "gitBranch")
            .or_else(|| extract_json_string_field(head, "gitBranch")),
        is_sidechain,
        project_path: extract_json_string_field(head, "cwd"),
        team_name: extract_json_string_field(head, "teamName"),
        custom_title,
        summary: extract_last_json_string_field(tail, "summary"),
        tag: extract_session_tag(tail),
        agent_setting: extract_json_string_field(head, "agentSetting"),
        pr_number,
        pr_url: extract_last_json_string_field(tail, "prUrl"),
        pr_repository: extract_last_json_string_field(tail, "prRepository"),
        // Legacy parses the FIRST `timestamp` in the head with `Date.parse`
        // (`listSessionsImpl.ts:106-111`). `timestamp` fields are appended
        // JSON strings, never numbers, so the first-occurrence scan matches.
        created_at: extract_json_string_field(head, "timestamp")
            .and_then(|value| parse_iso_timestamp_ms(&value)),
    }
}

/// Nonnegative epoch milliseconds for the session list's `createdAt` field.
/// Invalid and pre-epoch timestamps cannot populate that field.
pub(crate) fn parse_iso_timestamp_ms(value: &str) -> Option<u64> {
    parse_timestamp_ms(value)?.try_into().ok()
}

/// JS truthiness for a scanned string: `""` is falsy, so a legacy `||` chain
/// falls through it to the next source.
fn non_empty(value: &String) -> bool {
    !value.is_empty()
}

/// Legacy `deduplicateLogsBySessionId`: keep one candidate per session id, the
/// one with the newest modification time.
///
/// An equal modification time is broken by the lexicographically greater path,
/// not by discovery order: `read_dir` order is filesystem-dependent, so
/// "newest" alone made a copied session id resolve to a different project
/// directory across runs. The path tie-break gives the same winner regardless
/// of input order and matches the descending-path tie-break the SDK listing
/// uses.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn deduplicate_by_session_id(files: Vec<LegacySessionFile>) -> Vec<LegacySessionFile> {
    let mut by_id: HashMap<String, LegacySessionFile> = HashMap::new();
    for file in files {
        match by_id.get_mut(&file.session_id) {
            Some(existing) => {
                let replace = match file.modified_ms.cmp(&existing.modified_ms) {
                    std::cmp::Ordering::Greater => true,
                    std::cmp::Ordering::Equal => file.path > existing.path,
                    std::cmp::Ordering::Less => false,
                };
                if replace {
                    *existing = file;
                }
            }
            None => {
                by_id.insert(file.session_id.clone(), file);
            }
        }
    }
    let mut kept: Vec<LegacySessionFile> = by_id.into_values().collect();
    // Legacy `deduplicateLogsBySessionId` ends with the full `sortLogs` order.
    sort_session_files(&mut kept);
    kept
}

/// Legacy `sortLogs` (`src/types/logs.ts:319-329`): modified newest first,
/// then created newest first. `created` is the file's birth time
/// (`getSessionFilesWithMtime`, `src/utils/sessionStorage.ts:4605`); a
/// filesystem that reports no birth time compares as epoch zero, which is the
/// legacy `birthtime` 0 case.
///
/// A fully equal timestamp pair is broken by the descending path so the order
/// does not depend on `read_dir` iteration order. Legacy's stable sort left
/// such entries in discovery order; making the tie explicit keeps repeated
/// scans and the dedup above reproducible.
pub fn sort_session_files(files: &mut [LegacySessionFile]) {
    files.sort_by(|left, right| {
        right
            .modified_ms
            .cmp(&left.modified_ms)
            .then_with(|| {
                right
                    .created_ms
                    .unwrap_or(0)
                    .cmp(&left.created_ms.unwrap_or(0))
            })
            .then_with(|| right.path.cmp(&left.path))
    });
}

/// Legacy `stat` timestamps as milliseconds (`getSessionFilesWithMtime`,
/// `src/utils/sessionStorage.ts:4604-4605`): `modified` is `mtime` and
/// `created` is `birthtime`. A clock the filesystem cannot report yields none
/// rather than a fabricated value.
pub(crate) fn stat_millis(time: std::io::Result<std::time::SystemTime>) -> Option<u64> {
    time.ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as u64)
}

// ---------------------------------------------------------------------------
// Unresolved tool-use lookup (the legacy `findUnresolvedToolUse`)
// ---------------------------------------------------------------------------

/// The assistant entry that issued `tool_use_id` and never received a result.
///
/// Legacy `findUnresolvedToolUse` scans the post-rewrite message map for the
/// matching `tool_use` block and bails out if any later message carries a
/// `tool_result` for it. Resume uses this to decide whether the transcript ends
/// mid-tool-call, so the answer must survive a quarantined line elsewhere in the
/// file rather than fail the whole lookup — and must see exactly the surviving
/// chain (compact-pruned and snip-removed entries are gone, like legacy).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn find_unresolved_tool_use<'a>(
    transcript: &'a LegacyTranscript,
    tool_use_id: &str,
) -> Option<&'a TranscriptEntry> {
    let view = transcript.chain_view();
    let mut candidate: Option<&TranscriptEntry> = None;
    for &index in &view.live {
        let entry = &transcript.entries[index];
        match entry.kind {
            EntryKind::Assistant => {
                if candidate.is_none()
                    && entry.blocks.iter().any(|block| {
                        matches!(block, TranscriptBlock::ToolUse { id, .. } if id == tool_use_id)
                    })
                {
                    candidate = Some(entry);
                }
            }
            EntryKind::User => {
                if entry.blocks.iter().any(|block| block.tool_result_id() == Some(tool_use_id)) {
                    return None;
                }
            }
            _ => {}
        }
    }
    candidate
}

/// Legacy `countVisibleMessages`: turns a user/assistant entry counts as a
/// visible conversation turn. System, attachment and progress entries never do,
/// and neither does a user entry that is only a tool result or is flagged meta.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn count_visible_messages(entries: &[TranscriptEntry]) -> usize {
    entries
        .iter()
        .filter(|entry| entry.has_visible_user_content() || entry.has_visible_assistant_content())
        .count()
}

/// Legacy `removeExtraFields`: strip the transcript-only link fields
/// (`parentUuid`, `isSidechain`) from each serialized message.
///
/// The entry's `raw` document is the value that is returned, so it is stripped
/// in place and moved out; the previous form cloned the whole `Value` and then
/// cloned the object out of it a second time, which for a resumed or imported
/// session is one full extra copy of every entry.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn remove_extra_fields(entries: &[TranscriptEntry]) -> Vec<Value> {
    entries
        .iter()
        .filter_map(|entry| {
            let mut value = entry.raw.clone();
            {
                let object = value.as_object_mut()?;
                object.remove("parentUuid");
                object.remove("isSidechain");
            }
            Some(value)
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Write path (Rust-native JSONL only)
// ---------------------------------------------------------------------------

/// One entry on the append path: kind, the fields that must appear, and the
/// chain link. This is deliberately *not* the parsed read model — a writer
/// should not be able to invent a `parentUuid` that outvoted a real chain, and
/// it must not be able to point a new Rust session file at the legacy store.
#[derive(Clone, Debug)]
pub struct TranscriptWrite {
    pub kind: EntryKind,
    pub uuid: String,
    pub parent_uuid: Option<String>,
    pub fields: Vec<(String, Value)>,
    pub timestamp: String,
}

impl TranscriptWrite {
    pub fn new(kind: EntryKind, uuid: impl Into<String>, timestamp: impl Into<String>) -> Self {
        Self {
            kind,
            uuid: uuid.into(),
            parent_uuid: None,
            fields: Vec::new(),
            timestamp: timestamp.into(),
        }
    }

    pub fn parent(mut self, parent_uuid: impl Into<String>) -> Self {
        self.parent_uuid = Some(parent_uuid.into());
        self
    }

    pub fn field(mut self, name: impl Into<String>, value: Value) -> Self {
        self.fields.push((name.into(), value));
        self
    }

    /// Serialize one JSONL line in legacy key order: `parentUuid` first, then
    /// `uuid`, then `timestamp`, then the entry's own fields, then `type`.
    ///
    /// The order is load-bearing, not cosmetic. Legacy `walkChainBeforeParse`
    /// (`src/utils/sessionStorage.ts:3352`) classifies a line as a transcript
    /// message by matching the literal bytes `{"parentUuid":` at offset 0, and
    /// finds the top-level uuid by requiring `","timestamp":"` to follow it. A
    /// writer that sorted keys would produce files its own reader treats as
    /// metadata, silently losing the chain — so the line is assembled as text
    /// instead of through a sorted map.
    ///
    /// `Err` on a field name that would collide with a reserved key or repeat
    /// within one entry, because a JSON object with duplicate keys parses
    /// last-write-wins and would quietly drop data.
    pub fn to_line(&self) -> Result<String> {
        let mut parts: Vec<(String, String)> = Vec::with_capacity(self.fields.len() + 4);
        parts.push((
            "parentUuid".to_owned(),
            match &self.parent_uuid {
                Some(parent) => crate::json::to_string_js(parent)?,
                None => "null".to_owned(),
            },
        ));
        parts.push(("uuid".to_owned(), crate::json::to_string_js(&self.uuid)?));
        parts.push((
            "timestamp".to_owned(),
            crate::json::to_string_js(&self.timestamp)?,
        ));
        for (name, value) in &self.fields {
            parts.push((name.clone(), crate::json::to_string_js(value)?));
        }
        parts.push((
            "type".to_owned(),
            crate::json::to_string_js(self.kind.as_legacy())?,
        ));
        let mut names: HashSet<&str> = HashSet::new();
        for (name, _) in &parts {
            if !names.insert(name.as_str()) {
                bail!(
                    "transcript entry {} repeats the field {name}, which would be silently dropped",
                    self.uuid
                );
            }
        }
        let line = parts
            .iter()
            .map(|(name, value)| format!("{}:{}", quote_json(name), value))
            .collect::<Vec<_>>()
            .join(",");
        Ok(format!("{{{line}}}"))
    }
}

/// JSON-string-encode a bare key.
fn quote_json(name: &str) -> String {
    crate::json::to_string_js(name).unwrap_or_else(|_| format!("\"{name}\""))
}

/// Append one entry to a Rust-owned JSONL transcript.
///
/// * The destination must be inside `native_root` (the Rust `~/.codeness` data
///   directory). A legacy `~/.doge` path is rejected, so the write path can
///   never mutate the read-only legacy store.
/// * The parent directory is created on demand (legacy `appendToFile` does the
///   same after an ENOENT).
/// * The line is written with `O_APPEND` in a single write, so concurrent
///   appenders cannot interleave partial lines on the platforms that guarantee
///   atomic appends below PIPE_BUF and cannot corrupt each other's lines.
/// * A torn final line is repaired before the append: an append-only transcript
///   is only parseable when every record ends with `\n`, and repairing is a
///   newline insert — never a rewrite of an existing byte.
pub fn append_entry(native_root: &Path, path: &Path, entry: &TranscriptWrite) -> Result<()> {
    let line = format!("{}\n", entry.to_line()?);
    append_line(native_root, path, line.as_bytes())
}

/// Append raw bytes for one already-serialized line, with the same safety
/// contract as [`append_entry`].
pub fn append_line(native_root: &Path, path: &Path, line: &[u8]) -> Result<()> {
    if !line.ends_with(b"\n") {
        bail!("transcript line must end with a newline");
    }
    validate_encoded_transcript_line(line)?;
    ensure_under_native_root(native_root, path)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| {
            format!("could not create transcript directory {}", parent.display())
        })?;
    }
    let mut options = fs::OpenOptions::new();
    // `create` is required: legacy `appendToFile` retries after an ENOENT by
    // mkdir-ing the parent and appending again, so the first message to a
    // session creates the transcript rather than failing.
    options.append(true).write(true).create(true);
    // Legacy writes transcript lines with mode 0o600 — a transcript carries
    // conversation content. Windows has no POSIX mode (the single flag there is
    // read-only, not access control), so that step was deleted with the
    // non-Windows targets (round 120).
    // Repair a torn last line first (see the doc comment) so the record just
    // appended cannot be concatenated onto a partial JSON object.
    if path.is_file() && !tail_ends_with_newline(path)? {
        let mut repair = options.open(path).with_context(|| {
            format!(
                "could not open transcript {} for newline repair",
                path.display()
            )
        })?;
        repair
            .write_all(b"\n")
            .with_context(|| format!("could not repair transcript line in {}", path.display()))?;
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("could not append to transcript {}", path.display()))?;
    file.write_all(line)
        .with_context(|| format!("could not append to transcript {}", path.display()))?;
    Ok(())
}

fn tail_ends_with_newline(path: &Path) -> Result<bool> {
    let metadata = fs::metadata(path)
        .with_context(|| format!("could not stat transcript {}", path.display()))?;
    if metadata.len() == 0 {
        return Ok(true);
    }
    let mut file = fs::File::open(path)
        .with_context(|| format!("could not open transcript {}", path.display()))?;
    std::io::Seek::seek(&mut file, std::io::SeekFrom::End(-1))
        .with_context(|| format!("could not seek into transcript {}", path.display()))?;
    let mut byte = [0u8; 1];
    std::io::Read::read_exact(&mut file, &mut byte)
        .with_context(|| format!("could not read transcript {}", path.display()))?;
    Ok(byte[0] == b'\n')
}

/// Reject a record the paired reader would classify as oversized.
///
/// Matching the writer to [`MAX_TRANSCRIPT_LINE_BYTES`] prevents the writer
/// from creating a JSONL file that its own resume reader silently skips. Body
/// builders pass the record without its line ending; append callers pass the
/// encoded line, so the ending is excluded before the check.
fn validate_transcript_record_len(len: usize) -> Result<()> {
    if len > MAX_TRANSCRIPT_LINE_BYTES {
        bail!(
            "transcript record is {len} bytes, above the {MAX_TRANSCRIPT_LINE_BYTES}-byte record limit"
        );
    }
    Ok(())
}

fn validate_encoded_transcript_line(line: &[u8]) -> Result<()> {
    let content_len = if let Some(line) = line.strip_suffix(b"\n") {
        line.strip_suffix(b"\r")
            .map_or(line.len(), |line| line.len())
    } else {
        line.len()
    };
    validate_transcript_record_len(content_len)
}

/// Reject any destination outside the Rust-native root. Legacy transcripts are
/// read-only to this build; the isolation contract says so twice (never read
/// old credentials, never write old state) and the write path enforces it here.
fn ensure_under_native_root(native_root: &Path, path: &Path) -> Result<()> {
    // A missing destination cannot be canonicalized directly. Reject lexical
    // `..` components first, then resolve the longest existing ancestor. That
    // catches a symlink or junction inside the native root whose child has not
    // been created yet; resolving only the root would otherwise validate a
    // lexical path and then let `create_dir_all` follow the link outside.
    if path
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        bail!(
            "refusing to write transcript {} outside the Rust-native directory {}",
            path.display(),
            native_root.display()
        );
    }
    let root =
        canonicalize_allow_missing(native_root).unwrap_or_else(|_| native_root.to_path_buf());
    let target = canonicalize_allow_missing(path).unwrap_or_else(|_| path.to_path_buf());
    if !target.starts_with(&root) {
        bail!(
            "refusing to write transcript {} outside the Rust-native directory {}",
            path.display(),
            root.display()
        );
    }
    if let Ok(legacy) = crate::session::legacy_config_home() {
        let legacy = canonicalize_allow_missing(&legacy).unwrap_or(legacy);
        if target.starts_with(&legacy) {
            bail!(
                "refusing to write into the read-only legacy store {}",
                legacy.display()
            );
        }
    }
    Ok(())
}

/// Canonicalize a path that may not exist yet by resolving its longest existing
/// ancestor and appending the missing components unchanged.
fn canonicalize_allow_missing(path: &Path) -> std::io::Result<PathBuf> {
    if let Ok(resolved) = fs::canonicalize(path) {
        return Ok(resolved);
    }
    let mut cursor = path;
    let mut missing = Vec::new();
    loop {
        match fs::canonicalize(cursor) {
            Ok(mut resolved) => {
                for component in missing.iter().rev() {
                    resolved.push(component);
                }
                return Ok(resolved);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let Some(name) = cursor.file_name() else {
                    return Err(error);
                };
                missing.push(name.to_os_string());
                let Some(parent) = cursor.parent() else {
                    return Err(error);
                };
                cursor = parent;
            }
            Err(error) => return Err(error),
        }
    }
}

// ---------------------------------------------------------------------------
// Read-only discovery
// ---------------------------------------------------------------------------

/// List `*.jsonl` transcripts directly inside a legacy project directory.
/// Missing directories are not an error; nothing is created.
///
/// The stem is returned as `session_id` without requiring the legacy UUID
/// shape, so a hand-named or imported transcript stays visible to
/// `--resume <path>`. Call [`filter_legacy_session_files`] to apply the strict
/// legacy listing rule that `session list` uses.
pub fn discover_project(project_dir: &Path) -> Result<Vec<LegacySessionFile>> {
    let entries = match fs::read_dir(project_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("could not list {}", project_dir.display()));
        }
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) != Some("jsonl") {
            continue;
        }
        let Some(session_id) = path
            .file_stem()
            .and_then(|value| value.to_str())
            .map(ToOwned::to_owned)
        else {
            continue;
        };
        let metadata = fs::metadata(&path).ok();
        files.push(LegacySessionFile {
            path,
            session_id,
            project_dir: project_dir.to_path_buf(),
            modified_ms: metadata
                .as_ref()
                .and_then(|metadata| stat_millis(metadata.modified())),
            created_ms: metadata
                .as_ref()
                .and_then(|metadata| stat_millis(metadata.created())),
            size: metadata.map(|metadata| metadata.len()).unwrap_or(0),
        });
    }
    sort_session_files(&mut files);
    Ok(files)
}

/// Keep only the files legacy would list, i.e. those named `<uuid>.jsonl`.
///
/// Legacy `getSessionFilesWithMtime` (`src/utils/sessionStorage.ts:4593`) runs
/// every stem through `validateUuid` and drops the rest, so the resume picker
/// never offers a stray JSONL a user dropped into the project directory.
pub fn filter_legacy_session_files(files: Vec<LegacySessionFile>) -> Vec<LegacySessionFile> {
    files
        .into_iter()
        .filter(|file| is_legacy_session_file_name(&file.file_name()))
        .collect()
}

impl LegacySessionFile {
    /// File name with extension, used for legacy UUID validation.
    pub fn file_name(&self) -> String {
        self.path
            .file_name()
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

/// List `*.jsonl` transcripts across every project directory under
/// `projects_dir`. Read-only; a missing root yields an empty list.
pub fn discover(projects_dir: &Path) -> Result<Vec<LegacySessionFile>> {
    let mut files = Vec::new();
    for project in project_directories(projects_dir)? {
        files.extend(discover_project(&project)?);
    }
    sort_session_files(&mut files);
    Ok(files)
}

/// The legacy project directories under `projects_dir`, in readdir order.
pub fn project_directories(projects_dir: &Path) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(projects_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("could not list {}", projects_dir.display()));
        }
    };
    let mut directories = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            directories.push(entry.path());
        }
    }
    Ok(directories)
}

/// Legacy `resolveSessionFilePath` without a `dir`: find the transcript for
/// `session_id` in any project directory. Existence is checked by metadata and
/// a zero-byte file is treated as not found, so a truncated copy in one project
/// does not hide a valid copy in a sibling.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn resolve_session_file_path(
    projects_dir: &Path,
    session_id: &str,
) -> Result<Option<LegacySessionFile>> {
    if !is_legacy_uuid(session_id) {
        return Ok(None);
    }
    for project in project_directories(projects_dir)? {
        let candidate = project.join(format!("{session_id}.jsonl"));
        let metadata = match fs::metadata(&candidate) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        if metadata.len() == 0 {
            continue;
        }
        return Ok(Some(LegacySessionFile {
            session_id: session_id.to_owned(),
            project_dir: project,
            path: candidate,
            modified_ms: stat_millis(metadata.modified()),
            created_ms: stat_millis(metadata.created()),
            size: metadata.len(),
        }));
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// Import
// ---------------------------------------------------------------------------

/// Schema version of the migration metadata written by [`import`] and
/// [`convert`]. Bump this when an importer change makes a previously imported
/// session semantically stale: a same-digest re-import then refuses instead of
/// no-oping.
pub const MIGRATION_VERSION: u32 = 1;

/// Stable digest of the source bytes an import consumed. FNV-1a keeps this
/// dependency-free and stable across runs; it is an identity token, not a
/// cryptographic hash, so a collision only means a same-source import no-ops.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn migration_source_digest(bytes: &[u8]) -> String {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// The same digest as [`migration_source_digest`], computed in fixed-size
/// chunks from the source file. Keeps `import` from buffering the whole
/// transcript a second time after [`read_transcript_for_resume`] has already
/// streamed it.
fn migration_source_digest_from_path(path: &Path) -> Result<String> {
    let metadata = fs::metadata(path)
        .with_context(|| format!("could not read legacy JSONL transcript {}", path.display()))?;
    if metadata.len() > MAX_TRANSCRIPT_READ_BYTES {
        bail!(
            "legacy JSONL transcript {} is {} bytes, above the {MAX_TRANSCRIPT_READ_BYTES}-byte read limit; it was not read",
            path.display(),
            metadata.len()
        );
    }
    let mut file = fs::File::open(path)
        .with_context(|| format!("could not read legacy JSONL transcript {}", path.display()))?;
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut buffer = [0u8; 64 * 1024];
    let mut consumed = 0u64;
    loop {
        let read = file.read(&mut buffer).with_context(|| {
            format!("could not read legacy JSONL transcript {}", path.display())
        })?;
        if read == 0 {
            break;
        }
        consumed = consumed.saturating_add(read as u64);
        if consumed > MAX_TRANSCRIPT_READ_BYTES {
            bail!(
                "legacy JSONL transcript {} grew past the {MAX_TRANSCRIPT_READ_BYTES}-byte read limit; reading stopped",
                path.display()
            );
        }
        for byte in &buffer[..read] {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    Ok(format!("{hash:016x}"))
}

/// Import a legacy transcript into a Rust-native [`Session`].
///
/// Read-only with respect to the source. The conversation chain, tool and
/// thinking blocks, and session metadata are preserved; entries Rust cannot
/// represent are recorded in `metadata.migration_warnings` rather than
/// silently dropped.
pub fn import(path: &Path, requested_id: Option<&str>) -> Result<Session> {
    let transcript = read_transcript_for_resume(path)?;
    // Hash the source bytes incrementally as well: the resume reader did not
    // retain the pre-boundary bytes, and a second whole-file buffer just for
    // the identity token would defeat the streaming path on a large transcript.
    let source_digest = migration_source_digest_from_path(path)?;
    if transcript.is_empty() {
        bail!(
            "legacy JSONL transcript {} contains no readable entries",
            path.display()
        );
    }
    let chain = transcript.main_conversation_chain();
    if chain.is_empty() {
        bail!(
            "legacy JSONL transcript {} contains no importable conversation chain",
            path.display()
        );
    }

    let mut warnings: Vec<String> = transcript
        .quarantine
        .iter()
        .map(|entry| {
            format!(
                "legacy JSONL line {} was quarantined and not imported: {}",
                entry.line, entry.reason
            )
        })
        .collect();

    let mut messages = Vec::new();
    let mut rich_history = Vec::new();
    let mut entries = Vec::new();
    let mut dropped_block_types: Vec<String> = Vec::new();

    for index in &chain {
        let entry = &transcript.entries[*index];
        entries.push(entry.clone());
        match &entry.kind {
            EntryKind::User | EntryKind::Assistant => {
                let replay_role = entry.mirror_replay_role()?;
                let (blocks, dropped) = entry.replay_blocks();
                for block_type in dropped {
                    if !dropped_block_types.contains(&block_type) {
                        dropped_block_types.push(block_type);
                    }
                }
                if !blocks.is_empty() {
                    rich_history.push(RichMessage {
                        role: replay_role.to_owned(),
                        content: blocks,
                        // Legacy persists `isMeta` on the transcript line
                        // (`src/utils/sessionStoragePortable.ts:147` skips those
                        // lines when scanning for real turns), so importing a
                        // transcript must PRESERVE it rather than flatten every
                        // turn to non-meta. `Some(false)` never appears in a
                        // legacy file — the key is written only for meta turns —
                        // so a non-meta entry maps to `None` and re-serializes
                        // without the key, byte-identically to its source.
                        is_meta: entry.is_meta.then_some(true),
                    });
                }
                // Injected context and intermediate tool activity have no matching
                // plain conversation turn. Retain them above with their full roles.
                if entry.mirror_format().is_some()
                    && (entry.is_meta || entry.has_tool_use() || entry.has_tool_result()
                        || (entry.text_content().is_empty() && entry.blocks.iter().any(|block| matches!(block, TranscriptBlock::ResponsesReasoning { .. }))))
                {
                    continue;
                }
                let text = entry.text_content();
                if !text.is_empty() {
                    messages.push(Message {
                        role: replay_role.to_owned(),
                        content: text,
                    });
                } else if !entry.carries_replay_state() {
                    warnings.push(format!(
                        "legacy entry {} ({}) had no representable text and was not imported as a message",
                        entry.uuid.as_deref().unwrap_or("(no uuid)"),
                        entry.kind.as_legacy()
                    ));
                }
            }
            EntryKind::System => {
                if entry.is_compact_boundary() {
                    warnings.push(format!(
                        "legacy compact boundary {} was preserved as a transcript entry; the pre-boundary messages it superseded are not replayed",
                        entry.uuid.as_deref().unwrap_or("(no uuid)")
                    ));
                } else {
                    warnings.push(format!(
                        "legacy system entry {} ({}) was not imported as a conversation message",
                        entry.uuid.as_deref().unwrap_or("(no uuid)"),
                        entry.subtype.as_deref().unwrap_or("no subtype")
                    ));
                }
            }
            EntryKind::Attachment => {
                warnings.push(format!(
                    "legacy attachment entry {} was not imported as a conversation message",
                    entry.uuid.as_deref().unwrap_or("(no uuid)")
                ));
            }
            EntryKind::Progress => {}
            EntryKind::ContextCollapseCommit | EntryKind::ContextCollapseSnapshot => {}
            other => {
                warnings.push(format!(
                    "legacy entry type {} was preserved as metadata but has no Rust-native representation",
                    other.as_legacy()
                ));
            }
        }
    }

    if messages.is_empty() {
        bail!(
            "legacy JSONL transcript {} contains no importable user/assistant messages",
            path.display()
        );
    }

    for block_type in dropped_block_types {
        warnings.push(format!(
            "legacy content block type {block_type} has no Rust-native representation and was dropped from the replay history"
        ));
    }

    let id = requested_id
        .or(transcript.metadata.session_id.as_deref())
        .context("legacy JSONL has no sessionId; pass --session-id for import")?;
    validate_session_id(id)?;

    // `LogOption.attributionSnapshots` is a log-level list, not a message: the
    // restore path reads it beside the conversation (`sessionRestore.ts:116`),
    // so it is persisted as session metadata rather than a transcript entry.
    let attribution_snapshots = attribution_snapshots_from_entries(&transcript.entries);

    let mut session = Session::new(
        transcript
            .metadata
            .title()
            .map(ToOwned::to_owned)
            .or_else(|| Some("migrated".to_owned())),
    );
    session.id = id.to_owned();
    session.messages = messages;
    session.rich_history = rich_history;
    // Legacy transcripts have no wire-format field. Only adopt the native
    // provenance when every provider-specific entry on this branch agrees.
    // Older or mixed histories retain the conservative legacy replay policy.
    let mut formats = entries
        .iter()
        .filter(|entry| entry.carries_replay_state())
        .map(TranscriptEntry::mirror_format);
    if let Some(Some(format)) = formats.next()
        && formats.all(|other| other == Some(format))
    {
        session.record_rich_provider(format);
    }
    session.transcript = entries;
    session.metadata.cwd = transcript.metadata.cwd.clone();
    // Legacy `loadFullLog` publishes `mostRecentLeaf.gitBranch` (falling back to
    // `log.gitBranch`, `sessionStorage.ts:3072`), which `/resume`'s branch
    // filter reads. The transcript records it per entry (`:2546`, `:2558`), and
    // `absorb_metadata` already keeps the latest one, so an import must carry
    // it across instead of leaving `SessionMetadata.git_branch` empty.
    session.metadata.git_branch = transcript.metadata.git_branch.clone();
    session.metadata.tag = transcript.metadata.tag.clone();
    // Agent context `loadConversationForResume` hands back for
    // `restoreAgentFromSession` / `computeStandaloneAgentContext`
    // (`conversationRecovery.ts:468-478`, `sessionRestore.ts:175-188`, `:200-242`).
    session.metadata.agent_name = transcript.metadata.agent_name.clone();
    session.metadata.agent_color = transcript.metadata.agent_color.clone();
    session.metadata.agent_setting = transcript.metadata.agent_setting.clone();
    session.metadata.mode = transcript.metadata.mode.clone();
    // Legacy `loadConversationForResume` hands `log.worktreeSession` to
    // `restoreWorktreeForResume` (`conversationRecovery.ts:586`,
    // `sessionRestore.ts:332`), so the import must keep the last
    // `worktree-state` entry (last wins, `sessionStorage.ts:3651`) for the
    // resume mount to apply. `Some(Value::Null)` is an explicit exit.
    session.metadata.worktree_state = transcript.metadata.worktree_state.clone();
    session.metadata.attribution_snapshots = attribution_snapshots;
    session.metadata.context_collapse_commits =
        transcript.metadata.context_collapse_commits.clone();
    session.metadata.context_collapse_snapshot =
        transcript.metadata.context_collapse_snapshot.clone();
    session.metadata.migration_source = Some(path.to_string_lossy().into_owned());
    session.metadata.migration_version = Some(MIGRATION_VERSION);
    session.metadata.migration_source_digest = Some(source_digest);
    session.metadata.migration_warnings = warnings;
    Ok(session)
}

// ---------------------------------------------------------------------------
// Legacy text-only importer (unchanged contract, used by --migrate-session)
// ---------------------------------------------------------------------------

struct Entry {
    line: usize,
    uuid: String,
    parent: Option<String>,
    role: String,
    content: Value,
}

/// Line-oriented, strictly UTF-8 reader for [`convert`].
///
/// The older importer used `fs::read_to_string`, which held the whole
/// transcript (up to the 50 MiB cap) in memory before parsing. This keeps the
/// same strict UTF-8 contract and the same cap, but streams one physical line
/// at a time; the FNV-1a digest is folded over the raw bytes as they are read,
/// so `convert` computes exactly the same source identity as before (BOM
/// included).
///
/// `read_until` bounds a file that is one huge line: the `take` wrapper stops
/// the reader one byte above the cap so the growth check below can fire
/// instead of allocating without limit.
struct StrictTranscriptLines {
    path: PathBuf,
    reader: std::io::BufReader<std::io::Take<fs::File>>,
    digest: u64,
    consumed: u64,
}

impl StrictTranscriptLines {
    fn open(path: &Path) -> Result<Self> {
        // Same 50 MiB gate as the resume reader, checked on the stat size
        // before any bytes are buffered.
        let size = fs::metadata(path)
            .with_context(|| format!("could not read legacy JSONL transcript {}", path.display()))?
            .len();
        if size > MAX_TRANSCRIPT_READ_BYTES {
            bail!(
                "legacy JSONL transcript {} is {size} bytes, above the {MAX_TRANSCRIPT_READ_BYTES}-byte read limit; it was not read",
                path.display()
            );
        }
        let file = fs::File::open(path).with_context(|| {
            format!("could not read legacy JSONL transcript {}", path.display())
        })?;
        Ok(Self {
            path: path.to_path_buf(),
            reader: std::io::BufReader::new(file.take(MAX_TRANSCRIPT_READ_BYTES.saturating_add(1))),
            digest: 0xcbf2_9ce4_8422_2325u64,
            consumed: 0,
        })
    }

    /// Next physical line without its `\n`/`\r\n` ending, decoded strictly.
    ///
    /// Line splitting matches `str::lines`: a `\r` is removed only when it
    /// directly precedes the `\n`, and a final line without a newline is
    /// returned as content. Invalid UTF-8 is an error, exactly like
    /// `fs::read_to_string` (the strict contract `convert` documents).
    fn next_line(&mut self) -> Result<Option<String>> {
        let mut buffer = Vec::new();
        let read = self
            .reader
            .read_until(b'\n', &mut buffer)
            .with_context(|| {
                format!(
                    "could not read legacy JSONL transcript {}",
                    self.path.display()
                )
            })?;
        if read == 0 {
            return Ok(None);
        }
        self.consumed = self.consumed.saturating_add(read as u64);
        if self.consumed > MAX_TRANSCRIPT_READ_BYTES {
            bail!(
                "legacy JSONL transcript {} grew past the {MAX_TRANSCRIPT_READ_BYTES}-byte read limit; reading stopped",
                self.path.display()
            );
        }
        for byte in &buffer {
            self.digest ^= u64::from(*byte);
            self.digest = self.digest.wrapping_mul(0x0000_0100_0000_01b3);
        }
        let mut line = buffer.as_slice();
        if let Some(rest) = line.strip_suffix(b"\n") {
            line = rest;
            if let Some(rest) = line.strip_suffix(b"\r") {
                line = rest;
            }
        }
        let decoded = std::str::from_utf8(line).with_context(|| {
            format!(
                "could not read legacy JSONL transcript {}: stream did not contain valid UTF-8",
                self.path.display()
            )
        })?;
        Ok(Some(decoded.to_owned()))
    }

    fn source_digest(&self) -> String {
        format!("{:016x}", self.digest)
    }
}

pub fn convert(path: &Path, requested_id: Option<&str>) -> Result<Session> {
    let mut lines = StrictTranscriptLines::open(path)?;
    let mut entries = Vec::new();
    let mut by_uuid = HashMap::new();
    let mut session_id: Option<String> = None;
    let mut cwd = None;
    let mut title = None;
    let mut tag = None;
    let mut warnings = Vec::new();
    let mut saw_link = false;
    let mut saw_unlinked = false;
    let mut skipped_chain_parent = HashSet::new();

    let mut line_number = 0usize;
    while let Some(line) = lines.next_line()? {
        line_number += 1;
        // A BOM-prefixed transcript would otherwise abort the whole migration
        // on line 1 ("not valid JSON"); legacy strips the document BOM first,
        // and only from the document's first character.
        let line = if line_number == 1 {
            strip_document_bom(&line)
        } else {
            line.as_str()
        };
        if line.trim().is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(line).with_context(|| {
            format!("legacy JSONL line {line_number} is not valid JSON; migration aborted")
        })?;
        let kind = value.get("type").and_then(Value::as_str).with_context(|| {
            format!("legacy JSONL line {line_number} has no type; migration aborted")
        })?;
        if let Some(id) = value.get("sessionId").and_then(Value::as_str) {
            // Do not merge messages from different sessions into one Rust session.
            if let Some(previous) = &session_id {
                if previous != id {
                    bail!("legacy JSONL line {line_number} belongs to a different sessionId");
                }
            } else {
                session_id = Some(id.to_owned());
            }
        }
        if let Some(value) = value.get("cwd").and_then(Value::as_str) {
            cwd.get_or_insert(value.to_owned());
        }
        match kind {
            "custom-title" => {
                if let Some(value) = value.get("customTitle").and_then(Value::as_str) {
                    title = Some(value.to_owned());
                }
            }
            "tag" => {
                if let Some(value) = value.get("tag").and_then(Value::as_str) {
                    tag = Some(value.to_owned());
                }
            }
            "user" | "assistant" => {
                let content = value
                    .get("message")
                    .and_then(|message| message.get("content"))
                    .or_else(|| value.get("content"))
                    .with_context(|| format!("legacy JSONL line {line_number} has no content"))?;
                let uuid = value.get("uuid").and_then(Value::as_str);
                let parent = value.get("parentUuid").and_then(Value::as_str);
                if parent.is_some() && uuid.is_none() {
                    bail!(
                        "legacy JSONL line {line_number} has parentUuid without uuid; migration aborted"
                    );
                }
                if uuid.is_some() || parent.is_some() {
                    saw_link = true;
                } else {
                    saw_unlinked = true;
                }
                let uuid = uuid
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| format!("unlinked-{line_number}"));
                if by_uuid.insert(uuid.clone(), entries.len()).is_some() {
                    bail!("legacy JSONL line {line_number} has a duplicate uuid {uuid}");
                }
                entries.push(Entry {
                    line: line_number,
                    uuid,
                    parent: parent.map(ToOwned::to_owned),
                    role: kind.to_owned(),
                    content: content.clone(),
                });
            }
            "system" => {
                if let Some(uuid) = value.get("uuid").and_then(Value::as_str) {
                    skipped_chain_parent.insert(uuid.to_owned());
                }
                warnings.push(format!(
                    "legacy JSONL line {line_number} system metadata was not imported as a conversation message"
                ));
            }
            _ => {
                if let Some(uuid) = value.get("uuid").and_then(Value::as_str) {
                    skipped_chain_parent.insert(uuid.to_owned());
                }
                warnings.push(format!(
                    "legacy JSONL line {line_number} ({kind}) was skipped; it has no Rust-native representation"
                ));
            }
        }
    }
    // Folded over every raw byte as it was streamed (BOM included), so
    // `convert` and `import` agree on source identity for the same file.
    let source_digest = lines.source_digest();
    if entries.is_empty() {
        bail!("legacy JSONL transcript contains no importable user/assistant messages");
    }
    // Old, flat JSONL files without UUIDs remain importable. A mixture of
    // linked and unlinked messages is ambiguous, so it is never flattened.
    if saw_link && saw_unlinked {
        bail!("legacy JSONL mixes linked and unlinked messages; migration aborted");
    }
    // Content replacement and file snapshots can change the effective text or
    // file state of an otherwise plain-text-looking chain. Skipping them while
    // reporting a successful migration would silently restore a false history.
    if let Some(record) = warnings.iter().find(|warning| {
        warning.contains("(content-replacement)")
            || warning.contains("(file-history-snapshot)")
            || warning.contains("(compact-boundary)")
    }) {
        bail!("legacy JSONL contains state-changing metadata; migration aborted: {record}");
    }
    let chain = if saw_link {
        let leaf = entries.last().expect("nonempty entries");
        let mut current = Some(leaf.uuid.as_str());
        let mut visited = HashSet::new();
        let mut chain = Vec::new();
        while let Some(uuid) = current {
            if !visited.insert(uuid.to_owned()) {
                bail!("legacy JSONL parentUuid chain contains a cycle at {uuid}");
            }
            if skipped_chain_parent.contains(uuid) {
                bail!(
                    "legacy JSONL parentUuid chain includes unsupported entry {uuid}; migration aborted"
                );
            }
            let index = *by_uuid.get(uuid).with_context(|| {
                format!("legacy JSONL parentUuid chain has a missing ancestor {uuid}")
            })?;
            chain.push(index);
            current = entries[index].parent.as_deref();
        }
        chain.reverse();
        if chain.len() != entries.len() {
            warnings.push(format!(
                "{} conversation message(s) outside the latest parentUuid chain were not imported",
                entries.len() - chain.len()
            ));
        }
        chain
    } else {
        (0..entries.len()).collect()
    };
    let mut messages = Vec::with_capacity(chain.len());
    for index in chain {
        let entry = &entries[index];
        let text = text_content(&entry.content).with_context(|| {
            format!(
                "legacy JSONL line {} contains content Rust cannot represent; migration aborted",
                entry.line
            )
        })?;
        if text.is_empty() {
            bail!(
                "legacy JSONL line {} contains an empty conversation message; migration aborted",
                entry.line
            );
        }
        messages.push(if entry.role == "user" {
            Message::user(&text)
        } else {
            Message::assistant(text)
        });
    }
    let id = requested_id
        .or(session_id.as_deref())
        .context("legacy JSONL has no sessionId; pass --session-id for migration")?;
    validate_session_id(id)?;
    let mut session = Session::new(title.or_else(|| Some("migrated".to_owned())));
    session.id = id.to_owned();
    session.messages = messages;
    session.metadata.cwd = cwd;
    session.metadata.tag = tag;
    session.metadata.migration_source = Some(path.to_string_lossy().into_owned());
    session.metadata.migration_version = Some(MIGRATION_VERSION);
    session.metadata.migration_source_digest = Some(source_digest);
    session.metadata.migration_warnings = warnings;
    Ok(session)
}

fn text_content(content: &Value) -> Option<String> {
    if let Some(text) = content.as_str() {
        return Some(text.to_owned());
    }
    let blocks = content.as_array()?;
    let mut output = String::new();
    for block in blocks {
        if block.get("type").and_then(Value::as_str) != Some("text") {
            return None;
        }
        output.push_str(block.get("text").and_then(Value::as_str)?);
    }
    Some(output)
}

// ---------------------------------------------------------------------------
// Native writer: the user-visible legacy transcript (PROTO-015)
// ---------------------------------------------------------------------------

/// Path of the legacy-shaped transcript for one session:
/// `<config home>/projects/<sanitized-cwd>/<session id>.jsonl`.
///
/// The container and the project-directory rule are legacy's
/// (`getTranscriptPathForSession` / `getProjectDir`,
/// `src/utils/sessionStorage.ts:207-224`, `:482-484`). The config home is
/// resolved by the caller so this function stays pure and testable.
pub fn legacy_transcript_path(config_home: &Path, cwd: &Path, session_id: &str) -> PathBuf {
    crate::session::legacy_project_dir(config_home, cwd).join(format!("{session_id}.jsonl"))
}

/// Render one [`ContentBlock`] back to the API block shape legacy stores in
/// `message.content`.
fn legacy_block_json(block: &ContentBlock) -> Value {
    match block {
        ContentBlock::ResponsesReasoning(item) => item.storage_value(),
        ContentBlock::Text(text) => json!({"type": "text", "text": text}),
        ContentBlock::Image(url) => {
            if url.starts_with("data:") {
                let (meta, data) = url
                    .split_once(',')
                    .map(|(meta, data)| (meta, data))
                    .unwrap_or(("", url.as_str()));
                let media_type = meta
                    .trim_start_matches("data:")
                    .split(';')
                    .next()
                    .unwrap_or("image/png");
                json!({"type": "image", "source": {
                    "type": "base64", "media_type": media_type, "data": data
                }})
            } else {
                json!({"type": "image", "source": {"type": "url", "url": url}})
            }
        }
        ContentBlock::Document { media_type, data } => json!({
            "type": "document",
            "source": {"type": "base64", "media_type": media_type, "data": data}
        }),
        ContentBlock::ToolUse(call) => json!({
            "type": "tool_use", "id": call.id, "name": call.name, "input": call.input
        }),
        ContentBlock::ToolResult(result) => result.anthropic_block(),
        // A `tool_reference` result is legacy's second spelling of a
        // tool_result; the transcript keeps it as a result carrying the loaded
        // names so a legacy reader can still pair it with its `tool_use`.
        ContentBlock::ToolReferences { id, names } => json!({
            "tool_use_id": id,
            "type": "tool_result",
            "content": names.iter().map(|name| json!({"type":"tool_reference","tool_name":name})).collect::<Vec<_>>()
        }),
        ContentBlock::InstructionAttachment { path, content } => json!({
            "type": "text",
            "text": crate::instruction_context::reminder(path, content)
        }),
        ContentBlock::Reasoning(text) => json!({"type": "thinking", "thinking": text}),
        ContentBlock::Thinking {
            thinking,
            signature,
        } => json!({"type": "thinking", "thinking": thinking, "signature": signature}),
        ContentBlock::RedactedThinking { data } => {
            json!({"type": "redacted_thinking", "data": data})
        }
    }
}

#[cfg(test)]
mod responses_native_roundtrip_tests {
    use super::*;

    fn system_role_session(system_text: &str) -> Session {
        let mut item = crate::api::ResponsesReasoningItem::received(&json!({
            "type":"reasoning", "id":"rs-system-role", "summary":[],
            "encrypted_content":"opaque-system-role-canary"
        })).unwrap();
        let source = crate::api::ResponsesReasoningSource::new(
            &reqwest::Url::parse("http://127.0.0.1:9/v1/responses").unwrap(), "fixture"
        ).unwrap();
        item.bind_received(&source).unwrap();
        let mut session = Session::new(None);
        session.record_rich_provider(crate::provider_types::ApiFormat::OpenaiResponses);
        session.messages = vec![Message::system(system_text.into()), Message::user(system_text), Message::assistant("done".into())];
        session.rich_history = vec![
            RichMessage { role:"system".into(), content:vec![ContentBlock::Text(system_text.into())], is_meta:None },
            RichMessage::user(system_text),
            RichMessage { role:"assistant".into(), content:vec![
                ContentBlock::ResponsesReasoning(item),
                ContentBlock::ToolUse(ToolCall { id:"system-role-read".into(), name:"Read".into(), input:json!({"file_path":"controlled.txt"}) })
            ], is_meta:None },
            RichMessage::tool_results([ToolResult::sent("system-role-read", "actual-read-marker", false)]),
            RichMessage { role:"assistant".into(), content:vec![ContentBlock::Text("done".into())], is_meta:None },
        ];
        session
    }

    #[test]
    fn native_jsonl_system_role_stamp_survives_disk_import_and_checked_resume() {
        let directory = crate::test_support::tempdir();
        let original = system_role_session("identical system and user text");
        let path = write_legacy_transcript(directory.path(), &original).unwrap();
        let before = fs::read(&path).unwrap();
        let rows: Vec<Value> = std::str::from_utf8(&before).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(rows.iter().filter(|row| row.get("codenessRole").is_some()).count(), 1);
        let stamped = rows.iter().find(|row| row.get("codenessRole").is_some()).unwrap();
        assert_eq!(stamped["type"], "user");
        assert_eq!(stamped["message"]["role"], "user");
        assert_eq!(stamped["codenessRole"], "system");
        let mut restored = import(&path, None).unwrap();
        assert_eq!(json!(restored.messages), json!(original.messages));
        assert_eq!(json!(restored.rich_history), json!(original.rich_history));
        restored.prepare_for_resume();
        assert_eq!(json!(restored.replay_history_for_provider(crate::provider_types::ApiFormat::OpenaiResponses).unwrap()), json!(original.rich_history));
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn native_jsonl_untagged_system_like_text_is_never_promoted_and_stays_fail_closed() {
        let directory = crate::test_support::tempdir();
        let original = system_role_session("identical system and user text");
        let path = write_legacy_transcript(directory.path(), &original).unwrap();
        let mut rows: Vec<Value> = fs::read_to_string(&path).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        for row in &mut rows {
            row.as_object_mut().unwrap().remove("codenessRole");
        }
        fs::write(&path, rows.iter().map(Value::to_string).collect::<Vec<_>>().join("\n")).unwrap();
        let before = fs::read(&path).unwrap();
        let mut restored = import(&path, None).unwrap();
        assert!(restored.messages.iter().all(|message| message.role != "system"));
        assert!(restored.rich_history.iter().all(|message| message.role != "system"));
        restored.prepare_for_resume();
        restored.messages.insert(0, Message::system("identical system and user text".into()));
        let error = restored.replay_history_for_provider(crate::provider_types::ApiFormat::OpenaiResponses).unwrap_err();
        assert!(error.to_string().contains("native Responses history is not aligned"));
        assert!(!error.to_string().contains("opaque-system-role-canary"));
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn native_jsonl_rejects_invalid_explicit_system_role_metadata_without_payload_echo() {
        let base = json!({"type":"user", "uuid":"system-marker", "codenessApiFormat":"openai_responses", "codenessRole":"system", "message":{"role":"user", "content":[{"type":"text","text":"opaque-system-role-canary"}]}});
        for mutation in 0..7 {
            let mut raw = base.clone();
            match mutation {
                0 => raw["codenessRole"] = json!("developer"),
                1 => raw["codenessRole"] = Value::Null,
                2 => { raw.as_object_mut().unwrap().remove("codenessApiFormat"); },
                3 => raw["codenessApiFormat"] = json!("unknown"),
                4 => raw["type"] = json!("assistant"),
                5 => raw["message"]["content"] = json!([]),
                6 => raw["message"]["content"] = json!([{"type":"tool_use","id":"bad","name":"Read","input":{}}]),
                _ => unreachable!(),
            }
            if mutation == 5 {
                assert_eq!(parse_entry(&raw.to_string(), 1).unwrap_err(), "conversation message has no content blocks");
                continue;
            }
            let entry = parse_entry(&raw.to_string(), 1).unwrap();
            let error = entry.mirror_replay_role().unwrap_err();
            assert_eq!(error.to_string(), "invalid native JSONL mirror role metadata");
        }
    }

    #[test]
    fn native_reasoning_jsonl_roundtrip_keeps_opaque_state_and_source() {
        let raw = json!({"type":"reasoning","id":"rs-jsonl","summary":[],"encrypted_content":"opaque-jsonl"});
        let mut item = crate::api::ResponsesReasoningItem::received(&raw).unwrap();
        let source = crate::api::ResponsesReasoningSource::new(&reqwest::Url::parse("http://127.0.0.1:9/v1/responses").unwrap(), "fixture").unwrap();
        item.bind_received(&source).unwrap();
        let original = ContentBlock::ResponsesReasoning(item);
        let line = json!({"type":"assistant","uuid":"native-jsonl","message":{"role":"assistant","content":[legacy_block_json(&original)]}}).to_string();
        let entry = parse_entry(&line, 1).unwrap();
        assert!(entry.carries_replay_state());
        let (restored, dropped) = entry.replay_blocks();
        assert!(dropped.is_empty());
        assert_eq!(restored, vec![original]);
    }
}

/// `message.content` for a rich turn, normalised to an array. Legacy stores an
/// array whenever the turn carries more than plain text; a single text block is
/// stored as the array too here, because the transcript reader handles both and
/// one shape is simpler to compare against.
fn legacy_message_content(message: &RichMessage) -> Value {
    Value::Array(message.content.iter().map(legacy_block_json).collect())
}

fn legacy_model_name() -> String {
    std::env::var("ANTHROPIC_MODEL")
        .or_else(|_| std::env::var("CLAUDE_MODEL"))
        .unwrap_or_else(|_| "unknown".to_owned())
}

/// The rich turns a native session should persist. `rich_history` is preferred
/// because it carries tool calls/results; a text-only `messages` track is the
/// fallback for a session saved before `rich_history` existed.
fn transcript_turns(session: &Session) -> Vec<RichMessage> {
    if !session.rich_history.is_empty() {
        return session.rich_history.clone();
    }
    session
        .messages
        .iter()
        .map(|message| RichMessage {
            role: message.role.clone(),
            content: vec![ContentBlock::Text(message.content.clone())],
            is_meta: None,
        })
        .collect()
}

/// The prompt text a user turn carries, if any: the first `Text` block that is
/// neither blank nor a `<system-reminder>` injection.
///
/// Legacy enqueues the command's raw `value` (`messageQueueManager.ts:121`) and
/// only adds the context/skill/companion reminders later, while building the
/// request (`normalizeMessagesForAPI`), so the reminder blocks are not part of
/// the queued content. An image-only prompt has no text block at all — the
/// same case where legacy omits the `content` field because the value is a
/// `ContentBlockParam[]` rather than a string.
fn human_prompt_text(turn: &RichMessage) -> Option<&str> {
    turn.content.iter().find_map(|block| match block {
        ContentBlock::Text(text)
            if !text.trim().is_empty() && !text.starts_with("<system-reminder>") =>
        {
            Some(text.as_str())
        }
        _ => None,
    })
}

/// Prefix of `getCompactUserSummaryMessage` (`src/services/compact/prompt.ts:345`).
const COMPACT_CONTINUATION_PREFIX: &str =
    "This session is being continued from a previous conversation that ran out of context.";

/// A compact continuation re-enters the history as a user turn but was never a
/// queued prompt. `[Conversation summary]` is the older marker
/// `session::is_compact_summary_message` recognises for the same reason.
fn is_compact_continuation(turn: &RichMessage) -> bool {
    human_prompt_text(turn).is_some_and(|text| {
        text.starts_with(COMPACT_CONTINUATION_PREFIX) || text.starts_with("[Conversation summary]")
    })
}

/// A local slash command turn (`<command-name>`, its output, or the caveat).
///
/// Legacy writes these directly into the transcript instead of feeding them
/// through `messageQueueManager`, so the JSONL has no enqueue/dequeue pair for
/// them and `last-prompt` must not take the command text as a human prompt.
pub(crate) fn is_local_command_text(text: &str) -> bool {
    let text = text.trim_start();
    [
        "<local-command-caveat>",
        "<local-command-stdout>",
        "<local-command-stderr>",
        "<command-name>",
        "<command-message>",
        "<bash-input>",
        "<bash-stdout>",
        "<bash-stderr>",
    ]
    .iter()
    .any(|tag| text.starts_with(tag))
}

fn is_local_command_turn(turn: &RichMessage) -> bool {
    human_prompt_text(turn).is_some_and(is_local_command_text)
}

/// One `queue-operation` record, in the exact field order of legacy's object
/// literal (`messageQueueManager.ts:33-42`): `type`, `operation`, `timestamp`,
/// `sessionId`, then `content` only when the queued value was a string.
///
/// Built as text rather than through [`TranscriptWrite`] because legacy's line
/// has no `parentUuid`/`uuid` and starts with `{"type":`, so the transcript
/// reader's chain test (`walkChainBeforeParse`) must classify it as metadata.
fn legacy_queue_operation_line(
    operation: &str,
    session_id: &str,
    timestamp: &str,
    content: Option<&str>,
) -> Result<String> {
    let mut line = format!(
        "{{\"type\":\"queue-operation\",\"operation\":{},\"timestamp\":{},\"sessionId\":{}",
        crate::json::to_string_js(operation)?,
        crate::json::to_string_js(timestamp)?,
        crate::json::to_string_js(session_id)?
    );
    if let Some(content) = content {
        line.push_str(",\"content\":");
        line.push_str(&crate::json::to_string_js(content)?);
    }
    line.push('}');
    Ok(line)
}

/// Append-only sidecar for the queue's runtime audit events.
///
/// The main transcript is rewritten/appended from conversation turns and
/// synthesizes its own `queue-operation` pairs. Interleaving live queue events
/// into that file would make its mirror bookkeeping disagree with the bytes on
/// disk, so the runtime audit trail gets its own durable JSONL beside the
/// session transcript. It uses the same project directory and session id, which
/// makes it easy to correlate with the transcript without ever touching the
/// resume chain. The active file is capped at [`QUEUE_AUDIT_MAX_BYTES`] and
/// rotated through [`QUEUE_AUDIT_ROTATED_FILES`] generations, so an idle
/// session cannot grow this sidecar without limit.
pub fn queue_audit_path(config_home: &Path, cwd: &Path, session_id: &str) -> PathBuf {
    legacy_transcript_path(config_home, cwd, session_id)
        .with_file_name(format!("{session_id}.queue-audit.jsonl"))
}

/// Maximum bytes in one queue-audit JSONL file. The active sidecar plus its
/// rotated generations are capped, so a long-lived session cannot grow audit
/// storage without limit.
pub const QUEUE_AUDIT_MAX_BYTES: u64 = 8 * 1024 * 1024;
/// Number of rotated generations kept beside the active sidecar. The newest is
/// `.1`; the oldest is removed when the active file rotates.
pub const QUEUE_AUDIT_ROTATED_FILES: usize = 2;
/// How long one append waits for another process's audit sidecar lock. The
/// worker only writes already-drained batches, so a bounded failure is safer
/// than letting an audit write pin the session indefinitely.
const QUEUE_AUDIT_LOCK_BUDGET: Duration = Duration::from_secs(5);
const QUEUE_AUDIT_LOCK_POLL: Duration = Duration::from_millis(10);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct QueueAuditAppend {
    written: usize,
    dropped: usize,
}

fn queue_audit_lock_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "queue-audit.jsonl".to_owned());
    path.with_file_name(format!("{name}.lock"))
}

/// Cross-process critical section for one queue-audit append. Rotation renames
/// and removes several sibling files, so serialising only the final `append`
/// would still let two writers rotate over each other and lose a generation.
#[derive(Debug)]
struct QueueAuditLock {
    #[cfg(windows)]
    _file: fs::File,
    #[cfg(not(windows))]
    path: PathBuf,
    #[cfg(not(windows))]
    contents: String,
}

impl QueueAuditLock {
    fn acquire(path: &Path) -> Result<Self> {
        let lock_path = queue_audit_lock_path(path);
        Self::acquire_within(lock_path, QUEUE_AUDIT_LOCK_BUDGET)?.ok_or_else(|| {
            anyhow::anyhow!(
                "could not lock queue audit sidecar: {}",
                queue_audit_lock_path(path).display()
            )
        })
    }

    fn acquire_within(lock_path: PathBuf, budget: Duration) -> Result<Option<Self>> {
        if let Some(parent) = lock_path
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)
                .with_context(|| format!("could not create {}", parent.display()))?;
        }
        let deadline = Instant::now() + budget;
        let contents = crate::session::FileLockPayload::current().encode();
        let mut reclaims = 0;
        loop {
            match crate::session::create_owned_lock_file(&lock_path) {
                Ok(mut file) => {
                    if let Err(error) =
                        crate::session::write_owned_lock_payload(&lock_path, &mut file, &contents)
                    {
                        #[cfg(not(windows))]
                        let _ = fs::remove_file(&lock_path);
                        return Err(error).with_context(|| {
                            format!(
                                "could not record the queue audit lock holder in {}",
                                lock_path.display()
                            )
                        });
                    }
                    return Ok(Some(Self {
                        #[cfg(windows)]
                        _file: file,
                        #[cfg(not(windows))]
                        path: lock_path,
                        #[cfg(not(windows))]
                        contents,
                    }));
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    match crate::session::handle_existing_lock(&lock_path)? {
                        crate::session::LockContention::Reclaimed => {
                            reclaims += 1;
                            if reclaims > crate::session::MAX_LOCK_RECLAIM_ATTEMPTS {
                                bail!(
                                    "queue audit lock kept being replaced faster than it could be taken: {}",
                                    lock_path.display()
                                );
                            }
                            thread::sleep(Duration::from_millis(1));
                        }
                        crate::session::LockContention::Held => {
                            let now = Instant::now();
                            if now >= deadline {
                                return Ok(None);
                            }
                            let remaining = deadline.saturating_duration_since(now);
                            thread::sleep(remaining.min(QUEUE_AUDIT_LOCK_POLL));
                        }
                    }
                }
                Err(error) if crate::session::owned_lock_contention(&error) => {
                    if let Some(legacy) = crate::session::legacy_directory_lock_error(&lock_path) {
                        return Err(legacy);
                    }
                    let now = Instant::now();
                    if now >= deadline {
                        return Ok(None);
                    }
                    let remaining = deadline.saturating_duration_since(now);
                    thread::sleep(remaining.min(QUEUE_AUDIT_LOCK_POLL));
                }
                Err(error) => {
                    if let Some(legacy) = crate::session::legacy_directory_lock_error(&lock_path) {
                        return Err(legacy);
                    }
                    return Err(error).with_context(|| {
                        format!(
                            "could not lock queue audit sidecar: {}",
                            lock_path.display()
                        )
                    });
                }
            }
        }
    }

    #[cfg(not(windows))]
    fn still_held(&self) -> bool {
        fs::read_to_string(&self.path).is_ok_and(|current| current == self.contents)
    }
}

#[cfg(all(test, windows))]
mod windows_owned_audit_lock_tests {
    use super::*;
    use crate::session::lock_file_test_hooks::{Guard, Stage};

    #[test]
    fn audit_stale_reclaim_cannot_remove_a_successor_after_its_final_read() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("session.queue-audit.jsonl");
        let locked = queue_audit_lock_path(&target);
        assert_eq!(
            crate::lifecycle::process_probe(u32::MAX - 1),
            crate::lifecycle::ProcessPresence::Dead
        );
        fs::write(&locked, format!("{}\n", u32::MAX - 1)).unwrap();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (resume_tx, resume_rx) = mpsc::sync_channel(1);
        let contender_path = locked.clone();
        let contender = thread::spawn(move || {
            let _hook = Guard::install(
                contender_path.clone(),
                Stage::ReclaimRemove,
                Box::new(move |_| {
                    ready_tx.send(()).unwrap();
                    resume_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                    Ok(())
                }),
            );
            QueueAuditLock::acquire_within(contender_path, Duration::from_millis(30))
        });
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let owner = QueueAuditLock::acquire(&target).unwrap();
        let payload = fs::read(&locked).unwrap();
        resume_tx.send(()).unwrap();
        let contended = contender.join().unwrap().unwrap();
        assert!(
            contended.is_none(),
            "a stale reclaimer acquired beside the new owner"
        );
        assert_eq!(fs::read(&locked).unwrap(), payload);
        drop(owner);
        assert!(!locked.exists());
        let successor = QueueAuditLock::acquire(&target).unwrap();
        drop(successor);
        assert!(!locked.exists());
    }

    #[test]
    fn audit_live_guard_denies_replacement_and_releases_only_its_owned_object() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("session.queue-audit.jsonl");
        let locked = queue_audit_lock_path(&target);
        let moved = directory.path().join("moved.lock");
        let owner = QueueAuditLock::acquire(&target).unwrap();
        let payload = fs::read(&locked).unwrap();
        if fs::remove_file(&locked).is_ok() {
            let successor = QueueAuditLock::acquire(&target).unwrap();
            let successor_payload = fs::read(&locked).unwrap();
            drop(owner);
            assert_eq!(fs::read(&locked).unwrap(), successor_payload);
            drop(successor);
            panic!("a live audit lock pathname was removable");
        }
        assert!(fs::write(&locked, b"replacement").is_err());
        assert!(
            fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&locked)
                .is_err()
        );
        assert!(fs::rename(&locked, &moved).is_err());
        assert!(crate::session::create_owned_lock_file(&locked).is_err());
        assert_eq!(fs::read(&locked).unwrap(), payload);
        drop(owner);
        let successor = QueueAuditLock::acquire(&target).unwrap();
        drop(successor);
        assert!(!locked.exists());
    }

    #[test]
    fn audit_payload_write_failure_closes_the_owned_lock_and_allows_a_successor() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("session.queue-audit.jsonl");
        let locked = queue_audit_lock_path(&target);
        let _hook = Guard::install(
            locked.clone(),
            Stage::PayloadWrite,
            Box::new(|file| {
                let mut file = file.expect("the acquired object must stay open");
                file.write_all(b"partial")?;
                Err(std::io::Error::other("injected payload write failure"))
            }),
        );
        let error = QueueAuditLock::acquire(&target).unwrap_err();
        assert!(format!("{error:#}").contains("injected payload write failure"));
        assert!(!locked.exists(), "an owned failed-create object leaked");
        let successor = QueueAuditLock::acquire(&target).unwrap();
        drop(successor);
        assert!(!locked.exists());
    }

    #[test]
    fn audit_pending_delete_reader_preserves_denial_then_allows_successor() {
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("session.queue-audit.jsonl");
        let locked = queue_audit_lock_path(&target);
        let owner = QueueAuditLock::acquire(&target).unwrap();
        let reader = fs::File::open(&locked).unwrap();
        drop(owner);
        match QueueAuditLock::acquire_within(locked.clone(), Duration::from_millis(20)) {
            Err(error) => assert!(matches!(
                error
                    .downcast_ref::<std::io::Error>()
                    .unwrap()
                    .raw_os_error(),
                Some(5 | 32 | 303)
            )),
            Ok(owner) => assert!(owner.is_none(), "pending deletion admitted another owner"),
        }
        drop(reader);
        let successor = QueueAuditLock::acquire(&target).unwrap();
        drop(successor);
        assert!(!locked.exists());
    }
}

#[cfg(not(windows))]
impl Drop for QueueAuditLock {
    fn drop(&mut self) {
        if self.still_held() {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn rotated_queue_audit_path(path: &Path, index: usize) -> PathBuf {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "queue-audit.jsonl".to_owned());
    path.with_file_name(format!("{name}.{index}"))
}

/// Move the active sidecar to `.1`, shift older generations, and remove the
/// oldest. The suffix comes after `.jsonl` so transcript discovery never mistakes
/// a rotated audit file for a session transcript.
fn rotate_queue_audit(path: &Path, max_bytes: u64, max_rotated: usize) -> Result<()> {
    if max_rotated == 0 {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("could not remove {}", path.display()));
            }
        }
        return Ok(());
    }

    let oldest = rotated_queue_audit_path(path, max_rotated);
    match fs::remove_file(&oldest) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("could not remove {}", oldest.display()));
        }
    }
    for index in (1..max_rotated).rev() {
        let from = rotated_queue_audit_path(path, index);
        if !from.exists() {
            continue;
        }
        let to = rotated_queue_audit_path(path, index + 1);
        fs::rename(&from, &to).with_context(|| {
            format!(
                "could not rotate queue audit {} to {}",
                from.display(),
                to.display()
            )
        })?;
    }
    if path.exists() {
        let newest = rotated_queue_audit_path(path, 1);
        fs::rename(path, &newest).with_context(|| {
            format!(
                "could not rotate queue audit {} to {}",
                path.display(),
                newest.display()
            )
        })?;
    }
    // A sidecar written by an older build may already exceed the new bound.
    // Trim every retained generation so the cap applies immediately, not only
    // after the next `max_rotated` rotations.
    for index in 1..=max_rotated {
        trim_queue_audit_file(&rotated_queue_audit_path(path, index), max_bytes)?;
    }
    Ok(())
}

/// Keep the newest complete JSONL lines under `max_bytes`. An active file with
/// one unterminated oversized line is reduced to empty rather than retaining an
/// unbounded fragment.
fn trim_queue_audit_file(path: &Path, max_bytes: u64) -> Result<()> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| format!("could not stat {}", path.display()));
        }
    };
    if metadata.len() <= max_bytes {
        return Ok(());
    }

    let mut file = fs::File::open(path)
        .with_context(|| format!("could not open {} for pruning", path.display()))?;
    let start = metadata.len() - max_bytes;
    file.seek(SeekFrom::Start(start))
        .with_context(|| format!("could not seek {}", path.display()))?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail)
        .with_context(|| format!("could not read {}", path.display()))?;
    drop(file);
    let keep_from = tail
        .iter()
        .position(|byte| *byte == b'\n')
        .map(|index| index + 1)
        .unwrap_or(tail.len());
    write_atomic(path, &tail[keep_from..], &WriteOptions::default())
        .with_context(|| format!("could not prune {}", path.display()))
}

fn fit_queue_audit_lines(lines: &[String], max_bytes: u64) -> (String, usize) {
    let mut keep = Vec::new();
    let mut bytes = 0u64;
    for line in lines.iter().rev() {
        let needed = line.len() as u64 + 1;
        if needed > max_bytes {
            continue;
        }
        if bytes.saturating_add(needed) > max_bytes {
            break;
        }
        bytes += needed;
        keep.push(line);
    }
    keep.reverse();
    let mut body = String::with_capacity(bytes as usize);
    for line in &keep {
        body.push_str(line);
        body.push('\n');
    }
    (body, keep.len())
}

fn append_queue_operations_with_stamp(
    path: &Path,
    session_id: &str,
    ops: &[QueueOperation],
    last_stamp_ms: &mut i64,
) -> Result<QueueAuditAppend> {
    append_queue_operations_bounded(
        path,
        session_id,
        ops,
        last_stamp_ms,
        QUEUE_AUDIT_MAX_BYTES,
        QUEUE_AUDIT_ROTATED_FILES,
    )
}

fn append_queue_operations_bounded(
    path: &Path,
    session_id: &str,
    ops: &[QueueOperation],
    last_stamp_ms: &mut i64,
    max_bytes: u64,
    max_rotated: usize,
) -> Result<QueueAuditAppend> {
    if ops.is_empty() {
        return Ok(QueueAuditAppend::default());
    }
    if max_bytes == 0 {
        bail!("queue audit byte limit must be nonzero");
    }
    let now_ms = time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000;
    let mut next_stamp_ms = (*last_stamp_ms).max(now_ms as i64);
    let mut lines = Vec::with_capacity(ops.len());
    let mut body_bytes = 0u64;
    for op in ops {
        next_stamp_ms += 1;
        let line = legacy_queue_operation_line(
            op.operation.as_legacy(),
            session_id,
            &crate::timestamps::iso_millis(next_stamp_ms),
            op.content.as_deref(),
        )?;
        body_bytes = body_bytes.saturating_add(line.len() as u64 + 1);
        lines.push(line);
    }

    // Everything from the size check through rotation and append is one
    // critical section. Without this, two processes can both observe a
    // below-limit file and then rotate/rename different generations.
    let _lock = QueueAuditLock::acquire(path)?;
    let current_bytes = fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
    if current_bytes > 0 && current_bytes.saturating_add(body_bytes) > max_bytes {
        rotate_queue_audit(path, max_bytes, max_rotated)?;
    }

    let (body, written) = if body_bytes <= max_bytes {
        let mut body = String::with_capacity(body_bytes as usize);
        for line in &lines {
            body.push_str(line);
            body.push('\n');
        }
        (body, lines.len())
    } else {
        fit_queue_audit_lines(&lines, max_bytes)
    };
    if !body.is_empty() {
        append_mirror_line(path, body.as_bytes())?;
    }
    *last_stamp_ms = next_stamp_ms;
    Ok(QueueAuditAppend {
        written,
        dropped: lines.len() - written,
    })
}

/// Persist one already-drained batch to the session's queue-audit JSONL.
///
/// Exposed for tests and for callers that need a synchronous durability point;
/// production uses [`QueueAuditFileSink`] so the queue/UI path never waits on
/// the filesystem.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn append_queue_operations(
    path: &Path,
    session_id: &str,
    ops: &[QueueOperation],
) -> Result<usize> {
    let mut last_stamp_ms = 0;
    Ok(append_queue_operations_with_stamp(path, session_id, ops, &mut last_stamp_ms)?.written)
}

#[derive(Debug, Default)]
struct QueueAuditCounters {
    persisted: AtomicU64,
    dropped: AtomicU64,
    failed: AtomicU64,
}

impl QueueAuditCounters {
    fn metrics(&self) -> QueueAuditSinkMetrics {
        QueueAuditSinkMetrics {
            persisted: self.persisted.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
            failed: self.failed.load(Ordering::Relaxed),
        }
    }
}

enum QueueAuditMessage {
    Ops(Vec<QueueOperation>),
    Flush(mpsc::Sender<Result<(), String>>),
}

const QUEUE_AUDIT_FLUSH_TIMEOUT: Duration = Duration::from_millis(500);

/// Background writer for [`QueueOperation`] events.
///
/// `record` only performs a bounded `try_send`; the worker owns all file I/O.
/// A full channel or a failed append increments visible counters and emits one
/// warning per sink, so persistence trouble can never stall the queue or the
/// event producer.
#[derive(Debug)]
pub struct QueueAuditFileSink {
    tx: mpsc::SyncSender<QueueAuditMessage>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    counters: Arc<QueueAuditCounters>,
    warned_overflow: AtomicBool,
    warned_failure: AtomicBool,
}

impl QueueAuditFileSink {
    pub fn start_for_session(config_home: &Path, cwd: &Path, session_id: &str) -> Result<Self> {
        validate_session_id(session_id)?;
        Ok(Self::start(
            queue_audit_path(config_home, cwd, session_id),
            session_id.to_owned(),
        ))
    }

    pub fn start(path: PathBuf, session_id: String) -> Self {
        let (tx, rx) = mpsc::sync_channel(64);
        let counters = Arc::new(QueueAuditCounters::default());
        let worker_counters = Arc::clone(&counters);
        let worker = std::thread::Builder::new()
            .name("codeness-queue-audit".to_owned())
            .spawn(move || run_queue_audit_worker(rx, path, session_id, worker_counters))
            .ok();
        Self {
            tx,
            worker: Mutex::new(worker),
            counters,
            warned_overflow: AtomicBool::new(false),
            warned_failure: AtomicBool::new(false),
        }
    }

    fn warn_overflow(&self, dropped: usize) {
        self.counters
            .dropped
            .fetch_add(dropped as u64, Ordering::Relaxed);
        if !self.warned_overflow.swap(true, Ordering::Relaxed) {
            eprintln!(
                "codeness: queue audit writer is full; dropping audit events ({dropped} in this batch)"
            );
        }
    }
}

impl QueueAuditSink for QueueAuditFileSink {
    fn record(&self, ops: Vec<QueueOperation>) {
        if ops.is_empty() {
            return;
        }
        let count = ops.len();
        match self.tx.try_send(QueueAuditMessage::Ops(ops)) {
            Ok(()) => {}
            Err(mpsc::TrySendError::Full(_)) => self.warn_overflow(count),
            Err(mpsc::TrySendError::Disconnected(_)) => {
                self.counters
                    .failed
                    .fetch_add(count as u64, Ordering::Relaxed);
                if !self.warned_failure.swap(true, Ordering::Relaxed) {
                    eprintln!(
                        "codeness: queue audit writer stopped; dropping audit events ({count} in this batch)"
                    );
                }
            }
        }
    }

    fn flush(&self) -> QueueAuditSinkMetrics {
        let (ack_tx, ack_rx) = mpsc::channel();
        let deadline = std::time::Instant::now() + QUEUE_AUDIT_FLUSH_TIMEOUT;
        let mut pending = QueueAuditMessage::Flush(ack_tx);
        loop {
            match self.tx.try_send(pending) {
                Ok(()) => break,
                Err(mpsc::TrySendError::Full(message)) => {
                    pending = message;
                    if std::time::Instant::now() >= deadline {
                        self.counters.failed.fetch_add(1, Ordering::Relaxed);
                        if !self.warned_failure.swap(true, Ordering::Relaxed) {
                            eprintln!(
                                "codeness: queue audit flush timed out; continuing without blocking"
                            );
                        }
                        return self.counters.metrics();
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    self.counters.failed.fetch_add(1, Ordering::Relaxed);
                    if !self.warned_failure.swap(true, Ordering::Relaxed) {
                        eprintln!("codeness: queue audit writer stopped; flush skipped");
                    }
                    return self.counters.metrics();
                }
            }
        }
        match ack_rx.recv_timeout(QUEUE_AUDIT_FLUSH_TIMEOUT) {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                self.counters.failed.fetch_add(1, Ordering::Relaxed);
                if !self.warned_failure.swap(true, Ordering::Relaxed) {
                    eprintln!("codeness: could not persist queue audit events: {error}");
                }
            }
            Err(_) => {
                self.counters.failed.fetch_add(1, Ordering::Relaxed);
                if !self.warned_failure.swap(true, Ordering::Relaxed) {
                    eprintln!("codeness: queue audit flush timed out; continuing without blocking");
                }
            }
        }
        self.counters.metrics()
    }

    fn metrics(&self) -> QueueAuditSinkMetrics {
        self.counters.metrics()
    }
}

impl Drop for QueueAuditFileSink {
    fn drop(&mut self) {
        // Dropping `tx` makes the receiver drain what it already accepted and
        // then exit. The worker is detached: shutdown must never turn exit or
        // a session reset into an unbounded wait on a wedged filesystem.
        let _ = self.worker.lock().map(|mut worker| worker.take());
    }
}

fn run_queue_audit_worker(
    rx: mpsc::Receiver<QueueAuditMessage>,
    path: PathBuf,
    session_id: String,
    counters: Arc<QueueAuditCounters>,
) {
    let mut last_stamp_ms = 0;
    let mut last_error: Option<String> = None;
    while let Ok(message) = rx.recv() {
        match message {
            QueueAuditMessage::Ops(ops) => {
                let count = ops.len();
                match append_queue_operations_with_stamp(
                    &path,
                    &session_id,
                    &ops,
                    &mut last_stamp_ms,
                ) {
                    Ok(result) => {
                        counters
                            .persisted
                            .fetch_add(result.written as u64, Ordering::Relaxed);
                        counters
                            .dropped
                            .fetch_add(result.dropped as u64, Ordering::Relaxed);
                        last_error = None;
                    }
                    Err(error) => {
                        counters.failed.fetch_add(count as u64, Ordering::Relaxed);
                        last_error = Some(format!("{error:#}"));
                        eprintln!(
                            "codeness: could not persist queue audit events to {}: {error:#}",
                            path.display()
                        );
                    }
                }
            }
            QueueAuditMessage::Flush(ack) => {
                let _ = ack.send(last_error.clone().map_or(Ok(()), Err));
            }
        }
    }
}

/// Build the legacy JSONL lines for a session, one line per transcript event.
///
/// Every message line is a [`TranscriptWrite`], so it starts with
/// `{"parentUuid":` exactly as `walkChainBeforeParse`
/// (`src/utils/sessionStorage.ts:3352`) requires, and carries the session-stamp
/// field set legacy writes in `insertMessageChain`
/// (`src/utils/sessionStorage.ts:1082-1112`): `uuid`, `timestamp`,
/// `sessionId`, `cwd`, `version`, `gitBranch`, `entrypoint`, `userType`,
/// `slug` when present, and `type`.
///
/// `isSidechain` is always false: this writer is the main transcript, not a
/// subagent file.
///
/// Each queued prompt is preceded by legacy's `queue-operation` enqueue /
/// dequeue pair (see [`legacy_queue_operation_line`]); those records are
/// metadata (no `parentUuid`/`uuid`), so they do not join the chain. Legacy
/// appends them as the prompt enters and leaves `messageQueueManager`, which is
/// why the pair sits immediately before the user record it produced.
struct LegacyTranscriptContext {
    cwd: String,
    version: String,
    user_type: String,
    entrypoint: Option<String>,
    git_branch: Option<String>,
    slug: Option<String>,
    model: String,
}

fn legacy_transcript_context(session: &Session) -> LegacyTranscriptContext {
    let cwd = session
        .metadata
        .cwd
        .clone()
        .or_else(|| {
            std::env::current_dir()
                .ok()
                .map(|path| path.to_string_lossy().into_owned())
        })
        .unwrap_or_default();
    LegacyTranscriptContext {
        cwd,
        version: env!("CARGO_PKG_VERSION").to_owned(),
        user_type: std::env::var("USER_TYPE").unwrap_or_else(|_| "external".to_owned()),
        entrypoint: std::env::var("CLAUDE_CODE_ENTRYPOINT").ok(),
        git_branch: session.metadata.git_branch.clone(),
        slug: session.metadata.plan_slug.clone(),
        model: legacy_model_name(),
    }
}

/// Build the turn lines for `turns`, starting from an optional parent chain.
/// Returns `(lines, last_chain_uuid, first_user_text)`.
///
/// `min_stamp_ms` is the timestamp of the last chain line already present in the
/// destination file, for the incremental-append arm. Every emitted line must be
/// strictly later than it: [`LegacyTranscript::latest_non_sidechain_message_in`]
/// (legacy's `findLatestMessage`) picks the leaf by MAXIMUM timestamp, so a
/// record appended with an earlier stamp than the tail it follows makes the
/// resume tip search keep the older leaf and silently drop every appended turn.
/// A full rewrite replaces the whole file, so it passes `None` and only needs
/// monotonicity within itself.
fn legacy_turn_lines(
    session: &Session,
    turns: &[RichMessage],
    context: &LegacyTranscriptContext,
    start_parent: Option<String>,
    start_last_assistant: Option<String>,
    min_stamp_ms: Option<i64>,
) -> Result<(Vec<String>, Option<String>, Option<String>)> {
    let cwd = &context.cwd;
    let version = &context.version;
    let user_type = &context.user_type;
    let entrypoint = context.entrypoint.as_deref();
    let git_branch = context.git_branch.as_deref();
    let slug = context.slug.as_deref();
    let model = &context.model;

    let mut lines: Vec<String> = Vec::with_capacity(turns.len() + 1);
    // A full rewrite emits several turns at once. Timestamps must stay
    // strictly increasing so the resume chain's leaf is the LAST message;
    // equal stamps make `latest_non_sidechain_message_in` pick the first one
    // and silently truncate the imported conversation.
    //
    // The clock therefore only supplies the FLOOR for the sequence: emitting one
    // line per millisecond means a long rewrite stamps its tail ahead of the
    // wall clock, and the next append would otherwise restart below that tail.
    // `min_stamp_ms` carries the previous file's last stamp so an append stays
    // above it (see the parameter doc).
    let mut stamp_ms: i128 = time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000;
    if let Some(floor) = min_stamp_ms {
        stamp_ms = stamp_ms.max(floor as i128);
    }
    let mut next_stamp = || {
        stamp_ms += 1;
        crate::timestamps::iso_millis(stamp_ms as i64)
    };
    let mut parent: Option<String> = start_parent;
    let mut last_assistant_uuid: Option<String> = start_last_assistant;
    let mut first_user_text: Option<String> = None;

    for turn in turns {
        let has_tool_result = turn.content.iter().any(|block| {
            matches!(
                block,
                ContentBlock::ToolResult(_) | ContentBlock::ToolReferences { .. }
            )
        });
        // Legacy logs one `enqueue` (with the queued value) and one `dequeue`
        // for every command that passes through `messageQueueManager`
        // (`logOperation`, `messageQueueManager.ts:31-42`), and both records
        // land BEFORE the user record the command produced. Captured legacy
        // shape (`probes`, 2026-11-24):
        //   {"type":"queue-operation","operation":"enqueue","timestamp":...,"
        //    sessionId":...,"content":"hi"}
        //   {"type":"queue-operation","operation":"dequeue","timestamp":...,
        //    "sessionId":...}
        // A tool-result round trip never enters the queue, a CLI-injected
        // (`isMeta`) turn is written without one, and a compact continuation is
        // a summary rather than a prompt, so none of them get a pair.
        if turn.role == "user"
            && !has_tool_result
            && turn.is_meta != Some(true)
            && !is_compact_continuation(turn)
            && !is_local_command_turn(turn)
        {
            let queued = human_prompt_text(turn);
            lines.push(legacy_queue_operation_line(
                "enqueue",
                &session.id,
                &next_stamp(),
                queued,
            )?);
            lines.push(legacy_queue_operation_line(
                "dequeue",
                &session.id,
                &next_stamp(),
                None,
            )?);
        }
        let uuid = crate::api::new_uuid();
        let timestamp = next_stamp();
        let kind = if turn.role == "assistant" {
            EntryKind::Assistant
        } else {
            EntryKind::User
        };
        let mut entry = TranscriptWrite::new(kind, uuid.clone(), timestamp);
        entry.parent_uuid = parent.clone();

        // Session-stamp fields, in legacy's `insertMessageChain` vocabulary.
        entry.fields.push(("isSidechain".to_owned(), json!(false)));
        entry.fields.push(("userType".to_owned(), json!(user_type)));
        if let Some(entrypoint) = entrypoint {
            entry
                .fields
                .push(("entrypoint".to_owned(), json!(entrypoint)));
        }
        entry.fields.push(("cwd".to_owned(), json!(cwd)));
        entry
            .fields
            .push(("sessionId".to_owned(), json!(&session.id)));
        entry.fields.push(("version".to_owned(), json!(version)));
        if let Some(format) = session.metadata.rich_provider {
            entry
                .fields
                .push(("codenessApiFormat".to_owned(), json!(format)));
            if turn.role == "system" {
                entry.fields.push(("codenessRole".to_owned(), json!("system")));
            }
        }
        if let Some(branch) = git_branch {
            entry.fields.push(("gitBranch".to_owned(), json!(branch)));
        }
        if let Some(slug) = slug {
            entry.fields.push(("slug".to_owned(), json!(slug)));
        }
        if let Some(is_meta) = turn.is_meta {
            entry.fields.push(("isMeta".to_owned(), json!(is_meta)));
        }

        if turn.role == "assistant" {
            let usage = session
                .metadata
                .last_usage
                .clone()
                .unwrap_or_else(|| json!({"input_tokens": 0, "output_tokens": 0}));
            entry.fields.push((
                "message".to_owned(),
                json!({
                    "id": format!("msg_{uuid}"),
                    "type": "message",
                    "role": "assistant",
                    "model": model,
                    "content": legacy_message_content(turn),
                    "stop_reason": Value::Null,
                    "stop_sequence": Value::Null,
                    "usage": usage
                }),
            ));
            last_assistant_uuid = Some(uuid.clone());
            parent = Some(uuid);
        } else {
            if has_tool_result {
                // Legacy stamps a tool-result turn with the assistant message
                // that issued the call, and chains it there rather than to the
                // previous line (`sessionStorage.ts:1076-1082`).
                if let Some(source) = &last_assistant_uuid {
                    entry
                        .fields
                        .push(("sourceToolAssistantUUID".to_owned(), json!(source)));
                    entry.parent_uuid = Some(source.clone());
                }
            } else if !is_local_command_turn(turn)
                && let Some(text) = human_prompt_text(turn)
            {
                // `getFirstMeaningfulUserMessageTextContent` skips the injected
                // context reminder, which is meta content rather than the
                // prompt the resume picker shows.
                first_user_text.get_or_insert_with(|| text.to_owned());
            }
            if let Some(mode) = &session.metadata.permission_mode {
                entry
                    .fields
                    .push(("permissionMode".to_owned(), json!(mode)));
            }
            entry.fields.push((
                "message".to_owned(),
                json!({"role": "user", "content": legacy_message_content(turn)}),
            ));
            parent = Some(uuid);
        }
        lines.push(entry.to_line()?);
    }

    // `reAppendSessionMetadata` writes the last prompt as a metadata line
    // (`src/utils/sessionStorage.ts:764-820`). It deliberately has no
    // `parentUuid`, so a reader classifies it as metadata, not chain content.
    let prompt = first_user_text.as_deref().unwrap_or("No prompt").to_owned();
    lines.push(format!(
        "{{\"type\":\"last-prompt\",\"sessionId\":{},\"prompt\":{}}}",
        crate::json::to_string_js(&session.id)?,
        crate::json::to_string_js(&prompt)?
    ));
    Ok((lines, parent, first_user_text))
}

/// The trailing `last-prompt` metadata line legacy appends.
fn last_prompt_line(session: &Session, first_user_text: Option<String>) -> Result<String> {
    let prompt = first_user_text.unwrap_or_else(|| "No prompt".to_owned());
    Ok(format!(
        "{{\"type\":\"last-prompt\",\"sessionId\":{},\"prompt\":{}}}",
        crate::json::to_string_js(&session.id)?,
        crate::json::to_string_js(&prompt)?
    ))
}

/// Build the full legacy JSONL projection, including the trailing prompt line.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn legacy_transcript_lines(session: &Session) -> Result<Vec<String>> {
    let turns = transcript_turns(session);
    let context = legacy_transcript_context(session);
    let (lines, _last_uuid, _first_user_text) =
        legacy_turn_lines(session, &turns, &context, None, None, None)?;
    Ok(lines)
}

/// Result of a mirror write. `SessionStore::save` copies these values into
/// [`crate::session::SessionMetadata`] so the next save can append.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyMirrorWrite {
    pub path: PathBuf,
    /// Total line count in the mirror after this write.
    pub line_count: usize,
    /// Last conversation chain uuid (the parent for a future append).
    pub last_uuid: Option<String>,
    /// Number of source turns represented by the mirror.
    pub source_messages: usize,
    /// True when this write appended to an existing matching tail.
    pub appended: bool,
}

/// Write the user-visible legacy transcript for `session`.
///
/// When the existing file still matches the bookkeeping persisted with the
/// session, only the new turns are appended; the trailing `last-prompt` line is
/// truncated first so the chain stays contiguous. Any mismatch (rewind,
/// compaction, external edit, failed append) falls back to an atomic full
/// replacement (temp file in the destination directory, then `persist`), whose
/// committed bytes are exactly the lines [`legacy_transcript_lines`] produces.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn write_legacy_transcript(config_home: &Path, session: &Session) -> Result<PathBuf> {
    Ok(write_legacy_transcript_with_outcome(config_home, session)?.path)
}

/// Write the mirror, appending only when the existing tail matches the
/// bookkeeping in `session.metadata`. Rewinds, compactions, external edits and
/// missing bookkeeping fall back to a full atomic rewrite.
pub fn write_legacy_transcript_with_outcome(
    config_home: &Path,
    session: &Session,
) -> Result<LegacyMirrorWrite> {
    validate_session_id(&session.id)?;
    let cwd = session
        .metadata
        .cwd
        .clone()
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_default();
    let path = legacy_transcript_path(config_home, &cwd, &session.id);
    let parent = path.parent().with_context(|| {
        format!(
            "legacy transcript {} has no parent directory",
            path.display()
        )
    })?;
    fs::create_dir_all(parent).with_context(|| {
        format!(
            "could not create the legacy transcript directory {}",
            parent.display()
        )
    })?;
    let turns = transcript_turns(session);
    let context = legacy_transcript_context(session);
    let previous_source = session.metadata.legacy_mirror_source_messages;
    let previous_lines = session.metadata.legacy_mirror_lines;
    let previous_uuid = session.metadata.legacy_mirror_last_uuid.clone();
    // The mirror always ends with legacy's `last-prompt` metadata line. A
    // correct incremental append therefore has to remove that line first
    // (`reAppendSessionMetadata`), then append the new records and a fresh
    // prompt line. The append is only attempted when the persisted bookkeeping
    // still matches the file; any failure falls back to a full atomic rewrite.
    let appendable = previous_source.is_some()
        && previous_lines.is_some_and(|count| count > 0)
        && previous_uuid.is_some()
        && previous_source.is_some_and(|count| count < turns.len())
        && !session_has_compact_marker(session, &turns)
        && path.is_file()
        && mirror_tail_matches(
            &path,
            previous_uuid.as_deref().unwrap_or_default(),
            previous_lines.unwrap_or(0),
        )
        .unwrap_or(false);
    if appendable {
        match append_legacy_transcript(
            &path,
            session,
            &turns,
            &context,
            previous_source.unwrap_or(0),
            previous_lines.unwrap_or(0),
            previous_uuid.as_deref().unwrap_or_default(),
        ) {
            Ok(outcome) => return Ok(outcome),
            Err(error) => eprintln!(
                "codeness: could not append to the legacy session transcript {} ({error:#}); rewriting it fully",
                path.display()
            ),
        }
    }
    let (lines, last_uuid, _first_user_text) =
        legacy_turn_lines(session, &turns, &context, None, None, None)?;
    let line_count = lines.len();
    let appended = false;
    let mut body = String::new();
    for line in &lines {
        validate_transcript_record_len(line.len())?;
        body.push_str(line);
        body.push('\n');
    }
    let destination = crate::fs_atomic::persist_destination(&path).with_context(|| {
        format!(
            "could not resolve legacy transcript parent for {}",
            path.display()
        )
    })?;
    let temp_parent = destination
        .parent()
        .context("legacy transcript has no parent")?;
    let mut temporary = tempfile::NamedTempFile::new_in(temp_parent).with_context(|| {
        format!(
            "could not create a temporary file in {}",
            temp_parent.display()
        )
    })?;
    {
        use std::io::Write as _;
        temporary
            .write_all(body.as_bytes())
            .with_context(|| format!("could not write {}", temporary.path().display()))?;
    }
    temporary.as_file().sync_all().with_context(|| {
        format!(
            "could not flush legacy transcript replacement for {}",
            path.display()
        )
    })?;
    temporary
        .persist(&destination)
        .map_err(|error| error.error)
        .with_context(|| format!("could not commit legacy transcript {}", path.display()))?;
    Ok(LegacyMirrorWrite {
        path,
        line_count,
        last_uuid,
        source_messages: turns.len(),
        appended,
    })
}

/// Append the turns after `previous_source` to an existing mirror.
///
/// The file still ends with the previous `last-prompt` line, so the first step
/// truncates that line. The caller has already verified the tail against the
/// persisted bookkeeping; any error here makes
/// [`write_legacy_transcript_with_outcome`] fall back to a full rewrite.
///
/// The first new record's timestamp is forced above the surviving tail's
/// ([`mirror_tail_timestamp_ms`]): a fresh append must not sort before records
/// that are already in the file, or the resume tip search keeps the old leaf.
#[allow(clippy::too_many_arguments)]
fn append_legacy_transcript(
    path: &Path,
    session: &Session,
    turns: &[RichMessage],
    context: &LegacyTranscriptContext,
    previous_source: usize,
    previous_lines: usize,
    parent: &str,
) -> Result<LegacyMirrorWrite> {
    let previous = previous_source.min(turns.len());
    // Read the stamp of the tail we are about to keep BEFORE `truncate_trailing_last_prompt`
    // removes the trailing metadata line: the appended records must sort after it.
    let min_stamp_ms = mirror_tail_timestamp_ms(path);
    let (mut new_lines, last_uuid, _first_user_text) = legacy_turn_lines(
        session,
        &turns[previous..],
        context,
        Some(parent.to_owned()),
        Some(parent.to_owned()),
        min_stamp_ms,
    )?;
    // The suffix's own prompt line is not the conversation's first prompt.
    new_lines.pop();
    new_lines.push(last_prompt_line(
        session,
        first_user_text_over_turns(turns),
    )?);
    let mut body = String::new();
    for line in &new_lines {
        validate_transcript_record_len(line.len())?;
        body.push_str(line);
        body.push('\n');
    }
    // Remove the trailing prompt line so the next record chains after the last
    // conversation line instead of leaving metadata in the middle of the file.
    truncate_trailing_last_prompt(path)?;
    append_mirror_line(path, body.as_bytes())?;
    // `previous_lines` counted the prompt line just removed.
    let line_count = previous_lines.saturating_sub(1) + new_lines.len();
    Ok(LegacyMirrorWrite {
        path: path.to_path_buf(),
        line_count,
        last_uuid,
        source_messages: turns.len(),
        appended: true,
    })
}

/// Truncate the final `last-prompt` metadata line from `path` and return the
/// new length. Fails (so the caller rewrites fully) when the file is empty,
/// cannot be opened for writing, or no longer ends with that line.
fn truncate_trailing_last_prompt(path: &Path) -> Result<u64> {
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("could not open transcript {} for append", path.display()))?;
    let len = file
        .metadata()
        .with_context(|| format!("could not stat transcript {}", path.display()))?
        .len();
    if len == 0 {
        bail!("legacy transcript {} is empty", path.display());
    }
    // End of the last non-empty line, skipping a trailing CR/LF.
    let mut end = len;
    let mut byte = [0u8; 1];
    while end > 0 {
        file.seek(SeekFrom::Start(end - 1))?;
        file.read_exact(&mut byte)?;
        if byte[0] == b'\n' || byte[0] == b'\r' {
            end -= 1;
        } else {
            break;
        }
    }
    if end == 0 {
        bail!(
            "legacy transcript {} has no conversation line",
            path.display()
        );
    }
    let line_start = find_last_newline_before(&mut file, end)?.map_or(0, |position| position + 1);
    let prefix_len = (end - line_start).min(32) as usize;
    let mut prefix = vec![0u8; prefix_len];
    file.seek(SeekFrom::Start(line_start))?;
    file.read_exact(&mut prefix)?;
    if !prefix.starts_with(b"{\"type\":\"last-prompt\"") {
        bail!(
            "legacy transcript {} does not end with a last-prompt line",
            path.display()
        );
    }
    file.set_len(line_start)
        .with_context(|| format!("could not truncate transcript {}", path.display()))?;
    Ok(line_start)
}

/// Last occurrence of `\n` before `before`, scanning backwards in chunks so a
/// very long final line (a large prompt) is handled without a whole-file read.
fn find_last_newline_before(file: &mut fs::File, before: u64) -> Result<Option<u64>> {
    const CHUNK: usize = 64 * 1024;
    let mut buffer = vec![0u8; CHUNK];
    let mut end = before;
    while end > 0 {
        let start = end.saturating_sub(CHUNK as u64);
        let read_len = (end - start) as usize;
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut buffer[..read_len])?;
        if let Some(index) = buffer[..read_len].iter().rposition(|&byte| byte == b'\n') {
            return Ok(Some(start + index as u64));
        }
        end = start;
    }
    Ok(None)
}

fn first_user_text_over_turns(turns: &[RichMessage]) -> Option<String> {
    let mut first = None;
    for turn in turns {
        let has_tool_result = turn.content.iter().any(|block| {
            matches!(
                block,
                ContentBlock::ToolResult(_) | ContentBlock::ToolReferences { .. }
            )
        });
        if turn.role == "user"
            && !has_tool_result
            && !is_local_command_turn(turn)
            && let Some(text) = human_prompt_text(turn)
        {
            first.get_or_insert_with(|| text.to_owned());
        }
    }
    first
}

fn session_has_compact_marker(session: &Session, turns: &[RichMessage]) -> bool {
    session
        .transcript
        .iter()
        .any(|entry| entry.is_compact_boundary())
        || turns.iter().any(is_compact_continuation)
}

/// Check that `path` still ends with the prompt line and with the chain uuid
/// recorded in session metadata. A mismatch means an external edit, a torn
/// append, or a save whose JSON commit failed: the caller must rewrite fully.
fn mirror_tail_matches(path: &Path, expected_uuid: &str, expected_lines: usize) -> Result<bool> {
    let metadata = fs::metadata(path)?;
    if metadata.len() == 0 {
        return Ok(false);
    }
    if metadata.len() <= 1024 * 1024 {
        let body = fs::read_to_string(path)?;
        if body.lines().count() != expected_lines {
            return Ok(false);
        }
    }
    let window = metadata.len().min(64 * 1024) as usize;
    let mut file = fs::File::open(path)?;
    file.seek(SeekFrom::End(-(window as i64)))?;
    let mut buffer = vec![0u8; window];
    file.read_exact(&mut buffer)?;
    let text = String::from_utf8_lossy(&buffer);
    let Some(last) = text.lines().rev().find(|line| !line.trim().is_empty()) else {
        return Ok(false);
    };
    if !last.starts_with("{\"type\":\"last-prompt\"") {
        return Ok(false);
    }
    let found = text.lines().rev().find_map(|line| {
        if line.starts_with("{\"parentUuid\":") {
            extract_last_json_string_field(line, "uuid")
        } else {
            None
        }
    });
    Ok(found.as_deref() == Some(expected_uuid))
}

/// Timestamp (ms since the epoch) of the last chain line currently in the
/// mirror, read from the same bounded tail window [`mirror_tail_matches`] uses.
///
/// `None` covers "no readable chain line" (empty/missing file, or a tail with no
/// `{"parentUuid":` record) and "unparseable timestamp"; both leave
/// [`legacy_turn_lines`] anchoring on the wall clock, which is what a full
/// rewrite does.
///
/// The line format is fixed by [`TranscriptWrite::to_line`]: `parentUuid` first,
/// then `uuid`, then `timestamp` — so the scan is the same byte prefix
/// `mirror_tail_matches` and legacy's `walkChainBeforeParse` already key on.
fn mirror_tail_timestamp_ms(path: &Path) -> Option<i64> {
    let metadata = fs::metadata(path).ok()?;
    if metadata.len() == 0 {
        return None;
    }
    let window = metadata.len().min(64 * 1024) as usize;
    let mut file = fs::File::open(path).ok()?;
    file.seek(SeekFrom::End(-(window as i64))).ok()?;
    let mut buffer = vec![0u8; window];
    file.read_exact(&mut buffer).ok()?;
    let text = String::from_utf8_lossy(&buffer);
    // The window can start mid-line, but the scan runs backwards so the true
    // last record is reached before that partial first line is.
    for line in text.lines().rev() {
        if !line.starts_with("{\"parentUuid\":") {
            continue;
        }
        if let Some(stamp) = extract_last_json_string_field(line, "timestamp") {
            return parse_iso_timestamp_ms(&stamp).and_then(|ms| i64::try_from(ms).ok());
        }
    }
    None
}

/// Append bytes to the legacy mirror. The public [`append_line`] deliberately
/// refuses paths under the legacy config home, but the mirror lives there, so
/// this shares its write/repair semantics without that guard.
fn append_mirror_line(path: &Path, line: &[u8]) -> Result<()> {
    if !line.ends_with(b"\n") {
        bail!("transcript line must end with a newline");
    }
    validate_encoded_transcript_line(line)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| {
            format!("could not create transcript directory {}", parent.display())
        })?;
    }
    let mut options = fs::OpenOptions::new();
    options.append(true).write(true).create(true);
    if path.is_file() && !tail_ends_with_newline(path)? {
        let mut repair = options.open(path).with_context(|| {
            format!(
                "could not open transcript {} for newline repair",
                path.display()
            )
        })?;
        repair
            .write_all(b"\n")
            .with_context(|| format!("could not repair transcript line in {}", path.display()))?;
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("could not append to transcript {}", path.display()))?;
    file.write_all(line)
        .with_context(|| format!("could not append to transcript {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::json;
    use std::fs;

    proptest! {
        #[test]
        fn strict_transcript_utf8_matches_std_for_generated_bytes_and_chunk_partitions(
            bytes in prop_oneof![
                prop::collection::vec(any::<u8>(), 0..2048),
                prop::collection::vec(any::<char>(), 0..256)
                    .prop_map(|characters| characters.into_iter().collect::<String>().into_bytes()),
            ],
            chunk_boundaries in prop::collection::vec(any::<usize>(), 0..64),
        ) {
            let expected_valid = std::str::from_utf8(&bytes).is_ok();
            let mut boundaries = chunk_boundaries
                .into_iter()
                .map(|boundary| boundary % (bytes.len() + 1))
                .collect::<Vec<_>>();
            boundaries.extend([0, bytes.len()]);
            boundaries.sort_unstable();
            let mut utf8 = Utf8Pending::default();
            let mut result = Ok(());
            let mut offset = 0;
            for boundary in boundaries {
                if result.is_ok() {
                    result = utf8.push(&bytes[offset..boundary]);
                    if result.is_ok() {
                        prop_assert!(utf8.len <= 3);
                    }
                }
                offset = boundary;
            }
            if result.is_ok() {
                result = utf8.finish();
            }
            prop_assert_eq!(result.is_ok(), expected_valid);
        }
    }

    #[test]
    fn strict_transcript_utf8_accepts_every_character_boundary_split() {
        let text = "ASCIIé中🦀tail";
        for split in 0..=text.len() {
            let mut utf8 = Utf8Pending::default();
            utf8.push(&text.as_bytes()[..split]).unwrap();
            utf8.push(&text.as_bytes()[split..]).unwrap();
            utf8.finish().unwrap();
        }
        let mut utf8 = Utf8Pending::default();
        for byte in text.as_bytes() {
            utf8.push(std::slice::from_ref(byte)).unwrap();
        }
        utf8.finish().unwrap();
    }

    #[test]
    fn strict_transcript_stream_handles_one_byte_reads_with_bom_and_unicode() {
        struct OneByteRead<'a>(&'a [u8]);
        impl Read for OneByteRead<'_> {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                let count = buffer.len().min(self.0.len()).min(1);
                buffer[..count].copy_from_slice(&self.0[..count]);
                self.0 = &self.0[count..];
                Ok(count)
            }
        }
        let source = format!(
            "\u{feff}{}\r\n",
            json!({
                "type":"user", "uuid":"one", "message":{"content":"é中🦀"}
            })
        );
        let transcript = read_transcript_stream(
            Path::new("one-byte-child.jsonl"),
            OneByteRead(source.as_bytes()),
            source.len() as u64,
            true,
        )
        .unwrap();
        assert_eq!(transcript.entries.len(), 1);
        assert!(transcript.quarantine.is_empty());
        assert_eq!(transcript.entries[0].raw["message"]["content"], "é中🦀");
        assert_eq!(transcript.stats.bytes_read, source.len() as u64);
    }

    #[test]
    fn strict_transcript_utf8_rejects_invalid_and_incomplete_sequences() {
        let invalid: &[&[u8]] = &[
            b"\xff",
            b"\xc0\xaf",
            b"\xe0\x80\x80",
            b"\xed\xa0\x80",
            b"\xf4\x90\x80\x80",
            b"\xf5\x80\x80\x80",
            b"\x80",
            b"\xc2A",
            b"\xe4\xb8",
            b"\xf0\x9f\xa6",
        ];
        for bytes in invalid {
            for split in 0..=bytes.len() {
                let mut utf8 = Utf8Pending::default();
                let result = utf8
                    .push(&bytes[..split])
                    .and_then(|()| utf8.push(&bytes[split..]))
                    .and_then(|()| utf8.finish());
                assert!(result.is_err(), "bytes={bytes:?}, split={split}");
            }
        }
    }

    #[test]
    fn strict_transcript_growth_after_the_stat_gate_is_bounded() {
        struct CountedRead {
            bytes: std::io::Cursor<Vec<u8>>,
            count: std::rc::Rc<std::cell::Cell<usize>>,
        }
        impl Read for CountedRead {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                let count = self.bytes.read(buffer)?;
                self.count.set(self.count.get() + count);
                Ok(count)
            }
        }
        // A source that was admitted by stat may subsequently grow. The stream
        // parser must stop at budget+1, including an unterminated physical line.
        let count = std::rc::Rc::new(std::cell::Cell::new(0));
        let source = CountedRead {
            bytes: std::io::Cursor::new(vec![b'x'; 4096]),
            count: count.clone(),
        };
        let path = Path::new("grew-child.jsonl");
        let error = read_transcript_stream(path, source, 64, true).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("grew-child.jsonl"), "{message}");
        assert!(
            message.contains("grew past the 64-byte read limit"),
            "{message}"
        );
        assert_eq!(count.get(), 65, "the underlying source stays bounded");
    }

    #[test]
    fn strict_transcript_budget_sentinel_does_not_turn_valid_unicode_into_invalid_utf8() {
        // Both limits force Take's sentinel to cut a complete source character.
        // This is a grown source, not a source containing invalid UTF-8.
        for (source, budget) in [("中".as_bytes(), 1), ("🦀".as_bytes(), 2)] {
            let error = read_transcript_stream(
                Path::new("unicode-grown-child.jsonl"),
                std::io::Cursor::new(source),
                budget,
                true,
            )
            .unwrap_err();
            let message = format!("{error:#}");
            assert!(message.contains("read limit; reading stopped"), "{message}");
            assert!(!message.contains("valid UTF-8"), "{message}");
        }
    }

    /// Legacy `stripBOM` parity (`src/utils/jsonRead.ts`, probed under bun):
    /// a leading document BOM is stripped, so the first entry loads with an
    /// empty quarantine. A BOM mid-document (start of a later line) is NOT
    /// stripped per line — that line stays malformed and is quarantined,
    /// while the following intact line still loads. Without the strip, the
    /// BOM line's `serde_json::from_str` fails and the whole first entry is
    /// lost; before the fix this test's zero-quarantine and zero-entry
    /// assertions fail.
    #[test]
    fn document_bom_is_stripped_from_first_entry_only() {
        let line = json!({
            "type": "user",
            "uuid": "11111111-1111-1111-1111-111111111111",
            "parentUuid": null,
            "sessionId": "11111111-1111-1111-1111-111111111111",
            "timestamp": "2026-11-06T00:00:00.000Z",
            "message": {"role": "user", "content": "hello"},
        })
        .to_string();
        let transcript = parse_transcript(Path::new("bom.jsonl"), &format!("\u{FEFF}{line}\n"));
        assert_eq!(transcript.entries.len(), 1, "{transcript:?}");
        assert!(
            transcript.quarantine.is_empty(),
            "{:?}",
            transcript.quarantine
        );
        assert_eq!(
            transcript.entries[0].uuid.as_deref(),
            Some("11111111-1111-1111-1111-111111111111")
        );

        // Mid-document BOM: only the BOM-prefixed line is quarantined.
        let mixed = format!("{line}\n\u{FEFF}{line}");
        let transcript = parse_transcript(Path::new("bom.jsonl"), &mixed);
        assert_eq!(transcript.entries.len(), 1, "{transcript:?}");
        assert_eq!(
            transcript.quarantine.len(),
            1,
            "{:?}",
            transcript.quarantine
        );
        assert_eq!(transcript.quarantine[0].line, 2);

        // The picker head scan sees the first prompt through the BOM too.
        let head = format!(
            "\u{FEFF}{}",
            json!({"type": "user", "message": {"role": "user", "content": "bom prompt"}})
        );
        assert_eq!(
            extract_first_prompt_from_head(&head, &|_| false),
            "bom prompt"
        );
    }

    #[test]
    fn legacy_tool_search_reference_arrays_replay_without_string_flattening() {
        let entry = parse_entry(&json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"s1","content":[{"type":"tool_reference","tool_name":"mcp__one__read"}]}]}}).to_string(), 1).unwrap();
        let (blocks, dropped) = entry.replay_blocks();
        assert!(dropped.is_empty());
        assert!(
            matches!(&blocks[0], ContentBlock::ToolReferences { id, names } if id == "s1" && names == &["mcp__one__read"])
        );
        let text_entry = parse_entry(&json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"s1","content":"[{\"type\":\"tool_reference\",\"tool_name\":\"fake\"}]"}]}}).to_string(), 1).unwrap();
        assert!(matches!(
            text_entry.replay_blocks().0[0],
            ContentBlock::ToolResult(_)
        ));
    }

    #[test]
    fn native_jsonl_mirror_preserves_tools_pixels_and_private_reasoning_on_resume() {
        use crate::provider_types::ApiFormat;

        let dir = crate::test_support::tempdir();
        let message = |role: &str, content| RichMessage {
            role: role.into(),
            content,
            is_meta: None,
        };
        let call = |id: &str, name: &str| {
            ContentBlock::ToolUse(ToolCall {
                id: id.into(),
                name: name.into(),
                input: json!({}),
            })
        };
        let image = json!({"type":"image", "source":{"type":"base64", "media_type":"image/png", "data":"iVBORw0KGgo="}});
        let caption = json!({"type":"text", "text":"caption"});
        let mut original = Session::new(None);
        original.metadata.cwd = Some(dir.path().to_string_lossy().into_owned());
        original.record_rich_provider(ApiFormat::Openai);
        original.messages = vec![Message::user("inspect"), Message::assistant("done".into())];
        original.rich_history = vec![
            RichMessage::meta_user(format!(
                "{}:\n- example\n</system-reminder>",
                crate::session::SKILL_LISTING_REMINDER_PREFIX
            )),
            RichMessage::user("inspect"),
            message(
                "assistant",
                vec![
                    ContentBlock::Reasoning("private draft".into()),
                    ContentBlock::Text("Looking for a tool.".into()),
                    call("lookup", "ToolSearch"),
                ],
            ),
            message(
                "user",
                vec![ContentBlock::ToolReferences {
                    id: "lookup".into(),
                    names: vec!["Read".into()],
                }],
            ),
            message(
                "assistant",
                vec![
                    call("picture", "Read"),
                    call("command", "Bash"),
                    call("failed", "Read"),
                    call("echo", "mcp__test__echo"),
                ],
            ),
            RichMessage::tool_results([
                ToolResult::blocks(
                    "picture",
                    "Image read",
                    vec![image.clone(), caption.clone()],
                ),
                ToolResult::sent("command", "ok", false),
                ToolResult::failure("failed", "missing"),
                ToolResult::mcp("echo", &json!([caption]), false),
            ]),
            message(
                "assistant",
                vec![
                    ContentBlock::Reasoning("private summary".into()),
                    ContentBlock::Text("done".into()),
                ],
            ),
        ];

        let file = write_legacy_transcript(&dir.path().join("legacy"), &original).unwrap();
        let source = fs::read(&file).unwrap();
        let mut restored = import(&file, None).unwrap();
        assert_eq!(json!(restored.messages), json!(original.messages));
        let record = restored
            .transcript
            .iter()
            .find(|row| {
                row.blocks
                    .iter()
                    .any(|b| b.tool_result_id() == Some("lookup"))
            })
            .unwrap();
        assert!(record.raw["sourceToolAssistantUUID"].is_string());
        restored.prepare_for_resume();
        let rich = restored
            .replay_history_for_provider(ApiFormat::Openai)
            .unwrap();
        let blocks: Vec<_> = rich.iter().flat_map(|row| row.content.iter()).collect();
        assert!(blocks.iter().any(|block| matches!(block, ContentBlock::ToolReferences { id, names } if id == "lookup" && names == &["Read"])));
        assert!(blocks.iter().any(
            |block| matches!(block, ContentBlock::Reasoning(text) if text == "private summary")
        ));
        let results: Vec<_> = blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolResult(result) => Some(result.anthropic_block()),
                _ => None,
            })
            .collect();
        assert_eq!(results.len(), 4);
        assert_eq!(results[0]["tool_use_id"], "picture");
        assert_eq!(results[0]["content"], json!([image, caption]));
        assert!(results[0].get("is_error").is_none());
        assert_eq!(results[1]["is_error"], false);
        assert_eq!(results[2]["is_error"], true);
        assert_eq!(results[3]["content"], json!([caption]));
        assert!(
            restored
                .replay_history_for_provider(ApiFormat::OpenaiResponses)
                .is_err()
        );
        assert_eq!(fs::read(&file).unwrap(), source);

        // An unknown or mixed origin cannot authorize replay of unsigned reasoning.
        for replacement in [Value::Null, json!("openai_responses")] {
            let mut rows: Vec<Value> = std::str::from_utf8(&source)
                .unwrap()
                .lines()
                .map(|s| serde_json::from_str(s).unwrap())
                .collect();
            rows.iter_mut()
                .find(|row| row["type"] == "assistant")
                .unwrap()["codenessApiFormat"] = replacement;
            let other = dir.path().join("mixed.jsonl");
            fs::write(
                &other,
                rows.iter()
                    .map(Value::to_string)
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
            .unwrap();
            let mixed = import(&other, None).unwrap();
            assert!(mixed.metadata.rich_provider.is_none());
            assert!(
                mixed
                    .replay_history_for_provider(ApiFormat::Openai)
                    .is_err()
            );
        }
    }

    // --- existing text-only importer contract ------------------------------

    /// The transcript half of `ToolResult::content_blocks`: an image block must
    /// survive save → load → re-encode, because the flattener that keeps the
    /// text-only contract (`flatten_tool_result`) renders an image as the literal
    /// `"[image]"`, so a resumed session would re-send a string where the wire had
    /// pixels — the same wall, arriving by the persistence door.
    ///
    /// Written as a real round trip rather than a call into `replay_blocks` alone:
    /// the entry is assembled the way the write path assembles it
    /// (`ToolResult::anthropic_block` inside a `message.content` array, exactly as
    /// `subagent_runner.rs`'s `append_tool_results` does), serialized with
    /// `TranscriptWrite::to_line`, then parsed back with `parse_entry`.
    #[test]
    fn an_image_tool_result_block_survives_save_and_reload() {
        let result = crate::tools::ToolResult::blocks(
            "toolu_pic",
            "image read: the pixels travelled as a block",
            vec![json!({
                "type": "image",
                "source": {"type": "base64", "data": "iVBORw0KGgo=", "media_type": "image/png"},
            })],
        );
        let block = result.anthropic_block();
        // The array is what got persisted, and the write path is what carries it.
        assert!(block["content"].is_array(), "{block}");
        let line = TranscriptWrite::new(EntryKind::User, "u1", "2026-10-26T00:00:00.000Z")
            .field(
                "message",
                json!({"role": "user", "content": [block.clone()]}),
            )
            .to_line()
            .expect("the entry serializes");

        let entry = parse_entry(&line, 1).expect("the line parses back");
        let (blocks, dropped) = entry.replay_blocks();
        assert!(dropped.is_empty(), "{dropped:?}");
        let ContentBlock::ToolResult(loaded) = &blocks[0] else {
            panic!("expected a tool_result back, got {:?}", blocks[0]);
        };
        // The whole point: the reloaded result still carries the ARRAY, and
        // re-encoding it reproduces the persisted block exactly.
        let recovered = loaded
            .content_blocks
            .as_ref()
            .unwrap_or_else(|| panic!("THE ROUND TRIP LOST THE ARRAY: {loaded:?}"));
        assert_eq!(
            recovered,
            &vec![json!({
                "type": "image",
                "source": {"data": "iVBORw0KGgo=", "media_type": "image/png", "type": "base64"},
            })],
            "the recovered block is not the persisted one (compared as Values: this \
             build sorts object keys, so member ORDER cannot be pinned)"
        );
        assert_eq!(
            loaded.anthropic_block(),
            block,
            "round trip changed the wire"
        );
        // And the text half is the lossy summary, NOT the payload — proving the
        // array is what carries the pixels and the summary is only a description.
        assert_eq!(loaded.content, "[image]");
        assert!(!loaded.content.contains("iVBORw0KGgo="));
        assert!(!loaded.is_error);
    }

    /// The boundary of that recovery, pinned so it cannot silently widen: a
    /// tool_result whose array holds ONLY text keeps today's string form, because
    /// for text the projection loses nothing and re-emitting an array would change
    /// byte shapes this build's existing pins record.
    #[test]
    fn a_pure_text_content_array_keeps_the_string_form_on_reload() {
        let line = json!({
            "type": "user",
            "message": {"role": "user", "content": [{
                "type": "tool_result", "tool_use_id": "t1",
                "content": [{"type": "text", "text": "hello"}],
            }]}
        })
        .to_string();
        let entry = parse_entry(&line, 1).unwrap();
        let (blocks, _) = entry.replay_blocks();
        let ContentBlock::ToolResult(loaded) = &blocks[0] else {
            panic!("{:?}", blocks[0]);
        };
        assert_eq!(loaded.content, "hello");
        assert_eq!(
            loaded.content_blocks, None,
            "a text-only array must not be recovered as blocks"
        );
    }

    /// The OTHER persistence path, pinned separately because it works by a
    /// different mechanism: the Rust-native session file stores
    /// `RichMessage`s through serde (`session.rs`'s `rich_history`), not through
    /// the legacy transcript line, so its round trip is `Serialize`/`Deserialize`
    /// on `ToolResult` itself rather than write→parse→replay.
    ///
    /// `content_blocks` carries `#[serde(default, skip_serializing_if)]`, so the
    /// two properties that matter are: a session file written BEFORE this field
    /// existed still loads (`None`, everything else intact), and a block-bearing
    /// result survives a save/load with the array byte-preserved. The first is
    /// the resume-safety case the `error_flag` field above documents the same way.
    #[test]
    fn a_native_session_tool_result_round_trips_the_array_and_old_files_still_load() {
        let result = crate::tools::ToolResult::blocks(
            "toolu_native",
            "summary text",
            vec![json!({
                "type": "image",
                "source": {"type": "base64", "data": "iVBORw0KGgo=", "media_type": "image/png"},
            })],
        );
        let message = crate::api::RichMessage {
            is_meta: None,
            role: "user".to_owned(),
            content: vec![ContentBlock::ToolResult(result.clone())],
        };
        let stored = serde_json::to_string(&message).expect("the session entry serializes");
        // On the wire the field is skipped when absent, so an old file must not
        // gain one — and here it is present, which is what the loader needs.
        assert!(stored.contains("content_blocks"), "{stored}");
        let loaded: crate::api::RichMessage =
            serde_json::from_str(&stored).expect("the session entry loads back");
        let ContentBlock::ToolResult(back) = &loaded.content[0] else {
            panic!("{:?}", loaded.content[0]);
        };
        assert_eq!(
            back, &result,
            "the array did not survive the native session"
        );
        // And it still produces legacy's array on the wire after the load.
        assert!(back.anthropic_block()["content"].is_array(), "{back:?}");

        // A pre-`content_blocks` session line: no key at all. `default` must
        // supply `None` rather than fail the whole resume.
        let legacy_line = r#"{"role":"user","content":[{"ToolResult":{"id":"t1","content":"old","is_error":false}}]}"#;
        let old: crate::api::RichMessage =
            serde_json::from_str(legacy_line).expect("an old session file still loads");
        let ContentBlock::ToolResult(back) = &old.content[0] else {
            panic!("{:?}", old.content[0]);
        };
        assert_eq!(back.content_blocks, None);
        assert_eq!(back.content, "old");
        assert!(!back.is_error);
        // Which is the STRING wire shape, unchanged — the field is additive for
        // every result that predates it.
        assert!(back.anthropic_block()["content"].is_string());
    }

    /// The backward-compat half of `isMeta`, beside the `content_blocks` pins
    /// above for the same reason: an old transcript line predates the key.
    ///
    /// Two properties, because the field sits on two persistence paths:
    ///
    /// 1. A legacy transcript LINE with no `isMeta` still parses. This is the
    ///    one whose absence let the port read a key it could never write — the
    ///    reader (`TranscriptEntry::is_meta`, `TurnMessage::from_value`) existed
    ///    while `RichMessage` had no such field, so nothing proved that a
    ///    file written before the field still loaded.
    /// 2. The native session file's `RichMessage` gains nothing on reload: a
    ///    message loaded from an old JSONL and re-saved must be byte-identical,
    ///    which is what `skip_serializing_if = "Option::is_none"` guarantees.
    #[test]
    fn an_old_transcript_line_without_ismeta_still_parses() {
        // A pre-`isMeta` user turn, exactly as the TypeScript CLI wrote it.
        let line = json!({
            "type": "user",
            "sessionId": "legacy-old",
            "message": {"role": "user", "content": "hello"}
        })
        .to_string();
        let entry = parse_entry(&line, 1).expect("an old transcript line still parses");
        assert!(
            !entry.is_meta,
            "a line with no isMeta key must read as non-meta, not fail"
        );
        assert_eq!(entry.kind.as_legacy(), "user");
        // The whole-line parse (not just `parse_entry`) must accept it too.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.jsonl");
        let source = concat!(
            "{\"type\":\"user\",\"uuid\":\"old-1\",\"sessionId\":\"legacy-old\",\"message\":{\"role\":\"user\",\"content\":\"hello\"}}\n",
            "{\"type\":\"assistant\",\"uuid\":\"old-2\",\"parentUuid\":\"old-1\",\"sessionId\":\"legacy-old\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"hi\"}]}}\n"
        );
        fs::write(&path, source).unwrap();
        let session = import(&path, None).expect("an old transcript imports");
        assert!(
            session.metadata.migration_warnings.iter().all(|warning| {
                !warning.contains("isMeta") && !warning.contains("invalid JSON")
            }),
            "{:?}",
            session.metadata.migration_warnings
        );
        assert!(
            session
                .rich_history
                .iter()
                .all(|message| message.is_meta.is_none()),
            "an old transcript has no meta turns, so none may be invented: {:?}",
            session.rich_history
        );

        // Path 2: the native session file. A `RichMessage` that came from that
        // old line reports `None` and re-serializes WITHOUT the key.
        let native = crate::api::RichMessage::user("hello");
        assert_eq!(native.is_meta, None);
        let saved = serde_json::to_string(&native).expect("the native message serializes");
        assert!(
            !saved.contains("isMeta"),
            "an old session must not gain the key on re-save: {saved}"
        );
        let loaded: crate::api::RichMessage =
            serde_json::from_str(&saved).expect("the native message loads back");
        assert_eq!(loaded.is_meta, None);
    }

    /// The other direction of the same path: a transcript that DOES carry
    /// `"isMeta":true` imports as a meta turn rather than being flattened.
    ///
    /// This is the one production writer in the port — legacy persists the flag
    /// and re-reads it on resume (`src/utils/messages.ts:765`/`:810` spread
    /// `isMeta` back onto every normalized message, and
    /// `sessionStoragePortable.ts:147` skips those lines when looking for real
    /// turns), so dropping it during import silently turned an injected turn
    /// into a human one. It is pinned separately from the negative case above so
    /// each fails for its own reason.
    #[test]
    fn importing_a_transcript_preserves_a_meta_turn() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy-meta.jsonl");
        let source = concat!(
            "{\"type\":\"user\",\"uuid\":\"m-1\",\"sessionId\":\"legacy-meta\",\"isMeta\":true,\"message\":{\"role\":\"user\",\"content\":\"hook feedback\"}}\n",
            "{\"type\":\"user\",\"uuid\":\"m-2\",\"parentUuid\":\"m-1\",\"sessionId\":\"legacy-meta\",\"message\":{\"role\":\"user\",\"content\":\"real question\"}}\n"
        );
        fs::write(&path, source).unwrap();
        let session = import(&path, None).expect("a meta transcript imports");
        let meta: Vec<&crate::api::RichMessage> = session
            .rich_history
            .iter()
            .filter(|message| message.is_meta == Some(true))
            .collect();
        assert_eq!(
            meta.len(),
            1,
            "exactly the injected turn is meta: {:?}",
            session.rich_history
        );
        // The non-meta neighbour stays `None` — not `Some(false)` — so it
        // re-serializes byte-identically to the line it came from.
        assert!(
            session
                .rich_history
                .iter()
                .any(|message| message.is_meta.is_none()),
            "{:?}",
            session.rich_history
        );
        // And the flag survives a save/load through the native session file.
        let saved = serde_json::to_string(&meta[0]).unwrap();
        assert!(saved.contains(r#""isMeta":true"#), "{saved}");
        let reloaded: crate::api::RichMessage = serde_json::from_str(&saved).unwrap();
        assert_eq!(reloaded.is_meta, Some(true));
    }

    /// `document` is the other block type the flattener destroys, so the recovery
    /// covers it too — and its absence from `TranscriptBlock`'s replay of a bare
    /// `document` BLOCK (vs inside a tool_result) is the reason the filter names
    /// both rather than only `image`.
    #[test]
    fn a_document_tool_result_block_also_survives_reload() {
        let line = json!({
            "type": "user",
            "message": {"role": "user", "content": [{
                "type": "tool_result", "tool_use_id": "t2", "is_error": false,
                "content": [{"type": "document", "source": {"type": "base64", "data": "JVBER", "media_type": "application/pdf"}}],
            }]}
        })
        .to_string();
        let entry = parse_entry(&line, 1).unwrap();
        let (blocks, _) = entry.replay_blocks();
        let ContentBlock::ToolResult(loaded) = &blocks[0] else {
            panic!("{:?}", blocks[0]);
        };
        assert!(
            loaded
                .content_blocks
                .as_ref()
                .is_some_and(|blocks| blocks[0]["type"] == "document"),
            "the document payload was flattened away: {loaded:?}"
        );
        assert_eq!(loaded.content, "[document]");
    }

    #[test]
    fn imports_text_messages_without_touching_the_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.jsonl");
        let source = concat!(
            "{\"type\":\"user\",\"sessionId\":\"legacy-1\",\"cwd\":\"C:/work\",\"message\":{\"role\":\"user\",\"content\":\"hello\"}}\n",
            "{\"type\":\"assistant\",\"sessionId\":\"legacy-1\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"world\"}]}}\n"
        );
        fs::write(&path, source).unwrap();
        let before = fs::read(&path).unwrap();
        let session = convert(&path, None).unwrap();
        assert_eq!(session.id, "legacy-1");
        assert_eq!(session.messages.len(), 2);
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn imports_latest_branch_and_title_without_flattening_siblings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.jsonl");
        let source = concat!(
            "{\"type\":\"user\",\"uuid\":\"root\",\"parentUuid\":null,\"sessionId\":\"branch\",\"message\":{\"content\":\"start\"}}\n",
            "{\"type\":\"assistant\",\"uuid\":\"sibling\",\"parentUuid\":\"root\",\"message\":{\"content\":[{\"type\":\"tool_use\"}]}}\n",
            "{\"type\":\"assistant\",\"uuid\":\"leaf\",\"parentUuid\":\"root\",\"message\":{\"content\":\"latest\"}}\n",
            "{\"type\":\"custom-title\",\"sessionId\":\"branch\",\"customTitle\":\"Renamed\"}\n",
            "{\"type\":\"tag\",\"sessionId\":\"branch\",\"tag\":\"release\"}\n"
        );
        fs::write(&path, source).unwrap();
        let session = convert(&path, None).unwrap();
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.name.as_deref(), Some("Renamed"));
        assert_eq!(session.metadata.tag.as_deref(), Some("release"));
        assert!(
            session
                .metadata
                .migration_warnings
                .iter()
                .any(|warning| warning.contains("outside the latest"))
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), source);
    }

    #[test]
    fn rejects_unsupported_ancestor_in_latest_chain() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.jsonl");
        fs::write(&path, concat!(
            "{\"type\":\"user\",\"sessionId\":\"linked\",\"uuid\":\"root\",\"parentUuid\":null,\"message\":{\"content\":\"hi\"}}\n",
            "{\"type\":\"progress\",\"uuid\":\"skipped\",\"parentUuid\":\"root\"}\n",
            "{\"type\":\"assistant\",\"uuid\":\"leaf\",\"parentUuid\":\"skipped\",\"message\":{\"content\":\"bye\"}}\n"
        )).unwrap();
        assert!(
            convert(&path, None)
                .unwrap_err()
                .to_string()
                .contains("unsupported entry")
        );
    }

    #[test]
    fn rejects_tool_blocks_instead_of_flattening_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.jsonl");
        fs::write(&path, r#"{"type":"assistant","sessionId":"legacy-2","message":{"content":[{"type":"tool_use","id":"t1"}]}}"#).unwrap();
        assert!(
            convert(&path, None)
                .unwrap_err()
                .to_string()
                .contains("cannot represent")
        );
    }

    #[test]
    fn rejects_image_and_tool_result_blocks_without_modifying_source_or_creating_session() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("legacy.jsonl");
        let locator = crate::session::SessionLocator::new(dir.path()).unwrap();
        for (kind, block) in [
            (
                "image",
                r#"{"type":"image","source":{"type":"base64","data":"AA=="}}"#,
            ),
            (
                "tool_result",
                r#"{"type":"tool_result","tool_use_id":"t1","content":"ok"}"#,
            ),
        ] {
            let text = format!(
                r#"{{"type":"user","sessionId":"legacy-rich","message":{{"content":[{block}]}}}}"#
            );
            fs::write(&source, &text).unwrap();
            let error = locator
                .migrate_jsonl(&source, None)
                .unwrap_err()
                .to_string();
            assert!(error.contains("cannot represent"), "{kind}: {error}");
            assert_eq!(fs::read_to_string(&source).unwrap(), text);
            assert!(!dir.path().join("sessions/legacy-rich.json").exists());
        }
    }

    #[test]
    fn migrated_plain_text_can_be_reloaded_and_extended_as_native_history() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("legacy.jsonl");
        fs::write(&source, concat!(
            "{\"type\":\"user\",\"sessionId\":\"legacy-plain\",\"message\":{\"content\":\"hello\"}}\n",
            "{\"type\":\"assistant\",\"sessionId\":\"legacy-plain\",\"message\":{\"content\":\"world\"}}\n"
        )).unwrap();
        let locator = crate::session::SessionLocator::new(dir.path()).unwrap();
        let migrated = locator.migrate_jsonl(&source, None).unwrap();
        let mut loaded = locator.load(&migrated.id).unwrap();
        assert_eq!(loaded.rich_history.len(), 2);
        loaded.messages.push(Message::user("follow up"));
        locator.save(&loaded).unwrap();
        let restarted = crate::session::SessionLocator::new(dir.path()).unwrap();
        let loaded = restarted.load("legacy-plain").unwrap();
        assert_eq!(loaded.messages.len(), 3);
        assert_eq!(loaded.rich_history.len(), 3);
        assert_eq!(fs::read_to_string(&source).unwrap().lines().count(), 2);
    }

    #[test]
    fn rejects_broken_links_and_mixed_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.jsonl");
        fs::write(&path, r#"{"type":"user","sessionId":"one","uuid":"leaf","parentUuid":"lost","message":{"content":"hi"}}"#).unwrap();
        assert!(
            convert(&path, None)
                .unwrap_err()
                .to_string()
                .contains("missing ancestor")
        );
        fs::write(
            &path,
            concat!(
                "{\"type\":\"user\",\"sessionId\":\"one\",\"message\":{\"content\":\"hi\"}}\n",
                "{\"type\":\"user\",\"sessionId\":\"two\",\"message\":{\"content\":\"bye\"}}\n"
            ),
        )
        .unwrap();
        assert!(
            convert(&path, None)
                .unwrap_err()
                .to_string()
                .contains("different sessionId")
        );
    }

    #[test]
    fn rejects_parent_without_message_uuid() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("legacy.jsonl");
        let text = r#"{"type":"user","sessionId":"legacy-parent","parentUuid":"root","message":{"content":"hi"}}"#;
        fs::write(&source, text).unwrap();
        let error = convert(&source, None).unwrap_err().to_string();
        assert!(error.contains("parentUuid without uuid"));
        assert_eq!(fs::read_to_string(&source).unwrap(), text);
    }

    #[test]
    fn rejects_state_changing_metadata_without_writing_native_session() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("legacy.jsonl");
        let locator = crate::session::SessionLocator::new(dir.path()).unwrap();
        for kind in [
            "content-replacement",
            "file-history-snapshot",
            "compact-boundary",
        ] {
            let text = format!(
                "{{\"type\":\"user\",\"sessionId\":\"metadata-test\",\"message\":{{\"content\":\"hello\"}}}}\n{{\"type\":\"{kind}\"}}\n"
            );
            fs::write(&source, &text).unwrap();
            let error = locator
                .migrate_jsonl(&source, None)
                .unwrap_err()
                .to_string();
            assert!(error.contains("state-changing metadata"), "{kind}: {error}");
            assert_eq!(fs::read_to_string(&source).unwrap(), text);
            assert!(!dir.path().join("sessions/metadata-test.json").exists());
        }
    }

    #[test]
    fn explicit_id_allows_transcripts_without_session_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.jsonl");
        fs::write(&path, r#"{"type":"user","message":{"content":"hello"}}"#).unwrap();
        assert_eq!(convert(&path, Some("imported")).unwrap().id, "imported");
    }

    /// `convert` no longer buffers the whole file: the reader consumes one
    /// physical line at a time from a `BufReader`, so a transcript spread over
    /// many chunks still parses and the digest covers every raw byte, exactly
    /// like the old whole-file read.
    #[test]
    fn convert_streams_a_transcript_larger_than_a_single_read_chunk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.jsonl");
        let mut source = String::from(
            "{\"type\":\"user\",\"sessionId\":\"streamed\",\"message\":{\"content\":\"hello\"}}\n\
             {\"type\":\"assistant\",\"sessionId\":\"streamed\",\"message\":{\"content\":\"world\"}}\n",
        );
        // Blank lines are read (and digested) before being skipped. Far more
        // than one BufReader fill forces many `read_until` iterations.
        source.push_str(&"\n".repeat(200_000));
        fs::write(&path, &source).unwrap();

        let session = convert(&path, None).unwrap();
        assert_eq!(session.id, "streamed");
        assert_eq!(session.messages.len(), 2);
        assert_eq!(
            session.metadata.migration_source_digest.as_deref(),
            Some(migration_source_digest(source.as_bytes()).as_str()),
            "the streaming reader must digest every raw byte"
        );
        // `import` streams the same file; both importers must agree on identity.
        let imported = import(&path, None).unwrap();
        assert_eq!(
            imported.metadata.migration_source_digest,
            session.metadata.migration_source_digest
        );
    }

    #[test]
    fn convert_refuses_an_oversized_transcript_without_reading_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oversized.jsonl");
        let file = fs::File::create(&path).unwrap();
        file.set_len(MAX_TRANSCRIPT_READ_BYTES + 1).unwrap();
        drop(file);
        let before = fs::metadata(&path).unwrap().len();

        let error = convert(&path, None).unwrap_err().to_string();
        assert!(
            error.contains(&format!(
                "above the {MAX_TRANSCRIPT_READ_BYTES}-byte read limit"
            )),
            "{error}"
        );
        assert!(error.contains("was not read"), "{error}");
        assert_eq!(
            fs::metadata(&path).unwrap().len(),
            before,
            "a refused read must leave the source untouched"
        );
    }

    /// The streaming reader keeps `fs::read_to_string`'s strict UTF-8
    /// contract: a transcript that is not valid UTF-8 is refused, not lossily
    /// decoded, and the source stays byte-identical.
    #[test]
    fn convert_still_rejects_invalid_utf8() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("invalid.jsonl");
        let mut bytes =
            b"{\"type\":\"user\",\"sessionId\":\"strict\",\"message\":{\"content\":\"hi\"}}\n"
                .to_vec();
        bytes.extend_from_slice(&[0xff, 0xfe, b'\n']);
        fs::write(&path, &bytes).unwrap();

        let error = convert(&path, None).unwrap_err().to_string();
        assert!(error.contains("valid UTF-8"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn convert_streams_bom_and_crlf_with_the_same_rules_as_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bom-crlf.jsonl");
        let source = concat!(
            "\u{FEFF}{\"type\":\"user\",\"sessionId\":\"bom\",\"message\":{\"content\":\"first\"}}\r\n",
            "{\"type\":\"assistant\",\"sessionId\":\"bom\",\"message\":{\"content\":\"second\"}}\r\n",
            "   \r\n",
            "{\"type\":\"user\",\"sessionId\":\"bom\",\"message\":{\"content\":\"third\"}}"
        );
        fs::write(&path, source).unwrap();

        let session = convert(&path, None).unwrap();
        assert_eq!(session.messages.len(), 3);
        assert_eq!(session.messages[0].content, "first");
        assert_eq!(session.messages[2].content, "third");
        assert_eq!(
            session.metadata.migration_source_digest.as_deref(),
            Some(migration_source_digest(source.as_bytes()).as_str()),
            "the BOM is part of the digested source bytes"
        );
    }

    // --- full entry model --------------------------------------------------

    #[test]
    fn quarantines_broken_lines_and_keeps_the_rest_readable() {
        let text = concat!(
            "{\"type\":\"user\",\"uuid\":\"a\",\"parentUuid\":null,\"sessionId\":\"s\",\"message\":{\"content\":\"hi\"}}\n",
            "{\"type\":\"assistant\",\"uuid\":\"b\",\"parentUuid\":\"a\",\"sessionId\":\"s\",\"message\":{\"content\":\"hello\"}}\n",
            "{\"type\":\"user\",\"uuid\":\"c\",\"parentUuid\":\"b\",\"sessionId\":\"s\"}\n",
            "{not json}\n",
            "{\"no\":\"type\"}\n",
            "{\"type\":\"assistant\",\"uuid\":\"a\",\"parentUuid\":\"b\",\"sessionId\":\"s\",\"message\":{\"content\":\"dup\"}}\n",
            "{\"type\":\"progress\",\"uuid\":\"p\",\"parentUuid\":\"b\"}\n",
            "{\"type\":\"assistant\",\"uuid\":\"d\",\"parentUuid\":\"p\",\"sessionId\":\"s\",\"message\":{\"content\":\"after progress\"}}\n"
        );
        let transcript = parse_transcript(Path::new("fixture.jsonl"), text);
        assert_eq!(transcript.entries.len(), 4);
        assert_eq!(transcript.quarantine.len(), 4);
        assert!(
            transcript.quarantine[0]
                .reason
                .contains("no message content")
        );
        assert!(transcript.quarantine[1].reason.contains("invalid JSON"));
        assert!(
            transcript.quarantine[2]
                .reason
                .contains("no string \"type\"")
        );
        assert!(transcript.quarantine[3].reason.contains("duplicate uuid"));
        assert!(
            transcript
                .quarantine
                .iter()
                .all(|entry| !entry.raw.is_empty())
        );
    }

    #[test]
    fn duplicate_uuid_is_quarantined_rather_than_overwriting_the_first() {
        let text = concat!(
            "{\"type\":\"user\",\"uuid\":\"same\",\"sessionId\":\"s\",\"message\":{\"content\":\"first\"}}\n",
            "{\"type\":\"user\",\"uuid\":\"same\",\"sessionId\":\"s\",\"message\":{\"content\":\"second\"}}\n"
        );
        let transcript = parse_transcript(Path::new("fixture.jsonl"), text);
        assert_eq!(transcript.entries.len(), 1);
        assert_eq!(transcript.entries[0].text_content(), "first");
        assert_eq!(transcript.quarantine.len(), 1);
        assert!(transcript.quarantine[0].reason.contains("duplicate uuid"));
    }

    #[test]
    fn parent_chain_bridges_legacy_progress_entries() {
        let text = concat!(
            "{\"type\":\"user\",\"uuid\":\"root\",\"parentUuid\":null,\"sessionId\":\"s\",\"message\":{\"content\":\"start\"}}\n",
            "{\"type\":\"progress\",\"uuid\":\"p1\",\"parentUuid\":\"root\"}\n",
            "{\"type\":\"assistant\",\"uuid\":\"leaf\",\"parentUuid\":\"p1\",\"sessionId\":\"s\",\"message\":{\"content\":\"done\"}}\n"
        );
        let transcript = parse_transcript(Path::new("fixture.jsonl"), text);
        let chain = transcript.conversation_chain();
        assert_eq!(chain.len(), 2);
        assert_eq!(transcript.entries[chain[0]].text_content(), "start");
        assert_eq!(transcript.entries[chain[1]].text_content(), "done");
    }

    #[test]
    fn cycle_truncates_the_chain_instead_of_looping_forever() {
        let text = concat!(
            "{\"type\":\"user\",\"uuid\":\"a\",\"parentUuid\":\"b\",\"sessionId\":\"s\",\"message\":{\"content\":\"a\"}}\n",
            "{\"type\":\"assistant\",\"uuid\":\"b\",\"parentUuid\":\"a\",\"sessionId\":\"s\",\"message\":{\"content\":\"b\"}}\n"
        );
        let transcript = parse_transcript(Path::new("fixture.jsonl"), text);
        let chain = transcript.conversation_chain();
        assert!(chain.len() <= 2);
    }

    #[test]
    fn recovers_parallel_sibling_tool_calls_and_their_results() {
        let text = concat!(
            "{\"type\":\"user\",\"uuid\":\"u1\",\"parentUuid\":null,\"sessionId\":\"s\",\"message\":{\"content\":\"go\"}}\n",
            "{\"type\":\"assistant\",\"uuid\":\"a1\",\"parentUuid\":\"u1\",\"sessionId\":\"s\",\"message\":{\"id\":\"m1\",\"content\":[{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"Read\",\"input\":{}}]}}\n",
            "{\"type\":\"assistant\",\"uuid\":\"a2\",\"parentUuid\":\"a1\",\"sessionId\":\"s\",\"message\":{\"id\":\"m1\",\"content\":[{\"type\":\"tool_use\",\"id\":\"t2\",\"name\":\"Glob\",\"input\":{}}]}}\n",
            "{\"type\":\"user\",\"uuid\":\"r1\",\"parentUuid\":\"a1\",\"sessionId\":\"s\",\"message\":{\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"t1\",\"content\":\"one\"}]}}\n",
            "{\"type\":\"user\",\"uuid\":\"r2\",\"parentUuid\":\"a2\",\"sessionId\":\"s\",\"message\":{\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"t2\",\"content\":\"two\"}]}}\n",
            "{\"type\":\"assistant\",\"uuid\":\"a3\",\"parentUuid\":\"r1\",\"sessionId\":\"s\",\"message\":{\"content\":\"done\"}}\n"
        );
        let transcript = parse_transcript(Path::new("fixture.jsonl"), text);
        let chain = transcript.conversation_chain();
        let recovered: Vec<&str> = chain
            .iter()
            .flat_map(|index| transcript.entries[*index].blocks.iter())
            .filter_map(TranscriptBlock::tool_result_id)
            .collect();
        // Both parallel tool results survive the single-parent walk.
        assert!(recovered.contains(&"t1"));
        assert!(recovered.contains(&"t2"));
        let texts: Vec<String> = chain
            .iter()
            .map(|index| transcript.entries[*index].text_content())
            .collect();
        assert!(texts.iter().any(|text| text == "done"));
        assert!(texts.iter().any(|text| text == "go"));
    }

    #[test]
    fn collects_session_scoped_metadata_with_last_write_wins() {
        let text = concat!(
            "{\"type\":\"user\",\"uuid\":\"a\",\"sessionId\":\"s\",\"cwd\":\"C:/work\",\"gitBranch\":\"main\",\"version\":\"1.2.3\",\"message\":{\"content\":\"hi\"}}\n",
            "{\"type\":\"custom-title\",\"sessionId\":\"s\",\"customTitle\":\"Old\"}\n",
            "{\"type\":\"ai-title\",\"sessionId\":\"s\",\"aiTitle\":\"Generated\"}\n",
            "{\"type\":\"custom-title\",\"sessionId\":\"s\",\"customTitle\":\"New\"}\n",
            "{\"type\":\"tag\",\"sessionId\":\"s\",\"tag\":\"release\"}\n",
            "{\"type\":\"mode\",\"sessionId\":\"s\",\"mode\":\"coordinator\"}\n",
            "{\"type\":\"pr-link\",\"sessionId\":\"s\",\"prNumber\":42,\"prUrl\":\"https://example.test/42\",\"prRepository\":\"o/r\"}\n",
            "{\"type\":\"summary\",\"leafUuid\":\"a\",\"summary\":\"did things\"}\n"
        );
        let transcript = parse_transcript(Path::new("fixture.jsonl"), text);
        assert_eq!(transcript.metadata.title(), Some("New"));
        assert_eq!(transcript.metadata.ai_title.as_deref(), Some("Generated"));
        assert_eq!(transcript.metadata.tag.as_deref(), Some("release"));
        assert_eq!(transcript.metadata.cwd.as_deref(), Some("C:/work"));
        assert_eq!(transcript.metadata.git_branch.as_deref(), Some("main"));
        assert_eq!(transcript.metadata.version.as_deref(), Some("1.2.3"));
        assert_eq!(transcript.metadata.mode.as_deref(), Some("coordinator"));
        assert_eq!(transcript.metadata.pr_number, Some(42));
        assert_eq!(transcript.summary_for("a"), Some("did things"));
    }

    #[test]
    fn ai_title_never_overrides_a_user_rename() {
        let text = concat!(
            "{\"type\":\"custom-title\",\"sessionId\":\"s\",\"customTitle\":\"Mine\"}\n",
            "{\"type\":\"ai-title\",\"sessionId\":\"s\",\"aiTitle\":\"Theirs\"}\n"
        );
        let transcript = parse_transcript(Path::new("fixture.jsonl"), text);
        assert_eq!(transcript.metadata.title(), Some("Mine"));
    }

    /// A legacy transcript stores a thinking block's `signature`, and a
    /// `redacted_thinking` block's opaque `data`. Folding both into one
    /// unsigned variant threw the credential away and turned redacted thinking
    /// into empty text, so a resumed session could not replay what it read.
    /// Now a signed block imports as `Thinking`, a signature-less one stays
    /// `Reasoning` (the model was never given a credential to replay), and a
    /// redacted block keeps its `data`.
    #[test]
    fn import_keeps_the_thinking_signature_and_redacted_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.jsonl");
        let source = concat!(
            "{\"type\":\"user\",\"uuid\":\"u1\",\"parentUuid\":null,\"sessionId\":\"s\",\"cwd\":\"C:/work\",\"message\":{\"content\":\"go\"}}\n",
            "{\"type\":\"assistant\",\"uuid\":\"a1\",\"parentUuid\":\"u1\",\"sessionId\":\"s\",\"message\":{\"content\":[{\"type\":\"thinking\",\"thinking\":\"secret plan\",\"signature\":\"sig-9\"},{\"type\":\"redacted_thinking\",\"data\":\"OPAQUE-BYTES\"},{\"type\":\"text\",\"text\":\"answer\"}]}}\n"
        );
        fs::write(&path, source).unwrap();
        let session = import(&path, None).unwrap();
        let assistant = session
            .rich_history
            .iter()
            .find(|message| message.role == "assistant")
            .expect("an assistant turn was imported");
        match &assistant.content[..] {
            [
                ContentBlock::Thinking {
                    thinking,
                    signature,
                },
                ContentBlock::RedactedThinking { data },
                ContentBlock::Text(text),
            ] => {
                assert_eq!(
                    (thinking.as_str(), signature.as_str()),
                    ("secret plan", "sig-9")
                );
                assert_eq!(data, "OPAQUE-BYTES");
                assert_eq!(text, "answer");
            }
            other => panic!("expected signed thinking, redacted data, text; got {other:?}"),
        }
    }

    /// The three `is_error` states a legacy transcript actually contains, and
    /// what a resume must send back for each. Measured over 56 real transcripts
    /// in `~/.claude/projects/E--agent-doge-code-main`:
    /// `tool_result` blocks with the key ABSENT (Read 7, Grep 2, an MCP tool 1,
    /// Agent 1), with `is_error:false` (PowerShell 32 — a completed command,
    /// `src/tools/PowerShellTool/PowerShellTool.tsx:434` `is_error: interrupted`),
    /// and with `is_error:true` (PowerShell 3 interrupted, Glob 2 errored).
    /// The parsed `TranscriptBlock` cannot tell "absent" from "false" (`:1180`
    /// defaults to `false`), so the raw entry is consulted to keep all three
    /// distinct across a resume.
    #[test]
    fn resume_keeps_the_three_is_error_states_distinct() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.jsonl");
        let source = concat!(
            "{\"type\":\"user\",\"uuid\":\"u1\",\"parentUuid\":null,\"sessionId\":\"tri\",\"cwd\":\"C:/work\",\"message\":{\"content\":\"go\"}}\n",
            "{\"type\":\"assistant\",\"uuid\":\"a1\",\"parentUuid\":\"u1\",\"sessionId\":\"tri\",\"message\":{\"id\":\"m1\",\"content\":[{\"type\":\"tool_use\",\"id\":\"t-absent\",\"name\":\"Read\",\"input\":{}},{\"type\":\"tool_use\",\"id\":\"t-false\",\"name\":\"PowerShell\",\"input\":{}},{\"type\":\"tool_use\",\"id\":\"t-true\",\"name\":\"Glob\",\"input\":{}}]}}\n",
            "{\"type\":\"user\",\"uuid\":\"r1\",\"parentUuid\":\"a1\",\"sessionId\":\"tri\",\"message\":{\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"t-absent\",\"content\":\"no key here\"},{\"type\":\"tool_result\",\"tool_use_id\":\"t-false\",\"content\":\"completed command\",\"is_error\":false},{\"type\":\"tool_result\",\"tool_use_id\":\"t-true\",\"content\":\"it failed\",\"is_error\":true}]}}\n"
        );
        fs::write(&path, source).unwrap();
        let session = import(&path, None).unwrap();
        let results = session
            .rich_history
            .iter()
            .find(|message| {
                message.role == "user"
                    && message
                        .content
                        .iter()
                        .any(|block| matches!(block, ContentBlock::ToolResult(_)))
            })
            .expect("the resumed user turn carries the tool results");
        let flags: Vec<(&str, Option<bool>)> = results
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolResult(result) => Some((
                    result.id.as_str(),
                    result.anthropic_block()["is_error"].as_bool(),
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            flags,
            vec![
                ("t-absent", None),
                ("t-false", Some(false)),
                ("t-true", Some(true))
            ],
            "a resume must reproduce the key state the transcript recorded"
        );
    }

    #[test]
    fn import_preserves_tool_and_thinking_blocks_and_the_source_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.jsonl");
        let source = concat!(
            "{\"type\":\"user\",\"uuid\":\"u1\",\"parentUuid\":null,\"sessionId\":\"rich\",\"cwd\":\"C:/work\",\"message\":{\"content\":\"read it\"}}\n",
            "{\"type\":\"assistant\",\"uuid\":\"a1\",\"parentUuid\":\"u1\",\"sessionId\":\"rich\",\"message\":{\"id\":\"m1\",\"content\":[{\"type\":\"thinking\",\"thinking\":\"consider\"},{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"Read\",\"input\":{\"file_path\":\"a.txt\"}}]}}\n",
            "{\"type\":\"user\",\"uuid\":\"r1\",\"parentUuid\":\"a1\",\"sessionId\":\"rich\",\"message\":{\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"t1\",\"content\":\"contents\"}]}}\n",
            "{\"type\":\"assistant\",\"uuid\":\"a2\",\"parentUuid\":\"r1\",\"sessionId\":\"rich\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"done\"}]}}\n",
            "{\"type\":\"tag\",\"sessionId\":\"rich\",\"tag\":\"work\"}\n"
        );
        fs::write(&path, source).unwrap();
        let before = fs::read(&path).unwrap();
        let session = import(&path, None).unwrap();
        assert_eq!(session.id, "rich");
        assert_eq!(session.metadata.tag.as_deref(), Some("work"));
        assert_eq!(session.metadata.cwd.as_deref(), Some("C:/work"));
        assert_eq!(session.messages.len(), 2);
        assert_eq!(session.transcript.len(), 4);
        let serialized = serde_json::to_string(&session.rich_history).unwrap();
        assert!(serialized.contains("consider"));
        assert!(serialized.contains("contents"));
        assert!(serialized.contains("a.txt"));
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn import_carries_the_transcript_git_branch_into_session_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy-branch.jsonl");
        fs::write(&path, concat!(
            "{\"type\":\"user\",\"uuid\":\"b1\",\"parentUuid\":null,\"sessionId\":\"branch-import\",\"gitBranch\":\"main\",\"message\":{\"content\":\"hi\"}}\n",
            "{\"type\":\"assistant\",\"uuid\":\"b2\",\"parentUuid\":\"b1\",\"gitBranch\":\"feature/x\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"ok\"}]}}\n"
        ))
        .unwrap();
        let session = import(&path, None).expect("a branch-tagged transcript imports");
        // Legacy's `LogOption.gitBranch` is `mostRecentLeaf.gitBranch`
        // (`sessionStorage.ts:3072`), so the latest entry's branch wins.
        assert_eq!(session.metadata.git_branch.as_deref(), Some("feature/x"));
        // It must survive the native save/load, which is what `/resume`'s
        // branch filter actually reads.
        let saved = serde_json::to_string(&session.metadata).unwrap();
        let reloaded: crate::session::SessionMetadata = serde_json::from_str(&saved).unwrap();
        assert_eq!(reloaded.git_branch.as_deref(), Some("feature/x"));
    }

    #[test]
    fn import_carries_the_last_worktree_state_entry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy-worktree.jsonl");
        fs::write(&path, concat!(
            "{\"type\":\"user\",\"uuid\":\"w1\",\"parentUuid\":null,\"sessionId\":\"wt-import\",\"cwd\":\"C:/repo\",\"message\":{\"content\":\"hi\"}}\n",
            "{\"type\":\"assistant\",\"uuid\":\"w2\",\"parentUuid\":\"w1\",\"sessionId\":\"wt-import\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"ok\"}]}}\n",
            "{\"type\":\"worktree-state\",\"sessionId\":\"wt-import\",\"worktreeSession\":{\"originalCwd\":\"C:/repo\",\"worktreePath\":\"C:/repo/.claude/worktrees/first\",\"worktreeName\":\"first\",\"worktreeBranch\":\"worktree-first\",\"originalBranch\":\"main\",\"originalHeadCommit\":\"abc\",\"sessionId\":\"wt-import\",\"hookBased\":false,\"creationDurationMs\":99}}\n",
            "{\"type\":\"worktree-state\",\"sessionId\":\"wt-import\",\"worktreeSession\":null}\n",
            "{\"type\":\"worktree-state\",\"sessionId\":\"wt-import\",\"worktreeSession\":{\"originalCwd\":\"C:/repo\",\"worktreePath\":\"C:/repo/.claude/worktrees/later\",\"worktreeName\":\"later\",\"sessionId\":\"wt-import\"}}\n"
        ))
        .unwrap();
        let session = import(&path, None).expect("a worktree transcript imports");
        // The last entry wins (`sessionStorage.ts:3651`), and the import keeps
        // it for `Session::restore_worktree_for_resume` rather than warning it
        // away (`conversationRecovery.ts:586`).
        let state = crate::session::PersistedWorktreeSession::from_transcript_value(
            session.metadata.worktree_state.as_ref(),
        )
        .expect("the last worktree-state entry is carried");
        assert_eq!(state.worktree_name, "later");
        assert_eq!(state.worktree_path, "C:/repo/.claude/worktrees/later");
        assert_eq!(state.original_cwd, "C:/repo");
        assert!(
            !session
                .metadata
                .migration_warnings
                .iter()
                .any(|warning| warning.contains("worktree")),
            "{:?}",
            session.metadata.migration_warnings
        );
    }

    #[test]
    fn import_keeps_an_explicit_worktree_exit_as_null() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy-worktree-exit.jsonl");
        fs::write(&path, concat!(
            "{\"type\":\"user\",\"uuid\":\"x1\",\"parentUuid\":null,\"sessionId\":\"wt-exit\",\"message\":{\"content\":\"hi\"}}\n",
            "{\"type\":\"assistant\",\"uuid\":\"x2\",\"parentUuid\":\"x1\",\"sessionId\":\"wt-exit\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"ok\"}]}}\n",
            "{\"type\":\"worktree-state\",\"sessionId\":\"wt-exit\",\"worktreeSession\":{\"originalCwd\":\"C:/repo\",\"worktreePath\":\"C:/repo/.claude/worktrees/topic\",\"worktreeName\":\"topic\",\"sessionId\":\"wt-exit\"}}\n",
            "{\"type\":\"worktree-state\",\"sessionId\":\"wt-exit\",\"worktreeSession\":null}\n"
        ))
        .unwrap();
        let session = import(&path, None).expect("an exited-worktree transcript imports");
        // `null` is "exited", distinct from the key being absent ("never
        // entered") — `types/logs.ts:51,167-171`.
        assert_eq!(
            session.metadata.worktree_state,
            Some(serde_json::Value::Null)
        );
        assert!(
            crate::session::PersistedWorktreeSession::from_transcript_value(
                session.metadata.worktree_state.as_ref()
            )
            .is_none()
        );
    }

    #[test]
    fn import_reports_quarantined_lines_as_migration_warnings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.jsonl");
        fs::write(&path, concat!(
            "{\"type\":\"user\",\"uuid\":\"u1\",\"sessionId\":\"warn\",\"message\":{\"content\":\"hi\"}}\n",
            "{broken}\n"
        ))
        .unwrap();
        let session = import(&path, None).unwrap();
        assert!(
            session
                .metadata
                .migration_warnings
                .iter()
                .any(|warning| warning.contains("quarantined"))
        );
    }

    /// Question 3 of the persistence audit, on the entry point legacy's own
    /// resume uses.
    ///
    /// Legacy `loadTranscriptFile` (`src/utils/sessionStorage.ts:3518`) parses a
    /// transcript through `parseJSONL` (`src/utils/json.ts:129-178`), whose
    /// per-line arm is literally
    ///
    /// ```text
    /// try { results.push(JSON.parse(line)) } catch { /* Skip malformed lines */ }
    /// ```
    ///
    /// — one bad append loses ITS OWN line and nothing else. `import` is the
    /// Rust equivalent and must do the same: skip the garbage, keep the valid
    /// lines, and say so. It must NOT bail (that loses the whole session for one
    /// torn write) and must NOT truncate from the corruption onward (that loses
    /// every later turn, including the newest, which is what `--resume` is for).
    ///
    /// The fixture is deliberately one line of each kind legacy's parser can
    /// meet: valid, invalid JSON, a JSON value that is not an object, and a
    /// valid line AFTER both — because a truncating reader passes a
    /// garbage-at-the-end fixture by coincidence.
    #[test]
    fn import_skips_a_corrupt_line_and_keeps_both_valid_neighbours() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.jsonl");
        fs::write(
            &path,
            concat!(
                "{\"type\":\"user\",\"uuid\":\"u1\",\"parentUuid\":null,\"sessionId\":\"torn\",\"message\":{\"content\":\"first\"}}\n",
                "{\"type\":\"user\",\"uuid\":\"u2\",\"paren\n",
                "[\"not\",\"an\",\"object\"]\n",
                "{\"type\":\"assistant\",\"uuid\":\"a2\",\"parentUuid\":\"u1\",\"sessionId\":\"torn\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"after the corruption\"}]}}\n",
            ),
        )
        .unwrap();
        let before = fs::read(&path).unwrap();

        let session = import(&path, None).expect("a corrupt line must not fail the whole import");
        // The two valid user messages both survived — the second is AFTER the
        // corruption, which is the half a truncating reader loses.
        assert_eq!(session.messages.len(), 2, "{:?}", session.messages);
        assert_eq!(session.messages[0].content, "first");
        assert_eq!(session.messages[1].content, "after the corruption");
        // Rich history carries both turns too, in chain order.
        assert_eq!(session.rich_history.len(), 2);
        // Flattening to text would have rebuilt the rich history as text turns;
        // the assistant turn kept its real block instead.
        assert!(matches!(
            &session.rich_history[1].content[0],
            crate::api::ContentBlock::Text(text) if text == "after the corruption"
        ));
        // The skipped lines are REPORTED, with the parser's own reason, so the
        // user learns the import was shorter than the file. Legacy's skip is
        // silent; this port's `import` is the one that adds the disclosure
        // (`report_migration_warnings`), so the line numbers must be right.
        let warnings = &session.metadata.migration_warnings;
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("line 2") && warning.contains("invalid JSON")),
            "{warnings:?}"
        );
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("line 3") && warning.contains("not a JSON object")),
            "{warnings:?}"
        );
        // Read-only, like every legacy path: the source is byte-identical.
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    /// The OTHER importer keeps its own, stricter contract, and the difference
    /// is deliberate rather than an oversight to "unify" later.
    ///
    /// `convert` (`--migrate-session`) is the older text-only reader and is
    /// documented "fail-closed": on a corrupt line it aborts, names the line,
    /// and — through `SessionLocator::migrate_jsonl` — never creates a native
    /// session from a half-understood file. `import` is the resume path and
    /// skips. Pinning both in one place means a future change that makes the two
    /// agree has to delete an assertion that says why they differ.
    #[test]
    fn convert_still_aborts_on_a_corrupt_line_while_import_skips_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.jsonl");
        fs::write(
            &path,
            concat!(
                "{\"type\":\"user\",\"uuid\":\"u1\",\"parentUuid\":null,\"sessionId\":\"two-policies\",\"message\":{\"content\":\"first\"}}\n",
                "{broken}\n",
                "{\"type\":\"assistant\",\"uuid\":\"a2\",\"parentUuid\":\"u1\",\"sessionId\":\"two-policies\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"second\"}]}}\n",
            ),
        )
        .unwrap();
        let error = convert(&path, None).unwrap_err().to_string();
        assert!(
            error.contains("line 2") && error.contains("not valid JSON"),
            "{error}"
        );
        assert!(error.contains("migration aborted"), "{error}");
        // ...while the resume importer on the SAME bytes succeeds, with two
        // messages and one quarantine record.
        let imported = import(&path, None).expect("import skips, not aborts");
        assert_eq!(imported.messages.len(), 2);
        let transcript = read_transcript(&path).unwrap();
        assert_eq!(transcript.quarantine.len(), 1);
    }

    #[test]
    fn import_requires_a_session_id_or_an_explicit_override() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.jsonl");
        fs::write(
            &path,
            "{\"type\":\"user\",\"uuid\":\"u1\",\"message\":{\"content\":\"hi\"}}\n",
        )
        .unwrap();
        assert!(import(&path, None).is_err());
        assert_eq!(import(&path, Some("chosen")).unwrap().id, "chosen");
    }

    #[test]
    fn import_rejects_a_transcript_with_no_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.jsonl");
        fs::write(
            &path,
            "{\"type\":\"tag\",\"sessionId\":\"s\",\"tag\":\"x\"}\n",
        )
        .unwrap();
        assert!(import(&path, None).is_err());
    }

    #[test]
    fn discovery_is_read_only_and_sorted_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("projects").join("-work-app");
        fs::create_dir_all(&project).unwrap();
        fs::write(
            project.join("one.jsonl"),
            "{\"type\":\"user\",\"message\":{\"content\":\"a\"}}\n",
        )
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(
            project.join("two.jsonl"),
            "{\"type\":\"user\",\"message\":{\"content\":\"b\"}}\n",
        )
        .unwrap();
        fs::write(project.join("ignored.txt"), "not a transcript").unwrap();

        let files = discover_project(&project).unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].session_id, "two");
        assert_eq!(files[1].session_id, "one");
        assert!(files.iter().all(|file| file.size > 0));
        // Discovery never creates or removes anything.
        assert!(project.join("ignored.txt").exists());

        let all = discover(&dir.path().join("projects")).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(discover(&dir.path().join("missing")).unwrap().len(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn discovery_does_not_follow_transcript_symlinks() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("projects").join("-work-app");
        fs::create_dir_all(&project).unwrap();
        let outside = dir.path().join("outside.jsonl");
        fs::write(
            &outside,
            "{\"type\":\"user\",\"uuid\":\"u1\",\"message\":{\"content\":\"secret\"}}\n",
        )
        .unwrap();
        symlink(
            &outside,
            project.join("f47ac10b-58cc-4372-a567-0e02b2c3d479.jsonl"),
        )
        .unwrap();
        symlink(
            &project,
            dir.path().join("projects").join("-linked-project"),
        )
        .unwrap();

        assert!(discover_project(&project).unwrap().is_empty());
        assert_eq!(
            project_directories(&dir.path().join("projects")).unwrap(),
            vec![project]
        );
    }

    #[test]
    fn read_transcript_never_rewrites_the_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.jsonl");
        let source = "{\"type\":\"user\",\"uuid\":\"u1\",\"sessionId\":\"s\",\"message\":{\"content\":\"hi\"}}\n{oops}\n";
        fs::write(&path, source).unwrap();
        let transcript = read_transcript(&path).unwrap();
        assert_eq!(transcript.entries.len(), 1);
        assert_eq!(transcript.quarantine.len(), 1);
        assert_eq!(fs::read_to_string(&path).unwrap(), source);
    }

    #[test]
    fn entry_kind_round_trips_unknown_types() {
        assert_eq!(EntryKind::from_legacy("user"), EntryKind::User);
        assert_eq!(
            EntryKind::from_legacy("compact-boundary"),
            EntryKind::Other("compact-boundary".into())
        );
        assert_eq!(
            EntryKind::from_legacy("some-future-type").as_legacy(),
            "some-future-type"
        );
        assert!(EntryKind::User.is_transcript_message());
        assert!(!EntryKind::Progress.is_transcript_message());
        assert!(!EntryKind::Progress.is_chain_participant());
    }

    // --- bounded reads ------------------------------------------------------

    #[test]
    fn an_oversized_transcript_is_refused_before_it_is_buffered() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("huge.jsonl");
        fs::write(&path, "x".repeat(4096)).unwrap();
        let before = fs::read(&path).unwrap();
        // Legacy caps a raw transcript read at 50 MiB; the same gate here with a
        // small limit proves the size check precedes buffering and that refusing
        // leaves the file byte-identical.
        let error = read_transcript_bounded(&path, 1024)
            .unwrap_err()
            .to_string();
        assert!(error.contains("above the 1024-byte read limit"), "{error}");
        assert!(error.contains("was not read"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(read_transcript_bounded(&path, 8192).unwrap().len(), 4096);
        assert_eq!(MAX_TRANSCRIPT_READ_BYTES, 50 * 1024 * 1024);
    }

    /// The chunked resume reader is the other unbounded path: it streams from
    /// the fd, so the same 50 MiB cap is checked on the stat size before any
    /// chunk is buffered. A refused file is left untouched.
    #[test]
    fn an_oversized_transcript_is_refused_by_the_chunked_reader() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oversized.jsonl");
        let file = fs::File::create(&path).unwrap();
        file.set_len(MAX_TRANSCRIPT_READ_BYTES + 1).unwrap();
        drop(file);

        let error = read_transcript_for_load_if_large(&path)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(&format!(
                "above the {MAX_TRANSCRIPT_READ_BYTES}-byte read limit"
            )),
            "{error}"
        );
        assert!(error.contains("was not read"), "{error}");
        assert_eq!(
            fs::metadata(&path).unwrap().len(),
            MAX_TRANSCRIPT_READ_BYTES + 1,
            "the refused read must not modify the source"
        );
    }

    /// The streaming whole-file reader must reject a 100 MiB file from its
    /// stat size alone. `set_len` makes the test file sparse on filesystems
    /// that support sparse files, so the test itself never writes 100 MiB.
    /// Both readers are checked: a huge sparse file must not be opened for a
    /// full buffer by `read_transcript`, nor chunked by the resume path.
    #[test]
    fn a_hundred_megabyte_sparse_transcript_is_refused_before_it_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sparse.jsonl");
        let size = 100 * 1024 * 1024u64;
        let file = fs::File::create(&path).unwrap();
        file.set_len(size).unwrap();
        drop(file);

        for error in [
            read_transcript(&path).unwrap_err().to_string(),
            read_transcript_for_resume(&path).unwrap_err().to_string(),
            read_transcript_for_load_if_large(&path)
                .unwrap_err()
                .to_string(),
        ] {
            assert!(
                error.contains(&format!(
                    "above the {MAX_TRANSCRIPT_READ_BYTES}-byte read limit"
                )),
                "{error}"
            );
            assert!(error.contains("was not read"), "{error}");
        }
        assert_eq!(
            fs::metadata(&path).unwrap().len(),
            size,
            "a refused read must leave the sparse file untouched"
        );
    }

    /// The streaming reader and the in-memory parser must agree on every
    /// line-level rule: the leading BOM, CRLF stripping, a final line without
    /// a newline, invalid UTF-8 (lossy decode), blank lines, and duplicate
    /// uuid quarantine with its physical line number.
    #[test]
    fn streaming_and_in_memory_parsing_agree_on_bom_crlf_and_quarantine() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mixed.jsonl");
        let mut bytes = Vec::new();
        bytes.extend_from_slice("\u{FEFF}".as_bytes());
        bytes.extend_from_slice(
            b"{\"type\":\"user\",\"uuid\":\"u1\",\"sessionId\":\"s\",\"message\":{\"content\":\"one\"}}\r\n",
        );
        bytes.extend_from_slice(b"{broken\r\n");
        bytes.extend_from_slice(b"\n");
        bytes.extend_from_slice(
            b"{\"type\":\"assistant\",\"uuid\":\"a1\",\"parentUuid\":\"u1\",\"message\":{\"content\":\"two\"}}\n",
        );
        bytes.extend_from_slice(b"\xff not utf8\n");
        bytes.extend_from_slice(
            b"{\"type\":\"user\",\"uuid\":\"u1\",\"message\":{\"content\":\"duplicate\"}}\n",
        );
        bytes.extend_from_slice(b"{\"type\":\"tag\",\"tag\":\"last\"}");
        fs::write(&path, &bytes).unwrap();

        let streamed = read_transcript(&path).unwrap();
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let in_memory = parse_transcript(&path, &text);

        let summarize = |transcript: &LegacyTranscript| {
            (
                transcript
                    .entries
                    .iter()
                    .map(|entry| (entry.kind.clone(), entry.uuid.clone()))
                    .collect::<Vec<_>>(),
                transcript
                    .quarantine
                    .iter()
                    .map(|entry| (entry.line, entry.reason.clone(), entry.raw.clone()))
                    .collect::<Vec<_>>(),
                transcript.metadata.tag.clone(),
            )
        };
        assert_eq!(summarize(&streamed), summarize(&in_memory));
        assert_eq!(streamed.entries.len(), 3, "{streamed:?}");
        assert_eq!(streamed.quarantine.len(), 3, "{streamed:?}");
        assert_eq!(streamed.quarantine[1].line, 5, "{streamed:?}");
        assert_eq!(streamed.metadata.tag.as_deref(), Some("last"));
    }

    #[test]
    fn oversized_records_are_skipped_and_counted_without_copying_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oversized-line.jsonl");
        let valid =
            "{\"type\":\"user\",\"uuid\":\"u1\",\"message\":{\"content\":\"kept\"}}\n".to_owned();
        let huge = "x".repeat(MAX_TRANSCRIPT_LINE_BYTES + 64);
        let source = format!("{huge}\n{valid}");
        fs::write(&path, &source).unwrap();

        let transcript = read_transcript(&path).unwrap();
        assert_eq!(transcript.entries.len(), 1, "{transcript:?}");
        assert_eq!(transcript.quarantine.len(), 1, "{transcript:?}");
        assert_eq!(transcript.stats.oversized_lines, 1);
        assert_eq!(transcript.stats.quarantined, 1);
        assert_eq!(transcript.stats.lines_read, 2);
        assert_eq!(transcript.stats.bytes_read, source.len() as u64);
        assert!(
            transcript.quarantine[0].raw.is_empty(),
            "an oversized record must not be copied into quarantine"
        );
        assert!(transcript.quarantine[0].reason.contains("record limit"));
        // The retained buffer is cleared when the cap is crossed, so a
        // `buffer.len()`-based message reports every oversized record as
        // "0 bytes". The diagnostic must name the record's real size (the
        // bytes consumed, line ending included).
        assert!(
            transcript.quarantine[0]
                .reason
                .contains(&format!("line is {} bytes", huge.len() + 1)),
            "oversized diagnostic must report the consumed size: {:?}",
            transcript.quarantine[0].reason
        );
    }

    /// A screenshot, PDF, or large tool payload can exceed the former 8 MiB
    /// per-record cap while remaining well below the whole-file cap. Quarantining
    /// that record silently removed the tool result from resume. The record cap
    /// now matches the file cap, so the same valid line is parsed.
    #[test]
    fn a_large_tool_result_above_the_former_record_cap_survives_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large-tool-result.jsonl");
        let payload = "x".repeat(9 * 1024 * 1024);
        let line = format!(
            "{{\"type\":\"user\",\"uuid\":\"u1\",\"sessionId\":\"large\",\"message\":{{\"content\":[{{\"type\":\"tool_result\",\"tool_use_id\":\"t1\",\"content\":\"{payload}\"}}]}}}}\n"
        );
        assert!(line.len() > 8 * 1024 * 1024);
        fs::write(&path, &line).unwrap();

        let transcript = read_transcript(&path).unwrap();
        assert_eq!(transcript.entries.len(), 1, "{:?}", transcript.quarantine);
        assert!(transcript.quarantine.is_empty());
        let TranscriptBlock::ToolResult {
            tool_use_id,
            content,
            ..
        } = &transcript.entries[0].blocks[0]
        else {
            panic!(
                "expected a tool result, got {:?}",
                transcript.entries[0].blocks
            );
        };
        assert_eq!(tool_use_id, "t1");
        assert_eq!(content.len(), payload.len());
    }

    #[test]
    fn the_writer_rejects_a_record_the_reader_would_skip() {
        assert!(validate_transcript_record_len(MAX_TRANSCRIPT_LINE_BYTES).is_ok());
        let error = validate_transcript_record_len(MAX_TRANSCRIPT_LINE_BYTES + 1)
            .unwrap_err()
            .to_string();
        assert!(error.contains("record limit"), "{error}");
    }

    #[test]
    fn malformed_records_are_counted_with_valid_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("malformed.jsonl");
        let source = concat!(
            "{\"type\":\"user\",\"uuid\":\"u1\",\"message\":{\"content\":\"kept\"}}\n",
            "{not json}\n",
            "{\"type\":\"assistant\",\"uuid\":\"a1\",\"message\":{\"content\":\"also kept\"}}\n",
        );
        fs::write(&path, source).unwrap();

        let transcript = read_transcript(&path).unwrap();
        assert_eq!(transcript.entries.len(), 2);
        assert_eq!(transcript.stats.quarantined, 1);
        assert_eq!(transcript.stats.oversized_lines, 0);
        assert_eq!(transcript.stats.lines_read, 3);
        assert!(transcript.quarantine[0].raw.len() <= MAX_QUARANTINE_RAW_BYTES);
    }

    #[test]
    fn preview_reader_stops_at_the_byte_window_and_reports_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preview.jsonl");
        let first =
            "{\"type\":\"user\",\"uuid\":\"u1\",\"message\":{\"content\":\"first\"}}\n".to_owned();
        let second = format!(
            "{{\"type\":\"assistant\",\"uuid\":\"a1\",\"message\":{{\"content\":\"{}\"}}}}\n",
            "x".repeat(TRANSCRIPT_PREVIEW_READ_BYTES as usize + 64)
        );
        fs::write(&path, format!("{first}{second}")).unwrap();

        let transcript = read_transcript_preview(&path, TRANSCRIPT_PREVIEW_READ_BYTES).unwrap();
        assert!(transcript.stats.truncated);
        assert_eq!(transcript.entries.len(), 1);
        assert_eq!(transcript.entries[0].uuid.as_deref(), Some("u1"));
        assert_eq!(transcript.stats.bytes_read, first.len() as u64);
    }

    // --- chunked compact-boundary load reader -------------------------------

    /// A real boundary line: `type: "system"` / `subtype: "compact_boundary"`,
    /// with or without a truthy `compactMetadata.preservedSegment`.
    fn compact_boundary_line(preserved: bool) -> String {
        if preserved {
            "{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"compactMetadata\":{\"preservedSegment\":{\"headUuid\":\"h\"}}}\n".to_owned()
        } else {
            "{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"compactMetadata\":{\"trigger\":\"auto\"}}\n".to_owned()
        }
    }

    /// Below the 5 MiB gate the reader is a byte-preserving single pass:
    /// callers take this path only after `stat`, so no boundary or snapshot can
    /// change the bytes.
    #[test]
    fn a_small_transcript_is_read_whole_in_one_pass() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("small.jsonl");
        let source = "{\"type\":\"user\",\"message\":{\"content\":\"one\"}}\n\
                      {\"type\":\"assistant\",\"message\":{\"content\":\"two\"}}\n";
        fs::write(&path, source).unwrap();

        let scan = read_transcript_for_load(&path, source.len() as u64).unwrap();
        assert_eq!(scan.post_boundary_buf, source.as_bytes());
        assert_eq!(scan.boundary_start_offset, 0);
        assert!(!scan.has_preserved_segment);
        assert_eq!(fs::read_to_string(&path).unwrap(), source);
        // Legacy gates on `size > SKIP_PRECOMPACT_THRESHOLD`; 5 MiB exactly and
        // anything smaller stay on the whole-file path.
        assert!(read_transcript_for_load_if_large(&path).unwrap().is_none());
        assert_eq!(SKIP_PRECOMPACT_THRESHOLD, 5 * 1024 * 1024);
    }

    /// A >5 MiB transcript spanning many 1 MiB chunks, with the truncating
    /// boundary line starting 50 bytes before the first chunk seam. That forces
    /// the seam carry path and proves the pre-boundary MiB is dropped, not
    /// merely filtered after a whole-file read.
    #[test]
    fn a_transcript_over_five_megabytes_is_chunked_and_truncated_at_the_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("large.jsonl");
        let boundary = compact_boundary_line(false);

        let mut source = vec![b'x'; TRANSCRIPT_READ_CHUNK_SIZE - 50 - 1];
        source.push(b'\n');
        let boundary_start = source.len() as u64;
        assert_eq!(boundary_start, (TRANSCRIPT_READ_CHUNK_SIZE - 50) as u64);
        source.extend_from_slice(boundary.as_bytes());

        let post = format!(
            "{{\"type\":\"user\",\"message\":{{\"content\":\"{}\"}}}}\n\
             {{\"type\":\"assistant\",\"message\":{{\"content\":\"tail\"}}}}\n",
            "p".repeat(5 * 1024 * 1024)
        );
        source.extend_from_slice(post.as_bytes());
        fs::write(&path, &source).unwrap();

        let file_size = fs::metadata(&path).unwrap().len();
        assert!(file_size > SKIP_PRECOMPACT_THRESHOLD);
        let scan = read_transcript_for_load_if_large(&path)
            .unwrap()
            .expect("a >5 MiB transcript takes the chunked path");

        assert_eq!(scan.boundary_start_offset, boundary_start);
        assert!(!scan.has_preserved_segment);
        let mut expected = boundary.into_bytes();
        expected.extend_from_slice(post.as_bytes());
        assert_eq!(scan.post_boundary_buf, expected);
        assert_eq!(scan.post_boundary_buf.len(), expected.len());
        assert_eq!(fs::read(&path).unwrap(), source, "the read is read-only");
    }

    /// `read_transcript_for_resume` is the end-to-end compact-boundary window:
    /// the pre-boundary conversation is never parsed, session-scoped metadata
    /// recovered from the pre-boundary prefix survives, and the post-boundary
    /// conversation is parsed. This pins the window semantics on top of the
    /// streaming parser refactor.
    #[test]
    fn resume_keeps_the_last_boundary_window_and_pre_boundary_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("window.jsonl");
        let filler = "x".repeat(SKIP_PRECOMPACT_THRESHOLD as usize + 1024);
        let source = format!(
            concat!(
                "{{\"type\":\"user\",\"uuid\":\"old\",\"parentUuid\":null,\"sessionId\":\"s\",\"message\":{{\"content\":\"{filler}\"}}}}\n",
                "{{\"type\":\"custom-title\",\"sessionId\":\"s\",\"customTitle\":\"kept\"}}\n",
                "{{\"type\":\"system\",\"uuid\":\"b\",\"parentUuid\":\"old\",\"sessionId\":\"s\",\"subtype\":\"compact_boundary\",\"compactMetadata\":{{\"trigger\":\"auto\"}}}}\n",
                "{{\"type\":\"user\",\"uuid\":\"new\",\"parentUuid\":\"b\",\"sessionId\":\"s\",\"message\":{{\"content\":\"after\"}}}}\n"
            ),
            filler = filler
        );
        fs::write(&path, &source).unwrap();
        assert!(fs::metadata(&path).unwrap().len() > SKIP_PRECOMPACT_THRESHOLD);

        let transcript = read_transcript_for_resume(&path).unwrap();
        assert_eq!(transcript.metadata.custom_title.as_deref(), Some("kept"));
        assert_eq!(transcript.metadata.session_id.as_deref(), Some("s"));
        assert!(
            transcript
                .entries
                .iter()
                .any(|entry| entry.uuid.as_deref() == Some("new")),
            "{:?}",
            transcript.entries
        );
        assert!(
            !transcript
                .entries
                .iter()
                .any(|entry| entry.uuid.as_deref() == Some("old")),
            "the pre-boundary conversation must not be parsed: {:?}",
            transcript.entries
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), source);
    }

    /// The truncating semantics: a non-preserved boundary drops everything
    /// before it but keeps its own line; a preserved one keeps the whole file
    /// and raises the flag; a later non-preserved boundary wins; the marker
    /// inside user content is not a boundary.
    #[test]
    fn a_compact_boundary_truncates_but_a_preserved_one_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("boundaries.jsonl");
        let pre = "{\"type\":\"user\",\"message\":{\"content\":\"before\"}}\n";
        let post = "{\"type\":\"assistant\",\"message\":{\"content\":\"after\"}}\n";
        let boundary = compact_boundary_line(false);

        let source = format!("{pre}{boundary}{post}");
        fs::write(&path, &source).unwrap();
        let scan = read_transcript_for_load(&path, source.len() as u64).unwrap();
        assert_eq!(
            scan.post_boundary_buf,
            format!("{boundary}{post}").as_bytes()
        );
        assert_eq!(scan.boundary_start_offset, pre.len() as u64);
        assert!(!scan.has_preserved_segment);

        // A preserved boundary is not a truncation point: the preserved
        // messages physically precede it, so the caller re-links them after the
        // parse instead (`sessionStorage.ts:3609-3617`).
        let preserved = compact_boundary_line(true);
        let source = format!("{pre}{preserved}{post}");
        fs::write(&path, &source).unwrap();
        let scan = read_transcript_for_load(&path, source.len() as u64).unwrap();
        assert_eq!(scan.post_boundary_buf, source.as_bytes());
        assert_eq!(scan.boundary_start_offset, 0);
        assert!(scan.has_preserved_segment);

        // The flag reflects the LAST boundary, not any boundary.
        let source = format!("{pre}{preserved}{post}{boundary}{post}");
        fs::write(&path, &source).unwrap();
        let scan = read_transcript_for_load(&path, source.len() as u64).unwrap();
        let second = pre.len() + preserved.len() + post.len();
        assert_eq!(scan.boundary_start_offset, second as u64);
        assert_eq!(
            scan.post_boundary_buf,
            format!("{boundary}{post}").as_bytes()
        );
        assert!(!scan.has_preserved_segment);

        // Byte matching alone is not enough: the line must parse as a real
        // boundary (`sessionStoragePortable.ts:489-511`).
        let content =
            "{\"type\":\"user\",\"message\":{\"content\":\"say \\\"compact_boundary\\\" here\"}}\n";
        let source = format!("{pre}{content}{post}");
        fs::write(&path, &source).unwrap();
        let scan = read_transcript_for_load(&path, source.len() as u64).unwrap();
        assert_eq!(scan.post_boundary_buf, source.as_bytes());
        assert_eq!(scan.boundary_start_offset, 0);
    }

    /// A crash-truncated append can end inside a multibyte character. The
    /// reader returns bytes, so the tail is kept verbatim and only the caller's
    /// lossy decode sees U+FFFD — it must not fail the whole transcript.
    #[test]
    fn a_torn_multibyte_tail_is_kept_byte_for_byte() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("torn.jsonl");
        let mut source = b"{\"type\":\"user\",\"message\":{\"content\":\"complete\"}}\n".to_vec();
        // 'é' is C3 A9; the append stopped after C3.
        source.extend_from_slice(b"{\"type\":\"user\",\"message\":{\"content\":\"caf\xc3");
        fs::write(&path, &source).unwrap();

        let scan = read_transcript_for_load(&path, source.len() as u64).unwrap();
        assert_eq!(scan.post_boundary_buf, source);
        assert_eq!(scan.post_boundary_buf.last(), Some(&0xc3));
        let lossy = String::from_utf8_lossy(&scan.post_boundary_buf);
        assert!(lossy.ends_with("caf\u{fffd}"), "{lossy:?}");
    }

    /// Legacy's fused reader strips attribution-snapshot lines at the fd level
    /// and re-appends only the last one at EOF, inserting an LF when the kept
    /// bytes end mid-line (`sessionStoragePortable.ts:699-715`). A boundary
    /// clears the accumulated snapshots with the rest of the pre-boundary sink.
    #[test]
    fn attribution_snapshots_are_dropped_and_the_last_one_is_appended_at_eof() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshots.jsonl");
        let first = "{\"type\":\"user\",\"message\":{\"content\":\"a\"}}\n";
        let snap_one = "{\"type\":\"attribution-snapshot\",\"messageId\":\"s1\"}\n";
        let second = "{\"type\":\"assistant\",\"message\":{\"content\":\"b\"}}\n";
        let snap_two = "{\"type\":\"attribution-snapshot\",\"messageId\":\"s2\"}";

        // Both snapshots disappear from their file position; the last one is
        // appended at EOF. The kept bytes already end in LF, so no LF is added.
        let source = format!("{first}{snap_one}{second}{snap_two}");
        fs::write(&path, &source).unwrap();
        let scan = read_transcript_for_load(&path, source.len() as u64).unwrap();
        assert_eq!(
            scan.post_boundary_buf,
            format!("{first}{second}{snap_two}").as_bytes()
        );

        // A crash-truncated file leaves the kept bytes without LF; the reader
        // inserts one before the snapshot so it stays its own JSONL line.
        let source = format!("{first}{snap_one}{snap_two}\n");
        fs::write(&path, &source).unwrap();
        let scan = read_transcript_for_load(&path, source.len() as u64).unwrap();
        assert_eq!(
            scan.post_boundary_buf,
            format!("{first}{snap_two}\n").as_bytes()
        );

        // The truncating boundary resets the snapshot too; a snapshot after it
        // survives and is the one re-appended.
        let boundary = compact_boundary_line(false);
        let post_snap = "{\"type\":\"attribution-snapshot\",\"messageId\":\"s3\"}\n";
        let source = format!("{first}{snap_one}{boundary}{second}{post_snap}");
        fs::write(&path, &source).unwrap();
        let scan = read_transcript_for_load(&path, source.len() as u64).unwrap();
        assert_eq!(
            scan.post_boundary_buf,
            format!("{boundary}{second}{post_snap}").as_bytes()
        );
        assert_eq!(
            scan.boundary_start_offset,
            (first.len() + snap_one.len()) as u64
        );
    }

    /// Legacy's `readTranscriptForLoad` throws for a missing file; its caller
    /// catches that and falls back to an empty session. An empty file is not an
    /// error: it has no boundary, no snapshot and no bytes to parse.
    #[test]
    fn empty_and_missing_transcripts_take_the_load_readers_two_paths() {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty.jsonl");
        fs::write(&empty, "").unwrap();
        let scan = read_transcript_for_load(&empty, 0).unwrap();
        assert!(scan.post_boundary_buf.is_empty());
        assert_eq!(scan.boundary_start_offset, 0);
        assert!(!scan.has_preserved_segment);
        assert_eq!(scan, TranscriptLoadScan::default());
        assert!(read_transcript_for_load_if_large(&empty).unwrap().is_none());

        let missing = dir.path().join("missing.jsonl");
        let error = read_transcript_for_load(&missing, 0)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("could not open legacy JSONL transcript"),
            "{error}"
        );
        assert!(error.contains("missing.jsonl"), "{error}");
        assert!(!missing.exists(), "reading must not create the file");
        assert!(read_transcript_for_load_if_large(&missing).is_err());
    }

    /// The two shapes a resume candidate can have before it contains a single
    /// record: the file is gone, or it exists with zero records. The reader
    /// distinguishes them (I/O error vs. a valid empty transcript), and the
    /// importer fails closed on the latter instead of materializing an empty
    /// native session.
    #[test]
    fn absent_and_empty_transcripts_take_different_paths() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("absent.jsonl");
        let error = read_transcript(&missing).unwrap_err().to_string();
        assert!(
            error.contains("could not read legacy JSONL transcript"),
            "{error}"
        );
        assert!(error.contains("absent.jsonl"), "{error}");
        assert!(!missing.exists(), "reading must not create the file");

        let empty = dir.path().join("empty.jsonl");
        fs::write(&empty, "").unwrap();
        let transcript = read_transcript(&empty).unwrap();
        assert!(transcript.is_empty(), "{transcript:?}");
        assert!(transcript.quarantine.is_empty(), "{transcript:?}");
        assert!(transcript.metadata.session_id.is_none());
        let error = import(&empty, Some("empty-session"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("contains no readable entries"), "{error}");

        // Blank lines and lone `\r` are separators, not malformed entries.
        fs::write(&empty, "\n\r\n   \n\t\n").unwrap();
        let transcript = read_transcript(&empty).unwrap();
        assert!(transcript.is_empty(), "{transcript:?}");
        assert!(transcript.quarantine.is_empty(), "{transcript:?}");
        assert_eq!(fs::read_to_string(&empty).unwrap(), "\n\r\n   \n\t\n");
    }

    /// File-level round trip through the production writer. The parser is
    /// exercised directly elsewhere; this pins the append path's actual bytes
    /// (key order, one line per entry, terminating newline) back through the
    /// same reader the resume path uses.
    #[test]
    fn appended_entries_round_trip_through_the_file_reader() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("codeness-data");
        let path = root
            .join("projects")
            .join("-work-app")
            .join("session.jsonl");
        let first = TranscriptWrite::new(EntryKind::User, "u1", "2026-11-11T00:00:00.000Z")
            .field("sessionId", json!("round-trip"))
            .field("cwd", json!("/work/app"))
            .field("message", json!({"role": "user", "content": "hello"}));
        let second = TranscriptWrite::new(EntryKind::Assistant, "a1", "2026-11-11T00:00:01.000Z")
            .parent("u1")
            .field("sessionId", json!("round-trip"))
            .field(
                "message",
                json!({"role": "assistant", "content": [{"type": "text", "text": "world"}]}),
            );
        append_entry(&root, &path, &first).unwrap();
        append_entry(&root, &path, &second).unwrap();

        let written = fs::read_to_string(&path).unwrap();
        assert!(written.ends_with('\n'), "{written:?}");
        assert_eq!(written.lines().count(), 2);
        assert!(
            written.starts_with("{\"parentUuid\":null,\"uuid\":\"u1\""),
            "legacy walkChainBeforeParse keys off the literal leading bytes: {written}"
        );

        let transcript = read_transcript(&path).unwrap();
        assert!(
            transcript.quarantine.is_empty(),
            "{:?}",
            transcript.quarantine
        );
        assert_eq!(transcript.entries.len(), 2);
        assert_eq!(transcript.entries[0].kind, EntryKind::User);
        assert_eq!(transcript.entries[0].text_content(), "hello");
        assert_eq!(transcript.entries[1].kind, EntryKind::Assistant);
        assert_eq!(transcript.entries[1].text_content(), "world");
        assert_eq!(transcript.entries[1].parent_uuid.as_deref(), Some("u1"));
        assert_eq!(transcript.conversation_chain(), vec![0, 1]);
        assert_eq!(
            transcript.metadata.session_id.as_deref(),
            Some("round-trip")
        );
        assert_eq!(transcript.metadata.cwd.as_deref(), Some("/work/app"));

        // Re-reading is byte-for-byte read-only.
        assert_eq!(fs::read_to_string(&path).unwrap(), written);
    }

    #[test]
    fn legacy_uuid_names_gate_what_the_resume_list_offers() {
        assert!(is_legacy_uuid("f47ac10b-58cc-4372-a567-0e02b2c3d479"));
        assert!(is_legacy_uuid("F47AC10B-58CC-4372-A567-0E02B2C3D479"));
        assert!(!is_legacy_uuid("f47ac10b58cc4372a5670e02b2c3d479"));
        assert!(!is_legacy_uuid("not-a-uuid"));
        assert!(!is_legacy_uuid(""));
        assert!(is_legacy_session_file_name(
            "f47ac10b-58cc-4372-a567-0e02b2c3d479.jsonl"
        ));
        assert!(!is_legacy_session_file_name("notes.jsonl"));
        assert!(!is_legacy_session_file_name("same.json"));

        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path()).unwrap();
        for name in ["real.jsonl", "stray.jsonl"] {
            fs::write(
                dir.path().join(name),
                "{\"type\":\"user\",\"uuid\":\"u1\",\"message\":{\"content\":\"hi\"}}\n",
            )
            .unwrap();
        }
        // Discovery keeps both so `--resume <path>` still finds a hand-named
        // file; the strict legacy listing rule is the explicit filter.
        let all = discover_project(dir.path()).unwrap();
        assert_eq!(all.len(), 2);
        let strict = filter_legacy_session_files(all);
        assert!(strict.is_empty(), "{strict:?}");
        fs::write(
            dir.path()
                .join("f47ac10b-58cc-4372-a567-0e02b2c3d479.jsonl"),
            "{\"type\":\"user\",\"uuid\":\"u1\",\"message\":{\"content\":\"hi\"}}\n",
        )
        .unwrap();
        let listed = filter_legacy_session_files(discover_project(dir.path()).unwrap());
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].session_id, "f47ac10b-58cc-4372-a567-0e02b2c3d479");
    }

    #[test]
    fn a_zero_byte_or_misnamed_copy_does_not_hide_a_valid_sibling() {
        let dir = tempfile::tempdir().unwrap();
        let projects = dir.path().join("projects");
        let uuid = "f47ac10b-58cc-4372-a567-0e02b2c3d479";
        fs::create_dir_all(projects.join("-a")).unwrap();
        fs::create_dir_all(projects.join("-b")).unwrap();
        // Truncated copy first in readdir order.
        fs::write(projects.join("-a").join(format!("{uuid}.jsonl")), "").unwrap();
        fs::write(
            projects.join("-b").join(format!("{uuid}.jsonl")),
            "{\"type\":\"user\",\"uuid\":\"u1\",\"message\":{\"content\":\"hi\"}}\n",
        )
        .unwrap();
        let found = resolve_session_file_path(&projects, uuid)
            .unwrap()
            .expect("the valid sibling is found");
        assert!(found.path.starts_with(projects.join("-b")));
        assert!(found.size > 0);
        // A non-UUID id is never resolvable, exactly like legacy.
        assert!(
            resolve_session_file_path(&projects, "whatever")
                .unwrap()
                .is_none()
        );
        assert!(
            resolve_session_file_path(&projects, uuid)
                .unwrap()
                .is_some()
        );
        // session_id_exists consults the project directory for a cwd.
        let home = dir.path().join("home");
        let cwd = dir.path().join("some").join("app");
        fs::create_dir_all(&cwd).unwrap();
        let project = home
            .join("projects")
            .join(crate::session::sanitize_path(&cwd.to_string_lossy()));
        fs::create_dir_all(&project).unwrap();
        fs::write(
            project.join(format!("{uuid}.jsonl")),
            "{\"type\":\"user\",\"uuid\":\"u1\",\"message\":{\"content\":\"hi\"}}\n",
        )
        .unwrap();
        assert!(session_id_exists(&home.join("projects"), &cwd, uuid));
        assert!(!session_id_exists(
            &home.join("projects"),
            &cwd,
            "00000000-0000-0000-0000-000000000000"
        ));
    }

    // --- bounded head/tail scan --------------------------------------------

    #[test]
    fn head_and_tail_are_bounded_and_a_small_file_shares_its_window() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("small.jsonl");
        fs::write(&path, b"{\"type\":\"user\"}\n").unwrap();
        let (head, tail) = read_head_and_tail(&path).unwrap();
        assert_eq!(head, tail);
        assert!(head.starts_with("{\"type\":\"user\"}"));

        let big = dir.path().join("big.jsonl");
        let marker_head =
            "{\"type\":\"user\",\"uuid\":\"head-marker\",\"message\":{\"content\":\"first\"}}\n";
        let filler = "x".repeat(200 * 1024);
        let marker_tail = "{\"type\":\"tag\",\"sessionId\":\"s\",\"tag\":\"tail-marker\"}\n";
        fs::write(&big, format!("{marker_head}{filler}{marker_tail}")).unwrap();
        let (head, tail) = read_head_and_tail(&big).unwrap();
        assert_eq!(head.len(), LITE_READ_BUF_SIZE as usize);
        assert!(head.starts_with(marker_head));
        assert!(!tail.contains("first"), "tail leaked the head marker");
        assert!(tail.ends_with(marker_tail));
        // A missing file yields two empty windows rather than failing a listing.
        let (head, tail) = read_head_and_tail(&dir.path().join("missing.jsonl")).unwrap();
        assert!(head.is_empty() && tail.is_empty());
    }

    #[test]
    fn string_field_extraction_matches_legacy_escape_and_last_wins_rules() {
        let line = r#"{"type":"custom-title","sessionId":"s","customTitle":"a \"quoted\" title\\path\nnext"}"#;
        assert_eq!(
            extract_json_string_field(line, "customTitle").as_deref(),
            Some("a \"quoted\" title\\path\nnext")
        );
        // `"key": "value"` (pretty-printed writer) is the second pattern.
        assert_eq!(
            extract_json_string_field(r#"{"tag": "release"}"#, "tag").as_deref(),
            Some("release")
        );
        // A key that appears twice resolves to the last write.
        let twice = r#"{"type":"custom-title","customTitle":"Old"}
{"type":"custom-title","customTitle":"New"}"#;
        assert_eq!(
            extract_last_json_string_field(twice, "customTitle").as_deref(),
            Some("New")
        );
        assert_eq!(
            extract_json_string_field(twice, "customTitle").as_deref(),
            Some("Old")
        );
        // A non-string value is not a match at all.
        assert_eq!(
            extract_json_string_field(r#"{"prNumber":42}"#, "prNumber"),
            None
        );
        // A value truncated by the read window yields None, not half a value.
        assert_eq!(extract_json_string_field(r#"{"cwd":"/a"#, "cwd"), None);
        // ...while the prefix variant deliberately returns what it could read.
        assert_eq!(
            extract_json_string_field_prefix(r#"{"content":"line1\nline2"#, "content", 200),
            "line1 line2"
        );
        assert_eq!(extract_json_string_field_prefix("{}", "content", 200), "");
    }

    #[test]
    fn first_prompt_scan_skips_synthetic_turns_and_formats_commands() {
        let builtins = |name: &str| matches!(name, "clear" | "model");
        let line = |content: &str| {
            format!(
                "{{\"type\":\"user\",\"uuid\":\"u\",\"message\":{{\"content\":\"{content}\"}}}}\n"
            )
        };
        // A tool_result-only user turn, a meta turn and a compact summary are
        // all skipped in favour of the first real prompt.
        let head = concat!(
            "{\"type\":\"user\",\"uuid\":\"a\",\"message\":{\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"t\",\"content\":\"x\"}]}}\n",
            "{\"type\":\"user\",\"uuid\":\"b\",\"isMeta\":true,\"message\":{\"content\":\"meta\"}}\n",
            "{\"type\":\"user\",\"uuid\":\"c\",\"isCompactSummary\":true,\"message\":{\"content\":\"summary\"}}\n",
            "{\"type\":\"assistant\",\"uuid\":\"d\",\"message\":{\"content\":\"not a prompt\"}}\n",
            "{\"type\":\"user\",\"uuid\":\"e\",\"message\":{\"content\":\"real question\"}}\n"
        );
        assert_eq!(
            extract_first_prompt_from_head(head, &builtins),
            "real question"
        );
        // A built-in slash command alone is only a fallback.
        assert_eq!(
            extract_first_prompt_from_head(&line("<command-name>/clear</command-name>"), &builtins),
            "/clear"
        );
        // A custom command with arguments is the prompt itself, cleaned.
        assert_eq!(
            extract_first_prompt_from_head(
                &line("<command-name>/deploy</command-name><command-args>to prod</command-args>"),
                &builtins
            ),
            "/deploy to prod"
        );
        // Bash input is shown as the user typed it.
        assert_eq!(
            extract_first_prompt_from_head(&line("<bash-input>ls -la</bash-input>"), &builtins),
            "! ls -la"
        );
        // Generic lowercase-XML noise (IDE context, hook output, ticks) is
        // skipped, as is an interrupt marker; a following real prompt wins.
        let noisy = format!(
            "{}{}",
            line("<ide_selection>code</ide_selection>"),
            line("[Request interrupted by user for tool use]")
        );
        assert_eq!(
            extract_first_prompt_from_head(&format!("{noisy}{}", line("after noise")), &builtins),
            "after noise"
        );
        assert_eq!(extract_first_prompt_from_head("", &builtins), "");
        assert_eq!(
            extract_first_prompt_from_head(&line(&"x".repeat(300)), &builtins)
                .chars()
                .count(),
            201,
            "200 characters plus the ellipsis"
        );
        // Newlines flatten to spaces.
        assert_eq!(
            extract_first_prompt_from_head(
                "{\"type\":\"user\",\"message\":{\"content\":\"two\\nlines\"}}\n",
                &builtins
            ),
            "two lines"
        );
    }

    #[test]
    fn lite_metadata_uses_legacy_precedence() {
        let builtins = |_name: &str| false;
        let head = concat!(
            "{\"type\":\"user\",\"uuid\":\"u1\",\"cwd\":\"/work\",\"gitBranch\":\"main\",\"isSidechain\":false,",
            "\"message\":{\"content\":\"head prompt\"}}\n"
        );
        // lastPrompt (tail) beats the head scan; the last tag wins; an empty
        // customTitle clears rather than falling through to aiTitle.
        let tail = concat!(
            "{\"type\":\"last-prompt\",\"sessionId\":\"s\",\"lastPrompt\":\"what I was doing\"}\n",
            "{\"type\":\"tag\",\"sessionId\":\"s\",\"tag\":\"first\"}\n",
            "{\"type\":\"tag\",\"sessionId\":\"s\",\"tag\":\"second\"}\n",
            "{\"type\":\"custom-title\",\"sessionId\":\"s\",\"customTitle\":\"Renamed\"}\n",
            "{\"type\":\"ai-title\",\"sessionId\":\"s\",\"aiTitle\":\"Generated\"}\n",
            "{\"type\":\"summary\",\"leafUuid\":\"u1\",\"summary\":\"wrapped up\"}\n",
            "{\"type\":\"pr-link\",\"sessionId\":\"s\",\"prNumber\":42,\"prUrl\":\"https://x/42\",\"prRepository\":\"o/r\"}\n"
        );
        let meta = lite_metadata_from_window(head, tail, &builtins);
        assert_eq!(meta.first_prompt, "what I was doing");
        assert_eq!(meta.tag.as_deref(), Some("second"));
        assert_eq!(meta.custom_title.as_deref(), Some("Renamed"));
        assert_eq!(meta.summary.as_deref(), Some("wrapped up"));
        assert_eq!(meta.git_branch.as_deref(), Some("main"));
        assert_eq!(meta.project_path.as_deref(), Some("/work"));
        assert_eq!(meta.pr_number, Some(42));
        assert_eq!(meta.pr_url.as_deref(), Some("https://x/42"));
        assert_eq!(meta.pr_repository.as_deref(), Some("o/r"));
        assert!(!meta.is_sidechain);
        assert_eq!(meta.display_title(), Some("Renamed"));

        // An empty customTitle is a clear, so the AI title is not resurrected.
        let cleared = lite_metadata_from_window(
            head,
            "{\"type\":\"custom-title\",\"sessionId\":\"s\",\"customTitle\":\"\"}\n{\"type\":\"ai-title\",\"sessionId\":\"s\",\"aiTitle\":\"Generated\"}\n",
            &builtins,
        );
        assert_eq!(cleared.custom_title.as_deref(), Some(""));
        assert_eq!(cleared.display_title(), Some(""));

        // No title and no prompt at all gets the legacy '(session)' fallback.
        let blank = lite_metadata_from_window("", "", &builtins);
        assert_eq!(blank.first_prompt, "");
        assert_eq!(blank.display_title(), Some("(session)"));
        assert_eq!(blank.first_prompt_or_placeholder(), "No prompt");

        // A sidechain transcript is flagged so the caller can filter it out.
        let side = lite_metadata_from_window(
            "{\"type\":\"user\",\"uuid\":\"u\",\"isSidechain\":true,\"message\":{\"content\":\"x\"}}\n",
            "",
            &builtins,
        );
        assert!(side.is_sidechain);
        // A head-scanned prompt is used when no last-prompt entry exists.
        let scanned = lite_metadata_from_window(head, "", &builtins);
        assert_eq!(scanned.first_prompt, "head prompt");
    }

    #[test]
    fn session_info_created_at_and_tag_scope_match_legacy() {
        // `createdAt` is the first entry's ISO timestamp parsed to epoch ms
        // (`listSessionsImpl.ts:106-111`); `tag` is type-scoped to
        // `{"type":"tag"}` lines (`listSessionsImpl.ts:132-135`), so a `tag`
        // key inside a tool_use input never wins. Both verified against the
        // legacy probe (.tmp-r96-probe/probe.ts).
        let builtins = |_name: &str| false;
        let head = "{\"type\":\"user\",\"uuid\":\"u1\",\"timestamp\":\"2026-03-04T05:06:07.890Z\",\"message\":{\"content\":\"hi\"}}\n";
        let meta = lite_metadata_from_window(head, "", &builtins);
        assert_eq!(meta.created_at, Some(1772600767890));

        let bad = lite_metadata_from_window(
            "{\"type\":\"user\",\"uuid\":\"u1\",\"timestamp\":\"not-a-date\",\"message\":{\"content\":\"hi\"}}\n",
            "",
            &builtins,
        );
        assert_eq!(bad.created_at, None);

        let missing = lite_metadata_from_window(
            "{\"type\":\"user\",\"uuid\":\"u1\",\"message\":{\"content\":\"hi\"}}\n",
            "",
            &builtins,
        );
        assert_eq!(missing.created_at, None);

        let tagged = lite_metadata_from_window(
            "{\"type\":\"user\",\"uuid\":\"u1\",\"message\":{\"content\":\"hi\"}}\n",
            "{\"type\":\"tag\",\"tag\":\"release-1\"}\n{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"tool_use\",\"input\":{\"tag\":\"docker\"}}]}}\n",
            &builtins,
        );
        assert_eq!(tagged.tag.as_deref(), Some("release-1"));

        // No real tag line: the nested tool_use `tag` must not leak.
        let untagged = lite_metadata_from_window(
            "{\"type\":\"user\",\"uuid\":\"u1\",\"message\":{\"content\":\"hi\"}}\n",
            "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"tool_use\",\"input\":{\"tag\":\"docker\"}}]}}\n",
            &builtins,
        );
        assert_eq!(untagged.tag, None);
    }

    #[test]
    fn resume_filter_drops_sidechains_and_teammate_sessions() {
        let builtins = |_name: &str| false;
        // Sidechain transcripts and teammate sessions are filtered out of the
        // resume list by legacy `enrichLog`.
        let side = lite_metadata_from_window(
            "{\"type\":\"user\",\"uuid\":\"u\",\"isSidechain\":true,\"message\":{\"content\":\"x\"}}\n",
            "",
            &builtins,
        );
        assert!(side.is_filtered_from_resume());
        let spaced = lite_metadata_from_window(
            "{\"type\":\"user\",\"uuid\":\"u\",\"isSidechain\": true,\"message\":{\"content\":\"x\"}}\n",
            "",
            &builtins,
        );
        assert!(spaced.is_filtered_from_resume());
        let team = lite_metadata_from_window(
            "{\"type\":\"user\",\"uuid\":\"u\",\"teamName\":\"team-a\",\"message\":{\"content\":\"x\"}}\n",
            "",
            &builtins,
        );
        assert!(team.is_filtered_from_resume());
        // An empty `teamName` is falsy in legacy, so it does not filter.
        let empty_team = lite_metadata_from_window(
            "{\"type\":\"user\",\"uuid\":\"u\",\"teamName\":\"\",\"message\":{\"content\":\"x\"}}\n",
            "",
            &builtins,
        );
        assert!(!empty_team.is_filtered_from_resume());
        // A plain session and an empty (unreadable) head stay listable.
        assert!(!lite_metadata_from_window("", "", &builtins).is_filtered_from_resume());

        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("plain.jsonl");
        fs::write(
            &plain,
            "{\"type\":\"user\",\"uuid\":\"u1\",\"message\":{\"content\":\"hi\"}}\n",
        )
        .unwrap();
        assert!(legacy_transcript_is_listable(&plain).unwrap());
        let sidechain = dir.path().join("side.jsonl");
        fs::write(
            &sidechain,
            "{\"type\":\"user\",\"uuid\":\"u1\",\"isSidechain\":true,\"message\":{\"content\":\"hi\"}}\n",
        )
        .unwrap();
        assert!(!legacy_transcript_is_listable(&sidechain).unwrap());
        let teammate = dir.path().join("team.jsonl");
        fs::write(
            &teammate,
            "{\"type\":\"user\",\"uuid\":\"u1\",\"teamName\":\"team-a\",\"message\":{\"content\":\"hi\"}}\n",
        )
        .unwrap();
        assert!(!legacy_transcript_is_listable(&teammate).unwrap());
        // A missing file is not an error and never filters a listing entry.
        assert!(legacy_transcript_is_listable(&dir.path().join("missing.jsonl")).unwrap());

        // `--continue` takes the first listable candidate, skipping the
        // filtered newest transcripts rather than resuming them.
        let file = |path: &Path, session_id: &str, modified_ms: u64| LegacySessionFile {
            path: path.to_path_buf(),
            session_id: session_id.to_owned(),
            project_dir: dir.path().to_path_buf(),
            modified_ms: Some(modified_ms),
            created_ms: None,
            size: 1,
        };
        let newest = file(&sidechain, "side", 300);
        let chosen = first_listable_session(vec![
            newest.clone(),
            file(&teammate, "team", 200),
            file(&plain, "plain", 100),
        ])
        .unwrap();
        assert_eq!(chosen.session_id, "plain");
        // Nothing listable means no continuation target at all.
        assert!(first_listable_session(vec![newest]).is_none());
    }

    #[test]
    fn a_later_sidechain_entry_does_not_hide_the_main_transcript() {
        // `listSessionsImpl.ts:86-94` reads only the first line. A main
        // transcript that later appended a subagent turn must still be
        // listable and must not be reported as a sidechain session.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("main.jsonl");
        fs::write(
            &path,
            concat!(
                "{\"type\":\"user\",\"uuid\":\"u1\",\"parentUuid\":null,\"message\":{\"content\":\"main prompt\"}}\n",
                "{\"type\":\"assistant\",\"uuid\":\"a1\",\"parentUuid\":\"u1\",\"message\":{\"content\":\"main answer\"}}\n",
                "{\"type\":\"assistant\",\"uuid\":\"side\",\"parentUuid\":\"a1\",\"isSidechain\":true,\"message\":{\"content\":\"subagent\"}}\n"
            ),
        )
        .unwrap();
        assert!(legacy_transcript_is_listable(&path).unwrap());
        let metadata = read_lite_metadata(&path, &|_| false).unwrap();
        assert!(!metadata.is_sidechain);
        assert_eq!(metadata.first_prompt, "main prompt");
    }

    // --- chain helpers ------------------------------------------------------

    #[test]
    fn an_unresolved_tool_use_survives_a_quarantined_line_elsewhere() {
        let text = concat!(
            "{\"type\":\"user\",\"uuid\":\"u1\",\"parentUuid\":null,\"sessionId\":\"s\",\"message\":{\"content\":\"go\"}}\n",
            "{\"type\":\"assistant\",\"uuid\":\"a1\",\"parentUuid\":\"u1\",\"sessionId\":\"s\",\"message\":{\"content\":[{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"Read\",\"input\":{}}]}}\n",
            "{this line is broken}\n"
        );
        let transcript = parse_transcript(Path::new("fixture.jsonl"), text);
        assert_eq!(transcript.quarantine.len(), 1);
        let found = find_unresolved_tool_use(&transcript, "t1").expect("tool_use is found");
        assert_eq!(found.uuid.as_deref(), Some("a1"));
        assert!(find_unresolved_tool_use(&transcript, "missing").is_none());
        // Once the result lands, the tool use is resolved.
        let answered = format!(
            "{text}{{\"type\":\"user\",\"uuid\":\"r1\",\"parentUuid\":\"a1\",\"sessionId\":\"s\",\"message\":{{\"content\":[{{\"type\":\"tool_result\",\"tool_use_id\":\"t1\",\"content\":\"done\"}}]}}}}\n"
        );
        let answered = parse_transcript(Path::new("fixture.jsonl"), &answered);
        assert!(find_unresolved_tool_use(&answered, "t1").is_none());
    }

    #[test]
    fn visible_message_counting_ignores_tool_only_and_meta_turns() {
        let text = concat!(
            "{\"type\":\"user\",\"uuid\":\"u1\",\"sessionId\":\"s\",\"message\":{\"content\":\"ask\"}}\n",
            "{\"type\":\"assistant\",\"uuid\":\"a1\",\"parentUuid\":\"u1\",\"sessionId\":\"s\",\"message\":{\"content\":[{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"Read\",\"input\":{}}]}}\n",
            "{\"type\":\"user\",\"uuid\":\"r1\",\"parentUuid\":\"a1\",\"sessionId\":\"s\",\"message\":{\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"t1\",\"content\":\"out\"}]}}\n",
            "{\"type\":\"user\",\"uuid\":\"m1\",\"isMeta\":true,\"sessionId\":\"s\",\"message\":{\"content\":\"injected\"}}\n",
            "{\"type\":\"assistant\",\"uuid\":\"a2\",\"parentUuid\":\"m1\",\"sessionId\":\"s\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"  \"}]}}\n",
            "{\"type\":\"system\",\"uuid\":\"s1\",\"subtype\":\"turn_duration\",\"sessionId\":\"s\"}\n",
            "{\"type\":\"user\",\"uuid\":\"u2\",\"parentUuid\":\"s1\",\"sessionId\":\"s\",\"message\":{\"content\":[{\"type\":\"image\",\"source\":{\"type\":\"base64\",\"data\":\"AA==\"}}]}}\n"
        );
        let transcript = parse_transcript(Path::new("fixture.jsonl"), text);
        // ask, plus the image-only user turn (media is visible), but not the
        // tool-only, meta, whitespace-only or system entries.
        assert_eq!(count_visible_messages(&transcript.entries), 2);
        let stripped = remove_extra_fields(&transcript.entries);
        assert_eq!(stripped.len(), transcript.entries.len());
        for value in &stripped {
            assert!(value.get("parentUuid").is_none(), "{value}");
            assert!(value.get("isSidechain").is_none(), "{value}");
            assert!(value.get("type").is_some(), "{value}");
        }
    }

    #[test]
    fn resume_uses_the_latest_instant_within_a_second() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("history.jsonl");
        let body = r#"{"type":"user","uuid":"u","sessionId":"rapid","timestamp":"2026-01-01T00:00:00.100Z","message":{"content":"question"}}
{"type":"assistant","uuid":"a","parentUuid":"u","timestamp":"2026-01-01T00:00:00.900Z","message":{"content":"latest reply"}}
{"type":"assistant","uuid":"b","parentUuid":"u","timestamp":"2026-01-01T00:00:00.400Z","message":{"content":"older branch"}}"#;
        fs::write(&source, body).unwrap();
        let locator = crate::session::SessionLocator::new(dir.path()).unwrap();
        locator.import_legacy(&source, None).unwrap();

        let reopened = crate::session::SessionLocator::new(dir.path()).unwrap();
        let session = reopened.load("rapid").unwrap();
        let messages: Vec<_> = session
            .messages
            .iter()
            .map(|msg| msg.content.as_str())
            .collect();
        assert_eq!(messages, ["question", "latest reply"]);
        let transcript = reopened.read_legacy(&source).unwrap();
        assert_eq!(transcript.latest_leaf_uuid().as_deref(), Some("a"));
        assert_eq!(fs::read_to_string(&source).unwrap(), body);
    }

    #[test]
    fn resume_uses_the_latest_instant_across_offsets_and_ignores_invalid_dates() {
        let text = r#"{"type":"user","uuid":"u","timestamp":"1969-12-31T20:00:00Z","content":"question"}
{"type":"assistant","uuid":"a","parentUuid":"u","timestamp":"1969-12-31T23:00:00Z","content":"latest reply"}
{"type":"assistant","uuid":"b","parentUuid":"u","timestamp":"1970-01-01T00:30:00+02:00","content":"older branch"}
{"type":"assistant","uuid":"tie","parentUuid":"u","timestamp":"1970-01-01T00:00:00+01:00","content":"same instant as a"}
{"type":"assistant","uuid":"c","parentUuid":"u","timestamp":"2099-13-01T00:00:00Z","content":"invalid date"}"#;
        let transcript = parse_transcript(Path::new("history.jsonl"), text);
        assert_eq!(transcript.latest_leaf_uuid().as_deref(), Some("tie"));
        assert_eq!(transcript.main_conversation_chain(), [0, 1]);
    }

    #[test]
    fn the_parent_chain_walk_and_recovery_stay_stable_after_the_new_helpers() {
        // Guard the pre-existing contract while the new write/list paths land:
        // an appended metadata entry must not steal the chain leaf.
        let text = concat!(
            "{\"type\":\"user\",\"uuid\":\"u1\",\"parentUuid\":null,\"sessionId\":\"s\",\"message\":{\"content\":\"go\"}}\n",
            "{\"type\":\"assistant\",\"uuid\":\"a1\",\"parentUuid\":\"u1\",\"sessionId\":\"s\",\"message\":{\"content\":\"done\"}}\n",
            "{\"type\":\"tag\",\"sessionId\":\"s\",\"tag\":\"x\"}\n"
        );
        let transcript = parse_transcript(Path::new("fixture.jsonl"), text);
        let chain = transcript.conversation_chain();
        assert_eq!(chain.len(), 2);
        assert_eq!(transcript.latest_leaf_uuid().as_deref(), Some("a1"));
    }

    // --- read-path rewrites (preservedSegment relink, snip removals) --------
    //
    // Expected states below were captured by running the legacy functions
    // verbatim under bun (`.tmp-session-probe/relink-probe.mjs`).

    fn chain_uuids(transcript: &LegacyTranscript) -> Vec<String> {
        transcript
            .conversation_chain()
            .iter()
            .map(|index| transcript.entries[*index].uuid.clone().unwrap_or_default())
            .collect()
    }

    #[test]
    fn preserved_segment_relinks_and_prunes_like_the_loaded_map() {
        // head -> the boundary (anchor), the anchor's other child -> tail,
        // and everything before the boundary except the preserved segment is
        // pruned (u1 disappears, a1/u2 survive).
        let text = concat!(
            "{\"type\":\"user\",\"uuid\":\"u1\",\"parentUuid\":null,\"sessionId\":\"s\",\"message\":{\"content\":\"old\"}}\n",
            "{\"type\":\"assistant\",\"uuid\":\"a1\",\"parentUuid\":\"u1\",\"sessionId\":\"s\",\"message\":{\"content\":\"kept head\"}}\n",
            "{\"type\":\"assistant\",\"uuid\":\"u2\",\"parentUuid\":\"a1\",\"sessionId\":\"s\",\"message\":{\"content\":\"kept tail\"}}\n",
            "{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"uuid\":\"b\",\"parentUuid\":null,\"sessionId\":\"s\",\"compactMetadata\":{\"trigger\":\"auto\",\"preservedSegment\":{\"headUuid\":\"a1\",\"anchorUuid\":\"b\",\"tailUuid\":\"u2\"}}}\n",
            "{\"type\":\"user\",\"uuid\":\"s\",\"parentUuid\":\"b\",\"sessionId\":\"s\",\"message\":{\"content\":\"summary\"}}\n"
        );
        let transcript = parse_transcript(Path::new("fixture.jsonl"), text);
        assert_eq!(chain_uuids(&transcript), ["b", "a1", "u2", "s"]);
        assert_eq!(transcript.latest_leaf_uuid().as_deref(), Some("s"));
    }

    #[test]
    fn a_broken_preserved_walk_leaves_the_transcript_untouched() {
        // The tail -> head walk never reaches "ghost", so the pass returns
        // before the prune and before the relink (legacy logs
        // `tengu_relink_walk_broken` and returns).
        let text = concat!(
            "{\"type\":\"user\",\"uuid\":\"u1\",\"parentUuid\":null,\"sessionId\":\"s\",\"message\":{\"content\":\"old\"}}\n",
            "{\"type\":\"assistant\",\"uuid\":\"a1\",\"parentUuid\":\"u1\",\"sessionId\":\"s\",\"timestamp\":\"2026-01-01T00:00:02.000Z\",\"message\":{\"content\":\"newest\"}}\n",
            "{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"uuid\":\"b\",\"parentUuid\":null,\"sessionId\":\"s\",\"compactMetadata\":{\"trigger\":\"auto\",\"preservedSegment\":{\"headUuid\":\"ghost\",\"anchorUuid\":\"b\",\"tailUuid\":\"a1\"}}}\n",
            "{\"type\":\"user\",\"uuid\":\"s\",\"parentUuid\":\"b\",\"sessionId\":\"s\",\"message\":{\"content\":\"summary\"}}\n"
        );
        let transcript = parse_transcript(Path::new("fixture.jsonl"), text);
        assert_eq!(chain_uuids(&transcript), ["u1", "a1"]);
        assert_eq!(transcript.latest_leaf_uuid().as_deref(), Some("a1"));
    }

    #[test]
    fn a_stale_preserved_segment_still_prunes_at_the_last_boundary() {
        // A later segment-less boundary makes b1's segment stale: no relink,
        // but the prefix before the absolute-last boundary is pruned anyway.
        let text = concat!(
            "{\"type\":\"user\",\"uuid\":\"u1\",\"parentUuid\":null,\"sessionId\":\"s\",\"message\":{\"content\":\"old\"}}\n",
            "{\"type\":\"assistant\",\"uuid\":\"a1\",\"parentUuid\":\"u1\",\"sessionId\":\"s\",\"message\":{\"content\":\"answer\"}}\n",
            "{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"uuid\":\"b1\",\"parentUuid\":null,\"sessionId\":\"s\",\"compactMetadata\":{\"trigger\":\"auto\",\"preservedSegment\":{\"headUuid\":\"a1\",\"anchorUuid\":\"b1\",\"tailUuid\":\"a1\"}}}\n",
            "{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"uuid\":\"b2\",\"parentUuid\":null,\"sessionId\":\"s\",\"compactMetadata\":{\"trigger\":\"manual\",\"preTokens\":1}}\n",
            "{\"type\":\"user\",\"uuid\":\"s2\",\"parentUuid\":\"b2\",\"sessionId\":\"s\",\"message\":{\"content\":\"after\"}}\n"
        );
        let transcript = parse_transcript(Path::new("fixture.jsonl"), text);
        assert_eq!(chain_uuids(&transcript), ["b2", "s2"]);
    }

    #[test]
    fn snip_removals_relink_survivors_across_the_removed_range() {
        // a2's parent dangled into the removed [a1, u2] range and now walks
        // back to the first surviving ancestor, u1.
        let text = concat!(
            "{\"type\":\"user\",\"uuid\":\"u1\",\"parentUuid\":null,\"sessionId\":\"s\",\"message\":{\"content\":\"keep\"}}\n",
            "{\"type\":\"assistant\",\"uuid\":\"a1\",\"parentUuid\":\"u1\",\"sessionId\":\"s\",\"message\":{\"content\":\"removed 1\"}}\n",
            "{\"type\":\"user\",\"uuid\":\"u2\",\"parentUuid\":\"a1\",\"sessionId\":\"s\",\"message\":{\"content\":\"removed 2\"}}\n",
            "{\"type\":\"assistant\",\"uuid\":\"a2\",\"parentUuid\":\"u2\",\"sessionId\":\"s\",\"message\":{\"content\":\"keep too\"}}\n",
            "{\"type\":\"system\",\"subtype\":\"snip_boundary\",\"uuid\":\"sn\",\"parentUuid\":null,\"sessionId\":\"s\",\"snipMetadata\":{\"removedUuids\":[\"a1\",\"u2\"]}}\n",
            "{\"type\":\"user\",\"uuid\":\"u3\",\"parentUuid\":\"a2\",\"sessionId\":\"s\",\"message\":{\"content\":\"newest\"}}\n"
        );
        let transcript = parse_transcript(Path::new("fixture.jsonl"), text);
        assert_eq!(chain_uuids(&transcript), ["u1", "a2", "u3"]);
        assert_eq!(transcript.latest_leaf_uuid().as_deref(), Some("u3"));
    }

    #[test]
    fn a_snip_path_through_a_removed_root_resolves_to_a_rootless_message() {
        // The backward walk (a1 -> u1 -> null) ends at a removed root, so the
        // survivor becomes chain-root behaviour: the pre-snip history is gone.
        let text = concat!(
            "{\"type\":\"user\",\"uuid\":\"u1\",\"parentUuid\":null,\"sessionId\":\"s\",\"message\":{\"content\":\"removed root\"}}\n",
            "{\"type\":\"assistant\",\"uuid\":\"a1\",\"parentUuid\":\"u1\",\"sessionId\":\"s\",\"message\":{\"content\":\"removed\"}}\n",
            "{\"type\":\"system\",\"subtype\":\"snip_boundary\",\"uuid\":\"sn\",\"parentUuid\":null,\"sessionId\":\"s\",\"snipMetadata\":{\"removedUuids\":[\"a1\",\"u1\"]}}\n",
            "{\"type\":\"user\",\"uuid\":\"u3\",\"parentUuid\":\"a1\",\"sessionId\":\"s\",\"message\":{\"content\":\"survivor\"}}\n"
        );
        let transcript = parse_transcript(Path::new("fixture.jsonl"), text);
        assert_eq!(chain_uuids(&transcript), ["u3"]);
        assert_eq!(transcript.latest_leaf_uuid().as_deref(), Some("u3"));
    }

    // --- write path ---------------------------------------------------------

    #[test]
    fn a_written_entry_keeps_legacy_key_order_with_parent_uuid_first() {
        let entry = TranscriptWrite::new(EntryKind::User, "u1", "2026-01-01T00:00:00.000Z")
            .parent("root")
            .field("sessionId", json!("s"))
            .field(
                "message",
                json!({"role": "user", "content": [{"type": "text", "text": "hi"}]}),
            );
        // Legacy `walkChainBeforeParse` classifies a line by matching the bytes
        // `{"parentUuid":` at offset 0, so the serialized order — not just the
        // content — has to survive.
        let line = entry.to_line().unwrap();
        assert!(
            line.starts_with(r#"{"parentUuid":"root","uuid":"u1","timestamp":""#),
            "{line}"
        );
        assert!(line.ends_with(r#","type":"user"}"#), "{line}");
        // The line parses back to every field a reader needs.
        let parsed: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed["uuid"], "u1");
        assert_eq!(parsed["parentUuid"], "root");
        assert_eq!(parsed["type"], "user");
        assert_eq!(parsed["timestamp"], "2026-01-01T00:00:00.000Z");
        assert_eq!(parsed["sessionId"], "s");
        assert_eq!(parsed["message"]["content"][0]["text"], "hi");
        // A chain root keeps an explicit null, exactly like legacy's writer.
        assert_eq!(
            TranscriptWrite::new(EntryKind::User, "u0", "t")
                .to_line()
                .unwrap(),
            r#"{"parentUuid":null,"uuid":"u0","timestamp":"t","type":"user"}"#
        );
        // A repeated field name would silently drop data, so it is refused.
        let repeated = TranscriptWrite::new(EntryKind::User, "u2", "t")
            .field("sessionId", json!("a"))
            .field("sessionId", json!("b"));
        assert!(
            repeated
                .to_line()
                .unwrap_err()
                .to_string()
                .contains("would be silently dropped")
        );
    }

    /// Question 2 of the persistence audit: does the port WRITE a transcript line
    /// a legacy reader would understand?
    ///
    /// `isMeta` was the one field this lane's predecessor added an arm for, so
    /// the neighbours are the risk: a line can carry the right `isMeta` and still
    /// be unreadable to legacy if `isSidechain` or `isCompactSummary` is spelled
    /// wrong, because those decide whether legacy treats the turn as a sidechain
    /// (excluded from resume) or as a compaction summary (excluded from the
    /// prompt). This writes every flag through the REAL writer
    /// ([`TranscriptWrite::to_line`], the only function that assembles a line) and
    /// reads it back through the REAL reader ([`parse_entry`] →
    /// [`TranscriptEntry`], the only function that turns a line into a record),
    /// then asserts each flag landed.
    ///
    /// The parser is this build's port of legacy's rules, so a green here proves
    /// the port is SELF-consistent, not that legacy agrees. What makes it worth
    /// pinning anyway: `to_line` assembles the object as text in legacy key order
    /// precisely because legacy `walkChainBeforeParse` matches the literal bytes
    /// `{"parentUuid":` at offset 0, and `session_jsonl`'s own notes record that a
    /// sorted-key writer produced files its own reader misclassified. The flag
    /// spellings below are the contract this build's reader enforces.
    #[test]
    fn the_writers_neighbour_flags_round_trip_through_the_reader() {
        let line = TranscriptWrite::new(EntryKind::User, "u1", "2026-10-29T00:00:00.000Z")
            .parent("root")
            .field("sessionId", json!("s"))
            .field("isSidechain", json!(false))
            .field("isMeta", json!(true))
            .field("isCompactSummary", json!(false))
            .field("cwd", json!("/work"))
            .field("gitBranch", json!("main"))
            .field("version", json!("2.0.0"))
            .field("userType", json!("external"))
            .field("entrypoint", json!("cli"))
            .field("slug", json!("plan-slug"))
            .field("level", json!("info"))
            .field("subtype", json!("note"))
            .field("agentId", json!("agent-1"))
            .field(
                "message",
                json!({"id": "msg-1", "role": "user", "content": [{"type": "text", "text": "hi"}]}),
            )
            .to_line()
            .expect("the entry serializes");
        let entry = parse_entry(&line, 1).expect("the line parses back");
        assert_eq!(entry.kind, EntryKind::User);
        assert_eq!(entry.uuid.as_deref(), Some("u1"));
        assert_eq!(entry.parent_uuid.as_deref(), Some("root"));
        assert_eq!(entry.session_id.as_deref(), Some("s"));
        assert_eq!(entry.cwd.as_deref(), Some("/work"));
        assert_eq!(entry.git_branch.as_deref(), Some("main"));
        assert_eq!(entry.version.as_deref(), Some("2.0.0"));
        assert_eq!(entry.user_type.as_deref(), Some("external"));
        assert_eq!(entry.entrypoint.as_deref(), Some("cli"));
        assert_eq!(entry.slug.as_deref(), Some("plan-slug"));
        assert_eq!(entry.level.as_deref(), Some("info"));
        assert_eq!(entry.subtype.as_deref(), Some("note"));
        assert_eq!(entry.agent_id.as_deref(), Some("agent-1"));
        assert_eq!(entry.message_id.as_deref(), Some("msg-1"));
        // The three booleans, which is what the brief asked about. `false` alone
        // is not enough to prove the reader reads the field — a parser that hard-
        // coded `false` would pass — so the same writer is exercised with `true`
        // as well, and the two records must disagree.
        assert!(entry.is_meta, "isMeta must survive the writer");
        assert!(!entry.is_sidechain);
        assert!(!entry.is_compact_summary);
        assert_eq!(entry.text_content(), "hi");

        let true_line =
            TranscriptWrite::new(EntryKind::Assistant, "a1", "2026-10-29T00:00:01.000Z")
                .field("isSidechain", json!(true))
                .field("isMeta", json!(true))
                .field("isCompactSummary", json!(true))
                .field(
                    "message",
                    json!({"role": "assistant", "content": [{"type": "text", "text": "summary"}]}),
                )
                .to_line()
                .expect("the entry serializes");
        let true_entry = parse_entry(&true_line, 2).expect("the line parses back");
        assert!(
            true_entry.is_sidechain && true_entry.is_compact_summary && true_entry.is_meta,
            "all three flags must read as TRUE when the line says true: \
             is_sidechain={} is_compact_summary={} is_meta={}",
            true_entry.is_sidechain,
            true_entry.is_compact_summary,
            true_entry.is_meta
        );
        // And the wire spelling is legacy's, byte for byte.
        assert!(true_line.contains(r#""isSidechain":true"#), "{true_line}");
        assert!(
            true_line.contains(r#""isCompactSummary":true"#),
            "{true_line}"
        );
        assert!(true_line.contains(r#""isMeta":true"#), "{true_line}");
    }

    /// The other half of question 2: which of those neighbours a legacy
    /// conversation turn actually carries, and which the port's writer can
    /// therefore be trusted to emit for one.
    ///
    /// Measured rather than assumed. `isSidechain` is written by the ONE
    /// production conversation writer in this build
    /// (`subagent_runner.rs:1250`, always `true` — sidechain transcripts only),
    /// and `isMeta` / `isCompactSummary` are written by NOTHING: the port's main
    /// conversation is a Rust-native `Session` JSON, not JSONL. So the port can
    /// READ a legacy line with any of these flags, and can WRITE a sidechain line,
    /// but never writes a main-thread conversation line legacy could resume from.
    ///
    /// That is a one-way gap in the format, not a bug in a field. Pinning it here
    /// keeps it visible: the grep below is the whole population of conversation
    /// writers.
    #[test]
    fn the_port_writes_sidechain_and_metadata_lines_but_never_a_main_conversation_line() {
        // `TranscriptWrite` is the writer; a `User`/`Assistant` entry carrying
        // `isSidechain: false` would be a main-thread conversation line. The only
        // producers in this tree are `subagent_runner` (sidechain, always true),
        // `commands.rs:/color` (an `agent-color` metadata line) and
        // `session_jsonl`'s own `pr-link` writer.
        //
        // Asserted as a source fact rather than a byte: a writer that starts
        // emitting a main-thread conversation line must fail here so the legacy
        // readback contract gets a test at the same time.
        let sources = [
            (
                "rust/subagent_runner.rs",
                include_str!("subagent_runner.rs"),
            ),
            ("rust/commands.rs", include_str!("commands.rs")),
        ];
        let main_line_writers: Vec<&str> = sources
            .iter()
            .filter(|(_, source)| {
                source.contains(".append_text(EntryKind::User")
                    || source.contains("TranscriptWrite::new(EntryKind::User")
                    || source.contains("TranscriptWrite::new(EntryKind::Assistant")
            })
            .map(|(name, _)| *name)
            .collect();
        assert_eq!(
            main_line_writers,
            vec!["rust/subagent_runner.rs"],
            "a new writer emits conversation lines; its lines now need a legacy \
             readback test (see `the_writers_neighbour_flags_round_trip_through_the_reader`)"
        );
        // And that one writer stamps every line as a sidechain, which is what
        // keeps a subagent chain out of the resume picker.
        let subagent = sources[0].1;
        assert!(
            subagent.contains(r#".field("isSidechain", json!(true))"#),
            "the one conversation writer must keep stamping isSidechain: true"
        );
    }

    #[test]
    fn appending_writes_one_line_and_creates_the_parent_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("codeness");
        let path = root.join("projects").join("-work").join("s1.jsonl");
        let first = TranscriptWrite::new(EntryKind::User, "u1", "2026-01-01T00:00:00.000Z")
            .field("sessionId", json!("s1"))
            .field("message", json!({"role": "user", "content": "one"}));
        append_entry(&root, &path, &first).unwrap();
        let second = TranscriptWrite::new(EntryKind::Assistant, "a1", "2026-01-01T00:00:01.000Z")
            .parent("u1")
            .field("message", json!({"role": "assistant", "content": "two"}));
        append_entry(&root, &path, &second).unwrap();
        let written = fs::read_to_string(&path).unwrap();
        assert_eq!(written.lines().count(), 2);
        // The appended file is readable by the same parser, in chain order.
        let transcript = read_transcript(&path).unwrap();
        assert_eq!(
            transcript.quarantine.len(),
            0,
            "{:?}",
            transcript.quarantine
        );
        assert_eq!(transcript.conversation_chain().len(), 2);
        assert_eq!(transcript.entries[1].parent_uuid.as_deref(), Some("u1"));
    }

    #[test]
    fn a_torn_final_line_is_repaired_rather_than_concatenated() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("codeness");
        fs::create_dir_all(&root).unwrap();
        let path = root.join("s2.jsonl");
        fs::write(
            &path,
            "{\"type\":\"user\",\"uuid\":\"u1\",\"message\":{\"content\":\"one\"}}",
        )
        .unwrap();
        append_entry(
            &root,
            &path,
            &TranscriptWrite::new(EntryKind::User, "u2", "t")
                .field("message", json!({"role": "user", "content": "two"})),
        )
        .unwrap();
        let transcript = read_transcript(&path).unwrap();
        assert!(
            transcript.quarantine.is_empty(),
            "the pre-existing record became parseable: {:?}",
            transcript.quarantine
        );
        assert_eq!(transcript.entries.len(), 2);
    }

    #[test]
    fn the_write_path_refuses_every_path_outside_the_rust_native_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("codeness");
        fs::create_dir_all(&root).unwrap();
        let entry = TranscriptWrite::new(EntryKind::User, "u1", "t");
        // A sibling of the native root is refused before any byte is written.
        let outside = dir.path().join("elsewhere.jsonl");
        let error = append_entry(&root, &outside, &entry)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("outside the Rust-native directory"),
            "{error}"
        );
        assert!(!outside.exists());
        // A directory that merely shares a prefix with the root is not inside it.
        let lookalike = dir.path().join("codeness-impostor").join("s.jsonl");
        assert!(
            append_entry(&root, &lookalike, &entry)
                .unwrap_err()
                .to_string()
                .contains("outside the Rust-native directory")
        );
        // Reject `..` even when the final lexical path happens to land back
        // under the root. The path resolver would otherwise be free to traverse
        // a symlink before the normalize-looking suffix is evaluated.
        let traversal = root.join("missing").join("..").join("s.jsonl");
        assert!(
            append_entry(&root, &traversal, &entry)
                .unwrap_err()
                .to_string()
                .contains("outside the Rust-native directory")
        );
        // A line without its newline cannot be appended — it would merge records.
        assert!(append_line(&root, &root.join("s.jsonl"), b"{\"a\":1}").is_err());
    }

    #[test]
    fn concurrent_appends_keep_every_jsonl_record_parseable() {
        const WRITERS: usize = 8;
        const RECORDS_PER_WRITER: usize = 40;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("codeness");
        fs::create_dir_all(&root).unwrap();
        let path = root.join("concurrent.jsonl");
        let mut threads = Vec::new();
        for writer in 0..WRITERS {
            let root = root.clone();
            let path = path.clone();
            threads.push(std::thread::spawn(move || {
                for record in 0..RECORDS_PER_WRITER {
                    let id = format!("u-{writer}-{record}");
                    append_entry(
                        &root,
                        &path,
                        &TranscriptWrite::new(EntryKind::User, id.clone(), "t")
                            .field("sessionId", json!("concurrent"))
                            .field("message", json!({"content": id})),
                    )
                    .unwrap();
                }
            }));
        }
        for thread in threads {
            thread.join().unwrap();
        }

        let transcript = read_transcript(&path).unwrap();
        assert!(
            transcript.quarantine.is_empty(),
            "{:?}",
            transcript.quarantine
        );
        assert_eq!(transcript.entries.len(), WRITERS * RECORDS_PER_WRITER);
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_target_below_a_symlink_cannot_escape_the_native_root() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("codeness");
        let outside = dir.path().join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        symlink(&outside, root.join("link")).unwrap();
        let target = root.join("link").join("escape.jsonl");
        let entry = TranscriptWrite::new(EntryKind::User, "u1", "t");

        let error = append_entry(&root, &target, &entry)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("outside the Rust-native directory"),
            "{error}"
        );
        assert!(!outside.join("escape.jsonl").exists());
    }

    #[test]
    fn duplicate_session_candidates_keep_the_newest_copy() {
        let uuid = "f47ac10b-58cc-4372-a567-0e02b2c3d479";
        let older = LegacySessionFile {
            path: PathBuf::from("/a").join(format!("{uuid}.jsonl")),
            session_id: uuid.to_owned(),
            project_dir: PathBuf::from("/a"),
            modified_ms: Some(100),
            created_ms: None,
            size: 10,
        };
        let newer = LegacySessionFile {
            path: PathBuf::from("/b").join(format!("{uuid}.jsonl")),
            project_dir: PathBuf::from("/b"),
            modified_ms: Some(200),
            ..older.clone()
        };
        let distinct = LegacySessionFile {
            path: PathBuf::from("/c/other.jsonl"),
            session_id: "other".to_owned(),
            project_dir: PathBuf::from("/c"),
            modified_ms: Some(50),
            created_ms: None,
            size: 1,
        };
        let deduped = deduplicate_by_session_id(vec![older, newer.clone(), distinct.clone()]);
        assert_eq!(deduped.len(), 2);
        assert_eq!(deduped[0], newer, "newest first");
        assert_eq!(deduped[1], distinct);
        // An unknown mtime never beats a known one.
        let unknown = LegacySessionFile {
            modified_ms: None,
            ..newer.clone()
        };
        let deduped = deduplicate_by_session_id(vec![unknown, newer.clone()]);
        assert_eq!(deduped.len(), 1);
        assert_eq!(deduped[0], newer);
    }

    /// Two copies of one session id with the same mtime used to depend on
    /// `read_dir` order, because dedup kept the first candidate. The
    /// descending-path tie-break must pick the same copy for either input
    /// order, and that copy must sort first.
    #[test]
    fn equal_mtime_duplicates_choose_the_same_copy_in_every_order() {
        let uuid = "f47ac10b-58cc-4372-a567-0e02b2c3d479";
        let alpha = LegacySessionFile {
            path: PathBuf::from("/a").join(format!("{uuid}.jsonl")),
            session_id: uuid.to_owned(),
            project_dir: PathBuf::from("/a"),
            modified_ms: Some(100),
            created_ms: None,
            size: 10,
        };
        let beta = LegacySessionFile {
            path: PathBuf::from("/b").join(format!("{uuid}.jsonl")),
            project_dir: PathBuf::from("/b"),
            ..alpha.clone()
        };
        let expected = beta.path.clone();

        let forward = deduplicate_by_session_id(vec![alpha.clone(), beta.clone()]);
        let reverse = deduplicate_by_session_id(vec![beta, alpha]);
        assert_eq!(forward.len(), 1);
        assert_eq!(forward[0].path, expected, "the greater path wins the tie");
        assert_eq!(reverse.len(), 1);
        assert_eq!(reverse[0].path, expected, "input order must not decide");

        let mut sorted = vec![
            LegacySessionFile {
                path: PathBuf::from("/a").join(format!("{uuid}.jsonl")),
                ..forward[0].clone()
            },
            forward[0].clone(),
        ];
        sort_session_files(&mut sorted);
        assert_eq!(sorted[0].path, expected);
    }

    #[test]
    fn session_file_sort_and_dedup_tie_break_on_birth_time() {
        // Legacy `sortLogs` (`src/types/logs.ts:319-329`): modified newest
        // first, then created (birthtime) newest first; a missing birth time
        // behaves as the epoch, exactly like a legacy birthtime of 0.
        let file =
            |session_id: &str, modified_ms: u64, created_ms: Option<u64>| LegacySessionFile {
                path: PathBuf::from("/p").join(format!("{session_id}.jsonl")),
                session_id: session_id.to_owned(),
                project_dir: PathBuf::from("/p"),
                modified_ms: Some(modified_ms),
                created_ms,
                size: 1,
            };
        let mut files = vec![
            file("equal-old-created", 100, Some(10)),
            file("equal-new-created", 100, Some(20)),
            file("no-created", 100, None),
            file("newer-mtime", 200, Some(0)),
        ];
        sort_session_files(&mut files);
        assert_eq!(
            files
                .iter()
                .map(|file| file.session_id.as_str())
                .collect::<Vec<_>>(),
            [
                "newer-mtime",
                "equal-new-created",
                "equal-old-created",
                "no-created"
            ]
        );
        // `deduplicateLogsBySessionId` ends with the same order (and keeps the
        // first candidate on an equal modification time).
        let deduped = deduplicate_by_session_id(vec![
            file("same", 100, Some(5)),
            file("same", 100, Some(50)),
            file("other", 90, Some(5)),
        ]);
        assert_eq!(
            deduped
                .iter()
                .map(|file| file.session_id.as_str())
                .collect::<Vec<_>>(),
            ["same", "other"]
        );
        assert_eq!(deduped[0].created_ms, Some(5));
    }

    // --- legacy `/branch` entry rewriting ----------------------------------

    #[test]
    fn branch_transcript_drops_sidechains_and_metadata_and_rechains_survivors() {
        let source = concat!(
            "{\"type\":\"user\",\"uuid\":\"u1\",\"parentUuid\":null,\"sessionId\":\"origin\",\"message\":{\"content\":\"hello\"}}\n",
            "{\"type\":\"assistant\",\"uuid\":\"a1\",\"parentUuid\":\"u1\",\"sessionId\":\"origin\",\"message\":{\"content\":\"one\"}}\n",
            "{\"type\":\"user\",\"uuid\":\"side\",\"parentUuid\":\"a1\",\"sessionId\":\"origin\",\"isSidechain\":true,\"message\":{\"content\":\"subagent\"}}\n",
            "{\"type\":\"progress\",\"uuid\":\"p1\",\"parentUuid\":\"a1\",\"sessionId\":\"origin\"}\n",
            "{\"type\":\"tag\",\"sessionId\":\"origin\",\"tag\":\"old\"}\n",
            "{\"type\":\"assistant\",\"uuid\":\"a2\",\"parentUuid\":\"a1\",\"sessionId\":\"origin\",\"message\":{\"content\":\"two\"}}\n"
        );
        let entries = parse_transcript(Path::new("origin.jsonl"), source).entries;
        let forked = branch_transcript(&entries, "fork-1", "origin");
        assert_eq!(
            forked
                .iter()
                .map(|entry| entry.uuid.as_deref().unwrap())
                .collect::<Vec<_>>(),
            ["u1", "a1", "a2"]
        );
        assert_eq!(forked[0].parent_uuid, None);
        assert_eq!(forked[1].parent_uuid.as_deref(), Some("u1"));
        assert_eq!(forked[2].parent_uuid.as_deref(), Some("a1"));
        assert!(
            forked
                .iter()
                .all(|entry| entry.session_id.as_deref() == Some("fork-1"))
        );
        assert!(forked.iter().all(|entry| !entry.is_sidechain));
        assert_eq!(forked[0].raw["parentUuid"], Value::Null);
        assert_eq!(forked[1].raw["parentUuid"], "u1");
        assert_eq!(forked[0].raw["forkedFrom"]["sessionId"], "origin");
        assert_eq!(forked[0].raw["forkedFrom"]["messageUuid"], "u1");
        assert_eq!(forked[2].raw["forkedFrom"]["messageUuid"], "a2");
        assert_eq!(
            forked[0]
                .forked_from
                .as_ref()
                .unwrap()
                .message_uuid
                .as_str(),
            "u1"
        );
        // The original entry is untouched: the rewrite is a copy.
        assert_eq!(entries[0].parent_uuid, None);
        assert_eq!(entries[0].raw["sessionId"], "origin");
        assert!(entries[0].forked_from.is_none());
    }

    #[test]
    fn branch_transcript_carries_content_replacements_to_the_fork_session() {
        let source = concat!(
            "{\"type\":\"user\",\"uuid\":\"u1\",\"sessionId\":\"origin\",\"message\":{\"content\":\"hello\"}}\n",
            "{\"type\":\"content-replacement\",\"sessionId\":\"origin\",\"replacements\":[{\"toolUseId\":\"t1\"}]}\n",
            "{\"type\":\"content-replacement\",\"sessionId\":\"origin\",\"replacements\":[{\"toolUseId\":\"t2\"},{\"toolUseId\":\"t3\"}]}\n",
            "{\"type\":\"content-replacement\",\"sessionId\":\"other\",\"replacements\":[{\"toolUseId\":\"t4\"}]}\n"
        );
        let entries = parse_transcript(Path::new("origin.jsonl"), source).entries;
        assert_eq!(
            content_replacements_for_session(&entries, "origin").len(),
            3
        );

        let forked = branch_transcript(&entries, "fork-1", "origin");
        assert_eq!(forked.len(), 2, "one message plus one combined carry-over");
        assert_eq!(forked[0].kind, EntryKind::User);
        let carry = &forked[1];
        assert_eq!(carry.kind, EntryKind::ContentReplacement);
        assert_eq!(carry.session_id.as_deref(), Some("fork-1"));
        assert_eq!(carry.raw["sessionId"], "fork-1");
        let replacements = carry.raw["replacements"].as_array().unwrap();
        assert_eq!(
            replacements
                .iter()
                .map(|record| record["toolUseId"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["t1", "t2", "t3"]
        );

        let standalone = content_replacement_entry("fork-2", vec![json!({"toolUseId": "x"})]);
        assert_eq!(standalone.raw["type"], "content-replacement");
        assert_eq!(standalone.session_id.as_deref(), Some("fork-2"));
    }

    #[test]
    fn derive_first_prompt_collapses_trims_and_slices_like_legacy() {
        assert_eq!(
            derive_first_prompt(Some(&json!("  Fix\u{a0}the\n\nparser\tnow  "))),
            "Fix the parser now"
        );
        assert_eq!(
            derive_first_prompt(Some(&json!([
                {"type": "image", "source": {"data": "x"}},
                {"type": "text", "text": "first text wins"},
                {"type": "text", "text": "second"}
            ]))),
            "first text wins"
        );
        for blank in [
            json!(""),
            json!(" \t \n "),
            json!([]),
            json!([{"type": "text", "text": ""}]),
            json!([{"type": "tool_result"}]),
        ] {
            assert_eq!(derive_first_prompt(Some(&blank)), "Branched conversation");
        }
        assert_eq!(derive_first_prompt(None), "Branched conversation");

        let long = "a".repeat(120);
        assert_eq!(derive_first_prompt(Some(&json!(long))), "a".repeat(100));
        // `slice(0, 100)` counts UTF-16 units: 99 BMP chars plus an astral pair
        // is cut before the pair rather than keeping JS's lone surrogate.
        let mut astral = "b".repeat(99);
        astral.push('🦀');
        astral.push_str("tail");
        assert_eq!(derive_first_prompt(Some(&json!(astral))), "b".repeat(99));
    }

    fn attachment_entry(line: Value, number: usize) -> TranscriptEntry {
        parse_entry(&line.to_string(), number).expect("attachment line parses")
    }

    /// `migrateLegacyAttachmentTypes` (`conversationRecovery.ts:77-132`), all
    /// three arms plus idempotence.
    #[test]
    fn legacy_attachment_types_migrate_on_load_and_are_idempotent() {
        let cwd = std::env::temp_dir();
        let is_windows = cfg!(windows);
        let file = cwd.join("notes.txt");
        let directory = cwd.join("docs");
        let mut entries = vec![
            attachment_entry(
                json!({"type":"attachment","uuid":"a1","attachment":{"type":"new_file","filename":file.to_string_lossy()}}),
                1,
            ),
            attachment_entry(
                json!({"type":"attachment","uuid":"a2","attachment":{"type":"new_directory","path":directory.to_string_lossy()}}),
                2,
            ),
            attachment_entry(
                json!({"type":"attachment","uuid":"a3","attachment":{"type":"file","filename":file.to_string_lossy()}}),
                3,
            ),
            attachment_entry(
                json!({"type":"attachment","uuid":"a4","attachment":{"type":"file","displayPath":"kept.txt","filename":file.to_string_lossy()}}),
                4,
            ),
        ];

        let report = normalize_loaded_transcript(&mut entries, &cwd, is_windows, &["plan"]);
        assert_eq!(report.migrated_attachments, 3);
        assert_eq!(entries[0].raw["attachment"]["type"], "file");
        assert_eq!(entries[0].raw["attachment"]["displayPath"], "notes.txt");
        assert_eq!(entries[1].raw["attachment"]["type"], "directory");
        assert_eq!(entries[1].raw["attachment"]["displayPath"], "docs");
        assert_eq!(
            entries[2].raw["attachment"]["displayPath"], "notes.txt",
            "a current-type attachment from an old session gets displayPath backfilled"
        );
        assert_eq!(
            entries[3].raw["attachment"]["displayPath"], "kept.txt",
            "an existing displayPath is never recomputed"
        );

        let second = normalize_loaded_transcript(&mut entries, &cwd, is_windows, &["plan"]);
        assert_eq!(second.migrated_attachments, 0, "migration is idempotent");
        assert_eq!(entries[0].raw["attachment"]["displayPath"], "notes.txt");
    }

    /// `deserializeMessagesWithInterruptDetection`'s invalid-mode strip
    /// (`conversationRecovery.ts:173-184`).
    #[test]
    fn invalid_permission_modes_are_stripped_and_valid_ones_kept() {
        let valid = [
            "acceptEdits",
            "bypassPermissions",
            "default",
            "dontAsk",
            "plan",
        ];
        let mut entries = vec![
            attachment_entry(
                json!({"type":"user","uuid":"u1","permissionMode":"plan","message":{"role":"user","content":"a"}}),
                1,
            ),
            attachment_entry(
                json!({"type":"user","uuid":"u2","permissionMode":"from-another-build","message":{"role":"user","content":"b"}}),
                2,
            ),
            attachment_entry(
                json!({"type":"user","uuid":"u3","permissionMode":7,"message":{"role":"user","content":"c"}}),
                3,
            ),
            attachment_entry(
                json!({"type":"assistant","uuid":"a1","permissionMode":"from-another-build","message":{"role":"assistant","content":"d"}}),
                4,
            ),
        ];
        let report =
            normalize_loaded_transcript(&mut entries, Path::new("."), cfg!(windows), &valid);
        assert_eq!(
            report.stripped_permission_modes,
            vec!["from-another-build", "7"]
        );
        assert_eq!(
            entries[0].raw["permissionMode"], "plan",
            "a valid mode is left for /rewind's permission restore"
        );
        assert!(entries[1].raw.get("permissionMode").is_none());
        assert!(
            entries[2].raw.get("permissionMode").is_none(),
            "a non-string is unvalidated JSON too"
        );
        assert_eq!(
            entries[3].raw["permissionMode"], "from-another-build",
            "legacy only strips the field from user messages"
        );
    }

    /// `buildAttributionSnapshotChain` (`sessionStorage.ts:2321-2329`) over the
    /// `messageId`-keyed map: a repeated id replaces in place, and a missing
    /// counter is zero (`commitAttribution.ts:920-926`).
    #[test]
    fn attribution_snapshot_reader_keeps_map_order_and_defaults_counters() {
        let entries = vec![
            attachment_entry(
                json!({"type":"attribution-snapshot","messageId":"snap-1","surface":"cli","fileStates":{"a.rs":{"contentHash":"h1","claudeContribution":5,"mtime":10}},"promptCount":1}),
                1,
            ),
            attachment_entry(
                json!({"type":"attribution-snapshot","messageId":"snap-2","surface":"cli","fileStates":{},"promptCount":2,"escapeCount":4}),
                2,
            ),
            attachment_entry(
                json!({"type":"attribution-snapshot","messageId":"snap-1","surface":"cli","fileStates":{"a.rs":{"contentHash":"h2","claudeContribution":9,"mtime":20}},"promptCount":9}),
                3,
            ),
        ];
        let snapshots = attribution_snapshots_from_entries(&entries);
        assert_eq!(snapshots.len(), 2);
        assert_eq!(snapshots[0].message_id, "snap-1");
        assert_eq!(
            snapshots[0].prompt_count, 9,
            "the later line replaces the value in place"
        );
        assert_eq!(snapshots[0].file_states["a.rs"].content_hash, "h2");
        assert_eq!(snapshots[1].message_id, "snap-2");
        assert_eq!(snapshots[1].prompt_count, 2);
        assert_eq!(snapshots[1].escape_count, 4);
        assert_eq!(
            snapshots[1].permission_prompt_count, 0,
            "absent counters are legacy's `?? 0`"
        );
    }
}

#[cfg(test)]
mod p4c_legacy_session_tests {
    //! PROTO-015: the user-visible session file must be legacy JSONL with the
    //! legacy field set and the load-bearing key order.
    use super::*;
    use serde_json::json;

    #[test]
    fn legacy_entry_line_has_required_field_set_and_order() {
        let entry = TranscriptWrite::new(EntryKind::User, "u-1", "2026-01-01T00:00:00.000Z")
            .parent("p-0")
            .field("sessionId", json!("s-1"))
            .field("cwd", json!("E:/w"))
            .field("gitBranch", json!("main"))
            .field("version", json!("2.0.0"))
            .field("entrypoint", json!("cli"))
            .field("userType", json!("external"))
            .field("message", json!({"role": "user", "content": "hi"}));
        let line = entry.to_line().unwrap();
        assert!(
            line.starts_with("{\"parentUuid\":\"p-0\",\"uuid\":\"u-1\",\"timestamp\":"),
            "legacy walkChainBeforeParse requires this prefix: {line}"
        );
        for key in [
            "\"sessionId\":",
            "\"cwd\":",
            "\"gitBranch\":",
            "\"version\":",
            "\"entrypoint\":",
            "\"userType\":",
            "\"message\":",
            "\"type\":\"user\"}",
        ] {
            assert!(line.contains(key), "missing {key} in {line}");
        }
        assert!(!line.contains('\n'), "one entry is one line");
    }
}

#[cfg(test)]
mod queue_audit_sink_tests {
    use super::*;
    use crate::command_queue::{QueueAuditSink, QueueOperationKind};

    fn ops(values: &[(&str, Option<&str>)]) -> Vec<QueueOperation> {
        values
            .iter()
            .map(|(operation, content)| QueueOperation {
                operation: match *operation {
                    "enqueue" => QueueOperationKind::Enqueue,
                    "dequeue" => QueueOperationKind::Dequeue,
                    "remove" => QueueOperationKind::Remove,
                    _ => QueueOperationKind::PopAll,
                },
                content: content.map(str::to_owned),
            })
            .collect()
    }

    #[test]
    fn append_queue_operations_preserves_batch_order_and_timestamps() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.queue-audit.jsonl");
        let batch = ops(&[
            ("enqueue", Some("first")),
            ("dequeue", None),
            ("enqueue", Some("second")),
        ]);
        assert_eq!(
            append_queue_operations(&path, "session-1", &batch).unwrap(),
            3
        );

        let lines = fs::read_to_string(&path).unwrap();
        let lines = lines.lines().collect::<Vec<_>>();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("\"operation\":\"enqueue\""));
        assert!(lines[0].contains("\"content\":\"first\""));
        assert!(lines[1].contains("\"operation\":\"dequeue\""));
        assert!(lines[2].contains("\"content\":\"second\""));
        let stamps = lines
            .iter()
            .map(|line| {
                line.split("\"timestamp\":\"")
                    .nth(1)
                    .and_then(|rest| rest.split('"').next())
                    .unwrap()
            })
            .collect::<Vec<_>>();
        assert!(
            stamps.windows(2).all(|pair| pair[0] < pair[1]),
            "{stamps:?}"
        );
    }

    #[test]
    fn background_sink_flushes_every_event_before_reporting_success() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.queue-audit.jsonl");
        let sink = QueueAuditFileSink::start(path.clone(), "session-1".to_owned());
        sink.record(ops(&[
            ("enqueue", Some("one")),
            ("dequeue", None),
            ("enqueue", Some("two")),
        ]));
        let metrics = sink.flush();
        assert_eq!(metrics.persisted, 3, "{metrics:?}");
        assert_eq!(metrics.failed, 0, "{metrics:?}");

        let lines = fs::read_to_string(path).unwrap();
        assert_eq!(lines.lines().count(), 3);
        let enqueues = lines
            .lines()
            .filter(|line| line.contains("\"operation\":\"enqueue\""))
            .collect::<Vec<_>>();
        assert_eq!(enqueues.len(), 2);
        assert!(enqueues[0].contains("\"content\":\"one\""));
        assert!(enqueues[1].contains("\"content\":\"two\""));
    }

    #[test]
    fn queue_audit_rotation_bounds_active_and_rotated_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.queue-audit.jsonl");
        let max_bytes = 512;
        let mut last_stamp_ms = 0;

        for index in 0..120 {
            let content = format!("event-{index:03}-{}", "x".repeat(40));
            let batch = ops(&[("enqueue", Some(content.as_str()))]);
            let result = append_queue_operations_bounded(
                &path,
                "session-1",
                &batch,
                &mut last_stamp_ms,
                max_bytes,
                2,
            )
            .unwrap();
            assert_eq!(result.written, 1, "{result:?}");
            assert_eq!(result.dropped, 0, "{result:?}");
        }

        let active = fs::read_to_string(&path).unwrap();
        assert!(active.contains("event-119"), "{active}");
        assert!(!rotated_queue_audit_path(&path, 3).exists());
        let mut audit_files = Vec::new();
        for entry in fs::read_dir(dir.path()).unwrap() {
            let path = entry.unwrap().path();
            if path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("s.queue-audit.jsonl"))
            {
                assert!(
                    fs::metadata(&path).unwrap().len() <= max_bytes,
                    "{} exceeded the audit cap",
                    path.display()
                );
                audit_files.push(path);
            }
        }
        assert_eq!(
            audit_files.len(),
            3,
            "active + two retained generations: {audit_files:?}"
        );
        let retained = audit_files
            .iter()
            .map(|path| fs::read_to_string(path).unwrap())
            .collect::<String>();
        assert!(
            !retained.contains("event-000"),
            "old generations were pruned"
        );
    }

    #[test]
    fn an_oversized_audit_line_is_dropped_without_growing_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.queue-audit.jsonl");
        let max_bytes = 512;
        let mut last_stamp_ms = 0;

        let huge = "x".repeat(2048);
        let batch = ops(&[("enqueue", Some(huge.as_str()))]);
        let result = append_queue_operations_bounded(
            &path,
            "session-1",
            &batch,
            &mut last_stamp_ms,
            max_bytes,
            2,
        )
        .unwrap();
        assert_eq!(result.written, 0, "{result:?}");
        assert_eq!(result.dropped, 1, "{result:?}");
        assert!(!path.exists(), "an oversized line must not create the file");

        let batch = ops(&[("dequeue", None)]);
        let result = append_queue_operations_bounded(
            &path,
            "session-1",
            &batch,
            &mut last_stamp_ms,
            max_bytes,
            2,
        )
        .unwrap();
        assert_eq!(result.written, 1, "{result:?}");
        assert!(fs::metadata(&path).unwrap().len() <= max_bytes);
    }

    #[test]
    fn rotation_prunes_an_oversized_legacy_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.queue-audit.jsonl");
        let line = format!(
            "{{\"type\":\"queue-operation\",\"operation\":\"enqueue\",\"content\":\"{}\"}}\n",
            "y".repeat(200)
        );
        fs::write(&path, line.repeat(10)).unwrap();
        assert!(fs::metadata(&path).unwrap().len() > 512);

        let mut last_stamp_ms = 0;
        let batch = ops(&[("dequeue", None)]);
        append_queue_operations_bounded(&path, "session-1", &batch, &mut last_stamp_ms, 512, 2)
            .unwrap();

        let rotated = rotated_queue_audit_path(&path, 1);
        assert!(rotated.exists());
        assert!(
            fs::metadata(&rotated).unwrap().len() <= 512,
            "the rotated sidecar must be pruned to the same cap"
        );
        assert!(fs::metadata(&path).unwrap().len() <= 512);
    }

    fn dead_audit_lock_payload() -> crate::session::FileLockPayload {
        crate::session::FileLockPayload {
            pid: u32::MAX - 1,
            identity: None,
            taken_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            nonce: Some("dead-audit-lock".to_owned()),
        }
    }

    #[test]
    fn a_stale_audit_lock_is_reclaimed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.queue-audit.jsonl");
        let lock = queue_audit_lock_path(&path);
        fs::create_dir_all(lock.parent().unwrap()).unwrap();
        fs::write(&lock, dead_audit_lock_payload().encode()).unwrap();

        let batch = ops(&[("enqueue", Some("after stale lock"))]);
        let mut last_stamp_ms = 0;
        append_queue_operations_bounded(
            &path,
            "session-1",
            &batch,
            &mut last_stamp_ms,
            QUEUE_AUDIT_MAX_BYTES,
            QUEUE_AUDIT_ROTATED_FILES,
        )
        .unwrap();
        assert!(!lock.exists(), "the dead holder's lock must be reclaimed");
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 1);
    }

    #[test]
    fn a_live_audit_lock_fails_within_the_budget_and_preserves_the_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.queue-audit.jsonl");
        let lock = queue_audit_lock_path(&path);
        fs::create_dir_all(lock.parent().unwrap()).unwrap();
        let holder = crate::session::FileLockPayload::current().encode();
        fs::write(&lock, &holder).unwrap();

        let started = Instant::now();
        let contended =
            QueueAuditLock::acquire_within(lock.clone(), Duration::from_millis(40)).unwrap();
        assert!(contended.is_none(), "a live holder must not be stolen");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the lock wait must stay bounded"
        );
        assert_eq!(fs::read_to_string(&lock).unwrap(), holder);
        assert!(
            !path.exists(),
            "a failed lock attempt must not create the audit sidecar"
        );
    }

    #[test]
    fn concurrent_audit_threads_write_only_complete_records() {
        const WRITERS: usize = 8;
        const BATCHES: usize = 20;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.queue-audit.jsonl");
        let barrier = Arc::new(std::sync::Barrier::new(WRITERS));
        let handles = (0..WRITERS)
            .map(|writer| {
                let path = path.clone();
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    let mut last_stamp_ms = 0;
                    barrier.wait();
                    for batch in 0..BATCHES {
                        let content = format!("thread-{writer}-{batch}");
                        let batch = ops(&[("enqueue", Some(content.as_str()))]);
                        let result = append_queue_operations_bounded(
                            &path,
                            "session-1",
                            &batch,
                            &mut last_stamp_ms,
                            1024 * 1024,
                            QUEUE_AUDIT_ROTATED_FILES,
                        )
                        .unwrap();
                        assert_eq!(result.written, 1);
                        assert_eq!(result.dropped, 0);
                    }
                })
            })
            .collect::<Vec<_>>();
        for handle in handles {
            handle.join().unwrap();
        }

        let body = fs::read_to_string(&path).unwrap();
        let lines = body.lines().collect::<Vec<_>>();
        assert_eq!(lines.len(), WRITERS * BATCHES);
        for line in lines {
            serde_json::from_str::<Value>(line).expect("every audit record must be complete JSON");
        }
    }

    const QUEUE_AUDIT_CHILD_PATH: &str = "CODENESS_TEST_QUEUE_AUDIT_PATH";
    const QUEUE_AUDIT_CHILD_WRITER: &str = "CODENESS_TEST_QUEUE_AUDIT_WRITER";
    const QUEUE_AUDIT_CHILD_COUNT: &str = "CODENESS_TEST_QUEUE_AUDIT_COUNT";
    const QUEUE_AUDIT_CHILD_MAX_BYTES: &str = "CODENESS_TEST_QUEUE_AUDIT_MAX_BYTES";

    #[test]
    #[ignore = "child process body for cross-process queue-audit contention"]
    fn queue_audit_process_helper() {
        let Some(path) = std::env::var_os(QUEUE_AUDIT_CHILD_PATH) else {
            return;
        };
        let writer = std::env::var(QUEUE_AUDIT_CHILD_WRITER)
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(0);
        let count = std::env::var(QUEUE_AUDIT_CHILD_COUNT)
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(1);
        let max_bytes = std::env::var(QUEUE_AUDIT_CHILD_MAX_BYTES)
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(QUEUE_AUDIT_MAX_BYTES);
        let mut last_stamp_ms = 0;
        for index in 0..count {
            let content = format!("process-{writer}-{index}-{}", "x".repeat(150));
            let batch = ops(&[("enqueue", Some(content.as_str()))]);
            let result = append_queue_operations_bounded(
                Path::new(&path),
                "session-1",
                &batch,
                &mut last_stamp_ms,
                max_bytes,
                QUEUE_AUDIT_ROTATED_FILES,
            )
            .unwrap();
            assert_eq!(result.written, 1, "writer {writer} batch {index}");
            assert_eq!(result.dropped, 0, "writer {writer} batch {index}");
        }
    }

    #[test]
    fn cross_process_audit_writers_lose_no_records_across_rotation() {
        const WRITERS: usize = 4;
        const RECORDS_PER_WRITER: usize = 30;
        const MAX_BYTES: u64 = 16 * 1024;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.queue-audit.jsonl");
        let mut children = Vec::new();
        for writer in 0..WRITERS {
            children.push(
                std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--ignored", "--nocapture", "queue_audit_process_helper"])
                    .env(QUEUE_AUDIT_CHILD_PATH, &path)
                    .env(QUEUE_AUDIT_CHILD_WRITER, writer.to_string())
                    .env(QUEUE_AUDIT_CHILD_COUNT, RECORDS_PER_WRITER.to_string())
                    .env(QUEUE_AUDIT_CHILD_MAX_BYTES, MAX_BYTES.to_string())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::inherit())
                    .spawn()
                    .unwrap(),
            );
        }
        for mut child in children {
            let status = child.wait().unwrap();
            assert!(status.success(), "audit child failed: {status}");
        }

        let mut records = Vec::new();
        let mut files = vec![path.clone()];
        files.extend(
            (1..=QUEUE_AUDIT_ROTATED_FILES)
                .map(|index| rotated_queue_audit_path(&path, index))
                .filter(|path| path.exists()),
        );
        for file in &files {
            assert!(
                fs::metadata(file).unwrap().len() <= MAX_BYTES,
                "{} exceeded the rotation cap",
                file.display()
            );
            let body = fs::read_to_string(file).unwrap();
            for line in body.lines() {
                let value: Value =
                    serde_json::from_str(line).expect("no cross-process append may tear a line");
                // Keep the WHOLE record: deduplicating only a `process-N`
                // prefix would collapse every writer's 30 records into one and
                // make the total unrepresentable no matter how lossless the
                // rotation was.
                records.push(value["content"].as_str().unwrap().to_owned());
            }
        }
        records.sort();
        records.dedup();
        assert_eq!(
            records.len(),
            WRITERS * RECORDS_PER_WRITER,
            "rotation under contention must not lose or duplicate a record"
        );
    }

    #[test]
    fn persistence_failure_is_counted_without_panicking_or_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("not-a-directory");
        fs::write(&blocker, "x").unwrap();
        let path = blocker.join("s.queue-audit.jsonl");
        let sink = QueueAuditFileSink::start(path, "session-1".to_owned());
        sink.record(ops(&[("enqueue", Some("lost"))]));
        let metrics = sink.flush();
        assert!(metrics.failed >= 1, "{metrics:?}");
        assert_eq!(metrics.persisted, 0, "{metrics:?}");
        // The call returned; a second batch is still accepted without panic.
        sink.record(ops(&[("dequeue", None)]));
        let metrics = sink.flush();
        assert!(metrics.failed >= 2, "{metrics:?}");
    }
}

#[cfg(all(test, windows))]
mod windows_long_path_tests {
    use super::*;

    #[test]
    fn long_parent_jsonl_full_rewrite_preserves_public_path_and_valid_records() {
        let (scratch, parent) = crate::fs_atomic::long_windows_test_parent();
        let mut session = Session::new(None);
        session.id = "long-path-jsonl".into();
        session.metadata.cwd = Some(scratch.path().to_string_lossy().into_owned());
        session.messages.push(Message::user("first"));
        let first = write_legacy_transcript_with_outcome(&parent, &session).unwrap();
        assert!(!first.appended);
        assert_eq!(
            first.path,
            legacy_transcript_path(&parent, scratch.path(), &session.id)
        );
        session.messages.push(Message::assistant("second".into()));
        let next = write_legacy_transcript_with_outcome(&parent, &session).unwrap();
        assert!(
            !next.appended,
            "no append bookkeeping: exercise full atomic rewrite twice"
        );
        assert_eq!(next.path, first.path);
        let transcript = read_transcript(&next.path).unwrap();
        assert!(transcript.quarantine.is_empty());
        let text = fs::read_to_string(&next.path).unwrap();
        assert!(text.contains("first") && text.contains("second"));
        assert_eq!(next.path.parent().unwrap().read_dir().unwrap().count(), 1);
    }

    #[test]
    fn long_parent_failed_jsonl_rewrite_retains_the_old_mirror() {
        let (scratch, parent) = crate::fs_atomic::long_windows_test_parent();
        let mut session = Session::new(None);
        session.id = "long-path-jsonl-protected".into();
        session.metadata.cwd = Some(scratch.path().to_string_lossy().into_owned());
        session.messages.push(Message::user("only copy"));
        let path = write_legacy_transcript(&parent, &session).unwrap();
        let old = fs::read(&path).unwrap();
        let permissions = fs::metadata(&path).unwrap().permissions();
        let mut readonly = permissions.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&path, readonly).unwrap();
        session.messages.push(Message::user("must not land"));
        let outcome = write_legacy_transcript(&parent, &session);
        fs::set_permissions(&path, permissions).unwrap();
        assert!(outcome.is_err());
        assert_eq!(fs::read(&path).unwrap(), old);
        assert_eq!(path.parent().unwrap().read_dir().unwrap().count(), 1);
    }
}
