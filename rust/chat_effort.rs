use std::collections::BTreeMap;
use std::sync::Mutex;

use super::{ProviderKind, RichOptions};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum EffortReport {
    #[default]
    Auto,
    Off,
    Requested(String),
    RequestedWithBudget {
        level: String,
        tokens: u64,
    },
    /// Preserve the selected level when protocol/capability resolution changed
    /// it. The nested report is the request state, not server confirmation.
    Adjusted {
        selected: String,
        request: Box<EffortReport>,
    },
    Budget(u64),
    SwitchOnly,
    CustomBody,
    Unavailable,
}

/// One resolved request plan for thinking and effort.
///
/// The report is derived from the same fields the wire adapter will emit, not
/// from a second interpretation of `RichOptions`. Protocol-specific adapters
/// still decide *where* a field goes; this type decides *what* survived
/// resolution (off, a level, a budget, both, or nothing).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct EffortPlan {
    pub(crate) level: Option<String>,
    pub(crate) budget: Option<u64>,
    pub(crate) off: bool,
    pub(crate) switch_only: bool,
}

impl EffortPlan {
    pub(crate) fn report(&self) -> EffortReport {
        if self.off {
            return EffortReport::Off;
        }
        match (&self.level, self.budget) {
            (Some(level), Some(tokens)) => EffortReport::RequestedWithBudget {
                level: level.clone(),
                tokens,
            },
            (Some(level), None) => EffortReport::Requested(level.clone()),
            (None, Some(tokens)) => EffortReport::Budget(tokens),
            (None, None) if self.switch_only => EffortReport::SwitchOnly,
            (None, None) => EffortReport::Auto,
        }
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl EffortReport {
    pub(crate) fn with_selection(self, selected: Option<&str>) -> Self {
        let Some(selected) = selected.filter(|level| *level != "none") else {
            return self;
        };
        if self.requested_level() == Some(selected)
            || matches!(self, Self::CustomBody | Self::Adjusted { .. })
        {
            return self;
        }
        Self::Adjusted {
            selected: selected.to_owned(),
            request: Box::new(self),
        }
    }

    /// The level put on the request, not the user's possibly mapped selection.
    pub(crate) fn requested_level(&self) -> Option<&str> {
        match self {
            Self::Requested(level) | Self::RequestedWithBudget { level, .. } => Some(level),
            Self::Adjusted { request, .. } => request.requested_level(),
            _ => None,
        }
    }

    pub(crate) fn label(&self) -> String {
        match self {
            Self::Auto => "auto (provider default)".into(),
            Self::Off => "off".into(),
            Self::Requested(level) => format!("{level} requested"),
            Self::RequestedWithBudget { level, tokens } => {
                format!("{level} requested · {tokens} token budget")
            }
            Self::Adjusted { .. } => self.compact_label(),
            Self::Budget(n) => format!("{n} token budget"),
            Self::SwitchOnly => "on (provider-set effort)".into(),
            Self::CustomBody => "custom request".into(),
            Self::Unavailable => "unavailable".into(),
        }
    }

    /// A compact, whitespace-free mapping for status chips. This describes
    /// local request construction, never proof of provider-side execution.
    pub(crate) fn compact_label(&self) -> String {
        match self {
            Self::Auto => "auto".into(),
            Self::Requested(level) | Self::RequestedWithBudget { level, .. } => level.clone(),
            Self::Adjusted { selected, request } => {
                format!("{selected}→{}", request.compact_label())
            }
            Self::SwitchOnly => "provider-set".into(),
            Self::Budget(tokens) => format!("{tokens}-token-budget"),
            other => other.label(),
        }
    }

    /// A concise label describing the locally constructed request.
    ///
    /// - `Requested` is a level sent to the provider, not an acknowledgment of
    ///   adaptive thinking or of a particular amount of server-side reasoning.
    /// - `RequestedWithBudget` shows `"<level> · <n>k tokens"` (rounded).
    /// - `Budget` (gateway-only, no level) shows `"<n>k tokens"`.
    /// - `Off` shows the warning form `"⚠ thinking off"`.
    /// - `SwitchOnly` shows `"on · provider-set"`.
    /// - Everything else falls back to [`Self::label`].
    pub(crate) fn wire_label(&self) -> String {
        match self {
            Self::Requested(level) => format!("{level} · request"),
            Self::Adjusted { selected, request } => {
                format!("{selected} → {}", request.wire_label())
            }
            Self::RequestedWithBudget { level, tokens } => {
                format!("{level} · {}k tokens", tokens / 1000)
            }
            Self::Budget(n) => format!("{}k tokens", n / 1000),
            Self::Off => "thinking off".into(),
            Self::SwitchOnly => "on · provider-set".into(),
            other => other.label(),
        }
    }

    pub(crate) fn description(&self) -> String {
        match self {
            Self::Auto => "Provider default; no effort level is sent.".into(),
            Self::Off => "Thinking is off for this request.".into(),
            Self::Requested(level) => {
                format!("Request effort: {level}. The provider decides how to apply it.")
            }
            Self::RequestedWithBudget { level, tokens } => {
                format!("Request effort: {level}. Requested thinking budget: {tokens} tokens. The provider decides how to apply them.")
            }
            Self::Adjusted { selected, request } => format!(
                "Selected effort: {selected}; request resolved to {}. {}",
                request.compact_label(), request.description()
            ),
            Self::Budget(n) => format!("Thinking budget on the wire: {n} tokens."),
            Self::SwitchOnly => {
                "Thinking switch only; the provider controls effort. No level is sent.".into()
            }
            Self::CustomBody => "A custom request body overrides the model or thinking parameters; check CLAUDE_CODE_EXTRA_BODY.".into(),
            Self::Unavailable => "Effort is not available for this request.".into(),
        }
    }
}

#[derive(Default)]
pub(super) struct GatewaySupport {
    standard: bool,
    force_switch: bool,
    /// The gateway origin the rejection keys are scoped to. A client is built
    /// for one base URL, but including it in the key keeps the cache honest if
    /// that ever stops being true and keeps two gateways from sharing an entry.
    origin: String,
    kind: Option<ProviderKind>,
    rejected: Mutex<BTreeMap<String, EffortRejection>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EffortRejection {
    Field,
    Parent,
    LevelAs {
        rejected: &'static str,
        alternative: &'static str,
    },
}

pub(super) fn effort_field(kind: ProviderKind) -> Option<&'static str> {
    match kind {
        ProviderKind::OpenAiChat => Some("reasoning_effort"),
        ProviderKind::OpenAiResponses => Some("reasoning.effort"),
        kind if kind.is_anthropic_messages() => Some("output_config.effort"),
        _ => None,
    }
}

pub(super) fn effort_value<'a>(body: &'a Value, field: &str) -> Option<&'a str> {
    match field.split_once('.') {
        Some((parent, leaf)) => body.get(parent)?.get(leaf)?.as_str(),
        None => body.get(field)?.as_str(),
    }
}

pub(super) fn effort_pinned(kind: ProviderKind, extra: &serde_json::Map<String, Value>) -> bool {
    match kind {
        ProviderKind::OpenAiChat => extra.contains_key("reasoning_effort"),
        ProviderKind::OpenAiResponses => extra.contains_key("reasoning"),
        kind if kind.is_anthropic_messages() => extra.get("output_config").is_some_and(|value| {
            value
                .as_object()
                .is_none_or(|fields| fields.contains_key("effort"))
        }),
        _ => true,
    }
}

impl EffortRejection {
    pub(super) fn removes_level(self) -> bool {
        matches!(self, Self::Field | Self::Parent)
    }

    /// Mutate only the explicitly rejected request path. A rejected parent can
    /// be dropped only when it contains no independent output format/budget.
    pub(super) fn apply(self, body: &mut Value, field: &str) -> bool {
        let Some(fields) = body.as_object_mut() else {
            return false;
        };
        let (parent, leaf) = field
            .split_once('.')
            .map_or((None, field), |(p, l)| (Some(p), l));
        if self == Self::Parent {
            let Some(parent) = parent else {
                return fields.remove(leaf).is_some();
            };
            let Some(object) = fields.get(parent).and_then(Value::as_object) else {
                return false;
            };
            let generated_only = object.keys().all(|key| {
                key == "effort"
                    || (parent == "reasoning" && key == "summary" && object[key] == "auto")
            });
            return generated_only && fields.remove(parent).is_some();
        }
        let update = |object: &mut serde_json::Map<String, Value>| match self {
            Self::Field => object.remove(leaf).is_some(),
            Self::LevelAs {
                rejected,
                alternative,
            } if object.get(leaf).and_then(Value::as_str) == Some(rejected) => {
                object.insert(leaf.into(), json!(alternative));
                true
            }
            _ => false,
        };
        if let Some(parent) = parent {
            let Some(object) = fields.get_mut(parent).and_then(Value::as_object_mut) else {
                return false;
            };
            let changed = update(object);
            if changed && object.is_empty() {
                fields.remove(parent);
            }
            changed
        } else {
            update(fields)
        }
    }
}

/// The standard/gateway split for one (kind, host) pair.
///
/// `standard` selects the OpenAI field layout. `toggle_only` is an explicit
/// compatibility override for gateways that do not accept the standard field.
/// Custom deployments start with the provider-neutral OpenAI contract and
/// negotiate down only after an explicit rejection.
pub(super) fn chat_effort_wire(kind: ProviderKind, _host: Option<&str>) -> Result<(bool, bool)> {
    if kind == ProviderKind::OpenAiResponses {
        // `/v1/responses` encodes the level in `reasoning.effort`.
        return Ok((true, false));
    }
    if kind != ProviderKind::OpenAiChat {
        return Ok((false, false));
    }
    Ok(
        match std::env::var("CODENESS_CHAT_EFFORT_MODE")
            .unwrap_or_default()
            .trim()
        {
            "" | "auto" => (true, false),
            "standard" => (true, false),
            "toggle-only" => (false, true),
            _ => bail!("CODENESS_CHAT_EFFORT_MODE must be auto, standard or toggle-only"),
        },
    )
}

impl GatewaySupport {
    pub(super) fn for_client(kind: ProviderKind, host: Option<&str>, origin: &str) -> Result<Self> {
        let (standard, force_switch) = chat_effort_wire(kind, host)?;
        Ok(Self {
            standard,
            force_switch,
            origin: origin.to_owned(),
            kind: Some(kind),
            ..Self::default()
        })
    }

    pub(super) fn is_standard(&self) -> bool {
        self.standard && !self.force_switch
    }

    /// A client has one wire family; never share learned request contracts
    /// across endpoints, wire formats, model IDs or effort paths.
    fn rejection_key(&self, model: &str) -> String {
        let kind = self.kind.unwrap_or(ProviderKind::OpenAiChat);
        format!(
            "{}|{}|{}|{}",
            self.origin,
            kind.as_str(),
            model,
            effort_field(kind).unwrap_or("")
        )
    }

    pub(super) fn rejection(&self, model: &str) -> Option<EffortRejection> {
        if self.force_switch && !self.standard {
            return Some(EffortRejection::Field);
        }
        self.rejected
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&self.rejection_key(model))
            .copied()
    }

    pub(super) fn switch_only(&self, model: &str) -> bool {
        self.rejection(model)
            .is_some_and(EffortRejection::removes_level)
    }

    pub(super) fn record_rejection(&self, model: &str, rejection: EffortRejection) {
        if self.force_switch {
            return;
        }
        self.rejected
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(self.rejection_key(model))
            .and_modify(|known| {
                if !known.removes_level() {
                    *known = rejection;
                }
            })
            .or_insert(rejection);
    }

    /// Forget every cached rejection. Explicit `/effort` changes, model swaps
    /// and provider/config rebuilds call this so one 400 does not downgrade the
    /// client for the rest of its lifetime. The "retry exactly once" semantics
    /// are per request (`ApiClient::send_with_retries`'s `downgraded` slot), not
    /// stored here.
    pub(super) fn clear_rejections(&self) {
        self.rejected
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Clear rejections that belong to a different model. Called after a live
    /// model swap so the next request can negotiate from scratch without
    /// discarding unrelated cache entries.
    pub(super) fn clear_rejections_for(&self, model: &str) {
        let key = self.rejection_key(model);
        self.rejected
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
    }
}

pub(super) fn explicitly_off(options: &RichOptions) -> bool {
    options.thinking_mode.as_deref() == Some("disabled")
        || options.reasoning_effort.as_deref() == Some("none")
        || crate::config::env_truthy("CLAUDE_CODE_DISABLE_THINKING")
        || (options.thinking_mode.is_none()
            && options.thinking_budget_tokens.is_none()
            && std::env::var("MAX_THINKING_TOKENS").is_ok_and(|raw| {
                !raw.is_empty()
                    && !crate::compact::js_parse_int_radix10(&raw).is_some_and(|n| n > 0)
            }))
}

/// The budget intent shared by every wire.
///
/// - Explicit `adaptive` never carries a budget (legacy discards it).
/// - Explicit `enabled` carries a positive budget, otherwise it is adaptive.
/// - With no mode, `thinking_budget_tokens` is a caller-supplied budget.
/// - `MAX_THINKING_TOKENS` is only a fallback when the caller supplied no
///   budget value. An explicit zero blocks the fallback and yields no positive
///   budget; the environment cannot override any explicit CLI budget value.
pub(super) fn requested_budget(
    options: &RichOptions,
    max_thinking_tokens: Option<i64>,
) -> Option<u64> {
    match options.thinking_mode.as_deref() {
        Some("disabled" | "adaptive") => None,
        Some("enabled") => options.thinking_budget_tokens.filter(|tokens| *tokens > 0),
        Some(_) => None,
        None => match options.thinking_budget_tokens {
            Some(tokens) if tokens > 0 => Some(tokens),
            Some(_) => None,
            None => max_thinking_tokens
                .filter(|tokens| *tokens > 0)
                .map(|tokens| tokens as u64),
        },
    }
}

/// Resolve the budget below the output ceiling selected for this request.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(super) fn effective_request_budget(
    options: &RichOptions,
    max_thinking_tokens: Option<i64>,
    cap: u32,
    minimum: u64,
) -> Option<u64> {
    let requested = requested_budget(options, max_thinking_tokens)?;
    if u64::from(cap) <= minimum {
        return None;
    }
    Some(requested.min(u64::from(cap - 1)).max(minimum))
}

fn standard_level<'a>(
    options: &'a RichOptions,
    kind: ProviderKind,
    _host: Option<&str>,
    model: &str,
) -> Result<Option<&'a str>> {
    if explicitly_off(options) {
        return Ok(Some("none"));
    }
    match options.reasoning_effort.as_deref() {
        Some(level @ ("max" | "xhigh")) => Ok(Some(super::providers::request_effort_level(
            model, kind, level,
        ))),
        Some(level) if level.parse::<i64>().is_ok() => Ok(Some("high")),
        Some(level @ ("low" | "medium" | "high")) => Ok(Some(level)),
        // `None` is the provider-default/auto intent. Keep it absent from the
        // wire: an explicit `--effort auto` must not silently become medium.
        // The report path reads the resulting absent field and returns
        // `EffortReport::Auto`, so the user-visible status cannot drift from
        // the request body.
        None => Ok(None),
        Some(other) => bail!("unsupported reasoning_effort: {other}"),
    }
}

pub(super) fn apply_standard(
    kind: ProviderKind,
    host: Option<&str>,
    model: &str,
    body: &mut Value,
    options: &RichOptions,
) -> Result<()> {
    let fields = body
        .as_object_mut()
        .context("expected a provider request object")?;
    let level = standard_level(options, kind, host, model)?;
    // A level used to bypass the capability check, so a non-reasoning model
    // reported `<level> requested` while the wire carried no level at all. Both
    // the report and the encoder read this one predicate now.
    let supports_effort = super::model_supports_effort_for_provider(model, kind);
    match kind {
        ProviderKind::OpenAiChat => {
            fields.remove("enable_thinking");
            fields.remove("thinking_budget");
            if let Some(cap) = fields.remove("max_tokens") {
                fields.insert("max_completion_tokens".into(), cap);
            }
            if let Some(level) = level.filter(|_| supports_effort) {
                fields.insert("reasoning_effort".into(), json!(level));
            } else {
                fields.remove("reasoning_effort");
            }
        }
        ProviderKind::OpenAiResponses => {
            match level.filter(|_| supports_effort) {
                // Disabled thinking emits NO `reasoning` object, exactly like
                // legacy's converter:
                // `enabled && effort !== 'none' ? {effort, summary} : undefined`
                // (`convertAnthropicRequestToOpenAIResponses`, pinned by the
                // `converterRows` assertions in `tests/effort_wire_oracle.ts`).
                // `none` is not a universal member of `reasoning.effort`
                // (o3/o4-mini/gpt-5 reject it) and the request is already
                // "no reasoning" when the object is absent, so an explicit
                // `{"effort":"none"}` was a needless 400 for those models.
                Some("none") | None => {
                    fields.remove("reasoning");
                }
                Some(level) => {
                    fields.insert(
                        "reasoning".into(),
                        json!({"effort": level, "summary": "auto"}),
                    );
                }
            }
        }
        // Every other wire encoded its effort earlier (`thinking_parameters` /
        // `ChatThinking`); reaching here means `standard_effort()` misfired. An
        // error leaves the request unencoded and visible instead of panicking
        // the turn.
        other => bail!("standard effort encoding does not apply to {other:?}"),
    }
    Ok(())
}

/// Clamp a request budget to the wire's actual output cap.
///
/// `Ok(Some(tokens))` is the budget to send: at least `minimum`, and below the
/// cap. `Ok(None)` means the cap cannot hold a valid budget
/// (`max_tokens <= minimum`); the caller must degrade to adaptive/off instead
/// of failing the whole round. A below-minimum budget is clamped *up* to
/// `minimum` — Anthropic Messages (first party, Bedrock, Vertex) uses 1024,
/// every other wire uses 1 — rather than aborting the request.
pub(super) fn bound_budget(budget: u64, limit: &Value, minimum: u64) -> Result<Option<u64>> {
    let cap = limit
        .as_u64()
        .context("thinking budget requires an integer max_tokens")?;
    if cap <= minimum {
        return Ok(None);
    }
    let bounded = budget.min(cap - 1).max(minimum);
    Ok(Some(bounded))
}

pub(super) fn limit_generated_budget(
    kind: ProviderKind,
    wire: &mut Value,
    extra: &serde_json::Map<String, Value>,
    minimum: u64,
) -> Result<()> {
    let field = match kind {
        ProviderKind::OpenAiChat if !extra.contains_key("thinking_budget") => "/thinking_budget",
        k if k.is_anthropic_messages() && !extra.contains_key("thinking") => {
            "/thinking/budget_tokens"
        }
        _ => return Ok(()),
    };
    if let Some(budget) = wire.pointer(field).and_then(Value::as_u64) {
        match bound_budget(budget, &wire["max_tokens"], minimum)? {
            Some(budget) => *wire.pointer_mut(field).unwrap() = json!(budget),
            // No valid budget fits below this cap. Degrade to adaptive/off
            // rather than failing the round: drop the budget-bearing field and
            // let the provider default apply (Chat keeps `enable_thinking`).
            // The degradation is surfaced rather than silent so the operator
            // can raise `max_tokens` instead of wondering where thinking went.
            None => {
                eprintln!(
                    "[codeness] thinking budget dropped: max_tokens cap ({}) is too low to hold a budget of at least {minimum} tokens; degrading to the provider default. Raise max_tokens to keep explicit thinking.",
                    wire["max_tokens"].as_u64().unwrap_or(0)
                );
                let fields = wire
                    .as_object_mut()
                    .context("expected a provider request object")?;
                match kind {
                    ProviderKind::OpenAiChat => {
                        fields.remove("thinking_budget");
                    }
                    _ => {
                        fields.remove("thinking");
                    }
                }
            }
        }
    }
    Ok(())
}

/// Recompute the caller's budget against a retry-replaced output ceiling.
///
/// The adapter clamps the requested budget when it builds the body, so a body
/// reused for a retry still carries the clamp for the *previous* cap. A
/// `max_tokens` context-overflow 400 replaces that cap, so the budget has to be
/// re-derived from the request through the same seam the adapter used. Bodies
/// whose budget the operator supplied (`CLAUDE_CODE_EXTRA_BODY`) are left alone
/// for the same reason [`limit_generated_budget`] skips them.
pub(super) fn rebuild_request_budget(
    kind: ProviderKind,
    wire: &mut Value,
    model: &str,
    options: &RichOptions,
    max_tokens: u32,
    extra: &serde_json::Map<String, Value>,
) -> Result<()> {
    let field = match kind {
        ProviderKind::OpenAiChat if !extra.contains_key("thinking_budget") => "/thinking_budget",
        ProviderKind::Gemini if !extra.contains_key("generationConfig") => {
            "/generationConfig/thinkingConfig/thinkingBudget"
        }
        k if k.is_anthropic_messages() && !extra.contains_key("thinking") => {
            "/thinking/budget_tokens"
        }
        _ => return Ok(()),
    };
    if wire.pointer(field).and_then(Value::as_u64).is_none() {
        return Ok(());
    }
    if let Some(budget) =
        super::providers::effective_thinking_budget(kind, model, max_tokens, options)?
    {
        *wire.pointer_mut(field).expect("budget pointer just read") = json!(budget);
    } else if kind == ProviderKind::Gemini
        && let Some(config) = wire
            .get_mut("generationConfig")
            .and_then(Value::as_object_mut)
    {
        config.remove("thinkingConfig");
    }
    Ok(())
}

pub(super) fn operator_controls(
    kind: ProviderKind,
    fields: &serde_json::Map<String, Value>,
) -> bool {
    let keys: &[&str] = match kind {
        ProviderKind::OpenAiChat => &[
            "enable_thinking",
            "thinking_budget",
            "reasoning_effort",
            "thinking",
            "reasoning",
        ],
        ProviderKind::OpenAiResponses => &["reasoning"],
        ProviderKind::Gemini => &["generationConfig"],
        // Anthropic/Bedrock/Vertex spell the requested level as
        // `output_config.effort`. An operator body that sets it overrides the
        // effort the flip/footer would otherwise show, so it counts as a
        // custom body control too — otherwise `/effort status` reported a
        // budget that the extra body's effort had already replaced.
        _ => &["thinking", "output_config"],
    };
    fields.contains_key("model") || keys.iter().any(|k| fields.contains_key(*k))
}

const EFFORT_LEVELS: [&str; 6] = ["minimal", "low", "medium", "high", "xhigh", "max"];

pub(super) fn named_level(level: &str) -> Option<&'static str> {
    EFFORT_LEVELS.iter().copied().find(|&known| known == level)
}

fn field_location(field: &str) -> Value {
    json!(
        std::iter::once("body")
            .chain(field.split('.'))
            .collect::<Vec<_>>()
    )
}

pub(super) fn rejection_for(
    kind: ProviderKind,
    status: u16,
    body: &str,
    attempted: Option<&str>,
) -> Option<EffortRejection> {
    let field = effort_field(kind)?;
    // Do not turn a rejection of an unrelated/missing value into a replay.
    let attempted = attempted.filter(|level| *level != "none")?;
    if field_rejected_for(status, body, field) {
        return Some(EffortRejection::Field);
    }
    if let Some((parent, _)) = field.split_once('.') {
        if field_rejected_for(status, body, parent) {
            return Some(EffortRejection::Parent);
        }
    }
    let rejected = *EFFORT_LEVELS.iter().find(|&&level| level == attempted)?;
    level_alternative(status, body, field, rejected).map(|alternative| EffortRejection::LevelAs {
        rejected,
        alternative,
    })
}

/// A value error can still leave the effort field usable. Restrict the retry
/// to a provider-declared list for the exact field. Messages about budgets,
/// tools, or unrelated validation failures keep their original error.
fn level_alternative(status: u16, body: &str, field: &str, rejected: &str) -> Option<&'static str> {
    if !matches!(status, 400 | 422) {
        return None;
    }
    let value: Value = serde_json::from_str(body).ok()?;
    let allowed = if let Some(details) = value.get("detail").and_then(Value::as_array) {
        let [error] = details.as_slice() else {
            return None;
        };
        if error["loc"] != field_location(field)
            || error["type"] != "literal_error"
            || error["input"] != rejected
        {
            return None;
        }
        error.pointer("/ctx/expected")?.as_str()?
    } else {
        let error = value.get("error").unwrap_or(&value);
        let message = error["message"].as_str()?;
        // Messages errors lack param/code. Accept only this exact named-path
        // validation grammar, never arbitrary prose mentioning effort.
        let messages_list = (error["type"] == "invalid_request_error"
            && error.get("param").is_none())
        .then(|| message.strip_prefix(&format!("{field}: Input should be ")))
        .flatten();
        if let Some(list) = messages_list {
            return lower_allowed_level(list, rejected);
        }
        if error["param"] != field
            || !matches!(
                error["code"].as_str(),
                Some("invalid_value" | "unsupported_value" | "invalid_enum_value")
            )
        {
            return None;
        }
        static LIST: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(
                r"(?i)\b(?:supported values?(?: are)?|expected one of|(?:not|must be) one of)\b",
            )
            .unwrap()
        });
        let message = error["message"].as_str()?;
        &message[LIST.find(message)?.end()..]
    };
    lower_allowed_level(allowed, rejected)
}

fn lower_allowed_level(allowed: &str, rejected: &str) -> Option<&'static str> {
    let rejected_rank = EFFORT_LEVELS.iter().position(|&level| level == rejected)?;
    let mut highest = None;
    for word in allowed.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
        match word {
            "" | "and" | "or" | "none" => continue,
            level => match EFFORT_LEVELS.iter().position(|&known| known == level) {
                Some(rank) if rank == rejected_rank => return None,
                Some(rank) if rank < rejected_rank => highest = highest.max(Some(rank)),
                Some(_) => {}
                None => return None,
            },
        }
    }
    highest.map(|rank| EFFORT_LEVELS[rank])
}

/// Strict field rejection for an exact protocol path (including nested paths).
pub(super) fn field_rejected_for(status: u16, body: &str, field: &str) -> bool {
    if !matches!(status, 400 | 422) {
        return false;
    }
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    if let Some(items) = value.get("detail").and_then(Value::as_array) {
        return items.len() == 1
            && items[0].get("loc") == Some(&field_location(field))
            && matches!(
                items[0]["type"].as_str(),
                Some("extra_forbidden" | "value_error.extra")
            );
    }
    let error = value.get("error").unwrap_or(&value);
    let code = error["code"].as_str().unwrap_or_default();
    if let Some(param) = error["param"].as_str() {
        if param != field {
            return false;
        }
        if matches!(
            code,
            "unsupported_parameter" | "unknown_parameter" | "unrecognized_parameter"
        ) {
            return true;
        }
    }
    if matches!(
        code,
        "unsupported_value" | "invalid_value" | "invalid_enum_value"
    ) {
        return false;
    }
    let Some(msg) = error["message"].as_str() else {
        return false;
    };
    let field = regex::escape(field);
    let pattern = format!(
        r#"(?ix)^\s*(?:
            (?:unknown|unrecognized|unsupported|unexpected)\s+(?:request\s+)?(?:parameter|field|argument)(?:\s+supplied)?\s*[:=]?\s*['"`]?{field}['"`]?
            | (?:the\s+)?(?:parameter\s+)?['"`]?{field}['"`]?\s+(?:is\s+)?(?:not\s+(?:supported|allowed|recognized)|unsupported)(?:\s+(?:by|for|with)\s+(?:this|the)\s+model)?
            | additional\s+properties\s+are\s+not\s+allowed\s*\(\s*['"`]{field}['"`]\s+was\s+unexpected\s*\)
        )\s*[.!]?\s*$"#
    );
    regex::Regex::new(&pattern).is_ok_and(|regex| regex.is_match(msg))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wire_environment() -> crate::env_guard::EnvGuard {
        crate::env_guard::EnvGuard::set_multiple(&[
            ("CLAUDE_CODE_ALWAYS_ENABLE_EFFORT", "1"),
            ("CLAUDE_CODE_DISABLE_THINKING", "0"),
            ("CLAUDE_CODE_MODEL_CAPABILITIES", ""),
            ("MAX_THINKING_TOKENS", ""),
        ])
    }

    #[test]
    fn rejection_parser_requires_an_exact_field_and_explicit_lower_alternative() {
        let chat = json!({"detail":[{"loc":["body","reasoning_effort"],"type":"literal_error","input":"max","ctx":{"expected":"'low', 'medium' or 'high'"}}]}).to_string();
        assert_eq!(
            rejection_for(ProviderKind::OpenAiChat, 422, &chat, Some("max")),
            Some(EffortRejection::LevelAs {
                rejected: "max",
                alternative: "high"
            })
        );
        assert_eq!(
            rejection_for(ProviderKind::OpenAiChat, 500, &chat, Some("max")),
            None
        );
        assert_eq!(
            rejection_for(ProviderKind::OpenAiChat, 422, &chat, Some("xhigh")),
            None
        );
        assert_eq!(
            rejection_for(ProviderKind::OpenAiResponses, 422, &chat, Some("max")),
            None
        );
        assert_eq!(
            rejection_for(ProviderKind::OpenAiChat, 422, &chat, None),
            None
        );
        let responses = json!({"error":{"code":"invalid_value", "param":"reasoning.effort", "message":"Unsupported value: 'max'. Supported values are: 'low', 'medium', and 'high'."}}).to_string();
        assert_eq!(
            rejection_for(ProviderKind::OpenAiResponses, 400, &responses, Some("max")),
            Some(EffortRejection::LevelAs {
                rejected: "max",
                alternative: "high"
            })
        );
        let messages = json!({"type":"error","error":{"type":"invalid_request_error","message":"output_config.effort: Input should be 'low', 'medium' or 'high'"}}).to_string();
        assert_eq!(
            rejection_for(ProviderKind::Anthropic, 400, &messages, Some("xhigh")),
            Some(EffortRejection::LevelAs {
                rejected: "xhigh",
                alternative: "high"
            })
        );
        assert_eq!(
            rejection_for(ProviderKind::Anthropic, 400, &messages, Some("medium")),
            None,
            "a list that permits the attempted value is not an effort rejection"
        );
        for body in [
            json!({"error":{"param":"tools", "code":"invalid_value", "message":"Supported values are 'low', 'high'"}}).to_string(),
            json!({"detail":[{"loc":["body","reasoning_effort"],"type":"literal_error","input":"max","ctx":{"expected":"'high'"}},{"loc":["body","model"],"type":"value_error"}]}).to_string(),
            json!({"error":{"param":"reasoning_effort", "code":"invalid_value", "message":"Supported values are 'high', 'turbo'"}}).to_string(),
            json!({"error":{"message":"max effort is unsupported because the token budget is too small"}}).to_string(),
            "not json".into(),
        ] { assert_eq!(rejection_for(ProviderKind::OpenAiChat,400,&body,Some("max")), None, "{body}"); }
        assert_eq!(
            lower_allowed_level("'xhigh'", "high"),
            None,
            "never raise effort after rejection"
        );
    }

    #[test]
    fn nested_effort_rejections_preserve_independent_request_fields() {
        for (kind, field, parent) in [
            (
                ProviderKind::OpenAiResponses,
                "reasoning.effort",
                "reasoning",
            ),
            (
                ProviderKind::Anthropic,
                "output_config.effort",
                "output_config",
            ),
        ] {
            let reject =
                json!({"error":{"code":"unsupported_parameter","param":field}}).to_string();
            let parsed = rejection_for(kind, 400, &reject, Some("max")).unwrap();
            assert_eq!(parsed, EffortRejection::Field);
            assert_eq!(
                rejection_for(kind, 400, &reject, Some("none")),
                None,
                "an explicit off instruction must not become a provider default"
            );
            let mut body = json!({parent:{"effort":"max", "format":{"type":"json_schema"},"task_budget":{"type":"tokens","total":20000}}});
            assert!(parsed.apply(&mut body, field));
            assert!(body[parent].get("effort").is_none());
            assert!(body[parent].get("format").is_some());
            assert!(body[parent].get("task_budget").is_some());
            assert!(!EffortRejection::Parent.apply(&mut body, field));
            let mut body = json!({parent:{"effort":"max"}});
            assert!(parsed.apply(&mut body, field));
            assert!(body.get(parent).is_none(), "remove empty parent");
            let mut body = json!({parent:{"effort":"max","summary":"auto"}});
            assert_eq!(
                EffortRejection::Parent.apply(&mut body, field),
                parent == "reasoning"
            );
            let mut body = json!({parent:{"effort":"low"}});
            assert!(
                !EffortRejection::LevelAs {
                    rejected: "max",
                    alternative: "high"
                }
                .apply(&mut body, field)
            );
            assert_eq!(body[parent]["effort"], "low");
        }
    }

    #[test]
    fn learned_effort_contract_is_scoped_to_endpoint_wire_and_model() {
        let a =
            GatewaySupport::for_client(ProviderKind::Anthropic, None, "https://one.example.test")
                .unwrap();
        let b = GatewaySupport::for_client(
            ProviderKind::OpenAiResponses,
            None,
            "https://one.example.test",
        )
        .unwrap();
        let c =
            GatewaySupport::for_client(ProviderKind::Anthropic, None, "https://two.example.test")
                .unwrap();
        a.record_rejection("deployment", EffortRejection::Field);
        assert_eq!(a.rejection("deployment"), Some(EffortRejection::Field));
        assert_eq!(a.rejection("other"), None);
        assert_eq!(b.rejection("deployment"), None);
        assert_eq!(c.rejection("deployment"), None);
        assert_ne!(a.rejection_key("deployment"), b.rejection_key("deployment"));
        assert_ne!(a.rejection_key("deployment"), c.rejection_key("deployment"));
        a.clear_rejections_for("deployment");
        assert_eq!(a.rejection("deployment"), None);
    }

    #[test]
    fn adjusted_reports_retain_selection_without_claiming_server_execution() {
        for (request, expected) in [
            (EffortReport::Requested("high".into()), "max→high"),
            (EffortReport::Requested("xhigh".into()), "max→xhigh"),
            (EffortReport::SwitchOnly, "max→provider-set"),
            (EffortReport::Unavailable, "max→unavailable"),
            (EffortReport::Off, "max→off"),
        ] {
            let report = request.with_selection(Some("max"));
            assert_eq!(report.compact_label(), expected);
            assert_eq!(report.label(), expected);
            assert!(report.description().contains("Selected effort: max"));
        }
        let report = EffortReport::RequestedWithBudget {
            level: "high".into(),
            tokens: 2048,
        }
        .with_selection(Some("max"));
        assert_eq!(report.requested_level(), Some("high"));
        assert!(report.wire_label().contains("2k tokens"));
        assert!(
            !EffortReport::Requested("max".into())
                .wire_label()
                .contains("adaptive")
        );
        assert_eq!(EffortReport::Auto.with_selection(None), EffortReport::Auto);
        assert_eq!(
            EffortReport::Off.with_selection(Some("none")),
            EffortReport::Off
        );
        assert_eq!(
            EffortReport::CustomBody.with_selection(Some("max")),
            EffortReport::CustomBody
        );
        assert_eq!(
            EffortReport::Requested("max".into()).with_selection(Some("max")),
            EffortReport::Requested("max".into())
        );
    }

    #[test]
    fn caller_budget_precedence_matrix_includes_zero() {
        for (caller, environment, expected) in [
            (None, None, None),
            (None, Some(-1), None),
            (None, Some(0), None),
            (None, Some(4096), Some(4096)),
            (Some(0), None, None),
            (Some(0), Some(-1), None),
            (Some(0), Some(0), None),
            (Some(0), Some(4096), None),
            (Some(2048), None, Some(2048)),
            (Some(2048), Some(-1), Some(2048)),
            (Some(2048), Some(0), Some(2048)),
            (Some(2048), Some(4096), Some(2048)),
        ] {
            let options = RichOptions {
                thinking_budget_tokens: caller,
                ..Default::default()
            };
            assert_eq!(
                requested_budget(&options, environment),
                expected,
                "caller={caller:?}, MAX_THINKING_TOKENS={environment:?}"
            );
        }
    }

    #[test]
    fn standard_wires_use_the_resolved_choice_even_with_an_environment_default() {
        let _guard = crate::env_guard::EnvGuard::set_multiple(&[
            ("CLAUDE_CODE_EFFORT_LEVEL", "low"),
            ("CLAUDE_CODE_DISABLE_THINKING", "0"),
            ("CLAUDE_CODE_MODEL_CAPABILITIES", ""),
            ("MAX_THINKING_TOKENS", ""),
        ]);
        assert_eq!(EffortReport::Auto.wire_label(), "auto (provider default)");
        assert_eq!(EffortReport::Auto.compact_label(), "auto");
        for kind in [ProviderKind::OpenAiChat, ProviderKind::OpenAiResponses] {
            let field = effort_field(kind).unwrap();
            let mut body = json!({"model":"deployment-a"});
            for level in [Some("high"), None, Some("none")] {
                let options = RichOptions {
                    reasoning_effort: level.map(str::to_owned),
                    thinking_budget_tokens: Some(8192),
                    ..Default::default()
                };
                apply_standard(kind, None, "deployment-a", &mut body, &options).unwrap();
                let expected = match (kind, level) {
                    (ProviderKind::OpenAiResponses, Some("none")) => None,
                    _ => level,
                };
                assert_eq!(effort_value(&body, field), expected, "{kind:?} {level:?}");
                if expected.is_none() {
                    assert!(body.get("reasoning").is_none());
                    assert!(body.get("reasoning_effort").is_none());
                }
                assert!(body.get("thinking_budget").is_none());
            }
        }
    }

    #[test]
    fn model_switch_recomputes_wire_level_from_the_original_selection() {
        let _guard = crate::env_guard::EnvGuard::set_multiple(&[
            ("CLAUDE_CODE_DISABLE_THINKING", "0"),
            (
                "CLAUDE_CODE_MODEL_CAPABILITIES",
                "full=effort,max_effort;limited=effort;off=thinking",
            ),
            ("MAX_THINKING_TOKENS", ""),
        ]);
        let options = RichOptions {
            reasoning_effort: Some("max".into()),
            ..Default::default()
        };
        for kind in [ProviderKind::OpenAiChat, ProviderKind::OpenAiResponses] {
            let field = effort_field(kind).unwrap();
            for (model, expected) in [
                ("full", Some("max")),
                ("limited", Some("high")),
                ("off", None),
                ("full", Some("max")),
            ] {
                let mut body = json!({"model":model});
                apply_standard(kind, None, model, &mut body, &options).unwrap();
                assert_eq!(effort_value(&body, field), expected, "{kind:?} {model}");
            }
        }
    }

    #[test]
    fn responses_disabled_and_none_omit_the_entire_reasoning_object() {
        let _environment = wire_environment();
        let cases = [
            RichOptions {
                thinking_mode: Some("disabled".into()),
                reasoning_effort: Some("high".into()),
                thinking_budget_tokens: Some(2048),
                ..Default::default()
            },
            RichOptions {
                thinking_mode: Some("enabled".into()),
                reasoning_effort: Some("none".into()),
                thinking_budget_tokens: Some(2048),
                ..Default::default()
            },
        ];

        for options in cases {
            let mut body = json!({
                "model": "gpt-5.4",
                "input": [],
                "reasoning": {"effort": "high", "summary": "auto", "extra": "stale"}
            });
            apply_standard(
                ProviderKind::OpenAiResponses,
                Some("api.openai.com"),
                "gpt-5.4",
                &mut body,
                &options,
            )
            .unwrap();
            assert_eq!(
                body,
                json!({"model": "gpt-5.4", "input": []}),
                "thinking_mode={:?}, reasoning_effort={:?}",
                options.thinking_mode,
                options.reasoning_effort
            );
        }
    }

    #[test]
    fn responses_named_levels_emit_the_exact_reasoning_object() {
        let _environment = wire_environment();
        for level in ["low", "medium", "high", "xhigh"] {
            let options = RichOptions {
                thinking_mode: Some("adaptive".into()),
                reasoning_effort: Some(level.into()),
                ..Default::default()
            };
            let mut body = json!({
                "model": "gpt-5.4",
                "input": [],
                "reasoning": {"effort": "none", "extra": "stale"}
            });
            apply_standard(
                ProviderKind::OpenAiResponses,
                Some("api.openai.com"),
                "gpt-5.4",
                &mut body,
                &options,
            )
            .unwrap();
            assert_eq!(
                body,
                json!({
                    "model": "gpt-5.4",
                    "input": [],
                    "reasoning": {"effort": level, "summary": "auto"}
                }),
                "level={level}"
            );
        }
    }
}
