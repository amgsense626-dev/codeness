//! Offline-testable core of `src/services/PromptSuggestion/` -- the whole of
//! `promptSuggestion.ts` plus the pure decision layer of `speculation.ts`.
//!
//! Ported surface (legacy file -> items):
//!
//! * `promptSuggestion.ts`
//!   - `getPromptVariant`, `SUGGESTION_PROMPT(S)`
//!   - `shouldEnablePromptSuggestion` (env override -> GrowthBook gate ->
//!     non-interactive -> swarm teammate -> setting, with the emitted
//!     `tengu_prompt_suggestion_init` `{enabled, source}` pair as the return
//!     value so the caller logs it)
//!   - `getSuggestionSuppressReason` (disabled / pending_permission /
//!     elicitation_active / plan_mode / rate_limit)
//!   - `getParentCacheSuppressReason` (`MAX_PARENT_UNCACHED_TOKENS` = 10_000)
//!   - `shouldFilterSuggestion` -- all twelve filters, exact strings and
//!     JS-regex semantics (ASCII `\b`/`\W`, JS `\s`, UTF-16 `.length`,
//!     `toLowerCase`), returning the first failing reason for the caller's
//!     `logSuggestionSuppressed` call
//!   - `logSuggestionOutcome`'s computed payload fields (similarity,
//!     timeToAccept/IgnoreMs, outcome)
//! * `speculation.ts`
//!   - `MAX_SPECULATION_TURNS` / `MAX_SPECULATION_MESSAGES`, `WRITE_TOOLS`,
//!     `SAFE_READ_ONLY_TOOLS`, `isSpeculationEnabled`
//!   - `countToolsInMessages`, `getBoundaryTool`, `getBoundaryDetail`
//!   - `prepareMessagesForInjection` (the pure message transform)
//!   - the whole `canUseTool` decision tree as [`decide_speculation_tool`]:
//!     edit-boundary permission check, the overlay copy-on-write path
//!     rewriting, the outside-cwd rules, read-only-Bash gating and the
//!     default-deny detail extraction -- all with the legacy decisionReason
//!     labels and deny messages verbatim
//!   - `createSpeculationFeedbackMessage` (ANT-only system text;
//!     `js_format_number` / `js_format_duration` are ports of
//!     `src/utils/format.ts::formatNumber`/`formatDuration` -- the compact
//!     `Intl.NumberFormat` output is pinned against real V8 by the probe)
//!   - the pure accept-path helpers (`truncate_to_last_non_assistant`,
//!     `prompt_suggestion_reset_needed`)
//!
//! Seams (the caller owns these; they are deliberately not in this module):
//! `runForkedAgent` and the forked-agent transcript, the AppState store
//! mutations (`setAppState`), the overlay filesystem operations (this module
//! reports which relative paths need copying and where the rewritten input
//! points), `checkReadOnlyConstraints`/`commandHasAnyCd` (the caller computes
//! the verdict for the given command), `Date.now()` timestamps (callers stamp
//! `completedAt`), process env reads, and analytics transport (the analytics
//! module is built; callers translate the returned shapes).
//!
//! Known, deliberate limits (recorded, not hidden):
//! * UTF-16 vs `char` indexing: `js_slice_utf16` drops a dangling surrogate
//!   half where JS keeps a lone surrogate; the 200/50-unit truncations can
//!   only hit that with astral characters exactly at the boundary.
//! * `toLowerCase` is Rust's full Unicode lowercase; JS differs only in
//!   exotic single-codepoint folds, pinned by the probe's case grid.
//! * `prepare_messages_for_injection` tolerates non-object content blocks
//!   (strings, numbers, `null`); legacy keeps primitives but **throws** on a
//!   `null` block (`b.type` on null). Content arrays from the API cannot
//!   contain nulls.
//! * `Object.entries` insertion order of `supportedIdeConfigs`-style tables is
//!   not relevant here; returned JSON objects are compared key-set-wise in
//!   tests because `serde_json` maps are sorted (no `preserve_order`).

use serde_json::Value;
use std::collections::BTreeSet;

// ============================================================================
// JS string semantics
// ============================================================================

/// The 25 BMP code points `String.prototype.trim` strips (ECMA-262). This is
/// also exactly the JS regex `\s` class (Whitespace + LineTerminator, all in
/// the BMP). Differs from Rust's `char::is_whitespace` at U+0085 (Rust
/// strips, JS keeps) and U+FEFF (JS strips, Rust keeps).
pub fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'..='\u{000D}'
            | ' '
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200A}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{3000}'
            | '\u{FEFF}'
    )
}

/// JS `String.prototype.trim`.
pub fn js_trim(s: &str) -> &str {
    let start = s.find(|c| !is_js_whitespace(c)).unwrap_or(s.len());
    if start == s.len() {
        return "";
    }
    let end = s
        .rfind(|c| !is_js_whitespace(c))
        .map(|i| i + s[i..].chars().next().map(char::len_utf8).unwrap_or(1))
        .unwrap_or(start);
    &s[start..end]
}

/// JS truthiness (ECMAScript ToBoolean).
pub fn js_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// JS `String(x)` for the value shapes reachable from tool inputs (`String()`
/// is applied to the `url || file_path || path || command` chain).
pub fn js_string_of(v: &Value) -> String {
    match v {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => {
            let f = n.as_f64().unwrap_or(0.0);
            if f == f.trunc() && f.abs() < 1e21 {
                format!("{}", f as i64)
            } else {
                format!("{}", f)
            }
        }
        Value::String(s) => s.clone(),
        Value::Array(items) => items.iter().map(js_string_of).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

/// JS `String.prototype.length` (UTF-16 code units).
pub fn js_utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// JS `String.prototype.slice(start[, end])` with UTF-16 indices, as used by
/// the legacy 200/50-unit truncations. A cut inside a surrogate pair yields a
/// lone surrogate in JS; Rust strings cannot hold one, so the split half is
/// dropped (documented divergence -- display-only strings).
pub fn js_slice_utf16(s: &str, start: usize, end: Option<usize>) -> String {
    let end = end.unwrap_or(usize::MAX);
    let mut out = String::new();
    let mut unit = 0usize;
    for c in s.chars() {
        let width = c.len_utf16();
        if unit >= start && unit + width <= end {
            out.push(c);
        }
        unit += width;
        if unit >= end {
            break;
        }
    }
    out
}

/// `suggestion.trim().split(/\s+/).length` for an already-trimmed string:
/// JS `"".split(/\s+/)` is `[""]` (length 1), so an empty string counts as one
/// word.
pub fn js_ws_split_count(s: &str) -> usize {
    if s.is_empty() {
        return 1;
    }
    let mut count = 0usize;
    let mut in_word = false;
    for c in s.chars() {
        if is_js_whitespace(c) {
            in_word = false;
        } else if !in_word {
            in_word = true;
            count += 1;
        }
    }
    count
}

// ============================================================================
// Node `path` module subset -- posix + win32 (lib/path.js v24.19.0)
// ============================================================================
//
// Only the four functions `speculation.ts` imports (`join`, `relative`,
// `isAbsolute`; `relative` also needs `resolve`) plus the `normalize` they
// build on. Same probe-pinned port shape as `rust/sandbox.rs`; this module
// stays self-contained so the peer integrates it with one `mod` line.

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn chars_of(s: &str) -> Vec<char> {
    s.chars().collect()
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn is_path_separator(c: char) -> bool {
    c == '/' || c == '\\'
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn is_posix_path_separator(c: char) -> bool {
    c == '/'
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn is_windows_device_root(c: char) -> bool {
    c.is_ascii_alphabetic()
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const WINDOWS_RESERVED_NAMES: [&str; 28] = [
    "CON",
    "PRN",
    "AUX",
    "NUL",
    "COM1",
    "COM2",
    "COM3",
    "COM4",
    "COM5",
    "COM6",
    "COM7",
    "COM8",
    "COM9",
    "LPT1",
    "LPT2",
    "LPT3",
    "LPT4",
    "LPT5",
    "LPT6",
    "LPT7",
    "LPT8",
    "LPT9",
    "COM\u{b9}",
    "COM\u{b2}",
    "COM\u{b3}",
    "LPT\u{b9}",
    "LPT\u{b2}",
    "LPT\u{b3}",
];

/// `isWindowsReservedName(path, colonIndex)` -- `slice(path, 0, colonIndex)`
/// with JS slice semantics (a negative `colonIndex`, i.e. "no colon", means
/// "all but the last char").
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn is_windows_reserved_name(s: &str, colon_index: isize) -> bool {
    let count = s.chars().count() as isize;
    let end = if colon_index < 0 {
        (count + colon_index).max(0) as usize
    } else {
        colon_index as usize
    };
    let device_part: String = s.chars().take(end).collect::<String>().to_uppercase();
    WINDOWS_RESERVED_NAMES.contains(&device_part.as_str())
}

/// JS `str.slice(start)` / `str.slice(start, end)` with negative-is-from-end.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn js_slice_chars(s: &[char], start: isize, end: Option<isize>) -> String {
    let len = s.len() as isize;
    let norm = |i: isize| -> isize { if i < 0 { (len + i).max(0) } else { i.min(len) } };
    let a = norm(start);
    let b = end.map(norm).unwrap_or(len);
    if a >= b {
        return String::new();
    }
    s[a as usize..b as usize].iter().collect()
}

/// `normalizeString` from lib/path.js -- resolves `.`/`..` segments.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn normalize_string(
    path: &[char],
    allow_above_root: bool,
    separator: char,
    is_sep: fn(char) -> bool,
) -> String {
    let mut res: Vec<char> = Vec::new();
    let mut last_segment_length: isize = 0;
    let mut last_slash: isize = -1;
    let mut dots: isize = 0;
    let mut code: char = '\0';
    let len = path.len();
    for i in 0..=len {
        if i < len {
            code = path[i];
        } else if is_sep(code) {
            break;
        } else {
            code = '/';
        }

        if is_sep(code) {
            if last_slash == i as isize - 1 || dots == 1 {
                // NOOP
            } else if dots == 2 {
                let res_len = res.len() as isize;
                if res_len < 2
                    || last_segment_length != 2
                    || res[res.len() - 1] != '.'
                    || res[res.len() - 2] != '.'
                {
                    if res_len > 2 {
                        let last_slash_index = res_len - last_segment_length - 1;
                        if last_slash_index == -1 {
                            res.clear();
                            last_segment_length = 0;
                        } else {
                            res.truncate(last_slash_index as usize);
                            let last_sep_index = res.iter().rposition(|&c| c == separator);
                            last_segment_length = match last_sep_index {
                                Some(idx) => res.len() as isize - 1 - idx as isize,
                                None => res.len() as isize,
                            };
                        }
                        last_slash = i as isize;
                        dots = 0;
                        continue;
                    } else if !res.is_empty() {
                        res.clear();
                        last_segment_length = 0;
                        last_slash = i as isize;
                        dots = 0;
                        continue;
                    }
                }
                if allow_above_root {
                    if !res.is_empty() {
                        res.push(separator);
                    }
                    res.push('.');
                    res.push('.');
                    last_segment_length = 2;
                }
            } else {
                if !res.is_empty() {
                    res.push(separator);
                }
                let slice_start = (last_slash + 1).max(0) as usize;
                res.extend_from_slice(&path[slice_start.min(i as usize)..i]);
                last_segment_length = i as isize - last_slash - 1;
            }
            last_slash = i as isize;
            dots = 0;
        } else if code == '.' && dots != -1 {
            dots += 1;
        } else {
            dots = -1;
        }
    }
    res.into_iter().collect()
}

/// `path.posix` (the subset `speculation.ts` imports).
pub mod path_posix {
    use super::*;

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn normalize(path: &str) -> String {
        if path.is_empty() {
            return ".".to_string();
        }
        let p = chars_of(path);
        let is_absolute = p.first() == Some(&'/');
        let trailing_separator = p.last() == Some(&'/');
        let mut normalized = normalize_string(&p, !is_absolute, '/', is_posix_path_separator);
        if normalized.is_empty() {
            if is_absolute {
                return "/".to_string();
            }
            return if trailing_separator { "./" } else { "." }.to_string();
        }
        if trailing_separator {
            normalized.push('/');
        }
        if is_absolute {
            format!("/{normalized}")
        } else {
            normalized
        }
    }

    /// `posix.resolve(...)`. `cwd_posix` is `process.cwd()`.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn resolve(args: &[&str], cwd_posix: &str) -> String {
        if args.is_empty() || (args.len() == 1 && (args[0].is_empty() || args[0] == ".")) {
            if cwd_posix.starts_with('/') {
                return cwd_posix.to_string();
            }
        }
        let mut resolved_path = String::new();
        let mut resolved_absolute = false;
        for path in args.iter().rev() {
            if resolved_absolute {
                break;
            }
            if path.is_empty() {
                continue;
            }
            resolved_path = format!("{path}/{resolved_path}");
            resolved_absolute = path.starts_with('/');
        }
        if !resolved_absolute {
            resolved_path = format!("{cwd_posix}/{resolved_path}");
            resolved_absolute = cwd_posix.starts_with('/');
        }
        let resolved = normalize_string(
            &chars_of(&resolved_path),
            !resolved_absolute,
            '/',
            is_posix_path_separator,
        );
        if resolved_absolute {
            format!("/{resolved}")
        } else if !resolved.is_empty() {
            resolved
        } else {
            ".".to_string()
        }
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn is_absolute(path: &str) -> bool {
        path.starts_with('/')
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn join(args: &[&str]) -> String {
        let parts: Vec<&str> = args.iter().copied().filter(|a| !a.is_empty()).collect();
        if parts.is_empty() {
            return ".".to_string();
        }
        normalize(&parts.join("/"))
    }

    /// `posix.relative(from, to)`. Relative args resolve against `cwd_posix`
    /// exactly as `posix.resolve` does with `process.cwd()`.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn relative(from: &str, to: &str, cwd_posix: &str) -> String {
        if from == to {
            return String::new();
        }
        let from = resolve(&[from], cwd_posix);
        let to = resolve(&[to], cwd_posix);
        if from == to {
            return String::new();
        }

        let from_c = chars_of(&from);
        let to_c = chars_of(&to);
        let from_start = 1usize;
        let from_end = from_c.len();
        let from_len = from_end - from_start;
        let to_start = 1usize;
        let to_len = to_c.len() - to_start;

        let length = from_len.min(to_len);
        let mut last_common_sep: isize = -1;
        let mut i = 0usize;
        while i < length {
            let from_code = from_c[from_start + i];
            if from_code != to_c[to_start + i] {
                break;
            } else if from_code == '/' {
                last_common_sep = i as isize;
            }
            i += 1;
        }
        if i == length {
            if to_len > length {
                if to_c[to_start + i] == '/' {
                    return js_slice_chars(&to_c, (to_start + i + 1) as isize, None);
                }
                if i == 0 {
                    return js_slice_chars(&to_c, (to_start + i) as isize, None);
                }
            } else if from_len > length {
                if from_c[from_start + i] == '/' {
                    last_common_sep = i as isize;
                } else if i == 0 {
                    last_common_sep = 0;
                }
            }
        }

        let mut out = String::new();
        let mut j = from_start as isize + last_common_sep + 1;
        while j <= from_end as isize {
            if j == from_end as isize || from_c[j as usize] == '/' {
                out += if out.is_empty() { ".." } else { "/.." };
            }
            j += 1;
        }
        format!(
            "{}{}",
            out,
            js_slice_chars(&to_c, to_start as isize + last_common_sep, None)
        )
    }
}

/// `path.win32` (the subset `speculation.ts` imports).
pub mod path_win32 {
    use super::*;

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn is_absolute(path: &str) -> bool {
        let p = chars_of(path);
        let len = p.len();
        if len == 0 {
            return false;
        }
        is_path_separator(p[0])
            || (len > 2 && is_windows_device_root(p[0]) && p[1] == ':' && is_path_separator(p[2]))
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn normalize(path: &str) -> String {
        let p = chars_of(path);
        let len = p.len();
        if len == 0 {
            return ".".to_string();
        }
        let mut root_end: usize = 0;
        let mut device: Option<String> = None;
        let mut is_absolute = false;
        let code = p[0];

        if len == 1 {
            return if is_posix_path_separator(code) {
                "\\".to_string()
            } else {
                path.to_string()
            };
        }
        if is_path_separator(code) {
            is_absolute = true;
            if is_path_separator(p[1]) {
                let mut j = 2;
                let mut last = j;
                while j < len && !is_path_separator(p[j]) {
                    j += 1;
                }
                if j < len && j != last {
                    let first_part: String = p[last..j].iter().collect();
                    last = j;
                    while j < len && is_path_separator(p[j]) {
                        j += 1;
                    }
                    if j < len && j != last {
                        last = j;
                        while j < len && !is_path_separator(p[j]) {
                            j += 1;
                        }
                        if j == len || j != last {
                            if first_part == "." || first_part == "?" {
                                device = Some(format!("\\\\{first_part}"));
                                root_end = 4;
                                let colon_index = p.iter().position(|&c| c == ':');
                                if let Some(ci) = colon_index {
                                    if ci + 1 > 4 {
                                        let possible_device: String = p[4..=ci].iter().collect();
                                        if is_windows_reserved_name(
                                            &possible_device,
                                            possible_device.chars().count() as isize - 1,
                                        ) {
                                            device = Some(format!("\\\\?\\{possible_device}"));
                                            root_end = 4 + possible_device.chars().count();
                                        }
                                    }
                                }
                            } else if j == len {
                                let tail: String = p[last..].iter().collect();
                                return format!("\\\\{first_part}\\{tail}\\");
                            } else {
                                let share: String = p[last..j].iter().collect();
                                device = Some(format!("\\\\{first_part}\\{share}"));
                                root_end = j;
                            }
                        }
                    }
                }
            } else {
                root_end = 1;
            }
        } else {
            let colon_index = p.iter().position(|&c| c == ':');
            if let Some(ci) = colon_index {
                if ci > 0 {
                    if is_windows_device_root(code) && ci == 1 {
                        device = Some(p[0..2].iter().collect());
                        root_end = 2;
                        if len > 2 && is_path_separator(p[2]) {
                            is_absolute = true;
                            root_end = 3;
                        }
                    } else if is_windows_reserved_name(path, ci as isize) {
                        device = Some(p[0..=ci].iter().collect());
                        root_end = ci + 1;
                    }
                }
            }
        }

        let mut tail = if root_end < len {
            normalize_string(&p[root_end..], !is_absolute, '\\', is_path_separator)
        } else {
            String::new()
        };
        if tail.is_empty() && !is_absolute {
            tail = ".".to_string();
        }
        if !tail.is_empty() && is_path_separator(p[len - 1]) {
            tail.push('\\');
        }
        if !is_absolute && device.is_none() && path.contains(':') {
            let tail_chars = chars_of(&tail);
            if tail_chars.len() >= 2
                && is_windows_device_root(tail_chars[0])
                && tail_chars[1] == ':'
            {
                return format!(".\\{tail}");
            }
            let mut index = p.iter().position(|&c| c == ':');
            while let Some(idx) = index {
                if idx == len - 1 || is_path_separator(p[idx + 1]) {
                    return format!(".\\{tail}");
                }
                index = p[idx + 1..]
                    .iter()
                    .position(|&c| c == ':')
                    .map(|i| i + idx + 1);
            }
        }
        let colon_index = p.iter().position(|&c| c == ':');
        if is_windows_reserved_name(path, colon_index.map(|c| c as isize).unwrap_or(-1)) {
            let device_str = device.clone().unwrap_or_default();
            return format!(".\\{device_str}{tail}");
        }
        match device {
            None => {
                if is_absolute {
                    format!("\\{tail}")
                } else {
                    tail
                }
            }
            Some(d) => {
                if is_absolute {
                    format!("{d}\\{tail}")
                } else {
                    format!("{d}{tail}")
                }
            }
        }
    }

    /// `win32.resolve(...args)`. `cwd` is `process.cwd()`;
    /// `drive_cwd_lookup` is `process.env['=' + device]`.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn resolve(
        args: &[&str],
        cwd: &str,
        host_is_windows: bool,
        drive_cwd_lookup: Option<&dyn Fn(&str) -> Option<String>>,
    ) -> String {
        if args.is_empty()
            || (args.len() == 1
                && (args[0].is_empty() || args[0] == ".")
                && cwd.starts_with(is_path_separator))
        {
            if !host_is_windows {
                return cwd.replace('/', "\\");
            }
            return cwd.to_string();
        }

        let mut resolved_device = String::new();
        let mut resolved_tail = String::new();
        let mut resolved_absolute = false;

        let mut index: isize = args.len() as isize - 1;
        while index >= -1 {
            let path: String = if index >= 0 {
                let arg = args[index as usize];
                if arg.is_empty() {
                    index -= 1;
                    continue;
                }
                arg.to_string()
            } else if resolved_device.is_empty() {
                cwd.to_string()
            } else {
                // Drive-specific cwd: process.env['=' + device] || cwd, with
                // the legacy sanity check falling back to the drive root.
                let env_path = drive_cwd_lookup
                    .and_then(|f| f(&resolved_device))
                    .filter(|s| !s.is_empty());
                let candidate = env_path.unwrap_or_else(|| cwd.to_string());
                let head: String = candidate.chars().take(2).collect();
                if head.to_lowercase() != resolved_device.to_lowercase()
                    && candidate.chars().nth(2) == Some('\\')
                {
                    format!("{resolved_device}\\")
                } else {
                    candidate
                }
            };
            let path = path.as_str();

            let p = chars_of(path);
            let len = p.len();
            let mut root_end: usize = 0;
            let mut device = String::new();
            let mut is_absolute = false;
            let code = p.first().copied().unwrap_or('\0');

            if len == 1 {
                if is_path_separator(code) {
                    root_end = 1;
                    is_absolute = true;
                }
            } else if len > 1 && is_path_separator(code) {
                is_absolute = true;
                if is_path_separator(p[1]) {
                    let mut j = 2;
                    let mut last = j;
                    while j < len && !is_path_separator(p[j]) {
                        j += 1;
                    }
                    if j < len && j != last {
                        let first_part: String = p[last..j].iter().collect();
                        last = j;
                        while j < len && is_path_separator(p[j]) {
                            j += 1;
                        }
                        if j < len && j != last {
                            last = j;
                            while j < len && !is_path_separator(p[j]) {
                                j += 1;
                            }
                            if j == len || j != last {
                                if first_part != "." && first_part != "?" {
                                    let share: String = p[last..j].iter().collect();
                                    device = format!("\\\\{first_part}\\{share}");
                                    root_end = j;
                                } else {
                                    device = format!("\\\\{first_part}");
                                    root_end = 4;
                                }
                            }
                        }
                    }
                } else {
                    root_end = 1;
                }
            } else if len > 1 && is_windows_device_root(code) && p[1] == ':' {
                device = p[0..2].iter().collect();
                root_end = 2;
                if len > 2 && is_path_separator(p[2]) {
                    is_absolute = true;
                    root_end = 3;
                }
            }

            if !device.is_empty() {
                if !resolved_device.is_empty() {
                    if device.to_lowercase() != resolved_device.to_lowercase() {
                        // This path points to another device so it is not applicable
                        index -= 1;
                        continue;
                    }
                } else {
                    resolved_device = device.clone();
                }
            }

            if resolved_absolute {
                if !resolved_device.is_empty() {
                    break;
                }
            } else {
                let rest: String = p[root_end.min(len)..].iter().collect();
                resolved_tail = format!("{rest}\\{resolved_tail}");
                resolved_absolute = is_absolute;
                if is_absolute && !resolved_device.is_empty() {
                    break;
                }
            }
            index -= 1;
        }

        resolved_tail = normalize_string(
            &chars_of(&resolved_tail),
            !resolved_absolute,
            '\\',
            is_path_separator,
        );

        if resolved_absolute {
            format!("{resolved_device}\\{resolved_tail}")
        } else {
            let out = format!("{resolved_device}{resolved_tail}");
            if out.is_empty() { ".".to_string() } else { out }
        }
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn join(args: &[&str]) -> String {
        let parts: Vec<&str> = args.iter().copied().filter(|a| !a.is_empty()).collect();
        if parts.is_empty() {
            return ".".to_string();
        }
        let first_part = parts[0];
        let mut joined = parts.join("\\");

        let mut needs_replace = true;
        let mut slash_count = 0usize;
        let first_chars = chars_of(first_part);
        if first_chars.first().copied().is_some_and(is_path_separator) {
            slash_count += 1;
            let first_len = first_chars.len();
            if first_len > 1 && is_path_separator(first_chars[1]) {
                slash_count += 1;
                if first_len > 2 {
                    if is_path_separator(first_chars[2]) {
                        slash_count += 1;
                    } else {
                        needs_replace = false;
                    }
                }
            }
        }
        if needs_replace {
            let joined_chars = chars_of(&joined);
            while slash_count < joined_chars.len() && is_path_separator(joined_chars[slash_count]) {
                slash_count += 1;
            }
            if slash_count >= 2 {
                let rest: String = joined_chars[slash_count..].iter().collect();
                joined = format!("\\{rest}");
            }
        }

        // Skip normalization when reserved device names are present.
        let mut parts_vec: Vec<String> = Vec::new();
        let mut part = String::new();
        for ch in chars_of(&joined) {
            if ch == '\\' {
                if !part.is_empty() {
                    parts_vec.push(part.clone());
                }
                part.clear();
            } else {
                part.push(ch);
            }
        }
        if !part.is_empty() {
            parts_vec.push(part);
        }
        let has_reserved = parts_vec.iter().any(|p| {
            p.chars()
                .position(|c| c == ':')
                .is_some_and(|ci| is_windows_reserved_name(p, ci as isize))
        });
        if has_reserved {
            return joined.replace('/', "\\");
        }
        normalize(&joined)
    }

    /// `win32.relative(from, to)`, including the lowercasing-length-mismatch
    /// branch (`fromOrig.length !== from.length`) that lib/path.js takes for
    /// case folds like U+0130.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn relative(
        from: &str,
        to: &str,
        cwd: &str,
        host_is_windows: bool,
        drive_cwd_lookup: Option<&dyn Fn(&str) -> Option<String>>,
    ) -> String {
        if from == to {
            return String::new();
        }

        let from_orig = resolve(&[from], cwd, host_is_windows, drive_cwd_lookup);
        let to_orig = resolve(&[to], cwd, host_is_windows, drive_cwd_lookup);

        if from_orig == to_orig {
            return String::new();
        }

        let from_lower = from_orig.to_lowercase();
        let to_lower = to_orig.to_lowercase();

        if from_lower == to_lower {
            return String::new();
        }

        let from_orig_c = chars_of(&from_orig);
        let from_lower_c = chars_of(&from_lower);
        let to_orig_c = chars_of(&to_orig);
        let to_lower_c = chars_of(&to_lower);

        if from_orig_c.len() != from_lower_c.len() || to_orig_c.len() != to_lower_c.len() {
            let mut from_split: Vec<String> = from_orig.split('\\').map(str::to_string).collect();
            let mut to_split: Vec<String> = to_orig.split('\\').map(str::to_string).collect();
            if from_split.last().is_some_and(|s| s.is_empty()) {
                from_split.pop();
            }
            if to_split.last().is_some_and(|s| s.is_empty()) {
                to_split.pop();
            }

            let from_len = from_split.len();
            let to_len = to_split.len();
            let length = from_len.min(to_len);

            let mut i = 0usize;
            while i < length {
                if from_split[i].to_lowercase() != to_split[i].to_lowercase() {
                    break;
                }
                i += 1;
            }

            if i == 0 {
                return to_orig;
            } else if i == length {
                if to_len > length {
                    return to_split[i..].join("\\");
                }
                if from_len > length {
                    return format!("{}{}", "..\\".repeat(from_len - 1 - i), "..");
                }
                return String::new();
            }

            return format!(
                "{}{}",
                "..\\".repeat(from_len - i),
                to_split[i..].join("\\")
            );
        }

        // Trim any leading backslashes
        let mut from_start = 0usize;
        while from_start < from_lower_c.len() && from_lower_c[from_start] == '\\' {
            from_start += 1;
        }
        // Trim trailing backslashes (applicable to UNC paths only)
        let mut from_end = from_lower_c.len();
        while from_end - 1 > from_start && from_lower_c[from_end - 1] == '\\' {
            from_end -= 1;
        }
        let from_len = from_end - from_start;

        let mut to_start = 0usize;
        while to_start < to_lower_c.len() && to_lower_c[to_start] == '\\' {
            to_start += 1;
        }
        let mut to_end = to_lower_c.len();
        while to_end - 1 > to_start && to_lower_c[to_end - 1] == '\\' {
            to_end -= 1;
        }
        let to_len = to_end - to_start;

        // Compare paths to find the longest common path from root
        let length = from_len.min(to_len);
        let mut last_common_sep: isize = -1;
        let mut i = 0usize;
        while i < length {
            let from_code = from_lower_c[from_start + i];
            if from_code != to_lower_c[to_start + i] {
                break;
            } else if from_code == '\\' {
                last_common_sep = i as isize;
            }
            i += 1;
        }

        if i != length {
            // We found a mismatch before the first common path separator was
            // seen, so return the original `to`.
            if last_common_sep == -1 {
                return to_orig;
            }
        } else {
            if to_len > length {
                if to_lower_c[to_start + i] == '\\' {
                    return js_slice_chars(&to_orig_c, (to_start + i + 1) as isize, None);
                }
                if i == 2 {
                    return js_slice_chars(&to_orig_c, (to_start + i) as isize, None);
                }
            }
            if from_len > length {
                if from_lower_c[from_start + i] == '\\' {
                    last_common_sep = i as isize;
                } else if i == 2 {
                    last_common_sep = 3;
                }
            }
            if last_common_sep == -1 {
                last_common_sep = 0;
            }
        }

        let mut out = String::new();
        let mut j = from_start as isize + last_common_sep + 1;
        while j <= from_end as isize {
            if j == from_end as isize || from_lower_c[j as usize] == '\\' {
                out += if out.is_empty() { ".." } else { "\\.." };
            }
            j += 1;
        }

        to_start = (to_start as isize + last_common_sep) as usize;

        if !out.is_empty() {
            return format!(
                "{}{}",
                out,
                js_slice_chars(&to_orig_c, to_start as isize, Some(to_end as isize))
            );
        }

        if to_orig_c.get(to_start) == Some(&'\\') {
            to_start += 1;
        }
        js_slice_chars(&to_orig_c, to_start as isize, Some(to_end as isize))
    }
}

/// Host `path` semantics (Node's default `path` module on the host the binary
/// runs on).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn host_join(args: &[&str], host_windows: bool) -> String {
    if host_windows {
        path_win32::join(args)
    } else {
        path_posix::join(args)
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn host_is_absolute(path: &str, host_windows: bool) -> bool {
    if host_windows {
        path_win32::is_absolute(path)
    } else {
        path_posix::is_absolute(path)
    }
}

/// The fork's `posixCwd()` from its `lib/path.js` copy: on a Windows host the
/// posix module's cwd is `process.cwd()` with backslashes converted and the
/// drive prefix truncated (`E:\agent\x` -> `/agent/x`); on POSIX hosts the cwd
/// is unchanged. `path_posix::relative` resolves relative arguments against
/// this value (probe-pinned).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn posix_cwd(cwd: &str, host_windows: bool) -> String {
    if !host_windows {
        return cwd.to_string();
    }
    let slashed = cwd.replace('\\', "/");
    match slashed.find('/') {
        Some(idx) => slashed[idx..].to_string(),
        None => slashed,
    }
}

/// Host `path.relative`. `cwd` is `process.cwd()` (used when an argument is
/// relative).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn host_relative(from: &str, to: &str, cwd: &str, host_windows: bool) -> String {
    if host_windows {
        path_win32::relative(from, to, cwd, true, None)
    } else {
        path_posix::relative(from, to, &posix_cwd(cwd, host_windows))
    }
}

// ============================================================================
// promptSuggestion.ts
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptVariant {
    UserIntent,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    StatedIntent,
}

impl PromptVariant {
    pub fn as_str(self) -> &'static str {
        match self {
            PromptVariant::UserIntent => "user_intent",
            PromptVariant::StatedIntent => "stated_intent",
        }
    }
}

/// `getPromptVariant()` -- currently pinned to `'user_intent'` in legacy.
pub fn get_prompt_variant() -> PromptVariant {
    PromptVariant::UserIntent
}

/// `SUGGESTION_PROMPT`, byte-verbatim.
pub const SUGGESTION_PROMPT: &str =
    "[SUGGESTION MODE: Suggest what the user might naturally type next into Claude Code.]

FIRST: Look at the user's recent messages and original request.

Your job is to predict what THEY would type - not what you think they should do.

THE TEST: Would they think \"I was just about to type that\"?

EXAMPLES:
User asked \"fix the bug and run tests\", bug is fixed → \"run the tests\"
After code written → \"try it out\"
Claude offers options → suggest the one the user would likely pick, based on conversation
Claude asks to continue → \"yes\" or \"go ahead\"
Task complete, obvious follow-up → \"commit this\" or \"push it\"
After error or misunderstanding → silence (let them assess/correct)

Be specific: \"run the tests\" beats \"continue\".

NEVER SUGGEST:
- Evaluative (\"looks good\", \"thanks\")
- Questions (\"what about...?\")
- Claude-voice (\"Let me...\", \"I'll...\", \"Here's...\")
- New ideas they didn't ask about
- Multiple sentences

Stay silent if the next step isn't obvious from what the user said.

Format: 2-12 words, match the user's style. Or nothing.

Reply with ONLY the suggestion, no quotes or explanation.";

/// `SUGGESTION_PROMPTS` -- both variants map to the same prompt.
pub fn suggestion_prompt(variant: PromptVariant) -> &'static str {
    match variant {
        PromptVariant::UserIntent => SUGGESTION_PROMPT,
        PromptVariant::StatedIntent => SUGGESTION_PROMPT,
    }
}

/// The `source` field of the `tengu_prompt_suggestion_init` event legacy
/// emits from `shouldEnablePromptSuggestion`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SuggestionEnableSource {
    Env,
    Growthbook,
    NonInteractive,
    SwarmTeammate,
    Setting,
}

impl SuggestionEnableSource {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            SuggestionEnableSource::Env => "env",
            SuggestionEnableSource::Growthbook => "growthbook",
            SuggestionEnableSource::NonInteractive => "non_interactive",
            SuggestionEnableSource::SwarmTeammate => "swarm_teammate",
            SuggestionEnableSource::Setting => "setting",
        }
    }
}

/// Everything `shouldEnablePromptSuggestion` reads from the environment.
pub struct PromptSuggestionEnableInputs {
    /// `process.env.CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION` (raw value).
    pub env_override: Option<String>,
    /// `getFeatureValue_CACHED_MAY_BE_STALE('tengu_chomp_inflection', false)`.
    pub growthbook_chomp_inflection: bool,
    pub is_non_interactive_session: bool,
    /// `isAgentSwarmsEnabled() && isTeammate()`.
    pub is_swarm_teammate: bool,
    /// `getInitialSettings()?.promptSuggestionEnabled`.
    pub setting_prompt_suggestion_enabled: Option<bool>,
}

fn env_defined_falsy(v: Option<&str>) -> bool {
    match v {
        None => false,
        Some(s) => {
            if s.is_empty() {
                return false;
            }
            matches!(s.to_lowercase().trim(), "0" | "false" | "no" | "off")
        }
    }
}

/// `isEnvDefinedFalsy` (`src/utils/envUtils.ts:39`) -- legacy's falsy allowlist
/// (`0|false|no|off`, case- and whitespace-insensitive), and explicitly NOT
/// non-emptiness. Re-exported because a caller that needs both halves of an
/// env-override precedence must not hand-roll this one: the documented trap in
/// `docs/rust-rewrite/DEFECT-env-flag-vs-isEnvTruthy.md` is exactly a port
/// inventing "non-empty means truthy" where legacy has an allowlist.
pub fn is_env_defined_falsy(v: Option<&str>) -> bool {
    env_defined_falsy(v)
}

/// `isEnvTruthy` (`src/utils/envUtils.ts:32`) -- the truthy allowlist
/// (`1|true|yes|on`). Re-exported with [`is_env_defined_falsy`] so the
/// precedence they form in `should_enable_prompt_suggestion` has one owner.
pub fn is_env_truthy(v: Option<&str>) -> bool {
    env_truthy(v)
}

fn env_truthy(v: Option<&str>) -> bool {
    match v {
        None => false,
        Some(s) => {
            if s.is_empty() {
                return false;
            }
            matches!(s.to_lowercase().trim(), "1" | "true" | "yes" | "on")
        }
    }
}

/// `shouldEnablePromptSuggestion()`. Returns the `(enabled, source)` pair the
/// caller emits as `tengu_prompt_suggestion_init`.
pub fn should_enable_prompt_suggestion(
    inputs: &PromptSuggestionEnableInputs,
) -> (bool, SuggestionEnableSource) {
    let env_override = inputs.env_override.as_deref();
    if env_defined_falsy(env_override) {
        return (false, SuggestionEnableSource::Env);
    }
    if env_truthy(env_override) {
        return (true, SuggestionEnableSource::Env);
    }

    // Keep default in sync with Config.tsx (settings toggle visibility)
    if !inputs.growthbook_chomp_inflection {
        return (false, SuggestionEnableSource::Growthbook);
    }

    // Disable in non-interactive mode (print mode, piped input, SDK)
    if inputs.is_non_interactive_session {
        return (false, SuggestionEnableSource::NonInteractive);
    }

    // Disable for swarm teammates (only leader should show suggestions)
    if inputs.is_swarm_teammate {
        return (false, SuggestionEnableSource::SwarmTeammate);
    }

    let enabled = inputs.setting_prompt_suggestion_enabled != Some(false);
    (enabled, SuggestionEnableSource::Setting)
}

/// The AppState slice `getSuggestionSuppressReason` reads.
pub struct SuggestionSuppressState<'a> {
    pub prompt_suggestion_enabled: bool,
    pub pending_worker_request: bool,
    pub pending_sandbox_request: bool,
    pub elicitation_queue_len: usize,
    /// `appState.toolPermissionContext.mode` (e.g. `"plan"`).
    pub permission_mode: &'a str,
    /// `process.env.USER_TYPE`.
    pub user_type: Option<&'a str>,
    /// `currentLimits.status` (`"allowed" | "allowed_warning" | "rejected"`).
    pub limits_status: &'a str,
}

/// `getSuggestionSuppressReason(appState)` -> the reason or `None` (allowed).
pub fn get_suggestion_suppress_reason(s: &SuggestionSuppressState<'_>) -> Option<&'static str> {
    if !s.prompt_suggestion_enabled {
        return Some("disabled");
    }
    if s.pending_worker_request || s.pending_sandbox_request {
        return Some("pending_permission");
    }
    if s.elicitation_queue_len > 0 {
        return Some("elicitation_active");
    }
    if s.permission_mode == "plan" {
        return Some("plan_mode");
    }
    if s.user_type == Some("external") && s.limits_status != "allowed" {
        return Some("rate_limit");
    }
    None
}

/// `MAX_PARENT_UNCACHED_TOKENS`.
pub const MAX_PARENT_UNCACHED_TOKENS: u64 = 10_000;

/// The usage slice `getParentCacheSuppressReason` reads from the last
/// assistant message (`message.usage`).
pub struct ParentUsageInput {
    /// False when the transcript has no last assistant message at all.
    pub has_last_assistant_message: bool,
    pub input_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
}

/// `getParentCacheSuppressReason(lastAssistantMessage)`.
pub fn get_parent_cache_suppress_reason(u: &ParentUsageInput) -> Option<&'static str> {
    if !u.has_last_assistant_message {
        return None;
    }
    let input_tokens = u.input_tokens.unwrap_or(0);
    let cache_write_tokens = u.cache_creation_input_tokens.unwrap_or(0);
    // The fork re-processes the parent's output (never cached) plus its own prompt.
    let output_tokens = u.output_tokens.unwrap_or(0);

    if input_tokens + cache_write_tokens + output_tokens > MAX_PARENT_UNCACHED_TOKENS {
        Some("cache_cold")
    } else {
        None
    }
}

/// First failing filter of `shouldFilterSuggestion`, or `None` (keep). The
/// returned string is the exact `reason` legacy logs via
/// `logSuggestionSuppressed`.
pub fn suggestion_filter_reason(suggestion: Option<&str>) -> Option<&'static str> {
    let suggestion = match suggestion {
        Some(s) if !s.is_empty() => s,
        _ => return Some("empty"),
    };

    let lower = suggestion.to_lowercase();
    let word_count = js_ws_split_count(js_trim(suggestion));

    // Filters in legacy order; the first that matches wins.
    if lower == "done" {
        return Some("done");
    }

    // meta_text
    if lower == "nothing found"
        || lower == "nothing found."
        || lower.starts_with("nothing to suggest")
        || lower.starts_with("no suggestion")
        // Model spells out the prompt's "stay silent" instruction
        || js_regex_meta_silence(&lower)
        // Model outputs bare "silence" wrapped in punctuation/whitespace
        || js_regex_bare_silence(&lower)
    {
        return Some("meta_text");
    }

    // meta_wrapped -- model wraps meta-reasoning in parens/brackets:
    // (silence -- ...), [no suggestion]
    if js_regex_wrapped(suggestion) {
        return Some("meta_wrapped");
    }

    if lower.starts_with("api error:")
        || lower.starts_with("prompt is too long")
        || lower.starts_with("request timed out")
        || lower.starts_with("invalid api key")
        || lower.starts_with("image was too large")
    {
        return Some("error_message");
    }

    if js_regex_prefixed_label(suggestion) {
        return Some("prefixed_label");
    }

    if word_count < 2 {
        // Allow slash commands -- these are valid user commands
        if !suggestion.starts_with('/') {
            // Allow common single-word inputs that are valid user commands
            // (`ALLOWED_SINGLE_WORDS` in promptSuggestion.ts: 8 affirmatives,
            // 8 actions, 1 negation).
            const ALLOWED_SINGLE_WORDS: [&str; 17] = [
                // Affirmatives
                "yes", "yeah", "yep", "yea", "yup", "sure", "ok", "okay", // Actions
                "push", "commit", "deploy", "stop", "continue", "check", "exit", "quit",
                // Negation
                "no",
            ];
            let allowed = ALLOWED_SINGLE_WORDS.contains(&lower.as_str());
            if !allowed {
                return Some("too_few_words");
            }
        }
    }

    if word_count > 12 {
        return Some("too_many_words");
    }

    if js_utf16_len(suggestion) >= 100 {
        return Some("too_long");
    }

    if js_regex_multiple_sentences(suggestion) {
        return Some("multiple_sentences");
    }

    if suggestion.contains('\n') || suggestion.contains('*') {
        return Some("has_formatting");
    }

    // evaluative
    if js_regex_evaluative(&lower) {
        return Some("evaluative");
    }

    // claude_voice
    if js_regex_claude_voice(suggestion) {
        return Some("claude_voice");
    }

    None
}

/// `shouldFilterSuggestion(suggestion, ...)` -- the bool the legacy caller
/// uses (it logs the reason internally; we return it separately).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn should_filter_suggestion(suggestion: Option<&str>) -> bool {
    suggestion_filter_reason(suggestion).is_some()
}

/// `/\bsilence is\b|\bstay(s|ing)? silent\b/` with JS semantics: `\b` is
/// ASCII-word-based (no `/u`), so a Unicode letter next to `silence` is a
/// non-word character to JS but a word character to Rust's default regex.
fn js_regex_meta_silence(lower: &str) -> bool {
    let chars: Vec<char> = lower.chars().collect();
    let wordish = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let boundary_at = |i: isize| -> bool {
        let prev = if i - 1 >= 0 {
            chars.get((i - 1) as usize).copied()
        } else {
            None
        };
        let next = chars.get(i as usize).copied();
        prev.map(wordish).unwrap_or(false) != next.map(wordish).unwrap_or(false)
    };
    // `\bsilence is\b|\bstay(s|ing)? silent\b`, expanded.
    for needle in [
        "silence is",
        "stay silent",
        "stays silent",
        "staying silent",
    ] {
        for (start, _) in lower.match_indices(needle) {
            let start_char = lower[..start].chars().count() as isize;
            let end_char = start_char + needle.chars().count() as isize;
            if boundary_at(start_char) && boundary_at(end_char) {
                return true;
            }
        }
    }
    false
}

/// `/^\W*silence\W*$/` with JS semantics: `\W` is `[^A-Za-z0-9_]` (ASCII), so
/// `«silence»` and whitespace-wrapped silence match while a word-character
/// wrapper (`xsilence`) does not.
fn js_regex_bare_silence(lower: &str) -> bool {
    let chars: Vec<char> = lower.chars().collect();
    let non_word = |c: char| !(c.is_ascii_alphanumeric() || c == '_');
    let mut start = 0usize;
    while start < chars.len() && non_word(chars[start]) {
        start += 1;
    }
    let mut end = chars.len();
    while end > start && non_word(chars[end - 1]) {
        end -= 1;
    }
    let inner: String = chars[start..end].iter().collect();
    inner == "silence"
}

/// `/^\(.*\)$|^\[.*\]$/` -- `.` does not match line terminators and `$` is a
/// true end-of-input anchor in both JS (no `/m`) and the Rust regex crate.
fn js_regex_wrapped(suggestion: &str) -> bool {
    let chars: Vec<char> = suggestion.chars().collect();
    if chars.len() >= 2 {
        let first = chars[0];
        let last = chars[chars.len() - 1];
        if first == '(' && last == ')' {
            return !chars[1..chars.len() - 1]
                .iter()
                .any(|&c| matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}'));
        }
        if first == '[' && last == ']' {
            return !chars[1..chars.len() - 1]
                .iter()
                .any(|&c| matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}'));
        }
        return false;
    }
    false
}

/// `/^\w+:\s/` -- ASCII `\w`, JS `\s`.
fn js_regex_prefixed_label(suggestion: &str) -> bool {
    let mut chars = suggestion.chars().peekable();
    let mut word_len = 0usize;
    while let Some(&c) = chars.peek() {
        if c.is_ascii_alphanumeric() || c == '_' {
            chars.next();
            word_len += 1;
        } else {
            break;
        }
    }
    if word_len == 0 {
        return false;
    }
    if chars.next() != Some(':') {
        return false;
    }
    chars.peek().copied().is_some_and(is_js_whitespace)
}

/// `/[.!?]\s+[A-Z]/` -- JS `\s`.
fn js_regex_multiple_sentences(suggestion: &str) -> bool {
    let chars: Vec<char> = suggestion.chars().collect();
    for i in 0..chars.len() {
        if matches!(chars[i], '.' | '!' | '?') {
            let mut j = i + 1;
            if j >= chars.len() || !is_js_whitespace(chars[j]) {
                continue;
            }
            while j < chars.len() && is_js_whitespace(chars[j]) {
                j += 1;
            }
            if j < chars.len() && chars[j].is_ascii_uppercase() {
                return true;
            }
        }
    }
    false
}

/// `/thanks|thank you|looks good|sounds good|that works|that worked|that's
/// all|nice|great|perfect|makes sense|awesome|excellent/` on the lowercased
/// suggestion.
fn js_regex_evaluative(lower: &str) -> bool {
    const NEEDLES: [&str; 13] = [
        "thanks",
        "thank you",
        "looks good",
        "sounds good",
        "that works",
        "that worked",
        "that's all",
        "nice",
        "great",
        "perfect",
        "makes sense",
        "awesome",
        "excellent",
    ];
    NEEDLES.iter().any(|n| lower.contains(n))
}

/// `/^(let me|i'll|i've|i'm|i can|i would|i think|i notice|here's|here is|
/// here are|that's|this is|this will|you can|you should|you could|sure,|
/// of course|certainly)/i` on the original suggestion.
fn js_regex_claude_voice(suggestion: &str) -> bool {
    const PREFIXES: [&str; 20] = [
        "let me",
        "i'll",
        "i've",
        "i'm",
        "i can",
        "i would",
        "i think",
        "i notice",
        "here's",
        "here is",
        "here are",
        "that's",
        "this is",
        "this will",
        "you can",
        "you should",
        "you could",
        "sure,",
        "of course",
        "certainly",
    ];
    let lowered = suggestion.to_lowercase();
    PREFIXES.iter().any(|p| lowered.starts_with(p))
}

/// The computed payload of `logSuggestionOutcome`.
#[derive(Debug, Clone, PartialEq)]
pub struct SuggestionOutcomePayload {
    pub outcome: &'static str,
    pub was_accepted: bool,
    pub similarity: f64,
    pub time_ms: i64,
    pub time_to_accept_ms: Option<i64>,
    pub time_to_ignore_ms: Option<i64>,
}

/// `logSuggestionOutcome`'s computed fields. `emitted_at_ms` / `now_ms` are
/// `Date.now()` values (legacy calls `Date.now()` internally).
pub fn log_suggestion_outcome(
    suggestion: &str,
    user_input: &str,
    emitted_at_ms: i64,
    now_ms: i64,
) -> SuggestionOutcomePayload {
    let suggestion_len = js_utf16_len(suggestion) as f64;
    let user_input_len = js_utf16_len(user_input) as f64;
    // `Math.round((userInput.length / (suggestion.length || 1)) * 100) / 100`
    let denominator = if suggestion_len == 0.0 {
        1.0
    } else {
        suggestion_len
    };
    let similarity = ((user_input_len / denominator) * 100.0).round() / 100.0;
    let was_accepted = user_input == suggestion;
    let time_ms = (now_ms - emitted_at_ms).max(0);

    SuggestionOutcomePayload {
        outcome: if was_accepted { "accepted" } else { "ignored" },
        was_accepted,
        similarity,
        time_ms,
        time_to_accept_ms: if was_accepted { Some(time_ms) } else { None },
        time_to_ignore_ms: if !was_accepted { Some(time_ms) } else { None },
    }
}

// ============================================================================
// utils/format.ts -- the two formatters the speculation feedback uses
// ============================================================================

/// `formatDuration(ms)` (no options at the legacy call site). The `0` and
/// `<1` special cases and the 60/60/24 rounding carry-over are all kept.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn js_format_duration(ms: f64) -> String {
    if ms < 60_000.0 {
        // Special case for 0
        if ms == 0.0 {
            return "0s".to_string();
        }
        // For durations < 1s, show 1 decimal place (e.g., 0.5s)
        if ms < 1.0 {
            let s = js_to_fixed(ms / 1000.0, 1);
            return format!("{s}s");
        }
        let s = (ms / 1000.0).floor();
        return format!("{}s", s as i64);
    }

    let mut days = (ms / 86_400_000.0).floor() as i64;
    let mut hours = ((ms % 86_400_000.0) / 3_600_000.0).floor() as i64;
    let mut minutes = ((ms % 3_600_000.0) / 60_000.0).floor() as i64;
    let mut seconds = ((ms % 60_000.0) / 1000.0).round() as i64;

    // Handle rounding carry-over (e.g., 59.5s rounds to 60s)
    if seconds == 60 {
        seconds = 0;
        minutes += 1;
    }
    if minutes == 60 {
        minutes = 0;
        hours += 1;
    }
    if hours == 24 {
        hours = 0;
        days += 1;
    }

    if days > 0 {
        return format!("{days}d {hours}h {minutes}m");
    }
    if hours > 0 {
        return format!("{hours}h {minutes}m {seconds}s");
    }
    if minutes > 0 {
        return format!("{minutes}m {seconds}s");
    }
    format!("{seconds}s")
}

/// JS `Number.prototype.toFixed(digits)` for the reachable non-negative range
/// (round half away from zero on the scaled value -- equal to the spec's
/// "pick the larger n" for positives).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn js_to_fixed(x: f64, digits: u32) -> String {
    let scale = 10f64.powi(digits as i32);
    let scaled = (x * scale).round();
    let neg = scaled < 0.0 || (scaled == 0.0 && x.is_sign_negative());
    let abs_scaled = scaled.abs() as u64;
    let int_part = abs_scaled / 10u64.pow(digits);
    let frac_part = abs_scaled % 10u64.pow(digits);
    let mut s = int_part.to_string();
    if digits > 0 {
        s.push('.');
        s.push_str(&format!("{:0width$}", frac_part, width = digits as usize));
    }
    if neg {
        s.insert(0, '-');
    }
    s
}

/// `formatNumber(n)` -- `Intl.NumberFormat('en-US', {notation:'compact',
/// maximumFractionDigits: 1, minimumFractionDigits: <n >= 1000 ? 1 : 0>})`,
/// then `.toLowerCase()`. Pinned against real V8 by the probe grid.
pub fn js_format_number(n: f64) -> String {
    if n.is_nan() {
        return "nan".to_string();
    }
    if n == f64::INFINITY {
        return "∞".to_string();
    }
    if n == f64::NEG_INFINITY {
        return "-∞".to_string();
    }

    // Only use minimumFractionDigits for numbers that will be shown in
    // compact notation (legacy: `number >= 1000`, signed).
    let min_frac: u32 = if n >= 1000.0 { 1 } else { 0 };

    let abs = n.abs();
    // The plain branch is left when the value ROUNDS up to 1000 at the display
    // precision -- Intl then emits the compact form (999.95 -> "1K").
    let rounded_plain = (n * 10.0).round() / 10.0;
    if abs < 1000.0 && rounded_plain.abs() < 1000.0 {
        return format_scaled_compact(n, min_frac, false);
    }

    let mut unit = 1e12f64;
    let mut suffix = "T";
    if abs < 1e12 {
        unit = 1e9;
        suffix = "B";
    }
    if abs < 1e9 {
        unit = 1e6;
        suffix = "M";
    }
    if abs < 1e6 {
        unit = 1e3;
        suffix = "K";
    }
    let mantissa = n / unit;
    let rounded = (mantissa * 10.0).round() / 10.0;
    // ICU promotes a mantissa that rounds up to 1000 to the next unit
    // (999,999 -> "1M"), except beyond the largest unit.
    if rounded.abs() >= 1000.0 && unit < 1e12 {
        let (next_unit, next_suffix) = match suffix {
            "K" => (1e6, "M"),
            "M" => (1e9, "B"),
            _ => (1e12, "T"),
        };
        let next_mantissa = n / next_unit;
        let next_rounded = (next_mantissa * 10.0).round() / 10.0;
        return format!(
            "{}{}",
            format_scaled_compact(next_rounded, min_frac, true),
            next_suffix
        )
        .to_lowercase();
    }

    format!(
        "{}{}",
        format_scaled_compact(n / unit, min_frac, true),
        suffix
    )
    .to_lowercase()
}

/// Formats a value already scaled to the display unit with
/// maximumFractionDigits 1 (and `min_frac` minimum). Compact notation uses
/// CLDR `minimumGroupingDigits=2`: separators appear only once the integer
/// part reaches 10000 (1e15 -> "1000.0t", 1e16 -> "10,000.0t").
fn format_scaled_compact(x: f64, min_frac: u32, grouped: bool) -> String {
    let neg = x < 0.0 || (x == 0.0 && x.is_sign_negative());
    let scaled = (x.abs() * 10.0).round() as u64;
    let int_part = scaled / 10;
    let frac = scaled % 10;
    let mut s = if grouped && int_part >= 10000 {
        group_thousands(int_part)
    } else {
        int_part.to_string()
    };
    if frac != 0 || min_frac >= 1 {
        s.push('.');
        s.push(char::from_digit(frac as u32, 10).unwrap());
    }
    if neg {
        s.insert(0, '-');
    }
    s
}

fn group_thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    let len = digits.len();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (len - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

// ============================================================================
// speculation.ts
// ============================================================================

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MAX_SPECULATION_TURNS: u32 = 20;
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MAX_SPECULATION_MESSAGES: usize = 100;

/// `INTERRUPT_MESSAGE` / `INTERRUPT_MESSAGE_FOR_TOOL_USE` from
/// `src/utils/messages.ts`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const INTERRUPT_MESSAGE: &str = "[Request interrupted by user]";
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const INTERRUPT_MESSAGE_FOR_TOOL_USE: &str = "[Request interrupted by user for tool use]";

/// `WRITE_TOOLS` (note: `MultiEdit` is deliberately absent -- legacy exact).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_write_tool(name: &str) -> bool {
    matches!(name, "Edit" | "Write" | "NotebookEdit")
}

/// `SAFE_READ_ONLY_TOOLS` (legacy exact: `Bash` and the notebook reader are
/// not in the set; they take the Bash / default-deny paths).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_safe_read_only_tool(name: &str) -> bool {
    matches!(
        name,
        "Read" | "Glob" | "Grep" | "ToolSearch" | "LSP" | "TaskGet" | "TaskList"
    )
}

/// `isSpeculationEnabled()` -- ANT-only, on by default.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_speculation_enabled(
    user_type: Option<&str>,
    config_speculation_enabled: Option<bool>,
) -> bool {
    user_type == Some("ant") && config_speculation_enabled.unwrap_or(true)
}

/// `CompletionBoundary` from `AppStateStore.ts`.
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum CompletionBoundary {
    Complete {
        completed_at_ms: i64,
        output_tokens: u64,
    },
    Bash {
        command: String,
        completed_at_ms: i64,
    },
    Edit {
        tool_name: String,
        file_path: String,
        completed_at_ms: i64,
    },
    DeniedTool {
        tool_name: String,
        detail: String,
        completed_at_ms: i64,
    },
}

/// `getBoundaryTool(boundary)`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_boundary_tool(boundary: Option<&CompletionBoundary>) -> Option<String> {
    match boundary {
        None => None,
        Some(CompletionBoundary::Bash { .. }) => Some("Bash".to_string()),
        Some(CompletionBoundary::Edit { tool_name, .. })
        | Some(CompletionBoundary::DeniedTool { tool_name, .. }) => Some(tool_name.clone()),
        Some(CompletionBoundary::Complete { .. }) => None,
    }
}

/// `getBoundaryDetail(boundary)`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_boundary_detail(boundary: Option<&CompletionBoundary>) -> Option<String> {
    match boundary {
        None => None,
        Some(CompletionBoundary::Bash { command, .. }) => {
            Some(js_slice_utf16(command, 0, Some(200)))
        }
        Some(CompletionBoundary::Edit { file_path, .. }) => Some(file_path.clone()),
        Some(CompletionBoundary::DeniedTool { detail, .. }) => Some(detail.clone()),
        Some(CompletionBoundary::Complete { .. }) => None,
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn content_array_of(msg: &Value) -> Option<&Vec<Value>> {
    msg.get("message")
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_array())
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn is_user_message_with_array_content(msg: &Value) -> bool {
    msg.get("type").and_then(Value::as_str) == Some("user") && content_array_of(msg).is_some()
}

/// `countToolsInMessages(messages)` -- successful (`!is_error`) tool_result
/// blocks inside user messages with array content.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn count_tools_in_messages(messages: &[Value]) -> usize {
    let mut n = 0usize;
    for msg in messages
        .iter()
        .filter(|m| is_user_message_with_array_content(m))
    {
        for block in content_array_of(msg).unwrap() {
            if !block.is_object() {
                continue;
            }
            if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                continue;
            }
            let is_error = block.get("is_error").map(js_truthy).unwrap_or(false);
            if !is_error {
                n += 1;
            }
        }
    }
    n
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn is_tool_result_block(block: &Value) -> bool {
    block.is_object()
        && block.get("type").and_then(Value::as_str) == Some("tool_result")
        && block.get("tool_use_id").and_then(Value::as_str).is_some()
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn is_successful_tool_result(block: &Value) -> bool {
    let is_error = block.get("is_error").map(js_truthy).unwrap_or(false);
    if is_error {
        return false;
    }
    if let Some(content) = block.get("content").and_then(Value::as_str) {
        if content.contains(INTERRUPT_MESSAGE_FOR_TOOL_USE) {
            return false;
        }
    }
    true
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn keep_block(block: &Value, successful_tool_ids: &BTreeSet<String>) -> bool {
    let block_type = block.get("type").and_then(Value::as_str);
    if block_type == Some("thinking") || block_type == Some("redacted_thinking") {
        return false;
    }
    if block_type == Some("tool_use") {
        let id = block.get("id").and_then(Value::as_str);
        if !id.map(|i| successful_tool_ids.contains(i)).unwrap_or(false) {
            return false;
        }
    }
    if block_type == Some("tool_result") {
        let id = block.get("tool_use_id").and_then(Value::as_str);
        if !id.map(|i| successful_tool_ids.contains(i)).unwrap_or(false) {
            return false;
        }
    }
    // Abort during speculation yields a standalone interrupt user message
    // (query.ts createUserInterruptionMessage). Strip it so it isn't surfaced
    // to the model as real user input.
    if block_type == Some("text") {
        let text = block.get("text").and_then(Value::as_str);
        if text == Some(INTERRUPT_MESSAGE) || text == Some(INTERRUPT_MESSAGE_FOR_TOOL_USE) {
            return false;
        }
    }
    true
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn block_has_non_whitespace_content(block: &Value) -> bool {
    if block.get("type").and_then(Value::as_str) != Some("text") {
        return true;
    }
    match block.get("text") {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) => !js_trim(s).is_empty(),
        // Schema guarantees a string; a non-string would throw in legacy.
        Some(_) => true,
    }
}

/// `prepareMessagesForInjection(messages)` -- the pure transform applied to
/// speculated messages before they are injected into the main conversation.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn prepare_messages_for_injection(messages: &[Value]) -> Vec<Value> {
    let mut successful_tool_ids: BTreeSet<String> = BTreeSet::new();
    for msg in messages
        .iter()
        .filter(|m| is_user_message_with_array_content(m))
    {
        for block in content_array_of(msg).unwrap() {
            if is_tool_result_block(block) && is_successful_tool_result(block) {
                successful_tool_ids.insert(
                    block
                        .get("tool_use_id")
                        .and_then(Value::as_str)
                        .unwrap()
                        .to_string(),
                );
            }
        }
    }

    let mut out: Vec<Value> = Vec::new();
    for msg in messages {
        let Some(content) = content_array_of(msg) else {
            out.push(msg.clone());
            continue;
        };
        let filtered: Vec<Value> = content
            .iter()
            .filter(|b| keep_block(b, &successful_tool_ids))
            .cloned()
            .collect();
        if filtered.len() == content.len() {
            out.push(msg.clone());
            continue;
        }
        if filtered.is_empty() {
            continue;
        }
        // Drop messages where all remaining blocks are whitespace-only text
        // (API rejects these with 400: "text content blocks must contain
        // non-whitespace text").
        if !filtered.iter().any(block_has_non_whitespace_content) {
            continue;
        }
        let mut msg_clone = msg.clone();
        if let Some(message) = msg_clone.get_mut("message").and_then(|m| m.as_object_mut()) {
            message.insert("content".to_string(), Value::Array(filtered));
        }
        out.push(msg_clone);
    }
    out
}

/// `SpeculationToolContext` -- the ambient values the legacy `canUseTool`
/// closure reads (AppState permission mode, cwd, overlay path, host platform)
/// plus the Bash read-only verdict the caller computes with
/// `checkReadOnlyConstraints({command}, commandHasAnyCd(command)).behavior ===
/// 'allow'` (only consulted for a non-empty command).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SpeculationToolContext<'a> {
    pub mode: &'a str,
    pub is_bypass_permissions_mode_available: bool,
    /// `getCwdState()`.
    pub cwd: &'a str,
    /// `join(getClaudeTempDir(), 'speculation', String(process.pid), id)`.
    pub overlay_path: &'a str,
    pub host_windows: bool,
    pub bash_read_only_allowed: bool,
}

/// What `canUseTool` did for one `(tool, input)` pair. `Allow` mirrors the
/// legacy `{behavior:'allow', updatedInput, decisionReason:{type:'other',
/// reason}}`; the `Deny*` variants carry the exact deny message and
/// `decisionReason.reason` (via [`SpeculationToolDecision::deny_message`] /
/// [`SpeculationToolDecision::decision_reason`]). The three boundary denies
/// (edit / bash / unknown tool) also abort the speculation and record a
/// boundary -- [`SpeculationToolDecision::boundary_stamp`] is `Some` exactly
/// for those (the caller stamps `completedAt`).
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum SpeculationToolDecision {
    Allow {
        updated_input: Value,
        reason: &'static str,
        /// `(from_main, to_overlay)` for the copy-on-write step: the legacy
        /// closure `await mkdir(dirname(overlayFile), {recursive:true})` then
        /// `await copyFile(join(cwd, rel), overlayFile)` (swallowing ENOENT
        /// for newly created files). Present only the first time a relative
        /// path is written.
        copy_main_to_overlay: Option<(String, String)>,
    },
    DenyEditBoundary {
        tool_name: String,
        /// `input.file_path ?? ''` -- a `Value` because the legacy type cast
        /// passes non-strings through.
        file_path: Value,
    },
    DenyWriteOutsideRoot,
    DenyBashBoundary {
        command: String,
    },
    DenyUnknownTool {
        tool_name: String,
        detail: String,
    },
}

/// The boundary recorded by a boundary deny (the caller adds `completedAt`).
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum SpeculationBoundaryStamp {
    Bash { command: String },
    Edit { tool_name: String, file_path: Value },
    DeniedTool { tool_name: String, detail: String },
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl SpeculationToolDecision {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn is_deny(&self) -> bool {
        !matches!(self, SpeculationToolDecision::Allow { .. })
    }

    /// The `decisionReason.reason` label legacy returns.
    pub fn decision_reason(&self) -> &'static str {
        match self {
            SpeculationToolDecision::Allow { reason, .. } => reason,
            SpeculationToolDecision::DenyEditBoundary { .. } => "speculation_edit_boundary",
            SpeculationToolDecision::DenyWriteOutsideRoot => "speculation_write_outside_root",
            SpeculationToolDecision::DenyBashBoundary { .. } => "speculation_bash_boundary",
            SpeculationToolDecision::DenyUnknownTool { .. } => "speculation_unknown_tool",
        }
    }

    /// The legacy `denySpeculation(message, ...)` message, `None` for allows.
    pub fn deny_message(&self) -> Option<String> {
        match self {
            SpeculationToolDecision::Allow { .. } => None,
            SpeculationToolDecision::DenyEditBoundary { .. } => {
                Some("Speculation paused: file edit requires permission".to_string())
            }
            SpeculationToolDecision::DenyWriteOutsideRoot => {
                Some("Write outside cwd not allowed during speculation".to_string())
            }
            SpeculationToolDecision::DenyBashBoundary { .. } => {
                Some("Speculation paused: bash boundary".to_string())
            }
            SpeculationToolDecision::DenyUnknownTool { tool_name, .. } => {
                Some(format!("Tool {tool_name} not allowed during speculation"))
            }
        }
    }

    /// `Some` exactly when the legacy closure records a boundary and aborts.
    pub fn boundary_stamp(&self) -> Option<SpeculationBoundaryStamp> {
        match self {
            SpeculationToolDecision::DenyEditBoundary {
                tool_name,
                file_path,
            } => Some(SpeculationBoundaryStamp::Edit {
                tool_name: tool_name.clone(),
                file_path: file_path.clone(),
            }),
            SpeculationToolDecision::DenyBashBoundary { command } => {
                Some(SpeculationBoundaryStamp::Bash {
                    command: command.clone(),
                })
            }
            SpeculationToolDecision::DenyUnknownTool { tool_name, detail } => {
                Some(SpeculationBoundaryStamp::DeniedTool {
                    tool_name: tool_name.clone(),
                    detail: detail.clone(),
                })
            }
            _ => None,
        }
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn with_key(input: &Value, key: &str, value: Value) -> Value {
    let mut obj = input.as_object().cloned().unwrap_or_default();
    obj.insert(key.to_string(), value);
    Value::Object(obj)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn deny_detail(input: &Value) -> String {
    for key in ["url", "file_path", "path", "command"] {
        if let Some(v) = input.get(key) {
            if js_truthy(v) {
                return js_slice_utf16(&js_string_of(v), 0, Some(200));
            }
        }
    }
    String::new()
}

/// The whole `canUseTool` decision tree of `startSpeculation`. Mutates
/// `written_paths` exactly like `writtenPathsRef.current` (insert-before-copy,
/// per relative path, once).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn decide_speculation_tool(
    ctx: &SpeculationToolContext<'_>,
    tool_name: &str,
    input: &Value,
    written_paths: &mut BTreeSet<String>,
) -> SpeculationToolDecision {
    let is_write = is_write_tool(tool_name);
    let is_safe_read_only = is_safe_read_only_tool(tool_name);

    // Check permission mode BEFORE allowing file edits
    if is_write {
        let can_auto_accept_edits = ctx.mode == "acceptEdits"
            || ctx.mode == "bypassPermissions"
            || (ctx.mode == "plan" && ctx.is_bypass_permissions_mode_available);
        if !can_auto_accept_edits {
            let file_path = match input.get("file_path") {
                None | Some(Value::Null) => Value::String(String::new()),
                Some(v) => v.clone(),
            };
            return SpeculationToolDecision::DenyEditBoundary {
                tool_name: tool_name.to_string(),
                file_path,
            };
        }
    }

    // File path rewriting for overlay isolation
    if is_write || is_safe_read_only {
        let path_key = if input.get("notebook_path").is_some() {
            "notebook_path"
        } else if input.get("path").is_some() {
            "path"
        } else {
            "file_path"
        };
        let file_path = input.get(path_key).and_then(Value::as_str);
        let file_path = file_path.filter(|s| !s.is_empty());
        if let Some(file_path) = file_path {
            let rel = host_relative(ctx.cwd, file_path, ctx.cwd, ctx.host_windows);
            if host_is_absolute(&rel, ctx.host_windows) || rel.starts_with("..") {
                if is_write {
                    return SpeculationToolDecision::DenyWriteOutsideRoot;
                }
                return SpeculationToolDecision::Allow {
                    updated_input: input.clone(),
                    reason: "speculation_read_outside_root",
                    copy_main_to_overlay: None,
                };
            }

            if is_write {
                // Copy-on-write: copy original to overlay if not yet there
                let newly_written = !written_paths.contains(&rel);
                if newly_written {
                    written_paths.insert(rel.clone());
                }
                let overlay_file = host_join(&[ctx.overlay_path, &rel], ctx.host_windows);
                let copy = if newly_written {
                    Some((
                        host_join(&[ctx.cwd, &rel], ctx.host_windows),
                        overlay_file.clone(),
                    ))
                } else {
                    None
                };
                return SpeculationToolDecision::Allow {
                    updated_input: with_key(input, path_key, Value::String(overlay_file)),
                    reason: "speculation_file_access",
                    copy_main_to_overlay: copy,
                };
            }
            // Read: redirect to overlay if file was previously written
            if written_paths.contains(&rel) {
                let overlay_file = host_join(&[ctx.overlay_path, &rel], ctx.host_windows);
                return SpeculationToolDecision::Allow {
                    updated_input: with_key(input, path_key, Value::String(overlay_file)),
                    reason: "speculation_file_access",
                    copy_main_to_overlay: None,
                };
            }
            // Otherwise read from main (no rewrite)
            return SpeculationToolDecision::Allow {
                updated_input: input.clone(),
                reason: "speculation_file_access",
                copy_main_to_overlay: None,
            };
        }
        // Read tools without explicit path (e.g. Glob/Grep defaulting to CWD)
        // are safe
        if is_safe_read_only {
            return SpeculationToolDecision::Allow {
                updated_input: input.clone(),
                reason: "speculation_read_default_cwd",
                copy_main_to_overlay: None,
            };
        }
        // Write tools with undefined path -> fall through to default deny
    }

    // Stop at non-read-only bash commands
    if tool_name == "Bash" {
        let command = input
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if command.is_empty() || !ctx.bash_read_only_allowed {
            return SpeculationToolDecision::DenyBashBoundary { command };
        }
        return SpeculationToolDecision::Allow {
            updated_input: input.clone(),
            reason: "speculation_readonly_bash",
            copy_main_to_overlay: None,
        };
    }

    // Deny all other tools by default
    SpeculationToolDecision::DenyUnknownTool {
        tool_name: tool_name.to_string(),
        detail: deny_detail(input),
    }
}

/// `createSpeculationFeedbackMessage(messages, boundary, timeSavedMs,
/// sessionTotalMs)` -- the ANT-ONLY system text (`createSystemMessage` is the
/// caller's job).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn create_speculation_feedback_message(
    messages: &[Value],
    boundary: Option<&CompletionBoundary>,
    time_saved_ms: f64,
    session_total_ms: f64,
    user_type: Option<&str>,
) -> Option<String> {
    if user_type != Some("ant") {
        return None;
    }
    if messages.is_empty() || time_saved_ms == 0.0 {
        return None;
    }

    let tool_uses = count_tools_in_messages(messages);
    let tokens = match boundary {
        Some(CompletionBoundary::Complete { output_tokens, .. }) => Some(*output_tokens as f64),
        _ => None,
    };

    let mut parts: Vec<String> = Vec::new();
    if tool_uses > 0 {
        parts.push(format!(
            "Speculated {tool_uses} tool {}",
            if tool_uses == 1 { "use" } else { "uses" }
        ));
    } else {
        let turns = messages.len();
        parts.push(format!(
            "Speculated {turns} {}",
            if turns == 1 { "turn" } else { "turns" }
        ));
    }

    if let Some(tokens) = tokens {
        parts.push(format!("{} tokens", js_format_number(tokens)));
    }

    let saved_text = format!("+{} saved", js_format_duration(time_saved_ms));
    let session_suffix = if session_total_ms != time_saved_ms {
        format!(" ({} this session)", js_format_duration(session_total_ms))
    } else {
        String::new()
    };

    Some(format!(
        "[ANT-ONLY] {} · {}{}",
        parts.join(" · "),
        saved_text,
        session_suffix
    ))
}

/// `getOverlayPath(id)` -- `join(getClaudeTempDir(), 'speculation',
/// String(process.pid), id)`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_overlay_path(claude_temp_dir: &str, pid: u32, id: &str, host_windows: bool) -> String {
    host_join(
        &[claude_temp_dir, "speculation", &pid.to_string(), id],
        host_windows,
    )
}

/// `handleSpeculationAccept`'s trailing-assistant drop for incomplete
/// speculations: `slice(0, findLastIndex(m => m.type !== 'assistant') + 1)`
/// -- no non-assistant message means an empty result.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn truncate_to_last_non_assistant(messages: &[Value]) -> Vec<Value> {
    let last_non_assistant = messages
        .iter()
        .rposition(|m| m.get("type").and_then(Value::as_str) != Some("assistant"));
    match last_non_assistant {
        Some(i) => messages[..=i].to_vec(),
        None => Vec::new(),
    }
}

/// The `setAppState` no-op predicate in `handleSpeculationAccept`: legacy
/// returns `prev` unchanged only when both fields are exactly `null`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn prompt_suggestion_reset_needed(text_is_null: bool, prompt_id_is_null: bool) -> bool {
    !(text_is_null && prompt_id_is_null)
}

// ============================================================================
// tryGenerateSuggestion / executePromptSuggestion -- the composed guard chain
// ============================================================================
//
// `promptSuggestion.ts:125-237`. Legacy's chain interleaves four things; the
// first three are pure and live here, the fourth is the one network call:
//
//   1. transcript guards   (abort flag, assistant-turn count, last message's
//                           `isApiErrorMessage`, parent cache size)
//   2. app-state guards    ([`get_suggestion_suppress_reason`])
//   3. `generateSuggestion` -- `runForkedAgent` with the SUGGESTION_PROMPT
//      user message, then the first text block of the reply, then
//      [`should_filter_suggestion`]
//   4. side effects        (`setAppState(promptSuggestion)`, `startSpeculation`)
//
// [`plan_suggestion_generation`] does 1+2 and hands the caller the exact fork
// request; [`finish_suggestion_generation`] does the post-response half of 3.
// A caller therefore cannot skip a guard: the request bytes only exist if the
// guards passed, and the suggestion only exists if the filter passed.
//
// `source` is legacy's `'cli' | 'sdk'` tag, kept because it is part of every
// suppression log payload.

/// `source?: 'cli' | 'sdk'` on legacy's helpers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SuggestionSource {
    Cli,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Sdk,
}

impl SuggestionSource {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> &'static str {
        match self {
            SuggestionSource::Cli => "cli",
            SuggestionSource::Sdk => "sdk",
        }
    }
}

/// Why generation was refused before any model call. Each string is the exact
/// `reason` legacy passes to `logSuggestionSuppressed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SuggestionGuard {
    /// `abortController.signal.aborted` on entry.
    Aborted,
    /// Fewer than two assistant messages: "early_conversation".
    EarlyConversation,
    /// The last assistant message is an API error message.
    LastResponseError,
    /// [`get_parent_cache_suppress_reason`] said "cache_cold".
    CacheCold,
    /// [`get_suggestion_suppress_reason`]'s reason, verbatim.
    Suppressed(&'static str),
}

/// The fork legacy runs when the guards pass: `runForkedAgent` with
/// `promptMessages: [createUserMessage({ content: SUGGESTION_PROMPTS[promptId] })]`,
/// `querySource`/`forkLabel` `'prompt_suggestion'`, `skipTranscript`,
/// `skipCacheWrite`, and a `canUseTool` that denies every tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SuggestionForkRequest {
    pub prompt: String,
    pub prompt_id: PromptVariant,
    pub query_source: &'static str,
    pub fork_label: &'static str,
    /// Legacy: "Deny tools via callback, NOT by passing tools:[] - that busts
    /// cache (0% hit)". The message and decision reason are verbatim.
    pub deny_message: &'static str,
    pub deny_reason: &'static str,
    pub skip_transcript: bool,
    pub skip_cache_write: bool,
}

/// What one guard pass produced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SuggestionPlan {
    /// Guards refused; the caller logs `reason` as a suppression.
    Suppressed(SuggestionGuard),
    /// Guards passed; the caller runs `request` and returns the reply
    /// messages to [`finish_suggestion_generation`].
    Generate(SuggestionForkRequest),
}

/// Transcript + state the guards read. Legacy pulls these out of
/// `context.messages`, `getAppState()` and `lastAssistantMessage`; the caller
/// supplies them because every one of those lives in a peer-owned module.
pub struct SuggestionGuardInputs<'a> {
    /// `abortController.signal.aborted` at the moment the hook runs.
    pub aborted: bool,
    /// The transcript, as the wire-shaped `Message[]` objects the rest of this
    /// module already reads (`type`, `message.content`, `message.usage`).
    pub messages: &'a [Value],
    /// `appState.promptSuggestionEnabled` and the rest of the suppress state.
    pub suppress: &'a SuggestionSuppressState<'a>,
    /// `'cli'` for the TUI/stop-hook path, `'sdk'` for the push path.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub source: SuggestionSource,
}

/// Number of `type === 'assistant'` messages -- legacy's
/// `count(messages, m => m.type === 'assistant')`.
pub fn count_assistant_messages(messages: &[Value]) -> usize {
    messages
        .iter()
        .filter(|m| m.get("type").and_then(Value::as_str) == Some("assistant"))
        .count()
}

/// `getLastAssistantMessage(messages)` -- `messages.findLast(m => m.type ===
/// 'assistant')`.
pub fn last_assistant_message(messages: &[Value]) -> Option<&Value> {
    messages
        .iter()
        .rev()
        .find(|m| m.get("type").and_then(Value::as_str) == Some("assistant"))
}

/// `lastAssistantMessage?.isApiErrorMessage` -- the flag is set only on
/// assistant messages, so reading it off the last assistant message matches.
pub fn is_api_error_message(message: &Value) -> bool {
    message
        .get("isApiErrorMessage")
        .map(js_truthy)
        .unwrap_or(false)
}

/// The `(enabled, source)` decision for `tengu_prompt_suggestion_init`, read
/// straight from the process environment plus the two flags legacy looks at.
/// Exposed so the startup call site (`main.tsx:3001` / `AppStateStore.ts:540`)
/// does not reimplement the precedence.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn enable_inputs_from_env(
    growthbook_chomp_inflection: bool,
    is_non_interactive_session: bool,
    is_swarm_teammate: bool,
    setting_prompt_suggestion_enabled: Option<bool>,
) -> PromptSuggestionEnableInputs {
    PromptSuggestionEnableInputs {
        env_override: std::env::var("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION").ok(),
        growthbook_chomp_inflection,
        is_non_interactive_session,
        is_swarm_teammate,
        setting_prompt_suggestion_enabled,
    }
}

/// The pure half of `tryGenerateSuggestion`: guards 1 and 2, in legacy order.
/// Returns the fork request the caller must run, or the suppression to log.
pub fn plan_suggestion_generation(inputs: &SuggestionGuardInputs<'_>) -> SuggestionPlan {
    if inputs.aborted {
        return SuggestionPlan::Suppressed(SuggestionGuard::Aborted);
    }
    if count_assistant_messages(inputs.messages) < 2 {
        return SuggestionPlan::Suppressed(SuggestionGuard::EarlyConversation);
    }
    let last_assistant = last_assistant_message(inputs.messages);
    if last_assistant.is_some_and(is_api_error_message) {
        return SuggestionPlan::Suppressed(SuggestionGuard::LastResponseError);
    }
    if let Some(message) = last_assistant {
        let usage = message.get("message").and_then(|m| m.get("usage"));
        let read = |key: &str| usage.and_then(|u| u.get(key)).and_then(Value::as_u64);
        let parent = ParentUsageInput {
            has_last_assistant_message: true,
            input_tokens: read("input_tokens"),
            cache_creation_input_tokens: read("cache_creation_input_tokens"),
            output_tokens: read("output_tokens"),
        };
        if get_parent_cache_suppress_reason(&parent) == Some("cache_cold") {
            return SuggestionPlan::Suppressed(SuggestionGuard::CacheCold);
        }
    }
    if let Some(reason) = get_suggestion_suppress_reason(inputs.suppress) {
        return SuggestionPlan::Suppressed(SuggestionGuard::Suppressed(reason));
    }

    let prompt_id = get_prompt_variant();
    SuggestionPlan::Generate(SuggestionForkRequest {
        prompt: suggestion_prompt(prompt_id).to_owned(),
        prompt_id,
        query_source: "prompt_suggestion",
        fork_label: "prompt_suggestion",
        deny_message: "No tools needed for suggestion",
        deny_reason: "suggestion only",
        skip_transcript: true,
        skip_cache_write: true,
    })
}

/// The second half of `generateSuggestion`: the first non-empty text block
/// across ALL reply messages (legacy's comment: "model may loop (try tool ->
/// denied -> text in next message)"), plus the requestId of the first
/// assistant message for the RL dataset join.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn extract_suggestion(messages: &[Value]) -> (Option<String>, Option<String>) {
    let generation_request_id = messages
        .iter()
        .find(|m| m.get("type").and_then(Value::as_str) == Some("assistant"))
        .and_then(|m| m.get("requestId").and_then(Value::as_str))
        .map(str::to_owned);
    for msg in messages {
        if msg.get("type").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(blocks) = content_array_of(msg) else {
            continue;
        };
        let Some(text) = blocks
            .iter()
            .find(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .and_then(|b| b.get("text").and_then(Value::as_str))
        else {
            continue;
        };
        let suggestion = js_trim(text).to_owned();
        if !suggestion.is_empty() {
            return (Some(suggestion), generation_request_id);
        }
    }
    (None, generation_request_id)
}

/// What a completed generation attempt yielded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SuggestionGeneration {
    /// Aborted while the fork was in flight (legacy checks the signal again
    /// after the await).
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    Aborted,
    /// No text block, or a text block every filter rejected. `reason` is
    /// "aborted" | "empty" | the filter name.
    Suppressed(&'static str),
    /// A suggestion to hand to the caller's app state / SDK stream.
    Ready {
        suggestion: String,
        prompt_id: PromptVariant,
        generation_request_id: Option<String>,
    },
}

/// Guards 3 and 4 of `tryGenerateSuggestion` given the fork's reply.
/// `aborted` is the signal state AFTER the await, matching legacy's second
/// check; `suggestion` is normally [`extract_suggestion`]'s first element.
pub fn finish_suggestion_generation(
    aborted_after_fork: bool,
    suggestion: Option<&str>,
    generation_request_id: Option<String>,
    prompt_id: PromptVariant,
) -> SuggestionGeneration {
    if aborted_after_fork {
        return SuggestionGeneration::Suppressed("aborted");
    }
    let Some(text) = suggestion else {
        return SuggestionGeneration::Suppressed("empty");
    };
    match suggestion_filter_reason(Some(text)) {
        Some(reason) => SuggestionGeneration::Suppressed(reason),
        None => SuggestionGeneration::Ready {
            suggestion: text.to_owned(),
            prompt_id,
            generation_request_id,
        },
    }
}

/// `executePromptSuggestion`'s first line: the hook returns unless
/// `context.querySource === 'repl_main_thread'`. Shared by both callers.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn suggestion_query_source_allows(query_source: &str) -> bool {
    query_source == "repl_main_thread"
}

/// `!isEnvDefinedFalsy(process.env.CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION)` --
/// the inline gate `stopHooks.ts:137` applies before it fires the hook at all.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn stop_hook_allows_suggestion(env_override: Option<&str>) -> bool {
    !env_defined_falsy(env_override)
}

/// `PromptInput.tsx:1135` -- a suggestion that was generated but never shown
/// (`shownAt === 0`) is discarded as `"timing"` and the app state is reset.
/// Returns true when the caller must clear the stored suggestion.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn suggestion_timing_discard(text_present: bool, shown_at: u64, is_null: bool) -> bool {
    text_present && !is_null && shown_at == 0
}

// ============================================================================
// Tests
// ============================================================================






























































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































 
