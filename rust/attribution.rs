//! Port of `src/utils/attribution.ts`.
//!
//! Legacy's user-visible commit/PR attribution text is produced here — the
//! `🤖 Generated with [Claude Code](…)` line and the
//! `Co-Authored-By: <model> <noreply@anthropic.com>` trailer
//! (`src/utils/attribution.ts:79-80`). This is *not*
//! `src/utils/commitAttribution.ts`, which tracks attribution *state*
//! (`trackFileModification` at `:402`, `stateToSnapshotMessage` at `:872`).
//!
//! Every function is pure. Legacy reads process-global state directly
//! (`process.env`, `getClientType()`, `getInitialSettings()`, the memoized
//! repo-class cache); here each of those is an explicit field on
//! [`AttributionInputs`](crate::attribution::AttributionInputs) so the branches are testable without env mutation.
//! `src/utils/commitAttribution.ts` — which supplies `isInternalModelRepoCached`
//! and `sanitizeModelName` — and `src/utils/attributionTrailer.ts` are NOT
//! ported; whatever they return enters this module as an input.

use serde_json::Value;

/// `PRODUCT_URL` (`src/constants/product.ts:1`).
pub const PRODUCT_URL: &str = "https://claude.com/claude-code";

/// `CLAUDE_AI_BASE_URL` (`src/constants/product.ts:4`).
pub const CLAUDE_AI_BASE_URL: &str = "https://claude.ai";

/// `CLAUDE_AI_STAGING_BASE_URL` (`src/constants/product.ts:5`).
pub const CLAUDE_AI_STAGING_BASE_URL: &str = "https://claude-ai.staging.ant.dev";

/// `CLAUDE_AI_LOCAL_BASE_URL` (`src/constants/product.ts:6`).
pub const CLAUDE_AI_LOCAL_BASE_URL: &str = "http://localhost:4000";

/// The fallback external repos see for a deployment ID that is not publicly
/// recognized. It is capability-neutral on purpose: committing a vendor-family
/// name here would make attribution depend on which model the account defaults
/// to, which is exactly what the capability layer removes.
pub const FALLBACK_MODEL_NAME: &str = "Claude (unrecognized deployment)";

/// `TERMINAL_OUTPUT_TAGS` (`src/constants/xml.ts:16-23`), whose members are
/// `src/constants/xml.ts:8-13`.
pub const TERMINAL_OUTPUT_TAGS: [&str; 6] = [
    "bash-input",
    "bash-stdout",
    "bash-stderr",
    "local-command-stdout",
    "local-command-stderr",
    "local-command-caveat",
];

/// `AttributionTexts` (`src/utils/attribution.ts:39-42`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttributionTexts {
    pub commit: String,
    pub pr: String,
}

/// Classification cached by `isInternalModelRepo()`
/// (`src/utils/commitAttribution.ts:89-108`). `null` (check not yet run) is
/// modelled as [`RepoClass::Unknown`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum RepoClass {
    Internal,
    /// A remote exists but is not on the `INTERNAL_MODEL_REPOS` allowlist.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    External,
    /// No remote URL at all — not a git repo, or none configured.
    None,
    /// `repoClassCache === null` — the async check has not run yet.
    Unknown,
}

impl RepoClass {
    /// `isInternalModelRepoCached()` (`src/utils/commitAttribution.ts:106-108`).
    #[must_use]
    pub fn is_internal_cached(self) -> bool {
        self == RepoClass::Internal
    }
}

/// The settings the legacy function pulls out of `getInitialSettings()`
/// (`src/utils/attribution.ts:82`), plus the branch inputs it reads from
/// process state. Field types mirror `src/utils/settings/types.ts:337-365`:
/// `attribution.commit`/`attribution.pr` are optional strings (an empty string
/// is a *value*, and it hides attribution — the `??` at `:87-88` only defaults
/// an absent key), and `includeCoAuthoredBy` is an optional boolean whose
/// documented default is `true`.
#[derive(Debug, Clone)]
pub struct AttributionInputs<'a> {
    /// `process.env.USER_TYPE`.
    pub user_type: Option<&'a str>,
    /// `getClientType()` (`src/bootstrap/state.ts:1069-1071`).
    pub client_type: &'a str,
    /// `process.env.CLAUDE_CODE_REMOTE_SESSION_ID` (`attribution.ts:58`).
    pub remote_session_id: Option<&'a str>,
    /// `process.env.SESSION_INGRESS_URL` (`attribution.ts:60`).
    pub session_ingress_url: Option<&'a str>,
    /// The `isCseShimEnabled()` gate read by `toCompatSessionId`
    /// (`src/bridge/sessionIdCompat.ts:38-42`). Default is enabled.
    pub cse_shim: CseShimSetting,
    /// `getMainLoopModel()` (`attribution.ts:73`).
    pub model: &'a str,
    /// `isInternalModelRepoCached()` — repo allowlist, synchronously cached.
    pub repo_class: RepoClass,
    /// `is1mContextDisabled()` (`src/utils/context.ts:39-41`): truthiness of
    /// `CLAUDE_CODE_DISABLE_1M_CONTEXT`. When true, a `[1m]` suffix is not
    /// parsed and display names lose their `(1M context)` tail.
    pub one_m_context: OneMContextSetting,
    /// None means settings.attribution is absent or null. Some preserves a
    /// present object, including an empty object with both fields absent.
    pub attribution: Option<AttributionSettings<'a>>,
    /// `settings.includeCoAuthoredBy`; `None` means the key is absent.
    pub include_co_authored_by: Option<bool>,
    /// A truthy `CLAUDE_CODE_UNDERCOVER` value overrides the repository policy.
    pub undercover_override: UndercoverOverride,
}

/// Whether cse_ session identifiers are mapped to their compatibility IDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CseShimSetting(bool);

impl CseShimSetting {
    #[must_use]
    pub const fn from_enabled(enabled: bool) -> Self {
        Self(enabled)
    }

    #[must_use]
    pub const fn is_enabled(self) -> bool {
        self.0
    }
}

/// Whether model display may parse and show a [1m] context suffix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OneMContextSetting {
    Enabled,
    Disabled,
}

/// Whether a truthy environment override forces undercover mode on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UndercoverOverride {
    None,
    ForceOn,
}

/// Values provided by a present settings.attribution object.
#[derive(Debug, Clone, Copy)]
pub struct AttributionSettings<'a> {
    /// settings.attribution.commit; None means the key is absent.
    pub commit: Option<&'a str>,
    /// settings.attribution.pr; None means the key is absent.
    pub pr: Option<&'a str>,
}

impl AttributionInputs<'_> {
    /// `isUndercover()` (`src/utils/undercover.ts:28-37`).
    #[must_use]
    pub fn is_undercover(&self) -> bool {
        if self.user_type != Some("ant") {
            return false;
        }
        if self.undercover_override == UndercoverOverride::ForceOn {
            return true;
        }
        // 'external', 'none' and null all resolve to ON; only 'internal' → OFF.
        self.repo_class != RepoClass::Internal
    }

    fn remote_attribution(&self) -> String {
        if let Some(id) = self.remote_session_id
            && !is_remote_session_local(Some(id), self.session_ingress_url)
        {
            remote_session_url(id, self.session_ingress_url, self.cse_shim.is_enabled())
        } else {
            String::new()
        }
    }
}

/// `isEnvTruthy` as applied to `CLAUDE_CODE_UNDERCOVER` /
/// `CLAUDE_CODE_DISABLE_1M_CONTEXT` (`src/utils/envUtils.ts:32-37`): the value
/// is lower-cased and trimmed, and only `1`/`true`/`yes`/`on` count as true.
/// An unset or empty variable is false.
#[must_use]
pub fn env_truthy(value: Option<&str>) -> bool {
    let Some(raw) = value else {
        return false;
    };
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// `isRemoteSessionLocal` (`src/constants/product.ts:26-34`).
#[must_use]
pub fn is_remote_session_local(session_id: Option<&str>, ingress_url: Option<&str>) -> bool {
    session_id.is_some_and(|id| id.contains("_local_"))
        || ingress_url.is_some_and(|url| url.contains("localhost"))
}

/// `isRemoteSessionStaging` (`src/constants/product.ts:12-20`).
#[must_use]
pub fn is_remote_session_staging(session_id: Option<&str>, ingress_url: Option<&str>) -> bool {
    session_id.is_some_and(|id| id.contains("_staging_"))
        || ingress_url.is_some_and(|url| url.contains("staging"))
}

/// `getClaudeAiBaseUrl` (`src/constants/product.ts:39-50`): local wins over
/// staging, staging wins over production.
#[must_use]
pub fn claude_ai_base_url(session_id: Option<&str>, ingress_url: Option<&str>) -> &'static str {
    if is_remote_session_local(session_id, ingress_url) {
        CLAUDE_AI_LOCAL_BASE_URL
    } else if is_remote_session_staging(session_id, ingress_url) {
        CLAUDE_AI_STAGING_BASE_URL
    } else {
        CLAUDE_AI_BASE_URL
    }
}

/// `toCompatSessionId` (`src/bridge/sessionIdCompat.ts:38-42`). The `GrowthBook`
/// gate is an argument because it is not ported; legacy defaults it to enabled.
#[must_use]
pub fn to_compat_session_id(id: &str, cse_shim_enabled: bool) -> String {
    if !id.starts_with("cse_") || !cse_shim_enabled {
        return id.to_owned();
    }
    format!("session_{}", &id["cse_".len()..])
}

/// `getRemoteSessionUrl` (`src/constants/product.ts:65-76`).
#[must_use]
pub fn remote_session_url(
    session_id: &str,
    ingress_url: Option<&str>,
    cse_shim_enabled: bool,
) -> String {
    let compat_id = to_compat_session_id(session_id, cse_shim_enabled);
    let base_url = claude_ai_base_url(Some(&compat_id), ingress_url);
    format!("{base_url}/code/{compat_id}")
}

/// `parseModelContextSuffix` (`src/utils/context.ts:43-76`) against
/// `MODEL_CONTEXT_SUFFIX_PATTERN = /\[(\d+)([km]?)\]$/i`
/// (`src/utils/context.ts:17`). Returns `(base_model, suffix_text)`.
///
/// `suffix_text` is rebuilt from the *parsed* integer, so `[007k]` renders as
/// `[7k]`, and the unit is lower-cased (`context.ts:61-64`). A zero value, an
/// empty base, or a disabled 1M context yields `None`.
///
/// Divergence, deliberate: legacy's `value` is a JS `Number`, so a digit string
/// long enough to exceed `f64::MAX` fails `Number.isFinite` (`context.ts:57`)
/// while anything below it survives; here anything past `u128` is rejected,
/// which is a far smaller window. Values above `1e21` would also stringify as
/// exponential notation in JS. No real model id gets near either.
#[must_use]
pub fn parse_model_context_suffix(
    model: &str,
    one_m_context_disabled: bool,
) -> Option<(String, String)> {
    if one_m_context_disabled {
        return None;
    }
    let trimmed = model.trim();
    if !trimmed.ends_with(']') {
        return None;
    }
    // `body` is what sits between the `[` and the final `]`.
    let inner = &trimmed[..trimmed.len() - 1];
    let (digits_and_bracket, unit) = match inner.as_bytes().last() {
        Some(b'k' | b'K') => (&inner[..inner.len() - 1], "k"),
        Some(b'm' | b'M') => (&inner[..inner.len() - 1], "m"),
        _ => (inner, ""),
    };
    let open = digits_and_bracket.rfind('[')?;
    let digits = &digits_and_bracket[open + 1..];
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let value: u128 = digits.parse().ok()?;
    if value == 0 {
        return None;
    }
    let base = trimmed[..open].trim();
    if base.is_empty() {
        return None;
    }
    Some((base.to_owned(), format!("[{value}{unit}]")))
}

/// `stripModelContextSuffix` (`src/utils/context.ts:78-80`).
#[must_use]
pub fn strip_model_context_suffix(model: &str, one_m_context_disabled: bool) -> String {
    parse_model_context_suffix(model, one_m_context_disabled)
        .map_or_else(|| model.trim().to_owned(), |(base, _)| base)
}

/// `formatContextSuffixForDisplay` (`src/utils/model/model.ts:689-691`): drop
/// the brackets and upper-case, so `[1m]` → `1M`. The caller wraps it as
/// `(1M context)` — the closing paren comes after the word `context`
/// (`model.ts:428`), not after the formatted suffix.
fn format_context_suffix_for_display(suffix: &str) -> String {
    suffix[1..suffix.len() - 1].to_ascii_uppercase()
}

/// The first-party model strings `getModelStrings()` resolves to for the
/// anthropic provider (`src/utils/model/modelStrings.ts:136-145` →
/// `getBuiltinModelStrings` at `:25-31` → the `firstParty` column of
/// `ALL_MODEL_CONFIGS`, `src/utils/model/configs.ts:87-99` and each config
/// constant at `:9-84`). Switch-arm order and labels are
/// `src/utils/model/model.ts:431-453`.
///
/// Bedrock/Vertex/foundry IDs and `applyModelOverrides` are NOT ported, so on
/// those providers legacy would resolve different strings and a real public
/// model would fall through to `None` here exactly as legacy's `default:` arm
/// (`model.ts:454-455`) does for any unmatched name.
const PUBLIC_MODEL_DISPLAY_NAMES: [(&str, &str); 11] = [
    ("claude-opus-4-6", "Opus 4.6"),
    ("claude-opus-4-5-20251101", "Opus 4.5"),
    ("claude-opus-4-1-20250805", "Opus 4.1"),
    ("claude-opus-4-20250514", "Opus 4"),
    ("claude-sonnet-4-6", "Sonnet 4.6"),
    ("claude-sonnet-4-5-20250929", "Sonnet 4.5"),
    ("claude-sonnet-4-20250514", "Sonnet 4"),
    ("claude-3-7-sonnet-20250219", "Sonnet 3.7"),
    ("claude-3-5-sonnet-20241022", "Sonnet 3.5"),
    ("claude-haiku-4-5-20251001", "Haiku 4.5"),
    ("claude-3-5-haiku-20241022", "Haiku 3.5"),
];

/// `getPublicModelDisplayName` (`src/utils/model/model.ts:424-457`).
#[must_use]
pub fn public_model_display_name(model: &str, one_m_context_disabled: bool) -> Option<String> {
    let suffix_text = parse_model_context_suffix(model, one_m_context_disabled).map(|(_, s)| s);
    let base_model = strip_model_context_suffix(model, one_m_context_disabled);
    let suffix = match suffix_text {
        Some(text) => format!(" ({} context)", format_context_suffix_for_display(&text)),
        None => String::new(),
    };
    let name = PUBLIC_MODEL_DISPLAY_NAMES
        .iter()
        .find(|(id, _)| *id == base_model)
        .map(|(_, display)| *display)?;
    Some(format!("{name}{suffix}"))
}

/// `getPublicModelName` (`src/utils/model/model.ts:499-505`). Unknown models
/// keep the exact string in parentheses rather than a codename-free alias.
#[must_use]
pub fn public_model_name(model: &str, one_m_context_disabled: bool) -> String {
    match public_model_display_name(model, one_m_context_disabled) {
        Some(display) => format!("Claude {display}"),
        None => format!("Claude ({model})"),
    }
}

/// `sanitizeModelName` (`src/utils/commitAttribution.ts:154-168`). Lives here
/// because `getEnhancedPRAttribution` is its only consumer reachable from this
/// module; the rest of `commitAttribution.ts` is unported. Arm order matters —
/// `opus-4-6` before `opus-4`, and so on.
#[must_use]
pub fn sanitize_model_name(short_name: &str) -> &'static str {
    for (marker, public) in [
        ("opus-4-6", "claude-opus-4-6"),
        ("opus-4-5", "claude-opus-4-5"),
        ("opus-4-1", "claude-opus-4-1"),
        ("opus-4", "claude-opus-4"),
        ("sonnet-4-6", "claude-sonnet-4-6"),
        ("sonnet-4-5", "claude-sonnet-4-5"),
        ("sonnet-4", "claude-sonnet-4"),
        ("sonnet-3-7", "claude-sonnet-3-7"),
        ("haiku-4-5", "claude-haiku-4-5"),
        ("haiku-3-5", "claude-haiku-3-5"),
    ] {
        if short_name.contains(marker) {
            return public;
        }
    }
    "claude"
}

/// `getAttributionTexts` (`src/utils/attribution.ts:52-98`).
#[must_use]
pub fn get_attribution_texts(inputs: &AttributionInputs<'_>) -> AttributionTexts {
    // :53-55 — undercover wins over everything, including remote mode.
    if inputs.user_type == Some("ant") && inputs.is_undercover() {
        return AttributionTexts {
            commit: String::new(),
            pr: String::new(),
        };
    }

    // :57-68 — a remote client substitutes the session URL for both texts, and
    // emits nothing when there is no persistable session.
    if inputs.client_type == "remote" {
        let url = inputs.remote_attribution();
        return AttributionTexts {
            commit: url.clone(),
            pr: url,
        };
    }

    // :73-80 — the codename leak guard. An unrecognized model in an external
    // repo gets the hardcoded fallback name instead of `getPublicModelName`,
    // which would interpolate the raw model id.
    let is_known_public_model = public_model_display_name(
        inputs.model,
        inputs.one_m_context == OneMContextSetting::Disabled,
    )
    .is_some();
    let model_name = if inputs.repo_class.is_internal_cached() || is_known_public_model {
        public_model_name(
            inputs.model,
            inputs.one_m_context == OneMContextSetting::Disabled,
        )
    } else {
        FALLBACK_MODEL_NAME.to_owned()
    };
    let default_pr = format!("🤖 Generated with [Claude Code]({PRODUCT_URL})");
    let default_commit = format!("Co-Authored-By: {model_name} <noreply@anthropic.com>");

    // :85-90 — a present `attribution` object short-circuits
    // `includeCoAuthoredBy` entirely, even when both of its keys are absent.
    if let Some(settings) = inputs.attribution {
        let commit = match settings.commit {
            Some(commit) => commit.to_owned(),
            None => default_commit,
        };
        let pr = match settings.pr {
            Some(pr) => pr.to_owned(),
            None => default_pr,
        };
        return AttributionTexts { commit, pr };
    }

    // :93-95 — only an explicit `false` suppresses; `true` and absent both
    // fall through to the defaults.
    if inputs.include_co_authored_by == Some(false) {
        return AttributionTexts {
            commit: String::new(),
            pr: String::new(),
        };
    }

    AttributionTexts {
        commit: default_commit,
        pr: default_pr,
    }
}

/// `isTerminalOutput` (`src/utils/attribution.ts:104-111`).
fn is_terminal_output(content: &str) -> bool {
    TERMINAL_OUTPUT_TAGS
        .iter()
        .any(|tag| content.contains(&format!("<{tag}>")))
}

/// `countUserPromptsInMessages` (`src/utils/attribution.ts:119-162`).
///
/// `messages` is the entry array already filtered to non-sidechain entries
/// (legacy types it structurally at `:120` and filters in
/// `countUserPromptsFromEntries` at `:171-177`, which needs the unported
/// transcript reader).
pub fn count_user_prompts_in_messages(messages: &[Value]) -> usize {
    let mut count = 0;

    for message in messages {
        if message.get("type").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let Some(content) = message.get("message").and_then(|m| m.get("content")) else {
            continue;
        };
        if content.is_null() {
            continue;
        }

        let has_user_text = match content {
            Value::String(text) => {
                if is_terminal_output(text) {
                    continue;
                }
                !text.trim().is_empty()
            }
            Value::Array(blocks) => blocks.iter().any(|block| {
                // `!block || typeof block !== 'object' || !('type' in block)`
                // — `:143-145`.
                let Some(object) = block.as_object() else {
                    return false;
                };
                if !object.contains_key("type") {
                    return false;
                }
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => block
                        .get("text")
                        .and_then(Value::as_str)
                        .is_some_and(|text| !is_terminal_output(text)),
                    Some("image" | "document") => true,
                    _ => false,
                }
            }),
            _ => false,
        };

        if has_user_text {
            count += 1;
        }
    }

    count
}

/// Extra inputs for [`get_enhanced_pr_attribution`]: the values legacy
/// computes through unported I/O at `attribution.ts:344-349` and `:383-385`.
#[derive(Debug, Clone)]
pub struct EnhancedPrInputs<'a> {
    /// `getPRAttributionData(appState)?.summary.claudePercent` (`:351`).
    /// `Math.round`ed upstream (`commitAttribution.ts:716-717`), so integral.
    pub claude_percent: Option<u32>,
    /// `getTranscriptStats().promptCount` (`:251-282`, unported reader).
    pub prompt_count: u32,
    /// `getTranscriptStats().memoryAccessCount`.
    pub memory_access_count: u32,
    /// `getCanonicalName(getMainLoopModel())` (`:358`) — the short name before
    /// sanitizing.
    pub canonical_model: &'a str,
    /// The AWAITED `isInternalModelRepo()` (`:348`, `:359`, `:383`). This is
    /// deliberately separate from `AttributionInputs::repo_class`, which models
    /// the synchronous *cache* legacy uses at `:76`.
    pub is_internal_repo: bool,
    /// `attributionData` non-null (`:383`).
    pub has_attribution_data: bool,
    /// `feature('COMMIT_ATTRIBUTION')` (`:383`).
    pub feature_commit_attribution: bool,
    /// `buildPRTrailers(attributionData, appState.attribution).join('\n')`
    /// (`:385`) — `src/utils/attributionTrailer.ts` is unported, so a caller
    /// supplies this once it exists. `None` contributes nothing.
    pub pr_trailers: Option<&'a str>,
}

/// `getEnhancedPRAttribution` (`src/utils/attribution.ts:297-393`), minus the
/// `logForDebugging` calls at `:333`, `:340`, `:353`, `:365`, `:387` and `:391`.
#[must_use]
pub fn get_enhanced_pr_attribution(
    inputs: &AttributionInputs<'_>,
    pr: &EnhancedPrInputs<'_>,
) -> String {
    // :300-302
    if inputs.user_type == Some("ant") && inputs.is_undercover() {
        return String::new();
    }

    // :304-314 — note the remote branch ignores custom settings entirely.
    if inputs.client_type == "remote" {
        return inputs.remote_attribution();
    }

    // :319-321 — truthiness, not `??`: an empty custom `pr` is skipped here and
    // the default attribution is built instead.
    if let Some(custom) = inputs.attribution.and_then(|settings| settings.pr)
        && !custom.is_empty()
    {
        return custom.to_owned();
    }

    // :324-326
    if inputs.include_co_authored_by == Some(false) {
        return String::new();
    }

    let default_attribution = format!("🤖 Generated with [Claude Code]({PRODUCT_URL})");

    let claude_percent = pr.claude_percent.unwrap_or(0);
    let prompt_count = pr.prompt_count;
    let memory_access_count = pr.memory_access_count;

    // :357-361 — internal repos keep the real canonical name; external repos
    // get the sanitized public equivalent.
    let short_model_name = if pr.is_internal_repo {
        pr.canonical_model.to_owned()
    } else {
        sanitize_model_name(pr.canonical_model).to_owned()
    };

    // :364-367 — nothing to report, so the plain default.
    if claude_percent == 0 && prompt_count == 0 && memory_access_count == 0 {
        return default_attribution;
    }

    // :370-374
    let mem_suffix = if memory_access_count > 0 {
        let noun = if memory_access_count == 1 {
            "memory"
        } else {
            "memories"
        };
        format!(", {memory_access_count} {noun} recalled")
    } else {
        String::new()
    };
    let summary = format!(
        "🤖 Generated with [Claude Code]({PRODUCT_URL}) ({claude_percent}% {prompt_count}-shotted by {short_model_name}{mem_suffix})"
    );

    // :383-389 — `${summary}\n\n${trailers.join('\n')}`.
    if pr.feature_commit_attribution
        && pr.is_internal_repo
        && pr.has_attribution_data
        && let Some(trailers) = pr.pr_trailers
    {
        return format!("{summary}\n\n{trailers}");
    }

    summary
}

#[cfg(test)]
mod tests {
    use super::{
        AttributionInputs, AttributionSettings, CseShimSetting, FALLBACK_MODEL_NAME,
        OneMContextSetting, RepoClass, UndercoverOverride, get_attribution_texts,
        public_model_display_name, public_model_name,
    };

    fn inputs<'a>(
        attribution: Option<AttributionSettings<'a>>,
        include_co_authored_by: Option<bool>,
    ) -> AttributionInputs<'a> {
        AttributionInputs {
            user_type: None,
            client_type: "local",
            remote_session_id: None,
            session_ingress_url: None,
            cse_shim: CseShimSetting::from_enabled(true),
            model: "claude-sonnet-4",
            repo_class: RepoClass::Internal,
            one_m_context: OneMContextSetting::Enabled,
            attribution,
            include_co_authored_by,
            undercover_override: UndercoverOverride::None,
        }
    }

    #[test]
    fn absent_attribution_respects_include_co_authored_by() {
        let disabled = get_attribution_texts(&inputs(None, Some(false)));
        assert_eq!(disabled.commit, "");
        assert_eq!(disabled.pr, "");

        let enabled = get_attribution_texts(&inputs(None, Some(true)));
        assert!(enabled.commit.starts_with("Co-Authored-By:"));
        assert!(enabled.pr.starts_with("🤖 Generated with"));
    }

    #[test]
    fn present_empty_attribution_object_uses_defaults() {
        let texts = get_attribution_texts(&inputs(
            Some(AttributionSettings {
                commit: None,
                pr: None,
            }),
            Some(false),
        ));

        assert!(texts.commit.starts_with("Co-Authored-By:"));
        assert!(texts.pr.starts_with("🤖 Generated with"));
    }

    #[test]
    fn present_attribution_preserves_explicit_empty_values() {
        let texts = get_attribution_texts(&inputs(
            Some(AttributionSettings {
                commit: Some(""),
                pr: Some("custom pr"),
            }),
            Some(false),
        ));

        assert_eq!(texts.commit, "");
        assert_eq!(texts.pr, "custom pr");
    }

    #[test]
    fn cse_shim_setting_preserves_enabled_and_disabled_session_ids() {
        let mut enabled = inputs(None, None);
        enabled.client_type = "remote";
        enabled.remote_session_id = Some("cse_123");
        enabled.cse_shim = CseShimSetting::from_enabled(true);
        let enabled_url = get_attribution_texts(&enabled).commit;

        let mut disabled = enabled;
        disabled.cse_shim = CseShimSetting::from_enabled(false);
        let disabled_url = get_attribution_texts(&disabled).commit;

        assert_eq!(enabled_url, "https://claude.ai/code/session_123");
        assert_eq!(disabled_url, "https://claude.ai/code/cse_123");
    }

    #[test]
    fn attribution_presence_and_gates_obey_precedence_matrix() {
        let attribution_settings = [
            None,
            Some(AttributionSettings {
                commit: None,
                pr: None,
            }),
            Some(AttributionSettings {
                commit: Some(""),
                pr: Some("custom pr"),
            }),
            Some(AttributionSettings {
                commit: Some("custom commit"),
                pr: Some(""),
            }),
        ];
        let include_co_authored_by = [None, Some(false), Some(true)];
        let user_types = [None, Some("ant"), Some("external")];
        let repo_classes = [RepoClass::Internal, RepoClass::External];
        let undercover_overrides = [UndercoverOverride::None, UndercoverOverride::ForceOn];
        let client_types = ["local", "remote"];
        let cse_shim_enabled = [false, true];
        let one_m_context_disabled = [false, true];

        for attribution in attribution_settings {
            for include in include_co_authored_by {
                for user_type in user_types {
                    for repo_class in repo_classes {
                        for undercover_override in undercover_overrides {
                            for client_type in client_types {
                                for cse_enabled in cse_shim_enabled {
                                    for one_m_disabled in one_m_context_disabled {
                                        let mut case = inputs(attribution, include);
                                        case.user_type = user_type;
                                        case.repo_class = repo_class;
                                        case.undercover_override = undercover_override;
                                        case.client_type = client_type;
                                        case.remote_session_id = Some("cse_case");
                                        case.cse_shim = CseShimSetting::from_enabled(cse_enabled);
                                        case.model = "claude-sonnet-4-6[1m]";
                                        case.one_m_context = if one_m_disabled {
                                            OneMContextSetting::Disabled
                                        } else {
                                            OneMContextSetting::Enabled
                                        };

                                        let actual = get_attribution_texts(&case);
                                        let undercover = user_type == Some("ant")
                                            && (undercover_override == UndercoverOverride::ForceOn
                                                || repo_class != RepoClass::Internal);
                                        if undercover {
                                            assert_eq!(actual.commit, "");
                                            assert_eq!(actual.pr, "");
                                        } else if client_type == "remote" {
                                            let expected = if cse_enabled {
                                                "https://claude.ai/code/session_case"
                                            } else {
                                                "https://claude.ai/code/cse_case"
                                            };
                                            assert_eq!(actual.commit, expected);
                                            assert_eq!(actual.pr, expected);
                                        } else if let Some(settings) = attribution {
                                            let model_name = if repo_class == RepoClass::Internal
                                                || public_model_display_name(
                                                    case.model,
                                                    one_m_disabled,
                                                )
                                                .is_some()
                                            {
                                                public_model_name(case.model, one_m_disabled)
                                            } else {
                                                FALLBACK_MODEL_NAME.to_owned()
                                            };
                                            let default_commit = format!(
                                                "Co-Authored-By: {model_name} <noreply@anthropic.com>"
                                            );
                                            assert_eq!(
                                                actual.commit,
                                                settings.commit.unwrap_or(&default_commit)
                                            );
                                            assert_eq!(
                                                actual.pr,
                                                settings.pr.unwrap_or(
                                                    "🤖 Generated with [Claude Code](https://claude.com/claude-code)"
                                                )
                                            );
                                        } else if include == Some(false) {
                                            assert_eq!(actual.commit, "");
                                            assert_eq!(actual.pr, "");
                                        } else {
                                            let model_name = if repo_class == RepoClass::Internal
                                                || public_model_display_name(
                                                    case.model,
                                                    one_m_disabled,
                                                )
                                                .is_some()
                                            {
                                                public_model_name(case.model, one_m_disabled)
                                            } else {
                                                FALLBACK_MODEL_NAME.to_owned()
                                            };
                                            assert_eq!(
                                                actual.commit,
                                                format!(
                                                    "Co-Authored-By: {model_name} <noreply@anthropic.com>"
                                                )
                                            );
                                            assert_eq!(
                                                actual.pr,
                                                "🤖 Generated with [Claude Code](https://claude.com/claude-code)"
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn environment_truthiness_matrix_matches_legacy_values() {
        for (value, expected) in [
            (None, false),
            (Some(""), false),
            (Some("   "), false),
            (Some("1"), true),
            (Some(" TRUE "), true),
            (Some("Yes"), true),
            (Some("on"), true),
            (Some("0"), false),
            (Some("false"), false),
            (Some("no"), false),
            (Some("off"), false),
            (Some("enabled"), false),
        ] {
            assert_eq!(super::env_truthy(value), expected, "value={value:?}");
        }
    }
}
