//! Model-picker host effects. UI rows contain metadata; credentials stay here.

use std::{collections::BTreeMap, env, fs, io::Read, path::Path};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::{
    api::{
        ApiClient, GatewayModel, max_effort_reaches_the_wire, model_supports_effort_for_provider,
    },
    cli_args::Options,
    config::{self, PolicySources, ProviderCatalog, ProviderCatalogEntry, Settings, SettingsPaths},
    model_tiers::ModelTier,
    provider_types::ProviderKind,
    tty::model_picker::{
        EffortLevel, FastModeNotice, ModelEffort, ModelPickerCatalog, ModelPickerOption,
        ModelPickerOrigin, ModelPickerSelection,
    },
};

/// A fallback never switches endpoints. Keep its original selector and settings
/// sources so a counted overload can recheck policy before replaying history.
#[derive(Clone)]
pub(crate) struct FallbackModelPolicy {
    requested: String,
    paths: SettingsPaths,
    sources: Vec<config::SettingSource>,
}

impl FallbackModelPolicy {
    fn target(&self, client: &ApiClient) -> Result<String> {
        self.target_for(client.provider(), &client.settings_snapshot().base_url)
    }

    fn target_for(&self, kind: ProviderKind, base_url: &str) -> Result<String> {
        let requested = self.requested.as_str();
        if requested.is_empty()
            || requested
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
        {
            bail!(
                "--fallback-model requires a non-empty model ID without whitespace or control characters"
            );
        }
        let policy = config::local_policy_sources(&self.paths);
        let settings =
            config::load_settings_with_errors(&self.paths, &self.sources, &policy, None).settings;
        let (target, allowed) = if Settings::has_native_model_defaults(kind, base_url) {
            let defaults = ModelDefaults::new(kind, &settings, &ModelEnvironment::read());
            let target = defaults.resolve(requested);
            let allowed = model_allowed(requested, &settings, &defaults)
                && model_allowed(&target, &settings, &defaults);
            (target, allowed)
        } else {
            (
                requested.to_owned(),
                compat_deployment_allowed(requested, &settings),
            )
        };
        if !allowed {
            bail!(
                "Fallback model '{requested}' is not allowed by availableModels on the selected provider"
            );
        }
        if target.is_empty() || target.chars().any(|c| c.is_whitespace() || c.is_control()) {
            bail!("--fallback-model resolves to an invalid model ID");
        }
        Ok(target)
    }

    pub(crate) fn check_switch(&self, client: &ApiClient, target: &str) -> Result<()> {
        if self.target(client)? != target {
            bail!("The configured fallback model has changed; refusing to replay the request");
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct ModelRuntime {
    paths: SettingsPaths,
    selected_model: Option<String>,
    active_catalog: ProviderCatalog,
    app_effort: Option<Value>,
    /// Original CLI or agent preference for the next fresh conversation.
    pub(crate) startup_effort: Option<(String, EffortSelectionSource)>,
    /// The host can tag a restored or agent-supplied `options.effort` after
    /// construction, before resolving the first request.
    pub(crate) effort_source: EffortSelectionSource,
    managed_effort: Option<EffortEnv>,
    active_model: String,
    unknown_oauth_account: bool,
}

/// An explicit `auto` and an absent preference both have no level. The source
/// determines whether the ordinary environment can supply one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EffortSelectionSource {
    Cli,
    Session,
    /// Inherited values yield to a valid ordinary environment preference.
    Fallback(&'static str),
}

/// Request-only override for a simple single-file creation turn. Resolve the
/// session preference first so explicit auto and provider default stay distinct.
pub(crate) fn single_file_effort(
    level: Option<&str>,
    source: &str,
    thinking: Option<&str>,
    budget: Option<u64>,
) -> Option<&'static str> {
    if budget.is_some()
        || !matches!(thinking, None | Some("adaptive"))
        || config::env_truthy("CLAUDE_CODE_DISABLE_THINKING")
    {
        return None;
    }
    match (source, level) {
        ("provider_default", None) | ("resume", Some("high" | "xhigh" | "max")) => Some("medium"),
        _ => None,
    }
}

impl ModelRuntime {
    pub fn new(options: &Options, settings: &Settings) -> Result<Self> {
        Self::with_paths(
            options,
            settings,
            SettingsPaths::resolve_with_settings(options.settings.as_deref())?,
        )
    }

    fn with_paths(options: &Options, settings: &Settings, paths: SettingsPaths) -> Result<Self> {
        Self::with_catalog(
            options,
            settings,
            paths,
            Settings::provider_catalog(options)?,
        )
    }

    pub(crate) fn with_catalog(
        options: &Options,
        settings: &Settings,
        mut paths: SettingsPaths,
        active_catalog: ProviderCatalog,
    ) -> Result<Self> {
        if paths.flag.is_none() {
            if let Some(explicit) = options.settings.as_deref() {
                paths.flag = Some(config::FlagSettings::parse(explicit)?);
            }
        }
        let policy = config::local_policy_sources(&paths);
        Self::with_catalog_and_policy(options, settings, paths, active_catalog, &policy)
    }

    fn with_catalog_and_policy(
        options: &Options,
        settings: &Settings,
        paths: SettingsPaths,
        mut active_catalog: ProviderCatalog,
        policy: &PolicySources,
    ) -> Result<Self> {
        let sources = settings_sources(options);
        let merged = config::load_settings_with_errors(&paths, &sources, policy, None).settings;
        let (app_effort, effort_source) =
            app_effort_from_sources(options, &paths, &sources, policy, &merged);
        let managed_effort = managed_effort_from_sources(&paths, policy);
        // `getUserSpecifiedModelSetting()` (`model.ts:78-95`) applies the
        // allowlist to the OVERRIDE too — `:81-83` reads it into `specifiedModel`
        // and `:89-92` returns `undefined` for anything the org's
        // `availableModels` rejects, however it was named. So a `--model` the
        // allowlist refuses is not "the selected model": it is NO selection, and
        // the ladder's default applies. Without the gate here, `selected_model`
        // carried the rejected id into `reconcile_client`, which sent it anyway.
        //
        // The picker's own explicit refusal (`apply`'s "model is not
        // available; your organization restricts model selection") is untouched
        // and correct: that is a human actively choosing a row, which legacy
        // reports through `validateModel` (`validateModel.ts:34-39`) rather than
        // silently falling back.
        let kind = settings
            .provider
            .unwrap_or_else(|| ProviderKind::from_format(settings.api_format));
        bind_catalog_to_provider(&mut active_catalog, kind, &settings.base_url);
        let provider_model = active_catalog
            .current()
            .and_then(|entry| entry.model.clone())
            .filter(|model| !model.trim().is_empty());
        // Only preserve CODENESS_MODEL when SettingsResolver chose it over the other sources.
        let native_env_model = env::var("CODENESS_MODEL")
            .ok()
            .filter(|model| !model.trim().is_empty() && model.trim() == settings.model)
            .map(|_| settings.model.clone());
        let allowlist = configured_allowlist(&merged);
        let allowed = |model: Option<String>| {
            model.filter(|model| {
                allowlist.is_none()
                    || model_allowed(
                        model,
                        &merged,
                        &account_defaults(
                            settings
                                .provider
                                .unwrap_or_else(|| ProviderKind::from_format(settings.api_format)),
                            &merged,
                            &ModelEnvironment::read(),
                            &paths.codeness_home,
                        ),
                    )
            })
        };
        Ok(Self {
            selected_model: allowed(options.model.clone().or(native_env_model).or_else(|| {
                // `getUserSpecifiedModelSetting()` (`model.ts:81-87`): the startup
                // `--model` override (`getMainLoopModelOverride()`) is consulted
                // FIRST; only when it is absent does the chain evaluate
                // `process.env.ANTHROPIC_MODEL || settings.model`.
                //
                // This port previously fell straight from `--model` to
                // `settings.model`, with NO env leg. That dropped a value legacy
                // DOES send — measured on both binaries (r99-configdiff): with
                // `{"model":"from-settings","env":{"ANTHROPIC_MODEL":"from-env-settings"}}`
                // in a settings file, legacy's `getMainLoopModel()` sends
                // `from-env-settings` and Rust sent `from-settings`.
                //
                // Why reading the process env is exactly right here, and why a
                // SHELL `ANTHROPIC_MODEL` still agrees with legacy: the value this
                // reads is whatever is in `process.env` WHEN THE RESOLVER RUNS. By
                // then both binaries have applied the settings `env` block, whose
                // `applyPersistedCustomApiEndpointEnv`
                // (`managedEnv.ts:204-222`, ported as
                // `config::reset_persisted_provider_env`) DELETES `ANTHROPIC_MODEL`
                // unconditionally, then re-adds the current provider's own model
                // and the MERGED chain's `settings.env.ANTHROPIC_MODEL`. So a bare
                // shell `ANTHROPIC_MODEL` is gone (both sides ignore it, agreeing),
                // while a `settings.env.ANTHROPIC_MODEL` — applied AFTER the reset —
                // is live and wins here. The empty filter reproduces the JS `||`:
                // a present-but-empty `ANTHROPIC_MODEL=''` reads as ABSENT.
                std::env::var("ANTHROPIC_MODEL")
                    .ok()
                    .map(|model| model.trim().to_owned())
                    .filter(|model| !model.is_empty())
            }))
            // `applyPersistedCustomApiEndpointEnv` re-lays the current provider's
            // model BEFORE the trusted settings loop runs, so a `settings.env`
            // `ANTHROPIC_MODEL` (the leg above) still wins, while
            // `settings.model` (the leg below) already lost.
            .or_else(|| provider_model)
            .or_else(|| {
                // `settings.model` off the MERGED chain (`model.ts:85-86`), not
                // `user.get("model")`. The canonical user file is only one member
                // of the chain, so reading it directly here let a user-level
                // `model` beat a project-level one — the exact precedence
                // inversion `project_settings_outrank_user_settings` pins.
                // `reconcile_client` then treats this as the selection.
                merged
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|model| !model.is_empty())
                    .map(str::to_owned)
            }),
            paths,
            active_catalog,
            app_effort,
            startup_effort: options.effort.clone().map(|level| (level, effort_source)),
            effort_source,
            managed_effort,
            active_model: settings.model.clone(),
            // Settings does not carry subscription entitlements. An OAuth
            // session must not be presented as a PAYG account with 1M access.
            unknown_oauth_account: settings.bearer_auth,
        })
    }

    pub fn catalog(&self, options: &Options, client: &ApiClient) -> Result<ModelPickerCatalog> {
        let mut providers = Settings::provider_catalog(options)?;
        bind_catalog_to_provider(
            &mut providers,
            client.provider(),
            &client.settings_snapshot().base_url,
        );
        let settings = self.merged_settings(options);
        let environment = ModelEnvironment::read();
        let defaults = account_defaults(
            client.provider(),
            &settings,
            &environment,
            &self.paths.codeness_home,
        );
        let effort_kind = providers
            .current()
            .map(|entry| {
                entry
                    .provider
                    .unwrap_or_else(|| ProviderKind::from_format(entry.api_format))
            })
            .unwrap_or(client.provider());
        // The endpoint a row built from `effort_kind` sends to. Only one
        // capability question depends on the wire rather than the model —
        // whether `max` survives or becomes `high` — so every session-scoped
        // row (custom model, tier menu, cached row, current model) is priced
        // against the same URL the live client uses.
        let effort_base_url = providers
            .current()
            .map(effective_provider_base_url)
            .unwrap_or_else(|| client.settings_snapshot().base_url);
        // `getModelOptions(isFastMode)` (`ModelPicker.tsx:74-77`) takes the
        // AppState toggle; the transport carries it as the client's intent
        // (`main.tsx` installs `settings.fastMode` through `with_fast_mode`).
        let fast_mode = client.fast_mode_intent() == Some(true);
        let mut rows = provider_options(&providers, &defaults, &environment);
        if rows.is_empty() {
            if let Some(model) = environment
                .get("ANTHROPIC_MODEL")
                .map(str::trim)
                .filter(|model| !model.is_empty())
            {
                rows.push(option(
                    Some(model.to_owned()),
                    None,
                    model,
                    "Custom model",
                    effort_kind,
                    &effort_base_url,
                    &defaults,
                    &environment,
                ));
            } else {
                rows = default_options(
                    effort_kind,
                    &effort_base_url,
                    &defaults,
                    &environment,
                    self.unknown_oauth_account,
                    fast_mode,
                );
            }
        }
        if client.is_self_hosted() {
            append_gateway_models(
                &mut rows,
                client.list_models().unwrap_or_default(),
                providers.current_provider_id.clone(),
                effort_kind,
                &effort_base_url,
                &defaults,
                &environment,
            );
        }
        if let Some(model) = environment
            .get("ANTHROPIC_CUSTOM_MODEL_OPTION")
            .filter(|model| !model.is_empty())
        {
            if !rows.iter().any(|row| row.model.as_deref() == Some(model)) {
                rows.push(option(
                    Some(model.to_owned()),
                    None,
                    environment
                        .get("ANTHROPIC_CUSTOM_MODEL_OPTION_NAME")
                        .unwrap_or(model),
                    environment
                        .get("ANTHROPIC_CUSTOM_MODEL_OPTION_DESCRIPTION")
                        .unwrap_or("Custom model"),
                    effort_kind,
                    &effort_base_url,
                    &defaults,
                    &environment,
                ));
            }
        }
        let global =
            read_document(&self.paths.legacy_global_config_file()).unwrap_or_else(|_| json!({}));
        // The legacy additionalModelOptionsCache is not bound to an endpoint.
        // Only provider-owned model/saved_models and explicit session settings
        // may contribute deployment IDs to this menu.
        if let Some(model) = self.selected_model.as_ref() {
            if !rows.iter().any(|row| row.model.as_ref() == Some(model)) {
                rows.push(option(
                    Some(model.clone()),
                    None,
                    model,
                    "Current model",
                    effort_kind,
                    &effort_base_url,
                    &defaults,
                    &environment,
                ));
            }
        }
        if client.is_self_hosted() {
            for row in &mut rows {
                row.is_literal_model = row.model.is_some();
            }
        }
        rows.retain(|row| {
            let profile = row
                .provider_id
                .as_deref()
                .and_then(|id| providers.provider(id))
                .or_else(|| providers.current());
            row.model.as_deref().is_none_or(|model| {
                if profile.is_some_and(|entry| is_compat_deployment(entry, model)) {
                    compat_deployment_allowed(model, &settings)
                } else {
                    model_allowed(model, &settings, &defaults)
                }
            })
        });
        // `handleCancel` (`model.tsx:33-39`) prints `renderActiveModelSetting`,
        // which is `renderDefaultModelSetting(setting ?? default)` plus
        // " (default)" only when the setting is null (`model.ts:371-380`).
        let cancel_notice = match self.selected_model.as_deref() {
            Some(model)
                if providers
                    .current()
                    .is_some_and(|entry| is_compat_deployment(entry, model)) =>
            {
                Some(model.to_owned())
            }
            Some(model) => Some(render_model_display(&defaults, model)),
            None if !defaults.default_model().trim().is_empty() => {
                Some(format!("{} (default)", render_model_display(&defaults, "")))
            }
            None => None,
        };
        // `ModelPicker.tsx:343-345`: the ON sentence when fast mode is active
        // for a supporting model, else the turn-on sentence while the feature is
        // available and not cooling down, else nothing.
        // `resolveFastModeStatusFromCache()` / `getFastModeUnavailableReason()`
        // (`fastMode.ts:38-140`, `:392-405`): availability is an org
        // entitlement. Offline the only positive signals are `USER_TYPE=ant`
        // or a cached `penguinModeOrgEnabled`, and legacy shows no `/fast`
        // hint at all when that cache is absent.
        let fast_mode_entitled = std::env::var("USER_TYPE").is_ok_and(|value| value == "ant")
            || global.get("penguinModeOrgEnabled").and_then(Value::as_bool) == Some(true);
        let fast_mode_notice = fast_mode_notice(
            client,
            self.selected_model.as_deref(),
            &defaults,
            fast_mode,
            fast_mode_entitled,
        );
        let model = client.model();
        let base = client.settings_snapshot().base_url;
        let mut current_effort =
            effort_caps(&model, client.provider(), &base, &defaults, &environment);
        if client.provider() == ProviderKind::OpenAiChat {
            current_effort.supported &= !client.chat_switch_only(&model);
            current_effort.supports_max &= client.chat_accepts_max(&model);
            for row in &mut rows {
                let same_endpoint = row.provider_id.as_ref().is_none_or(|id| {
                    providers.provider(id).is_some_and(|p| {
                        p.provider
                            .unwrap_or_else(|| ProviderKind::from_format(p.api_format))
                            == ProviderKind::OpenAiChat
                            && p.base_url.as_deref().is_some_and(|v| {
                                v.trim_end_matches('/') == base.trim_end_matches('/')
                            })
                    })
                });
                if same_endpoint {
                    let model = row.model.as_deref().unwrap_or(&self.active_model);
                    row.effort.supported &= !client.chat_switch_only(model);
                    row.effort.supports_max &= client.chat_accepts_max(model);
                }
            }
        }
        Ok(ModelPickerCatalog {
            options: rows,
            initial: self.selected_model.clone(),
            initial_provider_id: providers.current_provider_id.clone(),
            session_model: None,
            current_label: self.selected_model.clone(),
            cancel_notice,
            fast_mode_notice,
            current_effort,
            app_effort: self.app_effort.clone(),
            internal_user: internal_user(),
        })
    }

    pub fn apply_model_name(
        &mut self,
        options: &mut Options,
        client: &mut ApiClient,
        model: &str,
    ) -> Result<Option<String>> {
        if model.trim() != "default" {
            let merged = self.merged_settings(options);
            let environment = ModelEnvironment::read();
            if let ModelValidation::Invalid(error) = validate_model_locally(
                model,
                &merged,
                client.provider(),
                &environment,
                false,
                false,
            ) {
                bail!("{error}");
            }
        }
        self.apply(
            options,
            client,
            ModelPickerSelection {
                origin: ModelPickerOrigin::SlashCommand,
                model: (model.trim() != "default").then(|| model.trim().to_owned()),
                is_literal_model: client.is_self_hosted(),
                provider_id: None,
                selected_effort: None,
            },
        )
    }

    pub fn apply(
        &mut self,
        options: &mut Options,
        client: &mut ApiClient,
        selection: ModelPickerSelection,
    ) -> Result<Option<String>> {
        let persist_provider = selection.provider_id.clone();
        let mut providers = Settings::provider_catalog(options)?;
        bind_catalog_to_provider(
            &mut providers,
            client.provider(),
            &client.settings_snapshot().base_url,
        );
        let merged = self.merged_settings(options);
        let environment = ModelEnvironment::read();
        let defaults = account_defaults(
            client.provider(),
            &merged,
            &environment,
            &self.paths.codeness_home,
        );
        if let Some(id) = selection.provider_id.as_deref() {
            providers
                .provider(id)
                .with_context(|| format!("unknown provider id: {id}"))?;
        }
        if let Some(model) = selection.model.as_deref() {
            if model.trim().is_empty() || model.chars().any(char::is_whitespace) {
                bail!("model name must be nonempty and must not contain whitespace");
            }
            if !model_allowed(model, &merged, &defaults) {
                bail!("model is not available; your organization restricts model selection");
            }
        }
        let profile = selection
            .provider_id
            .as_deref()
            .and_then(|id| providers.provider(id))
            .or_else(|| providers.current());
        let model = match selection.model.as_deref() {
            Some(model) if selection.is_literal_model => model.trim().to_owned(),
            Some(model) => defaults.resolve_profile_model(model, profile)?,
            None => default_model(options, &providers, &defaults, &self.paths, client)?,
        };
        let route = selection.provider_id.clone().or_else(|| {
            if selection.is_literal_model
                || options.base_url.is_some()
                || options.provider.is_some()
                || options.api_format.is_some()
            {
                None
            } else {
                compat_model_route(
                    configured_provider_for_model(&model, &providers, &merged, &defaults),
                    &providers,
                )
            }
        });
        let previous = client.settings_snapshot();
        let next_settings = if let Some(id) = route.as_deref() {
            Settings::resolve_provider(options, id, Some(&model))?
        } else {
            let mut settings = previous.clone();
            settings.model = model.clone();
            settings
        };
        let next_kind = next_settings
            .provider
            .unwrap_or_else(|| ProviderKind::from_format(next_settings.api_format));
        let next_bearer_auth = next_settings.bearer_auth;
        let next_base_url = next_settings.base_url.clone();
        let mut next_client = rebuild_client(client, next_settings)?;
        self.configure_fallback(options, &mut next_client)?;
        let (before, after) = update_model_selection_settings(
            &self.paths,
            selection.model.as_deref(),
            selection.selected_effort.map(EffortLevel::as_str),
        )?;
        let user_changed = before != after;
        if selection.origin == ModelPickerOrigin::SlashCommand {
            if let Some(id) = persist_provider.as_deref() {
                if let Err(error) = Settings::select_provider(options, id) {
                    if user_changed {
                        rollback_model_selection_settings(&self.paths, &before, &after).context(
                            "provider selection failed and user settings rollback failed",
                        )?;
                    }
                    return Err(error);
                }
            }
        }
        options.model = selection.model.clone();
        if let Some(level) = selection.selected_effort {
            self.apply_session_effort(options, Some(level.as_str()));
        }
        self.selected_model = selection.model;
        self.active_model = model;
        self.unknown_oauth_account = next_bearer_auth;
        *client = next_client;
        let display =
            if profile.is_some_and(|entry| is_compat_deployment(entry, &self.active_model)) {
                self.active_model.clone()
            } else {
                render_model_display(&defaults, &self.active_model)
            };
        let mut notice = match self.selected_model.as_deref() {
            Some(_) => format!("Set model to {display}"),
            None => format!("Set model to {display} (default)"),
        };
        if selection.origin == ModelPickerOrigin::SlashCommand {
            if let Some(warning) =
                deprecation_warning_for_kind(Some(self.active_model.as_str()), next_kind)
            {
                notice.push('\n');
                notice.push_str(&warning);
            }
        }
        let mut active_catalog = providers;
        if let Some(id) = route {
            active_catalog.current_provider_id = Some(id);
        } else {
            bind_catalog_to_provider(&mut active_catalog, next_kind, &next_base_url);
        }
        self.active_catalog = active_catalog;
        Ok(Some(notice))
    }

    pub(crate) fn fallback_policy(&self, options: &Options) -> Option<FallbackModelPolicy> {
        Some(FallbackModelPolicy {
            requested: options.fallback_model.clone()?,
            paths: self.paths.clone(),
            sources: settings_sources(options),
        })
    }

    pub(crate) fn check_provider_fallback(&self, options: &Options, selector: &str) -> Result<()> {
        let Some(policy) = self.fallback_policy(options) else {
            return Ok(());
        };
        let catalog = Settings::provider_catalog(options)?;
        let selector = selector.strip_prefix('#').unwrap_or(selector);
        let provider = match selector.parse::<usize>() {
            Ok(index) => index.checked_sub(1).and_then(|i| catalog.providers.get(i)),
            Err(_) => catalog.provider(selector),
        }
        .context("provider was not found")?;
        let kind = options
            .provider
            .as_deref()
            .and_then(ProviderKind::from_name)
            .or(provider.provider)
            .unwrap_or_else(|| {
                ProviderKind::from_format(options.api_format.unwrap_or(provider.api_format))
            });
        if let Some(base) = options.base_url.as_deref().or(provider.base_url.as_deref()) {
            policy.target_for(kind, base)?;
        } else if !kind.is_anthropic_messages() {
            policy.target_for(kind, "")?;
        }
        Ok(())
    }

    pub(crate) fn configure_fallback(
        &self,
        options: &Options,
        client: &mut ApiClient,
    ) -> Result<()> {
        let mut retry = client.retry_policy().clone();
        retry.model_fallback = None;
        client.set_retry_policy(retry.clone());
        if let Some(policy) = self.fallback_policy(options) {
            retry.model_fallback = Some(policy.target(client)?);
            client.set_retry_policy(retry);
        }
        Ok(())
    }

    pub(crate) fn agent_model_settings(&self, policy: &Value, active: &Settings) -> Value {
        crate::model_tiers::AgentModelRoutes::catalog_settings(policy, active, &self.active_catalog)
    }

    pub(crate) fn apply_agent_model(
        &mut self,
        client: &mut ApiClient,
        model: String,
    ) -> Result<()> {
        if model != client.model() {
            client.set_model(model.clone())?;
        }
        self.selected_model = Some(model.clone());
        self.active_model = model;
        Ok(())
    }

    /// Restore request-time model association without changing persisted stores.
    pub fn reconcile_client(&mut self, options: &Options, client: &mut ApiClient) -> Result<bool> {
        let mut providers = Settings::provider_catalog(options)?;
        bind_catalog_to_provider(
            &mut providers,
            client.provider(),
            &client.settings_snapshot().base_url,
        );
        let merged = self.merged_settings(options);
        let environment = ModelEnvironment::read();
        let defaults = account_defaults(
            client.provider(),
            &merged,
            &environment,
            &self.paths.codeness_home,
        );
        let previous = client.settings_snapshot();
        // Provider-manager edits can intentionally leave a compatible profile
        // without a model (for example, changing a newly added row's wire
        // family before entering its deployment ID). The interactive picker is
        // the repair surface in that state; forcing the agent-route resolver
        // here turns an otherwise successful provider update into "No model
        // configured for this compatible provider" and closes the editor.
        // Headless runs retain the existing strict path below.
        if !options.print
            && previous.model.trim().is_empty()
            && self.selected_model.as_deref().is_none_or(str::is_empty)
        {
            self.active_model.clear();
            self.active_catalog = providers;
            self.configure_fallback(options, client)?;
            return Ok(false);
        }
        let model = match self.selected_model.as_deref() {
            Some(model) => defaults.resolve_profile_model(model, providers.current())?,
            None => default_model(options, &providers, &defaults, &self.paths, client)?,
        };
        // A named wire/endpoint cannot be replaced by a model-name match in a saved profile.
        let route = if options.base_url.is_some()
            || options.provider.is_some()
            || options.api_format.is_some()
        {
            None
        } else {
            compat_model_route(
                configured_provider_for_model(&model, &providers, &merged, &defaults),
                &providers,
            )
        };
        let mut next = if let Some(id) = route.as_deref() {
            Settings::resolve_provider(options, id, Some(&model))?
        } else {
            previous.clone()
        };
        next.model = model.clone();
        let kind = next
            .provider
            .unwrap_or_else(|| ProviderKind::from_format(next.api_format));
        let bearer = next.bearer_auth;
        let next_base_url = next.base_url.clone();
        let changed = previous.model != next.model
            || !same_credential_scope(&previous, client.provider(), &next, kind);
        if changed {
            let mut candidate = rebuild_client(client, next)?;
            self.configure_fallback(options, &mut candidate)?;
            *client = candidate;
        } else {
            self.configure_fallback(options, client)?;
        }
        self.active_model = model;
        self.unknown_oauth_account = bearer;
        let mut active_catalog = providers;
        if let Some(id) = route {
            active_catalog.current_provider_id = Some(id);
        } else {
            bind_catalog_to_provider(&mut active_catalog, kind, &next_base_url);
        }
        self.active_catalog = active_catalog;
        Ok(changed)
    }

    /// Seed the SESSION preference without writing the user settings file.
    ///
    /// `/effort` goes through [`Self::set_effort_level`], which persists; a
    /// resume must restore the model runtime's session preference while
    /// leaving the user's `settings.json` untouched, so `--resume` uses this
    /// instead. The value is the same `options.effort`/`app_effort` pair
    /// `set_effort_level` mutates, so `request_effort` resolves identically
    /// afterward.
    pub(crate) fn apply_session_effort(&mut self, options: &mut Options, level: Option<&str>) {
        // A provider change can rebuild the runtime from options alone. Carry
        // explicit auto through that rebuild while leaving the picker level empty.
        options.effort = Some(level.unwrap_or("auto").to_owned());
        self.app_effort = level.and_then(parse_effort);
        self.effort_source = EffortSelectionSource::Session;
    }

    /// A new session inherits startup flags or the latest saved settings.
    pub(crate) fn reset_session_effort(&mut self, options: &mut Options) {
        if let Some((level, source)) = &self.startup_effort {
            options.effort = Some(level.clone());
            self.app_effort = parse_effort(level);
            self.effort_source = *source;
            return;
        }
        options.effort = None;
        let sources = settings_sources(options);
        let policy = config::local_policy_sources(&self.paths);
        let merged =
            config::load_settings_with_errors(&self.paths, &sources, &policy, None).settings;
        (self.app_effort, self.effort_source) =
            app_effort_from_sources(options, &self.paths, &sources, &policy, &merged);
    }

    /// `/effort` can also explicitly clear the preference (auto/unset).
    /// Returns false for a session-only level.
    pub fn set_effort_level(&mut self, options: &mut Options, level: Option<&str>) -> Result<bool> {
        let persist = update_user_effort_setting(&self.paths, level)?;
        self.apply_session_effort(options, level);
        Ok(persist)
    }

    /// The session preference before environment, model and protocol overrides.
    pub fn app_effort_level(&self) -> Option<String> {
        self.app_effort.as_ref().and_then(effort_text)
    }

    pub(crate) fn managed_effort(&self) -> Option<&EffortEnv> {
        self.managed_effort.as_ref()
    }

    /// Resolve the request preference and its source together. Protocol adapters
    /// apply model capabilities, thinking gates and learned rejections afterward.
    pub(crate) fn resolved_effort(&self) -> (Option<String>, &'static str) {
        if let Some(managed) = self.managed_effort() {
            return (managed.level(), "managed_env");
        }
        match self.effort_source {
            EffortSelectionSource::Cli => (self.app_effort_level(), "cli"),
            EffortSelectionSource::Session => (self.app_effort_level(), "session"),
            EffortSelectionSource::Fallback(source) => match EffortEnv::from_env() {
                Some(env) => (env.level(), "env"),
                None => (self.app_effort_level(), source),
            },
        }
    }

    pub fn request_effort(&self) -> Option<String> {
        self.resolved_effort().0
    }

    /// A provider reload rebuilds the policy snapshot. Preserve the origin of
    /// any selection carried on the current options, including an inherited one.
    pub(crate) fn replace_for_provider(&mut self, options: &Options, mut next: Self) {
        next.startup_effort = self.startup_effort.take();
        if options.effort.is_some() {
            next.effort_source = self.effort_source;
        }
        *self = next;
    }

    fn merged_settings(&self, options: &Options) -> Value {
        let enabled = settings_sources(options);
        let policy = config::local_policy_sources(&self.paths);
        config::load_settings_with_errors(&self.paths, &enabled, &policy, None).settings
    }
}

/// `SDKControlInitializeResponse.models` (`print.ts:1194-1219`) from the live
/// picker catalog.
///
/// Legacy's `getModelOptions()` reads process-global settings and takes no CLI
/// options; the Rust resolver does, so this helper parses a bare `codeness`
/// argv to recover the same process defaults when no `Options` is in scope
/// (the SDK `initialize` callback lives on the socket loop). A caller that HAS
/// the parsed options should use [`sdk_model_infos_with_options`], which keeps
/// `--settings`, `--setting-sources` and `--bare`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn sdk_model_infos(client: &ApiClient) -> Result<Vec<crate::structured_io::SdkModelInfo>> {
    use clap::{CommandFactory, FromArgMatches};
    let matches = Options::command().try_get_matches_from(["codeness"])?;
    let options = Options::from_arg_matches(&matches)?;
    sdk_model_infos_with_options(client, &options)
}

/// [`sdk_model_infos`] over the session's own parsed [`Options`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn sdk_model_infos_with_options(
    client: &ApiClient,
    options: &Options,
) -> Result<Vec<crate::structured_io::SdkModelInfo>> {
    let settings = client.settings_snapshot();
    let runtime = ModelRuntime::new(options, &settings)?;
    let catalog = runtime.catalog(options, client)?;
    Ok(catalog
        .options
        .iter()
        .map(crate::structured_io::SdkModelInfo::from_picker_option)
        .collect())
}

fn rebuild_client(previous_client: &ApiClient, mut next: Settings) -> Result<ApiClient> {
    let previous = previous_client.settings_snapshot();
    let kind = next
        .provider
        .unwrap_or_else(|| ProviderKind::from_format(next.api_format));
    let same_scope = same_credential_scope(&previous, previous_client.provider(), &next, kind);
    if same_scope {
        next.api_key = previous.api_key;
        next.bearer_auth = previous.bearer_auth;
    }
    let mut client =
        ApiClient::new_for_provider(next, kind)?.with_timeout(previous_client.timeout())?;
    client.set_retry_policy(previous_client.retry_policy().clone());
    if same_scope {
        client.inherit_model_catalog(previous_client);
        if let Some(signer) = previous_client.request_signer() {
            client.set_request_signer(signer);
        }
        if let Some(refresher) = previous_client.credential_refresher() {
            client.enable_oauth_refresh_with(refresher);
        }
    }
    Ok(client)
}

// The legacy per-model adapter overrides credentials for compatibility wires.
// Native Anthropic continues using its current client/environment credential.
fn compat_model_route(route: Option<String>, catalog: &ProviderCatalog) -> Option<String> {
    route.filter(|id| {
        catalog.provider(id).is_some_and(|provider| {
            matches!(
                provider
                    .provider
                    .unwrap_or_else(|| ProviderKind::from_format(provider.api_format)),
                ProviderKind::OpenAiChat | ProviderKind::OpenAiResponses | ProviderKind::Gemini
            )
        })
    })
}

fn settings_sources(options: &Options) -> Vec<config::SettingSource> {
    settings_sources_with_allowed(options, &config::allowed_setting_sources())
}

fn settings_sources_with_allowed(
    options: &Options,
    allowed: &[config::SettingSource],
) -> Vec<config::SettingSource> {
    if options.bare {
        return config::get_enabled_setting_sources(&[]);
    }
    let Some(flag) = options.setting_sources.as_deref() else {
        return config::get_enabled_setting_sources(allowed);
    };
    // Startup may have removed project and local settings after parsing argv.
    // A caller can narrow that selection further. Keep the requested merge order.
    let mut requested = config::parse_setting_sources_flag(flag).unwrap_or_default();
    requested.retain(|source| allowed.contains(source));
    config::get_enabled_setting_sources(&requested)
}

fn same_credential_scope(
    previous: &Settings,
    old_kind: ProviderKind,
    next: &Settings,
    kind: ProviderKind,
) -> bool {
    old_kind == kind
        && previous.base_url == next.base_url
        && previous.api_key == next.api_key
        && previous.bearer_auth == next.bearer_auth
        && previous.config_dir == next.config_dir
}

fn catalog_entry_kind(entry: &ProviderCatalogEntry) -> ProviderKind {
    match entry.provider {
        Some(ProviderKind::OpenAiChat)
            if ProviderKind::from_format(entry.api_format) == ProviderKind::OpenAiResponses =>
        {
            ProviderKind::OpenAiResponses
        }
        Some(kind) => kind,
        None => ProviderKind::from_format(entry.api_format),
    }
}

fn same_endpoint(entry: &ProviderCatalogEntry, base_url: &str) -> bool {
    entry.base_url.as_deref().is_some_and(|configured| {
        let configured = configured.trim();
        !configured.is_empty()
            && configured.trim_end_matches('/') == base_url.trim().trim_end_matches('/')
    })
}

/// Rebind a freshly read provider catalog to the client that is actually live.
///
/// `current_provider_id` is persisted settings state, while a session can be
/// launched with `--provider`/`--base-url` or switched in memory. Using the
/// persisted row without this check lets a stale catalog drive tier defaults,
/// model-picker effort, and the Agent routing snapshot on the wrong endpoint.
fn bind_catalog_to_provider(catalog: &mut ProviderCatalog, kind: ProviderKind, base_url: &str) {
    let exact: Vec<_> = catalog
        .providers
        .iter()
        .filter(|entry| catalog_entry_kind(entry) == kind && same_endpoint(entry, base_url))
        .map(|entry| entry.id.clone())
        .collect();
    if exact.len() == 1 {
        catalog.current_provider_id = exact.into_iter().next();
        return;
    }

    let current_matches = catalog.current().is_some_and(|entry| {
        catalog_entry_kind(entry) == kind
            && (entry
                .base_url
                .as_deref()
                .is_none_or(|configured| same_endpoint(entry, base_url) || configured.is_empty()))
    });
    if current_matches {
        return;
    }

    catalog.current_provider_id = None;
}

/// [`ModelDefaults`] with the account tier attached from this CLI's own
/// credential store (`$CODENESS_CONFIG_DIR/oauth.json`).
fn account_defaults(
    kind: ProviderKind,
    settings: &Value,
    env: &ModelEnvironment,
    codeness_home: &Path,
) -> ModelDefaults {
    let defaults = ModelDefaults::new(kind, settings, env);
    let (subscription_type, rate_limit_tier) = stored_account_tier(codeness_home);
    // `isClaudeAISubscriber()` (`auth.ts:1568-1574`) = auth enabled + a token
    // carrying the inference scope. An `oauth.json` with an access token IS such
    // a session here — the same file `config.rs:681` turns into a bearer — so
    // the guard exists for a record with a token and no `subscriptionType`.
    let claude_ai_session = subscription_type.is_some() || oauth_file_has_token(codeness_home);
    let tier = AccountTier::from_env(kind, env).with_account(
        subscription_type,
        rate_limit_tier,
        claude_ai_session,
    );
    defaults.with_account(tier)
}

fn read_oauth_document(config_dir: &Path) -> Result<Value> {
    let path = config_dir.join("oauth.json");
    let contents = crate::auth::read_private_credential_file(
        &path,
        crate::config::MAX_OAUTH_FILE_BYTES,
        "OAuth credentials",
        "run `codeness auth login` to replace the file",
    )?;
    serde_json::from_slice(&contents).with_context(|| {
        format!(
            "invalid OAuth credentials {}; run `codeness auth login` to replace the file",
            path.display()
        )
    })
}

fn oauth_file_has_token(codeness_home: &Path) -> bool {
    read_oauth_document(codeness_home)
        .ok()
        .and_then(|value| {
            value
                .get("accessToken")
                .or_else(|| value.get("access_token"))
                .and_then(Value::as_str)
                .map(|token| !token.trim().is_empty())
        })
        .unwrap_or(false)
}

/// The configured main-loop deployment for a known provider, or an empty
/// string when its default tier has no binding. Metadata never supplies an ID.
#[allow(dead_code)]
pub(crate) fn default_model_for(
    kind: ProviderKind,
    settings: &Value,
    codeness_home: &Path,
) -> String {
    let environment = ModelEnvironment::read();
    account_defaults(kind, settings, &environment, codeness_home).default_model()
}

/// The configured deployment for one capability tier. An unbound tier is an
/// empty string so infallible callers reach their existing model validation
/// instead of receiving a compiled-in model or a capability name as an ID.
pub(crate) fn tier_default_model(
    tier: crate::model_tiers::ModelTier,
    settings: &Value,
    codeness_home: &Path,
) -> String {
    let environment = ModelEnvironment::read();
    account_defaults(
        ProviderKind::Anthropic,
        settings,
        &environment,
        codeness_home,
    )
    .default_for_tier(tier)
    .clone()
}

/// The `userSettings`-effective `availableModels` allowlist, or `None` when the
/// key is absent — legacy's `if (!availableModels) return true`
/// (`modelAllowlist.ts:104-106`). An empty array is NOT absent: it blocks every
/// user-specified model (`:107-109`).
pub(crate) fn configured_allowlist(settings: &Value) -> Option<Vec<String>> {
    settings
        .get("availableModels")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
}

/// Legacy `isModelAllowed` (`modelAllowlist.ts:101-171`) against a merged
/// `settings` document, for a model the user named explicitly.
///
/// This is the answer `getUserSpecifiedModelSetting()` consults at
/// `model.ts:89-92`: a specified model that the org's allowlist rejects makes
/// that function return `undefined`, and `getMainLoopModel()` (`:109-115`) then
/// takes its default branch. The model does not become an error, and the
/// default it falls back to is NOT re-checked against the allowlist there —
/// only `resolveConfiguredTierModel` does that, per tier.
pub(crate) fn user_model_allowed(
    model: &str,
    settings: &Value,
    kind: ProviderKind,
    codeness_home: &Path,
) -> bool {
    if configured_allowlist(settings).is_none() {
        // No allowlist at all: everything is allowed; no defaults are needed.
        return true;
    }
    let environment = ModelEnvironment::read();
    let defaults = account_defaults(kind, settings, &environment, codeness_home);
    model_allowed(model, settings, &defaults)
}

fn provider_options(
    providers: &ProviderCatalog,
    defaults: &ModelDefaults,
    env: &ModelEnvironment,
) -> Vec<ModelPickerOption> {
    let mut rows = Vec::new();
    for (index, provider) in providers.providers.iter().enumerate() {
        let configured = provider
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty());
        let models = configured.into_iter().chain(
            provider
                .saved_models
                .iter()
                .map(|model| model.trim())
                .filter(|model| !model.is_empty() && Some(*model) != configured),
        );
        let family = provider
            .provider
            .unwrap_or_else(|| ProviderKind::from_format(provider.api_format));
        let description = format!(
            "{} - #{:03} - {}",
            provider.name.trim(),
            index + 1,
            family.as_str()
        );
        let base_url = effective_provider_base_url(provider);
        for model in models {
            rows.push(option(
                Some(model.to_owned()),
                Some(provider.id.clone()),
                model,
                &description,
                family,
                &base_url,
                defaults,
                env,
            ));
        }
    }
    rows
}

fn append_gateway_models(
    rows: &mut Vec<ModelPickerOption>,
    models: Vec<GatewayModel>,
    provider_id: Option<String>,
    kind: ProviderKind,
    base_url: &str,
    defaults: &ModelDefaults,
    env: &ModelEnvironment,
) {
    for model in models {
        if let Some(row) = rows.iter_mut().find(|row| {
            row.model.as_deref() == Some(model.id.as_str())
                && row.provider_id.as_deref() == provider_id.as_deref()
        }) {
            row.label = model.label;
            row.description = model.description;
            row.is_literal_model = true;
            continue;
        }
        let mut row = option(
            Some(model.id),
            provider_id.clone(),
            &model.label,
            &model.description,
            kind,
            base_url,
            defaults,
            env,
        );
        row.is_literal_model = true;
        rows.push(row);
    }
}

/// The endpoint a provider row will actually send to. Official model effort
/// levels depend on the host as well as the model id and wire format.
fn effective_provider_base_url(provider: &ProviderCatalogEntry) -> String {
    provider
        .base_url
        .clone()
        .unwrap_or_else(|| match provider.api_format {
            crate::config::ApiFormat::Anthropic => "https://api.anthropic.com".to_owned(),
            crate::config::ApiFormat::Openai | crate::config::ApiFormat::OpenaiResponses => {
                "https://api.openai.com".to_owned()
            }
        })
}

fn option(
    model: Option<String>,
    provider_id: Option<String>,
    label: &str,
    description: &str,
    kind: ProviderKind,
    base_url: &str,
    defaults: &ModelDefaults,
    env: &ModelEnvironment,
) -> ModelPickerOption {
    // Provider rows already name concrete deployments. Resolving their text
    // through a global alias table makes the effort metadata describe a
    // different model from the literal ID the adapter will send.
    let resolved = model
        .as_deref()
        .map(str::to_owned)
        .unwrap_or_else(|| defaults.default_model());
    ModelPickerOption {
        model,
        is_literal_model: false,
        provider_id,
        label: label.to_owned(),
        description: description.to_owned(),
        effort: effort_caps(&resolved, kind, base_url, defaults, env),
    }
}

fn default_options(
    kind: ProviderKind,
    base_url: &str,
    defaults: &ModelDefaults,
    env: &ModelEnvironment,
    _unknown_oauth_account: bool,
    _fast_mode: bool,
) -> Vec<ModelPickerOption> {
    // This is a capability menu, not a family menu: every row names a tier and
    // the deployment that tier resolves to. No `sonnet`/`opus`/`haiku` literal
    // is composed here, and no `[1m]` variant is synthesized — a deployment
    // configured with a context suffix keeps the value it was configured with.
    let first_party_provider = first_party(kind);
    let default_model = defaults.default_model();
    let mut rows = Vec::new();
    if !default_model.trim().is_empty() {
        let mut default_description = format!(
            "Use the default model (currently {})",
            render_model_display(defaults, &default_model)
        );
        if first_party_provider {
            default_description.push_str(&format!(" · {}", model_pricing(&default_model)));
        }
        rows.push(option(
            None,
            None,
            "Default (recommended)",
            &default_description,
            kind,
            base_url,
            defaults,
            env,
        ));
    }
    for (tier, description) in [
        (ModelTier::Fast, "Fastest"),
        (ModelTier::Balance, "Best for everyday tasks"),
        (ModelTier::Quality, "Most capable"),
    ] {
        // `resolve` applies `modelSelection` and this provider's tier defaults;
        // an unconfigured capability on a provider that cannot supply one
        // resolves empty, and that row is skipped rather than filled with a
        // family alias.
        let model = defaults.resolve(tier.as_str());
        if model.trim().is_empty() {
            continue;
        }
        let label = format!(
            "{} · {}",
            tier.display_name(),
            render_model_display(defaults, &model)
        );
        rows.push(option(
            Some(model),
            None,
            &label,
            description,
            kind,
            base_url,
            defaults,
            env,
        ));
    }
    rows
}

/// `formatModelPricing(costs)` (`modelCost.ts:204-219`): `$3/$15 per Mtok`.
/// The tier is looked up in [`crate::api`]'s shipped `MODEL_COSTS` table, so a
/// model the table does not know prices at legacy's dynamic fallback rather
/// than at a literal here.
fn model_pricing(model: &str) -> String {
    let costs = crate::api::model_costs_with(&crate::api::CostEnvironment::from_env(), model);
    format!(
        "{} per Mtok",
        format_price_pair(costs.input_tokens, costs.output_tokens)
    )
}

/// ` · {pricing}` on first party, empty on a third-party provider
/// (`is3P ? '' : \` · ${formatModelPricing(...)}\``).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn price_suffix(model: &str, third_party: bool) -> String {
    if third_party {
        String::new()
    } else {
        format!(" · {}", model_pricing(model))
    }
}

/// `getOpus46PricingSuffix(fastMode)` (`model.ts:382-387`):
/// ` · (⚡) $30/$150 per Mtok` when fast mode is on (the fast tier), else
/// ` · $5/$25 per Mtok`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn quality_pricing_suffix(defaults: &ModelDefaults, fast_mode: bool) -> String {
    let environment = crate::api::CostEnvironment::from_env();
    let costs = if fast_mode {
        crate::api::model_costs_for_usage_with(
            &environment,
            &defaults.quality,
            &json!({"speed": "fast"}),
        )
    } else {
        crate::api::model_costs_with(&environment, &defaults.quality)
    };
    let indicator = if fast_mode { " (\u{26a1})" } else { "" };
    format!(
        " ·{indicator} {} per Mtok",
        format_price_pair(costs.input_tokens, costs.output_tokens)
    )
}

/// `formatPrice` (`modelCost.ts:204-211`): integers bare, others two decimals.
fn format_price_pair(input: f64, output: f64) -> String {
    fn price(value: f64) -> String {
        if value.fract() == 0.0 {
            format!("${value:.0}")
        } else {
            format!("${value:.2}")
        }
    }
    format!("{}/{}", price(input), price(output))
}

/// `renderModelName(parseUserSpecifiedModel(model))` (`model.ts:362-369`,
/// `:468-487`): the marketing name when the public table knows the concrete id,
/// else the string as written. An empty `model` renders the default main-loop
/// model, which is what `model.ts:371-380` does when the setting is null.
fn render_model_display(defaults: &ModelDefaults, model: &str) -> String {
    if model == "opusplan" {
        return "Quality in plan mode, else Balance".to_owned();
    }
    let resolved = if model.trim().is_empty() {
        defaults.default_model()
    } else {
        defaults.resolve(model)
    };
    crate::attribution::public_model_display_name(&resolved, false)
        .unwrap_or_else(|| model.to_owned())
}

/// `ModelPicker.tsx:343-345`, in legacy's order:
///
/// * `showFastModeNotice` (fast mode on, model supports it, feature available)
///   -> the ON sentence, even during a cooldown.
/// * else `isFastModeAvailable() && !isFastModeCooldown()` -> the turn-on
///   sentence.
/// * else `None`.
///
/// The model name is the public display name of the fast-mode model
/// (`FAST_MODE_MODEL_DISPLAY`, `fastMode.ts:143`), sourced from the same table
/// as every other row.
fn fast_mode_notice(
    client: &ApiClient,
    selected_model: Option<&str>,
    defaults: &ModelDefaults,
    fast_mode: bool,
    org_entitled: bool,
) -> Option<FastModeNotice> {
    let enabled = !crate::config::is_env_truthy(
        &std::env::var("CLAUDE_CODE_DISABLE_FAST_MODE").unwrap_or_default(),
    );
    // The transport's stand-in for `isFastModeAvailable()`
    // (`api.rs::is_fast_mode_available`): first party only.
    if !enabled || !org_entitled || client.provider() != ProviderKind::Anthropic {
        return None;
    }
    let fast_model = defaults.default_for_tier(ModelTier::Quality);
    if fast_model.trim().is_empty() {
        return None;
    }
    let model = crate::attribution::public_model_display_name(fast_model, false)
        .unwrap_or_else(|| fast_model.clone());
    let main_model = selected_model
        .map(str::to_owned)
        .unwrap_or_else(|| defaults.default_model());
    let supported = crate::api::model_supports_fast_mode(&main_model);
    if fast_mode && supported {
        return Some(FastModeNotice::On { model });
    }
    if client.fast_mode_cooldown_active() {
        return None;
    }
    Some(FastModeNotice::TurnOn { model })
}

fn default_model(
    options: &Options,
    providers: &ProviderCatalog,
    defaults: &ModelDefaults,
    paths: &SettingsPaths,
    client: &ApiClient,
) -> Result<String> {
    let current = providers.current();
    if let Some(model) = current
        .and_then(|entry| entry.model.as_deref())
        .map(str::trim)
        .filter(|model| !model.is_empty())
    {
        return defaults.resolve_profile_model(model, current);
    }
    // `getUserSpecifiedModelSetting()`'s settings leg: `settings.model` off the
    // MERGED chain (`model.ts:85-86`). `read_document` only ever sees the
    // canonical user file, so a `model` in `.claude/settings.json` was ignored
    // here even after `config::SettingsResolver` learned to read the chain —
    // and this function is what `reconcile_client` calls on EVERY run, so it
    // quietly overwrote the resolver's answer with a tier default. That is the
    // defect the project-precedence test pins: measured, a project-scoped
    // `{"model": "from-project"}` still sent `claude-sonnet-4-6`.
    let chain = config::load_settings_with_errors(
        paths,
        &settings_sources(options),
        &config::local_policy_sources(paths),
        None,
    )
    .settings;
    if let Some(model) = chain
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
    {
        return defaults.resolve_profile_model(model, current);
    }
    let file = options
        .settings
        .as_deref()
        .and_then(|settings| {
            if settings.trim_start().starts_with('{') {
                serde_json::from_str(settings).ok()
            } else {
                read_document(Path::new(settings)).ok()
            }
        })
        .or_else(|| {
            // NOT `read_document`: that is shape-blind, so a
            // `{"providers": 5, "model": "must-not-apply"}` would contribute the
            // sibling `model` here. `SettingsPaths::parse_settings_at` routes the
            // native config through the typed read, which refuses the WHOLE
            // document on damage — legacy's answer (`getConfig` returns
            // `createDefault()`, never the good half). This is the same accessor
            // the settings chain itself uses, so the two cannot disagree.
            (!options.bare)
                .then(|| {
                    paths
                        .parse_settings_at(&paths.native_config_file())
                        .settings
                })
                .flatten()
        });
    match file
        .as_ref()
        .and_then(|file: &Value| file.get("model")?.as_str())
    {
        Some(model) => defaults.resolve_profile_model(model, current),
        None => {
            let active = client.settings_snapshot();
            // Keep an already resolved session deployment for every provider.
            // An empty native route is not permission to select a shipped ID.
            if !active.model.trim().is_empty() {
                return defaults.resolve_profile_model(&active.model, current);
            }
            let configured = defaults.default_model();
            if !configured.trim().is_empty() {
                return Ok(configured);
            }
            let config =
                crate::model_tiers::AgentModelRoutes::catalog_settings(&chain, &active, providers);
            crate::model_tiers::AgentModelRoutes::from_settings(&config, &active)
                .without_parent(None, None, &active)
        }
    }
}

fn is_configured_deployment(profile: &ProviderCatalogEntry, model: &str) -> bool {
    profile
        .model
        .iter()
        .chain(&profile.saved_models)
        .any(|id| id.trim() == model.trim())
}

fn is_compat_deployment(profile: &ProviderCatalogEntry, model: &str) -> bool {
    let kind = profile
        .provider
        .unwrap_or_else(|| ProviderKind::from_format(profile.api_format));
    !kind.is_anthropic_messages() && is_configured_deployment(profile, model)
}

fn configured_provider_for_model(
    model: &str,
    providers: &ProviderCatalog,
    settings: &Value,
    defaults: &ModelDefaults,
) -> Option<String> {
    for tier in ModelTier::ALL {
        let value = &settings["modelSelection"][tier.as_str()];
        if let (Some(configured), Some(id)) = (
            value.get("model").and_then(Value::as_str),
            value.get("providerId").and_then(Value::as_str),
        ) {
            let suffix = strip_context(model).1;
            let configured_with_context =
                if !suffix.is_empty() && strip_context(configured).1.is_empty() {
                    format!("{configured}{suffix}")
                } else {
                    configured.to_owned()
                };
            if model_allowed(configured, settings, defaults) && configured_with_context == model {
                return Some(id.to_owned());
            }
        }
    }
    providers
        .current()
        .into_iter()
        .chain(&providers.providers)
        .find(|provider| {
            provider
                .model
                .as_deref()
                .is_some_and(|configured| configured.trim() == model)
                || provider
                    .saved_models
                    .iter()
                    .any(|saved| saved.trim() == model)
        })
        .map(|provider| provider.id.clone())
}

#[derive(Clone, Default)]
pub(crate) struct ModelEnvironment(BTreeMap<String, String>);

impl ModelEnvironment {
    pub(crate) fn read() -> Self {
        let names = [
            "ANTHROPIC_MODEL",
            "CODENESS_MODEL_FAST",
            "CODENESS_MODEL_BALANCE",
            "CODENESS_MODEL_QUALITY",
            // `getDefaultMainLoopModelSetting`'s ant branch and the ant-model
            // alias resolution both test `process.env.USER_TYPE === 'ant'`
            // (`model.ts:197`, `antModels.ts:35`), so the identity has to be
            // readable through the same env seam the defaults are built from —
            // otherwise the ladder could only be exercised by mutating the real
            // process environment.
            "USER_TYPE",
            "ANTHROPIC_CUSTOM_MODEL_OPTION",
            "ANTHROPIC_CUSTOM_MODEL_OPTION_NAME",
            "ANTHROPIC_CUSTOM_MODEL_OPTION_DESCRIPTION",
            "ANTHROPIC_DEFAULT_OPUS_MODEL",
            "ANTHROPIC_DEFAULT_SONNET_MODEL",
            "ANTHROPIC_DEFAULT_HAIKU_MODEL",
            "ANTHROPIC_DEFAULT_OPUS_MODEL_SUPPORTED_CAPABILITIES",
            "ANTHROPIC_DEFAULT_SONNET_MODEL_SUPPORTED_CAPABILITIES",
            "ANTHROPIC_DEFAULT_HAIKU_MODEL_SUPPORTED_CAPABILITIES",
            "CLAUDE_CODE_ALWAYS_ENABLE_EFFORT",
            "CLAUDE_CODE_DISABLE_1M_CONTEXT",
        ];
        Self(
            names
                .into_iter()
                .filter_map(|name| env::var(name).ok().map(|value| (name.to_owned(), value)))
                .collect(),
        )
    }
    fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
    }
    /// JS truthiness for a variable read as `if (process.env.X)`: present AND
    /// non-empty. Every legacy branch on one of these variables is written as a
    /// bare `if (process.env.X)` / `const x = process.env.X; if (x)`, never as a
    /// `x !== undefined` check, so an exported-but-empty variable must read as
    /// absent here too. `get` alone cannot express that.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn present(&self, name: &str) -> bool {
        self.get(name).is_some_and(|value| !value.is_empty())
    }
    fn truthy(&self, name: &str) -> bool {
        self.get(name).is_some_and(|value| {
            matches!(
                value.to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ModelDefaults {
    balance: String,
    quality: String,
    fast: String,
    settings: Value,
    /// Account facts choose a configured default tier, not a shipped model.
    /// Refined by [`Self::with_account`] when a stored record can answer it.
    tier: AccountTier,
}

/// Account facts retained for default-tier choice and migration eligibility.
/// They never choose a deployment ID or append context to configured targets.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct AccountTier {
    first_party: bool,
    ant: bool,
    subscription_type: Option<String>,
    rate_limit_tier: Option<String>,
    /// `isClaudeAISubscriber()` — needed only by
    /// `isOpus1mMergeEnabled`'s fail-closed guard for an OAuth session whose
    /// tier is unknown.
    claude_ai_session: bool,
    one_m_disabled: bool,
}

/// The account/policy facts the `src/migrations/` model migrators branch on.
///
/// A standalone value so a migration can be tested without a provider client.
/// Every predicate here is a direct port of a legacy helper:
///
/// | method | legacy |
/// |---|---|
/// | [`Self::first_party`] | `getAPIProvider() === 'firstParty'` |
/// | [`Self::is_pro`] | `isProSubscriber()` (`auth.ts:1683-1688`) |
/// | [`Self::is_max`] | `isMaxSubscriber()` (`auth.ts:1670-1681`) |
/// | [`Self::is_team_premium`] | `isTeamPremiumSubscriber()` (`auth.ts:1691-1696`) |
/// | [`Self::opus_1m_merge_enabled`] | `isOpus1mMergeEnabled()` (`model.ts:389-407`) |
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EligibilityFacts {
    pub first_party: bool,
    pub subscription_type: Option<String>,
    pub rate_limit_tier: Option<String>,
    pub claude_ai_session: bool,
    pub one_m_disabled: bool,
}

impl EligibilityFacts {
    pub fn first_party(&self) -> bool {
        self.first_party
    }

    pub fn is_pro(&self) -> bool {
        self.subscription_type.as_deref() == Some("pro")
    }

    pub fn is_max(&self) -> bool {
        self.subscription_type.as_deref() == Some("max")
    }

    pub fn is_team_premium(&self) -> bool {
        self.subscription_type.as_deref() == Some("team")
            && self.rate_limit_tier.as_deref() == Some("default_claude_max_5x")
    }

    /// `isOpus1mMergeEnabled()` (`model.ts:389-407`), in legacy's order.
    pub fn opus_1m_merge_enabled(&self) -> bool {
        if self.one_m_disabled || self.is_pro() || !self.first_party {
            return false;
        }
        // Fail closed for a subscriber whose tier is unknown (`:403-405`).
        if self.claude_ai_session && self.subscription_type.is_none() {
            return false;
        }
        true
    }
}

impl AccountTier {
    /// The eligibility facts the `src/migrations/` model migrators branch on,
    /// as a value a caller can build without a [`ModelRuntime`] (which needs a
    /// provider client).
    ///
    /// Legacy's migrators call `getAPIProvider()`, `isProSubscriber()`,
    /// `isMaxSubscriber()`, `isTeamPremiumSubscriber()` and
    /// `isOpus1mMergeEnabled()` directly; every one of them is a pure function
    /// of the facts in this struct, so the port takes the struct rather than
    /// reaching for the same global state.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn eligibility(&self) -> EligibilityFacts {
        EligibilityFacts {
            first_party: self.first_party,
            subscription_type: self.subscription_type.clone(),
            rate_limit_tier: self.rate_limit_tier.clone(),
            claude_ai_session: self.claude_ai_session,
            one_m_disabled: self.one_m_disabled,
        }
    }

    fn from_env(kind: ProviderKind, env: &ModelEnvironment) -> Self {
        Self {
            first_party: first_party(kind),
            ant: env.get("USER_TYPE") == Some("ant"),
            subscription_type: None,
            rate_limit_tier: None,
            claude_ai_session: false,
            one_m_disabled: env.truthy("CLAUDE_CODE_DISABLE_1M_CONTEXT"),
        }
    }

    /// Attach the account tier read from the stored credential. `None` for
    /// either field is legacy's `getSubscriptionType() === null`, which is an
    /// API-key/PAYG account and lands on Sonnet.
    fn with_account(
        mut self,
        subscription_type: Option<String>,
        rate_limit_tier: Option<String>,
        claude_ai_session: bool,
    ) -> Self {
        self.subscription_type = subscription_type;
        self.rate_limit_tier = rate_limit_tier;
        self.claude_ai_session = claude_ai_session;
        self
    }

    fn is_max(&self) -> bool {
        self.subscription_type.as_deref() == Some("max")
    }

    fn is_team_premium(&self) -> bool {
        self.subscription_type.as_deref() == Some("team")
            && self.rate_limit_tier.as_deref() == Some("default_claude_max_5x")
    }
}

/// `(subscriptionType, rateLimitTier)` off this CLI's own credential store.
///
/// `rust/auth.rs`'s `StoredOAuth` has no `subscriptionType` member and the login
/// path never writes one, so in practice this reads as `(None, None)` — which is
/// exactly legacy's answer for an API-key/PAYG account *and* for a subscriber
/// whose tier is unknown. The read still happens because the field is part of
/// the record format, `commands.rs` already consults it from the same file for
/// `/upgrade`, and a record that DOES carry it must get the tier it names.
pub(crate) fn stored_account_tier(config_dir: &Path) -> (Option<String>, Option<String>) {
    let Ok(value) = read_oauth_document(config_dir) else {
        return (None, None);
    };
    let record = value.get("account").unwrap_or(&value);
    let field = |name: &str| {
        record
            .get(name)
            .or_else(|| record.get(snake_case(name).as_str()))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    (field("subscriptionType"), field("rateLimitTier"))
}

fn snake_case(name: &str) -> String {
    let mut text = String::new();
    for character in name.chars() {
        if character.is_ascii_uppercase() && !text.is_empty() {
            text.push('_');
        }
        text.push(character.to_ascii_lowercase());
    }
    text
}

impl ModelDefaults {
    fn new(kind: ProviderKind, settings: &Value, env: &ModelEnvironment) -> Self {
        // A tier names only a deployment explicitly supplied by the operator.
        // The metadata catalog and modelOverrides cannot create a selection.
        let capability = |tier: ModelTier| {
            let tier_name = tier.as_str();
            env.get(&format!(
                "CODENESS_MODEL_{}",
                tier_name.to_ascii_uppercase()
            ))
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned)
            .or_else(|| {
                let entry = &settings["modelSelection"][tier_name];
                entry
                    .as_str()
                    .or_else(|| entry.get("model").and_then(Value::as_str))
                    .filter(|value| !value.trim().is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or_default()
        };
        Self {
            balance: capability(ModelTier::Balance),
            quality: capability(ModelTier::Quality),
            fast: capability(ModelTier::Fast),
            settings: settings.clone(),
            tier: AccountTier::from_env(kind, env),
        }
        .with_legacy_model_env(env, crate::model_tiers::legacy_model_migration_enabled())
    }

    /// Opt-in migration imports explicit legacy values into otherwise unbound
    /// tiers; neither missing variables nor modelOverrides invent deployments.
    fn with_legacy_model_env(mut self, env: &ModelEnvironment, enabled: bool) -> Self {
        if !enabled {
            return self;
        }
        for (target, variable) in [
            (&mut self.balance, "ANTHROPIC_DEFAULT_SONNET_MODEL"),
            (&mut self.quality, "ANTHROPIC_DEFAULT_OPUS_MODEL"),
            (&mut self.fast, "ANTHROPIC_DEFAULT_HAIKU_MODEL"),
        ] {
            if target.is_empty()
                && let Some(model) = env.get(variable).filter(|value| !value.trim().is_empty())
            {
                *target = model.to_owned();
            }
        }
        self
    }

    /// Attach the account tier. Separate from [`Self::new`] so the many
    /// unit-test call sites that only exercise alias resolution keep working
    /// against the environment-only tier, and so the one production call site
    /// that can read a credential says so explicitly.
    #[must_use]
    fn with_account(mut self, tier: AccountTier) -> Self {
        self.tier = tier;
        self
    }

    /// Account facts may choose a capability, never its deployment or context.
    /// The configured target is literal, even when it is also an alias name.
    fn default_model(&self) -> String {
        let tier = if self.tier.ant || self.tier.is_max() || self.tier.is_team_premium() {
            ModelTier::Quality
        } else {
            ModelTier::Balance
        };
        self.default_for_tier(tier).clone()
    }
    fn resolve_profile_model(
        &self,
        model: &str,
        profile: Option<&ProviderCatalogEntry>,
    ) -> Result<String> {
        if model.trim().is_empty() {
            bail!("model name must be nonempty");
        }
        let configured = profile.is_some_and(|entry| is_configured_deployment(entry, model))
            || ModelTier::ALL
                .into_iter()
                .any(|tier| self.default_for_tier(tier).as_str() == model);
        if configured {
            if profile.is_some_and(|entry| is_compat_deployment(entry, model))
                && !compat_deployment_allowed(model, &self.settings)
            {
                bail!("model is not available; your organization restricts model selection");
            }
            return Ok(model.trim().to_owned());
        }
        let resolved = self.resolve(model);
        if resolved.trim().is_empty() {
            bail!("No model configured for '{model}'. Configure a deployment for its model tier.");
        }
        Ok(resolved)
    }

    fn resolve(&self, model: &str) -> String {
        let (base, suffix) = crate::model_tiers::split_context_suffix(model);
        let target = match crate::model_tiers::model_alias(&self.settings, base) {
            Some(crate::model_tiers::ModelAliasTarget::Tier(tier)) => {
                self.default_for_tier(tier).clone()
            }
            Some(crate::model_tiers::ModelAliasTarget::Best) => return self.quality.clone(),
            Some(crate::model_tiers::ModelAliasTarget::Plan) => self.balance.clone(),
            Some(crate::model_tiers::ModelAliasTarget::Model { model, .. }) => model,
            None => return model.trim().to_owned(),
        };
        // Targets are deployment IDs, not further aliases. Preserve an explicit
        // context request, but never synthesize a context-only ID for an unbound tier.
        if target.trim().is_empty() {
            String::new()
        } else {
            crate::model_tiers::with_context(&target, suffix)
        }
    }

    fn default_for_tier(&self, tier: ModelTier) -> &String {
        match tier {
            ModelTier::Fast => &self.fast,
            ModelTier::Balance => &self.balance,
            ModelTier::Quality => &self.quality,
        }
    }
}

fn strip_context(model: &str) -> (&str, &str) {
    crate::model_tiers::split_context_suffix(model)
}

/// Legacy `isModelAlias` (`aliases.ts:14-18`): strip a trailing context marker,
/// lowercase, then consult the single compatibility table in `model_tiers`.
fn is_model_alias(model: &str, one_m_disabled: bool) -> bool {
    if one_m_disabled {
        crate::model_tiers::is_legacy_alias_literal(model)
    } else {
        crate::model_tiers::is_legacy_alias(strip_context(model.trim()).0)
    }
}

/// Legacy `APIProvider` (`src/utils/model/providers.ts:4`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ModelProvider {
    FirstParty,
    Bedrock,
    Vertex,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Foundry,
}

impl ModelProvider {
    /// `getAPIProvider()` (`providers.ts:6-14`) for the wire families this CLI
    /// can build.
    ///
    /// The three `CLAUDE_CODE_USE_*` environment flags are not consulted:
    /// provider identity here comes from the configured route, and a custom
    /// OpenAI-compatible endpoint is legacy's custom-base-URL path, where
    /// `getAPIProvider()` still answers `firstParty`. `Foundry` has no
    /// [`ProviderKind`] because this CLI has no Foundry transport; the column
    /// is carried for the table's sake and is only reachable through
    /// [`ModelProvider`] directly.
    pub(crate) fn from_kind(kind: ProviderKind) -> Self {
        match kind {
            ProviderKind::Bedrock => Self::Bedrock,
            ProviderKind::Vertex => Self::Vertex,
            ProviderKind::Anthropic
            | ProviderKind::OpenAiChat
            | ProviderKind::OpenAiResponses
            | ProviderKind::Gemini => Self::FirstParty,
        }
    }
}

/// Legacy `resolveOverriddenModel` (`modelStrings.ts:84-100`): a configured
/// `modelOverrides` value (typically a Bedrock ARN) resolves back to the
/// canonical first-party id it was keyed by. Anything unmatched is returned
/// unchanged, and a settings document without an override object is a no-op.
fn resolve_overridden_model<'a>(model: &'a str, settings: &'a Value) -> &'a str {
    settings["modelOverrides"]
        .as_object()
        .and_then(|overrides| {
            overrides
                .iter()
                .find(|(_, value)| value.as_str() == Some(model))
                .map(|(key, _)| key.as_str())
        })
        .unwrap_or(model)
}

/// Gateway deployment IDs are opaque: a case variant, version suffix, family
/// alias or modelOverrides entry does not authorize a different deployment.
pub(crate) fn compat_deployment_allowed(model: &str, settings: &Value) -> bool {
    settings
        .get("availableModels")
        .and_then(Value::as_array)
        .is_none_or(|entries| {
            entries
                .iter()
                .filter_map(Value::as_str)
                .any(|entry| entry == model)
        })
}

fn model_allowed(model: &str, settings: &Value, defaults: &ModelDefaults) -> bool {
    let resolve = |name: &str| defaults.resolve(name);
    let Some(allowlist) = settings.get("availableModels").and_then(Value::as_array) else {
        return true;
    };
    let reverse = resolve_overridden_model(model, settings);
    let normalized = strip_context(reverse).0.trim().to_ascii_lowercase();
    let entries = allowlist
        .iter()
        .filter_map(Value::as_str)
        .map(|entry| entry.trim().to_ascii_lowercase())
        .collect::<Vec<_>>();
    let family = |entry: &str| crate::model_tiers::is_legacy_family_literal(entry);
    let narrowed = |name: &str| {
        entries.iter().any(|entry| {
            !family(entry)
                && entry.find(name).is_some_and(|index| {
                    entry
                        .as_bytes()
                        .get(index + name.len())
                        .is_none_or(|byte| *byte == b'-')
                })
        })
    };
    let resolved = strip_context(&resolve(&normalized)).0.to_ascii_lowercase();
    if entries
        .iter()
        .any(|entry| entry == &normalized && (!family(entry) || !narrowed(entry)))
    {
        return true;
    }
    for entry in &entries {
        if family(&entry) {
            if !narrowed(entry)
                && (normalized.contains(entry.as_str()) || resolved.contains(entry.as_str()))
            {
                return true;
            }
        } else {
            let resolved_entry = resolve(entry).to_ascii_lowercase();
            if resolved_entry == resolved
                || prefix_matches(&resolved, &entry)
                || (!entry.starts_with("claude-")
                    && prefix_matches(&resolved, &format!("claude-{entry}")))
            {
                return true;
            }
        }
    }
    false
}

fn prefix_matches(model: &str, prefix: &str) -> bool {
    model
        .strip_prefix(prefix)
        .is_some_and(|remaining| remaining.is_empty() || remaining.starts_with('-'))
}

/// The `getModelStrings()` keys `get3PFallbackSuggestion`
/// (`validateModel.ts:155-170`) reads, with the provider spellings from
/// `ALL_MODEL_CONFIGS` (`configs.ts:37-70`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FallbackModelString {
    Opus41,
    Sonnet45,
    Sonnet40,
}

impl FallbackModelString {
    /// `ALL_MODEL_CONFIGS[key].firstParty` — the key `modelOverrides` is
    /// written against (`modelStrings.ts:63-76`).
    fn first_party(self) -> &'static str {
        match self {
            Self::Opus41 => "claude-opus-4-1-20250805",
            Self::Sonnet45 => "claude-sonnet-4-5-20250929",
            Self::Sonnet40 => "claude-sonnet-4-20250514",
        }
    }

    fn provider_string(self, provider: ModelProvider) -> &'static str {
        match (self, provider) {
            (Self::Opus41, ModelProvider::FirstParty) => "claude-opus-4-1-20250805",
            (Self::Opus41, ModelProvider::Bedrock) => "us.anthropic.claude-opus-4-1-20250805-v1:0",
            (Self::Opus41, ModelProvider::Vertex) => "claude-opus-4-1@20250805",
            (Self::Opus41, ModelProvider::Foundry) => "claude-opus-4-1",
            (Self::Sonnet45, ModelProvider::FirstParty) => "claude-sonnet-4-5-20250929",
            (Self::Sonnet45, ModelProvider::Bedrock) => {
                "us.anthropic.claude-sonnet-4-5-20250929-v1:0"
            }
            (Self::Sonnet45, ModelProvider::Vertex) => "claude-sonnet-4-5@20250929",
            (Self::Sonnet45, ModelProvider::Foundry) => "claude-sonnet-4-5",
            (Self::Sonnet40, ModelProvider::FirstParty) => "claude-sonnet-4-20250514",
            (Self::Sonnet40, ModelProvider::Bedrock) => {
                "us.anthropic.claude-sonnet-4-20250514-v1:0"
            }
            (Self::Sonnet40, ModelProvider::Vertex) => "claude-sonnet-4@20250514",
            (Self::Sonnet40, ModelProvider::Foundry) => "claude-sonnet-4",
        }
    }
}

/// `applyModelOverrides` (`modelStrings.ts:63-76`) for one fallback key: a
/// non-empty `modelOverrides[canonical]` wins over the built-in spelling.
fn fallback_model_string(
    key: FallbackModelString,
    provider: ModelProvider,
    settings: &Value,
) -> String {
    settings["modelOverrides"]
        .get(key.first_party())
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| key.provider_string(provider).to_owned())
}

/// `get3PFallbackSuggestion` (`validateModel.ts:155-170`), including its
/// firstParty refusal and the family order of its substring tests.
fn fallback_suggestion(model: &str, provider: ModelProvider, settings: &Value) -> Option<String> {
    if provider == ModelProvider::FirstParty {
        return None;
    }
    let lower = model.to_ascii_lowercase();
    let key = if lower.contains("opus-4-6") || lower.contains("opus_4_6") {
        FallbackModelString::Opus41
    } else if lower.contains("sonnet-4-6") || lower.contains("sonnet_4_6") {
        FallbackModelString::Sonnet45
    } else if lower.contains("sonnet-4-5") || lower.contains("sonnet_4_5") {
        FallbackModelString::Sonnet40
    } else {
        return None;
    };
    Some(fallback_model_string(key, provider, settings))
}

/// The failure classes `handleValidationError` (`validateModel.ts:95-149`)
/// distinguishes. The transport classifies its own error; the enum carries the
/// class so the print-ready text stays in one place.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) enum ModelProbeError {
    /// `NotFoundError` (HTTP 404) — legacy offers a 3P fallback (`:100-107`).
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    NotFound,
    Authentication,
    Connection,
    /// An error body of `{type: 'not_found_error'}` mentioning `model:`
    /// (`:126-137`), which legacy reports without a suggestion.
    ModelMissing,
    /// Any other API error, carrying `error.message` (`:139-141`).
    Api(String),
    /// Anything else, carrying the message (`:143-148`).
    Unknown(String),
}

impl ModelProbeError {
    /// Legacy text (`validateModel.ts:95-148`), unprompted and print-ready.
    #[allow(dead_code)] // seam: the caller that probes supplies the class
    pub(crate) fn text(&self, model: &str, provider: ModelProvider, settings: &Value) -> String {
        match self {
            Self::NotFound => {
                let suggestion = fallback_suggestion(model, provider, settings)
                    .map(|fallback| format!(". Try '{fallback}' instead"))
                    .unwrap_or_default();
                format!("Model '{model}' not found{suggestion}")
            }
            Self::Authentication => {
                "Authentication failed. Please check your API credentials.".to_owned()
            }
            Self::Connection => "Network error. Please check your internet connection.".to_owned(),
            Self::ModelMissing => format!("Model '{model}' not found"),
            Self::Api(message) => format!("API error: {message}"),
            Self::Unknown(message) => format!("Unable to validate model: {message}"),
        }
    }
}

/// The offline verdict of legacy `validateModel` (`validateModel.ts:22-93`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ModelValidation {
    /// Accepted before any request (`:41-63`).
    Valid,
    /// Rejected before any request; this is legacy's exact text (`:28-39`).
    Invalid(String),
    /// No local answer: legacy would issue its one-token probe (`:66-92`).
    /// The probe itself is not ported (`sideQuery` with
    /// `querySource: 'model_validation'`), so the caller must report this as
    /// unverified rather than as valid.
    NeedsProbe,
}

/// Legacy `validateModel` (`validateModel.ts:22-93`) without the network probe.
///
/// `custom_base_url` is `readCurrentCustomApiProvider()?.baseURL !== ''`
/// (`:26`, `:52-58`); `probe_cache_hit` is `validModelCache.has(model)`
/// (`:17`, `:60-63`). The branch order is legacy's.
pub(crate) fn validate_model_locally(
    model: &str,
    settings: &Value,
    kind: ProviderKind,
    env: &ModelEnvironment,
    custom_base_url: bool,
    probe_cache_hit: bool,
) -> ModelValidation {
    let normalized = model.trim();
    if normalized.is_empty() {
        return ModelValidation::Invalid("Model name cannot be empty".to_owned());
    }
    let defaults = ModelDefaults::new(kind, settings, env);
    if !model_allowed(normalized, settings, &defaults) {
        return ModelValidation::Invalid(format!(
            "Model '{normalized}' is not in the list of available models"
        ));
    }
    if crate::model_tiers::configured_alias(settings, normalized).is_some()
        || is_model_alias(normalized, env.truthy("CLAUDE_CODE_DISABLE_1M_CONTEXT"))
    {
        return ModelValidation::Valid;
    }
    if env.get("ANTHROPIC_CUSTOM_MODEL_OPTION") == Some(normalized) {
        return ModelValidation::Valid;
    }
    if custom_base_url || probe_cache_hit {
        return ModelValidation::Valid;
    }
    ModelValidation::NeedsProbe
}

/// `DEPRECATED_MODELS` (`deprecation.ts:33-61`), in the object's insertion
/// order — legacy returns the FIRST substring match (`:70-80`), so order is
/// observable when one id contains two keys.
struct DeprecatedModel {
    /// Substring matched case-insensitively against the model id (`:67-72`).
    key: &'static str,
    /// `modelName` as written in the warning (`:35`, `:100`).
    model_name: &'static str,
    first_party: Option<&'static str>,
    bedrock: Option<&'static str>,
    vertex: Option<&'static str>,
    foundry: Option<&'static str>,
}

impl DeprecatedModel {
    fn retirement_date(&self, provider: ModelProvider) -> Option<&'static str> {
        match provider {
            ModelProvider::FirstParty => self.first_party,
            ModelProvider::Bedrock => self.bedrock,
            ModelProvider::Vertex => self.vertex,
            ModelProvider::Foundry => self.foundry,
        }
    }
}

const DEPRECATED_MODELS: &[DeprecatedModel] = &[
    DeprecatedModel {
        key: "claude-3-opus",
        model_name: "Claude 3 Opus",
        first_party: Some("January 5, 2026"),
        bedrock: Some("January 15, 2026"),
        vertex: Some("January 5, 2026"),
        foundry: Some("January 5, 2026"),
    },
    DeprecatedModel {
        key: "claude-3-7-sonnet",
        model_name: "Claude 3.7 Sonnet",
        first_party: Some("February 19, 2026"),
        bedrock: Some("April 28, 2026"),
        vertex: Some("May 11, 2026"),
        foundry: Some("February 19, 2026"),
    },
    DeprecatedModel {
        key: "claude-3-5-haiku",
        model_name: "Claude 3.5 Haiku",
        first_party: Some("February 19, 2026"),
        bedrock: None,
        vertex: None,
        foundry: None,
    },
];

/// `getModelDeprecationWarning` (`deprecation.ts:88-101`): `None` for a missing
/// model, a non-matching id, or a provider with no retirement date.
pub(crate) fn model_deprecation_warning(
    model: Option<&str>,
    provider: ModelProvider,
) -> Option<String> {
    let model = model?;
    let lower = model.to_ascii_lowercase();
    for entry in DEPRECATED_MODELS {
        let Some(date) = entry.retirement_date(provider) else {
            continue;
        };
        if lower.contains(entry.key) {
            return Some(format!(
                "⚠ {} will be retired on {date}. Consider switching to a newer model.",
                entry.model_name
            ));
        }
    }
    None
}

/// [`model_deprecation_warning`] against the provider family of this CLI's
/// client (`ModelProvider::from_kind`).
pub(crate) fn deprecation_warning_for_kind(
    model: Option<&str>,
    kind: ProviderKind,
) -> Option<String> {
    model_deprecation_warning(model, ModelProvider::from_kind(kind))
}

fn first_party(kind: ProviderKind) -> bool {
    !matches!(kind, ProviderKind::Bedrock | ProviderKind::Vertex)
}
fn internal_user() -> bool {
    env::var("USER_TYPE").as_deref() == Ok("ant")
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn capability_override(
    model: &str,
    capability: &str,
    kind: ProviderKind,
    env: &ModelEnvironment,
) -> Option<bool> {
    if first_party(kind) {
        return None;
    }
    for tier in ["OPUS", "SONNET", "HAIKU"] {
        let pinned = env.get(&format!("ANTHROPIC_DEFAULT_{tier}_MODEL"));
        let capabilities = env.get(&format!(
            "ANTHROPIC_DEFAULT_{tier}_MODEL_SUPPORTED_CAPABILITIES"
        ));
        if let (Some(pinned), Some(capabilities)) = (pinned, capabilities) {
            if model.eq_ignore_ascii_case(pinned) {
                return Some(
                    capabilities
                        .split(',')
                        .any(|value| value.trim().eq_ignore_ascii_case(capability)),
                );
            }
        }
    }
    None
}

fn effort_caps(
    model: &str,
    kind: ProviderKind,
    base_url: &str,
    _defaults: &ModelDefaults,
    _env: &ModelEnvironment,
) -> ModelEffort {
    let supported = model_supports_effort_for_provider(model, kind);
    ModelEffort {
        supported,
        // Offer Max when it selects a distinct level above High on this route.
        supports_max: supported && max_effort_reaches_the_wire(model, kind, base_url),
        supports_xhigh: supported && max_effort_reaches_the_wire(model, kind, base_url),
        supports_none: supported
            && matches!(
                kind,
                ProviderKind::OpenAiChat | ProviderKind::OpenAiResponses | ProviderKind::Gemini
            ),
        // Subscriber/ant defaults require account/experiment state not represented
        // by Settings. API-key/PAYG uses the source's undefined/high fallback.
        default: EffortLevel::High,
    }
}

// `effortLevel: "none"` invalidates the entire legacy settings document.
// Keep this Rust-only level distinct from both auto and the global thinking switch.
const EFFORT_DISABLED: &str = "codenessEffortDisabled";
const EFFORT_ENV: &str = "CLAUDE_CODE_EFFORT_LEVEL";

fn configured_effort(
    paths: &SettingsPaths,
    sources: &[config::SettingSource],
    policy: &PolicySources,
    merged: &Value,
) -> Option<Value> {
    fn level(settings: &Value) -> Option<Value> {
        settings.get("effortLevel").cloned().or_else(|| {
            (settings.get(EFFORT_DISABLED).and_then(Value::as_bool) == Some(true))
                .then(|| json!("none"))
        })
    }

    let value = if merged.get("effortLevel").is_some()
        && merged.get(EFFORT_DISABLED).and_then(Value::as_bool) == Some(true)
    {
        // The two keys may come from different layers. Resolve the winning
        // source (and, within the user source, the winning file) before decoding.
        sources.iter().rev().find_map(|&source| {
            if source == config::SettingSource::User {
                paths
                    .files_for_source(source)
                    .into_iter()
                    .rev()
                    .find_map(|file| level(&paths.parse_settings_at(&file).settings?))
            } else {
                let settings = config::settings_for_source(paths, source, policy)?;
                level(&settings)
            }
        })
    } else {
        level(merged)
    }?;
    match value.as_str()? {
        "none" | "low" | "medium" | "high" | "xhigh" | "max" => Some(value),
        _ => None,
    }
}

fn store_effort_level(user: &mut serde_json::Map<String, Value>, level: Option<&str>) -> bool {
    match level {
        Some("none") => {
            user.remove("effortLevel");
            user.insert(EFFORT_DISABLED.to_owned(), Value::Bool(true));
        }
        Some(level @ ("low" | "medium" | "high" | "xhigh" | "max")) => {
            user.remove(EFFORT_DISABLED);
            user.insert("effortLevel".to_owned(), json!(level));
        }
        None => {
            user.remove("effortLevel");
            user.remove(EFFORT_DISABLED);
        }
        _ => return false,
    }
    true
}

fn update_model_selection_settings(
    paths: &SettingsPaths,
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<(Value, Value)> {
    let mut before = None;
    let mut after = None;
    config::edit_settings_for_source(paths, config::SettingSource::User, |current| {
        let original = current.clone();
        let object = current
            .as_object_mut()
            .context("user settings must be a JSON object")?;
        match model {
            Some(model) => {
                object.insert("model".to_owned(), json!(model));
            }
            None => {
                object.remove("model");
            }
        }
        if let Some(level) = effort {
            store_effort_level(object, Some(level));
        }
        before = Some(original);
        after = Some(current.clone());
        Ok(())
    })?;
    Ok((
        before.context("model settings edit did not run")?,
        after.context("model settings edit did not run")?,
    ))
}

fn rollback_model_selection_settings(
    paths: &SettingsPaths,
    before: &Value,
    after: &Value,
) -> Result<()> {
    let before = before
        .as_object()
        .context("original user settings must be a JSON object")?;
    let after = after
        .as_object()
        .context("updated user settings must be a JSON object")?;
    config::edit_settings_for_source(paths, config::SettingSource::User, |current| {
        let current = current
            .as_object_mut()
            .context("user settings must be a JSON object")?;
        for key in ["model", "effortLevel", EFFORT_DISABLED] {
            if before.get(key) != after.get(key) && current.get(key) == after.get(key) {
                if let Some(value) = before.get(key) {
                    current.insert(key.to_owned(), value.clone());
                } else {
                    current.remove(key);
                }
            }
        }
        Ok(())
    })
}

fn update_user_effort_setting(paths: &SettingsPaths, level: Option<&str>) -> Result<bool> {
    let mut persist = false;
    config::edit_settings_for_source(paths, config::SettingSource::User, |current| {
        let object = current
            .as_object_mut()
            .context("user settings must be a JSON object")?;
        persist = store_effort_level(object, level);
        Ok(())
    })?;
    Ok(persist)
}

/// Parse an effort value exactly like legacy's `parseEffortValue`
/// (`src/utils/effort.ts:85`): a named level wins, otherwise JavaScript
/// `parseInt(value, 10)` takes the leading decimal digits. The previous strict
/// `str::parse::<i64>()` silently treated values the CLI and
/// `CLAUDE_CODE_EFFORT_LEVEL` accept (`"12abc"`, `" 3 "`, `"0x10"`) as unset.
fn parse_effort(value: &str) -> Option<Value> {
    crate::skills::parse_effort_value(value).map(|effort| match effort {
        crate::skills::SkillEffort::Level(level) => json!(level.as_str()),
        crate::skills::SkillEffort::Numeric(number) => json!(number),
    })
}

/// Resolve the app-level effort preference at startup: an explicit CLI value
/// wins, otherwise the configured `effortLevel`, otherwise the deprecated
/// `--thinking enabled` implication. An absent `options.effort` inherits
/// settings; an explicit `auto` parses to `None` and masks them.
fn app_effort_from_sources(
    options: &Options,
    paths: &SettingsPaths,
    sources: &[config::SettingSource],
    policy: &PolicySources,
    merged: &Value,
) -> (Option<Value>, EffortSelectionSource) {
    use EffortSelectionSource::{Cli, Fallback};
    if let Some(level) = options.effort.as_deref() {
        (parse_effort(level), Cli)
    } else if let Some(value) = configured_effort(paths, sources, policy, merged) {
        (Some(value), Fallback("settings"))
    } else if options.thinking.as_deref() == Some("enabled") {
        (Some(json!("high")), Fallback("thinking"))
    } else {
        (None, Fallback("provider_default"))
    }
}

/// Read the winning policy document directly. The merged environment also
/// includes ordinary settings and loses provenance. Match startup's Windows
/// case folding, value conversion and host filters.
fn managed_effort_from_sources(paths: &SettingsPaths, policy: &PolicySources) -> Option<EffortEnv> {
    let settings = config::settings_for_source(paths, config::SettingSource::Policy, policy)?;
    config::SettingsEnvFilters::from_lookup(|name| env::var(name).ok())
        .apply(&settings)
        .get(EFFORT_ENV)
        .and_then(|value| EffortEnv::parse(value))
}

fn effort_text(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::to_owned)
        .or_else(|| value.as_i64().map(|n| n.to_string()))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum EffortEnv {
    Auto,
    Level(String),
}

impl EffortEnv {
    // None inherits the session preference; Auto explicitly masks it.
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        if raw.eq_ignore_ascii_case("auto") || raw.eq_ignore_ascii_case("unset") {
            Some(Self::Auto)
        } else {
            parse_effort(raw)
                .as_ref()
                .and_then(effort_text)
                .map(Self::Level)
        }
    }

    pub(crate) fn from_env() -> Option<Self> {
        std::env::var(EFFORT_ENV)
            .ok()
            .as_deref()
            .and_then(Self::parse)
    }

    pub(crate) fn label(&self) -> &str {
        match self {
            Self::Auto => "auto",
            Self::Level(level) => level,
        }
    }

    fn level(&self) -> Option<String> {
        match self {
            Self::Auto => None,
            Self::Level(level) => Some(level.clone()),
        }
    }
}

fn read_original(path: &Path) -> Result<Option<Vec<u8>>> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("could not read settings {}", path.display()));
        }
    };
    let metadata = file
        .metadata()
        .with_context(|| format!("could not read settings {}", path.display()))?;
    if !metadata.is_file() {
        bail!("settings path is not a regular file: {}", path.display());
    }
    read_original_from_reader(file, metadata.len(), config::MAX_PUBLIC_CONFIG_BYTES, path).map(Some)
}

fn read_original_from_reader(
    mut reader: impl Read,
    metadata_len: u64,
    max_bytes: u64,
    path: &Path,
) -> Result<Vec<u8>> {
    if metadata_len > max_bytes {
        bail!(
            "settings {} exceeds the {max_bytes}-byte size limit",
            path.display()
        );
    }
    let capacity = usize::try_from(metadata_len).unwrap_or(0);
    let mut contents = Vec::with_capacity(capacity);
    reader
        .by_ref()
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut contents)
        .with_context(|| format!("could not read settings {}", path.display()))?;
    if contents.len() as u64 > max_bytes {
        bail!(
            "settings {} grew beyond the {max_bytes}-byte size limit while reading",
            path.display()
        );
    }
    Ok(contents)
}
/// A settings document read for a model-picker effect.
///
/// Mirrors `parseSettingsFile` (`src/utils/settings/settings.ts:201-231`), which
/// is the ONLY reader legacy's picker consults: a missing file, an empty file, a
/// BOM-prefixed file, and a file `JSON.parse` rejects ALL reach the caller as a
/// document — `{}` for the benign cases, and for a parse failure the schema's
/// own refusal (`settings: null` plus an `Invalid or malformed JSON` issue) which
/// contributes no settings but is NOT a thrown error.
///
/// This used to be a plain `serde_json::from_str` on read, so a corrupt
/// `~/.codeness/settings.json` aborted the whole run with
/// `invalid settings JSON <path>: key must be a string` — exit 1, no request, on
/// a file legacy quietly ignores and reports through its settings-error
/// surfaces. Measured on the shipped binary (`.tmp-cfg-r80/probe2.exe`, a
/// loopback provider, `settings.json` = `{oops`): today's port exits 1 before the
/// wire; legacy reaches the provider with its default model.
///
/// Damage therefore decays to `{}` here rather than propagating: the picker is a
/// display/selection layer, and the *reporting* of the refusal belongs to the
/// settings-error surfaces that already do it (`report_settings_errors`, reached
/// from `permissions` and `doctor --details`), not to a hard failure in the
/// model path.
fn read_document(path: &Path) -> Result<Value> {
    parse_document(read_original(path)?.as_deref())
}

fn parse_document(contents: Option<&[u8]>) -> Result<Value> {
    let Some(contents) = contents else {
        return Ok(json!({}));
    };
    let text = std::str::from_utf8(contents)?.trim_start_matches('\u{feff}');
    if text.trim().is_empty() {
        return Ok(json!({}));
    }
    Ok(serde_json::from_str(text).unwrap_or_else(|_| json!({})))
}
#[cfg(test)]
fn write_document(path: &Path, value: &Value) -> Result<()> {
    let parent = path.parent().context("settings file has no parent")?;
    fs::create_dir_all(parent)?;
    crate::fs_atomic::write_atomic(
        path,
        &serde_json::to_vec_pretty(value)?,
        &crate::fs_atomic::WriteOptions::default(),
    )?;
    Ok(())
}

#[cfg(test)]
mod settings_transaction_tests {
    use super::*;

    fn paths(root: &Path) -> SettingsPaths {
        SettingsPaths::from_parts(root, root, root, root.join("managed"))
    }

    #[test]
    fn model_and_effort_updates_preserve_the_latest_other_settings() {
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        let user_path = paths.user_settings_file();
        write_document(
            &user_path,
            &json!({
                "model": "existing-model",
                "effortLevel": "low",
                "custom": {"revision": 2}
            }),
        )
        .unwrap();

        let (before, after) =
            update_model_selection_settings(&paths, Some("selected-model"), None).unwrap();
        assert_eq!(before["model"], "existing-model");
        assert_eq!(after["model"], "selected-model");
        assert_eq!(after["custom"], json!({"revision": 2}));
        assert!(update_user_effort_setting(&paths, Some("medium")).unwrap());

        let saved = read_document(&user_path).unwrap();
        assert_eq!(saved["model"], "selected-model");
        assert_eq!(saved["effortLevel"], "medium");
        assert_eq!(saved["custom"], json!({"revision": 2}));
    }

    #[test]
    fn model_and_effort_updates_reject_malformed_json_without_replacing_it() {
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        let user_path = paths.user_settings_file();
        fs::create_dir_all(user_path.parent().unwrap()).unwrap();
        fs::write(&user_path, b"{broken").unwrap();

        assert!(update_model_selection_settings(&paths, Some("model"), None).is_err());
        assert!(update_user_effort_setting(&paths, Some("high")).is_err());
        assert_eq!(fs::read(user_path).unwrap(), b"{broken");
    }

    #[test]
    fn provider_rollback_only_restores_unchanged_selection_fields() {
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        let user_path = paths.user_settings_file();
        write_document(
            &user_path,
            &json!({
                "model": "old-model",
                "effortLevel": "low",
                "custom": {"revision": 1}
            }),
        )
        .unwrap();
        let (before, after) =
            update_model_selection_settings(&paths, Some("selected-model"), Some("medium"))
                .unwrap();

        write_document(
            &user_path,
            &json!({
                "model": "selected-model",
                "effortLevel": "high",
                "custom": {"revision": 2}
            }),
        )
        .unwrap();
        rollback_model_selection_settings(&paths, &before, &after).unwrap();

        let saved = read_document(&user_path).unwrap();
        assert_eq!(saved["model"], "old-model");
        assert_eq!(saved["effortLevel"], "high");
        assert_eq!(saved["custom"], json!({"revision": 2}));
    }
}

#[cfg(test)]
mod bounded_settings_original_tests {
    use super::{config, read_original, read_original_from_reader};
    use std::io::{self, Cursor, Read};
    use std::path::Path;

    struct CountingReader {
        remaining: usize,
        bytes_read: usize,
    }

    impl Read for CountingReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let count = self.remaining.min(buffer.len());
            buffer[..count].fill(b'x');
            self.remaining -= count;
            self.bytes_read += count;
            Ok(count)
        }
    }

    #[test]
    fn settings_reader_accepts_exact_limit_and_rejects_one_byte_over() {
        let exact =
            read_original_from_reader(Cursor::new(b"four"), 4, 4, Path::new("settings.json"))
                .unwrap();
        assert_eq!(exact, b"four");

        let error =
            read_original_from_reader(Cursor::new(b"large"), 4, 4, Path::new("settings.json"))
                .expect_err("a read growing past its metadata length must be rejected");
        assert!(error.to_string().contains("size limit"));
    }

    #[test]
    fn oversized_settings_metadata_is_rejected_without_reading() {
        struct NoRead;
        impl Read for NoRead {
            fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
                panic!("oversized metadata must reject before reading");
            }
        }

        let error = read_original_from_reader(NoRead, 5, 4, Path::new("settings.json"))
            .expect_err("metadata beyond the cap must be rejected");
        assert!(error.to_string().contains("size limit"));
    }

    #[test]
    fn settings_reader_stops_at_one_growth_sentinel_byte() {
        let mut reader = CountingReader {
            remaining: 128,
            bytes_read: 0,
        };
        assert!(
            read_original_from_reader(&mut reader, 1, 32, Path::new("settings.json"),).is_err()
        );
        assert_eq!(reader.bytes_read, 33);
    }

    #[test]
    fn settings_path_preserves_missing_fallback_and_rejects_sparse_oversize() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing-settings.json");
        assert!(read_original(&missing).unwrap().is_none());

        let oversized = directory.path().join("oversized-settings.json");
        let file = std::fs::File::create(&oversized).unwrap();
        file.set_len(config::MAX_PUBLIC_CONFIG_BYTES + 1).unwrap();
        let error = read_original(&oversized).expect_err("oversized settings must be rejected");
        assert!(format!("{error:#}").contains("size limit"));
        assert_eq!(
            std::fs::metadata(oversized).unwrap().len(),
            config::MAX_PUBLIC_CONFIG_BYTES + 1
        );
    }
}

#[cfg(test)]
mod effort_precedence_tests {
    use super::*;
    use crate::env_guard::EnvGuard;

    #[test]
    fn single_file_effort_targets_only_default_or_inherited_high_levels() {
        let _guard = EnvGuard::remove("CLAUDE_CODE_DISABLE_THINKING");
        let apply = |level, source| single_file_effort(level, source, Some("adaptive"), None);
        assert_eq!(apply(None, "provider_default"), Some("medium"));
        for level in ["high", "xhigh", "max"] {
            assert_eq!(apply(Some(level), "resume"), Some("medium"));
        }
        for level in [None, Some("none"), Some("low"), Some("medium"), Some("8")] {
            assert_eq!(apply(level, "resume"), None);
        }
        for source in [
            "cli",
            "session",
            "managed_env",
            "env",
            "settings",
            "agent",
            "thinking",
        ] {
            assert_eq!(apply(Some("max"), source), None, "{source}");
            assert_eq!(apply(None, source), None, "{source} auto");
        }
    }

    #[test]
    fn single_file_effort_respects_thinking_controls() {
        let apply = |mode, budget| single_file_effort(Some("max"), "resume", mode, budget);
        {
            let _guard = EnvGuard::remove("CLAUDE_CODE_DISABLE_THINKING");
            assert_eq!(apply(None, None), Some("medium"));
            assert_eq!(apply(Some("disabled"), None), None);
            assert_eq!(apply(Some("enabled"), None), None);
            assert_eq!(apply(Some("adaptive"), Some(4096)), None);
            assert_eq!(apply(None, Some(0)), None);
        }
        let _guard = EnvGuard::set("CLAUDE_CODE_DISABLE_THINKING", "1");
        assert_eq!(apply(Some("adaptive"), None), None);
    }

    fn runtime(paths: &SettingsPaths, options: &Options, policy: &PolicySources) -> ModelRuntime {
        let settings = Settings {
            api_format: config::ApiFormat::Openai,
            provider: Some(ProviderKind::OpenAiChat),
            base_url: "http://127.0.0.1:1/v1".into(),
            model: options.model.clone().unwrap_or_default(),
            max_tokens: None,
            api_key: String::new(),
            bearer_auth: false,
            headers: BTreeMap::new(),
            config_dir: paths.codeness_home.clone(),
            state_dir: paths.codeness_home.clone(),
            data_dir: paths.codeness_home.clone(),
        };
        let catalog = ProviderCatalog {
            backend: config::ProviderCatalogBackend::Native,
            current_provider_id: None,
            providers: Vec::new(),
        };
        ModelRuntime::with_catalog_and_policy(options, &settings, paths.clone(), catalog, policy)
            .unwrap()
    }

    fn paths(root: &Path) -> SettingsPaths {
        SettingsPaths::from_parts(root, root, root, root.join("managed"))
    }

    #[test]
    fn explicit_sources_respect_workspace_trust_for_model_and_effort() {
        use config::SettingSource::{Local, Project, User};

        let _guard = crate::env_guard::lock_test_env();
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        for (source, model, effort) in [
            (User, "user-model", "low"),
            (Project, "project-model", "medium"),
            (Local, "local-model", "high"),
        ] {
            write_document(
                &paths.settings_file_for(source).unwrap(),
                &json!({"model": model, "effortLevel": effort}),
            )
            .unwrap();
        }
        let options = <Options as clap::Parser>::try_parse_from([
            "codeness",
            "--setting-sources=user,project,local",
        ])
        .unwrap();
        let policy = PolicySources::default();
        for (allowed, model, effort) in [
            (&[User][..], "user-model", "low"),
            (&[User, Project], "project-model", "medium"),
            (&[User, Project, Local], "local-model", "high"),
        ] {
            let sources = settings_sources_with_allowed(&options, allowed);
            let merged =
                config::load_settings_with_errors(&paths, &sources, &policy, None).settings;
            assert_eq!(merged["model"], model);
            assert_eq!(
                configured_effort(&paths, &sources, &policy, &merged),
                Some(json!(effort))
            );
        }
    }

    #[test]
    fn source_filter_preserves_order_and_mandatory_layers() {
        use config::SettingSource::{Flag, Local, Policy, Project, User};

        let mut options = <Options as clap::Parser>::try_parse_from(["codeness"]).unwrap();
        let allowed = [User, Flag, Policy];
        assert_eq!(settings_sources_with_allowed(&options, &allowed), allowed);
        options.setting_sources = Some("local,project,local".into());
        assert_eq!(
            settings_sources_with_allowed(&options, &allowed),
            [Policy, Flag]
        );
        let all = config::SettingSource::ALL;
        assert_eq!(
            settings_sources_with_allowed(&options, &all),
            [Local, Project, Policy, Flag]
        );
        options.bare = true;
        assert_eq!(
            settings_sources_with_allowed(&options, &all),
            [Policy, Flag]
        );
    }

    #[test]
    fn clear_restores_cli_or_current_settings_after_resume_and_provider_change() {
        let _guard = EnvGuard::remove(EFFORT_ENV);
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        let policy = PolicySources::default();
        for (cli, expected) in [
            (None, Some("medium")),
            (Some("high"), Some("high")),
            (Some("auto"), None),
        ] {
            let mut options =
                <Options as clap::Parser>::try_parse_from(["codeness", "--setting-sources=user"])
                    .unwrap();
            options.effort = cli.map(str::to_owned);
            let mut models = runtime(&paths, &options, &policy);
            models
                .set_effort_level(&mut options, Some("medium"))
                .unwrap();
            models.apply_session_effort(&mut options, Some("max"));
            models.effort_source = EffortSelectionSource::Fallback("resume");
            models.replace_for_provider(&options, runtime(&paths, &options, &policy));
            models.reset_session_effort(&mut options);
            assert_eq!(options.effort.as_deref(), cli);
            assert_eq!(models.request_effort().as_deref(), expected);
            models.managed_effort = Some(EffortEnv::Level("low".into()));
            models.apply_session_effort(&mut options, Some("max"));
            models.reset_session_effort(&mut options);
            assert_eq!(models.request_effort().as_deref(), Some("low"));
        }
    }

    #[test]
    fn explicit_effort_including_auto_and_none_wins_over_ordinary_environment() {
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        write_document(
            &paths.user_settings_file(),
            &json!({"effortLevel":"medium"}),
        )
        .unwrap();
        for env in ["low", "auto", "none"] {
            let _guard = EnvGuard::set(EFFORT_ENV, env);
            for (cli, expected) in [
                ("high", Some("high")),
                ("none", Some("none")),
                ("auto", None),
            ] {
                let options = <Options as clap::Parser>::try_parse_from([
                    "codeness",
                    "--setting-sources=user",
                    "--effort",
                    cli,
                ])
                .unwrap();
                let models = runtime(&paths, &options, &PolicySources::default());
                assert_eq!(models.app_effort_level().as_deref(), expected);
                assert_eq!(
                    models.resolved_effort(),
                    (expected.map(str::to_owned), "cli")
                );
            }
        }
    }

    #[test]
    fn ordinary_environment_precedes_settings_and_thinking_defaults() {
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        let mut options =
            <Options as clap::Parser>::try_parse_from(["codeness", "--setting-sources=user"])
                .unwrap();
        let policy = PolicySources::default();
        {
            let _guard = EnvGuard::remove(EFFORT_ENV);
            assert_eq!(
                runtime(&paths, &options, &policy).resolved_effort(),
                (None, "provider_default")
            );
            options.thinking = Some("enabled".into());
            assert_eq!(
                runtime(&paths, &options, &policy).resolved_effort(),
                (Some("high".into()), "thinking")
            );
        }
        let paths = paths.with_flag(config::FlagSettings::Json(json!({"effortLevel":"medium"})));
        for (env, level, source) in [
            ("invalid", Some("medium"), "settings"),
            ("low", Some("low"), "env"),
            ("unset", None, "env"),
            ("12abc", Some("12"), "env"),
        ] {
            let _guard = EnvGuard::set(EFFORT_ENV, env);
            assert_eq!(
                runtime(&paths, &options, &policy).resolved_effort(),
                (level.map(str::to_owned), source)
            );
        }
    }

    #[test]
    fn inherited_preferences_yield_to_env_until_the_user_makes_a_choice() {
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        let mut options =
            <Options as clap::Parser>::try_parse_from(["codeness", "--bare"]).unwrap();
        for source in ["resume", "agent"] {
            options.effort = Some("medium".into());
            let mut models = {
                let _guard = EnvGuard::remove(EFFORT_ENV);
                let mut models = runtime(&paths, &options, &PolicySources::default());
                models.effort_source = EffortSelectionSource::Fallback(source);
                assert_eq!(models.resolved_effort(), (Some("medium".into()), source));
                models
            };
            let _guard = EnvGuard::set(EFFORT_ENV, "low");
            assert_eq!(models.resolved_effort(), (Some("low".into()), "env"));
            models.apply_session_effort(&mut options, Some("high"));
            assert_eq!(models.resolved_effort(), (Some("high".into()), "session"));
        }
    }

    #[test]
    fn managed_environment_wins_over_explicit_levels_and_auto() {
        let _guard = EnvGuard::set(EFFORT_ENV, "low");
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        let mut options =
            <Options as clap::Parser>::try_parse_from(["codeness", "--bare", "--effort", "high"])
                .unwrap();
        write_document(
            &paths.managed_settings_file(),
            &json!({"env": {"CLAUDE_CODE_EFFORT_LEVEL": "medium"}}),
        )
        .unwrap();
        let mut models = runtime(&paths, &options, &PolicySources::default());
        assert_eq!(
            models.resolved_effort(),
            (Some("medium".into()), "managed_env")
        );
        for level in [None, Some("none"), Some("max")] {
            models.apply_session_effort(&mut options, level);
            assert_eq!(
                models.resolved_effort(),
                (Some("medium".into()), "managed_env")
            );
        }
        let policy = PolicySources {
            remote: Some(json!({"env":{"CLAUDE_CODE_EFFORT_LEVEL":"auto"}})),
            ..Default::default()
        };
        assert_eq!(
            runtime(&paths, &options, &policy).resolved_effort(),
            (None, "managed_env")
        );
    }

    #[test]
    fn session_auto_survives_a_model_rebuild_without_writing_settings() {
        let _guard = EnvGuard::set(EFFORT_ENV, "low");
        let directory = tempfile::tempdir().unwrap();
        let paths = paths(directory.path());
        let mut options = <Options as clap::Parser>::try_parse_from([
            "codeness",
            "--bare",
            "--model",
            "deployment-a",
        ])
        .unwrap();
        let policy = PolicySources::default();
        let mut models = runtime(&paths, &options, &policy);
        assert_eq!(models.request_effort().as_deref(), Some("low"));
        models.apply_session_effort(&mut options, Some("max"));
        assert_eq!(
            models.clone().resolved_effort(),
            (Some("max".into()), "session")
        );
        models.apply_session_effort(&mut options, None);
        assert_eq!(models.resolved_effort(), (None, "session"));
        assert_eq!(options.effort.as_deref(), Some("auto"));
        options.model = Some("deployment-b".into());
        let mut next = runtime(&paths, &options, &policy);
        next.effort_source = models.effort_source;
        assert_eq!(next.active_model, "deployment-b");
        assert_eq!(next.resolved_effort(), (None, "session"));
        assert!(!paths.user_settings_file().exists());
    }
}

#[cfg(test)]
mod configured_deployment_tests {
    use super::*;
    use crate::config::{ApiFormat, ProviderCatalogBackend};

    const KINDS: [ProviderKind; 6] = [
        ProviderKind::Anthropic,
        ProviderKind::Bedrock,
        ProviderKind::Vertex,
        ProviderKind::OpenAiChat,
        ProviderKind::OpenAiResponses,
        ProviderKind::Gemini,
    ];

    fn environment(values: &[(&str, &str)]) -> ModelEnvironment {
        ModelEnvironment(
            values
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
        )
    }

    fn profile(kind: ProviderKind) -> ProviderCatalogEntry {
        ProviderCatalogEntry {
            id: "configured-service".to_owned(),
            name: "Configured service".to_owned(),
            api_format: match kind {
                ProviderKind::Anthropic | ProviderKind::Bedrock | ProviderKind::Vertex => {
                    ApiFormat::Anthropic
                }
                ProviderKind::OpenAiChat | ProviderKind::Gemini => ApiFormat::Openai,
                ProviderKind::OpenAiResponses => ApiFormat::OpenaiResponses,
            },
            provider: Some(kind),
            base_url: Some("https://models.example.test".to_owned()),
            model: Some("service/opaque-v7".to_owned()),
            saved_models: vec!["claude-opus-4-1-20250805".to_owned(), "quality".to_owned()],
            has_api_key: false,
        }
    }

    #[test]
    fn empty_configuration_has_no_default_deployments_or_picker_rows() {
        let env = ModelEnvironment::default();
        for kind in KINDS {
            let defaults = ModelDefaults::new(kind, &json!({}), &env);
            assert!(defaults.default_model().is_empty());
            for tier in ModelTier::ALL {
                assert!(defaults.default_for_tier(tier).is_empty());
                assert!(defaults.resolve(tier.as_str()).is_empty());
                assert!(defaults.resolve_profile_model(tier.as_str(), None).is_err());
            }
            for alias in ["best", "plan", "opusplan", "quality[1m]"] {
                assert!(defaults.resolve(alias).is_empty());
            }
            assert!(defaults.resolve_profile_model("", None).is_err());
            assert!(
                default_options(
                    kind,
                    "https://models.example.test",
                    &defaults,
                    &env,
                    false,
                    false,
                )
                .is_empty()
            );
        }
    }

    #[test]
    fn tier_and_role_aliases_resolve_once_to_literal_configured_targets() {
        let settings = json!({
            "modelSelection": {
                "fast": "quality",
                "balance": {"model": "fast", "providerId": "configured-service"},
                "quality": "service/opaque-quality"
            },
            "modelAliases": {
                "draft": "fast",
                "literal": {"model": "quality"},
                "previous": {"model": "claude-opus-4-1-20250805"}
            }
        });
        let defaults = ModelDefaults::new(
            ProviderKind::Anthropic,
            &settings,
            &ModelEnvironment::default(),
        );
        for (alias, target) in [
            ("fast", "quality"),
            ("draft", "quality"),
            ("literal", "quality"),
            ("balance", "fast"),
            ("plan", "fast"),
            ("opusplan", "fast"),
            ("quality", "service/opaque-quality"),
            ("best", "service/opaque-quality"),
            ("previous", "claude-opus-4-1-20250805"),
        ] {
            assert_eq!(defaults.resolve(alias), target);
        }
        assert_eq!(defaults.default_model(), "fast");
        // Picker rows already contain deployments, even if those IDs are also tiers.
        assert_eq!(
            defaults.resolve_profile_model("quality", None).unwrap(),
            "quality"
        );
        assert_eq!(
            defaults.resolve_profile_model("fast", None).unwrap(),
            "fast"
        );
    }

    #[test]
    fn provider_models_and_saved_models_are_literal_for_every_provider() {
        let env = ModelEnvironment::default();
        let settings = json!({"modelSelection": {"quality": "service/not-the-saved-id"}});
        for kind in KINDS {
            let defaults = ModelDefaults::new(kind, &settings, &env);
            let profile = profile(kind);
            let providers = ProviderCatalog {
                backend: ProviderCatalogBackend::Native,
                current_provider_id: Some(profile.id.clone()),
                providers: vec![profile.clone()],
            };
            let rows = provider_options(&providers, &defaults, &env);
            let expected: Vec<_> = profile.model.iter().chain(&profile.saved_models).collect();
            assert_eq!(rows.len(), expected.len());
            for (row, model) in rows.iter().zip(expected) {
                assert_eq!(row.model.as_ref(), Some(model));
                assert_eq!(row.provider_id.as_deref(), Some(profile.id.as_str()));
                assert_eq!(
                    defaults
                        .resolve_profile_model(model, Some(&profile))
                        .unwrap(),
                    model.as_str(),
                );
            }
        }
    }

    #[test]
    fn gateway_models_join_picker_without_changing_the_active_provider() {
        let env = ModelEnvironment::default();
        let defaults = ModelDefaults::new(ProviderKind::Anthropic, &json!({}), &env);
        let mut rows = vec![option(
            Some("fixture/model-one".to_owned()),
            None,
            "fixture/model-one",
            "Current model",
            ProviderKind::Anthropic,
            "http://127.0.0.1:3425",
            &defaults,
            &env,
        )];
        append_gateway_models(
            &mut rows,
            vec![
                GatewayModel {
                    id: "fixture/model-one".to_owned(),
                    label: "Model One".to_owned(),
                    description: "owner · via magpie".to_owned(),
                    limits: Default::default(),
                },
                GatewayModel {
                    id: "fixture/model-two".to_owned(),
                    label: "Model Two".to_owned(),
                    description: "Listed by current gateway".to_owned(),
                    limits: Default::default(),
                },
                GatewayModel {
                    id: "fixture/model-two".to_owned(),
                    label: "Model Two".to_owned(),
                    description: "Listed by current gateway".to_owned(),
                    limits: Default::default(),
                },
            ],
            None,
            ProviderKind::Anthropic,
            "http://127.0.0.1:3425",
            &defaults,
            &env,
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].label, "Model One");
        assert_eq!(rows[0].description, "owner · via magpie");
        assert_eq!(rows[1].model.as_deref(), Some("fixture/model-two"));
        assert_eq!(rows[1].label, "Model Two");
        assert_eq!(rows[1].provider_id, None);
        assert!(rows[1].is_literal_model);
        assert_eq!(rows[1].description, "Listed by current gateway");
    }

    #[test]
    fn picker_omits_unbound_tiers_and_an_unbound_default() {
        let env = ModelEnvironment::default();
        let defaults = ModelDefaults::new(
            ProviderKind::Anthropic,
            &json!({"modelSelection": {"quality": "service/only-configured-model"}}),
            &env,
        );
        let rows = default_options(
            ProviderKind::Anthropic,
            "https://models.example.test",
            &defaults,
            &env,
            false,
            false,
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].model.as_deref(),
            Some("service/only-configured-model")
        );
    }

    #[test]
    fn legacy_migration_only_imports_explicit_values_into_unbound_tiers() {
        let env = environment(&[
            ("ANTHROPIC_DEFAULT_SONNET_MODEL", "service/legacy-balance"),
            ("ANTHROPIC_DEFAULT_OPUS_MODEL", "claude-opus-4-1-20250805"),
        ]);
        let defaults = ModelDefaults::default().with_legacy_model_env(&env, false);
        assert!(defaults.balance.is_empty());
        assert!(defaults.quality.is_empty());
        let defaults = defaults.with_legacy_model_env(&env, true);
        assert_eq!(defaults.balance, "service/legacy-balance");
        assert_eq!(defaults.quality, "claude-opus-4-1-20250805");
        assert!(defaults.fast.is_empty());
        let configured = ModelDefaults {
            balance: "service/new-balance".to_owned(),
            ..Default::default()
        }
        .with_legacy_model_env(&env, true);
        assert_eq!(configured.balance, "service/new-balance");
        let empty =
            ModelDefaults::default().with_legacy_model_env(&ModelEnvironment::default(), true);
        assert!(empty.default_model().is_empty());
        assert!(empty.fast.is_empty());
        assert!(empty.quality.is_empty());
    }

    #[test]
    fn overrides_and_account_entitlements_do_not_synthesize_deployments() {
        let env = ModelEnvironment::default();
        let overrides = json!({"modelOverrides": {"claude-sonnet-4-6": "service/override"}});
        let defaults = ModelDefaults::new(ProviderKind::Anthropic, &overrides, &env);
        assert!(defaults.default_model().is_empty());
        for tier in [
            AccountTier {
                ant: true,
                ..Default::default()
            },
            AccountTier {
                first_party: true,
                subscription_type: Some("max".to_owned()),
                ..Default::default()
            },
        ] {
            assert!(
                defaults
                    .clone()
                    .with_account(tier.clone())
                    .default_model()
                    .is_empty()
            );
            let configured = ModelDefaults::new(
                ProviderKind::Anthropic,
                &json!({"modelSelection": {"quality": "service/literal-quality"}}),
                &env,
            )
            .with_account(tier);
            assert_eq!(configured.default_model(), "service/literal-quality");
        }
    }

    #[test]
    fn generic_tier_environment_wins_without_reinterpreting_its_value() {
        let env = environment(&[("CODENESS_MODEL_BALANCE", "quality")]);
        let settings = json!({"modelSelection": {
            "balance": "service/from-settings", "quality": "service/different-deployment"
        }});
        let defaults = ModelDefaults::new(ProviderKind::Anthropic, &settings, &env);
        assert_eq!(defaults.default_model(), "quality");
        assert_eq!(defaults.resolve("balance"), "quality");
    }

    #[test]
    fn explicit_opaque_and_old_claude_ids_are_not_rewritten() {
        let settings = json!({
            "modelSelection": {"quality": "service/current-quality"},
            "modelOverrides": {"claude-opus-4-1-20250805": "service/override"}
        });
        for kind in KINDS {
            let defaults = ModelDefaults::new(kind, &settings, &ModelEnvironment::default());
            for model in [
                "service/Opaque-Max.v7",
                "claude-opus-4-20250514",
                "claude-opus-4-1-20250805",
                "claude-opus-4-0",
                "claude-opus-4-1",
                "claude-opus-4-1-20250805[1m]",
            ] {
                assert_eq!(defaults.resolve(model), model);
                assert_eq!(defaults.resolve_profile_model(model, None).unwrap(), model);
            }
        }
    }
}
