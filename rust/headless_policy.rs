//! Side-effect-free startup policy for non-interactive automation.

use std::{ffi::OsStr, fmt};

pub const STRICT_AUTOMATION_ENV: &str = "CODENESS_STRICT_AUTOMATION";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AutomationMode {
    #[default]
    Compatible,
    Strict,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustState {
    Trusted,
    Untrusted,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolicyOutcome {
    Approved,
    ApprovalRequired,
    ConfigurationError,
    PolicyDenied,
}

impl PolicyOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::ApprovalRequired => "approval_required",
            Self::ConfigurationError => "configuration_error",
            Self::PolicyDenied => "policy_denied",
        }
    }

    pub const fn is_approved(self) -> bool {
        matches!(self, Self::Approved)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolicyError {
    pub outcome: PolicyOutcome,
    message: String,
}

impl PolicyError {
    pub fn configuration(message: impl Into<String>) -> Self {
        Self {
            outcome: PolicyOutcome::ConfigurationError,
            message: message.into(),
        }
    }
}

impl fmt::Display for PolicyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.outcome.as_str(), self.message)
    }
}

impl std::error::Error for PolicyError {}

#[allow(dead_code)]
pub fn automation_mode(
    flag: bool,
    environment: Option<&str>,
) -> Result<AutomationMode, PolicyError> {
    automation_mode_for_session(flag, environment.map(OsStr::new), true)
}

pub fn automation_mode_for_session(
    flag: bool,
    environment: Option<&OsStr>,
    non_interactive: bool,
) -> Result<AutomationMode, PolicyError> {
    if !non_interactive {
        return Ok(AutomationMode::Compatible);
    }
    if flag {
        return Ok(AutomationMode::Strict);
    }
    let Some(raw) = environment else {
        return Ok(AutomationMode::Compatible);
    };
    let Some(raw) = raw.to_str() else {
        return Err(PolicyError::configuration(format!(
            "{STRICT_AUTOMATION_ENV} must contain valid Unicode and be one of 1, true, yes, on, 0, false, no, off"
        )));
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(AutomationMode::Strict),
        "0" | "false" | "no" | "off" | "" => Ok(AutomationMode::Compatible),
        _ => Err(PolicyError::configuration(format!(
            "{STRICT_AUTOMATION_ENV} must be one of 1, true, yes, on, 0, false, no, off"
        ))),
    }
}

pub fn stream_json_input_is_non_interactive(
    stream_json_input: bool,
    stdin_is_terminal: bool,
) -> bool {
    stream_json_input && !stdin_is_terminal
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupCapability {
    ProjectSettings,
    ProjectHooks,
    McpHeadersHelper,
    ProjectMcp,
    ExecutableExtensions,
}

impl StartupCapability {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ProjectSettings => "project_settings",
            Self::ProjectHooks => "project_hooks",
            Self::McpHeadersHelper => "mcp_headers_helper",
            Self::ProjectMcp => "project_mcp",
            Self::ExecutableExtensions => "executable_extensions",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartupPlan {
    pub trusted_settings_only: bool,
    pub project_settings: PolicyOutcome,
    pub project_hooks: PolicyOutcome,
    pub mcp_headers_helper: PolicyOutcome,
    pub project_mcp: PolicyOutcome,
    pub executable_extensions: PolicyOutcome,
}

impl StartupPlan {
    pub const fn compatible() -> Self {
        Self {
            trusted_settings_only: false,
            project_settings: PolicyOutcome::Approved,
            project_hooks: PolicyOutcome::Approved,
            mcp_headers_helper: PolicyOutcome::Approved,
            project_mcp: PolicyOutcome::Approved,
            executable_extensions: PolicyOutcome::Approved,
        }
    }

    pub const fn decisions(&self) -> [(StartupCapability, PolicyOutcome); 5] {
        [
            (StartupCapability::ProjectSettings, self.project_settings),
            (StartupCapability::ProjectHooks, self.project_hooks),
            (StartupCapability::McpHeadersHelper, self.mcp_headers_helper),
            (StartupCapability::ProjectMcp, self.project_mcp),
            (
                StartupCapability::ExecutableExtensions,
                self.executable_extensions,
            ),
        ]
    }

    pub fn load_project_hooks<T>(&self, load: impl FnOnce() -> T) -> Option<T> {
        if self.project_hooks.is_approved() {
            Some(load())
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkillShellSource {
    Workspace,
    Operator,
}

pub fn skill_shell_allowed(source: SkillShellSource, executable_extensions_approved: bool) -> bool {
    source == SkillShellSource::Operator || executable_extensions_approved
}

pub fn evaluate_startup(
    mode: AutomationMode,
    non_interactive: bool,
    trust: TrustState,
) -> Result<StartupPlan, PolicyError> {
    if !non_interactive || mode == AutomationMode::Compatible {
        return Ok(StartupPlan::compatible());
    }
    match trust {
        TrustState::Trusted => Ok(StartupPlan::compatible()),
        TrustState::Untrusted => Ok(StartupPlan {
            trusted_settings_only: true,
            project_settings: PolicyOutcome::ApprovalRequired,
            project_hooks: PolicyOutcome::ApprovalRequired,
            mcp_headers_helper: PolicyOutcome::ApprovalRequired,
            project_mcp: PolicyOutcome::ApprovalRequired,
            executable_extensions: PolicyOutcome::ApprovalRequired,
        }),
        TrustState::Unknown => Err(PolicyError::configuration(
            "workspace trust could not be resolved; set CODENESS_CONFIG_DIR to a readable config home or accept trust interactively",
        )),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpSource {
    CommandLine,
    User,
    Project,
    Managed,
}

impl McpSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CommandLine => "command_line",
            Self::User => "user",
            Self::Project => "project",
            Self::Managed => "managed",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpApproval {
    Approved,
    Pending,
    Rejected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpConfiguration {
    Valid,
    Invalid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpPolicy {
    Allowed,
    Denied,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct McpServerInput {
    pub source: McpSource,
    pub approval: McpApproval,
    pub configuration: McpConfiguration,
    pub policy: McpPolicy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct McpServerDecision {
    pub source: McpSource,
    pub outcome: PolicyOutcome,
}

impl McpServerDecision {
    pub fn load<T>(self, load: impl FnOnce() -> T) -> Option<T> {
        if self.outcome.is_approved() {
            Some(load())
        } else {
            None
        }
    }
}

pub fn evaluate_mcp_server(input: McpServerInput) -> McpServerDecision {
    let outcome = if input.configuration == McpConfiguration::Invalid {
        PolicyOutcome::ConfigurationError
    } else if input.policy == McpPolicy::Denied {
        PolicyOutcome::PolicyDenied
    } else if input.approval == McpApproval::Approved {
        PolicyOutcome::Approved
    } else {
        PolicyOutcome::ApprovalRequired
    };
    McpServerDecision {
        source: input.source,
        outcome,
    }
}
