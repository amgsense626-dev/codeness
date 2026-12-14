//! Environment inheritance policy for extension-owned subprocesses.
//!
//! Compatibility is the default. Strict automation removes inherited secrets
//! unless their exact names are explicitly allowlisted; non-sensitive process
//! variables, including Windows process-launch variables, remain inherited.

use std::{collections::BTreeSet, ffi::OsString, process::Command, sync::RwLock};

pub const SUBPROCESS_ENV_ALLOWLIST: &str = "CODENESS_SUBPROCESS_ENV_ALLOWLIST";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SubprocessEnvMode {
    #[default]
    Compatibility,
    StrictAutomation,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubprocessEnvPolicy {
    pub mode: SubprocessEnvMode,
    allowlist: BTreeSet<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AllowlistError {
    InvalidEntry(String),
    NonUnicode,
}

impl std::fmt::Display for AllowlistError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidEntry(entry) => write!(
                formatter,
                "invalid subprocess environment allowlist entry {entry:?}: expected [A-Za-z_][A-Za-z0-9_]*"
            ),
            Self::NonUnicode => formatter
                .write_str("subprocess environment allowlist must contain a valid Unicode value"),
        }
    }
}

impl std::error::Error for AllowlistError {}

impl SubprocessEnvPolicy {
    pub fn compatibility() -> Self {
        Self::default()
    }

    pub fn strict_automation<I, S>(allowlist: I) -> Result<Self, AllowlistError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut normalized = BTreeSet::new();
        for entry in allowlist {
            normalized.insert(normalize_allowlist_entry(entry.as_ref())?);
        }
        Ok(Self {
            mode: SubprocessEnvMode::StrictAutomation,
            allowlist: normalized,
        })
    }

    /// Build strict policy from the comma/whitespace-separated names in
    /// `CODENESS_SUBPROCESS_ENV_ALLOWLIST`. No values are read from the
    /// allowlisted variables themselves.
    pub fn strict_automation_from_process() -> Result<Self, AllowlistError> {
        let raw = match std::env::var(SUBPROCESS_ENV_ALLOWLIST) {
            Ok(value) => value,
            Err(std::env::VarError::NotPresent) => String::new(),
            Err(std::env::VarError::NotUnicode(_)) => return Err(AllowlistError::NonUnicode),
        };
        let entries: Vec<&str> = raw
            .split(|character: char| {
                character == ',' || character == ';' || character.is_whitespace()
            })
            .filter(|entry| !entry.is_empty())
            .collect();
        Self::strict_automation(entries)
    }

    pub fn allows(&self, name: &str) -> bool {
        self.allowlist.contains(&name.to_ascii_uppercase())
    }
}

fn normalize_allowlist_entry(entry: &str) -> Result<String, AllowlistError> {
    let mut bytes = entry.bytes();
    let valid_first = bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_');
    if !valid_first || !bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_') {
        return Err(AllowlistError::InvalidEntry(entry.to_owned()));
    }
    Ok(entry.to_ascii_uppercase())
}

static POLICY: RwLock<Option<SubprocessEnvPolicy>> = RwLock::new(None);

pub fn current_subprocess_env_policy() -> SubprocessEnvPolicy {
    POLICY
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
        .unwrap_or_default()
}

pub fn install_subprocess_env_policy(policy: SubprocessEnvPolicy) {
    *POLICY
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(policy);
}

/// Integration point for strict headless startup. Install only after the CLI
/// has resolved that the whole session is strict automation.
#[allow(dead_code)] // Installed by the strict-headless startup owner.
pub fn install_strict_automation_from_process() -> Result<SubprocessEnvPolicy, AllowlistError> {
    let policy = SubprocessEnvPolicy::strict_automation_from_process()?;
    install_subprocess_env_policy(policy.clone());
    Ok(policy)
}

fn scrub_sensitive_inheritance(command: &mut Command, allowlist: &BTreeSet<String>) {
    let denied: Vec<OsString> = std::env::vars_os()
        .filter_map(|(name, _)| {
            let text = name.to_string_lossy();
            let allowed = allowlist.contains(&text.to_ascii_uppercase());
            (is_sensitive_env_name(&text) && !allowed).then_some(name)
        })
        .collect();
    for name in denied {
        command.env_remove(name);
    }
}

/// MCP stdio servers and their headers helpers share this inheritance policy.
/// Apply before explicit per-server `transport.env`, which is configuration
/// supplied for that server rather than inherited process state.
pub fn apply_mcp_environment(command: &mut Command) {
    let policy = current_subprocess_env_policy();
    if policy.mode == SubprocessEnvMode::StrictAutomation {
        scrub_sensitive_inheritance(command, &policy.allowlist);
    }
}

/// Compatibility hooks retain their pre-existing unconditional secret scrub;
/// strict automation uses the same classifier with the explicit allowlist.
pub fn apply_hook_environment(command: &mut Command) {
    let policy = current_subprocess_env_policy();
    match policy.mode {
        SubprocessEnvMode::StrictAutomation => {
            scrub_sensitive_inheritance(command, &policy.allowlist);
        }
        SubprocessEnvMode::Compatibility => {
            scrub_sensitive_inheritance(command, &BTreeSet::new());
        }
    }
}

/// Compatibility shells inherit everything unless the historical opt-in scrub
/// is enabled. Strict automation always applies its allowlist-aware scrub.
pub fn apply_shell_environment(command: &mut Command, legacy_scrub_enabled: bool) {
    let policy = current_subprocess_env_policy();
    match policy.mode {
        SubprocessEnvMode::StrictAutomation => {
            scrub_sensitive_inheritance(command, &policy.allowlist);
        }
        SubprocessEnvMode::Compatibility if legacy_scrub_enabled => {
            for key in LEGACY_SHELL_SCRUB_ENV_VARS {
                command.env_remove(key);
                command.env_remove(format!("INPUT_{key}"));
            }
        }
        SubprocessEnvMode::Compatibility => {}
    }
}

pub fn apply_lsp_environment(
    command: &mut Command,
    legacy_scrub_enabled: bool,
    legacy_scrub_keys: &[&str],
) {
    let policy = current_subprocess_env_policy();
    match policy.mode {
        SubprocessEnvMode::StrictAutomation => {
            scrub_sensitive_inheritance(command, &policy.allowlist);
        }
        SubprocessEnvMode::Compatibility if legacy_scrub_enabled => {
            for key in legacy_scrub_keys {
                command.env_remove(key);
                command.env_remove(format!("INPUT_{key}"));
            }
        }
        SubprocessEnvMode::Compatibility => {}
    }
}

const LEGACY_SHELL_SCRUB_ENV_VARS: &[&str] = &[
    "CODENESS_API_KEY",
    "CODENESS_BEDROCK_BEARER_TOKEN",
    "CODENESS_VERTEX_ACCESS_TOKEN",
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "OPENROUTER_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_REFRESH_TOKEN",
    "CLAUDE_CODE_SESSION_ACCESS_TOKEN",
    "CLAUDE_BRIDGE_OAUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
    "CLAUDE_CODE_OAUTH_TOKEN_URL",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_FOUNDRY_API_KEY",
    "ANTHROPIC_CUSTOM_HEADERS",
    "OTEL_EXPORTER_OTLP_HEADERS",
    "OTEL_EXPORTER_OTLP_LOGS_HEADERS",
    "OTEL_EXPORTER_OTLP_METRICS_HEADERS",
    "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_BEARER_TOKEN_BEDROCK",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "AZURE_CLIENT_SECRET",
    "AZURE_CLIENT_CERTIFICATE_PATH",
    "ACTIONS_ID_TOKEN_REQUEST_TOKEN",
    "ACTIONS_ID_TOKEN_REQUEST_URL",
    "ACTIONS_RUNTIME_TOKEN",
    "ACTIONS_RUNTIME_URL",
    "ALL_INPUTS",
    "OVERRIDE_GITHUB_TOKEN",
    "DEFAULT_WORKFLOW_TOKEN",
    "SSH_SIGNING_KEY",
];

const SENSITIVE_ENV_VARS: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_CUSTOM_HEADERS",
    "ANTHROPIC_FOUNDRY_API_KEY",
    "ACTIONS_ID_TOKEN_REQUEST_URL",
    "ACTIONS_RUNTIME_TOKEN",
    "ACTIONS_RUNTIME_URL",
    "ALL_INPUTS",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AZURE_CLIENT_CERTIFICATE_PATH",
    "AZURE_CLIENT_SECRET",
    "AZURE_DEVOPS_EXT_PAT",
    "AZURE_STORAGE_KEY",
    "CODENESS_API_KEY",
    "CODENESS_VERTEX_ACCESS_TOKEN",
    "DOCKER_AUTH_CONFIG",
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "OTEL_EXPORTER_OTLP_HEADERS",
    "OTEL_EXPORTER_OTLP_LOGS_HEADERS",
    "OTEL_EXPORTER_OTLP_METRICS_HEADERS",
    "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
    "OPENAI_API_KEY",
    "OPENROUTER_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_BRIDGE_OAUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR",
    "CLAUDE_CODE_API_KEY_FILE_DESCRIPTOR",
    "CLAUDE_CODE_OAUTH_TOKEN_URL",
    "MYSQL_PWD",
    "REDISCLI_AUTH",
];

/// Classify names only. Values are never inspected or logged.
pub fn is_sensitive_env_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    let normalized = upper.strip_prefix("INPUT_").unwrap_or(&upper);
    if SENSITIVE_ENV_VARS
        .iter()
        .any(|known| known.eq_ignore_ascii_case(normalized))
    {
        return true;
    }
    let parts: Vec<&str> = normalized
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect();
    if parts.iter().any(|part| {
        matches!(
            *part,
            "TOKEN"
                | "SECRET"
                | "SECRETS"
                | "PASSWORD"
                | "PASSWD"
                | "PASSPHRASE"
                | "APIKEY"
                | "ACCESSKEY"
                | "PRIVATEKEY"
                | "SECRETKEY"
                | "SIGNINGKEY"
                | "ENCRYPTIONKEY"
                | "CREDENTIAL"
                | "CREDENTIALS"
                | "AUTHORIZATION"
                | "BEARER"
                | "COOKIE"
                | "COOKIES"
        )
    }) {
        return true;
    }
    parts.windows(2).any(|pair| {
        matches!(
            pair,
            ["API", "KEY"]
                | ["ACCESS", "KEY"]
                | ["PRIVATE", "KEY"]
                | ["SIGNING", "KEY"]
                | ["ENCRYPTION", "KEY"]
                | ["CLIENT", "SECRET"]
                | ["CLIENT", "CERTIFICATE"]
        )
    }) || ["TOKEN", "SECRET", "PASSWORD", "PASSWD", "CREDENTIAL"]
        .iter()
        .any(|suffix| normalized.ends_with(suffix))
}
