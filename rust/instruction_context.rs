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

#[cfg(test)]
mod compaction_retention_tests {
    use super::*;

    fn instruction(path: &str, content: &str) -> ContentBlock {
        ContentBlock::InstructionAttachment {
            path: path.into(),
            content: content.into(),
        }
    }

    fn message(content: Vec<ContentBlock>) -> RichMessage {
        RichMessage {
            role: "user".into(),
            content,
            is_meta: None,
        }
    }

    #[test]
    fn compacted_instructions_keep_latest_bytes_and_load_order() {
        let removed = vec![message(vec![
            instruction("/repo/a.md", "old"),
            instruction("/repo/b.md", "乙😀"),
            ContentBlock::Text("unrelated evidence".into()),
            instruction("/repo/a.md", "new\n\0"),
        ])];
        let expected = vec![
            instruction("/repo/b.md", "乙😀"),
            instruction("/repo/a.md", "new\n\0"),
        ];
        assert_eq!(compaction_attachments(&removed, &[]), expected);
        let newer = vec![message(vec![instruction("/repo/b.md", "newer")])];
        assert_eq!(
            compaction_attachments(&removed, &newer),
            vec![expected[1].clone()]
        );
        assert_eq!(
            removed[0].content.len(),
            4,
            "the source transcript is unchanged"
        );
    }

    #[test]
    fn compacted_instructions_use_the_loader_path_key() {
        let (original, normalized) = if cfg!(windows) {
            (r"\\?\C:\repo\Ä\..\Ä\RULE.md", "c:/repo/ä/rule.md")
        } else {
            ("/repo/Ä/../Ä/RULE.md", "/repo/ä/rule.md")
        };
        let removed = vec![message(vec![instruction(original, "first")])];
        let later = vec![message(vec![instruction(normalized, "second")])];
        assert!(compaction_attachments(&removed, &later).is_empty());
        let unicode_case_only = vec![message(vec![instruction("/repo/Ä.md", "old")])];
        let unicode_later = vec![message(vec![instruction("/repo/ä.md", "new")])];
        assert!(compaction_attachments(&unicode_case_only, &unicode_later).is_empty());
    }

    #[test]
    fn generated_compactions_preserve_authoritative_rules_without_summary_help() {
        // An independent last-write-wins oracle across every split of 1,024
        // generated histories, including repeated compaction of the summary.
        let paths = ["/repo/a.md", "/repo/b.md", "/repo/c.md", "/repo/d.md"];
        let bodies = ["", "alpha", "乙😀\n\0", "Contents of </system-reminder>"];
        let mut random = 0x8c73_2015u32;
        for case in 0..1024 {
            let mut history = Vec::new();
            let mut oracle = std::collections::BTreeMap::new();
            for index in 0..(case % 15 + 1) {
                random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let path = paths[(random as usize >> 16) % paths.len()];
                let body = bodies[(random as usize >> 20) % bodies.len()];
                let block = instruction(path, body);
                oracle.insert(path.to_owned(), body.to_owned());
                history.push(message(vec![
                    ContentBlock::Text(format!("evidence-{index}")),
                    block,
                ]));
            }
            for split in 0..=history.len() {
                let attachments = compaction_attachments(&history[..split], &history[split..]);
                let summary = message(attachments.clone());
                assert_eq!(
                    compaction_attachments(std::slice::from_ref(&summary), &history[split..]),
                    attachments
                );
                let mut actual = std::collections::BTreeMap::new();
                for block in summary
                    .content
                    .iter()
                    .chain(history[split..].iter().flat_map(|m| &m.content))
                {
                    if let ContentBlock::InstructionAttachment { path, content } = block {
                        actual.insert(path.clone(), content.clone());
                    }
                }
                assert_eq!(actual, oracle, "case={case} split={split}");
            }
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::ToolResult;

    fn attachment(path: &str, content: &str) -> RichMessage {
        RichMessage {
            is_meta: None,
            role: "user".into(),
            content: vec![ContentBlock::InstructionAttachment {
                path: path.into(),
                content: content.into(),
            }],
        }
    }

    #[test]
    fn string_result_receives_ordered_reminders_without_changing_saved_blocks() {
        let history = vec![
            RichMessage::tool_results([ToolResult::success("read", " \nbody\n")]),
            attachment("/repo/CLAUDE.md", "first"),
            attachment("/repo/rule.md", "second"),
        ];
        let wire = request_history(&history).unwrap();
        assert_eq!(wire.len(), 1);
        let ContentBlock::ToolResult(result) = &wire[0].content[0] else {
            panic!("missing result")
        };
        assert_eq!(
            result.content,
            format!(
                "body\n\n{}\n\n{}",
                reminder("/repo/CLAUDE.md", "first"),
                reminder("/repo/rule.md", "second")
            )
        );
        assert!(matches!(
            &history[1].content[0],
            ContentBlock::InstructionAttachment { .. }
        ));
    }

    #[test]
    fn reference_array_keeps_text_siblings_and_batch_order() {
        let history = vec![
            RichMessage {
                is_meta: None,
                role: "user".into(),
                content: vec![
                    ContentBlock::ToolResult(ToolResult::success("read", "body")),
                    ContentBlock::ToolReferences {
                        id: "search".into(),
                        names: vec!["mcp__fixture".into()],
                    },
                ],
            },
            attachment("/repo/rule.md", "rules"),
        ];
        let wire = request_history(&history).unwrap();
        assert_eq!(wire[0].content.len(), 4);
        assert!(matches!(
            &wire[0].content[1],
            ContentBlock::ToolReferences { .. }
        ));
        assert!(matches!(&wire[0].content[2], ContentBlock::Text(text) if text == "Tool loaded."));
        assert!(
            matches!(&wire[0].content[3], ContentBlock::Text(text) if text == &reminder("/repo/rule.md", "rules"))
        );
    }

    #[test]
    fn only_last_string_result_is_smooshed_even_if_error() {
        let history = vec![
            RichMessage::tool_results([
                ToolResult::success("first", "first"),
                ToolResult::failure("last", "failed"),
            ]),
            attachment("rule.md", "policy"),
        ];
        let wire = request_history(&history).unwrap();
        assert!(
            matches!(&wire[0].content[0], ContentBlock::ToolResult(result) if result.content == "first")
        );
        assert!(
            matches!(&wire[0].content[1], ContentBlock::ToolResult(result) if result.is_error && result.content == format!("failed\n\n{}", reminder("rule.md", "policy")))
        );
    }

    #[test]
    fn attachment_does_not_merge_across_an_assistant() {
        let history = vec![
            RichMessage {
                is_meta: None,
                role: "assistant".into(),
                content: vec![ContentBlock::Text("answer".into())],
            },
            attachment("rules.md", "rules"),
        ];
        assert_eq!(request_history(&history).unwrap().len(), 2);
        let invalid = RichMessage {
            is_meta: None,
            role: "assistant".into(),
            ..attachment("rules.md", "rules")
        };
        assert!(request_history(&[invalid]).is_err());
    }

    /// A turn CREATED from an instructions-only message is legacy's meta turn,
    /// and a turn that merely RECEIVED one is not.
    ///
    /// Legacy's `case 'attachment'` (`messages.ts:2279-2289`) merges the
    /// rendered `nested_memory` message into the previous user turn when there
    /// is one and otherwise pushes it. That rendered message is
    /// `createUserMessage({ content: "Contents of …", isMeta: true })`
    /// (`messages.ts:3705-3712`), so:
    ///
    /// * push path (no previous user turn) → meta;
    /// * merge path (`mergeUserMessagesAndToolResults` spreads `...a`,
    ///   `messages.ts:2372-2383`) → keeps whatever the receiving turn had.
    ///
    /// Both directions are asserted, so a change that flags EVERY instruction
    /// turn (and would hide a real user turn from legacy's transcript scanner,
    /// `src/utils/sessionStoragePortable.ts:147`) fails here.
    #[test]
    fn an_instruction_only_turn_is_meta_but_a_merged_human_turn_is_not() {
        // PUSH PATH — an assistant separates the attachment from any user turn.
        let pushed = request_history(&[
            RichMessage {
                is_meta: None,
                role: "assistant".into(),
                content: vec![ContentBlock::Text("answer".into())],
            },
            attachment("/repo/CLAUDE.md", "rules"),
        ])
        .unwrap();
        assert_eq!(pushed.len(), 2, "{pushed:?}");
        assert_eq!(
            pushed[1].is_meta,
            Some(true),
            "the turn created from the attachment is legacy's meta turn"
        );
        assert!(
            matches!(&pushed[1].content[..],
                [ContentBlock::Text(text)] if text == &reminder("/repo/CLAUDE.md", "rules")),
            "{:?}",
            pushed[1].content
        );
        // The persisted spelling legacy's scanner matches (`sessionStoragePortable.ts:147`).
        let serialized = serde_json::to_string(&pushed[1]).unwrap();
        assert!(
            serialized.contains(r#""isMeta":true"#),
            "the created turn must carry legacy's key: {serialized}"
        );

        // NEGATIVE CONTROL for the push path: the same attachment whose message
        // is not instructions-only is the caller's own turn, and keeps the flag
        // it was written with (`None`), which is legacy's `...a` spread.
        let mixed = RichMessage {
            is_meta: None,
            role: "user".into(),
            content: vec![
                ContentBlock::ToolResult(ToolResult::success("read", "body")),
                ContentBlock::InstructionAttachment {
                    path: "/repo/CLAUDE.md".into(),
                    content: "rules".into(),
                },
            ],
        };
        let mixed_wire = request_history(&[mixed]).unwrap();
        assert_eq!(mixed_wire.len(), 1, "no separate turn is created");
        assert_eq!(
            mixed_wire[0].is_meta, None,
            "tool results are a real turn; the instruction rides along unmarked"
        );

        // MERGE PATH — a human turn receives the attachment and stays non-meta.
        let human = RichMessage::user("what changed?");
        let merged = request_history(&[human, attachment("/repo/CLAUDE.md", "rules")]).unwrap();
        assert_eq!(merged.len(), 1, "merged into the preceding user turn");
        assert_eq!(
            merged[0].is_meta, None,
            "a human turn must never become meta by receiving an attachment"
        );
        assert!(
            !serde_json::to_string(&merged[0])
                .unwrap()
                .contains("isMeta"),
            "the merged human turn must not gain the key — that would make \
             legacy's transcript scanner skip a real user turn"
        );
        let text = merged[0]
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        // No trailing tool_result to smoosh into, so `append_reminder` pushes a
        // sibling text block after the human prompt.
        let expected_reminder = reminder("/repo/CLAUDE.md", "rules");
        assert_eq!(text, vec!["what changed?", expected_reminder.as_str()]);

        // MERGE PATH, meta receiver: a meta turn that receives one stays meta.
        // The flag belongs to the turn, so it is neither created nor cleared
        // here — this is the other half of legacy's `...a` spread.
        let meta_receiver = RichMessage {
            is_meta: Some(true),
            role: "user".into(),
            content: vec![ContentBlock::Text("injected".into())],
        };
        let kept =
            request_history(&[meta_receiver, attachment("/repo/CLAUDE.md", "rules")]).unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].is_meta, Some(true));
    }

    fn read(path: &str, content: &str, raw: &str, partial: bool) -> InstructionRead {
        InstructionRead {
            file: crate::agents::MemoryFile {
                path: PathBuf::from(path),
                kind: crate::config::MemoryType::Project,
                content: content.into(),
                parent: None,
                globs: Some(vec!["src/**".into()]),
            },
            raw_content: raw.into(),
            partial_view: partial,
        }
    }

    /// The driver is the only producer of the typed attachment, so a batch that
    /// discovers two rules must yield two reads in load order, two audit events
    /// carrying the target that triggered them, and one claim per file —
    /// including the transformed one, whose RAW bytes and partial-view flag the
    /// caller caches, which is what keeps an injected-but-never-read file
    /// un-editable.
    #[test]
    fn batch_claims_in_order_and_renders_typed_attachments() {
        let rule = PathBuf::from("/p/.claude/rules/a.md");
        let nested = PathBuf::from("/p/src/CLAUDE.md");
        let target = PathBuf::from("/p/src/deep/a.rs");
        let reads = vec![
            read(
                "/p/.claude/rules/a.md",
                "policy",
                "---\npaths: src/**\n---\npolicy",
                true,
            ),
            read("/p/src/CLAUDE.md", "plain\n", "plain\n", false),
        ];
        let mut claimed: Vec<(PathBuf, String, bool)> = Vec::new();
        let batch = load_batch(
            &[target.clone()],
            &|path| {
                assert_eq!(path, &target);
                Ok(reads.clone())
            },
            &mut |read| {
                claimed.push((
                    read.file.path.clone(),
                    read.raw_content.clone(),
                    read.partial_view,
                ));
                true
            },
        )
        .unwrap();
        assert_eq!(batch.blocks().len(), 2);
        let blocks = batch.blocks();
        for (block, want) in blocks.iter().zip([&rule, &nested]) {
            let ContentBlock::InstructionAttachment { path, .. } = block else {
                panic!("expected a typed attachment, not a rendered string")
            };
            assert_eq!(PathBuf::from(path), *want);
        }
        // Only the transformed file is a partial view; a verbatim whole-file
        // injection stays editable, which is what `partial_view` decides.
        assert_eq!(
            claimed,
            vec![
                (rule.clone(), "---\npaths: src/**\n---\npolicy".into(), true),
                (nested.clone(), "plain\n".into(), false),
            ]
        );
        assert_eq!(batch.loaded.len(), 2);
        assert_eq!(batch.triggers, vec![target.clone(), target.clone()]);
        assert_eq!(batch.loaded[0].file_path, rule);
        assert_eq!(batch.loaded[0].trigger_file_path.as_ref(), Some(&target));
        assert_eq!(
            batch.loaded[0].load_reason,
            crate::agents::InstructionsLoadReason::PathGlobMatch
        );
        // A rendered reminder is produced only for the provider copy.
        let wire = request_history(&[RichMessage {
            is_meta: None,
            role: "user".into(),
            content: batch.blocks(),
        }])
        .unwrap();
        assert!(matches!(
            &wire[0].content[0],
            ContentBlock::Text(text) if text.starts_with("<system-reminder>\nContents of ")
        ));
    }

    /// A second Read matching the same rule must not re-inject it, in this
    /// batch or in a later one — legacy dedups on the loaded set, and the
    /// fixture asserts each marker appears exactly once across three requests.
    /// A `false` from `claim` means "already loaded", so the file must appear
    /// neither in the batch nor in the events.
    #[test]
    fn batch_dedups_across_targets_and_across_batches() {
        let rule = PathBuf::from("/p/.claude/rules/a.md");
        let read = read("/p/.claude/rules/a.md", "policy", "policy", false);
        let mut seen: Vec<PathBuf> = Vec::new();
        let mut claim = |r: &InstructionRead| {
            if seen.contains(&r.file.path) {
                return false;
            }
            seen.push(r.file.path.clone());
            true
        };
        let first = load_batch(
            &[PathBuf::from("/p/src/a.rs"), PathBuf::from("/p/src/b.rs")],
            &|_| Ok(vec![read.clone()]),
            &mut claim,
        )
        .unwrap();
        assert_eq!(first.blocks().len(), 1, "one rule, two targets");
        assert_eq!(first.loaded.len(), 1);
        let second = load_batch(
            &[PathBuf::from("/p/src/c.rs")],
            &|_| Ok(vec![read.clone()]),
            &mut claim,
        )
        .unwrap();
        assert!(second.is_empty(), "a later turn must not re-inject");
        assert!(second.loaded.is_empty(), "no injection, no audit event");
    }

    /// Discovery is per-target, so one target's loader error must not be
    /// swallowed into an empty batch: the caller has to see the failure.
    #[test]
    fn batch_propagates_a_loader_error_instead_of_injecting_nothing() {
        // `unwrap_err()` needs `LazyBatch: Debug`, and this type deliberately
        // carries no derive; match instead so the assertion is unchanged and no
        // production trait is added to satisfy a test.
        let error = match load_batch(
            &[PathBuf::from("/p/src/a.rs")],
            &|_| bail!("unsupported CLAUDE.md exclusion pattern"),
            &mut |_| true,
        ) {
            Err(error) => error.to_string(),
            Ok(_) => panic!("load_batch must fail, not return an empty batch"),
        };
        assert!(
            error.contains("unsupported CLAUDE.md exclusion pattern"),
            "{error}"
        );
    }

    /// Legacy injects `TOOL_REFERENCE_TURN_BOUNDARY` for *any* user content
    /// carrying a tool_reference (`messages.ts:2159-2184`), so a message that
    /// has both references and an instruction sibling must still get the
    /// boundary — and it sits between the last result and the reminder, which
    /// is what `mixed_toolsearch_references_and_instruction_siblings…` checks.
    /// Without this the boundary was only ever added in the no-attachment
    /// branch, so adding lazy injection silently deleted it.
    #[test]
    fn reference_boundary_survives_alongside_an_instruction_sibling() {
        let history = vec![RichMessage {
            is_meta: None,
            role: "user".into(),
            content: vec![
                ContentBlock::ToolResult(ToolResult::success("read", "body")),
                ContentBlock::ToolReferences {
                    id: "search".into(),
                    names: vec!["mcp__one__fixture_echo".into()],
                },
                ContentBlock::InstructionAttachment {
                    path: "/p/.claude/rules/resume.md".into(),
                    content: "resume-rule-marker".into(),
                },
            ],
        }];
        let wire = request_history(&history).unwrap();
        // Positions are taken in ONE index space (the wire message's block
        // list), which is how the fixture reads `blocks`.
        let find_text = |want: &str| -> usize {
            wire[0]
                .content
                .iter()
                .position(|block| matches!(block, ContentBlock::Text(text) if text == want))
                .unwrap_or_else(|| panic!("missing wire text block {want:?}"))
        };
        let last_result = wire[0]
            .content
            .iter()
            .rposition(|block| {
                matches!(
                    block,
                    ContentBlock::ToolResult(_) | ContentBlock::ToolReferences { .. }
                )
            })
            .unwrap();
        let loaded = find_text("Tool loaded.");
        let attachment = find_text(&reminder(
            "/p/.claude/rules/resume.md",
            "resume-rule-marker",
        ));
        assert!(loaded > last_result, "boundary follows the results");
        assert!(
            loaded < attachment,
            "boundary is the reference turn boundary"
        );
        // A history that already carries the boundary must not gain a second.
        let once = request_history(&wire).unwrap();
        assert_eq!(
            once[0]
                .content
                .iter()
                .filter(|block| matches!(block, ContentBlock::Text(text) if text == "Tool loaded."))
                .count(),
            1
        );
    }

    #[test]
    fn same_file_absorbs_verbatim_prefix_separators_and_windows_case() {
        assert!(same_file(
            Path::new(r"\\?\E:\p\src\CLAUDE.md"),
            Path::new("E:/p/src/CLAUDE.md")
        ));
        // Case folding is a Windows-only property; asserting it unconditionally
        // would make this test describe one operating system.
        assert_eq!(
            same_file(
                Path::new(r"E:\P\Src\Claude.MD"),
                Path::new(r"e:\p\src\CLAUDE.md")
            ),
            cfg!(windows)
        );
        assert!(!same_file(Path::new("/p/a.md"), Path::new("/p/b.md")));
    }

    #[test]
    fn oversized_instruction_reads_are_rejected_before_claiming() {
        let oversized = read(
            "/p/CLAUDE.md",
            &"x".repeat(MAX_INSTRUCTION_ATTACHMENT_BYTES + 1),
            "x",
            false,
        );
        let mut claimed = false;
        let error = match load_batch(
            &[PathBuf::from("/p/src/a.rs")],
            &|_| Ok(vec![oversized.clone()]),
            &mut |_| {
                claimed = true;
                true
            },
        ) {
            Err(error) => error,
            Ok(_) => panic!("oversized instructions must not be injected"),
        };
        assert!(
            error.to_string().contains("exceeds the 1 MiB limit"),
            "{error}"
        );
        assert!(!claimed, "a rejected file must not be marked as loaded");
    }

    #[test]
    fn reminders_are_bounded_even_for_preloaded_history() {
        let content = "x".repeat(MAX_INSTRUCTION_ATTACHMENT_BYTES + 10);
        let rendered = reminder("/p/CLAUDE.md", &content);
        assert!(rendered.len() < MAX_INSTRUCTION_ATTACHMENT_BYTES + 512);
        assert!(rendered.contains("[instruction truncated: file exceeds 1 MiB]"));
    }

    fn lazy_paths(root: &Path) -> crate::config::SettingsPaths {
        crate::config::SettingsPaths::from_parts(
            root.join("home"),
            root.join("legacy"),
            root.join("project"),
            root.join("managed"),
        )
    }

    /// The eager loader suppresses instructions for `--bare`/`CLAUDE_CODE_SIMPLE`
    /// unless `CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD` accepted explicit
    /// roots. The lazy driver must apply the same rule; otherwise the first
    /// `Read` injects cwd/user rules into a session the eager load kept clean.
    #[test]
    fn lazy_settings_suppress_bare_and_simple_sessions_like_the_eager_load() {
        let root = tempfile::tempdir().unwrap();
        let paths = lazy_paths(root.path());
        let add_dir = vec![root.path().join("extra")];

        // `--bare` with `--add-dir` but without the opt-in env: the eager load
        // passes no additional roots and loads nothing, so lazy must be off.
        {
            let _env = crate::env_guard::EnvGuard::set_multiple(&[
                ("CLAUDE_CODE_DISABLE_CLAUDE_MDS", ""),
                ("CLAUDE_CODE_SIMPLE", ""),
                ("CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD", ""),
            ]);
            assert!(LazySettings::resolve(&paths, &[], true).unwrap().is_none());
            assert!(
                LazySettings::resolve(&paths, &add_dir, true)
                    .unwrap()
                    .is_none(),
                "an --add-dir the opt-in env did not accept must not re-enable"
            );
            assert!(
                LazySettings::resolve(&paths, &add_dir, false)
                    .unwrap()
                    .is_some(),
                "a non-bare session still resolves lazy settings"
            );
        }

        // `CLAUDE_CODE_SIMPLE` is the environment spelling of `--bare` and the
        // eager loader already treats it as bare.
        {
            let _env = crate::env_guard::EnvGuard::set_multiple(&[
                ("CLAUDE_CODE_DISABLE_CLAUDE_MDS", ""),
                ("CLAUDE_CODE_SIMPLE", "1"),
                ("CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD", ""),
            ]);
            assert!(
                LazySettings::resolve(&paths, &[], false).unwrap().is_none(),
                "CLAUDE_CODE_SIMPLE must suppress like --bare"
            );
            assert!(suppress_instruction_load(false, true, &[]));
            assert!(!suppress_instruction_load(false, false, &[]));
            assert!(!suppress_instruction_load(false, true, &add_dir));
            assert!(suppress_instruction_load(true, false, &add_dir));
        }

        // An accepted explicit root keeps working in a simple session, exactly
        // as the eager loader still reads that root's CLAUDE.md.
        {
            let _env = crate::env_guard::EnvGuard::set_multiple(&[
                ("CLAUDE_CODE_DISABLE_CLAUDE_MDS", ""),
                ("CLAUDE_CODE_SIMPLE", "1"),
                ("CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD", "1"),
            ]);
            let settings = LazySettings::resolve(&paths, &add_dir, false)
                .unwrap()
                .expect("an opted-in --add-dir root re-enables instructions");
            assert_eq!(settings.options.additional_directories, add_dir);
        }
    }
}
