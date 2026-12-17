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
    pub(crate) fn requested_level(&self) -> Option<&str> {
        match self {
            Self::Requested(level) | Self::RequestedWithBudget { level, .. } => Some(level),
            _ => None,
        }
    }

    pub(crate) fn label(&self) -> String {
        match self {
            Self::Auto => "auto".into(),
            Self::Off => "off".into(),
            Self::Requested(level) => format!("{level} requested"),
            Self::RequestedWithBudget { level, tokens } => {
                format!("{level} requested · {tokens} token budget")
            }
            Self::Budget(n) => format!("{n} token budget"),
            Self::SwitchOnly => "on (provider-set effort)".into(),
            Self::CustomBody => "custom request".into(),
            Self::Unavailable => "unavailable".into(),
        }
    }

    /// A concise label that describes the thinking state actually sent on the
    /// wire, rather than what the user requested.
    ///
    /// - `Requested` without a budget means the provider applies adaptive
    ///   thinking at the named level, so it shows `"<level> · adaptive"`.
    /// - `RequestedWithBudget` shows `"<level> · <n>k tokens"` (rounded).
    /// - `Budget` (gateway-only, no level) shows `"<n>k tokens"`.
    /// - `Off` shows the warning form `"⚠ thinking off"`.
    /// - `SwitchOnly` shows `"on · provider-set"`.
    /// - Everything else falls back to [`Self::label`].
    pub(crate) fn wire_label(&self) -> String {
        match self {
            Self::Requested(level) => format!("{level} · adaptive"),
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
    rejected: Mutex<BTreeMap<String, EffortRejection>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EffortRejection {
    Field,
    MaxAs(&'static str),
}

impl EffortRejection {
    /// Change only the generated field rejected by the provider. An enum
    /// restriction on `max` has no effect on any other requested level.
    pub(super) fn apply(self, body: &mut Value, field: &str) -> bool {
        let Some(fields) = body.as_object_mut() else {
            return false;
        };
        match self {
            Self::Field => fields.remove(field).is_some(),
            Self::MaxAs(level) if fields.get(field).and_then(Value::as_str) == Some("max") => {
                fields.insert(field.into(), json!(level));
                true
            }
            Self::MaxAs(_) => false,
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
            ..Self::default()
        })
    }

    pub(super) fn is_standard(&self) -> bool {
        self.standard && !self.force_switch
    }

    /// One rejection is scoped to the (gateway origin, model, field) tuple. The
    /// field is fixed today (`reasoning_effort`), so the key is explicit about
    /// it rather than implicitly keyed on the whole body.
    fn rejection_key(&self, model: &str) -> String {
        format!("{}|{}|reasoning_effort", self.origin, model)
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
        self.rejection(model) == Some(EffortRejection::Field)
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
                if *known != EffortRejection::Field {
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

/// The distinct level above `high` documented by OpenAI for this deployment.
/// Model pages list snapshots and supported endpoints at
/// <https://developers.openai.com/api/docs/models>. A proxy can give a
/// deployment the same ID with a different contract.
pub(super) fn standard_max_level(
    kind: ProviderKind,
    host: Option<&str>,
    model: &str,
) -> Option<&'static str> {
    if host != Some("api.openai.com")
        || !matches!(
            kind,
            ProviderKind::OpenAiChat | ProviderKind::OpenAiResponses
        )
    {
        return None;
    }
    match model {
        "gpt-5.2"
        | "gpt-5.2-2025-12-11"
        | "gpt-5.4"
        | "gpt-5.4-2026-03-05"
        | "gpt-5.4-mini"
        | "gpt-5.4-mini-2026-03-17"
        | "gpt-5.4-nano"
        | "gpt-5.4-nano-2026-03-17"
        | "gpt-5.5"
        | "gpt-5.5-2026-04-23" => Some("xhigh"),
        "gpt-5.2-pro"
        | "gpt-5.2-pro-2025-12-11"
        | "gpt-5.2-codex"
        | "gpt-5.3-codex"
        | "gpt-5.4-pro"
        | "gpt-5.4-pro-2026-03-05"
        | "gpt-5.5-pro"
        | "gpt-5.5-pro-2026-04-23"
            if kind == ProviderKind::OpenAiResponses =>
        {
            Some("xhigh")
        }
        "gpt-5.6" | "gpt-5.6-sol" | "gpt-5.6-luna" | "gpt-5.6-terra" | "gpt-6-astra"
        | "gpt-6-luna" | "gpt-6.1-sol" | "gpt-6.1-terra" => Some("max"),
        _ => None,
    }
}

fn standard_level<'a>(
    options: &'a RichOptions,
    kind: ProviderKind,
    host: Option<&str>,
    model: &str,
) -> Result<Option<&'a str>> {
    if explicitly_off(options) {
        return Ok(Some("none"));
    }
    match options.reasoning_effort.as_deref() {
        Some("max") => Ok(Some(
            // A gateway deployment can declare `xhigh_effort`/`max_effort`
            // through `CLAUDE_CODE_MODEL_CAPABILITIES`. For those ids the table
            // has no host row, so the declared capability is what makes `max`
            // select `xhigh` instead of silently degrading to `high`.
            standard_max_level(kind, host, model)
                .or_else(|| {
                    super::providers::model_declares_effort_above_high(model, kind)
                        .then_some("xhigh")
                })
                .unwrap_or("high"),
        )),
        Some(level) if level.parse::<i64>().is_ok() => Ok(Some("high")),
        Some(level @ ("low" | "medium" | "high" | "xhigh")) => Ok(Some(level)),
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

pub(super) fn field_rejected(status: u16, body: &str) -> bool {
    field_rejected_for(status, body, "reasoning_effort")
}

/// A value error can still leave the effort field usable. Restrict the retry
/// to a provider-declared list for the exact field. Messages about budgets,
/// tools, or unrelated validation failures keep their original error.
pub(super) fn max_alternative(status: u16, body: &str) -> Option<&'static str> {
    if !matches!(status, 400 | 422) {
        return None;
    }
    let value: Value = serde_json::from_str(body).ok()?;
    let allowed = if let Some(details) = value.get("detail").and_then(Value::as_array) {
        let [error] = details.as_slice() else {
            return None;
        };
        if error["loc"] != json!(["body", "reasoning_effort"])
            || error["type"] != "literal_error"
            || error["input"] != "max"
        {
            return None;
        }
        error.pointer("/ctx/expected")?.as_str()?
    } else {
        let error = value.get("error").unwrap_or(&value);
        if error["param"] != "reasoning_effort"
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
    let levels = ["minimal", "low", "medium", "high", "xhigh"];
    let mut highest = None;
    for word in allowed.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
        match word {
            "" | "and" | "or" | "none" => continue,
            "max" => return None,
            level => match levels.iter().position(|&known| known == level) {
                Some(rank) => highest = highest.max(Some(rank)),
                None => return None,
            },
        }
    }
    highest.map(|rank| levels[rank])
}

/// Like [`field_rejected`], for a named effort field. Standard Chat rejects
/// `reasoning_effort`; standard Responses rejects the nested `reasoning` object.
pub(super) fn field_rejected_for(status: u16, body: &str, field: &str) -> bool {
    if !matches!(status, 400 | 422) {
        return false;
    }
    let Ok(value) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    if let Some(items) = value.get("detail").and_then(Value::as_array) {
        return items.len() == 1
            && items[0].get("loc") == Some(&serde_json::json!(["body", field]))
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
































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































 
