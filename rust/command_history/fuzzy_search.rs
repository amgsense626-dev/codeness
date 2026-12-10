//! Fuzzy search implementation for command history.

use anyhow::Result;

use super::database::CommandEntry;

/// Options for fuzzy search.
#[derive(Clone, Debug)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SearchOptions {
    pub limit: usize,
    pub only_success: bool,
    pub only_failed: bool,
    pub min_score: f64,
}

impl SearchOptions {
    /// Create default search options with limit.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn with_limit(limit: usize) -> Self {
        Self {
            limit,
            ..Default::default()
        }
    }
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            limit: 50,
            only_success: false,
            only_failed: false,
            min_score: 0.0,
        }
    }
}

/// Filter by known exit status when requested. Empty queries keep input order;
/// nonempty queries rank positive matches that meet the minimum score.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn filter_and_rank(
    entries: Vec<CommandEntry>,
    query: &str,
    options: SearchOptions,
) -> Result<Vec<CommandEntry>> {
    let entries = entries.into_iter().filter(|entry| {
        (!options.only_success || entry.exit_code == Some(0))
            && (!options.only_failed || entry.exit_code.is_some_and(|code| code != 0))
    });
    if query.is_empty() {
        return Ok(entries.take(options.limit).collect());
    }

    let mut scored: Vec<_> = entries
        .filter_map(|entry| {
            let score = fuzzy_match(&entry.command, query);
            (score > 0.0 && score >= options.min_score).then_some((entry, score))
        })
        .collect();

    // Sort by score descending, then by timestamp descending
    scored.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap()
            .then_with(|| b.0.timestamp.cmp(&a.0.timestamp))
    });

    Ok(scored
        .into_iter()
        .take(options.limit)
        .map(|(entry, _)| entry)
        .collect())
}

/// Compute fuzzy match score between command and query.
/// Returns 0.0 for no match, higher values for better matches.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn fuzzy_match(command: &str, query: &str) -> f64 {
    let command_lower = command.to_lowercase();
    let query_lower = query.to_lowercase();

    // Exact match gets highest score
    if command_lower == query_lower {
        return 100.0;
    }

    // Prefix match gets high score
    if command_lower.starts_with(&query_lower) {
        return 90.0;
    }

    // Contains match gets medium score
    if command_lower.contains(&query_lower) {
        return 70.0;
    }

    // Fuzzy character-by-character matching (fzf-style)
    let score = fuzzy_score(&command_lower, &query_lower);
    if score > 0.0 {
        return score;
    }

    0.0
}

/// Calculate fuzzy match score using sequential character matching.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn fuzzy_score(text: &str, pattern: &str) -> f64 {
    let text_chars: Vec<char> = text.chars().collect();
    let pattern_chars: Vec<char> = pattern.chars().collect();

    if pattern_chars.is_empty() {
        return 100.0;
    }

    let mut text_idx = 0;
    let mut pattern_idx = 0;
    let mut matches = 0;
    let mut consecutive = 0;
    let mut bonus = 0.0;

    while text_idx < text_chars.len() && pattern_idx < pattern_chars.len() {
        if text_chars[text_idx] == pattern_chars[pattern_idx] {
            matches += 1;
            consecutive += 1;
            pattern_idx += 1;

            // Bonus for consecutive matches
            if consecutive > 1 {
                bonus += consecutive as f64 * 2.0;
            }

            // Bonus for matching at word boundaries
            if text_idx == 0 || text_chars[text_idx - 1] == ' ' || text_chars[text_idx - 1] == '-' {
                bonus += 10.0;
            }
        } else {
            consecutive = 0;
        }
        text_idx += 1;
    }

    // All pattern characters must match
    if pattern_idx < pattern_chars.len() {
        return 0.0;
    }

    // Calculate score based on match ratio and bonuses
    let match_ratio = matches as f64 / pattern_chars.len() as f64;
    let length_penalty = pattern_chars.len() as f64 / text_chars.len() as f64;

    (match_ratio * 50.0 + bonus) * length_penalty
}

/// Public search function wrapper.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn fuzzy_search(entries: Vec<CommandEntry>, query: &str) -> Vec<CommandEntry> {
    filter_and_rank(entries, query, SearchOptions::default()).unwrap_or_default()
}































































































































 
