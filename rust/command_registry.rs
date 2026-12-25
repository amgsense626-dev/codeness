//! Built-in and project-local slash command discovery. Markdown commands and
//! skills render prompts; neither executes Markdown or shell substitutions.
use crate::commands::{BUILTIN_COMMANDS, CommandSpec, CommandType, SlashGates, find_command};
use anyhow::{Context, Result, bail};
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

const MAX_COMMAND_BYTES: u64 = 64 * 1024;
const MAX_DIRECTORY_DEPTH: usize = 4;
const MAX_CHANGELOG_BYTES: u64 = 2 * 1024 * 1024;
const CONTEXT_SEARCH_COMMAND: &str = "context-search";
pub const CHANGELOG_URL: &str = "https://github.com/anthropics/claude-code/blob/main/CHANGELOG.md";

const LOCAL_COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "bypass",
        aliases: &[],
        kind: CommandType::Local,
    },
    // CodeNess extension, not a legacy slash command: legacy has no
    // `name: 'commands'` registration, but the same catalogue is what `/help`
    // and the `Skill` tool consume. It is a harmless read-only listing kept
    // advertised. `/commands` predates this note as a Rust-only convenience.
    CommandSpec {
        name: "commands",
        aliases: &[],
        kind: CommandType::Local,
    },
    CommandSpec {
        name: "skills",
        aliases: &[],
        kind: CommandType::Local,
    },
    // CodeNess extension, not a legacy slash command: no `name: 'pwd'` in
    // `src/commands`. Prints the current working directory; harmless superset.
    CommandSpec {
        name: "pwd",
        aliases: &[],
        kind: CommandType::Local,
    },
    // NOT an invention: legacy's `/version` lives in
    // `INTERNAL_ONLY_COMMANDS` (`src/commands.ts:241`) behind
    // `USER_TYPE === 'ant'` (`src/commands/version.ts:18`). It is registered
    // here and gated from the advertised surfaces by
    // [`is_advertised`], not removed.
    CommandSpec {
        name: "version",
        aliases: &[],
        kind: CommandType::Local,
    },
];

/// The availability bucket a built-in command declares in its legacy
/// `index.ts` (`availability: ['claude-ai']` etc.).
///
/// Kept as a name lookup instead of a `CommandSpec` field so the 90-odd
/// registrations stay untouched and the rule lives next to the other gating
/// tables in this module.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AvailabilityRequirement {
    Any,
    ClaudeAi,
    ClaudeAiOrConsole,
}

fn availability_requirement(name: &str) -> AvailabilityRequirement {
    match name {
        // `availability: ['claude-ai']`
        "chrome" | "desktop" | "install-slack-app" | "upgrade" | "usage" | "voice"
        | "web-setup" => AvailabilityRequirement::ClaudeAi,
        // `availability: ['claude-ai', 'console']`
        "fast" | "install-github-app" => AvailabilityRequirement::ClaudeAiOrConsole,
        _ => AvailabilityRequirement::Any,
    }
}

/// The CodeNess extensions gated behind `CODENESS_SHOW_EXTENSIONS=1`.
/// `/bypass` is instead offered by default for explicit local TUI use.
fn is_rust_extension(name: &str) -> bool {
    matches!(name, "commands" | "history" | "install" | "pwd")
}

/// The runtime inputs legacy's `getCommands()` consults after the build-time
/// array membership check.
///
/// `builtInCommandNames()` is the unfiltered array; the human-facing palette
/// (`/help`, the `/` typeahead, `/commands`) uses `getCommands()`, which also
/// applies `meetsAvailabilityRequirement()` and `isCommandEnabled()`
/// (`src/commands.ts:484-493`). Keeping those inputs in one value makes the
/// catalog deterministic in tests and keeps `std::env` reads out of every
/// predicate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandContext {
    pub gates: SlashGates,
    pub claude_ai_subscriber: bool,
    pub claude_ai_enterprise: bool,
    /// A first-party Console API-key session: not claude.ai, not a 3P cloud,
    /// and pointed at `api.anthropic.com`.
    pub console_available: bool,
    /// Bedrock / Vertex / Foundry: legacy removes `/login` and `/logout`
    /// entirely (`src/commands.ts:341`).
    pub third_party: bool,
}

impl Default for CommandContext {
    /// A plain external API-key session on the first-party API, with every
    /// optional gate at its legacy default. Tests that need ant, subscriber,
    /// remote or 3P behavior use the constructors below.
    fn default() -> Self {
        Self::external_console()
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl CommandContext {
    pub fn external_console() -> Self {
        let mut gates = SlashGates::default();
        gates.keybindings_disabled = true;
        Self {
            gates,
            claude_ai_subscriber: false,
            claude_ai_enterprise: false,
            console_available: true,
            third_party: false,
        }
    }

    /// An API key pointed at a gateway / OpenAI-compatible / Gemini endpoint:
    /// `console` availability is false, so `/fast` and `/install-github-app`
    /// disappear exactly as legacy's `isFirstPartyAnthropicBaseUrl()` arm does.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn external_custom_endpoint() -> Self {
        Self {
            console_available: false,
            ..Self::external_console()
        }
    }

    pub fn external_subscriber() -> Self {
        Self {
            claude_ai_subscriber: true,
            console_available: false,
            ..Self::external_console()
        }
    }

    pub fn internal_user() -> Self {
        let mut value = Self::external_console();
        value.gates.internal_user = true;
        value
    }

    pub fn remote_api_key() -> Self {
        let mut value = Self::external_console();
        value.gates.remote_mode = true;
        value
    }

    pub fn third_party() -> Self {
        Self {
            third_party: true,
            console_available: false,
            ..Self::external_console()
        }
    }

    /// Resolve the live process state. `auth::stored_subscriber_flags_from_process`
    /// is the same seam `isClaudeAISubscriber()` uses elsewhere in the port; a
    /// missing/corrupt `oauth.json` reads as an API-key session.
    pub fn current() -> Self {
        let gates = SlashGates::from_env();
        let (claude_ai_subscriber, claude_ai_enterprise) =
            crate::auth::stored_subscriber_flags_from_process();
        let third_party = process_uses_third_party();
        let console_available =
            !claude_ai_subscriber && !third_party && process_is_first_party_console();
        Self {
            gates,
            claude_ai_subscriber,
            claude_ai_enterprise,
            console_available,
            third_party,
        }
    }

    fn availability_ok(&self, name: &str) -> bool {
        match availability_requirement(name) {
            AvailabilityRequirement::Any => true,
            AvailabilityRequirement::ClaudeAi => self.claude_ai_subscriber,
            AvailabilityRequirement::ClaudeAiOrConsole => {
                self.claude_ai_subscriber || self.console_available
            }
        }
    }

    /// Legacy's `isCommandEnabled()` for the commands whose `isEnabled()` is not
    /// already covered by build-time gating.
    fn enabled(&self, name: &str) -> bool {
        match name {
            // `isEnabled: () => USER_TYPE === 'ant'`
            "files" | "tag" => self.gates.internal_user,
            // `isEnabled: () => getIsRemoteMode()`
            "session" => self.gates.remote_mode,
            "bypass" => !self.gates.remote_mode,
            "compact" => !self.gates.compact_disabled,
            "doctor" => !self.gates.doctor_disabled,
            "keybindings" => !self.gates.keybindings_disabled,
            "fast" => !self.gates.fast_mode_disabled,
            "install-github-app" => !self.gates.install_github_app_disabled,
            // Legacy removes both commands from COMMANDS() under 3P services.
            "login" => !self.third_party && !self.gates.login_disabled,
            "logout" => !self.third_party && !self.gates.logout_disabled,
            "upgrade" => !self.gates.upgrade_disabled && !self.claude_ai_enterprise,
            // `feedback/index.ts:12-23`: no 3P cloud, no internal user, not
            // disabled, and not an essential-traffic-only session.
            "feedback" => {
                !self.third_party
                    && !self.gates.feedback_disabled
                    && !self.gates.essential_traffic_only
                    && !self.gates.internal_user
            }
            // GrowthBook-gated surfaces with local operator stand-ins.
            "advisor" => self.gates.advisor_configurable,
            "think-back" => self.gates.thinkback_enabled,
            "ultrareview" => self.gates.ultrareview_enabled,
            // `isOverageProvisioningAllowed()` requires a claude.ai OAuth
            // credential with an overage-capable billing type. The CLI's
            // stored subscriber flag is the closest available signal; the
            // billing-type leg stays conservative (subscriber only).
            "extra-usage" => !self.gates.extra_usage_disabled && self.claude_ai_subscriber,
            "privacy-settings" => self.claude_ai_subscriber,
            "remote-env" => self.claude_ai_subscriber,
            // `isEnabled: isSupportedPlatform` (darwin / win32 x64). This build
            // is Windows-only, so x64 is the only arm that can be true.
            "desktop" => cfg!(all(windows, target_arch = "x86_64")),
            name if is_rust_extension(name) => self.gates.rust_extensions_visible,
            _ => true,
        }
    }

    /// Legacy's display-only `isHidden` getters that depend on live state.
    /// Commands removed by `isEnabled()` are absent from `is_advertised`
    /// already, so they are not repeated here.
    pub fn is_hidden(&self, name: &str) -> bool {
        is_legacy_hidden(name)
            // `cost/index.ts:12`: subscribers see cost breakdowns elsewhere.
            || (name == "cost" && self.claude_ai_subscriber)
            // `passes/index.ts:17`: gated on the cached referral eligibility.
            || (name == "passes" && !self.gates.passes_available)
            // `terminalSetup/index.ts:19`: native CSI-u terminals do not need
            // the Shift+Enter setup command.
            || (name == "terminal-setup" && terminal_supports_csi_u())
    }

    /// `meetsAvailabilityRequirement()` + `isCommandEnabled()` on top of the
    /// existing build-time membership check. This is the set `getCommands()`
    /// hands to `/help`, `/commands` and the typeahead.
    pub fn is_advertised(&self, command: &CommandSpec) -> bool {
        is_advertised_for(command, self.gates.internal_user)
            && self.availability_ok(command.name)
            && self.enabled(command.name)
    }

    /// Whether a human-facing advertiser should show the command. This is
    /// `is_advertised` minus the live `isHidden` getters.
    pub fn is_visible(&self, command: &CommandSpec) -> bool {
        self.is_advertised(command) && !self.is_hidden(command.name)
    }
}

fn process_uses_third_party() -> bool {
    [
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
    ]
    .iter()
    .any(|name| {
        std::env::var(name)
            .ok()
            .is_some_and(|value| crate::config::is_env_truthy(&value))
    })
}

/// `isFirstPartyAnthropicBaseUrl()` for the console availability arm.
///
/// The resolver applies persisted provider endpoints to the process
/// environment before the TUI builds its catalog, so `ANTHROPIC_BASE_URL` is
/// the same value the client will use. Any compat/OpenAI/Gemini route is a
/// gateway by construction and fails the first-party test even when it leaves
/// the Anthropic variable unset.
fn process_is_first_party_console() -> bool {
    for name in [
        "CLAUDE_CODE_COMPATIBLE_API_PROVIDER",
        "OPENAI_BASE_URL",
        "GEMINI_BASE_URL",
        "CODENESS_BASE_URL",
    ] {
        if std::env::var_os(name).is_some_and(|value| !value.is_empty()) {
            return false;
        }
    }
    for name in ["CODENESS_API_FORMAT", "CODENESS_PROVIDER"] {
        if let Ok(value) = std::env::var(name) {
            let value = value.trim().to_ascii_lowercase();
            if !value.is_empty() && value != "anthropic" {
                return false;
            }
        }
    }
    match std::env::var("ANTHROPIC_BASE_URL") {
        Ok(value) if !value.trim().is_empty() => reqwest::Url::parse(value.trim())
            .map(|url| crate::api::is_first_party_base_url(&url))
            .unwrap_or(false),
        _ => true,
    }
}

fn terminal_supports_csi_u() -> bool {
    matches!(
        std::env::var("TERM_PROGRAM").as_deref(),
        Ok("ghostty" | "kitty" | "iTerm.app" | "WezTerm")
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredCommand {
    pub name: String,
    pub aliases: Vec<String>,
    pub description: String,
    pub source: String,
    pub kind: CommandType,
    pub availability: Availability,
    /// Legacy's `argumentHint` (`src/types/command.ts` declares the optional
    /// field; `PromptInput` paints it gray after a completed `/name`). `&'static str` because
    /// every value is a literal declared in `src/commands/<name>/index.ts`;
    /// only built-ins can carry one, so discovery of Markdown/skill/plugin/MCP
    /// commands leaves it `None`.
    pub argument_hint: Option<&'static str>,
}

impl DiscoveredCommand {
    fn builtin(command: &CommandSpec, availability: Availability) -> Self {
        Self {
            name: command.name.to_owned(),
            aliases: command
                .aliases
                .iter()
                .map(|alias| (*alias).to_owned())
                .collect(),
            description: builtin_description(command.name),
            source: "builtin".to_owned(),
            kind: command.kind,
            availability,
            argument_hint: builtin_argument_hint(command.name),
        }
    }

    /// Whether this entry was advertised by an MCP server.
    pub fn is_mcp(&self) -> bool {
        self.source == MCP_COMMAND_SOURCE
    }

    /// Whether legacy hides this catalog entry from a human-facing advertiser.
    ///
    /// Answers the question in the shape the surfaces that hold a
    /// `DiscoveredCommand` need it: the flag is a fact about the static built-in
    /// registry, so an entry that did not come from there (`source != "builtin"`
    /// — a skill, plugin command, project Markdown command or MCP prompt) is
    /// never hidden by it. Those carry their own `userInvocable` gate, applied
    /// at discovery.
    pub fn is_hidden_from_user(&self) -> bool {
        if self.source != "builtin" {
            return false;
        }
        is_legacy_hidden(&self.name)
    }
}

/// Help text for a built-in command. Text matches the legacy `description`
/// field verbatim wherever the Rust command performs the same operation.
/// Commands whose Rust behaviour deliberately differs (read-only listings
/// instead of interactive editors, explicitly unavailable flows) describe the
/// Rust behaviour instead and are listed in the migration's remaining work.
///
/// `pub(crate)` because `completion` now renders its script from these names and
/// labels (`crate::commands::completion_command`); a second, hand-typed copy of
/// the same text is what let five zsh labels go stale before commit 7dc3cf0.
pub(crate) fn builtin_description(name: &str) -> String {
    // `/sandbox` is the one legacy command whose `description` is a live getter
    // (src/commands/sandbox-toggle/index.ts:7-37), so it is computed from the
    // real host and settings instead of a static string.
    if name == "sandbox" {
        return crate::commands::sandbox_description();
    }
    match name {
        "help" | "commands" => "Show help and available commands",
        "skills" => "List available skills",
        "clear" => "Clear conversation history and free up context",
        "exit" => "Exit the REPL",
        "pwd" => "Print the current directory",
        "version" => {
            "Print the version this session is running (not what autoupdate downloaded)"
        }
        "doctor" => "Diagnose and verify your Claude Code installation and settings",
        "agents" => "Manage agent configurations",
        "memory" => "Edit Claude memory files",
        "hooks" => "View hook configurations for tool events",
        "cost" => "Show the total cost and duration of the current session",
        "stats" => "Show your Claude Code usage statistics and activity",
        "usage" => "Show plan usage limits",
        "init" => "Initialize a new CLAUDE.md file with codebase documentation",
        "review" => "Review a pull request",
        "security-review" => {
            "Complete a security review of the pending changes on the current branch"
        }
        "statusline" => "Set up Claude Code's status line UI",
        "init-verifiers" => {
            "Create verifier skill(s) for automated verification of code changes"
        }
        "insights" => "Generate a report analyzing your Claude Code sessions",
        "commit" => "Create a git commit",
        "commit-push-pr" => "Commit, push, and open a PR",
        "session" => "Show the current session identifier",
        "branch" => "Create a branch of the current conversation at this point",
        "model" => {
            return format!(
                "Set the AI model for Claude Code (currently {})",
                current_model_label()
            );
        }
        "resume" => "Resume a previous conversation",
        "config" => "Open config panel",
        "export" => "Export the current conversation to a file or clipboard",
        "rename" => "Rename the current conversation",
        "copy" => "Copy Claude's last response to clipboard (or /copy N for the Nth-latest)",
        "provider" => "View and manage compatible API providers",
        "status" => {
            "Show Claude Code status including version, model, account, API connectivity, and tool statuses"
        }
        "release-notes" => "View release notes",
        "context" => "Visualize current context usage as a colored grid",
        CONTEXT_SEARCH_COMMAND => "Search context from past workspace sessions",
        "diff" => "View uncommitted changes and per-turn diffs",
        "files" => "List all files currently in context",
        "output-style" => "Deprecated: use /config to change output style",
        "compact" => {
            "Clear conversation history but keep a summary in context. Optional: /compact [instructions for summarization]"
        }
        "plan" => "Enable plan mode or view the current session plan",
        "bypass" => "Show or change permission prompt bypass for this session (local TUI only)",
        "effort" => "Set effort level for model usage",
        "permissions" => "Manage allow & deny tool permission rules",
        "history" => "Search recent user prompts",
        "add-model" => "Add a model to a provider saved model list",
        "remove-model" => "Remove a model from a provider saved model list",
        "tag" => "Toggle a searchable tag on the current session",
        "rewind" => "Restore the code and/or conversation to a previous point",
        "login" => "Sign in with your Anthropic account",
        "logout" => "Sign out from your Anthropic account",
        "mcp" => "Manage MCP servers",
        "plugin" => "Manage Claude Code plugins",
        "theme" => "Change the theme",
        "vim" => "Toggle between Vim and Normal editing modes",
        "tasks" => "List and manage background tasks",
        "add-dir" => "Add a new working directory",
        "keybindings" => "Open or create your keybindings configuration file",
        "terminal-setup" => "Install Shift+Enter key binding for newlines",
        "upgrade" => "Upgrade to Max for higher rate limits and more Opus",
        "feedback" => "Submit feedback about Claude Code",
        "ide" => "Manage IDE integrations and show status",
        // Wave commands: descriptions are the legacy `description` field of
        // each command module, verbatim.
        "advisor" => "Configure the advisor model",
        "color" => "Set the prompt bar color for this session",
        "heapdump" => "Dump the JS heap to ~/Desktop",
        "fuck" => "Wipe local Claude Code auth, custom API config, and session history",
        "install-slack-app" => "Install the Claude Slack app",
        // `src/commands/chrome/index.ts:6` — the declared `description`, verbatim.
        "chrome" => "Claude in Chrome (Beta) settings",
        "mobile" => "Show QR code to download the Claude mobile app",
        "model-selection" => {
            return format!(
                "Configure Fast / Balance / Quality model mappings ({})",
                model_tier_description()
            );
        }
        "reload-plugins" => "Activate pending plugin changes in the current session",
        "pr-comments" => "Get comments from a GitHub pull request",
        "voice" => "Toggle voice mode",
        // `src/commands/remote-setup/index.ts:8-10` — the declared
        // `description`, verbatim. (The command's legacy registration name is
        // `web-setup`, not `remote-setup`.)
        "web-setup" => "Setup Claude Code on the web (requires connecting your GitHub account)",
        "fast" => "Toggle fast mode (Opus 4.6 only)",
        "extra-usage" => "Configure extra usage to keep working when limits are hit",
        "agents-platform" => {
            "Reserved internal command. This restored build keeps the command visible but does not include the original agents platform backend."
        }
        "privacy-settings" => "View and update your privacy settings",
        "remote-env" => "Configure the default remote environment for teleport sessions",
        "bridge-kick" => "Inject bridge failure states for manual recovery testing",
        "remote-control" => "Connect this terminal for remote-control sessions",
        "ultrareview" => "~10–20 min · Finds and verifies bugs in your branch. Runs in Claude Code on the web. See https://code.claude.com/docs/en/claude-code-on-the-web",
        "thinkback-play" => "Play the thinkback animation",
        "think-back" => "Your 2025 Claude Code Year in Review",
        "install-github-app" => "Set up Claude GitHub Actions for a repository",
        "install" => "Install Claude Code native build",
        // Wave 2 commands: descriptions are the legacy `description` field of
        // each command module, verbatim. `/passes` resolves its description
        // through a cached-reward getter (`passes/index.ts:10-16`); with no
        // cache the legacy value is the no-reward variant below.
        "desktop" => "Continue the current session in Claude Desktop",
        "passes" => "Share a free week of Claude Code with friends",
        "rate-limit-options" => "Show options when rate limit is reached",
        "brief" => "Toggle brief-only mode",
        // Wave 5 commands: descriptions are the legacy `description` field,
        // verbatim. `/btw` is `src/commands/btw/index.ts:6-7`; `/ultraplan` is
        // `src/commands/ultraplan.tsx:464` (an interpolated template whose
        // `~10–30 min · …` prefix and CCR terms URL are legacy's own text).
        "btw" => "Ask a quick side question without interrupting the main conversation",
        "ultraplan" => "~10–30 min · Claude Code on the web drafts an advanced plan you can edit and approve. See https://code.claude.com/docs/en/claude-code-on-the-web",
        _ => "Built-in slash command",
    }
    .to_owned()
}

/// `getMainLoopModel()`'s display name for the `/model` getter description.
///
/// Precedence is the one the TUI's identity already uses: `ANTHROPIC_MODEL`,
/// then the persisted provider row, then the compiled default. A corrupt or
/// absent config degrades to the default rather than hiding the command.
fn current_model_label() -> String {
    let model = ["ANTHROPIC_MODEL", "CODENESS_MODEL"]
        .iter()
        .find_map(|name| {
            std::env::var(name)
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        })
        .or_else(provider_model_from_config)
        .unwrap_or_else(|| "claude-sonnet-4-6".to_owned());
    crate::api::render_model_name(&model)
}

fn provider_model_from_config() -> Option<String> {
    let home = crate::config::codeness_home()?;
    let config = read_codeness_config_document(&home.join("config.json"))?;
    let current_id = config
        .get("current_provider_id")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty());
    if let Some(providers) = config
        .get("providers")
        .and_then(serde_json::Value::as_array)
    {
        if let Some(model) = providers
            .iter()
            .find(|provider| {
                current_id.is_some_and(|id| {
                    provider.get("id").and_then(serde_json::Value::as_str) == Some(id)
                })
            })
            .or_else(|| {
                // No selected id: the store's `current()` row is the first
                // provider in every writer in this tree.
                providers.first()
            })
            .and_then(|provider| provider.get("model"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return Some(model.to_owned());
        }
    }
    config
        .get("model")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// `/model-selection`'s getter (`src/commands/model-selection/index.ts:11-36`).
///
/// `modelSelection` is not migrated into the Rust settings schema, so the
/// tiebreak is the one the current config can prove: an explicit model setting
/// renders bare, otherwise the resolved default renders `(default)`, and an
/// unconfigured tier renders `Default`.
fn model_tier_description() -> String {
    let config = crate::config::codeness_home()
        .and_then(|home| read_codeness_config_document(&home.join("config.json")));
    let explicit = std::env::var("ANTHROPIC_MODEL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            config
                .as_ref()
                .and_then(|value| value.get("model"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .filter(|value| !value.trim().is_empty())
        });
    let active = match explicit {
        Some(model) => crate::commands::render_model_setting(&model),
        None => format!("{} (default)", current_model_label()),
    };
    let tier = |name: &str| {
        config
            .as_ref()
            .and_then(|value| value.get("modelSelection"))
            .and_then(|value| value.get(name))
            .and_then(|value| {
                value
                    .as_str()
                    .or_else(|| value.get("model").and_then(serde_json::Value::as_str))
            })
            .map(crate::commands::render_model_setting)
            .unwrap_or_else(|| "Default".to_owned())
    };
    format!(
        "Active {active} · Fast {} · Balance {} · Quality {}",
        tier("fast"),
        tier("balance"),
        tier("quality")
    )
}

/// Read the user config through the shared file-handle size guard. These
/// display-only consumers intentionally remain tolerant: a missing, malformed,
/// unreadable, or oversized document simply falls back to their existing
/// environment/catalog defaults.
fn read_codeness_config_document(path: &Path) -> Option<serde_json::Value> {
    let bytes = crate::config_transaction::read_bounded_document(
        path,
        crate::config::MAX_PUBLIC_CONFIG_BYTES,
        "configuration",
    )
    .ok()
    .flatten()?;
    serde_json::from_slice(&bytes).ok()
}

#[cfg(test)]
mod config_read_bounds_tests {
    use super::{read_codeness_config_document, skill_usage_book_from_config};
    use std::fs::File;

    #[test]
    fn oversized_user_config_uses_the_existing_tolerant_fallback() {
        let directory = tempfile::tempdir().expect("temporary config directory");
        let path = directory.path().join("config.json");
        File::create(&path)
            .expect("create sparse config fixture")
            .set_len(crate::config::MAX_PUBLIC_CONFIG_BYTES + 1)
            .expect("extend sparse config fixture");

        assert!(read_codeness_config_document(&path).is_none());
    }

    #[test]
    fn oversized_skill_usage_config_uses_the_existing_empty_book_fallback() {
        let directory = tempfile::tempdir().expect("temporary config directory");
        let path = directory.path().join(".claude.json");
        File::create(&path)
            .expect("create sparse config fixture")
            .set_len(crate::config::MAX_PUBLIC_CONFIG_BYTES + 1)
            .expect("extend sparse config fixture");

        assert!(skill_usage_book_from_config(&path).usage.is_empty());
    }
}

/// Legacy's `argumentHint` for a built-in command, verbatim from the module
/// that declares it (`src/commands/<name>/index.ts`, `src/commands/advisor.ts`,
/// `src/commands/ultraplan.tsx`). This is the single source the TUI and the
/// typeahead read (T3-A §7.4); a command that declares no `argumentHint` —
/// `theme`, `agents`, `permissions`, `config`, `hooks`, `help`, … — returns
/// `None` and renders no hint, exactly as legacy does.
///
/// `&'static str` because every declared value is a literal; nothing is
/// computed. A command whose legacy module later gains a hint needs one line
/// here, and `DiscoveredCommand::builtin` picks it up for every consumer.
///
/// `/rewind` declares `argumentHint: ''` (`src/commands/rewind/index.ts:7`).
/// Legacy gates the hint on truthiness (`BaseTextInput.tsx` renders
/// `argumentHint && …`), so the empty string means "no hint" and is absent
/// here rather than mapped to `Some("")`, which would paint two spaces.
pub(crate) fn builtin_argument_hint(name: &str) -> Option<&'static str> {
    Some(match name {
        "add-dir" => "<path>",
        "add-model" => "[provider-number] [model-id]",
        "advisor" => "[<model>|off]",
        "branch" => "[name]",
        "bridge" => "[name]",
        "btw" => "<question>",
        "bypass" => "[on|off]",
        "color" => "<color|default>",
        "compact" => "<optional custom summarization instructions>",
        "effort" => "[low|medium|high|max|auto]",
        "export" => "[filename]",
        "fast" => "[on|off]",
        "feedback" => "[report]",
        "ide" => "[open]",
        "install" => "[options]",
        "mcp" => "[enable|disable [server-name]]",
        "model" => "[model]",
        "plan" => "[open|<description>]",
        "provider" => "[info|use|add|rename|remove]",
        "remove-model" => "[provider-number] [model-id]",
        "rename" => "[name]",
        "resume" => "[conversation id or search term]",
        "sandbox" => "exclude \"command pattern\"",
        "tag" => "<tag-name>",
        "ultraplan" => "<prompt>",
        _ => return None,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Availability {
    Ready,
    Unavailable(&'static str),
}

/// The source marker a discovered command carries when an MCP server advertised
/// it. Legacy flags the same commands with `source: 'mcp'` and
/// `isMcp: true` (`src/services/mcp/client.ts:2058-2066`), and
/// `isMcpCommand` recognizes them by that flag or by the `mcp__` name prefix
/// (`src/services/mcp/utils.ts:254-256`).
pub const MCP_COMMAND_SOURCE: &str = "mcp";

/// A prompt advertised by a connected MCP server, normalized into the command
/// shape legacy builds at `src/services/mcp/client.ts:2047-2090`.
///
/// Both identifiers are kept because legacy keeps both: `name` is the wire
/// format `mcp__{server}__{prompt}` (`findCommand` matches it directly, and
/// permission rules are written against it), while the slash-visible name is
/// `userFacingName()`, `{server}:{prompt} (MCP)` -- the programmatic prompt
/// name rather than `title`, because a space in a title would break the
/// literal-space slash parser (`src/utils/slashCommandParsing.ts:45-50`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpPromptCommand {
    /// Legacy `Command.name`: `mcp__{server}__{prompt}`.
    pub name: String,
    /// Server that advertised the prompt.
    pub server: String,
    /// Prompt name as the server itself knows it (legacy `prompt.name`).
    pub native_name: String,
    /// Legacy `description`: `prompt.description ?? ''`, verbatim.
    pub description: String,
    /// Legacy `hasUserSpecifiedDescription`: the server actually sent one.
    pub has_user_specified_description: bool,
    /// Legacy `argNames`, in the order the server declared the arguments.
    pub arg_names: Vec<String>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl McpPromptCommand {
    /// Legacy `userFacingName()` / the name the user types: `{server}:{prompt} (MCP)`.
    pub fn slash_name(&self) -> String {
        format!("{}:{} (MCP)", self.server, self.native_name)
    }

    /// Legacy `getPromptForCommand` only ever maps argument words onto declared
    /// names, so a prompt with no declared arguments takes none.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn accepts_arguments(&self) -> bool {
        !self.arg_names.is_empty()
    }

    /// Zip the argument words onto the declared names, matching legacy
    /// `zipObject(argNames, args.split(' '))` (`client.ts:2068-2073`): extra
    /// names become `None`, extra words are dropped, and the split is on
    /// literal spaces like the slash parser's own.
    pub fn argument_pairs(&self, arguments: &str) -> Vec<(String, Option<String>)> {
        let words: Vec<&str> = if arguments.is_empty() {
            Vec::new()
        } else {
            arguments.split(' ').collect()
        };
        self.arg_names
            .iter()
            .enumerate()
            .map(|(index, name)| {
                (
                    name.clone(),
                    words.get(index).map(|word| (*word).to_owned()),
                )
            })
            .collect()
    }
}

/// The seam a live MCP layer uses to publish the prompt commands it discovered
/// and to resolve one of them to prompt content.
///
/// The command registry never connects a server, never lists a prompt and
/// never parses a config: it asks this source, and no source means no MCP
/// commands. That is what keeps a host with no MCP server connected from
/// advertising prompts that do not exist -- the phantom the repository guards
/// against everywhere (see `discover_plugin_commands_with_dirs`, which only
/// admits components it can prove live inside the plugin root).
pub trait McpPromptSource: Send + Sync {
    /// Prompts to advertise as slash commands right now. An implementation that
    /// has nothing connected returns an empty list, and nothing is advertised.
    fn prompt_commands(&self) -> Vec<McpPromptCommand>;

    /// Legacy `getPromptForCommand(args)` (`client.ts:2067-2088`): fetch the
    /// prompt with the zipped arguments and return its message content as
    /// normalized API content blocks (`{"type":"text","text":…}`,
    /// `{"type":"image",…}` -- the same shape `mcp::normalize_prompt_result`
    /// produces).
    fn fetch_prompt(
        &self,
        command: &McpPromptCommand,
        arguments: &str,
    ) -> Result<Vec<serde_json::Value>>;
}

/// The installed prompt source, if any. Held module-wide exactly like the
/// `/btw` runner and the `/ultraplan` launcher in `rust/commands.rs`: the slash
/// dispatcher has no MCP registry of its own to thread through, and an empty
/// slot is the honest "nothing discovered yet" signal rather than a fake list.
static MCP_PROMPT_SOURCE: std::sync::RwLock<Option<std::sync::Arc<dyn McpPromptSource>>> =
    std::sync::RwLock::new(None);

/// Install the MCP prompt source, returning the previous one so the caller can
/// restore it. Nothing in the CLI calls this yet; see
/// `.loop/handoff/lane13-mcp-commands.md` for the wiring.
pub fn set_mcp_prompt_source(
    source: Option<std::sync::Arc<dyn McpPromptSource>>,
) -> Option<std::sync::Arc<dyn McpPromptSource>> {
    let mut slot = MCP_PROMPT_SOURCE.write().unwrap_or_else(|p| p.into_inner());
    std::mem::replace(&mut *slot, source)
}

/// The installed MCP prompt source, if any.
pub fn mcp_prompt_source() -> Option<std::sync::Arc<dyn McpPromptSource>> {
    MCP_PROMPT_SOURCE
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
}

/// Normalize one MCP prompt into a catalog entry.
fn mcp_prompt_to_command(prompt: &McpPromptCommand) -> DiscoveredCommand {
    DiscoveredCommand {
        name: prompt.slash_name(),
        // The wire name stays resolvable: legacy `findCommand` matches
        // `_.name === commandName` as well as `getCommandName(_)`
        // (`src/commands.ts:696-706`), so `/mcp__server__prompt` works too.
        aliases: vec![prompt.name.clone()],
        description: prompt.description.clone(),
        source: MCP_COMMAND_SOURCE.to_owned(),
        kind: CommandType::Prompt,
        availability: Availability::Ready,
        argument_hint: None,
    }
}

/// The MCP commands `source` advertises right now, in slash-name order.
pub fn mcp_prompt_commands(source: Option<&dyn McpPromptSource>) -> Vec<DiscoveredCommand> {
    let mut commands = source
        .map(|source| {
            source
                .prompt_commands()
                .iter()
                .map(mcp_prompt_to_command)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    commands.sort_by(|left, right| left.name.cmp(&right.name));
    commands
}

pub fn lookup(name: &str) -> Option<(&'static CommandSpec, Availability)> {
    let command =
        find_command(name, BUILTIN_COMMANDS).or_else(|| find_command(name, LOCAL_COMMANDS))?;
    // `/context-search` and `/workspace` are regular compatibility commands,
    // but this port does not have their handlers yet. Keep their classification
    // and explicit unavailable result instead of letting them reach the generic
    // missing-handler fallback.
    let availability = if matches!(command.name, CONTEXT_SEARCH_COMMAND | "workspace") {
        Availability::Unavailable("command handler is not implemented")
    } else {
        Availability::Ready
    };
    Some((command, availability))
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn available_names() -> impl Iterator<Item = &'static str> {
    let context = CommandContext::current();
    BUILTIN_COMMANDS
        .iter()
        .chain(LOCAL_COMMANDS)
        .filter(move |command| context.is_advertised(command))
        .filter(|command| {
            lookup(command.name).is_some_and(|(_, state)| state == Availability::Ready)
        })
        .map(|command| command.name)
}

/// The advertised built-in names plus every alias they declare, sorted and
/// deduplicated. This is the set legacy's `builtInCommandNames()`
/// (`src/commands.ts:356-359`) enumerates — names *and* aliases — for the
/// current gating state, so a missing alias or a command that should have been
/// filtered out both show up here rather than only at dispatch time.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn advertised_names_and_aliases() -> Vec<&'static str> {
    advertised_names_for(&CommandContext::current())
}

/// [`advertised_names_and_aliases`] against an explicit runtime context.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn advertised_names_for(context: &CommandContext) -> Vec<&'static str> {
    let mut names = BUILTIN_COMMANDS
        .iter()
        .chain(LOCAL_COMMANDS)
        .filter(|command| context.is_advertised(command))
        .flat_map(|command| std::iter::once(command.name).chain(command.aliases.iter().copied()))
        .collect::<Vec<_>>();
    names.sort_unstable();
    names.dedup();
    names
}

/// The names and aliases a human-facing advertiser should offer: the
/// [`advertised_names_and_aliases`] set minus legacy's display-only `isHidden`
/// commands.
///
/// Legacy keeps these two lists separate on purpose — `builtInCommandNames()`
/// (`src/commands.ts:356-359`) is built from the un-hidden array and is what the
/// SDK `slash_commands` wire reports, while `/help` and the typeahead each
/// re-filter it with `!cmd.isHidden`. The shell-completion generator is a CodeNess
/// surface with no legacy counterpart, and it prints a menu for a human to pick
/// from, so it follows the human-facing list.
pub fn shown_names_and_aliases() -> Vec<&'static str> {
    shown_names_for(&CommandContext::current())
}

/// [`shown_names_and_aliases`] against an explicit runtime context.
pub fn shown_names_for(context: &CommandContext) -> Vec<&'static str> {
    let mut names = BUILTIN_COMMANDS
        .iter()
        .chain(LOCAL_COMMANDS)
        .filter(|command| context.is_visible(command))
        .flat_map(|command| std::iter::once(command.name).chain(command.aliases.iter().copied()))
        .collect::<Vec<_>>();
    names.sort_unstable();
    names.dedup();
    names
}

/// Expand the legacy local `/review [PR]` prompt. The actual repository/PR
/// inspection remains model/tool-driven, matching the TypeScript command.
pub fn review_prompt(arguments: &str) -> String {
    format!(
        r"You are an expert code reviewer. Follow these steps:

1. Use the PR number below when it is present. If it is empty, run `gh pr list --state open --json number,title,headRefName --limit 100`. If there are no open pull requests, report that and stop. If exactly one is listed, select it. If several are listed, ask the user which number to review and wait for their choice before running another PR command. Never guess which PR to review.
2. Once a PR number is selected, run `gh pr view <number>` and `gh pr diff <number>` for that same number.
3. Analyze the changes and provide a concise but thorough review covering:
   - what the PR does
   - correctness, code quality, and project conventions
   - performance and security risks
   - test coverage and concrete improvements

Format the review with clear sections and actionable bullet points.

PR number: {}",
        arguments.trim()
    )
}

#[cfg(test)]
mod review_prompt_tests {
    use super::{review_prompt, security_review_prompt};
    use std::path::Path;
    use std::process::Command;

    fn git(repo: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .expect("git must be installed for the repository regression suite");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    #[test]
    fn review_prompt_resolves_missing_and_explicit_pull_request_numbers() {
        let missing_number = review_prompt("  ");
        assert!(
            missing_number
                .contains("gh pr list --state open --json number,title,headRefName --limit 100")
        );
        assert!(missing_number.contains(
            "If several are listed, ask the user which number to review and wait for their choice"
        ));
        assert!(missing_number.contains("Never guess which PR to review."));
        assert!(missing_number.contains("PR number: "));

        let explicit_number = review_prompt("  42  ");
        assert!(explicit_number.contains("gh pr view <number>"));
        assert!(explicit_number.contains("gh pr diff <number>"));
        assert!(explicit_number.ends_with("PR number: 42"));
    }

    #[test]
    fn security_review_prompt_expands_local_git_evidence() {
        let repo = tempfile::tempdir().expect("temporary repository");
        let repo_path = repo.path();
        git(repo_path, &["init", "-b", "main"]);
        git(repo_path, &["config", "user.name", "Fixture Reviewer"]);
        git(
            repo_path,
            &["config", "user.email", "fixture@example.invalid"],
        );

        std::fs::create_dir_all(repo_path.join("src")).expect("create fixture source directory");
        std::fs::write(repo_path.join("src/base.rs"), "pub fn base() {}\n")
            .expect("write base source");
        git(repo_path, &["add", "src/base.rs"]);
        git(repo_path, &["commit", "-m", "base fixture"]);
        let base = git(repo_path, &["rev-parse", "HEAD"]);
        let base = base.trim();
        git(repo_path, &["update-ref", "refs/remotes/origin/main", base]);
        git(
            repo_path,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        );

        std::fs::write(
            repo_path.join("src/change.rs"),
            "pub fn security_review_fixture() {}\n",
        )
        .expect("write changed source");
        git(repo_path, &["add", "src/change.rs"]);
        git(repo_path, &["commit", "-m", "Add fixture change"]);

        let expanded = security_review_prompt(repo_path).expect("expand local review prompt");
        assert!(expanded.contains("On branch main"), "{expanded}");
        assert!(expanded.contains("src/change.rs"), "{expanded}");
        assert!(expanded.contains("Add fixture change"), "{expanded}");
        assert!(
            expanded.contains("+pub fn security_review_fixture() {}"),
            "{expanded}"
        );
        assert!(!expanded.contains("!`"), "raw inline shell block remains");
        assert!(!expanded.contains("```!"), "raw fenced shell block remains");
    }
}

/// The legacy `/security-review` Markdown, verbatim: the frontmatter grant and
/// the `!` blocks that inline the branch's git context.
const SECURITY_REVIEW_MARKDOWN: &str = include_str!("prompts/security_review.md");

/// Expand the legacy local `/security-review` prompt. The `!` blocks run the
/// same read-only git commands legacy inlines; the frontmatter `allowed-tools`
/// grant gates them.
pub fn security_review_prompt(project: &Path) -> Result<String> {
    let body = crate::markdown_config::split_frontmatter(SECURITY_REVIEW_MARKDOWN)
        .map(|(_, body)| body)
        .ok_or_else(|| anyhow::anyhow!("security-review Markdown has no frontmatter"))?;
    let allowed_tools = crate::markdown_config::parse_slash_command_tools_from_frontmatter(
        crate::markdown_config::frontmatter_field(SECURITY_REVIEW_MARKDOWN, "allowed-tools")
            .as_ref(),
    );
    crate::prompt_shell::expand_shell_blocks(body.trim(), &allowed_tools, project)
        .map_err(|error| anyhow::anyhow!(error.message))
}

pub fn statusline_prompt(arguments: &str) -> String {
    let request = if arguments.trim().is_empty() {
        "Configure my statusLine from my shell PS1 configuration"
    } else {
        arguments.trim()
    };
    format!(
        "Create an Agent with subagent_type \"statusline-setup\" and the prompt \"{request}\". \
         Use only the configured agent, Read, and settings-edit capabilities; report what \
         would be changed before applying it."
    )
}

pub fn init_verifiers_prompt() -> &'static str {
    r"Use the repository inspection and file tools to create one or more verifier skills under `.claude/skills/` for functional verification of this project.

First detect distinct project areas and their application types (CLI, web UI, API, or other). Identify real start commands, URLs, readiness signals, and existing verification tools from manifests, README, CI, and configuration. Do not invent commands.

For each area that benefits from verification, create a folder whose name contains `verifier` and a `SKILL.md` with concise project context, setup, authentication requirements, exact verification steps, PASS/FAIL reporting, cleanup, and a minimal self-update rule for changed commands or readiness signals.

Do not create verifiers for ordinary unit tests or typechecking. Do not install packages, modify credentials, or claim a verifier was created unless the file was actually written and validated."
}

/// The legacy `/init` command is a model prompt, not a local file-write
/// success path. The interactive questionnaire variant remains separate.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn init_prompt() -> &'static str {
    r"Please analyze this codebase and create or improve a CLAUDE.md file for future Claude Code sessions.

Include concrete repository-specific guidance: common build, test, and lint commands (including focused tests), high-level architecture, non-obvious workflow constraints, and important instructions from README.md, AGENTS.md, .cursor/rules, or .github/copilot-instructions.md when present.

Do not invent commands or generic software advice. If CLAUDE.md already exists, preserve useful content and propose focused improvements rather than overwriting it blindly. Prefix the file with:

# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository."
}

/// Render release notes from a local changelog cache when one is available.
///
/// The legacy command fetches the upstream changelog asynchronously and then
/// reads a cache on subsequent invocations. Rust keeps this path deliberately
/// offline and read-only: it checks an explicitly supplied changelog, a
/// project-local `CHANGELOG.md`, and the Rust cache location. If no readable
/// cache exists, callers should retain the upstream link fallback rather than
/// claiming that notes were loaded.
pub fn release_notes_text(project: &Path) -> String {
    let mut candidates = Vec::new();
    if let Some(path) = std::env::var_os("CODENESS_CHANGELOG_PATH") {
        candidates.push(PathBuf::from(path));
    }
    candidates.push(project.join("CHANGELOG.md"));
    candidates.push(project.join(".codeness/cache/changelog.md"));
    candidates.push(project.join(".claude/cache/changelog.md"));
    if let Some(config_dir) = release_notes_config_dir() {
        candidates.push(config_dir.join("cache/changelog.md"));
    }
    release_notes_from_candidates(candidates)
}

fn release_notes_from_candidates(candidates: impl IntoIterator<Item = PathBuf>) -> String {
    let mut seen = HashSet::new();
    for path in candidates {
        let key = path.to_string_lossy().to_ascii_lowercase();
        if !seen.insert(key) {
            continue;
        }
        let Ok(contents) =
            read_bounded_markdown_text(&path, MAX_CHANGELOG_BYTES, "changelog exceeds 2 MiB")
        else {
            continue;
        };
        let notes = parse_release_notes(&contents);
        if !notes.is_empty() {
            return format_release_notes(&notes);
        }
    }

    format!("See the full changelog at: {CHANGELOG_URL}")
}

fn release_notes_config_dir() -> Option<PathBuf> {
    std::env::var_os("CODENESS_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| crate::config::home_dir().map(|path| path.join(".codeness")))
}

fn parse_release_notes(contents: &str) -> Vec<(String, Vec<String>)> {
    let mut sections = Vec::<(String, Vec<String>)>::new();
    let mut current: Option<(String, Vec<String>)> = None;
    for line in contents.lines() {
        if let Some(version) = line.strip_prefix("## ") {
            if let Some(section) = current.take() {
                if !section.1.is_empty() {
                    sections.push(section);
                }
            }
            let version = version
                .split_once(" - ")
                .map(|(value, _)| value)
                .unwrap_or(version)
                .trim();
            if !version.is_empty() {
                current = Some((version.to_owned(), Vec::new()));
            }
            continue;
        }
        let Some((_, notes)) = current.as_mut() else {
            continue;
        };
        let Some(note) = line.trim().strip_prefix("- ") else {
            continue;
        };
        let note = note.trim();
        if !note.is_empty() {
            notes.push(note.to_owned());
        }
    }
    if let Some(section) = current {
        if !section.1.is_empty() {
            sections.push(section);
        }
    }

    sections.sort_by(|left, right| compare_release_versions(&left.0, &right.0));
    sections
}

fn compare_release_versions(left: &str, right: &str) -> std::cmp::Ordering {
    let left_parts = release_version_parts(left);
    let right_parts = release_version_parts(right);
    left_parts.cmp(&right_parts).then_with(|| left.cmp(right))
}

fn release_version_parts(version: &str) -> Vec<u64> {
    version
        .trim_start_matches(['v', 'V'])
        .split(|character: char| !character.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .map(|part| part.parse::<u64>().unwrap_or(0))
        .collect()
}

fn format_release_notes(notes: &[(String, Vec<String>)]) -> String {
    notes
        .iter()
        .map(|(version, entries)| {
            format!(
                "Version {version}:\n{}",
                entries
                    .iter()
                    .map(|entry| format!("· {entry}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Return fresh slash suggestions for a partially typed command. Matching is
/// case-sensitive, consistent with dispatch, and aliases are included once.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn suggestions(project: &Path, prefix: &str) -> Vec<DiscoveredCommand> {
    suggestions_with_plugins(project, prefix, &[])
}

/// Return fresh slash suggestions, including prompt-only components from
/// session-scoped plugin directories.
///
/// Built-ins legacy marks `isHidden` are dropped — that is what the typeahead's
/// own filter does (`src/hooks/useTypeahead.tsx:381`,
/// `src/utils/suggestions/commandSuggestions.ts:36,310`) — with one exception
/// carried over from legacy as well: a hidden command is still offered when the
/// typed text is its exact name and no visible command shares that spelling
/// (`commandSuggestions.ts:386-394,481-484`). A bare prefix is not an exact
/// match, so `/heapd` suggests nothing while `/heapdump` still surfaces the
/// command that a user who already knows the name clearly meant to run.
pub fn suggestions_with_plugins(
    project: &Path,
    prefix: &str,
    plugin_dirs: &[PathBuf],
) -> Vec<DiscoveredCommand> {
    suggestions_in(&CommandContext::current(), project, prefix, plugin_dirs)
}

/// [`suggestions_with_plugins`] against an explicit runtime context.
pub fn suggestions_in(
    context: &CommandContext,
    project: &Path,
    prefix: &str,
    plugin_dirs: &[PathBuf],
) -> Vec<DiscoveredCommand> {
    let prefix = prefix.strip_prefix('/').unwrap_or(prefix);
    let commands = catalog_with_plugins_in(context, project, plugin_dirs);
    suggestion_rows_from_catalog_for(context, &commands, prefix)
        .into_iter()
        .map(|row| row.command)
        .collect()
}

/// [`suggestions_with_plugins`] over an already-built catalog.
///
/// The ranking is legacy's `generateCommandSuggestions`
/// (`src/utils/suggestions/commandSuggestions.ts:292-488`): exact name, exact
/// alias, name/alias prefix, name/alias contains, then description-word
/// matches. Legacy feeds the same strings to Fuse, so a name or description
/// that contains the query is a valid match even when it is not a prefix
/// (`/fi` → `update-config`, `config`, `init`, `memory`, `export`). The
/// exact-name escape hatch for a hidden command, the shorter-prefix
/// preference, the usage tiebreak and the grouped bare-`/` order come from the
/// generator below.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn suggestions_from_catalog(
    commands: &[DiscoveredCommand],
    prefix: &str,
) -> Vec<DiscoveredCommand> {
    suggestions_from_catalog_for(&CommandContext::current(), commands, prefix)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn suggestions_from_catalog_for(
    context: &CommandContext,
    commands: &[DiscoveredCommand],
    prefix: &str,
) -> Vec<DiscoveredCommand> {
    suggestion_rows_from_catalog_for(context, commands, prefix)
        .into_iter()
        .map(|suggestion| suggestion.command)
        .collect()
}

/// The full typeahead rows (display text + tag + description) for a catalog.
///
/// This is the seam the TUI needs for legacy's row shape: `displayText`
/// includes the `(alias)` spelling when the query matched an alias, `tag` is
/// reserved for legacy's workflow source, and `description` already carries
/// `formatDescriptionWithSource`'s `(bundled)` / `(plugin)` suffix.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn suggestion_rows_from_catalog(
    commands: &[DiscoveredCommand],
    prefix: &str,
) -> Vec<CommandSuggestion> {
    suggestion_rows_from_catalog_for(&CommandContext::current(), commands, prefix)
}

fn suggestion_rows_from_catalog_for(
    context: &CommandContext,
    commands: &[DiscoveredCommand],
    prefix: &str,
) -> Vec<CommandSuggestion> {
    // `formatCommand` appends a space; `hasCommandArgs` treats a trailing
    // space as "no arguments yet", so the query still trims to `prefix`.
    let input = format_command(prefix);
    let usage = skill_usage_book_for_current_home();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    generate_command_suggestions(&input, commands, &usage, now_ms)
        .into_iter()
        .filter(|suggestion| suggestable(context, &suggestion.command, prefix))
        .collect()
}

/// Build the typeahead rows for a project under the live runtime context.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn suggestion_rows(
    project: &Path,
    prefix: &str,
    plugin_dirs: &[PathBuf],
) -> Vec<CommandSuggestion> {
    suggestion_rows_in(&CommandContext::current(), project, prefix, plugin_dirs)
}

/// Build the typeahead rows under an explicit runtime context.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn suggestion_rows_in(
    context: &CommandContext,
    project: &Path,
    prefix: &str,
    plugin_dirs: &[PathBuf],
) -> Vec<CommandSuggestion> {
    let prefix = prefix.strip_prefix('/').unwrap_or(prefix);
    suggestion_rows_from_catalog_for(
        context,
        &catalog_with_plugins_in(context, project, plugin_dirs),
        prefix,
    )
}

// ---------------------------------------------------------------------------
// Typeahead suggestions — `src/utils/suggestions/`
// ---------------------------------------------------------------------------

/// `SKILL_USAGE_DEBOUNCE_MS` (`skillUsageTracking.ts:3`): sub-minute
/// granularity cannot move a 7-day half-life, so a second record inside the
/// window is dropped before it reaches the store.
pub const SKILL_USAGE_DEBOUNCE_MS: u64 = 60_000;

const DAY_MS: f64 = 86_400_000.0;
/// `getSkillUsageScore`'s "halve every 7 days" (`skillUsageTracking.ts:50-51`).
const SKILL_USAGE_HALF_LIFE_DAYS: f64 = 7.0;
/// `Math.max(recencyFactor, 0.1)` (`:54`): an old but heavily used skill never
/// drops to zero.
const MIN_RECENCY_FACTOR: f64 = 0.1;
/// The bare-`/` list takes the top five recently used skills
/// (`commandSuggestions.ts:324`).
const MAX_RECENT_SKILLS: usize = 5;

/// One `skillUsage` entry (`src/utils/config.ts:500`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SkillUsage {
    pub usage_count: u64,
    pub last_used_at_ms: u64,
}

/// The `skillUsage` map plus the process-lifetime debounce cache
/// (`skillUsageTracking.ts:7`).
///
/// Pure and caller-owned: this port has no `skillUsage` field in its global
/// config yet, so nothing records into the live typeahead. The book is the
/// whole ranking input, which is what makes the ranker testable and what a
/// `recordSkillUsage` call site (the `Skill` tool) will pass once the config
/// field is ported. See the lane report for that residual.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SkillUsageBook {
    usage: BTreeMap<String, SkillUsage>,
    last_write_ms: BTreeMap<String, u64>,
}

impl SkillUsageBook {
    /// `recordSkillUsage`: increment the count, stamp `lastUsedAt`, and return
    /// `false` when the 60 s debounce swallowed the call.
    pub fn record(&mut self, skill_name: &str, now_ms: u64) -> bool {
        if let Some(last) = self.last_write_ms.get(skill_name)
            && now_ms.saturating_sub(*last) < SKILL_USAGE_DEBOUNCE_MS
        {
            return false;
        }
        self.last_write_ms.insert(skill_name.to_owned(), now_ms);
        let entry = self
            .usage
            .entry(skill_name.to_owned())
            .or_insert(SkillUsage {
                usage_count: 0,
                last_used_at_ms: now_ms,
            });
        entry.usage_count += 1;
        entry.last_used_at_ms = now_ms;
        true
    }

    pub fn get(&self, skill_name: &str) -> Option<SkillUsage> {
        self.usage.get(skill_name).copied()
    }

    /// `getSkillUsageScore`: `count * max(0.5^(days/7), 0.1)`.
    pub fn score(&self, skill_name: &str, now_ms: u64) -> f64 {
        let Some(usage) = self.get(skill_name) else {
            return 0.0;
        };
        let days_since_use = now_ms.saturating_sub(usage.last_used_at_ms) as f64 / DAY_MS;
        let recency = 0.5f64
            .powf(days_since_use / SKILL_USAGE_HALF_LIFE_DAYS)
            .max(MIN_RECENCY_FACTOR);
        usage.usage_count as f64 * recency
    }

    pub fn from_value(value: &serde_json::Value) -> Self {
        let mut book = Self::default();
        let Some(entries) = value.as_object() else {
            return book;
        };
        for (name, entry) in entries {
            let Some(usage_count) = entry.get("usageCount").and_then(serde_json::Value::as_u64)
            else {
                continue;
            };
            let Some(last_used_at_ms) = entry.get("lastUsedAt").and_then(serde_json::Value::as_u64)
            else {
                continue;
            };
            book.usage.insert(
                name.clone(),
                SkillUsage {
                    usage_count,
                    last_used_at_ms,
                },
            );
        }
        book
    }

    pub fn to_value(&self) -> serde_json::Value {
        let entries = self
            .usage
            .iter()
            .map(|(name, usage)| {
                (
                    name.clone(),
                    serde_json::json!({
                        "usageCount": usage.usage_count,
                        "lastUsedAt": usage.last_used_at_ms,
                    }),
                )
            })
            .collect::<serde_json::Map<_, _>>();
        serde_json::Value::Object(entries)
    }
}

fn skill_usage_file() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR") {
        return Some(PathBuf::from(dir).join(".claude.json"));
    }
    if let Some(dir) = std::env::var_os("CODENESS_CONFIG_DIR") {
        return Some(PathBuf::from(dir).join(".claude.json"));
    }
    crate::config::codeness_home().map(|home| home.join(".claude.json"))
}

pub fn skill_usage_book_for_current_home() -> SkillUsageBook {
    let Some(path) = skill_usage_file() else {
        return SkillUsageBook::default();
    };
    skill_usage_book_from_config(&path)
}

fn skill_usage_book_from_config(path: &Path) -> SkillUsageBook {
    let Some(document) = read_codeness_config_document(path) else {
        return SkillUsageBook::default();
    };
    SkillUsageBook::from_value(
        document
            .get("skillUsage")
            .unwrap_or(&serde_json::Value::Null),
    )
}

/// `recordSkillUsage` (`skillUsageTracking.ts:13-40`) for this port's native
/// global config. The debounce is process-local, so two calls inside one
/// minute update the in-memory book once.
pub fn record_skill_usage(skill_name: &str) {
    static LAST_WRITE: std::sync::LazyLock<std::sync::Mutex<BTreeMap<String, u64>>> =
        std::sync::LazyLock::new(|| std::sync::Mutex::new(BTreeMap::new()));
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0);
    let Ok(mut last_write) = LAST_WRITE.lock() else {
        return;
    };
    if last_write
        .get(skill_name)
        .is_some_and(|last| now_ms.saturating_sub(*last) < SKILL_USAGE_DEBOUNCE_MS)
    {
        return;
    }
    let Some(path) = skill_usage_file() else {
        return;
    };

    // Read, increment and commit under the same cross-process document lock.
    // Persisting a process-local full-book snapshot here could erase skill
    // counts another process added after this process first loaded its book.
    if record_skill_usage_in_file(&path, skill_name, now_ms).is_ok() {
        last_write.insert(skill_name.to_owned(), now_ms);
    }
}

fn record_skill_usage_in_file(path: &Path, skill_name: &str, now_ms: u64) -> Result<()> {
    crate::config::update_global_config(
        path,
        &crate::config::default_global_config(),
        None,
        |document| {
            let mut book = SkillUsageBook::from_value(
                document
                    .get("skillUsage")
                    .unwrap_or(&serde_json::Value::Null),
            );
            // The caller owns debounce state; this book is reconstructed from
            // the latest locked document so concurrent processes never lose
            // each other's increments.
            let _ = book.record(skill_name, now_ms);
            document["skillUsage"] = book.to_value();
            Ok(())
        },
    )?;
    Ok(())
}

#[cfg(test)]
mod skill_usage_record_tests {
    use super::record_skill_usage_in_file;
    use std::{fs, path::PathBuf, sync::Arc, thread};

    #[test]
    fn record_skill_usage_increments_the_latest_locked_document() {
        let root = tempfile::tempdir().expect("temporary config directory");
        let path = root.path().join(".claude.json");
        fs::write(
            &path,
            r#"{"keepMe":{"value":true},"skillUsage":{"demo":{"usageCount":2,"lastUsedAt":50}}}"#,
        )
        .expect("write initial config");

        record_skill_usage_in_file(&path, "demo", 123).expect("record skill usage");

        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).expect("read updated config"))
                .expect("parse updated config");
        assert_eq!(saved["keepMe"]["value"], true);
        assert_eq!(saved["skillUsage"]["demo"]["usageCount"], 3);
        assert_eq!(saved["skillUsage"]["demo"]["lastUsedAt"], 123);
    }

    #[test]
    fn concurrent_skill_usage_records_do_not_overwrite_each_other() {
        let root = tempfile::tempdir().expect("temporary config directory");
        let path = root.path().join(".claude.json");
        fs::write(
            &path,
            r#"{"skillUsage":{"demo":{"usageCount":0,"lastUsedAt":0}}}"#,
        )
        .expect("write initial config");
        let path = Arc::new(path);
        let workers = 8;
        let threads = (0..workers)
            .map(|index| {
                let path = Arc::clone(&path);
                thread::spawn(move || {
                    record_skill_usage_in_file(&path, "demo", 100 + index)
                        .expect("record concurrent skill usage");
                })
            })
            .collect::<Vec<_>>();
        for worker in threads {
            worker.join().expect("join skill usage writer");
        }

        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(path.as_ref()).expect("read updated config"))
                .expect("parse updated config");
        assert_eq!(saved["skillUsage"]["demo"]["usageCount"], workers);
        let last_used = saved["skillUsage"]["demo"]["lastUsedAt"]
            .as_u64()
            .expect("lastUsedAt remains an unsigned integer");
        assert!((100..100 + workers).contains(&last_used));
    }

    #[test]
    fn oversized_skill_usage_document_is_not_replaced() {
        let root = tempfile::tempdir().expect("temporary config directory");
        let path = PathBuf::from(root.path().join(".claude.json"));
        let file = fs::File::create(&path).expect("create sparse config");
        file.set_len(crate::config::MAX_PUBLIC_CONFIG_BYTES + 1)
            .expect("make config exceed reader cap");

        assert!(record_skill_usage_in_file(&path, "demo", 123).is_err());
        assert_eq!(
            fs::metadata(&path).expect("read original metadata").len(),
            crate::config::MAX_PUBLIC_CONFIG_BYTES + 1
        );
    }
}

pub fn command_is_prompt(project: &Path, name: &str) -> bool {
    catalog(project)
        .iter()
        .any(|command| command.name == name && command.kind == CommandType::Prompt)
}

/// One rendered typeahead row (`SuggestionItem` in
/// `PromptInputFooterSuggestions.tsx`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandSuggestion {
    /// `getCommandId` (`commandSuggestions.ts:233-244`). The `prompt` arm keys
    /// on the command's `source`; this port's prompt source is the manifest
    /// path, and a plugin skill's is `plugin:<name>`, so the id is unique per
    /// loader record even though the legacy setting-source label is not
    /// recoverable here.
    pub id: String,
    /// `/name` plus ` (alias)` only when the user typed the alias
    /// (`commandSuggestions.ts:265-287`).
    pub display_text: String,
    /// `'workflow'` in legacy. Rust's `CommandType` has no workflow arm, so
    /// this is always `None`; the field exists so a caller never has to guess.
    pub tag: Option<&'static str>,
    /// `formatDescriptionWithSource` plus the `(arguments: …)` suffix.
    pub description: String,
    pub command: DiscoveredCommand,
}

fn command_type_str(kind: CommandType) -> &'static str {
    match kind {
        CommandType::Local => "local",
        CommandType::LocalJsx => "local-jsx",
        CommandType::Prompt => "prompt",
    }
}

fn command_id(command: &DiscoveredCommand) -> String {
    if command.kind == CommandType::Prompt {
        if let Some(plugin) = command.source.strip_prefix("plugin:") {
            return format!("{}:plugin:{plugin}", command.name);
        }
        return format!("{}:{}", command.name, command.source);
    }
    format!("{}:{}", command.name, command_type_str(command.kind))
}

/// `formatDescriptionWithSource` (`src/commands.ts:736-762`). A file-backed
/// prompt command's legacy source is a settings layer (`projectSettings` etc.)
/// and renders `(Project)`; this port stores the manifest path instead, which
/// is not a user-facing label, so those rows keep the bare description. A
/// plugin source does carry its plugin name and is rendered verbatim.
pub(crate) fn description_with_source(command: &DiscoveredCommand) -> String {
    if command.kind != CommandType::Prompt {
        return command.description.clone();
    }
    if let Some(plugin) = command.source.strip_prefix("plugin:") {
        return format!("({plugin}) {}", command.description);
    }
    match command.source.as_str() {
        "builtin" | "mcp" => command.description.clone(),
        "bundled" => format!("{} (bundled)", command.description),
        _ => command.description.clone(),
    }
}

/// The rank classes of `commandSuggestions.ts:417-466`, in comparator order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum MatchTier {
    NameExact,
    AliasExact,
    NamePrefix,
    AliasPrefix,
    Fuzzy,
}

fn match_tier(command: &DiscoveredCommand, query: &str) -> Option<MatchTier> {
    if query.is_empty() {
        return None;
    }
    let name = command.name.to_lowercase();
    let aliases: Vec<String> = command
        .aliases
        .iter()
        .map(|alias| alias.to_lowercase())
        .collect();
    if name == query {
        return Some(MatchTier::NameExact);
    }
    if aliases.iter().any(|alias| alias == query) {
        return Some(MatchTier::AliasExact);
    }
    if name.starts_with(query) {
        return Some(MatchTier::NamePrefix);
    }
    if aliases.iter().any(|alias| alias.starts_with(query)) {
        return Some(MatchTier::AliasPrefix);
    }
    // Everything below the explicit prefix tiers is Fuse's fuzzy score
    // (`commandSuggestions.ts:396-467`). The score is the product of weighted
    // per-key bitap-like scores, so a perfect whole-word description hit can
    // outrank a mid-name substring exactly as it does upstream.
    fuzzy_command_score(command, query).map(|_| MatchTier::Fuzzy)
}

/// `cleanWord` (`commandSuggestions.ts:532`): lowercase, ASCII alphanumerics
/// only. `"Use the tool"` indexes as `["use", "the", "tool"]`.
fn description_words(command: &DiscoveredCommand) -> Vec<String> {
    command
        .description
        .split(' ')
        .map(|word| {
            word.to_lowercase()
                .chars()
                .filter(|character| character.is_ascii_alphanumeric())
                .collect::<String>()
        })
        .filter(|word| !word.is_empty())
        .collect()
}

/// Fuse's raw key weights for `generateCommandSuggestions`
/// (`commandSuggestions.ts:47-77`: name 3, parts 2, aliases 2, description
/// 0.5). These are deliberately *not* normalized: the comparator's 0.1 score
/// tolerance (`:459-465`) operates on Fuse's raw product, so rescaling the
/// exponents changes which scores land inside that band. Description keys are
/// arrays, so every matching word contributes its own factor — that repeated
/// factor is what lets `update-config` outrank a single mid-name hit.
const FUZZY_NAME_WEIGHT: f64 = 3.0;
const FUZZY_PART_WEIGHT: f64 = 2.0;
const FUZZY_ALIAS_WEIGHT: f64 = 2.0;
const FUZZY_DESCRIPTION_WEIGHT: f64 = 0.5;

/// Fuse's field-length norm: `1 / sqrt(number of space-separated tokens)`,
/// rounded to three decimals (`fuse.js:434-455`). Every indexed value here is
/// a single token, so this is 1 in practice, but keeping the formula prevents a
/// future multi-word key from silently diverging.
fn fuse_norm(text: &str) -> f64 {
    let tokens = text.split(' ').filter(|token| !token.is_empty()).count();
    let tokens = tokens.max(1) as f64;
    let norm = 1.0 / tokens.sqrt();
    (norm * 1000.0).round() / 1000.0
}

/// The order-preserving subset of Fuse's bitap score for one string:
/// `errors / pattern.length + location / distance`, with Fuse's `distance=100`
/// and `threshold=0.3`. A minimum of 0.001 is Fuse's own floor.
fn fuzzy_text_score(text: &str, query: &str) -> Option<f64> {
    let text: Vec<char> = text.to_lowercase().chars().collect();
    let query: Vec<char> = query.to_lowercase().chars().collect();
    if query.is_empty() || text.is_empty() {
        return None;
    }
    let query_len = query.len();
    let max_errors = (0.3 * query_len as f64).floor() as usize;
    let mut best: Option<f64> = None;
    for start in 0..text.len() {
        let max_len = (query_len + max_errors).min(text.len() - start);
        let min_len = query_len.saturating_sub(max_errors).max(1);
        if max_len < min_len {
            continue;
        }
        for end in (start + min_len)..=(start + max_len) {
            let errors = levenshtein(&query, &text[start..end]);
            if errors > max_errors {
                continue;
            }
            let score = errors as f64 / query_len as f64 + start as f64 / 100.0;
            if score <= 0.3 {
                let score = score.max(0.001);
                best = Some(best.map_or(score, |current: f64| current.min(score)));
            }
        }
    }
    best
}

fn levenshtein(left: &[char], right: &[char]) -> usize {
    if left.len() > right.len() {
        return levenshtein(right, left);
    }
    let mut previous: Vec<usize> = (0..=left.len()).collect();
    let mut current = vec![0usize; left.len() + 1];
    for (row, right_char) in right.iter().enumerate() {
        current[0] = row + 1;
        for (column, left_char) in left.iter().enumerate() {
            let substitution = previous[column] + usize::from(left_char != right_char);
            current[column + 1] = substitution
                .min(previous[column + 1] + 1)
                .min(current[column] + 1);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[left.len()]
}

/// Fuse's `computeScore`: the product of every matching key string's score
/// raised to its normalized weight (`commandSuggestions.ts:47-77`,
/// `fuse.js` `computeScore`). Description words and name parts are arrays, so
/// every matching element contributes.
fn fuzzy_command_score(command: &DiscoveredCommand, query: &str) -> Option<f64> {
    let mut score = 1.0;
    let mut matched = false;
    let apply = |text: &str, weight: f64, score: &mut f64, matched: &mut bool| {
        if let Some(value) = fuzzy_text_score(text, query) {
            *score *= value.powf(weight * fuse_norm(text));
            *matched = true;
        }
    };
    apply(&command.name, FUZZY_NAME_WEIGHT, &mut score, &mut matched);
    let parts: Vec<&str> = command
        .name
        .split([':', '_', '-'])
        .filter(|part| !part.is_empty())
        .collect();
    if parts.len() > 1 {
        for part in parts {
            apply(part, FUZZY_PART_WEIGHT, &mut score, &mut matched);
        }
    }
    for alias in &command.aliases {
        apply(alias, FUZZY_ALIAS_WEIGHT, &mut score, &mut matched);
    }
    for word in description_words(command) {
        apply(&word, FUZZY_DESCRIPTION_WEIGHT, &mut score, &mut matched);
    }
    matched.then_some(score)
}

fn locale_compare(left: &str, right: &str) -> Ordering {
    // `localeCompare` is a collation Rust does not ship; case-folded byte order
    // is the portable arm, and it is exact for the lowercase command names the
    // catalog actually contains (same rule as `skills::group_panel_rows`).
    left.to_lowercase()
        .cmp(&right.to_lowercase())
        .then_with(|| left.cmp(right))
}

fn matched_alias<'a>(command: &'a DiscoveredCommand, query: &str) -> Option<&'a str> {
    if query.is_empty() {
        return None;
    }
    // `findMatchedAlias` (`commandSuggestions.ts:250-260`) is a prefix test.
    // A `contains` test would paint `(alias)` for an alias the user never
    // started typing.
    command
        .aliases
        .iter()
        .find(|alias| alias.to_lowercase().starts_with(query))
        .map(String::as_str)
}

fn command_suggestion(command: &DiscoveredCommand, query: &str) -> CommandSuggestion {
    let alias = matched_alias(command, query);
    let display_text = match alias {
        Some(alias) => format!("/{} ({alias})", command.name),
        None => format!("/{}", command.name),
    };
    CommandSuggestion {
        id: command_id(command),
        display_text,
        tag: None,
        description: description_with_source(command),
        command: command.clone(),
    }
}

/// `isCommandInput` (`commandSuggestions.ts:200`).
pub fn is_command_input(input: &str) -> bool {
    input.starts_with('/')
}

/// `hasCommandArgs` (`commandSuggestions.ts:208`): a trailing space is "no
/// arguments yet", so `/foo ` still suggests while `/foo bar` does not.
pub fn has_command_args(input: &str) -> bool {
    if !is_command_input(input) {
        return false;
    }
    if !input.contains(' ') {
        return false;
    }
    !input.ends_with(' ')
}

/// `formatCommand` (`commandSuggestions.ts:221`).
pub fn format_command(command: &str) -> String {
    format!("/{command} ")
}

fn skill_usage_score(command: &DiscoveredCommand, usage: &SkillUsageBook, now_ms: u64) -> f64 {
    if command.kind == CommandType::Prompt {
        usage.score(&command.name, now_ms)
    } else {
        0.0
    }
}

/// One Fuse result plus the per-row values the legacy comparator precomputes
/// (`commandSuggestions.ts:404-416`).
struct RankedCommand<'a> {
    command: &'a DiscoveredCommand,
    score: f64,
    usage: f64,
}

/// `Array.prototype.sort`'s comparator (`commandSuggestions.ts:417-466`).
///
/// This mirrors the legacy comparator exactly, including its 0.1 score
/// tolerance. That relation is not transitive (a≈b, b≈c, yet a<c can exceed
/// 0.1), so it is used with [`legacy_stable_sort`] rather than `sort_by`; the
/// caller first establishes Fuse's own score order, which is the stable order
/// JavaScript's sort preserves for "equal" pairs.
fn compare_suggestions(
    left: &RankedCommand<'_>,
    right: &RankedCommand<'_>,
    query: &str,
) -> Ordering {
    let left_tier = match_tier(left.command, query);
    let right_tier = match_tier(right.command, query);
    match left_tier.cmp(&right_tier) {
        Ordering::Equal => {}
        other => return other,
    }
    match left_tier {
        // Among prefix name matches, prefer the shorter name (closer to exact).
        Some(MatchTier::NamePrefix) => {
            let ordering = left
                .command
                .name
                .to_lowercase()
                .len()
                .cmp(&right.command.name.to_lowercase().len());
            if ordering != Ordering::Equal {
                return ordering;
            }
        }
        // Among prefix alias matches, prefer the shorter alias.
        Some(MatchTier::AliasPrefix) => {
            let left_len = matched_alias(left.command, query)
                .map(|alias| alias.to_lowercase().len())
                .unwrap_or(0);
            let right_len = matched_alias(right.command, query)
                .map(|alias| alias.to_lowercase().len())
                .unwrap_or(0);
            let ordering = left_len.cmp(&right_len);
            if ordering != Ordering::Equal {
                return ordering;
            }
        }
        _ => {}
    }
    // `Math.abs(scoreDiff) > 0.1` sorts by score; otherwise the usage
    // tiebreak applies. Equal usage (the common case) keeps Fuse's order.
    if (left.score - right.score).abs() > 0.1 {
        return left
            .score
            .partial_cmp(&right.score)
            .unwrap_or(Ordering::Equal);
    }
    right
        .usage
        .partial_cmp(&left.usage)
        .unwrap_or(Ordering::Equal)
}

/// Stable insertion sort driven by [`compare_suggestions`].
///
/// The input is already in Fuse score order; insertion sort then applies the
/// legacy comparator's local reordering, which is what the observed `/se`,
/// `/fi`, and `/us` frames show. A hand-written pass avoids the panic Rust's
/// `sort_by` raises when handed a non-transitive comparator.
fn legacy_stable_sort(rows: &mut [RankedCommand<'_>], query: &str) {
    for index in 1..rows.len() {
        let mut current = index;
        while current > 0
            && compare_suggestions(&rows[current - 1], &rows[current], query) == Ordering::Greater
        {
            rows.swap(current - 1, current);
            current -= 1;
        }
    }
}

/// `getCommands()` insertion order for an external build, captured from the
/// codeness registry. Fuse ties keep record order, so `/fi` lists `init`, `memory`,
/// `export` rather than alphabetical order.
fn legacy_loader_rank(command: &DiscoveredCommand) -> usize {
    LEGACY_LOADER_ORDER
        .iter()
        .position(|name| *name == command.name)
        .unwrap_or(usize::MAX)
}

/// Backing table for [`legacy_loader_rank`].
const LEGACY_LOADER_ORDER: &[&str] = &[
    "add-dir",
    "add-model",
    "remove-model",
    "provider",
    "agents",
    "branch",
    "btw",
    "clear",
    "color",
    "compact",
    "config",
    "copy",
    "context",
    "cost",
    "diff",
    "doctor",
    "effort",
    "exit",
    "fast",
    "help",
    "ide",
    "init",
    "install-github-app",
    "mcp",
    "memory",
    "mobile",
    "model",
    "model-selection",
    "plugin",
    "pr-comments",
    "release-notes",
    "reload-plugins",
    "rename",
    "resume",
    "skills",
    "stats",
    "status",
    "statusline",
    "stickers",
    "theme",
    "fuck",
    "review",
    "rewind",
    "security-review",
    "terminal-setup",
    "insights",
    "vim",
    "buddy",
    "permissions",
    "plan",
    "hooks",
    "export",
    "logout",
    "login",
    "tasks",
];

/// The bare-`/` listing (`commandSuggestions.ts:308-380`): recently used
/// prompt commands first, then built-ins, user settings, project settings,
/// policy settings and everything else, each group alphabetically.
///
/// The user/project/policy split comes from each prompt row's source path (see
/// [`bare_command_bucket`]); plugin and MCP rows stay in the trailing "other"
/// bucket exactly as legacy's fallthrough does.
fn bare_command_suggestions(
    commands: &[DiscoveredCommand],
    usage: &SkillUsageBook,
    now_ms: u64,
) -> Vec<CommandSuggestion> {
    let visible: Vec<&DiscoveredCommand> = commands
        .iter()
        .filter(|command| !command.is_hidden_from_user())
        .collect();
    let mut scored: Vec<(&DiscoveredCommand, f64)> = visible
        .iter()
        .filter(|command| command.kind == CommandType::Prompt)
        .map(|command| (*command, usage.score(&command.name, now_ms)))
        .filter(|(_, score)| *score > 0.0)
        .collect();
    // `Array.prototype.sort` is stable; ties keep catalog order.
    scored.sort_by(|left, right| right.1.partial_cmp(&left.1).unwrap_or(Ordering::Equal));
    let recent: Vec<&DiscoveredCommand> = scored
        .into_iter()
        .take(MAX_RECENT_SKILLS)
        .map(|(command, _)| command)
        .collect();
    let recent_ids: HashSet<String> = recent.iter().map(|command| command_id(command)).collect();
    let mut builtins: Vec<&DiscoveredCommand> = Vec::new();
    let mut user: Vec<&DiscoveredCommand> = Vec::new();
    let mut project: Vec<&DiscoveredCommand> = Vec::new();
    let mut policy: Vec<&DiscoveredCommand> = Vec::new();
    let mut other: Vec<&DiscoveredCommand> = Vec::new();
    let paths = crate::config::SettingsPaths::resolve().ok();
    for command in visible {
        if recent_ids.contains(&command_id(command)) {
            continue;
        }
        match bare_command_bucket(command, paths.as_ref()) {
            1 => builtins.push(command),
            2 => user.push(command),
            3 => project.push(command),
            4 => policy.push(command),
            _ => other.push(command),
        }
    }
    builtins.sort_by(|left, right| locale_compare(&left.name, &right.name));
    user.sort_by(|left, right| locale_compare(&left.name, &right.name));
    project.sort_by(|left, right| locale_compare(&left.name, &right.name));
    policy.sort_by(|left, right| locale_compare(&left.name, &right.name));
    other.sort_by(|left, right| locale_compare(&left.name, &right.name));
    recent
        .into_iter()
        .chain(builtins)
        .chain(user)
        .chain(project)
        .chain(policy)
        .chain(other)
        .map(|command| command_suggestion(command, ""))
        .collect()
}

/// Which `commandSuggestions.ts:331-358` bucket a non-recent bare-`/` row
/// belongs to: 1 built-in, 2 userSettings, 3 projectSettings,
/// 4 policySettings, 5 other.
///
/// Legacy carries the source as a setting label (`cmd.source`). This build
/// discovers Markdown/skill rows from disk, so the same split is recovered
/// from the path: a row under the process cwd is a project command, one under
/// either config home is a user command, and the managed directory is policy.
fn bare_command_bucket(
    command: &DiscoveredCommand,
    paths: Option<&crate::config::SettingsPaths>,
) -> u8 {
    if matches!(command.kind, CommandType::Local | CommandType::LocalJsx) {
        return 1;
    }
    let source = command.source.as_str();
    if source == "builtin"
        || source == "bundled"
        || source == MCP_COMMAND_SOURCE
        || source.starts_with("plugin:")
    {
        return 5;
    }
    let Some(paths) = paths else {
        return 5;
    };
    let path = Path::new(source);
    if path.starts_with(&paths.cwd) {
        return 3;
    }
    if path.starts_with(&paths.codeness_home) || path.starts_with(&paths.legacy_home) {
        return 2;
    }
    if path.starts_with(&paths.managed_dir) {
        return 4;
    }
    5
}

/// `generateCommandSuggestions` (`commandSuggestions.ts:292`).
///
/// `commands` is the full catalog, hidden entries included: their exact-name
/// escape hatch only works if they are present, and they are filtered out of
/// every other arm.
pub fn generate_command_suggestions(
    input: &str,
    commands: &[DiscoveredCommand],
    usage: &SkillUsageBook,
    now_ms: u64,
) -> Vec<CommandSuggestion> {
    if !is_command_input(input) || has_command_args(input) {
        return Vec::new();
    }
    let query = input[1..].to_lowercase().trim().to_string();
    if query.is_empty() {
        return bare_command_suggestions(commands, usage, now_ms);
    }

    // An exact name always surfaces first, even when the fuzzy arm misses it.
    // A visible command wins over a hidden one with the same spelling.
    let visible_exact = commands
        .iter()
        .find(|command| !command.is_hidden_from_user() && command.name.to_lowercase() == query);
    let hidden_exact = commands
        .iter()
        .find(|command| command.is_hidden_from_user() && command.name.to_lowercase() == query);
    let exact = visible_exact.or(hidden_exact);

    // The fuzzy index is built from non-hidden commands only
    // (`getCommandFuse` filters `!cmd.isHidden`, `:36`).
    let mut candidates: Vec<RankedCommand<'_>> = commands
        .iter()
        .filter(|command| !command.is_hidden_from_user())
        .filter_map(|command| {
            let score = fuzzy_command_score(command, &query)?;
            Some(RankedCommand {
                command,
                score,
                usage: skill_usage_score(command, usage, now_ms),
            })
        })
        .collect();
    // Fuse sorts its own results by score before returning them; ties keep the
    // index order (`loadAllCommands` order, which the loader table recovers).
    candidates.sort_by(|left, right| {
        let source_rank = |command: &DiscoveredCommand| {
            if command.source == "builtin" { 1 } else { 0 }
        };
        left.score
            .partial_cmp(&right.score)
            .unwrap_or(Ordering::Equal)
            .then_with(|| source_rank(left.command).cmp(&source_rank(right.command)))
            .then_with(|| legacy_loader_rank(left.command).cmp(&legacy_loader_rank(right.command)))
            .then_with(|| left.command.name.cmp(&right.command.name))
    });
    legacy_stable_sort(&mut candidates, &query);

    let mut suggestions: Vec<CommandSuggestion> = candidates
        .into_iter()
        .map(|ranked| command_suggestion(ranked.command, &query))
        .collect();
    if let Some(exact) = exact {
        let exact_id = command_id(exact);
        if !suggestions
            .iter()
            .any(|suggestion| suggestion.id == exact_id)
        {
            suggestions.insert(0, command_suggestion(exact, &query));
        }
    }
    suggestions
}

/// `getBestCommandMatch` (`commandSuggestions.ts:164`): the first prefix match
/// in ranked order, as `(suffix, full_command)`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_best_command_match(
    partial_command: &str,
    commands: &[DiscoveredCommand],
) -> Option<(String, String)> {
    if partial_command.is_empty() {
        return None;
    }
    let suggestions = generate_command_suggestions(
        &format!("/{partial_command}"),
        commands,
        &SkillUsageBook::default(),
        0,
    );
    let query = partial_command.to_lowercase();
    for suggestion in suggestions {
        let name = &suggestion.command.name;
        if name.to_lowercase().starts_with(&query) {
            let suffix = name.get(partial_command.len()..).unwrap_or("");
            if !suffix.is_empty() {
                return Some((suffix.to_owned(), name.clone()));
            }
        }
    }
    None
}

/// Whether a catalog entry matching `prefix` may be suggested.
///
/// The `isHidden` filter is a built-in-registry fact, so it is applied only to
/// entries that came from there (`source == "builtin"`); skills and plugin
/// commands reach the catalog already filtered by their own `userInvocable`
/// flag, which is the predicate legacy uses for them
/// (`src/skills/loadSkillsDir.ts:335`, `src/utils/plugins/loadPluginCommands.ts:321`).
fn suggestable(context: &CommandContext, command: &DiscoveredCommand, prefix: &str) -> bool {
    if command.source != "builtin" {
        return true;
    }
    let Some((spec, _)) = lookup(&command.name) else {
        return true;
    };
    if !context.is_hidden(spec.name) {
        return true;
    }
    // Legacy's exact-name escape hatch: `getCommandName(cmd).toLowerCase() ===
    // query` (`commandSuggestions.ts:386,389`), which is the *displayed name*
    // only — an alias does not get the hatch. Case is left to the port's own
    // documented rule (see `suggestions_with_plugins`): matching stays
    // case-sensitive because dispatch is.
    spec.name == prefix && visible_command_named(context, prefix).is_none()
}

/// A built-in displayed under this exact name that is *not* hidden, if one exists.
fn visible_command_named(context: &CommandContext, name: &str) -> Option<&'static CommandSpec> {
    BUILTIN_COMMANDS
        .iter()
        .chain(LOCAL_COMMANDS)
        .find(|command| context.is_visible(command) && command.name == name)
}

/// Return the complete command catalog for a project, including built-ins,
/// local handlers, Markdown prompts, project skills, and plugin skills. The returned
/// list is rebuilt on every call so files created during a session are visible
/// without a process restart.
pub fn catalog(project: &Path) -> Vec<DiscoveredCommand> {
    catalog_with_plugins(project, &[])
}

/// [`catalog`] against an explicit runtime context.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn catalog_in(context: &CommandContext, project: &Path) -> Vec<DiscoveredCommand> {
    catalog_with_plugins_in(context, project, &[])
}

/// The catalog with the live `isHidden` rows removed.
///
/// `/help`'s two sections are the legacy consumers that filter `!cmd.isHidden`
/// (`HelpV2.tsx:60,69`). The plain [`catalog`] keeps hidden entries because the
/// typeahead exact-name escape hatch and the SDK wire list both need them;
/// help should call this instead.
pub fn visible_catalog(project: &Path, plugin_dirs: &[PathBuf]) -> Vec<DiscoveredCommand> {
    visible_catalog_in(&CommandContext::current(), project, plugin_dirs)
}

pub fn visible_catalog_in(
    context: &CommandContext,
    project: &Path,
    plugin_dirs: &[PathBuf],
) -> Vec<DiscoveredCommand> {
    catalog_with_plugins_in(context, project, plugin_dirs)
        .into_iter()
        .filter(|command| {
            if command.source == "builtin" {
                !context.is_hidden(&command.name)
            } else {
                !command.is_hidden_from_user()
            }
        })
        .collect()
}

/// Return the complete command catalog, including safe prompt components from
/// explicitly supplied session-only plugin directories. Plugin hooks, MCP
/// servers, agents, and LSP components are activated by their integration
/// layers rather than represented as slash commands.
pub fn catalog_with_plugins(project: &Path, plugin_dirs: &[PathBuf]) -> Vec<DiscoveredCommand> {
    catalog_with_plugins_in(&CommandContext::current(), project, plugin_dirs)
}

/// The slash-facing catalog for a session. `--disable-slash-commands` keeps
/// regular built-ins in init/SDK discovery but removes prompt components such
/// as Markdown commands, bundled skills, plugin skills and the headless-only
/// `context-search` compatibility command, matching the empty suggestion and
/// dynamic-dispatch surfaces.
pub fn slash_surface_catalog_with_plugins(
    project: &Path,
    plugin_dirs: &[PathBuf],
    disable_slash_commands: bool,
) -> Vec<DiscoveredCommand> {
    let mut commands = catalog_with_plugins(project, plugin_dirs);
    if disable_slash_commands {
        commands.retain(|command| {
            command.source == "builtin" && command.name != CONTEXT_SEARCH_COMMAND
        });
    }
    commands
}

/// [`catalog_with_plugins`] against an explicit runtime context.
pub fn catalog_with_plugins_in(
    context: &CommandContext,
    project: &Path,
    plugin_dirs: &[PathBuf],
) -> Vec<DiscoveredCommand> {
    let roots = crate::skills::skill_roots(project);
    // The production catalog resolves managed and user command roots too, the
    // same roots `/` dispatch uses below.
    catalog_with_commands_for(
        context,
        project,
        plugin_dirs,
        &roots,
        discover_commands(project),
    )
}

/// [`catalog_with_plugins`] with the skill discovery roots supplied by the
/// caller and only the project command ancestors, so a test can point the
/// catalog at throwaway homes and still see the real precedence without reading
/// the operator's config directories.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn catalog_from(
    project: &Path,
    plugin_dirs: &[PathBuf],
    skill_roots: &[PathBuf],
) -> Vec<DiscoveredCommand> {
    catalog_from_in(
        &CommandContext::current(),
        project,
        plugin_dirs,
        skill_roots,
    )
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn catalog_from_in(
    context: &CommandContext,
    project: &Path,
    plugin_dirs: &[PathBuf],
    skill_roots: &[PathBuf],
) -> Vec<DiscoveredCommand> {
    let commands = discover_commands_in(project, crate::config::home_dir().as_deref());
    catalog_with_commands_for(context, project, plugin_dirs, skill_roots, commands)
}

/// Build the catalog around an already-discovered Markdown command list.
fn catalog_with_commands(
    project: &Path,
    plugin_dirs: &[PathBuf],
    skill_roots: &[PathBuf],
    markdown_commands: Vec<DiscoveredCommand>,
) -> Vec<DiscoveredCommand> {
    catalog_with_commands_for(
        &CommandContext::current(),
        project,
        plugin_dirs,
        skill_roots,
        markdown_commands,
    )
}

/// [`catalog_with_commands`] against an explicit runtime context. Production
/// always calls the wrapper; tests pin ant/subscriber/remote/3P behavior without
/// mutating the shared process environment.
fn catalog_with_commands_for(
    context: &CommandContext,
    project: &Path,
    plugin_dirs: &[PathBuf],
    skill_roots: &[PathBuf],
    markdown_commands: Vec<DiscoveredCommand>,
) -> Vec<DiscoveredCommand> {
    // Bundled skills are registered by `main` in production, but the catalog is
    // also built directly by tests and by library callers. The initializer is
    // idempotent, so call it here and make `catalog` self-contained.
    crate::skills::init_bundled_skills();
    let mut commands = Vec::new();
    for command in BUILTIN_COMMANDS.iter().chain(LOCAL_COMMANDS) {
        // Legacy's palette is `getCommands()`, not the raw `COMMANDS()` array:
        // build membership, `meetsAvailabilityRequirement()` and
        // `isCommandEnabled()` all run before it (`src/commands.ts:484-493`).
        // Registry lookup stays unfiltered so a direct call still reaches the
        // handler.
        if !context.is_advertised(command) {
            continue;
        }
        let availability =
            lookup(command.name)
                .map(|(_, state)| state)
                .unwrap_or(Availability::Unavailable(
                    "command handler is not implemented",
                ));
        commands.push(DiscoveredCommand::builtin(command, availability));
    }
    let mut claimed: HashSet<String> = commands
        .iter()
        .flat_map(|command| std::iter::once(command.name.clone()).chain(command.aliases.clone()))
        .collect();
    // Bundled skills are part of `loadAllCommands` before the user/project
    // skill roots (`src/commands.ts:475-480`). They are prompt commands with
    // `source: 'bundled'`, which is the `(bundled)` suffix the typeahead paints.
    for skill in crate::skills::bundled_skills() {
        if !skill.user_invocable {
            continue;
        }
        if skill.is_enabled.is_some_and(|enabled| !enabled()) {
            continue;
        }
        let mut command = DiscoveredCommand {
            name: skill.name.to_owned(),
            aliases: skill
                .aliases
                .iter()
                .map(|alias| (*alias).to_owned())
                .collect(),
            description: skill.description.to_owned(),
            source: "bundled".to_owned(),
            kind: CommandType::Prompt,
            availability: Availability::Ready,
            argument_hint: skill.argument_hint,
        };
        if !claim_command(&mut claimed, &mut command) {
            continue;
        }
        commands.push(command);
    }
    // Discovery follows invocation precedence. Only advertise a name once, so
    // a suggestion always resolves to the source displayed in the catalog.
    for command in markdown_commands
        .into_iter()
        .chain(discover_plugin_commands_with_dirs(project, plugin_dirs))
        .chain(discover_skills_from_roots(skill_roots))
        .chain(discover_plugin_skills_with_dirs(project, plugin_dirs))
    {
        let mut command = command;
        if claim_command(&mut claimed, &mut command) {
            commands.push(command);
        }
    }
    // MCP prompts come last, mirroring legacy's merge order: the session
    // commands are listed first and the MCP commands are appended, with the
    // first occurrence of a name winning (`useMergedCommands.ts:10-13`,
    // `src/main.tsx:3079`). With no prompt source installed the list is empty,
    // so nothing is advertised.
    for command in mcp_prompt_commands(mcp_prompt_source().as_deref()) {
        let mut command = command;
        if claim_command(&mut claimed, &mut command) {
            commands.push(command);
        }
    }
    commands.sort_by(|left, right| left.name.cmp(&right.name));
    commands
}

/// Reserve a discovered command's invocation names without allowing a later
/// entry to shadow an earlier name or alias.
///
/// The primary name is all-or-nothing: finding it already claimed drops the
/// whole entry. Aliases are filtered instead, so a useful unique command is
/// still advertised when one of its alternate spellings collides. This keeps
/// typeahead output and dispatch in agreement: every displayed alias resolves
/// to the same command that showed it.
fn claim_command(claimed: &mut HashSet<String>, command: &mut DiscoveredCommand) -> bool {
    if !claimed.insert(command.name.clone()) {
        return false;
    }
    let name = command.name.clone();
    command
        .aliases
        .retain(|alias| !alias.is_empty() && alias != &name && claimed.insert(alias.clone()));
    true
}

/// Return the prompt-backed components that can be invoked as skills.
///
/// Built-in local commands are intentionally excluded. This keeps `/skills`
/// focused on the markdown and plugin prompt components that the legacy
/// command exposes, while retaining the same deterministic catalog ordering.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn skill_listing(project: &Path) -> String {
    skill_listing_with_plugins(project, &[])
}

/// Return a human-readable listing of project and session plugin skills.
pub fn skill_listing_with_plugins(project: &Path, plugin_dirs: &[PathBuf]) -> String {
    let mut lines = vec!["Available skills and prompt commands:".to_owned()];
    for command in skill_commands(project, plugin_dirs) {
        lines.push(format!("  /{} - {}", command.name, command.description));
    }
    if lines.len() == 1 {
        lines.push("  (none)".to_owned());
    }
    lines.join("\n")
}

/// The rows `/skills`'s menu paints (`SkillsMenu.tsx:235`):
/// `type === 'prompt'` and `loadedFrom` is `skills`, `commands_DEPRECATED`,
/// `plugin` or `mcp` — **not** built-ins and **not** bundled skills. A bundled
/// skill such as `simplify` belongs to the `/` typeahead but must not make an
/// otherwise-empty `/skills` dialog look populated.
pub fn skill_commands(project: &Path, plugin_dirs: &[PathBuf]) -> Vec<DiscoveredCommand> {
    catalog_with_plugins(project, plugin_dirs)
        .into_iter()
        .filter(|command| {
            command.kind == CommandType::Prompt
                && command.availability == Availability::Ready
                && command.source != "builtin"
                && command.source != "bundled"
        })
        .collect()
}

/// Resolve a command name against the static registry and then project-local
/// sources. Built-in names and aliases always take precedence.
pub fn lookup_in(project: &Path, name: &str) -> Option<DiscoveredCommand> {
    lookup_in_with_plugins(project, name, &[])
}

/// Resolve a command name with optional session-only plugin directories.
pub fn lookup_in_with_plugins(
    project: &Path,
    name: &str,
    plugin_dirs: &[PathBuf],
) -> Option<DiscoveredCommand> {
    if let Some((command, availability)) = lookup(name) {
        return Some(DiscoveredCommand::builtin(command, availability));
    }
    let roots = crate::skills::skill_roots(project);
    lookup_in_with_plugins_from(project, name, plugin_dirs, &roots)
}

/// [`lookup_in_with_plugins`] with the skill discovery roots supplied by the
/// caller, so the routing decision and the resolution below it read one list.
pub(crate) fn lookup_in_with_plugins_from(
    project: &Path,
    name: &str,
    plugin_dirs: &[PathBuf],
    roots: &[PathBuf],
) -> Option<DiscoveredCommand> {
    if let Some((command, availability)) = lookup(name) {
        return Some(DiscoveredCommand::builtin(command, availability));
    }
    // Resolution must see the same managed/user roots the listing does, or `/`
    // would list a user command it cannot run.
    catalog_with_commands(project, plugin_dirs, roots, discover_commands(project))
        .into_iter()
        .find(|command| command.name == name || command.aliases.iter().any(|alias| alias == name))
}

/// Expand a user-invocable project skill through the shared skill loader.
/// `allowed-tools` remains metadata for the integration permission layer.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn expand_skill(project: &Path, name: &str, args: &str) -> Result<Option<String>> {
    expand_skill_with_plugins(project, name, args, &[])
}

/// Expand a project or session-only plugin skill through the shared loader.
///
/// The root list comes from [`crate::skills::skill_roots`] so this path, the
/// `/` dispatcher and the model-facing `Skill` tool cannot disagree about where
/// a skill lives. [`expand_skill_from_roots`] is the injectable half.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn expand_skill_with_plugins(
    project: &Path,
    name: &str,
    args: &str,
    plugin_dirs: &[PathBuf],
) -> Result<Option<String>> {
    let roots = crate::skills::skill_roots(project);
    expand_skill_from_roots(&roots, project, name, args, plugin_dirs)
}

/// [`expand_skill_with_plugins`] with the discovery roots supplied by the caller.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn expand_skill_from_roots(
    roots: &[PathBuf],
    project: &Path,
    name: &str,
    args: &str,
    plugin_dirs: &[PathBuf],
) -> Result<Option<String>> {
    if crate::skills::discover(roots)
        .iter()
        .any(|skill| skill.metadata.name == name && skill.metadata.user_invocable)
    {
        return Ok(Some(crate::skills::invoke(roots, name, args)?.prompt));
    }
    for plugin in crate::plugins::discover(&plugin_directories(project, plugin_dirs)).plugins {
        if let Some(skill_name) = name.strip_prefix(&format!("{}:", plugin.name)) {
            if crate::plugins::plugin_skills(&plugin)?
                .iter()
                .any(|skill| skill.metadata.name == skill_name)
            {
                return Ok(Some(
                    crate::plugins::invoke_plugin_skill(&plugin, skill_name, args)?.prompt,
                ));
            }
        }
    }
    Ok(None)
}

/// Plain Markdown commands are supported from the managed, user and project
/// command roots `loadMarkdownFilesForSubdir('commands', cwd)` reads
/// (`loadSkillsDir.ts:570`), with the two project generations
/// (`.codeness`/`.claude`) in every ancestor directory the Markdown loader walks.
/// Namespaces use `:` for nested directories, with a bounded walk. `.codeness`
/// wins over `.claude`, and the deepest directory wins over its ancestors, the
/// order legacy's `getProjectDirsUpToHome` returns (`markdownConfigLoader.ts:232`)
/// combined with `findCommand`'s first-wins lookup (`src/commands.ts:700`).
/// The managed root beats a user root, which beats a project root. Built-in
/// names and aliases always win.
pub fn discover_commands(project: &Path) -> Vec<DiscoveredCommand> {
    // Legacy commands load through `loadMarkdownFilesForSubdir('commands', cwd)`
    // (`loadSkillsDir.ts:570`), so managed, user and project roots all
    // contribute. Managed is unconditional there (`markdownConfigLoader.ts:339`);
    // user and project are gated on the enabled setting sources (`:347-359`).
    let home = crate::config::home_dir();
    let legacy_home = crate::session::legacy_config_home().ok();
    let rust_home = crate::config::codeness_home();
    let managed = crate::config::managed_settings_dir();
    let enabled = crate::config::enabled_setting_sources();
    let inputs = crate::markdown_config::MarkdownRootInputs {
        subdir: "commands",
        generations: &[".codeness", ".claude"],
        cwd: project,
        home: home.as_deref(),
        legacy_home: legacy_home.as_deref(),
        rust_home: rust_home.as_deref(),
        managed_base: Some(&managed),
        session_root: Some(project),
        gates: crate::markdown_config::MarkdownSourceGates {
            managed: true,
            user: enabled.contains(&crate::config::SettingSource::User),
            project: enabled.contains(&crate::config::SettingSource::Project),
        },
    };
    discover_commands_from_roots(&crate::markdown_config::markdown_roots(&inputs))
}

/// [`discover_commands`] with the home boundary supplied by the caller and
/// every non-project root withheld, so a test does not depend on the operator's
/// real home or config directories. The walk itself is
/// [`crate::markdown_config::project_dirs_with_subdir`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn discover_commands_in(project: &Path, home: Option<&Path>) -> Vec<DiscoveredCommand> {
    // Legacy's walk is bounded by home as the user root and by the git
    // boundary above the repository (`markdownConfigLoader.ts:244-285`); the
    // project it is given is this session's root, so it is the boundary's
    // session half (`:191-220`).
    let roots: Vec<_> = crate::markdown_config::project_dirs_with_subdir(
        &[".codeness", ".claude"],
        "commands",
        project,
        home,
        Some(project),
    )
    .into_iter()
    .map(|path| crate::markdown_config::MarkdownRoot {
        path,
        source: crate::markdown_config::MarkdownSource::Project,
    })
    .collect();
    discover_commands_from_roots(&roots)
}

/// Walk an explicit root list, first root wins on a name collision and on a
/// file identity. `discover_commands` resolves managed, user and project roots;
/// tests and the catalog seam below can hand in the project roots alone.
pub(crate) fn discover_commands_from_roots(
    roots: &[crate::markdown_config::MarkdownRoot],
) -> Vec<DiscoveredCommand> {
    let mut found = HashMap::new();
    // One identity set across all roots: the same physical file reached through
    // a managed/user/project path must load once, and legacy dedupes after
    // loading managed, user and project files in that order
    // (`markdownConfigLoader.ts:380-414`).
    let mut seen_files = HashSet::new();
    for root in roots {
        walk_commands(
            &root.path,
            &root.path,
            0,
            &mut found,
            CUSTOM_COMMAND_FALLBACK,
            &mut seen_files,
        );
    }
    let mut commands: Vec<_> = found.into_values().collect();
    commands.sort_by(|a, b| a.name.cmp(&b.name));
    commands
}

/// Legacy's description fallback label for a project command
/// (`loadSkillsDir.ts:599`, `parseSkillFrontmatterFields(..., 'Custom command')`).
const CUSTOM_COMMAND_FALLBACK: &str = "Custom command";

/// Legacy's description fallback label for a plugin command
/// (`loadPluginCommands.ts:238`, `isSkill ? 'Plugin skill' : 'Plugin command'`).
const PLUGIN_COMMAND_FALLBACK: &str = "Plugin command";

/// Prompt-only Markdown commands declared by installed project-local plugins.
/// A plugin component is scanned only inside its canonical plugin root, with
/// the same bounded parser as project commands; activation never runs code.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn discover_plugin_commands(project: &Path) -> Vec<DiscoveredCommand> {
    discover_plugin_commands_with_dirs(project, &[])
}

/// Discover prompt-only Markdown commands from project and session-only
/// plugin directories.
pub fn discover_plugin_commands_with_dirs(
    project: &Path,
    plugin_dirs: &[PathBuf],
) -> Vec<DiscoveredCommand> {
    let mut found = HashMap::new();
    let mut seen_files = HashSet::new();
    for plugin in crate::plugins::discover(&plugin_directories(project, plugin_dirs)).plugins {
        let Ok(plugin_root) = plugin.root.canonicalize() else {
            continue;
        };
        for component in plugin
            .components
            .iter()
            .filter(|part| part.kind == "commands")
        {
            if !matches!(
                component.availability,
                crate::plugins::ComponentAvailability::Available
            ) {
                continue;
            }
            let Ok(root) = plugin.root.join(&component.source).canonicalize() else {
                continue;
            };
            if !root.starts_with(&plugin_root) {
                continue;
            }
            let mut local = HashMap::new();
            if is_regular_directory(&root) {
                walk_commands(
                    &root,
                    &root,
                    0,
                    &mut local,
                    PLUGIN_COMMAND_FALLBACK,
                    &mut seen_files,
                );
            } else if is_markdown_file(&root) {
                // Legacy's other branch (`loadPluginCommands.ts:495-520`):
                // `stats.isFile() && commandPath.endsWith('.md')` loads exactly
                // that one file. It is named from the BASENAME, with no
                // subdirectory namespace — hence the file's parent is the name
                // root below, not the plugin root.
                let parent = root.parent().unwrap_or(&root);
                if crate::markdown_config::first_sighting(&root, &mut seen_files)
                    && let Some((name, command)) =
                        plugin_command_from_file(parent, &root, PLUGIN_COMMAND_FALLBACK)
                {
                    local.insert(name, command);
                }
            } else {
                continue;
            }
            for (_, mut command) in local {
                command.name = format!("{}:{}", plugin.name, command.name);
                if !found.contains_key(&command.name) {
                    found.insert(command.name.clone(), command);
                }
            }
        }
    }
    let mut commands: Vec<_> = found.into_values().collect();
    commands.sort_by(|a, b| a.name.cmp(&b.name));
    commands
}

fn walk_commands(
    root: &Path,
    dir: &Path,
    depth: usize,
    found: &mut HashMap<String, DiscoveredCommand>,
    fallback: &str,
    seen_files: &mut HashSet<crate::markdown_config::FileIdentity>,
) {
    if depth > MAX_DIRECTORY_DEPTH || !is_regular_directory(dir) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    // Sorting gives deterministic collision resolution, even within one root.
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        if is_regular_directory(&path) {
            walk_commands(root, &path, depth + 1, found, fallback, seen_files);
            continue;
        }
        if !is_markdown_file(&path) {
            continue;
        }
        // Legacy's file-identity dedupe: a file already seen through an earlier
        // root does not create a second command, even when the relative name
        // would differ (`markdownConfigLoader.ts:380-414`).
        if !crate::markdown_config::first_sighting(&path, seen_files) {
            continue;
        }
        let Some((name, command)) = plugin_command_from_file(root, &path, fallback) else {
            continue;
        };
        if found.contains_key(&name) {
            continue;
        }
        found.insert(name, command);
    }
}

/// Name and build one Markdown command from a file.
///
/// `root` is the directory the command's name is derived *relative to*: a file
/// found by the walker keeps its subdirectory namespace (`team:review`), while a
/// file named directly by a manifest resolves to its bare basename. The latter
/// is legacy's rule for the single-file branch —
/// `${plugin.name}:${basename(commandPath).replace(/\.md$/, '')}`
/// (`loadPluginCommands.ts:542`) — so the caller passes the file's parent as
/// `root` and the relative parent contributes no parts.
///
/// `fallback` is the label legacy hands `extractDescriptionFromMarkdown` when
/// the body has no usable line: `'Custom command'` for a project command
/// (`loadSkillsDir.ts:599`) and `'Plugin command'` for a plugin command
/// (`loadPluginCommands.ts:236-239`). A command that cannot be expanded keeps
/// the Rust-specific `Command {name}` placeholder instead, because its body was
/// never parsed into a description.
fn plugin_command_from_file(
    root: &Path,
    path: &Path,
    fallback: &str,
) -> Option<(String, DiscoveredCommand)> {
    let relative = path.strip_prefix(root).ok()?;
    let components: Option<Vec<_>> = relative
        .parent()
        .unwrap_or(Path::new(""))
        .components()
        .map(|c| c.as_os_str().to_str().filter(|part| valid_name_part(part)))
        .collect();
    let mut parts = components?;
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| valid_name_part(s))?;
    parts.push(stem);
    let name = parts.join(":");
    if lookup(&name).is_some() {
        return None;
    }
    let (description, availability) = match read_markdown(path) {
        // Legacy: `coerceDescriptionToString(frontmatter.description, name) ??
        // extractDescriptionFromMarkdown(content, fallback)` — the frontmatter
        // wins, then the body's first non-empty line, then the label
        // (`loadSkillsDir.ts:208-214`, `loadPluginCommands.ts:228-240`).
        Ok((description, _, _, _, body)) => (
            description
                .filter(|description| !description.trim().is_empty())
                .unwrap_or_else(|| {
                    crate::markdown_config::extract_description_from_markdown(&body, fallback)
                }),
            Availability::Ready,
        ),
        Err(_) => (
            format!("Command {name}"),
            Availability::Unavailable("unsupported or unreadable Markdown command"),
        ),
    };
    let command = DiscoveredCommand {
        name: name.clone(),
        aliases: Vec::new(),
        description,
        source: path.display().to_string(),
        kind: CommandType::Prompt,
        availability,
        argument_hint: None,
    };
    Some((name, command))
}

fn valid_name_part(part: &str) -> bool {
    !part.is_empty()
        && part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}
fn is_regular_directory(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_dir())
}
fn is_regular_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file())
}

/// Legacy's single-file branch predicate: `stats.isFile() &&
/// path.endsWith('.md')` (`loadPluginCommands.ts:495`, `:514` for agents). The
/// extension test is case-sensitive there, so it is here too.
fn is_markdown_file(path: &Path) -> bool {
    is_regular_file(path) && path.extension().is_some_and(|ext| ext == "md")
}

/// Re-discover and re-read the file on every invocation, rather than trusting
/// cached metadata or accepting an unverified path from the user.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn expand_command(project: &Path, name: &str, args: &str) -> Result<Option<String>> {
    expand_command_with_plugins(project, name, args, &[], None)
}

/// Re-discover and expand a Markdown command, including commands supplied by
/// explicit session-only plugin directories.
pub fn expand_command_with_plugins(
    project: &Path,
    name: &str,
    args: &str,
    plugin_dirs: &[PathBuf],
    session_id: Option<&str>,
) -> Result<Option<String>> {
    let Some(command) = discover_commands(project)
        .into_iter()
        .chain(discover_plugin_commands_with_dirs(project, plugin_dirs))
        .find(|cmd| cmd.name == name)
    else {
        return Ok(None);
    };
    if let Availability::Unavailable(reason) = command.availability {
        bail!("/{name} is unavailable: {reason}");
    }
    let path = PathBuf::from(&command.source);
    if !is_regular_file(&path)
        || !path
            .ancestors()
            .skip(1)
            .take_while(|parent| *parent != project)
            .all(is_regular_directory)
    {
        bail!("/{name} command path changed while loading");
    }
    let (_, allowed_tools, argument_names, shell, content) =
        read_markdown(&path).with_context(|| format!("/{name} command changed while loading"))?;
    let mut result =
        crate::skills::substitute_arguments(&content, Some(args), true, &argument_names);
    if let Some(session_id) = session_id {
        result = result.replace("${CLAUDE_SESSION_ID}", session_id);
    }
    if path.file_name().and_then(|name| name.to_str()) == Some("SKILL.md")
        && let Some(dir) = path.parent()
    {
        let normalized = if cfg!(windows) {
            dir.to_string_lossy().replace('\\', "/")
        } else {
            dir.to_string_lossy().into_owned()
        };
        result = result.replace("${CLAUDE_SKILL_DIR}", &normalized);
    }
    if let Some(root) = plugin_root_for(&path) {
        let normalized = if cfg!(windows) {
            root.to_string_lossy().replace('\\', "/")
        } else {
            root.to_string_lossy().into_owned()
        };
        result = result.replace("${CLAUDE_PLUGIN_ROOT}", &normalized);
    }
    let shell = match shell {
        Some(crate::hooks::HookShell::PowerShell) => crate::prompt_shell::PromptShell::PowerShell,
        _ => crate::prompt_shell::PromptShell::Bash,
    };
    result = crate::prompt_shell::expand_shell_blocks_with(
        &result,
        &allowed_tools,
        project,
        shell,
        crate::tools::powershell_tool_enabled_from_process(),
    )
    .map_err(|error| anyhow::anyhow!(error.message))?;
    Ok(Some(result))
}

/// The plugin root above a Markdown component: the nearest ancestor that owns
/// a `.claude-plugin` directory. Project commands have none, so the
/// `${CLAUDE_PLUGIN_ROOT}` placeholder stays literal for them, as in legacy.
fn plugin_root_for(path: &Path) -> Option<&Path> {
    path.ancestors()
        .skip(1)
        .find(|ancestor| ancestor.join(".claude-plugin").is_dir())
}

fn read_markdown(
    path: &Path,
) -> Result<(
    Option<String>,
    Vec<String>,
    Vec<String>,
    Option<crate::hooks::HookShell>,
    String,
)> {
    if !is_regular_file(path) {
        bail!("not a regular Markdown file");
    }
    let text =
        read_bounded_markdown_text(path, MAX_COMMAND_BYTES, "Markdown command exceeds 64 KiB")?;
    let text = text.trim_start_matches('\u{feff}');
    let body = match crate::markdown_config::split_frontmatter(text) {
        Some((frontmatter, body)) => {
            for line in frontmatter.lines() {
                let field = line.trim_end_matches(['\r', '\n']);
                // Indented lines are the list items of the key above them, and
                // a blank line is YAML whitespace; neither names a field.
                if field.trim().is_empty()
                    || (field.len() != field.trim_start().len()
                        && field.trim_start().starts_with('-'))
                {
                    continue;
                }
                let key = field.split_once(':').map_or(field, |(key, _)| key);
                match key {
                    "description" => {
                        // `coerceDescriptionToString`: a non-string (list) or an
                        // empty string is no description
                        // (`frontmatterParser.ts:304-326`).
                    }
                    "argument-hint" => {
                        // A hint is display-only; arguments are plain text.
                    }
                    "allowed-tools" | "arguments" | "shell" => {
                        // Parsed below: the grant gates the `!` expansion and
                        // `arguments` names the substitution slots.
                    }
                    _ => bail!("unsupported command frontmatter field"),
                }
            }
            body
        }
        None if text.starts_with("---\n") || text.starts_with("---\r\n") => {
            bail!("unterminated command frontmatter")
        }
        None => text,
    };
    // `coerceDescriptionToString` trims a scalar and treats an empty result —
    // or a list — as missing, so the caller can fall back to the body
    // (`frontmatterParser.ts:309-326`, `loadSkillsDir.ts:208-214`).
    let description = crate::markdown_config::frontmatter_field(text, "description")
        .as_ref()
        .and_then(crate::markdown_config::FrontmatterField::as_scalar)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    if body.trim().is_empty() {
        bail!("empty Markdown command");
    }
    let allowed_tools = crate::markdown_config::parse_slash_command_tools_from_frontmatter(
        crate::markdown_config::frontmatter_field(text, "allowed-tools").as_ref(),
    );
    let shell = crate::markdown_config::frontmatter_field(text, "shell")
        .as_ref()
        .and_then(crate::markdown_config::FrontmatterField::as_scalar)
        .and_then(crate::skills::parse_shell_frontmatter);
    let argument_names = match crate::markdown_config::frontmatter_field(text, "arguments") {
        Some(crate::markdown_config::FrontmatterField::Scalar(value)) => value
            .split([',', ' '])
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect(),
        Some(crate::markdown_config::FrontmatterField::List(items)) => items,
        None => Vec::new(),
    };
    Ok((
        description,
        allowed_tools,
        argument_names,
        shell,
        body.trim().to_owned(),
    ))
}

/// Inspect and read the same opened file, limiting allocation even if it grows
/// after the metadata check. Callers retain their own symlink policy: command
/// discovery rejects leaf symlinks, while the changelog cache follows them.
fn read_bounded_markdown_text(path: &Path, max_bytes: u64, size_error: &str) -> Result<String> {
    // Preserve the pre-open rejection of devices and pipes, which may block
    // while opening. The size check below uses the handle rather than this
    // preliminary path metadata.
    if !std::fs::metadata(path)?.is_file() {
        bail!("not a regular Markdown file");
    }
    let file = std::fs::File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        bail!("not a regular Markdown file");
    }
    read_bounded_markdown_text_from_reader(file, metadata.len(), max_bytes, size_error)
}

fn read_bounded_markdown_text_from_reader(
    mut reader: impl std::io::Read,
    initial_len: u64,
    max_bytes: u64,
    size_error: &str,
) -> Result<String> {
    use std::io::Read as _;

    if initial_len > max_bytes {
        bail!("{size_error}");
    }
    let mut bytes = Vec::with_capacity(initial_len as usize);
    reader
        .by_ref()
        .take(max_bytes + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        bail!("{size_error}");
    }
    Ok(String::from_utf8(bytes)?)
}

#[cfg(test)]
mod markdown_read_bounds_tests {
    use super::{
        CHANGELOG_URL, MAX_CHANGELOG_BYTES, MAX_COMMAND_BYTES, read_bounded_markdown_text,
        read_bounded_markdown_text_from_reader, read_markdown, release_notes_from_candidates,
    };
    use std::fs::{self, File};
    use std::io::Seek;

    #[test]
    fn command_markdown_accepts_exact_limit_and_rejects_one_byte_over() {
        let directory = tempfile::tempdir().expect("temporary command directory");
        let path = directory.path().join("command.md");
        fs::write(&path, vec![b'x'; MAX_COMMAND_BYTES as usize]).expect("write command");

        let (_, _, _, _, body) = read_markdown(&path).expect("exact command limit is valid");
        assert_eq!(body.len() as u64, MAX_COMMAND_BYTES);

        fs::write(&path, vec![b'x'; MAX_COMMAND_BYTES as usize + 1]).expect("extend command");
        let error = read_markdown(&path).expect_err("oversized command is rejected");
        assert!(error.to_string().contains("exceeds 64 KiB"));
    }

    #[test]
    fn changelog_reader_accepts_exact_limit_and_rejects_one_byte_over() {
        let directory = tempfile::tempdir().expect("temporary changelog directory");
        let path = directory.path().join("CHANGELOG.md");
        fs::write(&path, vec![b'x'; MAX_CHANGELOG_BYTES as usize]).expect("write changelog");

        let text =
            read_bounded_markdown_text(&path, MAX_CHANGELOG_BYTES, "changelog exceeds 2 MiB")
                .expect("exact changelog limit is valid");
        assert_eq!(text.len() as u64, MAX_CHANGELOG_BYTES);

        fs::write(&path, vec![b'x'; MAX_CHANGELOG_BYTES as usize + 1]).expect("extend changelog");
        let error =
            read_bounded_markdown_text(&path, MAX_CHANGELOG_BYTES, "changelog exceeds 2 MiB")
                .expect_err("oversized changelog is rejected");
        assert!(error.to_string().contains("exceeds 2 MiB"));
    }

    #[test]
    fn file_growth_after_metadata_is_stopped_at_cap_plus_one() {
        let directory = tempfile::tempdir().expect("temporary Markdown directory");
        for max_bytes in [MAX_COMMAND_BYTES, MAX_CHANGELOG_BYTES] {
            let path = directory.path().join(format!("{max_bytes}.md"));
            let writer = File::create(&path).expect("create growing document");
            writer.set_len(32).expect("set initial document length");
            let mut reader = File::open(&path).expect("open document for reading");
            let initial_len = reader.metadata().expect("inspect opened document").len();
            writer
                .set_len(max_bytes + 4096)
                .expect("grow document after metadata inspection");

            let error = read_bounded_markdown_text_from_reader(
                &mut reader,
                initial_len,
                max_bytes,
                "Markdown exceeds limit",
            )
            .expect_err("document growth must be rejected");
            assert!(error.to_string().contains("exceeds limit"));
            assert_eq!(
                reader.stream_position().expect("inspect consumed bytes"),
                max_bytes + 1,
                "the reader must stop before consuming the whole grown file"
            );
        }
    }

    #[test]
    fn missing_non_file_and_invalid_utf8_documents_still_fail() {
        let directory = tempfile::tempdir().expect("temporary Markdown directory");
        let path = directory.path().join("missing.md");
        assert!(read_markdown(&path).is_err());
        assert!(read_bounded_markdown_text(&path, MAX_CHANGELOG_BYTES, "too large").is_err());
        assert!(read_markdown(directory.path()).is_err());
        assert!(
            read_bounded_markdown_text(directory.path(), MAX_CHANGELOG_BYTES, "too large").is_err()
        );

        fs::write(&path, [0xff_u8]).expect("write invalid UTF-8 document");
        assert!(read_markdown(&path).is_err());
        assert!(read_bounded_markdown_text(&path, MAX_CHANGELOG_BYTES, "too large").is_err());
    }

    #[test]
    fn release_notes_skip_unreadable_candidates_and_retain_link_fallback() {
        let directory = tempfile::tempdir().expect("temporary changelog directory");
        let invalid = directory.path().join("invalid.md");
        let oversized = directory.path().join("oversized.md");
        let valid = directory.path().join("valid.md");
        fs::write(&invalid, [0xff_u8]).expect("write invalid changelog");
        File::create(&oversized)
            .expect("create oversized changelog")
            .set_len(MAX_CHANGELOG_BYTES + 1)
            .expect("extend oversized changelog");
        fs::write(&valid, "## 1.2.3\n- A readable release note\n").expect("write valid changelog");
        let rejected = [
            directory.path().join("missing.md"),
            directory.path().to_path_buf(),
            invalid,
            oversized,
        ];

        let notes = release_notes_from_candidates(rejected.clone().into_iter().chain([valid]));
        assert_eq!(notes, "Version 1.2.3:\n· A readable release note");
        assert_eq!(
            release_notes_from_candidates(rejected),
            format!("See the full changelog at: {CHANGELOG_URL}")
        );
    }

    #[cfg(unix)]
    #[test]
    fn command_symlinks_remain_rejected_while_changelog_symlinks_are_followed() {
        let directory = tempfile::tempdir().expect("temporary Markdown directory");
        let target = directory.path().join("target.md");
        let link = directory.path().join("link.md");
        fs::write(&target, "## 1.0.0\n- Example note\n").expect("write target document");
        std::os::unix::fs::symlink(&target, &link).expect("create Markdown symlink");

        assert!(read_markdown(&link).is_err());
        let text = read_bounded_markdown_text(&link, MAX_CHANGELOG_BYTES, "too large")
            .expect("changelog symlinks remain readable");
        assert!(text.contains("Example note"));
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn discover_plugin_skills(project: &Path) -> Vec<DiscoveredCommand> {
    discover_plugin_skills_with_dirs(project, &[])
}

fn discover_plugin_skills_with_dirs(
    project: &Path,
    plugin_dirs: &[PathBuf],
) -> Vec<DiscoveredCommand> {
    let mut found = Vec::new();
    for plugin in crate::plugins::discover(&plugin_directories(project, plugin_dirs)).plugins {
        let Ok(skills) = crate::plugins::plugin_skills(&plugin) else {
            continue;
        };
        for skill in skills {
            found.push(DiscoveredCommand {
                name: format!("{}:{}", plugin.name, skill.metadata.name),
                aliases: Vec::new(),
                description: skill.metadata.description,
                source: format!("plugin:{}", plugin.name),
                kind: CommandType::Prompt,
                availability: Availability::Ready,
                argument_hint: None,
            });
        }
    }
    found.sort_by(|left, right| left.name.cmp(&right.name));
    found
}

fn plugin_directories(project: &Path, plugin_dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut directories = vec![
        project.join(".codeness/plugins"),
        project.join(".claude/plugins"),
    ];
    for directory in plugin_dirs {
        if !directories.iter().any(|existing| existing == directory) {
            directories.push(directory.clone());
        }
    }
    directories
}

/// Scan the discovery roots for informational listing only. Skill execution
/// needs its separate loader/permission pipeline and stays disabled. The shared
/// loader is used here so frontmatter, UTF-8 and canonical paths have one source
/// of truth rather than a second partial parser.
///
/// There is deliberately no `project`-taking wrapper: the roots are computed once
/// per catalog build by [`catalog_with_plugins`] from
/// [`crate::skills::skill_roots`], so the listing and the invocation path cannot
/// resolve a different root set from each other.
pub(crate) fn discover_skills_from_roots(roots: &[PathBuf]) -> Vec<DiscoveredCommand> {
    let mut found = HashMap::new();
    for document in crate::skills::discover(&roots) {
        let name = document.metadata.name;
        if !document.metadata.user_invocable
            || !valid_name_part(&name)
            || lookup(&name).is_some()
            || found.contains_key(&name)
        {
            continue;
        }
        found.insert(
            name.clone(),
            DiscoveredCommand {
                name,
                aliases: Vec::new(),
                description: document.metadata.description,
                source: document.path.display().to_string(),
                kind: CommandType::Prompt,
                availability: Availability::Ready,
                argument_hint: None,
            },
        );
    }
    let mut commands: Vec<_> = found.into_values().collect();
    commands.sort_by(|a, b| a.name.cmp(&b.name));
    commands
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_bridge_safe(command: &CommandSpec) -> bool {
    match command.kind {
        CommandType::LocalJsx => false,
        CommandType::Prompt => true,
        CommandType::Local => matches!(command.name, "clear"),
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_remote_safe(command: &CommandSpec) -> bool {
    matches!(command.name, "session" | "exit" | "clear" | "help")
}

/// What a built-in command does with the argument string typed after its name.
///
/// Legacy has no argument gate. `parseSlashCommand` splits the input into
/// `{commandName, args}` (`src/utils/slashCommandParsing.ts:25-59`) and
/// `processSlashCommand` hands `args` to the handler unconditionally: `local`
/// at `src/utils/processUserInput/processSlashCommand.tsx:669`
/// (`const result = await mod.call(args, context)`), `local-jsx` at `:609-612`
/// (`mod.call(onDone, {...context, canUseTool}, args)`). A handler that
/// declares no argument parameter therefore drops a typed argument in silence:
/// `src/commands/cost/cost.ts:6` is `async () =>`, so `/cost yesterday` runs
/// `/cost`. Rust handlers are plain functions whose arity cannot be consulted
/// at the dispatch site, so each built-in states its behaviour here, next to
/// its registry entry, rather than in one undifferentiated list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArgumentPolicy {
    /// The handler reads the argument string, and owns the refusal of a value
    /// it cannot use (`/add-dir /tmp --explode` answers "unknown /add-dir
    /// option"). This is the default: a command that parses arguments
    /// documents them at its dispatch arm, and the gate never fires for it.
    Consumed,
    /// The handler declares no argument parameter in legacy, so a typed
    /// argument is dropped, exactly as legacy drops it (`/hooks foo` runs
    /// `/hooks`).
    Ignored,
    /// The handler refuses a typed argument with a message that cites the
    /// legacy module. Dispatch has to reach the handler for that citation to be
    /// what the user sees, so the gate stays out of the way.
    HandlerRefusal,
    /// The gate refuses the argument before dispatch reaches the handler.
    ///
    /// No built-in is in this state, and none should be: no legacy handler
    /// rejects an unexpected argument — `processSlashCommand.tsx:669` passes
    /// `args` to every `local` handler and `:609-612` to every `local-jsx`
    /// one. The state exists so that a command whose handler cannot run safely
    /// with input it does not read has to declare the refusal here, with its
    /// reason, instead of inheriting one from a list it never joined.
    GateRefusal,
}

/// The declared [`ArgumentPolicy`] for `name`, a canonical registry name.
///
/// Every `Ignored` arm is a handler that legacy calls with no argument
/// parameter, so an argument cannot reach it there; the anchor is the module's
/// own `call` signature.
pub fn argument_policy(name: &str) -> ArgumentPolicy {
    match name {
        // Handler-owned refusals: `src/commands/vim/vim.ts:8` and
        // `src/commands/voice/voice.ts:16` take no parameter and
        // `src/commands/mobile/mobile.tsx:271` is `call(onDone)`, so legacy
        // cannot receive a typed argument at all; rather than drop it, these
        // handlers refuse it and cite the source.
        "vim" | "voice" | "mobile" => ArgumentPolicy::HandlerRefusal,
        // Legacy drops the string. One anchor per command:
        //   agents           src/commands/agents/agents.tsx:6 `(onDone, context)`
        //   agents-platform  src/commands/agents-platform/index.ts:8 `call()`
        //   brief            src/commands/brief.ts:60 `call(onDone, context)`
        //   chrome           src/commands/chrome/chrome.tsx:278 `(onDone)`
        //   clear            src/commands/clear/clear.ts:4 `(_, context)`
        //   cost             src/commands/cost/cost.ts:6 `()`
        //   desktop          src/commands/desktop/desktop.tsx:4 `(onDone)`
        //   diff             src/commands/diff/diff.tsx:3 `(onDone, context)`
        //   doctor           src/commands/doctor/doctor.tsx:4 `(onDone, _context, _args)`
        //   exit             src/commands/exit/exit.tsx:14 `(onDone)`
        //   extra-usage      src/commands/extra-usage/extra-usage.tsx:6 `(onDone, context)`
        //   files            src/commands/files/files.ts:7 `(_args, context)`
        //   fuck             src/commands/fuck/fuck.ts:21 `(_args, context)`
        //   heapdump         src/commands/heapdump/heapdump.ts:3 `()`
        //   help             src/commands/help/help.tsx:4 `(onDone, {...})`
        //   hooks            src/commands/hooks/hooks.tsx:6 `(onDone, context)`
        //   install-slack-app src/commands/install-slack-app/install-slack-app.ts:8 `()`
        //   keybindings      src/commands/keybindings/keybindings.ts:11 `()`
        //   login            src/commands/login/login.tsx:19 `(onDone, context)`
        //   logout           src/commands/logout/logout.tsx:74 `()`
        //   passes           src/commands/passes/passes.tsx:7 `(onDone)`
        //   rate-limit-options src/commands/rate-limit-options/rate-limit-options.tsx:207
        //   release-notes    src/commands/release-notes/release-notes.ts:19 `()`
        //   reload-plugins   src/commands/reload-plugins/reload-plugins.ts:10 `(_args, context)`
        //   session          src/commands/session/session.tsx:137 `async onDone =>`
        //   skills           src/commands/skills/skills.tsx:5 `(onDone, context)`
        //   stats            src/commands/stats/stats.tsx:4 `async onDone =>`
        //   stickers         src/commands/stickers/stickers.ts:4 `()`
        //   think-back       src/commands/thinkback/thinkback.tsx:548 `(onDone, ...)`
        //   thinkback-play   src/commands/thinkback-play/thinkback-play.ts:18 `()`
        //   upgrade          src/commands/upgrade/upgrade.tsx:9 `(onDone, context)`
        //   usage            src/commands/usage/usage.tsx:4 `(onDone, context)`
        //   version          src/commands/version.ts:3 `async () =>`
        // `/commands` and `/pwd` are CodeNess extensions with no legacy module
        // at all (see `LOCAL_COMMANDS` above); nothing there could reject a
        // typed argument either, so they share the legacy behaviour.
        "agents" | "agents-platform" | "brief" | "chrome" | "clear" | "commands" | "cost"
        | "desktop" | "diff" | "doctor" | "exit" | "extra-usage" | "files" | "fuck"
        | "heapdump" | "help" | "hooks" | "install-slack-app" | "keybindings" | "login"
        | "logout" | "passes" | "pwd" | "rate-limit-options" | "release-notes"
        | "reload-plugins" | "session" | "skills" | "stats" | "think-back" | "thinkback-play"
        | "upgrade" | "usage" | "version" => ArgumentPolicy::Ignored,
        _ => ArgumentPolicy::Consumed,
    }
}

/// Built-in commands legacy keeps out of an external build, split by the
/// mechanism that removes them — the two halves gate differently in the port.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InternalGating {
    /// Removed unless `process.env.USER_TYPE === 'ant'`.
    ///
    /// `INTERNAL_ONLY_COMMANDS` (`src/commands.ts:228-257`) is appended only in
    /// the ant branch of the list builder (`:351-353`); `agents-platform` is a
    /// conditional `require` on the same test (`:52-55`) and `version` adds a
    /// second `isEnabled: () => process.env.USER_TYPE === 'ant'`
    /// (`src/commands/version.ts:14-19`).
    ///
    /// `USER_TYPE` is a runtime variable Rust already models
    /// (`crate::skills::is_ant_user`), so these stay invocable and become
    /// advertised again for an internal user.
    UserType,
    /// Removed by a build-time `feature()` flag that is statically false here.
    ///
    /// `feature()` is a Bun bundle-time construct (`src/commands.ts:63`), so the
    /// `require` yields `null` in a restored build and the entry is spread away
    /// while the list is built (`:70-84`, `:108`, `:328-349`). `remote-control`
    /// additionally gates on `feature('BRIDGE_MODE')` inside `isEnabled()`
    /// (`src/commands/bridge/index.ts:5-18`), and `ultraplan`'s `isEnabled()` is
    /// the constant comparison `"external" === 'ant'`
    /// (`src/commands/ultraplan.tsx:466`).
    ///
    /// There is no runtime signal for these, so an external build must never
    /// advertise them; the handler stays registered so a direct invocation still
    /// reaches the implemented behaviour instead of failing as an unknown
    /// command.
    BuildFeature,
}

/// The legacy gating that keeps a registered built-in out of an external build.
///
/// `getCommands()` builds on the filtered `COMMANDS()` array and then applies
/// `isEnabled()` (`src/commands.ts:484-493`), and the slash dispatcher resolves
/// against that same already-filtered list (`hasCommand`/`getCommand` against
/// `context.options.commands`,
/// `src/utils/processUserInput/processSlashCommand.tsx:333,526`;
/// `findCommand`/`getCommand` at `src/commands.ts:696-727`). Legacy therefore has
/// no second, unfiltered parse path: what is removed is neither advertised nor
/// invocable. `builtInCommandNames()` proves it — 95 names and aliases with
/// `USER_TYPE` unset, and none of these among them.
pub fn internal_gating(name: &str) -> Option<InternalGating> {
    match name {
        "commit" | "commit-push-pr" | "init-verifiers" | "agents-platform" | "bridge-kick"
        | "version" => Some(InternalGating::UserType),
        // `web-setup` sits with the build-feature group because the probed
        // legacy set (`builtInCommandNames()` with USER_TYPE unset,
        // command_registry.rs:1597) EXCLUDES it: its `isEnabled()` is
        // `getFeatureValue_CACHED_MAY_BE_STALE('tengu_cobalt_lantern', false)
        // && isPolicyAllowed('allow_remote_sessions')`
        // (src/commands/remote-setup/index.ts:13-16), false in every probe
        // this tree can run. Unlike a compile-time `feature()` the flag is
        // runtime-openable upstream, so the runtime leg of that gate is the
        // documented `CODENESS_WEB_SETUP_ALLOWED` stand-in (SlashGates in
        // commands.rs), which opens the dispatch — the advertised surfaces
        // stay closed either way, exactly as for `/voice`.
        // `advisor` is NOT in this group. Legacy's own enumeration
        // (`builtInCommandNames()` with USER_TYPE unset, the 95-name probe
        // pinned below) includes `advisor`, so it is advertised for external
        // users; only its *runtime* configurable-ness is gated
        // (`SlashGates::advisor_configurable`, legacy `canUserConfigure`).
        "voice" | "brief" | "ultraplan" | "remote-control" | "web-setup" => {
            Some(InternalGating::BuildFeature)
        }
        _ => None,
    }
}

/// Whether a built-in command is advertised, given whether the caller is an
/// internal (`USER_TYPE === 'ant'`) user.
///
/// Split out as a pure function so a test can pin the gating decision instead of
/// racing another test that mutates the process environment. Production reads
/// the live [`crate::skills::is_ant_user`] via [`is_advertised`].
pub fn is_advertised_for(command: &CommandSpec, is_ant_user: bool) -> bool {
    match internal_gating(command.name) {
        None => true,
        Some(InternalGating::BuildFeature) => false,
        Some(InternalGating::UserType) => is_ant_user,
    }
}

/// Whether a built-in command is advertised to the user: listed by `/commands`
/// and `/help`, offered as a `/` typeahead suggestion, and listed by `/skills`.
///
/// Legacy's advertised set and its invocable set are one filtered array, so a
/// command an external build removes is hidden here too while Rust keeps it
/// registered for lookup. `USER_TYPE` is read per call, so an internal user sees
/// exactly what legacy's ant branch sees; the build-time half has no runtime
/// signal and stays hidden.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_advertised(command: &CommandSpec) -> bool {
    is_advertised_for(command, crate::skills::is_ant_user())
}

/// The static (environment-independent) half of that split: the commands legacy
/// marks `isHidden: true` as a literal — the flag that hides a command from
/// every human-facing advertiser while leaving it in the command array, so it
/// stays callable.
///
/// This is a *second*, independent filter and must not be folded into
/// [`is_advertised`]. That one answers legacy's array-membership question
/// (`INTERNAL_ONLY_COMMANDS` / a statically-false `feature()` flag remove the
/// entry, which is why it drives the catalog at [`catalog_from`]); `isHidden`
/// answers only "should a human be shown this", and legacy applies it at three
/// consumers and conspicuously not at the others:
///
/// - shown nowhere: `/help`'s builtin list (`src/components/HelpV2/HelpV2.tsx:60`),
///   `/help`'s user-command list (`:69`), the `/` typeahead
///   (`src/hooks/useTypeahead.tsx:381`) and its fuzzy index
///   (`src/utils/suggestions/commandSuggestions.ts:36,310`), and the `/commands`
///   listing, which renders that same typeahead set.
/// - still shown: the typeahead's exact-name fallback
///   (`commandSuggestions.ts:386-394,481-484`) offers a hidden command when the
///   typed text matches its name exactly and no visible command shares it, so
///   Rust's prefix suggestions keep theirs too.
/// - never filtered: the SDK init wire `slash_commands`, which selects on
///   `userInvocable !== false` and not on `isHidden`
///   (`src/utils/messages/systemInit.ts:70-72`); the skill/tool listings, which
///   likewise select on `userInvocable` (`src/skills/loadSkillsDir.ts:335`,
///   `src/utils/plugins/loadPluginCommands.ts:321`); and the dispatch path,
///   which resolves against the un-hidden array.
///
/// Only the literal sites are here. Legacy's other `isHidden` declarations are
/// `get isHidden()` accessors over runtime state — `isEnabled()` mirrors
/// (`advisor.ts:102`, `bridge/index.ts:19`, `context/index.ts:17`,
/// `desktop/index.ts:20`, `extra-usage/index.ts:27`, `fast/index.ts:16`,
/// `session/index.ts:10`, `voice/index.ts:13`, `remote-setup/index.ts:14`) and
/// predicates Rust cannot evaluate faithfully (`cost/index.ts:12`,
/// `passes/index.ts:17`, `terminalSetup/index.ts:19`,
/// `remote-env/index.ts:11`). Those vary per host and per session; the four
/// below are the same on every host and in every session, and they are the
/// divergence that reproduces when the port is run on a machine legacy's own
/// probe was taken on.
///
/// `sandbox-toggle/index.ts:39-44` is the exception folded into
/// [`is_legacy_hidden`]: its predicate is constant on this Windows-only build,
/// so it is not a per-host guess (see `commands::sandbox_command_hidden`).
pub(crate) const LEGACY_STATICALLY_HIDDEN: &[&str] = &[
    "heapdump",           // src/commands/heapdump/index.ts:7
    "output-style",       // src/commands/output-style/index.ts:7
    "rate-limit-options", // src/commands/rate-limit-options/index.ts:15
    "thinkback-play",     // src/commands/thinkback-play/index.ts:12
];

/// Whether legacy hides a built-in name from the human-facing advertisers.
///
/// Takes a name rather than a `&CommandSpec` because the surfaces that need it
/// hold a `DiscoveredCommand`, whose `source` says where the entry came from but
/// not whether it is one of the static built-ins.
pub fn is_legacy_hidden(name: &str) -> bool {
    LEGACY_STATICALLY_HIDDEN.contains(&name)
        // The one runtime `isHidden` getter that is constant on this build:
        // `!isSupportedPlatform() || !isPlatformInEnabledList()`
        // (`src/commands/sandbox-toggle/index.ts:39-44`) and platform support
        // is a compile-time `false` here (`rust/commands.rs:9566-9568`). See
        // `commands::sandbox_command_hidden` for why the second term is
        // unreachable until a supported backend exists.
        || (name == "sandbox" && crate::commands::sandbox_command_hidden())
}

/// Whether a human-facing advertiser — `/help`, the `/commands` listing, the `/`
/// typeahead, the shell-completion generator — should show this built-in.
///
/// This is [`is_advertised_for`] minus legacy's display-only `isHidden` set,
/// which is exactly the pair of filters the legacy consumers above apply. It
/// never affects callability: dispatch resolves built-ins through [`lookup`],
/// which reads the unfiltered registry.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_shown_to_user_for(command: &CommandSpec, is_ant_user: bool) -> bool {
    is_advertised_for(command, is_ant_user) && !is_legacy_hidden(command.name)
}

/// [`is_shown_to_user_for`] with the live `USER_TYPE`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_shown_to_user(command: &CommandSpec) -> bool {
    CommandContext::current().is_visible(command)
}

/// [`is_shown_to_user`] against an explicit runtime context.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_shown_to_user_in(command: &CommandSpec, context: &CommandContext) -> bool {
    context.is_visible(command)
}

/// Whether a slash name may be dispatched in this runtime context.
///
/// Legacy's dispatcher resolves against `getCommands()`, so a command removed
/// by `meetsAvailabilityRequirement()` or `isCommandEnabled()` is an unknown
/// command, not merely absent from the menu. The pure `slash::dispatch` parser
/// stays context-free for its unit tests; interactive/print hosts call this
/// after parsing to reject a disabled command.
pub fn is_invocable_in(name: &str, context: &CommandContext) -> bool {
    lookup(name)
        .is_some_and(|(spec, _)| context.availability_ok(spec.name) && context.enabled(spec.name))
}

/// [`is_invocable_in`] with the live process context.
pub fn is_invocable(name: &str) -> bool {
    is_invocable_in(name, &CommandContext::current())
}
