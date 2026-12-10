//! The real trust gate for `apiKeyHelper` execution (B12).
//!
//! Declared as a module from inside `rust/auth.rs` (next to the `apiKeyHelper`
//! section it guards) rather than from `main.rs`, so this subsystem costs the
//! crate's module list nothing and cannot collide with the lanes that own the
//! other files.
//!
//! ## Why there are two rules here and not one
//!
//! Legacy guards this spawn twice, with two different predicates, at two
//! different moments:
//!
//! - at the **executor**, immediately before `execa`
//!   (`src/utils/auth.ts:550-560`): refuse when
//!   `isApiKeyHelperFromProjectOrLocalSettings() && !hasTrust && !isNonInteractiveSession`.
//!   The `!isNonInteractiveSession` term is legacy's "`-p` means the dialog was
//!   skipped and the run is considered trusted" rule (`src/main.tsx:363-364`,
//!   and the `-p` help text at `:982`).
//! - at the **prefetch** (`src/utils/auth.ts:595-607`, called from
//!   `src/setup.ts:380`): skip when
//!   `isApiKeyHelperFromProjectOrLocalSettings() && !checkHasTrustDialogAccepted()`.
//!   No non-interactive term at all — a headless run in a never-accepted
//!   directory does not get its repository's helper prefetched.
//!
//! The Rust port resolves the request credential exactly once, synchronously,
//! inside `config::Settings::load` (`rust/config.rs`), which sits at the
//! position of BOTH legacy sites: it is startup (setup.ts:380) and it is the
//! only thing that needs a real key (client.ts:352-362 / :319-321). One site
//! cannot consult two rules and keep both observable, so [`crate::auth`]
//! consults the STRICTER of the two — [`prefetch_may_run`] — and the
//! [`ExecutorGate`] below implements the executor's own rule for any caller
//! that reaches the executor directly (see [`ExecutorGate`]'s note on the one
//! case the two disagree). Recording this as a divergence is the point of the
//! module: it is a deliberate tightening on a path that spawns a process from
//! settings-controlled config, and it is the acceptance criterion the brief
//! pins (project-scope helper in a never-trusted directory must not run, even
//! headless).

use crate::auth::{ApiKeyHelperGate, ApiKeyHelperProvenance, ApiKeyHelperRequest};

/// The trust question the gate asks, as a value rather than a call.
///
/// Injected because the real lookup needs the process cwd and the operator's
/// global config file: [`crate::config::check_has_trust_dialog_accepted`] is
/// the seam (the same one `main.rs`'s `persisted_trust_for_cwd` uses), but a
/// gate that could only answer with the developer's own `~/.codeness` would be
/// untestable in the arms that matter — "trusted" and "never trusted" have to
/// be assertable without writing to a home directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrustState {
    /// `checkHasTrustDialogAccepted()` for this cwd and its ancestors
    /// (`src/utils/config.ts:742-780` → `rust/config.rs:5081`).
    pub persisted_trust_accepted: bool,
}

impl TrustState {
    /// The answer for a directory whose trust was never accepted — legacy's
    /// state for a freshly cloned repository, and the one the security test
    /// needs.
    pub const NOT_ACCEPTED: Self = Self {
        persisted_trust_accepted: false,
    };

    /// The answer once the trust dialog has been accepted and persisted.
    pub const ACCEPTED: Self = Self {
        persisted_trust_accepted: true,
    };
}

/// `prefetchApiKeyFromApiKeyHelperIfSafe`'s outer skip (`src/utils/auth.ts:595-607`).
///
/// `false` means "do not start the helper at all", which legacy expresses as a
/// bare `return` — no execution, no cache write, no error. Note the absence of
/// a non-interactive term: this is the strict rule, and it is the one the port
/// applies at its single credential site. A user-scope helper (the operator's
/// own `~/.codeness/settings.json`) is never gated here, exactly as in legacy —
/// only `projectSettings`/`localSettings`, the two files a cloned repository
/// controls, are.
pub fn prefetch_may_run(provenance: ApiKeyHelperProvenance, trust: &TrustState) -> bool {
    if provenance != ApiKeyHelperProvenance::ProjectOrLocal {
        return true;
    }
    trust.persisted_trust_accepted
}

/// The executor's own gate (`src/utils/auth.ts:550-560`), as an
/// [`ApiKeyHelperGate`] implementation — the type the never-spawning fast path
/// and the cache are written against.
///
/// ## The one case where it differs from [`prefetch_may_run`]
///
/// A `ProjectOrLocal` helper, trust never accepted, run non-interactively
/// (`-p`, or piped stdout): the executor says yes (legacy's `&&
/// !isNonInteractiveSession`, `auth.ts:552`), the prefetch says no
/// (`:600-605`). The credential path does not use this type for that case —
/// it calls [`prefetch_may_run`] and refuses — so a headless `-p` run in a
/// never-trusted directory gets no key from a repository-supplied helper,
/// where legacy would have run it. That is the tightening this module exists
/// to state plainly; see the module note.
#[derive(Clone, Copy, Debug)]
pub struct ExecutorGate {
    /// The trust answer this gate was built with.
    pub trust: TrustState,
}

impl ApiKeyHelperGate for ExecutorGate {
    fn may_execute(&self, request: ApiKeyHelperRequest) -> bool {
        // `auth.ts:550-552` verbatim: the project/local check, then the
        // two-term refusal.
        if request.provenance != ApiKeyHelperProvenance::ProjectOrLocal {
            return true;
        }
        self.trust.persisted_trust_accepted || request.is_non_interactive
    }
}

/// The persisted-trust lookup for the process's current directory, through the
/// same seam `main.rs`'s `persisted_trust_for_cwd` uses.
///
/// Reads `~/.codeness/config.json` (the Rust native global config, where this
/// port records acceptance) and walks the cwd's ancestors, so accepting trust
/// for a repository root covers its subdirectories as legacy's
/// `computeTrustDialogAccepted` does. A missing config file, an unreadable
/// cwd, or an unresolvable home all answer `NOT_ACCEPTED` — fail-closed, which
/// is the only safe default for a predicate that gates a spawn.
pub fn persisted_trust_state(paths: &crate::config::SettingsPaths) -> TrustState {
    let file = paths.codeness_home.join("config.json");
    let backup = paths.codeness_home.join("backups");
    let global = crate::config::load_global_config(
        &file,
        &crate::config::default_global_config(),
        &backup,
        0,
    )
    .config;
    let cwd = if paths.cwd.as_os_str().is_empty() {
        match std::env::current_dir() {
            Ok(cwd) => cwd,
            Err(_) => return TrustState::NOT_ACCEPTED,
        }
    } else {
        paths.cwd.clone()
    };
    let git_root = crate::prompt_memory::canonical_git_root(&cwd);
    if crate::config::check_has_trust_dialog_accepted(
        &global,
        &cwd,
        &crate::config::project_path_for_config(&cwd, Some(&git_root)),
    ) {
        TrustState::ACCEPTED
    } else {
        TrustState::NOT_ACCEPTED
    }
}

/// Everything the credential chain needs to ask, in one call: whether a
/// configured helper is safe to run *here*, and with what provenance.
///
/// Split from [`prefetch_may_run`] only so the chain reads the provenance once
/// (each of these reads re-parses the settings documents) and passes both
/// values down.
pub fn helper_execution_decision(
    bare: bool,
    is_non_interactive: bool,
    paths: &crate::config::SettingsPaths,
    enabled: &[crate::config::SettingSource],
    policy: &crate::config::PolicySources,
    trust: &TrustState,
) -> ApiKeyHelperExecution {
    let provenance =
        crate::auth::configured_api_key_helper_provenance(bare, paths, enabled, policy);
    let safe_to_prefetch = prefetch_may_run(provenance, trust);
    let executor = ExecutorGate { trust: *trust };
    ApiKeyHelperExecution {
        provenance,
        may_run: safe_to_prefetch
            && executor.may_execute(ApiKeyHelperRequest {
                provenance,
                is_non_interactive,
            }),
    }
}

/// The answer to [`helper_execution_decision`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ApiKeyHelperExecution {
    /// Where the effective `apiKeyHelper` came from, for the caller's labels.
    pub provenance: ApiKeyHelperProvenance,
    /// Whether the helper may be executed at this position. `false` is
    /// indistinguishable from "no helper configured" downstream, which is
    /// legacy's shape (`auth.ts:558` returns `null`, it does not throw).
    pub may_run: bool,
}

















































































































































 












































































































































































































































































































































































































































































































































































































































































































































 
