//! Model metadata catalog.
//!
//! Phases 2 and 3 make the catalog authoritative for the call sites wired so
//! far:
//!
//! * `compact.rs` resolves context window, max-output limits and the thinking
//!   budget ceiling through [`ModelCatalog::lookup`], so a model the table does
//!   not know gets the provider's conservative default rather than a duplicated
//!   in-module family table.
//! * `structured_io.rs` answers `model_supports_adaptive_thinking` from
//!   [`ModelCatalog::lookup_known`]; only an unknown id falls back to the
//!   legacy heuristic (whose Anthropic default is `true`, unlike the
//!   conservative default here).
//! * `providers.rs` (effort, thinking support/adaptive, thinking budget) and
//!   `api.rs` (the `standard_beta` / 1M-context beta gates) keep the Phase 1
//!   wiring: catalog first, legacy predicate as the unknown-id fallback.
//!
//! Unknown ids deliberately do not inherit a family from a substring:
//! `my-opus-4-6-clone` is unknown, while `claude-opus-4-6-20260101`,
//! `us.anthropic.claude-opus-4-6-v1:0` and `claude-sonnet-4-5@20250929` are
//! recognised through explicit version/provider suffix handling. When a caller
//! needs an answer for an unknown id it should use
//! [`ModelCatalog::default_descriptor`] (via [`ModelCatalog::lookup`]) instead
//! of re-testing model-family substrings in the caller.
//!
//! # Phase 3 call sites
//!
//! Phase 3 routes every feature gate below through
//! [`capability_or_else`], which is the single catalog-first / legacy-fallback
//! seam. A known id answers from the provider-adjusted descriptor; an unknown
//! id runs the retained legacy branch unchanged.
//!
//! * `api.rs`: `model_supports_isp`, `model_supports_context_management`,
//!   `model_supports_structured_outputs`, `vertex_model_supports_web_search`,
//!   `is_fast_mode_supported_by_model`.
//! * `tools/file_tools.rs`: `file_read_mitigation_included`,
//!   `is_pdf_supported`.
//! * `tool_discovery.rs`: `model_supports_tool_search`.
//! * `commands.rs`: `advisor_model_capable` (the configured-tier check stays
//!   ahead of the catalog as the user override).
//!
//! # Remaining call sites (NOT migrated in this phase)
//!
//! These still branch on model-family substrings and are intentionally left
//! untouched here; each should move to a capability bit when its owner module
//! is next opened:
//!
//! * `api.rs` fast-mode pricing (`contains("sonnet")`, test-only).
//! * `model_runtime.rs` fast-mode notice (`contains("opus-4-6")`) and
//!   `fallback_suggestion`'s family order.
//! * `prompt_environment.rs::get_knowledge_cutoff` family table.
//! * `providers.rs::known_non_reasoning_openai_model` and the legacy
//!   `legacy_thinking_*` helpers retained as unknown-id fallbacks/oracles.
//!
//! [`install`] is the single upgrade seam. `main.rs` does not need to call it;
//! with nothing installed [`catalog`] serves the built-in table.

use std::sync::OnceLock;

use crate::model_tiers::ModelTier;
use crate::provider_types::ProviderKind;

/// Capability bits used by the legacy gates this phase wires.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ModelCapabilities {
    /// `providers::supports_effort`.
    pub(crate) effort: bool,
    /// `providers::thinking_parameters` — thinking supported on this provider.
    pub(crate) thinking: bool,
    /// `providers::thinking_parameters` — the `{type:'adaptive'}` branch.
    pub(crate) adaptive_thinking: bool,
    /// `api::model_supports_isp` first-party arm (`!contains("claude-3-")`).
    pub(crate) isp: bool,
    /// The Bedrock/Vertex arm of `model_supports_isp`
    /// (`opus-4`/`sonnet-4`, which does NOT include Haiku 4.5).
    pub(crate) isp_third_party: bool,
    /// `api::model_supports_context_management`.
    pub(crate) context_management: bool,
    /// The Bedrock/Vertex arm of `model_supports_context_management`
    /// (`opus-4`/`sonnet-4`/`haiku-4`, which includes Haiku 4.5).
    pub(crate) context_management_third_party: bool,
    /// `api::model_supports_structured_outputs`.
    pub(crate) structured_outputs: bool,
    /// `api::vertex_model_supports_web_search`.
    pub(crate) web_search: bool,
    /// `tools::file_tools::is_pdf_supported`.
    pub(crate) pdf: bool,
    /// `tools::file_tools::file_read_mitigation_included` (the cyber-risk
    /// reminder is included unless this model is exempt).
    pub(crate) file_read_mitigation: bool,
    /// `tool_discovery` model gate (`legacy: !contains("haiku")`).
    pub(crate) tool_search: bool,
    /// `api::model_betas` prompt-caching-scope gate (first-party).
    pub(crate) prompt_cache: bool,
    /// `api::is_fast_mode_supported_by_model`.
    pub(crate) fast_mode: bool,
    /// `commands::model_supports_advisor`.
    pub(crate) advisor: bool,
    /// Extra gate: legacy only offers thinking on Bedrock/Vertex for the
    /// `opus-4`/`sonnet-4` families.
    pub(crate) thinking_third_party: bool,
    /// Extra gate: legacy's `!canonical.contains("haiku")` base beta.
    pub(crate) standard_beta: bool,
    /// Extra gate: legacy's `canonical.contains("claude-")` 1M beta.
    pub(crate) one_million_context: bool,
}

/// USD per million tokens, mirroring `api::ModelCosts`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ModelPricing {
    pub(crate) input_tokens: f64,
    pub(crate) output_tokens: f64,
    pub(crate) prompt_cache_write_tokens: f64,
    pub(crate) prompt_cache_read_tokens: f64,
    pub(crate) web_search_requests: f64,
}

/// Provider-neutral model metadata. `capabilities` are as seen by the provider
/// passed to [`ModelCatalog::lookup_known`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ModelDescriptor {
    pub(crate) capabilities: ModelCapabilities,
    pub(crate) context_window: u64,
    pub(crate) max_output_default: u64,
    pub(crate) max_output_upper: u64,
    /// Legacy thinking-budget ceiling (`thinking_parameters`' `upper_limit`).
    pub(crate) thinking_budget_upper: u64,
    /// `None` means legacy's `MODEL_COSTS` has no exact entry.
    pub(crate) pricing: Option<ModelPricing>,
    pub(crate) display_name: Option<&'static str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProviderScope {
    AnthropicMessages,
    OpenAi,
}

#[derive(Clone, Copy, Debug)]
struct CatalogEntry {
    id: &'static str,
    scope: ProviderScope,
    descriptor: ModelDescriptor,
}

/// A lookup table plus its conservative unknown-model descriptor.
#[derive(Clone, Debug)]
pub(crate) struct ModelCatalog {
    entries: Vec<CatalogEntry>,
    unknown: ModelDescriptor,
}

impl ModelCatalog {
    /// Built-in table, cloned so callers can install a custom catalogue.
    pub(crate) fn builtin() -> Self {
        Self {
            entries: builtin_entries(),
            unknown: unknown_descriptor(),
        }
    }

    /// Look up a known id. `None` means "fall back to the caller's legacy
    /// branch" (or to [`Self::default_descriptor`] when no such branch exists).
    ///
    /// Matching is prefix + a recognised version suffix, never a bare
    /// substring: the raw id must start with the family (after a recognised
    /// provider prefix / `[1m]` marker is removed).
    pub(crate) fn lookup_known(
        &self,
        model: &str,
        provider: ProviderKind,
    ) -> Option<ModelDescriptor> {
        let normalized = normalize_model(model)?;
        let scope = provider_scope(provider)?;
        let descriptor = self
            .entries
            .iter()
            .find(|entry| entry.scope == scope && matches_id(&normalized, entry.id))?
            .descriptor;
        Some(descriptor.for_provider(provider))
    }

    /// Conservative descriptor for an id the table does not know, adjusted for
    /// the provider.
    ///
    /// This is the single provider-level default seam: callers that have no
    /// legacy branch for unknown models use [`Self::lookup`], and must not
    /// re-derive a family from the id's spelling.
    pub(crate) fn default_descriptor(&self, provider: ProviderKind) -> ModelDescriptor {
        self.unknown.for_provider(provider)
    }

    /// Known descriptor or the provider's conservative default.
    pub(crate) fn lookup(&self, model: &str, provider: ProviderKind) -> ModelDescriptor {
        self.lookup_known(model, provider)
            .unwrap_or_else(|| self.default_descriptor(provider))
    }

    /// [`Self::lookup`] for a caller that does NOT know the wire provider.
    ///
    /// The context-window helpers are asked with just a model id, and an id is
    /// unambiguous within the table: Claude ids only exist in the Anthropic
    /// scope and OpenAI ids only in the OpenAI scope. Querying the Anthropic
    /// scope alone made every OpenAI model read the conservative 200k default
    /// instead of its published window. Resolution order: an exact Anthropic
    /// match, then an exact OpenAI match, then the same two matches on the last
    /// `/`-separated segment, then the Anthropic default (the conservative
    /// baseline the pre-catalog code used).
    ///
    /// The segment fallback is for OpenAI-compatible routers and gateways that
    /// qualify a known id with their own namespace (`anthropic/claude-opus-4-6`,
    /// `openai/gpt-4.1`, `openrouter:anthropic/claude-sonnet-4-6`). Without it a
    /// 1M Claude behind such a router read as the 200k unknown-model default
    /// even though the catalogue knows the bare id. A genuinely opaque
    /// deployment id (`scnet/SCNet-Max`) still misses both scopes.
    pub(crate) fn lookup_any(&self, model: &str) -> ModelDescriptor {
        self.lookup_any_known(model)
            .unwrap_or_else(|| self.default_descriptor(ProviderKind::Anthropic))
    }

    /// [`Self::lookup_any`] without the conservative default: `None` means the
    /// table genuinely does not know the id. Callers that label a value as
    /// approximate (the footer's `~200000`) need this distinction.
    pub(crate) fn lookup_any_known(&self, model: &str) -> Option<ModelDescriptor> {
        if let Some(descriptor) = self
            .lookup_known(model, ProviderKind::Anthropic)
            .or_else(|| self.lookup_known(model, ProviderKind::OpenAiChat))
        {
            return Some(descriptor);
        }
        if let Some((_, bare)) = model.rsplit_once('/')
            && !bare.is_empty()
            && let Some(descriptor) = self
                .lookup_known(bare, ProviderKind::Anthropic)
                .or_else(|| self.lookup_known(bare, ProviderKind::OpenAiChat))
        {
            return Some(descriptor);
        }
        None
    }

    




















     

    



     
}

fn provider_scope(provider: ProviderKind) -> Option<ProviderScope> {
    match provider {
        ProviderKind::Anthropic | ProviderKind::Bedrock | ProviderKind::Vertex => {
            Some(ProviderScope::AnthropicMessages)
        }
        ProviderKind::OpenAiChat | ProviderKind::OpenAiResponses => Some(ProviderScope::OpenAi),
        ProviderKind::Gemini => None,
    }
}

impl ModelDescriptor {
    /// Apply the provider's view of a descriptor. Capability bits that only
    /// exist on the first-party wire are cleared for the third-party and
    /// OpenAI-compatible scopes.
    fn for_provider(mut self, provider: ProviderKind) -> Self {
        let base_web_search = self.capabilities.web_search;
        match provider {
            ProviderKind::Anthropic | ProviderKind::Gemini => {}
            ProviderKind::Bedrock => {
                self.capabilities.thinking = self.capabilities.thinking_third_party;
                self.capabilities.isp = self.capabilities.isp_third_party;
                self.capabilities.context_management =
                    self.capabilities.context_management_third_party;
                self.capabilities.structured_outputs = false;
                self.capabilities.web_search = false;
                self.capabilities.fast_mode = false;
            }
            ProviderKind::Vertex => {
                self.capabilities.thinking = self.capabilities.thinking_third_party;
                self.capabilities.isp = self.capabilities.isp_third_party;
                self.capabilities.context_management =
                    self.capabilities.context_management_third_party;
                self.capabilities.structured_outputs = false;
                self.capabilities.web_search = base_web_search;
                self.capabilities.fast_mode = false;
            }
            ProviderKind::OpenAiChat | ProviderKind::OpenAiResponses => {
                self.capabilities.isp = false;
                self.capabilities.context_management = false;
                self.capabilities.structured_outputs = false;
                self.capabilities.web_search = false;
            }
        }
        self
    }
}

static INSTALLED: OnceLock<ModelCatalog> = OnceLock::new();
static BUILTIN: OnceLock<ModelCatalog> = OnceLock::new();

/// The capability questions the migrated call sites ask. Every one funnels
/// through [`capability_or_else`] so the catalog-first / legacy-fallback policy
/// lives in exactly one place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ModelCapability {
    /// `api::model_supports_isp`.
    Isp,
    /// `api::model_supports_context_management`.
    ContextManagement,
    /// `api::model_supports_structured_outputs`.
    StructuredOutputs,
    /// `api::vertex_model_supports_web_search`.
    WebSearch,
    /// `tools::file_tools::is_pdf_supported`.
    Pdf,
    /// `tools::file_tools::file_read_mitigation_included`.
    FileReadMitigation,
    /// `tool_discovery::model_supports_tool_search`.
    ToolSearch,
    /// `api::is_fast_mode_supported_by_model`.
    FastMode,
    /// `commands::advisor_model_capable`'s model-name arm.
    Advisor,
}

impl ModelDescriptor {
    fn capability(self, capability: ModelCapability) -> bool {
        let capabilities = self.capabilities;
        match capability {
            ModelCapability::Isp => capabilities.isp,
            ModelCapability::ContextManagement => capabilities.context_management,
            ModelCapability::StructuredOutputs => capabilities.structured_outputs,
            ModelCapability::WebSearch => capabilities.web_search,
            ModelCapability::Pdf => capabilities.pdf,
            ModelCapability::FileReadMitigation => capabilities.file_read_mitigation,
            ModelCapability::ToolSearch => capabilities.tool_search,
            ModelCapability::FastMode => capabilities.fast_mode,
            ModelCapability::Advisor => capabilities.advisor,
        }
    }
}

/// The single catalog-first entry point for the migrated feature gates.
///
/// A known model answers from the provider-adjusted descriptor. An unknown id
/// runs `legacy`, the caller's pre-catalog branch, so behaviour for everything
/// the table does not model stays byte-identical.
pub(crate) fn capability_or_else<F>(
    model: &str,
    provider: ProviderKind,
    capability: ModelCapability,
    legacy: F,
) -> bool
where
    F: FnOnce() -> bool,
{
    catalog()
        .lookup_known(model, provider)
        .map_or_else(legacy, |descriptor| descriptor.capability(capability))
}

/// Install a catalogue. Returns `Err` if one is already installed; `main.rs`
/// does not need to call this, the built-in table is the default.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn install(catalog: ModelCatalog) -> Result<(), ModelCatalog> {
    INSTALLED.set(catalog)
}

/// The active catalogue: installed override first, built-in table otherwise.
pub(crate) fn catalog() -> &'static ModelCatalog {
    INSTALLED.get().unwrap_or_else(builtin)
}

fn builtin() -> &'static ModelCatalog {
    BUILTIN.get_or_init(ModelCatalog::builtin)
}

/// First-party deployment used for a capability when nothing configures one.
///
/// This is the only production table that spells out the shipped deployment
/// IDs for the three capability tiers. Selection, display, and Agent code ask
/// for a tier instead of naming a model family.
pub(crate) fn builtin_id_for_tier(kind: ProviderKind, tier: ModelTier) -> Option<&'static str> {
    let first_party = match tier {
        ModelTier::Fast => "claude-haiku-4-5-20251001",
        ModelTier::Balance => "claude-sonnet-4-6",
        ModelTier::Quality => "claude-opus-4-6",
    };
    Some(match kind {
        ProviderKind::Bedrock if tier == ModelTier::Balance => {
            "us.anthropic.claude-sonnet-4-5-20250929-v1:0"
        }
        ProviderKind::Vertex if tier == ModelTier::Balance => "claude-sonnet-4-5@20250929",
        ProviderKind::Bedrock if tier == ModelTier::Fast => {
            "us.anthropic.claude-haiku-4-5-20251001-v1:0"
        }
        ProviderKind::Vertex if tier == ModelTier::Fast => "claude-haiku-4-5@20251001",
        ProviderKind::Bedrock if tier == ModelTier::Quality => "us.anthropic.claude-opus-4-6-v1",
        _ => first_party,
    })
}

/// Map a first-party canonical deployment ID to the spelling a provider needs.
pub(crate) fn provider_model_id<'a>(kind: ProviderKind, canonical: &'a str) -> &'a str {
    match (kind, canonical) {
        (ProviderKind::Bedrock, "claude-sonnet-4-6") => "us.anthropic.claude-sonnet-4-6",
        (ProviderKind::Bedrock, "claude-opus-4-5-20251101") => {
            "us.anthropic.claude-opus-4-5-20251101-v1:0"
        }
        (ProviderKind::Bedrock, "claude-sonnet-4-5-20250929") => {
            "us.anthropic.claude-sonnet-4-5-20250929-v1:0"
        }
        (ProviderKind::Bedrock, "claude-sonnet-4-20250514") => {
            "us.anthropic.claude-sonnet-4-20250514-v1:0"
        }
        (ProviderKind::Bedrock, "claude-opus-4-1-20250805") => {
            "us.anthropic.claude-opus-4-1-20250805-v1:0"
        }
        (ProviderKind::Bedrock, "claude-opus-4-20250514") => {
            "us.anthropic.claude-opus-4-20250514-v1:0"
        }
        (ProviderKind::Bedrock, "claude-haiku-4-5-20251001") => {
            "us.anthropic.claude-haiku-4-5-20251001-v1:0"
        }
        (ProviderKind::Bedrock, "claude-opus-4-6") => "us.anthropic.claude-opus-4-6-v1",
        (ProviderKind::Vertex, "claude-opus-4-5-20251101") => "claude-opus-4-5@20251101",
        (ProviderKind::Vertex, "claude-sonnet-4-5-20250929") => "claude-sonnet-4-5@20250929",
        (ProviderKind::Vertex, "claude-sonnet-4-20250514") => "claude-sonnet-4@20250514",
        (ProviderKind::Vertex, "claude-opus-4-1-20250805") => "claude-opus-4-1@20250805",
        (ProviderKind::Vertex, "claude-opus-4-20250514") => "claude-opus-4@20250514",
        (ProviderKind::Vertex, "claude-haiku-4-5-20251001") => "claude-haiku-4-5@20251001",
        _ => canonical,
    }
}

/// The capability a shipped tier default stands for. Used only for display:
/// selection always starts from a tier or an explicit deployment.
pub(crate) fn tier_for_builtin_id(reference: &str) -> Option<ModelTier> {
    let normalized = normalize_model(reference)?;
    let id = CLAUDE_ENTRIES
        .iter()
        .find(|entry| matches_id(&normalized, entry.id))?
        .id;
    match id {
        "claude-haiku-4-5" => Some(ModelTier::Fast),
        "claude-sonnet-4-6" | "claude-sonnet-4-5" => Some(ModelTier::Balance),
        "claude-opus-4-6" => Some(ModelTier::Quality),
        _ => None,
    }
}

/// Defaults the retired `ANTHROPIC_DEFAULT_*` variables replaced. Kept for the
/// explicit `CODENESS_LEGACY_MODEL_MIGRATION` boundary only.
pub(crate) fn legacy_default_ids(kind: ProviderKind) -> (&'static str, &'static str, &'static str) {
    match kind {
        ProviderKind::Bedrock => (
            "us.anthropic.claude-sonnet-4-5-20250929-v1:0",
            "us.anthropic.claude-opus-4-6-v1",
            "us.anthropic.claude-haiku-4-5-20251001-v1:0",
        ),
        ProviderKind::Vertex => (
            "claude-sonnet-4-5@20250929",
            "claude-opus-4-6",
            "claude-haiku-4-5@20251001",
        ),
        _ => (
            "claude-sonnet-4-6",
            "claude-opus-4-6",
            "claude-haiku-4-5-20251001",
        ),
    }
}

fn builtin_entries() -> Vec<CatalogEntry> {
    let mut entries = Vec::with_capacity(CLAUDE_ENTRIES.len() + OPENAI_ENTRIES.len());
    entries.extend_from_slice(CLAUDE_ENTRIES);
    entries.extend_from_slice(OPENAI_ENTRIES);
    entries
}

const CONTEXT_200K: u64 = 200_000;
/// The other windows the table needs: one per published family limit.
const CONTEXT_4K: u64 = 4_000;
const CONTEXT_8K: u64 = 8_000;
const CONTEXT_16K: u64 = 16_000;
const CONTEXT_128K: u64 = 128_000;
const CONTEXT_400K: u64 = 400_000;
const CONTEXT_1M: u64 = 1_000_000;

const PRICE_OPUS_5_25: Option<ModelPricing> = Some(ModelPricing {
    input_tokens: 5.0,
    output_tokens: 25.0,
    prompt_cache_write_tokens: 6.25,
    prompt_cache_read_tokens: 0.5,
    web_search_requests: 0.01,
});
const PRICE_OPUS_15_75: Option<ModelPricing> = Some(ModelPricing {
    input_tokens: 15.0,
    output_tokens: 75.0,
    prompt_cache_write_tokens: 18.75,
    prompt_cache_read_tokens: 1.5,
    web_search_requests: 0.01,
});
const PRICE_SONNET_3_15: Option<ModelPricing> = Some(ModelPricing {
    input_tokens: 3.0,
    output_tokens: 15.0,
    prompt_cache_write_tokens: 3.75,
    prompt_cache_read_tokens: 0.3,
    web_search_requests: 0.01,
});
const PRICE_HAIKU_45: Option<ModelPricing> = Some(ModelPricing {
    input_tokens: 1.0,
    output_tokens: 5.0,
    prompt_cache_write_tokens: 1.25,
    prompt_cache_read_tokens: 0.1,
    web_search_requests: 0.01,
});
const PRICE_HAIKU_35: Option<ModelPricing> = Some(ModelPricing {
    input_tokens: 0.8,
    output_tokens: 4.0,
    prompt_cache_write_tokens: 1.0,
    prompt_cache_read_tokens: 0.08,
    web_search_requests: 0.01,
});

#[allow(clippy::too_many_arguments, clippy::fn_params_excessive_bools)]
const fn claude_caps(
    effort: bool,
    thinking: bool,
    adaptive_thinking: bool,
    structured_outputs: bool,
    fast_mode: bool,
    advisor: bool,
    pdf: bool,
    standard_beta: bool,
    thinking_third_party: bool,
    file_read_mitigation: bool,
    tool_search: bool,
) -> ModelCapabilities {
    ModelCapabilities {
        effort,
        thinking,
        adaptive_thinking,
        // Legacy's first-party ISP/context gates are both `!contains("claude-3-")`,
        // exactly the family set `thinking` already encodes for these entries.
        isp: thinking,
        isp_third_party: thinking_third_party,
        context_management: thinking,
        context_management_third_party: thinking,
        structured_outputs,
        web_search: thinking,
        pdf,
        file_read_mitigation,
        tool_search,
        prompt_cache: true,
        fast_mode,
        advisor,
        thinking_third_party,
        standard_beta,
        one_million_context: true,
    }
}

const fn claude_descriptor(
    capabilities: ModelCapabilities,
    max_output_default: u64,
    max_output_upper: u64,
    thinking_budget_upper: u64,
    pricing: Option<ModelPricing>,
    display_name: Option<&'static str>,
) -> ModelDescriptor {
    ModelDescriptor {
        capabilities,
        context_window: CONTEXT_200K,
        max_output_default,
        max_output_upper,
        thinking_budget_upper,
        pricing,
        display_name,
    }
}

/// Override the conservative 200k baseline for one entry with the window the
/// model actually publishes.
///
/// `claude_descriptor` keeps every Claude row at `CONTEXT_200K` because that is
/// the safe floor for the family, but the 2026 frontier ids (`opus-4-6`,
/// `sonnet-4-6`) ship a 1M input window. Leaving them on the baseline made the
/// footer, the context panel and auto-compact all believe the model had five
/// times less room than it does, so a 1M session compacted at ~167k.
const fn with_context_window(mut descriptor: ModelDescriptor, window: u64) -> ModelDescriptor {
    descriptor.context_window = window;
    descriptor
}

const fn openai_caps(effort: bool) -> ModelCapabilities {
    ModelCapabilities {
        effort,
        thinking: true,
        adaptive_thinking: true,
        // `api::model_supports_isp`'s non-first-party arm looks for Claude
        // family tokens, which no OpenAI id carries.
        isp: false,
        isp_third_party: false,
        context_management: false,
        context_management_third_party: false,
        structured_outputs: false,
        web_search: false,
        // Legacy's PDF and reminder gates only exclude Anthropic spellings, so
        // an OpenAI id keeps both true; mirrored here for completeness.
        pdf: true,
        file_read_mitigation: true,
        // `tool_discovery` only excludes ids containing `haiku`.
        tool_search: true,
        prompt_cache: true,
        fast_mode: false,
        advisor: false,
        thinking_third_party: true,
        standard_beta: true,
        one_million_context: false,
    }
}

/// One OpenAI-family entry with the model's published context window.
///
/// The window is a per-model fact, so it is an argument rather than one shared
/// constant: the table used to give every OpenAI id 200k, which under-reported
/// the 1M-window families (`gpt-5.4*`, `gpt-4.1*`, `o1`, `o3`, `o4-mini`) to the
/// context panel, the footer's `Context used/capacity` field and the
/// auto-compact threshold. Windows are the providers' published limits, and a
/// deployment that really wants a different number can still say so with a
/// `[<n>k]`/`[<n>m]` model suffix or `CLAUDE_CODE_AUTO_COMPACT_WINDOW`.
const fn openai_descriptor(
    effort: bool,
    context_window: u64,
    display_name: &'static str,
) -> ModelDescriptor {
    ModelDescriptor {
        capabilities: openai_caps(effort),
        context_window,
        max_output_default: 32_000,
        max_output_upper: 64_000,
        thinking_budget_upper: 64_000,
        pricing: None,
        display_name: Some(display_name),
    }
}

fn unknown_descriptor() -> ModelDescriptor {
    ModelDescriptor {
        capabilities: ModelCapabilities::default(),
        context_window: CONTEXT_200K,
        max_output_default: 128_000,
        max_output_upper: 128_000,
        thinking_budget_upper: 128_000,
        pricing: None,
        display_name: None,
    }
}

fn normalize_model(model: &str) -> Option<String> {
    let trimmed = strip_context_suffix(model);
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("claude-") {
        return Some(lower);
    }
    if let Some(id) = strip_bedrock_model_prefix(&lower) {
        return Some(id.to_owned());
    }
    // OpenAI ids are opaque but still exact/version matched (`gpt-4o`,
    // `gpt-4o-2024-08-06`). Keep them lowercased for comparison.
    Some(lower)
}

/// Strip a recognised Bedrock deployment prefix.
///
/// Bedrock ids arrive in several shapes: `anthropic.claude-…`, a regional
/// inference profile (`us.anthropic.claude-…`, `eu.…`, `apac.…`, `global.…`,
/// `us-gov.…`), or a full ARN whose model resource is one of those forms. A
/// bare substring such as `fake.anthropic.claude-…` is not a provider alias and
/// must stay unknown.
fn strip_bedrock_model_prefix(model: &str) -> Option<&str> {
    if let Some(id) = model.strip_prefix("anthropic.") {
        return id.starts_with("claude-").then_some(id);
    }
    for region in ["us.", "eu.", "apac.", "global.", "us-gov."] {
        if let Some(rest) = model.strip_prefix(region)
            && let Some(id) = rest.strip_prefix("anthropic.")
            && id.starts_with("claude-")
        {
            return Some(id);
        }
    }
    if model.starts_with("arn:")
        && let Some((_, resource)) = model.rsplit_once('/')
    {
        return strip_bedrock_model_prefix(resource);
    }
    None
}

fn matches_id(normalized: &str, family: &str) -> bool {
    match normalized.strip_prefix(family) {
        Some("") => true,
        Some(suffix) => is_version_suffix(suffix),
        None => false,
    }
}

/// Accept the suffix forms shipped ids actually use:
/// `-20250929`, `-2024-08-06`, `-0613`, `-v1:0`, `-20250929-v1:0`, `@20250929`.
/// Reject human words such as `-clone`, `-preview` or `-mini` (those have
/// their own exact entries).
fn is_version_suffix(suffix: &str) -> bool {
    if let Some(rest) = suffix.strip_prefix('@') {
        return !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit());
    }
    let Some(rest) = suffix.strip_prefix('-') else {
        return false;
    };
    if rest.eq_ignore_ascii_case("latest") {
        return true;
    }
    let parts: Vec<_> = rest.split('-').collect();
    if parts.is_empty() || parts.iter().any(|part| part.is_empty()) {
        return false;
    }
    let mut saw_numeric = false;
    for (index, part) in parts.iter().enumerate() {
        if part.bytes().all(|byte| byte.is_ascii_digit()) {
            saw_numeric = true;
            continue;
        }
        if index + 1 == parts.len() && is_bedrock_revision(part) {
            return true;
        }
        return false;
    }
    saw_numeric
}

/// Accept Bedrock's `v1` / `v1:0` revision spelling, but not arbitrary text
/// containing a `v` (`4v`, `v1:0x`).
fn is_bedrock_revision(part: &str) -> bool {
    let Some(rest) = part.strip_prefix('v') else {
        return false;
    };
    let (major, minor) = rest.split_once(':').unwrap_or((rest, ""));
    !major.is_empty()
        && major.bytes().all(|byte| byte.is_ascii_digit())
        && (minor.is_empty() || minor.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Legacy `stripModelContextSuffix` (`src/utils/context.ts:78-80`).
fn strip_context_suffix(model: &str) -> &str {
    let trimmed = model.trim();
    let Some(rest) = trimmed.strip_suffix(']') else {
        return trimmed;
    };
    let Some(open) = rest.rfind('[') else {
        return trimmed;
    };
    let body = &rest[open + 1..];
    let digits = body.strip_suffix(['k', 'K', 'm', 'M']).unwrap_or(body);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return trimmed;
    }
    &trimmed[..open]
}

// Entries are ordered most-specific first (`opus-4-6` before `opus-4`).
static CLAUDE_ENTRIES: &[CatalogEntry] = &[
    CatalogEntry {
        id: "claude-opus-4-6",
        scope: ProviderScope::AnthropicMessages,
        descriptor: with_context_window(
            claude_descriptor(
                claude_caps(
                    true, true, true, true, true, true, true, true, true, false, true,
                ),
                64_000,
                128_000,
                128_000,
                PRICE_OPUS_5_25,
                Some("Opus 4.6"),
            ),
            CONTEXT_1M,
        ),
    },
    CatalogEntry {
        id: "claude-sonnet-4-6",
        scope: ProviderScope::AnthropicMessages,
        descriptor: with_context_window(
            claude_descriptor(
                claude_caps(
                    true, true, true, true, false, true, true, true, true, true, true,
                ),
                32_000,
                128_000,
                128_000,
                PRICE_SONNET_3_15,
                Some("Sonnet 4.6"),
            ),
            CONTEXT_1M,
        ),
    },
    CatalogEntry {
        id: "claude-opus-4-5",
        scope: ProviderScope::AnthropicMessages,
        descriptor: claude_descriptor(
            claude_caps(
                false, true, false, true, false, false, true, true, true, true, true,
            ),
            32_000,
            64_000,
            64_000,
            PRICE_OPUS_5_25,
            Some("Opus 4.5"),
        ),
    },
    CatalogEntry {
        id: "claude-sonnet-4-5",
        scope: ProviderScope::AnthropicMessages,
        descriptor: claude_descriptor(
            claude_caps(
                false, true, false, true, false, false, true, true, true, true, true,
            ),
            32_000,
            64_000,
            64_000,
            PRICE_SONNET_3_15,
            Some("Sonnet 4.5"),
        ),
    },
    CatalogEntry {
        id: "claude-sonnet-4",
        scope: ProviderScope::AnthropicMessages,
        descriptor: claude_descriptor(
            claude_caps(
                false, true, false, false, false, false, true, true, true, true, true,
            ),
            32_000,
            64_000,
            64_000,
            PRICE_SONNET_3_15,
            Some("Sonnet 4"),
        ),
    },
    CatalogEntry {
        id: "claude-opus-4-1",
        scope: ProviderScope::AnthropicMessages,
        descriptor: claude_descriptor(
            claude_caps(
                false, true, false, true, false, false, true, true, true, true, true,
            ),
            32_000,
            32_000,
            32_000,
            PRICE_OPUS_15_75,
            Some("Opus 4.1"),
        ),
    },
    CatalogEntry {
        id: "claude-opus-4",
        scope: ProviderScope::AnthropicMessages,
        descriptor: claude_descriptor(
            claude_caps(
                false, true, false, false, false, false, true, true, true, true, true,
            ),
            32_000,
            32_000,
            32_000,
            PRICE_OPUS_15_75,
            Some("Opus 4"),
        ),
    },
    CatalogEntry {
        id: "claude-haiku-4-5",
        scope: ProviderScope::AnthropicMessages,
        descriptor: claude_descriptor(
            claude_caps(
                false, true, false, true, false, false, true, false, false, true, false,
            ),
            32_000,
            64_000,
            64_000,
            PRICE_HAIKU_45,
            Some("Haiku 4.5"),
        ),
    },
    CatalogEntry {
        id: "claude-3-7-sonnet",
        scope: ProviderScope::AnthropicMessages,
        descriptor: claude_descriptor(
            claude_caps(
                false, false, false, false, false, false, true, true, false, true, true,
            ),
            32_000,
            64_000,
            64_000,
            PRICE_SONNET_3_15,
            Some("Claude 3.7 Sonnet"),
        ),
    },
    CatalogEntry {
        id: "claude-3-5-sonnet",
        scope: ProviderScope::AnthropicMessages,
        descriptor: claude_descriptor(
            claude_caps(
                false, false, false, false, false, false, true, true, false, true, true,
            ),
            8_192,
            8_192,
            64_000,
            PRICE_SONNET_3_15,
            Some("Claude 3.5 Sonnet"),
        ),
    },
    CatalogEntry {
        id: "claude-3-5-haiku",
        scope: ProviderScope::AnthropicMessages,
        descriptor: claude_descriptor(
            claude_caps(
                false, false, false, false, false, false, true, false, false, true, false,
            ),
            8_192,
            8_192,
            64_000,
            PRICE_HAIKU_35,
            Some("Claude 3.5 Haiku"),
        ),
    },
    CatalogEntry {
        id: "claude-3-opus",
        scope: ProviderScope::AnthropicMessages,
        descriptor: claude_descriptor(
            claude_caps(
                false, false, false, false, false, false, true, true, false, true, true,
            ),
            4_096,
            4_096,
            64_000,
            None,
            None,
        ),
    },
    CatalogEntry {
        id: "claude-3-sonnet",
        scope: ProviderScope::AnthropicMessages,
        descriptor: claude_descriptor(
            claude_caps(
                false, false, false, false, false, false, true, true, false, true, true,
            ),
            8_192,
            8_192,
            64_000,
            None,
            None,
        ),
    },
    CatalogEntry {
        id: "claude-3-haiku",
        scope: ProviderScope::AnthropicMessages,
        descriptor: claude_descriptor(
            claude_caps(
                false, false, false, false, false, false, false, false, false, true, false,
            ),
            4_096,
            4_096,
            64_000,
            None,
            None,
        ),
    },
];

static OPENAI_ENTRIES: &[CatalogEntry] = &[
    CatalogEntry {
        id: "gpt-4o-mini",
        scope: ProviderScope::OpenAi,
        descriptor: openai_descriptor(false, CONTEXT_128K, "GPT-4o mini"),
    },
    CatalogEntry {
        id: "gpt-4o",
        scope: ProviderScope::OpenAi,
        descriptor: openai_descriptor(false, CONTEXT_128K, "GPT-4o"),
    },
    CatalogEntry {
        id: "gpt-4.1-mini",
        scope: ProviderScope::OpenAi,
        descriptor: openai_descriptor(false, CONTEXT_1M, "GPT-4.1 mini"),
    },
    CatalogEntry {
        id: "gpt-4.1-nano",
        scope: ProviderScope::OpenAi,
        descriptor: openai_descriptor(false, CONTEXT_1M, "GPT-4.1 nano"),
    },
    CatalogEntry {
        id: "gpt-4.1",
        scope: ProviderScope::OpenAi,
        descriptor: openai_descriptor(false, CONTEXT_1M, "GPT-4.1"),
    },
    CatalogEntry {
        id: "gpt-4-turbo",
        scope: ProviderScope::OpenAi,
        descriptor: openai_descriptor(false, CONTEXT_128K, "GPT-4 Turbo"),
    },
    CatalogEntry {
        id: "gpt-4",
        scope: ProviderScope::OpenAi,
        descriptor: openai_descriptor(false, CONTEXT_8K, "GPT-4"),
    },
    CatalogEntry {
        id: "gpt-3.5-turbo",
        scope: ProviderScope::OpenAi,
        descriptor: openai_descriptor(false, CONTEXT_16K, "GPT-3.5 Turbo"),
    },
    CatalogEntry {
        id: "gpt-3.5",
        scope: ProviderScope::OpenAi,
        descriptor: openai_descriptor(false, CONTEXT_4K, "GPT-3.5"),
    },
    CatalogEntry {
        id: "gpt-5.4-mini",
        scope: ProviderScope::OpenAi,
        descriptor: openai_descriptor(true, CONTEXT_400K, "GPT-5.4 mini"),
    },
    CatalogEntry {
        id: "gpt-5.4",
        scope: ProviderScope::OpenAi,
        descriptor: openai_descriptor(true, CONTEXT_400K, "GPT-5.4"),
    },
    CatalogEntry {
        id: "gpt-5-mini",
        scope: ProviderScope::OpenAi,
        descriptor: openai_descriptor(true, CONTEXT_400K, "GPT-5 mini"),
    },
    CatalogEntry {
        id: "gpt-5",
        scope: ProviderScope::OpenAi,
        descriptor: openai_descriptor(true, CONTEXT_400K, "GPT-5"),
    },
    CatalogEntry {
        id: "o4-mini",
        scope: ProviderScope::OpenAi,
        descriptor: openai_descriptor(true, CONTEXT_1M, "o4-mini"),
    },
    CatalogEntry {
        id: "o3-mini",
        scope: ProviderScope::OpenAi,
        descriptor: openai_descriptor(true, CONTEXT_200K, "o3-mini"),
    },
    CatalogEntry {
        id: "o3",
        scope: ProviderScope::OpenAi,
        descriptor: openai_descriptor(true, CONTEXT_1M, "o3"),
    },
    CatalogEntry {
        id: "o1-mini",
        scope: ProviderScope::OpenAi,
        descriptor: openai_descriptor(true, CONTEXT_128K, "o1-mini"),
    },
    CatalogEntry {
        id: "o1",
        scope: ProviderScope::OpenAi,
        descriptor: openai_descriptor(true, CONTEXT_1M, "o1"),
    },
];














































































































































































































































































































































































































































































































 
