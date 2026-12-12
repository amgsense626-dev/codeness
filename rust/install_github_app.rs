//! The local half of `/install-github-app` (`setupGitHubActions.ts`): the two
//! workflow templates, the secret-name substitution and the compare URL.
//! Network and process effects live in the runner wired by `commands.rs`; this
//! module is pure so the byte-level template contract is testable.

pub const PR_TITLE: &str = "Add Claude Code GitHub Workflow";
pub const DOCS_URL: &str =
    "https://github.com/anthropics/claude-code-action/blob/main/docs/setup.md";
pub const DEFAULT_SECRET: &str = "CODENESS_API_KEY";
pub const OAUTH_SECRET: &str = "CLAUDE_CODE_OAUTH_TOKEN";

pub const WORKFLOW_PATH: &str = ".github/workflows/claude.yml";
pub const WORKFLOW_MESSAGE: &str = "Claude PR Assistant workflow";
pub const REVIEW_PATH: &str = ".github/workflows/claude-code-review.yml";
pub const REVIEW_MESSAGE: &str = "Claude Code Review workflow";

pub const WORKFLOW_CONTENT: &str = r##"name: Claude Code

on:
  issue_comment:
    types: [created]
  pull_request_review_comment:
    types: [created]
  issues:
    types: [opened, assigned]
  pull_request_review:
    types: [submitted]

jobs:
  claude:
    if: |
      (github.event_name == 'issue_comment' && contains(github.event.comment.body, '@claude')) ||
      (github.event_name == 'pull_request_review_comment' && contains(github.event.comment.body, '@claude')) ||
      (github.event_name == 'pull_request_review' && contains(github.event.review.body, '@claude')) ||
      (github.event_name == 'issues' && (contains(github.event.issue.body, '@claude') || contains(github.event.issue.title, '@claude')))
    runs-on: ubuntu-latest
    permissions:
      contents: read
      pull-requests: read
      issues: read
      id-token: write
      actions: read # Required for Claude to read CI results on PRs
    steps:
      - name: Checkout repository
        uses: actions/checkout@v4
        with:
          fetch-depth: 1

      - name: Run Claude Code
        id: claude
        uses: anthropics/claude-code-action@v1
        with:
          anthropic_api_key: ${{ secrets.CODENESS_API_KEY }}

          # This is an optional setting that allows Claude to read CI results on PRs
          additional_permissions: |
            actions: read

          # Optional: Give a custom prompt to Claude. If this is not specified, Claude will perform the instructions specified in the comment that tagged it.
          # prompt: 'Update the pull request description to include a summary of changes.'

          # Optional: Add claude_args to customize behavior and configuration
          # See https://github.com/anthropics/claude-code-action/blob/main/docs/usage.md
          # or https://code.claude.com/docs/en/cli-reference for available options
          # claude_args: '--allowed-tools Bash(gh pr:*)'

"##;

pub const CODE_REVIEW_PLUGIN_WORKFLOW_CONTENT: &str = r##"name: Claude Code Review

on:
  pull_request:
    types: [opened, synchronize, ready_for_review, reopened]
    # Optional: Only run on specific file changes
    # paths:
    #   - "src/**/*.ts"
    #   - "src/**/*.tsx"
    #   - "src/**/*.js"
    #   - "src/**/*.jsx"

jobs:
  claude-review:
    # Optional: Filter by PR author
    # if: |
    #   github.event.pull_request.user.login == 'external-contributor' ||
    #   github.event.pull_request.user.login == 'new-developer' ||
    #   github.event.pull_request.author_association == 'FIRST_TIME_CONTRIBUTOR'

    runs-on: ubuntu-latest
    permissions:
      contents: read
      pull-requests: read
      issues: read
      id-token: write

    steps:
      - name: Checkout repository
        uses: actions/checkout@v4
        with:
          fetch-depth: 1

      - name: Run Claude Code Review
        id: claude-review
        uses: anthropics/claude-code-action@v1
        with:
          anthropic_api_key: ${{ secrets.CODENESS_API_KEY }}
          plugin_marketplaces: 'https://github.com/anthropics/claude-code.git'
          plugins: 'code-review@claude-code-plugins'
          prompt: '/code-review:code-review ${{ github.repository }}/pull/${{ github.event.pull_request.number }}'
          # See https://github.com/anthropics/claude-code-action/blob/main/docs/usage.md
          # or https://code.claude.com/docs/en/cli-reference for available options

"##;

pub const PR_BODY: &str = r##"## 🤖 Installing Claude Code GitHub App

This PR adds a GitHub Actions workflow that enables Claude Code integration in our repository.

### What is Claude Code?

[Claude Code](https://claude.com/claude-code) is an AI coding agent that can help with:
- Bug fixes and improvements  
- Documentation updates
- Implementing new features
- Code reviews and suggestions
- Writing tests
- And more!

### How it works

Once this PR is merged, we'll be able to interact with Claude by mentioning @claude in a pull request or issue comment.
Once the workflow is triggered, Claude will analyze the comment and surrounding context, and execute on the request in a GitHub action.

### Important Notes

- **This workflow won't take effect until this PR is merged**
- **@claude mentions won't work until after the merge is complete**
- The workflow runs automatically whenever Claude is mentioned in PR or issue comments
- Claude gets access to the entire PR or issue context including files, diffs, and previous comments

### Security

- Our Anthropic API key is securely stored as a GitHub Actions secret
- Only users with write access to the repository can trigger the workflow
- All Claude runs are stored in the GitHub Actions run history
- Claude's default tools are limited to reading/writing files and interacting with our repo by creating comments, branches, and commits.
- We can add more allowed tools by adding them to the workflow file like:

```
allowed_tools: Bash(npm install),Bash(npm run build),Bash(npm run lint),Bash(npm run test)
```

There's more information in the [Claude Code action repo](https://github.com/anthropics/claude-code-action).

After merging this PR, let's try mentioning @claude in a comment on any PR to get started!"##;

/// `setupGitHubActions.ts:43-56`: only the API-key line changes. An OAuth
/// secret swaps the key NAME to `claude_code_oauth_token`; a custom secret
/// keeps `anthropic_api_key` and changes only `secrets.<name>`.
pub fn content_for_secret(content: &str, secret: &str) -> String {
    const DEFAULT_LINE: &str = "anthropic_api_key: ${{ secrets.CODENESS_API_KEY }}";
    if secret == OAUTH_SECRET {
        content.replace(
            DEFAULT_LINE,
            "claude_code_oauth_token: ${{ secrets.CLAUDE_CODE_OAUTH_TOKEN }}",
        )
    } else if secret != DEFAULT_SECRET {
        content.replace(
            DEFAULT_LINE,
            &format!("anthropic_api_key: ${{{{ secrets.{secret} }}}}"),
        )
    } else {
        content.to_owned()
    }
}

/// The two files a full run creates, with the commit message and content the
/// authenticated PUT carries.
pub fn workflows(secret: &str) -> [(&'static str, &'static str, String); 2] {
    [
        (
            WORKFLOW_PATH,
            WORKFLOW_MESSAGE,
            content_for_secret(WORKFLOW_CONTENT, secret),
        ),
        (
            REVIEW_PATH,
            REVIEW_MESSAGE,
            content_for_secret(CODE_REVIEW_PLUGIN_WORKFLOW_CONTENT, secret),
        ),
    ]
}

/// `setupGitHubActions.ts:285-291`: every dynamic component goes through
/// `encodeURIComponent`, including the PR title and body.
pub fn compare_url(repo: &str, base: &str, branch: &str) -> String {
    format!(
        "https://github.com/{repo}/compare/{base}...{branch}?quick_pull=1&title={}&body={}",
        crate::mcp::encode_uri_component(PR_TITLE),
        crate::mcp::encode_uri_component(PR_BODY),
    )
}

fn valid_secret_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '_')
}

fn looks_like_github_credential(value: &str) -> bool {
    ["gho_", "ghu_", "ghs_", "ghr_", "ghp_", "github_pat_"]
        .iter()
        .any(|prefix| value.starts_with(prefix))
}

fn validate_secret_token(secret: &str, token: &str) -> Result<(), SetupError> {
    if token != token.trim() {
        return Err(SetupError::Secret(
            "the secret value has leading or trailing whitespace".to_owned(),
        ));
    }
    if secret == OAUTH_SECRET && looks_like_github_credential(token) {
        return Err(SetupError::Secret(
            "refusing to use a GitHub access token as CLAUDE_CODE_OAUTH_TOKEN; \
             the workflow needs a Claude OAuth token from `codeness auth login` \
             or `codeness setup-token`"
                .to_owned(),
        ));
    }
    if secret == OAUTH_SECRET && token.starts_with("sk-ant-api") {
        return Err(SetupError::Secret(
            "refusing to use an Anthropic API key as CLAUDE_CODE_OAUTH_TOKEN; \
             the workflow's OAuth field needs a token from `codeness auth login` \
             or `codeness setup-token`"
                .to_owned(),
        ));
    }
    if token.chars().any(char::is_control) {
        return Err(SetupError::Secret(
            "the secret value contains control characters".to_owned(),
        ));
    }
    Ok(())
}

/// One `execFileNoThrow` result (`src/utils/execFileNoThrow.ts:27-44`): the
/// call never throws, so a non-zero exit is data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GhOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

pub trait GhRunner {
    fn run(&self, args: &[&str]) -> GhOutput;
}

/// Production runner. `execFileNoThrow`'s 10-minute timeout is not replicated:
/// every call here is a small API request, and a wedged `gh` is visible in the
/// process list rather than silently retried.
pub struct RealGhRunner {
    pub cwd: std::path::PathBuf,
}

impl GhRunner for RealGhRunner {
    fn run(&self, args: &[&str]) -> GhOutput {
        match std::process::Command::new("gh")
            .args(args)
            .current_dir(&self.cwd)
            .output()
        {
            Ok(output) => GhOutput {
                code: output.status.code().unwrap_or(1),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            },
            Err(error) => GhOutput {
                code: 1,
                stdout: String::new(),
                stderr: error.to_string(),
            },
        }
    }
}

pub struct SetupPlan {
    pub repo: String,
    /// `refs/heads/<branch>` this run creates.
    pub branch: String,
    pub secret: String,
    /// `None` writes workflows only (legacy's "skip secret" arm).
    pub token: Option<String>,
    /// Legacy's "Skip workflow update (configure secrets only)" arm.
    pub skip_workflow: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct SetupReport {
    pub workflows_written: Vec<&'static str>,
    pub secret_set: bool,
    pub compare_url: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SetupError {
    RepoAccess(String),
    DefaultBranch(String),
    BranchSha(String),
    CreateBranch(String),
    WorkflowConflict(&'static str),
    WorkflowCreate { path: &'static str, stderr: String },
    Secret(String),
}

impl std::fmt::Display for SetupError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RepoAccess(error) => write!(formatter, "Failed to access repository: {error}"),
            Self::DefaultBranch(error) => {
                write!(formatter, "Failed to get default branch: {error}")
            }
            Self::BranchSha(error) => write!(formatter, "Failed to get branch SHA: {error}"),
            Self::CreateBranch(error) => write!(formatter, "Failed to create branch: {error}"),
            Self::WorkflowConflict(path) => write!(
                formatter,
                "Failed to create workflow file {path}: A Claude workflow file already exists in this repository. Please remove it first or update it manually."
            ),
            Self::WorkflowCreate { path, stderr } => {
                write!(formatter, "Failed to create workflow file {path}: {stderr}")
            }
            Self::Secret(error) => write!(formatter, "Failed to set API key secret: {error}"),
        }
    }
}

fn run_ok(runner: &dyn GhRunner, args: &[&str]) -> Result<String, GhOutput> {
    let output = runner.run(args);
    if output.code == 0 {
        Ok(output.stdout.trim().to_owned())
    } else {
        Err(output)
    }
}

/// `setupGitHubActions.ts:130-300`: resolve the repo/branch, create a branch,
/// PUT both workflow files and optionally set the secret. The argv shapes are
/// the observable contract; the caller supplies the clock-derived branch name.
pub fn setup_github_actions(
    runner: &dyn GhRunner,
    plan: &SetupPlan,
) -> Result<SetupReport, SetupError> {
    use base64::Engine as _;

    if !valid_secret_name(&plan.secret) {
        return Err(SetupError::Secret(
            "secret name must match ^[a-zA-Z0-9_]+$".to_owned(),
        ));
    }
    if let Some(token) = plan.token.as_deref() {
        validate_secret_token(&plan.secret, token)?;
    }

    let repo = plan.repo.as_str();
    // Two separate `repos/<repo>` calls, as legacy makes them.
    let repo_path = format!("repos/{repo}");
    run_ok(runner, &["api", &repo_path, "--jq", ".id"])
        .map_err(|output| SetupError::RepoAccess(output.stderr))?;
    let default_branch = run_ok(runner, &["api", &repo_path, "--jq", ".default_branch"])
        .map_err(|output| SetupError::DefaultBranch(output.stderr))?;
    let sha_path = format!("repos/{repo}/git/ref/heads/{default_branch}");
    let sha = run_ok(runner, &["api", &sha_path, "--jq", ".object.sha"])
        .map_err(|output| SetupError::BranchSha(output.stderr))?;
    let refs_path = format!("repos/{repo}/git/refs");
    let ref_value = format!("ref=refs/heads/{}", plan.branch);
    let sha_value = format!("sha={sha}");
    run_ok(
        runner,
        &[
            "api", "--method", "POST", &refs_path, "-f", &ref_value, "-f", &sha_value,
        ],
    )
    .map_err(|output| SetupError::CreateBranch(output.stderr))?;

    let mut workflows_written = Vec::new();
    if !plan.skip_workflow {
        for (path, message, content) in workflows(&plan.secret) {
            let encoded = base64::engine::general_purpose::STANDARD.encode(content.as_bytes());
            let contents_path = format!("repos/{repo}/contents/{path}");
            // The existing-file lookup is deliberately non-fatal.
            let existing = runner.run(&["api", &contents_path, "--jq", ".sha"]);
            let file_sha = (existing.code == 0)
                .then(|| existing.stdout.trim().to_owned())
                .filter(|value| !value.is_empty());
            let commit_message = match &file_sha {
                Some(_) => format!("\"Update {message}\""),
                None => format!("\"{message}\""),
            };
            let mut args = vec!["api", "--method", "PUT", contents_path.as_str()];
            let content_arg = format!("content={encoded}");
            let message_arg = format!("message={commit_message}");
            let branch_arg = format!("branch={}", plan.branch);
            args.extend(["-f", message_arg.as_str(), "-f", content_arg.as_str()]);
            args.extend(["-f", branch_arg.as_str()]);
            let sha_arg = file_sha.as_ref().map(|sha| format!("sha={sha}"));
            if let Some(sha_arg) = sha_arg.as_deref() {
                args.extend(["-f", sha_arg]);
            }
            match run_ok(runner, &args) {
                Ok(_) => workflows_written.push(path),
                Err(output) => {
                    if output.stderr.contains("422") && output.stderr.contains("sha") {
                        return Err(SetupError::WorkflowConflict(path));
                    }
                    return Err(SetupError::WorkflowCreate {
                        path,
                        stderr: output.stderr,
                    });
                }
            }
        }
    }

    let secret_set = match plan.token.as_deref() {
        Some(token) if !token.is_empty() => {
            run_ok(
                runner,
                &[
                    "secret",
                    "set",
                    &plan.secret,
                    "--body",
                    token,
                    "--repo",
                    repo,
                ],
            )
            .map_err(|output| SetupError::Secret(output.stderr))?;
            true
        }
        _ => false,
    };

    Ok(SetupReport {
        workflows_written,
        secret_set,
        compare_url: compare_url(repo, &default_branch, &plan.branch),
    })
}









































































































































































































































































 
