//! Port of `src/tools/BashTool/bashSecurity.ts` — the regex/quote security
//! battery behind the read-only gate: `bashCommandIsSafe_DEPRECATED`
//! (`bashSecurity.ts:2257`, the seam owed by
//! [`super::BashPermissionSeams`]), plus the module's exported
//! `stripSafeHeredocSubstitutions` / `hasSafeHeredocSubstitution` pair and the
//! two shell-quote helpers it imports from `utils/bash/shellQuote.ts`.
//!
//! Faithfulness notes:
//!
//! * The legacy module emits `tengu_bash_security_check_triggered` and
//!   `tengu_tree_sitter_security_divergence` analytics at every check; the
//!   port drops the logging and keeps the decision structure intact.
//! * `bashCommandIsSafeAsync_DEPRECATED` needs the unported tree-sitter
//!   `ParsedCommand` and is deliberately absent. The sync path ported here is
//!   the same one legacy runs when tree-sitter is unavailable — which is also
//!   the only path the sync caller `checkReadOnlyConstraints` uses.
//! * The two `context.treeSitter` short-circuits (comment-quote desync,
//!   backslash-escaped operators) therefore always take the regex branch,
//!   matching legacy's no-tree-sitter fallback.
//! * JS `\s`/`\S` and Rust's Unicode classes differ (U+0085, U+FEFF), so every
//!   regex goes through [`cached_js_regex`], which substitutes ECMAScript's
//!   whitespace set explicitly.
//!
//! The differential corpus lives in [`super::bash_security_corpus`], captured
//! from the legacy tree running under bun 1.4.0.

use super::bash_semantics::{
    BashInput, PermissionBehavior, PermissionDecisionReason, PermissionResult, ShellToken,
    extract_heredocs, is_js_whitespace, js_trim, parse_shell_tokens, placeholder_salt_for,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

// ============================================================================
// Regex plumbing
// ============================================================================

/// ECMAScript's `\s` set as a regex character-class BODY (no brackets). Every
/// pattern below spells `\s` only inside a class (`[\s]`), and
/// [`cached_js_regex`] substitutes this body so the compiled regex is
/// JS-exact: Rust's Unicode `\s` adds U+0085 and drops U+FEFF relative to
/// ECMAScript.
const JS_WS_BODY: &str = r"\t\n\x0B\x0C\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}";

/// Compile-once cache that rewrites `\s` to ECMAScript's whitespace set
/// before compiling. Patterns are literals, so the cache key is `&'static str`.
fn cached_js_regex(pattern: &'static str) -> &'static Regex {
    static CACHE: OnceLock<Mutex<HashMap<&'static str, &'static Regex>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(existing) = guard.get(pattern) {
        return existing;
    }
    let translated = pattern.replace("\\s", JS_WS_BODY);
    let compiled: &'static Regex = Box::leak(Box::new(
        Regex::new(&translated).expect("static regex must compile"),
    ));
    guard.insert(pattern, compiled);
    compiled
}

// ============================================================================
// Result value type
// ============================================================================

/// The `PermissionResult` shape `bashCommandIsSafe_DEPRECATED` actually
/// returns: `ask`/`passthrough` with a message, plus the misparsing flag the
/// legacy consumer (`bashPermissions.ts`) gates its early block on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BashSecurityResult {
    pub behavior: PermissionBehavior,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_bash_security_check_for_misparsing: Option<bool>,
}

impl BashSecurityResult {
    fn passthrough(message: impl Into<String>) -> Self {
        Self {
            behavior: PermissionBehavior::Passthrough,
            message: message.into(),
            is_bash_security_check_for_misparsing: None,
        }
    }

    fn ask_with_flag(message: impl Into<String>) -> Self {
        Self {
            behavior: PermissionBehavior::Ask,
            message: message.into(),
            is_bash_security_check_for_misparsing: Some(true),
        }
    }

    /// A deferred non-misparsing `ask`: no flag (the legacy gate only blocks
    /// with the flag set).
    fn ask_without_flag(message: impl Into<String>) -> Self {
        Self {
            behavior: PermissionBehavior::Ask,
            message: message.into(),
            is_bash_security_check_for_misparsing: None,
        }
    }
}

// ============================================================================
// Internal validator plumbing (`PermissionResult` carries allow/ask/passthrough)
// ============================================================================

fn passthrough(message: &str) -> PermissionResult {
    PermissionResult::passthrough(message)
}

fn ask(message: impl Into<String>) -> PermissionResult {
    PermissionResult {
        behavior: PermissionBehavior::Ask,
        message: Some(message.into()),
        decision_reason: None,
        suggestions: None,
        updated_input: None,
        blocked_path: None,
    }
}

fn allow(command: &str, reason: &str) -> PermissionResult {
    PermissionResult {
        behavior: PermissionBehavior::Allow,
        message: None,
        decision_reason: Some(PermissionDecisionReason::Other {
            reason: reason.to_string(),
        }),
        suggestions: None,
        updated_input: Some(BashInput::from_command(command)),
        blocked_path: None,
    }
}

/// The message an early validator's `allow` maps to in the legacy wrapper.
fn decision_reason_message(result: &PermissionResult) -> String {
    match &result.decision_reason {
        Some(PermissionDecisionReason::Other { reason }) => reason.clone(),
        Some(PermissionDecisionReason::SafetyCheck { reason, .. }) => reason.clone(),
        _ => "Command allowed".to_string(),
    }
}

// ============================================================================
// Quote extraction — `extractQuotedContent` (bashSecurity.ts:128)
// ============================================================================

/// `QuoteExtraction`.
struct QuoteExtraction {
    with_double_quotes: String,
    fully_unquoted: String,
    unquoted_keep_quote_chars: String,
}

fn extract_quoted_content(command: &str, is_jq: bool) -> QuoteExtraction {
    let chars: Vec<char> = command.chars().collect();
    let mut with_double_quotes = String::new();
    let mut fully_unquoted = String::new();
    let mut unquoted_keep_quote_chars = String::new();
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut escaped = false;

    for &char_ in &chars {
        if escaped {
            escaped = false;
            if !in_single_quote {
                with_double_quotes.push(char_);
            }
            if !in_single_quote && !in_double_quote {
                fully_unquoted.push(char_);
                unquoted_keep_quote_chars.push(char_);
            }
            continue;
        }

        if char_ == '\\' && !in_single_quote {
            escaped = true;
            with_double_quotes.push(char_);
            if !in_double_quote {
                fully_unquoted.push(char_);
                unquoted_keep_quote_chars.push(char_);
            }
            continue;
        }

        if char_ == '\'' && !in_double_quote {
            in_single_quote = !in_single_quote;
            unquoted_keep_quote_chars.push(char_);
            continue;
        }

        if char_ == '"' && !in_single_quote {
            in_double_quote = !in_double_quote;
            unquoted_keep_quote_chars.push(char_);
            // For jq, include quotes in extraction to ensure content is
            // properly analyzed.
            if !is_jq {
                continue;
            }
        }

        if !in_single_quote {
            with_double_quotes.push(char_);
        }
        if !in_single_quote && !in_double_quote {
            fully_unquoted.push(char_);
            unquoted_keep_quote_chars.push(char_);
        }
    }

    QuoteExtraction {
        with_double_quotes,
        fully_unquoted,
        unquoted_keep_quote_chars,
    }
}

// ============================================================================
// `stripSafeRedirections` (bashSecurity.ts:176)
// ============================================================================

/// SECURITY: All three patterns MUST have a trailing boundary, or `> /dev/nullo`
/// matches `/dev/null` as a prefix. The JS lookaheads are implemented as
/// explicit end-of-run checks because the Rust regex crate has no look-around.
fn strip_safe_redirections(content: &str) -> String {
    let chars: Vec<char> = content.chars().collect();
    let mut out = String::with_capacity(content.len());
    let mut i = 0;
    while i < chars.len() {
        if let Some(end) = match_safe_redirect_2_and_1(&chars, i) {
            i = end;
            continue;
        }
        if let Some(end) = match_safe_redirect_devnull_in(&chars, i) {
            i = end;
            continue;
        }
        if let Some(end) = match_safe_redirect_devnull_out(&chars, i) {
            i = end;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn js_ws_run_end(chars: &[char], mut i: usize) -> usize {
    while i < chars.len() && is_js_whitespace(chars[i]) {
        i += 1;
    }
    i
}

/// `\s+2\s*>&\s*1(?=\s|$)`.
fn match_safe_redirect_2_and_1(chars: &[char], i: usize) -> Option<usize> {
    let after_ws = js_ws_run_end(chars, i);
    if after_ws == i || chars.get(after_ws) != Some(&'2') {
        return None;
    }
    let after_gt = js_ws_run_end(chars, after_ws + 1);
    if chars.get(after_gt) != Some(&'>') {
        return None;
    }
    let after_amp = js_ws_run_end(chars, after_gt + 1);
    if chars.get(after_amp) != Some(&'&') {
        return None;
    }
    let after_amp_ws = js_ws_run_end(chars, after_amp + 1);
    if chars.get(after_amp_ws) != Some(&'1') {
        return None;
    }
    let end = after_amp_ws + 1;
    if end == chars.len() || is_js_whitespace(chars[end]) {
        Some(end)
    } else {
        None
    }
}

/// `[012]?\s*>\s*\/dev\/null(?=\s|$)`.
fn match_safe_redirect_devnull_out(chars: &[char], i: usize) -> Option<usize> {
    let digit = chars.get(i).is_some_and(|c| matches!(c, '0' | '1' | '2'));
    let candidates: [usize; 2] = if digit { [i + 1, i] } else { [i, i] };
    for start in candidates {
        let after_ws = js_ws_run_end(chars, start);
        if chars.get(after_ws) != Some(&'>') {
            continue;
        }
        let after_gt = js_ws_run_end(chars, after_ws + 1);
        if let Some(end) = match_literal_at(chars, after_gt, "/dev/null") {
            if end == chars.len() || is_js_whitespace(chars[end]) {
                return Some(end);
            }
        }
    }
    None
}

/// `\s*<\s*\/dev\/null(?=\s|$)`.
fn match_safe_redirect_devnull_in(chars: &[char], i: usize) -> Option<usize> {
    let after_ws = js_ws_run_end(chars, i);
    if chars.get(after_ws) != Some(&'<') {
        return None;
    }
    let after_lt = js_ws_run_end(chars, after_ws + 1);
    if let Some(end) = match_literal_at(chars, after_lt, "/dev/null") {
        if end == chars.len() || is_js_whitespace(chars[end]) {
            return Some(end);
        }
    }
    None
}

fn match_literal_at(chars: &[char], at: usize, literal: &str) -> Option<usize> {
    let lit: Vec<char> = literal.chars().collect();
    if chars[at..].starts_with(&lit[..]) {
        Some(at + lit.len())
    } else {
        None
    }
}

// ============================================================================
// `hasUnescapedChar` (bashSecurity.ts:209)
// ============================================================================

fn has_unescaped_char(content: &str, needle: char) -> bool {
    assert!(
        needle.len_utf8() == 1,
        "hasUnescapedChar only works with single characters"
    );
    let codepoints: Vec<char> = content.chars().collect();
    let mut i = 0;
    while i < codepoints.len() {
        if codepoints[i] == '\\' && i + 1 < codepoints.len() {
            i += 2;
            continue;
        }
        if codepoints[i] == needle {
            return true;
        }
        i += 1;
    }
    false
}

// ============================================================================
// The validation context
// ============================================================================

struct ValidationContext {
    original_command: String,
    base_command: String,
    /// `withDoubleQuotes` — quotes stripped except inside double quotes.
    unquoted_content: String,
    /// `stripSafeRedirections(fullyUnquoted)`.
    fully_unquoted_content: String,
    /// `fullyUnquoted` before the redirection strip.
    fully_unquoted_pre_strip: String,
    /// Quote delimiters kept, quoted content stripped.
    unquoted_keep_quote_chars: String,
}

// ============================================================================
// Early validators
// ============================================================================

/// `validateEmpty`.
fn validate_empty(context: &ValidationContext) -> PermissionResult {
    if js_trim(&context.original_command).is_empty() {
        return allow(&context.original_command, "Empty command is safe");
    }
    passthrough("Command is not empty")
}

/// `validateIncompleteCommands`.
fn validate_incomplete_commands(context: &ValidationContext) -> PermissionResult {
    let original = &context.original_command;
    let trimmed = js_trim(original);

    // `/^\s*\t/` — the leading JS-whitespace run contains a tab.
    let mut saw_tab = false;
    for ch in original.chars() {
        if ch == '\t' {
            saw_tab = true;
        }
        if !is_js_whitespace(ch) {
            break;
        }
    }
    if saw_tab {
        return ask("Command appears to be an incomplete fragment (starts with tab)");
    }

    if trimmed.starts_with('-') {
        return ask("Command appears to be an incomplete fragment (starts with flags)");
    }

    // `/^\s*(&&|\|\||;|>>?|<)/`.
    let rest: &str = {
        let mut index = 0;
        for (offset, ch) in original.char_indices() {
            if is_js_whitespace(ch) {
                index = offset + ch.len_utf8();
            } else {
                break;
            }
        }
        &original[index..]
    };
    if rest.starts_with("&&")
        || rest.starts_with("||")
        || rest.starts_with(';')
        || rest.starts_with('>')
        || rest.starts_with('<')
    {
        return ask("Command appears to be a continuation line (starts with operator)");
    }

    passthrough("Command appears complete")
}

/// `validateSafeCommandSubstitution`.
fn validate_safe_command_substitution(context: &ValidationContext) -> PermissionResult {
    let original = &context.original_command;
    if !heredoc_in_substitution(original) {
        return passthrough("No heredoc in substitution");
    }
    if is_safe_heredoc(original) {
        return allow(
            original,
            "Safe command substitution: cat with quoted/escaped heredoc delimiter",
        );
    }
    passthrough("Command substitution needs validation")
}

/// `HEREDOC_IN_SUBSTITUTION` — `\$\(.*<<`, where `.` is line-terminator-free.
fn heredoc_in_substitution(command: &str) -> bool {
    let chars: Vec<char> = command.chars().collect();
    let mut i = 0;
    while i + 1 < chars.len() {
        if chars[i] == '$' && chars[i + 1] == '(' {
            let mut j = i + 2;
            while j + 1 < chars.len() {
                if matches!(chars[j], '\n' | '\r' | '\u{2028}' | '\u{2029}') {
                    break;
                }
                if chars[j] == '<' && chars[j + 1] == '<' {
                    return true;
                }
                j += 1;
            }
        }
        i += 1;
    }
    false
}

/// A match of the `isSafeHeredoc` pattern
/// `\$\(cat[ \t]*<<(-?)[ \t]*(?:'+([A-Za-z_]\w*)'+|\\([A-Za-z_]\w*))`.
struct SafeHeredocMatch {
    start: usize,
    operator_end: usize,
    delimiter: String,
    is_dash: bool,
}

fn is_safe_heredoc(command: &str) -> bool {
    if !heredoc_in_substitution(command) {
        return false;
    }

    let chars: Vec<char> = command.chars().collect();
    let char_count = chars.len();
    let mut safe_heredocs: Vec<SafeHeredocMatch> = Vec::new();

    // Global scan of the pattern; a failed attempt at one position advances by
    // one, a successful one resumes after the match (non-overlapping).
    let mut search_from = 0;
    while search_from < char_count {
        let Some(start) = find_subslice(&chars, search_from, "$(cat") else {
            break;
        };
        let mut operator_index = start + 5;
        while operator_index < char_count
            && (chars[operator_index] == ' ' || chars[operator_index] == '\t')
        {
            operator_index += 1;
        }
        if chars.get(operator_index) != Some(&'<') || chars.get(operator_index + 1) != Some(&'<') {
            search_from = start + 1;
            continue;
        }
        operator_index += 2;
        let is_dash = chars.get(operator_index) == Some(&'-');
        if is_dash {
            operator_index += 1;
        }
        while operator_index < char_count
            && (chars[operator_index] == ' ' || chars[operator_index] == '\t')
        {
            operator_index += 1;
        }

        let mut matched: Option<(String, usize)> = None;
        if chars.get(operator_index) == Some(&'\'') {
            // `'+([A-Za-z_]\w*)'+` — all consecutive quotes open; the word is
            // maximal; all consecutive quotes close.
            let mut quote_index = operator_index;
            while chars.get(quote_index) == Some(&'\'') {
                quote_index += 1;
            }
            let word_start = quote_index;
            if chars
                .get(quote_index)
                .is_some_and(|c| c.is_ascii_alphabetic() || *c == '_')
            {
                let mut word_end = quote_index + 1;
                while word_end < char_count && is_word_char(chars[word_end]) {
                    word_end += 1;
                }
                let word: String = chars[word_start..word_end].iter().collect();
                let mut closing_quote_end = word_end;
                while chars.get(closing_quote_end) == Some(&'\'') {
                    closing_quote_end += 1;
                }
                if closing_quote_end > word_end {
                    matched = Some((word, closing_quote_end));
                }
            }
        } else if chars.get(operator_index) == Some(&'\\') {
            let word_start = operator_index + 1;
            if chars
                .get(word_start)
                .is_some_and(|c| c.is_ascii_alphabetic() || *c == '_')
            {
                let mut word_end = word_start + 1;
                while word_end < char_count && is_word_char(chars[word_end]) {
                    word_end += 1;
                }
                matched = Some((chars[word_start..word_end].iter().collect(), word_end));
            }
        }

        let Some((delimiter, operator_end)) = matched else {
            search_from = start + 1;
            continue;
        };
        safe_heredocs.push(SafeHeredocMatch {
            start,
            operator_end,
            delimiter,
            is_dash,
        });
        search_from = operator_end;
    }

    if safe_heredocs.is_empty() {
        return false;
    }

    // For each heredoc, find the closing delimiter with LINE-BASED matching
    // that replicates bash's behavior exactly.
    let mut verified: Vec<(usize, usize)> = Vec::new();
    for hd in &safe_heredocs {
        let after_operator = &chars[hd.operator_end..];
        let open_line_end = after_operator.iter().position(|c| *c == '\n');
        let Some(open_line_end) = open_line_end else {
            return false; // No content at all.
        };
        let open_line_tail = &after_operator[..open_line_end];
        if !open_line_tail.iter().all(|c| *c == ' ' || *c == '\t') {
            return false; // Extra content on the open line.
        }

        let body_start = hd.operator_end + open_line_end + 1;
        let body_lines = split_lines(&chars[body_start..]);

        let mut closing_line_idx: Option<usize> = None;
        let mut close_paren_line_idx: usize = 0;
        let mut close_paren_col_idx: usize = 0;

        for (i, raw_line) in body_lines.iter().enumerate() {
            let line: String = if hd.is_dash {
                raw_line.trim_start_matches('\t').to_string()
            } else {
                raw_line.clone()
            };

            if line == hd.delimiter {
                closing_line_idx = Some(i);
                let Some(next_line) = body_lines.get(i + 1) else {
                    return false; // No closing `)`.
                };
                let Some(paren) = leading_paren_col(next_line) else {
                    return false; // `)` not at the start of the next line.
                };
                close_paren_line_idx = i + 1;
                close_paren_col_idx = paren;
                break;
            }

            if let Some(after_delim) = line.strip_prefix(&hd.delimiter[..]) {
                if let Some(paren) = leading_paren_col(after_delim) {
                    closing_line_idx = Some(i);
                    close_paren_line_idx = i;
                    let tab_prefix = if hd.is_dash {
                        raw_line.len() - raw_line.trim_start_matches('\t').len()
                    } else {
                        0
                    };
                    close_paren_col_idx = tab_prefix + hd.delimiter.len() + paren;
                    break;
                }
                // A line starting with the delimiter but with other trailing
                // content is not the closing line; a shell metacharacter after
                // the delimiter is an ambiguous early-closure pattern.
                if let Some(first) = after_delim.chars().next() {
                    if matches!(first, ')' | '}' | '`' | '|' | '&' | ';' | '(' | '<' | '>') {
                        return false;
                    }
                }
            }
        }

        let Some(_closing) = closing_line_idx else {
            return false; // No closing delimiter found.
        };

        let mut end_pos = body_start;
        for line in body_lines.iter().take(close_paren_line_idx) {
            end_pos += line.chars().count() + 1;
        }
        end_pos += close_paren_col_idx + 1;
        verified.push((hd.start, end_pos));
    }

    // Reject nested matches: a quoted heredoc's body is literal text, so a
    // nested match is always an artifact of the raw-text regex.
    for outer in &verified {
        for inner in &verified {
            if inner.0 == outer.0 && inner.1 == outer.1 {
                continue;
            }
            if inner.0 > outer.0 && inner.0 < outer.1 {
                return false;
            }
        }
    }

    // Strip the verified heredocs (reverse order keeps earlier indices valid).
    let mut sorted_verified = verified.clone();
    sorted_verified.sort_by(|a, b| b.0.cmp(&a.0));
    let mut remaining: Vec<char> = chars.clone();
    for (start, end) in &sorted_verified {
        remaining.drain(*start..*end);
    }
    let remaining: String = remaining.into_iter().collect();

    // The substitution must be in ARGUMENT position: there must be a command
    // word before the first `$(`.
    let trimmed_remaining = js_trim(&remaining);
    if !trimmed_remaining.is_empty() {
        let first_heredoc_start = verified.iter().map(|(start, _)| *start).min().unwrap();
        let prefix: String = chars[..first_heredoc_start].iter().collect();
        if js_trim(&prefix).is_empty() {
            return false;
        }
    }

    // The remaining text may only be command words, arguments, quotes and
    // ASCII whitespace.
    if !remaining.chars().all(|c| {
        c.is_ascii_alphanumeric()
            || matches!(
                c,
                ' ' | '\t' | '"' | '\'' | '.' | '-' | '/' | '_' | '@' | '=' | ',' | ':' | '+' | '~'
            )
    }) {
        return false;
    }

    // The remaining text must also pass all security validators (no recursion
    // risk: it no longer contains a `$(... <<` pattern).
    if bash_command_is_safe_deprecated(&remaining).behavior != PermissionBehavior::Passthrough {
        return false;
    }

    true
}

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn find_subslice(chars: &[char], from: usize, needle: &str) -> Option<usize> {
    let needle: Vec<char> = needle.chars().collect();
    let mut i = from;
    while i + needle.len() <= chars.len() {
        if chars[i..i + needle.len()] == needle[..] {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn leading_paren_col(text: &str) -> Option<usize> {
    let mut col = 0;
    for ch in text.chars() {
        if ch == ')' {
            return Some(col);
        }
        if ch != ' ' && ch != '\t' {
            return None;
        }
        col += 1;
    }
    None
}

fn split_lines(chars: &[char]) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    for &ch in chars {
        if ch == '\n' {
            lines.push(std::mem::take(&mut current));
        } else {
            current.push(ch);
        }
    }
    lines.push(current);
    lines
}

// ============================================================================
// `validateGitCommit` (bashSecurity.ts:612)
// ============================================================================

fn chars_start_with(chars: &[char], at: usize, literal: &str) -> bool {
    let lit: Vec<char> = literal.chars().collect();
    at + lit.len() <= chars.len() && chars[at..at + lit.len()] == lit[..]
}

/// `^git[ \t]+commit[ \t]+[^;&|`$<>()\n\r]*?-m[ \t]+(["'])([\s\S]*?)\1(.*)$`
/// — the JS backreference makes the regex unportable to the Rust regex crate,
/// so this is a hand-rolled backtracking-equivalent matcher: try the earliest
/// `-m` first (lazy prefix), and for the message take the first closing quote
/// whose suffix is line-terminator-free (`.*$`, where JS `.` is also
/// line-terminator-free and `$` is end-of-input without the `m` flag).
fn match_git_commit(command: &str) -> Option<(char, String, String)> {
    let chars: Vec<char> = command.chars().collect();
    let n = chars.len();
    if !chars_start_with(&chars, 0, "git") {
        return None;
    }
    let mut i = 3;
    while i < n && (chars[i] == ' ' || chars[i] == '\t') {
        i += 1;
    }
    if i == 3 || !chars_start_with(&chars, i, "commit") {
        return None;
    }
    i += 6;
    let ws_start = i;
    while i < n && (chars[i] == ' ' || chars[i] == '\t') {
        i += 1;
    }
    if i == ws_start {
        return None;
    }

    let allowed_pre = |c: char| {
        !matches!(
            c,
            ';' | '&' | '|' | '`' | '$' | '<' | '>' | '(' | ')' | '\n' | '\r'
        )
    };
    let mut pos = i;
    loop {
        if chars_start_with(&chars, pos, "-m") {
            let mut q = pos + 2;
            let ws3 = q;
            while q < n && (chars[q] == ' ' || chars[q] == '\t') {
                q += 1;
            }
            if q > ws3 {
                if let Some(&quote) = chars.get(q) {
                    if quote == '"' || quote == '\'' {
                        let mut c = q + 1;
                        while c < n {
                            if chars[c] == quote {
                                let message: String = chars[q + 1..c].iter().collect();
                                let remainder: String = chars[c + 1..].iter().collect();
                                if !remainder
                                    .chars()
                                    .any(|ch| matches!(ch, '\n' | '\r' | '\u{2028}' | '\u{2029}'))
                                {
                                    return Some((quote, message, remainder));
                                }
                            }
                            c += 1;
                        }
                    }
                }
            }
        }
        if pos >= n || !allowed_pre(chars[pos]) {
            return None;
        }
        pos += 1;
    }
}

/// `validateGitCommit`.
fn validate_git_commit(context: &ValidationContext) -> PermissionResult {
    let original = &context.original_command;
    if context.base_command != "git" || !cached_js_regex(r"^git[\s]+commit[\s]+").is_match(original)
    {
        return passthrough("Not a git commit");
    }

    // SECURITY: Backslashes can desync the quote tracking in the legacy
    // regexes; legitimate commit messages virtually never contain them.
    if original.contains('\\') {
        return passthrough("Git commit contains backslash, needs full validation");
    }

    let Some((quote, message, remainder)) = match_git_commit(original) else {
        return passthrough("Git commit needs validation");
    };

    if quote == '"' && !message.is_empty() && cached_js_regex(r"\$\(|`|\$\{").is_match(&message) {
        return ask("Git commit message contains command substitution patterns");
    }

    if !remainder.is_empty() && cached_js_regex(r"[;|&()`]|\$\(|\$\{").is_match(&remainder) {
        return passthrough("Git commit remainder contains shell metacharacters");
    }

    if !remainder.is_empty() {
        // Strip quoted content, then check for `<` or `>`; quoted email
        // brackets are safe, unquoted ones are shell redirects. No backslash
        // handling needed — any backslash already bailed above.
        let mut unquoted = String::new();
        let mut in_single_quote = false;
        let mut in_double_quote = false;
        for c in remainder.chars() {
            if c == '\'' && !in_double_quote {
                in_single_quote = !in_single_quote;
                continue;
            }
            if c == '"' && !in_single_quote {
                in_double_quote = !in_double_quote;
                continue;
            }
            if !in_single_quote && !in_double_quote {
                unquoted.push(c);
            }
        }
        if unquoted.contains('<') || unquoted.contains('>') {
            return passthrough("Git commit remainder contains unquoted redirect operator");
        }
    }

    if !message.is_empty() && message.starts_with('-') {
        return ask("Command contains quoted characters in flag names");
    }

    allow(original, "Git commit with simple quoted message is allowed")
}

// ============================================================================
// `validateJqCommand` (bashSecurity.ts:742)
// ============================================================================

fn validate_jq_command(context: &ValidationContext) -> PermissionResult {
    let original = &context.original_command;
    if context.base_command != "jq" {
        return passthrough("Not jq");
    }

    if super::readonly_validation::jq_has_forbidden_file_option(original) {
        return ask(
            "jq command contains dangerous flags that could execute code or read arbitrary files",
        );
    }

    let Some(filter) = super::readonly_validation::jq_filter_for_system_check(original) else {
        return ask("jq command contains system() function which executes arbitrary commands");
    };
    if cached_js_regex(r"\bsystem[\s]*\(").is_match(&filter) {
        return ask("jq command contains system() function which executes arbitrary commands");
    }

    passthrough("jq command is safe")
}

// ============================================================================
// `validateShellMetacharacters` (bashSecurity.ts:783)
// ============================================================================

fn validate_shell_metacharacters(context: &ValidationContext) -> PermissionResult {
    let unquoted = &context.unquoted_content;
    let message = "Command contains shell metacharacters (;, |, or &) in arguments";

    if cached_js_regex(r#"(?:^|[\s])["'][^"']*[;&][^"']*["'](?:[\s]|$)"#).is_match(unquoted) {
        return ask(message);
    }

    const GLOB_PATTERNS: &[&str] = &[
        r#"-name[\s]+["'][^"']*[;|&][^"']*["']"#,
        r#"-path[\s]+["'][^"']*[;|&][^"']*["']"#,
        r#"-iname[\s]+["'][^"']*[;|&][^"']*["']"#,
    ];
    for pattern in GLOB_PATTERNS {
        if cached_js_regex(pattern).is_match(unquoted) {
            return ask(message);
        }
    }

    if cached_js_regex(r#"-regex[\s]+["'][^"']*[;&][^"']*["']"#).is_match(unquoted) {
        return ask(message);
    }

    passthrough("No metacharacters")
}

// ============================================================================
// `validateDangerousVariables` (bashSecurity.ts:823)
// ============================================================================

fn validate_dangerous_variables(context: &ValidationContext) -> PermissionResult {
    let fully_unquoted = &context.fully_unquoted_content;

    if cached_js_regex(r"[<>|][\s]*\$[A-Za-z_]").is_match(fully_unquoted)
        || cached_js_regex(r"\$[A-Za-z_][A-Za-z0-9_]*[\s]*[|<>]").is_match(fully_unquoted)
    {
        return ask("Command contains variables in dangerous contexts (redirections or pipes)");
    }

    passthrough("No dangerous variables")
}

// ============================================================================
// `validateDangerousPatterns` (bashSecurity.ts:846)
// ============================================================================

/// `{ pattern, message }` entries of `COMMAND_SUBSTITUTION_PATTERNS`; `\s`
/// appears only inside classes so [`cached_js_regex`] can rewrite it.
const COMMAND_SUBSTITUTION_PATTERNS: &[(&str, &str)] = &[
    (r"<\(", "process substitution <()"),
    (r">\(", "process substitution >()"),
    (r"=\(", "Zsh process substitution =()"),
    (r"(?:^|[\s;&|])=[a-zA-Z_]", "Zsh equals expansion (=cmd)"),
    (r"\$\(", "$() command substitution"),
    (r"\$\{", "${} parameter substitution"),
    (r"\$\[", "$[] legacy arithmetic expansion"),
    (r"~\[", "Zsh-style parameter expansion"),
    (r"\(e:", "Zsh-style glob qualifiers"),
    (r"\(\+", "Zsh glob qualifier with command execution"),
    (
        r"\}[\s]*always[\s]*\{",
        "Zsh always block (try/always construct)",
    ),
    (r"<#", "PowerShell comment syntax"),
];

fn validate_dangerous_patterns(context: &ValidationContext) -> PermissionResult {
    let unquoted = &context.unquoted_content;

    // Special handling for backticks — check for UNESCAPED backticks only.
    if has_unescaped_char(unquoted, '`') {
        return ask("Command contains backticks (`) for command substitution");
    }

    for (pattern, message) in COMMAND_SUBSTITUTION_PATTERNS {
        if cached_js_regex(pattern).is_match(unquoted) {
            return ask(&format!("Command contains {message}"));
        }
    }

    passthrough("No dangerous patterns")
}

// ============================================================================
// `validateRedirections` (bashSecurity.ts:875)
// ============================================================================

fn validate_redirections(context: &ValidationContext) -> PermissionResult {
    let fully_unquoted = &context.fully_unquoted_content;

    if fully_unquoted.contains('<') {
        return ask("Command contains input redirection (<) which could read sensitive files");
    }
    if fully_unquoted.contains('>') {
        return ask("Command contains output redirection (>) which could write to arbitrary files");
    }

    passthrough("No redirections")
}

// ============================================================================
// `validateNewlines` (bashSecurity.ts:905)
// ============================================================================

/// `(?<![\s]\\)[\n\r][\s]*\S` on the pre-strip content. Rust regex has no
/// lookbehind, so the negative lookbehind is an explicit check.
fn validate_newlines(context: &ValidationContext) -> PermissionResult {
    let pre_strip_content = &context.fully_unquoted_pre_strip;
    let chars: Vec<char> = pre_strip_content.chars().collect();

    if !chars.iter().any(|c| matches!(c, '\n' | '\r')) {
        return passthrough("No newlines");
    }

    for (p, ch) in chars.iter().enumerate() {
        if !matches!(ch, '\n' | '\r') {
            continue;
        }
        // Backslash-newline continuations at word boundaries are safe.
        let preceded_by_ws_backslash =
            p >= 2 && chars[p - 1] == '\\' && is_js_whitespace(chars[p - 2]);
        if preceded_by_ws_backslash {
            continue;
        }
        let mut q = p + 1;
        while q < chars.len() && is_js_whitespace(chars[q]) {
            q += 1;
        }
        if q < chars.len() {
            return ask("Command contains newlines that could separate multiple commands");
        }
    }

    passthrough("Newlines appear to be within data")
}

// ============================================================================
// `validateCarriageReturn` (bashSecurity.ts:971)
// ============================================================================

fn validate_carriage_return(context: &ValidationContext) -> PermissionResult {
    let original = &context.original_command;
    if !original.contains('\r') {
        return passthrough("No carriage return");
    }

    let chars: Vec<char> = original.chars().collect();
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut escaped = false;
    for &c in &chars {
        if escaped {
            escaped = false;
            continue;
        }
        if c == '\\' && !in_single_quote {
            escaped = true;
            continue;
        }
        if c == '\'' && !in_double_quote {
            in_single_quote = !in_single_quote;
            continue;
        }
        if c == '"' && !in_single_quote {
            in_double_quote = !in_double_quote;
            continue;
        }
        if c == '\r' && !in_double_quote {
            return ask(
                "Command contains carriage return (\\r) which shell-quote and bash tokenize differently",
            );
        }
    }

    passthrough("CR only inside double quotes")
}

// ============================================================================
// `validateIFSInjection` (bashSecurity.ts:1017)
// ============================================================================

fn validate_ifs_injection(context: &ValidationContext) -> PermissionResult {
    let original = &context.original_command;

    // `\$IFS|\$\{[^}]*IFS`.
    let chars: Vec<char> = original.chars().collect();
    let mut found = find_subslice(&chars, 0, "$IFS").is_some();
    if !found {
        let mut i = 0;
        while i + 1 < chars.len() {
            if chars[i] == '$' && chars[i + 1] == '{' {
                let mut j = i + 2;
                while j < chars.len() && chars[j] != '}' {
                    if chars[j] == 'I'
                        && chars.get(j + 1) == Some(&'F')
                        && chars.get(j + 2) == Some(&'S')
                    {
                        found = true;
                        break;
                    }
                    j += 1;
                }
            }
            if found {
                break;
            }
            i += 1;
        }
    }
    if found {
        return ask("Command contains IFS variable usage which could bypass security validation");
    }

    passthrough("No IFS injection detected")
}

// ============================================================================
// `validateProcEnvironAccess` (bashSecurity.ts:1041)
// ============================================================================

fn validate_proc_environ_access(context: &ValidationContext) -> PermissionResult {
    let original = &context.original_command;
    let chars: Vec<char> = original.chars().collect();

    // `\/proc\/.*\/environ`, where `.` stops at line terminators.
    let mut i = 0;
    while i + 6 <= chars.len() {
        if chars_start_with(&chars, i, "/proc/") {
            let mut j = i + 6;
            while j < chars.len() {
                if matches!(chars[j], '\n' | '\r' | '\u{2028}' | '\u{2029}') {
                    break;
                }
                if chars_start_with(&chars, j, "/environ") {
                    return ask(
                        "Command accesses /proc/*/environ which could expose sensitive environment variables",
                    );
                }
                j += 1;
            }
        }
        i += 1;
    }

    passthrough("No /proc/environ access detected")
}

// ============================================================================
// `validateMalformedTokenInjection` (bashSecurity.ts:1082)
// ============================================================================

fn validate_malformed_token_injection(context: &ValidationContext) -> PermissionResult {
    let original = &context.original_command;

    let Ok(parsed) = parse_shell_tokens(original, &|_| None) else {
        return passthrough("Parse failed, handled elsewhere");
    };

    let has_command_separator = parsed
        .iter()
        .any(|entry| matches!(entry, ShellToken::Op(op) if op == ";" || op == "&&" || op == "||"));
    if !has_command_separator {
        return passthrough("No command separators");
    }

    if has_malformed_tokens(original, &parsed) {
        return ask(
            "Command contains ambiguous syntax with command separators that could be misinterpreted",
        );
    }

    passthrough("No malformed token injection detected")
}

// ============================================================================
// `hasMalformedTokens` / `hasShellQuoteSingleQuoteBug`
// (utils/bash/shellQuote.ts:117 / :190)
// ============================================================================

/// `hasMalformedTokens(command, parsed)`.
fn has_malformed_tokens(command: &str, parsed: &[ShellToken]) -> bool {
    let chars: Vec<char> = command.chars().collect();
    let mut in_single = false;
    let mut in_double = false;
    let mut double_count = 0usize;
    let mut single_count = 0usize;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' && !in_single {
            i += 2;
            continue;
        }
        if c == '"' && !in_single {
            double_count += 1;
            in_double = !in_double;
        } else if c == '\'' && !in_double {
            single_count += 1;
            in_single = !in_single;
        }
        i += 1;
    }
    if double_count % 2 != 0 || single_count % 2 != 0 {
        return true;
    }

    for entry in parsed {
        let ShellToken::Str(text) = entry else {
            continue;
        };
        let count = |c: char| text.chars().filter(|x| *x == c).count();
        if count('{') != count('}') {
            return true;
        }
        if count('(') != count(')') {
            return true;
        }
        if count('[') != count(']') {
            return true;
        }
        // Quotes not preceded by a backslash (1-char lookbehind).
        let unescaped = |quote: char| {
            let chars: Vec<char> = text.chars().collect();
            chars
                .iter()
                .enumerate()
                .filter(|(idx, c)| **c == quote && (*idx == 0 || chars[idx - 1] != '\\'))
                .count()
        };
        if unescaped('"') % 2 != 0 {
            return true;
        }
        if unescaped('\'') % 2 != 0 {
            return true;
        }
    }
    false
}

/// `hasShellQuoteSingleQuoteBug(command)`.
fn has_shell_quote_single_quote_bug(command: &str) -> bool {
    let chars: Vec<char> = command.chars().collect();
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut i = 0;
    while i < chars.len() {
        let char_ = chars[i];

        if char_ == '\\' && !in_single_quote {
            i += 2;
            continue;
        }

        if char_ == '"' && !in_single_quote {
            in_double_quote = !in_double_quote;
            i += 1;
            continue;
        }

        if char_ == '\'' && !in_double_quote {
            in_single_quote = !in_single_quote;

            if !in_single_quote {
                let mut backslash_count = 0usize;
                let mut j = i;
                while j > 0 && chars[j - 1] == '\\' {
                    backslash_count += 1;
                    j -= 1;
                }
                if backslash_count > 0 && backslash_count % 2 == 1 {
                    return true;
                }
                if backslash_count > 0 && backslash_count % 2 == 0 && chars[i + 1..].contains(&'\'')
                {
                    return true;
                }
            }
            i += 1;
            continue;
        }

        i += 1;
    }

    false
}

// ============================================================================
// `validateObfuscatedFlags` (bashSecurity.ts:1130)
// ============================================================================

/// `/^-+[class]/` on a string.
fn starts_with_dashes_then(text: &str, class: fn(char) -> bool) -> bool {
    let mut saw_dash = false;
    for c in text.chars() {
        if c == '-' {
            saw_dash = true;
            continue;
        }
        return saw_dash && class(c);
    }
    false
}

/// `/^-+$/`.
fn only_dashes(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| c == '-')
}

/// `FLAG_CONTINUATION_CHARS` — `/[a-zA-Z0-9\\${`-]/`, plus the alphanumeric
/// variant used inside the chain walk.
fn is_flag_continuation(c: char) -> bool {
    matches!(c, 'a'..='z' | 'A'..='Z' | '0'..='9' | '\\' | '$' | '{' | '`' | '-')
}

fn is_flag_char(c: char) -> bool {
    matches!(c, 'a'..='z' | 'A'..='Z' | '0'..='9' | '$' | '`')
}

fn is_alnum_or_expansion(c: char) -> bool {
    matches!(c, 'a'..='z' | 'A'..='Z' | '0'..='9' | '$' | '`')
}

/// The `hasFlagCharsInNextQuote` IIFE: follow the chain of adjacent quoted
/// segments and report whether the concatenation forms an obfuscated flag.
fn flag_chain_detects(chars: &[char], pos_start: usize, inside_quote: &str) -> bool {
    let n = chars.len();
    let mut combined = inside_quote.to_string();
    let mut pos = pos_start;
    while pos < n && matches!(chars[pos], '\'' | '"' | '`') {
        let seg_quote = chars[pos];
        let mut end = pos + 1;
        while end < n && chars[end] != seg_quote {
            end += 1;
        }
        let segment: String = chars[pos + 1..end].iter().collect();
        combined.push_str(&segment);

        if starts_with_dashes_then(&combined, is_flag_char) {
            return true;
        }

        let prior_content: String = if !segment.is_empty() {
            let combined_chars: Vec<char> = combined.chars().collect();
            combined_chars[..combined_chars.len() - segment.chars().count()]
                .iter()
                .collect()
        } else {
            combined.clone()
        };
        if only_dashes(&prior_content) && segment.chars().any(is_alnum_or_expansion) {
            return true;
        }

        if end >= n {
            break;
        }
        pos = end + 1;
    }
    if pos < n && is_flag_continuation(chars[pos]) {
        if only_dashes(&combined) || combined.is_empty() {
            let next_char = chars[pos];
            if next_char == '-' {
                return true;
            }
            if matches!(next_char, 'a'..='z' | 'A'..='Z' | '0'..='9' | '\\' | '$' | '{' | '`')
                && !combined.is_empty()
            {
                return true;
            }
        }
        if combined.starts_with('-') {
            return true;
        }
    }
    false
}

fn validate_obfuscated_flags(context: &ValidationContext) -> PermissionResult {
    let original = &context.original_command;
    let base_command = &context.base_command;
    let message = "Command contains quoted characters in flag names";

    let has_shell_operators = original.chars().any(|c| matches!(c, '|' | '&' | ';'));
    if base_command == "echo" && !has_shell_operators {
        return passthrough("echo command is safe and has no dangerous flags");
    }

    // 1. ANSI-C quoting.
    if cached_js_regex(r"\$'[^']*'").is_match(original) {
        return ask("Command contains ANSI-C quoting which can hide characters");
    }

    // 2. Locale quoting.
    if cached_js_regex(r#"\$"[^"]*""#).is_match(original) {
        return ask("Command contains locale quoting which can hide characters");
    }

    // 3. Empty special quotes followed by dash.
    if cached_js_regex(r#"\$['"]{2}[\s]*-"#).is_match(original) {
        return ask("Command contains empty special quotes before dash (potential bypass)");
    }

    // 4. Any sequence of empty quotes followed by dash.
    if cached_js_regex(r#"(?:^|[\s])(?:''|"")+[\s]*-"#).is_match(original) {
        return ask("Command contains empty quotes before dash (potential bypass)");
    }

    // 4b. Homogeneous empty quote pair adjacent to a quoted dash.
    if cached_js_regex(r#"(?:""|'')+['"]-"#).is_match(original) {
        return ask(
            "Command contains empty quote pair adjacent to quoted dash (potential flag obfuscation)",
        );
    }

    // 4c. 3+ consecutive quotes at word start.
    if cached_js_regex(r#"(?:^|[\s])['"]{3,}"#).is_match(original) {
        return ask(
            "Command contains consecutive quote characters at word start (potential obfuscation)",
        );
    }

    let chars: Vec<char> = original.chars().collect();
    let n = chars.len();
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut escaped = false;

    for i in 0..n.saturating_sub(1) {
        let current_char = chars[i];
        let next_char = chars[i + 1];

        if escaped {
            escaped = false;
            continue;
        }

        if current_char == '\\' && !in_single_quote {
            escaped = true;
            continue;
        }

        if current_char == '\'' && !in_double_quote {
            in_single_quote = !in_single_quote;
            continue;
        }

        if current_char == '"' && !in_single_quote {
            in_double_quote = !in_double_quote;
            continue;
        }

        if in_single_quote || in_double_quote {
            continue;
        }

        // Whitespace followed by a quote: quoted flag pieces.
        if is_js_whitespace(current_char) && matches!(next_char, '\'' | '"' | '`') {
            let quote_char = next_char;
            let mut j = i + 2;
            let mut inside_quote = String::new();
            while j < n && chars[j] != quote_char {
                inside_quote.push(chars[j]);
                j += 1;
            }
            let char_after_quote = chars.get(j + 1).copied();
            let has_flag_chars_inside = starts_with_dashes_then(&inside_quote, is_flag_char);
            let has_flag_chars_continuing =
                only_dashes(&inside_quote) && char_after_quote.is_some_and(is_flag_continuation);
            let has_flag_chars_in_next_quote = (inside_quote.is_empty()
                || only_dashes(&inside_quote))
                && char_after_quote.is_some_and(|c| matches!(c, '\'' | '"' | '`'))
                && flag_chain_detects(&chars, j + 1, &inside_quote);

            if j < n
                && chars[j] == quote_char
                && (has_flag_chars_inside
                    || has_flag_chars_continuing
                    || has_flag_chars_in_next_quote)
            {
                return ask(message);
            }
        }

        // Whitespace followed by a dash: collect the flag content.
        if is_js_whitespace(current_char) && next_char == '-' {
            let mut j = i + 1;
            let mut flag_content = String::new();
            while j < n {
                let flag_char = chars[j];
                if is_js_whitespace(flag_char) || flag_char == '=' {
                    break;
                }
                if matches!(flag_char, '\'' | '"' | '`') {
                    // `cut -d'"'` is the one legitimate quoted-delimiter form.
                    if base_command == "cut" && flag_content == "-d" {
                        break;
                    }
                    if j + 1 < n {
                        let next_flag_char = chars[j + 1];
                        if !matches!(
                            next_flag_char,
                            'a'..='z' | 'A'..='Z' | '0'..='9' | '_' | '\'' | '"' | '-'
                        ) {
                            break;
                        }
                    }
                }
                flag_content.push(flag_char);
                j += 1;
            }

            if flag_content.contains('"') || flag_content.contains('\'') {
                return ask(message);
            }
        }
    }

    if cached_js_regex(r#"[\s]['"`]-"#).is_match(&context.fully_unquoted_content) {
        return ask(message);
    }

    if cached_js_regex(r#"['"`]{2}-"#).is_match(&context.fully_unquoted_content) {
        return ask(message);
    }

    passthrough("No obfuscated flags detected")
}

// ============================================================================
// `validateBackslashEscapedWhitespace` / `...Operators`
// (bashSecurity.ts:1549 / :1631)
// ============================================================================

fn has_backslash_escaped_whitespace(command: &str) -> bool {
    let chars: Vec<char> = command.chars().collect();
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut i = 0;
    while i < chars.len() {
        let char_ = chars[i];

        if char_ == '\\' && !in_single_quote {
            if !in_double_quote {
                if matches!(chars.get(i + 1), Some(' ' | '\t')) {
                    return true;
                }
            }
            i += 2;
            continue;
        }

        if char_ == '"' && !in_single_quote {
            in_double_quote = !in_double_quote;
            i += 1;
            continue;
        }

        if char_ == '\'' && !in_double_quote {
            in_single_quote = !in_single_quote;
            i += 1;
            continue;
        }

        i += 1;
    }

    false
}

fn validate_backslash_escaped_whitespace(context: &ValidationContext) -> PermissionResult {
    if has_backslash_escaped_whitespace(&context.original_command) {
        return ask(
            "Command contains backslash-escaped whitespace that could alter command parsing",
        );
    }

    passthrough("No backslash-escaped whitespace")
}

/// `SHELL_OPERATORS` — `(` and `)` are deliberately absent (splitCommand
/// round-trips `\(` / `\)`).
const SHELL_OPERATORS: [char; 5] = [';', '|', '&', '<', '>'];

fn has_backslash_escaped_operator(command: &str) -> bool {
    let chars: Vec<char> = command.chars().collect();
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut i = 0;
    while i < chars.len() {
        let char_ = chars[i];

        // Handle the backslash FIRST, before quote toggles: inside double
        // quotes `\"` is an escape, not a closing quote.
        if char_ == '\\' && !in_single_quote {
            if !in_double_quote {
                if let Some(next) = chars.get(i + 1) {
                    if SHELL_OPERATORS.contains(next) {
                        return true;
                    }
                }
            }
            // Skip the escaped character unconditionally.
            i += 2;
            continue;
        }

        if char_ == '\'' && !in_double_quote {
            in_single_quote = !in_single_quote;
            i += 1;
            continue;
        }
        if char_ == '"' && !in_single_quote {
            in_double_quote = !in_double_quote;
            i += 1;
            continue;
        }

        i += 1;
    }

    false
}

fn validate_backslash_escaped_operators(context: &ValidationContext) -> PermissionResult {
    // The tree-sitter short-circuit of the legacy validator is unreachable on
    // the sync path (no AST is available), so the regex check always runs.
    if has_backslash_escaped_operator(&context.original_command) {
        return ask(
            "Command contains a backslash before a shell operator (;, |, &, <, >) which can hide command structure",
        );
    }

    passthrough("No backslash-escaped operators")
}

// ============================================================================
// `validateUnicodeWhitespace` (bashSecurity.ts:1902)
// ============================================================================

/// `UNICODE_WS_RE` — note U+200B is deliberately NOT in the set.
fn is_unicode_whitespace_blocked(c: char) -> bool {
    matches!(
        c,
        '\u{00A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

fn validate_unicode_whitespace(context: &ValidationContext) -> PermissionResult {
    if context
        .original_command
        .chars()
        .any(is_unicode_whitespace_blocked)
    {
        return ask(
            "Command contains Unicode whitespace characters that could cause parsing inconsistencies",
        );
    }
    passthrough("No Unicode whitespace")
}

// ============================================================================
// `validateMidWordHash` (bashSecurity.ts:1919)
// ============================================================================

/// `\S(?<!\$\{)#`: a `#` preceded by a non-whitespace character, excluding
/// the bash `${#var}` string-length form. Hand-rolled because Rust regex has
/// no lookbehind.
fn has_mid_word_hash(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    for (j, c) in chars.iter().enumerate() {
        if *c != '#' || j == 0 {
            continue;
        }
        if is_js_whitespace(chars[j - 1]) {
            continue;
        }
        if j >= 2 && chars[j - 2] == '$' && chars[j - 1] == '{' {
            continue;
        }
        return true;
    }
    false
}

/// `unquotedKeepQuoteChars.replace(/\\+\n/g, ...)`: an odd backslash run before
/// a newline drops one backslash and the newline; an even run is kept verbatim.
fn join_backslash_newlines(content: &str) -> String {
    let chars: Vec<char> = content.chars().collect();
    let mut out = String::with_capacity(content.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' {
            let start = i;
            while i < chars.len() && chars[i] == '\\' {
                i += 1;
            }
            let count = i - start;
            if chars.get(i) == Some(&'\n') {
                let keep = if count % 2 == 1 { count - 1 } else { count };
                for _ in 0..keep {
                    out.push('\\');
                }
                if count % 2 == 0 {
                    out.push('\n');
                }
                i += 1;
            } else {
                for _ in 0..count {
                    out.push('\\');
                }
            }
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

fn validate_mid_word_hash(context: &ValidationContext) -> PermissionResult {
    let unquoted = &context.unquoted_keep_quote_chars;
    let joined = join_backslash_newlines(unquoted);
    if has_mid_word_hash(unquoted) || has_mid_word_hash(&joined) {
        return ask(
            "Command contains mid-word # which is parsed differently by shell-quote vs bash",
        );
    }
    passthrough("No mid-word hash")
}

// ============================================================================
// `validateCommentQuoteDesync` (bashSecurity.ts:1990)
// ============================================================================

fn validate_comment_quote_desync(context: &ValidationContext) -> PermissionResult {
    // The tree-sitter short-circuit is unreachable on the sync path.
    let original = &context.original_command;
    let chars: Vec<char> = original.chars().collect();

    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut escaped = false;
    let mut i = 0;
    while i < chars.len() {
        let char_ = chars[i];

        if escaped {
            escaped = false;
            i += 1;
            continue;
        }

        if in_single_quote {
            if char_ == '\'' {
                in_single_quote = false;
            }
            i += 1;
            continue;
        }

        if char_ == '\\' {
            escaped = true;
            i += 1;
            continue;
        }

        if in_double_quote {
            if char_ == '"' {
                in_double_quote = false;
            }
            i += 1;
            continue;
        }

        if char_ == '\'' {
            in_single_quote = true;
            i += 1;
            continue;
        }

        if char_ == '"' {
            in_double_quote = true;
            i += 1;
            continue;
        }

        if char_ == '#' {
            let line_end = chars[i + 1..].iter().position(|c| *c == '\n');
            let comment_end = line_end.map_or(chars.len(), |rel| i + 1 + rel);
            let comment_text = &chars[i + 1..comment_end];
            if comment_text.iter().any(|c| *c == '\'' || *c == '"') {
                return ask(
                    "Command contains quote characters inside a # comment which can desync quote tracking",
                );
            }
            match line_end {
                None => break,
                Some(rel) => {
                    i += 1 + rel; // Loop increment moves past the newline.
                }
            }
            i += 1;
            continue;
        }

        i += 1;
    }

    passthrough("No comment quote desync")
}

// ============================================================================
// `validateQuotedNewline` (bashSecurity.ts:2109)
// ============================================================================

fn validate_quoted_newline(context: &ValidationContext) -> PermissionResult {
    let original = &context.original_command;
    if !original.contains('\n') || !original.contains('#') {
        return passthrough("No newline or no hash");
    }

    let chars: Vec<char> = original.chars().collect();
    let mut in_single_quote = false;
    let mut in_double_quote = false;
    let mut escaped = false;
    let mut i = 0;
    while i < chars.len() {
        let char_ = chars[i];

        if escaped {
            escaped = false;
            i += 1;
            continue;
        }

        if char_ == '\\' && !in_single_quote {
            escaped = true;
            i += 1;
            continue;
        }

        if char_ == '\'' && !in_double_quote {
            in_single_quote = !in_single_quote;
            i += 1;
            continue;
        }

        if char_ == '"' && !in_single_quote {
            in_double_quote = !in_double_quote;
            i += 1;
            continue;
        }

        // A newline inside quotes: the next line must not be stripped by
        // stripCommentLines (`trim().startsWith('#')`).
        if char_ == '\n' && (in_single_quote || in_double_quote) {
            let line_start = i + 1;
            let next_newline = chars[line_start..].iter().position(|c| *c == '\n');
            let line_end = next_newline.map_or(chars.len(), |rel| line_start + rel);
            let next_line: String = chars[line_start..line_end].iter().collect();
            if js_trim(&next_line).starts_with('#') {
                return ask(
                    "Command contains a quoted newline followed by a #-prefixed line, which can hide arguments from line-based permission checks",
                );
            }
        }

        i += 1;
    }

    passthrough("No quoted newline-hash pattern")
}

// ============================================================================
// `validateBraceExpansion` (bashSecurity.ts:1751)
// ============================================================================

fn is_escaped_at_position(content: &[char], pos: usize) -> bool {
    let mut backslash_count = 0usize;
    let mut i = pos;
    while i > 0 && content[i - 1] == '\\' {
        backslash_count += 1;
        i -= 1;
    }
    backslash_count % 2 == 1
}

fn validate_brace_expansion(context: &ValidationContext) -> PermissionResult {
    let pre_strip_chars: Vec<char> = context.fully_unquoted_pre_strip.chars().collect();

    let mut unescaped_open_braces = 0usize;
    let mut unescaped_close_braces = 0usize;
    for (i, c) in pre_strip_chars.iter().enumerate() {
        if *c == '{' && !is_escaped_at_position(&pre_strip_chars, i) {
            unescaped_open_braces += 1;
        } else if *c == '}' && !is_escaped_at_position(&pre_strip_chars, i) {
            unescaped_close_braces += 1;
        }
    }

    // Only CLOSE > OPEN is the quoted-brace-stripping attack signature.
    if unescaped_open_braces > 0 && unescaped_close_braces > unescaped_open_braces {
        return ask(
            "Command has excess closing braces after quote stripping, indicating possible brace expansion obfuscation",
        );
    }

    // A quoted single brace inside an unquoted brace context is the attack
    // primitive.
    if unescaped_open_braces > 0 {
        let orig: Vec<char> = context.original_command.chars().collect();
        let quoted_brace = orig.windows(3).any(|w| {
            matches!(w[0], '\'' | '"') && matches!(w[1], '{' | '}') && matches!(w[2], '\'' | '"')
        });
        if quoted_brace {
            return ask(
                "Command contains quoted brace character inside brace context (potential brace expansion obfuscation)",
            );
        }
    }

    for i in 0..pre_strip_chars.len() {
        if pre_strip_chars[i] != '{' || is_escaped_at_position(&pre_strip_chars, i) {
            continue;
        }

        let mut depth = 1i64;
        let mut matching_close: Option<usize> = None;
        for j in i + 1..pre_strip_chars.len() {
            let ch = pre_strip_chars[j];
            if ch == '{' && !is_escaped_at_position(&pre_strip_chars, j) {
                depth += 1;
            } else if ch == '}' && !is_escaped_at_position(&pre_strip_chars, j) {
                depth -= 1;
                if depth == 0 {
                    matching_close = Some(j);
                    break;
                }
            }
        }

        let Some(matching_close) = matching_close else {
            continue;
        };

        let mut inner_depth = 0i64;
        for k in i + 1..matching_close {
            let ch = pre_strip_chars[k];
            if ch == '{' && !is_escaped_at_position(&pre_strip_chars, k) {
                inner_depth += 1;
            } else if ch == '}' && !is_escaped_at_position(&pre_strip_chars, k) {
                inner_depth -= 1;
            } else if inner_depth == 0
                && (ch == ','
                    || (ch == '.' && k + 1 < matching_close && pre_strip_chars[k + 1] == '.'))
            {
                return ask("Command contains brace expansion that could alter command parsing");
            }
        }
    }

    passthrough("No brace expansion detected")
}

// ============================================================================
// `validateZshDangerousCommands` (bashSecurity.ts:2186)
// ============================================================================

fn validate_zsh_dangerous_commands(context: &ValidationContext) -> PermissionResult {
    const ZSH_DANGEROUS_COMMANDS: &[&str] = &[
        "zmodload", "emulate", "sysopen", "sysread", "syswrite", "sysseek", "zpty", "ztcp",
        "zsocket", "mapfile", "zf_rm", "zf_mv", "zf_ln", "zf_chmod", "zf_chown", "zf_mkdir",
        "zf_rmdir", "zf_chgrp",
    ];
    const ZSH_PRECOMMAND_MODIFIERS: &[&str] = &["command", "builtin", "noglob", "nocorrect"];

    let original = &context.original_command;
    let trimmed = js_trim(original);

    // JS `trimmed.split(/\s+/)`: split at each run of JS whitespace. `trimmed`
    // has no leading/trailing JS-whitespace, and JS `"".split(/\s+/)` is `[""]`.
    let mut tokens: Vec<&str> = Vec::new();
    if trimmed.is_empty() {
        tokens.push("");
    } else {
        let mut start = 0;
        let mut in_separator = false;
        for (offset, ch) in trimmed.char_indices() {
            if is_js_whitespace(ch) {
                if !in_separator {
                    tokens.push(&trimmed[start..offset]);
                    in_separator = true;
                }
            } else if in_separator {
                in_separator = false;
                start = offset;
            }
        }
        if !in_separator {
            tokens.push(&trimmed[start..]);
        }
    }

    let mut base_cmd = "";
    for token in &tokens {
        // Skip env var assignments (VAR=value).
        if is_env_assignment(token) {
            continue;
        }
        // Skip Zsh precommand modifiers.
        if ZSH_PRECOMMAND_MODIFIERS.contains(token) {
            continue;
        }
        base_cmd = token;
        break;
    }

    if ZSH_DANGEROUS_COMMANDS.contains(&base_cmd) {
        return ask(format!(
            "Command uses Zsh-specific '{base_cmd}' which can bypass security checks"
        ));
    }

    if base_cmd == "fc" && has_fc_editor_flag(trimmed) {
        return ask("Command uses 'fc -e' which can execute arbitrary commands via editor");
    }

    passthrough("No Zsh dangerous commands")
}

/// `/^[A-Za-z_]\w*=/`.
fn is_env_assignment(token: &str) -> bool {
    let mut chars = token.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    for c in chars {
        if c == '=' {
            return true;
        }
        if !is_word_char(c) {
            return false;
        }
    }
    false
}
/// `/\s-\S*e/`.
fn has_fc_editor_flag(trimmed: &str) -> bool {
    let chars: Vec<char> = trimmed.chars().collect();
    for i in 0..chars.len() {
        if !is_js_whitespace(chars[i]) || chars.get(i + 1) != Some(&'-') {
            continue;
        }
        let mut j = i + 2;
        while j < chars.len() && !is_js_whitespace(chars[j]) {
            if chars[j] == 'e' {
                return true;
            }
            j += 1;
        }
    }
    false
}

// ============================================================================
// `stripSafeHeredocSubstitutions` / `hasSafeHeredocSubstitution`
// (bashSecurity.ts:521 / :581)
// ============================================================================

/// Detects well-formed `$(cat <<'DELIM'...DELIM)` heredoc substitution
/// patterns and returns the command with matched heredocs stripped, or `None`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn strip_safe_heredoc_substitutions(command: &str) -> Option<String> {
    if !heredoc_in_substitution(command) {
        return None;
    }

    let chars: Vec<char> = command.chars().collect();
    let n = chars.len();
    let mut result = command.to_string();
    let mut found = false;
    let mut ranges: Vec<(usize, usize)> = Vec::new();

    let mut search_from = 0;
    while search_from < n {
        let Some(start) = find_subslice(&chars, search_from, "$(cat") else {
            break;
        };
        let mut i = start + 5;
        while i < n && (chars[i] == ' ' || chars[i] == '\t') {
            i += 1;
        }
        if chars.get(i) != Some(&'<') || chars.get(i + 1) != Some(&'<') {
            search_from = start + 1;
            continue;
        }
        i += 2;
        let is_dash = chars.get(i) == Some(&'-');
        if is_dash {
            i += 1;
        }
        while i < n && (chars[i] == ' ' || chars[i] == '\t') {
            i += 1;
        }
        let mut matched: Option<(String, usize)> = None;
        if chars.get(i) == Some(&'\'') {
            let mut q = i;
            while chars.get(q) == Some(&'\'') {
                q += 1;
            }
            let word_start = q;
            if chars
                .get(q)
                .is_some_and(|c| c.is_ascii_alphabetic() || *c == '_')
            {
                let mut w = q + 1;
                while w < n && is_word_char(chars[w]) {
                    w += 1;
                }
                let word: String = chars[word_start..w].iter().collect();
                let mut c = w;
                while chars.get(c) == Some(&'\'') {
                    c += 1;
                }
                if c > w {
                    matched = Some((word, c));
                }
            }
        } else if chars.get(i) == Some(&'\\') {
            let word_start = i + 1;
            if chars
                .get(word_start)
                .is_some_and(|c| c.is_ascii_alphabetic() || *c == '_')
            {
                let mut w = word_start + 1;
                while w < n && is_word_char(chars[w]) {
                    w += 1;
                }
                matched = Some((chars[word_start..w].iter().collect(), w));
            }
        }
        let Some((delimiter, operator_end)) = matched else {
            search_from = start + 1;
            continue;
        };
        // Each matched candidate consumes the scan position, like the global
        // regex's lastIndex.
        search_from = operator_end;

        if start > 0 && chars[start - 1] == '\\' {
            continue;
        }

        let after_operator = &chars[operator_end..];
        let Some(open_line_end) = after_operator.iter().position(|c| *c == '\n') else {
            continue;
        };
        if !after_operator[..open_line_end]
            .iter()
            .all(|c| *c == ' ' || *c == '\t')
        {
            continue;
        }

        let body_start = operator_end + open_line_end + 1;
        let body_lines = split_lines(&chars[body_start..]);
        let joined_len = |upto: usize| -> usize { body_lines[..upto].join("\n").chars().count() };

        for (i, raw_line) in body_lines.iter().enumerate() {
            let line: String = if is_dash {
                raw_line.trim_start_matches('\t').to_string()
            } else {
                raw_line.clone()
            };
            if let Some(after) = line.strip_prefix(&delimiter[..]) {
                let mut close_pos: Option<usize> = None;
                if leading_paren_col(after).is_some() {
                    let line_start = body_start + joined_len(i) + if i > 0 { 1 } else { 0 };
                    close_pos = chars[line_start..]
                        .iter()
                        .position(|c| *c == ')')
                        .map(|rel| line_start + rel);
                } else if after.is_empty() {
                    if let Some(next_line) = body_lines.get(i + 1) {
                        if leading_paren_col(next_line).is_some() {
                            let next_line_start = body_start + joined_len(i + 1) + 1;
                            close_pos = chars[next_line_start..]
                                .iter()
                                .position(|c| *c == ')')
                                .map(|rel| next_line_start + rel);
                        }
                    }
                }
                if let Some(close_pos) = close_pos {
                    ranges.push((start, close_pos + 1));
                    found = true;
                }
                break;
            }
        }
    }

    if !found {
        return None;
    }
    // JS `slice` clamps out-of-range indices (and duplicates an overlap when a
    // stale `start` runs past a removed `end`), so reproduce that exactly.
    for (start, end) in ranges.iter().rev() {
        let chars_result: Vec<char> = result.chars().collect();
        let len = chars_result.len();
        let s = (*start).min(len);
        let e = (*end).min(len);
        let mut next: Vec<char> = chars_result[..s].to_vec();
        next.extend_from_slice(&chars_result[e..]);
        result = next.into_iter().collect();
    }
    Some(result)
}

/// Detection-only check: does the command contain a safe heredoc substitution?
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn has_safe_heredoc_substitution(command: &str) -> bool {
    strip_safe_heredoc_substitutions(command).is_some()
}

// ============================================================================
// `bashCommandIsSafe_DEPRECATED` (bashSecurity.ts:2257)
// ============================================================================

type Validator = fn(&ValidationContext) -> PermissionResult;

/// `/[\x00-\x08\x0B\x0C\x0E-\x1F\x7F]/` — tab, newline and CR excluded.
fn contains_control_char(command: &str) -> bool {
    command.chars().any(|c| {
        matches!(
            c,
            '\u{0}'..='\u{8}' | '\u{b}' | '\u{c}' | '\u{e}'..='\u{1f}' | '\u{7f}'
        )
    })
}

const EARLY_VALIDATORS: &[Validator] = &[
    validate_empty,
    validate_incomplete_commands,
    validate_safe_command_substitution,
    validate_git_commit,
];

/// `(validator, isNonMisparsing)`: non-misparsing `ask` results are deferred so
/// a later misparsing validator can win (the legacy loop's short-circuit fix).
const MAIN_VALIDATORS: &[(Validator, bool)] = &[
    (validate_obfuscated_flags, false),
    (validate_jq_command, false),
    (validate_shell_metacharacters, false),
    (validate_dangerous_variables, false),
    (validate_comment_quote_desync, false),
    (validate_quoted_newline, false),
    (validate_carriage_return, false),
    (validate_newlines, true),
    (validate_ifs_injection, false),
    (validate_proc_environ_access, false),
    (validate_dangerous_patterns, false),
    (validate_redirections, true),
    (validate_backslash_escaped_whitespace, false),
    (validate_backslash_escaped_operators, false),
    (validate_unicode_whitespace, false),
    (validate_mid_word_hash, false),
    (validate_brace_expansion, false),
    (validate_zsh_dangerous_commands, false),
    (validate_malformed_token_injection, false),
];

/// `bashCommandIsSafe_DEPRECATED(command)` — the sync regex/shell-quote gate.
pub fn bash_command_is_safe_deprecated(command: &str) -> BashSecurityResult {
    // SECURITY: Block control characters before any other processing.
    if contains_control_char(command) {
        return BashSecurityResult::ask_with_flag(
            "Command contains non-printable control characters that could be used to bypass security checks",
        );
    }

    // SECURITY: shell-quote mis-handles backslashes inside single quotes.
    if has_shell_quote_single_quote_bug(command) {
        return BashSecurityResult::ask_with_flag(
            "Command contains single-quoted backslash pattern that could bypass security checks",
        );
    }

    // SECURITY: strip quoted/escaped heredoc bodies (literal text) before the
    // validators; unquoted heredocs keep their bodies visible.
    let salt = placeholder_salt_for(command);
    let (processed_command, _heredocs) = extract_heredocs(command, &salt, true);

    let base_command = command.split(' ').next().unwrap_or("");
    let quote = extract_quoted_content(&processed_command, base_command == "jq");

    let context = ValidationContext {
        original_command: command.to_string(),
        base_command: base_command.to_string(),
        unquoted_content: quote.with_double_quotes,
        fully_unquoted_content: strip_safe_redirections(&quote.fully_unquoted),
        fully_unquoted_pre_strip: quote.fully_unquoted,
        unquoted_keep_quote_chars: quote.unquoted_keep_quote_chars,
    };

    for validator in EARLY_VALIDATORS {
        let result = validator(&context);
        match result.behavior {
            PermissionBehavior::Allow => {
                return BashSecurityResult::passthrough(decision_reason_message(&result));
            }
            PermissionBehavior::Passthrough => {}
            _ => {
                return BashSecurityResult::ask_with_flag(
                    result
                        .message
                        .unwrap_or_else(|| "Command allowed".to_string()),
                );
            }
        }
    }

    let mut deferred_non_misparsing_result: Option<PermissionResult> = None;
    for (validator, non_misparsing) in MAIN_VALIDATORS {
        let result = validator(&context);
        if result.behavior == PermissionBehavior::Ask {
            if *non_misparsing {
                if deferred_non_misparsing_result.is_none() {
                    deferred_non_misparsing_result = Some(result);
                }
                continue;
            }
            return BashSecurityResult::ask_with_flag(result.message.unwrap_or_default());
        }
    }
    if let Some(deferred) = deferred_non_misparsing_result {
        return BashSecurityResult::ask_without_flag(deferred.message.unwrap_or_default());
    }

    BashSecurityResult::passthrough("Command passed all security checks")
}

/// The `bash_command_is_safe` seam value for
/// [`super::BashPermissionSeams`]: `bashCommandIsSafe_DEPRECATED(command).behavior`.
pub fn bash_command_is_safe_behavior(command: &str) -> PermissionBehavior {
    bash_command_is_safe_deprecated(command).behavior
}

// ============================================================================
// Destructive-command warning: retained pending queue
// ============================================================================
//
// The pattern table itself lives in `bash_semantics`
// (`get_destructive_command_warning`, port of
// `src/tools/BashTool/destructiveCommandWarning.ts`); this section is the
// retention half the PowerShell sibling got in round 35
// (`super::powershell_destructive_warning`, `take_pending_*`). The single
// production caller (`main.rs`'s dispatch loop) discards the return value
// with `let _ = tools::destructive_warning_for_call(...)`, so a warning
// that existed only as a return value never reached the permission dialog
// legacy renders it in (`BashPermissionRequest.tsx`, the Bash analogue of
// `PowerShellPermissionRequest.tsx:218-219`). Recording each hit here —
// in the wrapper the `destructive_warning_for_call` Bash arm routes
// through — keeps it reachable after that discard; the dialog layer
// drains it via [`take_pending_destructive_bash_warnings`].

/// Bound on retained warnings: a safety net for a discarded return value,
/// never an unbounded log. When full, the oldest warning is dropped.
const PENDING_BASH_WARNINGS_CAP: usize = 32;

/// Warnings computed but not yet rendered. See the section comment above.
static PENDING_BASH_WARNINGS: OnceLock<Mutex<VecDeque<String>>> = OnceLock::new();

fn pending_bash_warnings() -> &'static Mutex<VecDeque<String>> {
    PENDING_BASH_WARNINGS.get_or_init(|| Mutex::new(VecDeque::new()))
}

fn record_pending_bash_warning(warning: &str) {
    let mut queue = pending_bash_warnings()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    while queue.len() >= PENDING_BASH_WARNINGS_CAP {
        queue.pop_front();
    }
    queue.push_back(warning.to_string());
}

/// Drain the Bash destructive warnings recorded since the last drain,
/// oldest first. Named to align with the PowerShell sibling's
/// `take_pending_destructive_ps_warnings`.
pub fn take_pending_destructive_bash_warnings() -> Vec<String> {
    let mut queue = pending_bash_warnings()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    queue.drain(..).collect()
}

/// `getDestructiveCommandWarning` for Bash: the first matching pattern's
/// note, delegating to `bash_semantics` (which owns the legacy table) and
/// recording a hit in the pending queue so it survives a discarded return
/// value. This is the function `destructive_warning_for_call`'s Bash arm
/// routes through.
pub fn get_destructive_bash_warning(command: &str) -> Option<String> {
    let warning = super::bash_semantics::get_destructive_command_warning(command)?;
    record_pending_bash_warning(&warning);
    Some(warning)
}

#[cfg(test)]
#[path = "bash_security_corpus.rs"]
mod corpus;

#[cfg(test)]
mod corpus_tests {
    use super::super::bash_semantics::{
        extract_heredocs, parse_shell_tokens, placeholder_salt_for,
    };
    use super::corpus::{BASH_SECURITY_CASES, BASH_SECURITY_HELPER_CASES};
    use super::{
        BashSecurityResult, bash_command_is_safe_behavior, bash_command_is_safe_deprecated,
        has_malformed_tokens, has_shell_quote_single_quote_bug, strip_safe_heredoc_substitutions,
    };

    #[test]
    fn captured_security_results_match_the_production_validator() {
        for (index, case) in BASH_SECURITY_CASES.iter().enumerate() {
            let expected: BashSecurityResult = serde_json::from_str(case.result_json)
                .unwrap_or_else(|error| {
                    panic!("invalid expected result for case {index}: {error}")
                });
            assert_eq!(
                bash_command_is_safe_deprecated(case.command),
                expected,
                "security corpus case {index}: {:?}",
                case.command
            );
        }
    }

    #[test]
    fn captured_shell_helper_results_match_the_production_helpers() {
        for (index, case) in BASH_SECURITY_HELPER_CASES.iter().enumerate() {
            let parsed = parse_shell_tokens(case.command, &|_| None).ok();
            let malformed = parsed
                .as_deref()
                .map(|tokens| has_malformed_tokens(case.command, tokens));
            let salt = placeholder_salt_for(case.command);
            let (processed, _) = extract_heredocs(case.command, &salt, true);
            let processed = processed.replace(&salt, "SALT");

            assert_eq!(
                has_shell_quote_single_quote_bug(case.command),
                case.single_quote_bug,
                "single-quote case {index}: {:?}",
                case.command
            );
            assert_eq!(
                malformed, case.malformed,
                "malformed-token case {index}: {:?}",
                case.command
            );
            assert_eq!(
                strip_safe_heredoc_substitutions(case.command).as_deref(),
                case.stripped,
                "heredoc-strip case {index}: {:?}",
                case.command
            );
            assert_eq!(
                processed, case.processed_quoted_only,
                "quoted-heredoc extraction case {index}: {:?}",
                case.command
            );
        }
    }

    /// One external-build, AST-sensitive case: the command, its semantic class,
    /// and the full `bashCommandIsSafe_DEPRECATED` result captured from the
    /// legacy tree under bun 1.4.0 (the regex fallback).
    struct AstSensitiveCase {
        category: &'static str,
        command: &'static str,
        result_json: &'static str,
    }

    const EXTERNAL_BUILD_AST_SENSITIVE_CASES: &[AstSensitiveCase] = &[
        AstSensitiveCase {
            category: "command_substitution",
            command: "echo $(id)",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains $() command substitution\",\"isBashSecurityCheckForMisparsing\":true}",
        },
        AstSensitiveCase {
            category: "command_substitution",
            command: "echo `id`",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains backticks (`) for command substitution\",\"isBashSecurityCheckForMisparsing\":true}",
        },
        AstSensitiveCase {
            category: "command_substitution",
            command: "echo \"$(rm -rf /tmp/x)\"",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains $() command substitution\",\"isBashSecurityCheckForMisparsing\":true}",
        },
        AstSensitiveCase {
            category: "command_substitution",
            command: "ls $(find . -name \"*.rs\")",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains $() command substitution\",\"isBashSecurityCheckForMisparsing\":true}",
        },
        AstSensitiveCase {
            category: "command_substitution",
            command: "echo $((1+2))",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains $() command substitution\",\"isBashSecurityCheckForMisparsing\":true}",
        },
        AstSensitiveCase {
            category: "command_substitution",
            command: "echo ${x:-$(id)}",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains $() command substitution\",\"isBashSecurityCheckForMisparsing\":true}",
        },
        AstSensitiveCase {
            category: "command_substitution",
            command: "echo \"$(cat <<'EOF'\nhi\nEOF\n)\"",
            result_json: "{\"behavior\":\"passthrough\",\"message\":\"Safe command substitution: cat with quoted/escaped heredoc delimiter\"}",
        },
        AstSensitiveCase {
            category: "command_substitution",
            command: "echo <(cat /etc/passwd)",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains process substitution <()\",\"isBashSecurityCheckForMisparsing\":true}",
        },
        AstSensitiveCase {
            category: "command_substitution",
            command: "echo \"$(echo \"$(id)\")\"",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains $() command substitution\",\"isBashSecurityCheckForMisparsing\":true}",
        },
        AstSensitiveCase {
            category: "command_substitution",
            command: "bash -c \"$(id)\"",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains $() command substitution\",\"isBashSecurityCheckForMisparsing\":true}",
        },
        AstSensitiveCase {
            category: "pipelines",
            command: "ls | xargs rm",
            result_json: "{\"behavior\":\"passthrough\",\"message\":\"Command passed all security checks\"}",
        },
        AstSensitiveCase {
            category: "pipelines",
            command: "cat foo | grep bar | sh",
            result_json: "{\"behavior\":\"passthrough\",\"message\":\"Command passed all security checks\"}",
        },
        AstSensitiveCase {
            category: "pipelines",
            command: "a | b && c | d",
            result_json: "{\"behavior\":\"passthrough\",\"message\":\"Command passed all security checks\"}",
        },
        AstSensitiveCase {
            category: "pipelines",
            command: "echo hi | tee /etc/x",
            result_json: "{\"behavior\":\"passthrough\",\"message\":\"Command passed all security checks\"}",
        },
        AstSensitiveCase {
            category: "pipelines",
            command: "git log --oneline | head -5",
            result_json: "{\"behavior\":\"passthrough\",\"message\":\"Command passed all security checks\"}",
        },
        AstSensitiveCase {
            category: "pipelines",
            command: "echo hi | xargs -I{} rm {}",
            result_json: "{\"behavior\":\"passthrough\",\"message\":\"Command passed all security checks\"}",
        },
        AstSensitiveCase {
            category: "pipelines",
            command: "echo hi |\ncat",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains newlines that could separate multiple commands\"}",
        },
        AstSensitiveCase {
            category: "pipelines",
            command: "(ls | head) && (rm -rf / | cat)",
            result_json: "{\"behavior\":\"passthrough\",\"message\":\"Command passed all security checks\"}",
        },
        AstSensitiveCase {
            category: "redirects",
            command: "echo hi > /etc/passwd",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains output redirection (>) which could write to arbitrary files\"}",
        },
        AstSensitiveCase {
            category: "redirects",
            command: "echo hi >> ~/.bashrc",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains output redirection (>) which could write to arbitrary files\"}",
        },
        AstSensitiveCase {
            category: "redirects",
            command: "cat < /etc/shadow",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains input redirection (<) which could read sensitive files\"}",
        },
        AstSensitiveCase {
            category: "redirects",
            command: "cmd 2>&1",
            result_json: "{\"behavior\":\"passthrough\",\"message\":\"Command passed all security checks\"}",
        },
        AstSensitiveCase {
            category: "redirects",
            command: "cmd &> file",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains output redirection (>) which could write to arbitrary files\"}",
        },
        AstSensitiveCase {
            category: "redirects",
            command: "echo hi > /dev/null",
            result_json: "{\"behavior\":\"passthrough\",\"message\":\"Command passed all security checks\"}",
        },
        AstSensitiveCase {
            category: "redirects",
            command: "echo hi 2>/dev/null",
            result_json: "{\"behavior\":\"passthrough\",\"message\":\"Command passed all security checks\"}",
        },
        AstSensitiveCase {
            category: "redirects",
            command: "echo hi > out.txt 2>> logs/app.log",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains output redirection (>) which could write to arbitrary files\"}",
        },
        AstSensitiveCase {
            category: "redirects",
            command: "cat <<'EOF' > /etc/passwd\nx\nEOF",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains output redirection (>) which could write to arbitrary files\"}",
        },
        AstSensitiveCase {
            category: "redirects",
            command: "echo hi >&2",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains output redirection (>) which could write to arbitrary files\"}",
        },
        AstSensitiveCase {
            category: "redirects",
            command: "exec 3>/tmp/x",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains output redirection (>) which could write to arbitrary files\"}",
        },
        AstSensitiveCase {
            category: "lists",
            command: "ls; rm -rf /",
            result_json: "{\"behavior\":\"passthrough\",\"message\":\"Command passed all security checks\"}",
        },
        AstSensitiveCase {
            category: "lists",
            command: "true && rm -rf /",
            result_json: "{\"behavior\":\"passthrough\",\"message\":\"Command passed all security checks\"}",
        },
        AstSensitiveCase {
            category: "lists",
            command: "false || rm -rf /",
            result_json: "{\"behavior\":\"passthrough\",\"message\":\"Command passed all security checks\"}",
        },
        AstSensitiveCase {
            category: "lists",
            command: "a & b",
            result_json: "{\"behavior\":\"passthrough\",\"message\":\"Command passed all security checks\"}",
        },
        AstSensitiveCase {
            category: "lists",
            command: "echo a; echo b; echo c",
            result_json: "{\"behavior\":\"passthrough\",\"message\":\"Command passed all security checks\"}",
        },
        AstSensitiveCase {
            category: "lists",
            command: "echo a && echo b || echo c",
            result_json: "{\"behavior\":\"passthrough\",\"message\":\"Command passed all security checks\"}",
        },
        AstSensitiveCase {
            category: "lists",
            command: "echo a\nrm -rf /",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains newlines that could separate multiple commands\"}",
        },
        AstSensitiveCase {
            category: "lists",
            command: "(echo a; rm -rf /)",
            result_json: "{\"behavior\":\"passthrough\",\"message\":\"Command passed all security checks\"}",
        },
        AstSensitiveCase {
            category: "lists",
            command: "{ echo a; rm -rf /; }",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains ambiguous syntax with command separators that could be misinterpreted\",\"isBashSecurityCheckForMisparsing\":true}",
        },
        AstSensitiveCase {
            category: "nested_quotes",
            command: "echo \"it's $(rm -rf /)\"",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains $() command substitution\",\"isBashSecurityCheckForMisparsing\":true}",
        },
        AstSensitiveCase {
            category: "nested_quotes",
            command: "echo 'a\"b'",
            result_json: "{\"behavior\":\"passthrough\",\"message\":\"Command passed all security checks\"}",
        },
        AstSensitiveCase {
            category: "nested_quotes",
            command: "echo \"a'b\\\"c\"",
            result_json: "{\"behavior\":\"passthrough\",\"message\":\"Command passed all security checks\"}",
        },
        AstSensitiveCase {
            category: "nested_quotes",
            command: "echo \"'\"$(id)\"'\"",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains $() command substitution\",\"isBashSecurityCheckForMisparsing\":true}",
        },
        AstSensitiveCase {
            category: "nested_quotes",
            command: "echo \"outer 'inner' outer\"",
            result_json: "{\"behavior\":\"passthrough\",\"message\":\"Command passed all security checks\"}",
        },
        AstSensitiveCase {
            category: "nested_quotes",
            command: "echo '$(id)'",
            result_json: "{\"behavior\":\"passthrough\",\"message\":\"Command passed all security checks\"}",
        },
        AstSensitiveCase {
            category: "nested_quotes",
            command: "echo \"$(echo '$(id)')\"",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains $() command substitution\",\"isBashSecurityCheckForMisparsing\":true}",
        },
        AstSensitiveCase {
            category: "nested_quotes",
            command: "echo \"multi\nline\"",
            result_json: "{\"behavior\":\"passthrough\",\"message\":\"Command passed all security checks\"}",
        },
        AstSensitiveCase {
            category: "nested_quotes",
            command: "echo 'multi\nline'",
            result_json: "{\"behavior\":\"passthrough\",\"message\":\"Command passed all security checks\"}",
        },
        AstSensitiveCase {
            category: "nested_quotes",
            command: "echo \"backslash: \\\\\"",
            result_json: "{\"behavior\":\"passthrough\",\"message\":\"Command passed all security checks\"}",
        },
        AstSensitiveCase {
            category: "nested_quotes",
            command: "echo $'a\\'b'",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains single-quoted backslash pattern that could bypass security checks\",\"isBashSecurityCheckForMisparsing\":true}",
        },
        AstSensitiveCase {
            category: "nested_quotes",
            command: "echo \"quote # not a comment\"",
            result_json: "{\"behavior\":\"passthrough\",\"message\":\"Command passed all security checks\"}",
        },
        AstSensitiveCase {
            category: "heredocs",
            command: "cat <<'EOF'\n$(rm -rf /)\n# \"quoted\"\nEOF\n",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains quote characters inside a # comment which can desync quote tracking\",\"isBashSecurityCheckForMisparsing\":true}",
        },
        AstSensitiveCase {
            category: "heredocs",
            command: "cat <<EOF\nhi\nEOF",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains newlines that could separate multiple commands\"}",
        },
        AstSensitiveCase {
            category: "heredocs",
            command: "cat <<-EOF\n\tx\nEOF",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains newlines that could separate multiple commands\"}",
        },
        AstSensitiveCase {
            category: "heredocs",
            command: "bash <<'EOF'\nrm -rf /\nEOF",
            result_json: "{\"behavior\":\"passthrough\",\"message\":\"Command passed all security checks\"}",
        },
        AstSensitiveCase {
            category: "heredocs",
            command: "cat <<'EOF'\nhi\nEOF",
            result_json: "{\"behavior\":\"passthrough\",\"message\":\"Command passed all security checks\"}",
        },
        AstSensitiveCase {
            category: "heredocs",
            command: "cat <<EOF\n$(id)\nEOF",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains $() command substitution\",\"isBashSecurityCheckForMisparsing\":true}",
        },
        AstSensitiveCase {
            category: "heredocs",
            command: "cat <<'EOF' | sh\nrm -rf /\nEOF",
            result_json: "{\"behavior\":\"passthrough\",\"message\":\"Command passed all security checks\"}",
        },
        AstSensitiveCase {
            category: "heredocs",
            command: "cat <<'EOF' > /tmp/x\nhi\nEOF",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains output redirection (>) which could write to arbitrary files\"}",
        },
        AstSensitiveCase {
            category: "ast_short_circuit",
            command: "find . -name \"*.rs\" -exec rm {} \\;",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains a backslash before a shell operator (;, |, &, <, >) which can hide command structure\",\"isBashSecurityCheckForMisparsing\":true}",
        },
        AstSensitiveCase {
            category: "ast_short_circuit",
            command: "echo a \\; echo b",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains a backslash before a shell operator (;, |, &, <, >) which can hide command structure\",\"isBashSecurityCheckForMisparsing\":true}",
        },
        AstSensitiveCase {
            category: "ast_short_circuit",
            command: "echo a \\| b",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains a backslash before a shell operator (;, |, &, <, >) which can hide command structure\",\"isBashSecurityCheckForMisparsing\":true}",
        },
        AstSensitiveCase {
            category: "ast_short_circuit",
            command: "echo a \\&\\& b",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains a backslash before a shell operator (;, |, &, <, >) which can hide command structure\",\"isBashSecurityCheckForMisparsing\":true}",
        },
        AstSensitiveCase {
            category: "ast_short_circuit",
            command: "echo a \\< b",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains a backslash before a shell operator (;, |, &, <, >) which can hide command structure\",\"isBashSecurityCheckForMisparsing\":true}",
        },
        AstSensitiveCase {
            category: "ast_short_circuit",
            command: "echo a \\> b",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains a backslash before a shell operator (;, |, &, <, >) which can hide command structure\",\"isBashSecurityCheckForMisparsing\":true}",
        },
        AstSensitiveCase {
            category: "ast_short_circuit",
            command: "echo a \\; | cat",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains a backslash before a shell operator (;, |, &, <, >) which can hide command structure\",\"isBashSecurityCheckForMisparsing\":true}",
        },
        AstSensitiveCase {
            category: "ast_short_circuit",
            command: "echo hi # it's fine",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains quote characters inside a # comment which can desync quote tracking\",\"isBashSecurityCheckForMisparsing\":true}",
        },
        AstSensitiveCase {
            category: "ast_short_circuit",
            command: "ls # \"quote",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains quote characters inside a # comment which can desync quote tracking\",\"isBashSecurityCheckForMisparsing\":true}",
        },
        AstSensitiveCase {
            category: "ast_short_circuit",
            command: "echo hi # comment\necho bye",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains newlines that could separate multiple commands\"}",
        },
        AstSensitiveCase {
            category: "ast_short_circuit",
            command: "echo \"a # b\"",
            result_json: "{\"behavior\":\"passthrough\",\"message\":\"Command passed all security checks\"}",
        },
        AstSensitiveCase {
            category: "ast_short_circuit",
            command: "echo a \\# b",
            result_json: "{\"behavior\":\"ask\",\"message\":\"Command contains mid-word # which is parsed differently by shell-quote vs bash\",\"isBashSecurityCheckForMisparsing\":true}",
        },
    ];

    /// External-build AST-sensitive differential corpus.
    ///
    /// Measured gate (bun 1.4.0, this worktree, probing `ParsedCommand.ts`,
    /// `parser.ts`, and `ast.ts` against the legacy sources): the private
    /// `getTreeSitterAvailable()` resolves to `false` because
    /// `feature('TREE_SITTER_BASH') === false`,
    /// `feature('TREE_SITTER_BASH_SHADOW') === false`,
    /// `parseCommand("echo test") === null`, `parseCommandRaw("echo test") ===
    /// null`, and `ParsedCommand.parse(...)` returns
    /// `RegexParsedCommand_DEPRECATED` with `getTreeSitterAnalysis() === null`
    /// for every case below; `parseForSecurity("echo $(id)")` returns
    /// `{ kind: "parse-unavailable" }`. The external legacy build therefore
    /// never reaches `treeSitterAnalysis.ts`; `bashCommandIsSafeAsync_DEPRECATED`
    /// falls back to `bashCommandIsSafe_DEPRECATED`, and its result was
    /// byte-identical to the sync result on all 70 cases.
    ///
    /// The cases are the constructs the tree-sitter analysis would otherwise
    /// change: command substitution, pipelines, redirects, `;`/`&&`/`||`
    /// lists, nested quotes, heredocs, plus the two `context.treeSitter`
    /// short-circuits (`validateBackslashEscapedOperators` and
    /// `validateCommentQuoteDesync`) that are unreachable on the sync path.
    /// Expected values are the captured legacy fallback results, so this test
    /// pins that the port's tokenizer path gives the same verdict.
    #[test]
    fn external_build_regex_fallback_matches_the_ast_sensitive_corpus() {
        assert_eq!(
            EXTERNAL_BUILD_AST_SENSITIVE_CASES.len(),
            70,
            "AST-sensitive corpus size"
        );

        let mut categories = std::collections::BTreeSet::new();
        let mut failures: Vec<String> = Vec::new();
        for case in EXTERNAL_BUILD_AST_SENSITIVE_CASES {
            categories.insert(case.category);
            let actual = serde_json::to_value(bash_command_is_safe_deprecated(case.command))
                .expect("serialize BashSecurityResult");
            let expected: serde_json::Value =
                serde_json::from_str(case.result_json).expect("parse captured result");
            if actual != expected {
                failures.push(format!(
                    "[{}] {:?}\n  expected {}\n  actual   {}",
                    case.category, case.command, case.result_json, actual
                ));
            }
            assert_eq!(
                bash_command_is_safe_behavior(case.command),
                bash_command_is_safe_deprecated(case.command).behavior,
                "seam behavior differs for {:?}",
                case.command
            );
        }

        for category in [
            "ast_short_circuit",
            "command_substitution",
            "heredocs",
            "lists",
            "nested_quotes",
            "pipelines",
            "redirects",
        ] {
            assert!(
                categories.contains(category),
                "corpus lost the {category} category"
            );
        }

        assert!(
            failures.is_empty(),
            "{} AST-sensitive corpus mismatch(es):\n{}",
            failures.len(),
            failures.join("\n")
        );
    }
}
