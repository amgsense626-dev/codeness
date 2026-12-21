//! Shell permission rule parsing, wildcard matching, and their shared regex cache.

use std::collections::{BTreeMap, HashMap};

/// `hasWildcards` from `utils/permissions/shellRuleMatching.ts:54-78`.
///
/// A pattern ending in `:*` is the legacy prefix syntax rather than a
/// wildcard, and `\*` is an escaped literal star (even backslash count).
pub fn has_wildcards(pattern: &str) -> bool {
    if pattern.ends_with(":*") {
        return false;
    }
    let bytes = pattern.as_bytes();
    for (index, byte) in bytes.iter().enumerate() {
        if *byte != b'*' {
            continue;
        }
        let mut backslashes = 0;
        let mut cursor = index;
        while cursor > 0 && bytes[cursor - 1] == b'\\' {
            backslashes += 1;
            cursor -= 1;
        }
        if backslashes % 2 == 0 {
            return true;
        }
    }
    false
}

/// `permissionRuleExtractPrefix` (`shellRuleMatching.ts:43-48`): the legacy
/// `prefix:*` syntax. The prefix must be non-empty (`^(.+):\*$`).
pub fn permission_rule_extract_prefix(rule: &str) -> Option<&str> {
    rule.strip_suffix(":*").filter(|prefix| !prefix.is_empty())
}

/// The parsed shape of a rule's content, from `parsePermissionRule`
/// (`shellRuleMatching.ts:159-184`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellPermissionRule<'a> {
    /// Exact command/path match.
    Exact(&'a str),
    /// Legacy `prefix:*` syntax: matches the prefix itself or `prefix …`.
    Prefix(&'a str),
    /// Wildcard pattern: an unescaped `*` anywhere but at `:*` end.
    Wildcard(&'a str),
}

/// `parsePermissionRule`: prefix syntax first, then wildcard, else exact.
pub fn parse_permission_rule(rule: &str) -> ShellPermissionRule<'_> {
    if let Some(prefix) = permission_rule_extract_prefix(rule) {
        return ShellPermissionRule::Prefix(prefix);
    }
    if has_wildcards(rule) {
        return ShellPermissionRule::Wildcard(rule);
    }
    ShellPermissionRule::Exact(rule)
}

/// How many compiled rule regexes to keep. Permission rules are evaluated on
/// every tool call; without a cache each evaluation paid a fresh
/// `regex::Regex::new`, which is the expensive part of both the wildcard and
/// the gitignore-path matchers. The bound keeps a hostile or generated settings
/// file from growing the cache without limit.
const REGEX_CACHE_CAPACITY: usize = 1024;

/// One cached compile, keyed by the exact pattern source (flags included).
/// `None` is a cached compile failure: a malformed rule must keep matching
/// nothing and should not be recompiled on every tool call either.
///
/// The hit path is a single `HashMap` lookup plus an age-stamp update: the old
/// `VecDeque` LRU used `iter().position(..)` on every hit, which made a cache
/// hit O(capacity) (up to 1024 string comparisons per rule evaluation).
/// `ages` maps the monotonic stamp to its key so eviction pops the true LRU
/// entry in O(log n).
struct CompiledRegexCache {
    entries: HashMap<String, (Option<std::sync::Arc<regex::Regex>>, u64)>,
    ages: BTreeMap<u64, String>,
    clock: u64,
}

impl CompiledRegexCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            ages: BTreeMap::new(),
            clock: 0,
        }
    }

    /// `Some(value)` means the key was present (with `value == None` for a
    /// cached failure); `None` means it must be compiled.
    fn get(&mut self, key: &str) -> Option<Option<std::sync::Arc<regex::Regex>>> {
        self.clock += 1;
        let stamp = self.clock;
        let (value, previous) = {
            let entry = self.entries.get_mut(key)?;
            let previous = entry.1;
            entry.1 = stamp;
            (entry.0.clone(), previous)
        };
        self.ages.remove(&previous);
        self.ages.insert(stamp, key.to_owned());
        Some(value)
    }

    fn put(&mut self, key: String, value: Option<std::sync::Arc<regex::Regex>>) {
        self.clock += 1;
        let stamp = self.clock;
        if let Some((_, previous)) = self.entries.insert(key.clone(), (value, stamp)) {
            self.ages.remove(&previous);
        }
        self.ages.insert(stamp, key);
        while self.entries.len() > REGEX_CACHE_CAPACITY {
            let Some((&oldest_stamp, _)) = self.ages.iter().next() else {
                break;
            };
            if let Some(oldest_key) = self.ages.remove(&oldest_stamp) {
                self.entries.remove(&oldest_key);
            }
        }
    }
}

#[cfg(test)]
mod compiled_regex_cache_tests {
    use super::{CompiledRegexCache, REGEX_CACHE_CAPACITY, compile_regex};

    #[test]
    fn cache_retains_compile_failures_and_evicts_the_least_recently_used_key() {
        let mut cache = CompiledRegexCache::new();
        let invalid = compile_regex("(");
        assert!(invalid.is_none());

        cache.put("invalid".to_owned(), invalid);
        assert!(matches!(cache.get("invalid"), Some(None)));
        assert!(matches!(cache.get("missing"), None));

        for index in 0..REGEX_CACHE_CAPACITY {
            cache.put(format!("pattern-{index}"), None);
        }

        assert!(matches!(cache.get("pattern-0"), Some(None)));
        cache.put("pattern-over-capacity".to_owned(), None);

        assert_eq!(cache.entries.len(), REGEX_CACHE_CAPACITY);
        assert_eq!(cache.ages.len(), REGEX_CACHE_CAPACITY);
        assert!(matches!(cache.get("pattern-0"), Some(None)));
        assert!(matches!(cache.get("pattern-1"), None));
    }
}

static REGEX_CACHE: std::sync::OnceLock<std::sync::Mutex<CompiledRegexCache>> =
    std::sync::OnceLock::new();

fn compile_regex(source: &str) -> Option<std::sync::Arc<regex::Regex>> {
    regex::Regex::new(source).ok().map(std::sync::Arc::new)
}

/// Return the compiled form of `source` from the bounded cache, compiling on a
/// cache miss and caching failures as non-matches. Concurrent misses for the
/// same source may compile independently before a value is stored. A poisoned
/// lock is recovered rather than propagated: a panic elsewhere must not turn
/// every later rule into a non-match.
pub(crate) fn cached_regex(source: &str) -> Option<std::sync::Arc<regex::Regex>> {
    let cache = REGEX_CACHE.get_or_init(|| std::sync::Mutex::new(CompiledRegexCache::new()));
    let mut guard = match cache.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    if let Some(cached) = guard.get(source) {
        return cached;
    }
    drop(guard);

    let compiled = compile_regex(source);
    let mut guard = match cache.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    guard.put(source.to_owned(), compiled.clone());
    compiled
}

/// `matchWildcardPattern` (`shellRuleMatching.ts:90-154`), reproduced with the
/// same transformation order so the accepted language is identical:
///
/// 1. trim the pattern; `\*` and `\\` become literal star/backslash,
/// 2. escape regex specials except `*`, which becomes `.*` (dotAll: a wildcard
///    may span newlines, so a heredoc body does not smuggle a second command),
/// 3. a pattern whose only wildcard is a trailing ` *` also matches the bare
///    prefix (`git *` matches `git`, but `a b  *` does not match `a b`),
/// 4. full-string match; `PowerShell` passes `case_insensitive = true`
///    (`powershellPermissions.ts:243`).
pub fn match_wildcard_pattern(pattern: &str, command: &str, case_insensitive: bool) -> bool {
    // Null-byte placeholders, same trick as the legacy module, so escaped
    // stars survive the `*` -> `.*` rewrite.
    const STAR: &str = "\u{0}ESCAPED_STAR\u{0}";
    const BACKSLASH: &str = "\u{0}ESCAPED_BACKSLASH\u{0}";

    // Keep placeholders out of the input so literal user text can never be
    // rewritten when escaped tokens are restored below.
    let mut star_placeholder = STAR.to_owned();
    while pattern.contains(&star_placeholder) {
        star_placeholder.push('#');
    }
    let mut backslash_placeholder = BACKSLASH.to_owned();
    while pattern.contains(&backslash_placeholder) {
        backslash_placeholder.push('#');
    }

    let mut processed = String::new();
    let mut chars = pattern.trim().chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.peek() {
                Some('*') => {
                    processed.push_str(&star_placeholder);
                    chars.next();
                    continue;
                }
                Some('\\') => {
                    processed.push_str(&backslash_placeholder);
                    chars.next();
                    continue;
                }
                _ => {}
            }
        }
        processed.push(ch);
    }

    let unescaped_stars = processed.matches('*').count();
    let mut escaped = String::new();
    for ch in processed.chars() {
        if ch == '*' {
            escaped.push_str(".*");
        } else if ".+?^${}()|[]\\".contains(ch) {
            escaped.push('\\');
            escaped.push(ch);
        } else {
            escaped.push(ch);
        }
    }
    let mut regex_pattern = escaped
        .replace(&star_placeholder, "\\*")
        .replace(&backslash_placeholder, "\\\\");
    if regex_pattern.ends_with(" .*") && unescaped_stars == 1 {
        regex_pattern.truncate(regex_pattern.len() - 3);
        regex_pattern.push_str("( .*)?");
    }

    let flags = if case_insensitive { "(?si)" } else { "(?s)" };
    let source = format!("{flags}^{regex_pattern}$");
    // The pattern is fully escaped, so a compile error is unreachable; a rule
    // that cannot compile must not match rather than grant. The cache makes the
    // normal sequential path reuse a compiled expression rather than compiling
    // once per tool call. Concurrent misses may compile independently.
    cached_regex(&source).is_some_and(|regex| regex.is_match(command))
}

#[cfg(test)]
mod parsing_tests {
    use super::{
        ShellPermissionRule, has_wildcards, match_wildcard_pattern, parse_permission_rule,
        permission_rule_extract_prefix,
    };

    #[test]
    fn wildcard_detection_tracks_backslash_parity_and_prefix_syntax() {
        for backslash_count in 0..=8 {
            let pattern = format!("{}*", "\\".repeat(backslash_count));
            assert_eq!(
                has_wildcards(&pattern),
                backslash_count % 2 == 0,
                "unexpected wildcard classification for {backslash_count} backslashes",
            );
        }

        assert!(!has_wildcards("git:*"));
        assert!(!has_wildcards(":*"));
        assert!(has_wildcards("git:*tail"));
    }

    #[test]
    fn prefix_extraction_requires_a_nonempty_suffix_prefix() {
        assert_eq!(permission_rule_extract_prefix("git:*"), Some("git"));
        assert_eq!(permission_rule_extract_prefix(":*"), None);
        assert_eq!(permission_rule_extract_prefix("git *"), None);
        assert_eq!(permission_rule_extract_prefix("git:*tail"), None);
    }

    #[test]
    fn parser_prefers_legacy_prefix_then_unescaped_wildcard_then_exact() {
        assert_eq!(
            parse_permission_rule("git:*"),
            ShellPermissionRule::Prefix("git")
        );
        assert_eq!(
            parse_permission_rule("git:*tail"),
            ShellPermissionRule::Wildcard("git:*tail")
        );
        assert_eq!(
            parse_permission_rule("git\\*"),
            ShellPermissionRule::Exact("git\\*")
        );
        assert_eq!(
            parse_permission_rule("git"),
            ShellPermissionRule::Exact("git")
        );
    }

    #[test]
    fn wildcard_matching_is_escaped_full_string_dotall_and_optional_prefix_space() {
        let cases = [
            ("foo*", "foobar", false, true),
            ("foo*", "xfoobar", false, false),
            ("foo*bar", "foo\nbar", false, true),
            (r"foo\*bar", "foo*bar", false, true),
            (r"foo\*bar", "fooxbar", false, false),
            (r"foo\\bar", "foo\\bar", false, true),
            ("file[1].txt", "file[1].txt", false, true),
            ("file[1].txt", "file1.txt", false, false),
            ("git *", "git", false, true),
            ("git *", "git status", false, true),
            ("git *", "gitstatus", false, false),
            ("a b  *", "a b", false, false),
            ("  Tool*  ", "tool-run", true, true),
            ("  Tool*  ", "tool-run", false, false),
        ];

        for (pattern, command, case_insensitive, expected) in cases {
            assert_eq!(
                match_wildcard_pattern(pattern, command, case_insensitive),
                expected,
                "pattern {pattern:?}, command {command:?}, case-insensitive {case_insensitive}",
            );
        }
    }

    #[test]
    fn escaped_literal_patterns_match_deterministic_generated_strings() {
        const ALPHABET: &[char] = &['a', 'Z', '7', '*', '\\', '.', '[', ']', '?', '$', 'é', '雪'];
        let mut state = 0x7A31_9D4B_u64;

        for case in 0..512 {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let length = (state as usize) % 17;
            let mut literal = String::with_capacity(length);
            for _ in 0..length {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                literal.push(ALPHABET[(state as usize) % ALPHABET.len()]);
            }

            let mut pattern = String::with_capacity(literal.len());
            for character in literal.chars() {
                if matches!(character, '*' | '\\') {
                    pattern.push('\\');
                }
                pattern.push(character);
            }

            assert!(!super::has_wildcards(&pattern), "case {case}: {pattern:?}");
            assert!(
                match_wildcard_pattern(&pattern, &literal, false),
                "escaped literal failed to match case {case}: pattern {pattern:?}, literal {literal:?}",
            );
            assert!(
                !match_wildcard_pattern(&pattern, &format!("prefix{literal}"), false),
                "pattern must be full-string anchored in case {case}: {pattern:?}",
            );
            assert!(
                !match_wildcard_pattern(&pattern, &format!("{literal}suffix"), false),
                "pattern must be full-string anchored in case {case}: {pattern:?}",
            );
        }
    }

    #[test]
    fn literal_text_matching_placeholder_names_is_not_rewritten() {
        let star_sentinel = "\0ESCAPED_STAR\0";
        let pattern = format!("a*{star_sentinel}");
        assert!(match_wildcard_pattern(
            &pattern,
            &format!("aX{star_sentinel}"),
            false,
        ));
        assert!(!match_wildcard_pattern(&pattern, "aX*", false));

        let backslash_sentinel = "\0ESCAPED_BACKSLASH\0";
        let pattern = format!("a*{backslash_sentinel}");
        assert!(match_wildcard_pattern(
            &pattern,
            &format!("aX{backslash_sentinel}"),
            false,
        ));
        assert!(!match_wildcard_pattern(&pattern, "aX\\", false));
    }
}
