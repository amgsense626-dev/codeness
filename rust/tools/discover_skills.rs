//! `discover_skills`: on-demand skill search for the model.
//!
//! Ported from `src/tools/DiscoverSkillsTool/prompt.ts` (the only surviving
//! file: `DISCOVER_SKILLS_TOOL_NAME = 'discover_skills'`) and every file
//! that names it. Legacy wires this tool in three places, all measured:
//!
//! * `src/constants/prompts.ts:86-91` gates the name on
//!   `feature('EXPERIMENTAL_SKILL_SEARCH')` — a bun:bundle build-time flag,
//!   resolved false in the restored build, so the tool is dispatch-capable
//!   but never advertised, exactly like `send_user_file` / `Brief` / `Sleep`
//!   / `Cron` / `Tungsten`. `definitions()` therefore does not carry it.
//! * `src/constants/prompts.ts:333-341` `getDiscoverSkillsGuidance()` states
//!   the contract the model sees: discover on a mid-task pivot, an unusual
//!   workflow, or a multi-step plan, with "a specific description of what
//!   you're doing", and "Skills already visible or loaded are filtered
//!   automatically".
//! * `src/services/skillSearch/localSearch.ts` — the local index the search
//!   runs over — and `src/commands.ts:535`'s note that the index is "a
//!   separate memoization layer built ON TOP of getSkillToolCommands /
//!   getCommands" — are restored as one-line stubs (`localSkillSearch`
//!   returns `[]`), so the search semantics below are implemented against
//!   the Rust skill index that already exists: [`SkillSources`] (the
//!   disk-discovered set, first-wins by directory order) plus the bundled
//!   registry ([`crate::skills::bundled_skills`]). No legacy search bytes
//!   exist in this tree; scoring is a deterministic, documented local
//!   heuristic, not a claimed legacy reproduction.
//!
//! Input is a single required `query` string (the description of what the
//! model is about to do). The result lists matches as
//! `- <name>: <description>` lines plus an optional `when_to_use` hint,
//! sorted deterministically by score (descending) then name, so repeated
//! calls over the same index return identical text. An empty result is a
//! success with legacy's no-match sentence, not an error — the model should
//! not be pushed to guess.

use anyhow::{Result, bail};
use serde_json::{Value, json};

/// Legacy wire name. `src/tools/DiscoverSkillsTool/prompt.ts:1`:
/// `export const DISCOVER_SKILLS_TOOL_NAME = 'discover_skills'`.
pub const DISCOVER_SKILLS_TOOL_NAME: &str = "discover_skills";

/// The build feature that gates registration
/// (`src/constants/prompts.ts:86`). Resolved false in this build, so the
/// tool is dispatch-capable but unadvertised.
pub const FEATURE_GATE: &str = "EXPERIMENTAL_SKILL_SEARCH";

/// Required input keys: the single `query` string.
pub const REQUIRED_FIELDS: &[&str] = &["query"];
/// Optional input keys: none.
pub const OPTIONAL_FIELDS: &[&str] = &[];

/// Legacy `getDiscoverSkillsGuidance()` (`src/constants/prompts.ts:338`),
/// verbatim — the model-facing description of when to call this tool.
pub const DESCRIPTION: &str = "Relevant skills are automatically surfaced each turn as \"Skills relevant to your task:\" reminders. If you're about to do something those don't cover — a mid-task pivot, an unusual workflow, a multi-step plan — call discover_skills with a specific description of what you're doing. Skills already visible or loaded are filtered automatically. Skip this if the surfaced skills already cover your next action.";

pub const SEARCH_HINT: &str = "search for a skill that matches your current action";

/// Default ceiling on returned matches. Keeps a keyword that matches every
/// skill from flooding the result.
pub const DEFAULT_MAX_RESULTS: usize = 10;

fn is_concurrency_safe() -> bool {
    true
}

fn is_read_only_flag() -> bool {
    true
}

/// One searchable skill: the identity, the description the model reads, and
/// the optional discovery hint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillCandidate {
    pub name: String,
    pub description: String,
    pub when_to_use: Option<String>,
}

impl SkillCandidate {
    pub fn new(name: String, description: String, when_to_use: Option<String>) -> Self {
        Self {
            name,
            description,
            when_to_use,
        }
    }
}

/// Score one candidate against the query terms. Higher is better; 0 means
/// no overlap and the candidate is dropped.
///
/// * each occurrence of a term in the **name** scores 8,
/// * each occurrence in the **description** scores 3,
/// * each occurrence in the **when_to_use** hint scores 2.
///
/// The name weight makes an exact skill-name hit outrank description
/// mentions, which is the model-facing priority: the user said which skill
/// they mean.
fn score(candidate: &SkillCandidate, terms: &[String]) -> u32 {
    if terms.is_empty() {
        return 0;
    }
    let name_lower = candidate.name.to_lowercase();
    let description_lower = candidate.description.to_lowercase();
    let hint_lower = candidate
        .when_to_use
        .as_deref()
        .unwrap_or_default()
        .to_lowercase();
    let mut total = 0u32;
    for term in terms {
        total += 8 * count_occurrences(&name_lower, term);
        total += 3 * count_occurrences(&description_lower, term);
        total += 2 * count_occurrences(&hint_lower, term);
    }
    total
}

/// Count non-overlapping occurrences of `term` in `text`, both lowercased.
fn count_occurrences(text: &str, term: &str) -> u32 {
    if term.is_empty() || text.is_empty() {
        return 0;
    }
    text.match_indices(term).count() as u32
}

/// Split the query into lowercase alphanumeric terms. Punctuation and
/// whitespace separate terms; a term shorter than two characters is dropped.
fn query_terms(query: &str) -> Vec<String> {
    query
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|term| term.len() >= 2)
        .map(str::to_owned)
        .collect()
}

/// Rank candidates against the query: drop zero scores, sort score
/// descending then name ascending, truncate to the cap.
fn rank(candidates: &[SkillCandidate], query: &str, max_results: usize) -> Vec<SkillCandidate> {
    let terms = query_terms(query);
    let mut scored: Vec<(u32, &SkillCandidate)> = candidates
        .iter()
        .map(|candidate| (score(candidate, &terms), candidate))
        .filter(|(score, _)| *score > 0)
        .collect();
    scored.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| left.1.name.cmp(&right.1.name))
    });
    scored
        .into_iter()
        .take(max_results)
        .map(|(_, candidate)| candidate.clone())
        .collect()
}

/// Deduplicate by name, keeping the first entry — the same first-wins rule
/// [`SkillSources::discover`] applies to disk skills.
fn dedup(candidates: Vec<SkillCandidate>) -> Vec<SkillCandidate> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for candidate in candidates {
        if seen.insert(candidate.name.clone()) {
            out.push(candidate);
        }
    }
    out
}

/// Build the full candidate list: bundled skills first, then disk skills
/// ([`SkillDefinition`]) in their discovery order.
pub fn candidates_from(
    bundled: Vec<SkillCandidate>,
    disk: Vec<crate::tools::skill::SkillDefinition>,
) -> Vec<SkillCandidate> {
    let mut candidates = bundled;
    for skill in disk {
        candidates.push(SkillCandidate::new(
            skill.name.clone(),
            skill.description.clone(),
            skill.when_to_use.clone(),
        ));
    }
    dedup(candidates)
}

/// Execute a `discover_skills` call against the supplied candidate set.
///
/// `query` is required and must be a non-empty string after trimming. The
/// result text is one `- <name>: <description>` line per match, with the
/// `when_to_use` hint appended as ` - when to use: <hint>` when present. No
/// matches is a successful empty answer so the model keeps working rather
/// than guessing.
pub fn execute(input: &Value, candidates: &[SkillCandidate]) -> Result<String> {
    super::workspace::Workspace::validate_input(input, REQUIRED_FIELDS, OPTIONAL_FIELDS)?;
    let query = super::workspace::Workspace::input_str(input, "query")?;
    let query = query.trim();
    if query.is_empty() {
        bail!("discover_skills requires a non-empty query");
    }
    let matches = rank(candidates, query, DEFAULT_MAX_RESULTS);
    if matches.is_empty() {
        return Ok("No matching skills found".to_owned());
    }
    Ok(matches
        .iter()
        .map(|candidate| {
            let mut line = format!("- {}: {}", candidate.name, candidate.description.trim());
            if let Some(hint) = candidate
                .when_to_use
                .as_deref()
                .map(str::trim)
                .filter(|hint| !hint.is_empty())
            {
                line.push_str(" - when to use: ");
                line.push_str(hint);
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

/// Advertised definition for a host layer that opts in (the
/// `EXPERIMENTAL_SKILL_SEARCH` gate lives in `main.rs`, not here —
/// `definitions()` is not extended).
pub fn definition() -> super::ToolDefinition {
    super::ToolDefinition::new(DISCOVER_SKILLS_TOOL_NAME, DESCRIPTION, input_schema())
}

/// The `searchHint` (legacy `discover_skills` prompt module) for a caller that
/// builds the session's [`crate::tools::tool_search::SearchableTool`] pool.
/// `ToolDefinition` is the wire shape and carries no hint; the hint lives on the
/// searchable projection, exactly as legacy keeps them on different objects.
pub fn searchable() -> crate::tools::tool_search::SearchableTool {
    crate::tools::tool_search::SearchableTool::new(DISCOVER_SKILLS_TOOL_NAME, DESCRIPTION)
        .with_search_hint(SEARCH_HINT)
}

fn input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "query": {"type": "string", "description": "A specific description of what you are about to do, e.g. \"commit these changes\" or \"debug a failing test\""}
        },
        "required": ["query"],
        "additionalProperties": false
    })
}

pub(crate) fn is_concurrency_safe_tool() -> bool {
    is_concurrency_safe()
}

pub(crate) fn is_read_only_tool() -> bool {
    is_read_only_flag()
}





















































































































 
