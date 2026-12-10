mod routes;

use serde_json::Value;

pub(crate) use routes::AgentModelRoutes;

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum ModelTier {
    Fast,
    Balance,
    Quality,
}

impl ModelTier {
    pub const ALL: [Self; 3] = [Self::Fast, Self::Balance, Self::Quality];

    pub fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        Self::ALL
            .into_iter()
            .find(|tier| tier.as_str().eq_ignore_ascii_case(value))
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Balance => "balance",
            Self::Quality => "quality",
        }
    }

    pub fn header(self) -> &'static str {
        match self {
            Self::Fast => "Choose the model for the fast tier.",
            Self::Balance => "Choose the model for the balance tier.",
            Self::Quality => "Choose the model for the quality tier.",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Fast => "Fast",
            Self::Balance => "Balance",
            Self::Quality => "Quality",
        }
    }
}

/// A provider-neutral target named by an Agent or settings alias.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ModelAliasTarget {
    Tier(ModelTier),
    Best,
    Plan,
    Model {
        model: String,
        tier: Option<ModelTier>,
    },
}

impl ModelAliasTarget {
    pub(crate) fn tier(&self) -> Option<ModelTier> {
        match self {
            Self::Tier(tier) => Some(*tier),
            Self::Best => Some(ModelTier::Quality),
            Self::Plan => Some(ModelTier::Balance),
            Self::Model { tier, .. } => *tier,
        }
    }
}

/// The opt-in switch for reading the pre-capability model vocabulary.
///
/// `fast`, `balance`, and `quality` are the product vocabulary. The four
/// former vendor-family names (`opus`, `sonnet`, `haiku`, `fable`) are only
/// understood when this switch is set, and only by the migration boundary in
/// this module. Nothing in normal selection, display, or Agent parsing calls
/// the legacy table while it is off.
pub(crate) fn legacy_model_migration_enabled() -> bool {
    std::env::var("CODENESS_LEGACY_MODEL_MIGRATION")
        .ok()
        .is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
}

/// Whether a reference is one of the reserved pre-capability family names.
/// The route resolves configured aliases before using this check to offer a
/// migration hint for otherwise ambiguous references.
pub(crate) fn is_reserved_legacy_family_name(reference: &str) -> bool {
    matches!(
        split_context_suffix(reference)
            .0
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "haiku" | "sonnet" | "opus" | "fable"
    )
}

/// A capability-first display label for a model reference. Capability names and
/// configured aliases render as their intent; a concrete deployment ID renders
/// through the attribution table and falls back to its literal text.
pub(crate) fn render_capability_label(reference: &str) -> String {
    let (base, suffix) = split_context_suffix(reference);
    let label = if let Some(tier) = ModelTier::parse(base) {
        tier.display_name().to_owned()
    } else if let Some(tier) = crate::model_catalog::tier_for_builtin_id(base) {
        tier.display_name().to_owned()
    } else {
        match role_alias(base) {
            Some(ModelAliasTarget::Best) => "Best".to_owned(),
            Some(ModelAliasTarget::Plan) => "Plan".to_owned(),
            _ => crate::attribution::public_model_display_name(base, false)
                .unwrap_or_else(|| base.to_owned()),
        }
    };
    with_context(&label, suffix)
}

/// Resolve a user-configured alias before consulting the legacy compatibility
/// table. A model-alias value is either a capability name or a concrete
/// deployment ID. The object form can declare a capability for an opaque ID.
pub(crate) fn configured_alias(settings: &Value, name: &str) -> Option<ModelAliasTarget> {
    let aliases = settings.get("modelAliases")?.as_object()?;
    let (_, value) = aliases
        .iter()
        .find(|(alias, _)| alias.eq_ignore_ascii_case(name.trim()))?;
    if let Some(value) = value.as_str() {
        return alias_value(value, None);
    }
    let object = value.as_object()?;
    let model = object.get("model")?.as_str()?.trim();
    if model.is_empty() {
        return None;
    }
    let tier = object
        .get("tier")
        .and_then(Value::as_str)
        .and_then(ModelTier::parse);
    Some(ModelAliasTarget::Model {
        model: model.to_owned(),
        tier: tier.or_else(|| {
            legacy_model_migration_enabled()
                .then(|| legacy_capability_explicit(model))
                .flatten()
        }),
    })
}

fn alias_value(value: &str, declared_tier: Option<ModelTier>) -> Option<ModelAliasTarget> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if let Some(tier) = ModelTier::parse(value) {
        return Some(ModelAliasTarget::Tier(tier));
    }
    if let Some(role) = role_alias(value) {
        return Some(role);
    }
    if legacy_model_migration_enabled()
        && let Some(target) = legacy_alias(value)
    {
        return Some(target);
    }
    Some(ModelAliasTarget::Model {
        model: value.to_owned(),
        tier: declared_tier,
    })
}

/// Resolve a global CLI/model-runtime alias. This is the single compatibility
/// boundary for legacy family names; Agent definitions resolve only
/// [`configured_alias`] so their `model` field stays opaque.
pub(crate) fn model_alias(settings: &Value, name: &str) -> Option<ModelAliasTarget> {
    configured_alias(settings, name).or_else(|| {
        let name = name.trim();
        if is_reserved_legacy_family_name(name) {
            // Never silently drop a retired family name. Without the explicit
            // migration switch it is not a capability and not an alias: the
            // caller reports the migration hint instead of sending the bare
            // word as a deployment ID.
            return legacy_model_migration_enabled()
                .then(|| legacy_alias(name))
                .flatten();
        }
        ModelTier::parse(name)
            .map(ModelAliasTarget::Tier)
            .or_else(|| role_alias(name))
    })
}

/// Role aliases describe intent, not a vendor model family.
fn role_alias(reference: &str) -> Option<ModelAliasTarget> {
    match split_context_suffix(reference)
        .0
        .to_ascii_lowercase()
        .as_str()
    {
        "best" => Some(ModelAliasTarget::Best),
        "plan" => Some(ModelAliasTarget::Plan),
        // `opusplan` is a plan-mode role in the legacy CLI, not a model
        // family: keep resolving it without the retired-family switch.
        "opusplan" => Some(ModelAliasTarget::Plan),
        _ => None,
    }
}

/// Find the capability declared for a concrete deployment. This keeps command
/// capability checks independent of model-name parsing.
pub(crate) fn configured_capability_for_model(settings: &Value, model: &str) -> Option<ModelTier> {
    let model = model.trim();
    if let Some(tier) = ModelTier::parse(model) {
        return Some(tier);
    }
    if let Some(aliases) = settings.get("modelAliases").and_then(Value::as_object) {
        for (alias, value) in aliases {
            if alias.eq_ignore_ascii_case(model)
                && let Some(target) = configured_alias(settings, alias)
                && let Some(tier) = target.tier()
            {
                return Some(tier);
            }
            if value
                .get("model")
                .and_then(Value::as_str)
                .is_some_and(|configured| configured == model)
                && let Some(tier) = value
                    .get("tier")
                    .and_then(Value::as_str)
                    .and_then(ModelTier::parse)
            {
                return Some(tier);
            }
        }
    }
    if let Some(selection) = settings.get("modelSelection").and_then(Value::as_object) {
        for tier in ModelTier::ALL {
            let value = &selection[tier.as_str()];
            let configured = value
                .as_str()
                .or_else(|| value.get("model").and_then(Value::as_str));
            if configured.is_some_and(|configured| configured == model) {
                return Some(tier);
            }
        }
    }
    None
}

/// Map a retired model family name or deployment ID to a capability, but only
/// when the explicit migration switch is on.
pub(crate) fn legacy_capability(reference: &str) -> Option<ModelTier> {
    legacy_model_migration_enabled()
        .then(|| legacy_capability_explicit(reference))
        .flatten()
}

/// The migration-only mapping. Callers outside the migration boundary must
/// not use this directly.
pub(crate) fn legacy_capability_explicit(reference: &str) -> Option<ModelTier> {
    let base = split_context_suffix(reference).0.to_ascii_lowercase();
    match base.as_str() {
        "haiku" | "sonnet" | "opus" | "fable" | "best" | "opusplan" => {
            legacy_alias(reference).and_then(|target| target.tier())
        }
        _ => {
            let family_prefix = base.starts_with("haiku-")
                || base.starts_with("sonnet-")
                || base.starts_with("opus-")
                || base.starts_with("fable-");
            let vendor_id = base.starts_with("claude-")
                || base.starts_with("anthropic.claude-")
                || base.contains(".anthropic.claude-");
            if !family_prefix && !vendor_id {
                return None;
            }
            family_from_tokens(&base)
        }
    }
}

/// The old vendor aliases are kept here so Agent parsing, command display and
/// model runtime selection do not each maintain their own name tables.
fn legacy_alias(reference: &str) -> Option<ModelAliasTarget> {
    let (base, _) = split_context_suffix(reference);
    match base.to_ascii_lowercase().as_str() {
        "haiku" => Some(ModelAliasTarget::Tier(ModelTier::Fast)),
        "sonnet" => Some(ModelAliasTarget::Tier(ModelTier::Balance)),
        // Fable has no capability declaration in existing configuration. The
        // frontier family is treated as Quality so old files remain loadable.
        "opus" | "fable" => Some(ModelAliasTarget::Tier(ModelTier::Quality)),
        "best" => Some(ModelAliasTarget::Best),
        "opusplan" => Some(ModelAliasTarget::Plan),
        _ => legacy_capability_for_vendor_id(reference),
    }
}

pub(crate) fn is_legacy_alias(reference: &str) -> bool {
    let base = split_context_suffix(reference).0.to_ascii_lowercase();
    // Role aliases describe intent and remain valid without the migration
    // switch. Only the retired vendor-family names are gated.
    matches!(base.as_str(), "best" | "plan" | "opusplan")
        || (legacy_model_migration_enabled()
            && matches!(base.as_str(), "haiku" | "sonnet" | "opus" | "fable"))
}

pub(crate) fn is_legacy_alias_literal(reference: &str) -> bool {
    let reference = reference.trim().to_ascii_lowercase();
    matches!(reference.as_str(), "best" | "plan" | "opusplan")
        || (legacy_model_migration_enabled()
            && matches!(
                reference.as_str(),
                "haiku" | "sonnet" | "opus" | "fable" | "sonnet[1m]" | "opus[1m]" | "fable[1m]"
            ))
}

/// The retired family names still need family-aware allowlist narrowing even
/// when they are not accepted as aliases without the migration switch.
pub(crate) fn is_legacy_family_literal(reference: &str) -> bool {
    matches!(
        split_context_suffix(reference)
            .0
            .to_ascii_lowercase()
            .as_str(),
        "haiku" | "sonnet" | "opus" | "fable"
    )
}

fn legacy_capability_for_vendor_id(reference: &str) -> Option<ModelAliasTarget> {
    let base = split_context_suffix(reference).0.to_ascii_lowercase();
    let family_prefix = base.starts_with("haiku-")
        || base.starts_with("sonnet-")
        || base.starts_with("opus-")
        || base.starts_with("fable-");
    let vendor_id = base.starts_with("claude-")
        || base.starts_with("anthropic.claude-")
        || base.contains(".anthropic.claude-");
    if !family_prefix && !vendor_id {
        return None;
    }
    // A versioned vendor ID is a concrete deployment, not an alias for the
    // tier default. Keep its text and attach the inferred capability. The
    // text is kept WHOLE, marker included: an alias that declares
    // `claude-opus-4-6[1m]` must not lose its 1M declaration here, or every
    // downstream window/beta decision reads the 200k default. Callers that
    // resolve against a caller-supplied marker re-apply it through
    // `with_context`, which no-ops when one is already present.
    family_from_tokens(&base).map(|tier| ModelAliasTarget::Model {
        model: reference.trim().to_owned(),
        tier: Some(tier),
    })
}

/// Older first-party Quality IDs that legacy may remap. The provider adapter
/// decides whether remapping is enabled for the active route.
pub(crate) fn legacy_remap_capability(reference: &str) -> Option<ModelTier> {
    let base = split_context_suffix(reference).0.to_ascii_lowercase();
    matches!(
        base.as_str(),
        "claude-opus-4-20250514"
            | "claude-opus-4-1-20250805"
            | "claude-opus-4-0"
            | "claude-opus-4-1"
    )
    .then_some(ModelTier::Quality)
}

fn family_from_tokens(lower: &str) -> Option<ModelTier> {
    let tokens: Vec<&str> = lower
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect();
    let family = |name: &str| tokens.iter().any(|token| *token == name);
    let known_version = tokens.iter().any(|token| {
        token
            .parse::<u32>()
            .is_ok_and(|version| (3..=4).contains(&version))
    });
    if family("fable") {
        Some(ModelTier::Quality)
    } else if !known_version {
        None
    } else if family("haiku") {
        Some(ModelTier::Fast)
    } else if family("sonnet") {
        Some(ModelTier::Balance)
    } else if family("opus") {
        Some(ModelTier::Quality)
    } else {
        None
    }
}

/// Split a trailing numeric context marker such as `[1m]`.
pub(crate) fn split_context_suffix(reference: &str) -> (&str, &str) {
    let reference = reference.trim();
    if !reference.ends_with(']') {
        return (reference, "");
    }
    let Some(index) = reference.rfind('[') else {
        return (reference, "");
    };
    let content = &reference[index + 1..reference.len() - 1];
    let digits = content
        .strip_suffix(['k', 'K', 'm', 'M'])
        .unwrap_or(content);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return (reference, "");
    }
    (&reference[..index], &reference[index..])
}

/// The token count a `[<n>]`/`[<n>k]`/`[<n>m]` marker names, or `None` for a
/// model without one (or with a non-numeric marker such as `[bogus]`).
///
/// This is the one parser for the marker's NUMBER; callers still decide
/// whether to honour it (auto-compact keeps legacy's
/// `CLAUDE_CODE_DISABLE_1M_CONTEXT` gate, the footer's capacity line does
/// not), so the two cannot disagree about what `[1.5m]` means.
pub(crate) fn context_suffix_tokens(model: &str) -> Option<u64> {
    let (base, suffix) = split_context_suffix(model);
    if base.trim().is_empty() || suffix.is_empty() {
        return None;
    }
    let content = &suffix[1..suffix.len() - 1];
    let (digits, multiplier) = if let Some(digits) = content.strip_suffix(['m', 'M']) {
        (digits, 1_000_000u64)
    } else if let Some(digits) = content.strip_suffix(['k', 'K']) {
        (digits, 1_000u64)
    } else {
        (content, 1u64)
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(multiplier))
        .filter(|n| *n > 0)
}

/// Append an Agent-requested context marker to a configured default unless the
/// mapping already selected a context. Provider adapters decide what the marker
/// means on their wire.
pub(crate) fn with_context(model: &str, suffix: &str) -> String {
    if suffix.is_empty() || !split_context_suffix(model).1.is_empty() {
        model.to_owned()
    } else {
        format!("{model}{suffix}")
    }
}









































































































































 
