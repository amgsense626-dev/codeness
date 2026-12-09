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
            .and_then(|home| std::fs::read(home.join("config.json")).ok())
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
            super::request_footer::RequestFooter::new(&client.model, client.wire)
        });
        footer.set_model(&client.model, client.wire);
        footer.usage.restore(client.usage.as_ref(), client.wire);
        self.model = crate::model_tiers::render_capability_label(&client.model);
        self.model_id = Some(client.model.clone());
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
                std::borrow::Cow::Owned(super::request_footer::RequestFooter::new(
                    self.concrete_model(),
                    self.wire_provider
                        .unwrap_or(crate::api::ProviderKind::Anthropic),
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
        let footer = self
            .footer
            .get_or_insert_with(|| super::request_footer::RequestFooter::new(&model, wire));
        footer.set_model(&model, wire);
        self.model = crate::model_tiers::render_capability_label(&model);
        self.model_id = Some(model);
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
        256 * 1024,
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

#[cfg(test)]
impl ClientIdentity {
    pub(super) fn fixture(model: &str) -> Self {
        Self {
            model: model.to_owned(),
            usage: None,
            wire: crate::api::ProviderKind::Anthropic,
            profile: None,
            credential: CredentialStatus::NotConfigured,
            account_route: false,
            effort: EffortReport::Auto,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_header_names_the_concrete_model_and_keeps_the_tier_as_a_hint() {
        let mut identity = Identity::default();
        identity.apply_client(ClientIdentity::fixture("claude-sonnet-4-6"));
        // The status row still uses the capability word…
        assert_eq!(identity.model, "Balance");
        // …but the header names the deployment the user actually selected.
        assert_eq!(identity.concrete_model(), "claude-sonnet-4-6");
        assert_eq!(identity.header_model_display(), "claude-sonnet-4-6");
        assert_eq!(identity.tier_hint(), Some("Balance"));

        // A capability name that adds nothing to the id is not repeated.
        identity.apply_client(ClientIdentity::fixture("balance"));
        assert_eq!(identity.concrete_model(), "balance");
        assert_eq!(identity.tier_hint(), None);
    }

    #[test]
    fn lazy_footer_capacity_uses_the_concrete_model_id() {
        // Before any client resolves, the tier label names the row but the
        // capacity lookup must run on the deployment id: `Balance` is not a
        // model and used to fall through to the 200k unknown default.
        let identity = Identity {
            model: "Balance".into(),
            model_id: Some("claude-sonnet-4-6".into()),
            ..Identity::default()
        };
        assert_eq!(identity.request_footer().capacity, "1000000");
    }

    #[test]
    fn byo_and_unknown_tiers_make_no_billing_or_account_claim() {
        let identity = Identity::default();
        assert_eq!(identity.model_line(), "Balance");
        assert_eq!(identity.subscription, None);
        assert_eq!(identity.account, None);
        assert!(!identity.logged_in && !identity.can_authenticate);
        assert_eq!(session_labels(None, None), (None, String::new()));
        assert_eq!(
            session_labels(Some("unrecognized"), None),
            (None, String::new())
        );
    }

    #[test]
    fn stored_account_identity_decrypts_oauth_records() {
        let dir = tempfile::tempdir().unwrap();
        let record = serde_json::json!({
            "account": {
                "emailAddress": "encrypted@example.test",
                "organizationName": "Encrypted Org",
            }
        });
        crate::auth::write_private_credential_file(
            &dir.path().join("oauth.json"),
            serde_json::to_string(&record).unwrap().as_bytes(),
        )
        .unwrap();
        assert_eq!(
            stored_account_identity_at(dir.path()).as_deref(),
            Some("encrypted@example.test")
        );

        std::fs::write(dir.path().join("oauth.json"), "{corrupt").unwrap();
        assert_eq!(stored_account_identity_at(dir.path()), None);
    }

    #[test]
    fn api_credentials_can_authenticate_without_an_account_login() {
        let mut status = AuthStatus {
            logged_in: true,
            auth_method: "api_key".to_owned(),
            api_provider: "anthropic".to_owned(),
            api_key_source: Some("TEST_API_KEY".to_owned()),
            oauth_token_source: None,
            subscription_type: None,
            oauth_supported: false,
            persistent_credentials: false,
            config_dir: String::new(),
        };
        let config = serde_json::json!({
            "current_provider_id": "work", "providers": [{"id": "work", "name": "Work proxy"}]
        });
        let resolve = |status: Option<&AuthStatus>| {
            Identity::from_sources(StartupConfig::from_value(&config, None), status)
        };
        let identity = resolve(Some(&status));
        assert!(identity.can_authenticate);
        assert!(!identity.logged_in);
        assert_eq!(identity.billing, "Work proxy");
        assert_eq!(identity.account, None);
        assert_eq!(identity.subscription, None);
        status.logged_in = false;
        status.auth_method = "none".to_owned();
        status.api_key_source = None;
        assert!(!resolve(Some(&status)).can_authenticate);
        assert!(!resolve(None).can_authenticate);
    }

    #[test]
    fn only_the_selected_named_provider_or_known_subscription_is_labelled() {
        let config = serde_json::json!({
            "current_provider_id": "work",
            "providers": [
                {"id": "unused", "name": "Unused"},
                {"id": "work", "name": " Work proxy ", "price": "free", "email": "not-an-account"}
            ]
        });
        let provider = provider_name_from_config(&config);
        assert_eq!(
            session_labels(None, provider.clone()),
            (None, "Work proxy".to_owned())
        );
        assert_eq!(
            session_labels(Some("pro"), provider),
            (Some("Claude Pro".to_owned()), "Work proxy".to_owned())
        );
        for (tier, label) in [
            ("pro", "Claude Pro"),
            ("max", "Claude Max"),
            ("team", "Claude Team"),
            ("enterprise", "Claude Enterprise"),
        ] {
            assert_eq!(
                session_labels(Some(tier), None),
                (Some(label.to_owned()), label.to_owned())
            );
        }
        assert_eq!(
            provider_name_from_config(
                &serde_json::json!({"current_provider_id":"absent", "providers":[{"id":"work", "name":"Work proxy"}]})
            ),
            None
        );
    }

    #[test]
    fn source_and_explicit_effort_are_optional_and_do_not_change_shortcuts() {
        let mut identity = Identity {
            model: "Workbench model".into(),
            ..Identity::default()
        };
        assert_eq!(identity.model_line(), "Workbench model");
        identity.effort = EffortReport::Requested("high".into());
        identity.billing = "Work proxy".into();
        assert_eq!(
            identity.model_line(),
            "Workbench model (high effort requested) · Work proxy"
        );
        assert_eq!(identity.effort_line(), "● high · adaptive");
        assert_eq!(identity.effort_compact(), "● high");
        assert_eq!(identity.effort_badge(), "●");
        identity.effort = EffortReport::Auto;
        assert_eq!(identity.effort_compact(), "○ auto");
        identity.effort = EffortReport::Unavailable;
        assert_eq!(identity.effort_compact(), "○ unavailable");
        assert_eq!(model_and_source("Workbench model", "  "), "Workbench model");
    }
}
