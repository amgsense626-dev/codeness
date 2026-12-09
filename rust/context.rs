//! Request-only conversation context from `src/context.ts` and `utils/api.ts`.
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use serde_json::Value;
// `time::OffsetDateTime` was only used for the UTC context date; the local
// session-start date now comes from `prompt_environment`.

use crate::{
    agents::{self, MemoryFile, MemoryLoadOptions},
    api::{ContentBlock, Message, RichMessage},
    cli_args::Options,
    config::{self, SettingsPaths},
};

const CONTEXT_HEAD: &str =
    "<system-reminder>\nAs you answer the user's questions, you can use the following context:\n";
const CONTEXT_TAIL: &str = "\n\n      IMPORTANT: this context may or may not be relevant to your tasks. You should not respond to this context unless it is highly relevant to your task.\n</system-reminder>\n";

#[derive(Clone, Debug, Default)]
pub struct ConversationContext {
    user: Option<String>,
    system: Option<String>,
    pub files: Vec<MemoryFile>,
}

impl ConversationContext {
    pub fn load<F: Fn() -> bool + Sync>(
        options: &Options,
        custom_system: bool,
        cancelled: &F,
    ) -> Result<Self> {
        if std::env::var("NODE_ENV").as_deref() == Ok("test") {
            return Ok(Self::default());
        }
        if cancelled() {
            bail!("conversation context loading cancelled");
        }
        let paths = SettingsPaths::resolve_with_settings(options.settings.as_deref())?;
        Self::load_at(
            &paths,
            &options.add_dir,
            options.bare,
            custom_system,
            cancelled,
        )
    }

    /// Load request-only context for a canonical workspace while retaining the
    /// parent session's homes and explicit --settings source. Child runs must
    /// change paths.cwd rather than changing the process working directory.
    pub(crate) fn load_at<F: Fn() -> bool + Sync>(
        paths: &SettingsPaths,
        add_dir: &[PathBuf],
        bare: bool,
        custom_system: bool,
        cancelled: &F,
    ) -> Result<Self> {
        // The legacy transport suppresses meta context under NODE_ENV=test.
        if std::env::var("NODE_ENV").as_deref() == Ok("test") {
            return Ok(Self::default());
        }
        if cancelled() {
            bail!("conversation context loading cancelled");
        }
        let enabled = config::enabled_setting_sources();
        let policy = config::local_policy_sources(paths);
        let merged = config::load_settings_with_errors(paths, &enabled, &policy, None).settings;
        let excludes: Vec<String> = merged["claudeMdExcludes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        let bare = bare || config::env_truthy("CLAUDE_CODE_SIMPLE");
        let additional = if config::env_truthy("CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD") {
            add_dir.to_vec()
        } else {
            Vec::new()
        };
        let files = if config::env_truthy("CLAUDE_CODE_DISABLE_CLAUDE_MDS")
            || (bare && add_dir.is_empty())
        {
            Vec::new()
        } else {
            validate_exclusions(&excludes)?;
            agents::load_memory_files_with_options_cancellable(
                paths,
                &enabled,
                &MemoryLoadOptions {
                    include_external: external_includes_approved(paths),
                    discover_standard: !bare,
                    walk_ancestors: true,
                    additional_directories: additional,
                    exclude_patterns: excludes,
                },
                cancelled,
            )?
        };
        if cancelled() {
            bail!("conversation context loading cancelled");
        }
        let memory = agents::render_memory_files(&files);
        // The session-start LOCAL date, exactly what the prompt's `Date:` line
        // uses (`prompt_environment::get_session_start_date`). This used
        // `now_utc()`, so any user not on UTC was told the wrong day near
        // midnight, and the context date could disagree with the `--bare`
        // prompt's date.
        let date = crate::prompt_environment::get_session_start_date().to_owned();
        let user = user_context(&memory, &date);
        let include_git = should_include_git_instructions(
            std::env::var("CLAUDE_CODE_DISABLE_GIT_INSTRUCTIONS")
                .ok()
                .as_deref(),
            merged["includeGitInstructions"].as_bool(),
        );
        let system = git_status_section(
            custom_system,
            include_git,
            config::env_truthy("CLAUDE_CODE_REMOTE"),
            || git_snapshot(&paths.cwd, cancelled),
        );
        Ok(Self {
            user: Some(user),
            system,
            files,
        })
    }

    pub fn request_messages(&self, messages: &[Message]) -> Vec<Message> {
        let mut result = messages.to_vec();
        if let Some(system) = &self.system {
            if let Some(message) = result.iter_mut().find(|message| message.role == "system") {
                if !message.content.is_empty() {
                    message.content.push_str("\n\n");
                }
                message.content.push_str(system);
            } else {
                result.insert(0, Message::system(system.clone()));
            }
        }
        if let Some(user) = &self.user {
            let index = result
                .iter()
                .position(|message| message.role != "system")
                .unwrap_or(result.len());
            result.insert(index, Message::user(user));
        }
        result
    }

    /// Auto-memory index content belongs to user context, not the system prompt
    /// or persisted conversation. It never emits InstructionsLoaded.
    pub fn add_auto_memory(&mut self, path: &Path, content: &str) {
        if content.trim().is_empty() || self.user.is_none() {
            return;
        }
        let memory = agents::render_memory_files(&self.files);
        let auto = format!(
            "Contents of {} (user's auto-memory, persists across conversations):\n\n{}",
            path.display(),
            content.trim()
        );
        let combined = if memory.is_empty() {
            format!("{}\n\n{auto}", agents::MEMORY_INSTRUCTION_PROMPT)
        } else {
            format!("{memory}\n\n{auto}")
        };
        // Same local session-start date as the main context (`get_session_start_date`),
        // not UTC — see `ConversationContext::load`.
        let date = crate::prompt_environment::get_session_start_date().to_owned();
        self.user = Some(user_context(&combined, &date));
    }

    pub fn request_history(&self, messages: &[RichMessage]) -> Vec<RichMessage> {
        let mut result = messages.to_vec();
        if let Some(system) = &self.system {
            if let Some(message) = result.iter_mut().find(|message| message.role == "system") {
                if let Some(ContentBlock::Text(text)) = message
                    .content
                    .iter_mut()
                    .find(|block| matches!(block, ContentBlock::Text(_)))
                {
                    if !text.is_empty() {
                        text.push_str("\n\n");
                    }
                    text.push_str(system);
                } else {
                    message
                        .content
                        .insert(0, ContentBlock::Text(system.clone()));
                }
            } else {
                result.insert(
                    0,
                    RichMessage {
                        role: "system".into(),
                        content: vec![ContentBlock::Text(system.clone())],
                        is_meta: None,
                    },
                );
            }
        }
        let mut context_index = None;
        if let Some(user) = &self.user {
            let index = result
                .iter()
                .position(|message| message.role != "system")
                .unwrap_or(result.len());
            // Legacy builds this turn as meta: `prependUserContext`
            // (`src/utils/api.ts:449-474`) is
            // `createUserMessage({ content: "<system-reminder>\nAs you answer the
            // user's questions, …", isMeta: true })`, prepended to the query's
            // messages at `src/query.ts:660`. It is a request-only turn — this
            // function rebuilds it on every call and it is never written to
            // `rich_history` — and no adapter serializes `is_meta`
            // (`rust/providers.rs:342`, `:387`, `:448`, `:1698` hand-build the
            // object), so this changes the flag legacy would record and NOT the
            // request bytes. `isMeta` is a transcript/session key.
            result.insert(index, RichMessage::meta_user(user));
            context_index = Some(index);
        }
        reorder_attachments_for_api(result, context_index)
    }
}

/// `reorderAttachmentsForAPI` (`src/utils/messages.ts:1481-1527`), applied to
/// this port's request list.
///
/// **Why it lives here.** Legacy's pipeline is
/// `getAttachmentMessages` → append the attachment `Message`s AFTER the prompt →
/// `prependUserContext` puts the context turn at the front → `normalizeMessagesForAPI`
/// calls `reorderAttachmentsForAPI` before merging. The reorder scans bottom-up,
/// collects attachment messages, and bubbles them above every regular message
/// until it hits a stopping point (an assistant turn, or a user turn whose FIRST
/// block is a `tool_result`). Because the meta context turn is *regular*, the
/// current turn's attachments end up ABOVE the context and below it:
///
/// ```text
/// fresh turn : [Companion, skills] [context] [hi]
/// turn 2     : [context, first-user,] [assistant] [attachments] [hi]
/// ```
///
/// This port folds attachment blocks into per-turn [`RichMessage`]s instead of
/// keeping a distinct `type:'attachment'` message, so the identity has to be a
/// bit that survives to request assembly. `is_meta` is that bit: every
/// attachment turn is built by [`crate::attachments::attachment_messages`] with
/// `RichMessage::meta_user` (legacy's `isMeta: true` at `messages.ts:3547` and
/// its neighbours), and the transport drops the flag (`rust/providers.rs:1639`
/// hand-builds `{role, content}`), so it never reaches the wire. The one other
/// meta turn in the list is the context turn this function just inserted; it is
/// excluded by position so it is treated as a regular stopping-neutral message,
/// exactly like legacy's `createUserMessage` context turn.
///
/// System messages are not part of legacy's `messages` array (its system prompt
/// is a separate parameter). The leading system prefix is therefore split off
/// and reattached untouched; without that, the bottom-up scan would bubble the
/// attachments above the system prompt.
pub(crate) fn reorder_attachments_for_api(
    mut messages: Vec<RichMessage>,
    context_index: Option<usize>,
) -> Vec<RichMessage> {
    let lead = messages
        .iter()
        .take_while(|message| message.role == "system")
        .count();
    // The reorder runs on the non-system slice, so translate the context index.
    let context_pos = context_index.and_then(|index| index.checked_sub(lead));
    let tail: Vec<RichMessage> = messages.split_off(lead);

    // Built backwards then reversed once, like legacy (`messages.ts:1483-1526`).
    let mut result: Vec<RichMessage> = Vec::with_capacity(tail.len());
    let mut pending: Vec<RichMessage> = Vec::new();
    for (position, message) in tail.into_iter().enumerate().rev() {
        let attachment = message.role == "user"
            && message.is_meta == Some(true)
            && Some(position) != context_pos;
        if attachment {
            pending.push(message);
            continue;
        }
        let stopping_point = message.role == "assistant"
            || (message.role == "user"
                && matches!(message.content.first(), Some(ContentBlock::ToolResult(_))));
        if stopping_point && !pending.is_empty() {
            // `pending` is reversed relative to the input; the final `reverse`
            // restores the original order.
            result.append(&mut pending);
            result.push(message);
        } else {
            result.push(message);
        }
    }
    // Whatever is left bubbles all the way to the top of the segment.
    result.append(&mut pending);
    result.reverse();
    messages.append(&mut result);
    messages
}

fn user_context(memory: &str, date: &str) -> String {
    let mut sections = Vec::new();
    if !memory.is_empty() {
        sections.push(format!("# claudeMd\n{memory}"));
    }
    sections.push(format!("# currentDate\nToday's date is {date}."));
    format!("{CONTEXT_HEAD}{}{CONTEXT_TAIL}", sections.join("\n"))
}

fn external_includes_approved(paths: &SettingsPaths) -> bool {
    let Ok(raw) = fs::read_to_string(paths.legacy_global_config_file()) else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}')) else {
        return false;
    };
    // The lookup key is the canonical git root normalised for a JSON key, NOT the
    // raw cwd. Legacy: `getProjectPathForConfig` =
    // `normalizePathForConfigKey(findCanonicalGitRoot(originalCwd) ?? resolve(originalCwd))`
    // (`src/utils/config.ts:1625-1637`, `src/utils/path.ts:149-155`), so it differs
    // from `paths.cwd` in two independent ways — it is the repository root, and its
    // separators are forward slashes. Passing the raw `to_string_lossy()` here made
    // an existing user's stored approval invisible: fail-CLOSED (external CLAUDE.md
    // includes stay disallowed), never a widening, but silently wrong for anyone who
    // had approved them. Measured under bun: startDir
    // `E:\agent\doge-code-main\rust` -> key `E:/agent/doge-code-main`.
    let cwd = paths.cwd.clone();
    let project_key = config::project_path_for_config(
        &cwd,
        Some(&crate::prompt_memory::canonical_git_root(&cwd)),
    );
    config::current_project_config(&value, &project_key)["hasClaudeMdExternalIncludesApproved"]
        .as_bool()
        == Some(true)
}

fn validate_exclusions(patterns: &[String]) -> Result<()> {
    for pattern in patterns {
        if pattern.is_empty() {
            continue;
        }
        // Do not read excluded data when a source pattern cannot yet be
        // represented faithfully by the current glob dependency.
        if ["!(", "@(", "+(", "?(", "*("]
            .iter()
            .any(|token| pattern.contains(token))
        {
            bail!("unsupported CLAUDE.md exclusion pattern: {pattern}");
        }
        globset::GlobBuilder::new(pattern.replace('\\', "/").trim_start_matches('!'))
            .literal_separator(true)
            .backslash_escape(false)
            .build()
            .with_context(|| format!("invalid CLAUDE.md exclusion pattern: {pattern}"))?;
    }
    Ok(())
}

/// Legacy `shouldIncludeGitInstructions()` (`src/utils/gitSettings.ts:13-18`)
/// with both inputs supplied, so the system-context gate here and the Bash
/// prompt's git section share one precedence implementation. The two env legs
/// are the repo's existing ports of `isEnvTruthy` (`config.rs`) and
/// `isEnvDefinedFalsy` (`attachments.rs`), which own the accepted-value sets:
/// truthy wins even over an explicit `includeGitInstructions: true`;
/// defined-falsy wins even over `false`; and an unset, empty, whitespace-only,
/// or unrecognised value (`"maybe"`) falls through to the setting, whose absent
/// default is `true`. Empty is not falsy: `isEnvDefinedFalsy` returns early on
/// `!envVar`, so `""` does not act as a disable the way `"0"` does.
pub(crate) fn should_include_git_instructions(
    disable_env: Option<&str>,
    setting: Option<bool>,
) -> bool {
    if crate::config::is_env_truthy(disable_env.unwrap_or("")) {
        return false;
    }
    if crate::attachments::is_env_defined_falsy(disable_env) {
        return true;
    }
    setting.unwrap_or(true)
}

/// `src/context.ts:124-130`: the snapshot is skipped entirely in a custom
/// system-prompt session, when git instructions are disabled, or in CCR.
fn git_status_section(
    custom_system: bool,
    include_git: bool,
    remote: bool,
    snapshot: impl FnOnce() -> Option<String>,
) -> Option<String> {
    if custom_system || !include_git || remote {
        return None;
    }
    snapshot().map(|snapshot| format!("gitStatus: {snapshot}"))
}

fn git_output<F: Fn() -> bool + Sync>(cwd: &Path, args: &[&str], cancelled: &F) -> Option<String> {
    // `execFileNoThrow(gitExe(), …)` (`src/context.ts:64-76`).
    let mut command = Command::new(crate::git_state::git_exe());
    command
        .arg("--no-optional-locks")
        .args(args)
        .current_dir(cwd);
    let output = crate::tools::run_bounded(command, cancelled, Duration::from_secs(3)).ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn git_snapshot<F: Fn() -> bool + Sync>(cwd: &Path, cancelled: &F) -> Option<String> {
    // `getGitStatus` (`src/context.ts:36-111`) gates on `getIsGit()` and reads
    // the branch and default branch through `getBranch()`/`getDefaultBranch()`
    // (`src/context.ts:62-63`), which read `.git/HEAD`, `refs/remotes/origin/HEAD`
    // and `.git/config` rather than spawning `git`.
    if !crate::git_state::get_is_git(cwd) {
        return None;
    }
    let branch = crate::git_state::get_branch(cwd);
    let main = crate::git_state::get_default_branch(cwd);
    // The three probes are independent processes with individual 3s
    // bounds; run them concurrently so startup latency is the slowest
    // probe, not the sum. Output assembly order below is unchanged.
    let (status, log, user) = std::thread::scope(|scope| {
        let status = scope.spawn(|| git_output(cwd, &["status", "--short"], cancelled));
        let log = scope.spawn(|| git_output(cwd, &["log", "--oneline", "-n", "5"], cancelled));
        let user = scope.spawn(|| git_output(cwd, &["config", "user.name"], cancelled));
        (
            status.join().ok().flatten(),
            log.join().ok().flatten(),
            user.join().ok().flatten(),
        )
    });
    let status = status.unwrap_or_default();
    let log = log.unwrap_or_default();
    let user = user.unwrap_or_default();
    let status = truncate_git_status(&status);
    let mut sections = vec![
        "This is the git status at the start of the conversation. Note that this status is a snapshot in time, and will not update during the conversation.".to_owned(),
        format!("Current branch: {branch}"),
        format!("Main branch (you will usually use this for PRs): {main}"),
    ];
    if !user.is_empty() {
        sections.push(format!("Git user: {user}"));
    }
    sections.push(format!(
        "Status:\n{}",
        if status.is_empty() {
            "(clean)"
        } else {
            &status
        }
    ));
    sections.push(format!("Recent commits:\n{log}"));
    Some(sections.join("\n\n"))
}

fn truncate_git_status(status: &str) -> String {
    if status.encode_utf16().count() <= 2000 {
        return status.to_owned();
    }
    let mut used = 0;
    let prefix: String = status
        .chars()
        .take_while(|character| {
            used += character.len_utf16();
            used <= 2000
        })
        .collect();
    format!(
        "{prefix}\n... (truncated because it exceeds 2k characters. If you need more information, run \"git status\" using BashTool)"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{MemoryType, SettingSource};
    use serde_json::json;

    fn paths(root: &Path) -> SettingsPaths {
        SettingsPaths::from_parts(
            root.join("user"),
            root.join("legacy"),
            root.join("project"),
            root.join("managed"),
        )
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn memory_options() -> MemoryLoadOptions {
        MemoryLoadOptions {
            walk_ancestors: false,
            ..Default::default()
        }
    }

    #[test]
    fn meta_wrapper_has_source_order_and_does_not_mutate_history() {
        let context = ConversationContext {
            user: Some(user_context("instructions", "2026-10-12")),
            system: Some("gitStatus: snapshot".into()),
            files: Vec::new(),
        };
        let messages = vec![Message::system("custom".into()), Message::user("hello")];
        let rich = vec![
            RichMessage {
                is_meta: None,
                role: "system".into(),
                content: vec![ContentBlock::Text("custom".into())],
            },
            RichMessage::user("hello"),
        ];
        for _ in 0..2 {
            let request = context.request_messages(&messages);
            assert_eq!(request.len(), 3);
            assert_eq!(request[0].content, "custom\n\ngitStatus: snapshot");
            assert_eq!(
                request[1].content,
                format!(
                    "{CONTEXT_HEAD}# claudeMd\ninstructions\n# currentDate\nToday's date is 2026-10-12.{CONTEXT_TAIL}"
                )
            );
            assert_eq!(context.request_history(&rich).len(), 3);
        }
        assert_eq!(messages[0].content, "custom");
        assert_eq!(messages.len(), 2);
        assert_eq!(rich.len(), 2);
    }

    #[test]
    fn system_context_is_not_dropped_from_a_multi_block_system_turn() {
        let context = ConversationContext {
            user: None,
            system: Some("gitStatus: snapshot".into()),
            files: Vec::new(),
        };
        let history = vec![
            RichMessage {
                is_meta: None,
                role: "system".into(),
                content: vec![
                    ContentBlock::Text("custom".into()),
                    ContentBlock::InstructionAttachment {
                        path: "rules.md".into(),
                        content: "rule body".into(),
                    },
                ],
            },
            RichMessage::user("hello"),
        ];

        let request = context.request_history(&history);
        assert!(matches!(
            &request[0].content[0],
            ContentBlock::Text(text) if text == "custom\n\ngitStatus: snapshot"
        ));
        assert!(matches!(
            &request[0].content[1],
            ContentBlock::InstructionAttachment { path, content }
                if path == "rules.md" && content == "rule body"
        ));

        let no_text = vec![RichMessage {
            is_meta: None,
            role: "system".into(),
            content: vec![ContentBlock::InstructionAttachment {
                path: "rules.md".into(),
                content: "rule body".into(),
            }],
        }];
        let request = context.request_history(&no_text);
        assert!(matches!(
            &request[0].content[0],
            ContentBlock::Text(text) if text == "gitStatus: snapshot"
        ));
        assert_eq!(request[0].content.len(), 2);
    }

    /// The user-context turn is legacy's `isMeta: true` turn, and the two
    /// properties that matter are asserted separately: the flag is on the
    /// injected turn, and the turn it replaced was NOT meta.
    ///
    /// Legacy: `prependUserContext` (`src/utils/api.ts:449-474`) constructs it
    /// with `isMeta: true`, and `src/query.ts:660` passes it to `callModel` as
    /// the first message. `src/utils/sessionStoragePortable.ts:147` then skips
    /// `"isMeta":true` lines when looking for the user's first real prompt —
    /// which is the whole point: the `<system-reminder>\nAs you answer …` turn
    /// is CLI-authored text, and before this it was indistinguishable from a
    /// human prompt in a persisted transcript.
    #[test]
    fn the_user_context_turn_is_meta_and_the_message_it_replaced_was_not() {
        let context = ConversationContext {
            user: Some(user_context("instructions", "2026-10-12")),
            system: None,
            files: Vec::new(),
        };
        let history = vec![RichMessage::user("hello")];
        let request = context.request_history(&history);

        assert_eq!(request.len(), 2, "{request:?}");
        assert_eq!(
            request[0].role, "user",
            "the context turn precedes the human prompt"
        );
        assert!(
            matches!(&request[0].content[..], [ContentBlock::Text(text)]
                if text.starts_with(CONTEXT_HEAD)),
            "the injected turn is the context bytes: {:?}",
            request[0].content
        );
        assert_eq!(
            request[0].is_meta,
            Some(true),
            "legacy's `prependUserContext` sets `isMeta: true` (src/utils/api.ts:470)"
        );

        // NEGATIVE CONTROL: the message this replaces is the un-flagged
        // constructor, so the assertion above is about the flag and not about
        // the position or the text. The human prompt itself must also stay
        // un-flagged — marking it would make legacy's transcript scanner skip a
        // real user turn.
        let unmarked = RichMessage::user(user_context("instructions", "2026-10-12"));
        assert_eq!(
            unmarked.is_meta, None,
            "`RichMessage::user` is the non-meta constructor"
        );
        assert_eq!(
            request[1].is_meta, None,
            "the human prompt must never be marked meta"
        );
        assert!(
            matches!(&request[1].content[..], [ContentBlock::Text(text)] if text == "hello"),
            "the human prompt is untouched: {:?}",
            request[1].content
        );

        // The persisted/serialized spelling, which is what legacy's transcript
        // scanner matches: the substring `"isMeta":true` (`sessionStoragePortable.ts:147`).
        let injected = serde_json::to_string(&request[0]).unwrap();
        assert!(
            injected.contains(r#""isMeta":true"#),
            "the injected turn must carry legacy's exact key: {injected}"
        );
        let human = serde_json::to_string(&request[1]).unwrap();
        assert!(
            !human.contains("isMeta"),
            "the human turn must not gain the key at all: {human}"
        );
    }

    /// The flag is request-only: `request_history` clones, so emitting the turn
    /// must not mutate the caller's history. Pinned because the context turn is
    /// rebuilt on EVERY request while the conversation is not — a write-back
    /// would append a fresh context turn per call.
    #[test]
    fn emitting_the_meta_context_turn_leaves_the_history_untouched() {
        let context = ConversationContext {
            user: Some(user_context("instructions", "2026-10-12")),
            system: None,
            files: Vec::new(),
        };
        let history = vec![RichMessage::user("hello"), RichMessage::user("again")];
        let first = context.request_history(&history);
        let second = context.request_history(&history);
        assert_eq!(history.len(), 2);
        assert!(history.iter().all(|message| message.is_meta.is_none()));
        assert_eq!(
            first.iter().filter(|m| m.is_meta == Some(true)).count(),
            1,
            "exactly one meta context turn per request"
        );
        assert_eq!(
            serde_json::to_string(&first).unwrap(),
            serde_json::to_string(&second).unwrap(),
            "two calls over the same history must produce the same request"
        );
    }

    #[test]
    fn project_external_includes_require_approval_but_user_includes_do_not() {
        let root = tempfile::tempdir().unwrap();
        let paths = paths(root.path());
        write(
            &paths.cwd.join("CLAUDE.md"),
            "@../external.md\n@./inside.md",
        );
        write(&paths.cwd.join("inside.md"), "inside-marker");
        write(&root.path().join("external.md"), "external-secret-marker");
        write(&paths.codeness_home.join("CLAUDE.md"), "@../external.md");
        let enabled = [SettingSource::Project];
        let files = agents::load_memory_files_with_options(&paths, &enabled, &memory_options());
        assert!(files.iter().any(|file| file.content == "inside-marker"));
        assert!(
            !files
                .iter()
                .any(|file| file.content == "external-secret-marker")
        );
        let approved = agents::load_memory_files_with_options(
            &paths,
            &enabled,
            &MemoryLoadOptions {
                include_external: true,
                ..memory_options()
            },
        );
        assert!(
            approved
                .iter()
                .any(|file| file.content == "external-secret-marker")
        );
        let user = agents::load_memory_files_with_options(
            &paths,
            &[SettingSource::User],
            &memory_options(),
        );
        assert!(
            user.iter()
                .any(|file| file.kind == MemoryType::User
                    && file.content == "external-secret-marker")
        );
    }

    #[test]
    fn explicit_roots_do_not_walk_ancestors_and_exclusions_spare_managed_files() {
        let root = tempfile::tempdir().unwrap();
        let paths = paths(root.path());
        let extra = root.path().join("extra");
        write(&root.path().join("CLAUDE.md"), "ancestor-marker");
        write(&paths.cwd.join("CLAUDE.md"), "project-marker");
        write(&extra.join("CLAUDE.md"), "extra-marker");
        write(&extra.join(".claude/rules/excluded.md"), "excluded-marker");
        write(&paths.managed_dir.join("CLAUDE.md"), "managed-marker");
        let options = MemoryLoadOptions {
            discover_standard: false,
            additional_directories: vec![extra.clone()],
            exclude_patterns: vec!["**/excluded.md".into()],
            ..memory_options()
        };
        let files = agents::load_memory_files_with_options(&paths, &[], &options);
        assert!(files.iter().any(|file| file.content == "extra-marker"));
        assert!(!files.iter().any(|file| {
            ["ancestor-marker", "project-marker", "excluded-marker"]
                .contains(&file.content.as_str())
        }));
        let files = agents::load_memory_files_with_options(
            &paths,
            &[SettingSource::Project],
            &MemoryLoadOptions {
                exclude_patterns: vec!["**/CLAUDE.md".into()],
                ..memory_options()
            },
        );
        assert_eq!(
            files
                .iter()
                .map(|file| file.content.as_str())
                .collect::<Vec<_>>(),
            vec!["managed-marker"]
        );
    }

    #[test]
    fn include_approval_is_project_scoped_and_corruption_never_grants_it() {
        let root = crate::test_support::tempdir();
        let paths = paths(root.path());
        // The fixture seeds the key legacy actually uses. Previously this wrote
        // `paths.cwd.to_string_lossy()` (raw, back-slashed), which only matched the
        // then-buggy reader. Measured under bun against `getProjectPathForConfig`:
        // startDir `...doge-code-main\rust` -> key `E:/agent/doge-code-main`, i.e. the
        // canonical git root with forward slashes (`src/utils/config.ts:1625-1637`,
        // `src/utils/path.ts:149-155`). No `.git` exists under this tempdir, so
        // `canonical_git_root` returns the cwd here and only the separator
        // normalisation differs — which is precisely the part the reader now does.
        let key = config::project_path_for_config(
            &paths.cwd,
            Some(&crate::prompt_memory::canonical_git_root(&paths.cwd)),
        );
        write(
            &paths.legacy_global_config_file(),
            &json!({
                "projects": { key: {"hasClaudeMdExternalIncludesApproved": true} }
            })
            .to_string(),
        );
        assert!(external_includes_approved(&paths));
        let mut other = paths.clone();
        other.cwd = root.path().join("other");
        assert!(!external_includes_approved(&other));
        write(&paths.legacy_global_config_file(), "not-json");
        assert!(!external_includes_approved(&paths));
    }

    /// Legacy `src/utils/gitSettings.ts:13-18`, measured against
    /// `src/utils/envUtils.ts:32-47` rather than inferred: every truthy
    /// spelling disables over an explicit `true`, every falsy spelling enables
    /// over an explicit `false`, and everything else (unset, empty, blank,
    /// unrecognised) reaches the setting with an absent default of `true`.
    #[test]
    fn should_include_git_instructions_matches_legacy_env_then_setting_precedence() {
        for value in ["1", "true", "TRUE", " Yes ", "on", "ON"] {
            assert!(
                !should_include_git_instructions(Some(value), Some(true)),
                "{value:?} must disable over includeGitInstructions:true"
            );
            assert!(
                !should_include_git_instructions(Some(value), None),
                "{value:?} must disable over an absent setting"
            );
        }
        for value in ["0", "false", "FALSE", " No ", "off", "OFF"] {
            assert!(
                should_include_git_instructions(Some(value), Some(false)),
                "{value:?} must enable over includeGitInstructions:false"
            );
        }
        // Defined-but-unrecognised inputs are neither truthy nor falsy; empty
        // and blank fall in that bucket because `isEnvDefinedFalsy` bails on
        // `!envVar` before it normalises.
        for value in ["", " ", "\t", "maybe", "2", "truthy"] {
            assert!(
                !should_include_git_instructions(Some(value), Some(false)),
                "{value:?} must fall through to includeGitInstructions:false"
            );
            assert!(
                should_include_git_instructions(Some(value), Some(true)),
                "{value:?} must fall through to includeGitInstructions:true"
            );
            assert!(
                should_include_git_instructions(Some(value), None),
                "{value:?} must fall through to the absent-setting default"
            );
        }
        assert!(!should_include_git_instructions(None, Some(false)));
        assert!(should_include_git_instructions(None, Some(true)));
        assert!(should_include_git_instructions(None, None));
    }

    /// `src/context.ts:124-130`: a false gate removes `gitStatus` from the
    /// request context, and must not even run the snapshot commands.
    #[test]
    fn git_status_context_is_absent_when_git_instructions_are_disabled() {
        let mut snapshot_ran = false;
        let system = git_status_section(false, false, false, || {
            snapshot_ran = true;
            Some("snapshot".into())
        });
        assert_eq!(system, None);
        assert!(!snapshot_ran, "the gate must short-circuit before git runs");

        assert_eq!(
            git_status_section(false, true, false, || Some("snapshot".into())),
            Some("gitStatus: snapshot".into())
        );
        assert_eq!(
            git_status_section(true, true, false, || panic!("custom system prompt")),
            None
        );
        assert_eq!(
            git_status_section(false, true, true, || panic!("remote session")),
            None
        );
        assert_eq!(git_status_section(false, true, false, || None), None);
    }

    #[test]
    fn exclusions_fail_closed_when_the_matcher_cannot_preserve_source_syntax() {
        assert!(validate_exclusions(&["**/private.md".into()]).is_ok());
        assert!(
            validate_exclusions(&["**/{private,secret}.md".into(), "!**/private.md".into()])
                .is_ok()
        );
        for pattern in ["**/@(secret|private).md", "**/+(private).md"] {
            assert!(validate_exclusions(&[pattern.into()]).is_err());
        }
    }

    #[test]
    fn markdown_code_examples_never_load_files() {
        let root = tempfile::tempdir().unwrap();
        let paths = paths(root.path());
        write(&paths.cwd.join("secret.md"), "must-not-load");
        write(&paths.cwd.join("allowed.md"), "heading-include");
        write(
            &paths.cwd.join("CLAUDE.md"),
            "Inline `example @./secret.md tail`\n\n```\n@./secret.md\n```\n\n    @./secret.md\n\n# Heading @./allowed.md\n",
        );
        let files = agents::load_memory_files_with_options(
            &paths,
            &[SettingSource::Project],
            &memory_options(),
        );
        assert!(!files.iter().any(|file| file.content == "must-not-load"));
        assert!(files.iter().any(|file| file.content == "heading-include"));
    }

    #[test]
    fn status_cap_counts_utf16_without_creating_invalid_unicode() {
        assert_eq!(truncate_git_status("clean"), "clean");
        let long = "x".repeat(2001);
        let capped = truncate_git_status(&long);
        assert!(capped.starts_with(&"x".repeat(2000)));
        assert!(!capped.starts_with(&long));
        assert!(capped.contains("truncated because it exceeds 2k characters"));
    }

    // -----------------------------------------------------------------------
    // PROTO-004 — the new-turn user block order.
    //
    // Legacy measures `[Companion, skills, context, hi(cache)]` on a fresh
    // turn (`probes/proto/legacy-p-hi.p4a.jsonl`). The order is produced by
    // `reorderAttachmentsForAPI` (`src/utils/messages.ts:1481-1527`) BEFORE
    // `normalizeMessagesForAPI` merges adjacent user turns; the seam newlines
    // come from `joinTextAtSeam` (`:2505`) at merge time. These tests compose
    // both steps, because either alone can look right while the wire is wrong.
    // -----------------------------------------------------------------------

    fn reminder_block() -> RichMessage {
        RichMessage::meta_user(
            "<system-reminder>\n# Reminder\n\nA request-only reminder.\n</system-reminder>",
        )
    }

    fn skills_block() -> RichMessage {
        // Deliberately no trailing newline: legacy's skills text has none until
        // `joinTextAtSeam` adds one when the context turn is merged after it.
        RichMessage::meta_user(
            "<system-reminder>\nThe following skills are available for use.\n</system-reminder>",
        )
    }

    fn fixture_context() -> ConversationContext {
        ConversationContext {
            user: Some(user_context("instructions", "2026-10-12")),
            system: None,
            files: Vec::new(),
        }
    }

    /// Fresh turn: `[attachments, context, prompt]`. This is the exact order
    /// legacy's `reorderAttachmentsForAPI` produces from
    /// `[context, prompt, attachment…]`.
    #[test]
    fn a_new_turn_bubbles_attachments_above_the_context_turn() {
        let context = fixture_context();
        // `attachments.rs` inserts the current turn's attachments immediately
        // before the human prompt (after the prompt was appended), so the
        // request path sees `[attachments, prompt]` and adds the context turn.
        let mut attachment = reminder_block();
        attachment.content.extend(skills_block().content);
        let conversation = vec![attachment, RichMessage::user("hi")];

        let request = context.request_history(&conversation);
        assert_eq!(request.len(), 3, "{request:?}");
        assert_eq!(request[0].is_meta, Some(true));
        assert!(
            matches!(&request[0].content[..],
                [ContentBlock::Text(companion), ContentBlock::Text(skills)]
                if companion.starts_with("<system-reminder>\n# Reminder\n")
                    && skills.starts_with("<system-reminder>\nThe following skills")),
            "attachments stay first and in producer order: {:?}",
            request[0].content
        );
        assert!(
            matches!(&request[1].content[..], [ContentBlock::Text(text)]
                if text.starts_with(CONTEXT_HEAD)),
            "the context turn is second: {:?}",
            request[1].content
        );
        assert_eq!(request[1].is_meta, Some(true));
        assert!(
            matches!(&request[2].content[..], [ContentBlock::Text(text)] if text == "hi"),
            "the human prompt is last: {:?}",
            request[2].content
        );
        assert_eq!(request[2].is_meta, None);
    }

    /// The wire bytes after legacy's merge: one user message, four blocks, the
    /// skills seam newline and the context seam newline, cache marker last.
    /// Legacy measurements (`legacy-p-hi.p4a.jsonl`): Companion 521 chars with
    /// no trailing `\n`, skills 465 with one, context 4282 with two, `hi` last.
    #[test]
    fn merging_the_reordered_turns_reproduces_the_legacy_block_bytes() {
        let context = fixture_context();
        let mut attachment = reminder_block();
        attachment.content.extend(skills_block().content);
        let request = context.request_history(&[attachment, RichMessage::user("hi")]);
        let merged = crate::messages::merge_adjacent_user_messages(&request);
        assert_eq!(
            merged.len(),
            1,
            "adjacent user turns merge into one message"
        );
        let blocks = merged[0]
            .content
            .iter()
            .map(|block| match block {
                ContentBlock::Text(text) => text.as_str(),
                other => panic!("unexpected block: {other:?}"),
            })
            .collect::<Vec<_>>();
        assert_eq!(blocks.len(), 4, "{blocks:?}");
        assert!(
            blocks[0].starts_with("<system-reminder>\n# Reminder\n"),
            "{:?}",
            blocks[0]
        );
        assert_eq!(
            blocks[0].matches("</system-reminder>").count(),
            1,
            "the Companion block absorbs no seam newline: {:?}",
            blocks[0]
        );
        assert!(
            blocks[0].ends_with("</system-reminder>"),
            "Companion ends without `\\n`: {:?}",
            blocks[0]
        );
        assert!(
            blocks[1].ends_with("</system-reminder>\n"),
            "skills gains the seam newline when context merges after it: {:?}",
            blocks[1]
        );
        assert!(
            blocks[2].starts_with(CONTEXT_HEAD) && blocks[2].ends_with("</system-reminder>\n\n"),
            "context ends with the seam newline: {:?}",
            blocks[2]
        );
        assert_eq!(blocks[3], "hi", "the human prompt is the LAST block");
        // The provider marks the last block of the last message for caching
        // (`providers.rs::anthropic_rich_body_with`), so "hi" is the cached
        // block — the position legacy's `addCacheBreakpoints` produces.
    }

    /// Turn 2: an assistant stopping point keeps the new attachments in the
    /// LAST segment. The context turn stays at the top (merged into the first
    /// user turn by the request normalizer), exactly as legacy's bottom-up scan
    /// leaves it.
    #[test]
    fn a_prior_assistant_turn_keeps_attachments_in_the_last_segment() {
        let context = fixture_context();
        let first_user = RichMessage::user("first");
        let assistant = RichMessage {
            role: "assistant".into(),
            content: vec![ContentBlock::Text("reply".into())],
            is_meta: None,
        };
        let mut attachment = reminder_block();
        attachment.content.extend(skills_block().content);
        let conversation = vec![
            first_user,
            assistant,
            attachment,
            RichMessage::user("second"),
        ];

        let request = context.request_history(&conversation);
        let roles = request
            .iter()
            .map(|message| message.role.as_str())
            .collect::<Vec<_>>();
        assert_eq!(roles, vec!["user", "user", "assistant", "user", "user"]);
        assert!(
            matches!(&request[0].content[..], [ContentBlock::Text(text)]
                if text.starts_with(CONTEXT_HEAD)),
            "context is prepended above the prior history: {:?}",
            request[0].content
        );
        assert!(matches!(&request[1].content[..], [ContentBlock::Text(text)] if text == "first"));
        assert!(
            matches!(&request[3].content[..],
                [ContentBlock::Text(companion), ContentBlock::Text(_)]
                if companion.starts_with("<system-reminder>\n# Reminder\n")),
            "attachments do not cross the assistant stopping point: {:?}",
            request[3].content
        );
        assert!(matches!(&request[4].content[..], [ContentBlock::Text(text)] if text == "second"));
    }

    /// A user turn whose first block is a `tool_result` is the other legacy
    /// stopping point (`messages.ts:1490-1494`): attachments bubble above the
    /// prompt but never above a tool-result reply.
    #[test]
    fn a_tool_result_turn_is_a_stopping_point() {
        let context = ConversationContext {
            user: Some(user_context("instructions", "2026-10-12")),
            system: None,
            files: Vec::new(),
        };
        let tool_result =
            RichMessage::tool_results([crate::tools::ToolResult::success("t1", "ok")]);
        let attachment = reminder_block();
        let conversation = vec![tool_result, attachment, RichMessage::user("hi")];
        let request = context.request_history(&conversation);
        let roles = request
            .iter()
            .map(|message| message.role.as_str())
            .collect::<Vec<_>>();
        // context, tool_result, attachments, prompt
        assert_eq!(roles, vec!["user", "user", "user", "user"]);
        assert!(matches!(
            &request[1].content[0],
            ContentBlock::ToolResult(_)
        ));
        assert_eq!(request[2].is_meta, Some(true));
        assert!(matches!(&request[3].content[..], [ContentBlock::Text(text)] if text == "hi"));
    }

    /// No user context (a session with context loading suppressed): the
    /// reorder must still bubble attachments and must not invent a turn.
    #[test]
    fn without_context_the_reorder_still_floats_the_attachments() {
        let context = ConversationContext {
            user: None,
            system: None,
            files: Vec::new(),
        };
        let request = context.request_history(&[reminder_block(), RichMessage::user("hi")]);
        assert_eq!(request.len(), 2);
        assert_eq!(request[0].is_meta, Some(true));
        assert!(matches!(&request[1].content[..], [ContentBlock::Text(text)] if text == "hi"));
    }

    /// The system prefix is not part of legacy's `messages` array; it must stay
    /// first even when a meta attachment turn is present.
    #[test]
    fn the_system_prefix_stays_first_after_the_reorder() {
        let context = fixture_context();
        let messages = vec![
            RichMessage {
                role: "system".into(),
                content: vec![ContentBlock::Text("sys".into())],
                is_meta: None,
            },
            reminder_block(),
            RichMessage::user("hi"),
        ];
        let request = context.request_history(&messages);
        assert_eq!(request[0].role, "system");
        assert!(
            matches!(&request[0].content[..], [ContentBlock::Text(text)] if text.starts_with("sys"))
        );
        assert!(
            matches!(&request[1].content[0], ContentBlock::Text(t) if t.starts_with("<system-reminder>\n# Reminder\n"))
        );
        assert!(
            matches!(&request[2].content[..], [ContentBlock::Text(text)] if text.starts_with(CONTEXT_HEAD))
        );
        assert!(matches!(&request[3].content[..], [ContentBlock::Text(text)] if text == "hi"));
    }
}
