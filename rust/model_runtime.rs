//! Model-picker host effects. UI rows contain metadata; credentials stay here.

use std::{collections::BTreeMap, env, fs, path::Path};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::{
    api::{ApiClient, max_effort_reaches_the_wire, model_supports_effort_for_provider},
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

pub struct ModelRuntime {
    paths: SettingsPaths,
    selected_model: Option<String>,
    active_catalog: ProviderCatalog,
    app_effort: Option<Value>,
    active_model: String,
    active_kind: ProviderKind,
    unknown_oauth_account: bool,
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
        mut active_catalog: ProviderCatalog,
    ) -> Result<Self> {
        if paths.flag.is_none() {
            if let Some(explicit) = options.settings.as_deref() {
                paths.flag = Some(config::FlagSettings::parse(explicit)?);
            }
        }
        let sources = settings_sources(options);
        let merged =
            config::load_settings_with_errors(&paths, &sources, &PolicySources::default(), None)
                .settings;
        let app_effort = app_effort_from_sources(options, &paths, &sources, &merged);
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
            active_model: settings.model.clone(),
            active_kind: kind,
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
        for cached in global
            .get("additionalModelOptionsCache")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(model) = cached.get("value").and_then(Value::as_str) else {
                continue;
            };
            if rows.iter().any(|row| row.model.as_deref() == Some(model)) {
                continue;
            }
            rows.push(option(
                Some(model.to_owned()),
                cached
                    .get("providerId")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                cached.get("label").and_then(Value::as_str).unwrap_or(model),
                cached
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("Custom model"),
                effort_kind,
                &effort_base_url,
                &defaults,
                &environment,
            ));
        }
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
        let cancel_notice = Some(match self.selected_model.as_deref() {
            Some(model)
                if providers
                    .current()
                    .is_some_and(|entry| is_compat_deployment(entry, model)) =>
            {
                model.to_owned()
            }
            Some(model) => render_model_display(&defaults, model),
            None => format!("{} (default)", render_model_display(&defaults, "")),
        });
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
            Some(model) => defaults.resolve_profile_model(model, profile)?,
            None => default_model(options, &providers, &defaults, &self.paths, client)?,
        };
        let route = selection.provider_id.clone().or_else(|| {
            if options.base_url.is_some()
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
        let user_path = self.paths.user_settings_file();
        let before = read_original(&user_path)?;
        let original = parse_document(before.as_deref())?;
        let mut user = original.clone();
        let object = user
            .as_object_mut()
            .context("user settings must be a JSON object")?;
        match selection.model.as_ref() {
            Some(model) => {
                object.insert("model".to_owned(), json!(model));
            }
            None => {
                object.remove("model");
            }
        }
        if let Some(level) = selection.selected_effort {
            store_effort_level(object, Some(level.as_str()));
        }
        let user_changed = user != original;
        if user_changed {
            write_document(&user_path, &user)?;
        }
        if selection.origin == ModelPickerOrigin::SlashCommand {
            if let Some(id) = selection.provider_id.as_deref() {
                if let Err(error) = Settings::select_provider(options, id) {
                    if user_changed {
                        restore_original(&user_path, before.as_deref()).context(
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
        self.active_kind = next_kind;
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
        self.active_kind = client.provider();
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
            self.active_kind = client.provider();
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
        self.active_kind = kind;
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
        options.effort = level.map(str::to_owned);
        // `None` is the explicit "auto" preference: it masks every configured
        // source for this session, exactly like `--effort auto`
        // (`with_catalog`'s `Some("auto")` arm). It is NOT "inherit settings".
        self.app_effort = level.and_then(parse_effort);
    }

    /// `/effort` can also explicitly clear the preference (auto/unset).
    /// Returns false for a session-only level.
    pub fn set_effort_level(&mut self, options: &mut Options, level: Option<&str>) -> Result<bool> {
        let user_path = self.paths.user_settings_file();
        let mut user = read_document(&user_path)?;
        let object = user
            .as_object_mut()
            .context("user settings must be a JSON object")?;
        let persist = store_effort_level(object, level);
        if persist {
            write_document(&user_path, &user)?;
        }
        self.apply_session_effort(options, level);
        Ok(persist)
    }

    /// The session preference before environment, model and protocol overrides.
    pub fn app_effort_level(&self) -> Option<String> {
        self.app_effort.as_ref().and_then(effort_text)
    }

    pub fn request_effort(&self) -> Option<String> {
        let environment = ModelEnvironment::read();
        applied_effort(
            &self.active_model,
            self.active_kind,
            self.app_effort.as_ref(),
            &environment,
        )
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
    if options.bare {
        config::get_enabled_setting_sources(&[])
    } else if let Some(sources) = options.setting_sources.as_deref() {
        config::parse_setting_sources_flag(sources)
            .map(|sources| config::get_enabled_setting_sources(&sources))
            .unwrap_or_default()
    } else {
        config::enabled_setting_sources()
    }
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

const MAX_STORED_OAUTH_BYTES: u64 = 256 * 1024;

fn read_oauth_document(config_dir: &Path) -> Result<Value> {
    let path = config_dir.join("oauth.json");
    let contents = crate::auth::read_private_credential_file(
        &path,
        MAX_STORED_OAUTH_BYTES,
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

/// `getDefaultMainLoopModel()` for a session whose provider is already known —
/// the entry point `config::SettingsResolver` uses when nothing supplied a
/// model. Separate from [`ModelRuntime`] because resolution happens before any
/// client exists.
pub(crate) fn default_model_for(
    kind: ProviderKind,
    settings: &Value,
    codeness_home: &Path,
) -> String {
    let environment = ModelEnvironment::read();
    account_defaults(kind, settings, &environment, codeness_home).default_model()
}

/// The concrete first-party deployment for one capability tier. Command
/// surfaces (advisor, `/model` display) use this when `modelSelection` has no
/// binding, instead of leaking the capability name ("quality") as a model ID.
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
    let resolved = model
        .as_deref()
        .map(|model| defaults.resolve(model))
        .unwrap_or_else(|| defaults.default_model());
    ModelPickerOption {
        model,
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
    let mut default_description = format!(
        "Use the default model (currently {})",
        render_model_display(defaults, &default_model)
    );
    if first_party_provider {
        default_description.push_str(&format!(" · {}", model_pricing(&default_model)));
    }
    let mut rows = vec![option(
        None,
        None,
        "Default (recommended)",
        &default_description,
        kind,
        base_url,
        defaults,
        env,
    )];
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
        None if !Settings::has_native_model_defaults(
            client.provider(),
            &client.settings_snapshot().base_url,
        ) =>
        {
            let active = client.settings_snapshot();
            // The resolver already chose this session's model
            // (`SettingsResolver::resolve_selection`: an explicit `--model`, a
            // `CODENESS_MODEL`, the provider row, or `settings.model`). For an
            // Anthropic-kind route that is not the first-party endpoint,
            // `has_native_model_defaults` is false, so this branch runs — and
            // `without_parent(None, None, …)` has no tier, no id and no parent
            // to inherit from, so it returns an EMPTY string. Treating that as
            // "no model configured" overwrote a perfectly resolved model with a
            // fatal error. Keep the resolver's answer; only a genuinely empty
            // one falls through to the tier/route lookup below.
            if !active.model.trim().is_empty() {
                // Resolve like the two legs above: `settings.model` may be a
                // capability alias (`sonnet`, a tier), and a compat deployment
                // still owes the organization allowlist check. Returning the
                // raw string would send an alias to a wire that never had it.
                return defaults.resolve_profile_model(&active.model, current);
            }
            let config =
                crate::model_tiers::AgentModelRoutes::catalog_settings(&chain, &active, providers);
            crate::model_tiers::AgentModelRoutes::from_settings(&config, &active)
                .without_parent(None, None, &active)
        }
        None => Ok(defaults.default_model()),
    }
}

fn is_compat_deployment(profile: &ProviderCatalogEntry, model: &str) -> bool {
    let kind = profile
        .provider
        .unwrap_or_else(|| ProviderKind::from_format(profile.api_format));
    !kind.is_anthropic_messages()
        && profile
            .model
            .iter()
            .chain(&profile.saved_models)
            .any(|id| id.trim() == model)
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
            if model_allowed(configured, settings, defaults)
                && defaults.resolve(&configured_with_context) == model
            {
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
            "CLAUDE_CODE_EFFORT_LEVEL",
            "CLAUDE_CODE_DISABLE_1M_CONTEXT",
            "CLAUDE_CODE_DISABLE_LEGACY_MODEL_REMAP",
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
    current_balance: String,
    quality: String,
    fast: String,
    settings: Value,
    /// The account facts `getDefaultMainLoopModelSetting()` branches on. Built
    /// from the environment in [`Self::new`] and refined by [`Self::with_account`]
    /// when a stored account record can answer it.
    tier: AccountTier,
    /// `isLegacyModelRemapEnabled()` (`model.ts:671-673`): the opt-out for the
    /// first-party Opus 4.0/4.1 remap.
    legacy_remap: bool,
}

/// The four inputs `getDefaultMainLoopModelSetting()` (`model.ts:195-217`) needs,
/// and nothing else.
///
/// Legacy's ladder, in its own order:
///
/// * `USER_TYPE === 'ant'` → `getAntModelOverrideConfig()?.defaultModel ??
///   getDefaultOpusModel() + '[1m]'`. The GrowthBook override is not reachable
///   here (`attachments.rs:7354-7363` records why: this build never talks to
///   GrowthBook), so the ant branch is the unconditional `opus + "[1m]"`.
/// * Max (`subscriptionType === 'max'`) → `opus`, plus `[1m]` when
///   `isOpus1mMergeEnabled()` (`model.ts:389-407`).
/// * Team Premium (`subscriptionType === 'team'` **and**
///   `rateLimitTier === 'default_claude_max_5x'`, `auth.ts:1691-1696`) → the same
///   Opus answer.
/// * everything else — PAYG 1P/3P, Enterprise, Team Standard, Pro — →
///   `getDefaultSonnetModel()`.
///
/// The suffix is appended to a CONCRETE id, not to an alias: legacy appends it
/// before handing the string to `parseUserSpecifiedModel`, which only consults
/// `modelSelection` for aliases. Resolving the alias `"opus[1m]"` here instead
/// would let a configured `quality` tier silently replace the default, which is
/// not what `getDefaultMainLoopModel()` does.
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

    fn is_pro(&self) -> bool {
        self.subscription_type.as_deref() == Some("pro")
    }

    /// `isOpus1mMergeEnabled()` (`model.ts:389-407`), in legacy's order.
    fn opus_1m_merge_enabled(&self) -> bool {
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
        // Capability defaults. The deployment IDs live in the model catalog,
        // not in this module: `modelSelection` and the generic
        // `CODENESS_MODEL_{FAST,BALANCE,QUALITY}` variables are the supported
        // inputs. The retired ANTHROPIC_DEFAULT_*_MODEL names are read only by
        // the explicit migration boundary below.
        let capability = |tier: ModelTier| {
            let tier_name = tier.as_str();
            env.get(&format!(
                "CODENESS_MODEL_{}",
                tier_name.to_ascii_uppercase()
            ))
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                let entry = &settings["modelSelection"][tier_name];
                entry
                    .as_str()
                    .or_else(|| entry.get("model").and_then(Value::as_str))
                    .filter(|value| !value.trim().is_empty())
                    .map(str::to_owned)
            })
            .or_else(|| {
                let canonical = crate::model_catalog::builtin_id_for_tier(kind, tier)?;
                settings["modelOverrides"]
                    .get(canonical)
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
                    .or_else(|| {
                        Some(crate::model_catalog::provider_model_id(kind, canonical).to_owned())
                    })
            })
            .unwrap_or_default()
        };
        let balance_canonical =
            crate::model_catalog::builtin_id_for_tier(kind, ModelTier::Balance).unwrap_or_default();
        Self {
            balance: capability(ModelTier::Balance),
            current_balance: settings["modelOverrides"]
                .get(balance_canonical)
                .and_then(Value::as_str)
                .unwrap_or_else(|| crate::model_catalog::provider_model_id(kind, balance_canonical))
                .to_owned(),
            quality: capability(ModelTier::Quality),
            fast: capability(ModelTier::Fast),
            settings: settings.clone(),
            tier: AccountTier::from_env(kind, env),
            legacy_remap: !env.truthy("CLAUDE_CODE_DISABLE_LEGACY_MODEL_REMAP"),
        }
        .with_legacy_model_env(kind, settings, env)
    }

    /// The single migration boundary for the retired `ANTHROPIC_DEFAULT_*`
    /// variables. Only reached when `CODENESS_LEGACY_MODEL_MIGRATION` is on.
    fn with_legacy_model_env(
        mut self,
        kind: ProviderKind,
        settings: &Value,
        env: &ModelEnvironment,
    ) -> Self {
        if !crate::model_tiers::legacy_model_migration_enabled() {
            return self;
        }
        let model = |canonical: &str, variable: &str| {
            env.get(variable)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    settings["modelOverrides"]
                        .get(canonical)
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| {
                            crate::model_catalog::provider_model_id(kind, canonical).to_owned()
                        })
                })
        };
        let (balance, quality, fast) = crate::model_catalog::legacy_default_ids(kind);
        self.balance = model(balance, "ANTHROPIC_DEFAULT_SONNET_MODEL");
        self.quality = model(quality, "ANTHROPIC_DEFAULT_OPUS_MODEL");
        self.fast = model(fast, "ANTHROPIC_DEFAULT_HAIKU_MODEL");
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

    /// `getDefaultMainLoopModel()` (`model.ts:223-225`) —
    /// `parseUserSpecifiedModel(getDefaultMainLoopModelSetting())`.
    ///
    /// The default is a capability plus an optional context marker. Resolution
    /// applies `modelSelection`, provider defaults and `modelOverrides` in one
    /// provider-neutral path.
    fn default_model(&self) -> String {
        self.resolve(&self.default_model_setting())
    }

    /// `getDefaultMainLoopModelSetting()` in capability form. Resolving the
    /// capability through `modelSelection` lets every provider bind its own
    /// deployment.
    fn default_model_setting(&self) -> String {
        // Capability names, never a vendor family. The paid-plan ladder picks a
        // tier; `modelSelection` or `CODENESS_MODEL_*` decides the deployment.
        if self.tier.ant {
            return format!("{}[1m]", ModelTier::Quality.as_str());
        }
        if self.tier.is_max() || self.tier.is_team_premium() {
            let suffix = if self.tier.opus_1m_merge_enabled() {
                "[1m]"
            } else {
                ""
            };
            return format!("{}{suffix}", ModelTier::Quality.as_str());
        }
        ModelTier::Balance.as_str().to_owned()
    }
    fn resolve_profile_model(
        &self,
        model: &str,
        profile: Option<&ProviderCatalogEntry>,
    ) -> Result<String> {
        if profile.is_some_and(|entry| is_compat_deployment(entry, model)) {
            if !compat_deployment_allowed(model, &self.settings) {
                bail!("model is not available; your organization restricts model selection");
            }
            return Ok(model.to_owned());
        }
        Ok(self.resolve(model))
    }

    fn resolve(&self, model: &str) -> String {
        self.resolve_inner(model, &mut Vec::new())
    }
    fn resolve_inner(&self, model: &str, visited: &mut Vec<ModelTier>) -> String {
        let (base, suffix) = crate::model_tiers::split_context_suffix(model);
        if crate::model_tiers::legacy_remap_capability(base).is_some() {
            if self.tier.first_party && self.legacy_remap {
                return crate::model_tiers::with_context(&self.quality, suffix);
            }
            return model.trim().to_owned();
        }
        let (tier, fallback) = match crate::model_tiers::model_alias(&self.settings, base) {
            Some(crate::model_tiers::ModelAliasTarget::Tier(tier)) => {
                (Some(tier), Some(self.default_for_tier(tier)))
            }
            Some(crate::model_tiers::ModelAliasTarget::Best) => {
                // Legacy `case 'best': return getBestModel()` (`model.ts:557-558`)
                // drops the context suffix; only the tier/default aliases carry
                // it through.
                return self.quality.clone();
            }
            Some(crate::model_tiers::ModelAliasTarget::Plan) => {
                (Some(ModelTier::Balance), Some(&self.balance))
            }
            Some(crate::model_tiers::ModelAliasTarget::Model {
                model: configured, ..
            }) => {
                return crate::model_tiers::with_context(&configured, suffix);
            }
            None => (None, None),
        };
        if let Some(tier) = tier {
            if !visited.contains(&tier) {
                let value = &self.settings["modelSelection"][tier.as_str()];
                if let Some(configured) = value
                    .as_str()
                    .or_else(|| value.get("model").and_then(Value::as_str))
                {
                    if !configured.trim().is_empty() {
                        visited.push(tier);
                        let input = if !suffix.is_empty() && strip_context(configured).1.is_empty()
                        {
                            format!("{configured}{suffix}")
                        } else {
                            configured.to_owned()
                        };
                        let resolved = self.resolve_inner(&input, visited);
                        visited.pop();
                        return resolved;
                    }
                }
            }
        }
        fallback
            .map(|model| crate::model_tiers::with_context(model, suffix))
            .unwrap_or_else(|| model.trim().to_owned())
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

fn configured_effort(
    paths: &SettingsPaths,
    sources: &[config::SettingSource],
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
                let settings =
                    config::settings_for_source(paths, source, &PolicySources::default())?;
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
    merged: &Value,
) -> Option<Value> {
    match options.effort.as_deref() {
        Some(level) => parse_effort(level),
        None => configured_effort(paths, sources, merged).or_else(|| {
            // `--thinking enabled` is the deprecated explicit opt-in and has
            // meant high effort. It ranks BELOW a configured `effortLevel`:
            // seeding it into `options.effort` earlier took the branch above
            // and silently replaced the user's settings level (`max`/`low`)
            // with `high` on every such session.
            (options.thinking.as_deref() == Some("enabled")).then(|| json!("high"))
        }),
    }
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
        std::env::var("CLAUDE_CODE_EFFORT_LEVEL")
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

    pub(crate) fn resolve<'a>(env: Option<&'a Self>, session: Option<&'a str>) -> Option<&'a str> {
        match env {
            None => session,
            Some(Self::Auto) => None,
            Some(Self::Level(level)) => Some(level),
        }
    }
}

fn applied_effort(
    _model: &str,
    _kind: ProviderKind,
    app: Option<&Value>,
    env: &ModelEnvironment,
) -> Option<String> {
    let env_effort = env
        .get("CLAUDE_CODE_EFFORT_LEVEL")
        .and_then(EffortEnv::parse);
    let app = app.and_then(effort_text);
    let value = EffortEnv::resolve(env_effort.as_ref(), app.as_deref())?;
    // Keep the selected level in the request model. Wire adapters map `max`
    // only when their exact model cannot accept it, and report that mapping.
    Some(value.to_owned())
}

fn read_original(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(contents) => Ok(Some(contents)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => {
            Err(error).with_context(|| format!("could not read settings {}", path.display()))
        }
    }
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
fn write_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("settings file has no parent")?;
    fs::create_dir_all(parent)?;
    crate::fs_atomic::write_atomic(path, bytes, &crate::fs_atomic::WriteOptions::default())?;
    Ok(())
}
fn write_document(path: &Path, value: &Value) -> Result<()> {
    write_bytes(path, &serde_json::to_vec_pretty(value)?)
}
fn restore_original(path: &Path, bytes: Option<&[u8]>) -> Result<()> {
    match bytes {
        Some(bytes) => write_bytes(path, bytes),
        None => fs::remove_file(path).map_err(anyhow::Error::from),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        api::{CredentialRefresher, Message, RichOptions, StaticTokenSigner},
        tty::model_picker::{ModelPickerState, PickerInput, PickerOutcome},
    };
    use clap::Parser;
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::{Arc, Mutex},
        thread,
        time::{Duration, Instant},
    };

    static FIXTURE_ENV: Mutex<()> = Mutex::new(());

    struct FakeKeys(Vec<(&'static str, Option<std::ffi::OsString>)>);
    impl FakeKeys {
        fn install() -> Self {
            let mut previous = Vec::new();
            for (name, value) in [
                ("CODENESS_RUNTIME_FIXTURE_A_KEY", "fake-runtime-a"),
                ("CODENESS_RUNTIME_FIXTURE_B_KEY", "fake-runtime-b"),
            ] {
                previous.push((name, env::var_os(name)));
                unsafe {
                    env::set_var(name, value);
                }
            }
            Self(previous)
        }
    }
    impl Drop for FakeKeys {
        fn drop(&mut self) {
            for (name, previous) in &self.0 {
                unsafe {
                    match previous {
                        Some(value) => env::set_var(name, value),
                        None => env::remove_var(name),
                    }
                }
            }
        }
    }

    fn paths(root: &Path) -> SettingsPaths {
        SettingsPaths::from_parts(
            root.join("rust"),
            root.join("doge"),
            root.join("project"),
            root.join("managed"),
        )
    }
    fn settings(root: &Path, url: &str, model: &str) -> Settings {
        Settings {
            api_format: config::ApiFormat::Openai,
            provider: None,
            base_url: url.into(),
            model: model.into(),
            max_tokens: Some(4096),
            api_key: "fake-runtime-a".into(),
            bearer_auth: false,
            headers: BTreeMap::new(),
            config_dir: root.join("rust"),
            state_dir: root.join("rust"),
            data_dir: root.join("data"),
        }
    }

    /// The CI regression this round opened with: a run whose model came from
    /// the environment on a NON-first-party Anthropic endpoint (the fixture
    /// route: `CODENESS_MODEL` plus a loopback base URL) died with "No model
    /// configured for this compatible provider" even though the resolver had
    /// already chosen a model.
    ///
    /// The loss was in `default_model`'s `has_native_model_defaults == false`
    /// branch: it called `without_parent(None, None, …)`, which has no tier, no
    /// id and no parent to inherit from, so it produced an empty string that the
    /// caller turned into a fatal error. The resolver's own answer must survive
    /// that branch. This drives `default_model` DIRECTLY — going through
    /// `Settings::load` would only assert the resolver and never reach the code
    /// that dropped the model.
    #[test]
    fn default_model_keeps_a_resolved_model_on_a_non_native_route() {
        let _fixture = FIXTURE_ENV.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let options = Options::try_parse_from(["codeness"]).unwrap();
        let paths = paths(dir.path());
        let active = settings(dir.path(), "http://127.0.0.1:9", "compat-route-model");
        // Anthropic wire + a loopback endpoint: `has_native_model_defaults`
        // is false, which is the branch that discarded the model.
        let mut anthropic = active.clone();
        anthropic.api_format = config::ApiFormat::Anthropic;
        anthropic.provider = Some(ProviderKind::Anthropic);
        assert!(!Settings::has_native_model_defaults(
            ProviderKind::Anthropic,
            &anthropic.base_url
        ));
        let client = ApiClient::new(anthropic.clone()).unwrap();
        let providers = Settings::provider_catalog(&options).unwrap();
        let environment = ModelEnvironment::read();
        let defaults = account_defaults(
            ProviderKind::Anthropic,
            &json!({}),
            &environment,
            &paths.codeness_home,
        );
        let resolved = default_model(&options, &providers, &defaults, &paths, &client)
            .expect("a resolved model on a non-native route must not be reported missing");
        assert_eq!(resolved, "compat-route-model");
    }

    #[test]
    fn interactive_provider_reload_preserves_blank_model_for_selected_compatible_profile() {
        let _fixture = FIXTURE_ENV.lock().unwrap_or_else(|e| e.into_inner());
        let root = tempfile::tempdir().unwrap();
        let config_dir = root.path().join("rust");
        let legacy_dir = root.path().join("doge");
        let settings_file = root.path().join("settings.json");
        let (base_url, received) = server();
        let endpoint = format!("{base_url}/v1");
        fs::create_dir_all(&config_dir).unwrap();
        fs::create_dir_all(&legacy_dir).unwrap();
        let document = json!({
            "current_provider_id": "compatible",
            "providers": [{
                "id": "compatible",
                "provider": "openai",
                "api_format": "openai",
                "base_url": endpoint,
                "api_key_env": "CODENESS_RUNTIME_FIXTURE_A_KEY"
            }]
        })
        .to_string();
        fs::write(&settings_file, &document).unwrap();
        let _environment = crate::env_guard::EnvGuard::set_multiple(&[
            ("CODENESS_CONFIG_DIR", config_dir.to_str().unwrap()),
            ("CLAUDE_CONFIG_DIR", legacy_dir.to_str().unwrap()),
            ("CODENESS_MODEL", ""),
            ("ANTHROPIC_MODEL", ""),
            ("CODENESS_API_KEY", ""),
            ("OPENAI_API_KEY", "fixture-unselected-generic-key"),
            (
                "CODENESS_RUNTIME_FIXTURE_A_KEY",
                "fixture-compatible-profile-key",
            ),
            ("CODENESS_PROVIDER", ""),
            ("CODENESS_API_FORMAT", ""),
            ("CODENESS_BASE_URL", ""),
            ("ANTHROPIC_BASE_URL", ""),
            ("CLAUDE_CODE_USE_BEDROCK", "0"),
            ("CLAUDE_CODE_USE_VERTEX", "0"),
            ("CLAUDE_CODE_USE_FOUNDRY", "0"),
            ("CLAUDE_CODE_COMPATIBLE_API_PROVIDER", ""),
        ]);
        let mut options =
            Options::try_parse_from(["codeness", "--settings", settings_file.to_str().unwrap()])
                .unwrap();
        let headless_options = Options::try_parse_from([
            "codeness",
            "--settings",
            settings_file.to_str().unwrap(),
            "-p",
            "verify missing model",
        ])
        .unwrap();

        let strict_error = Settings::load(&headless_options).unwrap_err().to_string();
        assert!(
            strict_error.contains("No model configured for this compatible provider"),
            "{strict_error}"
        );

        let initial = Settings::load_for_interactive(&options).unwrap();
        assert_eq!(initial.model, "");
        assert_eq!(initial.provider, Some(ProviderKind::OpenAiChat));
        let mut client =
            ApiClient::new_for_provider(initial.clone(), ProviderKind::OpenAiChat).unwrap();
        let mut runtime = ModelRuntime::new(&options, &initial).unwrap();
        let headless_error = runtime
            .reconcile_client(&headless_options, &mut client)
            .unwrap_err()
            .to_string();
        assert!(
            headless_error.contains("No model configured for this compatible provider"),
            "{headless_error}"
        );

        // This is the persisted post-`/provider use` state. The compatible
        // profile has no deployment ID yet, so an interactive reload must
        // keep it selected and return control to the model picker.
        assert!(!runtime.reconcile_client(&options, &mut client).unwrap());
        assert_eq!(client.model(), "");
        assert_eq!(runtime.active_model, "");
        assert_eq!(
            runtime.active_catalog.current_provider_id.as_deref(),
            Some("compatible")
        );
        assert_eq!(client.settings_snapshot().base_url, endpoint);

        let deployment = "Org/RepairDeployment:V2";
        runtime
            .apply_model_name(&mut options, &mut client, deployment)
            .unwrap();
        assert_eq!(client.model(), deployment);
        assert_eq!(client.provider(), ProviderKind::OpenAiChat);
        assert_eq!(client.settings_snapshot().base_url, endpoint);
        assert_eq!(
            client.settings_snapshot().api_key,
            "fixture-compatible-profile-key"
        );
        assert_eq!(
            runtime.active_catalog.current_provider_id.as_deref(),
            Some("compatible")
        );
        assert_eq!(options.model.as_deref(), Some(deployment));
        assert_eq!(
            read_document(&runtime.paths.user_settings_file()).unwrap()["model"],
            deployment
        );
        assert_eq!(fs::read_to_string(&settings_file).unwrap(), document);

        let result = client.send(&[Message::user("verify repaired deployment")]);
        let request = received.join().unwrap();
        assert_eq!(result.unwrap(), "runtime-ok");
        assert_eq!(
            request.lines().next(),
            Some("POST /v1/chat/completions HTTP/1.1")
        );
        let (headers, body) = request.split_once("\r\n\r\n").unwrap();
        assert!(
            headers
                .to_ascii_lowercase()
                .contains("authorization: bearer fixture-compatible-profile-key")
        );
        assert!(!headers.contains("fixture-unselected-generic-key"));
        let body: Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["model"], deployment);
        assert_eq!(body["messages"][0]["content"], "verify repaired deployment");
    }

    #[test]
    fn model_metadata_readers_decrypt_oauth_records_and_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let record = json!({
            "access_token": "encrypted-token",
            "subscriptionType": "team",
            "rateLimitTier": "default_claude_max_20x",
        });
        crate::auth::write_private_credential_file(
            &dir.path().join("oauth.json"),
            serde_json::to_string(&record).unwrap().as_bytes(),
        )
        .unwrap();

        assert!(oauth_file_has_token(dir.path()));
        assert_eq!(
            stored_account_tier(dir.path()),
            (
                Some("team".to_owned()),
                Some("default_claude_max_20x".to_owned())
            )
        );

        fs::write(dir.path().join("oauth.json"), "{corrupt").unwrap();
        assert!(!oauth_file_has_token(dir.path()));
        assert_eq!(stored_account_tier(dir.path()), (None, None));
    }

    fn pick(
        origin: ModelPickerOrigin,
        model: Option<&str>,
        provider: Option<&str>,
    ) -> ModelPickerSelection {
        ModelPickerSelection {
            origin,
            model: model.map(str::to_owned),
            provider_id: provider.map(str::to_owned),
            selected_effort: None,
        }
    }
    fn provider_file(root: &Path, a: &str, b: &str, duplicate: bool) -> std::path::PathBuf {
        let path = root.join("providers.json");
        fs::write(&path, json!({
            "current_provider_id":"a", "providers":[
                {"id":"a","name":"First","api_format":"openai","base_url":a,"model":"shared",
                 "api_key_env":"CODENESS_RUNTIME_FIXTURE_A_KEY"},
                {"id":"b","name":"Second","api_format":"openai","base_url":b,"model":if duplicate {"shared"} else {"second"},
                 "saved_models":["saved-second"],"api_key_env":"CODENESS_RUNTIME_FIXTURE_B_KEY"}
            ]
        }).to_string()).unwrap();
        path
    }
    fn catalog_entry(
        id: &str,
        kind: ProviderKind,
        base_url: &str,
        model: &str,
    ) -> ProviderCatalogEntry {
        ProviderCatalogEntry {
            id: id.to_owned(),
            name: id.to_owned(),
            api_format: match kind {
                ProviderKind::OpenAiResponses => config::ApiFormat::OpenaiResponses,
                ProviderKind::OpenAiChat | ProviderKind::Gemini => config::ApiFormat::Openai,
                ProviderKind::Anthropic | ProviderKind::Bedrock | ProviderKind::Vertex => {
                    config::ApiFormat::Anthropic
                }
            },
            provider: Some(kind),
            base_url: Some(base_url.to_owned()),
            model: Some(model.to_owned()),
            saved_models: Vec::new(),
            has_api_key: true,
        }
    }
    fn server() -> (String, thread::JoinHandle<String>) {
        server_with_reply(
            json!({"choices":[{"message":{"content":"runtime-ok"},"finish_reason":"stop"}]}),
        )
    }
    fn server_with_reply(reply: Value) -> (String, thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut socket = loop {
                match listener.accept() {
                    Ok((socket, _)) => break socket,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(
                            Instant::now() < deadline,
                            "model host fixture received no request"
                        );
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("{error}"),
                }
            };
            socket.set_nonblocking(false).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut bytes = Vec::new();
            let mut chunk = [0_u8; 4096];
            let end = loop {
                let count = socket.read(&mut chunk).unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&chunk[..count]);
                if let Some(index) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let headers = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
            let length: usize = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            while bytes.len() < end + length {
                let count = socket.read(&mut chunk).unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&chunk[..count]);
            }
            let body = reply.to_string();
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            String::from_utf8(bytes).unwrap()
        });
        (url, server)
    }

    #[test]
    fn provider_catalog_binding_uses_the_live_endpoint_not_the_persisted_id() {
        let mut catalog = ProviderCatalog {
            backend: config::ProviderCatalogBackend::Native,
            current_provider_id: Some("stale".into()),
            providers: vec![
                catalog_entry(
                    "stale",
                    ProviderKind::Anthropic,
                    "https://stale.example/v1",
                    "stale-model",
                ),
                catalog_entry(
                    "live",
                    ProviderKind::OpenAiChat,
                    "https://live.example/v1/",
                    "live-model",
                ),
            ],
        };
        bind_catalog_to_provider(
            &mut catalog,
            ProviderKind::OpenAiChat,
            "https://live.example/v1",
        );
        assert_eq!(catalog.current_provider_id.as_deref(), Some("live"));

        bind_catalog_to_provider(
            &mut catalog,
            ProviderKind::OpenAiChat,
            "https://unknown.example/v1",
        );
        assert_eq!(
            catalog.current_provider_id, None,
            "an unverified persisted row must not survive a provider switch"
        );
    }

    #[test]
    fn runtime_catalog_selection_follows_the_live_provider_model() {
        let root = tempfile::tempdir().unwrap();
        let options = effort_options(&[]);
        let providers = ProviderCatalog {
            backend: config::ProviderCatalogBackend::Native,
            current_provider_id: Some("stale".into()),
            providers: vec![
                catalog_entry(
                    "stale",
                    ProviderKind::Anthropic,
                    "https://stale.example/v1",
                    "stale-model",
                ),
                catalog_entry(
                    "live",
                    ProviderKind::OpenAiChat,
                    "https://live.example/v1",
                    "live-model",
                ),
            ],
        };
        let mut initial = settings(root.path(), "https://live.example/v1", "");
        initial.api_format = config::ApiFormat::Openai;
        initial.provider = Some(ProviderKind::OpenAiChat);
        let runtime =
            ModelRuntime::with_catalog(&options, &initial, paths(root.path()), providers).unwrap();
        assert_eq!(runtime.selected_model.as_deref(), Some("live-model"));
        assert_eq!(runtime.active_kind, ProviderKind::OpenAiChat);
        assert_eq!(
            runtime.active_catalog.current_provider_id.as_deref(),
            Some("live")
        );
    }

    #[test]
    fn host_hotkey_model_association_rebuilds_route_with_its_own_key_and_sends() {
        let _lock = FIXTURE_ENV.lock().unwrap();
        let _keys = FakeKeys::install();
        let root = tempfile::tempdir().unwrap();
        let (url_a, server_a) = server();
        let (url_b, server_b) = server();
        let file = provider_file(root.path(), &url_a, &url_b, false);
        let mut options =
            Options::try_parse_from(["codeness", "--settings", file.to_str().unwrap()]).unwrap();
        let initial = settings(root.path(), &url_a, "shared");
        let paths = paths(root.path());
        write_document(
            &paths.user_settings_file(),
            &json!({"future":{"keep":true}}),
        )
        .unwrap();
        let mut runtime = ModelRuntime::with_paths(&options, &initial, paths.clone()).unwrap();
        let mut client = ApiClient::new(initial).unwrap();
        client.set_request_signer(Arc::new(StaticTokenSigner::new("fake-old-signer").unwrap()));
        assert_eq!(
            client.send(&[Message::user("first")]).unwrap(),
            "runtime-ok"
        );
        let request_a = server_a.join().unwrap();
        assert!(
            request_a
                .to_ascii_lowercase()
                .contains("authorization: bearer fake-runtime-a")
        );
        runtime
            .apply(
                &mut options,
                &mut client,
                pick(ModelPickerOrigin::Hotkey, Some("saved-second"), Some("b")),
            )
            .unwrap();
        assert!(client.request_signer().is_none());
        assert_eq!(
            client.send(&[Message::user("second")]).unwrap(),
            "runtime-ok"
        );
        let request_b = server_b.join().unwrap();
        assert!(
            request_b
                .to_ascii_lowercase()
                .contains("authorization: bearer fake-runtime-b")
        );
        assert!(!request_b.contains("fake-runtime-a"));
        assert!(request_b.contains("\"model\":\"saved-second\""));
        assert_eq!(read_document(&file).unwrap()["current_provider_id"], "a");
        assert_eq!(
            read_document(&paths.user_settings_file()).unwrap(),
            json!({"future":{"keep":true},"model":"saved-second"})
        );
    }

    #[test]
    fn compat_profile_model_ids_reach_the_wire_without_alias_expansion() {
        let _lock = FIXTURE_ENV.lock().unwrap();
        let _keys = FakeKeys::install();
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("providers.json");
        for (flag, expected) in [(None, "opus"), (Some("sonnet"), "sonnet")] {
            let (url, received) = server();
            let profile = json!({
                "current_provider_id":"local", "providers":[{
                    "id":"local", "api_format":"openai", "base_url":url, "model":"opus",
                    "saved_models":["sonnet"], "api_key_env":"CODENESS_RUNTIME_FIXTURE_A_KEY"
                }], "modelSelection":{"quality":"Other/Quality", "balance":"Other/Balance"}
            });
            write_document(&file, &profile).unwrap();
            let mut args = vec!["codeness", "--settings", file.to_str().unwrap()];
            if let Some(model) = flag {
                args.extend(["--model", model]);
            }
            let options = Options::try_parse_from(args).unwrap();
            let initial = Settings::load(&options).unwrap();
            let mut runtime =
                ModelRuntime::with_paths(&options, &initial, paths(root.path())).unwrap();
            let mut client = ApiClient::new(initial).unwrap();
            runtime.reconcile_client(&options, &mut client).unwrap();
            assert_eq!(
                client.send(&[Message::user("model ID")]).unwrap(),
                "runtime-ok"
            );
            let request = received.join().unwrap();
            let (_, body) = request.split_once("\r\n\r\n").unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(body).unwrap()["model"],
                expected
            );
            assert_eq!(read_document(&file).unwrap(), profile);
        }
    }

    #[test]
    fn compat_env_model_is_not_replaced_by_an_account_default_on_the_wire() {
        let _lock = FIXTURE_ENV.lock().unwrap();
        let _keys = FakeKeys::install();
        let _model = crate::env_guard::EnvGuard::set("CODENESS_MODEL", "Lab/EnvChosen");
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("providers.json");
        let (url, received) = server();
        write_document(
            &file,
            &json!({"current_provider_id":"local", "providers":[{
                "id":"local", "api_format":"openai", "base_url":url,
                "api_key_env":"CODENESS_RUNTIME_FIXTURE_A_KEY"
            }]}),
        )
        .unwrap();
        let options =
            Options::try_parse_from(["codeness", "--settings", file.to_str().unwrap()]).unwrap();
        let initial = Settings::load(&options).unwrap();
        assert_eq!(initial.model, "Lab/EnvChosen");
        let mut runtime = ModelRuntime::with_paths(&options, &initial, paths(root.path())).unwrap();
        let mut client = ApiClient::new(initial).unwrap();
        runtime.reconcile_client(&options, &mut client).unwrap();
        assert_eq!(
            client.send(&[Message::user("inherit")]).unwrap(),
            "runtime-ok"
        );
        let request = received.join().unwrap();
        let (_, body) = request.split_once("\r\n\r\n").unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(body).unwrap()["model"],
            "Lab/EnvChosen"
        );
    }

    #[test]
    fn resolved_codeness_env_model_survives_anthropic_runtime_reconciliation() {
        let _lock = FIXTURE_ENV.lock().unwrap();
        let root = tempfile::tempdir().unwrap();
        let native_home = root.path().join("rust");
        let legacy_home = root.path().join("doge");
        let _model = crate::env_guard::EnvGuard::set_multiple(&[
            ("CODENESS_MODEL", "claude-opus-4-6"),
            ("ANTHROPIC_MODEL", ""),
            ("CODENESS_CONFIG_DIR", native_home.to_str().unwrap()),
            ("CLAUDE_CONFIG_DIR", legacy_home.to_str().unwrap()),
            ("CODENESS_API_KEY", "fake-model-selection-key"),
            ("CODENESS_PROVIDER", ""),
        ]);
        for base_url in ["https://api.anthropic.com", "http://127.0.0.1:9"] {
            let options = Options::try_parse_from([
                "codeness",
                "--settings",
                r#"{"api_format":"anthropic"}"#,
                "--base-url",
                base_url,
            ])
            .unwrap();
            let initial = Settings::load(&options).unwrap();
            assert_eq!(initial.model, "claude-opus-4-6", "{base_url}");
            let mut runtime =
                ModelRuntime::with_paths(&options, &initial, paths(root.path())).unwrap();
            assert_eq!(runtime.selected_model.as_deref(), Some("claude-opus-4-6"));
            let mut client = ApiClient::new(initial).unwrap();
            runtime.reconcile_client(&options, &mut client).unwrap();
            assert_eq!(client.model(), "claude-opus-4-6", "{base_url}");
            assert_eq!(runtime.active_model, "claude-opus-4-6", "{base_url}");
        }
    }

    #[test]
    fn model_name_switch_keeps_explicit_cli_transport_and_live_credential() {
        let _lock = FIXTURE_ENV.lock().unwrap();
        let _keys = FakeKeys::install();
        for transport_flag in ["--base-url", "--provider", "--api-format"] {
            let root = tempfile::tempdir().unwrap();
            let (active_url, received) = server();
            let unused = TcpListener::bind("127.0.0.1:0").unwrap();
            unused.set_nonblocking(true).unwrap();
            let other_url = format!("http://{}", unused.local_addr().unwrap());
            let file = provider_file(root.path(), &active_url, &other_url, false);
            let flag_value = if transport_flag == "--base-url" {
                active_url.as_str()
            } else {
                "openai"
            };
            let mut options = Options::try_parse_from([
                "codeness",
                "--settings",
                file.to_str().unwrap(),
                transport_flag,
                flag_value,
            ])
            .unwrap();
            let initial = Settings::load(&options).unwrap();
            let original_format = initial.api_format;
            let original_kind = initial.provider;
            let mut runtime =
                ModelRuntime::with_paths(&options, &initial, paths(root.path())).unwrap();
            let mut client = ApiClient::new(initial).unwrap();
            client.set_credentials("fake-live-pinned", false);
            runtime
                .apply_model_name(&mut options, &mut client, "second")
                .unwrap();
            let switched = client.settings_snapshot();
            assert_eq!(switched.base_url, active_url, "{transport_flag}");
            assert_eq!(switched.api_format, original_format, "{transport_flag}");
            assert_eq!(switched.provider, original_kind, "{transport_flag}");
            assert_eq!(client.model(), "second", "{transport_flag}");
            runtime.reconcile_client(&options, &mut client).unwrap();
            assert_eq!(
                client
                    .send(&[Message::user("switch the model only")])
                    .unwrap(),
                "runtime-ok"
            );
            let request = received.join().unwrap();
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("authorization: bearer fake-live-pinned"),
                "{transport_flag}"
            );
            assert!(!request.contains("fake-runtime-b"), "{transport_flag}");
            assert!(request.contains("\"model\":\"second\""), "{transport_flag}");
            assert_eq!(
                unused.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
            assert_eq!(read_document(&file).unwrap()["current_provider_id"], "a");
        }
    }

    #[test]
    fn cli_api_format_overrides_saved_standard_provider_on_the_wire() {
        let _lock = FIXTURE_ENV.lock().unwrap();
        let root = tempfile::tempdir().unwrap();
        let native_home = root.path().join("rust");
        let legacy_home = root.path().join("doge");
        let _environment = crate::env_guard::EnvGuard::set_multiple(&[
            ("CODENESS_CONFIG_DIR", native_home.to_str().unwrap()),
            ("CLAUDE_CONFIG_DIR", legacy_home.to_str().unwrap()),
            ("CODENESS_API_KEY", "fake-format-selection-key"),
            ("CODENESS_PROVIDER", ""),
            ("CODENESS_MODEL", ""),
            ("ANTHROPIC_MODEL", ""),
            ("CLAUDE_CODE_USE_BEDROCK", "0"),
            ("CLAUDE_CODE_USE_VERTEX", "0"),
            ("CLAUDE_CODE_USE_FOUNDRY", "0"),
        ]);
        let formats = [
            (
                "openai",
                "openai",
                config::ApiFormat::Openai,
                ProviderKind::OpenAiChat,
            ),
            (
                "anthropic",
                "anthropic",
                config::ApiFormat::Anthropic,
                ProviderKind::Anthropic,
            ),
            (
                "openai-responses",
                "openai_responses",
                config::ApiFormat::OpenaiResponses,
                ProviderKind::OpenAiResponses,
            ),
        ];
        for saved_profile in [false, true] {
            for &(saved_provider, saved_format, _, _) in &formats {
                for &(override_format, _, expected_format, expected_kind) in &formats {
                    if saved_provider == override_format {
                        continue;
                    }
                    let (reply, expected_path) = match expected_kind {
                        ProviderKind::Anthropic => (
                            json!({"content":[{"type":"text","text":"format-ok"}],"stop_reason":"end_turn"}),
                            "/v1/messages?beta=true",
                        ),
                        ProviderKind::OpenAiChat => (
                            json!({"choices":[{"message":{"content":"format-ok"},"finish_reason":"stop"}]}),
                            "/v1/chat/completions",
                        ),
                        ProviderKind::OpenAiResponses => (
                            json!({"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"format-ok"}]}]}),
                            "/v1/responses",
                        ),
                        _ => unreachable!(),
                    };
                    let (base_url, received) = server_with_reply(reply);
                    let route = json!({
                        "id":"saved-wire",
                        "provider":saved_provider,
                        "api_format":saved_format,
                        "base_url":base_url,
                        "model":"fixture-wire-model"
                    });
                    let document = if saved_profile {
                        json!({"current_provider_id":"saved-wire","providers":[route]})
                    } else {
                        route
                    };
                    let file = root.path().join("wire-settings.json");
                    let original = document.to_string();
                    fs::write(&file, &original).unwrap();
                    let options = Options::try_parse_from([
                        "codeness",
                        "--settings",
                        file.to_str().unwrap(),
                        "--api-format",
                        override_format,
                    ])
                    .unwrap();
                    let initial = Settings::load(&options).unwrap();
                    let mut runtime =
                        ModelRuntime::with_paths(&options, &initial, paths(root.path())).unwrap();
                    let mut client = match initial.provider {
                        Some(kind) => ApiClient::new_for_provider(initial, kind).unwrap(),
                        None => ApiClient::new(initial).unwrap(),
                    };
                    runtime.reconcile_client(&options, &mut client).unwrap();
                    let result = client.send(&[Message::user("verify the selected protocol")]);
                    let request = received.join().unwrap();
                    assert_eq!(
                        request.lines().next(),
                        Some(format!("POST {expected_path} HTTP/1.1").as_str()),
                        "profile={saved_profile}, saved={saved_provider}, CLI={override_format}"
                    );
                    assert_eq!(result.unwrap(), "format-ok");
                    let live = client.settings_snapshot();
                    assert_eq!(live.api_format, expected_format);
                    assert_eq!(live.provider, Some(expected_kind));
                    assert_eq!(live.base_url, base_url);
                    assert_eq!(live.model, "fixture-wire-model");
                    assert_eq!(live.api_key, "fake-format-selection-key");
                    let headers = request
                        .split_once("\r\n\r\n")
                        .unwrap()
                        .0
                        .to_ascii_lowercase();
                    let auth_header = if expected_kind == ProviderKind::Anthropic {
                        "x-api-key: fake-format-selection-key"
                    } else {
                        "authorization: bearer fake-format-selection-key"
                    };
                    assert!(headers.contains(auth_header));
                    let body: Value =
                        serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
                    assert_eq!(body["model"], "fixture-wire-model");
                    if expected_kind == ProviderKind::OpenAiResponses {
                        assert!(body["input"].is_array());
                        assert!(body.get("messages").is_none());
                    } else {
                        assert!(body["messages"].is_array());
                        assert!(body.get("input").is_none());
                    }
                    assert_eq!(fs::read_to_string(&file).unwrap(), original);
                }
            }
        }
    }

    #[test]
    fn compat_deployment_policy_does_not_expand_a_literal_id_to_an_allowed_alias_target() {
        let _migration = crate::env_guard::EnvGuard::set("CODENESS_LEGACY_MODEL_MIGRATION", "1");
        let settings =
            json!({"availableModels":["Lab/Allowed"], "modelSelection":{"quality":"Lab/Allowed"}});
        let defaults = ModelDefaults::new(
            ProviderKind::OpenAiChat,
            &settings,
            &ModelEnvironment::default(),
        );
        let profile = ProviderCatalogEntry {
            id: "local".into(),
            name: "Local".into(),
            api_format: config::ApiFormat::Openai,
            provider: None,
            base_url: None,
            model: Some("opus".into()),
            saved_models: Vec::new(),
            has_api_key: false,
        };
        assert_eq!(
            defaults.resolve_profile_model("opus", None).unwrap(),
            "Lab/Allowed"
        );
        assert!(
            defaults
                .resolve_profile_model("opus", Some(&profile))
                .is_err()
        );
        assert!(compat_deployment_allowed("Lab/Allowed", &settings));
    }

    #[test]
    fn runtime_selects_the_current_provider_model_over_settings_model() {
        let _lock = FIXTURE_ENV.lock().unwrap();
        let _keys = FakeKeys::install();
        let root = tempfile::tempdir().unwrap();
        let file = provider_file(
            root.path(),
            "http://127.0.0.1:9/v1",
            "http://127.0.0.1:9/v2",
            false,
        );
        let options =
            Options::try_parse_from(["codeness", "--settings", file.to_str().unwrap()]).unwrap();
        let runtime_paths = paths(root.path());
        write_document(
            &runtime_paths.user_settings_file(),
            &json!({"model":"opus[1m]"}),
        )
        .unwrap();
        let initial = Settings::load(&options).unwrap();
        assert_eq!(initial.model, "shared");
        let mut runtime = ModelRuntime::with_paths(&options, &initial, runtime_paths).unwrap();
        assert_eq!(runtime.selected_model.as_deref(), Some("shared"));
        let mut client = ApiClient::new(initial).unwrap();
        runtime.reconcile_client(&options, &mut client).unwrap();
        assert_eq!(client.model(), "shared");
    }

    #[test]
    fn thinking_enabled_implies_high_only_below_configured_effort_level() {
        let root = tempfile::tempdir().unwrap();
        let initial = settings(root.path(), "http://127.0.0.1:1", "shared");
        let paths = paths(root.path());
        write_document(&paths.user_settings_file(), &json!({"effortLevel": "max"})).unwrap();
        // A configured `effortLevel` outranks the level `--thinking enabled`
        // implies; seeding the implied `high` into `options.effort` used to
        // replace the settings level on every such session.
        let runtime = ModelRuntime::with_paths(
            &effort_options(&["--thinking", "enabled"]),
            &initial,
            paths.clone(),
        )
        .unwrap();
        assert_eq!(runtime.app_effort_level().as_deref(), Some("max"));
        // Without a configured level the implied high still applies.
        write_document(&paths.user_settings_file(), &json!({})).unwrap();
        let runtime =
            ModelRuntime::with_paths(&effort_options(&["--thinking", "enabled"]), &initial, paths)
                .unwrap();
        assert_eq!(runtime.app_effort_level().as_deref(), Some("high"));
    }

    #[test]
    fn effort_levels_persist_including_max_and_xhigh() {
        let root = tempfile::tempdir().unwrap();
        let mut options = effort_options(&[]);
        let initial = settings(root.path(), "http://127.0.0.1:1", "shared");
        let paths = paths(root.path());
        let mut runtime = ModelRuntime::with_paths(&options, &initial, paths.clone()).unwrap();
        let file = paths.user_settings_file();

        assert!(runtime.set_effort_level(&mut options, Some("low")).unwrap());
        let stored: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(stored["effortLevel"], json!("low"));
        assert_eq!(options.effort.as_deref(), Some("low"));
        assert_eq!(runtime.app_effort_level().as_deref(), Some("low"));

        assert!(runtime.set_effort_level(&mut options, Some("max")).unwrap());
        let stored: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(stored["effortLevel"], json!("max"));
        assert_eq!(options.effort.as_deref(), Some("max"));
        assert_eq!(runtime.request_effort().as_deref(), Some("max"));

        assert!(
            runtime
                .set_effort_level(&mut options, Some("xhigh"))
                .unwrap()
        );
        let stored: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(stored["effortLevel"], json!("xhigh"));
        let restarted =
            ModelRuntime::with_paths(&effort_options(&[]), &initial, paths.clone()).unwrap();
        assert_eq!(restarted.app_effort_level().as_deref(), Some("xhigh"));

        assert!(
            runtime
                .set_effort_level(&mut options, Some("none"))
                .unwrap()
        );
        assert_eq!(runtime.app_effort_level().as_deref(), Some("none"));
        assert!(runtime.set_effort_level(&mut options, None).unwrap());
        assert!(options.effort.is_none());
        assert_eq!(read_document(&file).unwrap(), json!({}));
        let restarted = ModelRuntime::with_paths(&effort_options(&[]), &initial, paths).unwrap();
        assert_eq!(restarted.app_effort_level(), None);
    }

    /// `parseEffortValue` lowers names and falls back to `parseInt(value, 10)`,
    /// so a numeric `CLAUDE_CODE_EFFORT_LEVEL` with trailing text (`"12abc"`)
    /// still takes effect. The old strict `str::parse` treated it as unset.
    #[test]
    fn effort_env_and_values_follow_legacy_parse_int_prefix() {
        assert_eq!(parse_effort("MAX"), Some(json!("max")));
        assert_eq!(parse_effort(" XHIGH "), Some(json!("xhigh")));
        assert_eq!(parse_effort("  None "), Some(json!("none")));
        assert_eq!(parse_effort("12abc"), Some(json!(12)));
        assert_eq!(parse_effort("  +3 "), Some(json!(3)));
        assert_eq!(parse_effort("-7rest"), Some(json!(-7)));
        assert_eq!(parse_effort("0x10"), Some(json!(0)));
        assert_eq!(parse_effort("bogus"), None);

        assert_eq!(
            EffortEnv::parse("12abc"),
            Some(EffortEnv::Level("12".into()))
        );
        assert_eq!(EffortEnv::parse("auto"), Some(EffortEnv::Auto));
        assert_eq!(
            EffortEnv::parse(" XHIGH "),
            Some(EffortEnv::Level("xhigh".into()))
        );
        assert_eq!(EffortEnv::parse("unset"), Some(EffortEnv::Auto));
        assert_eq!(EffortEnv::parse("bogus"), None);
    }

    /// An explicit `auto` masks configured sources for the session; it is not
    /// "fall through to settings". This is the same contract `with_catalog`
    /// pins for `--effort auto`, and `/effort auto` routes through
    /// `apply_session_effort(None)`.
    #[test]
    fn explicit_auto_masks_configured_effort_for_the_session() {
        let root = tempfile::tempdir().unwrap();
        let paths = paths(root.path());
        let initial = settings(root.path(), "http://127.0.0.1:1", "shared");
        let project = paths
            .project_settings_file(config::SettingSource::Project)
            .unwrap();
        write_document(&project, &json!({"effortLevel": "high"})).unwrap();
        let mut options = effort_options(&[]);
        let mut runtime = ModelRuntime::with_paths(&options, &initial, paths.clone()).unwrap();
        assert_eq!(runtime.app_effort_level().as_deref(), Some("high"));

        assert!(runtime.set_effort_level(&mut options, None).unwrap());
        assert!(options.effort.is_none());
        assert_eq!(
            runtime.app_effort_level(),
            None,
            "explicit auto must mask the project level for this session"
        );

        // A fresh start (no session preference) still inherits it.
        let restarted = ModelRuntime::with_paths(&effort_options(&[]), &initial, paths).unwrap();
        assert_eq!(restarted.app_effort_level().as_deref(), Some("high"));
    }

    #[test]
    fn host_slash_duplicate_model_sends_to_the_selected_provider_with_its_credential() {
        let _lock = FIXTURE_ENV.lock().unwrap();
        let _keys = FakeKeys::install();
        let root = tempfile::tempdir().unwrap();
        let (url_b, server_b) = server();
        let unused = TcpListener::bind("127.0.0.1:0").unwrap();
        unused.set_nonblocking(true).unwrap();
        let url_a = format!("http://{}", unused.local_addr().unwrap());
        let file = provider_file(root.path(), &url_a, &url_b, true);
        let mut options =
            Options::try_parse_from(["codeness", "--settings", file.to_str().unwrap()]).unwrap();
        let initial = settings(root.path(), &url_a, "shared");
        let mut runtime = ModelRuntime::with_paths(&options, &initial, paths(root.path())).unwrap();
        let mut client = ApiClient::new(initial).unwrap();
        let catalog = runtime.catalog(&options, &client).unwrap();
        assert_eq!(
            catalog
                .options
                .iter()
                .filter(|row| row.model.as_deref() == Some("shared"))
                .map(|row| row.provider_id.as_deref())
                .collect::<Vec<_>>(),
            [Some("a"), Some("b")]
        );
        runtime
            .apply(
                &mut options,
                &mut client,
                pick(ModelPickerOrigin::SlashCommand, Some("shared"), Some("b")),
            )
            .unwrap();
        assert_eq!(read_document(&file).unwrap()["current_provider_id"], "b");
        assert_eq!(client.settings_snapshot().base_url, url_b);
        assert_eq!(
            client.send(&[Message::user("duplicate")]).unwrap(),
            "runtime-ok"
        );
        let request = server_b.join().unwrap();
        assert!(
            request
                .to_ascii_lowercase()
                .contains("authorization: bearer fake-runtime-b")
        );
        assert!(!request.contains("fake-runtime-a"));
        assert_eq!(
            unused.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn host_default_clears_user_model_and_cli_override_and_preserves_live_credential() {
        let root = tempfile::tempdir().unwrap();
        let (url, server) = server();
        let file = root.path().join("config.json");
        fs::write(&file, json!({"model":"configured-default"}).to_string()).unwrap();
        let mut options = Options::try_parse_from([
            "codeness",
            "--settings",
            file.to_str().unwrap(),
            "--model",
            "session-only",
        ])
        .unwrap();
        let initial = settings(root.path(), &url, "session-only");
        let paths = paths(root.path());
        write_document(
            &paths.user_settings_file(),
            &json!({"model":"old-user","effortLevel":"low","future":true}),
        )
        .unwrap();
        let mut runtime = ModelRuntime::with_paths(&options, &initial, paths.clone()).unwrap();
        let mut client = ApiClient::new(initial).unwrap();
        client.set_credentials("fake-refreshed", false);
        runtime
            .apply(
                &mut options,
                &mut client,
                pick(ModelPickerOrigin::Hotkey, None, None),
            )
            .unwrap();
        assert!(options.model.is_none());
        assert!(options.effort.is_none());
        assert_eq!(runtime.app_effort_level().as_deref(), Some("low"));
        assert_eq!(
            read_document(&paths.user_settings_file()).unwrap(),
            json!({"future":true,"effortLevel":"low"})
        );
        assert_eq!(client.model(), "configured-default");
        assert_eq!(
            client.send(&[Message::user("default")]).unwrap(),
            "runtime-ok"
        );
        let request = server.join().unwrap();
        assert!(
            request
                .to_ascii_lowercase()
                .contains("authorization: bearer fake-refreshed")
        );
        assert!(request.contains("\"model\":\"configured-default\""));
    }

    #[test]
    fn slash_model_selection_validates_locally_and_reports_deprecation() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("config.json");
        fs::write(
            &file,
            json!({"availableModels": ["claude-3-5-haiku", "claude-3-opus"]}).to_string(),
        )
        .unwrap();
        let mut options =
            Options::try_parse_from(["codeness", "--settings", file.to_str().unwrap()]).unwrap();
        let initial = settings(root.path(), "http://127.0.0.1:1", "claude-3-5-haiku");
        let mut runtime = ModelRuntime::with_paths(&options, &initial, paths(root.path())).unwrap();
        let mut client = ApiClient::new(initial).unwrap();

        let error = runtime
            .apply_model_name(&mut options, &mut client, "claude-9-unreleased")
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Model 'claude-9-unreleased' is not in the list of available models",
            "the slash path must run the legacy local validator, not only the picker's gate"
        );
        assert_eq!(
            client.model(),
            "claude-3-5-haiku",
            "a rejected name must not rebuild the client"
        );

        let notice = runtime
            .apply_model_name(&mut options, &mut client, "claude-3-opus")
            .unwrap()
            .unwrap();
        assert!(
            notice.starts_with("Set model to ") && notice.contains("claude-3-opus"),
            "{notice}"
        );
        assert!(
            notice.contains("Claude 3 Opus will be retired on January 5, 2026"),
            "an accepted deprecated model must carry its retirement warning, got {notice:?}"
        );
        assert_eq!(client.model(), "claude-3-opus");
    }

    #[test]
    fn same_scope_model_change_retains_oauth_refresher_without_reading_home_credentials() {
        let root = tempfile::tempdir().unwrap();
        let options = Options::try_parse_from(["codeness", "--settings", "{}"]).unwrap();
        let mut initial = settings(root.path(), "http://127.0.0.1:1", "initial");
        initial.api_format = config::ApiFormat::Anthropic;
        initial.bearer_auth = true;
        let mut runtime = ModelRuntime::with_paths(&options, &initial, paths(root.path())).unwrap();
        let mut client = ApiClient::new(initial).unwrap();
        let refresher: CredentialRefresher = Arc::new(|_| Ok(None));
        client.enable_oauth_refresh_with(refresher.clone());
        client.set_credentials("fake-live-refreshed", true);
        let mut options = options;
        runtime
            .apply(
                &mut options,
                &mut client,
                pick(ModelPickerOrigin::Hotkey, Some("private-model"), None),
            )
            .unwrap();
        assert!(Arc::ptr_eq(
            &refresher,
            &client.credential_refresher().unwrap()
        ));
        assert_eq!(
            client.oauth_access_token().as_deref(),
            Some("fake-live-refreshed")
        );
    }

    #[test]
    fn failed_provider_selection_restores_user_bytes_and_live_runtime_state() {
        let root = tempfile::tempdir().unwrap();
        let mut options = Options::try_parse_from([
            "codeness",
            "--settings",
            r#"{"providers":[{"id":"b","model":"provider-default"}]}"#,
        ])
        .unwrap();
        let initial = settings(root.path(), "http://127.0.0.1:1", "initial");
        let paths = paths(root.path());
        fs::create_dir_all(&paths.codeness_home).unwrap();
        let original = b"{ \"model\":\"old\", \"effortLevel\":\"low\", \"future\": true }\n";
        fs::write(paths.user_settings_file(), original).unwrap();
        let mut runtime = ModelRuntime::with_paths(&options, &initial, paths.clone()).unwrap();
        let mut client = ApiClient::new(initial).unwrap();
        let mut selection = pick(ModelPickerOrigin::SlashCommand, Some("chosen"), Some("b"));
        selection.selected_effort = Some(EffortLevel::High);
        assert!(runtime.apply(&mut options, &mut client, selection).is_err());
        assert_eq!(fs::read(paths.user_settings_file()).unwrap(), original);
        assert_eq!(client.model(), "initial");
        assert!(options.model.is_none());
        assert!(options.effort.is_none());
        assert_eq!(runtime.app_effort_level().as_deref(), Some("low"));
        assert_eq!(runtime.selected_model.as_deref(), Some("old"));
    }

    fn effort_options(extra: &[&str]) -> Options {
        Options::try_parse_from(
            [
                "codeness",
                "--settings",
                "{}",
                "--setting-sources",
                "user,project",
            ]
            .into_iter()
            .chain(extra.iter().copied()),
        )
        .unwrap()
    }

    fn accept_effort_picker(
        runtime: &mut ModelRuntime,
        options: &mut Options,
        client: &mut ApiClient,
        model: &str,
        inputs: &[PickerInput],
    ) {
        let mut picker = ModelPickerState::new(
            runtime.catalog(options, client).unwrap(),
            ModelPickerOrigin::SlashCommand,
        );
        picker.focus_key(model);
        assert_eq!(
            picker.focused_option().unwrap().model.as_deref(),
            Some(model)
        );
        for input in inputs {
            assert_eq!(picker.apply(input.clone()), PickerOutcome::Redraw);
        }
        let PickerOutcome::Select(selection) = picker.apply(PickerInput::Accept) else {
            panic!("expected a model selection");
        };
        runtime.apply(options, client, selection).unwrap();
    }

    #[test]
    fn picker_effort_model_only_preserves_cli_project_user_and_auto() {
        for (cli, project, stored, expected) in [
            (Some("auto"), Some("medium"), Some("high"), None),
            (Some("none"), Some("high"), Some("low"), Some("none")),
            (Some("high"), Some("medium"), None, Some("high")),
            (Some("high"), None, Some("low"), Some("high")),
            (None, Some("high"), None, Some("high")),
            (None, Some("high"), Some("low"), Some("high")),
            (None, None, Some("medium"), Some("medium")),
            (None, None, None, None),
        ] {
            let root = tempfile::tempdir().unwrap();
            let paths = paths(root.path());
            let mut user = json!({"future":true});
            if let Some(level) = stored {
                user["effortLevel"] = json!(level);
            }
            write_document(&paths.user_settings_file(), &user).unwrap();
            if let Some(level) = project {
                let file = paths
                    .project_settings_file(config::SettingSource::Project)
                    .unwrap();
                write_document(&file, &json!({"effortLevel":level})).unwrap();
            }
            let mut options = match cli {
                Some(level) => effort_options(&["--model", "chosen", "--effort", level]),
                None => effort_options(&["--model", "chosen"]),
            };
            let mut initial = settings(root.path(), "http://127.0.0.1:1", "previous");
            initial.api_format = config::ApiFormat::OpenaiResponses;
            let mut runtime = ModelRuntime::with_paths(&options, &initial, paths.clone()).unwrap();
            let mut client = ApiClient::new(initial).unwrap();
            assert_eq!(runtime.app_effort_level().as_deref(), expected);

            accept_effort_picker(&mut runtime, &mut options, &mut client, "chosen", &[]);
            assert_eq!(client.model(), "chosen");
            assert_eq!(options.effort.as_deref(), cli);
            assert_eq!(runtime.app_effort_level().as_deref(), expected);
            user["model"] = json!("chosen");
            assert_eq!(read_document(&paths.user_settings_file()).unwrap(), user);
        }
    }

    #[test]
    fn picker_effort_manual_none_survives_restart_and_yields_to_higher_sources() {
        let root = tempfile::tempdir().unwrap();
        let paths = paths(root.path());
        write_document(&paths.user_settings_file(), &json!({"future":true})).unwrap();
        write_document(&paths.native_config_file(), &json!({"effortLevel":"low"})).unwrap();
        let mut initial = settings(root.path(), "http://127.0.0.1:1", "chosen");
        initial.api_format = config::ApiFormat::OpenaiResponses;
        let start =
            |options: &Options| ModelRuntime::with_paths(options, &initial, paths.clone()).unwrap();
        let mut options = effort_options(&["--model", "chosen", "--effort", "high"]);
        let mut runtime = start(&options);
        let mut client = ApiClient::new(initial.clone()).unwrap();
        accept_effort_picker(
            &mut runtime,
            &mut options,
            &mut client,
            "chosen",
            // This custom Responses deployment has no advertised level above High.
            &[PickerInput::IncreaseEffort],
        );
        assert_eq!(options.effort.as_deref(), Some("none"));
        assert_eq!(runtime.app_effort_level().as_deref(), Some("none"));
        let mut restarted_options = effort_options(&["--model", "chosen"]);
        let mut restarted = start(&restarted_options);
        assert_eq!(restarted.app_effort_level().as_deref(), Some("none"));
        assert_eq!(
            applied_effort(
                &restarted.active_model,
                restarted.active_kind,
                restarted.app_effort.as_ref(),
                &ModelEnvironment::default(),
            )
            .as_deref(),
            Some("none")
        );
        let stored = paths
            .parse_settings_at(&paths.user_settings_file())
            .settings
            .unwrap();
        assert_eq!(stored["model"], "chosen");
        assert_eq!(stored["future"], true);
        assert_eq!(
            start(&effort_options(&["--effort", "high"]))
                .app_effort_level()
                .as_deref(),
            Some("high")
        );
        let project = paths
            .project_settings_file(config::SettingSource::Project)
            .unwrap();
        write_document(&project, &json!({"effortLevel":"medium"})).unwrap();
        assert_eq!(
            start(&restarted_options).app_effort_level().as_deref(),
            Some("medium")
        );
        fs::remove_file(project).unwrap();

        accept_effort_picker(
            &mut restarted,
            &mut restarted_options,
            &mut client,
            "chosen",
            &[PickerInput::IncreaseEffort],
        );
        assert_eq!(
            start(&effort_options(&[])).app_effort_level().as_deref(),
            Some("low")
        );
        let stored = read_document(&paths.user_settings_file()).unwrap();
        assert_eq!(
            stored,
            json!({"model":"chosen","future":true,"effortLevel":"low"})
        );
    }

    #[test]
    fn picker_effort_manual_max_is_persisted_for_non_internal_users() {
        let root = tempfile::tempdir().unwrap();
        let paths = paths(root.path());
        let file = paths.user_settings_file();
        let original = b"{ \"effortLevel\": \"low\", \"model\": \"claude-opus-4-6\" }\n";
        write_bytes(&file, original).unwrap();
        let model = "claude-opus-4-6";
        let mut options = effort_options(&["--model", model, "--effort", "high"]);
        let mut initial = settings(root.path(), "http://127.0.0.1:1", model);
        initial.api_format = config::ApiFormat::Anthropic;
        let mut runtime = ModelRuntime::with_paths(&options, &initial, paths.clone()).unwrap();
        let mut client = ApiClient::new(initial.clone()).unwrap();
        accept_effort_picker(
            &mut runtime,
            &mut options,
            &mut client,
            model,
            &[PickerInput::IncreaseEffort],
        );
        let stored = fs::read(&file).unwrap();
        assert_eq!(read_document(&file).unwrap()["effortLevel"], "max");
        accept_effort_picker(&mut runtime, &mut options, &mut client, model, &[]);
        assert_eq!(options.effort.as_deref(), Some("max"));
        assert_eq!(runtime.app_effort_level().as_deref(), Some("max"));
        assert_eq!(fs::read(&file).unwrap(), stored);
        let restarted = ModelRuntime::with_paths(&effort_options(&[]), &initial, paths).unwrap();
        assert_eq!(restarted.app_effort_level().as_deref(), Some("max"));
    }

    #[test]
    fn capability_rows_resolve_deployments_without_family_literals_or_invented_context() {
        let env = ModelEnvironment::default();
        let defaults = ModelDefaults::new(ProviderKind::Anthropic, &json!({}), &env);
        let rows = default_options(
            ProviderKind::Anthropic,
            "https://api.anthropic.com",
            &defaults,
            &env,
            false,
            false,
        );
        assert_eq!(
            rows.iter()
                .map(|row| row.model.as_deref())
                .collect::<Vec<_>>(),
            [
                None,
                Some("claude-haiku-4-5-20251001"),
                Some("claude-sonnet-4-6"),
                Some("claude-opus-4-6"),
            ]
        );
        assert_eq!(rows[0].label, "Default (recommended)");
        assert!(
            rows[0]
                .description
                .starts_with("Use the default model (currently Sonnet 4.6)")
        );
        assert!(
            rows[0].description.contains("per Mtok"),
            "the first-party Default row keeps its pricing suffix"
        );
        for (row, capability, description) in [
            (&rows[1], "Fast", "Fastest"),
            (&rows[2], "Balance", "Best for everyday tasks"),
            (&rows[3], "Quality", "Most capable"),
        ] {
            assert!(
                row.label.starts_with(&format!("{capability} · ")),
                "expected the capability name in the label, got {:?}",
                row.label
            );
            assert_eq!(row.description, description);
            assert!(
                row.model
                    .as_deref()
                    .is_some_and(|model| !model.contains("[1m]"))
            );
        }
        // An unknown OAuth account no longer changes which rows exist: there is
        // no synthetic 1M row to suppress.
        let unknown_oauth = default_options(
            ProviderKind::Anthropic,
            "https://api.anthropic.com",
            &defaults,
            &env,
            true,
            false,
        );
        assert_eq!(
            unknown_oauth
                .iter()
                .map(|row| row.model.as_deref())
                .collect::<Vec<_>>(),
            rows.iter()
                .map(|row| row.model.as_deref())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn capability_rows_keep_configured_context_and_skip_missing_tiers() {
        let env = ModelEnvironment::default();
        let settings = json!({"modelSelection":{"quality":"claude-opus-4-6[1m]"}});
        let defaults = ModelDefaults::new(ProviderKind::Anthropic, &settings, &env);
        let rows = default_options(
            ProviderKind::Anthropic,
            "https://api.anthropic.com",
            &defaults,
            &env,
            false,
            false,
        );
        let quality = rows.last().unwrap();
        assert_eq!(quality.model.as_deref(), Some("claude-opus-4-6[1m]"));
        assert!(
            quality.label.contains("1M context"),
            "the configured context suffix comes from the deployment, not a literal: {:?}",
            quality.label
        );

        // A third-party provider gets the same capability rows, never a
        // family-named substitute, and its Default row carries no first-party
        // price.
        let bedrock = ModelDefaults::new(ProviderKind::Bedrock, &json!({}), &env);
        let rows = default_options(
            ProviderKind::Bedrock,
            "https://bedrock-runtime.us-east-1.amazonaws.com",
            &bedrock,
            &env,
            false,
            true,
        );
        assert_eq!(rows.len(), 4);
        assert!(rows.iter().all(|row| {
            row.model.as_deref().is_none_or(|model| {
                model != "sonnet" && model != "opus" && model != "haiku" && !model.contains("[1m]")
            })
        }));
        assert!(!rows[0].description.contains("per Mtok"));

        let missing_fast = ModelDefaults {
            fast: String::new(),
            ..bedrock
        };
        let rows = default_options(
            ProviderKind::Bedrock,
            "https://bedrock-runtime.us-east-1.amazonaws.com",
            &missing_fast,
            &env,
            false,
            false,
        );
        assert_eq!(rows.len(), 3, "an unresolvable capability is skipped");
        assert_eq!(rows[1].label.split(" · ").next(), Some("Balance"));
    }

    #[test]
    fn allowlist_narrows_families_and_matches_version_boundaries_and_overrides() {
        let settings = json!({"availableModels":["opus","opus-4-5"],"modelOverrides":{"claude-opus-4-5-20251101":"fixture-arn"}});
        let defaults = ModelDefaults::new(
            ProviderKind::Anthropic,
            &settings,
            &ModelEnvironment::default(),
        );
        assert!(!model_allowed("opus", &settings, &defaults));
        assert!(!model_allowed("claude-opus-4-6", &settings, &defaults));
        assert!(model_allowed(
            "claude-opus-4-5-20251101[1m]",
            &settings,
            &defaults
        ));
        assert!(model_allowed("fixture-arn", &settings, &defaults));
        assert!(!model_allowed("claude-opus-4-50", &settings, &defaults));
    }

    #[test]
    fn effort_runtime_preserves_max_for_the_wire_adapter() {
        let env = ModelEnvironment::default();
        let defaults = ModelDefaults::new(ProviderKind::Anthropic, &json!({}), &env);
        assert!(
            effort_caps(
                "custom-fixture",
                ProviderKind::Anthropic,
                "https://api.anthropic.com",
                &defaults,
                &env
            )
            .supported
        );
        assert!(
            effort_caps(
                "custom-fixture",
                ProviderKind::OpenAiChat,
                "http://127.0.0.1:9",
                &defaults,
                &env
            )
            .supports_none
        );
        assert!(
            !effort_caps(
                "custom-fixture",
                ProviderKind::Bedrock,
                "https://bedrock-runtime.us-east-1.amazonaws.com",
                &defaults,
                &env
            )
            .supported
        );
        assert!(
            !effort_caps(
                "claude-haiku-4-5",
                ProviderKind::Anthropic,
                "https://api.anthropic.com",
                &defaults,
                &env
            )
            .supported
        );
        assert_eq!(
            applied_effort(
                "custom-fixture",
                ProviderKind::Anthropic,
                Some(&json!("max")),
                &env
            )
            .as_deref(),
            Some("max")
        );
        assert_eq!(
            applied_effort(
                "claude-opus-4-6",
                ProviderKind::Anthropic,
                Some(&json!("max")),
                &env
            )
            .as_deref(),
            Some("max")
        );
    }

    /// Max is selectable if the model receives a level above High on this route.
    #[test]
    fn picker_max_support_matches_the_wire() {
        let _guard = crate::env_guard::EnvGuard::set_multiple(&[
            ("CODENESS_CHAT_EFFORT_MODE", "auto"),
            ("CLAUDE_CODE_ALWAYS_ENABLE_EFFORT", "0"),
            ("CLAUDE_CODE_DISABLE_THINKING", "0"),
            ("CLAUDE_CODE_EXTRA_BODY", "{}"),
            ("MAX_THINKING_TOKENS", ""),
        ]);
        let env = ModelEnvironment::default();
        let root = tempfile::tempdir().unwrap();
        for (kind, format, base, model) in [
            (
                ProviderKind::OpenAiChat,
                crate::config::ApiFormat::Openai,
                "https://api.openai.com/v1",
                "gpt-5.4",
            ),
            // A non-standard Chat gateway keeps the level on the wire.
            (
                ProviderKind::OpenAiChat,
                crate::config::ApiFormat::Openai,
                "http://127.0.0.1:9",
                "gateway-model",
            ),
            (
                ProviderKind::OpenAiResponses,
                crate::config::ApiFormat::OpenaiResponses,
                "https://api.openai.com/v1",
                "gpt-5.4",
            ),
            (
                ProviderKind::OpenAiResponses,
                crate::config::ApiFormat::OpenaiResponses,
                "https://api.openai.com/v1",
                "gpt-5.1",
            ),
            (
                ProviderKind::OpenAiResponses,
                crate::config::ApiFormat::OpenaiResponses,
                "http://127.0.0.1:9",
                "gpt-5.4",
            ),
            (
                ProviderKind::Gemini,
                crate::config::ApiFormat::Openai,
                "https://generativelanguage.googleapis.com",
                "gemini-2.5-pro",
            ),
            (
                ProviderKind::Anthropic,
                crate::config::ApiFormat::Anthropic,
                "https://api.anthropic.com",
                "claude-opus-4-6",
            ),
            (
                ProviderKind::Anthropic,
                crate::config::ApiFormat::Anthropic,
                "https://api.anthropic.com",
                "claude-sonnet-4-6",
            ),
            (
                ProviderKind::Anthropic,
                crate::config::ApiFormat::Anthropic,
                "https://api.anthropic.com",
                "claude-haiku-4-5",
            ),
        ] {
            let defaults = ModelDefaults::new(kind, &json!({}), &env);
            let caps = effort_caps(model, kind, base, &defaults, &env);
            let client = ApiClient::new_for_provider(
                Settings {
                    api_format: format,
                    provider: Some(kind),
                    base_url: base.into(),
                    model: model.into(),
                    max_tokens: Some(4096),
                    api_key: "picker-wire-fixture".into(),
                    bearer_auth: false,
                    headers: BTreeMap::new(),
                    config_dir: root.path().join("config"),
                    state_dir: root.path().join("config"),
                    data_dir: root.path().join("data"),
                },
                kind,
            )
            .unwrap();
            let report = client.effort_report(&RichOptions {
                reasoning_effort: Some("max".into()),
                thinking_mode: Some("adaptive".into()),
                ..RichOptions::default()
            });
            let wired_max = matches!(
                &report,
                crate::api::EffortReport::Requested(level) if matches!(level.as_str(), "max" | "xhigh")
            );
            assert_eq!(
                caps.supports_max, wired_max,
                "{kind:?}/{model} @ {base}: picker says supports_max={} but the wire reports {report:?}",
                caps.supports_max
            );
            // A `Max` offer also requires a supported level at all.
            if caps.supports_max {
                assert!(caps.supported, "{kind:?}/{model}: max without a level");
            }
        }
    }

    #[test]
    fn effort_env_parses_and_applies_one_canonical_override() {
        for (raw, label, request) in [
            (None, None, Some("low")),
            (Some(" \t"), None, Some("low")),
            (Some(" MeDIuM \t"), Some("medium"), Some("medium")),
            (Some(" AuTo "), Some("auto"), None),
            (Some(" UNset "), Some("auto"), None),
            (Some(" NoNe "), Some("none"), Some("none")),
            (Some(" MAX "), Some("max"), Some("max")),
            (Some(" +0042 "), Some("42"), Some("42")),
            (Some("-7"), Some("-7"), Some("-7")),
            (Some("0"), Some("0"), Some("0")),
            // `parseInt(str, 10)` consumes the leading digits and ignores the rest.
            (Some("42tail"), Some("42"), Some("42")),
            (Some("1.5"), Some("1"), Some("1")),
            (Some("9223372036854775808"), None, Some("low")),
        ] {
            let parsed = raw.and_then(EffortEnv::parse);
            assert_eq!(parsed.as_ref().map(EffortEnv::label), label, "{raw:?}");
            let env = ModelEnvironment(
                raw.into_iter()
                    .map(|s| ("CLAUDE_CODE_EFFORT_LEVEL".into(), s.into()))
                    .collect(),
            );
            assert_eq!(
                applied_effort(
                    "custom",
                    ProviderKind::OpenAiChat,
                    Some(&json!("low")),
                    &env
                )
                .as_deref(),
                request,
                "{raw:?}"
            );
        }
    }

    #[test]
    fn effort_env_unset_suppresses_app_and_capability_overrides_are_exact() {
        let env = ModelEnvironment(BTreeMap::from([
            ("CLAUDE_CODE_EFFORT_LEVEL".into(), "unset".into()),
            (
                "ANTHROPIC_DEFAULT_SONNET_MODEL".into(),
                "Cloud-Fixture".into(),
            ),
            (
                "ANTHROPIC_DEFAULT_SONNET_MODEL_SUPPORTED_CAPABILITIES".into(),
                "effort,max_effort".into(),
            ),
        ]));
        assert_eq!(
            applied_effort(
                "fixture",
                ProviderKind::Anthropic,
                Some(&json!("high")),
                &env
            ),
            None
        );
        assert_eq!(
            capability_override("cloud-fixture", "effort", ProviderKind::Bedrock, &env),
            Some(true)
        );
        assert_eq!(
            capability_override("cloud-fixture-extra", "effort", ProviderKind::Bedrock, &env),
            None
        );
    }

    /// `request_effort()` is the one value that seeds `registry.effort`, which
    /// every request's `RichOptions.reasoning_effort` is copied from. Pin the
    /// whole chain here: settings file < CLI flag < `CLAUDE_CODE_EFFORT_LEVEL`,
    /// with `auto`/`unset` masking the level instead of falling through, and an
    /// unparseable override falling through to the next source.
    #[test]
    fn request_effort_orders_env_over_cli_over_settings() {
        let root = tempfile::tempdir().unwrap();
        let paths = paths(root.path());
        // The canonical user settings file; `--setting-sources user,project`
        // reads it as the user source.
        write_document(
            &paths.user_settings_file(),
            &json!({ "effortLevel": "low" }),
        )
        .unwrap();
        let initial = settings(root.path(), "http://127.0.0.1:1", "chosen");

        // No flag: the settings file decides.
        let settings_only = ModelRuntime::with_paths(
            &effort_options(&["--model", "chosen"]),
            &initial,
            paths.clone(),
        )
        .unwrap();
        assert_eq!(settings_only.app_effort_level().as_deref(), Some("low"));
        assert_eq!(settings_only.request_effort().as_deref(), Some("low"));

        // A CLI flag outranks the settings file.
        let flagged = ModelRuntime::with_paths(
            &effort_options(&["--model", "chosen", "--effort", "medium"]),
            &initial,
            paths.clone(),
        )
        .unwrap();
        assert_eq!(flagged.app_effort_level().as_deref(), Some("medium"));
        assert_eq!(flagged.request_effort().as_deref(), Some("medium"));

        // The environment override outranks both, and `auto` masks them.
        {
            let _env = crate::env_guard::EnvGuard::set("CLAUDE_CODE_EFFORT_LEVEL", "max");
            assert_eq!(flagged.request_effort().as_deref(), Some("max"));
            assert_eq!(settings_only.request_effort().as_deref(), Some("max"));
        }
        {
            let _env = crate::env_guard::EnvGuard::set("CLAUDE_CODE_EFFORT_LEVEL", "auto");
            assert_eq!(flagged.request_effort(), None);
            assert_eq!(settings_only.request_effort(), None);
        }
        {
            let _env = crate::env_guard::EnvGuard::set("CLAUDE_CODE_EFFORT_LEVEL", "bogus");
            assert_eq!(
                flagged.request_effort().as_deref(),
                Some("medium"),
                "an unparseable override is not a level"
            );
            assert_eq!(settings_only.request_effort().as_deref(), Some("low"));
        }
    }

    #[test]
    fn tier_alias_cycles_fall_back_and_context_suffix_is_carried() {
        let _migration = crate::env_guard::EnvGuard::set("CODENESS_LEGACY_MODEL_MIGRATION", "1");
        let settings = json!({"modelSelection":{"balance":{"model":"opus","providerId":"b"},"quality":"sonnet"}});
        let defaults = ModelDefaults::new(
            ProviderKind::Anthropic,
            &settings,
            &ModelEnvironment::default(),
        );
        assert_eq!(defaults.resolve("sonnet[1m]"), "claude-sonnet-4-6[1m]");
        assert_eq!(defaults.resolve("best[1m]"), "claude-opus-4-6");
        assert_eq!(
            defaults.resolve("PrivateCaseSensitive"),
            "PrivateCaseSensitive"
        );
    }

    /// `getDefaultSonnetModel()` / `getDefaultOpusModel()` /
    /// `getDefaultHaikuModel()` each begin with a bare
    /// `if (process.env.ANTHROPIC_DEFAULT_*_MODEL)` (`model.ts:123/137/148`),
    /// which is a JS TRUTHINESS test: an exported-but-empty variable is falsy and
    /// the built-in default wins. Taking the empty string as a value instead
    /// produced an empty model, and `config.rs`'s `model cannot be empty` check
    /// then made an unconfigured run fatal — measured on the shipped binary with
    /// the desktop app's five empty `ANTHROPIC_DEFAULT_*_MODEL` placeholders
    /// exported, which is the shape every run of this box has.
    ///
    /// The whitespace leg is the discrimination control: `" "` is TRUTHY in JS,
    /// so it must still be taken verbatim. Filtering on `trim().is_empty()`
    /// would pass the first leg and silently break this one.
    #[test]
    fn empty_default_model_variables_fall_through_like_js_truthiness() {
        let _migration = crate::env_guard::EnvGuard::set("CODENESS_LEGACY_MODEL_MIGRATION", "1");
        let settings = json!({});
        let empty = ModelEnvironment(
            [
                ("ANTHROPIC_DEFAULT_SONNET_MODEL", ""),
                ("ANTHROPIC_DEFAULT_OPUS_MODEL", ""),
                ("ANTHROPIC_DEFAULT_HAIKU_MODEL", ""),
            ]
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect(),
        );
        let defaults = ModelDefaults::new(ProviderKind::Anthropic, &settings, &empty);
        assert_eq!(defaults.balance, "claude-sonnet-4-6");
        assert_eq!(defaults.quality, "claude-opus-4-6");
        assert_eq!(defaults.fast, "claude-haiku-4-5-20251001");
        assert_eq!(defaults.default_model(), "claude-sonnet-4-6");
        assert!(!defaults.default_model().is_empty());

        let whitespace = ModelEnvironment(
            [("ANTHROPIC_DEFAULT_SONNET_MODEL", " ")]
                .into_iter()
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                .collect(),
        );
        let defaults = ModelDefaults::new(ProviderKind::Anthropic, &settings, &whitespace);
        assert_eq!(
            defaults.balance, " ",
            "`\" \"` is truthy in JS, so it must NOT fall through to the default"
        );
    }

    #[test]
    fn signer_and_refresh_scope_requires_same_kind_route_key_and_home() {
        let root = tempfile::tempdir().unwrap();
        let settings = Settings {
            api_format: config::ApiFormat::Anthropic,
            provider: None,
            base_url: "http://127.0.0.1:1".into(),
            model: "fixture".into(),
            max_tokens: Some(4096),
            api_key: "fake-token".into(),
            bearer_auth: true,
            headers: BTreeMap::new(),
            config_dir: root.path().join("config"),
            state_dir: root.path().join("config"),
            data_dir: root.path().join("data"),
        };
        assert!(same_credential_scope(
            &settings,
            ProviderKind::Anthropic,
            &settings,
            ProviderKind::Anthropic
        ));
        let mut next = settings.clone();
        next.base_url = "http://127.0.0.1:2".into();
        assert!(!same_credential_scope(
            &settings,
            ProviderKind::Anthropic,
            &next,
            ProviderKind::Anthropic
        ));
        next = settings.clone();
        next.api_key = "fake-other".into();
        assert!(!same_credential_scope(
            &settings,
            ProviderKind::Anthropic,
            &next,
            ProviderKind::Anthropic
        ));
        assert!(!same_credential_scope(
            &settings,
            ProviderKind::Anthropic,
            &settings,
            ProviderKind::Vertex
        ));
    }

    /// `validateModel.ts:22-63` — the two refusals and every acceptance that
    /// happens before the one-token probe, with legacy's exact strings.
    #[test]
    fn validate_model_locally_pins_the_empty_and_allowlist_messages() {
        let _migration = crate::env_guard::EnvGuard::set("CODENESS_LEGACY_MODEL_MIGRATION", "1");
        let env = ModelEnvironment::default();
        assert_eq!(
            validate_model_locally("", &json!({}), ProviderKind::Anthropic, &env, false, false),
            ModelValidation::Invalid("Model name cannot be empty".to_owned())
        );
        assert_eq!(
            validate_model_locally(
                " \t ",
                &json!({}),
                ProviderKind::Anthropic,
                &env,
                false,
                false
            ),
            ModelValidation::Invalid("Model name cannot be empty".to_owned()),
            "legacy trims before the empty test (`validateModel.ts:25-31`)"
        );
        let restricted = json!({"availableModels":["claude-opus-4-6"]});
        assert_eq!(
            validate_model_locally(
                "  claude-haiku-4-5-20251001 ",
                &restricted,
                ProviderKind::Anthropic,
                &env,
                false,
                false
            ),
            ModelValidation::Invalid(
                "Model 'claude-haiku-4-5-20251001' is not in the list of available models"
                    .to_owned()
            ),
            "the message names the trimmed model (`validateModel.ts:34-39`)"
        );
        assert_eq!(
            validate_model_locally(
                "claude-opus-4-6",
                &json!({"availableModels":[]}),
                ProviderKind::Anthropic,
                &env,
                false,
                false
            ),
            ModelValidation::Invalid(
                "Model 'claude-opus-4-6' is not in the list of available models".to_owned()
            ),
            "an empty allowlist blocks every user-specified model (`modelAllowlist.ts:107-109`)"
        );
        assert_eq!(
            validate_model_locally(
                "claude-opus-4-6",
                &restricted,
                ProviderKind::Anthropic,
                &env,
                false,
                false
            ),
            ModelValidation::NeedsProbe,
            "a permitted concrete id still needs the one-token probe (`validateModel.ts:66-92`)"
        );
        assert_eq!(
            validate_model_locally(
                "Sonnet",
                &json!({"availableModels":["sonnet"]}),
                ProviderKind::Anthropic,
                &env,
                false,
                false
            ),
            ModelValidation::Valid,
            "a known alias is accepted without a request (`validateModel.ts:41-45`)"
        );
    }

    /// `validateModel.ts:41-63` — alias, custom-model option, custom gateway
    /// and cache all short-circuit ahead of the probe.
    #[test]
    fn validate_model_locally_matches_every_pre_probe_acceptance() {
        let _migration = crate::env_guard::EnvGuard::set("CODENESS_LEGACY_MODEL_MIGRATION", "1");
        let env = ModelEnvironment(BTreeMap::from([(
            "ANTHROPIC_CUSTOM_MODEL_OPTION".to_owned(),
            "prevalidated-model".to_owned(),
        )]));
        for alias in ["SONNET[1m]", "opusplan", "best"] {
            assert_eq!(
                validate_model_locally(
                    alias,
                    &json!({}),
                    ProviderKind::Anthropic,
                    &env,
                    false,
                    false
                ),
                ModelValidation::Valid,
                "{alias:?} is a known alias"
            );
        }
        assert_eq!(
            validate_model_locally(
                "prevalidated-model",
                &json!({}),
                ProviderKind::Anthropic,
                &env,
                false,
                false
            ),
            ModelValidation::Valid
        );
        assert_eq!(
            validate_model_locally(
                "Prevalidated-Model",
                &json!({}),
                ProviderKind::Anthropic,
                &env,
                false,
                false
            ),
            ModelValidation::NeedsProbe,
            "the custom-model-option comparison is exact, not case-folded (`validateModel.ts:47-50`)"
        );
        assert_eq!(
            validate_model_locally(
                "gpt-5.4",
                &json!({}),
                ProviderKind::OpenAiChat,
                &env,
                true,
                false
            ),
            ModelValidation::Valid,
            "a custom Anthropic-compatible gateway accepts arbitrary ids (`validateModel.ts:52-58`)"
        );
        assert_eq!(
            validate_model_locally(
                "cached-model",
                &json!({}),
                ProviderKind::Anthropic,
                &env,
                false,
                true
            ),
            ModelValidation::Valid
        );
        assert_eq!(
            validate_model_locally(
                "unknown-fixture",
                &json!({}),
                ProviderKind::Anthropic,
                &env,
                false,
                false
            ),
            ModelValidation::NeedsProbe
        );
    }

    /// `aliases.ts:3-18` and `context.ts:43-80`.
    #[test]
    fn is_model_alias_matches_the_legacy_list_and_disabled_context_rule() {
        let _migration = crate::env_guard::EnvGuard::set("CODENESS_LEGACY_MODEL_MIGRATION", "1");
        for alias in [
            "sonnet",
            "opus",
            "haiku",
            "best",
            "sonnet[1m]",
            "opus[1m]",
            "opusplan",
            "OPUSPLAN",
            "  Sonnet  ",
            "haiku[500k]",
        ] {
            assert!(is_model_alias(alias, false), "{alias:?} is a legacy alias");
        }
        for model in ["claude-opus-4-6", "sonnet-4-6", "", "best-model"] {
            assert!(!is_model_alias(model, false), "{model:?} is not an alias");
        }
        assert!(is_model_alias("sonnet[1m]", true));
        assert!(is_model_alias("opus[1m]", true));
        assert!(
            !is_model_alias("sonnet[500k]", true),
            "1M off makes parseModelContextSuffix return null, so [500k] stays in \
             the string and is not one of the literal [1m] entries"
        );
        assert!(!is_model_alias("sonnet[20250929]", true));
    }

    #[test]
    fn retired_family_aliases_are_not_aliases_without_migration() {
        let _migration = crate::env_guard::EnvGuard::remove("CODENESS_LEGACY_MODEL_MIGRATION");
        for alias in ["sonnet", "opus", "haiku", "fable", "sonnet[1m]", "opus[1m]"] {
            assert!(
                !is_model_alias(alias, false),
                "{alias:?} is retired and must not be a first-class alias"
            );
        }
        // Role aliases are provider-neutral and stay valid.
        assert!(is_model_alias("best", false));
        assert!(is_model_alias("plan", false));
    }

    /// `handleValidationError` (`validateModel.ts:95-148`) and
    /// `get3PFallbackSuggestion` (`:155-170`), with the provider spellings
    /// `getModelStrings()` returns (`configs.ts:37-70`).
    #[test]
    fn validation_error_text_pins_legacy_strings_and_provider_spellings() {
        let settings = json!({});
        assert_eq!(
            ModelProbeError::Authentication.text("x", ModelProvider::FirstParty, &settings),
            "Authentication failed. Please check your API credentials."
        );
        assert_eq!(
            ModelProbeError::Connection.text("x", ModelProvider::FirstParty, &settings),
            "Network error. Please check your internet connection."
        );
        assert_eq!(
            ModelProbeError::Api("bad request".to_owned()).text(
                "x",
                ModelProvider::FirstParty,
                &settings
            ),
            "API error: bad request"
        );
        assert_eq!(
            ModelProbeError::Unknown("boom".to_owned()).text(
                "x",
                ModelProvider::FirstParty,
                &settings
            ),
            "Unable to validate model: boom"
        );
        assert_eq!(
            ModelProbeError::ModelMissing.text("x", ModelProvider::Bedrock, &settings),
            "Model 'x' not found",
            "the error-body branch carries no fallback suggestion (`validateModel.ts:126-137`)"
        );
        assert_eq!(
            ModelProbeError::NotFound.text("claude-opus-4-6", ModelProvider::FirstParty, &settings),
            "Model 'claude-opus-4-6' not found",
            "firstParty has no fallback chain (`validateModel.ts:156-158`)"
        );
        assert_eq!(
            ModelProbeError::NotFound.text("claude-opus-4-6", ModelProvider::Bedrock, &settings),
            "Model 'claude-opus-4-6' not found. Try 'us.anthropic.claude-opus-4-1-20250805-v1:0' instead"
        );
        assert_eq!(
            ModelProbeError::NotFound.text(
                "claude-opus_4_6-preview",
                ModelProvider::Vertex,
                &settings
            ),
            "Model 'claude-opus_4_6-preview' not found. Try 'claude-opus-4-1@20250805' instead",
            "the underscore spelling is in the same chain (`validateModel.ts:160-162`)"
        );
        assert_eq!(
            ModelProbeError::NotFound.text("claude-sonnet-4-6", ModelProvider::Foundry, &settings),
            "Model 'claude-sonnet-4-6' not found. Try 'claude-sonnet-4-5' instead"
        );
        assert_eq!(
            ModelProbeError::NotFound.text(
                "claude-sonnet-4-5-20250929",
                ModelProvider::Vertex,
                &settings
            ),
            "Model 'claude-sonnet-4-5-20250929' not found. Try 'claude-sonnet-4@20250514' instead"
        );
        assert_eq!(
            ModelProbeError::NotFound.text("gpt-5.4", ModelProvider::Bedrock, &settings),
            "Model 'gpt-5.4' not found",
            "an unknown family gets no suggestion (`validateModel.ts:168-169`)"
        );
        let overridden =
            json!({"modelOverrides":{"claude-opus-4-1-20250805":"fixture-opus41-arn"}});
        assert_eq!(
            ModelProbeError::NotFound.text("claude-opus-4-6", ModelProvider::Bedrock, &overridden),
            "Model 'claude-opus-4-6' not found. Try 'fixture-opus41-arn' instead",
            "getModelStrings() applies modelOverrides (`modelStrings.ts:63-76`)"
        );
    }

    /// `deprecation.ts:33-101` — names, dates, provider nulls and text.
    #[test]
    fn deprecation_warning_pins_legacy_text_dates_and_provider_gaps() {
        let opus = "claude-3-opus-20240229";
        assert_eq!(
            model_deprecation_warning(Some(opus), ModelProvider::FirstParty).as_deref(),
            Some(
                "⚠ Claude 3 Opus will be retired on January 5, 2026. \
                 Consider switching to a newer model."
            )
        );
        assert_eq!(
            model_deprecation_warning(Some(opus), ModelProvider::Bedrock).as_deref(),
            Some(
                "⚠ Claude 3 Opus will be retired on January 15, 2026. \
                 Consider switching to a newer model."
            )
        );
        let sonnet = "claude-3-7-sonnet-20250219";
        assert_eq!(
            model_deprecation_warning(Some(sonnet), ModelProvider::Vertex).as_deref(),
            Some(
                "⚠ Claude 3.7 Sonnet will be retired on May 11, 2026. \
                 Consider switching to a newer model."
            )
        );
        assert_eq!(
            model_deprecation_warning(Some(sonnet), ModelProvider::Bedrock).as_deref(),
            Some(
                "⚠ Claude 3.7 Sonnet will be retired on April 28, 2026. \
                 Consider switching to a newer model."
            )
        );
        assert_eq!(
            model_deprecation_warning(Some(sonnet), ModelProvider::Foundry).as_deref(),
            Some(
                "⚠ Claude 3.7 Sonnet will be retired on February 19, 2026. \
                 Consider switching to a newer model."
            )
        );
        let haiku = "claude-3-5-haiku-20241022";
        assert_eq!(
            model_deprecation_warning(Some(haiku), ModelProvider::FirstParty).as_deref(),
            Some(
                "⚠ Claude 3.5 Haiku will be retired on February 19, 2026. \
                 Consider switching to a newer model."
            )
        );
        assert_eq!(
            model_deprecation_warning(Some(haiku), ModelProvider::Bedrock),
            None,
            "the Bedrock column is null (`deprecation.ts:52-59`)"
        );
        assert_eq!(
            model_deprecation_warning(Some(haiku), ModelProvider::Vertex),
            None
        );
        assert_eq!(
            model_deprecation_warning(Some(haiku), ModelProvider::Foundry),
            None
        );
        assert_eq!(
            model_deprecation_warning(None, ModelProvider::FirstParty),
            None
        );
        assert_eq!(
            model_deprecation_warning(Some(""), ModelProvider::FirstParty),
            None
        );
        assert_eq!(
            model_deprecation_warning(Some("claude-opus-4-6"), ModelProvider::FirstParty),
            None
        );
        assert!(
            model_deprecation_warning(Some("CLAUDE-3-OPUS-20240229"), ModelProvider::FirstParty)
                .is_some(),
            "matching is case-insensitive (`deprecation.ts:67`)"
        );
        assert_eq!(
            model_deprecation_warning(
                Some("claude-3-opus-claude-3-7-sonnet"),
                ModelProvider::Vertex
            )
            .as_deref(),
            Some(
                "⚠ Claude 3 Opus will be retired on January 5, 2026. \
                 Consider switching to a newer model."
            ),
            "the first matching entry wins (`deprecation.ts:70-80`)"
        );
        assert_eq!(
            deprecation_warning_for_kind(Some(opus), ProviderKind::Bedrock).as_deref(),
            Some(
                "⚠ Claude 3 Opus will be retired on January 15, 2026. \
                 Consider switching to a newer model."
            )
        );
        assert_eq!(
            deprecation_warning_for_kind(Some(opus), ProviderKind::Anthropic).as_deref(),
            Some(
                "⚠ Claude 3 Opus will be retired on January 5, 2026. \
                 Consider switching to a newer model."
            )
        );
        assert_eq!(
            deprecation_warning_for_kind(Some(haiku), ProviderKind::Bedrock),
            None
        );
    }

    /// `parseUserSpecifiedModelInternal` (`model.ts:525-592`) — the two live
    /// normalization rules `resolve_inner` previously missed.
    #[test]
    fn alias_resolution_drops_best_context_and_remaps_legacy_first_party_opus() {
        let _migration = crate::env_guard::EnvGuard::set("CODENESS_LEGACY_MODEL_MIGRATION", "1");
        let env = ModelEnvironment::default();
        let defaults = ModelDefaults::new(ProviderKind::Anthropic, &json!({}), &env);
        assert_eq!(defaults.resolve("sonnet[1m]"), "claude-sonnet-4-6[1m]");
        assert_eq!(
            defaults.resolve("best[1m]"),
            "claude-opus-4-6",
            "`case 'best': return getBestModel()` drops the context suffix (`model.ts:557-558`)"
        );
        assert_eq!(
            defaults.resolve("claude-opus-4-1-20250805"),
            "claude-opus-4-6",
            "first-party Opus 4.1 remaps to the current Opus default (`model.ts:563-574`)"
        );
        assert_eq!(
            defaults.resolve("CLAUDE-OPUS-4-0"),
            "claude-opus-4-6",
            "the remap compares the lowercased base model"
        );
        assert_eq!(
            defaults.resolve("claude-opus-4-20250514[1m]"),
            "claude-opus-4-6[1m]",
            "the remap carries the context suffix"
        );
        let disabled = ModelEnvironment(BTreeMap::from([(
            "CLAUDE_CODE_DISABLE_LEGACY_MODEL_REMAP".to_owned(),
            "1".to_owned(),
        )]));
        let pinned = ModelDefaults::new(ProviderKind::Anthropic, &json!({}), &disabled);
        assert_eq!(
            pinned.resolve("claude-opus-4-1-20250805"),
            "claude-opus-4-1-20250805",
            "`isLegacyModelRemapEnabled()` opts out (`model.ts:671-673`)"
        );
        let bedrock = ModelDefaults::new(ProviderKind::Bedrock, &json!({}), &env);
        assert_eq!(
            bedrock.resolve("claude-opus-4-1-20250805"),
            "claude-opus-4-1-20250805",
            "3P providers keep the pinned id (`model.ts:567`)"
        );
        assert_eq!(
            bedrock.resolve("best[1m]"),
            "us.anthropic.claude-opus-4-6-v1",
            "`best` still drops the suffix on 3P"
        );
    }

    #[test]
    fn configured_aliases_resolve_to_capabilities_or_opaque_deployments() {
        let settings = json!({
            "modelAliases": {
                "review": "quality",
                "fast-lane": "Org/Fast-v2",
                "unknown-vendor-model": "claude-opus-9-9"
            },
            "modelSelection": {"quality": "Org/Quality-v3"}
        });
        let defaults = ModelDefaults::new(
            ProviderKind::Anthropic,
            &settings,
            &ModelEnvironment::default(),
        );
        assert_eq!(defaults.resolve("review"), "Org/Quality-v3");
        assert_eq!(defaults.resolve("fast-lane"), "Org/Fast-v2");
        assert_eq!(
            defaults.resolve("unknown-vendor-model"),
            "claude-opus-9-9",
            "an explicit alias value is final even when it looks vendor-specific"
        );
        assert_eq!(defaults.resolve("claude-opus-9-9"), "claude-opus-9-9");
    }

    #[test]
    fn model_allowed_resolves_overridden_values_back_to_canonical_ids() {
        let settings = json!({
            "availableModels": ["claude-opus-4-5"],
            "modelOverrides": {"claude-opus-4-5-20251101": "fixture-arn"}
        });
        let defaults = ModelDefaults::new(
            ProviderKind::Anthropic,
            &settings,
            &ModelEnvironment::default(),
        );
        assert_eq!(
            resolve_overridden_model("fixture-arn", &settings),
            "claude-opus-4-5-20251101"
        );
        assert_eq!(
            resolve_overridden_model("unmatched", &settings),
            "unmatched"
        );
        assert_eq!(
            resolve_overridden_model("fixture-arn", &json!({"modelOverrides":"nope"})),
            "fixture-arn",
            "a non-object modelOverrides is a no-op (`modelStrings.ts:89-98`)"
        );
        assert!(model_allowed("fixture-arn", &settings, &defaults));
        assert!(model_allowed(
            "claude-opus-4-5-20251101",
            &settings,
            &defaults
        ));
    }

    #[test]
    fn model_provider_from_kind_covers_the_wire_families() {
        for kind in [
            ProviderKind::Anthropic,
            ProviderKind::OpenAiChat,
            ProviderKind::OpenAiResponses,
            ProviderKind::Gemini,
        ] {
            assert_eq!(
                ModelProvider::from_kind(kind),
                ModelProvider::FirstParty,
                "{kind:?} is legacy's firstParty outside the three provider flags"
            );
        }
        assert_eq!(
            ModelProvider::from_kind(ProviderKind::Bedrock),
            ModelProvider::Bedrock
        );
        assert_eq!(
            ModelProvider::from_kind(ProviderKind::Vertex),
            ModelProvider::Vertex
        );
    }
}
