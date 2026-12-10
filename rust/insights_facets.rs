//! Facet *extraction* half of `/insights`, ported from
//! `src/commands/insights.ts:430-456`, `:831-868`, `:1001-1055`, `:3184-3198`.
//!
//! Legacy makes one analysis-model call per substantive session with no cached
//! facets: it formats the transcript (`formatTranscriptForFacets`), prepends
//! [`FACET_EXTRACTION_PROMPT`] and appends a JSON schema, then greps the first
//! `{` through the last `}` out of the reply and validates it. Any failure —
//! transport, unparseable text, a reply that misses
//! [`super::is_valid_session_facets`] — yields `null` for that session and is
//! never fatal (`insights.ts:1044-1053`).
//!
//! This module keeps the provider out: [`extract_facets`] takes the model call
//! as a `&mut dyn FnMut(&str) -> Result<String>` seam, so a caller wires
//! `queryWithModel` around it and the tests use a closure. Nothing here reads
//! or writes `<usage-data>/facets`; [`super::read_cached_facets`] still owns
//! the cache side.
//!
//! Known divergences from legacy:
//! - Legacy accepts any non-null `typeof object` for the three count maps, so
//!   an array passes `isValidSessionFacets`; [`parse_facets`] reuses the same
//!   validator, but its count collector keeps only integer entries, so a
//!   non-numeric count is dropped rather than turned into `NaN` downstream.
//! - Legacy slices transcripts by UTF-16 code units (`String.prototype.slice`);
//!   [`format_transcript`] truncates by `char`, so an astral character counts
//!   once instead of twice. The caps (500 user / 300 assistant) match.
//! - Legacy summarizes transcripts above 30k chars with extra model calls
//!   (`insights.ts:870-939`); this port sends [`FacetRequest::transcript`]
//!   as given and leaves chunked summarization to the caller.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::session_jsonl::{EntryKind, LegacyTranscript, TranscriptBlock};

/// Legacy `FACET_EXTRACTION_PROMPT` (`insights.ts:430-456`), including its
/// trailing `SESSION:\n` so the transcript follows on the next line.
pub const FACET_EXTRACTION_PROMPT: &str =
    "Analyze this Claude Code session and extract structured facets.

CRITICAL GUIDELINES:

1. **goal_categories**: Count ONLY what the USER explicitly asked for.
   - DO NOT count Claude's autonomous codebase exploration
   - DO NOT count work Claude decided to do on its own
   - ONLY count when user says \"can you...\", \"please...\", \"I need...\", \"let's...\"

2. **user_satisfaction_counts**: Base ONLY on explicit user signals.
   - \"Yay!\", \"great!\", \"perfect!\" → happy
   - \"thanks\", \"looks good\", \"that works\" → satisfied
   - \"ok, now let's...\" (continuing without complaint) → likely_satisfied
   - \"that's not right\", \"try again\" → dissatisfied
   - \"this is broken\", \"I give up\" → frustrated

3. **friction_counts**: Be specific about what went wrong.
   - misunderstood_request: Claude interpreted incorrectly
   - wrong_approach: Right goal, wrong solution method
   - buggy_code: Code didn't work correctly
   - user_rejected_action: User said no/stop to a tool call
   - excessive_changes: Over-engineered or changed too much

4. If very short or just warmup, use warmup_minimal for goal_category

SESSION:
";

/// The schema legacy appends after the transcript (`insights.ts:1012-1024`).
const FACET_RESPONSE_SCHEMA: &str = r#"RESPOND WITH ONLY A VALID JSON OBJECT matching this schema:
{
  "underlying_goal": "What the user fundamentally wanted to achieve",
  "goal_categories": {"category_name": count, ...},
  "outcome": "fully_achieved|mostly_achieved|partially_achieved|not_achieved|unclear_from_transcript",
  "user_satisfaction_counts": {"level": count, ...},
  "claude_helpfulness": "unhelpful|slightly_helpful|moderately_helpful|very_helpful|essential",
  "session_type": "single_task|multi_task|iterative_refinement|exploration|quick_question",
  "friction_counts": {"friction_type": count, ...},
  "friction_detail": "One sentence describing friction or empty",
  "primary_success": "none|fast_accurate_search|correct_code_edits|good_explanations|proactive_help|multi_file_changes|good_debugging",
  "brief_summary": "One sentence: what user wanted and whether they got it"
}"#;

/// Legacy caps one formatted user message at 500 chars and one assistant
/// message at 300 (`insights.ts:845-858`).
const MAX_USER_CHARS: usize = 500;
const MAX_ASSISTANT_CHARS: usize = 300;

/// What one extraction call needs: the session id (written back into
/// [`FacetResult`] like legacy's `{ ...parsed, session_id }`) and the formatted
/// transcript.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FacetRequest {
    pub session_id: String,
    /// `formatTranscriptForFacets` output: the `Session:`/`Date:`/`Project:`/
    /// `Duration:` header plus `[User]`/`[Assistant]`/`[Tool: name]` lines.
    pub transcript: String,
}

impl FacetRequest {
    pub fn new(session_id: impl Into<String>, transcript: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            transcript: transcript.into(),
        }
    }

    /// [`format_transcript`] with the header fields taken from a session meta.
    pub fn from_transcript(
        session_id: &str,
        start_time: &str,
        project_path: &str,
        duration_minutes: i64,
        transcript: &LegacyTranscript,
    ) -> Self {
        Self::new(
            session_id,
            format_transcript(
                session_id,
                start_time,
                project_path,
                duration_minutes,
                transcript,
            ),
        )
    }

    /// Legacy's `FACET_EXTRACTION_PROMPT + transcript + schema` prompt
    /// (`insights.ts:1010-1024`).
    pub fn prompt(&self) -> String {
        format!(
            "{FACET_EXTRACTION_PROMPT}{}\n\n{FACET_RESPONSE_SCHEMA}",
            self.transcript
        )
    }
}

/// Legacy `SessionFacets` (`insights.ts:260-273`). Field order matches the
/// object legacy writes to `<usage-data>/facets/<session_id>.json`, so a
/// serialized [`FacetResult`] stays readable by [`super::read_cached_facets`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FacetResult {
    pub session_id: String,
    pub underlying_goal: String,
    #[serde(default)]
    pub goal_categories: BTreeMap<String, u64>,
    pub outcome: String,
    #[serde(default)]
    pub user_satisfaction_counts: BTreeMap<String, u64>,
    #[serde(default)]
    pub claude_helpfulness: String,
    #[serde(default)]
    pub session_type: String,
    #[serde(default)]
    pub friction_counts: BTreeMap<String, u64>,
    #[serde(default)]
    pub friction_detail: String,
    #[serde(default)]
    pub primary_success: String,
    pub brief_summary: String,
    /// Optional in legacy (`insights.ts:272`); absent and `[]` stay distinct.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_instructions_to_claude: Option<Vec<String>>,
}

/// Extract facets for every request, in legacy's 50-wide fan-out
/// (`insights.ts:2952-2970`), returning one answer per request in input order.
///
/// Each element is `None` when the seam returned an error or the reply failed
/// [`parse_facets`]; one bad session never affects the others, matching
/// legacy's per-session `catch` (`insights.ts:1051-1054`).
pub fn extract_facets(
    call: super::ModelCall<'_>,
    sessions: &[FacetRequest],
) -> Vec<Option<FacetResult>> {
    super::parallel_map(sessions, super::FACET_CONCURRENCY, |session| {
        extract_one(call, session)
    })
}

/// One session's extraction. The prompt is built even when the transcript is
/// empty: legacy would still ask the model, and the reply is judged on its own.
pub fn extract_one(call: super::ModelCall<'_>, session: &FacetRequest) -> Option<FacetResult> {
    let response = call(&session.prompt()).ok()?;
    parse_facets(&session.session_id, &response)
}

/// Parse a model reply the way `extractFacetsFromAPI` does
/// (`insights.ts:1041-1050`): take the greedy `{...}` slice, parse it, require
/// [`super::is_valid_session_facets`], then stamp the real session id.
pub fn parse_facets(session_id: &str, response: &str) -> Option<FacetResult> {
    let snippet = json_object_slice(response)?;
    let value = serde_json::from_str::<serde_json::Value>(snippet).ok()?;
    if !super::is_valid_session_facets(&value) {
        return None;
    }
    Some(FacetResult {
        session_id: session_id.to_owned(),
        underlying_goal: string_field(&value, "underlying_goal"),
        goal_categories: count_map(value.get("goal_categories")),
        outcome: string_field(&value, "outcome"),
        user_satisfaction_counts: count_map(value.get("user_satisfaction_counts")),
        claude_helpfulness: string_field(&value, "claude_helpfulness"),
        session_type: string_field(&value, "session_type"),
        friction_counts: count_map(value.get("friction_counts")),
        friction_detail: string_field(&value, "friction_detail"),
        primary_success: string_field(&value, "primary_success"),
        brief_summary: string_field(&value, "brief_summary"),
        user_instructions_to_claude: value
            .get("user_instructions_to_claude")
            .and_then(serde_json::Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect()
            }),
    })
}

/// `text.match(/\{[\s\S]*\}/)` (`insights.ts:1044`): the first `{` through the
/// last `}`, so prose or a markdown fence around the object is tolerated.
fn json_object_slice(text: &str) -> Option<&str> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    (start < end).then(|| &text[start..=end])
}

fn string_field(value: &serde_json::Value, key: &str) -> String {
    value
        .get(key)
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// Legacy's `safeEntries` rollup later does `count > 0` on each entry; keep only
/// integer counts so a stray string or float cannot poison the aggregate.
fn count_map(value: Option<&serde_json::Value>) -> BTreeMap<String, u64> {
    value
        .and_then(serde_json::Value::as_object)
        .map(|object| {
            object
                .iter()
                .filter_map(|(name, count)| Some((name.clone(), count.as_u64()?)))
                .collect()
        })
        .unwrap_or_default()
}

/// `formatTranscriptForFacets` (`insights.ts:831-868`).
pub fn format_transcript(
    session_id: &str,
    start_time: &str,
    project_path: &str,
    duration_minutes: i64,
    transcript: &LegacyTranscript,
) -> String {
    let mut lines = vec![
        format!("Session: {}", short_session_id(session_id)),
        format!("Date: {start_time}"),
        format!("Project: {project_path}"),
        format!("Duration: {duration_minutes} min"),
        String::new(),
    ];
    for entry in &transcript.entries {
        match entry.kind {
            EntryKind::User => {
                for block in &entry.blocks {
                    if let TranscriptBlock::Text { text } = block {
                        lines.push(format!("[User]: {}", truncate_chars(text, MAX_USER_CHARS)));
                    }
                }
            }
            EntryKind::Assistant => {
                for block in &entry.blocks {
                    match block {
                        TranscriptBlock::Text { text } => lines.push(format!(
                            "[Assistant]: {}",
                            truncate_chars(text, MAX_ASSISTANT_CHARS)
                        )),
                        TranscriptBlock::ToolUse { name, .. } => {
                            lines.push(format!("[Tool: {name}]"))
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    lines.join("\n")
}

fn short_session_id(session_id: &str) -> String {
    session_id.chars().take(8).collect()
}

fn truncate_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}










































































































































































































































































































































































































































































































































































 
