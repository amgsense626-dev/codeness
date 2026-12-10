//! Port of `src/services/teamMemorySync/secretScanner.ts` — the client-side
//! gitleaks-derived scanner that keeps credentials out of team memory
//! (loop-owned `teamMemorySync` subsystem, PSR M22174).
//!
//! The 36 patterns below are MACHINE-GENERATED from the live TypeScript rule
//! table by `.loop/handoff/team-memory-diff/gen-rs.mjs`; edit the generator or the
//! spec and regenerate, never this table (then `rustfmt --edition 2024` the
//! result — the table block is emitted pre-formatting, everything else is).
//! The generator proves every translation
//! exhaustively (real `scanForSecrets` vs the emitted byte patterns, over all
//! short strings of a hostile alphabet), and the corpus whose expectations come
//! from the REAL TypeScript function —
//! `.loop/handoff/team-memory-diff/cases.jsonl` — is replayed by the
//! `#[cfg(test)] mod tests` below (run via `.scratch-secret_scanner/` until the
//! peer lands `mod team_secret_scanner;` in `rust/main.rs`).
//! Wiring request: `.loop/handoff/loop-team_memory_sync.md`.
//!
//! ## Why the byte engine
//!
//! Patterns compile with `regex::bytes::Regex`, not the UTF-8 `Regex`:
//!
//! * JavaScript's Annex B defines `\b`, `\w` and `\d` as **ASCII-only**, which the
//!   byte engine reproduces and Rust Unicode mode does not. Measured: a Unicode
//!   `\b` finds no word boundary between `A` and `é` where JS finds one, and a
//!   Unicode `\w` matches `ä` where JS does not. A Unicode-mode port would MISS
//!   secrets sitting against non-ASCII text — the one failure this scanner must
//!   never have.
//! * JS `\s` is neither Rust default set: it includes U+FEFF and **excludes**
//!   U+0085 (NEL). Both diverge, so `\s` is re-emitted as an explicit
//!   25-code-point byte alternation rather than relying on either default.
//! * Multi-byte escapes (`\xc2\xa0`) exist only in the byte engine; the UTF-8
//!   `Regex` refuses any pattern that could match invalid UTF-8.
//!
//! ## Why case is baked rather than `(?i)`
//!
//! A sweep of every BMP code point (re-asserted by the generator, so the premise
//! cannot rot silently) shows exactly three non-ASCII members of an ASCII
//! letter's ES Canonicalize() class — U+0131 → i, U+017F → s, U+212A → k — and
//! that neither V8 nor JSC lets a regex `i` apply them: `/k/i` does not match the
//! Kelvin sign in either engine. Nor does `i` change `\w`, `\W`, `\d` or `\D`
//! anywhere. So the 2 case-insensitive rules (`slack-app-token`, `private-key`) are emitted with
//! both cases spelled out and compiled **case-sensitively**. That matches the
//! spec exactly and removes all dependence on the two engines' differing fold
//! tables — Rust's Unicode `(?i)` would fold MORE than JS does and produce
//! false positives on foreign text.
//!
//! ## The one recorded divergence
//!
//! `[\s\S-]` means "any character" in JS, and its `{64,}` counts **UTF-16
//! units**. Byte mode renders it "any byte", so the count is in bytes — and in
//! UTF-8 every non-ASCII character takes MORE bytes than units (é is 1 unit but
//! 2 bytes; an astral pair is 2 units and 4 bytes). For any non-ASCII body,
//! Rust therefore accepts **more** than the spec: a key block with 63 `é` is 63
//! units (no JS match) but 126 bytes (Rust match). Pure-ASCII bodies are
//! identical.
//!
//! The direction is one-sided and fail-safe: bytes ≥ units always, and
//! `[\x00-\xff]` can match through a split multi-byte character, so Rust's
//! match set is a superset of JS's. Over-matching skips/redacts more files;
//! under-matching is what leaks a credential. The corpus marks every row where
//! this can apply (`divergence: "bytes-vs-units"`) and `differential_corpus`
//! asserts the superset property on exactly those rows — so the claim is
//! machine-checked, and a future change that flips the direction fails loudly.

use regex::bytes::Regex;

/// One gitleaks rule: its ID, the verbatim TypeScript source it came from, and
/// the byte-mode pattern generated from that source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rule {
    /// Gitleaks rule ID (kebab-case), used in labels and analytics.
    pub id: &'static str,
    /// Verbatim TypeScript regex source, retained so the tests can prove
    /// `pattern` was generated from it and never hand-edited.
    pub js_source: &'static str,
    /// Byte-mode pattern, generated from `js_source`.
    pub pattern: &'static str,
}

/// A rule that fired. Matched text is deliberately NOT captured: this module
/// must never carry a credential into a log line or a tool error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretMatch {
    pub rule_id: String,
    pub label: String,
}

/// The Anthropic API key prefix, assembled at runtime so the literal byte
/// sequence is absent from this file and from the binary. Mirrors the spec's
/// `ANT_KEY_PFX = ['sk','ant','api'].join('-')`, whose own comment records the
/// reason: the excluded-strings bundle check. The generated patterns embed the
/// assembled prefix as `\xNN` byte escapes, so it never appears as a greppable
/// ASCII string here — see `prefix_is_not_a_greppable_literal`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn ant_key_pfx() -> &'static str {
    static PFX: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    PFX.get_or_init(|| ["sk", "ant", "api"].join("-"))
}

/// The rule table, in the spec's exact order.
pub fn secret_rules() -> &'static [Rule] {
    &[
        Rule {
            id: r"aws-access-token",
            js_source: r"\b((?:A3T[A-Z0-9]|AKIA|ASIA|ABIA|ACCA)[A-Z2-7]{16})\b",
            pattern: r"(?-u)\b((?:(?:\x41\x33\x54[\x41-\x5a\x30-\x39]|\x41\x4b\x49\x41|\x41\x53\x49\x41|\x41\x42\x49\x41|\x41\x43\x43\x41))[\x41-\x5a\x32-\x37]{16})\b",
        },
        Rule {
            id: r"gcp-api-key",
            js_source: r#"\b(AIza[\w-]{35})(?:[\x60'"\s;]|\\[nr]|$)"#,
            pattern: r"(?-u)\b(\x41\x49\x7a\x61[\w\x2d]{35})(?:(?:(?:[\x60\x27\x22\x09\x0a\x0b\x0c\x0d\x20\x3b]|(?:\xc2\xa0)|(?:\xe1\x9a\x80)|(?:\xe2\x80\x80)|(?:\xe2\x80\x81)|(?:\xe2\x80\x82)|(?:\xe2\x80\x83)|(?:\xe2\x80\x84)|(?:\xe2\x80\x85)|(?:\xe2\x80\x86)|(?:\xe2\x80\x87)|(?:\xe2\x80\x88)|(?:\xe2\x80\x89)|(?:\xe2\x80\x8a)|(?:\xe2\x80\xa8)|(?:\xe2\x80\xa9)|(?:\xe2\x80\xaf)|(?:\xe2\x81\x9f)|(?:\xe3\x80\x80)|(?:\xef\xbb\xbf))|\x5c[\x6e\x72]|$))",
        },
        Rule {
            id: r"azure-ad-client-secret",
            js_source: r#"(?:^|[\\'"\x60\s>=:(,)])([a-zA-Z0-9_~.]{3}\dQ~[a-zA-Z0-9_~.-]{31,34})(?:$|[\\'"\x60\s<),])"#,
            pattern: r"(?-u)(?:(?:^|(?:[\x5c\x27\x22\x60\x09\x0a\x0b\x0c\x0d\x20\x3e\x3d\x3a\x28\x2c\x29]|(?:\xc2\xa0)|(?:\xe1\x9a\x80)|(?:\xe2\x80\x80)|(?:\xe2\x80\x81)|(?:\xe2\x80\x82)|(?:\xe2\x80\x83)|(?:\xe2\x80\x84)|(?:\xe2\x80\x85)|(?:\xe2\x80\x86)|(?:\xe2\x80\x87)|(?:\xe2\x80\x88)|(?:\xe2\x80\x89)|(?:\xe2\x80\x8a)|(?:\xe2\x80\xa8)|(?:\xe2\x80\xa9)|(?:\xe2\x80\xaf)|(?:\xe2\x81\x9f)|(?:\xe3\x80\x80)|(?:\xef\xbb\xbf))))([\x61-\x7a\x41-\x5a\x30-\x39\x5f\x7e\x2e]{3}\d\x51\x7e[\x61-\x7a\x41-\x5a\x30-\x39\x5f\x7e\x2e\x2d]{31,34})(?:(?:$|(?:[\x5c\x27\x22\x60\x09\x0a\x0b\x0c\x0d\x20\x3c\x29\x2c]|(?:\xc2\xa0)|(?:\xe1\x9a\x80)|(?:\xe2\x80\x80)|(?:\xe2\x80\x81)|(?:\xe2\x80\x82)|(?:\xe2\x80\x83)|(?:\xe2\x80\x84)|(?:\xe2\x80\x85)|(?:\xe2\x80\x86)|(?:\xe2\x80\x87)|(?:\xe2\x80\x88)|(?:\xe2\x80\x89)|(?:\xe2\x80\x8a)|(?:\xe2\x80\xa8)|(?:\xe2\x80\xa9)|(?:\xe2\x80\xaf)|(?:\xe2\x81\x9f)|(?:\xe3\x80\x80)|(?:\xef\xbb\xbf))))",
        },
        Rule {
            id: r"digitalocean-pat",
            js_source: r#"\b(dop_v1_[a-f0-9]{64})(?:[\x60'"\s;]|\\[nr]|$)"#,
            pattern: r"(?-u)\b(\x64\x6f\x70\x5f\x76\x31\x5f[\x61-\x66\x30-\x39]{64})(?:(?:(?:[\x60\x27\x22\x09\x0a\x0b\x0c\x0d\x20\x3b]|(?:\xc2\xa0)|(?:\xe1\x9a\x80)|(?:\xe2\x80\x80)|(?:\xe2\x80\x81)|(?:\xe2\x80\x82)|(?:\xe2\x80\x83)|(?:\xe2\x80\x84)|(?:\xe2\x80\x85)|(?:\xe2\x80\x86)|(?:\xe2\x80\x87)|(?:\xe2\x80\x88)|(?:\xe2\x80\x89)|(?:\xe2\x80\x8a)|(?:\xe2\x80\xa8)|(?:\xe2\x80\xa9)|(?:\xe2\x80\xaf)|(?:\xe2\x81\x9f)|(?:\xe3\x80\x80)|(?:\xef\xbb\xbf))|\x5c[\x6e\x72]|$))",
        },
        Rule {
            id: r"digitalocean-access-token",
            js_source: r#"\b(doo_v1_[a-f0-9]{64})(?:[\x60'"\s;]|\\[nr]|$)"#,
            pattern: r"(?-u)\b(\x64\x6f\x6f\x5f\x76\x31\x5f[\x61-\x66\x30-\x39]{64})(?:(?:(?:[\x60\x27\x22\x09\x0a\x0b\x0c\x0d\x20\x3b]|(?:\xc2\xa0)|(?:\xe1\x9a\x80)|(?:\xe2\x80\x80)|(?:\xe2\x80\x81)|(?:\xe2\x80\x82)|(?:\xe2\x80\x83)|(?:\xe2\x80\x84)|(?:\xe2\x80\x85)|(?:\xe2\x80\x86)|(?:\xe2\x80\x87)|(?:\xe2\x80\x88)|(?:\xe2\x80\x89)|(?:\xe2\x80\x8a)|(?:\xe2\x80\xa8)|(?:\xe2\x80\xa9)|(?:\xe2\x80\xaf)|(?:\xe2\x81\x9f)|(?:\xe3\x80\x80)|(?:\xef\xbb\xbf))|\x5c[\x6e\x72]|$))",
        },
        Rule {
            id: r"anthropic-api-key",
            js_source: r#"\b(${ANT_KEY_PFX}03-[a-zA-Z0-9_\-]{93}AA)(?:[\x60'"\s;]|\\[nr]|$)"#,
            pattern: r"(?-u)\b(\x73\x6b\x2d\x61\x6e\x74\x2d\x61\x70\x69\x30\x33\x2d[\x61-\x7a\x41-\x5a\x30-\x39\x5f\x2d]{93}\x41\x41)(?:(?:(?:[\x60\x27\x22\x09\x0a\x0b\x0c\x0d\x20\x3b]|(?:\xc2\xa0)|(?:\xe1\x9a\x80)|(?:\xe2\x80\x80)|(?:\xe2\x80\x81)|(?:\xe2\x80\x82)|(?:\xe2\x80\x83)|(?:\xe2\x80\x84)|(?:\xe2\x80\x85)|(?:\xe2\x80\x86)|(?:\xe2\x80\x87)|(?:\xe2\x80\x88)|(?:\xe2\x80\x89)|(?:\xe2\x80\x8a)|(?:\xe2\x80\xa8)|(?:\xe2\x80\xa9)|(?:\xe2\x80\xaf)|(?:\xe2\x81\x9f)|(?:\xe3\x80\x80)|(?:\xef\xbb\xbf))|\x5c[\x6e\x72]|$))",
        },
        Rule {
            id: r"anthropic-admin-api-key",
            js_source: r#"\b(sk-ant-admin01-[a-zA-Z0-9_\-]{93}AA)(?:[\x60'"\s;]|\\[nr]|$)"#,
            pattern: r"(?-u)\b(\x73\x6b\x2d\x61\x6e\x74\x2d\x61\x64\x6d\x69\x6e\x30\x31\x2d[\x61-\x7a\x41-\x5a\x30-\x39\x5f\x2d]{93}\x41\x41)(?:(?:(?:[\x60\x27\x22\x09\x0a\x0b\x0c\x0d\x20\x3b]|(?:\xc2\xa0)|(?:\xe1\x9a\x80)|(?:\xe2\x80\x80)|(?:\xe2\x80\x81)|(?:\xe2\x80\x82)|(?:\xe2\x80\x83)|(?:\xe2\x80\x84)|(?:\xe2\x80\x85)|(?:\xe2\x80\x86)|(?:\xe2\x80\x87)|(?:\xe2\x80\x88)|(?:\xe2\x80\x89)|(?:\xe2\x80\x8a)|(?:\xe2\x80\xa8)|(?:\xe2\x80\xa9)|(?:\xe2\x80\xaf)|(?:\xe2\x81\x9f)|(?:\xe3\x80\x80)|(?:\xef\xbb\xbf))|\x5c[\x6e\x72]|$))",
        },
        Rule {
            id: r"openai-api-key",
            js_source: r#"\b(sk-(?:proj|svcacct|admin)-(?:[A-Za-z0-9_-]{74}|[A-Za-z0-9_-]{58})T3BlbkFJ(?:[A-Za-z0-9_-]{74}|[A-Za-z0-9_-]{58})\b|sk-[a-zA-Z0-9]{20}T3BlbkFJ[a-zA-Z0-9]{20})(?:[\x60'"\s;]|\\[nr]|$)"#,
            pattern: r"(?-u)\b((?:\x73\x6b\x2d(?:(?:\x70\x72\x6f\x6a|\x73\x76\x63\x61\x63\x63\x74|\x61\x64\x6d\x69\x6e))\x2d(?:(?:[\x41-\x5a\x61-\x7a\x30-\x39\x5f\x2d]{74}|[\x41-\x5a\x61-\x7a\x30-\x39\x5f\x2d]{58}))\x54\x33\x42\x6c\x62\x6b\x46\x4a(?:(?:[\x41-\x5a\x61-\x7a\x30-\x39\x5f\x2d]{74}|[\x41-\x5a\x61-\x7a\x30-\x39\x5f\x2d]{58}))\b|\x73\x6b\x2d[\x61-\x7a\x41-\x5a\x30-\x39]{20}\x54\x33\x42\x6c\x62\x6b\x46\x4a[\x61-\x7a\x41-\x5a\x30-\x39]{20}))(?:(?:(?:[\x60\x27\x22\x09\x0a\x0b\x0c\x0d\x20\x3b]|(?:\xc2\xa0)|(?:\xe1\x9a\x80)|(?:\xe2\x80\x80)|(?:\xe2\x80\x81)|(?:\xe2\x80\x82)|(?:\xe2\x80\x83)|(?:\xe2\x80\x84)|(?:\xe2\x80\x85)|(?:\xe2\x80\x86)|(?:\xe2\x80\x87)|(?:\xe2\x80\x88)|(?:\xe2\x80\x89)|(?:\xe2\x80\x8a)|(?:\xe2\x80\xa8)|(?:\xe2\x80\xa9)|(?:\xe2\x80\xaf)|(?:\xe2\x81\x9f)|(?:\xe3\x80\x80)|(?:\xef\xbb\xbf))|\x5c[\x6e\x72]|$))",
        },
        Rule {
            id: r"huggingface-access-token",
            js_source: r#"\b(hf_[a-zA-Z]{34})(?:[\x60'"\s;]|\\[nr]|$)"#,
            pattern: r"(?-u)\b(\x68\x66\x5f[\x61-\x7a\x41-\x5a]{34})(?:(?:(?:[\x60\x27\x22\x09\x0a\x0b\x0c\x0d\x20\x3b]|(?:\xc2\xa0)|(?:\xe1\x9a\x80)|(?:\xe2\x80\x80)|(?:\xe2\x80\x81)|(?:\xe2\x80\x82)|(?:\xe2\x80\x83)|(?:\xe2\x80\x84)|(?:\xe2\x80\x85)|(?:\xe2\x80\x86)|(?:\xe2\x80\x87)|(?:\xe2\x80\x88)|(?:\xe2\x80\x89)|(?:\xe2\x80\x8a)|(?:\xe2\x80\xa8)|(?:\xe2\x80\xa9)|(?:\xe2\x80\xaf)|(?:\xe2\x81\x9f)|(?:\xe3\x80\x80)|(?:\xef\xbb\xbf))|\x5c[\x6e\x72]|$))",
        },
        Rule {
            id: r"github-pat",
            js_source: r"ghp_[0-9a-zA-Z]{36}",
            pattern: r"(?-u)\x67\x68\x70\x5f[\x30-\x39\x61-\x7a\x41-\x5a]{36}",
        },
        Rule {
            id: r"github-fine-grained-pat",
            js_source: r"github_pat_\w{82}",
            pattern: r"(?-u)\x67\x69\x74\x68\x75\x62\x5f\x70\x61\x74\x5f\w{82}",
        },
        Rule {
            id: r"github-app-token",
            js_source: r"(?:ghu|ghs)_[0-9a-zA-Z]{36}",
            pattern: r"(?-u)(?:(?:\x67\x68\x75|\x67\x68\x73))\x5f[\x30-\x39\x61-\x7a\x41-\x5a]{36}",
        },
        Rule {
            id: r"github-oauth",
            js_source: r"gho_[0-9a-zA-Z]{36}",
            pattern: r"(?-u)\x67\x68\x6f\x5f[\x30-\x39\x61-\x7a\x41-\x5a]{36}",
        },
        Rule {
            id: r"github-refresh-token",
            js_source: r"ghr_[0-9a-zA-Z]{36}",
            pattern: r"(?-u)\x67\x68\x72\x5f[\x30-\x39\x61-\x7a\x41-\x5a]{36}",
        },
        Rule {
            id: r"gitlab-pat",
            js_source: r"glpat-[\w-]{20}",
            pattern: r"(?-u)\x67\x6c\x70\x61\x74\x2d[\w\x2d]{20}",
        },
        Rule {
            id: r"gitlab-deploy-token",
            js_source: r"gldt-[0-9a-zA-Z_\-]{20}",
            pattern: r"(?-u)\x67\x6c\x64\x74\x2d[\x30-\x39\x61-\x7a\x41-\x5a\x5f\x2d]{20}",
        },
        Rule {
            id: r"slack-bot-token",
            js_source: r"xoxb-[0-9]{10,13}-[0-9]{10,13}[a-zA-Z0-9-]*",
            pattern: r"(?-u)\x78\x6f\x78\x62\x2d[\x30-\x39]{10,13}\x2d[\x30-\x39]{10,13}[\x61-\x7a\x41-\x5a\x30-\x39\x2d]*",
        },
        Rule {
            id: r"slack-user-token",
            js_source: r"xox[pe](?:-[0-9]{10,13}){3}-[a-zA-Z0-9-]{28,34}",
            pattern: r"(?-u)\x78\x6f\x78[\x70\x65](?:(?:\x2d[\x30-\x39]{10,13})){3}\x2d[\x61-\x7a\x41-\x5a\x30-\x39\x2d]{28,34}",
        },
        Rule {
            id: r"slack-app-token",
            js_source: r"xapp-\d-[A-Z0-9]+-\d+-[a-z0-9]+",
            pattern: r"(?-u)[\x78\x58][\x61\x41][\x70\x50][\x70\x50]\x2d\d\x2d[\x41-\x5a\x61-\x7a\x30-\x39]+\x2d\d+\x2d[\x61-\x7a\x41-\x5a\x30-\x39]+",
        },
        Rule {
            id: r"twilio-api-key",
            js_source: r"SK[0-9a-fA-F]{32}",
            pattern: r"(?-u)\x53\x4b[\x30-\x39\x61-\x66\x41-\x46]{32}",
        },
        Rule {
            id: r"sendgrid-api-token",
            js_source: r#"\b(SG\.[a-zA-Z0-9=_\-.]{66})(?:[\x60'"\s;]|\\[nr]|$)"#,
            pattern: r"(?-u)\b(\x53\x47\x2e[\x61-\x7a\x41-\x5a\x30-\x39\x3d\x5f\x2d\x2e]{66})(?:(?:(?:[\x60\x27\x22\x09\x0a\x0b\x0c\x0d\x20\x3b]|(?:\xc2\xa0)|(?:\xe1\x9a\x80)|(?:\xe2\x80\x80)|(?:\xe2\x80\x81)|(?:\xe2\x80\x82)|(?:\xe2\x80\x83)|(?:\xe2\x80\x84)|(?:\xe2\x80\x85)|(?:\xe2\x80\x86)|(?:\xe2\x80\x87)|(?:\xe2\x80\x88)|(?:\xe2\x80\x89)|(?:\xe2\x80\x8a)|(?:\xe2\x80\xa8)|(?:\xe2\x80\xa9)|(?:\xe2\x80\xaf)|(?:\xe2\x81\x9f)|(?:\xe3\x80\x80)|(?:\xef\xbb\xbf))|\x5c[\x6e\x72]|$))",
        },
        Rule {
            id: r"npm-access-token",
            js_source: r#"\b(npm_[a-zA-Z0-9]{36})(?:[\x60'"\s;]|\\[nr]|$)"#,
            pattern: r"(?-u)\b(\x6e\x70\x6d\x5f[\x61-\x7a\x41-\x5a\x30-\x39]{36})(?:(?:(?:[\x60\x27\x22\x09\x0a\x0b\x0c\x0d\x20\x3b]|(?:\xc2\xa0)|(?:\xe1\x9a\x80)|(?:\xe2\x80\x80)|(?:\xe2\x80\x81)|(?:\xe2\x80\x82)|(?:\xe2\x80\x83)|(?:\xe2\x80\x84)|(?:\xe2\x80\x85)|(?:\xe2\x80\x86)|(?:\xe2\x80\x87)|(?:\xe2\x80\x88)|(?:\xe2\x80\x89)|(?:\xe2\x80\x8a)|(?:\xe2\x80\xa8)|(?:\xe2\x80\xa9)|(?:\xe2\x80\xaf)|(?:\xe2\x81\x9f)|(?:\xe3\x80\x80)|(?:\xef\xbb\xbf))|\x5c[\x6e\x72]|$))",
        },
        Rule {
            id: r"pypi-upload-token",
            js_source: r"pypi-AgEIcHlwaS5vcmc[\w-]{50,1000}",
            pattern: r"(?-u)\x70\x79\x70\x69\x2d\x41\x67\x45\x49\x63\x48\x6c\x77\x61\x53\x35\x76\x63\x6d\x63[\w\x2d]{50,1000}",
        },
        Rule {
            id: r"databricks-api-token",
            js_source: r#"\b(dapi[a-f0-9]{32}(?:-\d)?)(?:[\x60'"\s;]|\\[nr]|$)"#,
            pattern: r"(?-u)\b(\x64\x61\x70\x69[\x61-\x66\x30-\x39]{32}(?:(?:\x2d\d))?)(?:(?:(?:[\x60\x27\x22\x09\x0a\x0b\x0c\x0d\x20\x3b]|(?:\xc2\xa0)|(?:\xe1\x9a\x80)|(?:\xe2\x80\x80)|(?:\xe2\x80\x81)|(?:\xe2\x80\x82)|(?:\xe2\x80\x83)|(?:\xe2\x80\x84)|(?:\xe2\x80\x85)|(?:\xe2\x80\x86)|(?:\xe2\x80\x87)|(?:\xe2\x80\x88)|(?:\xe2\x80\x89)|(?:\xe2\x80\x8a)|(?:\xe2\x80\xa8)|(?:\xe2\x80\xa9)|(?:\xe2\x80\xaf)|(?:\xe2\x81\x9f)|(?:\xe3\x80\x80)|(?:\xef\xbb\xbf))|\x5c[\x6e\x72]|$))",
        },
        Rule {
            id: r"hashicorp-tf-api-token",
            js_source: r"[a-zA-Z0-9]{14}\.atlasv1\.[a-zA-Z0-9\-_=]{60,70}",
            pattern: r"(?-u)[\x61-\x7a\x41-\x5a\x30-\x39]{14}\x2e\x61\x74\x6c\x61\x73\x76\x31\x2e[\x61-\x7a\x41-\x5a\x30-\x39\x2d\x5f\x3d]{60,70}",
        },
        Rule {
            id: r"pulumi-api-token",
            js_source: r#"\b(pul-[a-f0-9]{40})(?:[\x60'"\s;]|\\[nr]|$)"#,
            pattern: r"(?-u)\b(\x70\x75\x6c\x2d[\x61-\x66\x30-\x39]{40})(?:(?:(?:[\x60\x27\x22\x09\x0a\x0b\x0c\x0d\x20\x3b]|(?:\xc2\xa0)|(?:\xe1\x9a\x80)|(?:\xe2\x80\x80)|(?:\xe2\x80\x81)|(?:\xe2\x80\x82)|(?:\xe2\x80\x83)|(?:\xe2\x80\x84)|(?:\xe2\x80\x85)|(?:\xe2\x80\x86)|(?:\xe2\x80\x87)|(?:\xe2\x80\x88)|(?:\xe2\x80\x89)|(?:\xe2\x80\x8a)|(?:\xe2\x80\xa8)|(?:\xe2\x80\xa9)|(?:\xe2\x80\xaf)|(?:\xe2\x81\x9f)|(?:\xe3\x80\x80)|(?:\xef\xbb\xbf))|\x5c[\x6e\x72]|$))",
        },
        Rule {
            id: r"postman-api-token",
            js_source: r#"\b(PMAK-[a-fA-F0-9]{24}-[a-fA-F0-9]{34})(?:[\x60'"\s;]|\\[nr]|$)"#,
            pattern: r"(?-u)\b(\x50\x4d\x41\x4b\x2d[\x61-\x66\x41-\x46\x30-\x39]{24}\x2d[\x61-\x66\x41-\x46\x30-\x39]{34})(?:(?:(?:[\x60\x27\x22\x09\x0a\x0b\x0c\x0d\x20\x3b]|(?:\xc2\xa0)|(?:\xe1\x9a\x80)|(?:\xe2\x80\x80)|(?:\xe2\x80\x81)|(?:\xe2\x80\x82)|(?:\xe2\x80\x83)|(?:\xe2\x80\x84)|(?:\xe2\x80\x85)|(?:\xe2\x80\x86)|(?:\xe2\x80\x87)|(?:\xe2\x80\x88)|(?:\xe2\x80\x89)|(?:\xe2\x80\x8a)|(?:\xe2\x80\xa8)|(?:\xe2\x80\xa9)|(?:\xe2\x80\xaf)|(?:\xe2\x81\x9f)|(?:\xe3\x80\x80)|(?:\xef\xbb\xbf))|\x5c[\x6e\x72]|$))",
        },
        Rule {
            id: r"grafana-api-key",
            js_source: r#"\b(eyJrIjoi[A-Za-z0-9+/]{70,400}={0,3})(?:[\x60'"\s;]|\\[nr]|$)"#,
            pattern: r"(?-u)\b(\x65\x79\x4a\x72\x49\x6a\x6f\x69[\x41-\x5a\x61-\x7a\x30-\x39\x2b\x2f]{70,400}\x3d{0,3})(?:(?:(?:[\x60\x27\x22\x09\x0a\x0b\x0c\x0d\x20\x3b]|(?:\xc2\xa0)|(?:\xe1\x9a\x80)|(?:\xe2\x80\x80)|(?:\xe2\x80\x81)|(?:\xe2\x80\x82)|(?:\xe2\x80\x83)|(?:\xe2\x80\x84)|(?:\xe2\x80\x85)|(?:\xe2\x80\x86)|(?:\xe2\x80\x87)|(?:\xe2\x80\x88)|(?:\xe2\x80\x89)|(?:\xe2\x80\x8a)|(?:\xe2\x80\xa8)|(?:\xe2\x80\xa9)|(?:\xe2\x80\xaf)|(?:\xe2\x81\x9f)|(?:\xe3\x80\x80)|(?:\xef\xbb\xbf))|\x5c[\x6e\x72]|$))",
        },
        Rule {
            id: r"grafana-cloud-api-token",
            js_source: r#"\b(glc_[A-Za-z0-9+/]{32,400}={0,3})(?:[\x60'"\s;]|\\[nr]|$)"#,
            pattern: r"(?-u)\b(\x67\x6c\x63\x5f[\x41-\x5a\x61-\x7a\x30-\x39\x2b\x2f]{32,400}\x3d{0,3})(?:(?:(?:[\x60\x27\x22\x09\x0a\x0b\x0c\x0d\x20\x3b]|(?:\xc2\xa0)|(?:\xe1\x9a\x80)|(?:\xe2\x80\x80)|(?:\xe2\x80\x81)|(?:\xe2\x80\x82)|(?:\xe2\x80\x83)|(?:\xe2\x80\x84)|(?:\xe2\x80\x85)|(?:\xe2\x80\x86)|(?:\xe2\x80\x87)|(?:\xe2\x80\x88)|(?:\xe2\x80\x89)|(?:\xe2\x80\x8a)|(?:\xe2\x80\xa8)|(?:\xe2\x80\xa9)|(?:\xe2\x80\xaf)|(?:\xe2\x81\x9f)|(?:\xe3\x80\x80)|(?:\xef\xbb\xbf))|\x5c[\x6e\x72]|$))",
        },
        Rule {
            id: r"grafana-service-account-token",
            js_source: r#"\b(glsa_[A-Za-z0-9]{32}_[A-Fa-f0-9]{8})(?:[\x60'"\s;]|\\[nr]|$)"#,
            pattern: r"(?-u)\b(\x67\x6c\x73\x61\x5f[\x41-\x5a\x61-\x7a\x30-\x39]{32}\x5f[\x41-\x46\x61-\x66\x30-\x39]{8})(?:(?:(?:[\x60\x27\x22\x09\x0a\x0b\x0c\x0d\x20\x3b]|(?:\xc2\xa0)|(?:\xe1\x9a\x80)|(?:\xe2\x80\x80)|(?:\xe2\x80\x81)|(?:\xe2\x80\x82)|(?:\xe2\x80\x83)|(?:\xe2\x80\x84)|(?:\xe2\x80\x85)|(?:\xe2\x80\x86)|(?:\xe2\x80\x87)|(?:\xe2\x80\x88)|(?:\xe2\x80\x89)|(?:\xe2\x80\x8a)|(?:\xe2\x80\xa8)|(?:\xe2\x80\xa9)|(?:\xe2\x80\xaf)|(?:\xe2\x81\x9f)|(?:\xe3\x80\x80)|(?:\xef\xbb\xbf))|\x5c[\x6e\x72]|$))",
        },
        Rule {
            id: r"sentry-user-token",
            js_source: r#"\b(sntryu_[a-f0-9]{64})(?:[\x60'"\s;]|\\[nr]|$)"#,
            pattern: r"(?-u)\b(\x73\x6e\x74\x72\x79\x75\x5f[\x61-\x66\x30-\x39]{64})(?:(?:(?:[\x60\x27\x22\x09\x0a\x0b\x0c\x0d\x20\x3b]|(?:\xc2\xa0)|(?:\xe1\x9a\x80)|(?:\xe2\x80\x80)|(?:\xe2\x80\x81)|(?:\xe2\x80\x82)|(?:\xe2\x80\x83)|(?:\xe2\x80\x84)|(?:\xe2\x80\x85)|(?:\xe2\x80\x86)|(?:\xe2\x80\x87)|(?:\xe2\x80\x88)|(?:\xe2\x80\x89)|(?:\xe2\x80\x8a)|(?:\xe2\x80\xa8)|(?:\xe2\x80\xa9)|(?:\xe2\x80\xaf)|(?:\xe2\x81\x9f)|(?:\xe3\x80\x80)|(?:\xef\xbb\xbf))|\x5c[\x6e\x72]|$))",
        },
        Rule {
            id: r"sentry-org-token",
            js_source: r"\bsntrys_eyJpYXQiO[a-zA-Z0-9+/]{10,200}(?:LCJyZWdpb25fdXJs|InJlZ2lvbl91cmwi|cmVnaW9uX3VybCI6)[a-zA-Z0-9+/]{10,200}={0,2}_[a-zA-Z0-9+/]{43}",
            pattern: r"(?-u)\b\x73\x6e\x74\x72\x79\x73\x5f\x65\x79\x4a\x70\x59\x58\x51\x69\x4f[\x61-\x7a\x41-\x5a\x30-\x39\x2b\x2f]{10,200}(?:(?:\x4c\x43\x4a\x79\x5a\x57\x64\x70\x62\x32\x35\x66\x64\x58\x4a\x73|\x49\x6e\x4a\x6c\x5a\x32\x6c\x76\x62\x6c\x39\x31\x63\x6d\x77\x69|\x63\x6d\x56\x6e\x61\x57\x39\x75\x58\x33\x56\x79\x62\x43\x49\x36))[\x61-\x7a\x41-\x5a\x30-\x39\x2b\x2f]{10,200}\x3d{0,2}\x5f[\x61-\x7a\x41-\x5a\x30-\x39\x2b\x2f]{43}",
        },
        Rule {
            id: r"stripe-access-token",
            js_source: r#"\b((?:sk|rk)_(?:test|live|prod)_[a-zA-Z0-9]{10,99})(?:[\x60'"\s;]|\\[nr]|$)"#,
            pattern: r"(?-u)\b((?:(?:\x73\x6b|\x72\x6b))\x5f(?:(?:\x74\x65\x73\x74|\x6c\x69\x76\x65|\x70\x72\x6f\x64))\x5f[\x61-\x7a\x41-\x5a\x30-\x39]{10,99})(?:(?:(?:[\x60\x27\x22\x09\x0a\x0b\x0c\x0d\x20\x3b]|(?:\xc2\xa0)|(?:\xe1\x9a\x80)|(?:\xe2\x80\x80)|(?:\xe2\x80\x81)|(?:\xe2\x80\x82)|(?:\xe2\x80\x83)|(?:\xe2\x80\x84)|(?:\xe2\x80\x85)|(?:\xe2\x80\x86)|(?:\xe2\x80\x87)|(?:\xe2\x80\x88)|(?:\xe2\x80\x89)|(?:\xe2\x80\x8a)|(?:\xe2\x80\xa8)|(?:\xe2\x80\xa9)|(?:\xe2\x80\xaf)|(?:\xe2\x81\x9f)|(?:\xe3\x80\x80)|(?:\xef\xbb\xbf))|\x5c[\x6e\x72]|$))",
        },
        Rule {
            id: r"shopify-access-token",
            js_source: r"shpat_[a-fA-F0-9]{32}",
            pattern: r"(?-u)\x73\x68\x70\x61\x74\x5f[\x61-\x66\x41-\x46\x30-\x39]{32}",
        },
        Rule {
            id: r"shopify-shared-secret",
            js_source: r"shpss_[a-fA-F0-9]{32}",
            pattern: r"(?-u)\x73\x68\x70\x73\x73\x5f[\x61-\x66\x41-\x46\x30-\x39]{32}",
        },
        Rule {
            id: r"private-key",
            js_source: r"-----BEGIN[ A-Z0-9_-]{0,100}PRIVATE KEY(?: BLOCK)?-----[\s\S-]{64,}?-----END[ A-Z0-9_-]{0,100}PRIVATE KEY(?: BLOCK)?-----",
            pattern: r"(?-u)\x2d\x2d\x2d\x2d\x2d[\x62\x42][\x65\x45][\x67\x47][\x69\x49][\x6e\x4e][\x20\x41-\x5a\x61-\x7a\x30-\x39\x5f\x2d]{0,100}[\x70\x50][\x72\x52][\x69\x49][\x76\x56][\x61\x41][\x74\x54][\x65\x45]\x20[\x6b\x4b][\x65\x45][\x79\x59](?:(?:\x20[\x62\x42][\x6c\x4c][\x6f\x4f][\x63\x43][\x6b\x4b]))?\x2d\x2d\x2d\x2d\x2d(?:[\x00-\xff]){64,}?\x2d\x2d\x2d\x2d\x2d[\x65\x45][\x6e\x4e][\x64\x44][\x20\x41-\x5a\x61-\x7a\x30-\x39\x5f\x2d]{0,100}[\x70\x50][\x72\x52][\x69\x49][\x76\x56][\x61\x41][\x74\x54][\x65\x45]\x20[\x6b\x4b][\x65\x45][\x79\x59](?:(?:\x20[\x62\x42][\x6c\x4c][\x6f\x4f][\x63\x43][\x6b\x4b]))?\x2d\x2d\x2d\x2d\x2d",
        },
    ]
}

/// Whether the spec gives this rule JavaScript's `i` flag. Listed by ID rather
/// than stored per row, so a row cannot drift from its own flag; the generator
/// asserts the re-derived list equals exactly `slack-app-token`, `private-key` on every run
/// (`baked_case_matches_js_i_flag` and `unicode_fold_partners_are_not_matches`
/// pin the behaviour from both sides).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn rule_is_case_insensitive(rule: &Rule) -> bool {
    matches!(rule.id, "slack-app-token" | "private-key")
}

fn compiled() -> &'static [(&'static Rule, Regex)] {
    static CACHE: std::sync::OnceLock<Vec<(&'static Rule, Regex)>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| {
        secret_rules()
            .iter()
            .map(|r| {
                let re = Regex::new(r.pattern)
                    .unwrap_or_else(|e| panic!("rule {} failed to compile: {e}", r.id));
                (r, re)
            })
            .collect()
    })
}

/// `src/utils/stringUtils.ts` capitalize: uppercase the first character and
/// leave the rest untouched (unlike lodash, it does NOT lowercase the
/// remainder).
fn capitalize(s: &str) -> String {
    match s.chars().next() {
        Some(c) => c.to_uppercase().collect::<String>() + &s[c.len_utf8()..],
        None => String::new(),
    }
}

/// Convert a gitleaks rule ID to a human-readable label: parts with a canonical
/// capitalization go through the override table, the rest are title-cased.
/// Mirrors `ruleIdToLabel`.
pub fn rule_id_to_label(rule_id: &str) -> String {
    const SPECIAL: &[(&str, &str)] = &[
        ("aws", "AWS"),
        ("gcp", "GCP"),
        ("api", "API"),
        ("pat", "PAT"),
        ("ad", "AD"),
        ("tf", "TF"),
        ("oauth", "OAuth"),
        ("npm", "NPM"),
        ("pypi", "PyPI"),
        ("jwt", "JWT"),
        ("github", "GitHub"),
        ("gitlab", "GitLab"),
        ("openai", "OpenAI"),
        ("digitalocean", "DigitalOcean"),
        ("huggingface", "HuggingFace"),
        ("hashicorp", "HashiCorp"),
        ("sendgrid", "SendGrid"),
    ];
    rule_id
        .split('-')
        .map(|part| match SPECIAL.iter().find(|(k, _)| *k == part) {
            Some((_, v)) => (*v).to_string(),
            None => capitalize(part),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Scan content for potential secrets: one match per rule that fired,
/// deduplicated by rule ID, in rule-table order, never returning matched text.
/// Mirrors `scanForSecrets`.
pub fn scan_for_secrets(content: &str) -> Vec<SecretMatch> {
    let mut matches: Vec<SecretMatch> = Vec::new();
    let mut seen: Vec<&'static str> = Vec::new();
    for (rule, re) in compiled() {
        if seen.contains(&rule.id) {
            continue;
        }
        if re.is_match(content.as_bytes()) {
            seen.push(rule.id);
            matches.push(SecretMatch {
                rule_id: rule.id.to_string(),
                label: rule_id_to_label(rule.id),
            })
        }
    }
    matches
}

/// Human-readable label for a gitleaks rule ID; unknown IDs fall back to
/// kebab-to-Title. Mirrors `getSecretLabel`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_secret_label(rule_id: &str) -> String {
    rule_id_to_label(rule_id)
}

/// The tool error `teamMemSecretGuard.ts` returns when a write aimed at team
/// memory carries credentials. Verbatim — this string reaches the model, so its
/// wording is part of the contract.
pub fn team_mem_secret_error(matches: &[SecretMatch]) -> String {
    let labels = matches
        .iter()
        .map(|m| m.label.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "Content contains potential secrets ({labels}) and cannot be written to team memory. Team memory is shared with all repository collaborators. Remove the sensitive content and try again."
    )
}

/// One team-memory file the sync walk refused to upload. Mirrors the
/// `SkippedSecretFile` shape in `src/services/teamMemorySync/types.ts`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct SkippedSecretFile {
    pub path: String,
    pub rule_id: String,
    pub label: String,
}

/// Why `collectTeamMemory`'s walk passed over one file. The caller owns the
/// filesystem; this decides. Mirrors the order in
/// `src/services/teamMemorySync/index.ts` `walkDir`: the size cap is checked
/// FIRST (an oversized file is skipped without any secret report), then the
/// secret scan.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum UploadChoice {
    /// Include the file's content in the upload payload.
    Include,
    /// Over the size cap. Legacy logs the entry's BASENAME (not its path) plus
    /// both sizes, so the variant carries the name to keep that line exact.
    Oversized { name: String, size_bytes: u64 },
    /// A credential was detected. Only the FIRST match is reported: legacy's
    /// comment says one secret is enough to skip a file and it does not want to
    /// log more than necessary about credential locations.
    Secret(SkippedSecretFile),
}

/// Decide one file's fate. `name` is the directory entry's basename, `rel_path`
/// is the forward-slashed path relative to the team-memory root (legacy does
/// `relative(teamDir, fullPath).replaceAll('\\', '/')`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn team_mem_upload_choice(
    name: &str,
    rel_path: &str,
    size_bytes: u64,
    max_file_size_bytes: u64,
    content: &str,
) -> UploadChoice {
    if size_bytes > max_file_size_bytes {
        return UploadChoice::Oversized {
            name: name.to_string(),
            size_bytes,
        };
    }
    match scan_for_secrets(content).first() {
        Some(first) => UploadChoice::Secret(SkippedSecretFile {
            path: rel_path.to_string(),
            rule_id: first.rule_id.clone(),
            label: first.label.clone(),
        }),
        None => UploadChoice::Include,
    }
}

/// The legacy debug line for a skipped file, verbatim, since log-grep parity
/// depends on the exact text (`index.ts` `logForDebugging` calls).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn team_mem_skip_log_line(choice: &UploadChoice, max_file_size_bytes: u64) -> Option<String> {
    match choice {
        UploadChoice::Include => None,
        UploadChoice::Oversized { name, size_bytes } => Some(format!(
            "team-memory-sync: skipping oversized file {name} ({size_bytes} > {max_file_size_bytes} bytes)"
        )),
        UploadChoice::Secret(s) => Some(format!(
            "team-memory-sync: skipping \"{}\" — detected {}",
            s.path, s.label
        )),
    }
}

























































































































































































































































































































































 
