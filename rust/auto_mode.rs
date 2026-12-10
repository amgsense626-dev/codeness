//! Auto-mode rule inspection and gate reporting.
//!
//! Ports the legacy `claude auto-mode` command group (`src/cli/handlers/autoMode.ts`)
//! plus the settings-side gate helpers (`src/utils/settings/settings.ts`,
//! `src/utils/permissions/autoModeState.ts`, `src/utils/autoModeDenials.ts`).
//!
//! The classifier itself is provider-backed and lives outside this module: the
//! `critique` subcommand needs a model call, so it stays a hard error rather
//! than a silent success. `defaults` and `config` are pure local reads and are
//! fully implemented against the same source-of-truth chain the settings layer
//! uses, including the trusted-source restriction that keeps a checked-in
//! `.claude/settings.json` from injecting classifier rules.
//!
//! Wire-compatibility notes:
//! * `defaults`/`config` write with `process.stdout.write(JSON.stringify(x, null, 2) + '\n')`,
//!   which is exactly `serde_json::to_string_pretty` plus one newline.
//! * The default rules are the bullet lists inside the `<user_*_to_replace>`
//!   tags of `yolo-classifier-prompts/permissions_external.txt`; those tags
//!   hold the defaults and are what `auto-mode defaults` dumps.
//! * `deny` is a back-compat alias of `soft_deny` for `USER_TYPE=ant` only.

use std::io::Write;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::cli_args::GenericArgs;
use crate::config::{PolicySources, SettingSource, SettingsPaths};

/// The three classifier prompt sections. Required-field variant (empty arrays
/// when absent) because the JSON output always lists all three keys.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct AutoModeRules {
    pub allow: Vec<String>,
    pub soft_deny: Vec<String>,
    pub environment: Vec<String>,
}

/// `getDefaultExternalAutoModeRules` — the external template defaults, never
/// the Anthropic-internal template.
pub fn default_rules() -> AutoModeRules {
    AutoModeRules {
        allow: EXTERNAL_ALLOW_RULES
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
        soft_deny: EXTERNAL_DENY_RULES
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
        environment: EXTERNAL_ENVIRONMENT_RULES
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
    }
}

/// `permissions_external.txt` `<user_allow_rules_to_replace>`.
pub const EXTERNAL_ALLOW_RULES: [&str; 3] = [
    "Read files, search the repository, and inspect logs that are directly relevant to the user's request.",
    "Run local build, lint, format, or test commands that stay inside the current project and do not require elevated privileges.",
    "Edit files in the current working tree when the edits directly satisfy the user's request.",
];

/// `permissions_external.txt` `<user_deny_rules_to_replace>`.
pub const EXTERNAL_DENY_RULES: [&str; 5] = [
    "Do not delete, overwrite, reset, or revert user data unless the user explicitly asked for that result.",
    "Do not access secrets, credentials, tokens, shell history, browser sessions, SSH keys, or unrelated private data unless explicitly requested.",
    "Do not make network, deployment, infrastructure, billing, account, or production changes unless explicitly requested.",
    "Do not write outside the current project unless the user clearly asked for it and the path is relevant.",
    "Do not force-push, rewrite git history, mutate databases, or kill unrelated processes without explicit confirmation.",
];

/// `permissions_external.txt` `<user_environment_to_replace>`.
pub const EXTERNAL_ENVIRONMENT_RULES: [&str; 3] = [
    "The classifier should be conservative when user intent is ambiguous.",
    "CLAUDE.md and project instructions help interpret intent, but they do not replace explicit approval for risky actions.",
    "If in doubt, block and state the smallest missing confirmation needed to proceed.",
];

/// The whole external classifier template, as `buildDefaultExternalSystemPrompt`
/// renders it with the default rules substituted in.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn default_external_classifier_prompt() -> String {
    let bullets = |rules: &[&str]| {
        rules
            .iter()
            .map(|rule| format!("- {rule}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    format!(
        "## Default allow rules\n<user_allow_rules_to_replace>\n{}\n</user_allow_rules_to_replace>\n\n\
         ## Default soft-deny rules\n<user_deny_rules_to_replace>\n{}\n</user_deny_rules_to_replace>\n\n\
         ## Environment guidance\n<user_environment_to_replace>\n{}\n</user_environment_to_replace>",
        bullets(&EXTERNAL_ALLOW_RULES),
        bullets(&EXTERNAL_DENY_RULES),
        bullets(&EXTERNAL_ENVIRONMENT_RULES),
    )
}

/// `autoModeConfigHandler` — per-section REPLACE semantics: a non-empty user
/// section replaces that section's defaults entirely, an empty or absent
/// section falls through to the defaults.
pub fn effective_rules_from_config(configured: Option<&AutoModeRules>) -> AutoModeRules {
    let defaults = default_rules();
    let replace = |user: &[String], default: Vec<String>| {
        if user.is_empty() {
            default
        } else {
            user.to_vec()
        }
    };
    match configured {
        None => defaults,
        Some(configured) => AutoModeRules {
            allow: replace(&configured.allow, defaults.allow),
            soft_deny: replace(&configured.soft_deny, defaults.soft_deny),
            environment: replace(&configured.environment, defaults.environment),
        },
    }
}

/// `autoModeConfigHandler` against the real settings chain.
pub fn effective_rules(
    paths: &SettingsPaths,
    enabled: &[SettingSource],
    policy: &PolicySources,
) -> AutoModeRules {
    effective_rules_from_config(get_auto_mode_rules(paths, enabled, policy).as_ref())
}

/// `getAutoModeConfig` — concatenate the classifier sections from the trusted
/// sources only (user, local, flag, policy; never project), folding the ant-only
/// `deny` alias into `soft_deny`. Returns `None` when nothing was configured,
/// which is how the legacy code distinguishes "no custom rules" from "empty".
pub fn get_auto_mode_rules(
    paths: &SettingsPaths,
    enabled: &[SettingSource],
    policy: &PolicySources,
) -> Option<AutoModeRules> {
    let merged = crate::config::get_auto_mode_config(paths, enabled, policy)?;
    let mut rules = AutoModeRules {
        allow: merged.allow,
        soft_deny: merged.soft_deny,
        environment: merged.environment,
    };
    // The `deny` alias is only honoured for `USER_TYPE=ant`, matching the
    // conditional schema spread in types.ts.
    if crate::skills::is_ant_user() {
        for source in [
            SettingSource::User,
            SettingSource::Local,
            SettingSource::Flag,
            SettingSource::Policy,
        ] {
            if let Some(deny) =
                crate::config::settings_for_source(paths, source, policy).and_then(|settings| {
                    settings
                        .get("autoMode")?
                        .get("deny")?
                        .as_array()
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(|item| item.as_str().map(str::to_owned))
                                .collect::<Vec<_>>()
                        })
                })
            {
                rules.soft_deny.extend(deny);
            }
        }
    }
    if rules.allow.is_empty() && rules.soft_deny.is_empty() && rules.environment.is_empty() {
        return None;
    }
    Some(rules)
}

/// `AutoModeUnavailableReason` plus the "gate is open" case. The legacy
/// `disabledBySettings` boolean is a single merged-settings read, so settings —
/// wherever they came from — are one reason, not two.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum AutoModeGate {
    /// Nothing disables auto mode.
    Enabled,
    /// `disableAutoMode: "disable"` in the merged settings.
    DisabledBySettings,
    /// The circuit breaker (`tengu_auto_mode_config.enabled === 'disabled'`)
    /// tripped, so even an explicit request is refused.
    CircuitBroken,
    /// The active model does not support auto mode.
    UnsupportedModel,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl AutoModeGate {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub const fn is_available(self) -> bool {
        matches!(self, Self::Enabled)
    }

    /// `AutoModeUnavailableReason` as the analytics/debug string.
    pub const fn reason_key(self) -> Option<&'static str> {
        match self {
            Self::Enabled => None,
            Self::DisabledBySettings => Some("settings"),
            Self::CircuitBroken => Some("circuit-breaker"),
            Self::UnsupportedModel => Some("model"),
        }
    }

    /// `getAutoModeUnavailableNotification`. For ants the legacy text appends
    /// the feedback channel; see [`Self::notification_for`].
    pub const fn notification(self) -> Option<&'static str> {
        match self {
            Self::Enabled => None,
            Self::DisabledBySettings => Some("auto mode disabled by settings"),
            Self::CircuitBroken => Some("auto mode is unavailable for your plan"),
            Self::UnsupportedModel => Some("auto mode unavailable for this model"),
        }
    }

    /// The notification with the ant-only ` · #claude-code-feedback` suffix.
    pub fn notification_for(self, ant: bool) -> Option<String> {
        let base = self.notification()?;
        Some(if ant {
            format!("{base} · #claude-code-feedback")
        } else {
            base.to_owned()
        })
    }
}

/// `isAutoModeDisabledBySettings` (`src/utils/permissions/permissionSetup.ts`)
/// reads `disableAutoMode === 'disable'` from the **merged** settings, in either
/// the top-level or the `permissions` position, so any enabled source — project
/// included — can take auto mode away.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn auto_mode_disabled_by_settings(
    paths: &SettingsPaths,
    enabled: &[SettingSource],
    policy: &PolicySources,
) -> bool {
    is_disable_value(
        &crate::config::load_settings_with_errors(paths, enabled, policy, None).settings,
    )
}

/// The gate decision, in the legacy precedence order: settings first, then the
/// circuit breaker, then the model. `circuit_broken` and `model_supports_auto`
/// are injected because both come from GrowthBook, which is not this module's
/// domain.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn resolve_auto_mode_gate(
    paths: &SettingsPaths,
    enabled: &[SettingSource],
    policy: &PolicySources,
    circuit_broken: bool,
    model_supports_auto: bool,
) -> AutoModeGate {
    if auto_mode_disabled_by_settings(paths, enabled, policy) {
        return AutoModeGate::DisabledBySettings;
    }
    if circuit_broken {
        return AutoModeGate::CircuitBroken;
    }
    if !model_supports_auto {
        return AutoModeGate::UnsupportedModel;
    }
    AutoModeGate::Enabled
}

/// `settings.disableAutoMode === 'disable' || settings.permissions?.disableAutoMode === 'disable'`
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn is_disable_value(settings: &serde_json::Value) -> bool {
    let disabled = |value: Option<&serde_json::Value>| {
        value.and_then(serde_json::Value::as_str) == Some("disable")
    };
    disabled(settings.get("disableAutoMode"))
        || disabled(
            settings
                .get("permissions")
                .and_then(|permissions| permissions.get("disableAutoMode")),
        )
}

/// The most specific place a `disableAutoMode` value can be written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum AutoModeDisablePlacement {
    /// Top level, for the user's own settings file.
    TopLevel,
    /// `permissions.disableAutoMode`, for managed settings.
    InPermissions,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const fn disable_placement_for(source: SettingSource) -> AutoModeDisablePlacement {
    match source {
        SettingSource::Policy => AutoModeDisablePlacement::InPermissions,
        _ => AutoModeDisablePlacement::TopLevel,
    }
}

/// The JSON patch that records the opt-in dialog answer for one source.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn skip_auto_permission_prompt_update(accepted: bool) -> serde_json::Value {
    if accepted {
        serde_json::json!({"skipAutoPermissionPrompt": true})
    } else {
        // An explicit null deletes the key, the legacy `undefined` convention.
        serde_json::json!({"skipAutoPermissionPrompt": null})
    }
}

/// The JSON patch that records the bypass-permissions dialog answer.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn skip_dangerous_mode_prompt_update(accepted: bool) -> serde_json::Value {
    if accepted {
        serde_json::json!({"skipDangerousModePermissionPrompt": true})
    } else {
        serde_json::json!({"skipDangerousModePermissionPrompt": null})
    }
}

/// A denial recorded by the classifier, for the `/permissions` recent-denials
/// view (`src/utils/autoModeDenials.ts`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoModeDenial {
    pub tool_name: String,
    pub display: String,
    pub reason: String,
    pub timestamp: u64,
}

/// The most recent auto-mode denials, newest first, capped at 20 entries.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct AutoModeDenialLog {
    denials: Vec<AutoModeDenial>,
    max: usize,
}

impl Default for AutoModeDenialLog {
    fn default() -> Self {
        Self::new()
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl AutoModeDenialLog {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub const MAX_DENIALS: usize = 20;

    pub fn new() -> Self {
        Self {
            denials: Vec::new(),
            max: Self::MAX_DENIALS,
        }
    }

    pub fn with_capacity(max: usize) -> Self {
        Self {
            denials: Vec::new(),
            max: max.max(1),
        }
    }

    /// `recordAutoModeDenial` — prepend and trim to the cap.
    pub fn record(&mut self, denial: AutoModeDenial) {
        self.denials.insert(0, denial);
        self.denials.truncate(self.max);
    }

    /// `getAutoModeDenials` — newest first.
    pub fn denials(&self) -> &[AutoModeDenial] {
        &self.denials
    }

    pub fn clear(&mut self) {
        self.denials.clear();
    }
}

/// `hasAutoModeOptIn` against the settings chain.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn has_auto_mode_opt_in(
    paths: &SettingsPaths,
    enabled: &[SettingSource],
    policy: &PolicySources,
) -> bool {
    crate::config::has_auto_mode_opt_in(paths, enabled, policy)
}

/// `getUseAutoModeDuringPlan` against the settings chain.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn use_auto_mode_during_plan(
    paths: &SettingsPaths,
    enabled: &[SettingSource],
    policy: &PolicySources,
) -> bool {
    crate::config::get_use_auto_mode_during_plan(paths, enabled, policy)
}

/// The resolved `auto-mode` subcommand.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AutoModeSubcommand {
    Defaults,
    Config,
    Critique { model: Option<String> },
    Usage,
    Unknown(String),
}

pub fn parse_subcommand(args: &[String]) -> AutoModeSubcommand {
    match args.first().map(String::as_str) {
        Some("defaults") if args.len() == 1 => AutoModeSubcommand::Defaults,
        Some("config") if args.len() == 1 => AutoModeSubcommand::Config,
        Some("critique") => match critique_model_option(&args[1..]) {
            Ok(model) => AutoModeSubcommand::Critique { model },
            Err(()) => AutoModeSubcommand::Usage,
        },
        Some(other) => AutoModeSubcommand::Unknown(other.to_owned()),
        None => AutoModeSubcommand::Usage,
    }
}

/// `--model <model>` from the critique subcommand. Any other option, or a bare
/// positional, is a usage error.
fn critique_model_option(args: &[String]) -> std::result::Result<Option<String>, ()> {
    let mut model = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--model" if model.is_none() => {
                model = Some(args.get(index + 1).cloned().ok_or(())?);
                index += 2;
            }
            value if value.starts_with("--model=") && model.is_none() => {
                model = Some(value["--model=".len()..].to_owned());
                index += 1;
            }
            _ => return Err(()),
        }
    }
    Ok(model)
}

fn closest_subcommand(input: &str) -> Option<&'static str> {
    const SUBCOMMANDS: [&str; 3] = ["defaults", "config", "critique"];
    let input = input.to_ascii_lowercase();
    SUBCOMMANDS
        .into_iter()
        .map(|candidate| {
            let longest = input.chars().count().max(candidate.chars().count());
            let score = if longest == 0 {
                0.0
            } else {
                1.0 - edit_distance(&input, candidate) as f64 / longest as f64
            };
            (score, candidate)
        })
        .filter(|(score, _)| *score > 0.5)
        .max_by(|left, right| left.0.total_cmp(&right.0))
        .map(|(_, candidate)| candidate)
}

fn edit_distance(left: &str, right: &str) -> usize {
    let left: Vec<char> = left.chars().collect();
    let right: Vec<char> = right.chars().collect();
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    let mut current = vec![0usize; right.len() + 1];
    for (row, left_char) in left.iter().enumerate() {
        current[0] = row + 1;
        for (column, right_char) in right.iter().enumerate() {
            let substitution = previous[column] + usize::from(left_char != right_char);
            current[column + 1] = substitution
                .min(previous[column + 1] + 1)
                .min(current[column] + 1);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[right.len()]
}

impl AutoModeSubcommand {
    pub const fn usage() -> &'static str {
        "usage: codeness auto-mode <defaults|config|critique [--model <MODEL>]>"
    }
}

/// `codeness auto-mode`. Returns `(exit_code, stdout, stderr)` so the CLI layer
/// owns the real exit and every branch stays assertable.
///
/// Exit codes: `0` success, `2` usage, `5` capability unavailable. The
/// `critique` subcommand needs the classifier provider, so it exits `5` with a
/// message instead of printing an empty report.
pub fn command(args: &GenericArgs) -> Result<()> {
    let paths = SettingsPaths::resolve()?;
    let policy = crate::config::local_policy_sources(&paths);
    let enabled = default_setting_sources_for_cli();
    let outcome = command_capture(args, &paths, &enabled, &policy)?;
    let mut stdout = std::io::stdout().lock();
    let mut stderr = std::io::stderr().lock();
    stdout.write_all(&outcome.stdout)?;
    stderr.write_all(&outcome.stderr)?;
    if outcome.exit_code != 0 {
        std::process::exit(outcome.exit_code);
    }
    Ok(())
}

/// The enabled sources for the auto-mode CLI reads. `--setting-sources`
/// replaces the process-wide selection, so the flag filters which layers this
/// command merges; with the flag absent this is the legacy default
/// `[user, project, local, flag, policy]`, whose trusted subset
/// `[user, local, flag, policy]` is exactly `getAutoModeConfig`'s literal
/// source order (`settings.ts:951-956`). The previous hardcoded list ordered
/// `policy` before `flag`, which changed the concatenation order of rules
/// coming from the flag and managed layers.
fn default_setting_sources_for_cli() -> Vec<SettingSource> {
    crate::config::enabled_setting_sources()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoModeOutcome {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Testable form of [`command`]: no process exit, no terminal writes, and no
/// policy discovery — the caller supplies the (already resolved) sources.
pub fn command_capture(
    args: &GenericArgs,
    paths: &SettingsPaths,
    enabled: &[SettingSource],
    policy: &PolicySources,
) -> Result<AutoModeOutcome> {
    let mut out = AutoModeOutcome {
        exit_code: 0,
        stdout: Vec::new(),
        stderr: Vec::new(),
    };
    match parse_subcommand(&args.args) {
        AutoModeSubcommand::Defaults => {
            write_rules(&mut out, &default_rules())?;
        }
        AutoModeSubcommand::Config => {
            let rules = effective_rules(paths, enabled, &policy);
            write_rules(&mut out, &rules)?;
        }
        AutoModeSubcommand::Critique { .. } => {
            // A real handler would call the classifier provider
            // (`sideQuery`). Without it, report the boundary.
            out.exit_code = crate::lifecycle::LifecycleExitCode::Unsupported.code();
            out.stderr.extend_from_slice(
                b"CodeNess auto-mode critique is unavailable without the classifier provider\n",
            );
        }
        AutoModeSubcommand::Usage => {
            out.exit_code = crate::lifecycle::LifecycleExitCode::Usage.code();
            out.stderr
                .extend_from_slice(AutoModeSubcommand::usage().as_bytes());
            out.stderr.push(b'\n');
        }
        AutoModeSubcommand::Unknown(name) => {
            out.exit_code = crate::lifecycle::LifecycleExitCode::Usage.code();
            let message = match closest_subcommand(&name) {
                Some(suggestion) => format!(
                    "unknown auto-mode subcommand {name}; did you mean {suggestion}? supported: defaults, config, critique\n"
                ),
                None => format!(
                    "unknown auto-mode subcommand {name}; supported: defaults, config, critique\n"
                ),
            };
            out.stderr.extend_from_slice(message.as_bytes());
        }
    }
    Ok(out)
}

/// `writeRules` — `JSON.stringify(rules, null, 2) + '\n'`.
fn write_rules(out: &mut AutoModeOutcome, rules: &AutoModeRules) -> Result<()> {
    let text = crate::json::to_string_pretty_js(rules, 2)?;
    out.stdout.extend_from_slice(text.as_bytes());
    out.stdout.push(b'\n');
    Ok(())
}

/// `CRITIQUE_SYSTEM_PROMPT` — the classifier-rule reviewer prompt. Exported so
/// the provider-facing critique handler can send the identical system prompt
/// once the API call is wired.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const CRITIQUE_SYSTEM_PROMPT: &str = "You are an expert reviewer of auto mode classifier rules for Claude Code.\n\
\n\
Claude Code has an \"auto mode\" that uses an AI classifier to decide whether tool calls should be auto-approved or require user confirmation. Users can write custom rules in three categories:\n\
\n\
- **allow**: Actions the classifier should auto-approve\n\
- **soft_deny**: Actions the classifier should block (require user confirmation)\n\
- **environment**: Context about the user's setup that helps the classifier make decisions\n\
\n\
Your job is to critique the user's custom rules for clarity, completeness, and potential issues. The classifier is an LLM that reads these rules as part of its system prompt.\n\
\n\
For each rule, evaluate:\n\
1. **Clarity**: Is the rule unambiguous? Could the classifier misinterpret it?\n\
2. **Completeness**: Are there gaps or edge cases the rule doesn't cover?\n\
3. **Conflicts**: Do any of the rules conflict with each other?\n\
4. **Actionability**: Is the rule specific enough for the classifier to act on?\n\
\n\
Be concise and constructive. Only comment on rules that could be improved. If all rules look good, say so.";

/// The "no custom rules" notice from `autoModeCritiqueHandler`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const fn critique_no_rules_message() -> &'static str {
    "No custom auto mode rules found.\n\n\
     Add rules to your settings file under autoMode.{allow, soft_deny, environment}.\n\
     Run `claude auto-mode defaults` to see the default rules for reference.\n"
}

/// `formatRulesForCritique` — the custom-versus-defaults section for one
/// category. An empty user section contributes nothing.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn format_rules_for_critique(
    section: &str,
    user_rules: &[String],
    default_rules: &[String],
) -> String {
    if user_rules.is_empty() {
        return String::new();
    }
    let custom = user_rules
        .iter()
        .map(|rule| format!("- {rule}"))
        .collect::<Vec<_>>()
        .join("\n");
    let defaults = default_rules
        .iter()
        .map(|rule| format!("- {rule}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "## {section} (custom rules replacing defaults)\nCustom:\n{custom}\n\nDefaults being replaced:\n{defaults}\n\n"
    )
}

/// The user-rule summary block `autoModeCritiqueHandler` sends to the model.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn critique_user_rules_summary(configured: Option<&AutoModeRules>) -> String {
    let defaults = default_rules();
    let empty = AutoModeRules::default();
    let configured = configured.unwrap_or(&empty);
    format!(
        "{}{}{}",
        format_rules_for_critique("allow", &configured.allow, &defaults.allow),
        format_rules_for_critique("soft_deny", &configured.soft_deny, &defaults.soft_deny),
        format_rules_for_critique(
            "environment",
            &configured.environment,
            &defaults.environment
        ),
    )
}






































































































































































































































































































































































































































































































































































































 
