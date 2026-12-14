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

static REGEX_CACHE: std::sync::OnceLock<std::sync::Mutex<CompiledRegexCache>> =
    std::sync::OnceLock::new();

fn compile_regex(source: &str) -> Option<std::sync::Arc<regex::Regex>> {
    regex::Regex::new(source).ok().map(std::sync::Arc::new)
}

/// Return the compiled form of `source`, compiling at most once per source (and
/// caching failures as non-matches). A poisoned lock is recovered rather than
/// propagated: a panic elsewhere must not turn every later rule into a
/// non-match.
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

    let mut processed = String::new();
    let mut chars = pattern.trim().chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.peek() {
                Some('*') => {
                    processed.push_str(STAR);
                    chars.next();
                    continue;
                }
                Some('\\') => {
                    processed.push_str(BACKSLASH);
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
    let mut regex_pattern = escaped.replace(STAR, "\\*").replace(BACKSLASH, "\\\\");
    if regex_pattern.ends_with(" .*") && unescaped_stars == 1 {
        regex_pattern.truncate(regex_pattern.len() - 3);
        regex_pattern.push_str("( .*)?");
    }

    let flags = if case_insensitive { "(?si)" } else { "(?s)" };
    let source = format!("{flags}^{regex_pattern}$");
    // The pattern is fully escaped, so a compile error is unreachable; a rule
    // that cannot compile must not match rather than grant. The cache makes the
    // normal path compile once per rule rather than once per tool call.
    cached_regex(&source).is_some_and(|regex| regex.is_match(command))
}
