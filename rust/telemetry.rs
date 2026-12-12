//! Telemetry — local capture, enablement gates, and the OTLP export seam.
//!
//! Port of the dependency-free parts of `src/utils/telemetry/`:
//! `instrumentation.ts` (env parsing + bootstrap + shutdown timeout),
//! `logger.ts` (`ClaudeCodeDiagLogger`), `events.ts` (`redactIfDisabled`),
//! `pluginTelemetry.ts` (the twin-column privacy builders),
//! `skillLoadedEvent.ts` (the event field list), `betaSessionTracing.ts`
//! (the beta gate + content truncation + hash/dedup logic),
//! `sessionTracing.ts` (the enhanced-telemetry gate and span attribute
//! assembly), and `perfettoTracing.ts` (the whole Chrome Trace Event
//! writer — this one is pure local file output, so it is ported for real).
//!
//! ## What is *not* network here
//!
//! `src/utils/telemetry/instrumentation.ts` is gated twice over in this
//! restored tree: `initializeTelemetry` opens with a bare `return`
//! (`instrumentation.ts:403`) and `isTelemetryEnabled()` is hardcoded
//! `false` (`instrumentation.ts:314-316`), so the OTLP/Prometheus/BigQuery
//! exporter construction below those early-returns is unreachable in the
//! legacy fork. `logOTelEvent` is likewise gutted
//! (`events.ts:25-27`: `void eventName; void metadata; return`).
//!
//! Those bodies are still ported — they are the original product's
//! behaviour — but every byte that would leave the machine goes through the
//! [`OtlpTransport`] seam. Nothing in this module opens a socket, and no test
//! in it can upload anything. `analytics.rs` owns the Datadog/1P record
//! shapes and the privacy-level gate; this module does not duplicate them
//! (see the `Overlap with analytics.rs` note at the bottom of the file).
//!
//! ## Legacy state, pinned
//!
//! Two layers, and only the second one is the real guard:
//!
//! - [`legacy_instrumentation_is_gutted`] and
//!   [`export_gate_never_opens_in_this_fork`] assert this module's own
//!   constants — that the Rust gate is a constant `false` and stays shut for
//!   every environment. Necessary, but they cannot see the TypeScript.
//! - [`legacy_telemetry_dispatch_is_gutted`] (run by test
//!   `legacy_fork_state_is_pinned`) reads the five severs from `src/` on every
//!   `cargo test` — `isTelemetryEnabled`/`initializeTelemetry`/
//!   `isBigQueryMetricsEnabled`/`flushTelemetry` in `instrumentation.ts`,
//!   `logOTelEvent` in `events.ts`, and the `feature('PERFETTO_TRACING')`
//!   eraser plus default-false `isEnabled` in `perfettoTracing.ts`. This is
//!   what makes the "a future re-read of the TypeScript cannot quietly change
//!   what parity means here without a test disagreeing" claim true: restoring
//!   any one sever reddens that test instead of silently making the parked
//!   emitter live-by-accident. (Until this lane, the claim above was backed
//!   only by the Rust-side assertions — the sibling `analytics.rs` had the
//!   disk-side pin, this module did not.)
//!
//! ## Wiring verdict: this module stays unreachable ON PURPOSE (2026-10-13)
//!
//! The question this module owed an answer to was whether an orphaned 5.4k-line
//! telemetry port is an unfinished migration or a correct one. It is correct,
//! and the evidence is in the TypeScript, not in the Rust:
//!
//! - The customer OTLP path cannot run. `isTelemetryEnabled` is `return false`
//!   (`instrumentation.ts:314-316`), `initializeTelemetry` opens with a bare
//!   `return` (`:402-403`), `isBigQueryMetricsEnabled` is `return false`
//!   (`:326-328`) with its only consumer below the early return (`:447`), and
//!   `logOTelEvent` is `void eventName; void metadata; return`
//!   (`events.ts:21-27`).
//! - The internal analytics path cannot run either, and that is the part
//!   `analytics.rs` mirrors: `logEvent`/`logEventAsync`/`attachAnalyticsSink`
//!   all return before doing anything (`src/services/analytics/index.ts:95-97`,
//!   `:141-143`, `:159-161`), `initializeAnalyticsSink()` attaches a
//!   deliberately-empty sink (`sink.ts:108-113`), `initializeAnalyticsGates()`
//!   hardcodes the Datadog gate to `false` (`sink.ts:96-98`), and the 1P
//!   exporter's `export()` acknowledges the batch without ever calling
//!   `doExport` — which has zero call sites, so the `axios.post(this.endpoint)`
//!   at `firstPartyEventLoggingExporter.ts:579` is unreachable.
//! - Confirmed by execution, not by reading: importing the real
//!   `src/services/analytics/index.ts` under bun, attaching a recording sink,
//!   and calling `logEvent` + `logEventAsync` yields zero sink invocations.
//!   The same holds for the `src/utils/telemetry/` surface: its importers are
//!   real (`init.ts:311` calls `initializeTelemetry`, nine files call
//!   `logOTelEvent`, six import `sessionTracing`, `runAgent.ts:76-79` imports
//!   the Perfetto registry) but every one of them lands on a body that returns
//!   early or a gate that is false unless the user opts in by name.
//!
//! So legacy's *default* for telemetry in this restored tree is OFF, and off
//! independently at each layer — the no-op public API, the never-attached sink,
//! the false gate, and an exporter that acknowledges without sending. A Rust
//! module that reached the network "for parity" would make this fork phone home
//! on occasions the spec does not. That is the harder failure, so it is
//! forbidden structurally rather than by convention: [`export_pending`] is the
//! only route from a queued batch to an [`OtlpTransport`], it refuses on
//! [`export_gate`] before touching the transport, and
//! `network_nothing_in_this_module_reaches_a_network` fails the build if any
//! HTTP or socket client is ever named in non-test code here.
//!
//! One correction worth having on the record rather than in a comment: the
//! Perfetto trace writer (`perfettoTracing.ts`, ported as [`PerfettoTracer`])
//! looks like the exception — it is gated on its own env var
//! (`CLAUDE_CODE_PERFETTO_TRACE`, read at `perfettoTracing.ts:254`) and never
//! consults `isTelemetryEnabled`, so the OTLP hardcodes do not shut it down.
//! And its only initializer call is `instrumentation.ts:433`, *below* the bare
//! `return` at `:403`. But the initializer call site is the *weaker* of the two
//! reasons it is inert here, and this module said otherwise until lane
//! r55b-tel: the enabling block at `:260` is wrapped in
//! `feature('PERFETTO_TRACING')`, which measures **falsy** in this restore
//! (`.tmp-vim-probe/telemetry-inert-oracle.ts` under bun; output saved to
//! `.lane/telemetry-inert-oracle.json`). The probe called
//! `initializePerfettoTracing()` DIRECTLY, with `CLAUDE_CODE_PERFETTO_TRACE=1`
//! set by hand, bypassing the missing call site entirely, and still got
//! `enabled_after_init: false`, `startToolPerfettoSpan() -> ""`, and
//! `getPerfettoEvents().length === 0`. So `isEnabled` stays `false`
//! (`perfettoTracing.ts:94`) and `isPerfettoTracingEnabled()` (`:384`) is false
//! because the code that would set it never runs — for the shipped external
//! build the source says so outright (`:259` "entire block removed from external
//! builds"), and in this restore it measures falsy — not merely because nothing
//! calls the initializer. That distinction matters for the seam below: passing
//! `true` for `feature_perfetto_tracing` would arm the writer with no legacy
//! counterpart, so a startup call site must pass `false`. Nothing here runs by
//! default at all — which is why the fourth fact is the strongest form
//! of the conclusion: [`PerfettoTracer`] does file I/O only, and only after a
//! caller explicitly invokes [`PerfettoTracer::enable`], so the local-trace
//! capability is preserved as reachable-if-wired without any of it being wired.

use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet, VecDeque};

// ---------------------------------------------------------------------------
// Small shared primitives
// ---------------------------------------------------------------------------

/// `isEnvTruthy` (`src/utils/envUtils.ts:32-37`). Re-exported here rather
/// than re-derived: `analytics::is_env_truthy` already carries the
/// JS-trim/Unicode parity tests.
pub use crate::analytics::is_env_truthy;

/// `isEnvDefinedFalsy` (`src/utils/envUtils.ts:39-47`).
///
/// Three separate early-returns worth keeping distinct: `undefined` is false,
/// `''`/`'0'`-falsy strings are false (the `if (!envVar) return false` arm at
/// `:44`), and only the four literal spellings are "defined falsy". So
/// `DISABLE_TELEMETRY-style` presence semantics do NOT apply here —
/// `isEnvDefinedFalsy("maybe")` is false.
pub fn is_env_defined_falsy(raw: Option<&str>) -> bool {
    let Some(value) = raw else { return false };
    if value.is_empty() {
        return false;
    }
    let normalized = value.trim().to_lowercase();
    matches!(normalized.as_str(), "0" | "false" | "no" | "off")
}

/// `djb2Hash` (`src/utils/hash.ts:7-13`).
///
/// The JS loop iterates **UTF-16 code units** (`charCodeAt`), and every step
/// is truncated to a signed 32-bit int by `| 0`. Rust's `chars()` yields
/// scalar values, which differ from code units for anything outside the BMP —
/// hence the explicit UTF-16 encoding here. Getting this wrong changes the
/// Perfetto thread ids, so the non-BMP case is asserted in the tests.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn djb2_hash(s: &str) -> i32 {
    let mut hash: i32 = 0;
    for unit in s.encode_utf16() {
        let code = unit as i32;
        // `<<` in JS is ToInt32-then-shift-then-ToInt32, i.e. the low 32 bits
        // of a left shift - exactly `wrapping_shl`, whose shift amount is taken
        // mod 32 (5 < 32, so no rotation). `-` and `+` wrap the same way.
        hash = hash.wrapping_shl(5).wrapping_sub(hash).wrapping_add(code);
    }
    hash
}

/// `stringToNumericHash` (`perfettoTracing.ts:128-130`):
/// `Math.abs(djb2Hash(str)) || 1`.
///
/// `Math.abs` operates on doubles, so `Math.abs(-2147483648)` is the positive
/// `2147483648` — an i32 cannot hold that, which is why the widening to i64
/// happens before the absolute value.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn string_to_numeric_hash(s: &str) -> i64 {
    let wide = i64::from(djb2_hash(s));
    let abs = wide.abs();
    if abs == 0 { 1 } else { abs }
}

/// SHA-256 hex of `content`, lowercase.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn sha256_hex(content: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Reads an environment variable as a lossy string, matching the JS
/// `process.env.X` shape (present-or-undefined, never an error).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn process_env() -> impl Fn(&str) -> Option<String> {
    |name: &str| std::env::var(name).ok()
}

/// `parseInt(x, 10)` — the explicit-radix form, used by
/// `CLAUDE_CODE_PERFETTO_WRITE_INTERVAL_S` (`perfettoTracing.ts:285-288`).
///
/// Measured against Node: `"12abc"` -> 12, `"  30 "` -> 30, `"-5"` -> -5,
/// `"+7"` -> 7, and `"0x10"` -> **0** (radix 10 stops after the leading `0`; it
/// is not read as hex). A sign is only accepted when a digit follows it.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn parse_int_radix10(input: &str) -> Option<i64> {
    let trimmed = input.trim_start();
    let (sign, digits) = match trimmed.as_bytes().first() {
        Some(b'+') => (1, &trimmed[1..]),
        Some(b'-') => (-1, &trimmed[1..]),
        _ => (1, trimmed),
    };
    let mut end = 0;
    for (i, c) in digits.char_indices() {
        if c.is_ascii_digit() {
            end = i + c.len_utf8();
        } else {
            break;
        }
    }
    if end == 0 {
        return None;
    }
    digits[..end].parse::<i64>().ok().map(|v| sign * v)
}

/// `parseInt(x)` — the **no-radix** form, which is what every OTEL interval
/// knob uses (`instrumentation.ts:122-125`, `:508-510`, `:569-572`,
/// `:615-618`, `:635-637`). The difference from radix-10 is observable on one
/// input class: a `0x`/`0X` prefix is read as hexadecimal.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn parse_int_auto(input: &str) -> Option<i64> {
    let trimmed = input.trim_start();
    let (sign, rest) = match trimmed.as_bytes().first() {
        Some(b'+') => (1, &trimmed[1..]),
        Some(b'-') => (-1, &trimmed[1..]),
        _ => (1, trimmed),
    };
    if let Some(hex) = rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X")) {
        let mut end = 0;
        for (i, c) in hex.char_indices() {
            if c.is_ascii_hexdigit() {
                end = i + c.len_utf8();
            } else {
                break;
            }
        }
        if end > 0 {
            return i64::from_str_radix(&hex[..end], 16).ok().map(|v| sign * v);
        }
        // "0x" with no digits after it parses as NaN in JS.
        return None;
    }
    parse_int_radix10(input)
}

// ---------------------------------------------------------------------------
// instrumentation.ts — exporter selection and OTLP header parsing
// ---------------------------------------------------------------------------

/// `parseExporterTypes` (`instrumentation.ts:111-118`).
///
/// Order matters and is exactly the JS chain: trim the whole value, split on
/// `,`, drop empty segments, trim each, drop `none`. Note the first
/// `.filter(Boolean)` runs on the *untrimmed* segment, so `" none "` survives
/// the emptiness filter and is dropped only by the later `!== 'none'` compare
/// after trimming — which is why `"none"` and `" none , x "` both resolve the
/// same way.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn parse_exporter_types(value: Option<&str>) -> Vec<String> {
    let mut out = Vec::new();
    for segment in value.unwrap_or("").trim().split(',') {
        if segment.is_empty() {
            continue;
        }
        let trimmed = segment.trim();
        if trimmed != "none" {
            out.push(trimmed.to_string());
        }
    }
    out
}

/// The exporter-selection env vars, in the order `initializeTelemetry`
/// consults them (`instrumentation.ts:121`, `:208`, `:264`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const EXPORTER_SELECTION_VARS: [&str; 3] = [
    "OTEL_METRICS_EXPORTER",
    "OTEL_LOGS_EXPORTER",
    "OTEL_TRACES_EXPORTER",
];

/// `bootstrapTelemetry` (`instrumentation.ts:87-107`) expressed as the diff it
/// applies to an env map, rather than as mutation of the process.
///
/// Legacy deletes the `ANT_OTEL_*` variants, forces the three exporter vars to
/// `none`, deletes the protocol/endpoint/headers trio plus the beta and
/// CLAUDE_CODE_ENABLE_TELEMETRY switches. Returning the operations keeps this
/// testable and lets `main.rs` decide whether to apply them to the real
/// process (legacy does, and only for ant users on startup).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn bootstrap_telemetry_ops(user_type: Option<&str>) -> Vec<EnvOp> {
    let mut ops = Vec::new();
    if user_type == Some("ant") {
        for name in [
            "ANT_OTEL_METRICS_EXPORTER",
            "ANT_OTEL_LOGS_EXPORTER",
            "ANT_OTEL_TRACES_EXPORTER",
            "ANT_OTEL_EXPORTER_OTLP_PROTOCOL",
            "ANT_OTEL_EXPORTER_OTLP_ENDPOINT",
            "ANT_OTEL_EXPORTER_OTLP_HEADERS",
        ] {
            ops.push(EnvOp::Unset(name.to_string()));
        }
    }
    for name in EXPORTER_SELECTION_VARS {
        ops.push(EnvOp::Set(name.to_string(), "none".to_string()));
    }
    for name in [
        "OTEL_EXPORTER_OTLP_PROTOCOL",
        "OTEL_EXPORTER_OTLP_METRICS_PROTOCOL",
        "OTEL_EXPORTER_OTLP_LOGS_PROTOCOL",
        "OTEL_EXPORTER_OTLP_TRACES_PROTOCOL",
        "OTEL_EXPORTER_OTLP_ENDPOINT",
        "OTEL_EXPORTER_OTLP_HEADERS",
        "BETA_TRACING_ENDPOINT",
        "ENABLE_BETA_TRACING_DETAILED",
        "CLAUDE_CODE_ENABLE_TELEMETRY",
    ] {
        ops.push(EnvOp::Unset(name.to_string()));
    }
    ops
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum EnvOp {
    Set(String, String),
    Unset(String),
}

/// `parseOtelHeadersEnvVar` (`instrumentation.ts:691-703`).
///
/// `k=v,k2=v2` with a `String::split('=')` that keeps everything after the
/// first `=` in the value (`valueParts.join('=')`), and entries with no `=`
/// (or an empty key) skipped. Insertion order is not preserved — legacy
/// returns a JS object, and the only consumer merges it as headers.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn parse_otel_headers_env_var(value: Option<&str>) -> HashMap<String, String> {
    let mut headers = HashMap::new();
    let Some(raw) = value else { return headers };
    for pair in raw.split(',') {
        let mut parts = pair.split('=');
        let key = parts.next().unwrap_or("");
        let value_parts: Vec<&str> = parts.collect();
        if !key.is_empty() && !value_parts.is_empty() {
            headers.insert(
                key.trim().to_string(),
                value_parts.join("=").trim().to_string(),
            );
        }
    }
    headers
}

/// `DEFAULT_*_EXPORT_INTERVAL_MS` (`instrumentation.ts:69-71`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const DEFAULT_METRICS_EXPORT_INTERVAL_MS: i64 = 60_000;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const DEFAULT_LOGS_EXPORT_INTERVAL_MS: i64 = 5_000;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const DEFAULT_TRACES_EXPORT_INTERVAL_MS: i64 = 5_000;

/// `parseInt(process.env.X || DEFAULT)` for the three interval knobs.
///
/// The JS `||` falls through on the empty string, so `OTEL_METRIC_EXPORT_INTERVAL=''`
/// yields the default while `='abc'` yields `NaN` — which the SDK treats as a
/// broken timer. That NaN is surfaced as `Err` here so the caller can decide,
/// and the default is only used when the var is unset **or** empty. No-radix
/// `parseInt`, matching every call site in `instrumentation.ts`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn parse_export_interval(
    value: Option<&str>,
    default_ms: i64,
) -> Result<i64, IntervalParseError> {
    // The `||` in `process.env.X || DEFAULT` tests the RAW value, so only a
    // genuinely empty (or absent) string reaches the default. `"   "` is
    // truthy in JS and therefore goes on to produce NaN — a whitespace-only
    // setting is an error, not a default.
    let raw = value.unwrap_or("");
    if raw.is_empty() {
        return Ok(default_ms);
    }
    match parse_int_auto(raw) {
        Some(parsed) => Ok(parsed),
        None => Err(IntervalParseError::NotANumber(raw.to_string())),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum IntervalParseError {
    /// `parseInt('abc')` -> `NaN`; legacy hands that to the SDK reader options.
    NotANumber(String),
}

/// `CLAUDE_CODE_OTEL_SHUTDOWN_TIMEOUT_MS` (`instrumentation.ts:508-510`,
/// `:635-637`): `parseInt(x || '2000')`.
///
/// Note what this is **not**: a NaN input does *not* fall back to 2000. The
/// `||` guards only the empty/absent case, so
/// `CLAUDE_CODE_OTEL_SHUTDOWN_TIMEOUT_MS=nonsense` leaves legacy holding `NaN`
/// and passing it to `setTimeout` (which treats it as 1ms). `None` models that
/// NaN so the caller can reproduce the behaviour rather than silently
/// defaulting it away.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn otel_shutdown_timeout_ms(value: Option<&str>) -> Option<i64> {
    let raw = value.unwrap_or("");
    if raw.is_empty() {
        return Some(2000);
    }
    parse_int_auto(raw)
}

/// The `Unknown protocol ...` / `Unknown exporter type ...` throws from the
/// three exporter factories (`instrumentation.ts:179-192`, `:248-256`,
/// `:299-307`). The four message shapes differ in which env var they name and
/// whether they report the protocol or the type, so each string is carried
/// verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ExporterConfigError {
    pub message: String,
}

impl std::fmt::Display for ExporterConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ExporterConfigError {}

/// `process.env.SIGNAL?.trim() || process.env.GENERIC?.trim()`
/// (`instrumentation.ts:149-151`, `:210-212`, `:271-273`).
///
/// This is NOT `Option::or`. `||` tests the **trimmed** left operand, so a
/// signal-specific var set to `""` (or `"  "`) is falsy and the generic var
/// still wins — and if both are empty/absent the result is `undefined`, which
/// the throw site prints as the empty string.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn protocol_chain(signal: Option<&str>, generic: Option<&str>) -> Option<String> {
    if let Some(value) = signal {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    generic.map(|value| value.trim().to_string())
}

/// `getOtlpReaders`' protocol switch (`instrumentation.ts:148-183`), reduced
/// to the validation it performs. `console` and `prometheus` resolve locally
/// (the console variants just format to a sink); only `otlp` needs a
/// transport, which the caller supplies through [`OtlpTransport`].
///
/// Metrics is the only signal that accepts `prometheus` (`:184-188`), and the
/// only one whose unknown-TYPE message blames the PROTOCOL variables
/// (`:190-192`). Both quirks are in the source and are reproduced here.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn resolve_metrics_exporters(
    exporter_value: Option<&str>,
    generic_protocol: Option<&str>,
    signal_protocol: Option<&str>,
) -> Result<Vec<ResolvedExporter>, ExporterConfigError> {
    resolve_exporters(
        exporter_value,
        protocol_chain(signal_protocol, generic_protocol).as_deref(),
        "OTEL_EXPORTER_OTLP_METRICS_PROTOCOL or OTEL_EXPORTER_OTLP_PROTOCOL",
        "OTEL_EXPORTER_OTLP_METRICS_PROTOCOL or OTEL_EXPORTER_OTLP_PROTOCOL",
        true,
    )
}

/// `getOtlpLogExporters` (`instrumentation.ts:207-261`). Prometheus is not a
/// logs exporter, so `prometheus` is an unknown *type* here, and that message
/// correctly names `OTEL_LOGS_EXPORTER` (`:254-256`). The protocol is read
/// once, outside the loop, at `:210-212`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn resolve_log_exporters(
    exporter_value: Option<&str>,
    generic_protocol: Option<&str>,
    signal_protocol: Option<&str>,
) -> Result<Vec<ResolvedExporter>, ExporterConfigError> {
    resolve_exporters(
        exporter_value,
        protocol_chain(signal_protocol, generic_protocol).as_deref(),
        "OTEL_EXPORTER_OTLP_LOGS_PROTOCOL or OTEL_EXPORTER_OTLP_PROTOCOL",
        "OTEL_LOGS_EXPORTER",
        false,
    )
}

/// `getOtlpTraceExporters` (`instrumentation.ts:263-312`). Unlike logs, traces
/// read the protocol *inside* the loop at `:271-273`, which is invisible
/// through this pure signature but explains why upstream the two differ in
/// shape.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn resolve_trace_exporters(
    exporter_value: Option<&str>,
    generic_protocol: Option<&str>,
    signal_protocol: Option<&str>,
) -> Result<Vec<ResolvedExporter>, ExporterConfigError> {
    resolve_exporters(
        exporter_value,
        protocol_chain(signal_protocol, generic_protocol).as_deref(),
        "OTEL_EXPORTER_OTLP_TRACES_PROTOCOL or OTEL_EXPORTER_OTLP_PROTOCOL",
        "OTEL_TRACES_EXPORTER",
        false,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum ResolvedExporter {
    Console,
    Otlp(OtlpProtocol),
    Prometheus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum OtlpProtocol {
    Grpc,
    HttpJson,
    HttpProtobuf,
}

/// Shared body of the three exporter factories. All six throw sites in
/// `instrumentation.ts` share the template `Unknown {protocol|exporter type}
/// set in {LIST} env var: {value}`, so only the variable LIST and whether
/// `prometheus` is legal differ per signal.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn resolve_exporters(
    exporter_value: Option<&str>,
    protocol: Option<&str>,
    protocol_var_list: &str,
    unknown_type_var_list: &str,
    allow_prometheus: bool,
) -> Result<Vec<ResolvedExporter>, ExporterConfigError> {
    let mut out = Vec::new();
    for kind in parse_exporter_types(exporter_value) {
        match kind.as_str() {
            "console" => out.push(ResolvedExporter::Console),
            "prometheus" if allow_prometheus => out.push(ResolvedExporter::Prometheus),
            "otlp" => {
                // Already trimmed by `protocol_chain`; `None` is the legacy
                // `undefined`, which the switch has no arm for and the
                // template literal prints as "".
                let protocol = protocol.unwrap_or_default();
                out.push(match protocol {
                    "grpc" => ResolvedExporter::Otlp(OtlpProtocol::Grpc),
                    "http/json" => ResolvedExporter::Otlp(OtlpProtocol::HttpJson),
                    "http/protobuf" => ResolvedExporter::Otlp(OtlpProtocol::HttpProtobuf),
                    other => {
                        return Err(ExporterConfigError {
                            message: format!(
                                "Unknown protocol set in {protocol_var_list} env var: {other}"
                            ),
                        });
                    }
                });
            }
            other => {
                return Err(ExporterConfigError {
                    message: format!(
                        "Unknown exporter type set in {unknown_type_var_list} env var: {other}"
                    ),
                });
            }
        }
    }
    Ok(out)
}

/// The OTLP wire endpoints legacy builds for the beta path
/// (`instrumentation.ts:347-353`): `{endpoint}/v1/traces` and
/// `{endpoint}/v1/logs`. Kept here so the seam and the tests agree on the
/// path suffixes instead of each inventing one.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn beta_traces_url(endpoint: &str) -> String {
    format!("{endpoint}/v1/traces")
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn beta_logs_url(endpoint: &str) -> String {
    format!("{endpoint}/v1/logs")
}

/// The `MeterProvider`/`LoggerProvider` identity strings legacy registers
/// (`instrumentation.ts:385`, `:543`, `:582-586`, `sessionTracing.ts:153`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const METER_NAME: &str = "com.anthropic.claude_code";
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const EVENT_LOGGER_NAME: &str = "com.anthropic.claude_code.events";
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const TRACER_NAME: &str = "com.anthropic.claude_code.tracing";
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const TRACER_VERSION: &str = "1.0.0";
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SERVICE_NAME: &str = "claude-code";

// ---------------------------------------------------------------------------
// The network seam
// ---------------------------------------------------------------------------

/// One batch of telemetry records, already serialised to the OTLP-ish JSON
/// legacy would POST. Held as `Value` so this module needs no protobuf.
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct TelemetryBatch {
    pub signal: TelemetrySignal,
    pub payload: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum TelemetrySignal {
    Metrics,
    Logs,
    Traces,
}

impl TelemetrySignal {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Metrics => "metrics",
            Self::Logs => "logs",
            Self::Traces => "traces",
        }
    }
}

/// The only exit from this module to a network. Every implementation the tests
/// use records in memory; the production implementation lives with the
/// transport lane, not here, so a telemetry change can never add an upload by
/// accident.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait OtlpTransport: Send + Sync {
    fn export(&self, batch: TelemetryBatch) -> Result<(), String>;
    fn flush(&self) -> Result<(), String> {
        Ok(())
    }
    fn shutdown(&self) -> Result<(), String> {
        Ok(())
    }
}

/// Test/demo transport: keeps every batch it is handed.
#[derive(Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct RecordingTransport {
    batches: std::sync::Mutex<Vec<TelemetryBatch>>,
    fail_with: Option<String>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl RecordingTransport {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new() -> Self {
        Self::default()
    }

    pub fn failing(error: impl Into<String>) -> Self {
        Self {
            fail_with: Some(error.into()),
            ..Default::default()
        }
    }

    pub fn batches(&self) -> Vec<TelemetryBatch> {
        self.batches
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn batch_count(&self) -> usize {
        self.batches
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

impl OtlpTransport for RecordingTransport {
    fn export(&self, batch: TelemetryBatch) -> Result<(), String> {
        if let Some(error) = &self.fail_with {
            return Err(error.clone());
        }
        self.batches
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(batch);
        Ok(())
    }
}

/// The OTLP queue keeps the newest batches when a caller outruns the exit
/// flush. Bound it so a disabled or temporarily unavailable transport cannot
/// turn a long-lived process into an unbounded buffer.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MAX_PENDING_TELEMETRY_BATCHES: usize = 256;

/// Batches a caller may want to hand to a transport at shutdown. Drains in
/// insertion order and evicts the oldest batch at the cap, counting the loss.
#[derive(Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PendingExport {
    batches: VecDeque<TelemetryBatch>,
    dropped: usize,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl PendingExport {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn push(&mut self, batch: TelemetryBatch) {
        self.batches.push_back(batch);
        if self.batches.len() > MAX_PENDING_TELEMETRY_BATCHES {
            self.batches.pop_front();
            self.dropped = self.dropped.saturating_add(1);
        }
    }

    pub fn len(&self) -> usize {
        self.batches.len()
    }

    pub fn is_empty(&self) -> bool {
        self.batches.is_empty()
    }

    pub fn drain(&mut self) -> Vec<TelemetryBatch> {
        self.batches.drain(..).collect()
    }

    /// Batches evicted because [`MAX_PENDING_TELEMETRY_BATCHES`] was reached.
    pub fn dropped_count(&self) -> usize {
        self.dropped
    }

    /// Flush every batch, returning the first transport error but never
    /// re-queuing: legacy's exporters drop on failure after logging the
    /// diagnosis through `ClaudeCodeDiagLogger`.
    pub fn flush_with(&mut self, transport: &dyn OtlpTransport) -> Result<usize, String> {
        let mut sent = 0;
        for batch in self.drain() {
            transport.export(batch)?;
            sent += 1;
        }
        Ok(sent)
    }
}

// ---------------------------------------------------------------------------
// The inertness gate — why nothing is ever handed to `flush_with`
// ---------------------------------------------------------------------------

/// The reason the telemetry export path is closed. One variant per independent
/// layer that legacy closes, so a caller can tell *which* protection fired
/// instead of getting a bare `false`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum InertReason {
    /// `isTelemetryEnabled()` is a literal `return false`
    /// (`instrumentation.ts:314-316`) and `initializeTelemetry()` opens with a
    /// bare `return` (`:402-403`), so no customer exporter is ever constructed
    /// and the emitter never reaches a transport. This is the parity answer:
    /// it does not depend on the environment, which is exactly why it comes
    /// first.
    LegacyEmitterIsGutted,
    /// `DISABLE_TELEMETRY` or `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC` is
    /// set (`privacyLevel.ts:20-28`). Ownership note: the level itself lives in
    /// `analytics::get_privacy_level`, so this is the *user's* opt-out, layered
    /// under the product's, and it would still bind if
    /// [`InertReason::LegacyEmitterIsGutted`] were ever removed.
    PrivacyLevelOptOut,
    /// Every signal resolved to no exporter (`OTEL_*_EXPORTER=none` or unset
    /// with the `resolve_*_exporters` rules above), so there is nothing to
    /// export to even in principle.
    NoExporterConfigured,
}

/// The outcome of asking the export path to drain a queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ExportReport {
    /// Batches handed to a transport. `export_gate` is closed in every
    /// reachable configuration of this fork, so this is always `0` — and
    /// `network_nothing_in_this_module_reaches_a_network` plus
    /// `export_gate_is_closed_with_the_disable_envs_unset` fail the build if it
    /// ever stops being zero by accident.
    pub attempted: usize,
    /// Batches that were pending when the request came in. They are dropped,
    /// matching legacy, whose exporters acknowledge the batch and move on
    /// (`firstPartyEventLoggingExporter.ts:277-296`).
    pub dropped: usize,
    pub reason: Option<InertReason>,
}

/// The three env vars `initializeTelemetry` reads to decide whether to build
/// any exporter at all (`instrumentation.ts:121`, `:208`, `:264` — the same
/// names as [`EXPORTER_SELECTION_VARS`]).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn any_exporter_requested(env: &dyn Fn(&str) -> Option<String>) -> bool {
    EXPORTER_SELECTION_VARS
        .iter()
        .any(|name| !parse_exporter_types(env(name).as_deref()).is_empty())
}

/// The two environment-dependent layers of [`export_gate`], split out because
/// the first layer of the real gate is a constant and would otherwise make them
/// untestable. A lane that un-guts the emitter must not also re-derive the
/// opt-out: it gets both checks by calling [`export_gate`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn privacy_and_exporter_gate(
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<(), InertReason> {
    if crate::analytics::is_telemetry_disabled(env) {
        return Err(InertReason::PrivacyLevelOptOut);
    }
    if !any_exporter_requested(env) {
        return Err(InertReason::NoExporterConfigured);
    }
    Ok(())
}

/// The single decision point of this module's export path, evaluated in legacy's
/// precedence order: what the product hardcodes, then what the user opted out
/// of, then what the environment actually asks for.
///
/// `Ok(())` requires the emitter to be *not* gutted. Because
/// [`is_telemetry_enabled`] is a constant `false` in this fork, `export_gate`
/// returns `Err(LegacyEmitterIsGutted)` for **every** input, including a fully
/// configured `OTEL_*` environment — which is the parity behaviour, not a
/// placeholder. The two later checks exist so that flipping
/// [`is_telemetry_enabled`] to a real implementation cannot silently ship a
/// telemetry sender that ignores `DISABLE_TELEMETRY`; they are pinned directly
/// by [`privacy_and_exporter_gate`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn export_gate(env: &dyn Fn(&str) -> Option<String>) -> Result<(), InertReason> {
    if !is_telemetry_enabled(env("CLAUDE_CODE_ENABLE_TELEMETRY").as_deref()) {
        return Err(InertReason::LegacyEmitterIsGutted);
    }
    privacy_and_exporter_gate(env)
}

/// The drain itself, given an already-resolved gate decision.
///
/// Split out of [`export_pending`] so that a handle which resolved the gate
/// once at install time ([`InstalledTelemetry::flush`]) and a caller that
/// re-reads the environment share one implementation of "attempt everything or
/// drop everything, never re-queue". The two must not diverge, because the
/// safety property belongs to this body, not to whichever entry point reached
/// it.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn drain_pending(
    pending: &mut PendingExport,
    transport: &dyn OtlpTransport,
    gate: Result<(), InertReason>,
) -> ExportReport {
    let dropped = pending.len();
    match gate {
        Ok(()) => match pending.flush_with(transport) {
            Ok(attempted) => ExportReport {
                attempted,
                dropped: dropped - attempted,
                reason: None,
            },
            Err(_error) => ExportReport {
                // `flush_with` drains before it fails, so every batch was
                // still attempted; legacy's `ClaudeCodeDiagLogger` would be
                // told, and this module has no console of its own.
                attempted: dropped,
                dropped: 0,
                reason: None,
            },
        },
        Err(reason) => {
            // Dropped, not re-queued — legacy's exporters acknowledge and
            // discard rather than growing the queue on a closed path.
            let _ = pending.drain();
            ExportReport {
                attempted: 0,
                dropped,
                reason: Some(reason),
            }
        }
    }
}

/// Drain `self` through `transport` **if and only if** [`export_gate`] opens.
///
/// This is the only function in the module that takes a queue and a transport
/// together, which is what makes the seam the enforcement point rather than a
/// suggestion: `PendingExport::flush_with` stays available for the seam's own
/// tests, but production code reaching for a telemetry send has to come through
/// here, where the gate is checked. `pub(crate)` so the orchestrator's insert
/// into `main.rs` (if any lane ever gets one) is one line.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn export_pending(
    pending: &mut PendingExport,
    transport: &dyn OtlpTransport,
    env: &dyn Fn(&str) -> Option<String>,
) -> ExportReport {
    drain_pending(pending, transport, export_gate(env))
}

// ---------------------------------------------------------------------------
// The install seam — one call site's worth of arming
// ---------------------------------------------------------------------------

/// What a startup call site does with this module.
///
/// Legacy's startup entry is `initializeTelemetryAfterTrust()`
/// (`src/entrypoints/init.ts:247`), reached from `interactiveHelpers.tsx:190`
/// and `main.tsx:2603` after the trust dialog, which funnels through
/// `doInitializeTelemetry` (`:288`) to `initializeTelemetry()`
/// (`instrumentation.ts:402`). This type is the Rust equivalent of that one
/// call: it evaluates the gates once, at the moment legacy would, and hands
/// back the state the rest of the program needs plus the exit path that
/// drains it.
///
/// Three deliberate non-inventions:
///
/// * It does **not** open the OTLP path. [`export_gate`] is called verbatim,
///   so [`InstalledTelemetry::gate`] is
///   `Err(InertReason::LegacyEmitterIsGutted)` in every configuration of this
///   fork — matching `isTelemetryEnabled` being `return false`
///   (`instrumentation.ts:314-316`) and the bare `return` at `:403`. There is
///   no flag here that flips it, and a caller cannot pass one.
/// * It does **not** call [`bootstrap_telemetry_ops`]. Legacy's
///   `bootstrapTelemetry` (`instrumentation.ts:87-107`) has zero call sites in
///   `src/` (the only other mention is a comment at `:410`), so applying its
///   env writes at startup would be behaviour the spec does not have.
/// * It does **not** enforce [`otel_shutdown_timeout_ms`]. Legacy races its
///   provider shutdowns against that value (`:653-656`); the race bounds a
///   network await this seam cannot perform, because no `OtlpTransport`
///   implementation lives in this module. The value is read and reported so
///   the lane that owns the transport can apply it.
///
/// What it *would* arm, if its caller passed the flag on, is the local Perfetto
/// trace writer. Legacy gates that writer on `CLAUDE_CODE_PERFETTO_TRACE`
/// (`perfettoTracing.ts:254`) and never consults `isTelemetryEnabled`, so the
/// OTLP hardcodes are not what closes it — but it is closed here anyway, by the
/// `feature('PERFETTO_TRACING')` eraser at `:260`, which measures falsy in this
/// restore. The initializer's position below `initializeTelemetry`'s early
/// return (`instrumentation.ts:433`) is the *second* reason, not the only one:
/// measured (`.lane/telemetry-inert-oracle.json`), calling
/// `initializePerfettoTracing()` directly with the env var set still leaves the
/// tracer disabled and its event list empty. So the honest call at a startup
/// site passes `feature_perfetto_tracing = false`, which arms nothing and makes
/// this seam a report rather than an action — see the module-level wiring
/// verdict and the note above `mod telemetry;` in `main.rs` for why no call site
/// is being added.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct InstalledTelemetry {
    /// The install-time gate decision, kept so `queue` and the exit path can
    /// report *why* they refused without re-reading the environment.
    gate: Result<(), InertReason>,
    /// `Some` only if the caller injected a transport. Nothing in this crate
    /// supplies one: `OtlpTransport` has exactly one implementor
    /// (`RecordingTransport`), so with `None` the OTLP path is closed twice
    /// over — by the gate and by the absence of anything to send through.
    transport: Option<std::sync::Arc<dyn OtlpTransport>>,
    pending: PendingExport,
    /// Batches `queue` refused. Counted rather than silently discarded,
    /// because a caller that arms telemetry wants to know it lost data even
    /// when the loss is the correct behaviour.
    refused: usize,
    perfetto: PerfettoEnable,
    shutdown_timeout_ms: Option<i64>,
}

/// The full return of [`install`]: the handle plus the tracer.
///
/// The tracer is handed out rather than kept, because the module's documented
/// ownership is `Mutex<PerfettoTracer>` owned by `main.rs` (see
/// [`PerfettoTracer`]). The caller moves this into that mutex and gives it
/// back at exit; the enable decision is already made, so it happens once.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct Installation {
    pub telemetry: InstalledTelemetry,
    /// `initializePerfettoTracing`'s effect (`perfettoTracing.ts:253-283`):
    /// `enabled`, `start_time_ms`, `trace_path`, `session_id` and the
    /// main-agent metadata event — or a disabled tracer that no-ops forever.
    pub tracer: PerfettoTracer,
    /// `true` when the local trace writer is live, i.e.
    /// `!matches!(tracer.enabled, false)`. Kept as a field so the startup
    /// report can print the decision without reaching into the tracer.
    pub perfetto_enabled: bool,
}

/// Ask this module to start. Exactly the shape of work
/// `initializeTelemetryAfterTrust` does that survives the fork's early returns.
///
/// * `env` — the same environment legacy reads. In production that is
///   [`process_env`]; tests pass a lookup table.
/// * `feature_perfetto_tracing` — the build-time `feature('PERFETTO_TRACING')`
///   macro (`perfettoTracing.ts:260`). This crate has no such macro, so the
///   flag is a parameter, exactly as it is for
///   [`perfetto_enable_decision`] and [`is_enhanced_telemetry_enabled`].
/// * `transport` — the OTLP exit, injected rather than constructed here
///   ([`OtlpTransport`]'s contract: "the production implementation lives with
///   the transport lane, not here").
/// * `config_home` / `session_id` / `now_ms` — the same three inputs
///   [`PerfettoTracer::initialize`] takes, for the same reasons (no ambient
///   process state in this module).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn install(
    env: &dyn Fn(&str) -> Option<String>,
    feature_perfetto_tracing: bool,
    transport: Option<std::sync::Arc<dyn OtlpTransport>>,
    config_home: &std::path::Path,
    session_id: &str,
    now_ms: i64,
) -> Installation {
    let gate = export_gate(env);
    let shutdown_timeout_ms =
        otel_shutdown_timeout_ms(env("CLAUDE_CODE_OTEL_SHUTDOWN_TIMEOUT_MS").as_deref());

    let perfetto_env = env("CLAUDE_CODE_PERFETTO_TRACE");
    let decision = perfetto_enable_decision(perfetto_env.as_deref(), feature_perfetto_tracing);
    let mut tracer = PerfettoTracer::new(now_ms);
    let armed = tracer.initialize(
        perfetto_env.as_deref(),
        feature_perfetto_tracing,
        config_home,
        session_id,
        now_ms,
    );
    // `PerfettoTracer::initialize` and `perfetto_enable_decision` consume the
    // same two inputs, so a disagreement would mean the report and the tracer
    // no longer describe one decision. Asserted rather than assumed because
    // this function returns both.
    debug_assert_eq!(
        armed,
        !matches!(decision, PerfettoEnable::Disabled),
        "install's reported decision and the tracer's own state must agree"
    );

    Installation {
        telemetry: InstalledTelemetry {
            gate,
            transport,
            pending: PendingExport::default(),
            refused: 0,
            perfetto: decision,
            shutdown_timeout_ms,
        },
        tracer,
        perfetto_enabled: armed,
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl InstalledTelemetry {
    














     

    /// The install-time gate decision.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn gate(&self) -> Result<(), InertReason> {
        self.gate
    }

    /// Why the export path is inert, or `None` when it is open.
    pub fn inert_reason(&self) -> Option<InertReason> {
        self.gate.err()
    }

    /// The Perfetto decision, for a startup report.
    pub fn perfetto_decision(&self) -> &PerfettoEnable {
        &self.perfetto
    }

    /// `CLAUDE_CODE_OTEL_SHUTDOWN_TIMEOUT_MS` as legacy parses it — `None`
    /// models the `NaN` a non-numeric value leaves behind
    /// ([`otel_shutdown_timeout_ms`]).
    pub fn shutdown_timeout_ms(&self) -> Option<i64> {
        self.shutdown_timeout_ms
    }

    /// Whether a transport was injected at all.
    pub fn transport_attached(&self) -> bool {
        self.transport.is_some()
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// Batches evicted from the bounded OTLP queue. Distinct from
    /// [`Self::refused_count`], which counts batches rejected before queuing.
    pub fn pending_dropped_count(&self) -> usize {
        self.pending.dropped_count()
    }

    /// Batches refused since install.
    pub fn refused_count(&self) -> usize {
        self.refused
    }

    /// Offer one batch to the export path.
    ///
    /// `true` means it was queued for a later [`flush`] / [`flush_on_exit`];
    /// `false` means it was dropped now, for the reason in
    /// [`Self::inert_reason`] or because no transport exists. The decision uses
    /// the **install-time** gate rather than re-reading the environment,
    /// because that is what legacy's shape implies: whether a batch can ever be
    /// handed to an exporter is settled when the providers are constructed
    /// (`instrumentation.ts:546-631`), not when an event is recorded.
    ///
    /// [`flush`]: Self::flush
    /// [`flush_on_exit`]: Self::flush_on_exit
    pub fn queue(&mut self, batch: TelemetryBatch) -> bool {
        if self.gate.is_err() || self.transport.is_none() {
            self.refused = self.refused.saturating_add(1);
            return false;
        }
        self.pending.push(batch);
        true
    }

    /// Drain the queue now — the `flushTelemetry` equivalent (`instrumentation.ts:687`,
    /// itself an empty `return`), which legacy calls before logout
    /// (`src/commands/logout/logout.tsx:24`).
    ///
    /// Uses the install-time gate, the same decision [`Self::queue`] applied,
    /// so a batch cannot be queued under one answer and drained under another.
    /// The drain body is [`drain_pending`] — shared with [`export_pending`] so
    /// the two entry points cannot diverge.
    pub fn flush(&mut self) -> ExportReport {
        match self.transport.clone() {
            Some(transport) => drain_pending(&mut self.pending, transport.as_ref(), self.gate),
            None => {
                // No transport to hand the queue to. Same accounting as a
                // closed gate: counted, drained, nothing sent.
                let dropped = self.pending.len();
                let report = ExportReport {
                    attempted: 0,
                    dropped,
                    reason: self.gate.err(),
                };
                let _ = self.pending.drain();
                report
            }
        }
    }

    /// The exit path: drain the OTLP queue and take the final local trace.
    ///
    /// Legacy registers exactly these two cleanups from inside the code it
    /// never reaches: `registerCleanup(shutdownTelemetry)`
    /// (`instrumentation.ts:678`, whose closure ends the interaction span and
    /// shuts the providers down at `:641-651`) and `registerCleanup(async () =>
    /// writePerfettoTrace())` (`perfettoTracing.ts:308-311`). Passing the
    /// caller's tracer here is what makes the second one real: an open span is
    /// force-ended with `incomplete: true`
    /// ([`PerfettoTracer::write_trace_final`] -> [`PerfettoTracer::close_open_spans`])
    /// so the file on disk is a complete document rather than a truncated one.
    ///
    /// A failed trace write is reported and swallowed. Legacy does the same
    /// (`perfettoTracing.ts:1042-1071` logs and continues), and a telemetry
    /// exit path that fails the process is worse than one that loses a trace.
    ///
    /// Takes no `env`: every decision here was made at install, and re-reading
    /// the environment on the way out of a process is how a shutdown ends up
    /// with a different answer than the run that produced the data.
    pub fn flush_on_exit(
        &mut self,
        tracer: &mut PerfettoTracer,
        now_ms: i64,
    ) -> TelemetryExitReport {
        let export = self.flush();
        let (perfetto_written, perfetto_error) = match tracer.write_trace_final(now_ms) {
            Ok(wrote) => (wrote, None),
            Err(error) => (false, Some(error.to_string())),
        };
        TelemetryExitReport {
            export,
            perfetto_written,
            perfetto_error,
            refused: self.refused,
        }
    }
}

/// What the exit path did. The field set exists so a caller can log
/// "pending events were not silently dropped" as a checked statement.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct TelemetryExitReport {
    /// Batches attempted/sent and dropped by the gate.
    pub export: ExportReport,
    /// Whether the final Perfetto trace file was written by this call. `false`
    /// for a disabled tracer, and for one whose trace was already written —
    /// `traceWritten` makes it idempotent (`perfettoTracing.ts:1012-1017`).
    pub perfetto_written: bool,
    /// `Some` when the write failed; the trace is then lost and nothing else
    /// about the exit changed.
    pub perfetto_error: Option<String>,
    /// Total batches refused since install. Non-zero with the gate closed is
    /// the expected state of this fork, not a failure.
    pub refused: usize,
}

// ---------------------------------------------------------------------------
// logger.ts — ClaudeCodeDiagLogger
// ---------------------------------------------------------------------------

/// The five `DiagLogger` levels. `info`/`debug`/`verbose` are no-ops in legacy
/// (`logger.ts:17-25`); only error and warn produce output, and each produces
/// two lines (one to the error log, one to the debug log).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum DiagLevel {
    Error,
    Warn,
    Info,
    Debug,
    Verbose,
}

/// The debug-line text `ClaudeCodeDiagLogger` emits (`logger.ts:7`, `:13`),
/// or `None` for the three levels legacy swallows.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn diag_logger_debug_line(level: DiagLevel, message: &str) -> Option<String> {
    match level {
        DiagLevel::Error => Some(format!("[3P telemetry] OTEL diag error: {message}")),
        DiagLevel::Warn => Some(format!("[3P telemetry] OTEL diag warn: {message}")),
        DiagLevel::Info | DiagLevel::Debug | DiagLevel::Verbose => None,
    }
}

/// The error-log line: legacy calls `logError(new Error(message))` for error
/// and warn only, so the message is the `Error`'s own message.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn diag_logger_error_line(level: DiagLevel, message: &str) -> Option<String> {
    match level {
        DiagLevel::Error | DiagLevel::Warn => Some(message.to_string()),
        DiagLevel::Info | DiagLevel::Debug | DiagLevel::Verbose => None,
    }
}

// ---------------------------------------------------------------------------
// events.ts — redaction and the (gutted) OTel event log
// ---------------------------------------------------------------------------

/// `redactIfDisabled` (`events.ts:17-19`): the content itself when
/// `OTEL_LOG_USER_PROMPTS` is truthy, else the literal `<REDACTED>`.
///
/// Same rule `startInteractionSpan` applies to `user_prompt`
/// (`sessionTracing.ts:203-206`), so the two agree by sharing this function.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn redact_if_disabled(content: &str, env: &dyn Fn(&str) -> Option<String>) -> String {
    if is_env_truthy(env("OTEL_LOG_USER_PROMPTS").as_deref()) {
        content.to_string()
    } else {
        "<REDACTED>".to_string()
    }
}

/// `logOTelEvent` (`events.ts:21-28`).
///
/// In this tree the body is literally `void eventName; void metadata; return`,
/// so the faithful port does nothing. It is exposed as a function returning the
/// record it *would* have emitted, rather than deleted, because
/// `betaSessionTracing.ts:275`/`:319` and seven survey/hook call sites route
/// through it and the shape of `metadata` (all-string values) is part of the
/// contract the seam tests pin.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn build_otel_event(
    event_name: &str,
    metadata: &Map<String, Value>,
    env: &dyn Fn(&str) -> Option<String>,
) -> OtelEvent {
    let mut attributes = Map::new();
    for (key, value) in metadata {
        // Legacy declares metadata as `{ [key: string]: string | undefined }`
        // and the OTel log record turns each value into a string attribute.
        // `undefined` is skipped by the SDK's attribute setter.
        if value.is_null() {
            continue;
        }
        let sanitized = redact_trace_field(key, value);
        attributes.insert(key.clone(), Value::String(value_to_js_string(&sanitized)));
    }
    OtelEvent {
        event_name: event_name.to_string(),
        attributes,
        user_prompt_redacted: !is_env_truthy(env("OTEL_LOG_USER_PROMPTS").as_deref()),
        sequence: 0,
    }
}

pub fn log_otel_event(event_name: &str, metadata: &Map<String, Value>) {
    // Gutted in the fork; kept for call-site parity. `void` equivalents:
    let _ = (event_name, metadata);
}

#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct OtelEvent {
    pub event_name: String,
    pub attributes: Map<String, Value>,
    pub user_prompt_redacted: bool,
    /// Monotonic counter within the process (`events.ts:8`). Not meaningful
    /// while the emitter is dead; the field exists so the record shape matches
    /// what the SDK would attach.
    pub sequence: u64,
}

/// JSON scalar -> JS `String(...)` for the few types an attribute can hold.
///
/// Deliberately the same rule as `analytics::value_to_js_string` (that one is
/// private, so it cannot be shared): integers print bare, `2.0` prints `2`
/// rather than Rust's `2`, and beyond 1e15 the float's own formatting is used.
/// Measured with the probe: `String(7)`="7", `String(1.5)`="1.5",
/// `String(2.0)`="2", `String(-0)`="0". Known shared limitation: JS renders
/// 1e21 as `"1e+21"` where both modules render the digits out — unreachable for
/// OTLP attributes, which carry token counts and durations.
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

/// Scrub one telemetry field using its key (so private-content keys become a
/// marker) and the shared textual scrub (so embedded credentials, home paths,
/// and terminal controls do not survive a frame).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn redact_trace_field(key: &str, value: &Value) -> Value {
    let mut one = Map::new();
    one.insert(key.to_owned(), value.clone());
    crate::error_log::redact_json_for_log(&Value::Object(one))
        .as_object()
        .and_then(|object| object.get(key))
        .cloned()
        .unwrap_or(Value::Null)
}

// ---------------------------------------------------------------------------
// Gates that telemetry shares with the rest of the CLI
// ---------------------------------------------------------------------------

/// `isTelemetryEnabled` (`instrumentation.ts:314-316`).
///
/// Legacy hardcodes `false` — the 3P OTLP path is closed in this fork
/// regardless of `CLAUDE_CODE_ENABLE_TELEMETRY`. Ported as a constant function
/// taking the env value so the gate's *input* is still visible to callers and
/// tests.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_telemetry_enabled(_env_value: Option<&str>) -> bool {
    false
}

/// `isBigQueryMetricsEnabled` (`instrumentation.ts:326-328`) — also hardcoded
/// false, and its only consumer (`:447`) is below the `initializeTelemetry`
/// early return.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_bigquery_metrics_enabled() -> bool {
    false
}

/// `isEnhancedTelemetryEnabled` (`sessionTracing.ts:126-143`).
///
/// Four-layer gate, in this exact precedence:
/// 1. `feature('ENHANCED_TELEMETRY_BETA')` — a build-time flag; false in
///    external builds, which short-circuits everything (`:127`, `:142`).
/// 2. `CLAUDE_CODE_ENHANCED_TELEMETRY_BETA` ?? `ENABLE_ENHANCED_TELEMETRY_BETA`
///    — truthy wins, defined-falsy loses, otherwise fall through (`:128-136`).
/// 3. `USER_TYPE === 'ant'` (`:138`).
/// 4. the `enhanced_telemetry_beta` GrowthBook gate, read from the stale-tolerant
///    disk cache (`:139`).
///
/// The GrowthBook value is a parameter rather than a call: this module must not
/// reach into the transport lane's cache.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_enhanced_telemetry_enabled(
    feature_enhanced_telemetry_beta: bool,
    env: &dyn Fn(&str) -> Option<String>,
    growthbook_enhanced_telemetry_beta: bool,
) -> bool {
    if !feature_enhanced_telemetry_beta {
        return false;
    }
    let env_value = env("CLAUDE_CODE_ENHANCED_TELEMETRY_BETA")
        .or_else(|| env("ENABLE_ENHANCED_TELEMETRY_BETA"))
        .or_else(|| {
            // `??` in JS distinguishes undefined from ''; env vars that are set
            // to the empty string read as '' in Node, so both are handled by
            // the Option plumbing above.
            None
        });
    if is_env_truthy(env_value.as_deref()) {
        return true;
    }
    if is_env_defined_falsy(env_value.as_deref()) {
        return false;
    }
    env("USER_TYPE").as_deref() == Some("ant") || growthbook_enhanced_telemetry_beta
}

/// `isBetaTracingEnabled` (`betaSessionTracing.ts:78-98`).
///
/// Needs *both* `ENABLE_BETA_TRACING_DETAILED` truthy **and** a non-empty
/// `BETA_TRACING_ENDPOINT` (`Boolean('')` is false, so an empty endpoint does
/// not count). External users additionally need a non-interactive session OR
/// the `tengu_trace_lantern` gate; ant users skip that second check.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_beta_tracing_enabled(
    env: &dyn Fn(&str) -> Option<String>,
    is_non_interactive_session: bool,
    growthbook_tengu_trace_lantern: bool,
) -> bool {
    let base_enabled = is_env_truthy(env("ENABLE_BETA_TRACING_DETAILED").as_deref())
        && env("BETA_TRACING_ENDPOINT")
            .map(|v| !v.is_empty())
            .unwrap_or(false);
    if !base_enabled {
        return false;
    }
    if env("USER_TYPE").as_deref() != Some("ant") {
        return is_non_interactive_session || growthbook_tengu_trace_lantern;
    }
    true
}

/// `isAnyTracingEnabled` (`sessionTracing.ts:148-150`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_any_tracing_enabled(enhanced: bool, beta: bool) -> bool {
    enhanced || beta
}

// ---------------------------------------------------------------------------
// pluginTelemetry.ts — twin-column privacy builders
// ---------------------------------------------------------------------------

/// `PLUGIN_ID_HASH_SALT` (`pluginTelemetry.ts:39`). Fixed, not per-org, never
/// rotated — a rotation would break historical trend lines, and a per-org salt
/// would break cross-org distinct counts.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const PLUGIN_ID_HASH_SALT: &str = "claude-plugin-telemetry-v1";

/// `BUILTIN_MARKETPLACE_NAME` (`pluginTelemetry.ts:33`, mirroring
/// `builtinPlugins.ts:BUILTIN_MARKETPLACE_NAME`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const BUILTIN_MARKETPLACE_NAME: &str = "builtin";

/// `hashPluginId` (`pluginTelemetry.ts:48-54`).
///
/// `sha256(name + "@" + marketplace.toLowercase() + SALT)` hex, first 16 chars.
/// Three behaviours are load-bearing and each is pinned by a test:
/// the **marketplace** half is lowercased, the **name** half is not ("the
/// enabledPlugins keys are case-sensitive" per the docstring at `:41-47`);
/// the salt is *appended*, not interleaved; and the ternary tests the
/// marketplace for JS **truthiness**, so `Some("")` takes the no-marketplace
/// branch and hashes the bare name — measured, `hashPluginId("demo","")`
/// equals `hashPluginId("demo", undefined)` equals `a28192c8ab0ea75e`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn hash_plugin_id(name: &str, marketplace: Option<&str>) -> String {
    let key = match marketplace {
        Some(marketplace) if !marketplace.is_empty() => {
            format!("{}@{}", name, marketplace.to_lowercase())
        }
        _ => name.to_string(),
    };
    sha256_hex(&(key + PLUGIN_ID_HASH_SALT))[..16].to_string()
}

/// The 4-value origin enum (`pluginTelemetry.ts:66-71`). Distinct from the
/// install-target `PluginScope` (managed/user/project/local) — this is
/// marketplace-origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum TelemetryPluginScope {
    Official,
    Org,
    UserLocal,
    DefaultBundle,
}

impl TelemetryPluginScope {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Official => "official",
            Self::Org => "org",
            Self::UserLocal => "user-local",
            Self::DefaultBundle => "default-bundle",
        }
    }
}

/// `getTelemetryPluginScope` (`pluginTelemetry.ts:72-81`). The three checks are
/// ordered: builtin beats official beats managed beats default.
///
/// `isOfficialMarketplaceName` lives in the plugin lane
/// (`src/utils/plugins/pluginIdentifier.ts`); it is taken as a predicate here
/// so this module does not reach into another lane's registry.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_telemetry_plugin_scope(
    name: &str,
    marketplace: Option<&str>,
    managed_names: Option<&HashSet<String>>,
    is_official_marketplace: impl Fn(Option<&str>) -> bool,
) -> TelemetryPluginScope {
    if marketplace == Some(BUILTIN_MARKETPLACE_NAME) {
        return TelemetryPluginScope::DefaultBundle;
    }
    if is_official_marketplace(marketplace) {
        return TelemetryPluginScope::Official;
    }
    if managed_names.is_some_and(|names| names.contains(name)) {
        return TelemetryPluginScope::Org;
    }
    TelemetryPluginScope::UserLocal
}

/// `buildPluginTelemetryFields` (`pluginTelemetry.ts:133-164`) — the
/// twin-column pattern: a raw value for the PII-tagged `_PROTO_*` BigQuery
/// columns (added by the *caller*, since those need the marker type) and a
/// redacted twin that only carries the real name for Anthropic-controlled
/// plugins.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PluginTelemetryFields {
    pub plugin_id_hash: String,
    pub plugin_scope: TelemetryPluginScope,
    pub plugin_name_redacted: String,
    pub marketplace_name_redacted: String,
    pub is_official_plugin: bool,
}

/// `managedNames` is `Set<string> | null` upstream; the official-marketplace
/// predicate is injected for the same reason as in
/// [`get_telemetry_plugin_scope`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn build_plugin_telemetry_fields(
    name: &str,
    marketplace: Option<&str>,
    managed_names: Option<&HashSet<String>>,
    is_official_marketplace: impl Fn(Option<&str>) -> bool,
) -> PluginTelemetryFields {
    let scope =
        get_telemetry_plugin_scope(name, marketplace, managed_names, is_official_marketplace);
    // Both official marketplaces and builtin plugins are Anthropic-controlled,
    // so the real names are safe in the redacted columns (`:147-148`).
    let anthropic_controlled = matches!(
        scope,
        TelemetryPluginScope::Official | TelemetryPluginScope::DefaultBundle
    );
    PluginTelemetryFields {
        plugin_id_hash: hash_plugin_id(name, marketplace),
        plugin_scope: scope,
        plugin_name_redacted: if anthropic_controlled {
            name.to_string()
        } else {
            "third-party".to_string()
        },
        // Note the extra `&& marketplace`: the JS is
        // `isAnthropicControlled && marketplace ? marketplace : 'third-party'`,
        // so an official scope whose marketplace is `undefined` *or* the empty
        // string still redacts (`:159-161`).
        marketplace_name_redacted: match marketplace {
            Some(marketplace) if anthropic_controlled && !marketplace.is_empty() => {
                marketplace.to_string()
            }
            _ => "third-party".to_string(),
        },
        is_official_plugin: anthropic_controlled,
    }
}

/// How a plugin arrived in the session (`pluginTelemetry.ts:88-93`), splitting
// self-selected from org-pushed — which `plugin_scope` alone cannot do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum EnabledVia {
    UserInstall,
    OrgPolicy,
    DefaultEnable,
    SeedMount,
}

impl EnabledVia {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UserInstall => "user-install",
            Self::OrgPolicy => "org-policy",
            Self::DefaultEnable => "default-enable",
            Self::SeedMount => "seed-mount",
        }
    }
}

/// `getEnabledVia` (`pluginTelemetry.ts:110-126`).
///
/// The seed-dir match is a **prefix match on a path with a trailing separator
/// appended if missing** (`dir.endsWith(sep) ? dir : dir + sep`), because
/// `/opt/plugins` must not match `/opt/plugins-extra`. `path` and `is_builtin`
/// are taken as arguments rather than a `LoadedPlugin` because that type lives
/// in the plugin lane.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_enabled_via(
    plugin_path: &str,
    is_builtin: bool,
    name: &str,
    managed_names: Option<&HashSet<String>>,
    seed_dirs: &[String],
    separator: char,
) -> EnabledVia {
    if is_builtin {
        return EnabledVia::DefaultEnable;
    }
    if managed_names.is_some_and(|names| names.contains(name)) {
        return EnabledVia::OrgPolicy;
    }
    let matched = seed_dirs.iter().any(|dir| {
        let normalized = if dir.ends_with(separator) {
            dir.clone()
        } else {
            format!("{dir}{separator}")
        };
        plugin_path.starts_with(&normalized)
    });
    if matched {
        return EnabledVia::SeedMount;
    }
    EnabledVia::UserInstall
}

/// `classifyPluginCommandError` (`pluginTelemetry.ts:238-259`). Five stable
/// buckets for free-form error text, tested against the exact regex order —
/// network is checked FIRST, so a message saying "connection refused: invalid
/// URL" is a `network`, not a `validation`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum PluginCommandErrorCategory {
    Network,
    NotFound,
    Permission,
    Validation,
    Unknown,
}

impl PluginCommandErrorCategory {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Network => "network",
            Self::NotFound => "not-found",
            Self::Permission => "permission",
            Self::Validation => "validation",
            Self::Unknown => "unknown",
        }
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
static NETWORK_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"(?i)ENOTFOUND|ECONNREFUSED|EAI_AGAIN|ETIMEDOUT|ECONNRESET|network|Could not resolve|Connection refused|timed out").unwrap()
});
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
static NOT_FOUND_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"(?i)\b404\b|not found|does not exist|no such plugin").unwrap()
});
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
static PERMISSION_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"(?i)\b40[13]\b|EACCES|EPERM|permission denied|unauthorized").unwrap()
});
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
static VALIDATION_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"(?i)invalid|malformed|schema|validation|parse error").unwrap()
});

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn classify_plugin_command_error(message: &str) -> PluginCommandErrorCategory {
    if NETWORK_RE.is_match(message) {
        return PluginCommandErrorCategory::Network;
    }
    if NOT_FOUND_RE.is_match(message) {
        return PluginCommandErrorCategory::NotFound;
    }
    if PERMISSION_RE.is_match(message) {
        return PluginCommandErrorCategory::Permission;
    }
    if VALIDATION_RE.is_match(message) {
        return PluginCommandErrorCategory::Validation;
    }
    PluginCommandErrorCategory::Unknown
}

/// `logPluginsEnabledForSession` (`pluginTelemetry.ts:191-224`): the field list
/// for `tengu_plugin_enabled_for_session`, minus the `_PROTO_*` pair the caller
/// adds with the PII marker type. Built as a map so the analytics sink in
/// `analytics.rs` can route it unchanged.
#[allow(clippy::too_many_arguments)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn plugin_enabled_for_session_fields(
    name: &str,
    marketplace: Option<&str>,
    fields: &PluginTelemetryFields,
    enabled_via: EnabledVia,
    skills_path: bool,
    skills_paths: usize,
    commands_path: bool,
    commands_paths: usize,
    has_mcp: bool,
    has_hooks: bool,
    version: Option<&str>,
) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert(
        "plugin_id_hash".into(),
        Value::String(fields.plugin_id_hash.clone()),
    );
    out.insert(
        "plugin_scope".into(),
        Value::String(fields.plugin_scope.as_str().into()),
    );
    out.insert(
        "plugin_name_redacted".into(),
        Value::String(fields.plugin_name_redacted.clone()),
    );
    out.insert(
        "marketplace_name_redacted".into(),
        Value::String(fields.marketplace_name_redacted.clone()),
    );
    out.insert(
        "is_official_plugin".into(),
        Value::Bool(fields.is_official_plugin),
    );
    out.insert(
        "enabled_via".into(),
        Value::String(enabled_via.as_str().into()),
    );
    out.insert(
        "skill_path_count".into(),
        Value::from(i64::from(u8::from(skills_path)) + skills_paths as i64),
    );
    out.insert(
        "command_path_count".into(),
        Value::from(i64::from(u8::from(commands_path)) + commands_paths as i64),
    );
    out.insert("has_mcp".into(), Value::Bool(has_mcp));
    out.insert("has_hooks".into(), Value::Bool(has_hooks));
    if let Some(version) = version {
        out.insert("version".into(), Value::String(version.to_string()));
    }
    let _ = (name, marketplace);
    out
}

/// `logPluginLoadErrors` (`pluginTelemetry.ts:267-289`): `PluginError.type` is
/// already a bounded enum, so it is used *directly* as `error_category` — this
/// is NOT the `classify_plugin_command_error` bucketing, which is only for free
/// CLI error text. Conflating them would collapse seven types into five.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn plugin_load_failed_fields(
    error_type: &str,
    fields: &PluginTelemetryFields,
) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert(
        "error_category".into(),
        Value::String(error_type.to_string()),
    );
    for (key, value) in plugin_enabled_for_session_fields(
        "",
        None,
        fields,
        EnabledVia::UserInstall,
        false,
        0,
        false,
        0,
        false,
        false,
        None,
    ) {
        // Only the five twin columns carry over; enabled_via and the path
        // counts are session-enablement fields the legacy event does not emit.
        if matches!(
            key.as_str(),
            "plugin_id_hash"
                | "plugin_scope"
                | "plugin_name_redacted"
                | "marketplace_name_redacted"
                | "is_official_plugin"
        ) {
            out.insert(key, value);
        }
    }
    out
}

/// `logSkillsLoaded` (`skillLoadedEvent.ts:13-38`): one `tengu_skill_loaded`
/// per skill, `prompt`-type only, with the char budget computed by the caller.
///
/// The `_PROTO_skill_name` column is added by the caller for the same
/// marker-type reason as the plugin twin columns.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn skill_loaded_fields(
    skill_source: &str,
    skill_loaded_from: &str,
    skill_budget: i64,
    skill_kind: Option<&str>,
) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert(
        "skill_source".into(),
        Value::String(skill_source.to_string()),
    );
    out.insert(
        "skill_loaded_from".into(),
        Value::String(skill_loaded_from.to_string()),
    );
    out.insert("skill_budget".into(), Value::from(skill_budget));
    if let Some(kind) = skill_kind {
        out.insert("skill_kind".into(), Value::String(kind.to_string()));
    }
    out
}

// ---------------------------------------------------------------------------
// betaSessionTracing.ts — truncation, hashes, and the dedup ledger
// ---------------------------------------------------------------------------

/// `MAX_CONTENT_SIZE` (`betaSessionTracing.ts:70`): 60 KiB, under Honeycomb's
/// 64 KiB attribute ceiling.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MAX_CONTENT_SIZE: usize = 60 * 1024;

/// The truncation marker, verbatim from `betaSessionTracing.ts:112-115`. The
/// message says "60KB" unconditionally — it does NOT interpolate `maxSize`, so
/// a caller that passes a smaller limit still sees the 60KB text. That is
/// legacy behaviour and is kept.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const TRUNCATION_MARKER: &str = "\n\n[TRUNCATED - Content exceeds 60KB limit]";

/// `truncateContent` (`betaSessionTracing.ts:103-117`).
///
/// JS compares and slices by **UTF-16 code units** (`.length`, `.slice`), not
/// bytes and not scalar chars. For BMP text all three agree; for astral content
/// the code-unit count is what legacy's limit is actually on, so that is what
/// this uses. Measured with the probe: 61440 units passes through untouched,
/// 61441 yields 61440 units plus the 42-unit marker (61482 total).
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct Truncated {
    pub content: String,
    pub truncated: bool,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn truncate_content(content: &str, max_size: usize) -> Truncated {
    let units: Vec<u16> = content.encode_utf16().collect();
    if units.len() <= max_size {
        return Truncated {
            content: content.to_string(),
            truncated: false,
        };
    }
    let kept = String::from_utf16_lossy(&units[..max_size]);
    Truncated {
        content: kept + TRUNCATION_MARKER,
        truncated: true,
    }
}

/// JS `.length` — the UTF-16 code-unit count the truncation gate uses.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn js_length(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `shortHash` (`betaSessionTracing.ts:122-124`): first 12 hex chars of SHA-256.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn short_hash(content: &str) -> String {
    sha256_hex(content)[..12].to_string()
}

/// `hashSystemPrompt` (`betaSessionTracing.ts:129-131`): `sp_` + short hash.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn hash_system_prompt(system_prompt: &str) -> String {
    format!("sp_{}", short_hash(system_prompt))
}

/// The `seenHashes` / `lastReportedMessageHash` ledger
/// (`betaSessionTracing.ts:48`, `:59`, `:65-68`).
///
/// Legacy keeps two module-level collections: a `Set` of hashes already logged
/// in full (system prompts, tool schemas) and a per-`querySource` `Map` of the
/// last reported message hash, which is what makes `new_context` incremental
/// rather than a full transcript every turn. `clear_beta_tracing_state` is what
/// compaction calls, because old messages stop existing at that point.
#[derive(Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct BetaTracingState {
    seen_hashes: HashSet<String>,
    seen_order: VecDeque<String>,
    last_reported_message_hash: HashMap<String, String>,
    dropped_hashes: usize,
}

/// The dedup ledger only needs to cover a session's distinct prompts/schemas.
/// Bound it so a long-lived process cannot accumulate hashes forever.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MAX_BETA_TRACING_HASHES: usize = 4096;

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl BetaTracingState {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new() -> Self {
        Self::default()
    }

    /// Claim a hash: `true` when this is the first sighting, i.e. the caller
    /// should emit the full-content event. Mirrors
    /// `if (!seenHashes.has(h)) { seenHashes.add(h); ... }` at `:267-269`.
    pub fn claim_hash(&mut self, hash: &str) -> bool {
        if self.seen_hashes.contains(hash) {
            return false;
        }
        if self.seen_hashes.len() >= MAX_BETA_TRACING_HASHES
            && let Some(oldest) = self.seen_order.pop_front()
        {
            self.seen_hashes.remove(&oldest);
            self.dropped_hashes = self.dropped_hashes.saturating_add(1);
        }
        self.seen_hashes.insert(hash.to_string());
        self.seen_order.push_back(hash.to_string());
        true
    }

    pub fn has_seen(&self, hash: &str) -> bool {
        self.seen_hashes.contains(hash)
    }

    pub fn seen_count(&self) -> usize {
        self.seen_hashes.len()
    }

    pub fn dropped_hash_count(&self) -> usize {
        self.dropped_hashes
    }

    pub fn last_reported(&self, query_source: &str) -> Option<&str> {
        self.last_reported_message_hash
            .get(query_source)
            .map(String::as_str)
    }

    pub fn set_last_reported(&mut self, query_source: &str, hash: &str) {
        self.last_reported_message_hash
            .insert(query_source.to_string(), hash.to_string());
    }

    /// `clearBetaTracingState` (`:65-68`) — both collections, no arguments.
    pub fn clear(&mut self) {
        self.seen_hashes.clear();
        self.seen_order.clear();
        self.last_reported_message_hash.clear();
        self.dropped_hashes = 0;
    }
}

/// The system-prompt attribute block of `addBetaLLMRequestAttributes`
/// (`betaSessionTracing.ts:257-282`): hash, 500-char preview and length always;
/// the full content is emitted once per unique hash.
///
/// The preview uses JS `.slice(0, 500)` — code units again.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn beta_system_prompt_attributes(
    state: &mut BetaTracingState,
    system_prompt: &str,
) -> (Map<String, Value>, Option<Map<String, Value>>) {
    let prompt_hash = hash_system_prompt(system_prompt);
    let units: Vec<u16> = system_prompt.encode_utf16().take(500).collect();
    let mut span_attributes = Map::new();
    span_attributes.insert(
        "system_prompt_hash".into(),
        Value::String(prompt_hash.clone()),
    );
    span_attributes.insert(
        "system_prompt_preview".into(),
        Value::String(String::from_utf16_lossy(&units)),
    );
    span_attributes.insert(
        "system_prompt_length".into(),
        Value::from(js_length(system_prompt) as i64),
    );

    let mut event = None;
    if state.claim_hash(&prompt_hash) {
        let Truncated { content, truncated } = truncate_content(system_prompt, MAX_CONTENT_SIZE);
        let mut attributes = Map::new();
        attributes.insert("system_prompt_hash".into(), Value::String(prompt_hash));
        attributes.insert("system_prompt".into(), Value::String(content));
        attributes.insert(
            "system_prompt_length".into(),
            Value::String(js_length(system_prompt).to_string()),
            // Note: String(...) here, a *number* on the span above. Legacy
            // mixes them (`:278` vs `:264`) because logOTelEvent's metadata is
            // typed `string | undefined`.
        );
        if truncated {
            attributes.insert(
                "system_prompt_truncated".into(),
                Value::String("true".into()),
            );
        }
        event = Some(attributes);
    }
    (span_attributes, event)
}

/// The tool-schema block of `addBetaLLMRequestAttributes`
/// (`betaSessionTracing.ts:285-330`): a `[{name, hash}]` JSON attribute always,
/// plus one `tool` event per never-before-seen tool hash.
///
/// `tools_json` is the serialized `tools` array legacy parses with `jsonParse`;
/// a parse failure yields `tools_parse_error: true` and nothing else, matching
/// the `catch` at `:327-330`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn beta_tools_attributes(
    state: &mut BetaTracingState,
    tools_json: &str,
    sanitize_tool_name: impl Fn(&str) -> String,
) -> (Map<String, Value>, Vec<Map<String, Value>>) {
    let mut span_attributes = Map::new();
    let mut events = Vec::new();
    let parsed: Vec<Value> = match serde_json::from_str(tools_json) {
        Ok(Value::Array(items)) => items,
        _ => {
            span_attributes.insert("tools_parse_error".into(), Value::Bool(true));
            return (span_attributes, events);
        }
    };
    let mut pairs = Vec::new();
    for tool in &parsed {
        let tool_json = serde_json::to_string(tool).unwrap_or_default();
        let tool_hash = short_hash(&tool_json);
        let name = tool
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        pairs.push(serde_json::json!({ "name": name.clone(), "hash": tool_hash.clone() }));
        if state.claim_hash(&format!("tool_{tool_hash}")) {
            let Truncated { content, truncated } = truncate_content(&tool_json, MAX_CONTENT_SIZE);
            let mut attributes = Map::new();
            attributes.insert("tool_name".into(), Value::String(sanitize_tool_name(&name)));
            attributes.insert("tool_hash".into(), Value::String(tool_hash));
            attributes.insert("tool".into(), Value::String(content));
            if truncated {
                attributes.insert("tool_truncated".into(), Value::String("true".into()));
            }
            events.push(attributes);
        }
    }
    span_attributes.insert(
        "tools".into(),
        Value::String(serde_json::to_string(&pairs).unwrap_or_default()),
    );
    span_attributes.insert("tools_count".into(), Value::from(parsed.len() as i64));
    (span_attributes, events)
}

/// The response half of beta tracing (`betaSessionTracing.ts:406-443`).
///
/// `model_output` is visible to everyone; `thinking_output` is **ant-only**,
/// gated on `USER_TYPE === 'ant'` at `:431`. Both add the `_truncated` /
/// `_original_length` pair only when truncation actually happened.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn beta_llm_response_attributes(
    is_ant: bool,
    model_output: Option<&str>,
    thinking_output: Option<&str>,
) -> Map<String, Value> {
    let mut out = Map::new();
    if let Some(model_output) = model_output {
        let Truncated { content, truncated } = truncate_content(model_output, MAX_CONTENT_SIZE);
        out.insert("response.model_output".into(), Value::String(content));
        if truncated {
            out.insert("response.model_output_truncated".into(), Value::Bool(true));
            out.insert(
                "response.model_output_original_length".into(),
                Value::from(js_length(model_output) as i64),
            );
        }
    }
    if is_ant && let Some(thinking_output) = thinking_output {
        let Truncated { content, truncated } = truncate_content(thinking_output, MAX_CONTENT_SIZE);
        out.insert("response.thinking_output".into(), Value::String(content));
        if truncated {
            out.insert(
                "response.thinking_output_truncated".into(),
                Value::Bool(true),
            );
            out.insert(
                "response.thinking_output_original_length".into(),
                Value::from(js_length(thinking_output) as i64),
            );
        }
    }
    out
}

/// `addBetaInteractionAttributes` (`betaSessionTracing.ts:223-241`) — the whole
/// function is a truncated `[USER PROMPT]` block.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn beta_interaction_attributes(user_prompt: &str) -> Map<String, Value> {
    let prefixed = format!("[USER PROMPT]\n{user_prompt}");
    let Truncated { content, truncated } = truncate_content(&prefixed, MAX_CONTENT_SIZE);
    let mut out = Map::new();
    out.insert("new_context".into(), Value::String(content));
    if truncated {
        out.insert("new_context_truncated".into(), Value::Bool(true));
        out.insert(
            "new_context_original_length".into(),
            // `userPrompt.length`, NOT the prefixed length (`:238`).
            Value::from(js_length(user_prompt) as i64),
        );
    }
    out
}

/// `addBetaToolInputAttributes` (`betaSessionTracing.ts:449-468`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn beta_tool_input_attributes(tool_name: &str, tool_input: &str) -> Map<String, Value> {
    let prefixed = format!("[TOOL INPUT: {tool_name}]\n{tool_input}");
    let Truncated { content, truncated } = truncate_content(&prefixed, MAX_CONTENT_SIZE);
    let mut out = Map::new();
    out.insert("tool_input".into(), Value::String(content));
    if truncated {
        out.insert("tool_input_truncated".into(), Value::Bool(true));
        out.insert(
            "tool_input_original_length".into(),
            // Again the *unprefixed* input's length (`:465`).
            Value::from(js_length(tool_input) as i64),
        );
    }
    out
}

/// `addBetaToolResultAttributes` (`betaSessionTracing.ts:474-491`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn beta_tool_result_attributes(tool_name: &str, tool_result: &str) -> Map<String, Value> {
    let prefixed = format!("[TOOL RESULT: {tool_name}]\n{tool_result}");
    let Truncated { content, truncated } = truncate_content(&prefixed, MAX_CONTENT_SIZE);
    let mut out = Map::new();
    out.insert("new_context".into(), Value::String(content));
    if truncated {
        out.insert("new_context_truncated".into(), Value::Bool(true));
        out.insert(
            "new_context_original_length".into(),
            Value::from(js_length(tool_result) as i64),
        );
    }
    out
}

/// The `<system-reminder>` detector (`betaSessionTracing.ts:142-152`).
///
/// `/^<system-reminder>\n?([\s\S]*?)\n?<\/system-reminder>$/` applied to
/// `text.trim()`. Anchored on **both** ends, so anything outside the tags
/// disqualifies the string — and the lazy capture is NOT "up to the first
/// closing tag": measured, a two-block input
/// `<system-reminder>a</system-reminder>\n<system-reminder>b</system-reminder>`
/// captures `"a</system-reminder>\n<system-reminder>b"`, because the `$` anchor
/// forces the match to run to the end. The mechanics are therefore: strip the
/// opening tag and one optional newline, strip one optional newline and the
/// closing tag, then trim what is left.
///
/// The legacy return is `match && match[1] ? match[1].trim() : null`, which
/// tests the capture for JS **truthiness before trimming**. Two different
/// outcomes follow, both measured: a capture of `""` yields `None`, while a
/// capture of `"   \n  "` yields `Some("")`. Collapsing those would silently
/// drop whitespace-only reminders instead of counting them.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn extract_system_reminder_content(text: &str) -> Option<String> {
    let trimmed = js_trim(text);
    let body = trimmed
        .strip_prefix("<system-reminder>")?
        .strip_suffix("</system-reminder>")?;
    // Each `\n?` absorbs at most one newline at the inner edge. A CRLF opening
    // is NOT absorbed (the next char is `\r`), so its `\r` survives into the
    // capture and is removed by the trim below — which is why the crlf probe
    // case still yields "body".
    let body = body.strip_prefix('\n').unwrap_or(body);
    let body = body.strip_suffix('\n').unwrap_or(body);
    if body.is_empty() {
        return None;
    }
    Some(js_trim(body).to_string())
}

/// JS `String.prototype.trim` over the same whitespace set `analytics.rs` uses.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn js_trim(value: &str) -> &str {
    value.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

/// `formatMessagesForContext` (`betaSessionTracing.ts:166-208`), over the
/// already-user-filtered message slice.
///
/// Takes a simplified message shape (role content blocks) rather than the
/// legacy `UserMessage` type, which lives in the session lane. Returns the
/// regular parts and the system reminders separately — that split is the whole
/// point of the function, since the two become different span attributes.
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum ContextBlock {
    Text(String),
    ToolResult {
        tool_use_id: String,
        content: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ContextMessage {
    pub blocks: Vec<ContextBlock>,
}

#[derive(Debug, Clone, PartialEq, Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct FormattedMessages {
    pub context_parts: Vec<String>,
    pub system_reminders: Vec<String>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn format_messages_for_context(messages: &[ContextMessage]) -> FormattedMessages {
    let mut context_parts = Vec::new();
    let mut system_reminders = Vec::new();
    for message in messages {
        for block in &message.blocks {
            match block {
                ContextBlock::Text(text) => match extract_system_reminder_content(text) {
                    Some(reminder) => system_reminders.push(reminder),
                    None => context_parts.push(format!("[USER]\n{text}")),
                },
                ContextBlock::ToolResult {
                    tool_use_id,
                    content,
                } => {
                    match extract_system_reminder_content(content) {
                        // Tool results can carry system reminders too - the
                        // malware warning is the real-world case (`:193`).
                        Some(reminder) => system_reminders.push(reminder),
                        None => {
                            context_parts.push(format!("[TOOL RESULT: {tool_use_id}]\n{content}"))
                        }
                    }
                }
            }
        }
    }
    FormattedMessages {
        context_parts,
        system_reminders,
    }
}

/// The `new_context` computation (`betaSessionTracing.ts:334-399`).
///
/// Incremental by design: find the last reported message for this
/// `querySource`, start AFTER it, keep only user messages, format, and store
/// the hash of the LAST message in the array (not the last *reported* one —
/// `:394` reads `messagesForAPI[messagesForAPI.length - 1]`, which is why an
/// assistant-only tail still advances the cursor). When the stored hash is not
/// found in the array, `startIndex` stays 0 and everything is resent.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn beta_new_context(
    state: &mut BetaTracingState,
    query_source: &str,
    messages: &[ContextMessage],
    message_hashes: &[String],
) -> Map<String, Value> {
    let mut out = Map::new();
    if messages.is_empty() {
        return out;
    }
    let last_hash = state.last_reported(query_source).map(str::to_string);
    let mut start_index = 0usize;
    if let Some(last_hash) = last_hash {
        for (i, hash) in message_hashes.iter().enumerate() {
            if *hash == last_hash {
                start_index = i + 1;
                break;
            }
        }
    }
    let new_messages: Vec<ContextMessage> = messages[start_index..].to_vec();
    if new_messages.is_empty() {
        return out;
    }
    let FormattedMessages {
        context_parts,
        system_reminders,
    } = format_messages_for_context(&new_messages);

    if !context_parts.is_empty() {
        let full_context = context_parts.join("\n\n---\n\n");
        let Truncated { content, truncated } = truncate_content(&full_context, MAX_CONTENT_SIZE);
        out.insert("new_context".into(), Value::String(content));
        out.insert(
            "new_context_message_count".into(),
            Value::from(new_messages.len() as i64),
        );
        if truncated {
            out.insert("new_context_truncated".into(), Value::Bool(true));
            out.insert(
                "new_context_original_length".into(),
                Value::from(js_length(&full_context) as i64),
            );
        }
    }
    if !system_reminders.is_empty() {
        let reminder_count = system_reminders.len();
        let full_reminders = system_reminders.join("\n\n---\n\n");
        let Truncated { content, truncated } = truncate_content(&full_reminders, MAX_CONTENT_SIZE);
        out.insert("system_reminders".into(), Value::String(content));
        // `systemReminders.length` (`:385`) - the item count, not a count
        // recovered by splitting the joined string, which would double-count a
        // reminder whose own text contains the separator.
        out.insert(
            "system_reminders_count".into(),
            Value::from(reminder_count as i64),
        );
        if truncated {
            out.insert("system_reminders_truncated".into(), Value::Bool(true));
            out.insert(
                "system_reminders_original_length".into(),
                Value::from(js_length(&full_reminders) as i64),
            );
        }
    }
    if let Some(last) = message_hashes.last() {
        state.set_last_reported(query_source, last);
    }
    out
}

/// `span.type` values (`sessionTracing.ts:49-55`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum SpanType {
    Interaction,
    LlmRequest,
    Tool,
    ToolBlockedOnUser,
    ToolExecution,
    Hook,
}

impl SpanType {
    /// The literal attribute value, verbatim from the union.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Interaction => "interaction",
            Self::LlmRequest => "llm_request",
            Self::Tool => "tool",
            Self::ToolBlockedOnUser => "tool.blocked_on_user",
            Self::ToolExecution => "tool.execution",
            Self::Hook => "hook",
        }
    }
}

/// `createSpanAttributes` (`sessionTracing.ts:156-169`): base telemetry
/// attributes, then `span.type`, then the caller's custom attributes — so a
/// custom `span.type` overrides the positional one, and custom keys override
/// base keys. `base_attributes` is passed in rather than computed because
/// `getTelemetryAttributes()` reads config/auth/session state owned by other
/// lanes.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn create_span_attributes(
    base_attributes: Map<String, Value>,
    span_type: SpanType,
    custom_attributes: Map<String, Value>,
) -> Map<String, Value> {
    let mut attributes = base_attributes;
    attributes.insert(
        "span.type".into(),
        Value::String(span_type.as_str().to_string()),
    );
    for (key, value) in custom_attributes {
        attributes.insert(key, value);
    }
    attributes
}

/// `startInteractionSpan`'s attribute set (`sessionTracing.ts:210-214`), with
/// the redaction decision applied by the caller's env gate.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn interaction_span_attributes(
    base_attributes: Map<String, Value>,
    user_prompt: &str,
    redact: bool,
    interaction_sequence: u64,
) -> Map<String, Value> {
    let mut custom = Map::new();
    custom.insert(
        "user_prompt".into(),
        Value::String(if redact {
            "<REDACTED>".to_string()
        } else {
            user_prompt.to_string()
        }),
    );
    custom.insert(
        "user_prompt_length".into(),
        Value::from(js_length(user_prompt) as i64),
    );
    custom.insert(
        "interaction.sequence".into(),
        Value::from(interaction_sequence as i64),
    );
    // `user_prompt_length` is the UNREDACTED length even when the prompt text
    // is redacted (`:212` reads `userPrompt.length`, not `promptToLog.length`).
    create_span_attributes(base_attributes, SpanType::Interaction, custom)
}

/// `startLLMRequestSpan`'s attribute set (`sessionTracing.ts:310-314`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn llm_request_span_attributes(
    base_attributes: Map<String, Value>,
    model: &str,
    inside_interaction: bool,
    fast_mode: bool,
) -> Map<String, Value> {
    let mut custom = Map::new();
    custom.insert("model".into(), Value::String(model.to_string()));
    custom.insert(
        "llm_request.context".into(),
        Value::String(if inside_interaction {
            "interaction".to_string()
        } else {
            "standalone".to_string()
        }),
    );
    custom.insert(
        "speed".into(),
        Value::String(if fast_mode { "fast" } else { "normal" }.to_string()),
    );
    create_span_attributes(base_attributes, SpanType::LlmRequest, custom)
}

/// `endLLMRequestSpan`'s end attributes (`sessionTracing.ts:429-456`). Every
/// field is optional and only written when `!== undefined`, which is why the
/// input is `Option`s rather than a defaulted struct.
#[allow(clippy::too_many_arguments)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn llm_request_end_attributes(metadata: &LLMRequestEnd) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("duration_ms".into(), Value::from(metadata.duration_ms));
    if let Some(v) = metadata.input_tokens {
        out.insert("input_tokens".into(), Value::from(v));
    }
    if let Some(v) = metadata.output_tokens {
        out.insert("output_tokens".into(), Value::from(v));
    }
    if let Some(v) = metadata.cache_read_tokens {
        out.insert("cache_read_tokens".into(), Value::from(v));
    }
    if let Some(v) = metadata.cache_creation_tokens {
        out.insert("cache_creation_tokens".into(), Value::from(v));
    }
    if let Some(v) = metadata.success {
        out.insert("success".into(), Value::Bool(v));
    }
    if let Some(v) = metadata.status_code {
        out.insert("status_code".into(), Value::from(v));
    }
    if let Some(v) = &metadata.error {
        out.insert("error".into(), Value::String(v.clone()));
    }
    if let Some(v) = metadata.attempt {
        out.insert("attempt".into(), Value::from(v));
    }
    if let Some(v) = metadata.has_tool_call {
        out.insert("response.has_tool_call".into(), Value::Bool(v));
    }
    if let Some(v) = metadata.ttft_ms {
        out.insert("ttft_ms".into(), Value::from(v));
    }
    out
}

#[derive(Debug, Clone, Default, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct LLMRequestEnd {
    pub duration_ms: i64,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub cache_creation_tokens: Option<i64>,
    pub success: Option<bool>,
    pub status_code: Option<i64>,
    pub error: Option<String>,
    pub attempt: Option<i64>,
    pub has_tool_call: Option<bool>,
    pub ttft_ms: Option<i64>,
}

/// `endToolBlockedOnUserSpan`'s attributes (`sessionTracing.ts:606-613`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn tool_blocked_on_user_end_attributes(
    duration_ms: i64,
    decision: Option<&str>,
    source: Option<&str>,
) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("duration_ms".into(), Value::from(duration_ms));
    if let Some(v) = decision {
        out.insert("decision".into(), Value::String(v.to_string()));
    }
    if let Some(v) = source {
        out.insert("source".into(), Value::String(v.to_string()));
    }
    out
}

/// `startHookSpan`'s attributes (`sessionTracing.ts:857-862`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn hook_span_attributes(
    base_attributes: Map<String, Value>,
    hook_event: &str,
    hook_name: &str,
    num_hooks: i64,
    hook_definitions: &str,
) -> Map<String, Value> {
    let mut custom = Map::new();
    custom.insert("hook_event".into(), Value::String(hook_event.to_string()));
    custom.insert("hook_name".into(), Value::String(hook_name.to_string()));
    custom.insert("num_hooks".into(), Value::from(num_hooks));
    custom.insert(
        "hook_definitions".into(),
        Value::String(hook_definitions.to_string()),
    );
    create_span_attributes(base_attributes, SpanType::Hook, custom)
}

/// `endHookSpan`'s attributes (`sessionTracing.ts:908-921`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn hook_end_attributes(
    duration_ms: i64,
    num_success: Option<i64>,
    num_blocking: Option<i64>,
    num_non_blocking_error: Option<i64>,
    num_cancelled: Option<i64>,
) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("duration_ms".into(), Value::from(duration_ms));
    if let Some(v) = num_success {
        out.insert("num_success".into(), Value::from(v));
    }
    if let Some(v) = num_blocking {
        out.insert("num_blocking".into(), Value::from(v));
    }
    if let Some(v) = num_non_blocking_error {
        out.insert("num_non_blocking_error".into(), Value::from(v));
    }
    if let Some(v) = num_cancelled {
        out.insert("num_cancelled".into(), Value::from(v));
    }
    out
}

/// `endToolSpan`'s attributes (`sessionTracing.ts:715-728`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn tool_end_attributes(duration_ms: i64, result_tokens: Option<i64>) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("duration_ms".into(), Value::from(duration_ms));
    if let Some(v) = result_tokens {
        out.insert("result_tokens".into(), Value::from(v));
    }
    out
}

/// The span names legacy passes to `tracer.startSpan`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SPAN_INTERACTION: &str = "claude_code.interaction";
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SPAN_LLM_REQUEST: &str = "claude_code.llm_request";
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SPAN_TOOL: &str = "claude_code.tool";
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SPAN_TOOL_BLOCKED_ON_USER: &str = "claude_code.tool.blocked_on_user";
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SPAN_TOOL_EXECUTION: &str = "claude_code.tool.execution";
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SPAN_HOOK: &str = "claude_code.hook";

/// `SPAN_TTL_MS` / the 60s sweep interval (`sessionTracing.ts:79`, `:103-116`)
/// and the matching pair in `perfettoTracing.ts:121-122`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SPAN_TTL_MS: i64 = 30 * 60 * 1000;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SPAN_CLEANUP_INTERVAL_MS: i64 = 60_000;

/// The orphan-span sweep (`sessionTracing.ts:103-116`). Legacy walks
/// `activeSpans`, drops entries whose `WeakRef` already went stale, and ends
/// (then drops) entries older than the TTL that were never ended.
///
/// Rust has no `WeakRef` here, so a span is either tracked or already gone; the
/// `stale_dropped` counter exists because the legacy loop deletes those entries
/// too and the observable effect (a smaller map) is the same.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SweepReport {
    pub ended: Vec<String>,
    pub stale_dropped: usize,
    pub kept: usize,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn sweep_orphan_spans(active: &mut HashMap<String, (i64, bool)>, now_ms: i64) -> SweepReport {
    let cutoff = now_ms - SPAN_TTL_MS;
    let mut report = SweepReport::default();
    let mut expired = Vec::new();
    for (id, (start_time, ended)) in active.iter() {
        if *start_time < cutoff {
            expired.push(id.clone());
            if !*ended {
                report.ended.push(id.clone());
            }
        }
    }
    for id in expired {
        active.remove(&id);
    }
    report.kept = active.len();
    report
}

// ---------------------------------------------------------------------------
// perfettoTracing.ts — the local Chrome Trace Event writer
// ---------------------------------------------------------------------------

/// The Chrome Trace Event phases (`perfettoTracing.ts:47-56`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum TraceEventPhase {
    /// Begin duration event
    Begin,
    /// End duration event
    End,
    /// Complete event (with duration)
    Complete,
    /// Instant event
    Instant,
    /// Counter event
    Counter,
    /// Async begin
    AsyncBegin,
    /// Async instant
    AsyncInstant,
    /// Async end
    AsyncEnd,
    /// Metadata event
    Metadata,
}

impl TraceEventPhase {
    /// The single-character wire value. Perfetto's parser keys on these exact
    /// bytes, so a wrong letter silently produces an empty trace.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Begin => "B",
            Self::End => "E",
            Self::Complete => "X",
            Self::Instant => "i",
            Self::Counter => "C",
            Self::AsyncBegin => "b",
            Self::AsyncInstant => "n",
            Self::AsyncEnd => "e",
            Self::Metadata => "M",
        }
    }
}

/// One entry in `traceEvents` (`perfettoTracing.ts:58-69`).
///
/// Optional fields are `Option` and serialized with `skip_serializing_if`
/// semantics applied manually below, because `JSON.stringify` **drops**
/// `undefined` object properties (verified: `{"a":1,"c":2}` for
/// `{a:1,b:undefined,c:2}`) — a trace file full of `"dur":null` would not be
/// parity, and Perfetto renders `null` duration as a real value.
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct TraceEvent {
    pub name: String,
    pub cat: String,
    pub ph: TraceEventPhase,
    /// Microseconds relative to trace start.
    pub ts: i64,
    pub pid: i64,
    pub tid: i64,
    pub dur: Option<i64>,
    pub args: Option<Args>,
    pub id: Option<String>,
    pub scope: Option<String>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl TraceEvent {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn new(name: &str, cat: &str, ph: TraceEventPhase, ts: i64, pid: i64, tid: i64) -> Self {
        TraceEvent {
            name: name.to_string(),
            cat: cat.to_string(),
            ph,
            ts,
            pid,
            tid,
            dur: None,
            args: None,
            id: None,
            scope: None,
        }
    }

    fn with_args(mut self, args: Args) -> Self {
        self.args = Some(args);
        self
    }

    /// Serialize to the JSON object legacy writes, omitting unset optionals.
    /// Key order is the literal order of the object at `perfettoTracing.ts:59`.
    fn write_to(&self, out: &mut String) {
        use std::fmt::Write as _;

        out.push('{');
        out.push_str(&json_string("name"));
        out.push(':');
        out.push_str(&json_string(&self.name));
        // Write straight into the destination: `format!` allocated a fresh
        // String for every scalar on every event, and a 100k-event snapshot
        // serialises five of them per event.
        let _ = write!(
            out,
            ",\"cat\":{},\"ph\":\"{}\",\"ts\":{},\"pid\":{},\"tid\":{}",
            json_string(&self.cat),
            self.ph.as_str(),
            self.ts,
            self.pid,
            self.tid
        );
        if let Some(dur) = self.dur {
            let _ = write!(out, ",\"dur\":{dur}");
        }
        if let Some(args) = &self.args {
            out.push_str(",\"args\":");
            args.write_to(out);
        }
        if let Some(id) = &self.id {
            let _ = write!(out, ",\"id\":{}", json_string(id));
        }
        if let Some(scope) = &self.scope {
            let _ = write!(out, ",\"scope\":{}", json_string(scope));
        }
        out.push('}');
    }

    /// The same content as a `Value`, for assertions that do not care about key
    /// order. [`TraceDocument::to_string`] is the byte-faithful path.
    pub fn to_json(&self) -> Value {
        let mut out = Map::new();
        out.insert("name".into(), Value::String(self.name.clone()));
        out.insert("cat".into(), Value::String(self.cat.clone()));
        out.insert("ph".into(), Value::String(self.ph.as_str().to_string()));
        out.insert("ts".into(), Value::from(self.ts));
        out.insert("pid".into(), Value::from(self.pid));
        out.insert("tid".into(), Value::from(self.tid));
        if let Some(dur) = self.dur {
            out.insert("dur".into(), Value::from(dur));
        }
        if let Some(args) = &self.args {
            let mut map = Map::new();
            for (key, value) in args.iter() {
                map.insert(key.to_string(), value.clone());
            }
            out.insert("args".into(), Value::Object(map));
        }
        if let Some(id) = &self.id {
            out.insert("id".into(), Value::String(id.clone()));
        }
        if let Some(scope) = &self.scope {
            out.insert("scope".into(), Value::String(scope.clone()));
        }
        Value::Object(out)
    }
}

/// Build the args map from `(key, Option<Value>)` pairs, dropping the `None`s —
/// the Rust expression of JS object spread with `undefined` values. Insertion
/// order is preserved, which is what `JSON.stringify` serializes.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn trace_args(pairs: Vec<(&str, Option<Value>)>) -> Args {
    let mut out = Args::new();
    for (key, value) in pairs {
        if let Some(value) = value {
            out.insert(key, value);
        }
    }
    out
}

/// `MAX_EVENTS` (`perfettoTracing.ts:106`): 100k events, ~30MB at ~300B/event.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MAX_EVENTS: usize = 100_000;

/// The default trace filename shape (`:273-274`):
/// `{config_home}/traces/trace-{session_id}.json`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const TRACES_SUBDIR: &str = "traces";

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn default_trace_path(config_home: &std::path::Path, session_id: &str) -> std::path::PathBuf {
    config_home
        .join(TRACES_SUBDIR)
        .join(format!("trace-{session_id}.json"))
}

/// `initializePerfettoTracing`'s enable decision (`:253-278`).
///
/// Enabled when `CLAUDE_CODE_PERFETTO_TRACE` is set and is NOT defined-falsy;
/// a truthy value means "default path under the config home", anything else is
/// taken as a literal file path. Note the third case: `=0` disables, `=no`
/// disables, but `=disabled` ENABLES tracing and writes to a file literally
/// named `disabled`. That asymmetry is `isEnvDefinedFalsy`'s allowlist, and it
/// is preserved.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum PerfettoEnable {
    Disabled,
    /// Value was truthy (`1`/`true`/`yes`/`on`) -> default traces directory.
    DefaultPath,
    /// Value was a non-empty, non-falsy, non-truthy string -> a path.
    Path(String),
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn perfetto_enable_decision(
    env_value: Option<&str>,
    feature_perfetto_tracing: bool,
) -> PerfettoEnable {
    // `feature('PERFETTO_TRACING')` is a build-time dead-code gate (`:260`);
    // in external builds the entire block is erased.
    if !feature_perfetto_tracing {
        return PerfettoEnable::Disabled;
    }
    let Some(env_value) = env_value else {
        return PerfettoEnable::Disabled;
    };
    if env_value.is_empty() || is_env_defined_falsy(Some(env_value)) {
        return PerfettoEnable::Disabled;
    }
    if is_env_truthy(Some(env_value)) {
        return PerfettoEnable::DefaultPath;
    }
    PerfettoEnable::Path(env_value.to_string())
}

/// `parseInt(process.env.CLAUDE_CODE_PERFETTO_WRITE_INTERVAL_S ?? '', 10)`
/// gated on `> 0` (`:285-298`). The `??` (not `||`) means an empty var reaches
/// `parseInt` and yields NaN, which fails `> 0` — so periodic writes stay off.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn perfetto_write_interval_seconds(env_value: Option<&str>) -> Option<i64> {
    let parsed = parse_int_radix10(env_value.unwrap_or(""))?;
    (parsed > 0).then_some(parsed)
}

/// The pending begin/end pair (`perfettoTracing.ts:85-91`).
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PendingSpan {
    pub name: String,
    pub category: String,
    pub start_time: i64,
    pub process_id: i64,
    pub thread_id: i64,
    pub args: Args,
}

/// An agent's identity within the trace (`:74-80`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct AgentInfo {
    pub agent_id: String,
    pub agent_name: String,
    pub parent_agent_id: Option<String>,
    pub process_id: i64,
    pub thread_id: i64,
}

/// The whole tracer. Legacy keeps this in module-level mutable globals; here it
/// is a struct so tests can build isolated instances, and the production
/// singleton is a `Mutex<PerfettoTracer>` owned by `main.rs`.
///
/// `now_ms` is injected (legacy: `Date.now()`) and `session_id` is a field
/// (legacy: `getSessionId()`), because both are process state owned elsewhere.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PerfettoTracer {
    pub enabled: bool,
    pub trace_path: Option<std::path::PathBuf>,
    /// Legacy reads `getSessionId()` at document-build time; storing it makes
    /// the tracer hermetic (no ambient session state) and the trace file's
    /// `metadata.session_id` testable.
    pub session_id: String,
    /// `metadataEvents` — kept separate from `events` so eviction cannot remove
    /// the process/thread labels Perfetto UI needs (`:96-99`).
    pub metadata_events: Vec<TraceEvent>,
    pub events: Vec<TraceEvent>,
    pub pending_spans: IdMap<PendingSpan>,
    pub agent_registry: HashMap<String, AgentInfo>,
    pub agent_id_to_process_id: HashMap<String, i64>,
    pub total_agent_count: i64,
    pub start_time_ms: i64,
    pub span_id_counter: i64,
    pub process_id_counter: i64,
    pub trace_written: bool,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl PerfettoTracer {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(start_time_ms: i64) -> Self {
        PerfettoTracer {
            enabled: false,
            trace_path: None,
            session_id: String::new(),
            metadata_events: Vec::new(),
            events: Vec::new(),
            pending_spans: IdMap::new(),
            agent_registry: HashMap::new(),
            agent_id_to_process_id: HashMap::new(),
            total_agent_count: 0,
            start_time_ms,
            span_id_counter: 0,
            // `processIdCounter = 1` at module scope (`:115`), and
            // `getProcessIdForAgent` increments BEFORE storing (`:139-141`),
            // so the first non-main agent gets pid 2.
            process_id_counter: 1,
            trace_written: false,
        }
    }

    /// The enable decision plus path resolution of
    /// `initializePerfettoTracing` (`:253-278`), applied to this tracer.
    ///
    /// `config_home` is the caller's `getClaudeConfigHomeDir()` equivalent —
    /// `$CODENESS_CONFIG_DIR` / `~/.codeness` in this CLI, `~/.codeness` in legacy.
    /// Returns `false` when tracing stays disabled, mirroring the early return
    /// at `:261-266`.
    pub fn initialize(
        &mut self,
        env_value: Option<&str>,
        feature_perfetto_tracing: bool,
        config_home: &std::path::Path,
        session_id: &str,
        now_ms: i64,
    ) -> bool {
        match perfetto_enable_decision(env_value, feature_perfetto_tracing) {
            PerfettoEnable::Disabled => false,
            PerfettoEnable::DefaultPath => {
                self.enable(
                    default_trace_path(config_home, session_id),
                    session_id,
                    now_ms,
                );
                true
            }
            PerfettoEnable::Path(path) => {
                self.enable(std::path::PathBuf::from(path), session_id, now_ms);
                true
            }
        }
    }

    /// The state `initializePerfettoTracing` sets once enabled (`:268-269`),
    /// plus the main-agent metadata emission at `:332-333`.
    pub fn enable(&mut self, trace_path: std::path::PathBuf, session_id: &str, now_ms: i64) {
        self.enabled = true;
        self.start_time_ms = now_ms;
        self.trace_path = Some(trace_path);
        self.session_id = session_id.to_string();
        let info = self.current_agent_info(session_id, "main", None, session_id);
        self.emit_process_metadata(&info);
    }

    /// `getTimestamp` (`:172-174`): `(Date.now() - startTimeMs) * 1000`.
    ///
    /// Multiplied after a millisecond subtraction, so the microsecond field is
    /// always a whole number of ms scaled by 1000 — sub-millisecond resolution
    /// does not exist in these traces.
    pub fn timestamp(&self, now_ms: i64) -> i64 {
        (now_ms - self.start_time_ms) * 1000
    }

    /// `generateSpanId` (`:179-181`): `span_${++counter}`, so ids start at
    /// `span_1`.
    pub fn generate_span_id(&mut self) -> String {
        self.span_id_counter += 1;
        format!("span_{}", self.span_id_counter)
    }

    /// `getProcessIdForAgent` (`:135-142`).
    pub fn process_id_for_agent(&mut self, agent_id: &str) -> i64 {
        if let Some(existing) = self.agent_id_to_process_id.get(agent_id) {
            return *existing;
        }
        self.process_id_counter += 1;
        self.agent_id_to_process_id
            .insert(agent_id.to_string(), self.process_id_counter);
        self.process_id_counter
    }

    /// `getCurrentAgentInfo` (`:147-167`).
    ///
    /// The main agent — the one whose `agentId` equals the session id — always
    /// gets pid 1, never a counter value (`:160`). Registration also bumps
    /// `totalAgentCount`, so re-fetching a known agent does NOT double count
    /// (the `if (existing) return existing` early path).
    pub fn current_agent_info(
        &mut self,
        agent_id: &str,
        agent_name: &str,
        parent_agent_id: Option<&str>,
        session_id: &str,
    ) -> AgentInfo {
        if let Some(existing) = self.agent_registry.get(agent_id) {
            return existing.clone();
        }
        let process_id = if agent_id == session_id {
            1
        } else {
            self.process_id_for_agent(agent_id)
        };
        let info = AgentInfo {
            agent_id: agent_id.to_string(),
            agent_name: agent_name.to_string(),
            parent_agent_id: parent_agent_id.map(str::to_string),
            process_id,
            thread_id: string_to_numeric_hash(agent_name),
        };
        self.agent_registry
            .insert(agent_id.to_string(), info.clone());
        self.total_agent_count += 1;
        info
    }

    /// `emitProcessMetadata` (`:340-379`): process_name, thread_name, and
    /// optionally parent_agent — all with `ts: 0`, `cat: '__metadata'`,
    /// `ph: 'M'`. A no-op when disabled, exactly like the guard at `:341`.
    pub fn emit_process_metadata(&mut self, info: &AgentInfo) {
        if !self.enabled {
            return;
        }
        let name_args = trace_args(vec![("name", Some(Value::String(info.agent_name.clone())))]);
        self.metadata_events.push(
            TraceEvent::new(
                "process_name",
                "__metadata",
                TraceEventPhase::Metadata,
                0,
                info.process_id,
                0,
            )
            .with_args(name_args.clone()),
        );
        self.metadata_events.push(
            TraceEvent::new(
                "thread_name",
                "__metadata",
                TraceEventPhase::Metadata,
                0,
                info.process_id,
                info.thread_id,
            )
            .with_args(name_args),
        );
        if let Some(parent) = &info.parent_agent_id {
            self.metadata_events.push(
                TraceEvent::new(
                    "parent_agent",
                    "__metadata",
                    TraceEventPhase::Metadata,
                    0,
                    info.process_id,
                    0,
                )
                .with_args(trace_args(vec![(
                    "parent_agent_id",
                    Some(Value::String(parent.clone())),
                )])),
            );
        }
    }

    /// `registerAgent` (`:392-410`). Note this BYPASSES `current_agent_info`:
    /// it builds the `AgentInfo` inline with `getProcessIdForAgent` unconditionally,
    /// so a subagent registered with an id that happens to equal the session id
    /// still gets a counter pid, not 1. It also does not read the parent from
    /// anywhere — `parentAgentId` is the argument.
    pub fn register_agent(
        &mut self,
        agent_id: &str,
        agent_name: &str,
        parent_agent_id: Option<&str>,
    ) {
        if !self.enabled {
            return;
        }
        let info = AgentInfo {
            agent_id: agent_id.to_string(),
            agent_name: agent_name.to_string(),
            parent_agent_id: parent_agent_id.map(str::to_string),
            process_id: self.process_id_for_agent(agent_id),
            thread_id: string_to_numeric_hash(agent_name),
        };
        self.agent_registry
            .insert(agent_id.to_string(), info.clone());
        self.total_agent_count += 1;
        self.emit_process_metadata(&info);
    }

    /// `unregisterAgent` (`:416-420`) — deletes from BOTH maps, so a later
    /// re-registration of the same id gets a NEW pid. The counter never reuses
    /// numbers, and `total_agent_count` never goes down; it is a lifetime count.
    pub fn unregister_agent(&mut self, agent_id: &str) {
        if !self.enabled {
            return;
        }
        self.agent_registry.remove(agent_id);
        self.agent_id_to_process_id.remove(agent_id);
    }

    fn push_event(&mut self, event: TraceEvent) {
        self.events.push(event);
    }

    /// `startLLMRequestPerfettoSpan` (`:425-463`).
    pub fn start_llm_request_span(
        &mut self,
        args: &LLMRequestStart,
        agent: &AgentInfo,
        now_ms: i64,
    ) -> String {
        if !self.enabled {
            return String::new();
        }
        let span_id = self.generate_span_id();
        let start_time = self.timestamp(now_ms);
        let pending_args = trace_args(vec![
            ("model", Some(Value::String(args.model.clone()))),
            (
                "prompt_tokens",
                args.prompt_tokens.map(|v| Value::from(v as i64)),
            ),
            (
                "message_id",
                args.message_id.as_ref().map(|v| Value::String(v.clone())),
            ),
            (
                "is_speculative",
                Some(Value::Bool(args.is_speculative.unwrap_or(false))),
            ),
            (
                "query_source",
                args.query_source.as_ref().map(|v| Value::String(v.clone())),
            ),
        ]);
        self.pending_spans.insert(
            span_id.clone(),
            PendingSpan {
                name: "API Call".into(),
                category: "api".into(),
                start_time,
                process_id: agent.process_id,
                thread_id: agent.thread_id,
                args: pending_args.clone(),
            },
        );
        self.push_event(
            TraceEvent::new(
                "API Call",
                "api",
                TraceEventPhase::Begin,
                start_time,
                agent.process_id,
                agent.thread_id,
            )
            .with_args(pending_args),
        );
        span_id
    }

    /// `endLLMRequestPerfettoSpan` (`:468-685`) — the largest function in the
    /// lane: derived metrics (ITPS/OTPS/cache-hit), a Request Setup sub-span,
    /// retry attempt sub-spans, First Token + Sampling sub-spans, then the API
    /// Call end event. Returns `false` when disabled or the span is unknown,
    /// matching the two silent early returns at `:486-489`.
    pub fn end_llm_request_span(
        &mut self,
        span_id: &str,
        metadata: &LLMRequestEndTrace,
        now_ms: i64,
    ) -> bool {
        if !self.enabled || span_id.is_empty() {
            return false;
        }
        let Some(pending) = self.pending_spans.get(span_id).cloned() else {
            return false;
        };
        let end_time = self.timestamp(now_ms);
        let duration = end_time - pending.start_time;

        let prompt_tokens = metadata
            .prompt_tokens
            .or_else(|| pending.args.get("prompt_tokens").and_then(Value::as_i64));
        let ttft_ms = metadata.ttft_ms;
        let ttlt_ms = metadata.ttlt_ms;
        let output_tokens = metadata.output_tokens;
        let cache_read_tokens = metadata.cache_read_tokens;

        // ITPS: input tokens per second (`:503-506`), Math.round(x*100)/100.
        let itps = match (ttft_ms, prompt_tokens) {
            (Some(ttft), Some(tokens)) if ttft > 0 => {
                Some(round2(tokens as f64 / (ttft as f64 / 1000.0)))
            }
            _ => None,
        };
        // OTPS over `samplingMs = ttlt - ttft` (`:509-514`) — note this is the
        // RAW difference, which still contains setup time. The Sampling SUB-SPAN
        // below uses a different duration (it subtracts setup too), and the
        // source flags exactly that at `:643-645`.
        let sampling_ms = match (ttlt_ms, ttft_ms) {
            (Some(ttlt), Some(ttft)) => Some(ttlt as f64 - ttft as f64),
            _ => None,
        };
        let otps = match (sampling_ms, output_tokens) {
            (Some(sampling), Some(tokens)) if sampling > 0.0 => {
                Some(round2(tokens as f64 / (sampling / 1000.0)))
            }
            _ => None,
        };
        // cache hit rate in percent, scaled by 10000 then /100 (`:517-522`).
        let cache_hit_rate_pct = match (cache_read_tokens, prompt_tokens) {
            (Some(read), Some(tokens)) if tokens > 0 => {
                Some(round2((read as f64 / tokens as f64) * 100.0))
            }
            _ => None,
        };

        let setup_us = metadata
            .request_setup_ms
            .filter(|v| *v > 0)
            .map(|v| v * 1000)
            .unwrap_or(0);

        // `{...pending.args, ttft_ms, ...}` (`:528-545`): the begin-time keys
        // keep their original positions and are overwritten in place, and the
        // not-yet-present ones append in literal order. `message_id` and
        // `success` read `?? fallback` inside the merge, so their value is the
        // metadata field or the pending one / true.
        let mut end_args = pending.args.clone();
        end_args.extend_spread(&trace_args(vec![
            ("ttft_ms", ttft_ms.map(|v| Value::from(v))),
            ("ttlt_ms", ttlt_ms.map(|v| Value::from(v))),
            ("prompt_tokens", prompt_tokens.map(|v| Value::from(v))),
            (
                "output_tokens",
                output_tokens.map(|v| Value::from(v as i64)),
            ),
            (
                "cache_read_tokens",
                cache_read_tokens.map(|v| Value::from(v as i64)),
            ),
            (
                "cache_creation_tokens",
                metadata
                    .cache_creation_tokens
                    .map(|v| Value::from(v as i64)),
            ),
            (
                "message_id",
                metadata
                    .message_id
                    .as_ref()
                    .map(|v| Value::String(v.clone()))
                    .or_else(|| pending.args.get("message_id").cloned()),
            ),
            (
                "success",
                Some(Value::Bool(metadata.success.unwrap_or(true))),
            ),
            (
                "error",
                metadata.error.as_ref().map(|v| Value::String(v.clone())),
            ),
            // duration/1000 - microseconds to milliseconds, as a fraction.
            ("duration_ms", Some(ms_from_micros(duration))),
            (
                "request_setup_ms",
                metadata.request_setup_ms.map(|v| Value::from(v)),
            ),
            ("itps", itps.map(js_number)),
            ("otps", otps.map(js_number)),
            ("cache_hit_rate_pct", cache_hit_rate_pct.map(js_number)),
        ]));

        // Request Setup sub-span + retry attempts (`:549-609`).
        if setup_us > 0 {
            let setup_end_ts = pending.start_time + setup_us;
            self.push_event(
                TraceEvent::new(
                    "Request Setup",
                    "api,setup",
                    TraceEventPhase::Begin,
                    pending.start_time,
                    pending.process_id,
                    pending.thread_id,
                )
                .with_args(trace_args(vec![
                    (
                        "request_setup_ms",
                        metadata.request_setup_ms.map(|v| Value::from(v as i64)),
                    ),
                    (
                        "attempt_count",
                        Some(Value::from(
                            metadata
                                .attempt_start_times
                                .as_ref()
                                .map_or(1, |v| v.len() as i64),
                        )),
                    ),
                ])),
            );

            if let Some(attempts) = &metadata.attempt_start_times {
                if attempts.len() > 1 {
                    let base_wall_ms = attempts[0];
                    for i in 0..attempts.len() - 1 {
                        let attempt_start =
                            pending.start_time + (attempts[i] - base_wall_ms) * 1000;
                        let attempt_end =
                            pending.start_time + (attempts[i + 1] - base_wall_ms) * 1000;
                        let name = format!("Attempt {} (retry)", i + 1);
                        self.push_event(
                            TraceEvent::new(
                                &name,
                                "api,retry",
                                TraceEventPhase::Begin,
                                attempt_start,
                                pending.process_id,
                                pending.thread_id,
                            )
                            .with_args(trace_args(vec![(
                                "attempt",
                                Some(Value::from((i + 1) as i64)),
                            )])),
                        );
                        self.push_event(TraceEvent::new(
                            &name,
                            "api,retry",
                            TraceEventPhase::End,
                            attempt_end,
                            pending.process_id,
                            pending.thread_id,
                        ));
                    }
                }
            }

            self.push_event(TraceEvent::new(
                "Request Setup",
                "api,setup",
                TraceEventPhase::End,
                setup_end_ts,
                pending.process_id,
                pending.thread_id,
            ));
        }

        // First Token + Sampling (`:613-671`).
        if let Some(ttft) = ttft_ms {
            let first_token_start = pending.start_time + setup_us;
            let first_token_end = first_token_start + ttft * 1000;
            self.push_event(
                TraceEvent::new(
                    "First Token",
                    "api,ttft",
                    TraceEventPhase::Begin,
                    first_token_start,
                    pending.process_id,
                    pending.thread_id,
                )
                .with_args(trace_args(vec![
                    ("ttft_ms", Some(Value::from(ttft))),
                    ("prompt_tokens", prompt_tokens.map(|v| Value::from(v))),
                    ("itps", itps.map(js_number)),
                    ("cache_hit_rate_pct", cache_hit_rate_pct.map(js_number)),
                ])),
            );
            self.push_event(TraceEvent::new(
                "First Token",
                "api,ttft",
                TraceEventPhase::End,
                first_token_end,
                pending.process_id,
                pending.thread_id,
            ));

            let actual_sampling_ms =
                ttlt_ms.map(|ttlt| (ttlt - ttft) as f64 - setup_us as f64 / 1000.0);
            if let Some(sampling) = actual_sampling_ms
                && sampling > 0.0
            {
                self.push_event(
                    TraceEvent::new(
                        "Sampling",
                        "api,sampling",
                        TraceEventPhase::Begin,
                        first_token_end,
                        pending.process_id,
                        pending.thread_id,
                    )
                    .with_args(trace_args(vec![
                        ("sampling_ms", Some(js_number(sampling))),
                        (
                            "output_tokens",
                            output_tokens.map(|v| Value::from(v as i64)),
                        ),
                        ("otps", otps.map(js_number)),
                    ])),
                );
                self.push_event(TraceEvent::new(
                    "Sampling",
                    "api,sampling",
                    TraceEventPhase::End,
                    first_token_end + (sampling * 1000.0) as i64,
                    pending.process_id,
                    pending.thread_id,
                ));
            }
        }

        self.push_event(
            TraceEvent::new(
                &pending.name.clone(),
                &pending.category,
                TraceEventPhase::End,
                end_time,
                pending.process_id,
                pending.thread_id,
            )
            .with_args(end_args),
        );
        self.pending_spans.remove(span_id);
        true
    }

    /// `startToolPerfettoSpan` (`:690-722`): name `Tool: {toolName}`, category
    /// `tool`, args spread with `tool_name` FIRST so a caller-supplied
    /// `tool_name` in `args` overwrites it (JS spread order, `:703-707`).
    pub fn start_tool_span(
        &mut self,
        tool_name: &str,
        args: Option<&Args>,
        agent: &AgentInfo,
        now_ms: i64,
    ) -> String {
        if !self.enabled {
            return String::new();
        }
        let span_id = self.generate_span_id();
        let start_time = self.timestamp(now_ms);
        let mut pending_args = Args::new();
        pending_args.insert("tool_name", Value::String(tool_name.to_string()));
        if let Some(args) = args {
            pending_args.extend_spread(args);
        }
        self.pending_spans.insert(
            span_id.clone(),
            PendingSpan {
                name: format!("Tool: {tool_name}"),
                category: "tool".into(),
                start_time,
                process_id: agent.process_id,
                thread_id: agent.thread_id,
                args: pending_args.clone(),
            },
        );
        self.push_event(
            TraceEvent::new(
                &format!("Tool: {tool_name}"),
                "tool",
                TraceEventPhase::Begin,
                start_time,
                agent.process_id,
                agent.thread_id,
            )
            .with_args(pending_args),
        );
        span_id
    }

    /// `endToolPerfettoSpan` (`:727-763`).
    pub fn end_tool_span(
        &mut self,
        span_id: &str,
        metadata: Option<&ToolEnd>,
        now_ms: i64,
    ) -> bool {
        if !self.enabled || span_id.is_empty() {
            return false;
        }
        let Some(pending) = self.pending_spans.get(span_id).cloned() else {
            return false;
        };
        let end_time = self.timestamp(now_ms);
        let duration = end_time - pending.start_time;
        let mut args = pending.args.clone();
        args.insert(
            "success",
            Value::Bool(metadata.and_then(|m| m.success).unwrap_or(true)),
        );
        match metadata.and_then(|m| m.error.clone()) {
            Some(error) => {
                args.insert("error", Value::String(error));
            }
            None => {
                args.remove("error");
            }
        }
        match metadata.and_then(|m| m.result_tokens) {
            Some(v) => {
                args.insert("result_tokens", Value::from(v));
            }
            None => {
                args.remove("result_tokens");
            }
        }
        args.insert("duration_ms", ms_from_micros(duration));
        self.push_event(
            TraceEvent::new(
                &pending.name,
                &pending.category,
                TraceEventPhase::End,
                end_time,
                pending.process_id,
                pending.thread_id,
            )
            .with_args(args),
        );
        self.pending_spans.remove(span_id);
        true
    }

    /// `startUserInputPerfettoSpan` (`:768-796`).
    pub fn start_user_input_span(
        &mut self,
        context: Option<&str>,
        agent: &AgentInfo,
        now_ms: i64,
    ) -> String {
        if !self.enabled {
            return String::new();
        }
        let span_id = self.generate_span_id();
        let start_time = self.timestamp(now_ms);
        let args = trace_args(vec![(
            "context",
            context.map(|v| Value::String(v.to_string())),
        )]);
        self.pending_spans.insert(
            span_id.clone(),
            PendingSpan {
                name: "Waiting for User Input".into(),
                category: "user_input".into(),
                start_time,
                process_id: agent.process_id,
                thread_id: agent.thread_id,
                args: args.clone(),
            },
        );
        self.push_event(
            TraceEvent::new(
                "Waiting for User Input",
                "user_input",
                TraceEventPhase::Begin,
                start_time,
                agent.process_id,
                agent.thread_id,
            )
            .with_args(args),
        );
        span_id
    }

    /// `endUserInputPerfettoSpan` (`:801-835`).
    pub fn end_user_input_span(
        &mut self,
        span_id: &str,
        metadata: Option<&UserInputEnd>,
        now_ms: i64,
    ) -> bool {
        if !self.enabled || span_id.is_empty() {
            return false;
        }
        let Some(pending) = self.pending_spans.get(span_id).cloned() else {
            return false;
        };
        let end_time = self.timestamp(now_ms);
        let duration = end_time - pending.start_time;
        let mut args = pending.args.clone();
        for key in ["decision", "source"] {
            args.remove(key);
        }
        if let Some(v) = metadata.and_then(|m| m.decision.as_deref()) {
            args.insert("decision", Value::String(v.to_string()));
        }
        if let Some(v) = metadata.and_then(|m| m.source.as_deref()) {
            args.insert("source", Value::String(v.to_string()));
        }
        args.insert("duration_ms", ms_from_micros(duration));
        self.push_event(
            TraceEvent::new(
                &pending.name,
                &pending.category,
                TraceEventPhase::End,
                end_time,
                pending.process_id,
                pending.thread_id,
            )
            .with_args(args),
        );
        self.pending_spans.remove(span_id);
        true
    }

    /// `startInteractionPerfettoSpan` (`:885-913`).
    pub fn start_interaction_span(
        &mut self,
        user_prompt: Option<&str>,
        agent: &AgentInfo,
        now_ms: i64,
    ) -> String {
        if !self.enabled {
            return String::new();
        }
        let span_id = self.generate_span_id();
        let start_time = self.timestamp(now_ms);
        let args = trace_args(vec![(
            "user_prompt_length",
            user_prompt.map(|p| Value::from(js_length(p) as i64)),
        )]);
        self.pending_spans.insert(
            span_id.clone(),
            PendingSpan {
                name: "Interaction".into(),
                category: "interaction".into(),
                start_time,
                process_id: agent.process_id,
                thread_id: agent.thread_id,
                args: args.clone(),
            },
        );
        self.push_event(
            TraceEvent::new(
                "Interaction",
                "interaction",
                TraceEventPhase::Begin,
                start_time,
                agent.process_id,
                agent.thread_id,
            )
            .with_args(args),
        );
        span_id
    }

    /// `endInteractionPerfettoSpan` (`:918-942`).
    pub fn end_interaction_span(&mut self, span_id: &str, now_ms: i64) -> bool {
        if !self.enabled || span_id.is_empty() {
            return false;
        }
        let Some(pending) = self.pending_spans.get(span_id).cloned() else {
            return false;
        };
        let end_time = self.timestamp(now_ms);
        let duration = end_time - pending.start_time;
        let mut args = pending.args.clone();
        args.insert("duration_ms", ms_from_micros(duration));
        self.push_event(
            TraceEvent::new(
                &pending.name,
                &pending.category,
                TraceEventPhase::End,
                end_time,
                pending.process_id,
                pending.thread_id,
            )
            .with_args(args),
        );
        self.pending_spans.remove(span_id);
        true
    }

    /// `emitPerfettoInstant` (`:840-858`).
    pub fn emit_instant(
        &mut self,
        name: &str,
        category: &str,
        args: Option<Args>,
        agent: &AgentInfo,
        now_ms: i64,
    ) {
        if !self.enabled {
            return;
        }
        let ts = self.timestamp(now_ms);
        let mut event = TraceEvent::new(
            name,
            category,
            TraceEventPhase::Instant,
            ts,
            agent.process_id,
            agent.thread_id,
        );
        // `args` is passed straight through, so `undefined` stays absent.
        event.args = args;
        self.push_event(event);
    }

    /// `emitPerfettoCounter` (`:863-880`): category is always `counter`, and the
    /// args object is the values map itself.
    pub fn emit_counter(&mut self, name: &str, values: &Args, agent: &AgentInfo, now_ms: i64) {
        if !self.enabled {
            return;
        }
        let ts = self.timestamp(now_ms);
        self.push_event(
            TraceEvent::new(
                name,
                "counter",
                TraceEventPhase::Counter,
                ts,
                agent.process_id,
                agent.thread_id,
            )
            .with_args(values.clone()),
        );
    }

    /// `evictStaleSpans` (`:187-209`).
    ///
    /// Compares against `getTimestamp()` in MICROSECONDS and converts the 30-min
    /// TTL to microseconds before the subtraction, so a caller that passes a
    /// millisecond `now` silently evicts nothing (or everything). Emits an `E`
    /// event marked `evicted: true` so the truncated span is visible in the UI.
    pub fn evict_stale_spans(&mut self, now_ms: i64) {
        let now = self.timestamp(now_ms);
        let ttl_us = SPAN_TTL_MS * 1000;
        let stale: Vec<String> = self
            .pending_spans
            .iter()
            .filter(|(_, span)| now - span.start_time > ttl_us)
            .map(|(id, _)| id.to_string())
            .collect();
        for span_id in stale {
            let Some(span) = self.pending_spans.remove(&span_id) else {
                continue;
            };
            let mut args = span.args.clone();
            args.insert("evicted", Value::Bool(true));
            args.insert("duration_ms", ms_from_micros(now - span.start_time));
            self.push_event(
                TraceEvent::new(
                    &span.name,
                    &span.category,
                    TraceEventPhase::End,
                    now,
                    span.process_id,
                    span.thread_id,
                )
                .with_args(args),
            );
        }
    }

    /// `evictOldestEvents` (`:232-247`): at the cap, splice out the oldest half
    /// and unshift a `trace_truncated` marker so the gap is visible. The marker's
    /// `ts` is the LAST dropped event's timestamp (`dropped[dropped.length-1]`),
    /// falling back to 0 when nothing was dropped.
    pub fn evict_oldest_events(&mut self) -> usize {
        if self.events.len() < MAX_EVENTS {
            return 0;
        }
        let dropped: Vec<TraceEvent> = self.events.drain(..MAX_EVENTS / 2).collect();
        let dropped_len = dropped.len();
        let marker_ts = dropped.last().map(|e| e.ts).unwrap_or(0);
        self.events.insert(
            0,
            TraceEvent::new(
                "trace_truncated",
                "__metadata",
                TraceEventPhase::Instant,
                marker_ts,
                1,
                0,
            )
            .with_args(trace_args(vec![(
                "dropped_events",
                Some(Value::from(dropped_len as i64)),
            )])),
        );
        dropped_len
    }

    /// `closeOpenSpans` (`:965-983`): force-end everything still open with
    /// `incomplete: true`, at the current timestamp. Called from the final
    /// write path only.
    pub fn close_open_spans(&mut self, now_ms: i64) {
        let end_time = self.timestamp(now_ms);
        let ids: Vec<String> = self.pending_spans.keys().map(str::to_string).collect();
        for span_id in ids {
            let Some(span) = self.pending_spans.remove(&span_id) else {
                continue;
            };
            let mut args = span.args.clone();
            args.insert("incomplete", Value::Bool(true));
            args.insert("duration_ms", ms_from_micros(end_time - span.start_time));
            self.push_event(
                TraceEvent::new(
                    &span.name,
                    &span.category,
                    TraceEventPhase::End,
                    end_time,
                    span.process_id,
                    span.thread_id,
                )
                .with_args(args),
            );
        }
    }

    /// `buildTraceDocument` (`:214-224`): `{traceEvents: [...metadata, ...events],
    /// metadata: {session_id, trace_start_time, agent_count, total_event_count}}`.
    ///
    /// Metadata events come FIRST in the array, and `total_event_count` is the
    /// combined length — both after any eviction, so a truncated trace reports
    /// the truncated count, not the lifetime count. Key order follows the two
    /// object literals exactly, because this text is the on-disk contract.
    pub fn build_trace_document(&self, session_id: &str) -> TraceDocument {
        let trace_events: Vec<TraceEvent> = self
            .metadata_events
            .iter()
            .chain(self.events.iter())
            .cloned()
            .collect();
        TraceDocument {
            trace_events,
            metadata: self.trace_metadata(session_id),
        }
    }

    /// The `metadata` object of the trace document. Split out so the
    /// no-clone renderer below emits the same values in the same order.
    fn trace_metadata(&self, session_id: &str) -> Args {
        let mut metadata = Args::new();
        metadata.insert("session_id", Value::String(session_id.to_string()));
        metadata.insert(
            "trace_start_time",
            Value::String(to_iso8601(self.start_time_ms)),
        );
        metadata.insert("agent_count", Value::from(self.total_agent_count));
        metadata.insert(
            "total_event_count",
            Value::from((self.metadata_events.len() + self.events.len()) as i64),
        );
        metadata
    }

    /// Render the document directly from `self`, without the `Vec<TraceEvent>`
    /// clone [`Self::build_trace_document`] needs. A full snapshot can hold
    /// [`MAX_EVENTS`] events (~30 MB), so cloning every one of them on each
    /// periodic tick doubles the serialization cost for no benefit: the bytes
    /// written are identical to `build_trace_document(session_id).render()`.
    fn render_trace(&self, session_id: &str) -> String {
        let mut out = String::from("{\"traceEvents\":[");
        for (index, event) in self
            .metadata_events
            .iter()
            .chain(self.events.iter())
            .enumerate()
        {
            if index > 0 {
                out.push(',');
            }
            event.write_to(&mut out);
        }
        out.push_str("],\"metadata\":");
        self.trace_metadata(session_id).write_to(&mut out);
        out.push('}');
        out
    }

    /// `periodicWrite` (`:990-1005`) — writes the FULL snapshot, does not
    /// truncate, and is skipped once `traceWritten` is set. Errors are swallowed
    /// so one transient I/O failure does not kill the session; the next tick
    /// retries with a complete snapshot.
    pub fn periodic_write(&mut self) -> std::io::Result<bool> {
        if !self.enabled || self.trace_written {
            return Ok(false);
        }
        let Some(path) = self.trace_path.clone() else {
            return Ok(false);
        };
        match write_trace_text(&path, &self.render_trace(&self.session_id)) {
            Ok(()) => Ok(true),
            // Legacy logs and continues.
            Err(error) => {
                let _ = error;
                Ok(false)
            }
        }
    }

    /// `writePerfettoTraceSync` (`:1042-1071`) — the `process.on('exit')`
    /// fallback. Closes open spans first, writes, and flips `traceWritten` only
    /// on success (a failed write leaves the flag false so another path can
    /// still try).
    pub fn write_trace_final(&mut self, now_ms: i64) -> std::io::Result<bool> {
        if !self.enabled || self.trace_written {
            return Ok(false);
        }
        let Some(path) = self.trace_path.clone() else {
            return Ok(false);
        };
        self.close_open_spans(now_ms);
        let text = self.render_trace(&self.session_id);
        match write_trace_text(&path, &text) {
            Ok(()) => {
                self.trace_written = true;
                Ok(true)
            }
            Err(error) => Err(error),
        }
    }
}

/// Create the parent directory and write the file, mirroring
/// `mkdir(dirname, {recursive:true})` + `writeFile(path, json)` at `:994-995`
/// and `:1058-1062`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn write_trace_file(path: &std::path::Path, document: &TraceDocument) -> std::io::Result<()> {
    write_trace_text(path, &document.render())
}

/// Create the parent directory and write an already-rendered trace document.
/// Shared by [`write_trace_file`] and the tracer's no-clone snapshot path.
fn write_trace_text(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, text)
}

pub(crate) use crate::timestamps::iso_millis as to_iso8601;

/// Microseconds -> milliseconds as JS computes and serializes it
/// (`duration / 1000` through `JSON.stringify`). Measured: 1500us -> `1.5`,
/// 1us -> `0.001`, 0us -> `0` (NOT `0.0`). Because `getTimestamp()` scales a
/// whole-millisecond difference by 1000, every duration in a real trace is an
/// exact multiple of 1000us and therefore renders as an integer — but the
/// eviction and close paths divide a *computed* difference, so the fractional
/// form is kept for correctness.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn ms_from_micros(micros: i64) -> Value {
    js_number(micros as f64 / 1000.0)
}

/// `Math.round(x * 100) / 100` — the 2-decimal rounding used for ITPS/OTPS and
/// (scaled by 10000) the cache-hit percentage.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn round2(x: f64) -> f64 {
    js_round(x * 100.0) / 100.0
}

/// JS `Math.round`: halves round TOWARD +Infinity, unlike Rust's
/// `f64::round`. Only the `.5` cases differ, and `itps`/`otps` land on `.5`
/// often enough to matter.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn js_round(x: f64) -> f64 {
    x.floor() + if x - x.floor() >= 0.5 { 1.0 } else { 0.0 }
}

/// Serialize a computed float the way `JSON.stringify` does. JS emits the
/// shortest round-trip form and NEVER a trailing `.0`, so `2.0` becomes `2`
/// (measured: `JSON.stringify({c: 0/1000})` is `{"c":0}`). serde_json keeps the
/// `.0`, hence the integral fast path. The 2^53 bound is where an f64 stops
/// being an exact integer; above it the float formatting is used, matching
/// JS's switch to exponent notation.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn js_number(x: f64) -> Value {
    const EXACT_INT_MAX: f64 = 9_007_199_254_740_992.0; // 2^53
    if x.is_finite() && x == x.trunc() && x.abs() <= EXACT_INT_MAX {
        Value::from(x as i64)
    } else {
        serde_json::Number::from_f64(x)
            .map(Value::Number)
            .unwrap_or(Value::Null)
    }
}

/// Inputs of `startLLMRequestPerfettoSpan` (`:425-431`).
#[derive(Debug, Clone, Default, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct LLMRequestStart {
    pub model: String,
    pub prompt_tokens: Option<u64>,
    pub message_id: Option<String>,
    pub is_speculative: Option<bool>,
    pub query_source: Option<String>,
}

/// Inputs of `endLLMRequestPerfettoSpan`'s metadata (`:469-484`).
#[derive(Debug, Clone, Default, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct LLMRequestEndTrace {
    pub ttft_ms: Option<i64>,
    pub ttlt_ms: Option<i64>,
    pub prompt_tokens: Option<i64>,
    pub output_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_creation_tokens: Option<u64>,
    pub message_id: Option<String>,
    pub success: Option<bool>,
    pub error: Option<String>,
    pub request_setup_ms: Option<i64>,
    pub attempt_start_times: Option<Vec<i64>>,
}

#[derive(Debug, Clone, Default, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ToolEnd {
    pub success: Option<bool>,
    pub error: Option<String>,
    pub result_tokens: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct UserInputEnd {
    pub decision: Option<String>,
    pub source: Option<String>,
}

// Overlap with `analytics.rs`, stated once so the next reader does not
// re-litigate it:
//
// | Concern | Owner |
// | --- | --- |
// | `isEnvTruthy` | `analytics::is_env_truthy`, re-exported here |
// | privacy level, `DISABLE_TELEMETRY`, `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC` | `analytics` |
// | `tengu_*` event names, sampling, sink killswitches, Datadog record shape | `analytics` |
// | OTLP env parsing, telemetry/beta/enhanced gates, trace files, plugin & skill event fields, redaction | THIS MODULE |
//
// Nothing in `analytics.rs` touches `OTEL_*`, Perfetto, or the plugin
// twin-column builders; nothing here builds a Datadog record or consults the
// sink killswitch. `pluginTelemetry`'s `logEvent` calls route to
// `analytics::route_event` at the call site, not through a copy.

/// A JSON object that keeps **insertion** order.
///
/// This exists because `serde_json::Map` is a `BTreeMap` unless the
/// `preserve_order` feature is on, and the root `Cargo.toml` does not enable it
/// (`serde_json = "1"`). So `Map` would serialize a trace event's keys as
/// `cat, name, ph, pid, tid, ts` — alphabetical — while legacy `JSON.stringify`
/// emits them in literal order (`perfettoTracing.ts:59-68`). The trace file is
/// an on-disk contract compared byte-for-byte, so the order is preserved here
/// rather than by changing a dependency shared with ten other modules.
///
/// `insert` replaces a key **in place**, which is also what JS does
/// (`{...a, x: 1}` keeps `x`'s original position if `a` had one) — the
/// `Object.assign`-style merge in the end-span args relies on it.
#[derive(Debug, Clone, Default, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct Args(Vec<(String, Value)>);

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl Args {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new() -> Self {
        Self(Vec::new())
    }

    pub fn insert(&mut self, key: &str, value: Value) {
        if let Some(slot) = self.0.iter_mut().find(|(k, _)| k == key) {
            slot.1 = value;
            return;
        }
        self.0.push((key.to_string(), value));
    }

    pub fn remove(&mut self, key: &str) {
        self.0.retain(|(k, _)| k != key);
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The entries in insertion order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Value)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v))
    }

    /// Append every entry of `other`, replacing existing keys in place — the JS
    /// spread `{...self, ...other}`.
    pub fn extend_spread(&mut self, other: &Args) {
        for (key, value) in other.0.iter() {
            self.insert(key.as_str(), value.clone());
        }
    }

    /// The compact JSON object form of these arguments, keys in insertion order.
    pub fn render(&self) -> String {
        let mut out = String::new();
        self.write_to(&mut out);
        out
    }

    fn write_to(&self, out: &mut String) {
        out.push('{');
        for (i, (key, value)) in self.0.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&json_string(key));
            out.push(':');
            let sanitized = redact_trace_field(key, value);
            write_scalar(out, &sanitized);
        }
        out.push('}');
    }
}

/// `JSON.stringify` for a string: `"` and `\` escaped, plus the control
/// characters JS escapes by name. serde_json escapes `/` never and uses `\u00XX`
/// for the rest, which is the same output for every value these fields hold.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Write one JSON scalar. `Value::Number` is serialized by serde_json, whose
/// float form differs from JS for integral values — those are normalized by
/// [`js_number`] at the point of construction, so no reformatting happens here.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn write_scalar(out: &mut String, value: &Value) {
    use std::fmt::Write as _;

    match value {
        Value::String(s) => out.push_str(&json_string(s)),
        // serde_json's `Display` is its compact form, so writing it directly
        // avoids a temporary `String` per number/boolean.
        Value::Bool(_) | Value::Number(_) => {
            let _ = write!(out, "{value}");
        }
        // `null` is a real JSON value here: `JSON.stringify([undefined])` is
        // `[null]`, and the trace format has no optional array element.
        Value::Null => out.push_str("null"),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_scalar(out, item);
            }
            out.push(']');
        }
        other => {
            // Only `Value::Object` reaches here. serde_json's compact form is
            // alphabetical because `Map` is a BTreeMap unless `preserve_order`
            // is on; no trace field this module emits carries a nested
            // `Value::Object` (every args object is an ordered [`Args`]), so
            // the ordering difference is unreachable in practice.
            out.push_str(&other.to_string());
        }
    }
}

/// A `String`-keyed map that preserves **insertion order**.
///
/// Legacy uses JS `Map` for `pendingSpans` and `activeSpans`, whose iteration
/// order is insertion order — and `closeOpenSpans` / `evictStaleSpans` iterate
/// them while *appending events*, so the order lands in the trace file. A Rust
/// `HashMap` would make those bytes nondeterministic run to run, which is
/// exactly the class of bug the parity gate cannot catch by re-running.
///
/// Replacing an existing key keeps its original position, matching `Map.set`.
#[derive(Debug, Clone)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct IdMap<V> {
    entries: Vec<(String, V)>,
}

impl<V: Clone> Default for IdMap<V> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
        }
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl<V: Clone> IdMap<V> {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, key: &str) -> Option<&V> {
        self.entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    pub fn insert(&mut self, key: impl Into<String>, value: V) -> Option<V> {
        let key: String = key.into();
        if let Some(slot) = self.entries.iter_mut().find(|(k, _)| *k == key) {
            return Some(std::mem::replace(&mut slot.1, value));
        }
        self.entries.push((key, value));
        None
    }

    pub fn remove(&mut self, key: &str) -> Option<V> {
        let index = self.entries.iter().position(|(k, _)| k == key)?;
        Some(self.entries.remove(index).1)
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|(k, _)| k.as_str())
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &V)> {
        self.entries.iter().map(|(k, v)| (k.as_str(), v))
    }
}

/// The trace document, assembled as ordered key/value pairs so the byte output
/// matches `jsonStringify` of the legacy object literal.
#[derive(Debug, Clone)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct TraceDocument {
    pub trace_events: Vec<TraceEvent>,
    pub metadata: Args,
}

impl TraceDocument {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn render(&self) -> String {
        let mut out = String::from("{\"traceEvents\":[");
        for (i, event) in self.trace_events.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            event.write_to(&mut out);
        }
        out.push_str("],\"metadata\":");
        self.metadata.write_to(&mut out);
        out.push('}');
        out
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------




























































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































 
