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
//!   preserves the `parentUuid` chain, `tool_use` / `tool_result` / `thinking`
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
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result, bail};
#[cfg(not(windows))]
use fs4::{FileExt, TryLockError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::api::{ContentBlock, Message, RichMessage};
use crate::command_queue::{QueueAuditSink, QueueAuditSinkMetrics, QueueOperation};
use crate::commit_attribution::{AttributionSnapshotMessage, FileAttributionState};
use crate::fs_atomic::{WriteOptions, write_atomic};
use crate::session::{Session, SessionFileLock, validate_session_id};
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
            || !self
                .blocks
                .iter()
                .all(|block| matches!(block, TranscriptBlock::Text { .. }))
        {
            bail!("invalid native JSONL mirror role metadata");
        }
        Ok("system")
    }

    /// Legacy `hasVisibleUserContent`: text or media, not a bare `tool_result`,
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
                    blocks.push(ContentBlock::RedactedThinking { data: data.clone() });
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
                        .or_else(|| self.raw.get("content"))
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
                                        matches!(item["type"].as_str(), Some("image" | "document"))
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
        .map_or_else(|| value.to_string(), str::to_owned);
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
            .unwrap_or_default()
            .to_owned()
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
        if let Some(&at) = index.get(&snapshot.message_id) {
            snapshots[at] = snapshot;
        } else {
            index.insert(snapshot.message_id.clone(), snapshots.len());
            snapshots.push(snapshot);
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
/// is identical to `parse_transcript` over the same (lossily decoded) bytes,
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
    read_transcript_stream_with_line_limit(
        path,
        source,
        max_bytes,
        strict_utf8,
        MAX_TRANSCRIPT_LINE_BYTES,
    )
}

fn read_transcript_stream_with_line_limit<R: Read>(
    path: &Path,
    source: R,
    max_bytes: u64,
    strict_utf8: bool,
    line_limit: usize,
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
        let (outcome, line_bytes) = read_line_capped(&mut reader, line_limit, &mut line)
            .with_context(|| {
                format!("could not read legacy JSONL transcript {}", path.display())
            })?;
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
    let truncated = metadata.len() > max_bytes;
    let file = fs::File::open(path)
        .with_context(|| format!("could not read legacy JSONL transcript {}", path.display()))?;
    read_transcript_preview_stream(path, file, max_bytes, truncated, MAX_TRANSCRIPT_LINE_BYTES)
}

fn read_transcript_preview_stream<R: Read>(
    path: &Path,
    source: R,
    max_bytes: u64,
    mut truncated: bool,
    line_limit: usize,
) -> Result<LegacyTranscript> {
    let mut reader = std::io::BufReader::new(source.take(max_bytes.saturating_add(1)));
    let mut parser = TranscriptParser::new(path);
    let mut line = Vec::new();
    let mut consumed = 0u64;
    loop {
        let (outcome, line_bytes) = read_line_capped(&mut reader, line_limit, &mut line)
            .with_context(|| {
                format!("could not read legacy JSONL transcript {}", path.display())
            })?;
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

/// Read one physical line while retaining at most `limit` content bytes plus
/// its possible CRLF terminator.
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
                if oversized || buffer.len() > limit {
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
        if !oversized {
            let prospective_len = buffer.len().saturating_add(take);
            let exceeds_limit = if let Some(newline) = newline {
                let has_crlf = if newline == 0 {
                    buffer.last() == Some(&b'\r')
                } else {
                    available[newline - 1] == b'\r'
                };
                prospective_len.saturating_sub(if has_crlf { 2 } else { 1 }) > limit
            } else {
                // A trailing CR may be the first half of a CRLF terminator.
                // Keep at most that one extra byte until the next read or EOF.
                let pending_cr = available[take - 1] == b'\r';
                prospective_len > limit.saturating_add(usize::from(pending_cr))
            };
            if exceeds_limit {
                oversized = true;
                buffer.clear();
            } else {
                buffer.extend_from_slice(&available[..take]);
            }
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

fn read_transcript_bytes_bounded(path: &Path, source: impl Read, max_bytes: u64) -> Result<String> {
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
    let Some((scan, file_bound)) = read_transcript_for_load_if_large_with_bound(path)? else {
        return read_transcript(path);
    };
    // Parse the compact-boundary window directly instead of rebuilding the
    // synthetic `String` the first implementation used: the post-boundary
    // buffer is already owned, and a second full-size copy would defeat the
    // streaming reader. The window semantics are unchanged — metadata lines
    // recovered from `[0, boundary_start_offset)` are parsed first, then
    // everything from the last real boundary onward.
    let pre_boundary = if scan.boundary_start_offset > 0 {
        scan_pre_boundary_metadata(path, scan.boundary_start_offset)?
    } else {
        PreBoundaryMetadata::default()
    };
    let post_boundary_line_sources = source_line_provenance_for_load(
        path,
        scan.boundary_start_offset,
        pre_boundary.source_lines,
        file_bound,
    )?;
    Ok(parse_resume_window(
        path,
        pre_boundary,
        &scan.post_boundary_buf,
        &post_boundary_line_sources,
    ))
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
#[derive(Default)]
struct PreBoundaryMetadata {
    /// Kept metadata paired with its original 1-based physical source line.
    lines: Vec<(usize, String)>,
    /// All physical records in the prefix, including ordinary records dropped
    /// by the metadata filter.
    source_lines: usize,
}

fn scan_pre_boundary_metadata(path: &Path, end_offset: u64) -> Result<PreBoundaryMetadata> {
    let file = fs::File::open(path)
        .with_context(|| format!("could not open legacy JSONL transcript {}", path.display()))?;
    let mut reader = std::io::BufReader::new(file.take(end_offset));
    let mut metadata = PreBoundaryMetadata::default();
    let mut buffer = Vec::new();
    loop {
        let (outcome, _) = read_line_capped(&mut reader, MAX_TRANSCRIPT_LINE_BYTES, &mut buffer)?;
        if outcome == LineOutcome::Eof {
            break;
        }
        metadata.source_lines = metadata.source_lines.saturating_add(1);
        if outcome == LineOutcome::Oversized {
            continue;
        }
        let line = String::from_utf8_lossy(&buffer);
        let line = line.trim_end_matches(['\r', '\n']);
        let detection_line = if metadata.source_lines == 1 {
            strip_document_bom(line)
        } else {
            line
        };
        if is_pre_boundary_metadata_line(detection_line) {
            metadata
                .lines
                .push((metadata.source_lines, line.to_owned()));
        }
    }
    Ok(metadata)
}

fn parse_resume_window(
    path: &Path,
    pre_boundary: PreBoundaryMetadata,
    post_boundary: &[u8],
    post_boundary_line_sources: &PostBoundaryLineSources,
) -> LegacyTranscript {
    let mut parser = TranscriptParser::new(path);
    for (source_line, line) in pre_boundary.lines {
        parser.push_line_at(&line, source_line);
    }
    // The compact-boundary scan omitted ordinary pre-boundary rows. Keep the
    // parser's source position separate from its count of fed rows so later
    // quarantines retain physical-file line numbers.
    parser.source_line = pre_boundary.source_lines;
    parser.push_bytes_with_line_sources(post_boundary, post_boundary_line_sources);
    parser.finish()
}

/// Compact provenance for the load scan's output rows. A bit per physical row
/// marks removed attribution snapshots; ordinary rows remain in source order,
/// and the last snapshot's source index is appended after them.
#[derive(Default)]
struct PostBoundaryLineSources {
    source_lines_before: usize,
    physical_lines: usize,
    removed_snapshots: Vec<u8>,
    snapshot_count: usize,
    last_snapshot_offset: Option<usize>,
}

#[derive(Clone, Copy)]
/// Best-effort guard for bounded rereads. Length/mtime detect ordinary changes,
/// but do not guarantee a stable snapshot against same-length rewrites or path
/// replacement that preserves the captured metadata.
struct TranscriptFileBound {
    len: u64,
    modified: Option<SystemTime>,
}

impl TranscriptFileBound {
    fn matches(self, metadata: &fs::Metadata) -> bool {
        metadata.len() == self.len
            && self
                .modified
                .is_none_or(|modified| metadata.modified().ok() == Some(modified))
    }
}

impl PostBoundaryLineSources {
    #[cfg(test)]
    fn contiguous(source_lines_before: usize, physical_lines: usize) -> Self {
        Self {
            source_lines_before,
            physical_lines,
            removed_snapshots: vec![0; physical_lines.div_ceil(8)],
            snapshot_count: 0,
            last_snapshot_offset: None,
        }
    }

    fn is_snapshot(&self, offset: usize) -> bool {
        self.removed_snapshots
            .get(offset / 8)
            .is_some_and(|byte| byte & (1 << (offset % 8)) != 0)
    }

    fn source_line_for_output(&self, output_index: usize, source_cursor: &mut usize) -> usize {
        let retained_lines = self.physical_lines.saturating_sub(self.snapshot_count);
        if output_index < retained_lines {
            while *source_cursor < self.physical_lines && self.is_snapshot(*source_cursor) {
                *source_cursor += 1;
            }
            if *source_cursor < self.physical_lines {
                let source_offset = *source_cursor;
                *source_cursor += 1;
                return self
                    .source_lines_before
                    .saturating_add(source_offset)
                    .saturating_add(1);
            }
        } else if output_index == retained_lines
            && let Some(snapshot_offset) = self.last_snapshot_offset
        {
            return self
                .source_lines_before
                .saturating_add(snapshot_offset)
                .saturating_add(1);
        }
        self.source_lines_before
            .saturating_add(output_index)
            .saturating_add(1)
    }
}

/// Recover physical source lines for `post_boundary_buf` without retaining a
/// second copy of transcript records. The load scan removes all attribution
/// snapshots except the last one and moves that row to EOF, so mirror only that
/// filtering/reordering while streaming the source prefix bytes.
fn source_line_provenance_for_load(
    path: &Path,
    start_offset: u64,
    source_lines_before: usize,
    file_bound: TranscriptFileBound,
) -> Result<PostBoundaryLineSources> {
    if file_bound.len > MAX_TRANSCRIPT_READ_BYTES {
        bail!(
            "legacy JSONL transcript {} is {} bytes, above the {MAX_TRANSCRIPT_READ_BYTES}-byte read limit; source lines were not read",
            path.display(),
            file_bound.len
        );
    }
    let mut file = fs::File::open(path)
        .with_context(|| format!("could not open legacy JSONL transcript {}", path.display()))?;
    if !file_bound.matches(&file.metadata()?) || start_offset > file_bound.len {
        bail!(
            "legacy JSONL transcript {} changed while source line numbers were being recovered",
            path.display()
        );
    }
    file.seek(SeekFrom::Start(start_offset))?;
    let mut reader =
        std::io::BufReader::new(file.take(file_bound.len.saturating_sub(start_offset)));
    let mut provenance = PostBoundaryLineSources {
        source_lines_before,
        ..PostBoundaryLineSources::default()
    };
    let mut prefix = Vec::with_capacity(ATTR_SNAP_PREFIX.len());

    loop {
        prefix.clear();
        let mut read_any = false;
        loop {
            let available = reader.fill_buf()?;
            if available.is_empty() {
                break;
            }
            read_any = true;
            let newline = available.iter().position(|byte| *byte == b'\n');
            let take = newline.map_or(available.len(), |index| index + 1);
            let prefix_bytes = (ATTR_SNAP_PREFIX.len() - prefix.len()).min(take);
            prefix.extend_from_slice(&available[..prefix_bytes]);
            reader.consume(take);
            if newline.is_some() {
                break;
            }
        }
        if !read_any {
            break;
        }
        let offset = provenance.physical_lines;
        if offset.is_multiple_of(8) {
            provenance.removed_snapshots.push(0);
        }
        provenance.physical_lines += 1;
        if prefix.starts_with(ATTR_SNAP_PREFIX) {
            provenance.removed_snapshots[offset / 8] |= 1 << (offset % 8);
            provenance.snapshot_count += 1;
            provenance.last_snapshot_offset = Some(offset);
        }
    }
    let bounded_file = reader.into_inner();
    if bounded_file.limit() != 0 || !file_bound.matches(&bounded_file.get_ref().metadata()?) {
        bail!(
            "legacy JSONL transcript {} changed while source line numbers were being recovered",
            path.display()
        );
    }
    Ok(provenance)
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

fn read_transcript_for_load_if_large_with_bound(
    path: &Path,
) -> Result<Option<(TranscriptLoadScan, TranscriptFileBound)>> {
    let metadata = fs::metadata(path)
        .with_context(|| format!("could not stat legacy JSONL transcript {}", path.display()))?;
    let file_bound = TranscriptFileBound {
        len: metadata.len(),
        modified: metadata.modified().ok(),
    };
    if file_bound.len > SKIP_PRECOMPACT_THRESHOLD {
        read_transcript_for_load(path, file_bound.len).map(|scan| Some((scan, file_bound)))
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
        } else if let Some(at) = boundary_at
            && at >= line_start
            && at < line_end.min(line_start + BOUNDARY_SEARCH_BOUND)
        {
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
    /// 1-based physical line position in the original source. Unlike
    /// `lines_read`, this can cross rows intentionally filtered from a resume.
    source_line: usize,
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
            source_line: 0,
            oversized_lines: 0,
            bytes_read: 0,
        }
    }

    /// Feed one decoded line with no trailing line ending.
    #[cfg(test)]
    fn push_line(&mut self, line: &str) {
        let source_line = self.source_line.saturating_add(1);
        self.push_line_at(line, source_line);
    }

    /// Feed a retained line while preserving its original source position.
    fn push_line_at(&mut self, line: &str, source_line: usize) {
        self.lines_read += 1;
        self.source_line = source_line;
        if line.len() > MAX_TRANSCRIPT_LINE_BYTES {
            self.record_oversized_line(line.len());
            return;
        }
        let line = if source_line == 1 {
            strip_document_bom(line)
        } else {
            line
        };
        if line.trim().is_empty() {
            return;
        }
        match parse_entry(line, source_line) {
            Ok(entry) => {
                if let Some(uuid) = &entry.uuid
                    && !self.seen_uuids.insert(uuid.clone())
                {
                    self.quarantine.push(QuarantinedEntry {
                        line: source_line,
                        reason: format!("duplicate uuid {uuid}"),
                        raw: quarantine_prefix(line),
                    });
                    return;
                }
                absorb_metadata(&mut self.metadata, &entry);
                self.entries.push(entry);
            }
            Err(reason) => self.quarantine.push(QuarantinedEntry {
                line: source_line,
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
        self.lines_read += 1;
        self.source_line = self.source_line.saturating_add(1);
        self.record_oversized_line(line_bytes);
    }

    fn record_oversized_line(&mut self, line_bytes: usize) {
        self.oversized_lines += 1;
        self.quarantine.push(QuarantinedEntry {
            line: self.source_line,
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
        let source_line = self.source_line.saturating_add(1);
        self.push_encoded_line_at(bytes, source_line);
    }

    fn push_encoded_line_at(&mut self, bytes: &[u8], source_line: usize) {
        self.bytes_read = self.bytes_read.saturating_add(bytes.len() as u64);
        if bytes.len() > MAX_TRANSCRIPT_LINE_BYTES.saturating_add(2) {
            self.lines_read += 1;
            self.source_line = source_line;
            self.record_oversized_line(bytes.len());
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
        self.push_line_at(&decoded, source_line);
    }

    fn push_bytes_with_line_sources(
        &mut self,
        bytes: &[u8],
        source_lines: &PostBoundaryLineSources,
    ) {
        let mut start = 0usize;
        let mut output_index = 0usize;
        let mut source_cursor = 0usize;
        for (offset, byte) in bytes.iter().enumerate() {
            if *byte == b'\n' {
                let source_line =
                    source_lines.source_line_for_output(output_index, &mut source_cursor);
                self.push_encoded_line_at(&bytes[start..=offset], source_line);
                start = offset + 1;
                output_index += 1;
            }
        }
        if start < bytes.len() {
            let source_line = source_lines.source_line_for_output(output_index, &mut source_cursor);
            self.push_encoded_line_at(&bytes[start..], source_line);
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
#[cfg(test)]
pub fn parse_transcript(path: &Path, contents: &str) -> LegacyTranscript {
    let mut parser = TranscriptParser::new(path);
    parser.bytes_read = contents.len() as u64;
    for line in contents.lines() {
        parser.push_line(line);
    }
    parser.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_tool_blocks_are_preserved_as_dropped_unknown_blocks() {
        let content = json!([
            {"type":"tool_use", "name":"Read", "input":{}},
            {"type":"tool_use", "id":"call-2", "name":"Read"},
            {"type":"tool_result", "content":"orphaned result"},
            {"type":"text", "text":"visible answer"}
        ]);
        let entry = parse_entry(
            &json!({
                "type":"assistant",
                "uuid":"malformed-tool-blocks",
                "message":{"content":content}
            })
            .to_string(),
            1,
        )
        .expect("the containing transcript entry remains readable");

        assert!(matches!(entry.blocks[0], TranscriptBlock::Other { .. }));
        assert!(matches!(entry.blocks[1], TranscriptBlock::Other { .. }));
        assert!(matches!(entry.blocks[2], TranscriptBlock::Other { .. }));
        assert_eq!(
            entry.blocks[0],
            TranscriptBlock::Other {
                block_type: "tool_use".to_owned(),
                raw: json!({"type":"tool_use", "name":"Read", "input":{}}),
            }
        );
        let (replayed, dropped) = entry.replay_blocks();
        assert_eq!(dropped, vec!["tool_use", "tool_use", "tool_result"]);
        assert_eq!(
            replayed,
            vec![ContentBlock::Text("visible answer".to_owned())]
        );
    }

    #[test]
    fn replay_restores_top_level_tool_result_payloads() {
        let content = json!([
            {"type":"tool_result","tool_use_id":"shell","content":"ok","is_error":false},
            {"type":"tool_result","tool_use_id":"image","content":[
                {"type":"image","source":{"type":"base64","media_type":"image/png","data":"AA=="}}
            ]},
            {"type":"tool_result","tool_use_id":"search","content":[
                {"type":"tool_reference","tool_name":"Read"}
            ]}
        ]);
        let entry = json!({"type":"user", "content":content});
        let parsed = parse_entry(&entry.to_string(), 1).unwrap();
        let (blocks, dropped) = parsed.replay_blocks();
        assert!(dropped.is_empty());
        let replayed: Vec<_> = blocks.iter().map(legacy_block_json).collect();
        assert_eq!(Value::Array(replayed), content);
    }

    #[test]
    fn unknown_entry_kinds_round_trip_deterministic_generated_strings() {
        let edge_cases = [
            "",
            "other",
            "future-type",
            "type\0with-nul",
            "提示🧪",
            "type\nwith\rline",
        ];
        for candidate in edge_cases {
            let kind = EntryKind::from_legacy(candidate);
            assert_eq!(kind, EntryKind::Other(candidate.to_owned()));
            assert_eq!(kind.as_legacy(), candidate);
        }

        let mut state = 0x6a09_e667_u32;
        for case in 0..512 {
            let length = case % 24;
            let mut candidate = String::from("future-type:");
            for _ in 0..length {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let scalar = match state % 4 {
                    0 => u32::from(b'a' + (state % 26) as u8),
                    1 => 0x4e00 + state % 0x4fff,
                    2 => 0x1f300 + state % 0x6ff,
                    _ => 0x20 + state % 0x5f,
                };
                candidate.push(char::from_u32(scalar).expect("generated scalar is valid"));
            }

            let kind = EntryKind::from_legacy(&candidate);
            assert_eq!(kind, EntryKind::Other(candidate.clone()), "case {case}");
            assert_eq!(kind.as_legacy(), candidate, "case {case}");
        }
    }

    #[test]
    fn append_line_repairs_a_torn_final_jsonl_record() {
        let root = tempfile::tempdir().expect("temporary transcript root");
        let path = root.path().join("session.jsonl");
        let first = br#"{"type":"user","uuid":"first","message":{"content":"one"}}"#;
        std::fs::write(&path, first).expect("write torn transcript");

        let second = br#"{"type":"assistant","uuid":"second","message":{"content":"two"}}
"#;
        append_line(root.path(), &path, second).expect("repair and append transcript line");

        let bytes = std::fs::read(&path).expect("read repaired transcript");
        assert_eq!(bytes, [first.as_slice(), b"\n", second.as_slice()].concat());
        let text = String::from_utf8(bytes).expect("transcript is utf8");
        assert_eq!(text.lines().count(), 2);
        for line in text.lines() {
            serde_json::from_str::<Value>(line).expect("each repaired line is valid JSON");
        }
    }

    #[test]
    fn streaming_and_preview_accept_maximum_content_with_line_endings() {
        const PREFIX: &str = r#"{"type":"user","uuid":"max","message":{"content":""#;
        const SUFFIX: &str = r#""}}"#;
        let path = Path::new("max-line.jsonl");

        // Exercise both regular termination and a CR/LF split across the
        // production BufReader's 8 KiB fill boundary without a 32 MiB fixture.
        for (ending, line_limit) in [("\n", 8 * 1024), ("\r\n", 8 * 1024 - 1), ("", 8 * 1024)] {
            let content = "x".repeat(line_limit - PREFIX.len() - SUFFIX.len());
            let record = format!("{PREFIX}{content}{SUFFIX}");
            let input = format!("{record}{ending}");

            let streamed = read_transcript_stream_with_line_limit(
                path,
                input.as_bytes(),
                input.len() as u64,
                false,
                line_limit,
            )
            .expect("stream should accept a maximum-content record");
            assert_eq!(streamed.entries.len(), 1, "ending {ending:?}");
            assert_eq!(streamed.stats.oversized_lines, 0, "ending {ending:?}");
            assert_eq!(streamed.quarantine.len(), 0, "ending {ending:?}");

            let preview = read_transcript_preview_stream(
                path,
                input.as_bytes(),
                input.len() as u64,
                false,
                line_limit,
            )
            .expect("preview should accept a maximum-content record");
            assert_eq!(preview.entries.len(), 1, "ending {ending:?}");
            assert_eq!(preview.stats.oversized_lines, 0, "ending {ending:?}");
            assert_eq!(preview.quarantine.len(), 0, "ending {ending:?}");
            assert!(!preview.stats.truncated, "ending {ending:?}");
        }

        let line_limit = 8 * 1024;
        let over_limit_content = "x".repeat(line_limit + 1 - PREFIX.len() - SUFFIX.len());
        let over_limit = format!("{PREFIX}{over_limit_content}{SUFFIX}");
        for transcript in [
            read_transcript_stream_with_line_limit(
                path,
                over_limit.as_bytes(),
                over_limit.len() as u64,
                false,
                line_limit,
            )
            .expect("stream should skip a record one byte over the content cap"),
            read_transcript_preview_stream(
                path,
                over_limit.as_bytes(),
                over_limit.len() as u64,
                false,
                line_limit,
            )
            .expect("preview should skip a record one byte over the content cap"),
        ] {
            assert!(transcript.entries.is_empty());
            assert_eq!(transcript.stats.oversized_lines, 1);
            assert_eq!(transcript.quarantine.len(), 1);
            assert_eq!(transcript.quarantine[0].line, 1);
        }
    }

    #[test]
    fn compact_resume_quarantine_lines_keep_original_source_offsets() {
        let prefix = concat!(
            "{\"type\":\"user\",\"uuid\":\"dropped-1\",\"message\":{\"content\":\"x\"}}\n",
            "{\"type\":\"assistant\",\"uuid\":\"dropped-2\",\"message\":{\"content\":\"x\"}}\n",
            "{\"type\":\"summary\",\"leafUuid\":\"leaf\",\"summary\":\"kept\"}\n",
            "{\"type\":\"user\",\"uuid\":\"dropped-4\",\"message\":{\"content\":\"x\"}}\n",
            "{\"type\":\"summary\" broken\n",
        );
        let mut file = tempfile::NamedTempFile::new().expect("temporary transcript");
        std::io::Write::write_all(file.as_file_mut(), prefix.as_bytes()).expect("write fixture");

        let pre_boundary = scan_pre_boundary_metadata(file.path(), prefix.len() as u64)
            .expect("scan pre-boundary metadata");
        assert_eq!(pre_boundary.source_lines, 5);
        assert_eq!(
            pre_boundary
                .lines
                .iter()
                .map(|(line, _)| *line)
                .collect::<Vec<_>>(),
            vec![3, 5]
        );

        let transcript = parse_resume_window(
            file.path(),
            pre_boundary,
            b"not valid post-boundary JSON\n",
            &PostBoundaryLineSources::contiguous(5, 1),
        );
        assert_eq!(
            transcript
                .quarantine
                .iter()
                .map(|entry| entry.line)
                .collect::<Vec<_>>(),
            vec![5, 6]
        );
    }

    #[test]
    fn large_resume_preserves_source_lines_for_removed_and_reordered_snapshots() {
        const PREFIX_ROW: &str =
            "{\"type\":\"user\",\"uuid\":\"prefix\",\"message\":{\"content\":\"x\"}}\n";
        let prefix_rows = (SKIP_PRECOMPACT_THRESHOLD as usize / PREFIX_ROW.len()) + 1;
        let mut file = tempfile::NamedTempFile::new().expect("temporary transcript");
        for _ in 0..prefix_rows {
            file.write_all(PREFIX_ROW.as_bytes())
                .expect("write prefix row");
        }
        file.write_all(
            b"{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"uuid\":\"boundary\"}\n",
        )
        .expect("write compact boundary");
        file.write_all(b"{\"type\":\"attribution-snapshot\" broken\n")
            .expect("write malformed snapshot");
        file.write_all(b"not valid later row\n")
            .expect("write malformed later row");

        let transcript = read_transcript_for_resume(file.path())
            .expect("large transcript should use compact-resume loading");
        assert_eq!(
            transcript
                .quarantine
                .iter()
                .map(|entry| entry.line)
                .collect::<Vec<_>>(),
            vec![prefix_rows + 3, prefix_rows + 2]
        );
        assert_eq!(transcript.quarantine[0].raw, "not valid later row");
        assert!(
            transcript.quarantine[1]
                .raw
                .starts_with(r#"{"type":"attribution-snapshot" broken"#)
        );
    }

    #[test]
    fn source_line_provenance_is_bit_bounded_and_rejects_file_growth() {
        let dense_rows = 64 * 1024;
        let dense = vec![b'\n'; dense_rows];
        let mut file = tempfile::NamedTempFile::new().expect("temporary transcript");
        file.write_all(&dense).expect("write newline-dense fixture");
        let metadata = file.as_file().metadata().expect("fixture metadata");
        let file_bound = TranscriptFileBound {
            len: metadata.len(),
            modified: metadata.modified().ok(),
        };
        let provenance = source_line_provenance_for_load(file.path(), 0, 0, file_bound)
            .expect("scan newline-dense fixture");
        assert_eq!(provenance.physical_lines, dense_rows);
        assert_eq!(provenance.removed_snapshots.len(), dense_rows.div_ceil(8));
        assert!(provenance.removed_snapshots.len() <= dense.len() / 8 + 1);

        file.write_all(b"growth\n").expect("append growth");
        assert!(source_line_provenance_for_load(file.path(), 0, 0, file_bound).is_err());
    }

    #[test]
    fn in_memory_and_streaming_parsers_quarantine_the_same_counterexamples() {
        const ONE: &str = r#"{"type":"user","uuid":"one","message":{"content":"first"}}"#;
        const TWO: &str = r#"{"type":"user","uuid":"two","message":{"content":"second"}}"#;
        const DUPLICATE_ONE: &str =
            r#"{"type":"user","uuid":"one","message":{"content":"replacement"}}"#;
        const BOM_TWO: &str = concat!(
            "\u{feff}",
            r#"{"type":"user","uuid":"two","message":{"content":"second"}}"#
        );

        let cases: Vec<(&str, String, &[&str], &[(usize, &str)], usize)> = vec![
            ("empty", String::new(), &[], &[], 0),
            (
                "partial JSON tail",
                format!("{ONE}\n{{\"type\":\"user\""),
                &["one"],
                &[(2, "{\"type\":\"user\"")],
                2,
            ),
            (
                "malformed variants keep their valid neighbour",
                format!("not json\n[]\n{{\"uuid\":1}}\n{ONE}"),
                &["one"],
                &[(1, "not json"), (2, "[]"), (3, "{\"uuid\":1}")],
                4,
            ),
            (
                "duplicate uuid does not replace the first entry",
                format!("{ONE}\n{DUPLICATE_ONE}\n{TWO}"),
                &["one", "two"],
                &[(2, DUPLICATE_ONE)],
                3,
            ),
            (
                "only the document BOM is stripped and CRLF is accepted",
                format!("\u{feff}{ONE}\r\n{BOM_TWO}"),
                &["one"],
                &[(2, BOM_TWO)],
                2,
            ),
            (
                "blank CRLF records are ignored",
                format!("\r\n{ONE}\r\n\r\n{TWO}\r\n"),
                &["one", "two"],
                &[],
                4,
            ),
            (
                "valid final record needs no newline",
                format!("{ONE}\n{TWO}"),
                &["one", "two"],
                &[],
                2,
            ),
        ];

        for (name, input, expected_ids, expected_quarantine, expected_lines) in cases {
            let path = Path::new("memory.jsonl");
            let in_memory = parse_transcript(path, &input);
            let streamed =
                read_transcript_stream(path, input.as_bytes(), MAX_TRANSCRIPT_READ_BYTES, false)
                    .unwrap_or_else(|error| panic!("{name}: streaming read failed: {error:#}"));

            assert_eq!(in_memory.quarantine, streamed.quarantine, "{name}");
            assert_eq!(in_memory.stats, streamed.stats, "{name}");
            assert_eq!(in_memory.entries.len(), streamed.entries.len(), "{name}");
            for (left, right) in in_memory.entries.iter().zip(&streamed.entries) {
                assert_eq!(left.raw, right.raw, "{name}");
            }

            for transcript in [&in_memory, &streamed] {
                let ids = transcript
                    .entries
                    .iter()
                    .map(|entry| entry.uuid.as_deref().expect("parsed entries are linked"))
                    .collect::<Vec<_>>();
                assert_eq!(ids.as_slice(), expected_ids, "{name}");
                let quarantine = transcript
                    .quarantine
                    .iter()
                    .map(|entry| (entry.line, entry.raw.as_str()))
                    .collect::<Vec<_>>();
                assert_eq!(quarantine.as_slice(), expected_quarantine, "{name}");
                assert_eq!(transcript.stats.bytes_read, input.len() as u64, "{name}");
                assert_eq!(transcript.stats.lines_read, expected_lines, "{name}");
                assert_eq!(transcript.stats.entries, expected_ids.len(), "{name}");
                assert_eq!(
                    transcript.stats.quarantined,
                    expected_quarantine.len(),
                    "{name}"
                );
                assert_eq!(transcript.stats.oversized_lines, 0, "{name}");
                assert!(!transcript.stats.truncated, "{name}");
            }
        }

        let duplicate_input = format!("{ONE}\n{DUPLICATE_ONE}\n{TWO}");
        let path = Path::new("memory.jsonl");
        let in_memory = parse_transcript(path, &duplicate_input);
        let streamed = read_transcript_stream(
            path,
            duplicate_input.as_bytes(),
            MAX_TRANSCRIPT_READ_BYTES,
            false,
        )
        .expect("duplicate UUID streaming read should succeed");
        let first_raw = serde_json::from_str::<Value>(ONE).expect("first entry is valid JSON");
        for transcript in [&in_memory, &streamed] {
            let retained = transcript
                .entries
                .first()
                .expect("the first duplicate UUID entry should be retained");
            assert_eq!(retained.text_content(), "first");
            assert_eq!(retained.raw, first_raw);
            let quarantined = transcript
                .quarantine
                .first()
                .expect("the second duplicate UUID entry should be quarantined");
            assert_eq!(quarantined.raw, DUPLICATE_ONE);
        }
    }
}

#[cfg(test)]
#[path = "../tests/session-import/regressions.rs"]
mod import_regressions;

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
                let (Some(id), Some(name), Some(input)) = (
                    item.get("id").and_then(Value::as_str),
                    item.get("name").and_then(Value::as_str),
                    item.get("input"),
                ) else {
                    blocks.push(TranscriptBlock::Other {
                        block_type: block_type.to_owned(),
                        raw: item.clone(),
                    });
                    continue;
                };
                if id.is_empty() || name.is_empty() || !input.is_object() {
                    blocks.push(TranscriptBlock::Other {
                        block_type: block_type.to_owned(),
                        raw: item.clone(),
                    });
                    continue;
                }
                blocks.push(TranscriptBlock::ToolUse {
                    id: id.to_owned(),
                    name: name.to_owned(),
                    input: input.clone(),
                });
            }
            "tool_result" => {
                let (Some(tool_use_id), Some(content)) = (
                    item.get("tool_use_id").and_then(Value::as_str),
                    item.get("content"),
                ) else {
                    blocks.push(TranscriptBlock::Other {
                        block_type: block_type.to_owned(),
                        raw: item.clone(),
                    });
                    continue;
                };
                let valid_content = content.is_string() || content.is_array();
                let valid_error_flag = item.get("is_error").is_none_or(Value::is_boolean);
                if tool_use_id.is_empty() || !valid_content || !valid_error_flag {
                    blocks.push(TranscriptBlock::Other {
                        block_type: block_type.to_owned(),
                        raw: item.clone(),
                    });
                    continue;
                }
                blocks.push(TranscriptBlock::ToolResult {
                    tool_use_id: tool_use_id.to_owned(),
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
    while let Some(uuid) = cursor.clone() {
        if !removed.contains(&uuid) {
            break;
        }
        if !visited.insert(uuid.clone()) {
            cursor = None;
            break;
        }
        path.push(uuid.clone());
        let Some(next) = deleted_parent.get(&uuid) else {
            cursor = None;
            break;
        };
        cursor.clone_from(next);
    }
    for uuid in path {
        deleted_parent.insert(uuid, cursor.clone());
    }
    cursor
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
                    if let Some(head_uuid) = segment.head_uuid.clone()
                        && by_uuid.contains_key(&head_uuid)
                    {
                        parent.insert(head_uuid, segment.anchor_uuid.clone());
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
                if let Some(uuid) = self.entries[*member].uuid.as_deref()
                    && let Some(results) = tool_results.get(uuid)
                {
                    recovered.extend(results.iter().copied().filter(|c| !seen.contains(c)));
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
            c if c.is_ascii_alphanumeric() || c == '_' || c == '-' => {}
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
            if let Some(resolved) = resolved {
                output.push(resolved);
            } else {
                // \uXXXX needs four more hex digits; a truncated escape keeps
                // the backslash so the caller still sees the raw bytes.
                output.push('\\');
                output.push(character);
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
    if let Some(found) = text.get(start..end) {
        return found;
    }
    // A boundary landed inside a multi-byte character (only possible when
    // an escape pair skipped across it). Fall back to the widest valid
    // prefix instead of panicking on a foreign transcript.
    let mut shrink = end;
    while shrink > start && !text.is_char_boundary(shrink) {
        shrink -= 1;
    }
    text.get(start..shrink).unwrap_or("")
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
    extract_last_json_string_field(line, "tag").filter(|value| non_empty(value))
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
        .filter(|value| non_empty(value))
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
            let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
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
fn non_empty(value: &str) -> bool {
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
///   directory). Paths outside that root are rejected, so the write path can
///   never mutate an external source store.
/// * The parent directory is created on demand (legacy `appendToFile` does the
///   same after an ENOENT).
/// * The line is written with `O_APPEND` in a single write, so concurrent
///   appenders cannot interleave partial lines on the platforms that guarantee
///   atomic appends below `PIPE_BUF` and cannot corrupt each other's lines.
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
        line.strip_suffix(b"\r").unwrap_or(line).len()
    } else {
        line.len()
    };
    validate_transcript_record_len(content_len)
}

/// Confine writes to the native root and keep legacy transcripts read-only.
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
        // Both homes default to ~/.codeness. Only its native data root may
        // overlap the legacy home. Compare the resolved root to the literal
        // child so a junction from data to legacy projects cannot qualify.
        if target.starts_with(&legacy) && root != legacy.join("data") {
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
            size: metadata.map_or(0, |metadata| metadata.len()),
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
        let Ok(metadata) = fs::metadata(&candidate) else {
            continue;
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
/// no-oping. Version 2 quarantines malformed tool blocks rather than treating
/// them as replayable calls with empty identifiers or missing payloads.
pub const MIGRATION_VERSION: u32 = 2;
const MAX_IMPORT_READ_ATTEMPTS: usize = 3;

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
/// chunks from the source file. Gives `import` a raw-byte identity without a
/// whole-file buffer alongside the parsed entries.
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
/// silently dropped. If the source changes during a read, import retries the
/// parse and digest together instead of committing different source versions.
pub fn import(path: &Path, requested_id: Option<&str>) -> Result<Session> {
    import_with_reader(path, requested_id, read_transcript_for_resume)
}

fn import_with_reader<F>(path: &Path, requested_id: Option<&str>, read: F) -> Result<Session>
where
    F: Fn(&Path) -> Result<LegacyTranscript>,
{
    let (transcript, source_digest) = {
        let mut attempts = 0;
        loop {
            // Bracket the parse with full byte digests. A matching pair binds
            // the returned session to one source version; a changed source is
            // parsed again before any native session can be saved.
            let before = migration_source_digest_from_path(path)?;
            let transcript = read(path)?;
            let after = migration_source_digest_from_path(path)?;
            if before == after {
                break (transcript, after);
            }
            attempts += 1;
            if attempts == MAX_IMPORT_READ_ATTEMPTS {
                bail!(
                    "legacy JSONL transcript {} kept changing during import after {MAX_IMPORT_READ_ATTEMPTS} attempts; no session was imported",
                    path.display()
                );
            }
        }
    };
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
    let mut continued_text = String::new();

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
                let mut text = entry.text_content();
                // The native mirror keeps each continuation fragment next to
                // its own tool call. Rebuild the flat answer at the terminal
                // assistant row without changing the provider history above.
                if entry.mirror_format().is_some() {
                    if replay_role == "assistant" && entry.is_meta && entry.has_tool_use() {
                        continued_text.push_str(&text);
                        continue;
                    }
                    if replay_role == "assistant" && (entry.is_meta || entry.has_tool_use()) {
                        // A withheld verification draft ends its own answer.
                        continued_text.clear();
                        continue;
                    }
                    if entry.is_meta || entry.has_tool_use() {
                        continue;
                    }
                    if replay_role == "assistant" && !text.is_empty() {
                        if !continued_text.is_empty() {
                            continued_text.push_str(&text);
                            text = std::mem::take(&mut continued_text);
                        }
                    } else if replay_role != "assistant" && !text.is_empty() {
                        continued_text.clear();
                    }
                    if text.is_empty()
                        && entry.blocks.iter().any(|block| {
                            matches!(block, TranscriptBlock::ResponsesReasoning { .. })
                        })
                    {
                        continue;
                    }
                } else {
                    continued_text.clear();
                }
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
            EntryKind::Progress
            | EntryKind::ContextCollapseCommit
            | EntryKind::ContextCollapseSnapshot => {}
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
            .or(Some("migrated".to_owned())),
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
    session.metadata.cwd.clone_from(&transcript.metadata.cwd);
    // Legacy `loadFullLog` publishes `mostRecentLeaf.gitBranch` (falling back to
    // `log.gitBranch`, `sessionStorage.ts:3072`), which `/resume`'s branch
    // filter reads. The transcript records it per entry (`:2546`, `:2558`), and
    // `absorb_metadata` already keeps the latest one, so an import must carry
    // it across instead of leaving `SessionMetadata.git_branch` empty.
    session
        .metadata
        .git_branch
        .clone_from(&transcript.metadata.git_branch);
    session.metadata.tag.clone_from(&transcript.metadata.tag);
    // Agent context `loadConversationForResume` hands back for
    // `restoreAgentFromSession` / `computeStandaloneAgentContext`
    // (`conversationRecovery.ts:468-478`, `sessionRestore.ts:175-188`, `:200-242`).
    session
        .metadata
        .agent_name
        .clone_from(&transcript.metadata.agent_name);
    session
        .metadata
        .agent_color
        .clone_from(&transcript.metadata.agent_color);
    session
        .metadata
        .agent_setting
        .clone_from(&transcript.metadata.agent_setting);
    session.metadata.mode.clone_from(&transcript.metadata.mode);
    // Legacy `loadConversationForResume` hands `log.worktreeSession` to
    // `restoreWorktreeForResume` (`conversationRecovery.ts:586`,
    // `sessionRestore.ts:332`), so the import must keep the last
    // `worktree-state` entry (last wins, `sessionStorage.ts:3651`) for the
    // resume mount to apply. `Some(Value::Null)` is an explicit exit.
    session
        .metadata
        .worktree_state
        .clone_from(&transcript.metadata.worktree_state);
    session.metadata.attribution_snapshots = attribution_snapshots;
    session
        .metadata
        .context_collapse_commits
        .clone_from(&transcript.metadata.context_collapse_commits);
    session
        .metadata
        .context_collapse_snapshot
        .clone_from(&transcript.metadata.context_collapse_snapshot);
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
                let uuid =
                    uuid.map_or_else(|| format!("unlinked-{line_number}"), ToOwned::to_owned);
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
                let (meta, data) = url.split_once(',').unwrap_or(("", url.as_str()));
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
fn transcript_turns(session: &Session) -> Cow<'_, [RichMessage]> {
    if !session.rich_history.is_empty() {
        return Cow::Borrowed(&session.rich_history);
    }
    let turns = session
        .messages
        .iter()
        .map(|message| RichMessage {
            role: message.role.clone(),
            content: vec![ContentBlock::Text(message.content.clone())],
            is_meta: None,
        })
        .collect();
    Cow::Owned(turns)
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
#[cfg(not(windows))]
const QUEUE_AUDIT_LOCK_GUARD_WAIT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct QueueAuditAppend {
    written: usize,
    dropped: usize,
}

fn queue_audit_lock_path(path: &Path) -> PathBuf {
    let name = path.file_name().map_or_else(
        || "queue-audit.jsonl".to_owned(),
        |name| name.to_string_lossy().into_owned(),
    );
    path.with_file_name(format!("{name}.lock"))
}

/// Stable Unix-only guard for queue-audit lock pathname transitions. It uses
/// the same persistent `<lock>.guard` sidecar as `SessionFileLock`, so stale
/// reclaim, creation, and owner cleanup all serialize on one inode.
#[cfg(not(windows))]
fn acquire_queue_audit_transition_guard(lock_path: &Path, timeout: Duration) -> Result<fs::File> {
    let mut guard_name = lock_path
        .file_name()
        .context("queue audit lock path has no file name")?
        .to_os_string();
    guard_name.push(".guard");
    let guard_path = lock_path.with_file_name(guard_name);
    let parent = guard_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)
        .with_context(|| format!("could not create lock guard directory {}", parent.display()))?;
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&guard_path)
        .with_context(|| format!("could not open lock guard {}", guard_path.display()))?;
    let start = Instant::now();
    loop {
        match FileExt::try_lock(&file) {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if start.elapsed() < timeout => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(TryLockError::WouldBlock) => {
                bail!("timed out waiting for lock guard {}", guard_path.display())
            }
            Err(TryLockError::Error(error)) => {
                return Err(error).context("could not lock queue audit transition guard");
            }
        }
    }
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
            // A create-new file is visible before its payload is written.
            // Without this stable guard, a descheduled writer can look like an
            // abandoned empty lock and be reclaimed before it records itself.
            #[cfg(not(windows))]
            let transition_guard =
                acquire_queue_audit_transition_guard(&lock_path, QUEUE_AUDIT_LOCK_GUARD_WAIT)?;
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
                    #[cfg(not(windows))]
                    drop(transition_guard);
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
                    #[cfg(not(windows))]
                    drop(transition_guard);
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
                    #[cfg(not(windows))]
                    drop(transition_guard);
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

#[cfg(not(windows))]
impl Drop for QueueAuditLock {
    fn drop(&mut self) {
        // Serialize the ownership check and unlink with stale reclamation and
        // replacement creation. A check-then-remove without this guard can
        // unlink a fresh owner's pathname after that owner replaced our lock.
        let Ok(_transition_guard) =
            acquire_queue_audit_transition_guard(&self.path, QUEUE_AUDIT_LOCK_GUARD_WAIT)
        else {
            // Keep a reclaimable stale file rather than deleting a replacement
            // owner after a guard-acquisition failure.
            return;
        };
        if self.still_held() {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(all(test, not(windows)))]
mod queue_audit_lock_transition_tests {
    use super::{
        QUEUE_AUDIT_LOCK_GUARD_WAIT, QueueAuditLock, acquire_queue_audit_transition_guard,
        queue_audit_lock_path,
    };
    use std::{fs, sync::mpsc, thread, time::Duration};

    #[test]
    fn queue_audit_creation_waits_for_the_transition_guard() {
        let directory = tempfile::tempdir().expect("queue audit lock directory");
        let audit_path = directory.path().join("queue-audit.jsonl");
        let lock_path = queue_audit_lock_path(&audit_path);
        let held = acquire_queue_audit_transition_guard(&lock_path, QUEUE_AUDIT_LOCK_GUARD_WAIT)
            .expect("hold queue audit transition guard");
        let worker_path = audit_path.clone();
        let (started_tx, started_rx) = mpsc::channel();
        let (result_tx, result_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            started_tx.send(()).unwrap();
            result_tx
                .send(QueueAuditLock::acquire(&worker_path))
                .unwrap();
        });
        started_rx
            .recv()
            .expect("worker entered queue audit acquire");
        thread::sleep(Duration::from_millis(50));
        assert!(
            !lock_path.exists(),
            "creation must not publish an unguarded empty lock"
        );
        drop(held);
        let owner = result_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("acquire resumes after guard release")
            .expect("queue audit lock acquisition succeeds");
        assert!(lock_path.is_file());
        drop(owner);
        worker.join().expect("join queue audit lock worker");
    }

    #[test]
    fn queue_audit_drop_does_not_unlink_a_replacement_owner() {
        let directory = tempfile::tempdir().expect("queue audit lock directory");
        let audit_path = directory.path().join("queue-audit.jsonl");
        let lock_path = queue_audit_lock_path(&audit_path);
        let owner = QueueAuditLock::acquire(&audit_path).expect("acquire initial audit lock");
        let held = acquire_queue_audit_transition_guard(&lock_path, QUEUE_AUDIT_LOCK_GUARD_WAIT)
            .expect("hold queue audit transition guard");
        let (started_tx, started_rx) = mpsc::channel();
        let worker = thread::spawn(move || {
            started_tx.send(()).unwrap();
            drop(owner);
        });
        started_rx.recv().expect("drop worker started");
        thread::sleep(Duration::from_millis(50));

        fs::remove_file(&lock_path).expect("simulate stale-owner reclamation");
        let replacement = crate::session::FileLockPayload::current().encode();
        let mut replacement_file = crate::session::create_owned_lock_file(&lock_path)
            .expect("create replacement owner lock");
        crate::session::write_owned_lock_payload(&lock_path, &mut replacement_file, &replacement)
            .expect("record replacement owner");
        drop(held);
        worker.join().expect("join queue audit drop worker");

        assert_eq!(
            fs::read_to_string(&lock_path).expect("replacement lock remains"),
            replacement,
            "old owner drop must not unlink a replacement owner's lock"
        );
    }
}

fn rotated_queue_audit_path(path: &Path, index: usize) -> PathBuf {
    let name = path.file_name().map_or_else(
        || "queue-audit.jsonl".to_owned(),
        |name| name.to_string_lossy().into_owned(),
    );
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
    let current_bytes = fs::metadata(path).map_or(0, |meta| meta.len());
    let newline_repair_bytes =
        if current_bytes > 0 && path.is_file() && !tail_ends_with_newline(path)? {
            1
        } else {
            0
        };
    if current_bytes > 0
        && current_bytes
            .saturating_add(newline_repair_bytes)
            .saturating_add(body_bytes)
            > max_bytes
    {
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
                entry
                    .fields
                    .push(("codenessRole".to_owned(), json!("system")));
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
    /// SHA-256 of the complete mirror contents after this write.
    pub content_sha256: String,
    /// True when this write appended to an existing matching mirror.
    pub appended: bool,
}

fn legacy_mirror_lock_path(path: &Path) -> PathBuf {
    let mut lock = path.as_os_str().to_os_string();
    lock.push(".lock");
    PathBuf::from(lock)
}

/// Write the user-visible legacy transcript for `session`.
///
/// When the existing file still matches the bookkeeping persisted with the
/// session, copy the verified prefix and append new turns in a sibling temp
/// file, replacing the old last-prompt line. Any mismatch (rewind,
/// compaction, external edit, failed append) falls back to an atomic full
/// replacement (temp file in the destination directory, then `persist`), whose
/// committed bytes are exactly the lines [`legacy_transcript_lines`] produces.
/// The complete check/write/read-back sequence holds the sibling
/// `<session>.jsonl.lock`, which follows `proper-lockfile`'s target-plus-`.lock`
/// naming. This serializes cooperating writers; writers that never acquire that
/// lock remain outside its protocol.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn write_legacy_transcript(config_home: &Path, session: &Session) -> Result<PathBuf> {
    Ok(write_legacy_transcript_with_outcome(config_home, session)?.path)
}

/// Hold the sibling lock until the staged rewrite is published or dropped.
pub(crate) struct PendingLegacyMirror {
    temporary: tempfile::NamedTempFile,
    destination: PathBuf,
    _lock: SessionFileLock,
}

impl PendingLegacyMirror {
    pub(crate) fn publish(self) -> Result<()> {
        self.temporary
            .persist(&self.destination)
            .map_err(|error| error.error)
            .with_context(|| {
                format!(
                    "could not commit legacy transcript {}",
                    self.destination.display()
                )
            })?;
        Ok(())
    }
}

/// Write the mirror, appending only when the complete existing file matches the
/// bookkeeping in `session.metadata`. Rewinds, compactions, external edits and
/// missing bookkeeping fall back to a full atomic rewrite.
pub fn write_legacy_transcript_with_outcome(
    config_home: &Path,
    session: &Session,
) -> Result<LegacyMirrorWrite> {
    let (outcome, pending) = prepare_legacy_transcript(config_home, session, true)?;
    pending.publish()?;
    Ok(outcome)
}

/// First saves and rewinds stage a full rewrite. Only ordinary updates may
/// append to an existing, verified prefix. A pending rewrite keeps its lock
/// until the caller publishes it or cancels the save.
pub(crate) fn prepare_legacy_transcript(
    config_home: &Path,
    session: &Session,
    allow_append: bool,
) -> Result<(LegacyMirrorWrite, PendingLegacyMirror)> {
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
    let lock = SessionFileLock::acquire_lock_file(legacy_mirror_lock_path(&path), &path)?;
    let turns = transcript_turns(session);
    let context = legacy_transcript_context(session);
    let (destination, mut temporary) = crate::fs_atomic::temporary_sibling(&path)?;
    let prefix = if allow_append {
        stage_mirror_prefix(&path, session, &turns, temporary.as_file_mut())?
    } else {
        None
    };
    let appendable = prefix.is_some();
    let (lines, last_uuid, retained, prefix_len, mut hasher) = if let Some(prefix) = prefix {
        let (mut suffix, last_uuid, _) = legacy_turn_lines(
            session,
            &turns[prefix.turn_count..],
            &context,
            Some(prefix.last_uuid),
            prefix.last_assistant_uuid,
            Some(prefix.timestamp_ms),
        )?;
        suffix.pop();
        suffix.push(last_prompt_line(
            session,
            first_user_text_over_turns(&turns),
        )?);
        (suffix, last_uuid, prefix.lines, prefix.bytes, prefix.hasher)
    } else {
        // A late mismatch may have staged some rows. Discard only those
        // temporary bytes before writing a complete, coherent generation.
        if allow_append && temporary.stream_position()? != 0 {
            temporary.as_file().set_len(0)?;
            temporary.rewind()?;
        }
        let (lines, last_uuid, _) = legacy_turn_lines(session, &turns, &context, None, None, None)?;
        (lines, last_uuid, 0, 0, Sha256::new())
    };
    let final_len = prefix_len
        .checked_add(checked_transcript_lines_len(&path, &lines)?)
        .context("legacy transcript size overflow")?;
    ensure_transcript_readable_size(&path, final_len)?;
    {
        let mut writer = std::io::BufWriter::new(&mut temporary);
        for line in &lines {
            writer.write_all(line.as_bytes())?;
            writer.write_all(b"\n")?;
            hasher.update(line.as_bytes());
            hasher.update(b"\n");
        }
        writer.flush()?;
    }
    temporary.as_file().sync_all().with_context(|| {
        format!(
            "could not flush legacy transcript replacement for {}",
            path.display()
        )
    })?;
    let outcome = LegacyMirrorWrite {
        path,
        line_count: retained + lines.len(),
        last_uuid,
        source_messages: turns.len(),
        content_sha256: format!("{:x}", hasher.finalize()),
        appended: appendable,
    };
    let pending = PendingLegacyMirror {
        temporary,
        destination,
        _lock: lock,
    };
    Ok((outcome, pending))
}

fn checked_transcript_lines_len(path: &Path, lines: &[String]) -> Result<u64> {
    let mut total = 0u64;
    for line in lines {
        validate_transcript_record_len(line.len())?;
        total = total
            .checked_add(line.len() as u64)
            .and_then(|total| total.checked_add(1))
            .context("legacy transcript size overflow")?;
        ensure_transcript_readable_size(path, total)?;
    }
    Ok(total)
}

fn ensure_transcript_readable_size(path: &Path, bytes: u64) -> Result<()> {
    if bytes > MAX_TRANSCRIPT_READ_BYTES {
        bail!(
            "legacy JSONL transcript {} would be {bytes} bytes, above the {MAX_TRANSCRIPT_READ_BYTES}-byte read limit; it was not written",
            path.display()
        );
    }
    Ok(())
}

fn first_user_text_over_turns(turns: &[RichMessage]) -> Option<String> {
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
            return Some(text.to_owned());
        }
    }
    None
}

fn session_has_compact_marker(session: &Session, turns: &[RichMessage]) -> bool {
    session
        .transcript
        .iter()
        .any(TranscriptEntry::is_compact_boundary)
        || turns.iter().any(is_compact_continuation)
}

struct MirrorPrefix {
    turn_count: usize,
    lines: usize,
    bytes: u64,
    hasher: Sha256,
    last_uuid: String,
    last_assistant_uuid: Option<String>,
    timestamp_ms: i64,
}

/// The saved digest proves that the mirror file is intact. Resume and rewind
/// can also change earlier turns in memory before the next save. Check both
/// histories while staging the exact bytes, excluding the old prompt footer.
fn stage_mirror_prefix(
    path: &Path,
    session: &Session,
    turns: &[RichMessage],
    temporary: &mut fs::File,
) -> std::io::Result<Option<MirrorPrefix>> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct MirrorRow<'a> {
        uuid: &'a str,
        timestamp: &'a str,
        session_id: &'a str,
        #[serde(rename = "type")]
        kind: &'a str,
        codeness_role: Option<&'a str>,
        codeness_api_format: Option<crate::config::ApiFormat>,
        is_meta: Option<bool>,
        message: MirrorMessage,
    }
    #[derive(Deserialize)]
    struct MirrorMessage {
        content: Value,
    }

    let metadata = &session.metadata;
    let (Some(turn_count), Some(lines), Some(last_uuid), Some(expected_digest)) = (
        metadata.legacy_mirror_source_messages,
        metadata.legacy_mirror_lines.and_then(|n| n.checked_sub(1)),
        metadata.legacy_mirror_last_uuid.as_deref(),
        metadata.legacy_mirror_sha256.as_deref(),
    ) else {
        return Ok(None);
    };
    if turn_count >= turns.len() || session_has_compact_marker(session, turns) || !path.is_file() {
        return Ok(None);
    }
    let file = fs::File::open(path)?;
    if file.metadata()?.len() > MAX_TRANSCRIPT_READ_BYTES {
        return Ok(None);
    }
    let mut reader = std::io::BufReader::new(file.take(MAX_TRANSCRIPT_READ_BYTES + 1));
    let mut writer = std::io::BufWriter::new(temporary);
    let mut hasher = Sha256::new();
    let mut bytes = 0u64;
    let mut previous = turns[..turn_count].iter();
    let mut last_assistant_uuid = None;
    let mut timestamp_ms = None;
    let mut line = Vec::new();
    for _ in 0..lines {
        let (outcome, _) = read_line_capped(&mut reader, MAX_TRANSCRIPT_LINE_BYTES, &mut line)?;
        if outcome != LineOutcome::Line {
            return Ok(None);
        }
        if line.starts_with(b"{\"parentUuid\":") {
            let Some(turn) = previous.next() else {
                return Ok(None);
            };
            let Ok(row) = serde_json::from_slice::<MirrorRow<'_>>(&line) else {
                return Ok(None);
            };
            if row.session_id != session.id
                || row.codeness_role.unwrap_or(row.kind) != turn.role
                || row.codeness_api_format != metadata.rich_provider
                || row.is_meta != turn.is_meta
                || row.message.content != legacy_message_content(turn)
            {
                return Ok(None);
            }
            if row.kind == "assistant" {
                last_assistant_uuid = Some(row.uuid.to_owned());
            }
            if previous.len() == 0 {
                if row.uuid != last_uuid {
                    return Ok(None);
                }
                timestamp_ms = parse_timestamp_ms(row.timestamp);
            }
        } else if !line.starts_with(b"{\"type\":\"queue-operation\"") {
            return Ok(None);
        }
        writer.write_all(&line)?;
        hasher.update(&line);
        bytes += line.len() as u64;
    }
    let Some(timestamp_ms) = timestamp_ms else {
        return Ok(None);
    };
    let (outcome, _) = read_line_capped(&mut reader, MAX_TRANSCRIPT_LINE_BYTES, &mut line)?;
    if outcome != LineOutcome::Line
        || !line.starts_with(b"{\"type\":\"last-prompt\"")
        || bytes + line.len() as u64 > MAX_TRANSCRIPT_READ_BYTES
        || !reader.fill_buf()?.is_empty()
    {
        return Ok(None);
    }
    let digest = hasher.clone().chain_update(&line).finalize();
    if format!("{digest:x}") != expected_digest {
        return Ok(None);
    }
    writer.flush()?;
    Ok(Some(MirrorPrefix {
        turn_count,
        lines,
        bytes,
        hasher,
        last_uuid: last_uuid.to_owned(),
        last_assistant_uuid,
        timestamp_ms,
    }))
}

/// Append bytes to the legacy mirror. The public [`append_line`] deliberately
/// refuses paths under the legacy config home, but the mirror lives there, so
/// this shares its write/repair semantics without that guard.
fn append_mirror_line(path: &Path, line: &[u8]) -> Result<()> {
    if !line.ends_with(b"\n") {
        bail!("transcript line must end with a newline");
    }
    validate_encoded_transcript_line(line)?;
    let current_len = fs::metadata(path)
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    let repair_len = if path.is_file() && !tail_ends_with_newline(path)? {
        1u64
    } else {
        0
    };
    let final_len = current_len
        .checked_add(repair_len)
        .and_then(|len| len.checked_add(line.len() as u64))
        .context("legacy transcript size overflow")?;
    ensure_transcript_readable_size(path, final_len)?;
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
mod responses_reasoning_import_tests {
    use super::*;
    use crate::api::{
        ResponsesReasoningItem, ResponsesReasoningSource,
        responses_reasoning::{public_jsonl_line, validate_history},
    };
    use crate::provider_types::{ApiFormat, ProviderKind};
    use reqwest::Url;

    fn fixture_source() -> ResponsesReasoningSource {
        ResponsesReasoningSource::new(
            &Url::parse("https://responses.example.invalid/v1").expect("fixture URL"),
            "gpt-synthetic-responses",
        )
        .expect("synthetic Responses source")
    }

    fn fixture_item_with_id(
        id: &str,
        encrypted_content: &str,
        summary: &str,
    ) -> ResponsesReasoningItem {
        let mut item = ResponsesReasoningItem::received(&json!({
            "type": "reasoning",
            "id": id,
            "status": "completed",
            "encrypted_content": encrypted_content,
            "summary": [{"type": "summary_text", "text": summary}],
        }))
        .expect("synthetic Responses reasoning item");
        let source = fixture_source();
        item.bind_received(&source)
            .expect("bind synthetic Responses source");
        item
    }

    fn fixture_item() -> ResponsesReasoningItem {
        fixture_item_with_id(
            "rs_import_fixture",
            "opaque-import-encrypted-fixture",
            "import summary",
        )
    }

    fn oversized_mirror_session(cwd: &Path) -> Session {
        let mut session = Session::new(Some("oversized synthetic mirror".to_owned()));
        session.id = "oversized-mirror-fixture".to_owned();
        session.metadata.cwd = Some(cwd.to_string_lossy().into_owned());
        // Each encoded record remains below the per-record 32 MiB guard, but
        // their complete JSONL projection exceeds the 50 MiB reader budget.
        let chunk = "x".repeat(20 * 1024 * 1024);
        session.rich_history = vec![
            RichMessage::user(chunk.clone()),
            RichMessage {
                role: "assistant".to_owned(),
                content: vec![ContentBlock::Text(chunk.clone())],
                is_meta: None,
            },
            RichMessage::user(chunk),
        ];
        session
    }

    #[test]
    fn full_mirror_over_reader_cap_does_not_replace_existing_file() {
        let root = tempfile::tempdir().expect("isolated oversized mirror root");
        let legacy_home = root.path().join("legacy");
        let session = oversized_mirror_session(root.path());
        let path = legacy_transcript_path(&legacy_home, root.path(), &session.id);
        fs::create_dir_all(path.parent().expect("mirror parent")).unwrap();
        fs::write(&path, b"prior mirror bytes\n").unwrap();

        let error = write_legacy_transcript_with_outcome(&legacy_home, &session)
            .expect_err("oversized complete mirror must be rejected");
        assert!(error.to_string().contains("read limit"), "{error:#}");
        assert_eq!(
            fs::read(&path).expect("read preserved mirror"),
            b"prior mirror bytes\n"
        );
    }

    #[test]
    fn append_crossing_reader_cap_leaves_existing_mirror_byte_identical() {
        let root = tempfile::tempdir().expect("isolated append-cap root");
        let legacy_home = root.path().join("legacy");
        let mut session = Session::new(Some("oversized append mirror".to_owned()));
        session.id = "oversized-append-fixture".to_owned();
        session.metadata.cwd = Some(root.path().to_string_lossy().into_owned());
        // Build a valid existing chain just below 50 MiB with small per-record
        // records; this allows appendability metadata to be checked normally.
        let filler = "p".repeat(12 * 1024 * 1024);
        session.rich_history = vec![
            RichMessage::user(filler.clone()),
            RichMessage {
                role: "assistant".to_owned(),
                content: vec![ContentBlock::Text(filler)],
                is_meta: None,
            },
        ];
        let first = write_legacy_transcript_with_outcome(&legacy_home, &session)
            .expect("initial mirror should fit under file cap");
        assert!(!first.appended);
        session.metadata.legacy_mirror_lines = Some(first.line_count);
        session.metadata.legacy_mirror_last_uuid = first.last_uuid.clone();
        session.metadata.legacy_mirror_source_messages = Some(first.source_messages);
        session.metadata.legacy_mirror_sha256 = Some(first.content_sha256);
        let mut bytes_before = fs::read(&first.path).expect("read initial mirror");
        assert!((bytes_before.len() as u64) < MAX_TRANSCRIPT_READ_BYTES);

        // The suffix is individually valid but pushes the whole file over the
        // reader budget. Include it in native history and persist only the
        // previous mirror bookkeeping so the append path is selected.
        session
            .rich_history
            .push(RichMessage::user("q".repeat(28 * 1024 * 1024)));
        session.rich_history.push(RichMessage {
            role: "assistant".to_owned(),
            content: vec![ContentBlock::Text("new answer".to_owned())],
            is_meta: None,
        });
        let error = write_legacy_transcript_with_outcome(&legacy_home, &session)
            .expect_err("append crossing the file cap must fail before truncation");
        assert!(error.to_string().contains("read limit"), "{error:#}");
        assert_eq!(fs::read(&first.path).unwrap(), bytes_before);
        bytes_before.clear();
    }

    #[test]
    fn import_retains_opaque_reasoning_payload_and_source_for_responses_replay() {
        let root = tempfile::tempdir().expect("isolated JSONL import root");
        let source_path = root.path().join("synthetic-responses.jsonl");
        let session_id = "responses-import-fixture";
        let storage = fixture_item().storage_value();
        let source = format!(
            "{}\n{}\n",
            json!({
                "type": "user",
                "uuid": "u-import",
                "sessionId": session_id,
                "timestamp": "2026-01-01T00:00:00.000Z",
                "codenessApiFormat": "openai_responses",
                "message": {"role": "user", "content": [{"type": "text", "text": "synthetic prompt"}]},
            }),
            json!({
                "type": "assistant",
                "uuid": "a-import",
                "parentUuid": "u-import",
                "sessionId": session_id,
                "timestamp": "2026-01-01T00:00:01.000Z",
                "codenessApiFormat": "openai_responses",
                "message": {
                    "role": "assistant",
                    "content": [storage, {"type": "text", "text": "synthetic answer"}],
                },
            }),
        );
        fs::write(&source_path, source.as_bytes()).expect("write synthetic JSONL source");
        let imported = import(&source_path, Some(session_id)).expect("import synthetic JSONL");

        assert_eq!(
            imported.metadata.rich_provider,
            Some(ApiFormat::OpenaiResponses)
        );
        let imported_item = match &imported.rich_history[1].content[0] {
            ContentBlock::ResponsesReasoning(item) => item,
            other => panic!("expected imported native Responses reasoning, got {other:?}"),
        };
        assert_eq!(
            imported_item
                .replay_value()
                .expect("imported reasoning should retain replay state")["encrypted_content"],
            "opaque-import-encrypted-fixture"
        );
        imported_item
            .check_source(&fixture_source())
            .expect("imported reasoning should retain verified source");
        let replayed = imported
            .replay_history_for_provider(ApiFormat::OpenaiResponses)
            .expect("imported OpenAI Responses history should replay");
        assert!(matches!(
            replayed[1].content[0],
            ContentBlock::ResponsesReasoning(_)
        ));
        assert_eq!(
            imported.transcript[1].raw["message"]["content"][0]["payload"]["item"]["encrypted_content"],
            "opaque-import-encrypted-fixture"
        );
        assert_eq!(
            fs::read(&source_path).expect("read source after import"),
            source.as_bytes()
        );
    }

    #[test]
    fn import_corrupted_or_unprovenanced_responses_reasoning_fails_closed() {
        let root = tempfile::tempdir().expect("isolated JSONL failure root");

        let corrupted_path = root.path().join("corrupted-responses.jsonl");
        let corrupted_source = format!(
            "{}\n{}\n",
            json!({
                "type": "user",
                "uuid": "u-corrupt",
                "sessionId": "responses-corrupt",
                "timestamp": "2026-01-01T00:00:00.000Z",
                "codenessApiFormat": "openai_responses",
                "message": {"role": "user", "content": [{"type": "text", "text": "synthetic prompt"}]},
            }),
            json!({
                "type": "assistant",
                "uuid": "a-corrupt",
                "parentUuid": "u-corrupt",
                "sessionId": "responses-corrupt",
                "timestamp": "2026-01-01T00:00:01.000Z",
                "codenessApiFormat": "openai_responses",
                "message": {
                    "role": "assistant",
                    "content": [
                        {"type": "codeness_responses_reasoning", "payload": {"item": "not-an-object"}},
                        {"type": "text", "text": "synthetic answer"}
                    ],
                },
            }),
        );
        fs::write(&corrupted_path, corrupted_source.as_bytes())
            .expect("write corrupted synthetic JSONL");
        let corrupted = import(&corrupted_path, Some("responses-corrupt"))
            .expect("import should retain unusable reasoning sentinel");
        let corrupted_item = match &corrupted.rich_history[1].content[0] {
            ContentBlock::ResponsesReasoning(item) => item,
            other => panic!("expected unusable Responses reasoning sentinel, got {other:?}"),
        };
        assert!(corrupted_item.replay_value().is_err());
        assert!(corrupted_item.check_source(&fixture_source()).is_err());
        assert!(
            validate_history(
                &corrupted.rich_history,
                ProviderKind::OpenAiResponses,
                Some(&fixture_source()),
            )
            .is_err()
        );

        let missing_format_path = root.path().join("missing-format-responses.jsonl");
        let missing_format_source = format!(
            "{}\n{}\n",
            json!({
                "type": "user",
                "uuid": "u-missing-format",
                "sessionId": "responses-missing-format",
                "timestamp": "2026-01-01T00:00:00.000Z",
                "message": {"role": "user", "content": [{"type": "text", "text": "synthetic prompt"}]},
            }),
            json!({
                "type": "assistant",
                "uuid": "a-missing-format",
                "parentUuid": "u-missing-format",
                "sessionId": "responses-missing-format",
                "timestamp": "2026-01-01T00:00:01.000Z",
                "message": {
                    "role": "assistant",
                    "content": [
                        fixture_item().storage_value(),
                        {"type": "text", "text": "synthetic answer"}
                    ],
                },
            }),
        );
        fs::write(&missing_format_path, missing_format_source.as_bytes())
            .expect("write unprovenanced synthetic JSONL");
        let unprovenanced = import(&missing_format_path, Some("responses-missing-format"))
            .expect("import unprovenanced synthetic JSONL");
        assert_eq!(unprovenanced.metadata.rich_provider, None);
        assert!(
            unprovenanced
                .replay_history_for_provider(ApiFormat::OpenaiResponses)
                .is_err()
        );
    }

    #[test]
    fn native_mirror_rebuilds_only_the_current_tool_continuation() -> Result<()> {
        use crate::tools::{ToolCall, ToolResult};

        let root = tempfile::tempdir()?;
        let mut session = Session::new(None);
        session.metadata.cwd = Some(root.path().to_string_lossy().into_owned());
        session.metadata.rich_provider = Some(ApiFormat::Openai);
        session.messages = vec![
            Message::user("start"),
            Message::assistant("前缀前缀尾部".into()),
        ];
        let assistant = |text: &str, is_meta| RichMessage {
            role: "assistant".into(),
            content: vec![ContentBlock::Text(text.into())],
            is_meta,
        };
        session.rich_history.push(RichMessage::user("start"));
        for (id, fragment, marked) in [
            ("ordinary", "description", None),
            ("draft", "withheld", Some(true)),
            ("first", "前缀", Some(true)),
            ("second", "前缀", Some(true)),
        ] {
            let mut call = assistant(fragment, marked);
            call.content.push(ContentBlock::ToolUse(ToolCall {
                id: id.into(),
                name: "Read".into(),
                input: json!({}),
            }));
            session.rich_history.push(call);
            session.rich_history.push(RichMessage::tool_results([
                ToolResult::success(id, "ok"),
            ]));
            if id == "draft" {
                session.rich_history.push(assistant("draft", Some(true)));
                session.rich_history.push(RichMessage::meta_user(
                    crate::session::VERIFICATION_REMINDER,
                ));
            }
        }
        session.rich_history.push(assistant("尾部", None));
        let mirror = write_legacy_transcript_with_outcome(root.path(), &session)?;
        let mut loaded = import(&mirror.path, Some(&session.id))?;
        for _ in 0..2 {
            loaded.prepare_for_resume();
            assert_eq!(json!(loaded.messages), json!(session.messages));
            assert_eq!(loaded.rich_history, session.rich_history);
            assert!(crate::tool_pairing::is_tool_result_pairing_valid(
                &loaded.rich_history
            ));
        }
        Ok(())
    }

    #[test]
    fn legacy_mirror_write_append_import_and_public_redaction_roundtrip() {
        let root = tempfile::tempdir().expect("isolated mirror roundtrip root");
        let legacy_home = root.path().join("legacy");
        let first_item =
            fixture_item_with_id("rs_turn_one", "opaque-turn-one-secret", "turn one summary");
        let second_item =
            fixture_item_with_id("rs_turn_two", "opaque-turn-two-secret", "turn two summary");

        let mut session = Session::new(Some("synthetic mirror roundtrip".to_owned()));
        session.id = "responses-mirror-roundtrip".to_owned();
        session.metadata.cwd = Some(root.path().to_string_lossy().into_owned());
        session.metadata.rich_provider = Some(ApiFormat::OpenaiResponses);
        session.messages = vec![
            Message::user("first prompt"),
            Message::assistant("first answer".to_owned()),
        ];
        session.rich_history = vec![
            RichMessage::user("first prompt"),
            RichMessage {
                role: "assistant".to_owned(),
                content: vec![
                    ContentBlock::ResponsesReasoning(first_item),
                    ContentBlock::Text("first answer".to_owned()),
                ],
                is_meta: None,
            },
        ];

        let first_write = write_legacy_transcript_with_outcome(&legacy_home, &session)
            .expect("write initial Responses legacy mirror");
        assert!(!first_write.appended);
        session.metadata.legacy_mirror_lines = Some(first_write.line_count);
        session.metadata.legacy_mirror_last_uuid = first_write.last_uuid.clone();
        session.metadata.legacy_mirror_source_messages = Some(first_write.source_messages);
        session.metadata.legacy_mirror_sha256 = Some(first_write.content_sha256.clone());

        session.messages.push(Message::user("second prompt"));
        session
            .messages
            .push(Message::assistant("second answer".to_owned()));
        session
            .rich_history
            .push(RichMessage::user("second prompt"));
        session.rich_history.push(RichMessage {
            role: "assistant".to_owned(),
            content: vec![
                ContentBlock::ResponsesReasoning(second_item),
                ContentBlock::Text("second answer".to_owned()),
            ],
            is_meta: None,
        });

        let second_write = write_legacy_transcript_with_outcome(&legacy_home, &session)
            .expect("append second Responses turn to legacy mirror");
        assert!(second_write.appended);

        let raw_mirror = fs::read_to_string(&second_write.path).expect("read mirror file");
        assert!(raw_mirror.contains("opaque-turn-one-secret"));
        assert!(raw_mirror.contains("opaque-turn-two-secret"));
        for line in raw_mirror.lines() {
            let public_line =
                public_jsonl_line(line.as_bytes()).expect("public projection of mirror line");
            let public_text = String::from_utf8(public_line).expect("projected UTF-8");
            assert!(!public_text.contains("opaque-turn-one-secret"));
            assert!(!public_text.contains("opaque-turn-two-secret"));
            assert!(!public_text.contains("codeness_responses_reasoning"));
            assert!(!public_text.contains("endpoint_sha256"));
        }

        let imported = import(&second_write.path, Some(&session.id))
            .expect("import appended Responses mirror");
        let replayed = imported
            .replay_history_for_provider(ApiFormat::OpenaiResponses)
            .expect("replay imported appended Responses mirror");
        let validated = validate_history(
            &replayed,
            ProviderKind::OpenAiResponses,
            Some(&fixture_source()),
        )
        .expect("validate imported appended Responses reasoning");
        assert_eq!(validated.len(), 2);
        assert_eq!(validated[0]["id"], "rs_turn_one");
        assert_eq!(validated[0]["encrypted_content"], "opaque-turn-one-secret");
        assert_eq!(validated[1]["id"], "rs_turn_two");
        assert_eq!(validated[1]["encrypted_content"], "opaque-turn-two-secret");
    }

    #[test]
    fn import_reasoning_only_assistant_turn_stays_aligned_for_responses_replay() {
        let root = tempfile::tempdir().expect("isolated reasoning-only import root");
        let source_path = root.path().join("reasoning-only-responses.jsonl");
        let session_id = "responses-reasoning-only";
        let source = format!(
            "{}\n{}\n{}\n",
            json!({
                "type": "user",
                "uuid": "u-only",
                "sessionId": session_id,
                "timestamp": "2026-01-01T00:00:00.000Z",
                "codenessApiFormat": "openai_responses",
                "message": {"role": "user", "content": [{"type": "text", "text": "synthetic prompt"}]},
            }),
            json!({
                "type": "assistant",
                "uuid": "a-reasoning-only",
                "parentUuid": "u-only",
                "sessionId": session_id,
                "timestamp": "2026-01-01T00:00:01.000Z",
                "codenessApiFormat": "openai_responses",
                "message": {
                    "role": "assistant",
                    "content": [fixture_item().storage_value()],
                },
            }),
            json!({
                "type": "assistant",
                "uuid": "a-final",
                "parentUuid": "a-reasoning-only",
                "sessionId": session_id,
                "timestamp": "2026-01-01T00:00:02.000Z",
                "codenessApiFormat": "openai_responses",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "synthetic final answer"}],
                },
            }),
        );
        fs::write(&source_path, source.as_bytes()).expect("write reasoning-only synthetic JSONL");

        let imported =
            import(&source_path, Some(session_id)).expect("import reasoning-only synthetic JSONL");
        assert_eq!(imported.messages.len(), 2);
        assert_eq!(imported.rich_history.len(), 3);
        let replayed = imported
            .replay_history_for_provider(ApiFormat::OpenaiResponses)
            .expect("reasoning-only assistant turn should stay aligned for replay");
        assert_eq!(replayed.len(), 3);
        assert!(matches!(
            replayed[1].content[0],
            ContentBlock::ResponsesReasoning(_)
        ));
    }
}
