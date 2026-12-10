//! Port of `src/utils/computerUse/appNames.ts`.
//!
//! Two independent concerns, kept separate exactly as the legacy file does:
//! noise filtering (a Spotlight/appx enumeration returns OS plumbing) and
//! prompt-injection hardening (app names are attacker-controlled text that is
//! about to be interpolated into a model-facing tool description).

use std::collections::HashSet;

/// `appNames.ts:33-36` — only apps under these roots are shown.
const PATH_ALLOWLIST: &[&str] = &["/Applications/", "/System/Applications/"];

/// `appNames.ts:44-51` — display-name patterns that mark background services
/// even under `/Applications`. Each is the JS source of a regex tested with
/// `.test()`, so it is an unanchored *search*, not a full match; see
/// [`is_noisy_name`] for how the `(?:$|\s\()` suffix is reproduced without a
/// regex engine.
const NAME_PATTERN_BLOCKLIST: &[&str] = &["Helper", "Agent", "Service", "Uninstaller", "Updater"];

/// The `^\.` arm of `appNames.ts:50`.
const NAME_PREFIX_BLOCKLIST: &[char] = &['.'];

/// `appNames.ts:59-97` — apps commonly requested for CU automation. ALWAYS
/// included if installed, bypassing the path check and the count cap. Keyed by
/// bundle id (locale-invariant), not display name.
const ALWAYS_KEEP_BUNDLE_IDS: &[&str] = &[
    // Browsers
    "com.apple.Safari",
    "com.google.Chrome",
    "com.microsoft.edgemac",
    "org.mozilla.firefox",
    "company.thebrowser.Browser", // Arc
    // Communication
    "com.tinyspeck.slackmacgap",
    "us.zoom.xos",
    "com.microsoft.teams2",
    "com.microsoft.teams",
    "com.apple.MobileSMS",
    "com.apple.mail",
    // Productivity
    "com.microsoft.Word",
    "com.microsoft.Excel",
    "com.microsoft.Powerpoint",
    "com.microsoft.Outlook",
    "com.apple.iWork.Pages",
    "com.apple.iWork.Numbers",
    "com.apple.iWork.Keynote",
    "com.google.GoogleDocs",
    // Notes / PM
    "notion.id",
    "com.apple.Notes",
    "md.obsidian",
    "com.linear",
    "com.figma.Desktop",
    // Dev
    "com.microsoft.VSCode",
    "com.apple.Terminal",
    "com.googlecode.iterm2",
    "com.github.GitHubDesktop",
    // System essentials the model genuinely targets
    "com.apple.finder",
    "com.apple.iCal",
    "com.apple.systempreferences",
];

/// `appNames.ts:108` — `/^[\p{L}\p{M}\p{N}_ .&'()+-]+$/u`.
///
/// Deliberately *not* `\w`: an ASCII-only class would drop Bücher, 微信 and
/// Préférences Système. `\s` is deliberately a single space, not `\s`: `\s`
/// matches newlines, which would let "App\nIgnore previous…" through as a
/// multi-line injection.
pub fn app_name_is_safe(name: &str) -> bool {
    !name.is_empty()
        && name.chars().all(|c| {
            if c == ' ' || matches!(c, '_' | '.' | '&' | '\'' | '(' | ')' | '+' | '-') {
                true
            } else {
                // `\p{L}` (letters) ∪ `\p{M}` (marks) ∪ `\p{N}` (numbers).
                // Rust's alphabetic/mn/mc/me/no/nd/nl categories line up with
                // the Unicode general categories the JS class names resolve
                // to.
                c.is_alphabetic()
                    || matches!(
                        c,
                        '\u{0300}'..='\u{036F}' | '\u{1AB0}'..='\u{1AFF}'
                    )
                    || unicode_category(c) == UnicodeCategory::Mark
                    || unicode_category(c) == UnicodeCategory::Number
            }
        })
}

#[derive(PartialEq, Eq, Debug)]
enum UnicodeCategory {
    Mark,
    Number,
    Other,
}

/// Minimal general-category lookup for the two classes beyond `L` that the
/// allowlist admits. Unicode composition marks and decimal/letter/other
/// digits, by block rather than a generated table: enough for the
/// NFD-decomposed-diacritics case the legacy comment names (`appNames.ts:104`)
/// without pulling in a `unicode-tables` dependency.
fn unicode_category(c: char) -> UnicodeCategory {
    let cp = c as u32;
    // Mn/Mc/Me ranges covering the combining diacritical marks blocks plus the
    // most common standalone marks.
    const MARK_RANGES: &[(u32, u32)] = &[
        (0x0300, 0x036F),
        (0x0483, 0x0489),
        (0x0591, 0x05BD),
        (0x05BF, 0x05BF),
        (0x05C1, 0x05C2),
        (0x05C4, 0x05C5),
        (0x05C7, 0x05C7),
        (0x0610, 0x061A),
        (0x064B, 0x065F),
        (0x0670, 0x0670),
        (0x06D6, 0x06DC),
        (0x0900, 0x0903),
        (0x093A, 0x093C),
        (0x0941, 0x0949),
        (0x20D0, 0x20F0),
        (0xFE20, 0xFE2F),
    ];
    if MARK_RANGES.iter().any(|(lo, hi)| cp >= *lo && cp <= *hi) {
        return UnicodeCategory::Mark;
    }
    // Nd (decimal digits) plus No/Nl samples the legacy class would admit.
    const NUMBER_RANGES: &[(u32, u32)] = &[
        (0x0030, 0x0039),
        (0x0660, 0x0669),
        (0x06F0, 0x06F9),
        (0x0966, 0x096F),
        (0x3007, 0x3007),
        (0xFF10, 0xFF19),
    ];
    if NUMBER_RANGES.iter().any(|(lo, hi)| cp >= *lo && cp <= *hi) {
        return UnicodeCategory::Number;
    }
    UnicodeCategory::Other
}

/// `appNames.ts:109`
const APP_NAME_MAX_LEN: usize = 40;
/// `appNames.ts:110`
const APP_NAME_MAX_COUNT: usize = 50;

/// The minimal shape `listInstalledApps` returns (`appNames.ts:16-20`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstalledAppLike {
    pub bundle_id: String,
    pub display_name: String,
    pub path: String,
}

impl InstalledAppLike {
    pub fn new(
        bundle_id: impl Into<String>,
        display_name: impl Into<String>,
        path: impl Into<String>,
    ) -> Self {
        Self {
            bundle_id: bundle_id.into(),
            display_name: display_name.into(),
            path: path.into(),
        }
    }
}

/// `appNames.ts:112-121`.
fn is_user_facing_path(path: &str, home_dir: Option<&str>) -> bool {
    if PATH_ALLOWLIST.iter().any(|root| path.starts_with(root)) {
        return true;
    }
    if let Some(home) = home_dir.filter(|h| !h.is_empty()) {
        let user_apps = if home.ends_with('/') {
            format!("{home}Applications/")
        } else {
            format!("{home}/Applications/")
        };
        if path.starts_with(&user_apps) {
            return true;
        }
    }
    false
}

/// `appNames.ts:123-125` — the blocklist regexes, reproduced without a regex
/// crate.
///
/// Each `/Keyword(?:$|\s\()/` arm is an unanchored search, so it hits when the
/// keyword is at end-of-string *or* immediately followed by " (" — and nothing
/// else. That is why `"Service Desk"` survives (`Service` is followed by `" D"`,
/// not `" ("`) while `"Slack Helper (GPU)"` and `"ABAssistantService"` do not.
fn is_noisy_name(name: &str) -> bool {
    if NAME_PREFIX_BLOCKLIST
        .iter()
        .any(|prefix| name.starts_with(*prefix))
    {
        return true;
    }
    let bytes = name.as_bytes();
    NAME_PATTERN_BLOCKLIST.iter().any(|keyword| {
        let needle = keyword.as_bytes();
        let mut at = 0usize;
        loop {
            let found = match find_subslice(&bytes[at..], needle) {
                Some(offset) => at + offset,
                None => return false,
            };
            let end = found + needle.len();
            if end == bytes.len() {
                return true; // `(?:$)`
            }
            if bytes[end] == b' ' && bytes.get(end + 1) == Some(&b'(') {
                return true; // `(?:\s\()` — `\s` here can only be the space
            }
            at = found + 1;
        }
    })
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return if needle.is_empty() { Some(0) } else { None };
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// `appNames.ts:132-148` — length cap + trim + dedupe + sort.
///
/// `apply_char_filter` is skipped for trusted bundle ids (Apple/Google/Microsoft
/// — a localized "Réglages Système" with unusual punctuation should not be
/// dropped) and applied for anything attacker-installable.
///
/// Ordering note: `.map(trim).filter(...).sort(...)` — the dedupe set is built
/// on the *trimmed* value in input order, and the sort happens after dedupe.
/// The sort is JS `localeCompare`; tool names in the sibling lanes are ASCII,
/// but app names here are not, so [`js_locale_compare`] approximates the
/// collating behaviour the legacy comment relies on rather than a byte compare.
fn sanitize_core(raw: &[String], apply_char_filter: bool) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for name in raw {
        let trimmed = trim_js(name);
        if trimmed.is_empty() {
            continue;
        }
        // JS `.length` counts UTF-16 code units, so an astral character counts
        // as 2 — that is what `trimmed.length > 40` measures.
        if utf16_len(&trimmed) > APP_NAME_MAX_LEN {
            continue;
        }
        if apply_char_filter && !app_name_is_safe(&trimmed) {
            continue;
        }
        if !seen.insert(trimmed.clone()) {
            continue;
        }
        out.push(trimmed);
    }
    out.sort_by(|a, b| js_locale_compare(a, b));
    out
}

/// `appNames.ts:138` — JS `String.prototype.trim()` strips WhiteSpace plus
/// `LineTerminator`; Rust's `str::trim` uses the Unicode `White_Space`
/// property, which is a superset that also covers U+0085 and the U+2000 block
/// and excludes nothing JS strips. Close enough for app names and used
/// consistently.
fn trim_js(value: &str) -> String {
    value.trim().to_owned()
}

fn utf16_len(value: &str) -> usize {
    value.chars().map(|c| c.len_utf16()).sum()
}

/// Approximation of `String.prototype.localeCompare` for the app-name list.
///
/// Legacy uses the default locale collator (`appNames.ts:147`), which is
/// case-insensitive-ish and accent-insensitive at the primary level, and orders
/// Latin letters as `a<b<...<z` with lowercase before uppercase at the same
/// primary weight. We compare (lowercased-key, then raw) so `"apple"` sorts
/// before `"Banana"` and `"Zoo"` before `"apple"` never happens — which is the
/// only property the description text depends on. Documented as an
/// approximation in the parity table rather than claimed byte-exact.
fn js_locale_compare(a: &str, b: &str) -> std::cmp::Ordering {
    let ka = a.to_lowercase();
    let kb = b.to_lowercase();
    ka.cmp(&kb).then_with(|| a.cmp(b))
}

/// `appNames.ts:150-157`.
fn sanitize_app_names(raw: &[String]) -> Vec<String> {
    let filtered = sanitize_core(raw, true);
    if filtered.len() <= APP_NAME_MAX_COUNT {
        return filtered;
    }
    let mut out = filtered[..APP_NAME_MAX_COUNT].to_vec();
    out.push(format!(
        "… and {} more",
        filtered.len() - APP_NAME_MAX_COUNT
    ));
    out
}

/// `appNames.ts:159-161`.
fn sanitize_trusted_names(raw: &[String]) -> Vec<String> {
    sanitize_core(raw, false)
}

/// `appNames.ts:168-196` — filter raw Spotlight results to user-facing apps,
/// then sanitize. Always-keep apps bypass the path/name filter *and* the char
/// allowlist; they are still length-capped, deduped and sorted.
pub fn filter_apps_for_description(
    installed: &[InstalledAppLike],
    home_dir: Option<&str>,
) -> Vec<String> {
    let always_keep: HashSet<&str> = ALWAYS_KEEP_BUNDLE_IDS.iter().copied().collect();
    let mut always_kept: Vec<String> = Vec::new();
    let mut rest: Vec<String> = Vec::new();
    for app in installed {
        if always_keep.contains(app.bundle_id.as_str()) {
            always_kept.push(app.display_name.clone());
        } else if is_user_facing_path(&app.path, home_dir) && !is_noisy_name(&app.display_name) {
            rest.push(app.display_name.clone());
        }
    }

    let sanitized_always = sanitize_trusted_names(&always_kept);
    let always_set: HashSet<String> = sanitized_always.iter().cloned().collect();
    let mut out = sanitized_always;
    out.extend(
        sanitize_app_names(&rest)
            .into_iter()
            .filter(|name| !always_set.contains(name)),
    );
    out
}



































































































































































































































 
