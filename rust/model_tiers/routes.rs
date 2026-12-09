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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn settings() -> Settings {
        Settings {
            api_format: crate::config::ApiFormat::Anthropic,
            provider: Some(ProviderKind::Anthropic),
            base_url: "https://example.invalid".into(),
            model: "Parent/Model".into(),
            max_tokens: None,
            api_key: "fixture".into(),
            bearer_auth: false,
            headers: Default::default(),
            config_dir: std::path::PathBuf::new(),
            state_dir: std::path::PathBuf::new(),
            data_dir: std::path::PathBuf::new(),
        }
    }

    #[test]
    fn agent_model_names_are_opaque_until_an_alias_is_configured() {
        let _migration = crate::env_guard::EnvGuard::remove("CODENESS_LEGACY_MODEL_MIGRATION");
        let routes = AgentModelRoutes::from_settings(
            &json!({
                "modelSelection": {
                    "fast": "Org/Fast",
                    "balance": "Org/Balance",
                    "quality": "Org/Quality"
                }
            }),
            &settings(),
        );
        for reference in ["claude-opus-4-1-20250805", "Lab/Custom:V2", "fast"] {
            assert_eq!(
                routes
                    .resolve(
                        Some(reference),
                        "Parent/Model",
                        ProviderKind::Anthropic,
                        false
                    )
                    .unwrap(),
                reference,
                "{reference} must not be rewritten without a configured alias"
            );
        }
        for retired in ["haiku", "sonnet[1m]", "fable"] {
            assert!(
                routes
                    .resolve(
                        Some(retired),
                        "Parent/Model",
                        ProviderKind::Anthropic,
                        false
                    )
                    .is_err(),
                "{retired} must be refused until the migration switch is on"
            );
        }
    }

    #[test]
    fn configured_aliases_support_capabilities_and_opaque_models() {
        let routes = AgentModelRoutes::from_settings(
            &json!({
                "modelAliases": {
                    "review": "quality",
                    "fast-lane": "Org/Fast-v2"
                },
                "modelSelection": {"quality": "Org/Quality-v3"}
            }),
            &settings(),
        );
        assert_eq!(
            routes
                .resolve(
                    Some("review"),
                    "Parent/Model",
                    ProviderKind::Anthropic,
                    false
                )
                .unwrap(),
            "Org/Quality-v3"
        );
        assert_eq!(
            routes
                .resolve(
                    Some("fast-lane"),
                    "Parent/Model",
                    ProviderKind::Anthropic,
                    false
                )
                .unwrap(),
            "Org/Fast-v2"
        );
    }

    #[test]
    fn custom_model_ids_remain_literal_and_unmapped_tiers_inherit() {
        let _migration = crate::env_guard::EnvGuard::remove("CODENESS_LEGACY_MODEL_MIGRATION");
        // `model` is an opaque deployment reference; only `model_tier` (or a
        // configured alias) selects a capability.
        let routes = AgentModelRoutes::from_settings(&json!({}), &settings());
        assert_eq!(
            routes
                .resolve(
                    Some("Org/Custom:Suffix"),
                    "Parent/Model",
                    ProviderKind::Anthropic,
                    false
                )
                .unwrap(),
            "Org/Custom:Suffix"
        );
        assert!(
            routes
                .resolve(
                    Some("sonnet"),
                    "Parent/Model",
                    ProviderKind::Anthropic,
                    false
                )
                .is_err()
        );
        // A capability name in `model` is not silently expanded: only
        // `model_tier` selects a capability.
        assert_eq!(
            routes
                .resolve(
                    Some("balance"),
                    "Parent/Model",
                    ProviderKind::Anthropic,
                    false
                )
                .unwrap(),
            "balance"
        );
    }

    #[test]
    fn exact_deployments_keep_reserved_and_alias_spellings() {
        let _migration = crate::env_guard::EnvGuard::remove("CODENESS_LEGACY_MODEL_MIGRATION");
        let routes = AgentModelRoutes::from_settings(
            &json!({
                "modelAliases":{"haiku":"changed", "opaque":"quality"},
                "modelSelection":{"quality":"different"}
            }),
            &settings(),
        );
        for kind in [ProviderKind::Anthropic, ProviderKind::OpenAiChat] {
            for deployment in ["haiku", "sonnet[1m]", "quality", "opaque", "inherit", "Lab/Opaque:V2"] {
                assert_eq!(
                    routes.select_exact(deployment, "current-parent", kind, Path::new("")).unwrap(),
                    deployment,
                );
            }
        }
    }

    #[test]
    fn exact_deployments_enforce_current_policy_without_alias_authorization() {
        let routes = AgentModelRoutes::from_settings(
            &json!({
                "availableModels":["Lab/Allowed"],
                "modelAliases":{"Lab/Blocked":"Lab/Allowed"},
                "modelOverrides":{"Lab/Blocked":"Lab/Allowed"}
            }),
            &settings(),
        );
        for kind in [ProviderKind::OpenAiChat, ProviderKind::OpenAiResponses, ProviderKind::Gemini] {
            assert_eq!(
                routes.select_exact("Lab/Allowed", "current-parent", kind, Path::new("")).unwrap(),
                "Lab/Allowed",
            );
            for blocked in ["Lab/Blocked", "lab/allowed", "Lab/Allowed-v2"] {
                assert!(routes.select_exact(blocked, "current-parent", kind, Path::new("")).is_err());
            }
            // Match the normal selector's parent inheritance exemption; a saved
            // child gets this only when it is still the current parent model.
            assert_eq!(
                routes.select_exact("current-parent", "current-parent", kind, Path::new("")).unwrap(),
                "current-parent",
            );
        }
        let native = AgentModelRoutes::from_settings(
            &json!({
                "availableModels":["AllowedDeployment"],
                "modelAliases":{"BlockedDeployment":"AllowedDeployment"}
            }),
            &settings(),
        );
        assert!(native.select_exact("BlockedDeployment", "current-parent", ProviderKind::Anthropic, Path::new("")).is_err());
        assert_eq!(native.select_exact("AllowedDeployment", "current-parent", ProviderKind::Anthropic, Path::new("")).unwrap(), "AllowedDeployment");
        for invalid in ["", "bad model", "\n"] {
            assert!(native.select_exact(invalid, "current-parent", ProviderKind::Anthropic, Path::new("")).is_err());
        }
    }

    #[test]
    fn bedrock_region_inheritance_reads_the_original_spec_not_the_resolved_alias() {
        let routes = AgentModelRoutes::from_settings(
            &json!({
                "modelAliases": {
                    "child": {"model": "us.anthropic.child-deployment"}
                }
            }),
            &settings(),
        );
        assert_eq!(
            routes
                .resolve(
                    Some("child"),
                    "eu.anthropic.parent-deployment",
                    ProviderKind::Bedrock,
                    false
                )
                .unwrap(),
            "eu.anthropic.child-deployment",
            "the alias itself carries no region, so the parent's region must apply \
             to the deployment it selected"
        );
    }

    #[test]
    fn retired_family_names_are_rejected_until_the_migration_switch_is_on() {
        let _migration = crate::env_guard::EnvGuard::remove("CODENESS_LEGACY_MODEL_MIGRATION");
        let routes = AgentModelRoutes::from_settings(
            &json!({"modelSelection": {"balance": "Org/Balance"}}),
            &settings(),
        );
        assert!(
            routes
                .resolve(
                    Some("sonnet"),
                    "Parent/Model",
                    ProviderKind::Anthropic,
                    false
                )
                .is_err(),
            "without migration a retired family name is refused, not sent verbatim"
        );
        drop(_migration);
        let _migration = crate::env_guard::EnvGuard::set("CODENESS_LEGACY_MODEL_MIGRATION", "1");
        assert_eq!(
            routes
                .resolve(
                    Some("sonnet"),
                    "Parent/Model",
                    ProviderKind::Anthropic,
                    false
                )
                .unwrap(),
            "sonnet",
            "a runtime deployment override stays opaque under migration"
        );
        assert_eq!(
            routes
                .resolve(
                    Some("sonnet[1m]"),
                    "Parent/Model",
                    ProviderKind::Anthropic,
                    true
                )
                .unwrap(),
            "Org/Balance",
        );
        assert_eq!(
            routes
                .resolve(
                    Some("balance"),
                    "Parent/Model",
                    ProviderKind::Anthropic,
                    false
                )
                .unwrap(),
            "balance",
            "the opaque model field never expands a capability name"
        );
    }
}
