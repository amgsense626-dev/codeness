//! Workspace-trust enforcement seam: **is this workspace trusted, and may this
//! trust-sensitive action run?**
//!
//! `config::resolve_workspace_trust` answers the *startup* question — should the
//! dialog be rendered, and what happened when it was. That verdict is not itself
//! a permission: legacy never asks "is the workspace trusted?" in the abstract,
//! it asks it at each place a settings-controlled value would cause the process
//! to **execute a command** or **reach the network with project-chosen
//! credentials**, and it always adds two qualifiers that a bare boolean loses
//! ([`WorkspaceTrust`] keeps them):
//!
//! 1. **which setting source** supplied the value — only `projectSettings` and
//!    `localSettings` are gated, because those are the two files a cloned
//!    repository controls. `isApiKeyHelperFromProjectOrLocalSettings`
//!    (`src/utils/auth.ts:370-382`), `isAwsAuthRefreshFromProjectSettings`
//!    (`:395-407`), `isAwsCredentialExportFromProjectSettings` (`:420-432`),
//!    `isGcpAuthRefreshFromProjectSettings` (`:886`), and
//!    `isMcpServerFromProjectOrLocalSettings` (`src/services/mcp/headersHelper.ts:44`)
//!    are all the same two-source test. A user-scope or managed helper is never
//!    gated — exactly as in legacy.
//! 2. **whether the session is headless** — `&& !getIsNonInteractiveSession()`.
//!    Most gates carry it (`src/utils/auth.ts:552`, `:627`, `:891`, `:1010`,
//!    `src/services/mcp/headersHelper.ts:45`), which is legacy's own documented
//!    "`-p` means the dialog was skipped and the run is considered trusted"
//!    rule (`src/main.tsx:363-364`, `-p` help text at `:982`).
//!    `otelHeadersHelper` is the exception and has **no** headless escape
//!    (`src/utils/auth.ts:1793-1799`: `if (!hasTrust) return {}`), which is why
//!    the requirement is a value and not a bool.
//!
//! This module is the single place those two qualifiers, the three trust states
//! and the per-action requirement are combined, so a call site cannot pick up
//! one qualifier and drop the other.
//!
//! Declared as a submodule of `rust/permissions.rs` via `#[path]` (the same
//! device `rust/auth.rs:3024` uses for `api_key_helper_gate`) rather than from
//! `main.rs`, so this lane does not edit the crate's module list and cannot
//! collide with a lane that owns `main.rs`.
//!
//! ## Relationship to `auth::api_key_helper_gate`
//!
//! `api_key_helper_gate` answers the same question for the one action that
//! spawns a credential helper, and it is already wired
//! (`rust/auth.rs:3797-3834`). It deliberately applies the **stricter** of
//! legacy's two apiKeyHelper rules. This module keeps both rules distinguishable
//! ([`TrustRequirement::WorkspaceTrustOrHeadless`] = the executor's rule,
//! `src/utils/auth.ts:550-560`; [`TrustRequirement::WorkspaceTrustStrict`] = the
//! prefetch's rule, `:595-607`) and its tests pin that the strict rule denies
//! exactly the case the loose one allows. Choosing the loose rule at a spawn
//! site is therefore a visible, reviewable decision rather than a default.

use std::path::Path;

use crate::config::{self, SettingSource, TrustOutcome, TrustSkipReason};

/// The trust question as a value, with legacy's third case made explicit.
///
/// `bool` is not enough: a headless or demo run never asked, so "not trusted"
/// and "never asked" have to be distinguishable — the strict requirement below
/// fails closed on both, the loose one only on the second (`-p` is allowed by
/// legacy's own headless term, not by trust).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkspaceTrust {
    /// Acceptance is on record: `checkHasTrustDialogAccepted()` answered true
    /// (`src/utils/config.ts:734-780`) or the session accepted the dialog
    /// (`getSessionTrustAccepted()`, consulted first at `:746`).
    Trusted,
    /// Trust was resolved and refused — legacy's `NeedsPrompt`, i.e. no session
    /// acceptance and no persisted entry for the project key or any ancestor
    /// (`src/utils/config.ts:742-780`). A caller that reaches this state in a
    /// running session is in a directory the user never trusted.
    Untrusted,
    /// No acceptance is available *and none was asked for in this process*:
    /// legacy's headless skip, the `IS_DEMO`/`CLUBBIT` skips, or a subsystem
    /// consulting the seam before startup resolved the dialog.
    ///
    /// Fail-closed by construction: [`TrustRequirement::WorkspaceTrustStrict`]
    /// denies it, and [`TrustRequirement::WorkspaceTrustOrHeadless`] allows it
    /// only through the explicit headless term. This matches
    /// `config::has_effective_trust`'s documented fail-closed divergence for
    /// demo/agent-harness runs (`rust/config.rs:6982-6990`).
    Unknown,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl WorkspaceTrust {
    /// Fold one startup verdict into the three states.
    ///
    /// `Skipped(NonInteractive)` is [`WorkspaceTrust::Unknown`] on purpose, not
    /// `Trusted`: legacy's headless term is a *separate disjunct* of the gate
    /// expression, not evidence of trust. Folding it into `Trusted` here would
    /// silently grant the `otelHeadersHelper` gate, which has no headless
    /// escape.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn from_outcome(outcome: &TrustOutcome) -> Self {
        match outcome {
            TrustOutcome::Trusted => Self::Trusted,
            TrustOutcome::NeedsPrompt { .. } => Self::Untrusted,
            TrustOutcome::Skipped(
                TrustSkipReason::NonInteractive
                | TrustSkipReason::DemoMode
                | TrustSkipReason::ClaudeBit,
            ) => Self::Unknown,
        }
    }

    /// Fold the *optional* startup verdict — `main.rs` holds
    /// `Option<config::TrustOutcome>` (`main.rs:1843-1862`) and answers `None`
    /// on the flows that return before the dialog, which is exactly
    /// [`WorkspaceTrust::Unknown`].
    pub fn from_resolved(outcome: Option<&TrustOutcome>) -> Self {
        match outcome {
            Some(outcome) => Self::from_outcome(outcome),
            None => Self::Unknown,
        }
    }

    /// Only a recorded acceptance counts. `Unknown` is not trust.
    pub const fn is_trusted(self) -> bool {
        matches!(self, Self::Trusted)
    }
}

/// What one gate needs before it may run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum TrustRequirement {
    /// Not trust-sensitive at this source — legacy applies no check at all.
    None,
    /// `checkHasTrustDialogAccepted() || getIsNonInteractiveSession()`.
    WorkspaceTrustOrHeadless,
    /// `checkHasTrustDialogAccepted()` alone — no headless escape.
    WorkspaceTrustStrict,
}

/// The settings-controlled actions legacy gates on workspace trust.
///
/// Every variant names a value a repository can set in `.codeness/settings.json` or
/// `.codeness/settings.local.json` and whose effect is to run a command or send
/// project-chosen credentials to the network — the exact list
/// `TrustDialog` warns the user about
/// (`src/components/TrustDialog/utils.ts:29-212`: hooks, statusLine,
/// fileSuggestion, apiKeyHelper, awsAuthRefresh/awsCredentialExport,
/// gcpAuthRefresh, otelHeadersHelper).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum TrustSensitiveAction {
    /// `_executeApiKeyHelper` — `src/utils/auth.ts:550-560`.
    ApiKeyHelper,
    /// `runAwsAuthRefresh` — `src/utils/auth.ts:624-635`.
    AwsAuthRefresh,
    /// The `awsCredentialExport` sibling, prefetch-gated together with
    /// `awsAuthRefresh` at `src/utils/auth.ts:1037-1047`.
    AwsCredentialExport,
    /// `refreshGcpCredentialsIfNeeded` — `src/utils/auth.ts:886-899`, prefetched
    /// through the same rule at `:1006-1014`.
    GcpAuthRefresh,
    /// `runOtelHeadersHelper` — `src/utils/auth.ts:1793-1799`. No headless
    /// escape.
    OtelHeadersHelper,
    /// `getMcpHeadersFromHelper` — `src/services/mcp/headersHelper.ts:42-57`.
    McpHeadersHelper,
    /// `shouldSkipHookDueToTrust` — `src/utils/hooks.ts:286-296`, the
    /// centralized gate whose own comment calls it RCE protection.
    HookCommand,
    /// `statusLine` — same predicate, consulted at `hooks.ts:294` for the
    /// `statusLine`/`fileSuggestion` keys.
    StatusLine,
    /// `fileSuggestion` — as [`TrustSensitiveAction::StatusLine`].
    FileSuggestion,
    /// Plugin startup checks — `src/utils/plugins/performStartupChecks.tsx:28`.
    PluginCommand,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl TrustSensitiveAction {
    /// The gate legacy applies to this action *when it is project-scoped*.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub const fn requirement(self) -> TrustRequirement {
        match self {
            // No headless escape (`src/utils/auth.ts:1793-1799`).
            Self::OtelHeadersHelper => TrustRequirement::WorkspaceTrustStrict,
            // The hook gate is `shouldSkipHookDueToTrust`
            // (`src/utils/hooks.ts:286-296`), which is
            // `!isNonInteractiveSession && !checkHasTrustDialogAccepted()` —
            // the same shape as the auth helpers.
            Self::ApiKeyHelper
            | Self::AwsAuthRefresh
            | Self::AwsCredentialExport
            | Self::GcpAuthRefresh
            | Self::McpHeadersHelper
            | Self::HookCommand
            | Self::StatusLine
            | Self::FileSuggestion
            | Self::PluginCommand => TrustRequirement::WorkspaceTrustOrHeadless,
        }
    }

    /// `true` when honouring this setting runs a command. Legacy gates the whole
    /// family for the same reason — a file the repository controls decides what
    /// the process executes — and the predicate exists so a caller that must
    /// refuse a spawn even where legacy only warns can say so.
    pub const fn is_command_executing(self) -> bool {
        matches!(
            self,
            Self::ApiKeyHelper
                | Self::AwsAuthRefresh
                | Self::AwsCredentialExport
                | Self::GcpAuthRefresh
                | Self::OtelHeadersHelper
                | Self::McpHeadersHelper
                | Self::HookCommand
                | Self::StatusLine
                | Self::FileSuggestion
                | Self::PluginCommand
        )
    }

    /// The legacy anchor this variant's rule comes from, cited in refusals.
    pub const fn anchor(self) -> &'static str {
        match self {
            Self::ApiKeyHelper => "src/utils/auth.ts:550-560",
            Self::AwsAuthRefresh => "src/utils/auth.ts:624-635",
            Self::AwsCredentialExport => "src/utils/auth.ts:1037-1047",
            Self::GcpAuthRefresh => "src/utils/auth.ts:886-899",
            Self::OtelHeadersHelper => "src/utils/auth.ts:1793-1799",
            Self::McpHeadersHelper => "src/services/mcp/headersHelper.ts:42-57",
            Self::HookCommand => "src/utils/hooks.ts:286-296",
            Self::StatusLine => "src/utils/hooks.ts:294",
            Self::FileSuggestion => "src/utils/hooks.ts:294",
            Self::PluginCommand => "src/utils/plugins/performStartupChecks.tsx:28",
        }
    }
}

/// Why a trust-sensitive action was refused. Separate variants so a refusal can
/// say which of the two cases it hit — a silent boolean would report "untrusted"
/// for a directory nobody ever asked about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum TrustDenyReason {
    /// `checkHasTrustDialogAccepted()` said false for a resolved workspace.
    WorkspaceUntrusted,
    /// No acceptance is on record and the process never asked.
    WorkspaceTrustUnknown,
}

/// The seam's answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum TrustDecision {
    Allow,
    Deny(TrustDenyReason),
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl TrustDecision {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub const fn is_allowed(self) -> bool {
        matches!(self, Self::Allow)
    }

    /// For callers holding a `bool`-shaped gate (`hooks_may_run`,
    /// `HeadersHelperContext`), so they cannot invert the test by accident.
    pub const fn allows(self) -> bool {
        self.is_allowed()
    }
}

/// `projectSettings` / `localSettings` — the two sources a cloned repository
/// controls, and the only ones legacy trust-gates
/// (`src/utils/auth.ts:370-382`, `:401-406`, `:426-431`,
/// `src/services/mcp/headersHelper.ts:44`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const fn is_project_scoped(source: SettingSource) -> bool {
    matches!(source, SettingSource::Project | SettingSource::Local)
}

/// The requirement for one action at one setting source: a user-scope or
/// managed value is never gated, whatever the action.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const fn requirement_for(
    action: TrustSensitiveAction,
    source: SettingSource,
) -> TrustRequirement {
    if is_project_scoped(source) {
        action.requirement()
    } else {
        TrustRequirement::None
    }
}

/// Evaluate a requirement against the trust state and the session's
/// interactivity. Total — every combination has an answer.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn may_run(
    requirement: TrustRequirement,
    trust: WorkspaceTrust,
    is_non_interactive: bool,
) -> TrustDecision {
    match requirement {
        // Legacy applies no check at all at this source.
        TrustRequirement::None => TrustDecision::Allow,
        // `checkHasTrustDialogAccepted() || getIsNonInteractiveSession()`.
        TrustRequirement::WorkspaceTrustOrHeadless => {
            if trust.is_trusted() || is_non_interactive {
                TrustDecision::Allow
            } else {
                TrustDecision::Deny(deny_reason(trust))
            }
        }
        // `checkHasTrustDialogAccepted()` with no escape hatch.
        TrustRequirement::WorkspaceTrustStrict => {
            if trust.is_trusted() {
                TrustDecision::Allow
            } else {
                TrustDecision::Deny(deny_reason(trust))
            }
        }
    }
}

/// The one call a consumer needs: action + source + trust + interactivity.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn may_run_trust_sensitive(
    action: TrustSensitiveAction,
    source: SettingSource,
    trust: WorkspaceTrust,
    is_non_interactive: bool,
) -> TrustDecision {
    may_run(requirement_for(action, source), trust, is_non_interactive)
}

/// The `apiKeyHelper` gate the task brief names, in legacy's executor form
/// (`src/utils/auth.ts:550-560`): refuse when the helper is project/local
/// sourced, trust is not established, and the session is interactive.
///
/// This is the LOOSE of legacy's two rules. A caller about to spawn the helper
/// must use [`TrustRequirement::WorkspaceTrustStrict`] instead — see
/// [`may_run`] and `crate::auth::api_key_helper_gate::prefetch_may_run`, which
/// is the rule the port's single credential site already applies.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn api_key_helper_may_run(
    source: SettingSource,
    trust: WorkspaceTrust,
    is_non_interactive: bool,
) -> TrustDecision {
    may_run_trust_sensitive(
        TrustSensitiveAction::ApiKeyHelper,
        source,
        trust,
        is_non_interactive,
    )
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const fn deny_reason(trust: WorkspaceTrust) -> TrustDenyReason {
    match trust {
        WorkspaceTrust::Untrusted => TrustDenyReason::WorkspaceUntrusted,
        // `Trusted` is unreachable here (the callers above return first), and
        // mapping it to `Unknown` rather than inventing a third refusal keeps
        // the function total without a panic in a security predicate.
        WorkspaceTrust::Trusted | WorkspaceTrust::Unknown => TrustDenyReason::WorkspaceTrustUnknown,
    }
}

/// Fold a global-config read into trust. Any read diagnostic means the current
/// trust record could not be established, including a missing primary file that
/// still has a backup. Compatible callers can keep their legacy recovery
/// behavior; strict automation must fail closed.
pub fn trust_from_config_load(
    global: &serde_json::Value,
    messages: &[String],
    corrupted: bool,
    cwd: &Path,
    project_path: &str,
) -> WorkspaceTrust {
    if corrupted || !messages.is_empty() {
        return WorkspaceTrust::Unknown;
    }
    if config::check_has_trust_dialog_accepted(global, cwd, project_path) {
        WorkspaceTrust::Trusted
    } else {
        WorkspaceTrust::Untrusted
    }
}

/// The live persisted-trust lookup, mirroring `main.rs`'s
/// `persisted_trust_for_cwd` (`main.rs:11744-11761`) so a wiring site has a
/// seam with an implementation rather than a predicate it must re-derive.
///
/// Reads the Rust native global config — `$CODENESS_CONFIG_DIR/config.json` —
/// and asks `config::check_has_trust_dialog_accepted` for the git-root project
/// key plus the cwd's ancestor chain (`src/utils/config.ts:742-780`).
///
/// `Unknown` covers "no home", "unreadable config", "no cwd": this port keeps no
/// `getSessionTrustAccepted()` state (`main.rs:11741-11743`), so a
/// home-directory acceptance — which legacy records in memory only
/// (`TrustDialog.tsx:174-178`) — is indistinguishable here from never having
/// asked. A caller that holds the in-memory `TrustOutcome` must use
/// [`WorkspaceTrust::from_outcome`] instead, which is what the startup path
/// does.
pub fn persisted_trust_for_cwd() -> WorkspaceTrust {
    let Ok(paths) = config::SettingsPaths::resolve() else {
        return WorkspaceTrust::Unknown;
    };
    let file = paths.codeness_home.join("config.json");
    let backup = paths.codeness_home.join("backups");
    let loaded = config::load_global_config(&file, &config::default_global_config(), &backup, 0);
    let Ok(cwd) = std::env::current_dir() else {
        return WorkspaceTrust::Unknown;
    };
    let git_root = crate::prompt_memory::canonical_git_root(&cwd);
    let project_path = config::project_path_for_config(&cwd, Some(&git_root));
    trust_from_config_load(
        &loaded.config,
        &loaded.messages,
        loaded.corrupted,
        &cwd,
        &project_path,
    )
}












































































































































































































































































































 
