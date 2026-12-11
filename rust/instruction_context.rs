//! Typed instruction attachments remain distinct in saved history. Only the
//! provider-bound copy uses the legacy user-message merge/smoosh rules.
use anyhow::{Result, bail};

use crate::agents::{InstructionRead, InstructionsLoaded};
use crate::api::{ContentBlock, RichMessage};
use std::path::{Path, PathBuf};

/// Hard ceiling for one instruction attachment. Memory files are guidance
/// snippets; a larger file is rejected rather than copied into every request.
pub const MAX_INSTRUCTION_ATTACHMENT_BYTES: usize = crate::agents::MAX_MEMORY_FILE_BYTES;

pub fn reminder(path: &str, content: &str) -> String {
    let truncated = content.len() > MAX_INSTRUCTION_ATTACHMENT_BYTES;
    let content = if truncated {
        let end = floor_char_boundary(content, MAX_INSTRUCTION_ATTACHMENT_BYTES);
        &content[..end]
    } else {
        content
    };
    let suffix = if truncated {
        "\n\n[instruction truncated: file exceeds 1 MiB]"
    } else {
        ""
    };
    format!("<system-reminder>\nContents of {path}:\n\n{content}{suffix}\n</system-reminder>")
}

fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

/// Session settings a lazy load needs, resolved once per context load.
///
/// Deliberately narrow: `load_lazy_instructions` reads only `paths.cwd`, the
/// managed/user rules dirs, `options.additional_directories` and
/// `options.exclude_patterns`, so this carries exactly those and no more. The
/// eager loader's other knobs (`include_external`, `discover_standard`,
/// `walk_ancestors`) have no effect on a per-target conditional scan and are
/// not faked here.
pub struct LazySettings {
    pub paths: crate::config::SettingsPaths,
    /// `enabled_setting_sources()` — a `--setting-sources user` run must load
    /// user rules and skip project ones, which is what the loader's per-phase
    /// gate does with this list.
    pub enabled: Vec<crate::config::SettingSource>,
    pub options: crate::agents::MemoryLoadOptions,
}

impl LazySettings {
    /// Resolve the lazy settings for a session already rooted in `paths`.
    ///
    /// The caller passes the `SettingsPaths` it used for the eager context
    /// load, because `paths.cwd` is the workspace the target paths resolve
    /// against and a child host has its own. `claudeMdExcludes` is re-read
    /// here from the merged settings — the same key `ConversationContext::load`
    /// uses — so an exclusion cannot be honoured eagerly and ignored lazily.
    /// `CLAUDE_CODE_DISABLE_CLAUDE_MDS` and the `--bare` shape suppress the
    /// eager load outright, and `None` says so here too rather than loading
    /// nothing per target.
    pub fn resolve(
        paths: &crate::config::SettingsPaths,
        add_dir: &[PathBuf],
        bare: bool,
    ) -> Result<Option<Self>> {
        use crate::config;
        // Same suppression rule the eager load applies. `ConversationContext::load`
        // treats `CLAUDE_CODE_SIMPLE` exactly like `--bare`, so the lazy path
        // must too; without that a simple run keeps injecting cwd/user rules
        // after the first Read even though the eager load sent none.
        let bare = bare || config::env_truthy("CLAUDE_CODE_SIMPLE");
        // A bare run has no instructions at all unless the additional-directories
        // env opted specific roots in. `--add-dir` alone is not enough: the eager
        // loader leaves `additional_directories` empty in that case and loads
        // nothing, so gating on the raw `add_dir` length here resurrected rules
        // the eager load had already suppressed.
        let additional_directories =
            if config::env_truthy("CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD") {
                add_dir.to_vec()
            } else {
                Vec::new()
            };
        if suppress_instruction_load(
            config::env_truthy("CLAUDE_CODE_DISABLE_CLAUDE_MDS"),
            bare,
            &additional_directories,
        ) {
            return Ok(None);
        }
        let enabled = config::enabled_setting_sources();
        let policy = config::local_policy_sources(paths);
        let merged = config::load_settings_with_errors(paths, &enabled, &policy, None).settings;
        let exclude_patterns: Vec<String> = merged["claudeMdExcludes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .map(str::to_owned)
            .collect();
        // `load_lazy_instructions` validates these itself and fails loudly on a
        // pattern the glob dependency cannot represent, so no second
        // validator is introduced here.
        Ok(Some(Self {
            paths: paths.clone(),
            enabled,
            options: crate::agents::MemoryLoadOptions {
                additional_directories,
                exclude_patterns,
                ..Default::default()
            },
        }))
    }

    /// Resolve the lazy settings for a session whose file tools resolve paths
    /// against `workspace_root`.
    ///
    /// `workspace_root` MUST be a [`crate::tools::Workspace`] root, which
    /// `Workspace::new` canonicalizes on the way in. That is the whole point of
    /// this entry point rather than a second `paths.cwd.canonicalize()` at each
    /// call site: `Read` records the canonical target it opened, and
    /// [`crate::agents::load_lazy_instructions`] prefix-gates that target against
    /// `paths.cwd`, so the two values have to agree *as written*. Independent
    /// canonicalizations do not guarantee it (`\\?\` verbatim forms, and a short
    /// 8.3 spelling that survives one path and not the other), and every
    /// disagreement is silent — the drain injects nothing and reports nothing.
    ///
    /// `base` is whatever the session's eager load used, so an exclusion written
    /// in a `--settings` file cannot be honoured eagerly and ignored lazily.
    pub fn resolve_for_workspace(
        base: &crate::config::SettingsPaths,
        workspace_root: &Path,
        add_dir: &[PathBuf],
        bare: bool,
    ) -> Result<Option<Self>> {
        let mut paths = base.clone();
        paths.cwd = workspace_root.to_path_buf();
        Self::resolve(&paths, add_dir, bare)
    }
}

/// The eager load's suppression predicate, shared with the lazy path so a
/// `Read` can never resurrect instructions the session already turned off.
/// `--bare`/`CLAUDE_CODE_SIMPLE` suppresses everything except roots the
/// `CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD` opt-in accepted.
fn suppress_instruction_load(
    disable_claude_mds: bool,
    bare: bool,
    additional_directories: &[PathBuf],
) -> bool {
    disable_claude_mds || (bare && additional_directories.is_empty())
}

/// What one post-tool batch of lazy instruction loads produced.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct LazyBatch {
    /// The files actually injected, in legacy load order. The caller appends
    /// them *after* the whole tool-result batch: `getAttachments` runs after
    /// tool execution, so a reminder must never precede a result in the same
    /// turn.
    pub reads: Vec<InstructionRead>,
    /// `InstructionsLoaded` audit events, one per entry in `reads`, same order.
    /// Only a file that is really injected is an event — merely matching a rule
    /// is not a load.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub loaded: Vec<InstructionsLoaded>,
    /// The Read that triggered each entry, same order and same length.
    pub triggers: Vec<PathBuf>,
}

impl LazyBatch {
    pub fn is_empty(&self) -> bool {
        self.reads.is_empty()
    }

    /// Render the batch to the typed blocks a `RichMessage` carries. Kept
    /// separate from discovery so the caller can persist the logical
    /// attachment and still own where in the message it goes.
    pub fn blocks(&self) -> Vec<ContentBlock> {
        self.reads
            .iter()
            .map(|read| ContentBlock::InstructionAttachment {
                path: read.file.path.to_string_lossy().into_owned(),
                content: read.file.content.clone(),
            })
            .collect()
    }
}

/// Drive one post-tool batch of lazy (Read-triggered) instruction loads.
///
/// This is the production counterpart of the two halves the loader and the
/// workspace already provide: [`crate::agents::load_lazy_instructions`] can
/// discover what a Read should pull in, and `Workspace` can remember which
/// files a batch read, but neither reached the other. Without this driver the
/// typed [`ContentBlock::InstructionAttachment`] had no producer at all, so
/// conditional instructions only ever existed in unit tests of the parts.
///
/// * `targets` — absolute paths the batch's successful `Read` calls recorded,
///   in insertion order (see `Workspace::drain_instruction_read_targets`).
/// * `claim` — legacy's check-then-record pair (`attachments.ts:1720-1748`) in
///   one step: return `false` for a file the session already injected, and
///   otherwise record it *and* cache its RAW bytes with the partial-view flag.
///   Returning `true` is what puts the file in the batch. A single closure
///   rather than a separate predicate keeps the check and the record atomic,
///   which is also what stops a rule matching two targets in one batch from
///   being injected twice.
pub fn load_batch(
    targets: &[PathBuf],
    load: &dyn Fn(&Path) -> Result<Vec<InstructionRead>>,
    claim: &mut dyn FnMut(&InstructionRead) -> bool,
) -> Result<LazyBatch> {
    let mut reads = Vec::new();
    let mut loaded = Vec::new();
    let mut triggers = Vec::new();
    for target in targets {
        for read in load(target)? {
            let file = &read.file;
            if file.content.len() > MAX_INSTRUCTION_ATTACHMENT_BYTES
                || read.raw_content.len() > MAX_INSTRUCTION_ATTACHMENT_BYTES
            {
                bail!(
                    "instruction file {} exceeds the {} MiB limit",
                    file.path.display(),
                    MAX_INSTRUCTION_ATTACHMENT_BYTES / (1024 * 1024)
                );
            }
            if !claim(&read) {
                continue;
            }
            loaded.push(InstructionsLoaded::attachment(&read.file, Some(target)));
            triggers.push(target.clone());
            reads.push(read);
        }
    }
    Ok(LazyBatch {
        reads,
        loaded,
        triggers,
    })
}

/// Run a whole batch against resolved session settings.
pub fn load_session_batch(
    settings: &LazySettings,
    targets: &[PathBuf],
    cancelled: &dyn Fn() -> bool,
    claim: &mut dyn FnMut(&InstructionRead) -> bool,
) -> Result<LazyBatch> {
    load_batch(
        targets,
        &|target| {
            crate::agents::load_lazy_instructions(
                &settings.paths,
                &settings.enabled,
                &settings.options,
                target,
                cancelled,
            )
        },
        claim,
    )
}

/// Compare two paths the way the loader's own dedup keys do: case-insensitively
/// on Windows (the case the fixtures exercise) and verbatim elsewhere, after
/// dropping any `\\?\` verbatim prefix.
pub fn same_file(a: &Path, b: &Path) -> bool {
    let key = |path: &Path| {
        let text = path.to_string_lossy().replace('\\', "/");
        let text = text.strip_prefix("//?/").map(str::to_owned).unwrap_or(text);
        if cfg!(windows) {
            text.to_ascii_lowercase()
        } else {
            text
        }
    };
    if key(a) == key(b) {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => key(&a) == key(&b),
        _ => false,
    }
}

/// Keep loaded instructions authoritative after summarizing their original turn.
/// The workspace remembers that these paths were loaded, so dropping their
/// typed blocks would also prevent a later Read from loading them again.
/// Only newer retained history can supersede a removed snapshot.
pub fn compaction_attachments(
    removed: &[RichMessage],
    newer_retained: &[RichMessage],
) -> Vec<ContentBlock> {
    let mut latest = std::collections::BTreeMap::new();
    for (index, block) in removed
        .iter()
        .flat_map(|message| &message.content)
        .enumerate()
    {
        if let ContentBlock::InstructionAttachment { path, .. } = block {
            latest.insert(
                crate::agents::lazy_path_key(Path::new(path)),
                (index, block),
            );
        }
    }
    for block in newer_retained.iter().flat_map(|message| &message.content) {
        if let ContentBlock::InstructionAttachment { path, .. } = block {
            latest.remove(&crate::agents::lazy_path_key(Path::new(path)));
        }
    }
    let mut ordered: Vec<_> = latest.into_values().collect();
    ordered.sort_unstable_by_key(|(index, _)| *index);
    ordered
        .into_iter()
        .map(|(_, block)| block.clone())
        .collect()
}






































































































 

/// Drain this batch's Read targets from `workspace` and load what they trigger.
///
/// The whole call site for a turn loop: take the targets the successful `Read`
/// handlers recorded, discover the conditional instructions they match, and
/// fold each injected file back into the same workspace so a later `Edit` sees
/// it as a *partial view* rather than as a read the model performed.
///
/// Returns the typed blocks to append **after** the tool-result batch and the
/// audit events to emit. `Ok(None)` means the session suppresses instructions
/// entirely (`--bare`, `CLAUDE_CODE_DISABLE_CLAUDE_MDS`) or nothing matched, so
/// a caller treats both the same way and nothing is appended.
pub fn load_workspace_batch(
    settings: Option<&LazySettings>,
    workspace: &mut crate::tools::Workspace,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<LazyBatch>> {
    let targets = workspace.drain_instruction_read_targets();
    if targets.is_empty() {
        return Ok(None);
    }
    let Some(settings) = settings else {
        // The targets are consumed either way: leaving them queued would make
        // a suppressed session re-try the same load on the next turn.
        return Ok(None);
    };
    let batch = load_session_batch(settings, &targets, cancelled, &mut |read| {
        if workspace.instruction_already_loaded(&read.file.path) {
            return false;
        }
        // Cache the RAW bytes with the partial-view flag, exactly as legacy's
        // `memoryFilesToAttachments` does, before claiming the path.
        workspace.record_instruction_attachment(
            read.file.path.clone(),
            read.raw_content.clone(),
            read.partial_view,
        );
        workspace.mark_instruction_loaded(read.file.path.clone());
        true
    })?;
    if batch.is_empty() {
        return Ok(None);
    }
    Ok(Some(batch))
}
fn append_reminder(blocks: &mut Vec<ContentBlock>, text: String) {
    if let Some(ContentBlock::ToolResult(result)) = blocks.last_mut() {
        // Structured results send content_blocks instead of the text summary.
        // Keep the reminder on both surfaces without flattening media blocks.
        if let Some(content) = &mut result.content_blocks {
            content.push(serde_json::json!({
                "type": "text",
                "text": crate::attachments::js_trim(&text),
            }));
        }
        result.content = [
            crate::attachments::js_trim(&result.content),
            crate::attachments::js_trim(&text),
        ]
        .into_iter()
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    } else {
        blocks.push(ContentBlock::Text(text));
    }
}

pub fn request_history(history: &[RichMessage]) -> Result<Vec<RichMessage>> {
    let mut result: Vec<RichMessage> = Vec::with_capacity(history.len());
    for message in history {
        let has_attachments = message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::InstructionAttachment { .. }));
        if !has_attachments {
            let mut normalized = message.clone();
            if normalized.role == "user"
                && normalized.content.iter().any(|block| matches!(block, ContentBlock::ToolReferences { .. }))
                && !normalized.content.iter().any(|block| matches!(block, ContentBlock::Text(text) if text.starts_with("Tool loaded.")))
            {
                normalized.content.push(ContentBlock::Text("Tool loaded.".into()));
            }
            result.push(normalized);
            continue;
        }
        if message.role != "user" {
            bail!("instruction attachments require a user message");
        }
        let attachment_only = message
            .content
            .iter()
            .all(|block| matches!(block, ContentBlock::InstructionAttachment { .. }));
        let merge_previous = attachment_only
            && result
                .last()
                .is_some_and(|previous| previous.role == "user");
        if !merge_previous {
            // Legacy's `case 'attachment'` (`messages.ts:2279-2289`) merges the
            // attachment's message into the previous user turn when there is
            // one, and otherwise pushes that message as its own turn. For the
            // `nested_memory` attachment this block stands for
            // (`:3705-3712`) that message is
            // `createUserMessage({ content: "Contents of …", isMeta: true })`,
            // so a turn CREATED from an instructions-only message is meta.
            //
            // A message carrying instructions *plus* real blocks is a different
            // case: it is the caller's own turn (tool results, human text) and
            // legacy would merge the attachment INTO it, keeping that turn's
            // own flag (`mergeUserMessagesAndToolResults` spreads `...a`,
            // `messages.ts:2372-2383`). So it keeps `message.is_meta`.
            //
            // The merge branch below sets nothing, which is the same rule: a
            // human turn that received an instruction sibling stays non-meta,
            // and a meta turn that received one stays meta.
            result.push(RichMessage {
                role: "user".into(),
                content: Vec::new(),
                is_meta: if attachment_only {
                    Some(true)
                } else {
                    message.is_meta
                },
            });
        }
        let target = &mut result
            .last_mut()
            .expect("a user target was created")
            .content;
        // Legacy emits `TOOL_REFERENCE_TURN_BOUNDARY` ("Tool loaded.") for any
        // user content carrying a tool_reference (`messages.ts:2159-2184`),
        // independently of whether the same message also carries an
        // instruction sibling. With both present the boundary sits between the
        // last result and the reminder, so it has to be injected here too —
        // the no-attachment branch above cannot reach a message that has one.
        // Idempotent the same way that branch is: a resumed history already
        // carrying the boundary must not gain a second copy.
        let carries_boundary = |blocks: &[ContentBlock]| {
            blocks.iter().any(|block| {
                matches!(block, ContentBlock::Text(text) if text.starts_with("Tool loaded."))
            })
        };
        let mut boundary_pending = message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolReferences { .. }))
            && !carries_boundary(&message.content)
            && !carries_boundary(target);
        for block in &message.content {
            match block {
                ContentBlock::InstructionAttachment { path, content } => {
                    if path.is_empty() {
                        bail!("instruction attachment requires a file path");
                    }
                    if boundary_pending {
                        target.push(ContentBlock::Text("Tool loaded.".into()));
                        boundary_pending = false;
                    }
                    append_reminder(target, reminder(path, content));
                }
                block => target.push(block.clone()),
            }
        }
    }
    Ok(result)
}












































































































































































































































































































































































































































































































































































 
