//! Pure git-operation detection, ported from
//! `src/tools/shared/gitOperationTracking.ts`.
//!
//! Legacy's 277-line module has two halves. This file ports **only** the pure
//! half: [`detect_git_operation`] (`src/tools/shared/gitOperationTracking.ts:135`)
//! and every regex helper it reaches. All inputs are parameters and there is no
//! I/O, no env read, no global state, no clock.
//!
//! [`track_git_operations`] (`src/tools/shared/gitOperationTracking.ts:189`) is
//! ported for its two observable outputs. Its analytics branches
//! (`logEvent`/`getCommitCounter`/`getPrCounter`, `:200`–`:275`) are inert in
//! this fork — `logEvent` discards its arguments (`src/services/analytics/
//! index.ts:135`–`:144`) and the counters are created only when
//! `initializeTelemetry` returns a meter, which it never does
//! (`src/utils/telemetry/instrumentation.ts:402`) — so they are returned as
//! the operation sequence [`git_operation_events`] rather than sent to a sink.
//! Its one live effect is the session-to-PR transcript entry from
//! `linkSessionToPR` (`:232`–`:245`), written by [`track_git_operations`].
//!
//! # Regex fidelity
//!
//! Legacy builds JavaScript regexes. Two port hazards are handled explicitly:
//!
//! 1. **No lookaround in the `regex` crate** (1.13.1; its README states it does
//!    not implement look-around). Legacy uses a negative lookahead twice:
//!    `(?!-)` on `git merge` (`src/tools/shared/gitOperationTracking.ts:32`) to
//!    skip `git merge-base`/`git merge-file`, and `(?!/\d)` on the PR endpoint
//!    (`:268`). Both are emulated by matching the base pattern and then
//!    rejecting candidates whose following bytes fail the lookahead, scanning
//!    forward from `start + 1` exactly like the JS engine does. See
//!    [`git_merge_re_test`] and [`pr_endpoint_hit`].
//! 2. **Character classes that match neither of Rust's defaults.** JS `\w`,
//!    `\d` and the `\b` they are defined against are always ASCII, while Rust's
//!    are Unicode; JS `\s` is a fixed 25-code-point set that includes U+00A0
//!    and U+FEFF but excludes U+0085, so it matches neither Rust mode. Every
//!    pattern is therefore assembled from the explicit class constants at the
//!    top of this file (`B`, `WA`, `DA`, `W`, `NW`, `NFW`, `NOQ`) rather than
//!    from `\w`/`\s`/`\b` literals, and legacy's `/m` anchor is emulated per
//!    line in [`parse_git_push_branch`] because JS line starts include `\r`,
//!    U+2028 and U+2029 while Rust's `(?m)` does not.
//!
//! `String.prototype.split(re)` in [`parse_ref_from_command`] splits on *every*
//! match, not just the first — `git merge a git merge b` therefore yields the
//! text between the first and second match. That is not a misreading: the test
//! `split_on_every_match` pins the real legacy behaviour.

use regex::Regex;

// ---------------------------------------------------------------------------
// JavaScript regex-class emulations
// ---------------------------------------------------------------------------
//
// Legacy's patterns are JavaScript, whose classes disagree with BOTH of Rust's
// modes, so none of `\s` `\S` `\w` `\d` `\b` is usable directly:
//
// * JS `\s`/`\S`: the WhiteSpace ∪ LineTerminator set — includes U+00A0 and
//   U+FEFF, excludes U+0085.
// * Rust's `(?u)` `\s` (= `\p{White_Space}`): includes U+0085, excludes U+FEFF.
// * Rust's `(?-u)` `\s`: ASCII only — loses U+00A0 et al. entirely.
//
// JS `\w`, `\d` and the `\b` they are defined against are always ASCII-only,
// which is `(?-u:…)`; Rust's Unicode `\w`/`\d` would additionally match e.g.
// U+00E9 and Arabic-Indic digits. So: ASCII classes get an explicit
// `(?-u:…)` group, and whitespace gets the literal set below (which needs
// Unicode mode, hence Unicode stays ON and ASCII semantics are opt-in).
//
// `\x{a0}` form is used rather than `\u{a0}` because that is the crate's escape.

/// JS `\b` (ASCII word boundary).
const B: &str = r"(?-u:\b)";
/// JS `\w` (ASCII).
const WA: &str = r"(?-u:\w)";
/// JS `\d` (ASCII).
const DA: &str = r"(?-u:\d)";
/// JS `\s`.
const W: &str = r"[\t\n\x0b\x0c\r \x{a0}\x{1680}\x{2000}-\x{200a}\x{2028}\x{2029}\x{202f}\x{205f}\x{3000}\x{feff}]";
/// JS `\S`.
const NW: &str = r"[^\t\n\x0b\x0c\r \x{a0}\x{1680}\x{2000}-\x{200a}\x{2028}\x{2029}\x{202f}\x{205f}\x{3000}\x{feff}]";
/// JS `[^/\s]`.
const NFW: &str = r"[^/\t\n\x0b\x0c\r \x{a0}\x{1680}\x{2000}-\x{200a}\x{2028}\x{2029}\x{202f}\x{205f}\x{3000}\x{feff}]";
/// JS `[^\s'"]`.
const NOQ: &str = r#"[^\t\n\x0b\x0c\r \x{a0}\x{1680}\x{2000}-\x{200a}\x{2028}\x{2029}\x{202f}\x{205f}\x{3000}\x{feff}'"]"#;

/// `CommitKind` (`src/tools/shared/gitOperationTracking.ts:35`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CommitKind {
    /// `'committed'`
    Committed,
    /// `'amended'`
    Amended,
    /// `'cherry-picked'`
    CherryPicked,
}

impl CommitKind {
    /// The legacy string value, as it appears in the golden records.
    pub fn as_str(self) -> &'static str {
        match self {
            CommitKind::Committed => "committed",
            CommitKind::Amended => "amended",
            CommitKind::CherryPicked => "cherry-picked",
        }
    }
}

/// `BranchAction` (`src/tools/shared/gitOperationTracking.ts:36`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BranchAction {
    Merged,
    Rebased,
}

impl BranchAction {
    pub fn as_str(self) -> &'static str {
        match self {
            BranchAction::Merged => "merged",
            BranchAction::Rebased => "rebased",
        }
    }
}

/// `PrAction` (`src/tools/shared/gitOperationTracking.ts:37`–`:43`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PrAction {
    Created,
    Edited,
    Merged,
    Commented,
    Closed,
    Ready,
}

impl PrAction {
    pub fn as_str(self) -> &'static str {
        match self {
            PrAction::Created => "created",
            PrAction::Edited => "edited",
            PrAction::Merged => "merged",
            PrAction::Commented => "commented",
            PrAction::Closed => "closed",
            PrAction::Ready => "ready",
        }
    }

    /// The `operation:` analytics label for this action
    /// (`src/tools/shared/gitOperationTracking.ts:46`–`:51`).
    pub fn op_label(self) -> &'static str {
        match self {
            PrAction::Created => "pr_create",
            PrAction::Edited => "pr_edit",
            PrAction::Merged => "pr_merge",
            PrAction::Commented => "pr_comment",
            PrAction::Closed => "pr_close",
            PrAction::Ready => "pr_ready",
        }
    }
}

/// `result.commit` (`src/tools/shared/gitOperationTracking.ts:139`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitCommit {
    /// First 6 chars of the parsed SHA (`:152`).
    pub sha: String,
    pub kind: CommitKind,
}

/// `result.push` (`src/tools/shared/gitOperationTracking.ts:140`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitPush {
    pub branch: String,
}

/// `result.branch` (`src/tools/shared/gitOperationTracking.ts:141`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitBranch {
    pub r#ref: String,
    pub action: BranchAction,
}

/// `result.pr` (`src/tools/shared/gitOperationTracking.ts:142`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitPr {
    pub number: u64,
    /// Present only when a GitHub PR URL was found in the output (`:179`);
    /// the text-fallback branch at `:182` omits it.
    pub url: Option<String>,
    pub action: PrAction,
}

/// The return of `detectGitOperation` (`src/tools/shared/gitOperationTracking.ts:138`).
///
/// All four slots are optional; legacy returns a bare `{}` when nothing is
/// detected, which `Default` models. Field values are constrained to exactly
/// the strings enumerated by the three type aliases above — the union of
/// possible values is 3 commit kinds x presence, 2 branch actions, 6 PR actions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitDetected {
    pub commit: Option<GitCommit>,
    pub push: Option<GitPush>,
    pub branch: Option<GitBranch>,
    pub pr: Option<GitPr>,
}

impl GitDetected {
    /// Whether legacy would have returned `{}`.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn is_empty(&self) -> bool {
        self.commit.is_none() && self.push.is_none() && self.branch.is_none() && self.pr.is_none()
    }
}

/// A parsed GitHub PR URL: the shape `parsePrUrl` returns
/// (`src/tools/shared/gitOperationTracking.ts:60`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrUrl {
    pub pr_number: u64,
    pub pr_url: String,
    pub pr_repository: String,
}

/// `gitCmdRe` (`src/tools/shared/gitOperationTracking.ts:23`) — the body of the
/// pattern, as a Rust-`regex` string. `suffix` is appended verbatim, exactly as
/// legacy does at `:25`.
fn git_cmd_pattern(subcmd: &str, suffix: &str) -> String {
    format!("{B}git(?:{W}+-[cC]{W}+{NW}+|{W}+--{NW}+={NW}+)*{W}+{subcmd}{B}{suffix}")
}

/// `gitCmdRe(subcmd)` with no suffix (`src/tools/shared/gitOperationTracking.ts:23`).
fn git_cmd_re(subcmd: &str) -> Regex {
    Regex::new(&git_cmd_pattern(subcmd, "")).expect("generated git pattern is valid")
}

/// Every leftmost match of `re` in `text`, as `(start, end)` byte ranges — the
/// positions a JS `test`/`exec` loop would visit.
fn match_ranges(re: &Regex, text: &str) -> Vec<(usize, usize)> {
    re.find_iter(text).map(|m| (m.start(), m.end())).collect()
}

/// Emulates `gitCmdRe('merge', '(?!-)').test(command)`
/// (`src/tools/shared/gitOperationTracking.ts:32`, used at `:165`).
///
/// The `regex` crate has no negative lookahead, so each candidate match of the
/// base pattern is rejected when the byte after its trailing `\b` is `-`, and
/// the scan resumes one byte after that candidate's *start* — the same position
/// advance the JS engine makes when a zero-width assertion fails, which is what
/// lets `git merge-base main; git merge other` still hit.
fn git_merge_re_test(command: &str) -> bool {
    static PATTERN: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let base = PATTERN.get_or_init(|| git_cmd_re("merge"));
    let mut pos = 0usize;
    while let Some(m) = base.find_at(command, pos) {
        if command.as_bytes().get(m.end()) != Some(&b'-') {
            return true;
        }
        pos = m.start() + 1;
    }
    false
}

const GH_PR_VERBS: &[(PrAction, &str)] = &[
    (PrAction::Created, "create"),
    (PrAction::Edited, "edit"),
    (PrAction::Merged, "merge"),
    (PrAction::Commented, "comment"),
    (PrAction::Closed, "close"),
    (PrAction::Ready, "ready"),
];

/// `/\bgh\s+pr\s+<verb>\b/` for one `GH_PR_ACTIONS` entry
/// (`src/tools/shared/gitOperationTracking.ts:45`–`:52`).
fn gh_pr_action_pattern(verb: &str) -> String {
    format!("{B}gh{W}+pr{W}+{verb}{B}")
}

/// Compiled-once patterns for the `gh pr <verb>` actions.
///
/// Legacy builds its six `GH_PR_ACTIONS` regex literals once at module scope
/// (`src/tools/shared/gitOperationTracking.ts:45`–`:52`). [`gh_pr_action_hit`]
/// used to build them per call, which was harmless while nothing outside this
/// module called it — and was not harmless once [`track_git_operations`] put it
/// on every shell tool call. Measured with a throwaway timing test (removed
/// before commit, since a wall-clock assertion would be a load flake): 4,000
/// gate calls on non-`gh` commands took 54.2 s uncached and 52.2 ms cached, so
/// the per-command cost went from ~13 ms to ~13 µs. The patterns are static
/// strings, so a cached matcher accepts exactly what a fresh one does; the
/// existing `gh_pr_action_*` tests cover that.
///
/// The other patterns in this module still compile per call, matching legacy's
/// own per-call `RegExp` construction in `gitCmdRe` (`:23`). They now run on the
/// live TTY collapse-summary path through `FrameCollapseEnv`; profile and cache
/// those patterns separately if measurements show that path needs it.
fn gh_pr_action_patterns() -> &'static [(Regex, PrAction)] {
    static PATTERNS: std::sync::OnceLock<Vec<(Regex, PrAction)>> = std::sync::OnceLock::new();
    PATTERNS.get_or_init(|| {
        GH_PR_VERBS
            .iter()
            .map(|(action, verb)| {
                (
                    Regex::new(&gh_pr_action_pattern(verb)).expect("generated gh pattern"),
                    *action,
                )
            })
            .collect()
    })
}

/// `GH_PR_ACTIONS` (`src/tools/shared/gitOperationTracking.ts:45`–`:52`).
///
/// `Array.prototype.find` returns the **first** matching entry, so ordering is
/// load-bearing: `gh pr create` wins over any later entry.
///
/// Public because `track_git_operations` consults it directly (`:218`), on a
/// path that does not go through `detect_git_operation`.
pub fn gh_pr_action_hit(command: &str) -> Option<PrAction> {
    gh_pr_action_patterns()
        .iter()
        .find(|(re, _)| re.is_match(command))
        .map(|(_, action)| *action)
}

/// `parsePrUrl` (`src/tools/shared/gitOperationTracking.ts:58`).
///
/// `match?.[1] && match?.[2]` — both groups must be non-empty, which the
/// `+` quantifiers already guarantee.
fn parse_pr_url(url: &str) -> Option<PrUrl> {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(&format!("https://github\\.com/([^/]+/[^/]+)/pull/({DA}+)"))
            .expect("static pr-url pattern")
    });
    let c = re.captures(url)?;
    let repo = c.get(1)?.as_str().to_string();
    let digits = c.get(2)?.as_str();
    Some(PrUrl {
        pr_number: parse_int_base10(digits),
        pr_url: url.to_string(),
        pr_repository: repo,
    })
}

/// `findPrInStdout` (`src/tools/shared/gitOperationTracking.ts:73`).
///
/// Public because `track_git_operations` reaches it at `:229` to decide whether
/// to link the session to a PR — a use independent of the `pr` slot in
/// [`detect_git_operation`]. Pattern cached for the same reason as
/// [`gh_pr_action_patterns`].
pub fn find_pr_in_stdout(stdout: &str) -> Option<PrUrl> {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(&format!("https://github\\.com/{NFW}+/{NFW}+/pull/{DA}+"))
            .expect("static stdout-pr pattern")
    });
    let m = re.find(stdout)?;
    parse_pr_url(m.as_str())
}

/// `parseGitCommitId` (`src/tools/shared/gitOperationTracking.ts:79`).
///
/// Returns the capture group, not truncated — the `slice(0, 6)` happens at the
/// caller (`:152`), and `sha.slice` on a short string is a no-op.
pub fn parse_git_commit_id(stdout: &str) -> Option<String> {
    // `[\w./-]` is ASCII-only in JS; spelled as a union so `(?-u:\w)` can be
    // scoped rather than applied to the whole pattern.
    let re = Regex::new(&format!(
        "\\[(?:{WA}|[./-])+(?: \\(root-commit\\))? ([0-9a-f]+)\\]"
    ))
    .expect("static commit-id pattern");
    let c = re.captures(stdout)?;
    Some(c.get(1)?.as_str().to_string())
}

/// `parseGitPushBranch` (`src/tools/shared/gitOperationTracking.ts:93`).
///
/// Legacy uses the `/m` flag, where JavaScript `^` matches after `\n`, `\r`,
/// U+2028 and U+2029. The `regex` crate's `(?m)` only knows `\n`, so the
/// anchor is emulated by trying the (de-anchored) pattern at every JavaScript
/// line start and accepting a match that begins exactly there.
fn parse_git_push_branch(output: &str) -> Option<String> {
    let re = Regex::new(&format!(
        "{W}*[+\\-*!= ]?{W}*(?:\\[new branch\\]|{NW}+\\.\\.+{NW}+){W}+{NW}+{W}*->{W}*({NW}+)"
    ))
    .expect("static push-branch pattern");
    for start in js_line_starts(output) {
        if let Some(m) = re.find_at(output, start) {
            if m.start() == start {
                let c = re.captures_at(output, start)?;
                return Some(c.get(1)?.as_str().to_string());
            }
        }
    }
    None
}

/// Offsets at which JavaScript's `/m` `^` can match: 0, and one past every
/// `\n`, `\r`, U+2028 and U+2029.
fn js_line_starts(s: &str) -> Vec<usize> {
    let mut out = vec![0usize];
    for (i, c) in s.char_indices() {
        if matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}') {
            out.push(i + c.len_utf8());
        }
    }
    out
}

/// `parsePrNumberFromText` (`src/tools/shared/gitOperationTracking.ts:104`).
///
/// Group order is load-bearing: `(?:(\S+)#)?` then an optional bare `#` then
/// the digits, so `Pull request #8` parses via the bare-`#` path while
/// `Pull request a/b#1` parses via the repo-qualified path.
fn parse_pr_number_from_text(stdout: &str) -> Option<u64> {
    let re = Regex::new(&format!("[Pp]ull request (?:{NW}+#)?#?([0-9]+)"))
        .expect("static pr-text pattern");
    Some(parse_int_base10(re.captures(stdout)?.get(1)?.as_str()))
}

/// `parseInt(s, 10)` on a JavaScript `Number`.
///
/// Legacy's field is a float64, so a PR number above `u64::MAX` is representable
/// there and saturates here; lane H's `GitOps::pr.number` is a `u64`
/// (`rust/collapse_read_search.rs:88`), so this is the narrower type's ceiling,
/// not a detection difference. See `huge_pr_number_saturates`.
fn parse_int_base10(digits: &str) -> u64 {
    digits.parse::<u64>().unwrap_or(u64::MAX)
}

/// JavaScript's `\s` set — the exact WhiteSpace ∪ LineTerminator list ECMA-262
/// gives `\s` and `String.prototype.trim`. Rust's `char::is_whitespace` differs
/// in both directions (it includes U+0085, which JS excludes, and excludes
/// U+FEFF, which JS includes), so `str::trim`/`split_whitespace` are NOT
/// substitutes for the two `:119` string operations.
fn js_is_ws(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{b}' | '\u{c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

fn js_trim(s: &str) -> &str {
    let start = match s.char_indices().find(|(_, c)| !js_is_ws(*c)) {
        Some((i, _)) => i,
        None => return "",
    };
    let end = s
        .char_indices()
        .rfind(|(_, c)| !js_is_ws(*c))
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(start);
    &s[start..end]
}

/// `.trim().split(/\s+/)` (`src/tools/shared/gitOperationTracking.ts:119`).
///
/// A whitespace-only input yields `[""]` in JavaScript (one empty token), which
/// legacy then hands back as the ref; the falsy test happens at the caller
/// (`:169`, `:173`). Measured: `git merge␣␣` -> `tokens:[""]`, `ref:""`.
fn js_trim_split_ws(s: &str) -> Vec<&str> {
    let trimmed = js_trim(s);
    if trimmed.is_empty() {
        return vec![""];
    }
    // trim() removed any leading/trailing whitespace, so every maximal run of
    // `\s` sits strictly between two non-empty tokens.
    let mut out = Vec::new();
    let mut token_start: Option<usize> = None;
    for (i, c) in trimmed.char_indices() {
        if js_is_ws(c) {
            if let Some(s0) = token_start.take() {
                out.push(&trimmed[s0..i]);
            }
        } else if token_start.is_none() {
            token_start = Some(i);
        }
    }
    if let Some(s0) = token_start {
        out.push(&trimmed[s0..]);
    }
    out
}

/// `parseRefFromCommand` (`src/tools/shared/gitOperationTracking.ts:113`).
///
/// `command.split(gitCmdRe(verb))[1]` splits on **every** match, so element 1 is
/// the text between the first and second match (or to end of string when there
/// is only one). Note `verb` here builds a pattern *without* the `(?!-)` suffix
/// that the `GIT_MERGE_RE` guard uses — legacy does the same at `:117` vs `:32`.
///
/// Returns `Some("")` where legacy returns the empty token: JS truthiness is
/// applied by the callers, not here.
fn parse_ref_from_command(command: &str, verb: &str) -> Option<String> {
    let re = git_cmd_re(verb);
    let starts = match_ranges(&re, command);
    let Some(&(_, end)) = starts.first() else {
        return None;
    };
    // JS split: element 1 runs to the second match, or to end of string.
    let after = match starts.get(1) {
        Some(&(next_start, _)) => &command[end..next_start],
        None => &command[end..],
    };
    if after.is_empty() {
        // `if (!after) return undefined` (`:118`) — empty string is falsy.
        return None;
    }
    for t in js_trim_split_ws(after) {
        // `if (/^[&|;><]/.test(t)) break;` (`:120`) — checked BEFORE the
        // flag-skip, so `&&` terminates the scan rather than being skipped.
        if t.starts_with(['&', '|', ';', '>', '<']) {
            break;
        }
        // `if (t.startsWith('-')) continue;` (`:121`)
        if t.starts_with('-') {
            continue;
        }
        // `return t` (`:122`)
        return Some(t.to_string());
    }
    None
}

/// `GIT_COMMIT_RE.test` (`src/tools/shared/gitOperationTracking.ts:29`, `:147`).
pub fn git_commit_re_test(command: &str) -> bool {
    static PATTERN: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    PATTERN
        .get_or_init(|| git_cmd_re("commit"))
        .is_match(command)
}

/// `GIT_PUSH_RE.test` (`src/tools/shared/gitOperationTracking.ts:30`, `:160`).
pub fn git_push_re_test(command: &str) -> bool {
    static PATTERN: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    PATTERN.get_or_init(|| git_cmd_re("push")).is_match(command)
}

/// `GIT_CHERRY_PICK_RE.test` (`src/tools/shared/gitOperationTracking.ts:31`, `:146`).
fn git_cherry_pick_re_test(command: &str) -> bool {
    static PATTERN: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    PATTERN
        .get_or_init(|| git_cmd_re("cherry-pick"))
        .is_match(command)
}

/// `GIT_REBASE_RE.test` (`src/tools/shared/gitOperationTracking.ts:33`, `:171`).
fn git_rebase_re_test(command: &str) -> bool {
    static PATTERN: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    PATTERN
        .get_or_init(|| git_cmd_re("rebase"))
        .is_match(command)
}

/// `/--amend\b/.test(command)` (`src/tools/shared/gitOperationTracking.ts:154`).
fn amend_flag_test(command: &str) -> bool {
    Regex::new(&format!("--amend{B}"))
        .expect("static amend pattern")
        .is_match(command)
}

/// `/(Fast-forward|Merge made by)/.test(output)`
/// (`src/tools/shared/gitOperationTracking.ts:166`).
fn merge_output_test(output: &str) -> bool {
    Regex::new(r"(Fast-forward|Merge made by)")
        .expect("static merge-output pattern")
        .is_match(output)
}

/// `/Successfully rebased/.test(output)`
/// (`src/tools/shared/gitOperationTracking.ts:171`).
fn rebase_output_test(output: &str) -> bool {
    Regex::new(r"Successfully rebased")
        .expect("static rebase-output pattern")
        .is_match(output)
}

/// `detectGitOperation` (`src/tools/shared/gitOperationTracking.ts:135`).
///
/// Precedence, read off the block order at `:144`–`:185`:
/// * `commit` slot: `cherry-picked` beats `amended` beats `committed` — the
///   ternary at `:153` tests `isCherryPick` first, so a command containing both
///   `git cherry-pick` and `--amend` reports `cherry-picked` (`:146`, `:154`).
/// * `branch` slot: the rebase block runs AFTER the merge block and assigns the
///   same slot (`:169` then `:173`), so when both fire, **rebased wins**.
/// * `commit`, `push` and `pr` are independent slots and can all be present at
///   once (`:160`, `:176`).
/// * `pr` slot: `findPrInStdout` first (`:177`), and only when it misses does
///   the text fallback run (`:181`) — and the fallback produces `url: None`.
pub fn detect_git_operation(command: &str, output: &str) -> GitDetected {
    let mut result = GitDetected::default();

    // `:146` — commit and cherry-pick both produce "[branch sha] msg".
    let is_cherry_pick = git_cherry_pick_re_test(command);
    if git_commit_re_test(command) || is_cherry_pick {
        if let Some(sha) = parse_git_commit_id(output) {
            let kind = if is_cherry_pick {
                CommitKind::CherryPicked
            } else if amend_flag_test(command) {
                CommitKind::Amended
            } else {
                CommitKind::Committed
            };
            result.commit = Some(GitCommit {
                // `sha.slice(0, 6)` (`:152`) — a character slice in JS, but the
                // capture class is `[0-9a-f]`, so ASCII bytes only.
                sha: sha.chars().take(6).collect(),
                kind,
            });
        }
    }

    // `:160`
    if git_push_re_test(command) {
        if let Some(branch) = parse_git_push_branch(output) {
            result.push = Some(GitPush { branch });
        }
    }

    // `:164` — needs BOTH the command regex and an output signal.
    if git_merge_re_test(command) && merge_output_test(output) {
        // `if (ref)` at `:169` is a JS truthiness test, so Some("") does not
        // populate the slot.
        if let Some(r#ref) = parse_ref_from_command(command, "merge").filter(|s| !s.is_empty()) {
            result.branch = Some(GitBranch {
                r#ref,
                action: BranchAction::Merged,
            });
        }
    }

    // `:171` — overwrites the merge slot when it fires.
    if git_rebase_re_test(command) && rebase_output_test(output) {
        if let Some(r#ref) = parse_ref_from_command(command, "rebase").filter(|s| !s.is_empty()) {
            result.branch = Some(GitBranch {
                r#ref,
                action: BranchAction::Rebased,
            });
        }
    }

    // `:175`
    if let Some(action) = gh_pr_action_hit(command) {
        if let Some(pr) = find_pr_in_stdout(output) {
            result.pr = Some(GitPr {
                number: pr.pr_number,
                url: Some(pr.pr_url),
                action,
            });
        } else if let Some(number) = parse_pr_number_from_text(output) {
            result.pr = Some(GitPr {
                number,
                url: None,
                action,
            });
        }
    }

    result
}

// ---------------------------------------------------------------------------
// Predicates that only `trackGitOperations` uses. Ported because they are pure;
// the `logEvent`/counter/`linkSessionToPR` calls that consume them are NOT here.
// ---------------------------------------------------------------------------

/// `command.match(/\bglab\s+mr\s+create\b/)`
/// (`src/tools/shared/gitOperationTracking.ts:250`).
pub fn glab_mr_create_hit(command: &str) -> bool {
    Regex::new(&format!("{B}glab{W}+mr{W}+create{B}"))
        .expect("static glab pattern")
        .is_match(command)
}

/// The `command.match(/\bcurl\b/)` && POST-shape half of `isCurlPost`
/// (`src/tools/shared/gitOperationTracking.ts:260`–`:264`).
///
/// Note `/\s-d\s/` at `:264` is a regex, not the literal `" -d "`: a tab or
/// newline either side also matches, and `-d@body` does not (measured).
pub fn curl_post_hit(command: &str) -> bool {
    let curl = Regex::new(&format!("{B}curl{B}"))
        .expect("static curl pattern")
        .is_match(command);
    let shape = Regex::new(&format!("(?i)-X{W}*POST{B}"))
        .expect("static -X pattern")
        .is_match(command)
        || Regex::new(&format!("(?i)--request{W}*=?{W}*POST{B}"))
            .expect("static --request pattern")
            .is_match(command)
        || Regex::new(&format!("{W}-d{W}"))
            .expect("static -d pattern")
            .is_match(command);
    curl && shape
}

/// `isPrEndpoint` (`src/tools/shared/gitOperationTracking.ts:267`–`:269`).
///
/// `(?!/\d)` is emulated: a candidate is rejected when the two bytes after it
/// are `/` followed by an ASCII digit, and the scan resumes after the
/// candidate's start, as the JS engine does. The `i` flag is Unicode-case-insensitive
/// in JS too, so `(?i)` here is faithful.
pub fn pr_endpoint_hit(command: &str) -> bool {
    let re = Regex::new(&format!(
        r"(?i)https?://{NOQ}*/(pulls|pull-requests|merge[-_]requests)"
    ))
    .expect("static pr-endpoint pattern");
    let mut pos = 0usize;
    while let Some(m) = re.find_at(command, pos) {
        let bytes = command[m.end()..].as_bytes();
        let blocked =
            bytes.first() == Some(&b'/') && bytes.get(1).is_some_and(|b| b.is_ascii_digit());
        if !blocked {
            return true;
        }
        pos = m.start() + 1;
    }
    false
}

/// `command.match(/--amend\b/)` as used by the analytics branch
/// (`src/tools/shared/gitOperationTracking.ts:204`).
pub fn git_commit_amend_hit(command: &str) -> bool {
    amend_flag_test(command)
}

/// The `logEvent('tengu_git_operation', { operation })` sequence
/// `trackGitOperations` emits (`src/tools/shared/gitOperationTracking.ts:199`
/// –`:276`), as data.
///
/// Legacy's `logEvent` is a stub in this fork — its body discards both
/// arguments (`src/services/analytics/index.ts:135`–`:144`) — so no event
/// reaches a transport. Keeping the sequence as a return value ports the
/// branch without inventing a sink: [`track_git_operations`] calls this on the
/// live path and hands the operations to its caller, so the telemetry branch
/// of the GitCommit/GitPush arms is exercised rather than merely described.
///
/// Order and duplicates are legacy's: `:199` commit, `:204` commit_amend,
/// `:212` push, `:218` the first matching `gh pr` action, `:250` glab,
/// `:270` curl. One command can therefore yield `pr_create` twice.
pub fn git_operation_events(command: &str, exit_code: i32) -> Vec<&'static str> {
    // `:194`–`:197` — a failed command logs nothing.
    if exit_code != 0 {
        return Vec::new();
    }
    let mut events = Vec::new();
    if git_commit_re_test(command) {
        events.push("commit");
        if git_commit_amend_hit(command) {
            events.push("commit_amend");
        }
    }
    if git_push_re_test(command) {
        events.push("push");
    }
    if let Some(action) = gh_pr_action_hit(command) {
        events.push(action.op_label());
    }
    if glab_mr_create_hit(command) {
        events.push("pr_create");
    }
    if curl_post_hit(command) && pr_endpoint_hit(command) {
        events.push("pr_create");
    }
    events
}

// ---------------------------------------------------------------------------
// `trackGitOperations` — the one effect that is live in the fork
// ---------------------------------------------------------------------------
//
// Legacy's `trackGitOperations` (`src/tools/shared/gitOperationTracking.ts:189`)
// has five kinds of statement. Four of them are inert in this fork, and each
// port has to say so rather than quietly reimplement it:
//
// * `logEvent('tengu_git_operation', …)` (`:200`, `:205`, `:213`, `:220`,
//   `:251`, `:271`) — `logEvent` itself is a stub here: its body is
//   `void eventName; void metadata; return` (`src/services/analytics/index.ts:135`
//   –`:144`), and `attachAnalyticsSink` returns before installing a sink
//   (`:95`–`:98`). Nothing reaches a transport.
// * `getCommitCounter()?.add(1)` (`:210`) and `getPrCounter()?.add(1)` (`:226`,
//   `:255`, `:275`) — both `AttributedCounter`s are created in `setMeterState`
//   (`src/bootstrap/state.ts:962`–`:966`), which runs only when
//   `initializeTelemetry()` returns a meter (`src/entrypoints/init.ts:310`–`:318`).
//   `initializeTelemetry` begins with a bare `return`
//   (`src/utils/telemetry/instrumentation.ts:402`–`:403`), so `STATE.prCounter`
//   and `STATE.commitCounter` stay `null` (`:324`–`:325`) and every `?.add`
//   short-circuits. `isTelemetryEnabled` is hardcoded `false` (`:314`–`:316`),
//   and the Rust port mirrors both (`telemetry::log_otel_event` discards its
//   arguments, `rust/telemetry.rs:1243`; `is_telemetry_enabled` returns `false`,
//   `:1301`).
// * `void import('../../utils/sessionStorage.js').then(({linkSessionToPR}) …)`
//   (`:232`–`:245`) — **live**. `linkSessionToPR`
//   (`src/utils/sessionStorage.ts:2751`–`:2775`) appends a `pr-link` entry to
//   the session transcript with `appendEntryToFile`, a filesystem write through
//   the same store that makes `--resume` work. It is the only statement in
//   `trackGitOperations` whose effect survives the fork's gutting.
//
// So this port implements that one branch and nothing else. `rust/analytics.rs`
// and `rust/telemetry.rs` already carry the inert halves as pure functions with
// fork-pin tests; routing a git event through them would add a call that
// produces no observable difference in either implementation, which is the
// dropped-effect failure mode rather than wiring.
//
// Reachability: [`track_git_operations`] is called from
// `rust/tools/shell_tools.rs` after a shell tool's command completes, which is
// where legacy calls it (`src/tools/BashTool/BashTool.tsx:683`,
// `src/tools/PowerShellTool/PowerShellTool.tsx:504`).

/// What [`track_git_operations`] recorded: the session-to-PR link, i.e. the
/// arguments legacy passes to `linkSessionToPR`
/// (`src/tools/shared/gitOperationTracking.ts:237`–`:242`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrLink {
    pub session_id: String,
    pub pr_number: u64,
    pub pr_url: String,
    pub pr_repository: String,
    /// Where the entry was appended.
    pub transcript: std::path::PathBuf,
}

/// The `gh pr create` → PR-URL → link gate of `trackGitOperations`, as a pure
/// function so the gate is testable without a filesystem.
///
/// Gates, in legacy's order:
/// * `exitCode === 0` or return (`:194`–`:197`) — a failed command links nothing.
/// * `GH_PR_ACTIONS.find(...)` (`:218`) and `prHit?.action === 'created'`
///   (`:225`). Only `created` links; `edit`/`merge`/`comment`/`close`/`ready`
///   fall through to the inert analytics branches.
/// * `stdout` present (`:228`) and `findPrInStdout` matched (`:229`).
///   The argument name is `stdout` but it is **not** stdout alone: legacy's
///   `BashTool.tsx:683` passes `result.stdout`, and the very next line records
///   why that is enough — "stderr is interleaved in stdout (merged fd) —
///   result.stdout has both" (`BashTool.tsx:685`); `PowerShellTool.tsx:565` says
///   the same of its stream ("merged into stdout here"). So a PR URL printed on
///   stderr does link, and the caller must hand this function the merged text,
///   which `rust/tools/shell_tools.rs` builds as `stdout + '\n' + stderr` — the
///   same join `collapseReadSearch.ts:568` uses for its own git-op scan.
///
/// `gh pr create` is the only `GH_PR_ACTIONS` entry that reaches here; note the
/// `pr` *slot* of `detect_git_operation` fires for all six actions (`:175`), so
/// `gh pr merge` shows in the collapsed summary but links nothing.
///
/// `glab mr create` (`:250`) and the curl-PR-endpoint shape (`:267`) bump the PR
/// counter but never link a session, so they are not part of this gate.
pub fn pr_link_for_command(command: &str, exit_code: i32, stdout: Option<&str>) -> Option<PrUrl> {
    if exit_code != 0 {
        return None;
    }
    if gh_pr_action_hit(command)? != PrAction::Created {
        return None;
    }
    find_pr_in_stdout(&stdout?)
}

/// The transcript a session's entries are appended to, in this port's layout.
///
/// Legacy resolves it as `getTranscriptPathForSession(sessionId)`
/// (`src/utils/sessionStorage.ts:2758`). The Rust analogue — built by the two
/// live writers in this tree, `/color` (`rust/commands.rs:10439`) and the
/// subagent transcript (`rust/subagent_runner.rs:590`) — is
/// `<data_dir>/projects/<sanitizePath(cwd)>/<session id>.jsonl`: the legacy
/// *shape*, under the **Rust-native** root. `data_dir` is
/// `codeness_home()/data`, matching `SettingsSource::DefaultDir`'s own
/// `data_dir()` (`rust/config.rs:1087`–`:1090`) for the default settings source.
///
/// Known divergence: `--settings <file>` moves `data_dir` to
/// `dirs::data_local_dir()/.codeness` in legacy resolution while this stays on
/// `codeness_home()`. Under that flag the link therefore lands in a different
/// directory from where a `/color` in the same run writes. Not invented here —
/// it is the same approximation `/color`'s sibling writer already makes, and
/// fixing it needs the resolved `Settings` threaded into the tool layer, which
/// is `rust/tools/mod.rs` (not this module's file to change).
pub fn session_transcript_path(
    data_dir: &std::path::Path,
    cwd: &std::path::Path,
    session_id: &str,
) -> std::path::PathBuf {
    crate::session::legacy_project_dir(data_dir, cwd).join(transcript_file_name(session_id))
}

/// A session id is normally `[A-Za-z0-9_-]+`, but this helper is public and the
/// value can also arrive from a transcript. Never join a raw value: `..\..\x`
/// must not be able to point the path outside the project directory. Invalid
/// ids keep the same file for every caller through a stable, contained spelling.
fn transcript_file_name(session_id: &str) -> String {
    if crate::session::validate_session_id(session_id).is_ok() {
        return format!("{session_id}.jsonl");
    }
    let mut sanitized: String = session_id
        .chars()
        .take(96)
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        sanitized.push_str("empty");
    }
    format!("invalid-{sanitized}.jsonl")
}

/// Port of `linkSessionToPR`'s transcript write
/// (`src/utils/sessionStorage.ts:2759`–`:2766`), reached from
/// [`track_git_operations`].
///
/// The entry carries legacy's four fields — `sessionId`, `prNumber`, `prUrl`,
/// `prRepository` — and is read back by this tree's own reader:
/// `session_jsonl::absorb_metadata` maps a `pr-link` line onto
/// `LegacyMetadata::{pr_number, pr_url, pr_repository}`
/// (`rust/session_jsonl.rs:1015`–`:1018`), so the write is round-tripped inside
/// the port rather than only being inspectable as bytes.
///
/// Legacy also caches the link on the live project object
/// (`:2768`–`:2773`) so `reAppendSessionMetadata` can re-write it after
/// compaction. That cache has no Rust counterpart reachable from here (it lives
/// on legacy's `Project` singleton), so a compaction in this port does not
/// re-emit a `pr-link` line. Named, not hidden: the entry is written once, and
/// the compaction-time re-append is the unpported remainder.
fn append_pr_link_entry(
    data_dir: &std::path::Path,
    cwd: &std::path::Path,
    link: &PrLink,
) -> Result<(), String> {
    use crate::session_jsonl::{EntryKind, TranscriptWrite, append_entry};
    // `append_entry` requires the destination to sit under the root it
    // canonicalizes, and Windows `canonicalize` yields the `\\?\` long form —
    // so the destination is built from the same canonical root the guard will
    // compare against. This is the rule `subagent_runner.rs:595`–`:603` records.
    let root = std::fs::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
    let transcript = session_transcript_path(&root, cwd, &link.session_id);
    let entry = TranscriptWrite::new(
        EntryKind::PrLink,
        crate::api::new_uuid(),
        time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap(),
    )
    .field(
        "sessionId",
        serde_json::Value::String(link.session_id.clone()),
    )
    .field("prNumber", serde_json::json!(link.pr_number))
    .field("prUrl", serde_json::Value::String(link.pr_url.clone()))
    .field(
        "prRepository",
        serde_json::Value::String(link.pr_repository.clone()),
    );
    append_entry(&root, &transcript, &entry).map_err(|error| error.to_string())
}

/// What [`track_git_operations`] observed. Legacy's `trackGitOperations` is
/// `void` (`:193`), so dropping this value is faithful; it exists because the
/// two things the function computes — the telemetry operations and the
/// transcript link — otherwise have no observable form in this port.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GitOperationRecord {
    /// The `tengu_git_operation` operations [`git_operation_events`] produced.
    pub events: Vec<&'static str>,
    /// The `pr-link` entry that was written, if any.
    pub pr_link: Option<PrLink>,
}

/// `trackGitOperations` (`src/tools/shared/gitOperationTracking.ts:189`).
///
/// Returns the telemetry operations it would log and what it linked. Legacy's
/// own signature is `void` (`:193`), so a caller that drops this value is
/// faithful to it; the observable effect is the transcript append, which
/// `tests/git_operation_wiring_fixture.rs` asserts end to end.
///
/// Only called for a command that actually ran. Legacy's PowerShell pre-flight
/// sentinel guard (`src/tools/PowerShellTool/PowerShellTool.tsx:496`–`:504`) —
/// skip tracking when `code === 0 && !stdout && stderr`, which would otherwise
/// count a command that never started — has no Rust counterpart to defend
/// against: this port's shell runner `bail!`s on a non-zero status
/// (`rust/tools/shell_tools.rs`) rather than returning a zero-code sentinel, so
/// a pre-flight failure never reaches here.
pub fn track_git_operations(
    command: &str,
    exit_code: i32,
    stdout: &str,
    data_dir: &std::path::Path,
    cwd: &std::path::Path,
) -> GitOperationRecord {
    let events = git_operation_events(command, exit_code);
    let pr_link = link_pr_for_command(command, exit_code, stdout, data_dir, cwd);
    GitOperationRecord { events, pr_link }
}

fn link_pr_for_command(
    command: &str,
    exit_code: i32,
    stdout: &str,
    data_dir: &std::path::Path,
    cwd: &std::path::Path,
) -> Option<PrLink> {
    let found = pr_link_for_command(command, exit_code, Some(stdout))?;
    // Legacy reads `getSessionId()` and links when it is truthy
    // (`:234`–`:244`). This port's process session id is always set
    // (`api::process_session_id` mints one lazily), so the only real guard is
    // that the id can name a file: `validate_session_id` rejects what
    // `resolve_session_path` would reject, including Windows device names. A
    // session id that cannot be a path segment links nothing, exactly as a
    // falsy `getSessionId()` skips the call in legacy.
    let session_id = crate::api::process_session_id();
    crate::session::validate_session_id(&session_id).ok()?;
    let link = PrLink {
        session_id,
        pr_number: found.pr_number,
        pr_url: found.pr_url,
        pr_repository: found.pr_repository,
        transcript: std::path::PathBuf::new(),
    };
    match append_pr_link_entry(data_dir, cwd, &link) {
        // The returned path is the non-canonical one the caller can compare
        // against, matching `session_transcript_path`'s own contract.
        Ok(()) => Some(PrLink {
            transcript: session_transcript_path(data_dir, cwd, &link.session_id),
            ..link
        }),
        // Legacy's `void import(...)` chain swallows a rejected write
        // (`:232`–`:245`); a transcript failure must not turn a successful
        // `gh pr create` into a failed tool call. Swallowed the same way, and
        // reported as "nothing linked" through the return value rather than a
        // log sink this module cannot reach.
        Err(_) => None,
    }
}

#[cfg(test)]
mod cached_command_pattern_tests {
    use super::*;

    #[test]
    fn cached_git_command_patterns_preserve_detector_results() {
        let commands = [
            "pwd",
            "Get-ChildItem .",
            "echo no-git",
            "git commit -m message",
            "git push origin main",
            "git cherry-pick abc123",
            "git merge other",
            "git merge-base main; git merge other",
            "git merge-base main",
            "git rebase main",
            "git -c core.quotePath=false push origin main",
            "git --git-dir=.git --work-tree=. commit --amend",
            "é git commit -m x",
            "git\u{a0}commit -m x",
            "git\u{feff}push origin main",
            "git\u{85}commit -m x",
            "xgit commit -m x",
            "git commit-other",
            "gh pr create",
            "gh pr merge",
            "git merge a git merge b",
            "git merge a; git rebase b",
            "git commit --amend; git push",
        ];
        let outputs = [
            "",
            "[main abc1234] message",
            "Fast-forward\nSuccessfully rebased",
            "To https://example.test/repo\n abc..def main -> main",
            "https://github.com/example/repo/pull/17",
            "Pull request #17",
        ];

        for command in commands {
            for output in outputs {
                let expected = uncached_reference(command, output);
                assert_eq!(
                    detect_git_operation(command, output),
                    expected,
                    "command={command:?} output={output:?}"
                );
            }
        }
    }

    fn uncached_reference(command: &str, output: &str) -> GitDetected {
        let mut result = GitDetected::default();
        let cherry_pick = git_cmd_re("cherry-pick").is_match(command);
        if git_cmd_re("commit").is_match(command) || cherry_pick {
            if let Some(sha) = parse_git_commit_id(output) {
                let kind = if cherry_pick {
                    CommitKind::CherryPicked
                } else if amend_flag_test(command) {
                    CommitKind::Amended
                } else {
                    CommitKind::Committed
                };
                result.commit = Some(GitCommit {
                    sha: sha.chars().take(6).collect(),
                    kind,
                });
            }
        }
        if git_cmd_re("push").is_match(command) {
            if let Some(branch) = parse_git_push_branch(output) {
                result.push = Some(GitPush { branch });
            }
        }
        if uncached_merge(command) && merge_output_test(output) {
            if let Some(r#ref) =
                parse_ref_from_command(command, "merge").filter(|value| !value.is_empty())
            {
                result.branch = Some(GitBranch {
                    r#ref,
                    action: BranchAction::Merged,
                });
            }
        }
        if git_cmd_re("rebase").is_match(command) && rebase_output_test(output) {
            if let Some(r#ref) =
                parse_ref_from_command(command, "rebase").filter(|value| !value.is_empty())
            {
                result.branch = Some(GitBranch {
                    r#ref,
                    action: BranchAction::Rebased,
                });
            }
        }
        if let Some(action) = gh_pr_action_hit(command) {
            if let Some(pr) = find_pr_in_stdout(output) {
                result.pr = Some(GitPr {
                    number: pr.pr_number,
                    url: Some(pr.pr_url),
                    action,
                });
            } else if let Some(number) = parse_pr_number_from_text(output) {
                result.pr = Some(GitPr {
                    number,
                    url: None,
                    action,
                });
            }
        }
        result
    }

    fn uncached_merge(command: &str) -> bool {
        let base = git_cmd_re("merge");
        let mut position = 0;
        while let Some(found) = base.find_at(command, position) {
            if command.as_bytes().get(found.end()) != Some(&b'-') {
                return true;
            }
            position = found.start() + 1;
        }
        false
    }
}
