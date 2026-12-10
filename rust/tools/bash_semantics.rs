//! Ports of the legacy `BashTool` bash-command semantics as pure functions.
//!
//! Legacy sources (the TypeScript tree is the behavioural spec):
//!
//! * `src/tools/BashTool/bashCommandHelpers.ts`
//! * `src/tools/BashTool/commandSemantics.ts`
//! * `src/tools/BashTool/destructiveCommandWarning.ts`
//! * `src/tools/BashTool/modeValidation.ts`
//! * `src/tools/BashTool/sedEditParser.ts`
//! * `src/tools/BashTool/sedValidation.ts`
//!
//! Those six modules lean on three helpers that live outside `BashTool/`:
//! `shell-quote@1.8.3`'s `parse` (wrapped by `utils/bash/shellQuote.ts`), the
//! heredoc extractor (`utils/bash/heredoc.ts`) and `splitCommand_DEPRECATED`
//! (`utils/bash/commands.ts`). They are reproduced here because the ported
//! surface is unusable without them; the differential corpus embedded in the
//! tests was captured from the legacy tree running under bun.
//!
//! Placeholder salts: the legacy code mints random hex salt for its internal
//! placeholders. No output depends on the salt except two pathological inputs
//! (a lone-newline command and two heredocs sharing one command line) where the
//! salt itself leaks into the result. This port uses the fixed,
//! collision-checked [`PLACEHOLDER_SALT`] instead — the one documented
//! deviation, since random bytes cannot be byte-compared.

use crate::permissions::PermissionMode;
use serde::{Deserialize, Serialize};

/// Fixed stand-in for the legacy random placeholder salts. The value is
/// extended (deterministically) only if the command text could collide with a
/// generated placeholder; see [`placeholder_salt_for`].
pub const PLACEHOLDER_SALT: &str = "0000000000000000";

// ============================================================================
// Shell tokenizer — a pure port of shell-quote@1.8.3 `parse`.
// ============================================================================

/// One entry of shell-quote's parse output; `ParseEntry` in the legacy tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShellToken {
    /// A plain word: quotes stripped, backslash escapes resolved.
    Str(String),
    /// A control operator such as `&&`, `|`, `>` or `(`.
    Op(String),
    /// An unquoted glob (`{op:'glob', pattern}` in shell-quote). Note the
    /// upstream quirk that an escaped `\*` still counts as a glob.
    Glob(String),
    /// A `#` comment: the rest of the parsed string after the `#`.
    Comment(String),
}

/// Multi-character control operators, in shell-quote's alternation order.
const CONTROL_OPERATORS: [&str; 9] = ["||", "&&", ";;", "|&", "<(", "<<<", ">>", ">&", "<&"];

/// JS `\s`: the separator set shell-quote's chunker uses.
pub(crate) fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n'
            | '\u{0b}'
            | '\u{0c}'
            | '\r'
            | ' '
            | '\u{a0}'
            | '\u{1680}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
            | '\u{feff}'
    ) || ('\u{2000}'..='\u{200a}').contains(&c)
}

/// JS `\w`.
fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// The single-character control operators.
fn is_single_control(c: char) -> bool {
    matches!(c, '&' | ';' | '(' | ')' | '|' | '<' | '>')
}

/// shell-quote's `META` characters: never part of a bare word.
fn is_meta(c: char) -> bool {
    matches!(c, '|' | '&' | ';' | '(' | ')' | '<' | '>')
}

/// The two-character escape unit shell-quote allows inside a bare word
/// (`\\[\'"|&;()<> \t]`).
fn is_bareword_escape(next: char) -> bool {
    matches!(
        next,
        '\'' | '"' | '|' | '&' | ';' | '(' | ')' | '<' | '>' | ' ' | '\t'
    )
}

/// A character the chunker's bare-word alternative accepts.
fn is_bareword_char(c: char) -> bool {
    !is_js_whitespace(c) && c != '\'' && c != '"' && !is_meta(c)
}

/// Longest control operator starting at `pos`, mirroring shell-quote's
/// `CONTROL` alternation.
fn control_operator_at(chars: &[char], pos: usize) -> Option<&'static str> {
    let first = *chars.get(pos)?;
    if let Some(&second) = chars.get(pos + 1) {
        let pair = (first, second);
        let candidate = match pair {
            ('|', '|') => Some(CONTROL_OPERATORS[0]),
            ('&', '&') => Some(CONTROL_OPERATORS[1]),
            (';', ';') => Some(CONTROL_OPERATORS[2]),
            ('|', '&') => Some(CONTROL_OPERATORS[3]),
            ('<', '(') => Some(CONTROL_OPERATORS[4]),
            ('<', '<') if chars.get(pos + 2) == Some(&'<') => Some(CONTROL_OPERATORS[5]),
            ('>', '>') => Some(CONTROL_OPERATORS[6]),
            ('>', '&') => Some(CONTROL_OPERATORS[7]),
            ('<', '&') => Some(CONTROL_OPERATORS[8]),
            _ => None,
        };
        if candidate.is_some() {
            return candidate;
        }
    }
    if is_single_control(first) {
        return Some(match first {
            '&' => "&",
            ';' => ";",
            '(' => "(",
            ')' => ")",
            '|' => "|",
            '<' => "<",
            _ => ">",
        });
    }
    None
}

/// End index (exclusive) of the quoted string opened at `open`, or `None` when
/// no closing quote follows. Mirrors the lazy `"((\\"|[^"])*?)"` /
/// `'((\\'|[^'])*?)'` chunker alternatives. The alternation takes the
/// `\<quote>` escape pair first but backtracks to a bare `\` when the pair
/// would swallow the only closing quote, so the search is a right-to-left
/// reachability pass plus a left-to-right replay of the engine's preference
/// order.
fn quoted_string_end(chars: &[char], open: usize) -> Option<usize> {
    let quote = chars[open];
    let n = chars.len();
    let is_pair = |p: usize| chars.get(p) == Some(&'\\') && chars.get(p + 1) == Some(&quote);
    // reach[p]: can the content continue from p and still close?
    let mut reach = vec![false; n + 2];
    for p in (0..n).rev() {
        reach[p] = chars[p] == quote || (is_pair(p) && reach[p + 2]) || reach[p + 1];
    }
    let mut pos = open + 1;
    while pos < n {
        if chars[pos] == quote {
            return Some(pos + 1);
        }
        if is_pair(pos) && reach[pos + 2] {
            pos += 2;
            continue;
        }
        if !reach[pos + 1] {
            return None;
        }
        pos += 1;
    }
    None
}

/// `getVar` from shell-quote with a string-valued environment: unknown named
/// variables collapse to the empty string, while an unknown empty name keeps
/// the literal `$`.
fn get_var(env: &dyn Fn(&str) -> Option<String>, key: &str) -> String {
    match env(key) {
        Some(value) => value,
        None if !key.is_empty() => String::new(),
        None => "$".to_string(),
    }
}

fn slice_string(chars: &[char], start: usize, end: usize) -> String {
    chars[start..end].iter().collect()
}

/// `parseEnvVar` from shell-quote's scanner, restricted to string results.
/// `k` is a chunk-relative index pointing at the `$`; on return it points at
/// the last character consumed (the caller advances once more).
fn expand_env(
    chunk: &[char],
    k: &mut usize,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<String, String> {
    *k += 1;
    let ch = chunk.get(*k).copied();
    if ch == Some('{') {
        *k += 1;
        if chunk.get(*k).copied() == Some('}') {
            let start = k.saturating_sub(2);
            return Err(format!(
                "Bad substitution: {}",
                slice_string(chunk, start, *k + 1)
            ));
        }
        match chunk[*k..].iter().position(|c| *c == '}') {
            None => Err(format!(
                "Bad substitution: {}",
                slice_string(chunk, *k, chunk.len())
            )),
            Some(rel) => {
                let close = *k + rel;
                let varname = slice_string(chunk, *k, close);
                *k = close;
                Ok(get_var(env, &varname))
            }
        }
    } else if let Some(special) =
        ch.filter(|c| matches!(c, '*' | '@' | '#' | '?' | '$' | '!' | '_' | '-'))
    {
        *k += 1;
        Ok(get_var(env, &special.to_string()))
    } else {
        match chunk[*k..].iter().position(|c| !is_word_char(*c)) {
            None => {
                let varname = slice_string(chunk, *k, chunk.len());
                *k = chunk.len();
                Ok(get_var(env, &varname))
            }
            // The `$` stays literal and the next character is re-scanned.
            Some(0) => {
                *k -= 1;
                Ok(get_var(env, ""))
            }
            Some(rel) => {
                let varname = slice_string(chunk, *k, *k + rel);
                *k += rel - 1;
                Ok(get_var(env, &varname))
            }
        }
    }
}

/// Scan one chunker match (a maximal run of bare words and quoted strings)
/// with shell-quote's hand-written quote scanner. Returns the tokens and
/// whether the chunk ended at a `#` comment (which also ends the whole parse).
fn scan_chunk(
    input: &[char],
    start: usize,
    end: usize,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<(Vec<ShellToken>, bool), String> {
    let chunk = &input[start..end];
    let mut out = String::new();
    let mut quote: Option<char> = None;
    let mut esc = false;
    let mut is_glob = false;
    let mut k = 0;
    while k < chunk.len() {
        let c = chunk[k];
        is_glob = is_glob || (quote.is_none() && (c == '*' || c == '?'));
        if esc {
            out.push(c);
            esc = false;
        } else if let Some(q) = quote {
            if c == q {
                quote = None;
            } else if q == '\'' {
                out.push(c);
            } else if c == '\\' {
                k += 1;
                match chunk.get(k).copied() {
                    Some(next) if next == '"' || next == '\\' || next == '$' => out.push(next),
                    Some(next) => {
                        out.push('\\');
                        out.push(next);
                    }
                    None => out.push('\\'),
                }
            } else if c == '$' {
                out.push_str(&expand_env(chunk, &mut k, env)?);
            } else {
                out.push(c);
            }
        } else if c == '"' || c == '\'' {
            quote = Some(c);
        } else if is_single_control(c) {
            return Ok((vec![ShellToken::Op(slice_string(input, start, end))], false));
        } else if c == '#' {
            // shell-quote reports the rest of the whole string as the comment.
            let rest = slice_string(input, start + k + 1, input.len());
            let mut tokens = Vec::new();
            if !out.is_empty() {
                tokens.push(ShellToken::Str(out));
            }
            tokens.push(ShellToken::Comment(rest));
            return Ok((tokens, true));
        } else if c == '\\' {
            esc = true;
        } else if c == '$' {
            out.push_str(&expand_env(chunk, &mut k, env)?);
        } else {
            out.push(c);
        }
        k += 1;
    }
    let token = if is_glob {
        ShellToken::Glob(out)
    } else {
        ShellToken::Str(out)
    };
    Ok((vec![token], false))
}

/// Tokenize a command exactly like `tryParseShellCommand` /
/// `shell-quote.parse` (string environment only). `env` resolves `$name`:
/// pass `&|_| None` for the plain `parse(s)` semantics used by the sed
/// helpers, or the `PreserveEnv` used by `splitCommandWithOperators`.
pub fn parse_shell_tokens(
    input: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<ShellToken>, String> {
    let chars: Vec<char> = input.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if let Some(op) = control_operator_at(&chars, i) {
            tokens.push(ShellToken::Op(op.to_string()));
            i += op.chars().count();
            continue;
        }
        let c = chars[i];
        if is_js_whitespace(c) {
            i += 1;
            continue;
        }
        // A quote starts a chunk only when it actually closes; an unmatched
        // quote is dropped and the scanner resumes after it.
        if (c == '"' || c == '\'') && quoted_string_end(&chars, i).is_none() {
            i += 1;
            continue;
        }
        if c != '"' && c != '\'' && !is_bareword_char(c) {
            i += 1;
            continue;
        }
        let mut j = i;
        while j < chars.len() {
            let ch = chars[j];
            if ch == '"' || ch == '\'' {
                match quoted_string_end(&chars, j) {
                    Some(close) => j = close,
                    None => break,
                }
            } else if ch == '\\' && chars.get(j + 1).copied().is_some_and(is_bareword_escape) {
                j += 2;
            } else if is_bareword_char(ch) {
                j += 1;
            } else {
                break;
            }
        }
        let (chunk_tokens, commented) = scan_chunk(&chars, i, j, env)?;
        tokens.extend(chunk_tokens);
        if commented {
            break;
        }
        i = j;
    }
    Ok(tokens)
}

/// The environment function `splitCommandWithOperators` passes to
/// `tryParseShellCommand`: `$NAME` is preserved verbatim (`${NAME}` loses its
/// braces) instead of being expanded.
pub fn preserve_env(name: &str) -> Option<String> {
    Some(format!("${name}"))
}

// ============================================================================
// Heredoc extraction — a pure port of `utils/bash/heredoc.ts`.
// ============================================================================

/// A heredoc located by [`extract_heredocs`]; indices are character offsets
/// (the legacy code uses string indices, which agree for its slicing logic).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HeredocInfo {
    /// `<<` operator + delimiter + newline + body + closing delimiter.
    full_text: String,
    /// The delimiter word (quotes excluded; a quoted `'\EOF'` keeps the `\`).
    delimiter: String,
    operator_start_index: usize,
    operator_end_index: usize,
    content_start_index: usize,
    content_end_index: usize,
}

/// A candidate match of the legacy `HEREDOC_START_PATTERN` at one `<<`.
struct HeredocMatch {
    match_len: usize,
    dash: bool,
    quote_char: Option<char>,
    /// The matched text contains a `\` (a `\EOF` escaped or `'\EOF'` quote).
    has_backslash: bool,
    delimiter: String,
}

impl HeredocMatch {
    /// `isQuotedOrEscaped` from `extractHeredocs`.
    fn is_quoted_or_escaped(&self) -> bool {
        self.quote_char.is_some() || self.has_backslash
    }
}

fn find_pair(chars: &[char], pair: [char; 2], from: usize) -> Option<usize> {
    let mut i = from;
    while i + 1 < chars.len() {
        if chars[i] == pair[0] && chars[i + 1] == pair[1] {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn count_pair(chars: &[char], pair: [char; 2]) -> usize {
    let mut count = 0;
    let mut i = 0;
    while i + 1 < chars.len() {
        if chars[i] == pair[0] && chars[i + 1] == pair[1] {
            count += 1;
            i += 2;
        } else {
            i += 1;
        }
    }
    count
}

/// Match the heredoc operator at `start` (the first `<` of `<<`), mirroring
/// `(?<!<)<<(?!<)(-)?[ \t]*(?:(['"])(\\?\w+)\2|\\?(\w+))`. The lookbehind and
/// lookahead are applied by [`next_heredoc_candidate`].
fn match_heredoc_at(chars: &[char], start: usize) -> Option<HeredocMatch> {
    let n = chars.len();
    let mut i = start + 2;
    let dash = chars.get(i) == Some(&'-');
    if dash {
        i += 1;
    }
    while i < n && (chars[i] == ' ' || chars[i] == '\t') {
        i += 1;
    }
    if let Some(&quote) = chars.get(i) {
        if quote == '"' || quote == '\'' {
            let mut j = i + 1;
            if chars.get(j) == Some(&'\\') {
                j += 1;
            }
            let word_start = j;
            while j < n && is_word_char(chars[j]) {
                j += 1;
            }
            if j > word_start && chars.get(j) == Some(&quote) {
                return Some(HeredocMatch {
                    match_len: j + 1 - start,
                    dash,
                    quote_char: Some(quote),
                    has_backslash: j > i + 1,
                    delimiter: slice_string(chars, i + 1, j),
                });
            }
            // The quoted alternative failed; a quote cannot start the unquoted one.
            return None;
        }
    }
    let mut j = i;
    let word_with_backslash = chars.get(j) == Some(&'\\');
    if word_with_backslash {
        j += 1;
    }
    let word_start = j;
    while j < n && is_word_char(chars[j]) {
        j += 1;
    }
    if j > word_start {
        return Some(HeredocMatch {
            match_len: j - start,
            dash,
            quote_char: None,
            has_backslash: word_with_backslash,
            delimiter: slice_string(chars, word_start, j),
        });
    }
    None
}

/// Next `<<` where the legacy regex could start a match (`(?<!<)` / `(?!<)`).
fn next_heredoc_candidate(chars: &[char], from: usize) -> Option<usize> {
    let mut i = from;
    while i + 1 < chars.len() {
        if chars[i] == '<' && chars[i + 1] == '<' {
            let lookbehind_ok = i == 0 || chars[i - 1] != '<';
            let lookahead_ok = i + 2 >= chars.len() || chars[i + 2] != '<';
            if lookbehind_ok && lookahead_ok {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

/// Incremental quote/comment scanner state from `extractHeredocs`
/// (`advanceScan`); quote tracking is comment-blind.
#[derive(Default)]
struct HeredocScanState {
    pos: usize,
    in_single: bool,
    in_double: bool,
    in_comment: bool,
    dq_escape_next: bool,
    pending_backslashes: usize,
}

impl HeredocScanState {
    fn advance(&mut self, chars: &[char], target: usize) {
        let mut i = self.pos;
        while i < target {
            let ch = chars[i];
            if ch == '\n' {
                self.in_comment = false;
            }
            if self.in_single {
                if ch == '\'' {
                    self.in_single = false;
                }
                i += 1;
                continue;
            }
            if self.in_double {
                if self.dq_escape_next {
                    self.dq_escape_next = false;
                    i += 1;
                    continue;
                }
                if ch == '\\' {
                    self.dq_escape_next = true;
                    i += 1;
                    continue;
                }
                if ch == '"' {
                    self.in_double = false;
                }
                i += 1;
                continue;
            }
            if ch == '\\' {
                self.pending_backslashes += 1;
                i += 1;
                continue;
            }
            let escaped = self.pending_backslashes % 2 == 1;
            self.pending_backslashes = 0;
            if escaped {
                i += 1;
                continue;
            }
            if ch == '\'' {
                self.in_single = true;
            } else if ch == '"' {
                self.in_double = true;
            } else if !self.in_comment && ch == '#' {
                self.in_comment = true;
            }
            i += 1;
        }
        self.pos = target;
    }
}

/// Split on `\n` exactly like JS `String.prototype.split`.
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

/// Extract heredocs and replace them with placeholders. `salt` stands in for
/// the legacy random salt; see [`PLACEHOLDER_SALT`]. `quoted_only` mirrors
/// `extractHeredocs(command, { quotedOnly: true })`: unquoted heredocs are not
/// extracted (their bodies may hold executable substitutions) but their bodies
/// are still tracked so quoted "heredocs" nested inside them are rejected.
pub(crate) fn extract_heredocs(
    command: &str,
    salt: &str,
    quoted_only: bool,
) -> (String, Vec<(String, HeredocInfo)>) {
    let chars: Vec<char> = command.chars().collect();
    let n = chars.len();
    if !command.contains("<<") {
        return (command.to_string(), Vec::new());
    }
    // Paranoid pre-validation: `$'..."` / `$"..."` quoting and backtick or
    // arithmetic `((` before the first `<<` bail out of extraction.
    if find_pair(&chars, ['$', '\''], 0).is_some() || find_pair(&chars, ['$', '"'], 0).is_some() {
        return (command.to_string(), Vec::new());
    }
    if let Some(first) = find_pair(&chars, ['<', '<'], 0) {
        if first > 0 {
            let prefix = &chars[..first];
            if prefix.contains(&'`') {
                return (command.to_string(), Vec::new());
            }
            if count_pair(prefix, ['(', '(']) > count_pair(prefix, [')', ')']) {
                return (command.to_string(), Vec::new());
            }
        }
    }

    let mut matches: Vec<HeredocInfo> = Vec::new();
    // Bodies of unquoted heredocs skipped under `quoted_only`; later `<<`
    // candidates inside them are plain text, not nested heredocs.
    let mut skipped_ranges: Vec<(usize, usize)> = Vec::new();
    let mut scan = HeredocScanState::default();
    let mut search_from = 0;
    while let Some(start) = next_heredoc_candidate(&chars, search_from) {
        let Some(matched) = match_heredoc_at(&chars, start) else {
            search_from = start + 1;
            continue;
        };
        let operator_end_index = start + matched.match_len;
        search_from = operator_end_index;

        scan.advance(&chars, start);
        if scan.in_single || scan.in_double || scan.in_comment {
            continue;
        }
        if scan.pending_backslashes % 2 == 1 {
            continue;
        }
        // A `<<` inside the body of a previously skipped unquoted heredoc is
        // literal text in bash; extracting it would hide content that bash
        // actually expands.
        if skipped_ranges
            .iter()
            .any(|(content_start, content_end)| start > *content_start && start < *content_end)
        {
            continue;
        }
        // Check that the closing quote really terminated the match.
        if let Some(quote) = matched.quote_char {
            if chars.get(operator_end_index - 1) != Some(&quote) {
                continue;
            }
        }
        // The delimiter must end at a bash word terminator.
        if let Some(&next_char) = chars.get(operator_end_index) {
            if !matches!(
                next_char,
                ' ' | '\t' | '\n' | '|' | '&' | ';' | '(' | ')' | '<' | '>'
            ) {
                continue;
            }
        }

        // Heredoc content starts at the first newline outside quotes.
        let mut first_newline_offset: Option<usize> = None;
        {
            let mut in_single = false;
            let mut in_double = false;
            let mut k = operator_end_index;
            while k < n {
                let ch = chars[k];
                if in_single {
                    if ch == '\'' {
                        in_single = false;
                    }
                    k += 1;
                    continue;
                }
                if in_double {
                    if ch == '\\' {
                        k += 2;
                        continue;
                    }
                    if ch == '"' {
                        in_double = false;
                    }
                    k += 1;
                    continue;
                }
                if ch == '\n' {
                    first_newline_offset = Some(k - operator_end_index);
                    break;
                }
                let mut backslash_count = 0;
                let mut j = k;
                while j > operator_end_index && chars[j - 1] == '\\' {
                    backslash_count += 1;
                    j -= 1;
                }
                if backslash_count % 2 == 1 {
                    k += 1;
                    continue;
                }
                if ch == '\'' {
                    in_single = true;
                } else if ch == '"' {
                    in_double = true;
                }
                k += 1;
            }
        }
        let Some(newline_offset) = first_newline_offset else {
            continue;
        };
        // An odd trailing backslash means the logical line continues; the
        // heredoc-before-continuation order would misparse it, so bail.
        let same_line = &chars[operator_end_index..operator_end_index + newline_offset];
        let mut trailing_backslashes = 0;
        for ch in same_line.iter().rev() {
            if *ch == '\\' {
                trailing_backslashes += 1;
            } else {
                break;
            }
        }
        if trailing_backslashes % 2 == 1 {
            continue;
        }

        let content_start_index = operator_end_index + newline_offset;
        let content_lines = split_lines(&chars[content_start_index + 1..]);
        let mut closing_line_index: Option<usize> = None;
        for (index, line) in content_lines.iter().enumerate() {
            let eof_check_line = if matched.dash {
                line.trim_start_matches('\t')
            } else {
                line.as_str()
            };
            if eof_check_line == matched.delimiter {
                closing_line_index = Some(index);
                break;
            }
            // PST_EOFTOKEN-style early closure: a line starting with the
            // delimiter followed by a shell metacharacter bails out.
            if eof_check_line.len() > matched.delimiter.len()
                && eof_check_line.starts_with(&matched.delimiter)
            {
                let after = eof_check_line[matched.delimiter.len()..].chars().next();
                if let Some(after) = after {
                    if matches!(after, ')' | '}' | '`' | '|' | '&' | ';' | '(' | '<' | '>') {
                        closing_line_index = None;
                        break;
                    }
                }
            }
        }
        // Under `quoted_only`, an unquoted heredoc's body stays visible to the
        // security validators (it can execute substitutions), but its range
        // still blocks extraction of quoted "heredocs" nested inside it.
        if quoted_only && !matched.is_quoted_or_escaped() {
            let skip_content_end_index = match closing_line_index {
                None => n,
                Some(closing_index) => {
                    let lines_up_to_closing = content_lines[..=closing_index].join("\n");
                    content_start_index + 1 + lines_up_to_closing.chars().count()
                }
            };
            skipped_ranges.push((content_start_index, skip_content_end_index));
            continue;
        }
        let Some(closing_index) = closing_line_index else {
            continue;
        };
        let lines_up_to_closing = content_lines[..=closing_index].join("\n");
        let content_end_index = content_start_index + 1 + lines_up_to_closing.chars().count();
        // A quoted heredoc whose body overlaps a skipped unquoted heredoc
        // (two heredocs sharing one command line) would swallow content that
        // bash expands through the unquoted one.
        if skipped_ranges.iter().any(|(content_start, content_end)| {
            content_start_index < *content_end && *content_start < content_end_index
        }) {
            continue;
        }
        let operator_text = slice_string(&chars, start, operator_end_index);
        let content_text = slice_string(&chars, content_start_index, content_end_index);
        matches.push(HeredocInfo {
            full_text: format!("{operator_text}{content_text}"),
            delimiter: matched.delimiter,
            operator_start_index: start,
            operator_end_index,
            content_start_index,
            content_end_index,
        });
    }

    if matches.is_empty() {
        return (command.to_string(), Vec::new());
    }
    // Drop heredocs nested inside another heredoc's content.
    let top_level: Vec<HeredocInfo> = matches
        .iter()
        .enumerate()
        .filter(|(index, candidate)| {
            !matches.iter().enumerate().any(|(other_index, other)| {
                other_index != *index
                    && candidate.operator_start_index > other.content_start_index
                    && candidate.operator_start_index < other.content_end_index
            })
        })
        .map(|(_, info)| info.clone())
        .collect();
    if top_level.is_empty() {
        return (command.to_string(), Vec::new());
    }
    // Two heredocs sharing one content start cannot be spliced safely.
    let mut starts: Vec<usize> = top_level
        .iter()
        .map(|info| info.content_start_index)
        .collect();
    starts.sort_unstable();
    starts.dedup();
    if starts.len() < top_level.len() {
        return (command.to_string(), Vec::new());
    }

    let mut ordered = top_level;
    ordered.sort_by(|a, b| b.content_end_index.cmp(&a.content_end_index));
    let mut processed: Vec<char> = chars;
    let mut heredocs = Vec::new();
    for (position, info) in ordered.iter().enumerate() {
        let placeholder = format!("__HEREDOC_{}_{salt}__", ordered.len() - 1 - position);
        heredocs.push((placeholder.clone(), info.clone()));
        let mut spliced: Vec<char> = Vec::with_capacity(processed.len());
        spliced.extend_from_slice(&processed[..info.operator_start_index]);
        spliced.extend(placeholder.chars());
        spliced.extend_from_slice(&processed[info.operator_end_index..info.content_start_index]);
        spliced.extend_from_slice(&processed[info.content_end_index..]);
        processed = spliced;
    }
    (processed.into_iter().collect(), heredocs)
}

/// Restore heredoc placeholders inside each part, as `restoreHeredocs` does.
pub(crate) fn restore_heredocs(
    parts: Vec<String>,
    heredocs: &[(String, HeredocInfo)],
) -> Vec<String> {
    if heredocs.is_empty() {
        return parts;
    }
    parts
        .into_iter()
        .map(|part| {
            let mut part = part;
            for (placeholder, info) in heredocs {
                part = part.replace(placeholder, &info.full_text);
            }
            part
        })
        .collect()
}

// ============================================================================
// `splitCommand_DEPRECATED` — a pure port of `utils/bash/commands.ts`.
// ============================================================================

/// Deterministic stand-in for the legacy random salts. Appending `0`s keeps
/// generated placeholders from colliding with text that is literally in the
/// command (the legacy code relies on 64 random bits instead).
pub(crate) fn placeholder_salt_for(command: &str) -> String {
    let mut salt = PLACEHOLDER_SALT.to_string();
    while command.contains(&format!("_{salt}__")) {
        salt.push('0');
    }
    salt
}

/// Join `\` line continuations: a run of backslashes before a newline removes
/// one backslash and the newline when the run length is odd, and is kept
/// verbatim when even (the newline then separates commands).
fn join_continuations(command: &str) -> String {
    let chars: Vec<char> = command.chars().collect();
    let mut out = String::with_capacity(command.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' {
            let mut j = i;
            while j < chars.len() && chars[j] == '\\' {
                j += 1;
            }
            let count = j - i;
            if j < chars.len() && chars[j] == '\n' {
                let kept = if count % 2 == 1 { count - 1 } else { count };
                for _ in 0..kept {
                    out.push('\\');
                }
                if count % 2 == 0 {
                    out.push('\n');
                }
                i = j + 1;
            } else {
                for _ in 0..count {
                    out.push('\\');
                }
                i = j;
            }
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

/// `isStaticRedirectTarget` from `utils/bash/commands.ts`.
fn is_static_redirect_target(target: &str) -> bool {
    if target
        .chars()
        .any(|c| is_js_whitespace(c) || c == '\'' || c == '"')
    {
        return false;
    }
    if target.is_empty() {
        return false;
    }
    if target.starts_with('#') {
        return false;
    }
    !target.starts_with('!')
        && !target.starts_with('=')
        && !target.contains('$')
        && !target.contains('`')
        && !target.contains('*')
        && !target.contains('?')
        && !target.contains('[')
        && !target.contains('{')
        && !target.contains('~')
        && !target.contains('(')
        && !target.contains('<')
        && !target.starts_with('&')
}

fn is_allowed_file_descriptor(text: &str) -> bool {
    text.len() == 1 && matches!(text, "0" | "1" | "2")
}

const ALL_SUPPORTED_CONTROL_OPERATORS: [&str; 8] = ["&&", "||", ";", ";;", "|", ">&", ">", ">>"];

/// `splitCommandWithOperators`: shell-quote tokenization with quotes, escaped
/// parens and heredocs restored; control operators are still present as
/// their own entries.
fn split_command_with_operators(command: &str) -> Vec<String> {
    let salt = placeholder_salt_for(command);
    let single_quote_ph = format!("__SINGLE_QUOTE_{salt}__");
    let double_quote_ph = format!("__DOUBLE_QUOTE_{salt}__");
    let new_line_ph = format!("__NEW_LINE_{salt}__");
    let escaped_open_ph = format!("__ESCAPED_OPEN_PAREN_{salt}__");
    let escaped_close_ph = format!("__ESCAPED_CLOSE_PAREN_{salt}__");

    let (processed_command, heredocs) = extract_heredocs(command, &salt, false);
    let joined = join_continuations(&processed_command);
    let original_joined = join_continuations(command);

    // Protect quotes, newlines and escaped parens from shell-quote's stripping.
    let prepared = joined
        .replace('"', &format!("\"{double_quote_ph}"))
        .replace('\'', &format!("'{single_quote_ph}"))
        .replace('\n', &format!("\n{new_line_ph}\n"))
        .replace("\\(", &escaped_open_ph)
        .replace("\\)", &escaped_close_ph);

    let tokens = match parse_shell_tokens(&prepared, &preserve_env) {
        Ok(tokens) => tokens,
        Err(_) => return vec![original_joined],
    };
    if tokens.is_empty() {
        return Vec::new();
    }

    // 1 + 2: collapse adjacent strings/globs, then map everything to strings.
    // Operators and comments stay "unjoinable" until after the collapse, like
    // the legacy code's raw token objects.
    enum Part {
        /// The `NEW_LINE` placeholder separator; filtered out afterwards.
        Separator,
        /// A plain word: later words can join onto it.
        Word(String),
        /// An operator, glob pattern or comment, already stringified.
        Mapped(String),
    }
    let mut parts: Vec<Part> = Vec::new();
    for token in tokens {
        match token {
            ShellToken::Str(text) => {
                if matches!(parts.last(), Some(Part::Word(_))) {
                    if text == new_line_ph {
                        parts.push(Part::Separator);
                    } else if let Some(Part::Word(previous)) = parts.last_mut() {
                        previous.push(' ');
                        previous.push_str(&text);
                    }
                } else {
                    parts.push(Part::Word(text));
                }
            }
            ShellToken::Glob(pattern) => {
                if let Some(Part::Word(previous)) = parts.last_mut() {
                    previous.push(' ');
                    previous.push_str(&pattern);
                } else {
                    parts.push(Part::Mapped(pattern));
                }
            }
            ShellToken::Comment(text) => {
                // Comments keep injected quote prefixes verbatim, so strip the
                // injected quote char to avoid doubling it during restoration.
                let cleaned = text
                    .replace(&format!("\"{double_quote_ph}"), &double_quote_ph)
                    .replace(&format!("'{single_quote_ph}"), &single_quote_ph);
                parts.push(Part::Mapped(format!("#{cleaned}")));
            }
            ShellToken::Op(op) => parts.push(Part::Mapped(op)),
        }
    }

    // 3: map placeholders back to their original form.
    let newline_wrapped = format!("\n{new_line_ph}\n");
    let parts: Vec<String> = parts
        .into_iter()
        .filter_map(|part| match part {
            Part::Separator => None,
            Part::Word(text) | Part::Mapped(text) => Some(text),
        })
        .map(|part| {
            part.replace(&single_quote_ph, "'")
                .replace(&double_quote_ph, "\"")
                .replace(&newline_wrapped, "\n")
                .replace(&escaped_open_ph, "\\(")
                .replace(&escaped_close_ph, "\\)")
        })
        .collect();
    restore_heredocs(parts, &heredocs)
}

/// Split a command into subcommands exactly like `splitCommand_DEPRECATED`:
/// shell-quote tokenization (with variables preserved verbatim), adjacent
/// string collapsing, output-redirection stripping and control-operator
/// filtering.
pub fn split_command_deprecated(command: &str) -> Vec<String> {
    strip_redirections_and_control_operators(split_command_with_operators(command))
}

/// Extract conservative file targets from ordinary shell output redirections.
/// This is used by file-history before a Bash call runs; dynamic targets,
/// process substitutions, and here-documents are deliberately omitted so the
/// scanner cannot claim a backup it did not actually identify.
pub fn shell_write_targets(command: &str) -> Vec<String> {
    let tokens = split_command_with_operators(command);
    let mut targets = Vec::new();
    let mut index = 0usize;
    while index < tokens.len() {
        let token = tokens[index].trim();
        let is_redirect = matches!(token, ">" | ">>")
            || (token.len() > 1
                && token.ends_with('>')
                && token[..token.len() - 1]
                    .chars()
                    .all(|ch| ch.is_ascii_digit()));
        if is_redirect {
            if let Some(target) = tokens.get(index + 1).map(|value| value.trim())
                && !target.is_empty()
                && !target.starts_with('&')
                && !target.contains('$')
                && !target.contains('`')
                && !target.contains('(')
                && !target.contains(')')
                && target != "/dev/null"
                && target != "nul"
                && target != "NUL"
                && !target.starts_with("<")
            {
                let mut target = target.trim_matches('\'').trim_matches('"').to_owned();
                if let Some((base, fd)) = target.rsplit_once(' ')
                    && fd.len() == 1
                    && fd.chars().all(|ch| ch.is_ascii_digit())
                {
                    target = base.to_owned();
                }
                if !target.is_empty() && !targets.contains(&target) {
                    targets.push(target);
                }
            }
        }
        index += 1;
    }
    targets
}














 

/// `RegexParsedCommand_DEPRECATED.getPipeSegments`: the tree-sitter-free
/// fallback that joins each `|`-separated run with spaces.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn regex_pipe_segments(command: &str) -> Vec<String> {
    let parts = split_command_with_operators(command);
    let mut segments: Vec<String> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    for part in parts {
        if part == "|" {
            if !current.is_empty() {
                segments.push(current.join(" "));
                current.clear();
            }
        } else {
            current.push(part);
        }
    }
    if !current.is_empty() {
        segments.push(current.join(" "));
    }
    if segments.is_empty() {
        vec![command.to_string()]
    } else {
        segments
    }
}

/// `isCommandList`: every token is a word, glob, command-list separator or a
/// supported redirection — i.e. splitting the command is safe.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_command_list(command: &str) -> bool {
    let salt = placeholder_salt_for(command);
    let single_quote_ph = format!("__SINGLE_QUOTE_{salt}__");
    let double_quote_ph = format!("__DOUBLE_QUOTE_{salt}__");
    let (processed_command, _heredocs) = extract_heredocs(command, &salt, false);
    let prepared = processed_command
        .replace('"', &format!("\"{double_quote_ph}"))
        .replace('\'', &format!("'{single_quote_ph}"));
    let Ok(tokens) = parse_shell_tokens(&prepared, &preserve_env) else {
        return false;
    };
    for (index, token) in tokens.iter().enumerate() {
        let next = tokens.get(index + 1);
        match token {
            ShellToken::Str(_) => {}
            ShellToken::Comment(_) => return false,
            ShellToken::Glob(_) => {}
            ShellToken::Op(op) => {
                if matches!(op.as_str(), "&&" | "||" | ";" | ";;" | "|") {
                    continue;
                }
                if op == ">&" {
                    if let Some(ShellToken::Str(next)) = next {
                        if matches!(js_trim(next), "0" | "1" | "2") {
                            continue;
                        }
                    }
                    return false;
                }
                if op == ">" || op == ">>" {
                    continue;
                }
                return false;
            }
        }
    }
    true
}

/// `isUnsafeCompoundCommand_DEPRECATED`: commands that split into several
/// parts but are not a plain command list must always prompt.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_unsafe_compound_command_deprecated(command: &str) -> bool {
    let salt = placeholder_salt_for(command);
    let (processed_command, _heredocs) = extract_heredocs(command, &salt, false);
    if parse_shell_tokens(&processed_command, &preserve_env).is_err() {
        return true;
    }
    split_command_deprecated(command).len() > 1 && !is_command_list(command)
}

/// The redirection-strip loop plus final filtering from
/// `splitCommand_DEPRECATED`.
fn strip_redirections_and_control_operators(parts: Vec<String>) -> Vec<String> {
    let mut parts: Vec<Option<String>> = parts.into_iter().map(Some).collect();
    for i in 0..parts.len() {
        let Some(part) = parts[i].clone() else {
            continue;
        };
        if part != ">&" && part != ">" && part != ">>" {
            continue;
        }
        let prev_part = i
            .checked_sub(1)
            .and_then(|p| parts[p].as_deref())
            .map(|p| p.trim().to_string());
        let next_part = parts
            .get(i + 1)
            .and_then(|p| p.as_deref())
            .map(|p| p.trim().to_string());
        let after_next_part = parts
            .get(i + 2)
            .and_then(|p| p.as_deref())
            .map(|p| p.trim().to_string());
        let Some(next_part) = next_part else {
            continue;
        };

        // `/dev/null 2` style: split the merged FD suffix off the target when
        // the following part is another redirection operator.
        let next_chars: Vec<char> = next_part.chars().collect();
        let mut effective_next_part = next_part.clone();
        if (part == ">" || part == ">>")
            && next_chars.len() >= 3
            && next_chars[next_chars.len() - 2] == ' '
            && is_allowed_file_descriptor(&next_chars[next_chars.len() - 1].to_string())
            && matches!(
                after_next_part.as_deref(),
                Some(">") | Some(">>") | Some(">&")
            )
        {
            effective_next_part = next_chars[..next_chars.len() - 2].iter().collect();
        }

        let next_starts_with_amp_fd = next_part.starts_with('&')
            && next_part.len() > 1
            && is_allowed_file_descriptor(&next_part[1..]);
        let mut should_strip = false;
        let mut strip_third_token = false;
        if part == ">&" && is_allowed_file_descriptor(&next_part) {
            should_strip = true;
        } else if part == ">"
            && next_part == "&"
            && after_next_part
                .as_deref()
                .is_some_and(is_allowed_file_descriptor)
        {
            should_strip = true;
            strip_third_token = true;
        } else if part == ">" && next_starts_with_amp_fd {
            should_strip = true;
        } else if (part == ">" || part == ">>") && is_static_redirect_target(&effective_next_part) {
            should_strip = true;
        }

        if should_strip {
            // Remove a trailing file descriptor from the previous part
            // (`echo foo 2> file`), only when preceded by a space and not
            // consuming the whole part.
            if let Some(previous) = prev_part {
                let previous_chars: Vec<char> = previous.chars().collect();
                if previous_chars.len() >= 3
                    && is_allowed_file_descriptor(
                        &previous_chars[previous_chars.len() - 1].to_string(),
                    )
                    && previous_chars[previous_chars.len() - 2] == ' '
                {
                    if let Some(slot) = i.checked_sub(1) {
                        parts[slot] =
                            Some(previous_chars[..previous_chars.len() - 2].iter().collect());
                    }
                }
            }
            parts[i] = None;
            parts[i + 1] = None;
            if strip_third_token {
                if i + 2 < parts.len() {
                    parts[i + 2] = None;
                }
            }
        }
    }
    parts
        .into_iter()
        .flatten()
        .filter(|part| !part.is_empty())
        .filter(|part| !ALL_SUPPORTED_CONTROL_OPERATORS.contains(&part.as_str()))
        .collect()
}

// ============================================================================
// sed edit parsing — a pure port of `BashTool/sedEditParser.ts`.
// ============================================================================

/// `SedEditInfo` from `sedEditParser.ts`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SedEditInfo {
    /// The file path being edited.
    pub file_path: String,
    /// The search pattern (regex).
    pub pattern: String,
    /// The replacement string.
    pub replacement: String,
    /// Substitution flags (`g`, `i`, ...).
    pub flags: String,
    /// Whether `-E`/`-r` (extended regex) was given.
    pub extended_regex: bool,
}

/// `expr.trim()` with ECMAScript's whitespace set.
pub(crate) fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_whitespace)
}

/// The `^\s*sed\s+` prefix match; returns the slice after it.
fn strip_sed_prefix(command: &str) -> Option<&str> {
    let mut index = 0;
    for (offset, ch) in command.char_indices() {
        if is_js_whitespace(ch) {
            index = offset + ch.len_utf8();
        } else {
            break;
        }
    }
    let rest = &command[index..];
    if !rest.starts_with("sed") {
        return None;
    }
    let mut after = index + 3;
    let mut whitespace = 0;
    for (offset, ch) in command[after..].char_indices() {
        if is_js_whitespace(ch) {
            whitespace += 1;
            after += ch.len_utf8();
            let _ = offset;
        } else {
            break;
        }
    }
    if whitespace == 0 {
        return None;
    }
    Some(&command[after..])
}

/// `isSedInPlaceEdit`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_sed_in_place_edit(command: &str) -> bool {
    parse_sed_edit_command(command).is_some()
}

/// `parseSedEditCommand`: extracts the edit info of `sed -i 's/…/…/f' file`
/// commands, or `None` when the command is not a simple in-place edit.
pub fn parse_sed_edit_command(command: &str) -> Option<SedEditInfo> {
    let trimmed = js_trim(command);
    let without_sed = strip_sed_prefix(trimmed)?;
    let tokens = parse_shell_tokens(without_sed, &|_| None).ok()?;

    let mut args: Vec<String> = Vec::new();
    for token in tokens {
        match token {
            ShellToken::Str(text) => args.push(text),
            // Glob patterns are too complex for this simple parser.
            ShellToken::Glob(_) => return None,
            ShellToken::Op(_) | ShellToken::Comment(_) => {}
        }
    }

    let mut has_in_place_flag = false;
    let mut extended_regex = false;
    let mut expression: Option<String> = None;
    let mut file_path: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].clone();
        if arg == "-i" || arg == "--in-place" {
            has_in_place_flag = true;
            i += 1;
            // On macOS, `-i` takes a backup suffix (empty or starting with `.`).
            if i < args.len() {
                let next = &args[i];
                if !next.starts_with('-') && (next.is_empty() || next.starts_with('.')) {
                    i += 1;
                }
            }
            continue;
        }
        if arg.starts_with("-i") {
            has_in_place_flag = true;
            i += 1;
            continue;
        }
        if arg == "-E" || arg == "-r" || arg == "--regexp-extended" {
            extended_regex = true;
            i += 1;
            continue;
        }
        if arg == "-e" || arg == "--expression" {
            if i + 1 < args.len() {
                if expression.is_some() {
                    return None;
                }
                expression = Some(args[i + 1].clone());
                i += 2;
                continue;
            }
            return None;
        }
        if let Some(value) = arg.strip_prefix("--expression=") {
            if expression.is_some() {
                return None;
            }
            expression = Some(value.to_string());
            i += 1;
            continue;
        }
        if arg.starts_with('-') {
            // Unknown flag — not safe to parse.
            return None;
        }
        if expression.is_none() {
            expression = Some(arg);
        } else if file_path.is_none() {
            file_path = Some(arg);
        } else {
            return None;
        }
        i += 1;
    }

    let expression = expression.filter(|value| !value.is_empty())?;
    let file_path = file_path.filter(|value| !value.is_empty())?;
    if !has_in_place_flag {
        return None;
    }
    if !expression.starts_with("s/") {
        return None;
    }
    let rest: Vec<char> = expression.chars().skip(2).collect();
    let mut pattern = String::new();
    let mut replacement = String::new();
    let mut flags = String::new();
    #[derive(PartialEq)]
    enum State {
        Pattern,
        Replacement,
        Flags,
    }
    let mut state = State::Pattern;
    let mut j = 0;
    while j < rest.len() {
        let ch = rest[j];
        if ch == '\\' && j + 1 < rest.len() {
            let escaped: String = rest[j..j + 2].iter().collect();
            match state {
                State::Pattern => pattern.push_str(&escaped),
                State::Replacement => replacement.push_str(&escaped),
                State::Flags => flags.push_str(&escaped),
            }
            j += 2;
            continue;
        }
        if ch == '/' {
            match state {
                State::Pattern => state = State::Replacement,
                State::Replacement => state = State::Flags,
                // Extra delimiter in flags — unexpected.
                State::Flags => return None,
            }
            j += 1;
            continue;
        }
        match state {
            State::Pattern => pattern.push(ch),
            State::Replacement => replacement.push(ch),
            State::Flags => flags.push(ch),
        }
        j += 1;
    }
    if state != State::Flags {
        return None;
    }
    // Only safe substitution flags: g, p, i, I, m, M, 1-9.
    if !flags
        .chars()
        .all(|c| matches!(c, 'g' | 'p' | 'i' | 'm' | 'I' | 'M' | '1'..='9'))
    {
        return None;
    }
    Some(SedEditInfo {
        file_path,
        pattern,
        replacement,
        flags,
        extended_regex,
    })
}

/// BRE→ERE conversion from `applySedSubstitution`: in BRE, escaped
/// metacharacters are operators and bare ones are literal; JavaScript regexes
/// follow ERE, so the escaping is flipped.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn bre_to_ere(pattern: &str) -> String {
    const BACKSLASH: &str = "\u{0}BACKSLASH\u{0}";
    const PLUS: &str = "\u{0}PLUS\u{0}";
    const QUESTION: &str = "\u{0}QUESTION\u{0}";
    const PIPE: &str = "\u{0}PIPE\u{0}";
    const LPAREN: &str = "\u{0}LPAREN\u{0}";
    const RPAREN: &str = "\u{0}RPAREN\u{0}";
    pattern
        .replace("\\\\", BACKSLASH)
        .replace("\\+", PLUS)
        .replace("\\?", QUESTION)
        .replace("\\|", PIPE)
        .replace("\\(", LPAREN)
        .replace("\\)", RPAREN)
        .replace('+', "\\+")
        .replace('?', "\\?")
        .replace('|', "\\|")
        .replace('(', "\\(")
        .replace(')', "\\)")
        .replace(BACKSLASH, "\\\\")
        .replace(PLUS, "+")
        .replace(QUESTION, "?")
        .replace(PIPE, "|")
        .replace(LPAREN, "(")
        .replace(RPAREN, ")")
}

/// Whitespace members of the ECMAScript `\s` class, as regex-class content.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const JS_SPACE_MEMBERS: &str =
    r"\t\n\x0B\f\r \x{a0}\x{1680}\x{2000}-\x{200a}\x{2028}\x{2029}\x{202f}\x{205f}\x{3000}\x{feff}";

/// Translate a JavaScript regex source into an equivalent Rust `regex` source
/// for the constructs `applySedSubstitution` can produce:
///
/// * ECMAScript `\w`/`\d`/`\s`/`\b` are ASCII/JS-exact (`(?-u:…)` plus an
///   explicit whitespace class), including inside character classes;
/// * identity escapes such as `\A` (a literal `A` in JavaScript) lose their
///   backslash instead of becoming Rust anchors;
/// * `\uXXXX` becomes `\u{XXXX}`;
/// * stray `{`/`}` (literal in JavaScript, errors in Rust) are escaped;
/// * `[` inside a class is escaped so POSIX classes keep their JS meaning.
///
/// Patterns using JavaScript-only features (backreferences, lookaround) do not
/// compile in Rust; `applySedSubstitution` then returns the content unchanged.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn js_pattern_to_rust(pattern: &str) -> String {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::with_capacity(pattern.len());
    let mut i = 0;
    let mut in_class = false;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' {
            let next = chars.get(i + 1).copied();
            match next {
                None => {
                    out.push('\\');
                    i += 1;
                }
                Some('w' | 'W' | 'd' | 'D' | 'b' | 'B') => {
                    let letter = next.unwrap();
                    if in_class {
                        match letter {
                            'w' => out.push_str("A-Za-z0-9_"),
                            'd' => out.push_str("0-9"),
                            'b' => out.push_str(r"\x08"),
                            'B' => out.push('B'),
                            _ => {
                                out.push('\\');
                                out.push(letter);
                            }
                        }
                    } else {
                        match letter {
                            'b' | 'B' => {
                                out.push_str(if letter == 'b' {
                                    "(?-u:\\b)"
                                } else {
                                    "(?-u:\\B)"
                                });
                            }
                            _ => {
                                out.push_str("(?-u:\\");
                                out.push(letter);
                                out.push(')');
                            }
                        }
                    }
                    i += 2;
                }
                Some('s' | 'S') => {
                    let letter = next.unwrap();
                    if letter == 's' {
                        out.push('[');
                        out.push_str(if in_class { "" } else { "" });
                        out.push_str(JS_SPACE_MEMBERS);
                        out.push(']');
                    } else {
                        out.push_str("[^");
                        out.push_str(JS_SPACE_MEMBERS);
                        out.push(']');
                    }
                    i += 2;
                }
                Some('u') => {
                    // `\uXXXX` (4 hex digits) -> `\u{XXXX}`.
                    let hex: String = chars.get(i + 2..i + 6).unwrap_or(&[]).iter().collect();
                    if hex.len() == 4 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
                        out.push_str(&format!("\\u{{{hex}}}"));
                        i += 6;
                    } else {
                        out.push('\\');
                        out.push('u');
                        i += 2;
                    }
                }
                Some('c') => {
                    // `\cX` control escape.
                    match chars.get(i + 2).copied() {
                        Some(letter) if letter.is_ascii_alphabetic() => {
                            let code = (letter.to_ascii_uppercase() as u8) % 32;
                            out.push_str(&format!("\\x{code:02x}"));
                            i += 3;
                        }
                        _ => {
                            out.push_str("\\c");
                            i += 2;
                        }
                    }
                }
                Some(letter)
                    if letter.is_ascii_alphabetic()
                        && !matches!(letter, 'f' | 'n' | 'r' | 't' | 'v' | 'x') =>
                {
                    // Identity escape: JavaScript yields the bare letter.
                    out.push(letter);
                    i += 2;
                }
                Some(digit) if in_class && digit.is_ascii_digit() => {
                    // Octal-ish escape inside a class.
                    if matches!(digit, '0'..='7') {
                        out.push_str(&format!("\\x0{digit}"));
                    } else {
                        out.push(digit);
                    }
                    i += 2;
                }
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                    i += 2;
                }
            }
            continue;
        }
        if in_class {
            match ch {
                ']' => {
                    in_class = false;
                    out.push(']');
                }
                '[' => {
                    out.push_str("\\[");
                }
                c => out.push(c),
            }
            i += 1;
            continue;
        }
        match ch {
            '[' => {
                // JavaScript: `[]` is an empty class (never matches) and `[^]`
                // matches any character including a newline.
                if chars.get(i + 1) == Some(&']') {
                    out.push_str(r"[^\s\S]");
                    i += 2;
                    continue;
                }
                if chars.get(i + 1) == Some(&'^') && chars.get(i + 2) == Some(&']') {
                    out.push_str("(?s:.)");
                    i += 3;
                    continue;
                }
                in_class = true;
                out.push('[');
                i += 1;
                if chars.get(i) == Some(&'^') {
                    out.push('^');
                    i += 1;
                }
            }
            '{' => {
                // Keep valid quantifiers, escape stray braces (JS treats `{x}`
                // as a literal but a Rust regex fails to compile).
                match repetition_end(&chars, i) {
                    Some(end) => {
                        out.extend(chars[i..=end].iter());
                        i = end + 1;
                    }
                    None => {
                        out.push_str("\\{");
                        i += 1;
                    }
                }
            }
            '}' => {
                out.push_str("\\}");
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

/// The closing `}` index when `{` at `index` opens a valid `{n}`, `{n,}` or
/// `{n,m}` repetition.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn repetition_end(chars: &[char], index: usize) -> Option<usize> {
    let mut i = index + 1;
    let digits_start = i;
    while i < chars.len() && chars[i].is_ascii_digit() {
        i += 1;
    }
    if i == digits_start {
        return None;
    }
    if chars.get(i) == Some(&'}') {
        return Some(i);
    }
    if chars.get(i) != Some(&',') {
        return None;
    }
    i += 1;
    while i < chars.len() && chars[i].is_ascii_digit() {
        i += 1;
    }
    (chars.get(i) == Some(&'}')).then_some(i)
}

/// ECMAScript `GetSubstitution` for `String.prototype.replace` with a string
/// replacement: `$$`, `$&`, ``$` ``, `$'`, `$n` are expanded; `$<name>` stays
/// literal because sed patterns never declare named groups.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn expand_js_replacement(
    template: &str,
    haystack: &str,
    match_start: usize,
    match_end: usize,
    captures: Option<&regex::Captures<'_>>,
) -> String {
    let capture_count = captures.map_or(0, |caps| caps.len() - 1);
    let chars: Vec<char> = template.chars().collect();
    let mut out = String::with_capacity(template.len());
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch != '$' {
            out.push(ch);
            i += 1;
            continue;
        }
        match chars.get(i + 1).copied() {
            Some('$') => {
                out.push('$');
                i += 2;
            }
            Some('&') => {
                out.push_str(&haystack[match_start..match_end]);
                i += 2;
            }
            Some('`') => {
                out.push_str(&haystack[..match_start]);
                i += 2;
            }
            Some('\'') => {
                out.push_str(&haystack[match_end..]);
                i += 2;
            }
            Some(digit) if digit.is_ascii_digit() && digit != '0' => {
                let first = digit.to_digit(10).unwrap() as usize;
                let mut index = first;
                let mut consumed = 1;
                if let Some(second) = chars.get(i + 2).and_then(|c| c.to_digit(10)) {
                    let two = first * 10 + second as usize;
                    if two <= capture_count {
                        index = two;
                        consumed = 2;
                    }
                }
                if index <= capture_count {
                    if let Some(text) = captures.and_then(|caps| caps.get(index)) {
                        out.push_str(text.as_str());
                    }
                    i += 1 + consumed;
                } else {
                    out.push('$');
                    i += 1;
                }
            }
            _ => {
                out.push('$');
                i += 1;
            }
        }
    }
    out
}

/// `applySedSubstitution`: apply the parsed sed substitution to file content.
/// Deviations from the JS engine are documented on [`js_pattern_to_rust`];
/// patterns Rust cannot compile return the content unchanged, exactly like
/// JavaScript's `catch` path for invalid patterns.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn apply_sed_substitution(content: &str, info: &SedEditInfo) -> String {
    let global = info.flags.contains('g');
    let case_insensitive = info.flags.contains('i') || info.flags.contains('I');
    let multi_line = info.flags.contains('m') || info.flags.contains('M');

    let pattern = info.pattern.replace("\\/", "/");
    let pattern = if info.extended_regex {
        pattern
    } else {
        bre_to_ere(&pattern)
    };
    let pattern = js_pattern_to_rust(&pattern);

    const ESCAPED_AMP: &str = "\u{0}ESCAPED_AMPERSAND\u{0}";
    let replacement = info
        .replacement
        .replace("\\/", "/")
        .replace("\\&", ESCAPED_AMP)
        .replace('&', "$&")
        .replace(ESCAPED_AMP, "&");

    let Ok(regex) = regex::RegexBuilder::new(&pattern)
        .case_insensitive(case_insensitive)
        .multi_line(multi_line)
        .build()
    else {
        return content.to_string();
    };
    let expand = |caps: &regex::Captures<'_>| {
        let whole = caps.get(0).expect("match always has group 0");
        expand_js_replacement(
            &replacement,
            content,
            whole.start(),
            whole.end(),
            Some(caps),
        )
    };
    if global {
        regex.replace_all(content, expand).into_owned()
    } else {
        regex.replacen(content, 1, expand).into_owned()
    }
}

// ============================================================================
// sed permission validation — a pure port of `BashTool/sedValidation.ts`.
// ============================================================================

/// `validateFlagsAgainstAllowlist`, including combined short flags (`-nE`).
fn validate_flags_against_allowlist(flags: &[String], allowed_flags: &[&str]) -> bool {
    for flag in flags {
        if flag.starts_with('-') && !flag.starts_with("--") && flag.chars().count() > 2 {
            for single in flag.chars().skip(1) {
                let candidate = format!("-{single}");
                if !allowed_flags.contains(&candidate.as_str()) {
                    return false;
                }
            }
        } else if !allowed_flags.contains(&flag.as_str()) {
            return false;
        }
    }
    true
}

/// Flags of a `sed` invocation: string args starting with `-`, minus `--`.
fn sed_flag_args(without_sed: &str) -> Option<Vec<String>> {
    let tokens = parse_shell_tokens(without_sed, &|_| None).ok()?;
    Some(
        tokens
            .into_iter()
            .filter_map(|token| match token {
                ShellToken::Str(text) if text.starts_with('-') && text != "--" => Some(text),
                _ => None,
            })
            .collect(),
    )
}

/// `isLinePrintingCommand`: `sed -n 'Np'` / `sed -n 'N,Mp'` allowlist.
pub fn is_line_printing_command(command: &str, expressions: &[String]) -> bool {
    let Some(without_sed) = strip_sed_prefix(command) else {
        return false;
    };
    let Some(flags) = sed_flag_args(without_sed) else {
        return false;
    };
    let allowed_flags = [
        "-n",
        "--quiet",
        "--silent",
        "-E",
        "--regexp-extended",
        "-r",
        "-z",
        "--zero-terminated",
        "--posix",
    ];
    if !validate_flags_against_allowlist(&flags, &allowed_flags) {
        return false;
    }
    let mut has_n_flag = false;
    for flag in &flags {
        if flag == "-n" || flag == "--quiet" || flag == "--silent" {
            has_n_flag = true;
            break;
        }
        if flag.starts_with('-') && !flag.starts_with("--") && flag.contains('n') {
            has_n_flag = true;
            break;
        }
    }
    if !has_n_flag {
        return false;
    }
    if expressions.is_empty() {
        return false;
    }
    for expression in expressions {
        for command_part in expression.split(';') {
            if !is_print_command(js_trim(command_part)) {
                return false;
            }
        }
    }
    true
}

/// `isPrintCommand`: the strict print allowlist `p`, `Np`, `N,Mp`.
pub fn is_print_command(cmd: &str) -> bool {
    if cmd.is_empty() {
        return false;
    }
    let rest = match cmd.strip_suffix('p') {
        Some(rest) => rest,
        None => return false,
    };
    if rest.is_empty() {
        return true;
    }
    match rest.split_once(',') {
        None => rest.chars().all(|c| c.is_ascii_digit()),
        Some((start, end)) => {
            !start.is_empty()
                && !end.is_empty()
                && start.chars().all(|c| c.is_ascii_digit())
                && end.chars().all(|c| c.is_ascii_digit())
        }
    }
}

/// `isSubstitutionCommand`: the strict `s/pattern/replacement/flags` allowlist.
fn is_substitution_command(
    command: &str,
    expressions: &[String],
    has_file_arguments: bool,
    allow_file_writes: bool,
) -> bool {
    if !allow_file_writes && has_file_arguments {
        return false;
    }
    let Some(without_sed) = strip_sed_prefix(command) else {
        return false;
    };
    let Some(flags) = sed_flag_args(without_sed) else {
        return false;
    };
    let mut allowed_flags = vec!["-E", "--regexp-extended", "-r", "--posix"];
    if allow_file_writes {
        allowed_flags.push("-i");
        allowed_flags.push("--in-place");
    }
    if !validate_flags_against_allowlist(&flags, &allowed_flags) {
        return false;
    }
    if expressions.len() != 1 {
        return false;
    }
    let expression = js_trim(&expressions[0]);
    if !expression.starts_with('s') {
        return false;
    }
    let Some(rest) = expression.strip_prefix("s/") else {
        return false;
    };
    // JavaScript `.` excludes these line terminators, so `^s\/(.*?)$` fails.
    if rest
        .chars()
        .any(|c| matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}'))
    {
        return false;
    }
    let chars: Vec<char> = rest.chars().collect();
    let mut delimiter_count = 0;
    let mut last_delimiter = None;
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\' {
            i += 2;
            continue;
        }
        if chars[i] == '/' {
            delimiter_count += 1;
            last_delimiter = Some(i);
        }
        i += 1;
    }
    if delimiter_count != 2 {
        return false;
    }
    let expr_flags: String = chars[last_delimiter.unwrap() + 1..].iter().collect();
    // Only g, p, i, I, m, M and at most one digit 1-9.
    if expr_flags.chars().filter(|c| c.is_ascii_digit()).count() > 1 {
        return false;
    }
    if !expr_flags
        .chars()
        .all(|c| matches!(c, 'g' | 'p' | 'i' | 'm' | 'I' | 'M' | '1'..='9'))
    {
        return false;
    }
    true
}

/// `sedCommandIsAllowedByAllowlist`.
pub fn sed_command_is_allowed_by_allowlist(command: &str, allow_file_writes: bool) -> bool {
    let Ok(expressions) = extract_sed_expressions(command) else {
        return false;
    };
    let has_file_arguments = has_file_args(command);
    let (is_pattern1, is_pattern2) = if allow_file_writes {
        (
            false,
            is_substitution_command(command, &expressions, has_file_arguments, true),
        )
    } else {
        (
            is_line_printing_command(command, &expressions),
            is_substitution_command(command, &expressions, has_file_arguments, false),
        )
    };
    if !is_pattern1 && !is_pattern2 {
        return false;
    }
    // Pattern 2 does not allow semicolons; pattern 1 uses them as separators.
    if is_pattern2 && expressions.iter().any(|expr| expr.contains(';')) {
        return false;
    }
    // Defense in depth: even an allowlisted command must pass the denylist.
    for expression in &expressions {
        if contains_dangerous_operations(expression) {
            return false;
        }
    }
    true
}

/// `hasFileArgs`: does the sed command read files instead of stdin?
pub fn has_file_args(command: &str) -> bool {
    let Some(without_sed) = strip_sed_prefix(command) else {
        return false;
    };
    let Ok(tokens) = parse_shell_tokens(without_sed, &|_| None) else {
        return true;
    };
    let mut arg_count = 0;
    let mut has_e_flag = false;
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i] {
            ShellToken::Glob(_) => return true,
            ShellToken::Str(arg) => {
                if (arg == "-e" || arg == "--expression") && i + 1 < tokens.len() {
                    has_e_flag = true;
                    i += 2;
                    continue;
                }
                if arg.starts_with("--expression=") {
                    has_e_flag = true;
                    i += 1;
                    continue;
                }
                if arg.starts_with("-e=") {
                    has_e_flag = true;
                    i += 1;
                    continue;
                }
                if arg.starts_with('-') {
                    i += 1;
                    continue;
                }
                arg_count += 1;
                // With -e, every non-flag argument is a file.
                if has_e_flag {
                    return true;
                }
                if arg_count > 1 {
                    return true;
                }
            }
            ShellToken::Op(_) | ShellToken::Comment(_) => {}
        }
        i += 1;
    }
    false
}

/// `extractSedExpressions`: the sed expressions (quoted program text), with the
/// legacy error messages for malformed input and dangerous flag combinations.
pub fn extract_sed_expressions(command: &str) -> Result<Vec<String>, String> {
    let mut expressions = Vec::new();
    let Some(without_sed) = strip_sed_prefix(command) else {
        return Ok(expressions);
    };
    // Reject dangerous combined flags like -ew, -eW, -ee, -we.
    if has_dangerous_flag_combination(without_sed) {
        return Err("Dangerous flag combination detected".to_string());
    }
    let tokens = parse_shell_tokens(without_sed, &|_| None)
        .map_err(|error| format!("Malformed shell syntax: {error}"))?;
    let mut found_e_flag = false;
    let mut found_expression = false;
    let mut i = 0;
    while i < tokens.len() {
        let ShellToken::Str(arg) = &tokens[i] else {
            i += 1;
            continue;
        };
        if (arg == "-e" || arg == "--expression") && i + 1 < tokens.len() {
            found_e_flag = true;
            if let ShellToken::Str(next) = &tokens[i + 1] {
                expressions.push(next.clone());
                i += 1;
            }
            i += 1;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--expression=") {
            found_e_flag = true;
            expressions.push(value.to_string());
            i += 1;
            continue;
        }
        if let Some(value) = arg.strip_prefix("-e=") {
            found_e_flag = true;
            expressions.push(value.to_string());
            i += 1;
            continue;
        }
        if arg.starts_with('-') {
            i += 1;
            continue;
        }
        // Without -e flags, the first non-flag argument is the expression.
        if !found_e_flag && !found_expression {
            expressions.push(arg.clone());
            found_expression = true;
            i += 1;
            continue;
        }
        break;
    }
    Ok(expressions)
}

/// `/-e[wWe]/` or `/-w[eE]/` in the raw argument text.
fn has_dangerous_flag_combination(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i + 2 < chars.len() {
        if chars[i] == '-' {
            let second = chars[i + 1];
            let third = chars[i + 2];
            if (second == 'e' && matches!(third, 'w' | 'W' | 'e'))
                || (second == 'w' && matches!(third, 'e' | 'E'))
            {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn compile(pattern: &str) -> regex::Regex {
    regex::Regex::new(pattern).expect("static denylist pattern")
}

/// `containsDangerousOperations`: the sed denylist.
pub fn contains_dangerous_operations(expression: &str) -> bool {
    let cmd = js_trim(expression);
    if cmd.is_empty() {
        return false;
    }
    // Non-ASCII characters (homoglyphs, combining marks, ...).
    if cmd.chars().any(|c| !matches!(c, '\u{1}'..='\u{7f}')) {
        return true;
    }
    // Curly braces (blocks).
    if cmd.contains('{') || cmd.contains('}') {
        return true;
    }
    if cmd.contains('\n') {
        return true;
    }
    // Comments: `#` unless it directly follows the `s` command.
    if let Some(hash_index) = cmd.find('#') {
        if !(hash_index > 0 && cmd[..hash_index].ends_with('s')) {
            return true;
        }
    }
    // Negation operator.
    if cmd.starts_with('!') || compile(r"[/\d$]!").is_match(cmd) {
        return true;
    }
    // GNU step addresses (digit~digit, ,~digit, $~digit).
    if compile(r"\d\s*~\s*\d|,\s*~\s*\d|\$\s*~\s*\d").is_match(cmd) {
        return true;
    }
    if cmd.starts_with(',') {
        return true;
    }
    if compile(r",\s*[+-]").is_match(cmd) {
        return true;
    }
    // Backslash tricks.
    if cmd.contains("s\\") || compile(r"\\[|#%@]").is_match(cmd) {
        return true;
    }
    if compile(r"\\/.*[wW]").is_match(cmd) {
        return true;
    }
    // `/pattern w file`-style malformed commands.
    if compile(r"/[^/]*\s+[wWeE]").is_match(cmd) {
        return true;
    }
    // Malformed substitution commands (`s/foo`, `s/foo/bar//w`).
    if cmd.starts_with("s/") && !compile(r"^s/[^/]*/[^/]*/[^/]*$").is_match(cmd) {
        return true;
    }
    // Paranoid: `s…` ending in a dangerous char that is not a proper substitution.
    if cmd.starts_with("s.")
        && cmd
            .chars()
            .next_back()
            .is_some_and(|c| matches!(c, 'w' | 'W' | 'e' | 'E'))
    {
        let chars: Vec<char> = cmd.chars().collect();
        let mut proper = false;
        if chars.len() >= 4 {
            let delim = chars[1];
            if delim != '\\' && delim != '\n' {
                // `^s([^\\\n]).*?\1.*?\1[^wWeE]*$` — the third delimiter
                // occurrence must be followed only by safe characters.
                let mut occurrences = 0;
                let mut last = None;
                for (index, ch) in chars.iter().enumerate().skip(2) {
                    if *ch == delim {
                        occurrences += 1;
                        last = Some(index);
                    }
                }
                if occurrences >= 2 {
                    if let Some(last) = last {
                        proper = !chars[last + 1..]
                            .iter()
                            .any(|c| matches!(c, 'w' | 'W' | 'e' | 'E'));
                    }
                }
            }
        }
        if !proper {
            return true;
        }
    }
    // Write commands: [address]w filename, /pattern/w filename.
    if compile(r"^[wW]\s*\S+").is_match(cmd)
        || compile(r"^\d+\s*[wW]\s*\S+").is_match(cmd)
        || compile(r"^\$\s*[wW]\s*\S+").is_match(cmd)
        || compile(r"^/[^/]*/[IMim]*\s*[wW]\s*\S+").is_match(cmd)
        || compile(r"^\d+,\d+\s*[wW]\s*\S+").is_match(cmd)
        || compile(r"^\d+,\$\s*[wW]\s*\S+").is_match(cmd)
        || compile(r"^/[^/]*/[IMim]*,\/[^/]*\/[IMim]*\s*[wW]\s*\S+").is_match(cmd)
    {
        return true;
    }
    // Execute commands.
    if cmd.starts_with('e')
        || compile(r"^\d+\s*e").is_match(cmd)
        || compile(r"^\$\s*e").is_match(cmd)
        || compile(r"^/[^/]*/[IMim]*\s*e").is_match(cmd)
        || compile(r"^\d+,\d+\s*e").is_match(cmd)
        || compile(r"^\d+,\$\s*e").is_match(cmd)
        || compile(r"^/[^/]*/[IMim]*,\/[^/]*\/[IMim]*\s*e").is_match(cmd)
    {
        return true;
    }
    // Substitution flags containing w/W/e/E: `s<d>…<d>…<d>flags`.
    let chars: Vec<char> = cmd.chars().collect();
    if chars.len() >= 2 && chars[0] == 's' && chars[1] != '\\' && chars[1] != '\n' {
        let delim = chars[1];
        let mut occurrences = Vec::new();
        for (index, ch) in chars.iter().enumerate().skip(2) {
            if *ch == delim {
                occurrences.push(index);
            }
        }
        if occurrences.len() >= 2 {
            let flags: String = chars[occurrences[1] + 1..].iter().collect();
            if flags.contains('w')
                || flags.contains('W')
                || flags.contains('e')
                || flags.contains('E')
            {
                return true;
            }
        }
    }
    // Transliterate commands followed by w/W/e/E anywhere.
    if chars.len() >= 2 && chars[0] == 'y' && chars[1] != '\\' && chars[1] != '\n' {
        if chars.iter().any(|c| matches!(c, 'w' | 'W' | 'e' | 'E')) {
            return true;
        }
    }
    false
}

/// `checkSedConstraints`: block dangerous sed commands in any subcommand.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn check_sed_constraints(segments: &[String], mode: PermissionMode) -> PermissionResult {
    for segment in segments {
        let trimmed = js_trim(segment);
        let base = trimmed.split_whitespace().next().unwrap_or("");
        if base != "sed" {
            continue;
        }
        let allow_file_writes = mode == PermissionMode::AcceptEdits;
        if !sed_command_is_allowed_by_allowlist(trimmed, allow_file_writes) {
            return PermissionResult::ask_with_reason(
                "sed command requires approval (contains potentially dangerous operations)",
                PermissionDecisionReason::Other {
                    reason: "sed command contains operations that require explicit approval (e.g., write commands, execute commands)".to_string(),
                },
            );
        }
    }
    PermissionResult::passthrough("No dangerous sed operations detected")
}

// ============================================================================
// Permission value types — the shape legacy `PermissionResult` carries.
// ============================================================================

/// `behavior` of a legacy `PermissionResult`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PermissionBehavior {
    Allow,
    Deny,
    Ask,
    Passthrough,
}

/// `z.infer<typeof BashTool.inputSchema>`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BashInput {
    pub command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl BashInput {
    pub fn from_command(command: &str) -> Self {
        Self {
            command: command.to_string(),
            ..Self::default()
        }
    }
}

/// `PermissionRuleValue`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionRuleValue {
    pub tool_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule_content: Option<String>,
}

/// `PermissionRule`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionRule {
    pub source: String,
    pub rule_behavior: String,
    pub rule_value: PermissionRuleValue,
}

/// `PermissionDecisionReason` (the variants the ported functions can produce
/// plus the ones `createPermissionRequestMessage` renders).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum PermissionDecisionReason {
    Rule {
        rule: PermissionRule,
    },
    Mode {
        mode: String,
    },
    SubcommandResults {
        /// The legacy value is an insertion-ordered `Map<string, PermissionResult>`.
        reasons: Vec<(String, PermissionResult)>,
    },
    PermissionPromptTool {
        permission_prompt_tool_name: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        tool_result: Option<serde_json::Value>,
    },
    Hook {
        hook_name: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        hook_source: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    AsyncAgent {
        reason: String,
    },
    SandboxOverride {
        reason: String,
    },
    Classifier {
        classifier: String,
        reason: String,
    },
    WorkingDir {
        reason: String,
    },
    SafetyCheck {
        reason: String,
        classifier_approvable: bool,
    },
    Other {
        reason: String,
    },
}

/// `PermissionResult`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionResult {
    pub behavior: PermissionBehavior,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision_reason: Option<PermissionDecisionReason>,
    /// Permission updates as raw JSON; the schema lives outside this lane.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggestions: Option<Vec<serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_input: Option<BashInput>,
    /// `blockedPath` of an `ask` result produced by path validation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocked_path: Option<String>,
}

impl PermissionResult {
    pub fn passthrough(message: &str) -> Self {
        Self {
            behavior: PermissionBehavior::Passthrough,
            message: Some(message.to_string()),
            decision_reason: None,
            suggestions: None,
            updated_input: None,
            blocked_path: None,
        }
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn ask_with_reason(message: &str, reason: PermissionDecisionReason) -> Self {
        Self {
            behavior: PermissionBehavior::Ask,
            message: Some(message.to_string()),
            decision_reason: Some(reason),
            suggestions: None,
            updated_input: None,
            blocked_path: None,
        }
    }
}

// ============================================================================
// `createPermissionRequestMessage` (utils/permissions/permissions.ts) — the
// branches the ported functions exercise, plus the text templates for the
// remaining decision-reason variants.
// ============================================================================

/// `feature('BASH_CLASSIFIER')` / `feature('TRANSCRIPT_CLASSIFIER')`. The two
/// classifier reason types never arise from the ported pure functions, so the
/// flags stay off here (bundle-time features live outside this lane).
pub const BASH_CLASSIFIER_FEATURE: bool = false;
pub const TRANSCRIPT_CLASSIFIER_FEATURE: bool = false;

/// `plural` from `utils/stringUtils.ts`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn plural(n: usize, word: &str, plural_word: &str) -> String {
    if n == 1 {
        word.to_string()
    } else {
        plural_word.to_string()
    }
}

/// `escapeRuleContent` from `permissionRuleParser.ts`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn escape_rule_content(content: &str) -> String {
    content
        .replace('\\', "\\\\")
        .replace('(', "\\(")
        .replace(')', "\\)")
}

/// `permissionRuleValueToString`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn permission_rule_value_to_string(rule_value: &PermissionRuleValue) -> String {
    match &rule_value.rule_content {
        None => rule_value.tool_name.clone(),
        Some(content) => format!("{}({})", rule_value.tool_name, escape_rule_content(content)),
    }
}

/// `getSettingSourceDisplayNameLowercase`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn permission_rule_source_display_string(source: &str) -> String {
    match source {
        "userSettings" => "user settings",
        "projectSettings" => "shared project settings",
        "localSettings" => "project local settings",
        "flagSettings" => "command line arguments",
        "policySettings" => "enterprise managed settings",
        "cliArg" => "CLI argument",
        "command" => "command configuration",
        "session" => "current session",
        other => other,
    }
    .to_string()
}

/// `permissionModeTitle`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn permission_mode_title(mode: &str) -> String {
    match mode {
        "default" => "Default",
        "plan" => "Plan Mode",
        "acceptEdits" => "Accept edits",
        "bypassPermissions" => "Bypass Permissions",
        "dontAsk" => "Don't Ask",
        "auto" => "Auto mode",
        other => other,
    }
    .to_string()
}

/// `createPermissionRequestMessage`. `strip_for_display` reproduces the
/// legacy `extractOutputRedirections(cmd)`-based display command computation
/// for `Bash` subcommand results (identity for commands without redirections);
/// that helper (`utils/bash/commands.ts` + `ParsedCommand`) is out of lane
/// this wave.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn create_permission_request_message(
    tool_name: &str,
    decision_reason: Option<&PermissionDecisionReason>,
    strip_for_display: &dyn Fn(&str) -> String,
) -> String {
    if let Some(reason) = decision_reason {
        if (BASH_CLASSIFIER_FEATURE || TRANSCRIPT_CLASSIFIER_FEATURE)
            && let PermissionDecisionReason::Classifier { classifier, reason } = reason
        {
            return format!(
                "Classifier '{classifier}' requires approval for this {tool_name} command: {reason}"
            );
        }
        match reason {
            PermissionDecisionReason::Hook {
                hook_name, reason, ..
            } => {
                return match reason {
                    Some(reason) => format!("Hook '{hook_name}' blocked this action: {reason}"),
                    None => {
                        format!("Hook '{hook_name}' requires approval for this {tool_name} command")
                    }
                };
            }
            PermissionDecisionReason::Rule { rule } => {
                let rule_string = permission_rule_value_to_string(&rule.rule_value);
                let source_string = permission_rule_source_display_string(&rule.source);
                return format!(
                    "Permission rule '{rule_string}' from {source_string} requires approval for this {tool_name} command"
                );
            }
            PermissionDecisionReason::SubcommandResults { reasons } => {
                let mut needs_approval: Vec<String> = Vec::new();
                for (cmd, result) in reasons {
                    if matches!(
                        result.behavior,
                        PermissionBehavior::Ask | PermissionBehavior::Passthrough
                    ) {
                        if tool_name == "Bash" {
                            // Strip redirections so filenames are not shown as commands.
                            needs_approval.push(strip_for_display(cmd));
                        } else {
                            needs_approval.push(cmd.clone());
                        }
                    }
                }
                if !needs_approval.is_empty() {
                    let n = needs_approval.len();
                    return format!(
                        "This {tool_name} command contains multiple operations. The following {} {} approval: {}",
                        plural(n, "part", "parts"),
                        plural(n, "requires", "require"),
                        needs_approval.join(", ")
                    );
                }
                return format!(
                    "This {tool_name} command contains multiple operations that require approval"
                );
            }
            PermissionDecisionReason::PermissionPromptTool {
                permission_prompt_tool_name,
                ..
            } => {
                return format!(
                    "Tool '{permission_prompt_tool_name}' requires approval for this {tool_name} command"
                );
            }
            PermissionDecisionReason::SandboxOverride { .. } => {
                return "Run outside of the sandbox".to_string();
            }
            PermissionDecisionReason::WorkingDir { reason } => return reason.clone(),
            PermissionDecisionReason::SafetyCheck { reason, .. }
            | PermissionDecisionReason::Other { reason } => return reason.clone(),
            PermissionDecisionReason::Mode { mode } => {
                let mode_title = permission_mode_title(mode);
                return format!(
                    "Current permission mode ({mode_title}) requires approval for this {tool_name} command"
                );
            }
            PermissionDecisionReason::AsyncAgent { reason } => return reason.clone(),
            PermissionDecisionReason::Classifier { .. } => {}
        }
    }
    format!("Claude requested permissions to use {tool_name}, but you haven't granted it yet.")
}

// ============================================================================
// `commandSemantics.ts` — exit-code interpretation.
// ============================================================================

/// `interpretCommandResult`'s result shape.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandResultInterpretation {
    pub is_error: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// `extractBaseCommand`: the first whitespace-delimited word.
fn js_first_word(text: &str) -> String {
    let trimmed = js_trim(text);
    let mut end = trimmed.len();
    for (offset, ch) in trimmed.char_indices() {
        if is_js_whitespace(ch) {
            end = offset;
            break;
        }
    }
    trimmed[..end].to_string()
}

/// `heuristicallyExtractBaseCommand`: the base command of the last subcommand
/// (that is what decides the exit code).
fn heuristically_extract_base_command(command: &str) -> String {
    let segments = split_command_deprecated(command);
    let last = segments
        .last()
        .filter(|segment| !segment.is_empty())
        .map(String::as_str)
        .unwrap_or(command);
    js_first_word(last)
}

/// `interpretCommandResult`: apply the command-specific exit-code semantics.
pub fn interpret_command_result(
    command: &str,
    exit_code: i64,
    _stdout: &str,
    _stderr: &str,
) -> CommandResultInterpretation {
    let base_command = heuristically_extract_base_command(command);
    match base_command.as_str() {
        // grep/rg: 0 = matches, 1 = no matches, 2+ = error.
        "grep" | "rg" => CommandResultInterpretation {
            is_error: exit_code >= 2,
            message: (exit_code == 1).then(|| "No matches found".to_string()),
        },
        // find: 1 = some directories were inaccessible.
        "find" => CommandResultInterpretation {
            is_error: exit_code >= 2,
            message: (exit_code == 1).then(|| "Some directories were inaccessible".to_string()),
        },
        // diff: 1 = files differ.
        "diff" => CommandResultInterpretation {
            is_error: exit_code >= 2,
            message: (exit_code == 1).then(|| "Files differ".to_string()),
        },
        // test/[: 1 = condition is false.
        "test" | "[" => CommandResultInterpretation {
            is_error: exit_code >= 2,
            message: (exit_code == 1).then(|| "Condition is false".to_string()),
        },
        _ => CommandResultInterpretation {
            is_error: exit_code != 0,
            message: (exit_code != 0).then(|| format!("Command failed with exit code {exit_code}")),
        },
    }
}

// ============================================================================
// `destructiveCommandWarning.ts` — informational destructive-command notes.
// ============================================================================

/// `DESTRUCTIVE_PATTERNS` (pattern source, warning) in legacy order. An empty
/// pattern marks the `git clean` entry, whose negative lookahead is evaluated
/// by [`matches_git_clean_without_dry_run`] (Rust regexes have no lookahead).
const DESTRUCTIVE_PATTERNS: [(&str, &str); 16] = [
    (
        r"\bgit\s+reset\s+--hard\b",
        "Note: may discard uncommitted changes",
    ),
    (
        r"\bgit\s+push\b[^;&|\n]*[ \t](--force|--force-with-lease|-f)\b",
        "Note: may overwrite remote history",
    ),
    ("", "Note: may permanently delete untracked files"),
    (
        r"\bgit\s+checkout\s+(--\s+)?\.[ \t]*($|[;&|\n])",
        "Note: may discard all working tree changes",
    ),
    (
        r"\bgit\s+restore\s+(--\s+)?\.[ \t]*($|[;&|\n])",
        "Note: may discard all working tree changes",
    ),
    (
        r"\bgit\s+stash[ \t]+(drop|clear)\b",
        "Note: may permanently remove stashed changes",
    ),
    (
        r"\bgit\s+branch\s+(-D[ \t]|--delete\s+--force|--force\s+--delete)\b",
        "Note: may force-delete a branch",
    ),
    (
        r"\bgit\s+(commit|push|merge)\b[^;&|\n]*--no-verify\b",
        "Note: may skip safety hooks",
    ),
    (
        r"\bgit\s+commit\b[^;&|\n]*--amend\b",
        "Note: may rewrite the last commit",
    ),
    (
        r"(^|[;&|\n]\s*)rm\s+-[a-zA-Z]*[rR][a-zA-Z]*f|(^|[;&|\n]\s*)rm\s+-[a-zA-Z]*f[a-zA-Z]*[rR]",
        "Note: may recursively force-remove files",
    ),
    (
        r"(^|[;&|\n]\s*)rm\s+-[a-zA-Z]*[rR]",
        "Note: may recursively remove files",
    ),
    (
        r"(^|[;&|\n]\s*)rm\s+-[a-zA-Z]*f",
        "Note: may force-remove files",
    ),
    (
        r"(?i)\b(DROP|TRUNCATE)\s+(TABLE|DATABASE|SCHEMA)\b",
        "Note: may drop or truncate database objects",
    ),
    (
        r#"(?i)\bDELETE\s+FROM\s+\w+[ \t]*(;|"|'|\n|$)"#,
        "Note: may delete all rows from a database table",
    ),
    (
        r"\bkubectl\s+delete\b",
        "Note: may delete Kubernetes resources",
    ),
    (
        r"\bterraform\s+destroy\b",
        "Note: may destroy Terraform infrastructure",
    ),
];

/// Segments of a command up to the first `;`, `&`, `|` or newline.
fn segment_window(text: &str) -> &str {
    let mut end = text.len();
    for (offset, ch) in text.char_indices() {
        if matches!(ch, ';' | '&' | '|' | '\n') {
            end = offset;
            break;
        }
    }
    &text[..end]
}

/// `/\bgit\s+clean\b(?![^;&|\n]*(?:-[a-zA-Z]*n|--dry-run))[^;&|\n]*-[a-zA-Z]*f/`:
/// the negative lookahead is expressed as an explicit scan of the window.
fn matches_git_clean_without_dry_run(command: &str) -> bool {
    let base = compile(r"\bgit\s+clean\b");
    for found in base.find_iter(command) {
        let window = segment_window(&command[found.end()..]);
        if window.contains("--dry-run") {
            continue;
        }
        // `-[a-zA-Z]*n` anywhere in the window.
        let chars: Vec<char> = window.chars().collect();
        let mut has_n_flag = false;
        for (index, ch) in chars.iter().enumerate() {
            if *ch == '-'
                && chars[index + 1..]
                    .iter()
                    .take_while(|c| c.is_ascii_alphabetic())
                    .any(|c| *c == 'n')
            {
                has_n_flag = true;
                break;
            }
        }
        if has_n_flag {
            continue;
        }
        if compile(r"-[a-zA-Z]*f").is_match(window) {
            return true;
        }
    }
    false
}

/// `getDestructiveCommandWarning`: the first matching pattern's note.
pub fn get_destructive_command_warning(command: &str) -> Option<String> {
    for (pattern, warning) in DESTRUCTIVE_PATTERNS {
        let matched = if pattern.is_empty() {
            matches_git_clean_without_dry_run(command)
        } else {
            compile(pattern).is_match(command)
        };
        if matched {
            return Some(warning.to_string());
        }
    }
    None
}

// ============================================================================
// `modeValidation.ts` — permission-mode handling.
// ============================================================================

/// `ACCEPT_EDITS_ALLOWED_COMMANDS`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const ACCEPT_EDITS_ALLOWED_COMMANDS: [&str; 7] =
    ["mkdir", "touch", "rm", "rmdir", "mv", "cp", "sed"];

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn validate_command_for_mode(cmd: &str, mode: PermissionMode) -> PermissionResult {
    let trimmed = js_trim(cmd);
    let base = js_first_word(trimmed);
    if base.is_empty() {
        return PermissionResult::passthrough("Base command not found");
    }
    if mode == PermissionMode::AcceptEdits && ACCEPT_EDITS_ALLOWED_COMMANDS.contains(&base.as_str())
    {
        return PermissionResult {
            behavior: PermissionBehavior::Allow,
            message: None,
            decision_reason: Some(PermissionDecisionReason::Mode {
                mode: "acceptEdits".to_string(),
            }),
            suggestions: None,
            updated_input: Some(BashInput::from_command(cmd)),
            blocked_path: None,
        };
    }
    PermissionResult::passthrough(&format!(
        "No mode-specific handling for '{base}' in {} mode",
        mode.as_str()
    ))
}

/// `checkPermissionMode`: auto-allow filesystem commands in Accept Edits mode.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn check_permission_mode(input: &BashInput, mode: PermissionMode) -> PermissionResult {
    if mode == PermissionMode::BypassPermissions {
        return PermissionResult::passthrough("Bypass mode is handled in main permission flow");
    }
    if mode == PermissionMode::DontAsk {
        return PermissionResult::passthrough("DontAsk mode is handled in main permission flow");
    }
    let commands = split_command_deprecated(&input.command);
    for cmd in &commands {
        let result = validate_command_for_mode(cmd, mode);
        if result.behavior != PermissionBehavior::Passthrough {
            return result;
        }
    }
    PermissionResult::passthrough("No mode-specific validation required")
}

/// `getAutoAllowedCommands`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_auto_allowed_commands(mode: PermissionMode) -> Vec<&'static str> {
    if mode == PermissionMode::AcceptEdits {
        ACCEPT_EDITS_ALLOWED_COMMANDS.to_vec()
    } else {
        Vec::new()
    }
}

// ============================================================================
// `bashCommandHelpers.ts` — operator/segment permission helpers.
// ============================================================================

/// `CommandIdentityCheckers` from `bashCommandHelpers.ts`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct CommandIdentityCheckers<'a> {
    pub is_normalized_cd_command: &'a dyn Fn(&str) -> bool,
    pub is_normalized_git_command: &'a dyn Fn(&str) -> bool,
}

/// The `IParsedCommand` values `checkCommandOperatorPermissions` consumes.
/// Production callers derive them from `ParsedCommand.parse` (tree-sitter),
/// which is out of lane; [`regex_pipe_segments`] is the legacy fallback for
/// the pipe segments.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ParsedCommandView {
    pub pipe_segments: Vec<String>,
    /// `getTreeSitterAnalysis().compoundStructure`, when tree-sitter is
    /// available; `None` selects `isUnsafeCompoundCommand_DEPRECATED`.
    pub tree_sitter_compound: Option<CompoundStructure>,
}

/// `compoundStructure.hasSubshell` / `hasCommandGroup`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct CompoundStructure {
    pub has_subshell: bool,
    pub has_command_group: bool,
}

/// `buildSegmentWithoutRedirections`: strip output redirections before a
/// segment enters permission checking. `strip_output_redirections` must
/// implement `ParsedCommand.withoutOutputRedirections()` (identity when no
/// redirections exist); that parser is out of lane this wave.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn build_segment_without_redirections(
    segment_command: &str,
    strip_output_redirections: &dyn Fn(&str) -> String,
) -> String {
    if !segment_command.contains('>') {
        return segment_command.to_string();
    }
    strip_output_redirections(segment_command)
}

/// `segmentedCommandPermissionResult`: check each pipe segment through the
/// full permission system, with the cross-segment `cd`+`git` guard.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn segmented_command_permission_result(
    input: &BashInput,
    segments: &[String],
    has_permission: &mut dyn FnMut(&BashInput) -> PermissionResult,
    checkers: &CommandIdentityCheckers<'_>,
    strip_output_redirections: &dyn Fn(&str) -> String,
) -> PermissionResult {
    // Multiple `cd` commands across all segments require approval.
    let cd_commands = segments
        .iter()
        .filter(|segment| (checkers.is_normalized_cd_command)(js_trim(segment)))
        .count();
    if cd_commands > 1 {
        let reason = PermissionDecisionReason::Other {
            reason: "Multiple directory changes in one command require approval for clarity"
                .to_string(),
        };
        let message =
            create_permission_request_message("Bash", Some(&reason), strip_output_redirections);
        return PermissionResult::ask_with_reason(&message, reason);
    }

    // SECURITY: catch `cd`+`git` split across pipe segments (bare-repository
    // fsmonitor bypass); each segment can itself be a compound command.
    {
        let mut has_cd = false;
        let mut has_git = false;
        for segment in segments {
            for subcommand in split_command_deprecated(segment) {
                let trimmed = js_trim(&subcommand);
                if (checkers.is_normalized_cd_command)(trimmed) {
                    has_cd = true;
                }
                if (checkers.is_normalized_git_command)(trimmed) {
                    has_git = true;
                }
            }
        }
        if has_cd && has_git {
            let reason = PermissionDecisionReason::Other {
                reason: "Compound commands with cd and git require approval to prevent bare repository attacks"
                    .to_string(),
            };
            let message =
                create_permission_request_message("Bash", Some(&reason), strip_output_redirections);
            return PermissionResult::ask_with_reason(&message, reason);
        }
    }

    // Insertion-ordered map of segment -> result (duplicate segments keep the
    // first position and the last result, like a JS `Map`).
    let mut segment_results: Vec<(String, PermissionResult)> = Vec::new();
    for segment in segments {
        let trimmed = js_trim(segment);
        if trimmed.is_empty() {
            continue;
        }
        let mut segment_input = input.clone();
        segment_input.command = trimmed.to_string();
        let result = has_permission(&segment_input);
        match segment_results
            .iter_mut()
            .find(|(command, _)| command == trimmed)
        {
            Some((_, existing)) => *existing = result,
            None => segment_results.push((trimmed.to_string(), result)),
        }
    }

    if let Some((segment_command, segment_result)) = segment_results
        .iter()
        .find(|(_, result)| result.behavior == PermissionBehavior::Deny)
    {
        return PermissionResult {
            behavior: PermissionBehavior::Deny,
            message: segment_result
                .message
                .clone()
                .or_else(|| Some(format!("Permission denied for: {segment_command}"))),
            decision_reason: Some(PermissionDecisionReason::SubcommandResults {
                reasons: segment_results,
            }),
            suggestions: None,
            updated_input: None,
            blocked_path: None,
        };
    }

    if segment_results
        .iter()
        .all(|(_, result)| result.behavior == PermissionBehavior::Allow)
    {
        return PermissionResult {
            behavior: PermissionBehavior::Allow,
            message: None,
            decision_reason: Some(PermissionDecisionReason::SubcommandResults {
                reasons: segment_results,
            }),
            suggestions: None,
            updated_input: Some(input.clone()),
            blocked_path: None,
        };
    }

    let mut suggestions: Vec<serde_json::Value> = Vec::new();
    for (_, result) in &segment_results {
        if result.behavior != PermissionBehavior::Allow
            && let Some(result_suggestions) = &result.suggestions
        {
            suggestions.extend(result_suggestions.clone());
        }
    }
    let decision_reason = PermissionDecisionReason::SubcommandResults {
        reasons: segment_results,
    };
    let message = create_permission_request_message(
        "Bash",
        Some(&decision_reason),
        strip_output_redirections,
    );
    PermissionResult {
        behavior: PermissionBehavior::Ask,
        message: Some(message),
        decision_reason: Some(decision_reason),
        suggestions: if suggestions.is_empty() {
            None
        } else {
            Some(suggestions)
        },
        updated_input: None,
        blocked_path: None,
    }
}

/// `checkCommandOperatorPermissions` / `bashToolCheckCommandOperatorPermissions`
/// with the wrapped `IParsedCommand` supplied as [`ParsedCommandView`].
/// `safety_message` carries the result of `bashCommandIsSafeAsync_DEPRECATED`
/// for unsafe compound commands (out of lane); `None` uses the legacy default
/// text.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn check_command_operator_permissions(
    input: &BashInput,
    parsed: Option<&ParsedCommandView>,
    safety_message: Option<&str>,
    has_permission: &mut dyn FnMut(&BashInput) -> PermissionResult,
    checkers: &CommandIdentityCheckers<'_>,
    strip_output_redirections: &dyn Fn(&str) -> String,
) -> PermissionResult {
    let Some(parsed) = parsed else {
        return PermissionResult::passthrough("Failed to parse command");
    };

    // 1. Unsafe compound commands (subshells, command groups).
    let is_unsafe_compound = match &parsed.tree_sitter_compound {
        Some(structure) => structure.has_subshell || structure.has_command_group,
        None => is_unsafe_compound_command_deprecated(&input.command),
    };
    if is_unsafe_compound {
        let reason = PermissionDecisionReason::Other {
            reason: safety_message
                .unwrap_or("This command uses shell operators that require approval for safety")
                .to_string(),
        };
        let message =
            create_permission_request_message("Bash", Some(&reason), strip_output_redirections);
        return PermissionResult::ask_with_reason(&message, reason);
    }

    // 2. Piped commands are checked segment by segment.
    if parsed.pipe_segments.len() <= 1 {
        return PermissionResult::passthrough("No pipes found in command");
    }
    let segments: Vec<String> = parsed
        .pipe_segments
        .iter()
        .map(|segment| build_segment_without_redirections(segment, strip_output_redirections))
        .collect();
    segmented_command_permission_result(
        input,
        &segments,
        has_permission,
        checkers,
        strip_output_redirections,
    )
}

// ============================================================================
// `bashPermissions.ts` identity normalizers + the bare-repo probe (wave 3).
// ============================================================================

/// `isNormalizedGitCommand` (`bashPermissions.ts:2567`). Ported here because
/// the wired read-only / path validators consume it through
/// `ReadOnlyDeps::is_normalized_git_command` (the cd+git, bare-repo and
/// git-internal-path gates all ride on it).
pub fn is_normalized_git_command(command: &str, user_type_is_ant: bool) -> bool {
    // Fast path: catch the most common case before any parsing.
    if command.starts_with("git ") || command == "git" {
        return true;
    }
    let stripped = super::path_validation::strip_safe_wrappers(command, user_type_is_ant);
    match parse_shell_tokens(&stripped, &preserve_env) {
        Ok(tokens) => {
            let words: Vec<String> = tokens
                .iter()
                .filter_map(|token| match token {
                    ShellToken::Str(text) | ShellToken::Glob(text) => Some(text.clone()),
                    ShellToken::Op(_) | ShellToken::Comment(_) => None,
                })
                .collect();
            match words.first().map(String::as_str) {
                // Direct git command.
                Some("git") => true,
                // `xargs git ...` runs git in the current directory, so it must
                // be treated as a git command for the cd+git security checks.
                Some("xargs") => words.iter().any(|word| word == "git"),
                _ => false,
            }
        }
        // `/^git(?:\s|$)/.test(stripped)`
        Err(_) => {
            stripped == "git"
                || stripped
                    .strip_prefix("git")
                    .and_then(|rest| rest.chars().next())
                    .is_some_and(is_js_whitespace)
        }
    }
}

/// `isNormalizedCdCommand` (`bashPermissions.ts:2603`). Matches `cd`, `pushd`
/// and `popd` after the safe-wrapper / quote normalization.
pub fn is_normalized_cd_command(command: &str, user_type_is_ant: bool) -> bool {
    let stripped = super::path_validation::strip_safe_wrappers(command, user_type_is_ant);
    match parse_shell_tokens(&stripped, &preserve_env) {
        Ok(tokens) => {
            let first_word = tokens.iter().find_map(|token| match token {
                ShellToken::Str(text) | ShellToken::Glob(text) => Some(text.clone()),
                ShellToken::Op(_) | ShellToken::Comment(_) => None,
            });
            matches!(first_word.as_deref(), Some("cd" | "pushd" | "popd"))
        }
        // `/^(?:cd|pushd|popd)(?:\s|$)/.test(stripped)`
        Err(_) => ["cd", "pushd", "popd"].iter().any(|name| {
            stripped == *name
                || stripped
                    .strip_prefix(name)
                    .and_then(|rest| rest.chars().next())
                    .is_some_and(is_js_whitespace)
        }),
    }
}

/// `commandHasAnyCd` (`bashPermissions.ts:2617`): `splitCommand(command).some(
/// subcmd => isNormalizedCdCommand(subcmd.trim()))` with `splitCommand` bound
/// to `splitCommand_DEPRECATED` (`bashPermissions.ts:89`).
pub fn command_has_any_cd(command: &str, user_type_is_ant: bool) -> bool {
    split_command_deprecated(command)
        .iter()
        .any(|subcmd| is_normalized_cd_command(js_trim(subcmd), user_type_is_ant))
}

/// `isCurrentDirectoryBareGitRepo` (`src/utils/git.ts:876`). True when `cwd`
/// looks like a bare/exploited git directory: no usable `.git` reference and
/// at least one bare-repo indicator (`HEAD` file, `objects/` or `refs/`).
/// Git would then treat `cwd` as the git directory and run hooks from it.
pub fn is_current_directory_bare_git_repo(cwd: &str) -> bool {
    let git_path = std::path::Path::new(cwd).join(".git");
    match std::fs::metadata(&git_path) {
        // Worktree/submodule — Git follows the gitdir reference.
        Ok(stats) if stats.is_file() => return false,
        Ok(stats) if stats.is_dir() => {
            // SECURITY: check isFile(). A `.git/HEAD` created as a DIRECTORY
            // would pass a bare stat but Git rejects it and falls back to cwd
            // discovery.
            if std::fs::metadata(git_path.join("HEAD")).is_ok_and(|head| head.is_file()) {
                // Normal repo — Git won't fall back to cwd.
                return false;
            }
        }
        _ => {}
    }

    // No valid `.git/HEAD` found: flag if ANY bare-repo indicator exists.
    let probe_file = |name: &str| {
        std::fs::metadata(std::path::Path::new(cwd).join(name)).is_ok_and(|meta| meta.is_file())
    };
    let probe_dir = |name: &str| {
        std::fs::metadata(std::path::Path::new(cwd).join(name)).is_ok_and(|meta| meta.is_dir())
    };
    probe_file("HEAD") || probe_dir("objects") || probe_dir("refs")
}

// === END OF PART 4 ===








































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































 

// ============================================================================
// Heredoc extraction corpus captured from the legacy extractor under bun.
// ============================================================================

























































































 

// ============================================================================
// Pipe-segment corpus captured from legacy `RegexParsedCommand_DEPRECATED`.
// ============================================================================




























































 
