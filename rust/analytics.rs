//! Analytics service — event metadata types, sink routing and gating.
//!
//! Port of the dependency-free parts of `src/services/analytics/`:
//! `index.ts` (event shape + queue), `config.ts` (global gating),
//! `sink.ts` (routing), `sinkKillswitch.ts`, and the pure half of
//! `datadog.ts` (record building). The network transports stay separate:
//! `metadata.ts`, `growthbook.ts` and `firstPartyEventLoggingExporter.ts`
//! are not in this file, and the dispatch entry points here take the
//! remote-config values as arguments rather than reaching for them.
//!
//! ## Verification limit, stated plainly
//!
//! In this restored source tree `src/services/analytics/index.ts` has its
//! dispatch **gutted**: `logEvent` and `logEventAsync` bodies are literally
//! `void eventName; void metadata; return`, and `attachAnalyticsSink` opens
//! with `void newSink; return`. `sink.ts::initializeAnalyticsSink()` attaches
//! two no-op closures. So the *live* legacy behaviour of this subsystem is
//! "analytics do nothing", and a faithful port of the entry points would be a
//! port of dead code.
//!
//! What is ported here is the **constructed-but-unattached** routing logic —
//! the bodies below the early returns — because that is the behaviour the
//! original product has and the only thing worth parity. The dead-code state
//! of the fork is recorded rather than reproduced; see
//! [`legacy_dispatch_is_gutted`] for the assertions that pin it.
//!
//! ## Parity decision (lane 15): INERT BY PARITY — do not wire this up
//!
//! Resolved deliberately, not left unwired by omission. A bun probe of the
//! real modules (`.tmp-analytics-probe/probe.ts`, `probe2.ts`, run against
//! `src/services/analytics/`) drove `attachAnalyticsSink` + `logEvent` +
//! `logEventAsync` through both a probe-supplied recording sink and the
//! fork's own `initializeAnalyticsSink()`, with `DISABLE_TELEMETRY`,
//! `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC` and `NODE_ENV` unset, spying on
//! `fetch`, `http.request` and `https.request`:
//!
//! ```text
//!   isAnalyticsDisabled_bareEnv:  false
//!   SINK_CALLS_after_probe_attach:      0
//!   SINK_CALLS_after_fork_initializer:  0
//!   LEAF_datadog_netAttempts: 0   LEAF_1p_netAttempts: 0   NET_LOG: []
//! ```
//!
//! Nothing is sent. A second probe that set `NODE_ENV=production` (which
//! the legacy analytics helper requires) and called the leaf transports *directly*,
//! bypassing the gutted dispatch, also recorded zero network attempts.
//!
//! The reason differs from telemetry's, and the difference is the whole point
//! of [`dispatch_gate`]'s ordering: `isAnalyticsDisabled()` is **open** in a
//! bare environment, so no environment variable is what stops analytics here.
//! The sever is a code-level unconditional `return` upstream of every gate,
//! which means no setting of `NODE_ENV`, `DISABLE_TELEMETRY` or anything else
//! re-opens it. [`dispatch_gate`] returns `Err` for every input for that
//! reason, and [`InertReason`] distinguishes it from the env-driven layer so
//! a future round cannot mistake the two.
//!
//! Third and independent: this module has **no transport at all** — no
//! `reqwest`/`hyper`/`TcpStream`/URL literal anywhere in its non-test code,
//! which [`network_nothing_in_this_module_reaches_a_network`] pins. Even with
//! the legacy sever removed there is nothing to send through, so "wire up
//! analytics" is not a one-line handoff but a new network dependency.

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;

// ---------------------------------------------------------------------------
// Metadata shape (index.ts LogEventMetadata)
// ---------------------------------------------------------------------------

/// The metadata a caller may attach to an analytics event.
///
/// Legacy types it as `{ [key: string]: boolean | number | undefined }` —
/// **strings are deliberately excluded** so code snippets and file paths
/// cannot be logged by accident. `Value::Null` stands in for the `undefined`
/// arm: present in the map, but not a real value. The companion brand type
/// `AnalyticsMetadata_I_VERIFIED_THIS_IS_NOT_CODE_OR_FILEPATHS` is a
/// type-level `never` upstream and carries no runtime meaning, so it is not
/// ported — the contract it enforces is documented here instead.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub type LogEventMetadata = Map<String, Value>;

/// Strips the `_PROTO_*` keys a payload carries for the privileged 1P
/// BigQuery columns, so nothing unredacted fans out to general-access
/// storage (`index.ts::stripProtoFields`).
///
/// Legacy returns the *same reference* when there is nothing to strip; the
/// Rust signature takes by value, which makes that identity observable only
/// through `Cow`. Taking and returning an owned `Value` keeps the call sites
/// simple and is behaviourally identical for every caller in `sink.ts`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn strip_proto_fields(metadata: Value) -> Value {
    let Some(obj) = metadata.as_object() else {
        return metadata;
    };
    if !obj.keys().any(|key| key.starts_with("_PROTO_")) {
        return metadata;
    }
    let mut kept = Map::new();
    for (key, value) in obj {
        if !key.starts_with("_PROTO_") {
            kept.insert(key.clone(), value.clone());
        }
    }
    Value::Object(kept)
}

/// Apply the shared log scrubber to an analytics payload. The metadata contract
/// excludes free-form content, but callers can still pass a string by mistake;
/// this is the sink-side backstop that keeps credentials, prompts, file bodies,
/// terminal controls, and home paths out of a queued record.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn redact_analytics_metadata(metadata: &LogEventMetadata) -> LogEventMetadata {
    match crate::error_log::redact_json_for_log(&Value::Object(metadata.clone())) {
        Value::Object(redacted) => redacted,
        _ => LogEventMetadata::new(),
    }
}

// ---------------------------------------------------------------------------
// Environment gates (config.ts + utils/envUtils.ts + utils/privacyLevel.ts)
// ---------------------------------------------------------------------------

/// `isEnvTruthy` from `src/utils/envUtils.ts`.
///
/// Lowercases and trims, then accepts exactly `1` / `true` / `yes` / `on`.
/// The trim is `String.prototype.trim`, which strips Unicode whitespace, so
/// the leading-`ç` test below is not a joke — `trim()` must not eat it.
pub fn is_env_truthy(raw: Option<&str>) -> bool {
    let Some(value) = raw else { return false };
    matches!(
        trimmed_lowercase(value).as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn trimmed_lowercase(value: &str) -> String {
    // JS String::trim removes WhiteSpace + LineTerminator. char::is_whitespace
    // covers the pattern-whitespace set (space, tab, LF, CR, VT, FF, NBSP, BOM,
    // and the Unicode Z category), which is the useful approximation here.
    value.trim_matches(js_whitespace).to_lowercase()
}

fn js_whitespace(c: char) -> bool {
    c.is_whitespace() || c == '\u{feff}'
}

/// The three ordered privacy levels from `src/utils/privacyLevel.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivacyLevel {
    Default,
    NoTelemetry,
    EssentialTraffic,
}

/// `getPrivacyLevel`. The env vars are checked for **presence**, not truth —
/// `isEnvTruthy` is not applied. That makes `DISABLE_TELEMETRY=0` disable
/// telemetry, because `"0"` is a non-empty string in JS. Parity requires
/// keeping that quirk, so `Some("")` is the only unset-like value.
pub fn get_privacy_level(env: &dyn Fn(&str) -> Option<String>) -> PrivacyLevel {
    if present(env(ESSENTIAL_TRAFFIC_ENV_VAR)) {
        PrivacyLevel::EssentialTraffic
    } else if present(env("DISABLE_TELEMETRY")) {
        PrivacyLevel::NoTelemetry
    } else {
        PrivacyLevel::Default
    }
}

fn present(value: Option<String>) -> bool {
    matches!(value.as_deref(), Some(s) if !s.is_empty())
}

/// `isTelemetryDisabled` — true at *both* restricted levels.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_telemetry_disabled(env: &dyn Fn(&str) -> Option<String>) -> bool {
    get_privacy_level(env) != PrivacyLevel::Default
}

/// `isAnalyticsDisabled` from `config.ts`: test env, any third-party cloud
/// provider, or a telemetry opt-out.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_analytics_disabled(env: &dyn Fn(&str) -> Option<String>) -> bool {
    if env("NODE_ENV").as_deref() == Some("test") {
        return true;
    }
    for var in [
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_USE_FOUNDRY",
    ] {
        if is_env_truthy(env(var).as_deref()) {
            return true;
        }
    }
    is_telemetry_disabled(env)
}

/// `isFeedbackSurveyDisabled` from `config.ts`.
///
/// Deliberately **not** the same predicate as [`is_analytics_disabled`]: the
/// survey is a local prompt with no transcript data, so Bedrock/Vertex/Foundry
/// do not suppress it. Conflating the two was the tempting simplification.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_feedback_survey_disabled(env: &dyn Fn(&str) -> Option<String>) -> bool {
    env("NODE_ENV").as_deref() == Some("test") || is_telemetry_disabled(env)
}

/// The env var whose presence restricts traffic, spelled once so
/// [`is_essential_traffic_only`] and [`get_essential_traffic_only_reason`]
/// cannot drift apart (`privacyLevel.ts:21` and `:51` read the same name).
pub const ESSENTIAL_TRAFFIC_ENV_VAR: &str = "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC";

/// `isEssentialTrafficOnly` (`privacyLevel.ts:34-36`).
///
/// This is NOT part of the gutted analytics dispatch. Legacy calls it from
/// fifteen live sites — `src/services/api/grove.ts:55` and `:235`,
/// `src/utils/releaseNotes.ts:89`, `src/utils/model/modelCapabilities.ts:87`,
/// `src/services/policyLimits/index.ts:514`, `src/services/claudeAiLimits.ts:222`,
/// `src/utils/fastMode.ts:409`, `src/components/Feedback.tsx:523`,
/// `src/commands/feedback/index.ts:19`, `src/services/api/bootstrap.ts:43`,
/// `src/services/api/metricsOptOut.ts:57`, `src/services/api/referral.ts:276`,
/// `src/services/api/overageCreditGrant.ts:78`, `src/bridge/trustedDevice.ts:135`,
/// `src/utils/log.ts:174` — to suppress *nonessential outbound requests*, which
/// is a different product promise from "analytics are off". A caller that only
/// consults [`is_analytics_disabled`] keeps fetching release notes under
/// `DISABLE_TELEMETRY=1`.
///
/// Presence, not truth: `privacyLevel.ts:21` is a bare `if (process.env.X)`, so
/// `"0"` and `"false"` restrict traffic. That is why this does not go through
/// [`is_env_truthy`], and why `Some("")` — falsy in JS — is the only unset-like
/// value. Same rule as [`get_privacy_level`], whose arm order it inherits.
pub fn is_essential_traffic_only(env: &dyn Fn(&str) -> Option<String>) -> bool {
    get_privacy_level(env) == PrivacyLevel::EssentialTraffic
}

/// `getEssentialTrafficOnlyReason` (`privacyLevel.ts:50-55`).
///
/// The user-facing "unset X to re-enable" string. Note what legacy does NOT
/// report: `DISABLE_TELEMETRY` restricts telemetry but is not an
/// essential-traffic cause, so with only that var set this returns `None`
/// while [`is_analytics_disabled`] is true. Telling a user to unset
/// `DISABLE_TELEMETRY` to re-enable release notes would be a lie, hence the
/// asymmetry is pinned by a test rather than "tidied" into symmetry.
pub fn get_essential_traffic_only_reason(
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<&'static str> {
    if present(env(ESSENTIAL_TRAFFIC_ENV_VAR)) {
        Some(ESSENTIAL_TRAFFIC_ENV_VAR)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// MCP tool-detail metadata (metadata.ts)
// ---------------------------------------------------------------------------

/// `local-agent` — the Cowork/agent entrypoint (`metadata.ts:106`). It has no
/// ZDR concept, so every MCP name is loggable there.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const LOCAL_AGENT_ENTRYPOINT: &str = "local-agent";

/// `claudeai-proxy` (`metadata.ts:109`): claude.ai-proxied connectors are
/// official by construction because they come from claude.ai's own server list.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const CLAUDEAI_PROXY_MCP_SERVER_TYPE: &str = "claudeai-proxy";

/// The process globals the two MCP-detail predicates read, injected as one
/// value so the sink and its tests do not touch process globals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ToolDetailsGate<'a> {
    /// `process.env.CLAUDE_CODE_ENTRYPOINT`.
    pub entrypoint: Option<&'a str>,
    /// `getMcpServerType(connection)` — the tool's server transport type.
    pub mcp_server_type: Option<&'a str>,
    /// `getLoggingSafeMcpBaseUrl(config)`: **already normalized** (query string
    /// and one trailing slash removed). That is the contract
    /// [`crate::mcp_registry::is_official_mcp_url`] documents; passing a raw
    /// URL fails closed, exactly as legacy's `Set.has` does.
    pub mcp_server_base_url: Option<&'a str>,
    /// `feature('CHICAGO_MCP')`. The Rust CLI has no bun feature bundle, but
    /// injecting the flag keeps both reserved-set states testable.
    pub chicago_mcp_feature: bool,
}

impl<'a> Default for ToolDetailsGate<'a> {
    fn default() -> Self {
        Self {
            entrypoint: None,
            mcp_server_type: None,
            mcp_server_base_url: None,
            chicago_mcp_feature: chicago_mcp_feature_enabled(),
        }
    }
}

/// `feature('CHICAGO_MCP')` for this build. One named source for the
/// production value, so the reserved set below cannot disagree with the rest
/// of the computer-use surface.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn chicago_mcp_feature_enabled() -> bool {
    crate::skills::build_feature_enabled("CHICAGO_MCP")
}

/// `BUILTIN_MCP_SERVER_NAMES` contents for a `CHICAGO_MCP` build
/// (`metadata.ts:129-137`). These are first-party servers whose names are
/// fixed reserved strings, so logging them is not PII.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const CHICAGO_MCP_BUILTIN_SERVER_NAMES: &[&str] =
    &[crate::computer_use::common::COMPUTER_USE_MCP_SERVER_NAME];

/// `BUILTIN_MCP_SERVER_NAMES` as the build sees it.
///
/// Legacy gates the whole set on `feature('CHICAGO_MCP')` because the
/// `computer-use` name reservation (`main.tsx:1483`, `config.ts:641`) is
/// itself gated: without the feature a user can configure a `computer-use`
/// server of their own, and its name must stay sanitized.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn builtin_mcp_server_names(chicago_mcp_feature: bool) -> &'static [&'static str] {
    if chicago_mcp_feature {
        CHICAGO_MCP_BUILTIN_SERVER_NAMES
    } else {
        &[]
    }
}

/// `BUILTIN_MCP_SERVER_NAMES.has(serverName)`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_builtin_mcp_server_name(server_name: &str, chicago_mcp_feature: bool) -> bool {
    builtin_mcp_server_names(chicago_mcp_feature).contains(&server_name)
}

/// `extractMcpToolDetails`' return shape (`metadata.ts:176-206`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct McpToolDetails {
    /// `parts[1]` — the server segment.
    pub server_name: String,
    /// `parts.slice(2).join('__')` — a tool name may itself contain `__`.
    pub tool_name: String,
}

/// `extractMcpToolDetails` (`metadata.ts:176-206`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn extract_mcp_tool_details(tool_name: &str) -> Option<McpToolDetails> {
    if !tool_name.starts_with("mcp__") {
        return None;
    }
    let mut parts = tool_name.split("__");
    parts.next(); // the literal "mcp" prefix
    let server_name = parts.next()?;
    // `split` keeps trailing empty segments, just like JS `String.split`.
    let tool_name = parts.collect::<Vec<_>>().join("__");
    if server_name.is_empty() || tool_name.is_empty() {
        return None;
    }
    Some(McpToolDetails {
        server_name: server_name.to_owned(),
        tool_name,
    })
}

/// `isAnalyticsToolDetailsLoggingEnabled` (`metadata.ts:102-115`).
///
/// Arms are checked in legacy order: entrypoint, then proxy transport type,
/// then the official-URL registry. The registry lookup is fail-closed by
/// [`crate::mcp_registry::is_official_mcp_url`]; an empty base URL never
/// reaches it, matching JS's falsy `mcpServerBaseUrl &&`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_analytics_tool_details_logging_enabled(gate: &ToolDetailsGate<'_>) -> bool {
    is_analytics_tool_details_logging_enabled_with(gate, crate::mcp_registry::is_official_mcp_url)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn is_analytics_tool_details_logging_enabled_with(
    gate: &ToolDetailsGate<'_>,
    is_official_url: impl FnOnce(&str) -> bool,
) -> bool {
    if gate.entrypoint == Some(LOCAL_AGENT_ENTRYPOINT) {
        return true;
    }
    if gate.mcp_server_type == Some(CLAUDEAI_PROXY_MCP_SERVER_TYPE) {
        return true;
    }
    if let Some(base_url) = gate.mcp_server_base_url.filter(|url| !url.is_empty()) {
        if is_official_url(base_url) {
            return true;
        }
    }
    false
}

/// `mcpToolDetailsForAnalytics` (`metadata.ts:145-167`): the spreadable
/// `{mcpServerName, mcpToolName}` pair, or `None` where legacy returns `{}`.
///
/// A reserved built-in server name passes without consulting the transport or
/// URL gate; otherwise the gate must open.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn mcp_tool_details_for_analytics(
    tool_name: &str,
    gate: &ToolDetailsGate<'_>,
) -> Option<McpToolDetails> {
    mcp_tool_details_for_analytics_with(tool_name, gate, crate::mcp_registry::is_official_mcp_url)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn mcp_tool_details_for_analytics_with(
    tool_name: &str,
    gate: &ToolDetailsGate<'_>,
    is_official_url: impl FnOnce(&str) -> bool,
) -> Option<McpToolDetails> {
    let details = extract_mcp_tool_details(tool_name)?;
    if !is_builtin_mcp_server_name(&details.server_name, gate.chicago_mcp_feature)
        && !is_analytics_tool_details_logging_enabled_with(gate, is_official_url)
    {
        return None;
    }
    Some(details)
}

/// The MCP half of one `tengu_tool_use_*` event's metadata.
///
/// `runToolUse` computes the server type and the logging-safe base URL once
/// from the session's `mcpClients` (`toolExecution.ts:367-373`), and every tool
/// event spreads both in (`:387-401`, `:515-529`, and the remaining call
/// sites) followed by `mcpToolDetailsForAnalytics(...)`. This is that
/// construction step for the Rust tree: the two ported helpers do the lookup,
/// and the existing gate decides the name pair.
///
/// A matching connection is authoritative. A connected stdio server reports no
/// base URL even if `gate` carries one, because legacy passes the helper's
/// `undefined`; a failed/needs-auth server likewise reports neither. With no
/// matching connection the gate's own values are kept, which is the r146 sink
/// seam for a caller that has no live registry.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn tool_use_mcp_metadata(
    tool_name: &str,
    connections: &[crate::mcp::McpServerConnection<'_>],
    gate: ToolDetailsGate<'_>,
) -> LogEventMetadata {
    tool_use_mcp_metadata_with(
        tool_name,
        connections,
        gate,
        crate::mcp_registry::is_official_mcp_url,
    )
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn tool_use_mcp_metadata_with(
    tool_name: &str,
    connections: &[crate::mcp::McpServerConnection<'_>],
    gate: ToolDetailsGate<'_>,
    is_official_url: impl FnOnce(&str) -> bool,
) -> LogEventMetadata {
    let server_type = crate::mcp::get_mcp_server_type(tool_name, connections);
    let base_url = crate::mcp::get_mcp_server_base_url_from_tool_name(tool_name, connections);
    let matched = crate::mcp::find_mcp_server_connection(tool_name, connections).is_some();
    let effective = ToolDetailsGate {
        mcp_server_type: if matched {
            server_type.map(crate::mcp::McpServerType::as_str)
        } else {
            gate.mcp_server_type
        },
        mcp_server_base_url: if matched {
            base_url.as_deref()
        } else {
            gate.mcp_server_base_url
        },
        ..gate
    };

    let mut metadata = LogEventMetadata::new();
    if let Some(server_type) = effective.mcp_server_type {
        metadata.insert(
            "mcpServerType".into(),
            Value::String(server_type.to_owned()),
        );
    }
    if let Some(base_url) = effective.mcp_server_base_url.filter(|url| !url.is_empty()) {
        metadata.insert(
            "mcpServerBaseUrl".into(),
            Value::String(base_url.to_owned()),
        );
    }
    if let Some(details) =
        mcp_tool_details_for_analytics_with(tool_name, &effective, is_official_url)
    {
        metadata.insert("mcpServerName".into(), Value::String(details.server_name));
        metadata.insert("mcpToolName".into(), Value::String(details.tool_name));
    }
    metadata
}

// ---------------------------------------------------------------------------
// Sampling (firstPartyEventLogger.ts::shouldSampleEvent)
// ---------------------------------------------------------------------------

/// The `tengu_event_sampling_config` shape: event name -> `{ sample_rate }`
/// with the rate in 0..=1. Events absent from the map log at 100%.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub type EventSamplingConfig = Map<String, Value>;

/// Outcome of a sampling decision, mirroring the legacy `number | null | 0`
/// return. The distinction between `NotSampled` and `Unsampled` is load
/// bearing: `sink.ts` drops the event on the former and logs it without a
/// `sample_rate` key on the latter.
#[derive(Debug, Clone, Copy, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum SampleDecision {
    /// Returned `0` — rate configured at zero, or the coin flip missed. Drop.
    NotSampled,
    /// Returned `null` — no config, invalid config, or rate `>= 1`. Log with
    /// no `sample_rate` added to the metadata.
    Unsampled,
    /// Returned a positive rate. Log, and add `sample_rate`.
    Sampled(f64),
}

/// `shouldSampleEvent`, with the randomness injected.
///
/// `roll` is the stand-in for `Math.random()`. Passing it in rather than
/// calling a global RNG is what makes the probabilistic arm testable without
/// flakiness, and it keeps this module free of a `rand` dependency.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn should_sample_event(
    event_name: &str,
    config: &EventSamplingConfig,
    roll: impl FnOnce() -> f64,
) -> SampleDecision {
    let Some(entry) = config.get(event_name).and_then(Value::as_object) else {
        // "If no config for this event, log at 100% rate (no sampling)."
        return SampleDecision::Unsampled;
    };
    let Some(sample_rate) = entry.get("sample_rate").and_then(Value::as_f64) else {
        // Legacy guards `typeof sampleRate !== 'number'`. Note that a JSON
        // string "0.5" is *not* a number and so falls off the sampling path
        // entirely rather than being coerced.
        return SampleDecision::Unsampled;
    };
    if !(0.0..=1.0).contains(&sample_rate) || sample_rate.is_nan() {
        return SampleDecision::Unsampled;
    }
    if sample_rate >= 1.0 {
        // "Log everything — no need to add metadata."
        return SampleDecision::Unsampled;
    }
    if sample_rate <= 0.0 {
        return SampleDecision::NotSampled;
    }
    if roll() < sample_rate {
        SampleDecision::Sampled(sample_rate)
    } else {
        SampleDecision::NotSampled
    }
}

// ---------------------------------------------------------------------------
// Sink killswitch (sinkKillswitch.ts)
// ---------------------------------------------------------------------------

/// The two sinks that can be killed independently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum SinkName {
    Datadog,
    FirstParty,
}

impl SinkName {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            SinkName::Datadog => "datadog",
            SinkName::FirstParty => "firstParty",
        }
    }
}

/// The GrowthBook config name behind the per-sink killswitch. Mangled
/// ("frond boric") upstream on purpose; the string is the wire key.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SINK_KILLSWITCH_CONFIG_NAME: &str = "tengu_frond_boric";

/// `isSinkKilled`. Takes the cached config value as an argument because
/// resolving it means calling GrowthBook, and `growthbook.ts::isGrowthBookEnabled`
/// calls back into `is1PEventLoggingEnabled` — looking the config up from
/// inside the sink-enabled checks would recurse. Legacy documents the same
/// constraint and calls this only at per-event dispatch sites.
///
/// The `=== true` comparison is exact: legacy notes that the GrowthBook
/// accessor guards on `!== undefined`, so a cached JSON `null` reaches here
/// rather than falling back to `{}`. `null` is not `true`, so the sink stays
/// alive — fail-open, as specified.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_sink_killed(sink: SinkName, cached_config: Option<&Value>) -> bool {
    cached_config
        .and_then(Value::as_object)
        .and_then(|config| config.get(sink.as_str()))
        .and_then(Value::as_bool)
        == Some(true)
}

// ---------------------------------------------------------------------------
// Datadog record building (datadog.ts, the pure half)
// ---------------------------------------------------------------------------

/// The `tengu_log_datadog_events` GrowthBook gate name.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const DATADOG_GATE_NAME: &str = "tengu_log_datadog_events";

/// `DATADOG_ALLOWED_EVENTS` — the allow-list that keeps arbitrary event names
/// off the Datadog bill. Anything outside this set is dropped before it ever
/// reaches the batch.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const DATADOG_ALLOWED_EVENTS: &[&str] = &[
    "chrome_bridge_connection_succeeded",
    "chrome_bridge_connection_failed",
    "chrome_bridge_disconnected",
    "chrome_bridge_tool_call_completed",
    "chrome_bridge_tool_call_error",
    "chrome_bridge_tool_call_started",
    "chrome_bridge_tool_call_timeout",
    "tengu_api_error",
    "tengu_api_success",
    "tengu_brief_mode_enabled",
    "tengu_brief_mode_toggled",
    "tengu_brief_send",
    "tengu_cancel",
    "tengu_compact_failed",
    "tengu_exit",
    "tengu_flicker",
    "tengu_init",
    "tengu_model_fallback_triggered",
    "tengu_oauth_error",
    "tengu_oauth_success",
    "tengu_oauth_token_refresh_failure",
    "tengu_oauth_token_refresh_success",
    "tengu_oauth_token_refresh_lock_acquiring",
    "tengu_oauth_token_refresh_lock_acquired",
    "tengu_oauth_token_refresh_starting",
    "tengu_oauth_token_refresh_completed",
    "tengu_oauth_token_refresh_lock_releasing",
    "tengu_oauth_token_refresh_lock_released",
    "tengu_query_error",
    "tengu_session_file_read",
    "tengu_started",
    "tengu_tool_use_error",
    "tengu_tool_use_granted_in_prompt_permanent",
    "tengu_tool_use_granted_in_prompt_temporary",
    "tengu_tool_use_rejected_in_prompt",
    "tengu_tool_use_success",
    "tengu_uncaught_exception",
    "tengu_unhandled_rejection",
    "tengu_voice_recording_started",
    "tengu_voice_toggled",
    "tengu_team_mem_sync_pull",
    "tengu_team_mem_sync_push",
    "tengu_team_mem_sync_started",
    "tengu_team_mem_entries_capped",
];

/// `DATADOG_ALLOWED_EVENTS.has` — an exact, case-sensitive membership test.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn datadog_event_allowed(event_name: &str) -> bool {
    DATADOG_ALLOWED_EVENTS.contains(&event_name)
}

/// `TAG_FIELDS` — the fields promoted into `ddtags` for dashboard filtering.
/// The order is the wire order: `ddtags` is a comma-joined string, and a
/// reordered list changes the bytes Datadog indexes.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const TAG_FIELDS: &[&str] = &[
    "arch",
    "clientType",
    "errorType",
    "http_status_range",
    "http_status",
    "kairosActive",
    "model",
    "platform",
    "provider",
    "skillMode",
    "subscriptionType",
    "toolName",
    "userBucket",
    "userType",
    "version",
    "versionBase",
];

/// `camelToSnakeCase`: insert `_` before every ASCII uppercase letter and
/// lowercase it. Not a general camel→snake converter — a leading capital
/// yields a leading underscore, and digits are left alone.
pub fn camel_to_snake_case(input: &str) -> String {
    // Equivalent to str.replace(/[A-Z]/g, l => '_' + l.toLowerCase()). Only
    // ASCII A-Z is in the class, so `to_ascii_lowercase` rather than
    // `to_lowercase`: a Turkish locale must not turn "I" into "ı".
    let mut out = String::with_capacity(input.len() + 4);
    for c in input.chars() {
        if c.is_ascii_uppercase() {
            out.push('_');
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// The `^(\d+\.\d+\.\d+-dev\.\d{8})\.t\d+\.sha[a-f0-9]+$` dev-version
/// truncation, as a `LazyLock` because `regex` is already a workspace dep and
/// hand-rolling the matcher would be a second implementation to keep honest.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
static DEV_VERSION_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"^(\d+\.\d+\.\d+-dev\.\d{8})\.t\d+\.sha[a-f0-9]+$")
        .expect("dev version regex is valid")
});

/// Truncate a dev build version to base + date, dropping the timestamp and
/// sha segments so one nightly does not fan out into a new series per build.
///
/// Legacy uses `.replace(re, "$1")`, which only rewrites a **full** match —
/// the pattern is anchored, so a version that differs anywhere falls through
/// untouched. `2.0.53-dev.20251124.t173302.sha526cc6a` becomes
/// `2.0.53-dev.20251124`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn truncate_dev_version(version: &str) -> String {
    DEV_VERSION_RE.replace(version, "${1}").into_owned()
}

/// `getFlushIntervalMs`: `parseInt(env || '', 10) || DEFAULT`.
///
/// The `||` chain is what makes this worth its own function. `parseInt`
/// accepts a leading sign and stops at the first non-digit, so `"2000ms"`
/// yields `2000`; a parse failure or a literal `0` then falls through to the
/// default, which means **the interval cannot be configured to zero**.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_flush_interval_ms(raw: Option<&str>) -> u64 {
    match parse_int_prefix(raw.unwrap_or("")) {
        // A literal 0 parses fine but is falsy, so the `||` chain treats it
        // as unset. The interval cannot be configured to zero.
        Some(v) if v != 0 => v,
        _ => DEFAULT_FLUSH_INTERVAL_MS,
    }
}

/// The `DEFAULT_FLUSH_INTERVAL_MS` from `datadog.ts`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const DEFAULT_FLUSH_INTERVAL_MS: u64 = 15000;

/// Batch size that forces an immediate flush (`MAX_BATCH_SIZE`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MAX_BATCH_SIZE: usize = 100;

/// `getTimeoutMs`-style JS `parseInt(str, 10)` over a prefix of ASCII digits
/// with an optional sign, skipping leading whitespace. Returns `None` where
/// JS returns `NaN`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn parse_int_prefix(input: &str) -> Option<u64> {
    let trimmed = input.trim_start_matches(js_whitespace);
    let (sign, digits) = match trimmed.as_bytes().first() {
        Some(b'+') => (1i64, &trimmed[1..]),
        Some(b'-') => (-1i64, &trimmed[1..]),
        _ => (1i64, trimmed),
    };
    let consumed: String = digits.chars().take_while(|c| c.is_ascii_digit()).collect();
    if consumed.is_empty() {
        return None;
    }
    let magnitude: u64 = consumed.parse().ok()?;
    if sign < 0 {
        // JS would produce a negative number; the caller's `|| default`
        // treats a negative as truthy and keeps it. A u64 cannot hold it, and
        // no sane flush interval is negative, so surface it as the parse
        // failing rather than silently wrapping.
        return None;
    }
    Some(magnitude)
}

/// `NUM_USER_BUCKETS`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const NUM_USER_BUCKETS: u64 = 30;

/// `getUserBucket`: `parseInt(sha256(userId).hex.slice(0, 8), 16) % 30`.
///
/// Buckets let alerting count *users* impacted rather than *events* emitted,
/// since a few retrying clients can dominate an event count. Hashing keeps
/// the raw user id out of the analytics backend.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn user_bucket(user_id: &str) -> u64 {
    let digest = Sha256::digest(user_id.as_bytes());
    let prefix = u32::from_be_bytes(digest[..4].try_into().expect("sha256 yields >= 4 bytes"));
    u64::from(prefix) % NUM_USER_BUCKETS
}

/// A single serialised Datadog log record.
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct DatadogLog {
    pub ddsource: String,
    pub ddtags: String,
    pub message: String,
    pub service: String,
    pub hostname: String,
    /// `env` comes from `USER_TYPE`; legacy emits the key even when the var is
    /// unset (JS `undefined` survives the spread but not `JSON.stringify` —
    /// see [`to_json`]).
    pub env: Option<String>,
    /// Flattened searchable attributes, already snake-cased.
    pub attributes: Map<String, Value>,
}

impl DatadogLog {
    /// Serialise the way `axios` would: `JSON.stringify` drops `undefined`
    /// valued keys, so an unset `env` disappears rather than becoming `null`.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn to_json(&self) -> Value {
        let mut out = Map::new();
        out.insert("ddsource".into(), Value::String(self.ddsource.clone()));
        out.insert("ddtags".into(), Value::String(self.ddtags.clone()));
        out.insert("message".into(), Value::String(self.message.clone()));
        out.insert("service".into(), Value::String(self.service.clone()));
        out.insert("hostname".into(), Value::String(self.hostname.clone()));
        if let Some(env) = &self.env {
            out.insert("env".into(), Value::String(env.clone()));
        }
        for (key, value) in &self.attributes {
            out.insert(key.clone(), value.clone());
        }
        Value::Object(out)
    }
}

/// What varies per call site that this module must not reach for itself.
///
/// Legacy reads all of this from process globals (`getAPIProvider()`,
/// `process.env`, `getUserBucket()`'s memoized config). Injecting it is what
/// lets the record builder be tested with no config file, no credentials and
/// no network.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct DatadogContext<'a> {
    /// `getAPIProvider()`. Datadog only ever receives first-party events.
    pub api_provider: &'a str,
    /// `process.env.NODE_ENV`.
    pub node_env: Option<&'a str>,
    /// `process.env.USER_TYPE` — also the `env` tag on every record.
    pub user_type: Option<&'a str>,
    /// `getUserBucket()`, precomputed (it is memoized upstream).
    pub user_bucket: u64,
    /// `getCanonicalName(normalizeModelStringForAPI(model))` for the model
    /// short-name; `None` when the model is unknown to the caller.
    pub model_canonical: Option<&'a str>,
    /// Whether that canonical name appears in `MODEL_COSTS`.
    pub model_is_known: bool,
    /// MCP server metadata for the tool whose event this is. Legacy reads it
    /// from the tool's own server connection at each `toolExecution.ts` call
    /// site; the sink has no connection, so the caller supplies it. The
    /// default carries this build's `CHICAGO_MCP` value and no server.
    pub mcp_tool_details: ToolDetailsGate<'a>,
    /// The session's live MCP connections, for the two tool-name helpers that
    /// derive `mcpServerType` / `mcpServerBaseUrl`
    /// (`toolExecution.ts:367-373`). A matching connection overrides the
    /// corresponding gate field; an empty slice is "no live registry at this
    /// construction site", which leaves the caller-supplied gate in charge.
    pub mcp_connections: &'a [crate::mcp::McpServerConnection<'a>],
}

/// Outcome of building a record, so the caller can tell *why* nothing was
/// queued. Legacy returns `void` and the reason is invisible; distinguishing
/// them here costs nothing and makes the drop paths testable.
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum TrackOutcome {
    /// `NODE_ENV !== 'production'` — the very first guard, before anything
    /// else is even consulted.
    NotProduction,
    /// Third-party provider (Bedrock / Vertex / Foundry).
    ThirdPartyProvider,
    /// `initializeDatadog()` reported not-initialized.
    NotInitialized,
    /// Event name is outside `DATADOG_ALLOWED_EVENTS`.
    EventNotAllowed,
    /// A record was produced and should join the batch.
    Queued(DatadogLog),
}

/// The legacy analytics helper's guard chain and record construction, minus the HTTP.
///
/// `initialized` is the `datadogInitialized` flag; legacy would lazily await
/// `initializeDatadog()` when it is `None`, which is a network-side-effect
/// decision the caller owns.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn build_datadog_record(
    event_name: &str,
    properties: &LogEventMetadata,
    metadata: &LogEventMetadata,
    ctx: &DatadogContext<'_>,
    initialized: bool,
) -> TrackOutcome {
    // 1. `process.env.NODE_ENV !== 'production'`. Note this is an exact
    //    string compare, not isEnvTruthy, so NODE_ENV=Production is *not*
    //    production and gets dropped.
    if ctx.node_env != Some("production") {
        return TrackOutcome::NotProduction;
    }
    // 2. Never ship events for 3P providers.
    if ctx.api_provider != "firstParty" {
        return TrackOutcome::ThirdPartyProvider;
    }
    // 3. Cached init result.
    if !initialized {
        return TrackOutcome::NotInitialized;
    }
    // 4. Allow-list.
    if !datadog_event_allowed(event_name) {
        return TrackOutcome::EventNotAllowed;
    }

    // Build `allData` = { ...restMetadata, ...envContext, ...properties,
    // userBucket }. `metadata` and `env_context` are already flattened by the
    // caller (legacy destructures `envContext` out of `getEventMetadata()`),
    // so the three maps merge in that precedence order.
    let mut all_data = Map::new();
    for source in [metadata, properties] {
        for (key, value) in source {
            if value.is_null() {
                // Legacy spreads keep `undefined`-valued keys as *present*
                // properties, but every later guard tests `!== undefined`,
                // so retaining them here would change tag membership.
                all_data.remove(key);
                continue;
            }
            all_data.insert(key.clone(), value.clone());
        }
    }
    all_data = redact_analytics_metadata(&all_data);
    all_data.insert("userBucket".into(), Value::Number(ctx.user_bucket.into()));

    // Normalize MCP tool names to "mcp" — a per-server name would blow up
    // cardinality.
    if let Some(tool_name) = all_data.get("toolName").and_then(Value::as_str) {
        if tool_name.starts_with("mcp__") {
            // `mcpToolDetailsForAnalytics` (`metadata.ts:145-167`) plus the
            // `mcpServerType` / `mcpServerBaseUrl` spread from `runToolUse`
            // (`toolExecution.ts:367-401`). Legacy computes the pair at each
            // tool-execution call site; this sink is the Rust construction
            // site, and it is inert by parity (see the module docs), but the
            // values are derived here so the record shape is right whenever a
            // transport is attached.
            let mcp_metadata =
                tool_use_mcp_metadata(tool_name, ctx.mcp_connections, ctx.mcp_tool_details);
            all_data.insert("toolName".into(), Value::String("mcp".into()));
            for (key, value) in mcp_metadata {
                all_data.entry(key).or_insert(value);
            }
        }
    }

    // Normalize model names for cardinality reduction — external users only.
    if ctx.user_type != Some("ant") {
        if all_data.get("model").and_then(Value::as_str).is_some() {
            let mapped = match ctx.model_canonical {
                Some(canonical) if ctx.model_is_known => canonical.to_string(),
                _ => "other".into(),
            };
            all_data.insert("model".into(), Value::String(mapped));
        }
    }

    if let Some(version) = all_data.get("version").and_then(Value::as_str) {
        let truncated = truncate_dev_version(version);
        all_data.insert("version".into(), Value::String(truncated));
    }

    // `status` collides with a Datadog reserved field, so it is renamed and
    // the original removed. The range tag only appears when the first digit
    // is 1-5; a `status` of 0 or 9 yields `http_status` with no range.
    if let Some(status) = all_data.get("status") {
        if !status.is_null() {
            let code = value_to_js_string(status);
            all_data.insert("http_status".into(), Value::String(code.clone()));
            if let Some(first) = code.chars().next() {
                if ('1'..='5').contains(&first) {
                    all_data.insert(
                        "http_status_range".into(),
                        Value::String(format!("{first}xx")),
                    );
                }
            }
        }
        all_data.remove("status");
    }

    // `event:<name>` leads the tag list because `message` is a Datadog
    // reserved field that the search and aggregation APIs cannot query.
    // TAG_FIELDS order is the wire order — ddtags is a comma-joined string.
    let mut tags = vec![format!("event:{event_name}")];
    for field in TAG_FIELDS {
        let Some(value) = all_data.get(*field) else {
            continue;
        };
        if value.is_null() {
            continue;
        }
        tags.push(format!(
            "{}:{}",
            camel_to_snake_case(field),
            value_to_js_string(value)
        ));
    }

    // Every field is also emitted as a searchable attribute, snake-cased.
    let mut attributes = Map::new();
    for (key, value) in &all_data {
        if value.is_null() {
            continue;
        }
        attributes.insert(camel_to_snake_case(key), value.clone());
    }

    TrackOutcome::Queued(DatadogLog {
        ddsource: "nodejs".into(),
        ddtags: tags.join(","),
        message: event_name.into(),
        service: "claude-code".into(),
        hostname: "claude-code".into(),
        env: ctx.user_type.map(str::to_string),
        attributes,
    })
}

/// `String(value)` for the subset of types that reach this point — analytics
/// metadata is numbers and booleans by contract, and the tag fields are
/// strings. JS and Rust format floats identically for integers; for a
/// non-integer JS drops a trailing `.0` that `{}` would keep, so route
/// through that rule.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn value_to_js_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                return i.to_string();
            }
            if let Some(u) = n.as_u64() {
                return u.to_string();
            }
            let f = n.as_f64().unwrap_or(0.0);
            if f == f.trunc() && f.abs() < 1e15 {
                format!("{}", f as i64)
            } else {
                format!("{f}")
            }
        }
        Value::Null => "null".into(),
        other => other.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Sink routing (sink.ts)
// ---------------------------------------------------------------------------

/// Where a routed event went. The two sinks are independent: Datadog is
/// gated on its killswitch and feature flag, 1P on its killswitch alone.
/// A `None` payload means that sink received nothing — distinct from an
/// empty map, which legacy would still deliver as an event with no
/// metadata fields.
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct RoutedEvent {
    pub event_name: String,
    /// Payload sent to Datadog — `_PROTO_*`-stripped when delivered.
    pub datadog: Option<LogEventMetadata>,
    /// Payload sent to 1P — full, `_PROTO_*` keys intact for the exporter to
    /// hoist into privileged proto columns.
    pub first_party: Option<LogEventMetadata>,
}

/// `sink.ts::logEventImpl`, with the remote-config lookups as arguments.
///
/// `datadog_enabled` is `shouldTrackDatadog()`'s answer — computing it means
/// consulting the killswitch and the GrowthBook cache, both of which the
/// caller owns since neither is reachable offline. Returns `None` only when
/// the sampling decision dropped the event; a fully-gated-off pair of sinks
/// still reports a (delivered-nowhere) route so callers can distinguish
/// sampling drops from sink gating.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn route_event(
    event_name: &str,
    metadata: &LogEventMetadata,
    sample_decision: SampleDecision,
    datadog_enabled: bool,
    first_party_killed: bool,
) -> Option<RoutedEvent> {
    // "If sample result is 0, the event was not selected for logging."
    if sample_decision == SampleDecision::NotSampled {
        return None;
    }

    let mut enriched = redact_analytics_metadata(metadata);
    if let SampleDecision::Sampled(rate) = sample_decision {
        // Only a *positive* rate is recorded; `null` means log without
        // annotating, so no `sample_rate` key appears.
        enriched.insert("sample_rate".into(), serde_json::json!(rate));
    }

    let datadog = if datadog_enabled {
        // Datadog is general-access storage: strip the PII-tagged keys.
        match strip_proto_fields(Value::Object(enriched.clone())).as_object() {
            Some(stripped) => Some(stripped.clone()),
            None => Some(LogEventMetadata::new()),
        }
    } else {
        None
    };

    // `logEventTo1P` bails on `isSinkKilled('firstParty')` — and on the
    // logger being absent, which the caller folds into the same flag.
    let first_party = if first_party_killed {
        None
    } else {
        Some(enriched)
    };

    Some(RoutedEvent {
        event_name: event_name.into(),
        datadog,
        first_party,
    })
}

/// `shouldTrackDatadog`'s decision tree, given the two inputs it consults.
///
/// The killswitch is checked **first** and wins outright, before any gate
/// state. Then an explicit in-session gate value; only when that is still
/// unset does the previous-session cache get consulted, and a throw there
/// means false.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn should_track_datadog(
    killed: bool,
    gate_state: Option<bool>,
    cached_gate: Result<bool, ()>,
) -> bool {
    if killed {
        return false;
    }
    if let Some(enabled) = gate_state {
        return enabled;
    }
    cached_gate.unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Pre-sink queue (index.ts)
// ---------------------------------------------------------------------------

/// An event logged before the sink attached.
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct QueuedEvent {
    pub event_name: String,
    pub metadata: LogEventMetadata,
    pub async_: bool,
}

/// The queue that holds events logged before `attachAnalyticsSink()`.
///
/// Legacy drains asynchronously via `queueMicrotask` to keep startup latency
/// out of the critical path; the drain is a synchronous loop here because
/// there is no event loop to yield to, and the ordering contract still holds.
#[derive(Debug, Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct EventQueue {
    events: VecDeque<QueuedEvent>,
    dropped_events: u64,
}

/// The pre-sink queue is a startup buffer, not durable storage. Keep the newest
/// events and count evictions so a failure storm before attachment cannot grow
/// memory without bound.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MAX_QUEUED_EVENTS: usize = 1024;

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl EventQueue {
    /// Returns `true` when the event was retained. At the cap the oldest event
    /// is evicted, preserving drain order for everything still in the queue.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn push(&mut self, event: QueuedEvent) -> bool {
        self.events.push_back(event);
        if self.events.len() > MAX_QUEUED_EVENTS {
            self.events.pop_front();
            self.dropped_events = self.dropped_events.saturating_add(1);
            return false;
        }
        true
    }

    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Take every queued event in the order it was logged, emptying the
    /// queue. Legacy snapshots the array and clears it *before* dispatching,
    /// so an event logged from inside a sink re-entry queues fresh rather
    /// than being visited twice.
    pub fn drain(&mut self) -> Vec<QueuedEvent> {
        self.events.drain(..).collect()
    }

    pub fn dropped_event_count(&self) -> u64 {
        self.dropped_events
    }

    /// The `analytics_sink_attached` event that `USER_TYPE=ant` builds to
    /// report initialization timing — and `None` for everyone else.
    pub fn attach_report_event(&self, user_type: Option<&str>) -> Option<QueuedEvent> {
        if user_type != Some("ant") {
            return None;
        }
        let mut metadata = LogEventMetadata::new();
        metadata.insert(
            "queued_event_count".into(),
            Value::Number(self.events.len().into()),
        );
        if self.dropped_events > 0 {
            metadata.insert(
                "queued_event_drop_count".into(),
                Value::Number(self.dropped_events.into()),
            );
        }
        Some(QueuedEvent {
            event_name: "analytics_sink_attached".into(),
            metadata,
            async_: false,
        })
    }
}

/// A sink slot, modelling `index.ts`'s module-level `let sink: AnalyticsSink |
/// null`.
///
/// Attaching is idempotent: the first call wins and later calls are no-ops,
/// which is what lets legacy call it from both the `preAction` hook (for
/// subcommands) and `setup()` (for the default command) with no coordination.
#[derive(Debug, Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SinkSlot<T> {
    sink: Option<T>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl<T> SinkSlot<T> {
    /// Attach `new_sink`. Returns `false` — without touching the slot — if a
    /// sink is already attached.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn attach(&mut self, new_sink: T) -> bool {
        if self.sink.is_some() {
            return false;
        }
        self.sink = Some(new_sink);
        true
    }

    pub fn is_attached(&self) -> bool {
        self.sink.is_some()
    }

    /// The attached sink, if any. Only [`emit_event`] should need this in
    /// production code — it is the accessor that lets the gate stay the
    /// enforcement point instead of a suggestion.
    pub fn get(&self) -> Option<&T> {
        self.sink.as_ref()
    }
}

// ---------------------------------------------------------------------------
// Entry point (index.ts logEvent / logEventAsync) — inert in this fork
// ---------------------------------------------------------------------------

/// Why the analytics path cannot deliver anything.
///
/// Two layers, kept **separate on purpose**. Telemetry's [`crate::telemetry`]
/// resolves to a single story because its env gate is itself hardcoded shut;
/// analytics is not — its env gate is demonstrably *open* by default, so
/// collapsing the two would record the wrong cause and invite the wrong fix.
///
/// [`crate::telemetry`]: crate::telemetry::InertReason
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum InertReason {
    /// The outer sever, and the one that actually binds: `index.ts::logEvent`
    /// and `logEventAsync` have bodies of literally `void eventName; void
    /// metadata; return`, and `attachAnalyticsSink` opens with `void newSink;
    /// return`. Unconditional — it consults no environment variable, so
    /// nothing a user or a config can set opens it. Everything below it in
    /// `sink.ts` is therefore unreachable, including the constructed routing
    /// this module ports; `initializeAnalyticsSink()` compounds it by
    /// attaching two no-op closures, and `initializeAnalyticsGates()`
    /// hard-sets the Datadog gate to `false`.
    LegacyDispatchIsGutted,
    /// The env layer (`config.ts::isAnalyticsDisabled`): `NODE_ENV=test`, a
    /// truthy Bedrock/Vertex/Foundry flag, or a privacy-level opt-out. Modelled
    /// because it *would* bind if the sever above were removed — not because
    /// it is what stops traffic today. [`analytics_env_gate`] exposes it on its
    /// own terms so that claim stays testable.
    AnalyticsDisabledByEnv,
}

/// The env layer alone, with no knowledge of the gutted dispatch.
///
/// Split out so [`dispatch_gate`]'s ordering is inspectable: telemetry's
/// parity rests on its env gate being closed, and analytics' does not, so the
/// two gates must not be expressed as one predicate.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn analytics_env_gate(env: &dyn Fn(&str) -> Option<String>) -> Result<(), InertReason> {
    if is_analytics_disabled(env) {
        Err(InertReason::AnalyticsDisabledByEnv)
    } else {
        Ok(())
    }
}

/// Whether legacy's analytics dispatch can deliver anything at all.
///
/// `false`, and mirroring [`crate::telemetry::is_telemetry_enabled`]'s role: a
/// function returning a constant rather than a literal inline, so the gate
/// below reads as a chain instead of dead code after an unconditional return.
/// The value is a fact about this fork's source, not about the environment —
/// `index.ts` returns before touching `sink`, so no env var changes this.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn legacy_dispatch_is_live() -> bool {
    false
}

/// Whether an analytics event could reach a sink right now.
///
/// Ordering is load bearing. The dispatch is checked **first** and does not
/// read `env` at all, because it is a literal `return` in the source rather
/// than a runtime condition. Putting the env check first would report "would
/// have delivered" for the default environment — which the bun probe confirms
/// is in fact reachable as far as the env gate goes — and so would misattribute
/// the silence to a setting nobody changed.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn dispatch_gate(env: &dyn Fn(&str) -> Option<String>) -> Result<(), InertReason> {
    if !legacy_dispatch_is_live() {
        return Err(InertReason::LegacyDispatchIsGutted);
    }
    analytics_env_gate(env)
}

/// What an emit attempt did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct EmitReport {
    /// Events handed to an attached sink. `0` in every reachable
    /// configuration of this fork — [`emit_event`] is the only place that can
    /// raise it, and [`dispatch_gate`] is closed.
    pub delivered: usize,
    /// Events dropped on the floor, which is what legacy's `return` does.
    pub dropped: usize,
    /// Why nothing was delivered, when nothing was.
    pub reason: Option<InertReason>,
}

/// `index.ts::logEvent` / `logEventAsync`, as the fork actually behaves.
///
/// The only function here that takes an event, a sink slot and a way to
/// deliver together, which is what makes the gate the enforcement point: a
/// caller with a real sink cannot bypass it without editing this file and
/// [`dispatch_gate`] at once. `deliver` is injected rather than a method on a
/// trait so the seam can be tested with a counter — the analytics analogue of
/// telemetry's `RecordingTransport`, and the reason
/// `emit_never_reaches_the_attached_sink` proves *zero calls* instead of
/// asserting an absence.
///
/// Note what it does **not** do: queue. The pre-sink `eventQueue` lives below
/// the early `return` too, so legacy retains nothing — an event logged here is
/// dropped, not deferred. [`EventQueue`] is ported for the routing logic it
/// feeds, not as a buffer this entry point writes to.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn emit_event<T>(
    event: &QueuedEvent,
    slot: &SinkSlot<T>,
    env: &dyn Fn(&str) -> Option<String>,
    deliver: impl FnOnce(&T, &QueuedEvent),
) -> EmitReport {
    match dispatch_gate(env) {
        Ok(()) => match slot.get() {
            Some(sink) => {
                deliver(sink, event);
                EmitReport {
                    delivered: 1,
                    dropped: 0,
                    reason: None,
                }
            }
            // Legacy would queue here. Unreachable while the dispatch is
            // gutted, so the drop is reported rather than faked.
            None => EmitReport {
                delivered: 0,
                dropped: 1,
                reason: Some(InertReason::LegacyDispatchIsGutted),
            },
        },
        Err(reason) => EmitReport {
            delivered: 0,
            dropped: 1,
            reason: Some(reason),
        },
    }
}















































































 













 

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------
































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































 
