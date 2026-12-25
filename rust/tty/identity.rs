//! Session identity display: model, auth status, effort level.

use std::path::Path;

use crate::api::EffortReport;
use crate::auth::AuthStatus;
use serde_json::Value;

/// The display fallback until a session has resolved its model. The concrete
/// ID belongs to the capability layer; this module only needs a stable label.
pub const DEFAULT_MODEL_ID: &str = "balance";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CredentialStatus {
    #[default]
    NotChecked,
    NotConfigured,
    Available,
    ApiKey,
    Bearer,
    Signer,
}

impl CredentialStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::NotChecked => "Not queried",
            Self::NotConfigured => "No credential configured",
            Self::Available => "Credential available",
            Self::ApiKey => "API key configured",
            Self::Bearer => "Bearer credential configured",
            Self::Signer => "Request signer configured",
        }
    }

    pub(super) fn available(self) -> bool {
        !matches!(self, Self::NotChecked | Self::NotConfigured)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientIdentity {
    pub model: String,
    pub model_id: String,
    /// Base URL identity for provider-published model limits.
    pub deployment_origin: Option<String>,
    pub(crate) usage: Option<Value>,
    pub wire: crate::api::ProviderKind,
    pub profile: Option<String>,
    pub credential: CredentialStatus,
    pub account_route: bool,
    pub(crate) effort: EffortReport,
}

#[derive(Clone, Debug)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct Identity {
    /// Capability-first label (`Balance`, `Sonnet 4.6`, …) used by the status
    /// row and the slash menus.
    pub model: String,
    /// The concrete deployment id or configured alias the session actually
    /// sends (`claude-sonnet-4-6`, …). The welcome header shows this, because
    /// the tier label alone made a successful model selection look ignored;
    /// the footer's capacity lookup also needs the real id so it reads the
    /// catalog's window instead of the unknown-model default.
    model_id: Option<String>,
    deployment_origin: Option<String>,
    footer: Option<super::request_footer::RequestFooter>,
    /// An interactive account login; an environment API key alone is not one.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub logged_in: bool,
    /// An API key or bearer credential is available for requests.
    pub can_authenticate: bool,
    pub(crate) effort: EffortReport,
    /// The selected provider or a known subscription name, empty when neither is known.
    pub billing: String,
    pub subscription: Option<String>,
    pub account: Option<String>,
    pub agent: Option<String>,
    pub credential_status: CredentialStatus,
    pub wire_provider: Option<crate::api::ProviderKind>,
}

impl Default for Identity {
    fn default() -> Self {
        Self {
            model: "Balance".to_owned(),
            model_id: None,
            deployment_origin: None,
            footer: None,
            logged_in: false,
            can_authenticate: false,
            effort: EffortReport::Auto,
            billing: String::new(),
            subscription: None,
            account: None,
            agent: None,
            credential_status: CredentialStatus::NotChecked,
            wire_provider: None,
        }
    }
}

#[derive(Default)]
struct StartupConfig {
    model: Option<String>,
    provider_name: Option<String>,
    agent: Option<String>,
    onboarding_complete: bool,
    onboarding_seen: u64,
}

impl StartupConfig {
    fn load(project: Option<&str>) -> Self {
        crate::config::codeness_home()
            .map(|home| Self::load_from_path(&home.join("config.json"), project))
            .unwrap_or_default()
    }

    fn load_from_path(path: &Path, project: Option<&str>) -> Self {
        crate::config::read_public_config_bytes(path)
            .ok()
            .flatten()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .map(|config| Self::from_value(&config, project))
            .unwrap_or_default()
    }

    fn from_value(config: &Value, project: Option<&str>) -> Self {
        let entry = project.and_then(|project| {
            let key = crate::config::normalize_path_for_config_key(Path::new(project));
            config.get("projects")?.get(&key)
        });
        Self {
            model: provider_model_from_config(config),
            provider_name: provider_name_from_config(config),
            agent: text_field(config, "agent"),
            onboarding_complete: entry
                .and_then(|entry| entry.get("hasCompletedProjectOnboarding"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
            onboarding_seen: entry
                .and_then(|entry| entry.get("projectOnboardingSeenCount"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
        }
    }

    fn full_logo_visible(&self, project: &str) -> bool {
        let complete = self.onboarding_complete
            || super::logo_full::project_onboarding_complete(Path::new(project));
        super::logo_full::should_show_full_logo(
            crate::config::env_truthy("CLAUDE_CODE_FORCE_FULL_LOGO"),
            complete,
            self.onboarding_seen,
        )
    }
}

fn text_field(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)?
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn selected_provider(config: &Value) -> Option<&Value> {
    let id = config.get("current_provider_id")?.as_str()?;
    config
        .get("providers")?
        .as_array()?
        .iter()
        .find(|row| row.get("id").and_then(Value::as_str) == Some(id))
}

pub(super) fn provider_model_from_config(config: &Value) -> Option<String> {
    text_field(selected_provider(config)?, "model")
}

pub(super) fn provider_name_from_config(config: &Value) -> Option<String> {
    text_field(selected_provider(config)?, "name")
}

fn env_model() -> Option<String> {
    first_env(&["ANTHROPIC_MODEL", "CODENESS_MODEL"])
}

fn first_env(keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        std::env::var(key)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    })
}

pub fn display_model() -> Option<String> {
    env_model().or_else(|| StartupConfig::load(None).model)
}

pub fn current_provider_name() -> Option<String> {
    StartupConfig::load(None).provider_name
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn full_logo_visible(project: &str) -> bool {
    StartupConfig::load(Some(project)).full_logo_visible(project)
}

pub(super) fn footer_logged_in(status: &AuthStatus) -> bool {
    status.persistent_credentials || status.auth_method == "claude.ai"
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl Identity {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn resolve() -> Self {
        Self::from_sources(
            StartupConfig::load(None),
            crate::auth::inspect().ok().as_ref(),
        )
    }

    /// Resolve the welcome decision and identity from the same display configuration snapshot.
    pub fn resolve_for_project(project: &str) -> (Self, bool) {
        let config = StartupConfig::load(Some(project));
        let full = config.full_logo_visible(project);
        let identity = Self::from_sources(config, crate::auth::inspect().ok().as_ref());
        (identity, full)
    }

    fn from_sources(config: StartupConfig, status: Option<&AuthStatus>) -> Self {
        // Keep the concrete id beside its capability label: the header must
        // name the deployment the user selected, while the status row keeps
        // the shorter tier word. No configured model is the only case with no
        // concrete id (the `Balance` placeholder is not a real deployment).
        let model_id = env_model().or(config.model);
        let model = model_id.as_deref().map_or_else(
            || crate::model_tiers::render_capability_label(DEFAULT_MODEL_ID),
            crate::model_tiers::render_capability_label,
        );
        let (subscription, billing) = session_labels(
            status.and_then(|status| status.subscription_type.as_deref()),
            config.provider_name,
        );
        let account = status
            .filter(|status| {
                matches!(
                    status.auth_method.as_str(),
                    "stored_credentials" | "claude.ai"
                )
            })
            .and_then(|_| stored_account_identity());
        Self {
            model,
            model_id,
            deployment_origin: None,
            footer: None,
            logged_in: status.is_some_and(footer_logged_in),
            can_authenticate: status.is_some_and(|status| status.logged_in),
            effort: EffortReport::Auto,
            billing,
            subscription,
            account,
            agent: first_env(&["CLAUDE_CODE_AGENT", "CODENESS_AGENT"]).or(config.agent),
            credential_status: match status {
                Some(status) if status.logged_in => CredentialStatus::Available,
                Some(_) => CredentialStatus::NotConfigured,
                None => CredentialStatus::NotChecked,
            },
            wire_provider: None,
        }
    }

    pub(super) fn apply_client(&mut self, client: ClientIdentity) {
        let footer = self.footer.get_or_insert_with(|| {
            super::request_footer::RequestFooter::for_deployment(
                &client.model_id,
                client.wire,
                client.deployment_origin.as_deref(),
            )
        });
        footer.set_deployment(
            &client.model_id,
            client.wire,
            client.deployment_origin.as_deref(),
        );
        footer.usage.restore(client.usage.as_ref(), client.wire);
        self.model = crate::model_tiers::render_capability_label(&client.model);
        self.model_id = Some(client.model_id);
        self.deployment_origin = client.deployment_origin;
        self.credential_status = client.credential;
        self.can_authenticate = client.credential.available();
        self.wire_provider = Some(client.wire);
        self.effort = client.effort;
        self.billing = match client.profile {
            Some(profile) => profile,
            None if client.account_route => self.subscription.clone().unwrap_or_default(),
            None => String::new(),
        };
    }

    pub(super) fn request_footer(
        &self,
    ) -> std::borrow::Cow<'_, super::request_footer::RequestFooter> {
        self.footer.as_ref().map_or_else(
            || {
                std::borrow::Cow::Owned(super::request_footer::RequestFooter::for_deployment(
                    self.concrete_model(),
                    self.wire_provider
                        .unwrap_or(crate::api::ProviderKind::Anthropic),
                    self.deployment_origin.as_deref(),
                ))
            },
            std::borrow::Cow::Borrowed,
        )
    }

    /// Adopt the just-completed turn's measured context and output rate.
    ///
    /// The live band keeps a *clone* of the idle footer, so a turn's `Usage`
    /// events never reached the original; without this the idle prompt still
    /// read `Output avg — tok/s` after a turn that had just measured one.
    /// `finish` has already pinned the turn's rate, so the copy survives even
    /// though the band is torn down moments later.
    pub(super) fn commit_turn_usage(
        &mut self,
        from: &super::request_footer::RequestFooter,
        now: std::time::Instant,
    ) {
        // The live band owns a clone of the footer while the host handles a
        // request. A provider fallback can switch that clone to a new
        // deployment, so adopt its model before folding usage into the idle
        // prompt. Otherwise busy and idle state display different models and
        // context capacities after fallback.
        let model = from.model().to_owned();
        let wire = from.wire();
        let origin = from.deployment_origin().map(str::to_owned);
        let footer = self.footer.get_or_insert_with(|| {
            super::request_footer::RequestFooter::for_deployment(&model, wire, origin.as_deref())
        });
        footer.set_deployment(&model, wire, origin.as_deref());
        self.model = crate::model_tiers::render_capability_label(&model);
        self.model_id = Some(model);
        self.deployment_origin = origin;
        self.wire_provider = Some(wire);
        footer.usage.commit(&from.usage, now);
    }

    fn effort_suffix(&self) -> String {
        effort_suffix(&self.effort)
    }

    /// The deployment id (or configured alias) the next request will send.
    /// Falls back to the capability label before any client resolves a model.
    pub fn concrete_model(&self) -> &str {
        self.model_id.as_deref().unwrap_or(&self.model)
    }

    /// The welcome header's model cell: the concrete id first, so a model
    /// selection visibly takes effect, with the effort suffix retained.
    pub fn header_model_display(&self) -> String {
        format!("{}{}", self.concrete_model(), self.effort_suffix())
    }

    /// The tier/capability word, only when it adds information the concrete id
    /// does not already carry. The header renders it after a ` · ` separator,
    /// where a narrow row drops it before it can crowd out the id.
    pub fn tier_hint(&self) -> Option<&str> {
        let id = self.model_id.as_deref()?;
        (!self.model.is_empty() && !self.model.eq_ignore_ascii_case(id))
            .then_some(self.model.as_str())
    }

    pub fn model_display(&self) -> String {
        format!("{}{}", self.model, self.effort_suffix())
    }

    pub fn model_line(&self) -> String {
        model_and_source(&self.model_display(), &self.billing)
    }

    /// The status row's effort chip: symbol plus the wire label. The wire label
    /// describes the thinking state actually sent (adaptive, budgeted, off,
    /// provider-set), not merely what the user requested.
    pub fn effort_line(&self) -> String {
        effort_line(&self.effort)
    }

    /// The shortest effort chip the status row can show. A narrow terminal
    /// keeps *some* record of the thinking strength rather than dropping the
    /// indicator entirely: the level alone (`● high`), without the
    /// `requested · /effort` prose the wide chip carries.
    pub fn effort_compact(&self) -> String {
        effort_compact(&self.effort)
    }

    /// The narrowest form: the symbol alone, e.g. `●`. Only shown when the
    /// terminal cannot fit [`Self::effort_compact`].
    pub fn effort_badge(&self) -> String {
        effort_symbol(&self.effort).to_owned()
    }
}

/// The effort chip shared by the idle model line and the busy status row.
///
/// These are free functions rather than `Identity` methods because the live
/// band holds an [`EffortReport`] (not an [`Identity`](struct.Identity)) and
/// must show the same chip: a turn's status row and the idle footer claiming
/// different thinking strength is the bug this factoring prevents.
pub(super) fn effort_line(effort: &EffortReport) -> String {
    format!("{} {}", effort_symbol(effort), effort.wire_label())
}

pub(super) fn effort_compact(effort: &EffortReport) -> String {
    format!("{} {}", effort_symbol(effort), effort_level(effort))
}

pub(super) fn effort_badge(effort: &EffortReport) -> &'static str {
    effort_symbol(effort)
}

fn effort_symbol(effort: &EffortReport) -> &'static str {
    match effort {
        EffortReport::Adjusted { request, .. } => effort_symbol(request),
        EffortReport::Off => "⚠",
        other => match other.requested_level() {
            Some("low") => "○",
            Some("medium") => "◐",
            Some("max") => "◉",
            Some(_) => "●",
            None if matches!(other, EffortReport::Budget(_)) => "●",
            _ => "○",
        },
    }
}

/// The level word the compact chip shows: the requested level when there
/// is one, otherwise the report's own label (`auto`, `off`, `unavailable`,
/// `custom request`, …). Keeping the label's first word means the compact
/// chip still distinguishes "no effort sent" from "effort refused".
fn effort_level(effort: &EffortReport) -> String {
    if matches!(effort, EffortReport::Adjusted { .. }) {
        return effort.compact_label();
    }
    effort
        .label()
        .split([' ', '·'])
        .find(|word| !word.is_empty())
        .unwrap_or("auto")
        .to_owned()
}

fn effort_suffix(effort: &EffortReport) -> String {
    match effort {
        EffortReport::Requested(level) | EffortReport::RequestedWithBudget { level, .. } => {
            format!(" ({level} effort requested)")
        }
        EffortReport::Adjusted { .. } => format!(" ({} effort request)", effort.compact_label()),
        EffortReport::Off => " (thinking off)".to_owned(),
        // A downgrade must be visible where the user looks. Reporting only
        // `Requested`/`Off` left `switch_only` (a gateway refused the level)
        // and `Unavailable` silent, so the model line claimed an effort the
        // request would not carry.
        EffortReport::SwitchOnly => " (provider-set effort)".to_owned(),
        EffortReport::Unavailable => " (effort unavailable)".to_owned(),
        EffortReport::CustomBody => " (custom effort body)".to_owned(),
        EffortReport::Budget(tokens) => format!(" ({tokens} token budget)"),
        EffortReport::Auto => String::new(),
    }
}

#[cfg(test)]
mod effort_display_tests {
    use super::*;

    #[test]
    fn startup_config_reader_uses_public_document_bound() {
        let directory = tempfile::tempdir().expect("temporary startup config directory");
        let path = directory.path().join("config.json");
        let file = std::fs::File::create(&path).expect("create sparse config");
        file.set_len(crate::config::MAX_PUBLIC_CONFIG_BYTES + 1)
            .expect("extend sparse config");

        let loaded = StartupConfig::load_from_path(&path, None);
        assert_eq!(loaded.model, None);
        assert_eq!(loaded.provider_name, None);
        assert!(!loaded.onboarding_complete);
    }

    #[test]
    fn client_identity_uses_gateway_model_id_for_footer_capacity_lookup() {
        let _environment = crate::env_guard::EnvGuard::set_multiple(&[
            ("CLAUDE_CODE_MAX_CONTEXT_TOKENS", ""),
            ("CLAUDE_CODE_DISABLE_1M_CONTEXT", ""),
            ("CLAUDE_CODE_AUTO_COMPACT_WINDOW", ""),
        ]);
        let model_id = format!("provider/connected-model-{}", std::process::id());
        crate::deployment_limits::register(
            "gateway-identity-test",
            &model_id,
            crate::deployment_limits::DeploymentLimits {
                context_window: Some(1_000_000),
                max_output: None,
            },
        );
        crate::deployment_limits::register(
            "gateway-identity-other-test",
            &model_id,
            crate::deployment_limits::DeploymentLimits {
                context_window: Some(64_000),
                max_output: None,
            },
        );
        let mut identity = Identity::default();
        identity.apply_client(ClientIdentity {
            model: "Gateway display label".into(),
            model_id: model_id.clone(),
            deployment_origin: Some("gateway-identity-test".into()),
            usage: None,
            wire: crate::api::ProviderKind::Anthropic,
            profile: None,
            credential: CredentialStatus::ApiKey,
            account_route: false,
            effort: EffortReport::Auto,
        });

        let footer = identity.request_footer();
        assert_eq!(footer.model(), model_id);
        assert_eq!(identity.concrete_model(), model_id);
        assert_eq!(footer.capacity.as_deref(), Some("1000000"));
    }

    #[test]
    fn compact_and_full_identity_keep_the_selected_to_request_mapping() {
        let report = EffortReport::Requested("high".into()).with_selection(Some("max"));
        assert_eq!(effort_level(&report), "max→high");
        assert!(effort_compact(&report).contains("max→high"));
        assert!(effort_line(&report).contains("max → high"));
        assert!(effort_suffix(&report).contains("max→high"));
        let report = EffortReport::SwitchOnly.with_selection(Some("max"));
        assert!(effort_compact(&report).contains("max→provider-set"));
        let report = EffortReport::Budget(8192).with_selection(Some("high"));
        assert_eq!(effort_badge(&report), "●");
        let report = EffortReport::Off.with_selection(Some("high"));
        assert_eq!(effort_badge(&report), "⚠");
    }
}

fn session_labels(tier: Option<&str>, provider: Option<String>) -> (Option<String>, String) {
    let subscription = match tier {
        Some("enterprise") => Some("Claude Enterprise"),
        Some("team") => Some("Claude Team"),
        Some("max") => Some("Claude Max"),
        Some("pro") => Some("Claude Pro"),
        _ => None,
    }
    .map(str::to_owned);
    let label = provider
        .or_else(|| subscription.clone())
        .unwrap_or_default();
    (subscription, label)
}

pub(super) fn model_and_source(model: &str, source: &str) -> String {
    match (model.trim(), source.trim()) {
        (model, "") => model.to_owned(),
        ("", source) => source.to_owned(),
        (model, source) => format!("{model} · {source}"),
    }
}

/// Display metadata from the stored account envelope, never from a provider profile.
fn stored_account_identity() -> Option<String> {
    let dir = crate::auth::config_dir().ok()?;
    stored_account_identity_at(&dir)
}

fn stored_account_identity_at(dir: &Path) -> Option<String> {
    let contents = crate::auth::read_private_credential_file(
        &dir.join("oauth.json"),
        crate::config::MAX_OAUTH_FILE_BYTES,
        "OAuth credentials",
        "run `codeness auth login` to replace the file",
    )
    .ok()?;
    let value: Value = serde_json::from_slice(&contents).ok()?;
    let account = value.get("account").unwrap_or(&value);
    let field = |keys: &[&str]| {
        keys.iter().find_map(|key| {
            let snake = crate::analytics::camel_to_snake_case(key);
            account
                .get(*key)
                .or_else(|| account.get(snake.as_str()))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        })
    };
    field(&["emailAddress", "email_address"])
        .or_else(|| field(&["organizationName", "organization_name"]))
        .or_else(|| field(&["displayName", "display_name"]))
}
