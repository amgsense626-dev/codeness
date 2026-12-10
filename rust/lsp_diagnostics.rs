//! Rust port of the LSP diagnostic pipeline from `src/services/lsp/`.
//!
//! This module covers the offline-testable, zero-owner `lsp` subsystem slice:
//! the `Diagnostic`/`DiagnosticFile` shape (`src/services/diagnosticTracking.ts`),
//! the whole pending/cross-turn diagnostic registry
//! (`src/services/lsp/LSPDiagnosticRegistry.ts`): the dedup key, batch +
//! cross-turn deduplication, severity-ordered volume limiting (max 10/file, 30
//! total), and the LRU delivered-tracking with insertion-order server-name
//! joining; and all of `src/services/lsp/passiveFeedback.ts` except the
//! transport: `mapLSPSeverity`, `formatDiagnosticsForAttachment`, the handler
//! registration decision ([`register_notification_handlers`]), and the
//! `textDocument/publishDiagnostics` trigger with its consecutive-failure streak
//! ([`PassiveDiagnosticsHandler`] over [`DiagnosticFailureSlot`]).
//!
//! # What is deliberately NOT here
//!
//! - Process/JSON-RPC transport (`LSPClient.ts`, `LSPServerInstance.ts`,
//!   `LSPServerManager.ts`, `manager.ts`, `config.ts`) lives in
//!   `tools/lsp_tool.rs`, not here: the registry below is the consumer of
//!   `publishDiagnostics` pushes that client feeds through
//!   [`format_diagnostics_for_attachment`]. Plugin config discovery is ported in
//!   `plugins.rs`. Keeping the pieces apart is what lets this module stay a
//!   pure, offline-testable state machine.
//! - `fileURLToPath` is not re-derived here. `format_diagnostics_for_attachment`
//!   takes the resolved path as a closure (`resolve_uri`) so this module stays
//!   platform-neutral; the Windows-measured conversion and its fallback are
//!   [`crate::tools::lsp_tool::resolve_diagnostic_uri`].
//!
//! # Parity note: dead branches not ported
//!
//! `LSPDiagnosticRegistry.ts` wraps `createDiagnosticKey` in per-diagnostic
//! `try/catch` because `jsonStringify` *could* throw. The real inputs —
//! `Diagnostic` values built by `formatDiagnosticsForAttachment` — are always
//! acyclic, plain data, so the key is total here and the catch path is
//! unreachable; it is omitted rather than faked. Likewise `PendingLSPDiagnostic`
//! carries a `timestamp` (`Date.now()`) and an `attachmentSent` flag; the
//! timestamp is recorded but no branch reads it (matching legacy), and
//! `attachmentSent` is folded into the "deliver-then-delete" transition below.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::Value;

/// Maximum diagnostics delivered per file in one batch (`MAX_DIAGNOSTICS_PER_FILE`).
pub const MAX_DIAGNOSTICS_PER_FILE: usize = 10;
/// Maximum diagnostics delivered across all files in one batch (`MAX_TOTAL_DIAGNOSTICS`).
pub const MAX_TOTAL_DIAGNOSTICS: usize = 30;
/// Cap on files tracked for cross-turn deduplication (`MAX_DELIVERED_FILES`).
pub const MAX_DELIVERED_FILES: usize = 500;

/// `MAX_DIAGNOSTICS_SUMMARY_CHARS` (`diagnosticTracking.ts:12`) — the cap on the
/// rendered summary, measured in **JS `String.prototype.length`, i.e. UTF-16
/// code units**, not chars and not bytes.
pub const MAX_DIAGNOSTICS_SUMMARY_CHARS: usize = 4000;

/// `truncationMarker` (`diagnosticTracking.ts:353`), verbatim: one U+2026
/// HORIZONTAL ELLIPSIS followed by `[truncated]`. 12 UTF-16 units.
pub const DIAGNOSTICS_TRUNCATION_MARKER: &str = "\u{2026}[truncated]";

/// Claude diagnostic severity, mirroring the union in `diagnosticTracking.ts`.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash, serde::Serialize, serde::Deserialize)]
pub enum Severity {
    Error,
    Warning,
    Info,
    Hint,
}

impl Severity {
    /// The string the legacy code uses for this severity.
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Error => "Error",
            Severity::Warning => "Warning",
            Severity::Info => "Info",
            Severity::Hint => "Hint",
        }
    }

    /// `mapLSPSeverity` (`passiveFeedback.ts`): 1→Error, 2→Warning, 3→Info,
    /// 4→Hint, anything else (incl. `None`)→Error.
    pub fn from_lsp(lsp_severity: Option<i64>) -> Self {
        match lsp_severity {
            Some(1) => Severity::Error,
            Some(2) => Severity::Warning,
            Some(3) => Severity::Info,
            Some(4) => Severity::Hint,
            _ => Severity::Error,
        }
    }

    /// Sort rank from `severityToNumber` (`LSPDiagnosticRegistry.ts`):
    /// Error=1 < Warning=2 < Info=3 < Hint=4. That helper's `default` (unmapped
    /// string) returns 4, but every `Diagnostic.severity` is one of the four, so
    /// the default branch is unreachable from real data.
    fn sort_rank(self) -> i64 {
        match self {
            Severity::Error => 1,
            Severity::Warning => 2,
            Severity::Info => 3,
            Severity::Hint => 4,
        }
    }
}

/// A zero-based document position, mirroring LSP `Position`.
#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub struct Position {
    pub line: i64,
    pub character: i64,
}

/// A `[start, end)` range, mirroring LSP `Range`.
#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub struct Range {
    pub start: Position,
    pub end: Position,
}

/// A single diagnostic, mirroring the `Diagnostic` interface. `severity` is
/// required (as in the interface) because `formatDiagnosticsForAttachment`
/// always fills it.
///
/// Serde shape is legacy's `Diagnostic` as `JSON.stringify` writes it: the four
/// required keys plus the two optional ones, which JS drops when they are
/// `undefined` — hence `skip_serializing_if`. `severity` serializes as the
/// capitalised variant name, which is exactly the `'Error' | 'Warning' | 'Info' |
/// 'Hint'` union `getSeveritySymbol` keys on.
#[derive(Clone, PartialEq, Debug, serde::Serialize, serde::Deserialize)]
pub struct Diagnostic {
    pub message: String,
    pub severity: Severity,
    pub range: Range,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

/// A file plus its diagnostics, mirroring `DiagnosticFile`.
#[derive(Clone, PartialEq, Debug, serde::Serialize, serde::Deserialize)]
pub struct DiagnosticFile {
    pub uri: String,
    pub diagnostics: Vec<Diagnostic>,
}

// ---------------------------------------------------------------------------
// `DiagnosticTrackingService.formatDiagnosticsSummary` — diagnosticTracking.ts:352-379
// ---------------------------------------------------------------------------

/// `getSeveritySymbol` (`diagnosticTracking.ts:386-396`): the `figures` glyph for
/// a severity.
///
/// **The symbols are unconditional main-variant.** `figures` chooses between
/// `mainSymbols` and `fallbackSymbols` via `is-unicode-supported`, and four of
/// these five are in its *special* block, so on a terminal that predicate rejects
/// legacy renders `×`, `‼`, `i`, `✶` instead (`●` is in `common` and is identical
/// either way). This port does not switch on it, for two reasons:
///
/// 1. `rust/output_styles.rs` is the only place that predicate is ported
///    (`unicode_supported`, `:142-159`) and it is private to that module. This
///    lane's write set does not include it, and a second copy is exactly what the
///    handoff forbids.
/// 2. The convention this port already set is unconditional main glyphs:
///    `rust/commands.rs:7247-7249` spells `SANDBOX_ICON_TICK` as `\u{2714}` — the
///    main `✔`, not the fallback `√` — and cites the same `figures` package.
///
/// The cost is bounded and stated: on a non-Unicode Windows console the model sees
/// the main glyph where legacy would have sent the fallback. The text this feeds
/// is a prompt fragment for the model, not console output, so terminal glyph
/// support is not what it has to satisfy.
pub fn severity_symbol(severity: Severity) -> &'static str {
    match severity {
        // `figures.cross` — U+2718.
        Severity::Error => "\u{2718}",
        // `figures.warning` — U+26A0 (no variation selector; `figures` ships the
        // bare code point and the probe measured exactly one char).
        Severity::Warning => "\u{26a0}",
        // `figures.info` — U+2139.
        Severity::Info => "\u{2139}",
        // `figures.star` — U+2605.
        Severity::Hint => "\u{2605}",
    }
    // `getSeveritySymbol`'s `|| figures.bullet` fallback (`●`, U+25CF) is
    // unreachable here and is deliberately not modelled: legacy keys the lookup
    // on the severity STRING, so an unrecognised string falls through to the
    // bullet. [`Severity`] is a four-variant enum, so no value can miss the
    // table. A `_ => "●"` arm would be dead code pretending to be a port.
}

/// `file.uri.split('/').pop() || file.uri` (`diagnosticTracking.ts:355`).
///
/// JS truthiness of the popped segment is the second half: a URI ending in `/`
/// (or a bare `/`) pops an empty string, which is falsy, so legacy falls back to
/// the WHOLE uri as the display name. Measured, not assumed: the probe rendered
/// `"a/b/:\n  ℹ [Line 1:1] x"` for `uri: 'a/b/'`. `str::rsplit('/').next()`
/// always yields at least one item, matching `split`'s trailing-empty-segment
/// behaviour.
fn diagnostic_display_name(uri: &str) -> &str {
    let last = uri.rsplit('/').next().unwrap_or(uri);
    if last.is_empty() { uri } else { last }
}

/// The longest prefix of `text` that is at most `max_units` UTF-16 code units.
///
/// `String.prototype.slice` counts and cuts UTF-16 code units, so a cut can land
/// between the halves of a surrogate pair and leave JS holding a lone surrogate
/// (the probe confirmed exactly one such case for an emoji message). Rust's
/// `String` cannot represent that, so this walks char boundaries and stops
/// *before* a character that would overshoot. The only divergence is therefore
/// that pathological split, where the port is one char shorter instead of
/// emitting invalid UTF-8.
fn utf16_prefix(text: &str, max_units: usize) -> &str {
    let mut units = 0usize;
    for (offset, character) in text.char_indices() {
        let width = character.len_utf16();
        if units + width > max_units {
            return &text[..offset];
        }
        units += width;
    }
    text
}

/// `DiagnosticTrackingService.formatDiagnosticsSummary`
/// (`src/services/diagnosticTracking.ts:352-379`).
///
/// Per file: `filename:` then one line per diagnostic, the file block joining
/// with `\n`. Per diagnostic:
/// `  {symbol} [Line {start.line+1}:{start.character+1}] {message}[ {code}][ ({source})]`
/// — `code` and `source` are emitted only when **truthy**, so an empty string is
/// omitted while the string `"0"` is not. Files join with `\n\n`.
///
/// Truncation is the part a straightforward port gets wrong. Legacy tests
/// `result.length` — UTF-16 units — against the cap and then returns
/// `result.slice(0, CAP - marker.length) + marker`, so the total is **exactly**
/// 4000 units whenever truncation fires, not 4000 + the marker. Measured at the
/// boundary: a single message of 3979 `m`s renders exactly 4000 units with no
/// marker; 3980 `m`s renders 4000 units ending in `…[truncated]`.
///
/// An empty `files` list renders `""` (legacy's `[].join`).
pub fn format_diagnostics_summary(files: &[DiagnosticFile]) -> String {
    let rendered = files
        .iter()
        .map(|file| {
            let diagnostics = file
                .diagnostics
                .iter()
                .map(|diagnostic| {
                    let symbol = severity_symbol(diagnostic.severity);
                    let line = diagnostic.range.start.line + 1;
                    let character = diagnostic.range.start.character + 1;
                    let mut line_text = format!(
                        "  {symbol} [Line {line}:{character}] {}",
                        diagnostic.message
                    );
                    // `d.code ?` / `d.source ?` — JS truthiness, so `Some("")` is
                    // omitted just like `None`.
                    if let Some(code) = diagnostic.code.as_deref()
                        && !code.is_empty()
                    {
                        line_text.push_str(&format!(" [{code}]"));
                    }
                    if let Some(source) = diagnostic.source.as_deref()
                        && !source.is_empty()
                    {
                        line_text.push_str(&format!(" ({source})"));
                    }
                    line_text
                })
                .collect::<Vec<_>>()
                .join("\n");
            format!("{}:\n{diagnostics}", diagnostic_display_name(&file.uri))
        })
        .collect::<Vec<_>>()
        .join("\n\n");

    // JS `String.length` is UTF-16 code units, not bytes and not chars.
    if rendered.encode_utf16().count() > MAX_DIAGNOSTICS_SUMMARY_CHARS {
        let budget =
            MAX_DIAGNOSTICS_SUMMARY_CHARS - DIAGNOSTICS_TRUNCATION_MARKER.encode_utf16().count();
        let mut truncated = utf16_prefix(&rendered, budget).to_owned();
        truncated.push_str(DIAGNOSTICS_TRUNCATION_MARKER);
        return truncated;
    }
    rendered
}

/// Serialize a string exactly as `JSON.stringify` would for this field
/// (delegates to `serde_json`'s `Value::String` escaping).
fn json_str(s: &str) -> String {
    serde_json::Value::String(s.to_string()).to_string()
}

/// `range` → its `JSON.stringify` form, preserving the field order
/// `{start:{line,character},end:{line,character}}`. (Bare `serde_json` map
/// serialization would sort the keys; `JSON.stringify` keeps insertion order, so
/// this builds the string by hand for byte parity.)
fn range_json(r: Range) -> String {
    format!(
        "{{\"start\":{{\"line\":{},\"character\":{}}},\"end\":{{\"line\":{},\"character\":{}}}}}",
        r.start.line, r.start.character, r.end.line, r.end.character
    )
}

/// `createDiagnosticKey` (`LSPDiagnosticRegistry.ts`): the `JSON.stringify` of
/// `{message, severity, range, source: source || null, code: code || null}`. The
/// `|| null` collapses empty-string / missing `source`/`code` to `null`; because
/// `severity` is always present on a `Diagnostic` (see note above), that key is
/// always emitted — the legacy "omit undefined severity" case cannot occur via
/// real callers.
///
/// The result is byte-identical to `jsonStringify(diag)` for the same input, so
/// the same diagnostic always yields the same key and two distinct diagnostics
/// yield distinct keys.
pub fn create_diagnostic_key(diag: &Diagnostic) -> String {
    let source = match diag.source.as_deref() {
        Some(s) if !s.is_empty() => json_str(s),
        _ => "null".to_string(),
    };
    let code = match diag.code.as_deref() {
        Some(s) if !s.is_empty() => json_str(s),
        _ => "null".to_string(),
    };
    format!(
        "{{\"message\":{},\"severity\":\"{}\",\"range\":{},\"source\":{},\"code\":{}}}",
        json_str(&diag.message),
        diag.severity.as_str(),
        range_json(diag.range),
        source,
        code
    )
}

/// A raw `textDocument/publishDiagnostics` diagnostic, before the LSP→Claude
/// severity/code mapping. Field types mirror the JS handler's inline param
/// shape (`severity` and `code` are `unknown`/optional, `code` numeric-or-text).
#[derive(Clone, PartialEq, Debug)]
pub struct RawDiagnostic {
    pub message: String,
    /// Numeric LSP severity (`1..4`), `None` if absent — `mapLSPSeverity` then
    /// defaults to `Error`.
    pub severity: Option<i64>,
    pub range: Range,
    pub source: Option<String>,
    /// LSP `code` is `string | number | undefined`. `None` here means
    /// "undefined or null" — `format_diagnostics_for_attachment` maps that to a
    /// missing code; `Some` is rendered with `String(code)` semantics.
    pub code: Option<RawCode>,
}

/// The LSP `code` value, kept as number-or-string to reproduce `String()` and
/// the `!== undefined && !== null` presence check before it.
#[derive(Clone, Debug, PartialEq)]
pub enum RawCode {
    Num(i64),
    Text(String),
}

impl RawCode {
    /// `String(diag.code)` as the spec applies it after the presence guard.
    fn to_display_string(&self) -> String {
        match self {
            RawCode::Num(n) => n.to_string(),
            RawCode::Text(s) => s.clone(),
        }
    }
}

/// Params of a `textDocument/publishDiagnostics` notification. `uri` is the
/// unresolved LSP URI.
#[derive(Clone, PartialEq, Debug)]
pub struct PublishDiagnosticsParams {
    pub uri: String,
    pub diagnostics: Vec<RawDiagnostic>,
}

/// A single delivered result — mirrors the one-element array legacy returns from
/// `checkForLSPDiagnostics` (or the empty array when nothing is delivered).
#[derive(Clone, PartialEq, Debug)]
pub struct DeliveryResult {
    pub server_name: String,
    pub files: Vec<DiagnosticFile>,
}

/// `formatDiagnosticsForAttachment` (`passiveFeedback.ts`). Maps each raw LSP
/// diagnostic into the Claude shape: severity via [`Severity::from_lsp`], range
/// copied verbatim, `source` passed through, and `code` stringified only when
/// present.
///
/// `resolve_uri` supplies the URI→path step: legacy calls `fileURLToPath` when
/// the URI starts with `file://` and falls back to the raw URI on any throw
/// (graceful, since servers may send malformed URIs). That conversion is
/// platform-specific and not verifiable for every OS here, so it is injected.
/// The `uri` in the result is whatever `resolve_uri` returns for the input URI.
pub fn format_diagnostics_for_attachment<F>(
    params: &PublishDiagnosticsParams,
    resolve_uri: F,
) -> Vec<DiagnosticFile>
where
    F: FnOnce(&str) -> String,
{
    let uri = resolve_uri(&params.uri);
    let diagnostics = params
        .diagnostics
        .iter()
        .map(|diag| Diagnostic {
            message: diag.message.clone(),
            severity: Severity::from_lsp(diag.severity),
            range: diag.range,
            source: diag.source.clone(),
            code: diag.code.as_ref().map(|c| c.to_display_string()),
        })
        .collect();
    vec![DiagnosticFile { uri, diagnostics }]
}

/// One stored pending registration (`PendingLSPDiagnostic`). `attachment_sent`
/// from the spec is folded into the deliver-then-delete transition in
/// [`LspDiagnosticRegistry::check_for_diagnostics`], so it is not kept as a field.
struct Pending {
    server_name: String,
    files: Vec<DiagnosticFile>,
    /// Legacy stores `Date.now()` here and no branch reads it. Kept for
    /// parity/debuggability; the workspace treats warnings as noise, not gates.
    #[allow(dead_code)]
    timestamp_ms: u64,
}

/// Bounded set of "already delivered" diagnostic keys per file URI, refreshed on
/// read/write and evicting the least-recently-used URI once it exceeds `max`
/// files. Mirrors the `LRUCache<string, Set<string>>({ max })` used by the spec.
struct DeliveredLru {
    map: HashMap<String, (u64, HashSet<String>)>,
    clock: u64,
    max: usize,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl DeliveredLru {
    fn new(max: usize) -> Self {
        DeliveredLru {
            map: HashMap::new(),
            clock: 0,
            max,
        }
    }

    fn touch(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    /// Read membership for `key` under `uri`. Mirrors the spec's `get(uri)`
    /// only (never `has`-without-`get`): touching recency on a hit.
    fn contains(&mut self, uri: &str, key: &str) -> bool {
        let stamp = self.touch();
        match self.map.get_mut(uri) {
            Some((entry_stamp, set)) => {
                *entry_stamp = stamp;
                set.contains(key)
            }
            None => false,
        }
    }

    /// Ensure the URI entry exists (`set(uri, new Set())` when absent) and add a
    /// key, evicting the LRU URI if the file count exceeds `max`.
    fn add(&mut self, uri: &str, key: String) {
        if !self.map.contains_key(uri) {
            self.evict_if_full();
            let stamp = self.touch();
            self.map.insert(uri.to_string(), (stamp, HashSet::new()));
        }
        let stamp = self.touch();
        let entry = self.map.get_mut(uri).expect("entry just ensured");
        entry.0 = stamp;
        entry.1.insert(key);
    }

    fn evict_if_full(&mut self) {
        if self.map.len() < self.max {
            return;
        }
        // Evict the single least-recently-used entry. `max` is small (500) and
        // this runs only at capacity, so a linear scan is fine.
        let lru = self
            .map
            .iter()
            .min_by_key(|(_, (stamp, _))| *stamp)
            .map(|(uri, _)| uri.clone());
        if let Some(uri) = lru {
            self.map.remove(&uri);
        }
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn remove(&mut self, uri: &str) -> bool {
        self.map.remove(uri).is_some()
    }

    fn clear(&mut self) {
        self.map.clear();
    }
}

/// The pending/cross-turn diagnostic registry. All methods take `&mut self`,
/// replacing the module-global `Map` + `LRUCache` the spec uses (there is no
/// shared global state in Rust — the owner holds one instance).
pub struct LspDiagnosticRegistry {
    /// Insertion-ordered pending registrations; the `u64` id is an opaque
    /// uniqueness token (legacy uses `randomUUID`; the id's only role here is to
    /// key the map and it never leaks, so a monotonic counter is equivalent).
    pending: Vec<(u64, Pending)>,
    next_id: u64,
    delivered: DeliveredLru,
    clock: fn() -> u64,
}

impl Default for LspDiagnosticRegistry {
    fn default() -> Self {
        LspDiagnosticRegistry::new()
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl LspDiagnosticRegistry {
    /// Registry with the production limits (`MAX_DELIVERED_FILES` LRU cap) and a
    /// real wall-clock timestamp source.
    pub fn new() -> Self {
        LspDiagnosticRegistry {
            pending: Vec::new(),
            next_id: 0,
            delivered: DeliveredLru::new(MAX_DELIVERED_FILES),
            clock: || {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0)
            },
        }
    }

    






     

    /// `registerPendingLSPDiagnostic({ serverName, files })`.
    pub fn register_pending(&mut self, server_name: &str, files: Vec<DiagnosticFile>) {
        let id = self.next_id;
        self.next_id += 1;
        self.pending.push((
            id,
            Pending {
                server_name: server_name.to_string(),
                files,
                timestamp_ms: (self.clock)(),
            },
        ));
    }

    /// `getPendingLSPDiagnosticCount()`.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// `clearAllLSPDiagnostics()` — clears pending only, leaves cross-turn
    /// delivered tracking intact.
    pub fn clear_all_pending(&mut self) {
        self.pending.clear();
    }

    /// `resetAllLSPDiagnosticState()` — clears pending *and* delivered.
    pub fn reset_all_state(&mut self) {
        self.pending.clear();
        self.delivered.clear();
    }

    /// `clearDeliveredDiagnosticsForFile(fileUri)` — so a re-edited file's
    /// diagnostics can be delivered again even if they match earlier ones.
    pub fn clear_delivered_for_file(&mut self, file_uri: &str) -> bool {
        self.delivered.remove(file_uri)
    }

    /// `checkForLSPDiagnostics()`. Collects all unsent pending files (in
    /// insertion order), deduplicates within-batch and against the cross-turn
    /// delivered set, applies severity-ordered volume limiting, records the
    /// survivors as delivered, removes them from pending, and returns a
    /// single-element result joining the distinct server names — or the empty
    /// vector when there is nothing to deliver.
    pub fn check_for_diagnostics(&mut self) -> Vec<DeliveryResult> {
        // Collect every unsent pending entry. In this port all entries in
        // `pending` are, by construction, not yet sent (`attachment_sent` was
        // folded into a deliver-then-delete transition), so a non-empty batch
        // always drains the whole map — matching the spec, which marks every
        // collected entry sent and then deletes all sent entries.
        let mut all_files: Vec<DiagnosticFile> = Vec::new();
        let mut server_names: Vec<String> = Vec::new();
        for (_id, p) in self.pending.iter() {
            all_files.extend(p.files.iter().cloned());
            if !server_names.contains(&p.server_name) {
                server_names.push(p.server_name.clone());
            }
        }

        if all_files.is_empty() {
            // Spec returns [] here WITHOUT deleting pending (entries may exist
            // with zero files). Preserved faithfully.
            return Vec::new();
        }

        let mut deduped = self.dedup_diagnostic_files(&all_files);

        // Drain the delivered entries from pending (all of them, per the note
        // above), so the next call starts fresh.
        self.pending.clear();

        // Volume limiting: sort each file's diagnostics by severity (stable, as
        // V8's Array#sort is), then cap per file and across the batch in order.
        let mut total = 0usize;
        let mut truncated = 0usize;
        for file in deduped.iter_mut() {
            file.diagnostics.sort_by_key(|d| d.severity.sort_rank()); // stable: preserves relative order of equal ranks
            if file.diagnostics.len() > MAX_DIAGNOSTICS_PER_FILE {
                truncated += file.diagnostics.len() - MAX_DIAGNOSTICS_PER_FILE;
                file.diagnostics.truncate(MAX_DIAGNOSTICS_PER_FILE);
            }
            let remaining = MAX_TOTAL_DIAGNOSTICS.saturating_sub(total);
            if file.diagnostics.len() > remaining {
                truncated += file.diagnostics.len() - remaining;
                file.diagnostics.truncate(remaining);
            }
            total += file.diagnostics.len();
        }
        deduped.retain(|f| !f.diagnostics.is_empty());
        let _ = truncated; // legacy only logs this count

        // Record survivors as delivered (cross-turn dedup), over the *limited*
        // set: diagnostics truncated away are not recorded, so they may be
        // offered again next turn.
        for file in deduped.iter() {
            let keys: Vec<String> = file.diagnostics.iter().map(create_diagnostic_key).collect();
            for k in keys {
                self.delivered.add(&file.uri, k);
            }
        }

        let final_count: usize = deduped.iter().map(|f| f.diagnostics.len()).sum();
        if final_count == 0 {
            return Vec::new();
        }

        vec![DeliveryResult {
            server_name: server_names.join(", "),
            files: deduped,
        }]
    }

    /// `deduplicateDiagnosticFiles`. Groups by URI preserving first-seen URI
    /// order; within a URI, drops any diagnostic already seen in this batch OR
    /// already delivered in a previous turn; drops files left empty.
    fn dedup_diagnostic_files(&mut self, all_files: &[DiagnosticFile]) -> Vec<DiagnosticFile> {
        let mut order: Vec<String> = Vec::new();
        let mut result_map: HashMap<String, DiagnosticFile> = HashMap::new();
        let mut seen: HashMap<String, HashSet<String>> = HashMap::new();

        for file in all_files {
            if !result_map.contains_key(&file.uri) {
                order.push(file.uri.clone());
                result_map.insert(
                    file.uri.clone(),
                    DiagnosticFile {
                        uri: file.uri.clone(),
                        diagnostics: Vec::new(),
                    },
                );
                seen.insert(file.uri.clone(), HashSet::new());
            }
            let seen_here = seen.get_mut(&file.uri).expect("seen initialized above");
            let dest = result_map
                .get_mut(&file.uri)
                .expect("result initialized above");
            for diag in &file.diagnostics {
                let key = create_diagnostic_key(diag);
                if seen_here.contains(&key) {
                    continue;
                }
                if self.delivered.contains(&file.uri, &key) {
                    continue;
                }
                seen_here.insert(key);
                dest.diagnostics.push(diag.clone());
            }
        }

        order
            .into_iter()
            .filter_map(|uri| result_map.remove(&uri))
            .filter(|f| !f.diagnostics.is_empty())
            .collect()
    }
}

// ---------------------------------------------------------------------------
// `passiveFeedback.ts` — registration layer and notification trigger
// ---------------------------------------------------------------------------
//
// `format_diagnostics_for_attachment` and `mapLSPSeverity` sit above with the
// registry because they are pure shape mapping. What follows is the other half
// of `passiveFeedback.ts`: which servers get a diagnostics handler at all, and
// what one `textDocument/publishDiagnostics` push does to the registry and to
// that server's consecutive-failure counter.
//
// Deliberately NOT here (external, or owned by another module):
//
// * `manager.getAllServers()` and `serverInstance.onNotification(...)` — the
//   manager's server table and the transport. [`register_notification_handlers`]
//   takes the single fact the legacy loop branches on as a
//   [`NotificationCapability`] descriptor, so the decision, its per-server error
//   strings and its aggregate log line are testable without a live LSP server.
//   The wiring lives in `tools/lsp_tool.rs`: `LspServerPool::new` runs the pass
//   once the server table is final, `LspServerPool::set_diagnostics_sink`
//   reruns it when a registry appears later, and each started client hands
//   pushes to its [`PassiveDiagnosticsHandler`] (`LspClient::accept_diagnostics`).
// * `logError` / `logForDebugging` — the port returns the exact strings legacy
//   writes ([`HandlerRegistration::aggregate_error`],
//   [`HandlerRegistration::summary`], [`NotificationOutcome::Failed`]'s
//   `warning`, [`NotificationOutcome::registered_log_line`]) and leaves
//   emitting them to the caller.

/// Failures in a row before the handler warns (`passiveFeedback.ts:240`,
/// `failures.count >= 3`).
pub const DIAGNOSTIC_FAILURE_WARNING_THRESHOLD: u32 = 3;

/// `'Server instance is null/undefined'` — the `!serverInstance` arm of the
/// error ternary (`passiveFeedback.ts:146-147`).
pub const REGISTRATION_ERROR_MISSING_INSTANCE: &str = "Server instance is null/undefined";

/// `'Server instance has no onNotification method'` — the other arm of the same
/// ternary (`passiveFeedback.ts:146-148`).
pub const REGISTRATION_ERROR_NO_ON_NOTIFICATION: &str =
    "Server instance has no onNotification method";

/// One failed registration, mirroring
/// `HandlerRegistrationResult['registrationErrors'][number]`.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RegistrationError {
    pub server_name: String,
    pub error: String,
}

/// `HandlerRegistrationResult` minus `diagnosticFailures`.
///
/// The failure map is not a field here either: each server's streak is one
/// shared [`DiagnosticFailureSlot`] owned by its `LspServerInstance` in
/// `tools/lsp_tool.rs` and injected into every [`PassiveDiagnosticsHandler`] for
/// that server, so the count is already reachable from the instance and does not
/// need to be threaded back out of this result. Legacy's only caller of
/// `registerLSPNotificationHandlers` ignores the return value entirely
/// (`manager.ts:190`) — it exists for monitoring and tests there too.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct HandlerRegistration {
    /// `totalServers` — every configured server, registered or not.
    pub total_servers: usize,
    /// `successCount` — servers that got a handler.
    pub success_count: usize,
    /// `registrationErrors` — in server order, as legacy pushes them.
    pub registration_errors: Vec<RegistrationError>,
}

impl HandlerRegistration {
    /// `registrationErrors.map(e => \`${e.serverName} (${e.error})\`).join(', ')`.
    pub fn failed_servers(&self) -> String {
        self.registration_errors
            .iter()
            .map(|failure| format!("{} ({})", failure.server_name, failure.error))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The `logError` legacy raises for a partial registration
    /// (`passiveFeedback.ts:305-309`) — `None` when every server registered.
    pub fn aggregate_error(&self) -> Option<String> {
        if self.registration_errors.is_empty() {
            return None;
        }
        Some(format!(
            "Failed to register diagnostics for {} LSP server(s): {}",
            self.registration_errors.len(),
            self.failed_servers()
        ))
    }

    /// The `logForDebugging` line for this pass (`passiveFeedback.ts:310-319`).
    /// The two branches are not interchangeable: a partial registration names
    /// the failed servers and says their diagnostics will not be delivered.
    pub fn summary(&self) -> String {
        if self.registration_errors.is_empty() {
            format!(
                "LSP notification handlers registered successfully for all {} server(s)",
                self.total_servers
            )
        } else {
            format!(
                "LSP notification handler registration: {}/{} succeeded. Failed servers: {}. \
                 Diagnostics from failed servers will not be delivered.",
                self.success_count,
                self.total_servers,
                self.failed_servers()
            )
        }
    }
}

/// The one fact `registerLSPNotificationHandlers` branches on per server: what
/// the manager handed it, and whether that object exposes `onNotification`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NotificationCapability {
    /// `typeof serverInstance.onNotification === 'function'`.
    OnNotification,
    /// The instance exists but has no `onNotification` method.
    NoOnNotificationMethod,
    /// `!serverInstance` — the JS `null`/`undefined` entry.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    MissingInstance,
}

/// `registerLSPNotificationHandlers` (`passiveFeedback.ts:125-328`) with the
/// transport lifted out. Every server exposing `onNotification` counts as a
/// success; the other two shapes become one `registrationErrors` entry each,
/// with legacy's exact wording. A failure is per-server — the loop never
/// aborts, which is why one broken server cannot take the rest down.
pub fn register_notification_handlers(
    servers: &[(&str, NotificationCapability)],
) -> HandlerRegistration {
    let mut registration_errors = Vec::new();
    let mut success_count = 0;
    for (server_name, capability) in servers {
        match capability {
            NotificationCapability::OnNotification => success_count += 1,
            NotificationCapability::MissingInstance => {
                registration_errors.push(RegistrationError {
                    server_name: (*server_name).to_string(),
                    error: REGISTRATION_ERROR_MISSING_INSTANCE.to_string(),
                })
            }
            NotificationCapability::NoOnNotificationMethod => {
                registration_errors.push(RegistrationError {
                    server_name: (*server_name).to_string(),
                    error: REGISTRATION_ERROR_NO_ON_NOTIFICATION.to_string(),
                })
            }
        }
    }
    HandlerRegistration {
        total_servers: servers.len(),
        success_count,
        registration_errors,
    }
}

/// `diagnosticFailures: Map<string, { count, lastError }>` for ONE server —
/// consecutive failures since the last successful registration.
///
/// Legacy warns on every failure once the count reaches three, not once at the
/// third, so [`DiagnosticFailureTracker::warning_message`] keeps answering while
/// the streak continues.
#[derive(Clone, Debug, Default)]
pub struct DiagnosticFailureTracker {
    count: u32,
    last_error: String,
}

impl DiagnosticFailureTracker {
    /// Failures in the current streak (`failures.count`).
    #[allow(dead_code)] // tests inspect the streak; `is_warning` reads the field
    pub fn count(&self) -> u32 {
        self.count
    }

    /// The most recent message (`failures.lastError`); empty before any failure.
    #[allow(dead_code)] // tests inspect the streak; `warning_message` formats the field
    pub fn last_error(&self) -> &str {
        &self.last_error
    }

    /// Record one failure. The streak only grows; a failure never clears it.
    pub fn record_failure(&mut self, error: impl Into<String>) {
        self.count += 1;
        self.last_error = error.into();
    }

    /// `diagnosticFailures.delete(serverName)` on a successful registration:
    /// the streak is consecutive, so a single success clears it.
    pub fn record_success(&mut self) {
        self.count = 0;
        self.last_error.clear();
    }

    /// Whether the streak is long enough to warn.
    pub fn is_warning(&self) -> bool {
        self.count >= DIAGNOSTIC_FAILURE_WARNING_THRESHOLD
    }

    /// `passiveFeedback.ts:242-246`, verbatim. `Some` from the third
    /// consecutive failure on, and again on every later one: legacy re-runs the
    /// `count >= 3` branch per failure instead of warning once.
    pub fn warning_message(&self, server_name: &str) -> Option<String> {
        self.is_warning().then(|| {
            format!(
                "WARNING: LSP diagnostic handler for {server_name} has failed {count} times \
                 consecutively. Last error: {error}. This may indicate a problem with the LSP \
                 server or diagnostic processing. Check logs for details.",
                count = self.count,
                error = self.last_error
            )
        })
    }
}

/// One server's [`DiagnosticFailureTracker`], shared by the instance that owns
/// the server and every [`PassiveDiagnosticsHandler`] that reads a push for it.
///
/// Legacy creates the map once inside `registerLSPNotificationHandlers`
/// (`passiveFeedback.ts:136-138`) and every handler closure reads and writes
/// that one entry, so a `restart()` resumes the streak instead of starting over.
/// This port keeps the same shape as a single slot per server: `tools/lsp_tool.rs`
/// stores it on `LspServerInstance` and hands it to the client it starts, which
/// gives it to the handler — so one push updates exactly one counter.
pub type DiagnosticFailureSlot = Arc<Mutex<DiagnosticFailureTracker>>;

/// A fresh, empty streak slot: the map entry legacy creates on the first failure
/// (`diagnosticFailures.get(serverName) || { count: 0, lastError: '' }`).
pub fn new_diagnostic_failure_slot() -> DiagnosticFailureSlot {
    Arc::new(Mutex::new(DiagnosticFailureTracker::default()))
}

/// What a `publishDiagnostics` push turns into, decided before any state moves.
#[derive(Clone, PartialEq, Debug)]
pub enum PublishDisposition {
    /// Not an object, or missing `uri`/`diagnostics` — the
    /// `:169-183` guard. Dropped WITHOUT touching the failure counter.
    InvalidParams,
    /// Both keys present but not usable. Legacy throws somewhere in the handler
    /// body here (`params.uri.startsWith` or `params.diagnostics.map`), and the
    /// outer catch counts it as a consecutive failure.
    Malformed(String),
    /// Zero diagnostics — `:194-205` drops it before registration, so the
    /// counter is untouched and nothing is queued.
    Empty,
    /// `:191-213` — formatted and registered.
    Deliverable(PublishDiagnosticsParams),
}

/// Integrally numbered, as JS compares `severity` against `1..4` by value:
/// `1.0` is `1`, and `1.5` matches no case (severity defaults to `Error`).
fn integral_number(value: &Value) -> Option<i64> {
    let number = value.as_f64()?;
    (number.fract() == 0.0 && number.is_finite()).then_some(number as i64)
}

fn decode_position(side: &Value) -> Option<Position> {
    Some(Position {
        line: integral_number(side.get("line")?)?,
        character: integral_number(side.get("character")?)?,
    })
}

/// The `in`-guard plus the LSP→Claude shape mapping, with legacy's failure
/// points preserved as [`PublishDisposition::Malformed`].
///
/// `'uri' in params` is a KEY test, not a type test: a present-but-null `uri`
/// passes the guard and then fails the field mapping, which is exactly the
/// legacy split between "dropped" and "counted".
fn decode_publish_diagnostics(params: &Value) -> PublishDisposition {
    let Some(object) = params.as_object() else {
        return PublishDisposition::InvalidParams;
    };
    if !object.contains_key("uri") || !object.contains_key("diagnostics") {
        return PublishDisposition::InvalidParams;
    }
    let Some(uri) = object.get("uri").and_then(Value::as_str) else {
        // A non-string uri only survives legacy as a passthrough value; it
        // cannot be a `DiagnosticFile.uri` here, so it is a malformed push.
        return PublishDisposition::Malformed(
            "publishDiagnostics params carry a non-string uri".to_string(),
        );
    };
    let Some(items) = object.get("diagnostics").and_then(Value::as_array) else {
        return PublishDisposition::Malformed(
            "publishDiagnostics params carry a non-array diagnostics field".to_string(),
        );
    };

    let mut diagnostics = Vec::with_capacity(items.len());
    for item in items {
        let Some(range) = item.get("range") else {
            return PublishDisposition::Malformed(
                "publishDiagnostics diagnostic entry has no range".to_string(),
            );
        };
        let start = decode_position(&range["start"]);
        let end = decode_position(&range["end"]);
        let (Some(start), Some(end)) = (start, end) else {
            return PublishDisposition::Malformed(
                "publishDiagnostics diagnostic entry has a non-numeric range position".to_string(),
            );
        };
        let Some(message) = item.get("message").and_then(Value::as_str) else {
            // Legacy carries `undefined` through and renders the text
            // `undefined`; a string is the only value this shape can hold.
            return PublishDisposition::Malformed(
                "publishDiagnostics diagnostic entry has a non-string message".to_string(),
            );
        };
        diagnostics.push(RawDiagnostic {
            message: message.to_string(),
            severity: item.get("severity").and_then(integral_number),
            range: Range { start, end },
            source: item
                .get("source")
                .and_then(Value::as_str)
                .map(str::to_owned),
            code: match item.get("code") {
                Some(Value::String(text)) => Some(RawCode::Text(text.clone())),
                Some(value) => integral_number(value).map(RawCode::Num),
                None => None,
            },
        });
    }

    if diagnostics.is_empty() {
        return PublishDisposition::Empty;
    }
    PublishDisposition::Deliverable(PublishDiagnosticsParams {
        uri: uri.to_string(),
        diagnostics,
    })
}

/// What one `publishDiagnostics` push did — the observable half of the legacy
/// handler, with the log lines it would have written.
#[derive(Clone, PartialEq, Debug)]
pub enum NotificationOutcome {
    /// `:169-183` — dropped, counter untouched.
    InvalidParams,
    /// `:194-205` — dropped, counter untouched.
    SkippedEmpty,
    /// `:210-220` — queued for delivery; the server's streak resets. `files` is
    /// `diagnosticFiles.length`, the count the success line logs; `diagnostics`
    /// is the first file's diagnostic count, the one the "Received" line logs.
    Registered { files: usize, diagnostics: usize },
    /// `:249-273` — counted. `warning` is the three-strike log line, `Some`
    /// once the streak reaches [`DIAGNOSTIC_FAILURE_WARNING_THRESHOLD`].
    Failed {
        error: String,
        warning: Option<String>,
    },
}

impl NotificationOutcome {
    /// The success `logForDebugging` line for a queued batch
    /// (`passiveFeedback.ts:216`).
    ///
    /// Legacy interpolates `diagnosticFiles.length` here, not
    /// `diagnostics.length`: one push formats into one file, so the line counts
    /// FILES (`Registered 1 diagnostic file(s)`). `None` for the outcomes that
    /// log different lines.
    pub fn registered_log_line(&self, server_name: &str) -> Option<String> {
        match self {
            NotificationOutcome::Registered { files, .. } => Some(format!(
                "LSP Diagnostics: Registered {files} diagnostic file(s) from {server_name} \
                 for async delivery"
            )),
            _ => None,
        }
    }
}

/// One server's `textDocument/publishDiagnostics` handler, as a state machine
/// over the registry: `passiveFeedback.ts:161-278` without the JSON-RPC wiring.
///
/// The handler is error-isolated exactly as legacy is: a malformed push is
/// counted and dropped, never propagated, so one bad server cannot break the
/// notification loop or another server's delivery.
///
/// Its failure streak is NOT private: [`PassiveDiagnosticsHandler::new`] makes a
/// fresh [`DiagnosticFailureSlot`], and
/// [`PassiveDiagnosticsHandler::new_with_failures`] takes the slot the owning
/// `LspServerInstance` already holds, which is the production wiring. That keeps
/// legacy's single `diagnosticFailures` entry per server — one push, one counter
/// — and lets the count outlive the client that recorded it.
pub struct PassiveDiagnosticsHandler {
    server_name: String,
    /// `diagnosticFailures.get(serverName)`: the server's one streak entry,
    /// shared with the instance rather than copied per handler invocation.
    failures: DiagnosticFailureSlot,
}

impl PassiveDiagnosticsHandler {
    /// A handler with its own fresh failure streak — the shape a test or a
    /// standalone client needs. Production clients call
    /// [`PassiveDiagnosticsHandler::new_with_failures`] with the instance slot.
    pub fn new(server_name: &str) -> Self {
        Self::new_with_failures(server_name, new_diagnostic_failure_slot())
    }

    /// The handler `registerLSPNotificationHandlers` would install for
    /// `server_name`, recording into `failures`: the slot its
    /// `LspServerInstance` owns, which is what makes the streak survive a
    /// restart.
    pub fn new_with_failures(server_name: &str, failures: DiagnosticFailureSlot) -> Self {
        PassiveDiagnosticsHandler {
            server_name: server_name.to_string(),
            failures,
        }
    }

    /// The server this handler is bound to.
    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    /// Current failure streak (`diagnosticFailures.get(serverName)`), read
    /// through the shared slot so it is the same count the owning instance sees.
    #[allow(dead_code)] // tests read the streak; nothing else needs a snapshot
    pub fn failures(&self) -> DiagnosticFailureTracker {
        self.lock_failures().clone()
    }

    fn lock_failures(&self) -> MutexGuard<'_, DiagnosticFailureTracker> {
        self.failures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Handle one push. `resolve_uri` is the same injected URI→path step
    /// [`format_diagnostics_for_attachment`] takes.
    pub fn handle<F>(
        &mut self,
        params: &Value,
        registry: &mut LspDiagnosticRegistry,
        resolve_uri: F,
    ) -> NotificationOutcome
    where
        F: FnOnce(&str) -> String,
    {
        match decode_publish_diagnostics(params) {
            PublishDisposition::InvalidParams => NotificationOutcome::InvalidParams,
            PublishDisposition::Empty => NotificationOutcome::SkippedEmpty,
            PublishDisposition::Malformed(error) => {
                // Counted and read back through the ONE shared entry; the
                // warning names the current streak, as legacy re-runs the
                // `count >= 3` branch on every later failure.
                let mut failures = self.lock_failures();
                failures.record_failure(error.as_str());
                let warning = failures.warning_message(&self.server_name);
                NotificationOutcome::Failed { error, warning }
            }
            PublishDisposition::Deliverable(parsed) => {
                let files = format_diagnostics_for_attachment(&parsed, resolve_uri);
                // Legacy logs `diagnosticFiles.length` on success and the first
                // file's diagnostic count on receipt; both are read before the
                // files move into the registry.
                let file_count = files.len();
                let diagnostics = files.first().map_or(0, |file| file.diagnostics.len());
                registry.register_pending(&self.server_name, files);
                // `diagnosticFailures.delete(serverName)` on the shared slot.
                self.lock_failures().record_success();
                NotificationOutcome::Registered {
                    files: file_count,
                    diagnostics,
                }
            }
        }
    }
}































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































 
