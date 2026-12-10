//! Port of `src/tools/PowerShellTool/clmTypes.ts` (209 lines) — the
//! ConstrainedLanguage Mode type allowlist Microsoft publishes, inverted:
//! a `[TypeExpressionAst]` whose name is NOT in the set triggers `ask`.
//!
//! The set is transcribed from `clmTypes.ts:18-188`, where every entry passes
//! through `.map(t => t.toLowerCase())`, so the Rust table is lowercase-literal
//! and lookups are exact. Deliberately absent (removed for network-bind
//! hazards, `clmTypes.ts:21-26` and `:112-118`): `adsi`, `adsisearcher`, `wmi`,
//! `wmiclass`, `wmisearcher`, `cimsession`, and their fully-qualified
//! `DirectoryServices` / `Management` / `CimSession` equivalents.
//!
//! Corpus: the probe dumped `CLM_ALLOWED_TYPES` itself (`kind: clmList`) plus a
//! `(typeName → normalizeTypeName, isClmAllowedType)` row for every member and
//! a battery of non-members.

/// `CLM_ALLOWED_TYPES` (`clmTypes.ts:18`) — every entry lowercase, as the
/// legacy `.map(t => t.toLowerCase())` leaves it.
pub const CLM_ALLOWED_TYPES: &[&str] = &[
    // Type accelerators, as they appear in AST TypeName.Name.
    "alias",
    "allowemptycollection",
    "allowemptystring",
    "allownull",
    "argumentcompleter",
    "argumentcompletions",
    "array",
    "bigint",
    "bool",
    "byte",
    "char",
    "cimclass",
    "cimconverter",
    "ciminstance",
    "cimtype",
    "cmdletbinding",
    "cultureinfo",
    "datetime",
    "decimal",
    "double",
    "dsclocalconfigurationmanager",
    "dscproperty",
    "dscresource",
    "experimentaction",
    "experimental",
    "experimentalfeature",
    "float",
    "guid",
    "hashtable",
    "int",
    "int16",
    "int32",
    "int64",
    "ipaddress",
    "ipendpoint",
    "long",
    "mailaddress",
    "norunspaceaffinity",
    "nullstring",
    "objectsecurity",
    "ordered",
    "outputtype",
    "parameter",
    "physicaladdress",
    "pscredential",
    "pscustomobject",
    "psdefaultvalue",
    "pslistmodifier",
    "psobject",
    "psprimitivedictionary",
    "pstypenameattribute",
    "ref",
    "regex",
    "sbyte",
    "securestring",
    "semver",
    "short",
    "single",
    "string",
    "supportswildcards",
    "switch",
    "timespan",
    "uint",
    "uint16",
    "uint32",
    "uint64",
    "ulong",
    "uri",
    "ushort",
    "validatecount",
    "validatedrive",
    "validatelength",
    "validatenotnull",
    "validatenotnullorempty",
    "validatenotnullorwhitespace",
    "validatepattern",
    "validaterange",
    "validatescript",
    "validateset",
    "validatetrusteddata",
    "validateuserdrive",
    "version",
    "void",
    "wildcardpattern",
    "x500distinguishedname",
    "x509certificate",
    "xml",
    // Full names for accelerators that resolve to System.* (AST may emit either).
    "system.array",
    "system.boolean",
    "system.byte",
    "system.char",
    "system.datetime",
    "system.decimal",
    "system.double",
    "system.guid",
    "system.int16",
    "system.int32",
    "system.int64",
    "system.numerics.biginteger",
    "system.sbyte",
    "system.single",
    "system.string",
    "system.timespan",
    "system.uint16",
    "system.uint32",
    "system.uint64",
    "system.uri",
    "system.version",
    "system.void",
    "system.collections.hashtable",
    "system.text.regularexpressions.regex",
    "system.globalization.cultureinfo",
    "system.net.ipaddress",
    "system.net.ipendpoint",
    "system.net.mail.mailaddress",
    "system.net.networkinformation.physicaladdress",
    "system.security.securestring",
    "system.security.cryptography.x509certificates.x509certificate",
    "system.security.cryptography.x509certificates.x500distinguishedname",
    "system.xml.xmldocument",
    // System.Management.Automation.* — FQ equivalents of PS-specific accelerators.
    "system.management.automation.pscredential",
    "system.management.automation.pscustomobject",
    "system.management.automation.pslistmodifier",
    "system.management.automation.psobject",
    "system.management.automation.psprimitivedictionary",
    "system.management.automation.psreference",
    "system.management.automation.semanticversion",
    "system.management.automation.switchparameter",
    "system.management.automation.wildcardpattern",
    "system.management.automation.language.nullstring",
    // Microsoft.Management.Infrastructure.* — FQ equivalents of CIM accelerators
    // (CimSession deliberately absent).
    "microsoft.management.infrastructure.cimclass",
    "microsoft.management.infrastructure.cimconverter",
    "microsoft.management.infrastructure.ciminstance",
    "microsoft.management.infrastructure.cimtype",
    // FQ equivalents of the remaining short names.
    "system.collections.specialized.ordereddictionary",
    "system.security.accesscontrol.objectsecurity",
    // Arrays of allowed types are allowed; normalizeTypeName strips `[]`.
    "object",
    "system.object",
    // ModuleSpecification.
    "microsoft.powershell.commands.modulespecification",
];

/// `normalizeTypeName` (`clmTypes.ts:194`).
///
/// Exactly: `toLowerCase()`, drop a trailing `[]`, drop a trailing `[...]`,
/// then `trim()`. The two strips are ECMAScript replaces with `$` anchored at
/// end-of-string (no `m` flag) and `.` that cannot cross a line terminator, so
/// a bracketed suffix after a newline is NOT stripped — see [`strip_generic_suffix`].
pub fn normalize_type_name(name: &str) -> String {
    let lowered = name.to_lowercase();
    let stripped = match strip_array_suffix(&lowered) {
        Some(s) => s,
        None => lowered.clone(),
    };
    let stripped = match strip_generic_suffix(&stripped) {
        Some(s) => s,
        None => stripped.clone(),
    };
    // JS trim() removes WhiteSpace + LineTerminator, which is ECMAScript's
    // whitespace set (includes U+00A0 and U+FEFF, unlike Rust's char::is_whitespace
    // which excludes none of those but includes U+0085 — a superset in that one
    // character. Difference pinned by the corpus only for U+0085.)
    js_trim(&stripped)
}

/// `.replace(/\[\]$/, '')` — `Some` when it matched.
fn strip_array_suffix(name: &str) -> Option<String> {
    name.strip_suffix("[]").map(|s| s.to_string())
}

/// `.replace(/\[.*\]$/, '')` — leftmost `[` that starts an end-anchored match
/// whose interior contains no line terminator. `Some` when it matched.
fn strip_generic_suffix(name: &str) -> Option<String> {
    if !name.ends_with(']') {
        return None;
    }
    let chars: Vec<char> = name.chars().collect();
    // Leftmost position i with chars[i] == '[' and no line terminator after i.
    for (i, c) in chars.iter().enumerate() {
        if *c != '[' {
            continue;
        }
        if chars[i + 1..].iter().any(|c| is_line_terminator(*c)) {
            // A `[` earlier in the string cannot win either once we cross a
            // terminator, but a later `[]` still can — keep scanning.
            continue;
        }
        let kept: String = chars[..i].iter().collect();
        return Some(kept);
    }
    None
}

fn is_line_terminator(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// ECMAScript `String.prototype.trim()`.
fn js_trim(text: &str) -> String {
    let ws = |c: char| {
        matches!(
            c,
            '\t' | '\n'
                | '\u{000B}'
                | '\u{000C}'
                | '\r'
                | ' '
                | '\u{00A0}'
                | '\u{1680}'
                | '\u{2000}'
                ..='\u{200A}'
                    | '\u{2028}'
                    | '\u{2029}'
                    | '\u{202F}'
                    | '\u{205F}'
                    | '\u{3000}'
                    | '\u{FEFF}'
        )
    };
    text.trim_matches(|c: char| ws(c))
        .trim_start_matches(|c: char| ws(c))
        .to_string()
}

/// `isClmAllowedType` (`clmTypes.ts:209`).
pub fn is_clm_allowed_type(type_name: &str) -> bool {
    let normalized = normalize_type_name(type_name);
    CLM_ALLOWED_TYPES.contains(&normalized.as_str())
}


















































































































 
