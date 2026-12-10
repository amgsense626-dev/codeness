//! The Bash tool's model-facing description: a port of `getSimplePrompt()`
//! (`src/tools/BashTool/prompt.ts:275-369`) and the git section it appends
//! (`getCommitAndPRInstructions()`, `:42-161`).
//!
//! Branch pinned: this is an external build, so `USER_TYPE` is not `ant` and
//! `getCommitAndPRInstructions()` takes the full inline
//! "# Committing changes with git" branch, not the ant `# Git operations`
//! skills variant. The undercover prefix also needs `USER_TYPE=ant`, so it is
//! unreachable here.
//!
//! Gates a static tool description cannot see (each is pinned to its external
//! default rather than guessed):
//!
//! * `shouldIncludeGitInstructions()` (`src/utils/gitSettings.ts:13-18`) is
//!   live: [`should_include_git_instructions`] applies the same env-then-setting
//!   precedence as `src/context.ts`, and the git section is omitted entirely
//!   when it is false. Only the ant-only undercover prefix is unreachable here
//!   (`USER_TYPE` is not `ant`), matching legacy's `undercoverSection === ''`
//!   return at `prompt.ts:55`.
//! * `SandboxManager.isSandboxingEnabled()` is assumed false, the external
//!   default (`settings.sandbox.enabled` defaults to false), so
//!   `getSimpleSandboxSection()` contributes only the empty array slot that
//!   yields the two blank lines before the git section.
//! * `CLAUDE_CODE_DISABLE_BACKGROUND_TASKS` is assumed unset, so the
//!   `run_in_background` note is present.
//! * `BASH_DEFAULT_TIMEOUT_MS` / `BASH_MAX_TIMEOUT_MS` are assumed unset, so
//!   the timeout bullet advertises the legacy defaults. The runner in
//!   `shell_tools` still honours both overrides; only this text is pinned.
//! * `feature('MONITOR_TOOL')` is off in this build, so the sleep guidance
//!   carries the "poll an external process" / "keep it short" pair
//!   (`prompt.ts:324-327`). `hasEmbeddedSearchTools()` is off too, so the
//!   `find`/`grep` preference bullets are present.
//!
//! Both `getAttributionTexts()` fields are live: the commit trailer is
//! interpolated at the two commit sites (`prompt.ts:107`, `:122`) and the PR
//! trailer inside the `gh pr create` HEREDOC (`:150`), from the same
//! settings-resolved helper `/commit` and `/commit-push-pr` use.

use crate::commands::attribution_texts_for_prompt;
use std::sync::RwLock;

/// `MAX_TIMEOUT_MS` / `DEFAULT_TIMEOUT_MS` (`src/utils/timeouts.ts:2-3`).
const MAX_TIMEOUT_MS: u64 = 600_000;
const DEFAULT_TIMEOUT_MS: u64 = 120_000;

/// The session's main-loop model, as legacy's `getMainLoopModel()`
/// (`src/utils/attribution.ts:73`) answers it.
///
/// Legacy interpolates that model into the commit trailer
/// (`Co-Authored-By: Claude Sonnet 4.6 …`). The tool table is assembled before
/// any turn exists, so the production assembly stamps the parsed session model
/// here once; [`description`] falls back to the env/settings chain the
/// attribution helper already owns when no session model is set (tests).
static SESSION_MODEL: RwLock<Option<String>> = RwLock::new(None);

/// Stores the session's main-loop model for [`description`]. Called by the
/// production tool-table assembly.
pub fn set_session_model(model: Option<String>) {
    if let Ok(mut slot) = SESSION_MODEL.write() {
        *slot = model;
    }
}

/// The stamped session model, if any. Also read by the Agent/Skill dispatchers
/// as `getAgentModel`'s `parentModel` for Bedrock region inheritance
/// (`src/utils/model/agent.ts:51`); `None` before production assembly stamps it.
pub fn session_model() -> Option<String> {
    SESSION_MODEL.read().ok().and_then(|slot| slot.clone())
}

/// Production path: the same attribution texts `/commit` and `/commit-push-pr`
/// embed, substituted at both commit-trailer sites and the PR HEREDOC.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn description() -> String {
    let model = session_model();
    let texts = attribution_texts_for_prompt(model.as_deref());
    description_with_attribution(&texts.commit, &texts.pr)
}

/// Build both wire descriptions with the session's attribution and Git settings.
pub(super) fn definition(schema: serde_json::Value) -> super::ToolDefinition {
    let model = session_model();
    let texts = attribution_texts_for_prompt(model.as_deref());
    let include_git = should_include_git_instructions();
    let full = description_with_git_gate(&texts.commit, &texts.pr, include_git);
    let brief = function_description(&texts.commit, &texts.pr, include_git);
    super::ToolDefinition::new("Bash", full, schema).with_function_description(brief)
}

fn function_description(
    commit_attribution: &str,
    pr_attribution: &str,
    include_git: bool,
) -> String {
    let mut prompt = String::from(concat!(
        "Run a Bash command and return its output. The working directory persists between calls. ",
        "Shell variables and functions are local to each call. Use the available file and search tools ",
        "for reading, editing, writing and searching files. Quote paths containing spaces, use absolute ",
        "paths to preserve the working directory, and check the parent before creating files or directories. ",
        "Issue independent commands in parallel and chain dependent commands with &&. Set run_in_background ",
        "when the result can wait. Completion is reported automatically. Diagnose failures before retrying. ",
        "Check for a safer alternative before destructive Git operations. Preserve hooks and signing unless ",
        "the user expressly authorizes an exception. Prefer a new commit to amending."
    ));
    if include_git {
        prompt.push_str(concat!(
            "\nFor commits and pull requests, follow the user's request. Commit and push only when requested. ",
            "Inspect status, diff and recent commits, stage only the intended files, exclude secrets, and verify ",
            "status afterwards. Keep Git configuration intact. Destructive Git operations require explicit ",
            "authorization. Never force push to main/master. Use noninteractive commands and create a new commit ",
            "after fixing a failed hook. Skip empty commits. For a requested pull request, inspect all changes ",
            "against the base, use gh with a concise title, summary and test plan, then return its URL."
        ));
        if !commit_attribution.is_empty() {
            prompt.push_str("\nEnd the commit message with:\n");
            prompt.push_str(commit_attribution);
        }
        if !pr_attribution.is_empty() {
            prompt.push_str("\nEnd the pull request description with:\n");
            prompt.push_str(pr_attribution);
        }
    }
    prompt
}

/// The attribution-injecting renderer used by [`description`]. Tests use
/// [`description_with_git_gate`] so the user's real settings cannot decide
/// whether the git section exists.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn description_with_attribution(
    commit_attribution: &str,
    pr_attribution: &str,
) -> String {
    description_with_git_gate(
        commit_attribution,
        pr_attribution,
        should_include_git_instructions(),
    )
}

/// Legacy `shouldIncludeGitInstructions()` (`src/utils/gitSettings.ts:13-18`):
/// env truthy disables, env defined-falsy enables, otherwise
/// `includeGitInstructions` decides with an absent default of `true`. The
/// precedence itself is [`crate::context::should_include_git_instructions`], so
/// the request context and this prompt cannot disagree.
fn should_include_git_instructions() -> bool {
    let disable = std::env::var("CLAUDE_CODE_DISABLE_GIT_INSTRUCTIONS").ok();
    let setting = crate::config::SettingsPaths::resolve()
        .ok()
        .and_then(|paths| {
            include_git_instructions_setting(
                &paths,
                &crate::config::enabled_setting_sources(),
                &crate::config::local_policy_sources(&paths),
            )
        });
    crate::context::should_include_git_instructions(disable.as_deref(), setting)
}

/// The `includeGitInstructions` value from the merged settings chain, matching
/// the chain `ConversationContext::load` reads (enabled sources, then the local
/// policy set). A missing or non-boolean value is `None` so the gate's absent
/// default applies.
fn include_git_instructions_setting(
    paths: &crate::config::SettingsPaths,
    enabled: &[crate::config::SettingSource],
    policy: &crate::config::PolicySources,
) -> Option<bool> {
    crate::config::load_settings_with_errors(paths, enabled, policy, None)
        .settings
        .get("includeGitInstructions")
        .and_then(serde_json::Value::as_bool)
}

fn description_with_git_gate(
    commit_attribution: &str,
    pr_attribution: &str,
    include_git: bool,
) -> String {
    let mut prompt = String::with_capacity(if include_git { 10_500 } else { 4_000 });
    prompt.push_str(PROMPT_HEAD);
    prompt.push('\n');
    prompt.push_str(&timeout_bullet());
    prompt.push('\n');
    prompt.push_str(PROMPT_BULLETS);
    // `getSimplePrompt()` always pushes `getSimpleSandboxSection()` (here `''`,
    // sandboxing being off), so the array join leaves one newline after the
    // last bullet whether or not a git section follows. A non-empty git section
    // then contributes the second empty element and its separator: the three
    // newlines before the section. When the gate is false the array ends after
    // the empty sandbox element, exactly like legacy.
    prompt.push('\n');
    if include_git {
        prompt.push_str("\n\n");
        prompt.push_str(&commit_and_pr_instructions(
            commit_attribution,
            pr_attribution,
        ));
    }
    prompt
}

fn timeout_bullet() -> String {
    format!(
        " - You may specify an optional timeout in milliseconds (up to \
         {MAX_TIMEOUT_MS}ms / {} minutes). By default, your command will \
         timeout after {DEFAULT_TIMEOUT_MS}ms ({} minutes).",
        MAX_TIMEOUT_MS / 60_000,
        DEFAULT_TIMEOUT_MS / 60_000,
    )
}

/// The full external `getCommitAndPRInstructions()` body. Both fields of
/// `getAttributionTexts()` (`src/utils/attribution.ts:52-98`) are interpolated:
/// `commit_attribution` at the two commit sites (`prompt.ts:107`, `:122`) and
/// `pr_attribution` inside the `gh pr create` HEREDOC (`:150`), each omitted
/// entirely when empty.
fn commit_and_pr_instructions(commit_attribution: &str, pr_attribution: &str) -> String {
    let mut section = String::with_capacity(6_500);
    section.push_str(GIT_HEAD);
    if commit_attribution.is_empty() {
        section.push('.');
    } else {
        section.push_str(" ending with:\n   ");
        section.push_str(commit_attribution);
    }
    section.push('\n');
    section.push_str(GIT_BODY);
    if !commit_attribution.is_empty() {
        section.push_str("\n\n   ");
        section.push_str(commit_attribution);
    }
    section.push('\n');
    section.push_str(GIT_PR_HEAD);
    if !pr_attribution.is_empty() {
        section.push_str("\n\n");
        section.push_str(pr_attribution);
    }
    section.push('\n');
    section.push_str(GIT_PR_TAIL);
    section
}

const PROMPT_HEAD: &str = r#"Executes a given bash command and returns its output.

The working directory persists between commands, but shell state does not. The shell environment is initialized from the user's profile (bash or zsh).

IMPORTANT: Avoid using this tool to run `find`, `grep`, `cat`, `head`, `tail`, `sed`, `awk`, or `echo` commands, unless explicitly instructed or after you have verified that a dedicated tool cannot accomplish your task. Instead, use the appropriate dedicated tool as this will provide a much better experience for the user:

 - File search: Use Glob (NOT find or ls)
 - Content search: Use Grep (NOT grep or rg)
 - Read files: Use Read (NOT cat/head/tail)
 - Edit files: Use Edit (NOT sed/awk)
 - Write files: Use Write (NOT echo >/cat <<EOF)
 - Communication: Output text directly (NOT echo/printf)
While the Bash tool can do similar things, it’s better to use the built-in tools as they provide a better user experience and make it easier to review tool calls and give permission.

# Instructions
 - If your command will create new directories or files, first use this tool to run `ls` to verify the parent directory exists and is the correct location.
 - Always quote file paths that contain spaces with double quotes in your command (e.g., cd "path with spaces/file.txt")
 - Try to maintain your current working directory throughout the session by using absolute paths and avoiding usage of `cd`. You may use `cd` if the User explicitly requests it."#;

const PROMPT_BULLETS: &str = r#" - You can use the `run_in_background` parameter to run the command in the background. Only use this if you don't need the result immediately and are OK being notified when the command completes later. You do not need to check the output right away - you'll be notified when it finishes. You do not need to use '&' at the end of the command when using this parameter.
 - When issuing multiple commands:
  - If the commands are independent and can run in parallel, make multiple Bash tool calls in a single message. Example: if you need to run "git status" and "git diff", send a single message with two Bash tool calls in parallel.
  - If the commands depend on each other and must run sequentially, use a single Bash call with '&&' to chain them together.
  - Use ';' only when you need to run commands sequentially but don't care if earlier commands fail.
  - DO NOT use newlines to separate commands (newlines are ok in quoted strings).
 - For git commands:
  - Prefer to create a new commit rather than amending an existing commit.
  - Before running destructive operations (e.g., git reset --hard, git push --force, git checkout --), consider whether there is a safer alternative that achieves the same goal. Only use destructive operations when they are truly the best approach.
  - Never skip hooks (--no-verify) or bypass signing (--no-gpg-sign, -c commit.gpgsign=false) unless the user has explicitly asked for it. If a hook fails, investigate and fix the underlying issue.
 - Avoid unnecessary `sleep` commands:
  - Do not sleep between commands that can run immediately — just run them.
  - If your command is long running and you would like to be notified when it finishes — use `run_in_background`. No sleep needed.
  - Do not retry failing commands in a sleep loop — diagnose the root cause.
  - If waiting for a background task you started with `run_in_background`, you will be notified when it completes — do not poll.
  - If you must poll an external process, use a check command (e.g. `gh run view`) rather than sleeping first.
  - If you must sleep, keep the duration short (1-5 seconds) to avoid blocking the user."#;

const GIT_HEAD: &str = r#"# Committing changes with git

Only create commits when requested by the user. If unclear, ask first. When the user asks you to create a new git commit, follow these steps carefully:

You can call multiple tools in a single response. When multiple independent pieces of information are requested and all commands are likely to succeed, run multiple tool calls in parallel for optimal performance. The numbered steps below indicate which commands should be batched in parallel.

Git Safety Protocol:
- NEVER update the git config
- NEVER run destructive git commands (push --force, reset --hard, checkout ., restore ., clean -f, branch -D) unless the user explicitly requests these actions. Taking unauthorized destructive actions is unhelpful and can result in lost work, so it's best to ONLY run these commands when given direct instructions 
- NEVER skip hooks (--no-verify, --no-gpg-sign, etc) unless the user explicitly requests it
- NEVER run force push to main/master, warn the user if they request it
- CRITICAL: Always create NEW commits rather than amending, unless the user explicitly requests a git amend. When a pre-commit hook fails, the commit did NOT happen — so --amend would modify the PREVIOUS commit, which may result in destroying work or losing previous changes. Instead, after hook failure, fix the issue, re-stage, and create a NEW commit
- When staging files, prefer adding specific files by name rather than using "git add -A" or "git add .", which can accidentally include sensitive files (.env, credentials) or large binaries
- NEVER commit changes unless the user explicitly asks you to. It is VERY IMPORTANT to only commit when explicitly asked, otherwise the user will feel that you are being too proactive

1. Run the following bash commands in parallel, each using the Bash tool:
  - Run a git status command to see all untracked files. IMPORTANT: Never use the -uall flag as it can cause memory issues on large repos.
  - Run a git diff command to see both staged and unstaged changes that will be committed.
  - Run a git log command to see recent commit messages, so that you can follow this repository's commit message style.
2. Analyze all staged changes (both previously staged and newly added) and draft a commit message:
  - Summarize the nature of the changes (eg. new feature, enhancement to an existing feature, bug fix, refactoring, test, docs, etc.). Ensure the message accurately reflects the changes and their purpose (i.e. "add" means a wholly new feature, "update" means an enhancement to an existing feature, "fix" means a bug fix, etc.).
  - Do not commit files that likely contain secrets (.env, credentials.json, etc). Warn the user if they specifically request to commit those files
  - Draft a concise (1-2 sentences) commit message that focuses on the "why" rather than the "what"
  - Ensure it accurately reflects the changes and their purpose
3. Run the following commands in parallel:
   - Add relevant untracked files to the staging area.
   - Create the commit with a message"#;

const GIT_BODY: &str = r#"   - Run git status after the commit completes to verify success.
   Note: git status depends on the commit completing, so run it sequentially after the commit.
4. If the commit fails due to pre-commit hook: fix the issue and create a NEW commit

Important notes:
- NEVER run additional commands to read or explore code, besides git bash commands
- NEVER use the TodoWrite or Agent tools
- DO NOT push to the remote repository unless the user explicitly asks you to do so
- IMPORTANT: Never use git commands with the -i flag (like git rebase -i or git add -i) since they require interactive input which is not supported.
- IMPORTANT: Do not use --no-edit with git rebase commands, as the --no-edit flag is not a valid option for git rebase.
- If there are no changes to commit (i.e., no untracked files and no modifications), do not create an empty commit
- In order to ensure good formatting, ALWAYS pass the commit message via a HEREDOC, a la this example:
<example>
git commit -m "$(cat <<'EOF'
   Commit message here."#;

const GIT_PR_HEAD: &str = r#"   EOF
   )"
</example>

# Creating pull requests
Use the gh command via the Bash tool for ALL GitHub-related tasks including working with issues, pull requests, checks, and releases. If given a Github URL use the gh command to get the information needed.

IMPORTANT: When the user asks you to create a pull request, follow these steps carefully:

1. Run the following bash commands in parallel using the Bash tool, in order to understand the current state of the branch since it diverged from the main branch:
   - Run a git status command to see all untracked files (never use -uall flag)
   - Run a git diff command to see both staged and unstaged changes that will be committed
   - Check if the current branch tracks a remote branch and is up to date with the remote, so you know if you need to push to the remote
   - Run a git log command and `git diff [base-branch]...HEAD` to understand the full commit history for the current branch (from the time it diverged from the base branch)
2. Analyze all changes that will be included in the pull request, making sure to look at all relevant commits (NOT just the latest commit, but ALL commits that will be included in the pull request!!!), and draft a pull request title and summary:
   - Keep the PR title short (under 70 characters)
   - Use the description/body for details, not the title
3. Run the following commands in parallel:
   - Create new branch if needed
   - Push to remote with -u flag if needed
   - Create PR using gh pr create with the format below. Use a HEREDOC to pass the body to ensure correct formatting.
<example>
gh pr create --title "the pr title" --body "$(cat <<'EOF'
## Summary
<1-3 bullet points>

## Test plan
[Bulleted markdown checklist of TODOs for testing the pull request...]"#;

const GIT_PR_TAIL: &str = r#"EOF
)"
</example>

Important:
- DO NOT use the TodoWrite or Agent tools
- Return the PR URL when you're done, so the user can see it

# Other common operations
- View comments on a Github PR: gh api repos/foo/bar/pulls/123/comments"#;









































































































































































































 
