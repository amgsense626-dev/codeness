//! Session-list data core for the legacy `/resume` LogSelector
//! (`src/components/LogSelector.tsx`) and the underlying log-list
//! plumbing it renders (`src/types/logs.ts`, `src/utils/log.ts`,
//! `src/utils/format.ts`).
//!
//! This module is the **data core** for the `/resume` picker. The
//! interactive overlay lives in `rust/tty.rs`
//! ([`SessionPickerState`](crate::tty::SessionPickerState)); it mounts
//! from the slash dispatch, renders through
//! [`entries_from_session_summaries`] / [`format_log_metadata`] /
//! [`tag_tabs`] / [`filter_sessions_by_title_query`], renames through
//! `InteractiveRequest::RenameSession` (the `saveCustomTitle` arm at
//! `LogSelector.tsx:739-762`), and restores by dispatching the existing
//! `Action::Resume(Some(id))` host request.
//!
//! What is measured absent rather than unported:
//! `isDeepSearchEnabled` and `isAgenticSearchEnabled` are `false` in this
//! build (`LogSelector.tsx:172`, `:192`). The `Ctrl+B` branch filter has both
//! halves of its predicate: [`crate::session::SessionMetadata`] records
//! `git_branch` at creation and [`filter_sessions_by_branch`] applies the
//! strict equality. The `Ctrl+W` worktree filter is wired through
//! [`filter_sessions_by_worktree`]: the picker stores the current cwd and
//! whether the repository has more than one worktree
//! ([`crate::list_sessions::get_worktree_paths_portable`]), and until
//! `Ctrl+W` shows all worktrees a row is visible only when its recorded
//! `projectPath` equals that cwd (`LogSelector.tsx:400-417`). The
//! `TreeSelect` fork groups cannot produce a group row even in legacy: both
//! resume loaders call `deduplicateLogsBySessionId`
//! (`src/utils/sessionStorage.ts:4086`, `:4226`, `:5001-5014`) before
//! `LogSelector` sees the list, so `groupLogsBySessionId`
//! (`LogSelector.tsx:1544-1561`) always receives one entry per session id.
//! [`group_indices_by_session_id`] ports that grouping exactly for any caller
//! whose list is not unique.
//!
//! What remains pure data here carries several legacy quirks the port
//! must not smooth over:
//!
//! * `sortLogs` (`src/types/logs.ts:319-330`) sorts modified newest
//!   first and breaks ties on created newest first; a `None` mtime
//!   compares as 0, exactly like [`sort_session_files`].
//! * `getLogDisplayTitle` (`src/utils/log.ts:30-58`) is a strict `||`
//!   chain, not `??`: title fields it tries are
//!   `agentName → customTitle → summary → stripped firstPrompt`, so a
//!   zero-length `agentName` falls through to `customTitle` (JS
//!   `""` is falsy). The autonomous-prompt arm is reached **after**
//!   the stripped first prompt even when `useFirstPrompt` is falsy,
//!   so a `<tick>` prompt with no other title renders exactly
//!   `"Autonomous session"`, while a `<tick>` prompt plus a summary
//!   renders the summary (earlier in the chain). Command-only prompts
//!   (`/clear`) fall through because `stripDisplayTagsAllowEmpty`
//!   yields `""` for tag-wrapped content.
//! * The title filter (`LogSelector.tsx:421-442`) is a literal
//!   case-insensitive `includes`, not fuzzy: `Fuse` is only wired
//!   into the dead deep-search effect (`isDeepSearchEnabled = false`),
//!   so the visible search is `displayedTitle.includes(query) ||
//!   branch.includes(query) || tag.includes(query) ||
//!   prInfo.includes(query)` with `prInfo` exactly
//!   `` `pr #${prNumber} ${prRepository ?? ""}` `` (note: `undefined`
//!   renders as the empty string, not `"undefined"`).
//! * `groupLogsBySessionId` (`:1544-1562`) inserts in filter order and
//!   returns a `Map` (insertion-ordered iteration), sorting *within*
//!   each group newest-first but never sorting the groups themselves.
//! * `getUniqueTags` (`:1566-1573`) collects first-seen order then
//!   sorts with `localeCompare` — so `"Zebra"` sorts before `"apple"`
//!   (case-insensitive primary ordering, unlike Rust's `str::Ord`).
//! * `formatLogMetadata` (`src/utils/format.ts:203-233`) renders the
//!   relative time in **`short`** style via `Intl.RelativeTimeFormat`
//!   (`5 seconds ago`, `2 hours ago`, `1 day ago`), joined with `" · "`
//!   and the optional `#tag` / `@agent` / `owner#N` tails — not the
//!   narrow `5s ago` form `ResumeTask` uses. The port implements the
//!   long table from a Bun probe of `Intl` (below) rather than depending
//!   on a Rust Intl crate. `style: 'short'` falls through to the long
//!   formatter for every unit of one second or more.

use std::collections::BTreeMap;
use std::collections::HashSet;

use crate::session_jsonl::{LegacySessionFile, LiteSessionMetadata};

/// Constant budget constants from `LogSelector.tsx:71-77`, kept as
/// named constants so the future interactive port shares the same
/// arithmetic. `DEEP_SEARCH_ENABLED` is the value of
/// `isDeepSearchEnabled` (`:172`) — `false` in the legacy tree — and
/// `AGENTIC_SEARCH_ENABLED` is `isAgenticSearchEnabled` (`:192`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const DEEP_SEARCH_ENABLED: bool = false;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const AGENTIC_SEARCH_ENABLED: bool = false;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const DEEP_SEARCH_MAX_MESSAGES: usize = 2000;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const DEEP_SEARCH_CROP_SIZE: usize = 1000;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const DEEP_SEARCH_MAX_TEXT_LENGTH: usize = 50_000;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const DATE_TIE_THRESHOLD_MS: u64 = 60_000;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const SNIPPET_CONTEXT_CHARS: usize = 50;

/// The title-search predicate, `LogSelector.tsx:428-434`.
///
/// `query` is the *already-lowercased* caller query; the three
/// lower-cased fields are built the same way legacy builds them
/// (`getLogDisplayTitle(log).toLowerCase()`, `(gitBranch ?? "").toLowerCase()`,
/// `(tag ?? "").toLowerCase()`, and `prInfo` lower-cased after
/// formatting). `prInfo` is exactly `` `pr #${prNumber}
/// ${prRepository ?? ""}` `` when a PR number is present, `""`
/// otherwise — including the trailing space when the repository is
/// absent, so `pr #12 ` (with trailing space) is the searched
/// string. The port takes `display_title` / `git_branch` / `tag` /
/// `pr_number` / `pr_repository` as arguments rather than a whole
/// log so a caller holding only `LiteSessionMetadata` (or a
/// `LegacySessionFile` + `LiteSessionMetadata` pair from the list
/// builder) can evaluate it without materialising a full
/// `LogOption`.
pub fn title_search_matches(
    query: &str,
    display_title: &str,
    git_branch: Option<&str>,
    tag: Option<&str>,
    pr_number: Option<i64>,
    pr_repository: Option<&str>,
) -> bool {
    let pr_info = match pr_number {
        // Legacy tests `log.prNumber` for truthiness (`LogSelector.tsx:432`):
        // zero hides the field, a negative number would still render.
        Some(n) if n != 0 => format!("pr #{n} {}", pr_repository.unwrap_or("")),
        _ => String::new(),
    };
    display_title.to_lowercase().contains(query)
        || git_branch.unwrap_or("").to_lowercase().contains(query)
        || tag.unwrap_or("").to_lowercase().contains(query)
        || pr_info.to_lowercase().contains(query)
}

/// Filter a session list by the title predicate, preserving input
/// (list-builder) order. An empty query is the legacy fast path:
/// `if (!searchQuery) return baseFilteredLogs` (`:421-423`) — the
/// same slice, not a re-filtered copy.
pub fn filter_sessions_by_title_query(
    sessions: &[LogSessionEntry],
    query: &str,
) -> Vec<LogSessionEntry> {
    if query.is_empty() {
        return sessions.to_vec();
    }
    let lowered = query.to_lowercase();
    sessions
        .iter()
        .filter(|entry| {
            title_search_matches(
                &lowered,
                &entry.display_title,
                entry.git_branch.as_deref(),
                entry.tag.as_deref(),
                entry.pr_number,
                entry.pr_repository.as_deref(),
            )
        })
        .cloned()
        .collect()
}

/// The Ctrl+B predicate (`LogSelector.tsx:380-399`): a strict
/// `log.gitBranch === currentBranch` equality, not the title search's
/// case-insensitive substring. Rows without a recorded branch never match.
pub fn filter_sessions_by_branch(
    sessions: &[LogSessionEntry],
    branch: &str,
) -> Vec<LogSessionEntry> {
    sessions
        .iter()
        .filter(|entry| entry.git_branch.as_deref() == Some(branch))
        .cloned()
        .collect()
}

/// The Ctrl+W predicate (`LogSelector.tsx:400-417`): while the list is scoped
/// to the current worktree, keep only rows whose `projectPath` equals the
/// current cwd (`filter(log => log.projectPath === currentCwd)`).
///
/// [`LogSessionEntry::project_path`] carries the same value in both stores:
/// the transcript's own `cwd` for a legacy row (the walker's project path is
/// the fallback when the file has none) and the recorded working directory
/// for a native row. A row without a project path never matches, which is
/// legacy's `undefined === currentCwd`.
///
/// The comparison normalizes both sides to NFC and, on Windows, lowercases
/// them and unifies path separators. Legacy compares JS strings byte-for-byte, but on Windows `git
/// worktree list` and a transcript's recorded `cwd` can disagree on
/// drive-letter case and separator while naming the same directory; the
/// picker's default view must not hide every row over that spelling.
pub fn filter_sessions_by_worktree(
    sessions: &[LogSessionEntry],
    current_cwd: &str,
) -> Vec<LogSessionEntry> {
    let current = worktree_path_key(current_cwd);
    sessions
        .iter()
        .filter(|entry| {
            entry
                .project_path
                .as_deref()
                .is_some_and(|path| worktree_path_key(path) == current)
        })
        .cloned()
        .collect()
}

/// Normalize a project path for the worktree equality: drop trailing
/// separators, apply NFC, and ignore case on Windows.
fn worktree_path_key(path: &str) -> String {
    let trimmed = path.trim_end_matches(['/', '\\']);
    let normalized = crate::config::normalize_path_nfc(std::path::Path::new(trimmed))
        .to_string_lossy()
        .into_owned();
    if cfg!(windows) {
        normalized.replace('/', "\\").to_lowercase()
    } else {
        normalized
    }
}

/// The `fmt` for `formatRelativeTimeAgo(..., { style: 'short' })`
/// (`src/utils/format.ts:144-197`), past-only surface the log list renders.
///
/// `formatRelativeTime` only uses the hand-abbreviated table for
/// `style === 'narrow'`. In the `short` arm it falls through to
/// `Intl.RelativeTimeFormat('long', 'always')`, so the codeness `/resume` frame
/// says `5 hours ago`, not `5 hr. ago`, and weeks/months/years are long too.
/// The zero/sub-second arm is the one `short` form: `0 sec. ago`.
pub fn format_relative_time_short(delta_seconds: i64) -> String {
    const INTERVALS: [(i64, &str); 7] = [
        (31_536_000, "year"),
        (2_592_000, "month"),
        (604_800, "week"),
        (86_400, "day"),
        (3_600, "hour"),
        (60, "minute"),
        (1, "second"),
    ];
    for (interval_seconds, unit) in INTERVALS {
        // `unsigned_abs`, not `abs`: `i64::MIN.abs()` panics in debug builds.
        if delta_seconds.unsigned_abs() >= interval_seconds as u64 {
            let value = delta_seconds / interval_seconds;
            return if delta_seconds < 0 {
                let count = value.unsigned_abs();
                let suffix = if count == 1 { "" } else { "s" };
                format!("{count} {unit}{suffix} ago")
            } else {
                let suffix = if value == 1 { "" } else { "s" };
                format!("in {value} {unit}{suffix}")
            };
        }
    }
    if delta_seconds <= 0 {
        "0 sec. ago".to_owned()
    } else {
        "in 0 sec.".to_owned()
    }
}

/// `formatLogMetadata` (`src/utils/format.ts:203-233`): the
/// relative time + git branch + size-or-count joined with `" · "`,
/// then the optional `#tag`, `@agentSetting`, and PR tails in that
/// order. The size-or-count arm is `formatFileSize` when a `fileSize`
/// is present, `${messageCount} messages` otherwise; the file-size
/// branch delegates to the shared `attachments` helper, exactly as
/// `resume_task::format_file_size` does, rather than a third copy.
pub fn format_log_metadata(
    modified_ms: u64,
    now_ms: u64,
    git_branch: Option<&str>,
    file_size: Option<u64>,
    message_count: usize,
    tag: Option<&str>,
    agent_setting: Option<&str>,
    pr_number: Option<i64>,
    pr_repository: Option<&str>,
) -> String {
    // Legacy subtracts JS numbers; the i64 cast of an extreme u64 stamp can
    // overflow, so widen the subtraction and clamp back into the formatter's
    // domain instead of panicking in debug builds.
    let delta_ms = (modified_ms as i128) - (now_ms as i128);
    let delta_seconds = (delta_ms / 1000).clamp(i64::MIN as i128, i64::MAX as i128) as i64;
    let size_or_count = match file_size {
        Some(size) => crate::attachments::format_file_size(size as f64),
        None => format!("{message_count} messages"),
    };
    let mut parts: Vec<String> = vec![format_relative_time_short(delta_seconds)];
    if let Some(branch) = git_branch {
        if !branch.is_empty() {
            parts.push(branch.to_owned());
        }
    }
    parts.push(size_or_count);
    let mut out = parts.join(" · ");
    if let Some(tag) = tag {
        if !tag.is_empty() {
            out = format!("{out} · #{tag}");
        }
    }
    if let Some(agent) = agent_setting {
        if !agent.is_empty() {
            out = format!("{out} · @{agent}");
        }
    }
    if let Some(n) = pr_number {
        // `if (log.prNumber)` (`format.ts:228`): truthiness, not `> 0`.
        if n != 0 {
            out = match pr_repository {
                Some(repo) if !repo.is_empty() => format!("{out} · {repo}#{n}"),
                _ => format!("{out} · #{n}"),
            };
        }
    }
    out
}

/// The `getLogDisplayTitle` `||` chain (`src/utils/log.ts:30-58`)
/// over the fields the list builder has. `is_autonomous` is
/// `log.firstPrompt?.startsWith("<tick>")`; `stripped_first_prompt`
/// is `stripDisplayTagsAllowEmpty(log.firstPrompt)` (empty for
/// command-only prompts). The chain is `agentName || customTitle ||
/// summary || (useFirstPrompt ? strippedFirstPrompt : undefined)
/// || defaultTitle || (isAutonomousPrompt ? "Autonomous session"
/// : undefined) || sessionId.slice(0, 8) || ""`, then
/// `stripDisplayTags(title).trim()` — so a zero-length `agentName`
/// falls through (JS `""` is falsy) while a zero-length
/// `customTitle` does not, and an empty final title stays `""`
/// rather than becoming `"Autonomous session"`.
pub fn get_log_display_title(
    agent_name: Option<&str>,
    custom_title: Option<&str>,
    summary: Option<&str>,
    is_autonomous: bool,
    stripped_first_prompt: &str,
    default_title: Option<&str>,
    session_id: Option<&str>,
) -> String {
    let use_first_prompt = !stripped_first_prompt.is_empty() && !is_autonomous;
    let title = [
        agent_name,
        custom_title,
        summary,
        if use_first_prompt {
            Some(stripped_first_prompt)
        } else {
            None
        },
        default_title,
        if is_autonomous {
            Some("Autonomous session")
        } else {
            None
        },
        // `sessionId.slice(0, 8)` (`src/utils/log.ts:54`) counts UTF-16 code
        // units; [utf16_prefix] keeps the visible prefix identical and never
        // splits a character.
        session_id.map(|id| utf16_prefix(id, 8)),
    ]
    .into_iter()
    .flatten()
    .find(|candidate| !candidate.is_empty())
    .unwrap_or("")
    .to_owned();
    crate::bridge_init::strip_display_tags_allow_empty(&title)
}

/// `getLogDisplayTitle`'s `sessionId.slice(0, 8)` (`src/utils/log.ts:54`)
/// counts UTF-16 code units and never splits on byte budget. Take whole
/// characters up to that budget; a surrogate pair that would straddle the
/// cut is dropped rather than split, because a Rust `String` cannot hold a
/// lone surrogate.
fn utf16_prefix(text: &str, max_units: usize) -> &str {
    let mut units = 0;
    let mut end = 0;
    for (offset, ch) in text.char_indices() {
        let width = ch.len_utf16();
        if units + width > max_units {
            break;
        }
        units += width;
        end = offset + ch.len_utf8();
    }
    &text[..end]
}

/// `getLogDisplayTitle` over a [`LiteSessionMetadata`]: `agentName`
/// is absent from lite metadata, so the chain is the same `||`
/// chain over `customTitle → summary → stripped firstPrompt`,
/// with the `"No prompt"` / `"(session)"` lite fallbacks applied
/// by the caller where legacy applies them. Kept thin so a reader
/// of the list builder does not have to tuple-unpack the metadata.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn display_title_for_lite(lite: &LiteSessionMetadata, session_id: &str) -> String {
    let raw_first = lite.first_prompt_or_placeholder();
    let stripped = if raw_first == "No prompt" {
        String::new()
    } else {
        crate::bridge_init::strip_display_tags_allow_empty(raw_first)
    };
    let is_autonomous = raw_first.starts_with("<tick>");
    get_log_display_title(
        None,
        lite.custom_title.as_deref(),
        lite.summary.as_deref(),
        is_autonomous,
        &stripped,
        None,
        Some(session_id),
    )
}

/// `groupLogsBySessionId` (`LogSelector.tsx:1544-1562`): insertion order
/// across groups (`Map` iteration order), newest-first inside each group
/// (`logs.sort((a, b) => b.modified - a.modified)`), and rows without a
/// session id dropped (`if (sessionId)`).
///
/// The Rust analog keeps the first-seen group order explicitly in `order`
/// because a `BTreeMap` would sort the ids. Each group's indices are sorted
/// by `modified_ms` descending with a stable sort — the same tie behaviour
/// as `Array.prototype.sort` on the legacy `Date` values.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn group_indices_by_session_id(sessions: &[LogSessionEntry]) -> Vec<(String, Vec<usize>)> {
    let mut order: Vec<String> = Vec::new();
    let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (idx, entry) in sessions.iter().enumerate() {
        if entry.session_id.is_empty() {
            continue;
        }
        let entry_group = groups.entry(entry.session_id.clone()).or_insert_with(|| {
            order.push(entry.session_id.clone());
            Vec::new()
        });
        entry_group.push(idx);
    }
    order
        .into_iter()
        .filter_map(|id| {
            let mut indices = groups.remove(&id)?;
            indices.sort_by(|a, b| sessions[*b].modified_ms.cmp(&sessions[*a].modified_ms));
            Some((id, indices))
        })
        .collect()
}

/// `getUniqueTags` (`LogSelector.tsx:1566-1573`): first-seen set
/// then `localeCompare` sort. The Rust analog sorts
/// case-insensitively on the *first character's* lower-cased form
/// and secondarily on the full string so `"Zebra"` precedes
/// `"apple"` — matching `localeCompare`'s case-insensitive primary
/// ordering in en-US for ASCII tags. (Legacy `localeCompare`
/// without a locale uses the runtime default, which for the CLI is
/// en-US; the sort below reproduces the observed en-US ASCII
/// behavior rather than `str::Ord`'s byte ordering.)
pub fn unique_tags_sorted(sessions: &[LogSessionEntry]) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut tags: Vec<String> = Vec::new();
    for entry in sessions {
        if let Some(tag) = entry.tag.as_deref() {
            if !tag.is_empty() && seen.insert(tag.to_owned()) {
                tags.push(tag.to_owned());
            }
        }
    }
    tags.sort_by(|a, b| {
        a.to_lowercase()
            .cmp(&b.to_lowercase())
            .then_with(|| a.cmp(b))
    });
    tags
}

/// The `"All"` pseudo-tab prepended when the list carries any tag
/// (`LogSelector.tsx:334-343`): `hasTags ? ["All", ...uniqueTags] :
/// []`. The interactive port shows the tab row iff this returns
/// non-empty.
pub fn tag_tabs(sessions: &[LogSessionEntry]) -> Vec<String> {
    let unique = unique_tags_sorted(sessions);
    if unique.is_empty() {
        Vec::new()
    } else {
        let mut tabs = vec!["All".to_owned()];
        tabs.extend(unique);
        tabs
    }
}

/// `extractSearchableText` (`LogSelector.tsx:1503-1523`): user/
/// assistant content only, string content verbatim, array content
/// blocks joined on `" "` keeping only the `.text` blocks (thinking
/// blocks and tool names are dropped). The Rust analog is over the
/// entry's text blocks as extracted by
/// [`TranscriptEntry::text_content`] — the caller supplies the
/// block texts; this helper joins the string-block case and
/// documents the array case so the interactive port does not
/// accidentally include thinking blocks.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn extract_searchable_text(block_texts: &[&str]) -> String {
    block_texts
        .iter()
        .filter(|text| !text.is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join(" ")
}

/// `buildSearchableText` (`LogSelector.tsx:1528-1536`): message text
/// (cropped to first 1000 + last 1000 messages above 2000, then
/// capped at 50,000 chars) with the metadata prefix
/// (`customTitle`, `summary`, `firstPrompt`, `gitBranch`, `tag`,
/// `PR #N`, `prRepository` joined on `" "`). `message_texts` is
/// the per-message searchable text (already `extract_searchable_text`
/// per entry); the helper builds the cropped vector and joins.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn build_searchable_text(
    message_texts: &[String],
    custom_title: Option<&str>,
    summary: Option<&str>,
    first_prompt: Option<&str>,
    git_branch: Option<&str>,
    tag: Option<&str>,
    pr_number: Option<i64>,
    pr_repository: Option<&str>,
) -> String {
    let cropped: Vec<&String> = if message_texts.len() <= DEEP_SEARCH_MAX_MESSAGES {
        message_texts.iter().collect()
    } else {
        message_texts
            .iter()
            .take(DEEP_SEARCH_CROP_SIZE)
            .chain(message_texts.iter().rev().take(DEEP_SEARCH_CROP_SIZE).rev())
            .collect()
    };
    let message_text = cropped
        .iter()
        .filter(|text| !text.is_empty())
        .cloned()
        .cloned()
        .collect::<Vec<_>>()
        .join(" ");
    let metadata_parts: Vec<String> = [
        custom_title,
        summary,
        first_prompt,
        git_branch,
        tag,
        // `log.prNumber ? \`PR #${...}\` : undefined` (`LogSelector.tsx:1540`):
        // zero is falsy and contributes nothing.
        pr_number
            .filter(|n| *n != 0)
            .map(|n| format!("PR #{n}"))
            .as_deref(),
        pr_repository,
    ]
    .into_iter()
    .flatten()
    .filter(|part| !part.is_empty())
    .map(|part| part.to_owned())
    .collect();
    let full = format!("{} {}", metadata_parts.join(" "), message_text)
        .trim()
        .to_owned();
    if full.len() > DEEP_SEARCH_MAX_TEXT_LENGTH {
        // Rust string indexes are bytes: a multi-byte character straddling the
        // cap must not be split (legacy's UTF-16 `substring` never panics).
        // Snap down to the nearest char boundary.
        let mut end = DEEP_SEARCH_MAX_TEXT_LENGTH;
        while !full.is_char_boundary(end) {
            end -= 1;
        }
        full[..end].to_owned()
    } else {
        full
    }
}

/// `extractSnippet` (`LogSelector.tsx:91-109`): first
/// case-insensitive occurrence, `contextChars` on each side,
/// whitespace collapsed with `\\s+ → " "`, an `"…"` prefix when the
/// window starts mid-text and an `"…"` suffix when it ends mid-text.
///
/// `context_chars` is a byte budget, the unit this port measures it in
/// (legacy's `slice` counts UTF-16 units). Every index is snapped to a
/// character boundary and the lowercase search's offsets are mapped back
/// onto the original string, so CJK text or a character whose lowercase
/// changes byte length cannot panic a mid-character slice.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn extract_snippet(text: &str, query: &str, context_chars: usize) -> Option<Snippet> {
    if query.is_empty() || text.is_empty() {
        return None;
    }
    let lowered_text = text.to_lowercase();
    let lowered_query = query.to_lowercase();
    if lowered_query.is_empty() {
        return None;
    }
    let lowered_start = lowered_text.find(&lowered_query)?;
    let lowered_end = lowered_start + lowered_query.len();
    let boundaries = lowercase_boundaries(text);
    let match_start = original_offset_at_or_before(&boundaries, lowered_start);
    let match_end = original_offset_at_or_after(&boundaries, lowered_end);
    let snippet_start = floor_char_boundary(text, match_start.saturating_sub(context_chars));
    let snippet_end = ceil_char_boundary(
        text,
        match_end.saturating_add(context_chars).min(text.len()),
    );
    let before_raw = &text[snippet_start..match_start];
    let after_raw = &text[match_end..snippet_end];
    let before = before_raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let after = after_raw.split_whitespace().collect::<Vec<_>>().join(" ");
    Some(Snippet {
        before: if snippet_start > 0 {
            format!("…{before}")
        } else {
            before
        },
        match_text: text[match_start..match_end].trim().to_owned(),
        after: if snippet_end < text.len() {
            format!("{after}…")
        } else {
            after
        },
    })
}

/// Lowercased byte offset → original byte offset, one pair per original
/// character boundary plus the end. `char::to_lowercase` and
/// `str::to_lowercase` agree on byte lengths (they differ only in the
/// Greek final-sigma character), so a byte found in the lowered string
/// maps back to the character that produced it.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn lowercase_boundaries(text: &str) -> Vec<(usize, usize)> {
    let mut boundaries = Vec::with_capacity(text.len() + 1);
    let mut lowered_len = 0;
    for (original, character) in text.char_indices() {
        boundaries.push((lowered_len, original));
        lowered_len += character.to_lowercase().map(char::len_utf8).sum::<usize>();
    }
    boundaries.push((lowered_len, text.len()));
    boundaries
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn original_offset_at_or_before(boundaries: &[(usize, usize)], lowered_offset: usize) -> usize {
    let mut original = 0;
    for &(lowered, index) in boundaries {
        if lowered > lowered_offset {
            break;
        }
        original = index;
    }
    original
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn original_offset_at_or_after(boundaries: &[(usize, usize)], lowered_offset: usize) -> usize {
    let mut original = boundaries.last().map_or(0, |&(_, index)| index);
    for &(lowered, index) in boundaries.iter().rev() {
        if lowered < lowered_offset {
            break;
        }
        original = index;
    }
    original
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn ceil_char_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index += 1;
    }
    index
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `Snippet` (`LogSelector.tsx:79-83`).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct Snippet {
    pub before: String,
    pub match_text: String,
    pub after: String,
}

/// One row of the LogSelector list builder: a discovered session
/// file joined with its lite metadata and the derived fields the
/// dialog renders / filters on. Carries the sort keys (`modified_ms`
/// / `created_ms`, mirroring `LogOption.modified` /
/// `LogOption.created`) and the title-search fields, so the hot
/// filter path never touches the filesystem.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogSessionEntry {
    pub session_id: String,
    pub path: std::path::PathBuf,
    pub modified_ms: u64,
    pub created_ms: u64,
    pub message_count: usize,
    pub file_size: u64,
    pub is_sidechain: bool,
    pub display_title: String,
    pub first_prompt: String,
    pub git_branch: Option<String>,
    pub tag: Option<String>,
    pub pr_number: Option<i64>,
    pub pr_repository: Option<String>,
    pub project_path: Option<String>,
}

/// The list builder: join [`LegacySessionFile`]s with their
/// [`LiteSessionMetadata`] (from
/// [`read_lite_metadata`](crate::session_jsonl::read_lite_metadata)),
/// apply legacy's `isSidechain` / `teamName` resume filter, sort by
/// `sortLogs`, and number by the final index (`value: i` after
/// sorting, `loadLogList` at `src/utils/log.ts:279-282`). Input
/// must already be the discovered set for one project (or the
/// merged set when `showAllProjects` is on); filtering by project
/// path / branch / worktree happens at the `loadLogs` call site,
/// not here.
///
/// Correctly absent from the production path by design: `/resume` lists the
/// Rust-native session store through [`entries_from_session_summaries`]
/// (`rust/tty.rs:18758`), not legacy JSONL files. This builder stays as the
/// pinned port of `loadLogList` (`src/utils/log.ts:279-282`) exercised by the
/// legacy-parity tests below — not dead code to remove.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn build_session_list(
    files: &[(LegacySessionFile, LiteSessionMetadata)],
) -> Vec<LogSessionEntry> {
    let mut entries: Vec<LogSessionEntry> = files
        .iter()
        .filter(|(_, lite)| !lite.is_filtered_from_resume())
        .map(|(file, lite)| {
            let raw_first = lite.first_prompt_or_placeholder();
            let stripped = if raw_first == "No prompt" {
                String::new()
            } else {
                crate::bridge_init::strip_display_tags_allow_empty(raw_first)
            };
            LogSessionEntry {
                session_id: file.session_id.clone(),
                path: file.path.clone(),
                modified_ms: file.modified_ms.unwrap_or(0),
                created_ms: file.created_ms.unwrap_or(0),
                message_count: 0,
                file_size: file.size,
                is_sidechain: lite.is_sidechain,
                display_title: display_title_for_lite(lite, &file.session_id),
                first_prompt: stripped,
                git_branch: lite.git_branch.clone(),
                tag: lite.tag.clone(),
                pr_number: lite.pr_number,
                pr_repository: lite.pr_repository.clone(),
                project_path: lite.project_path.clone(),
            }
        })
        .collect();
    sort_entries_newest_first(&mut entries);
    entries
}

/// `sortLogs` (`src/types/logs.ts:319-330`): modified newest first,
/// then created newest first, with a `None` mtime already resolved to
/// zero by [`build_session_list`]. Stable in legacy
/// (`Array.prototype.sort`) and in Rust's `sort_by`.
pub fn sort_entries_newest_first(entries: &mut [LogSessionEntry]) {
    entries.sort_by(|a, b| {
        b.modified_ms
            .cmp(&a.modified_ms)
            .then_with(|| b.created_ms.cmp(&a.created_ms))
    });
}

/// The production `/resume` list, built from the Rust-native session
/// store's summaries instead of legacy JSONL files.
///
/// Legacy's `ResumeCommand` loads `LogOption`s from `sessionStorage`
/// and renders them through `LogSelector`; this port's `/resume`
/// restores through [`crate::session::SessionLocator`], so the
/// picker must list the same store the restore path reads. The
/// projection keeps every field the dialog renders or filters on:
///
/// * `display_title` follows the full `getLogDisplayTitle` `||` chain:
///   `name` (the custom title), then the stripped first prompt, then the
///   first eight characters of the id.
/// * `first_prompt` is [`crate::session::SessionSummary::first_prompt`],
///   the same meaningful-prompt projection the legacy list builder puts
///   in `LogOption.firstPrompt`.
/// * `modified_ms` / `created_ms` are [`crate::session::SessionSummary`]'s
///   millisecond stamps, so [`format_log_metadata`]'s relative-time
///   column is computed the same way for both stores.
/// * `message_count` feeds `formatLogMetadata`'s `${n} messages`
///   branch (there is no file-size stat on the summary path).
/// * `git_branch` is the branch recorded when the session was created,
///   the field the Ctrl+B filter compares with the checked-out branch.
/// * `current_session_id` is excluded exactly like
///   `filterResumableSessions` (`src/commands/resume/resume.tsx:191-193`)
///   excludes the running session, so `/resume` never offers itself.
///
/// The resume-with-rename row filter (`LogSelector.tsx:1485-1503`) runs
/// here too: a session with neither a custom title nor a meaningful user
/// prompt has nothing to show, so it is dropped rather than painted as a
/// bare id. `isCustomTitleEnabled()` is `true` in this build
/// (`sessionStorage.ts:473`), so the filter is always active.
///
/// A summary still carries no PR fields, so those arms stay `None`.
pub fn entries_from_session_summaries(
    summaries: &[crate::session::SessionSummary],
    current_session_id: Option<&str>,
) -> Vec<LogSessionEntry> {
    let mut entries: Vec<LogSessionEntry> = summaries
        .iter()
        .filter(|summary| current_session_id != Some(summary.id.as_str()))
        .filter(|summary| has_resume_title_or_prompt(summary))
        .map(|summary| {
            let first_prompt = summary.first_prompt.as_deref().unwrap_or_default();
            let is_autonomous = first_prompt.starts_with("<tick>");
            let stripped = crate::bridge_init::strip_display_tags_allow_empty(first_prompt);
            // The same `||` chain and tag strip the legacy dialog uses,
            // with `name` in the `customTitle` slot.
            let display_title = get_log_display_title(
                None,
                summary.name.as_deref(),
                None,
                is_autonomous,
                &stripped,
                None,
                Some(&summary.id),
            );
            LogSessionEntry {
                session_id: summary.id.clone(),
                // The picker restores by id through the session locator;
                // this field is only the legacy JSONL path and is never
                // read for a Rust-native row.
                path: std::path::PathBuf::new(),
                modified_ms: summary.updated_at,
                created_ms: summary.created_at,
                message_count: summary.message_count,
                file_size: 0,
                is_sidechain: false,
                first_prompt: stripped,
                display_title,
                git_branch: summary.git_branch.clone(),
                tag: summary.tag.clone(),
                pr_number: None,
                pr_repository: None,
                project_path: summary.working_directory.clone(),
            }
        })
        .collect();
    sort_entries_newest_first(&mut entries);
    entries
}

/// [`entries_from_session_summaries`]' counterpart for the legacy JSONL walker
/// ([`crate::list_sessions::list_sessions_impl`]).
///
/// The `/resume` picker shows both stores: the Rust-native session store and
/// the legacy-shaped `~/.codeness/projects/<sanitized cwd>` transcripts the walker finds
/// for the current project (and its git worktrees). Selecting a legacy row
/// hands its id to `Action::Resume(Some(id))`, whose legacy fallback imports
/// the transcript (`resume_from_legacy` in `main.rs`) and then restores it
/// exactly like a native session.
///
/// [`crate::list_sessions::SessionInfo`] has already applied the metadata
/// precedence this dialog renders, including the `isSidechain`/`teamName`
/// filter, so `is_sidechain` is always false here. It also carries the
/// transcript path the row imports; a native row leaves `path` empty.
pub fn entries_from_session_infos(
    infos: &[crate::list_sessions::SessionInfo],
    current_session_id: Option<&str>,
) -> Vec<LogSessionEntry> {
    let mut entries: Vec<LogSessionEntry> = infos
        .iter()
        .filter(|info| current_session_id != Some(info.session_id.as_str()))
        .map(|info| {
            let first_prompt = info.first_prompt.as_deref().unwrap_or_default();
            let is_autonomous = first_prompt.starts_with("<tick>");
            let stripped = crate::bridge_init::strip_display_tags_allow_empty(first_prompt);
            let display_title = get_log_display_title(
                None,
                info.custom_title.as_deref(),
                Some(info.summary.as_str()),
                is_autonomous,
                &stripped,
                None,
                Some(&info.session_id),
            );
            LogSessionEntry {
                session_id: info.session_id.clone(),
                path: info.file_path.clone(),
                modified_ms: info.last_modified,
                created_ms: info.created_at.unwrap_or(0),
                // The lite read does not count messages; the picker renders
                // the file size for a legacy row.
                message_count: 0,
                file_size: info.file_size,
                is_sidechain: false,
                first_prompt: stripped,
                display_title,
                git_branch: info.git_branch.clone(),
                tag: info.tag.clone(),
                pr_number: None,
                pr_repository: None,
                project_path: info.cwd.clone(),
            }
        })
        .collect();
    sort_entries_newest_first(&mut entries);
    entries
}

/// Merge the two `/resume` candidate sources.
///
/// A native row wins an id collision: it is the row [`crate::session::SessionLocator`]
/// restores without an import, and an already-imported legacy transcript keeps
/// its id, so showing both would duplicate the session. The order is
/// `sortLogs` — newest `modified` first, `created` as the tie break — so the
/// merged list interleaves the two stores rather than concatenating them.
pub fn merge_entries(
    native: Vec<LogSessionEntry>,
    legacy: Vec<LogSessionEntry>,
) -> Vec<LogSessionEntry> {
    let mut seen: HashSet<String> = native
        .iter()
        .map(|entry| entry.session_id.clone())
        .collect();
    let mut merged = native;
    for entry in legacy {
        if seen.insert(entry.session_id.clone()) {
            merged.push(entry);
        }
    }
    sort_entries_newest_first(&mut merged);
    merged
}

/// `_temp2` (`LogSelector.tsx:1485-1503`): the resume-with-rename filter
/// keeps a log carrying a custom title or a first prompt. The running
/// session arm is already handled by the current-id exclusion above, and
/// `log.firstPrompt || log.customTitle` is the same predicate over the
/// summary projection.
fn has_resume_title_or_prompt(summary: &crate::session::SessionSummary) -> bool {
    summary.name.as_deref().is_some_and(|name| !name.is_empty())
        || summary
            .first_prompt
            .as_deref()
            .is_some_and(|prompt| !prompt.is_empty())
}

/// `deduplicateLogsBySessionId` (`src/utils/sessionStorage.ts`):
/// one entry per session id, keeping the newest `modified`. The
/// list builder calls this before [`build_session_list`] when the
/// discovery set may contain duplicate forks of one session
/// (legacy dedupes by file, the Rust path dedupes by id via
/// [`deduplicate_by_session_id`]).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn deduplicate_entries(entries: Vec<LogSessionEntry>) -> Vec<LogSessionEntry> {
    let mut by_id: BTreeMap<String, LogSessionEntry> = BTreeMap::new();
    for entry in entries {
        match by_id.get_mut(&entry.session_id) {
            Some(existing) => {
                if entry.modified_ms > existing.modified_ms {
                    *existing = entry;
                }
            }
            None => {
                by_id.insert(entry.session_id.clone(), entry);
            }
        }
    }
    let mut kept: Vec<LogSessionEntry> = by_id.into_values().collect();
    sort_entries_newest_first(&mut kept);
    kept
}






























































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































 
