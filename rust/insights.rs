//! `/insights` — the whole of `src/commands/insights.ts`, model calls included.
//!
//! Legacy's handler scans every transcript under `<config home>/projects`,
//! turns each one into a `SessionMeta` (`insights.ts:737-801`), reads or
//! extracts per-session facets (`:2929-2971`), aggregates them
//! (`:1145-1323`), spends eight model calls on the narrative sections
//! (`:1336-1795`), then renders and writes `usage-data/report.html`
//! (`:1947-2654`, `:3010-3014`). [`generate`] runs that same sequence through
//! the caller's provider client, and [`generate_with`] injects the model call
//! so tests can drive every step without a network.
//!
//! File discovery, statistics, aggregation and the multi-clauding detector
//! (`insights.ts:1062-1143`, rendered at `:2553-2584`) stay provider-free in
//! [`collect_for_home`]; facet parsing lives in [`insights_facets`], narrative
//! orchestration in [`insights_narrative`], and page rendering in
//! [`insights_html`]. A failed facet or narrative call is dropped exactly like
//! legacy's per-call `catch`, so the aggregate page is still written when the
//! provider fails every call — which is why the command never falls back to
//! [`report_prompt`] at runtime.
//!
//! [`report_prompt`] and [`report_text`] are retained as the provider-free
//! fallback the earlier waves shipped (and as the text renderer the unit tests
//! pin); neither has a production call site now. `report_prompt` creates the
//! `usage-data` directory legacy's `generateUsageReport` makes
//! (`insights.ts:3004-3008`) and, when no report exists, writes the
//! aggregate-only page; the direct path uses
//! [`prepare_report_dir`] the same way but **overwrites** the report like
//! legacy's `writeFile` (`:3010-3014`).
//!
//! Known divergence: legacy swallows a failed `mkdir(<config home>/usage-data)`
//! and then throws from its own `writeFile` (`insights.ts:3004-3010`). This
//! port has no writer to fail, so an unusable directory is replaced by
//! `<temp>/codeness-usage-data` and the prompt says so, instead of handing the
//! model a path nothing can be written to.
//!
//! It re-reads nothing: discovery is [`session_jsonl::discover`], the legacy
//! UUID filter is [`session_jsonl::filter_legacy_session_files`], parsing is
//! [`session_jsonl::read_transcript`], and the legacy home/projects layout is
//! [`crate::session::legacy_config_home`] / [`crate::session::legacy_projects_dir`].
//!
//! Two legacy behaviours are load-bearing for the model spend and for repeat
//! runs. The `session-meta` cache under `<usage-data>/session-meta` is read
//! before any parse and written after one, and `MAX_SESSIONS_TO_LOAD` caps only
//! the *uncached* sessions, so a warm cache can cover more than 200 sessions
//! (`insights.ts:2828-2889`). And the facet phase runs 50 extractions at once
//! while the narrative sections all run together (`:2952-2970`, `:1668-1672`);
//! [`parallel_map`] reproduces that fan-out and keeps the results in input
//! order.
//!
//! Known first-version divergence: legacy creates one log per *branch leaf*
//! (`loadAllLogsFromSessionFile`, `sessionStorage.ts:4644-4740`) and then keeps
//! the branch with the most user messages per session (`insights.ts:812-829`).
//! This port reads each file linearly, so a file with retry branches can count
//! more messages than legacy's chosen branch would. One transcript file is one
//! session here, matching the file-level deduplication legacy applies after
//! branch selection.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::Result;

use crate::api::{ApiClient, Message};
use crate::session;
use crate::session_jsonl::{
    self, EntryKind, LegacySessionFile, LegacyTranscript, TranscriptBlock, TranscriptEntry,
};
use insights_facets::{FacetRequest, FacetResult};

/// `insights.rs` is mounted with `#[path = "insights.rs"]` (`rust/slash.rs:9`),
/// so a plain `mod` would look under `rust/insights/`; the explicit path keeps
/// the new file a sibling. The renderer is provider-free and reads nothing but
/// [`AggregatedData`].
#[path = "insights_html.rs"]
mod insights_html;

/// The narrative-section orchestrator (legacy `insights.ts:1336-1795`). It
/// takes the model call as a closure, so it needs no provider; [`generate_with`]
/// passes the client-backed closure and a test can pass a scripted one.
#[path = "insights_narrative.rs"]
mod insights_narrative;

/// Provider-free facet extraction (`insights.ts:430-456`, `:831-868`,
/// `:1001-1055`). Same sibling-path note as [`insights_html`]; [`generate_with`]
/// drives it when a session has no cached facet file.
#[path = "insights_facets.rs"]
mod insights_facets;

/// Legacy `MAX_SESSIONS_TO_LOAD` (`insights.ts:2821`): full parsing is capped so
/// a large history cannot make the command run without bound.
const MAX_SESSIONS_TO_LOAD: usize = 200;

/// Per-file ceilings for the local caches. A session's maps and timestamp
/// vectors can grow with history, while a facet record is normally tiny; the
/// shared 1 MiB cap stays generous and bounds corrupt or edited cache files.
const MAX_SESSION_META_CACHE_BYTES: u64 = 1024 * 1024;
const MAX_FACET_CACHE_BYTES: u64 = 1024 * 1024;

/// Legacy stops collecting session summaries at 50 (`insights.ts:1286`).
const MAX_SESSION_SUMMARIES: usize = 50;

/// Legacy `getDataDir()` (`insights.ts:420-425`), relative to the legacy home.
const USAGE_DATA_DIR: &str = "usage-data";

/// Legacy `getSessionMetaDir()` (`insights.ts:970-975`): the per-session
/// `SessionMeta` cache that lets a later run skip the JSONL parse.
const SESSION_META_DIR: &str = "session-meta";

/// Where [`report_prompt`] points the model when the legacy `usage-data`
/// directory cannot be created: a temp tree the process already owns. Legacy
/// swallows the `mkdir` failure and lets its own `writeFile` throw
/// (`insights.ts:3004-3010`); this port has no writer, so a writable
/// replacement keeps the prompt's pointer honest instead of failing the
/// command.
const FALLBACK_USAGE_DATA_DIR: &str = "codeness-usage-data";

/// The narrative sections legacy generates in parallel model calls
/// (`insights.ts:1336-1476`, rendered at `:1966-2269`), in report order.
/// `fun_ending` closes the report; the ant-only team-feedback sections
/// (`cc_team_improvements`, `model_behavior_improvements`) are excluded, as
/// legacy excludes them for non-`ant` builds (`insights.ts:2191-2198`).
const NARRATIVE_SECTIONS: &[&str] = &[
    "At a Glance",
    "Project Areas",
    "Interaction Style",
    "Impressive Things You Did",
    "Where Things Go Wrong",
    "Features to Try",
    "On the Horizon",
    "Fun Ending",
];

/// `insights.ts:332-349`.
const EXTENSION_TO_LANGUAGE: &[(&str, &str)] = &[
    (".ts", "TypeScript"),
    (".tsx", "TypeScript"),
    (".js", "JavaScript"),
    (".jsx", "JavaScript"),
    (".py", "Python"),
    (".rb", "Ruby"),
    (".go", "Go"),
    (".rs", "Rust"),
    (".java", "Java"),
    (".md", "Markdown"),
    (".json", "JSON"),
    (".yaml", "YAML"),
    (".yml", "YAML"),
    (".sh", "Shell"),
    (".css", "CSS"),
    (".html", "HTML"),
];

/// The fields of one legacy `SessionMeta` this port can compute without a
/// provider (`insights.ts:228-258`). Facet-derived fields live on the aggregate.
///
/// Serialized as `<usage-data>/session-meta/<session_id>.json`
/// (`insights.ts:992-999`); `#[serde(default)]` makes a cache written by an
/// older shape readable instead of a hard miss, and `summary` stays absent
/// rather than `null`, matching legacy's optional field.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct SessionMeta {
    pub session_id: String,
    pub project_path: String,
    pub start_time: String,
    pub duration_minutes: i64,
    pub user_message_count: u64,
    pub assistant_message_count: u64,
    pub tool_counts: BTreeMap<String, u64>,
    pub languages: BTreeMap<String, u64>,
    /// First-seen order, additive cache field (`serde(default)` keeps older
    /// session-meta files readable). The prompt reports languages in this
    /// order, matching legacy's insertion-ordered object.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub language_order: Vec<String>,
    pub git_commits: u64,
    pub git_pushes: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub first_prompt: String,
    /// Optional in legacy; absent rather than `null` in the cache file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    pub user_interruptions: u64,
    pub user_response_times: Vec<f64>,
    pub tool_errors: u64,
    pub tool_error_categories: BTreeMap<String, u64>,
    pub uses_task_agent: bool,
    pub uses_mcp: bool,
    pub uses_web_search: bool,
    pub uses_web_fetch: bool,
    pub lines_added: u64,
    pub lines_removed: u64,
    pub files_modified: u64,
    pub message_hours: Vec<u32>,
    /// Human-message timestamps, kept verbatim for multi-clauding detection
    /// (`insights.ts:257`, `:614-624`).
    pub user_message_timestamps: Vec<String>,
}

/// The numeric half of legacy `AggregatedData` (`insights.ts:275-326`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AggregatedData {
    pub total_sessions: usize,
    pub total_sessions_scanned: usize,
    pub date_start: String,
    pub date_end: String,
    pub total_messages: u64,
    pub total_duration_hours: f64,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    pub tool_counts: BTreeMap<String, u64>,
    pub languages: BTreeMap<String, u64>,
    /// First-seen order across the scanned sessions.
    pub language_order: Vec<String>,
    pub git_commits: u64,
    pub git_pushes: u64,
    pub projects: BTreeMap<String, u64>,
    pub total_interruptions: u64,
    pub total_tool_errors: u64,
    pub tool_error_categories: BTreeMap<String, u64>,
    pub user_response_times: Vec<f64>,
    pub median_response_time: f64,
    pub avg_response_time: f64,
    pub sessions_using_task_agent: usize,
    pub sessions_using_mcp: usize,
    pub sessions_using_web_search: usize,
    pub sessions_using_web_fetch: usize,
    pub total_lines_added: u64,
    pub total_lines_removed: u64,
    pub total_files_modified: u64,
    pub days_active: usize,
    pub messages_per_day: f64,
    pub message_hours: Vec<u32>,
    pub session_summaries: Vec<SessionSummary>,
    pub multi_clauding: MultiClauding,
    /// Raw counts from cached facet files; see [`FacetCounts`].
    pub facets: FacetCounts,
}

/// Legacy's facet aggregates (`insights.ts:1241-1283`, `:2670-2693`), rebuilt
/// from the per-session cache under `<usage-data>/facets/<session_id>.json`
/// (`insights.ts:941-961`) rather than from model extraction. No narrative or
/// free-form facet text is included: only the numeric rollups.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FacetCounts {
    /// Legacy `AggregatedData.sessions_with_facets` (`insights.ts:278`):
    /// sessions in this aggregate that had a valid cache file.
    pub sessions_with_facets: usize,
    pub goal_categories: BTreeMap<String, u64>,
    pub outcomes: BTreeMap<String, u64>,
    pub satisfaction: BTreeMap<String, u64>,
    pub helpfulness: BTreeMap<String, u64>,
    pub session_types: BTreeMap<String, u64>,
    pub friction: BTreeMap<String, u64>,
    pub success: BTreeMap<String, u64>,
}

/// Legacy `AggregatedData.multi_clauding` (`insights.ts:320-325`, filled by
/// `detectMultiClauding` at `:1320`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MultiClauding {
    pub overlap_events: usize,
    pub sessions_involved: usize,
    pub user_messages_during: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SessionSummary {
    pub id: String,
    pub date: String,
    pub summary: String,
}

/// Scan and aggregate the legacy projects tree at `home`.
///
/// `scanned` is the number of UUID-named transcripts discovered before the
/// load cap; `total_sessions` is the number that survived the substantive
/// filter, exactly like legacy's `total_sessions_scanned` vs `total_sessions`
/// (`insights.ts:2815-2821`, `:2919-2927`, `:2994-2995`).
pub fn collect_for_home(home: &Path) -> Result<AggregatedData> {
    let (scanned, substantive, _) = load_sessions(home)?;
    let mut aggregated = aggregate(&substantive);
    aggregated.facets = read_cached_facets(&home.join(USAGE_DATA_DIR).join("facets"), &substantive);
    aggregated.total_sessions_scanned = scanned;
    Ok(aggregated)
}

/// The scan half shared by [`collect_for_home`] and the provider-backed run:
/// the pre-cap file count, the deduplicated substantive metas (newest first),
/// and the transcript each surviving meta came from, so facet extraction can
/// reuse the parse instead of reading every file twice.
///
/// A transcript is present only for a session whose meta this run parsed: a
/// cache hit costs no parse, exactly like legacy's `logsForFacets`, which is
/// filled from the uncached batch only (`insights.ts:2830-2889`).
fn load_sessions(
    home: &Path,
) -> Result<(usize, Vec<SessionMeta>, BTreeMap<String, LegacyTranscript>)> {
    load_sessions_capped(home, MAX_SESSIONS_TO_LOAD)
}

/// [`load_sessions`] with the load cap injected.
///
/// Legacy reads the `session-meta` cache for every scanned file and only
/// withholds a *parse* once `MAX_SESSIONS_TO_LOAD` uncached sessions are
/// queued (`insights.ts:2828-2845`), so a warm cache can cover more than 200
/// sessions in one run. A cache file that does not parse is a miss, never a
/// deletion: the file is overwritten by the meta this run computes.
fn load_sessions_capped(
    home: &Path,
    max_uncached: usize,
) -> Result<(usize, Vec<SessionMeta>, BTreeMap<String, LegacyTranscript>)> {
    let projects_dir = session::legacy_projects_dir(home);
    let files = session_jsonl::filter_legacy_session_files(session_jsonl::discover(&projects_dir)?);
    let scanned = files.len();
    let meta_dir = home.join(USAGE_DATA_DIR).join(SESSION_META_DIR);
    let mut metas = Vec::<(SessionMeta, Option<LegacyTranscript>)>::new();
    let mut uncached = Vec::<LegacySessionFile>::new();
    for file in files {
        if let Some(meta) = read_cached_session_meta(&meta_dir, &file.session_id) {
            metas.push((meta, None));
        } else if uncached.len() < max_uncached {
            uncached.push(file);
        }
    }
    for file in uncached {
        let Ok(transcript) = session_jsonl::read_transcript(&file.path) else {
            // Legacy catches a failed `loadAllLogsFromSessionFile` and keeps
            // scanning the rest of the batch (`insights.ts:2867-2875`).
            continue;
        };
        let Some(meta) = session_meta(&file, &transcript) else {
            continue;
        };
        // `saveSessionMeta` (`insights.ts:992-999`): cache every parsed meta so
        // the next run skips the parse.
        write_cached_session_meta(&meta_dir, &meta);
        metas.push((meta, Some(transcript)));
    }
    // Legacy deduplicates by session id, keeping the branch with the most user
    // messages and then the longest duration (`insights.ts:2891-2913`).
    let mut best_by_session = BTreeMap::<String, (SessionMeta, Option<LegacyTranscript>)>::new();
    for (meta, transcript) in metas {
        let replace = best_by_session
            .get(&meta.session_id)
            .is_none_or(|(existing, _)| {
                meta.user_message_count > existing.user_message_count
                    || (meta.user_message_count == existing.user_message_count
                        && meta.duration_minutes > existing.duration_minutes)
            });
        if replace {
            best_by_session.insert(meta.session_id.clone(), (meta, transcript));
        }
    }
    let mut kept = best_by_session.into_values().collect::<Vec<_>>();
    kept.sort_by(|(left, _), (right, _)| right.start_time.cmp(&left.start_time));
    // `isSubstantiveSession` (`insights.ts:2919-2925`).
    kept.retain(|(meta, _)| meta.user_message_count >= 2 && meta.duration_minutes >= 1);
    let mut substantive = Vec::with_capacity(kept.len());
    let mut transcripts = BTreeMap::new();
    for (meta, transcript) in kept {
        if let Some(transcript) = transcript {
            transcripts.insert(meta.session_id.clone(), transcript);
        }
        substantive.push(meta);
    }
    Ok((scanned, substantive, transcripts))
}

/// `loadCachedSessionMeta` (`insights.ts:976-990`). A file that is missing or
/// does not deserialize is a miss; it is left on disk so this run's parse can
/// replace it, and so a user can see what was rejected.
fn read_cached_session_meta(meta_dir: &Path, session_id: &str) -> Option<SessionMeta> {
    let path = meta_dir.join(format!("{session_id}.json"));
    let text = read_bounded_cache_text(&path, MAX_SESSION_META_CACHE_BYTES)?;
    serde_json::from_str::<SessionMeta>(&text).ok()
}

/// `saveSessionMeta` (`insights.ts:992-999`): one pretty-printed JSON record per
/// session under `<usage-data>/session-meta/<session_id>.json`.
fn write_cached_session_meta(meta_dir: &Path, meta: &SessionMeta) {
    let _ = std::fs::create_dir_all(meta_dir);
    let Ok(json) = serde_json::to_string_pretty(meta) else {
        return;
    };
    let _ = std::fs::write(meta_dir.join(format!("{}.json", meta.session_id)), json);
}

/// Legacy reads one cached facet file per session (`insights.ts:941-961`) and
/// rolls the valid ones up (`:1241-1283`). Only sessions in this run's
/// aggregate contribute, exactly like legacy's `facets` map.
///
/// Divergence: legacy deletes a cache file that fails
/// [`is_valid_session_facets`] so a later run re-extracts it. This port never
/// writes facets, so it leaves the file alone instead of deleting user data.
fn read_cached_facets(facets_dir: &Path, sessions: &[SessionMeta]) -> FacetCounts {
    let mut counts = FacetCounts::default();
    for session in sessions {
        let path = facets_dir.join(format!("{}.json", session.session_id));
        let Some(text) = read_bounded_cache_text(&path, MAX_FACET_CACHE_BYTES) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        if !is_valid_session_facets(&value) {
            continue;
        }
        add_facet_json(&mut counts, &value);
    }
    counts
}

/// One valid facet record's contribution to [`FacetCounts`] (`insights.ts:1241-1283`).
fn add_facet_json(counts: &mut FacetCounts, value: &serde_json::Value) {
    counts.sessions_with_facets += 1;
    add_positive_facet_counts(&mut counts.goal_categories, value.get("goal_categories"));
    add_positive_facet_counts(
        &mut counts.satisfaction,
        value.get("user_satisfaction_counts"),
    );
    add_positive_facet_counts(&mut counts.friction, value.get("friction_counts"));
    add_facet_label(&mut counts.outcomes, value.get("outcome"));
    add_facet_label(&mut counts.helpfulness, value.get("claude_helpfulness"));
    add_facet_label(&mut counts.session_types, value.get("session_type"));
    if let Some(success) = value
        .get("primary_success")
        .and_then(serde_json::Value::as_str)
    {
        // `insights.ts:1280-1283`: `none` is not a success factor.
        if success != "none" {
            *counts.success.entry(success.to_owned()).or_default() += 1;
        }
    }
}

/// Legacy `isValidSessionFacets` (`insights.ts:3184-3198`): three required
/// strings plus three required count objects.
fn is_valid_session_facets(value: &serde_json::Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    ["underlying_goal", "outcome", "brief_summary"]
        .iter()
        .all(|key| object.get(*key).is_some_and(serde_json::Value::is_string))
        && [
            "goal_categories",
            "user_satisfaction_counts",
            "friction_counts",
        ]
        .iter()
        .all(|key| object.get(*key).is_some_and(serde_json::Value::is_object))
}

/// `for (const [name, count] of safeEntries(...)) if (count > 0) target[name] += count`
/// (`insights.ts:1244-1247`).
fn add_positive_facet_counts(
    target: &mut BTreeMap<String, u64>,
    value: Option<&serde_json::Value>,
) {
    let Some(object) = value.and_then(serde_json::Value::as_object) else {
        return;
    };
    for (name, count) in object {
        if let Some(count) = count.as_u64().filter(|count| *count > 0) {
            *target.entry(name.clone()).or_default() += count;
        }
    }
}

/// The single-label facet counters (`outcomes`, `helpfulness`, `session_types`),
/// which legacy increments once per session with a valid cache file.
fn add_facet_label(target: &mut BTreeMap<String, u64>, value: Option<&serde_json::Value>) {
    if let Some(label) = value.and_then(serde_json::Value::as_str) {
        *target.entry(label.to_owned()).or_default() += 1;
    }
}

/// The provider-free aggregate report for `/insights`. The CLI now dispatches
/// [`generate`] (`slash::Action::Insights`); this remains the text fallback and
/// the renderer the unit tests below pin.
#[allow(dead_code)]
pub fn report_text() -> Result<String> {
    let home = session::legacy_config_home()?;
    let data = collect_for_home(&home)?;
    Ok(render_report(&data, &session::legacy_projects_dir(&home)))
}

/// Legacy's `getPromptForCommand` payload (`insights.ts:3046-3180`).
///
/// Legacy writes the HTML report itself and hands the model the pre-generated
/// narrative JSON, so its prompt only asks the model to relay a `<message>`.
/// This prompt has had no production call site since [`generate`] took over;
/// it carries the aggregate data (including cached facet counts), the
/// section list legacy renders, and the `usage-data/report.html` write
/// requirement, and then keeps legacy's exact
/// closing `<message>` block. The "what the user sees" block reproduces
/// legacy's `userSummary` header, stats line, date range, the empty
/// `_No insights generated_` summary and its `Your full shareable insights
/// report is ready:` line (`insights.ts:3102-3172`).
///
/// Like `generateUsageReport` (`insights.ts:3004-3008`), the report directory
/// is created before the path is handed out, and the provider-free aggregate
/// page is written there when no `report.html` exists yet. A creation failure
/// never fails the command: legacy swallows the `mkdir` error, and this port
/// replaces the unusable directory with a writable temp tree so the prompt's
/// `Report URL` / `HTML file` still name a place the model can write.
///
/// Ant-only branches never appear here: `--homespaces` collection, remote host
/// tips and the S3 upload hint (`insights.ts:3047-3100`, `:3118-3128`) all gate
/// on `USER_TYPE === 'ant'`, so an external build's prompt carries only the
/// local `file://` report URL and an empty upload hint.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn report_prompt() -> Result<String> {
    let home = session::legacy_config_home()?;
    report_prompt_at(&home, &std::env::temp_dir())
}

/// [`report_prompt`] with the config home and the fallback root injected, so
/// tests can pin the temp tree instead of writing to the process temp dir.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn report_prompt_at(home: &Path, temp_root: &Path) -> Result<String> {
    // Legacy scans and aggregates first and only then makes the directory
    // (`insights.ts:2988-3010`); a failed scan reports before any write.
    let data = collect_for_home(home)?;
    let report_dir = prepare_report_dir(home, temp_root);
    write_report_html(&data, &report_dir);
    Ok(render_prompt(&data, &report_dir))
}

/// Legacy writes its rendered page to `<usage-data>/report.html`
/// (`insights.ts:3010-3014`). This port renders only the aggregate half
/// ([`insights_html::render_html`]), so the write is a fallback for the model's
/// full report rather than a replacement for it: an existing file (a cached
/// report, or an earlier run's) is never overwritten, and every failure is
/// ignored so the command still returns its prompt. That mirrors the degrade
/// path legacy wraps the `mkdir` in (`:3004-3008`) instead of its `writeFile`
/// throw.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn write_report_html(data: &AggregatedData, report_dir: &ReportDir) {
    let path = report_dir.html_path();
    if path.exists() {
        return;
    }
    if let Some(parent) = path.parent() {
        // `prepare_report_dir` already created the legacy and fallback arms;
        // the `Unavailable` arm may not be creatable, in which case the write
        // below fails and is ignored like any other write failure.
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, insights_html::render_html(data));
}

/// The model call every provider-backed `/insights` step is written against.
///
/// `Fn` + `Sync` rather than `FnMut`: legacy runs the facet phase 50
/// extractions wide (`insights.ts:2952-2970`) and the narrative phase with all
/// seven section calls in flight (`:1668-1672`), so one seam has to be callable
/// from several threads at once. `ApiClient::send` already takes `&self`.
pub(crate) type ModelCall<'a> = &'a (dyn Fn(&str) -> Result<String> + Sync);

/// Run `work` over `items` on at most `workers` scoped threads, returning the
/// answers in **input order** — what `Promise.all(items.map(...))` guarantees
/// legacy.
///
/// The width is a worker count where legacy has a batch barrier: it slices the
/// facet work into 50-item batches and awaits each batch
/// (`insights.ts:2952-2970`), and a pool of 50 imposes the same ceiling on
/// in-flight calls. Both callers turn a failed call into `None`, so a worker
/// never panics and the scope never aborts.
fn parallel_map<T, R>(items: &[T], workers: usize, work: impl Fn(&T) -> R + Sync) -> Vec<R>
where
    T: Sync,
    R: Send,
{
    if items.is_empty() {
        return Vec::new();
    }
    let workers = workers.clamp(1, items.len());
    let cursor = AtomicUsize::new(0);
    let slots = Mutex::new((0..items.len()).map(|_| None).collect::<Vec<Option<R>>>());
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let index = cursor.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(index) else {
                        break;
                    };
                    let value = work(item);
                    slots
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())[index] = Some(value);
                }
            });
        }
    });
    slots
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .into_iter()
        .map(|slot| slot.expect("every index is claimed exactly once"))
        .collect()
}

/// Legacy `MAX_FACET_EXTRACTIONS` (`insights.ts:2932`): at most 50 sessions
/// spend an extraction call per run; the rest wait for a later run.
const MAX_FACET_EXTRACTIONS: usize = 50;

/// Legacy `CONCURRENCY` (`insights.ts:2950`): the facet phase keeps 50
/// extraction calls in flight.
const FACET_CONCURRENCY: usize = 50;

/// What a provider-backed `/insights` run produced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeneratedReport {
    pub html_path: PathBuf,
    pub sessions: usize,
    pub narratives: usize,
    /// Whether [`write_full_report`] managed to write [`Self::html_path`].
    /// Legacy's `writeFile` throws (`insights.ts:3011-3014`); this port keeps
    /// the command alive and tells the user through [`Self::user_message`]
    /// instead.
    pub written: bool,
}

impl GeneratedReport {
    /// The `<message>` block legacy asks the model to relay
    /// (`insights.ts:3173-3178`), which is what the user sees.
    ///
    /// A failed report write is stated as such: the analysis still finished,
    /// but the path it was meant for could not be written, so the block never
    /// claims the report is ready.
    pub fn user_message(&self) -> String {
        if !self.written {
            return format!(
                "Your insights report could not be written to:\n\
                 file://{}\n\
                 \n\
                 The analysis finished, but that path is not writable. Check the directory \
                 permissions and run /insights again.",
                self.html_path.display()
            );
        }
        format!(
            "Your shareable insights report is ready:\n\
             file://{}\n\
             \n\
             Want to dig into any section or try one of the suggestions?",
            self.html_path.display()
        )
    }
}

/// Run `/insights` the way legacy's `generateUsageReport` does
/// (`insights.ts:2814-3014`): load sessions, reuse or extract facets, aggregate,
/// generate the narrative sections, then **overwrite** `<usage-data>/report.html`
/// with the full page. Provider failures degrade section by section — a failed
/// facet or narrative call is dropped exactly like legacy's per-call `catch` —
/// so the aggregate page is still written when every call fails.
pub fn generate(client: &ApiClient) -> Result<String> {
    let home = session::legacy_config_home()?;
    let report = generate_with(
        &|prompt| client.send(&[Message::user(prompt)]),
        &home,
        &std::env::temp_dir(),
    )?;
    Ok(report.user_message())
}

/// [`generate`] with the model call and the directories injected, so tests can
/// drive it without a provider and pin a throwaway home.
///
/// The call is [`ModelCall`]: legacy dispatches facets 50 wide and the
/// narrative sections all at once, and [`insights_facets::extract_facets`] /
/// [`insights_narrative::generate_narratives`] reproduce that with
/// [`parallel_map`]. `at_a_glance` stays a serial step after the sections
/// because its prompt quotes them (`insights.ts:1770-1795`).
pub(crate) fn generate_with(
    call: ModelCall<'_>,
    home: &Path,
    temp_root: &Path,
) -> Result<GeneratedReport> {
    let (scanned, substantive, transcripts) = load_sessions(home)?;
    let report_dir = prepare_report_dir(home, temp_root);
    let facets_dir = report_dir.facets_dir();
    let legacy_facets_dir = home.join(USAGE_DATA_DIR).join("facets");

    let mut facets = BTreeMap::<String, FacetResult>::new();
    let mut pending = Vec::<FacetRequest>::new();
    for meta in &substantive {
        let cached = read_cached_facet(&facets_dir, &meta.session_id)
            .or_else(|| read_cached_facet(&legacy_facets_dir, &meta.session_id));
        if let Some(facet) = cached {
            facets.insert(meta.session_id.clone(), facet);
        } else if pending.len() < MAX_FACET_EXTRACTIONS {
            // A session whose meta came from the `session-meta` cache has no
            // transcript in hand — legacy's `logsForFacets` is filled only for
            // the sessions it parsed (`insights.ts:2867-2887`), so such a
            // session waits for a run that parses it again.
            if let Some(transcript) = transcripts.get(&meta.session_id) {
                pending.push(FacetRequest::from_transcript(
                    &meta.session_id,
                    &meta.start_time,
                    &meta.project_path,
                    meta.duration_minutes,
                    transcript,
                ));
            }
        }
    }

    let extracted = insights_facets::extract_facets(call, &pending);
    for (request, result) in pending.iter().zip(extracted) {
        let Some(facet) = result else {
            continue;
        };
        // Legacy caches every successful extraction so the next run can skip
        // the call (`insights.ts:2963-2970`).
        write_cached_facet(&facets_dir, &facet);
        facets.insert(request.session_id.clone(), facet);
    }

    // Legacy drops warmup-only sessions after it knows their facets
    // (`insights.ts:2973-2992`); without a facet record a session is kept.
    let substantive = substantive
        .into_iter()
        .filter(|meta| {
            facets
                .get(&meta.session_id)
                .is_none_or(|facet| !is_minimal_facet(facet))
        })
        .collect::<Vec<_>>();
    facets.retain(|session_id, facet| {
        substantive
            .iter()
            .any(|meta| &meta.session_id == session_id)
            && !is_minimal_facet(facet)
    });

    let mut data = aggregate(&substantive);
    data.facets = facet_counts(facets.values());
    data.total_sessions_scanned = scanned;

    let facet_list = facets.values().map(session_facet).collect::<Vec<_>>();
    let narratives = insights_narrative::generate_narratives(
        call,
        &data,
        (!facet_list.is_empty()).then_some(facet_list.as_slice()),
    );

    let written = write_full_report(&data, &facets, &narratives, &report_dir).is_ok();
    Ok(GeneratedReport {
        html_path: report_dir.html_path(),
        sessions: data.total_sessions,
        narratives: narratives.len(),
        written,
    })
}

/// `loadCachedFacets` (`insights.ts:941-961`) plus the typed read the narrative
/// prompt needs. A cache file that fails validation is ignored rather than
/// deleted, matching this module's existing no-delete stance.
fn read_cached_facet(facets_dir: &Path, session_id: &str) -> Option<FacetResult> {
    let path = facets_dir.join(format!("{session_id}.json"));
    let text = read_bounded_cache_text(&path, MAX_FACET_CACHE_BYTES)?;
    let value = serde_json::from_str::<serde_json::Value>(&text).ok()?;
    if !is_valid_session_facets(&value) {
        return None;
    }
    let mut facet = serde_json::from_value::<FacetResult>(value).ok()?;
    facet.session_id = session_id.to_owned();
    Some(facet)
}

/// Read a cache through one opened handle, rejecting files that are already
/// oversized or grow past the limit after metadata was inspected. Cache read
/// failures remain misses, matching the existing callers' skip behavior.
fn read_bounded_cache_text(path: &Path, max_bytes: u64) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > max_bytes {
        return None;
    }
    read_bounded_cache_text_from_reader(&mut file, metadata.len(), max_bytes)
}

fn read_bounded_cache_text_from_reader(
    reader: &mut impl std::io::Read,
    metadata_len: u64,
    max_bytes: u64,
) -> Option<String> {
    use std::io::Read as _;
    if metadata_len > max_bytes {
        return None;
    }
    let capacity = usize::try_from(metadata_len).ok()?;
    let mut bytes = Vec::with_capacity(capacity);
    reader
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > max_bytes {
        return None;
    }
    String::from_utf8(bytes).ok()
}

#[cfg(test)]
mod cache_read_bounds_tests {
    use super::{
        MAX_FACET_CACHE_BYTES, MAX_SESSION_META_CACHE_BYTES, read_bounded_cache_text,
        read_bounded_cache_text_from_reader,
    };
    use std::io::{self, Read};

    struct CountingReader {
        bytes: Vec<u8>,
        offset: usize,
        reads: usize,
    }

    impl Read for CountingReader {
        fn read(&mut self, target: &mut [u8]) -> io::Result<usize> {
            self.reads += 1;
            let remaining = &self.bytes[self.offset..];
            let count = remaining.len().min(target.len());
            target[..count].copy_from_slice(&remaining[..count]);
            self.offset += count;
            Ok(count)
        }
    }

    #[test]
    fn cache_reader_accepts_exact_limit_and_skips_one_byte_over() {
        let directory = tempfile::tempdir().expect("cache directory");
        let path = directory.path().join("session.json");
        std::fs::write(&path, vec![b'x'; 32]).expect("write exact cache");
        assert_eq!(
            read_bounded_cache_text(&path, 32).as_deref(),
            Some("xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx")
        );
        std::fs::write(&path, vec![b'x'; 33]).expect("write oversized cache");
        assert!(read_bounded_cache_text(&path, 32).is_none());
    }

    #[test]
    fn cache_reader_stops_at_cap_plus_one_after_growth() {
        let cap = MAX_SESSION_META_CACHE_BYTES.min(MAX_FACET_CACHE_BYTES);
        let mut reader = CountingReader {
            bytes: vec![b'a'; cap as usize + 1],
            offset: 0,
            reads: 0,
        };
        assert!(read_bounded_cache_text_from_reader(&mut reader, 1, cap).is_none());
        assert_eq!(reader.offset as u64, cap + 1);
        assert!(reader.reads > 0);
    }

    #[test]
    fn cache_reader_rejects_initial_metadata_over_limit_without_reading() {
        let mut reader = CountingReader {
            bytes: vec![b'a'; 64],
            offset: 0,
            reads: 0,
        };
        assert!(read_bounded_cache_text_from_reader(&mut reader, 65, 64).is_none());
        assert_eq!(reader.offset, 0);
        assert_eq!(reader.reads, 0);
    }
}

/// `saveFacets` (`insights.ts:963-974`): one pretty-printed JSON file per
/// session under `<usage-data>/facets`, written the way legacy's
/// `mode: 0o600` asks (owner-only on Unix). Failures stay ignored: a cache
/// that cannot be written only costs the next run an extraction call.
fn write_cached_facet(facets_dir: &Path, facet: &FacetResult) {
    let _ = std::fs::create_dir_all(facets_dir);
    let Ok(json) = serde_json::to_string_pretty(facet) else {
        return;
    };
    let _ = write_private(
        &facets_dir.join(format!("{}.json", facet.session_id)),
        json.as_bytes(),
    );
}

/// Create or truncate `path` owner-only, which is what legacy's
/// `writeFile(..., { encoding: 'utf-8', mode: 0o600 })` does for the report
/// (`insights.ts:3010-3014`) and for cached facets (`:970-972`).
///
/// `mode` on `OpenOptions` only applies to a newly created file, so the
/// permissions are also set explicitly afterwards: an existing report with
/// wider bits is truncated here and tightened like a fresh one. Windows has no
/// `mode`, so the default ACL applies there.
fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    use std::io::Write as _;
    file.write_all(contents)?;
    file.flush()
}

/// `isMinimalSession` (`insights.ts:2973-2981`): the only goal category is
/// `warmup_minimal`.
fn is_minimal_facet(facet: &FacetResult) -> bool {
    let categories = facet
        .goal_categories
        .iter()
        .filter(|(_, count)| **count > 0)
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>();
    categories == ["warmup_minimal"]
}

/// The facet rollup for a set of records, using the same counters
/// [`read_cached_facets`] applies to cache files.
fn facet_counts<'a>(facets: impl Iterator<Item = &'a FacetResult>) -> FacetCounts {
    let mut counts = FacetCounts::default();
    for facet in facets {
        let Ok(value) = serde_json::to_value(facet) else {
            continue;
        };
        add_facet_json(&mut counts, &value);
    }
    counts
}

/// The free-form fields the narrative prompts quote (`insights.ts:1617-1632`).
fn session_facet(facet: &FacetResult) -> insights_narrative::SessionFacet {
    insights_narrative::SessionFacet {
        brief_summary: facet.brief_summary.clone(),
        outcome: facet.outcome.clone(),
        helpfulness: facet.claude_helpfulness.clone(),
        friction_detail: (!facet.friction_detail.is_empty()).then(|| facet.friction_detail.clone()),
        user_instructions: facet
            .user_instructions_to_claude
            .clone()
            .unwrap_or_default(),
    }
}

/// `generateUsageReport`'s write (`insights.ts:3010-3014`): the full page,
/// replacing an earlier report and created owner-only on Unix (`mode: 0o600`).
///
/// The failure is returned instead of swallowed: [`generate_with`] records it
/// in [`GeneratedReport::written`] so the user is told the path could not be
/// written. The command itself still succeeds — legacy's `writeFile` throw
/// would have failed the run, but this port keeps the model work already spent.
fn write_full_report(
    data: &AggregatedData,
    facets: &BTreeMap<String, FacetResult>,
    narratives: &[insights_narrative::NarrativeSection],
    report_dir: &ReportDir,
) -> std::io::Result<()> {
    let path = report_dir.html_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let counts = facet_counts(facets.values());
    let sections = narratives
        .iter()
        .map(|narrative| insights_html::NarrativeSection {
            section: narrative.name,
            body: narrative.content.as_str(),
            fields: narrative.fields.as_ref(),
        })
        .collect::<Vec<_>>();
    let html = insights_html::render_html_with_insights(data, Some(&counts), &sections);
    write_private(&path, html.as_bytes())
}

/// Where the prompt points the model for the HTML report.
///
/// Legacy's `generateUsageReport` ends with `mkdir(getDataDir(), { recursive:
/// true })` inside a `try` that swallows the error (`insights.ts:3004-3008`)
/// and then writes `<usage-data>/report.html` (`:3010`). This port writes only
/// the aggregate page ([`write_report_html`]) and leaves the full narrative
/// report to the model, so [`report_prompt`] creates the directory itself and
/// keeps legacy's pointer. The three arms mirror what the swallowed error can
/// leave behind.
#[derive(Clone, Debug)]
enum ReportDir {
    /// `<config home>/usage-data`, legacy's `getDataDir()` (`insights.ts:420-425`).
    Legacy(PathBuf),
    /// `<temp>/codeness-usage-data` standing in for an unusable legacy
    /// directory, with the legacy path kept for the prompt's disclosure.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Fallback { path: PathBuf, legacy: PathBuf },
    /// Neither location could be created; the prompt says so and still returns
    /// a prompt instead of failing the command.
    Unavailable { path: PathBuf },
}

impl ReportDir {
    /// The directory the prompt's `Report URL` and `HTML file` live in.
    fn path(&self) -> &Path {
        match self {
            Self::Legacy(path) | Self::Unavailable { path } => path,
            Self::Fallback { path, .. } => path,
        }
    }

    fn html_path(&self) -> PathBuf {
        self.path().join("report.html")
    }

    /// `<usage-data>/facets` (`insights.ts:423-425`); legacy only creates it
    /// when it saves facets (`:963-970`); [`generate_with`] writes it too.
    fn facets_dir(&self) -> PathBuf {
        self.path().join("facets")
    }

    /// The sentence that replaces the HTML-renderer half of legacy's report:
    /// it names the file to write and states whether the directory exists.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn write_instruction(&self) -> String {
        let html_file = self.html_path();
        let data_dir = self.path();
        match self {
            Self::Legacy(_) => format!(
                "Write the full shareable HTML report to {} ({} is already created) before you \
                 reply.",
                html_file.display(),
                data_dir.display()
            ),
            Self::Fallback { legacy, .. } => format!(
                "Write the full shareable HTML report to {} ({} could not be created, so this \
                 build uses {}, which is already created) before you reply.",
                html_file.display(),
                legacy.display(),
                data_dir.display()
            ),
            Self::Unavailable { path } => format!(
                "Write the full shareable HTML report to {}; this build could not create {}, so \
                 write it to a writable path of your own and report that path instead of the \
                 report URL above.",
                html_file.display(),
                path.display()
            ),
        }
    }
}

/// Legacy's `mkdir(getDataDir(), { recursive: true })` (`insights.ts:3005`),
/// degraded the way the surrounding `try`/`catch` (`:3004-3008`) degrades: a
/// directory that cannot be created is not an error for the command.
fn prepare_report_dir(home: &Path, temp_root: &Path) -> ReportDir {
    let legacy = home.join(USAGE_DATA_DIR);
    if std::fs::create_dir_all(&legacy).is_ok() {
        return ReportDir::Legacy(legacy);
    }
    let fallback = temp_root.join(FALLBACK_USAGE_DATA_DIR);
    if std::fs::create_dir_all(&fallback).is_ok() {
        return ReportDir::Fallback {
            path: fallback,
            legacy,
        };
    }
    ReportDir::Unavailable { path: legacy }
}

/// The `type: 'prompt'` text of legacy's `/insights`, rebuilt from the
/// aggregate this port can compute and pointed at [`ReportDir`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn render_prompt(data: &AggregatedData, report_dir: &ReportDir) -> String {
    let html_path = report_dir.html_path();
    let report_url = format!("file://{}", html_path.display());
    let summaries = if data.session_summaries.is_empty() {
        "- none captured\n".to_owned()
    } else {
        data.session_summaries
            .iter()
            .map(|summary| {
                format!(
                    "- {} · {} · {}\n",
                    summary.date, summary.id, summary.summary
                )
            })
            .collect()
    };
    let sections = NARRATIVE_SECTIONS
        .iter()
        .map(|section| format!("## {section}"))
        .collect::<Vec<_>>()
        .join("\n");

    format!(
        "The user just ran /insights to generate a usage report analyzing their Claude Code \
         sessions.\n\
         \n\
         Here is the full insights data:\n\
         {data_json}\n\
         \n\
         SESSION SUMMARIES:\n\
         {summaries}\n\
         Report URL: {report_url}\n\
         HTML file: {html_file}\n\
         Facets directory: {facets_dir}\n\
         \n\
         Here is what the user sees:\n\
         # Claude Code Insights\n\
         \n\
         {stats}\n\
         {range}\n\
         \n\
         _No insights generated_\n\
         \n\
         Your full shareable insights report is ready: {report_url}\n\
         \n\
         {write_instruction}\n\
         Generate the narrative sections from the data above, in legacy's order and in the \
         second person:\n\
         {sections}\n\
         \n\
         At a Glance must cover what is working, what is hindering you, quick wins to try, and \
         ambitious workflows for better models.\n\
         \n\
         Close with a Fun Ending: one memorable, human moment from the session summaries, not a \
         statistic.\n\
         \n\
         Facet extraction (goal categories, outcomes, satisfaction and friction details) is not \
         available in this build: the `facets` block only counts facet files an earlier run cached, \
         so derive the narrative from the session summaries, tool/language counts and project mix, \
         and do not invent facet categories.\n\
         \n\
         Now output the following message exactly:\n\
         \n\
         <message>\n\
         Your shareable insights report is ready:\n\
         {report_url}\n\
         \n\
         Want to dig into any section or try one of the suggestions?\n\
         </message>",
        data_json = prompt_data_json(data),
        html_file = html_path.display(),
        facets_dir = report_dir.facets_dir().display(),
        write_instruction = report_dir.write_instruction(),
        stats = stats_line(data),
        range = date_range(data),
    )
}

/// First-seen languages as an insertion-ordered JSON object. Languages the
/// cache recorded before `language_order` existed append in BTreeMap order,
/// so no count is lost.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn ordered_language_json(data: &AggregatedData) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    for language in &data.language_order {
        if let Some(count) = data.languages.get(language) {
            map.insert(language.clone(), serde_json::json!(count));
        }
    }
    for (language, count) in &data.languages {
        if !map.contains_key(language) {
            map.insert(language.clone(), serde_json::json!(count));
        }
    }
    serde_json::Value::Object(map)
}

/// The aggregate payload at the top of the prompt. Keys follow legacy's
/// `dataContext` (`insights.ts:1634-1654`) where this port has the value;
/// facet-only keys are grouped under `facets` and carry only the raw counts
/// from cached facet files, so nothing is faked. `facets_extracted` records
/// that this run made no model extraction call.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn prompt_data_json(data: &AggregatedData) -> String {
    let languages = ordered_language_json(data);
    let value = serde_json::json!({
        "sessions": data.total_sessions,
        "sessions_scanned": data.total_sessions_scanned,
        "date_range": {"start": data.date_start, "end": data.date_end},
        "messages": data.total_messages,
        "days_active": data.days_active,
        "messages_per_day": data.messages_per_day,
        "hours": data.total_duration_hours.round(),
        "commits": data.git_commits,
        "pushes": data.git_pushes,
        "projects": data.projects,
        "top_tools": top_counts(&data.tool_counts, 8),
        "languages": languages,
        "tokens": {
            "input": data.total_input_tokens,
            "output": data.total_output_tokens,
        },
        "lines": {
            "added": data.total_lines_added,
            "removed": data.total_lines_removed,
            "files_modified": data.total_files_modified,
        },
        "tool_errors": data.total_tool_errors,
        "tool_error_categories": data.tool_error_categories,
        "interruptions": data.total_interruptions,
        "response_time": {
            "median": data.median_response_time,
            "avg": data.avg_response_time,
        },
        "sessions_using": {
            "task_agent": data.sessions_using_task_agent,
            "mcp": data.sessions_using_mcp,
            "web_search": data.sessions_using_web_search,
            "web_fetch": data.sessions_using_web_fetch,
        },
        "multi_clauding": {
            "overlap_events": data.multi_clauding.overlap_events,
            "sessions_involved": data.multi_clauding.sessions_involved,
            "user_messages_during": data.multi_clauding.user_messages_during,
        },
        "facets": {
            "sessions_with_facets": data.facets.sessions_with_facets,
            "goal_categories": data.facets.goal_categories,
            "outcomes": data.facets.outcomes,
            "satisfaction": data.facets.satisfaction,
            "helpfulness": data.facets.helpfulness,
            "session_types": data.facets.session_types,
            "friction": data.facets.friction,
            "success": data.facets.success,
        },
        "facets_extracted": false,
        "narrative_sections_generated": false,
    });
    serde_json::to_string_pretty(&value).unwrap_or_default()
}

/// `Object.entries(...).sort((a, b) => b[1] - a[1]).slice(0, N)`
/// (`insights.ts:1642-1645`), with name order breaking ties deterministically.
/// First-seen languages as `(name, count)` pairs, with cache-only entries
/// appended in BTreeMap order.
pub(crate) fn ordered_languages(data: &AggregatedData) -> Vec<(String, u64)> {
    let mut pairs = Vec::with_capacity(data.languages.len());
    for language in &data.language_order {
        if let Some(count) = data.languages.get(language) {
            pairs.push((language.clone(), *count));
        }
    }
    for (language, count) in &data.languages {
        if !pairs.iter().any(|(seen, _)| seen == language) {
            pairs.push((language.clone(), *count));
        }
    }
    pairs
}

/// Count-descending order with first-seen stability: legacy sorts the
/// insertion-ordered array with a stable sort, so equal counts keep first-seen
/// order.
pub(crate) fn ordered_top_languages(data: &AggregatedData, limit: usize) -> Vec<(String, u64)> {
    let mut pairs = ordered_languages(data);
    pairs.sort_by(|left, right| right.1.cmp(&left.1));
    pairs.truncate(limit);
    pairs
}

fn top_counts(counts: &BTreeMap<String, u64>, limit: usize) -> Vec<(String, u64)> {
    let mut entries = counts
        .iter()
        .map(|(name, count)| (name.clone(), *count))
        .collect::<Vec<_>>();
    entries.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    entries.truncate(limit);
    entries
}

/// Legacy's `sessionLabel` (`insights.ts:3103-3109`).
fn session_label(data: &AggregatedData) -> String {
    if data.total_sessions_scanned > data.total_sessions {
        format!(
            "{} sessions total · {} analyzed",
            group_thousands(data.total_sessions_scanned as u64),
            group_thousands(data.total_sessions as u64)
        )
    } else {
        format!("{} sessions", group_thousands(data.total_sessions as u64))
    }
}

/// Legacy's `stats` line (`insights.ts:3110-3115`).
fn stats_line(data: &AggregatedData) -> String {
    format!(
        "{} · {} messages · {}h · {} commits",
        session_label(data),
        group_thousands(data.total_messages),
        data.total_duration_hours.round() as i64,
        group_thousands(data.git_commits)
    )
}

fn date_range(data: &AggregatedData) -> String {
    if data.date_start.is_empty() {
        "no date range".to_owned()
    } else {
        format!("{} to {}", data.date_start, data.date_end)
    }
}

/// Build one `SessionMeta` from a parsed transcript, or `None` when legacy's
/// filters would drop it (`hasValidDates`/meta-session filtering,
/// `insights.ts:730-735`, `:2845-2861`).
fn session_meta(
    file: &LegacySessionFile,
    transcript: &session_jsonl::LegacyTranscript,
) -> Option<SessionMeta> {
    if is_meta_session(transcript) {
        return None;
    }
    let mut timestamps = transcript
        .entries
        .iter()
        .filter(|entry| entry.kind.is_transcript_message())
        .filter_map(|entry| entry.timestamp.as_deref().and_then(timestamp_millis))
        .collect::<Vec<_>>();
    timestamps.sort_unstable();
    let created_ms = timestamps
        .first()
        .copied()
        .or(file.created_ms.map(|value| value as i64));
    let modified_ms = timestamps
        .last()
        .copied()
        .or(file.modified_ms.map(|value| value as i64))
        .or(created_ms);
    let (Some(created_ms), Some(modified_ms)) = (created_ms, modified_ms) else {
        // `hasValidDates` rejects a log whose created/modified are NaN.
        return None;
    };

    let mut meta = SessionMeta {
        session_id: file.session_id.clone(),
        project_path: transcript
            .entries
            .iter()
            .find_map(|entry| entry.cwd.clone())
            .or_else(|| transcript.metadata.cwd.clone())
            .unwrap_or_default(),
        start_time: timestamp_string(created_ms),
        duration_minutes: (modified_ms.saturating_sub(created_ms) as f64 / 60_000.0).round() as i64,
        summary: transcript
            .metadata
            .summaries
            .last()
            .map(|(_, summary)| summary.clone())
            .or_else(|| transcript.metadata.ai_title.clone()),
        ..SessionMeta::default()
    };

    let mut last_assistant_timestamp: Option<String> = None;
    let mut files_modified = BTreeSet::new();
    for entry in &transcript.entries {
        match entry.kind {
            EntryKind::Assistant => {
                meta.assistant_message_count += 1;
                if let Some(timestamp) = entry.timestamp.as_deref() {
                    last_assistant_timestamp = Some(timestamp.to_owned());
                }
                if let Some(usage) = entry.raw.pointer("/message/usage") {
                    meta.input_tokens = meta.input_tokens.saturating_add(
                        usage
                            .get("input_tokens")
                            .and_then(serde_json::Value::as_u64)
                            .unwrap_or(0),
                    );
                    meta.output_tokens = meta.output_tokens.saturating_add(
                        usage
                            .get("output_tokens")
                            .and_then(serde_json::Value::as_u64)
                            .unwrap_or(0),
                    );
                }
                for block in &entry.blocks {
                    let TranscriptBlock::ToolUse { name, input, .. } = block else {
                        continue;
                    };
                    let count = meta.tool_counts.entry(name.clone()).or_default();
                    *count = count.saturating_add(1);
                    if name == "Agent" || name == "Task" {
                        meta.uses_task_agent = true;
                    }
                    if name.starts_with("mcp__") {
                        meta.uses_mcp = true;
                    }
                    if name == "WebSearch" {
                        meta.uses_web_search = true;
                    }
                    if name == "WebFetch" {
                        meta.uses_web_fetch = true;
                    }
                    let file_path = input
                        .get("file_path")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    if !file_path.is_empty() {
                        if let Some(language) = language_for_path(file_path) {
                            let count = meta.languages.entry(language.to_owned()).or_default();
                            *count = count.saturating_add(1);
                            if !meta.language_order.iter().any(|seen| seen == &language) {
                                meta.language_order.push(language.to_owned());
                            }
                        }
                        if name == "Edit" || name == "Write" {
                            files_modified.insert(file_path.to_owned());
                        }
                    }
                    if name == "Edit" {
                        let old_string = input
                            .get("old_string")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default();
                        let new_string = input
                            .get("new_string")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default();
                        let (added, removed) = line_diff_counts(old_string, new_string);
                        meta.lines_added = meta.lines_added.saturating_add(added);
                        meta.lines_removed = meta.lines_removed.saturating_add(removed);
                    }
                    if name == "Write" {
                        let content = input
                            .get("content")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default();
                        if !content.is_empty() {
                            meta.lines_added = meta
                                .lines_added
                                .saturating_add(content.matches('\n').count() as u64 + 1);
                        }
                    }
                    if let Some(command) = input.get("command").and_then(serde_json::Value::as_str)
                    {
                        if command.contains("git commit") {
                            meta.git_commits = meta.git_commits.saturating_add(1);
                        }
                        if command.contains("git push") {
                            meta.git_pushes = meta.git_pushes.saturating_add(1);
                        }
                    }
                }
            }
            EntryKind::User => {
                let text = user_text(entry);
                let is_human = !text.trim().is_empty();
                if is_human {
                    meta.user_message_count = meta.user_message_count.saturating_add(1);
                    if let Some(timestamp) = entry.timestamp.as_deref() {
                        if let Some(hour) = local_hour(timestamp) {
                            meta.message_hours.push(hour);
                            // `insights.ts:614-624`: the same valid timestamp
                            // feeds multi-clauding detection.
                            meta.user_message_timestamps.push(timestamp.to_owned());
                        }
                        if let Some(previous) = last_assistant_timestamp.as_deref() {
                            if let (Some(assistant_ms), Some(user_ms)) =
                                (timestamp_millis(previous), timestamp_millis(timestamp))
                            {
                                let seconds = user_ms.saturating_sub(assistant_ms) as f64 / 1000.0;
                                // Legacy keeps think time only (`insights.ts:626-636`).
                                if seconds > 2.0 && seconds < 3600.0 {
                                    meta.user_response_times.push(seconds);
                                }
                            }
                        }
                    }
                }
                if text.contains("[Request interrupted by user") {
                    meta.user_interruptions = meta.user_interruptions.saturating_add(1);
                }
                for block in &entry.blocks {
                    let TranscriptBlock::ToolResult {
                        is_error, content, ..
                    } = block
                    else {
                        continue;
                    };
                    if *is_error {
                        meta.tool_errors = meta.tool_errors.saturating_add(1);
                        let count = meta
                            .tool_error_categories
                            .entry(tool_error_category(content).to_owned())
                            .or_default();
                        *count = count.saturating_add(1);
                    }
                }
            }
            _ => {}
        }
    }
    meta.files_modified = files_modified.len() as u64;
    meta.first_prompt = first_prompt(transcript);
    Some(meta)
}

/// Legacy `isMetaSession` (`insights.ts:2846-2861`) scans the first five
/// messages of any type and only string content; this port scans the first five
/// user messages and joins text blocks, so it can drop transcripts legacy keeps.
fn is_meta_session(transcript: &session_jsonl::LegacyTranscript) -> bool {
    transcript
        .entries
        .iter()
        .filter(|entry| entry.kind == EntryKind::User)
        .take(5)
        .any(|entry| {
            let text = user_text(entry);
            text.contains("RESPOND WITH ONLY A VALID JSON OBJECT") || text.contains("record_facets")
        })
}

fn user_text(entry: &TranscriptEntry) -> String {
    entry
        .blocks
        .iter()
        .filter_map(TranscriptBlock::as_text)
        .collect::<Vec<_>>()
        .join("\n")
}

/// `getFirstMeaningfulUserMessageTextContent` + `extractFirstPrompt`
/// (`sessionStorage.ts:1771-1786`), without the command-tag special cases this
/// port does not parse in `/insights`.
fn first_prompt(transcript: &session_jsonl::LegacyTranscript) -> String {
    for entry in &transcript.entries {
        if entry.kind != EntryKind::User || entry.is_meta || entry.is_compact_summary {
            continue;
        }
        let text = user_text(entry);
        if text.trim().is_empty() {
            continue;
        }
        let mut result = text.replace('\n', " ").trim().to_owned();
        if result.chars().count() > 200 {
            result = result
                .chars()
                .take(200)
                .collect::<String>()
                .trim()
                .to_owned();
            result.push('…');
        }
        return result;
    }
    "No prompt".to_owned()
}

/// `getLanguageFromPath` (`insights.ts:462-465`).
fn language_for_path(path: &str) -> Option<&'static str> {
    let extension = Path::new(path)
        .extension()
        .and_then(|value| value.to_str())?
        .to_ascii_lowercase();
    EXTENSION_TO_LANGUAGE
        .iter()
        .find(|(suffix, _)| suffix.trim_start_matches('.') == extension)
        .map(|(_, language)| *language)
}

/// The error categories of `insights.ts:646-680`, in legacy's order.
fn tool_error_category(content: &str) -> &'static str {
    let content = content.to_ascii_lowercase();
    if content.contains("exit code") {
        "Command Failed"
    } else if content.contains("rejected") || content.contains("doesn't want") {
        "User Rejected"
    } else if content.contains("string to replace not found") || content.contains("no changes") {
        "Edit Failed"
    } else if content.contains("modified since read") {
        "File Changed"
    } else if content.contains("exceeds maximum") || content.contains("too large") {
        "File Too Large"
    } else if content.contains("file not found") || content.contains("does not exist") {
        "File Not Found"
    } else {
        "Other"
    }
}

/// `diffLines(old, new)` line counts (`insights.ts:567-574`): added and removed
/// lines relative to the longest common subsequence. Bounded so a pathological
/// edit cannot allocate an unbounded table.
fn line_diff_counts(old: &str, new: &str) -> (u64, u64) {
    const MAX_LINES: usize = 2_000;
    let old_lines = split_lines(old);
    let new_lines = split_lines(new);
    if old_lines.len() > MAX_LINES || new_lines.len() > MAX_LINES {
        return (new_lines.len() as u64, old_lines.len() as u64);
    }
    let mut table = vec![vec![0usize; new_lines.len() + 1]; old_lines.len() + 1];
    for (old_index, old_line) in old_lines.iter().enumerate() {
        for (new_index, new_line) in new_lines.iter().enumerate() {
            table[old_index + 1][new_index + 1] = if old_line == new_line {
                table[old_index][new_index] + 1
            } else {
                table[old_index][new_index + 1].max(table[old_index + 1][new_index])
            };
        }
    }
    let common = table[old_lines.len()][new_lines.len()] as u64;
    (
        new_lines.len() as u64 - common,
        old_lines.len() as u64 - common,
    )
}

/// `diffLines` treats an empty string as zero lines, while `str::split('\n')`
/// yields one empty line for it.
fn split_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        Vec::new()
    } else {
        text.split('\n').collect()
    }
}

/// `detectMultiClauding` (`insights.ts:1062-1143`).
///
/// Flattens every human-message timestamp across sessions, sorts by time, and
/// walks a 30-minute sliding window looking for the `s1 -> s2 -> s1` pattern.
/// A "pair" is the sorted session-id pair and is counted once; a message is
/// counted once per `(timestamp, session)` inside a detected overlap.
fn detect_multi_clauding(sessions: &[SessionMeta]) -> MultiClauding {
    // Legacy `OVERLAP_WINDOW_MS = 30 * 60000` (`insights.ts:1072`).
    const OVERLAP_WINDOW_MS: i64 = 30 * 60_000;

    let mut messages = Vec::<(i64, &str)>::new();
    for session in sessions {
        for timestamp in &session.user_message_timestamps {
            // Legacy filters unparseable timestamps at detection time
            // (`insights.ts:1076-1083`); this port already skipped them when
            // recording the field.
            if let Some(millis) = timestamp_millis(timestamp) {
                messages.push((millis, session.session_id.as_str()));
            }
        }
    }
    // `Array.prototype.sort` is stable, so equal timestamps keep session order.
    messages.sort_by_key(|(millis, _)| *millis);

    let mut pairs = BTreeSet::<(String, String)>::new();
    let mut during = BTreeSet::<(i64, String)>::new();
    let mut window_start = 0usize;
    let mut session_last_index = BTreeMap::<&str, usize>::new();

    for (index, (millis, session_id)) in messages.iter().enumerate() {
        let millis = *millis;
        let session_id = *session_id;

        // Shrink the window from the left (`insights.ts:1099-1108`).
        while window_start < index
            && millis.saturating_sub(messages[window_start].0) > OVERLAP_WINDOW_MS
        {
            let expiring = messages[window_start].1;
            if session_last_index.get(expiring).copied() == Some(window_start) {
                session_last_index.remove(expiring);
            }
            window_start += 1;
        }

        // Pattern s1 -> s2 -> s1: this session appeared earlier in the window.
        if let Some(previous) = session_last_index.get(session_id).copied() {
            for (between_millis, between_session) in &messages[previous + 1..index] {
                if *between_session != session_id {
                    let pair = if *between_session < session_id {
                        ((*between_session).to_owned(), session_id.to_owned())
                    } else {
                        (session_id.to_owned(), (*between_session).to_owned())
                    };
                    pairs.insert(pair);
                    during.insert((messages[previous].0, session_id.to_owned()));
                    during.insert((*between_millis, (*between_session).to_owned()));
                    during.insert((millis, session_id.to_owned()));
                    break;
                }
            }
        }

        session_last_index.insert(session_id, index);
    }

    let mut sessions_involved = BTreeSet::<&str>::new();
    for (first, second) in &pairs {
        sessions_involved.insert(first.as_str());
        sessions_involved.insert(second.as_str());
    }

    MultiClauding {
        overlap_events: pairs.len(),
        sessions_involved: sessions_involved.len(),
        user_messages_during: during.len(),
    }
}

/// `aggregateData` (`insights.ts:1145-1323`) for the fields this port computes.
fn aggregate(sessions: &[SessionMeta]) -> AggregatedData {
    let mut result = AggregatedData::default();
    let mut dates = Vec::new();
    let mut response_times = Vec::new();
    for session in sessions {
        dates.push(session.start_time.clone());
        result.total_messages = result
            .total_messages
            .saturating_add(session.user_message_count);
        result.total_duration_hours += session.duration_minutes as f64 / 60.0;
        result.total_input_tokens = result
            .total_input_tokens
            .saturating_add(session.input_tokens);
        result.total_output_tokens = result
            .total_output_tokens
            .saturating_add(session.output_tokens);
        result.git_commits = result.git_commits.saturating_add(session.git_commits);
        result.git_pushes = result.git_pushes.saturating_add(session.git_pushes);
        result.total_interruptions = result
            .total_interruptions
            .saturating_add(session.user_interruptions);
        result.total_tool_errors = result.total_tool_errors.saturating_add(session.tool_errors);
        for (category, count) in &session.tool_error_categories {
            let total = result
                .tool_error_categories
                .entry(category.clone())
                .or_default();
            *total = total.saturating_add(*count);
        }
        response_times.extend(session.user_response_times.iter().copied());
        if session.uses_task_agent {
            result.sessions_using_task_agent += 1;
        }
        if session.uses_mcp {
            result.sessions_using_mcp += 1;
        }
        if session.uses_web_search {
            result.sessions_using_web_search += 1;
        }
        if session.uses_web_fetch {
            result.sessions_using_web_fetch += 1;
        }
        result.total_lines_added = result.total_lines_added.saturating_add(session.lines_added);
        result.total_lines_removed = result
            .total_lines_removed
            .saturating_add(session.lines_removed);
        result.total_files_modified = result
            .total_files_modified
            .saturating_add(session.files_modified);
        result
            .message_hours
            .extend(session.message_hours.iter().copied());
        for (tool, count) in &session.tool_counts {
            let total = result.tool_counts.entry(tool.clone()).or_default();
            *total = total.saturating_add(*count);
        }
        for (language, count) in &session.languages {
            let total = result.languages.entry(language.clone()).or_default();
            *total = total.saturating_add(*count);
        }
        for language in &session.language_order {
            if !result.language_order.iter().any(|seen| seen == language) {
                result.language_order.push(language.clone());
            }
        }
        if !session.project_path.is_empty() {
            let total = result
                .projects
                .entry(session.project_path.clone())
                .or_default();
            *total = total.saturating_add(1);
        }
        if result.session_summaries.len() < MAX_SESSION_SUMMARIES {
            let summary = session
                .summary
                .clone()
                .unwrap_or_else(|| session.first_prompt.chars().take(100).collect());
            result.session_summaries.push(SessionSummary {
                id: session.session_id.chars().take(8).collect(),
                date: date_prefix(&session.start_time).to_owned(),
                summary,
            });
        }
    }
    result.total_sessions = sessions.len();
    dates.sort();
    result.date_start = dates
        .first()
        .map(|date| date_prefix(date))
        .unwrap_or("")
        .to_owned();
    result.date_end = dates
        .last()
        .map(|date| date_prefix(date))
        .unwrap_or("")
        .to_owned();
    result.user_response_times = response_times.clone();
    if !response_times.is_empty() {
        let mut sorted = response_times.clone();
        sorted.sort_by(|left, right| left.total_cmp(right));
        result.median_response_time = sorted[sorted.len() / 2];
        result.avg_response_time = sorted.iter().sum::<f64>() / sorted.len() as f64;
    }
    let unique_days = dates
        .iter()
        .map(|date| date_prefix(date))
        .collect::<BTreeSet<_>>();
    result.days_active = unique_days.len();
    result.messages_per_day = if result.days_active > 0 {
        (result.total_messages as f64 / result.days_active as f64 * 10.0).round() / 10.0
    } else {
        0.0
    };
    result.multi_clauding = detect_multi_clauding(sessions);
    result
}

fn date_prefix(timestamp: &str) -> &str {
    timestamp.split('T').next().unwrap_or_default()
}

fn timestamp_millis(value: &str) -> Option<i64> {
    time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
        .ok()
        .and_then(|timestamp| {
            i64::try_from(timestamp.unix_timestamp_nanos().div_euclid(1_000_000)).ok()
        })
}

fn local_hour(value: &str) -> Option<u32> {
    use chrono::Timelike;
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|timestamp| timestamp.with_timezone(&chrono::Local).hour())
}

fn timestamp_string(milliseconds: i64) -> String {
    time::OffsetDateTime::from_unix_timestamp_nanos(milliseconds as i128 * 1_000_000)
        .ok()
        .and_then(|timestamp| {
            timestamp
                .format(&time::macros::format_description!(
                    "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
                ))
                .ok()
        })
        .unwrap_or_default()
}

/// Legacy header/summary text (`insights.ts:3102-3153`), followed by the
/// aggregate sections the HTML renderer would otherwise carry.
fn render_report(data: &AggregatedData, projects_dir: &Path) -> String {
    let stats = stats_line(data);
    let range = date_range(data);
    let mut lines = vec![
        "# Claude Code Insights".to_owned(),
        String::new(),
        stats,
        range,
        String::new(),
        "## Overview".to_owned(),
        format!("Sessions analyzed: {}", data.total_sessions),
        format!("Sessions scanned: {}", data.total_sessions_scanned),
        format!("Messages: {}", data.total_messages),
        format!("Duration: {:.1}h", data.total_duration_hours),
        format!(
            "Tokens: {} input / {} output",
            data.total_input_tokens, data.total_output_tokens
        ),
        format!("Active days: {}", data.days_active),
        format!("Messages/day: {:.1}", data.messages_per_day),
        format!(
            "Lines: +{} / -{} across {} files",
            data.total_lines_added, data.total_lines_removed, data.total_files_modified
        ),
        format!("Tool errors: {}", data.total_tool_errors),
        format!("User interruptions: {}", data.total_interruptions),
        format!("Git pushes: {}", data.git_pushes),
        format!(
            "Sessions using agents: {} · MCP: {} · web search: {} · web fetch: {}",
            data.sessions_using_task_agent,
            data.sessions_using_mcp,
            data.sessions_using_web_search,
            data.sessions_using_web_fetch
        ),
    ];
    if !data.user_response_times.is_empty() {
        lines.push(format!(
            "Response time: median {:.1}s / avg {:.1}s",
            data.median_response_time, data.avg_response_time
        ));
    }
    if let Some(hour) = peak_hour(&data.message_hours) {
        lines.push(format!("Peak hour: {hour}:00-{}:00", hour + 1));
    }
    // Legacy's Multi-Clauding card (`insights.ts:2553-2584`).
    lines.push(String::new());
    lines.push("## Multi-Clauding (Parallel Sessions)".to_owned());
    if data.multi_clauding.overlap_events == 0 {
        lines.push(
            "No parallel session usage detected. You typically work with one Claude Code \
             session at a time."
                .to_owned(),
        );
    } else {
        lines.push(format!(
            "Overlap events: {}",
            data.multi_clauding.overlap_events
        ));
        lines.push(format!(
            "Sessions involved: {}",
            data.multi_clauding.sessions_involved
        ));
        // Legacy shows `Math.round(100 * during / total)`, 0 when empty.
        let percent = if data.total_messages == 0 {
            0
        } else {
            (100.0 * data.multi_clauding.user_messages_during as f64 / data.total_messages as f64)
                .round() as u64
        };
        lines.push(format!(
            "Of messages: {percent}% ({} of {})",
            data.multi_clauding.user_messages_during, data.total_messages
        ));
        lines.push(
            "You run multiple Claude Code sessions simultaneously. Multi-clauding is detected \
             when sessions overlap in time, suggesting parallel workflows."
                .to_owned(),
        );
    }
    if data.total_sessions == 0 {
        lines.push(format!(
            "No substantive sessions found under {}.",
            projects_dir.display()
        ));
    }
    push_counts(&mut lines, "## Projects", &data.projects);
    push_counts(&mut lines, "## Tools", &data.tool_counts);
    push_language_counts(&mut lines, "## Languages", data);
    push_counts(&mut lines, "## Tool errors", &data.tool_error_categories);
    if !data.session_summaries.is_empty() {
        lines.push(String::new());
        lines.push("## Sessions".to_owned());
        for summary in &data.session_summaries {
            lines.push(format!(
                "- {} · {} · {}",
                summary.date, summary.id, summary.summary
            ));
        }
    }
    lines.push(String::new());
    lines.push("## Not generated in this build".to_owned());
    lines.push(
        "Facet extraction (goal, outcome, satisfaction, friction), the narrative insight \
         sections, and the HTML/diff report need the legacy analytics backend and are not \
         produced by the Rust CLI. This aggregate text report is the first-stage port of \
         src/commands/insights.ts."
            .to_owned(),
    );
    lines.join("\n")
}

fn peak_hour(hours: &[u32]) -> Option<u32> {
    let mut counts: BTreeMap<u32, u32> = BTreeMap::new();
    for hour in hours {
        *counts.entry(*hour).or_default() += 1;
    }
    counts
        .into_iter()
        .max_by_key(|(hour, count)| (*count, std::cmp::Reverse(*hour)))
        .map(|(hour, _)| hour)
}

fn push_language_counts(lines: &mut Vec<String>, heading: &str, data: &AggregatedData) {
    let entries = ordered_top_languages(data, 15);
    if entries.is_empty() {
        return;
    }
    lines.push(String::new());
    lines.push(heading.to_owned());
    for (name, count) in &entries {
        lines.push(format!("- {name}: {count}"));
    }
}

fn push_counts(lines: &mut Vec<String>, heading: &str, counts: &BTreeMap<String, u64>) {
    if counts.is_empty() {
        return;
    }
    let mut entries = counts.iter().collect::<Vec<_>>();
    entries.sort_by(|left, right| right.1.cmp(left.1).then_with(|| left.0.cmp(right.0)));
    lines.push(String::new());
    lines.push(heading.to_owned());
    for (name, count) in entries.iter().take(15) {
        lines.push(format!("  {name}: {count}"));
    }
    if entries.len() > 15 {
        lines.push(format!("  ({} more)", entries.len() - 15));
    }
}

/// JS `toLocaleString()`'s thousands separators for the report header.
fn group_thousands(value: u64) -> String {
    let digits = value.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, character) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(character);
    }
    grouped
}
