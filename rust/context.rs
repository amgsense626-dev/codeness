//! Request-only conversation context from `src/context.ts` and `utils/api.ts`.
use std::{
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

    /// Load request-only context against the workspace currently owned by the
    /// session. The caller supplies the same base settings paths used at
    /// startup so user, legacy, managed, and `--settings` sources stay stable
    /// while `cwd` follows a successful `Workspace::switch_root`.
    ///
    /// `Workspace::root()` is canonicalized by the workspace constructor and
    /// worktree switcher. Keeping that path unchanged here is important because
    /// lazy instruction matching uses the exact same root as the file tools.
    pub(crate) fn load_for_workspace<F: Fn() -> bool + Sync>(
        base_paths: &SettingsPaths,
        workspace_root: &Path,
        add_dir: &[PathBuf],
        bare: bool,
        custom_system: bool,
        cancelled: &F,
    ) -> Result<Self> {
        let paths = settings_paths_for_workspace(base_paths, workspace_root);
        Self::load_at(&paths, add_dir, bare, custom_system, cancelled)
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
    /// or persisted conversation. It never emits `InstructionsLoaded`.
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

    pub fn request_history(&self, messages: Vec<RichMessage>) -> Vec<RichMessage> {
        let mut result = messages;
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

/// Copy the session's settings identity while changing only the active
/// workspace path. This is shared by eager context reload callers and kept
/// pure so a worktree transition can prepare a replacement snapshot before
/// publishing it.
pub(crate) fn settings_paths_for_workspace(
    base_paths: &SettingsPaths,
    workspace_root: &Path,
) -> SettingsPaths {
    let mut paths = base_paths.clone();
    paths.cwd = workspace_root.to_path_buf();
    paths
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
    let Ok(Some(raw)) = config::read_public_config_bytes(&paths.legacy_global_config_file()) else {
        return false;
    };
    let Ok(raw) = String::from_utf8(raw) else {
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
    // `E:\agent\codeness-code-main\rust` -> key `E:/agent/codeness-code-main`.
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
mod request_history_tests {
    use super::*;

    fn context() -> ConversationContext {
        ConversationContext {
            user: Some("user context".into()),
            system: Some("system context".into()),
            files: Vec::new(),
        }
    }

    fn message(role: &str, content: Vec<ContentBlock>) -> RichMessage {
        RichMessage {
            role: role.into(),
            content,
            is_meta: None,
        }
    }

    fn text(role: &str, text: &str) -> RichMessage {
        message(role, vec![ContentBlock::Text(text.into())])
    }

    fn assert_request_output(
        context: &ConversationContext,
        transcript: Vec<RichMessage>,
        expected: Vec<RichMessage>,
    ) {
        let transcript_before = serde_json::to_vec(&transcript).unwrap();
        let actual = context.request_history(transcript.to_vec());
        assert_eq!(
            serde_json::to_vec(&actual).unwrap(),
            serde_json::to_vec(&expected).unwrap()
        );
        assert_eq!(serde_json::to_vec(&transcript).unwrap(), transcript_before);
    }

    #[test]
    fn owned_request_history_preserves_output_and_original_transcript() {
        assert_request_output(
            &context(),
            vec![
                message(
                    "system",
                    vec![
                        ContentBlock::Image("image".into()),
                        ContentBlock::Text("base system".into()),
                    ],
                ),
                text("user", "first"),
                text("assistant", "answer"),
                text("user", "current"),
                RichMessage::meta_user("attachment"),
            ],
            vec![
                message(
                    "system",
                    vec![
                        ContentBlock::Image("image".into()),
                        ContentBlock::Text("base system\n\nsystem context".into()),
                    ],
                ),
                RichMessage::meta_user("user context"),
                text("user", "first"),
                text("assistant", "answer"),
                RichMessage::meta_user("attachment"),
                text("user", "current"),
            ],
        );

        assert_request_output(
            &context(),
            vec![text("user", "current")],
            vec![
                text("system", "system context"),
                RichMessage::meta_user("user context"),
                text("user", "current"),
            ],
        );

        assert_request_output(
            &context(),
            vec![
                message("system", vec![ContentBlock::Image("image".into())]),
                text("user", "current"),
            ],
            vec![
                message(
                    "system",
                    vec![
                        ContentBlock::Text("system context".into()),
                        ContentBlock::Image("image".into()),
                    ],
                ),
                RichMessage::meta_user("user context"),
                text("user", "current"),
            ],
        );
    }
}

#[cfg(test)]
mod external_includes_approved_tests {
    use super::*;
    use std::fs::File;

    fn paths(home: &Path) -> SettingsPaths {
        SettingsPaths::from_parts(home, home, home, home)
    }

    #[test]
    fn external_include_approval_uses_the_bounded_global_config_reader() {
        let directory = tempfile::tempdir().expect("temporary config directory");
        let config_path = directory.path().join(".config.json");
        std::fs::write(
            &config_path,
            serde_json::json!({
                "projects": {
                    "E:/workspace": {
                        "hasClaudeMdExternalIncludesApproved": true
                    }
                }
            })
            .to_string(),
        )
        .expect("write approved config");
        let settings_paths = paths(directory.path());
        let project_key =
            config::project_path_for_config(&settings_paths.cwd, Some(&settings_paths.cwd));
        let mut fixture = serde_json::json!({"projects": {}});
        fixture["projects"][project_key] = serde_json::json!({
            "hasClaudeMdExternalIncludesApproved": true
        });
        std::fs::write(&config_path, fixture.to_string()).expect("write matching project key");
        assert!(external_includes_approved(&settings_paths));

        let file = File::create(&config_path).expect("reopen config as sparse file");
        file.set_len(config::MAX_PUBLIC_CONFIG_BYTES + 1)
            .expect("make config larger than the shared reader cap");
        assert!(!external_includes_approved(&settings_paths));
    }
}

#[cfg(test)]
mod workspace_context_tests {
    use super::*;

    #[test]
    fn settings_paths_for_workspace_preserves_session_sources() {
        let base = SettingsPaths::from_parts(
            r#"C:\Users\tester\.codeness"#,
            r#"C:\Users\tester\.claude"#,
            r#"C:\repo"#,
            r#"C:\ProgramData\CodeNess"#,
        );
        let base = base.with_flag(config::FlagSettings::Json(serde_json::json!({
            "includeGitInstructions": false
        })));
        let switched =
            settings_paths_for_workspace(&base, Path::new(r#"C:\repo\.worktrees\feature"#));

        assert_eq!(switched.cwd, PathBuf::from(r#"C:\repo\.worktrees\feature"#));
        assert_eq!(switched.codeness_home, base.codeness_home);
        assert_eq!(switched.legacy_home, base.legacy_home);
        assert_eq!(switched.managed_dir, base.managed_dir);
        assert_eq!(switched.flag, base.flag);
        assert_eq!(base.cwd, PathBuf::from(r#"C:\repo"#));
    }
}
