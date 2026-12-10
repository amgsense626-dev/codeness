use super::{ModelAliasTarget, ModelTier};
use crate::{
    config::{ProviderCatalog, Settings},
    provider_types::ProviderKind,
};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::path::Path;

#[derive(Clone, Default)]
pub(crate) struct AgentModelRoutes {
    settings: Value,
    profile_id: Option<String>,
}

impl AgentModelRoutes {
    /// Keep only the live catalog binding and model policy. The same snapshot is
    /// safe to hand to detached children and summary consumers without credentials.
    pub(crate) fn catalog_settings(
        config: &Value,
        active: &Settings,
        catalog: &ProviderCatalog,
    ) -> Value {
        let kind = active
            .provider
            .unwrap_or_else(|| ProviderKind::from_format(active.api_format));
        let mut matches = catalog.providers.iter().filter(|entry| {
            entry
                .provider
                .unwrap_or_else(|| ProviderKind::from_format(entry.api_format))
                == kind
                && entry.base_url.as_deref().is_some_and(|url| {
                    !url.is_empty()
                        && url.trim_end_matches('/') == active.base_url.trim_end_matches('/')
                })
        });
        let verified = matches.next().filter(|entry| {
            matches.next().is_none()
                && catalog.current_provider_id.as_deref() == Some(entry.id.as_str())
        });
        let providers: Vec<_> = verified
            .into_iter()
            .map(|entry| {
                json!({
                    "id": entry.id, "provider": kind.as_str(), "base_url": active.base_url,
                    "model": entry.model, "saved_models": entry.saved_models
                })
            })
            .collect();
        json!({"providers":providers, "modelSelection":config["modelSelection"],
            "modelAliases":config["modelAliases"],
            "modelOverrides":config["modelOverrides"], "availableModels":config["availableModels"]})
    }

    pub(crate) fn from_settings(config: &Value, active: &Settings) -> Self {
        let kind = active
            .provider
            .unwrap_or_else(|| ProviderKind::from_format(active.api_format));
        let mut profiles = config["providers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|row| {
                let url = row["base_url"].as_str().or(config["base_url"].as_str());
                let format = row["api_format"].as_str().unwrap_or("anthropic");
                let wire = row["provider"]
                    .as_str()
                    .or(config["provider"].as_str())
                    .unwrap_or(format);
                let wire = match (
                    ProviderKind::from_name(wire),
                    ProviderKind::from_name(format),
                ) {
                    (Some(ProviderKind::OpenAiChat), Some(ProviderKind::OpenAiResponses)) => {
                        Some(ProviderKind::OpenAiResponses)
                    }
                    (wire, _) => wire,
                };
                wire == Some(kind)
                    && url.is_some_and(|url| {
                        url.trim_end_matches('/') == active.base_url.trim_end_matches('/')
                    })
            });
        let profile = profiles.next().filter(|_| profiles.next().is_none());
        let mut routes = Self {
            settings: json!({
                "modelSelection": config["modelSelection"],
                "modelAliases": config["modelAliases"],
                "modelOverrides": config["modelOverrides"],
                "availableModels": config["availableModels"]
            }),
            ..Default::default()
        };
        if let Some(row) = profile {
            routes.profile_id = row["id"].as_str().map(str::to_owned);
        }
        routes
    }

    pub(crate) fn select(
        &self,
        tier: Option<ModelTier>,
        id: Option<&str>,
        model_from_agent_selector: bool,
        parent: &str,
        kind: ProviderKind,
        config_dir: &Path,
    ) -> Result<String> {
        let model = match (tier, id) {
            (Some(_), Some(_)) => bail!("Agent request cannot specify both model and model_tier"),
            (Some(tier), None) => self.resolve_tier_for_kind(tier, parent, kind)?,
            (None, id) => self.resolve(id, parent, kind, model_from_agent_selector)?,
        };
        self.check_model_policy(&model, parent, kind, config_dir, false)?;
        Ok(model)
    }

    /// A persisted model is the deployment selected by a prior run, not a new
    /// selector. Preserve its exact spelling even if it names a reserved family,
    /// a tier, or a newly configured alias; still enforce the current policy.
    pub(crate) fn select_exact(
        &self,
        model: &str,
        parent: &str,
        kind: ProviderKind,
        config_dir: &Path,
    ) -> Result<String> {
        if model.is_empty() || model.chars().any(char::is_whitespace) {
            bail!("saved Agent deployment must be nonempty and must not contain whitespace");
        }
        self.check_model_policy(model, parent, kind, config_dir, true)?;
        Ok(model.to_owned())
    }

    fn check_model_policy(
        &self,
        model: &str,
        parent: &str,
        kind: ProviderKind,
        config_dir: &Path,
        exact: bool,
    ) -> Result<()> {
        if model != parent {
            let allowed = if kind.is_anthropic_messages() {
                // An exact deployment may have acquired an alias since its
                // original run. That alias must not turn a different literal
                // into an allowed deployment through the native equivalence
                // check. Retain native family/modelOverrides policy semantics.
                let mut policy = std::borrow::Cow::Borrowed(&self.settings);
                if exact && let Some(object) = policy.to_mut().as_object_mut() {
                    object.remove("modelAliases");
                }
                crate::model_runtime::user_model_allowed(model, &policy, kind, config_dir)
            } else {
                crate::model_runtime::compat_deployment_allowed(model, &self.settings)
            };
            if !allowed {
                bail!("Agent model '{model}' is not allowed by the session's model policy");
            }
        }
        Ok(())
    }

    pub(crate) fn without_parent(
        &self,
        tier: Option<ModelTier>,
        id: Option<&str>,
        active: &Settings,
    ) -> Result<String> {
        let kind = active
            .provider
            .unwrap_or_else(|| ProviderKind::from_format(active.api_format));
        let parent = if tier.is_some() || id.is_some() {
            active.model.as_str()
        } else {
            ""
        };
        let select = |tier, id| self.select(tier, id, true, parent, kind, &active.config_dir);
        let model = select(tier, id)?;
        let model = if model.is_empty() && tier != Some(ModelTier::Balance) {
            select(Some(ModelTier::Balance), None)?
        } else {
            model
        };
        if model.is_empty() {
            bail!(
                "No model configured for this compatible provider. Set --model, a provider model, or a model tier mapped to a deployment on this provider."
            );
        }
        Ok(model)
    }

    fn mapped_model(&self, tier: ModelTier) -> Result<Option<String>> {
        let tier_name = tier.as_str();
        let setting = &self.settings["modelSelection"][tier_name];
        if setting.is_null() {
            return Ok(None);
        }
        if let Some(provider) = setting.get("providerId") {
            let provider = provider
                .as_str()
                .filter(|id| !id.is_empty())
                .with_context(|| format!("Agent tier '{tier_name}' has an invalid providerId"))?;
            if Some(provider) != self.profile_id.as_deref() {
                bail!(
                    "Agent tier '{tier_name}' selects a different or unverified provider; specify a model on the current provider instead"
                );
            }
        }
        let model = setting
            .as_str()
            .or_else(|| setting.get("model")?.as_str())
            .filter(|id| {
                !id.is_empty() && !id.chars().any(|ch| ch.is_whitespace() || ch.is_control())
            })
            .with_context(|| {
                format!("Agent tier '{tier_name}' must map to a non-empty model ID")
            })?;
        Ok(Some(model.to_owned()))
    }

    pub(crate) fn resolve_tier(&self, tier: ModelTier, parent: &str) -> Result<String> {
        self.resolve_tier_for_kind(tier, parent, ProviderKind::Anthropic)
    }

    fn resolve_tier_for_kind(
        &self,
        tier: ModelTier,
        parent: &str,
        kind: ProviderKind,
    ) -> Result<String> {
        self.resolve_tier_inner(tier, parent, kind)
    }

    fn resolve_tier_inner(
        &self,
        tier: ModelTier,
        parent: &str,
        kind: ProviderKind,
    ) -> Result<String> {
        let Some(mapped) = self.mapped_model(tier)? else {
            return Ok(parent.to_owned());
        };
        if mapped.eq_ignore_ascii_case("inherit") {
            return Ok(parent.to_owned());
        }
        if !kind.is_anthropic_messages() {
            return Ok(mapped);
        }
        // `modelSelection.<tier>` names a deployment, not another alias. A
        // deployment literally named "fast" must stay "fast" even though
        // `fast` is also a capability name.
        Ok(mapped)
    }

    pub(crate) fn resolve(
        &self,
        reference: Option<&str>,
        parent: &str,
        kind: ProviderKind,
        model_from_agent_selector: bool,
    ) -> Result<String> {
        let Some(reference) = reference.filter(|id| !id.eq_ignore_ascii_case("inherit")) else {
            return Ok(parent.to_owned());
        };
        let (base, suffix) = super::split_context_suffix(reference);
        // An explicitly configured alias always wins. Legacy migration may
        // translate an unconfigured Agent selector, while a deployment picked
        // directly by the runtime keeps its spelling under that same switch.
        let target = match super::configured_alias(&self.settings, base) {
            None if super::is_reserved_legacy_family_name(base) => {
                let tier = super::legacy_capability(base).with_context(|| format!(
                    "Agent model '{reference}' is a retired model-family name; configure a modelAliases key or use modelTier: fast|balance|quality"
                ))?;
                if model_from_agent_selector {
                    // Legacy definitions migrated the model field to a tier,
                    // including names such as sonnet[1m]. The tier mapping
                    // supplies the complete deployment and its context suffix.
                    return self.resolve_tier_inner(tier, parent, kind);
                }
                None
            }
            target => target,
        };
        let model = match target {
            Some(ModelAliasTarget::Tier(tier)) => self.resolve_tier_inner(tier, parent, kind)?,
            Some(ModelAliasTarget::Best) => {
                self.resolve_tier_inner(ModelTier::Quality, parent, kind)?
            }
            Some(ModelAliasTarget::Plan) => {
                self.resolve_tier_inner(ModelTier::Balance, parent, kind)?
            }
            Some(ModelAliasTarget::Model { model, .. }) => model,
            None => base.to_owned(),
        };
        let model = super::with_context(&model, suffix);
        Ok(crate::agents::bedrock_inherit_parent_region_prefix(
            &model,
            reference,
            crate::agents::bedrock_region_prefix(parent),
            kind,
        ))
    }
}


























































































































































































































































































 
