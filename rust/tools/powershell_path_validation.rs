//! Port of `src/tools/PowerShellTool/pathValidation.ts` (2,049 lines) — the
//! `checkPathConstraints` AST consumer called from
//! `powershellToolHasPermission` (`powershellPermissions.ts:1271`, decision
//! 4.4).
//!
//! Legacy sources (the TypeScript tree is the behavioural spec):
//!
//! * `src/tools/PowerShellTool/pathValidation.ts` — `CMDLET_PATH_CONFIG`,
//!   `extractPathsFromCommand`, `validatePath`, `isPathAllowed`,
//!   `checkDenyRuleForGuessedPath`, `getGlobBaseDirectory`,
//!   `isDangerousRemovalRawPath`, `dangerousRemovalDeny`,
//!   `checkPathConstraints`, `checkPathConstraintsForStatement`.
//! * `src/utils/permissions/pathValidation.ts` — `isDangerousRemovalPath`.
//! * `src/utils/powershell/parser.ts` — `isPowerShellParameter`,
//!   `isNullRedirectionTarget`, `getAllRedirections`.
//!
//! ## Why this module consumes the AST's JSON form
//!
//! Legacy consumes the JSON emitted by `PARSE_SCRIPT_BODY`. The Rust AST
//! producer ([`crate::tools::powershell_ast`]) serialises to the identical
//! shape (`#[serde(rename_all = "camelCase")]` on every node), but its element
//! types are private to `tools`. This module is declared from
//! `permissions.rs` (see the `#[path]` `mod` there) so it reads
//! `serde_json::Value` instead of the typed AST. Every field access below has
//! the legacy field name, so the port stays a direct translation.
//!
//! ## What is NOT ported, and why it is safe
//!
//! `isPathAllowed` has six allow arms; three exist only to *allow* and need
//! state this policy does not carry:
//!
//! * `checkEditableInternalPath` (`filesystem.ts:1479`) — plan files,
//!   scratchpad, job dirs;
//! * `checkReadableInternalPath` (`filesystem.ts:1611`) — session memory;
//! * `isPathInSandboxWriteAllowlist` (`pathValidation.ts:101`).
//!
//! Omitting them can only turn an allow into an ask, never the reverse. The
//! deny arm, the `checkPathSafetyForAutoEdit` arm, the working-directory arm
//! and the allow-rule arm are all present.
//!
//! `createReadRuleSuggestion` / `getDirectoryForPath` arrive through the deps
//! seam, exactly like the Bash port.

use std::sync::OnceLock;

use serde_json::Value;

use crate::tools::powershell_readonly_validation::resolve_to_canonical;
use crate::tools::{
    FileOperationType, PermissionBehavior, PermissionDecisionReason, PermissionResult,
    PermissionRule, ResolvedPathCheckResult, format_directory_list, js_dirname, js_is_absolute,
    js_resolve,
};

/// `MAX_DIRS_TO_LIST` — owned by `format_directory_list`.
const _MAX_DIRS_TO_LIST: usize = 5;

/// `GLOB_PATTERN_REGEX = /[*?[\]]/`. Braces are LITERAL in PowerShell (no brace
/// expansion), so including them would mis-route `./{x}/passwd` through
/// glob-base truncation instead of full-path resolution.
fn glob_pattern_regex() -> &'static regex::Regex {
    static REGEX: OnceLock<regex::Regex> = OnceLock::new();
    REGEX.get_or_init(|| regex::Regex::new(r"[*?\[\]]").expect("static PowerShell glob regex"))
}

/// `containsPathTraversal` (`utils/path.ts:133`):
/// `/(?:^|[\\/])\.\.(?:[\\/]|$)/`.
fn contains_path_traversal(path: &str) -> bool {
    static REGEX: OnceLock<regex::Regex> = OnceLock::new();
    REGEX
        .get_or_init(|| {
            regex::Regex::new(r"(?:^|[\\/])\.\.(?:[\\/]|$)").expect("static traversal regex")
        })
        .is_match(path)
}

/// Vendor-path prefix. Windows requires 2+ characters so drive letters pass;
/// POSIX treats every `<letters>:`, even a single letter, as a PSDrive.
fn provider_path_regex(platform_windows: bool) -> &'static regex::Regex {
    static WINDOWS: OnceLock<regex::Regex> = OnceLock::new();
    static POSIX: OnceLock<regex::Regex> = OnceLock::new();
    if platform_windows {
        WINDOWS.get_or_init(|| regex::Regex::new(r"(?i)^[a-z0-9]{2,}:").expect("provider regex"))
    } else {
        POSIX.get_or_init(|| regex::Regex::new(r"(?i)^[a-z0-9]+:").expect("provider regex"))
    }
}

// ============================================================================
// CMDLET_PATH_CONFIG (`pathValidation.ts:124-765`)
// ============================================================================

/// One `CMDLET_PATH_CONFIG` entry (`pathValidation.ts:88-122`). Slice defaults
/// keep the table readable: every entry states only the fields it changes.
#[derive(Clone, Copy, Debug)]
struct CmdletPathConfig {
    operation_type: FileOperationType,
    path_params: &'static [&'static str],
    known_switches: &'static [&'static str],
    known_value_params: &'static [&'static str],
    leaf_only_path_params: &'static [&'static str],
    positional_skip: usize,
    optional_write: bool,
}

impl CmdletPathConfig {
    const fn new(operation_type: FileOperationType) -> Self {
        Self {
            operation_type,
            path_params: &[],
            known_switches: &[],
            known_value_params: &[],
            leaf_only_path_params: &[],
            positional_skip: 0,
            optional_write: false,
        }
    }

    const fn paths(mut self, params: &'static [&'static str]) -> Self {
        self.path_params = params;
        self
    }

    const fn switches(mut self, params: &'static [&'static str]) -> Self {
        self.known_switches = params;
        self
    }

    const fn values(mut self, params: &'static [&'static str]) -> Self {
        self.known_value_params = params;
        self
    }

    const fn leaf_only(mut self, params: &'static [&'static str]) -> Self {
        self.leaf_only_path_params = params;
        self
    }

    const fn positional_skip(mut self, count: usize) -> Self {
        self.positional_skip = count;
        self
    }

    const fn optional_write(mut self) -> Self {
        self.optional_write = true;
        self
    }
}

/// Standard provider-cmdlet path parameters.
const PROVIDER_PATHS: &[&str] = &["-path", "-literalpath", "-pspath", "-lp"];
/// `COMMON_SWITCHES` / `COMMON_VALUE_PARAMS` (`commonParameters.ts:12-25`),
/// inlined because [`crate::tools::powershell_common_parameters`] is private
/// to the `tools` module. Values pinned by that module's own test.
const COMMON_SWITCHES: &[&str] = &["-verbose", "-debug"];
const COMMON_VALUE_PARAMS: &[&str] = &[
    "-erroraction",
    "-warningaction",
    "-informationaction",
    "-progressaction",
    "-errorvariable",
    "-warningvariable",
    "-informationvariable",
    "-outvariable",
    "-outbuffer",
    "-pipelinevariable",
];
const CONTENT_VALUES: &[&str] = &[
    "-value",
    "-filter",
    "-include",
    "-exclude",
    "-credential",
    "-encoding",
    "-stream",
];

/// `CMDLET_PATH_CONFIG[resolveToCanonical(cmd.name)]`.
fn cmdlet_path_config(canonical: &str) -> Option<CmdletPathConfig> {
    use FileOperationType::{Read, Write};
    let config = match canonical {
        // ─── Write/create operations ──────────────────────────────────────
        "set-content" | "add-content" => CmdletPathConfig::new(Write)
            .paths(PROVIDER_PATHS)
            .switches(&[
                "-passthru",
                "-force",
                "-whatif",
                "-confirm",
                "-usetransaction",
                "-nonewline",
                "-asbytestream",
            ])
            .values(CONTENT_VALUES),
        "remove-item" => CmdletPathConfig::new(Write)
            .paths(PROVIDER_PATHS)
            .switches(&[
                "-recurse",
                "-force",
                "-whatif",
                "-confirm",
                "-usetransaction",
            ])
            .values(&["-filter", "-include", "-exclude", "-credential", "-stream"]),
        "clear-content" => CmdletPathConfig::new(Write)
            .paths(PROVIDER_PATHS)
            .switches(&["-force", "-whatif", "-confirm", "-usetransaction"])
            .values(&["-filter", "-include", "-exclude", "-credential", "-stream"]),
        "out-file" => CmdletPathConfig::new(Write)
            .paths(&["-filepath", "-path", "-literalpath", "-pspath", "-lp"])
            .switches(&[
                "-append",
                "-force",
                "-noclobber",
                "-nonewline",
                "-whatif",
                "-confirm",
            ])
            .values(&["-inputobject", "-encoding", "-width"]),
        "tee-object" => CmdletPathConfig::new(Write)
            .paths(&["-filepath", "-path", "-literalpath", "-pspath", "-lp"])
            .switches(&["-append"])
            .values(&["-inputobject", "-variable", "-encoding"]),
        "export-csv" => CmdletPathConfig::new(Write)
            .paths(PROVIDER_PATHS)
            .switches(&[
                "-append",
                "-force",
                "-noclobber",
                "-notypeinformation",
                "-includetypeinformation",
                "-useculture",
                "-noheader",
                "-whatif",
                "-confirm",
            ])
            .values(&[
                "-inputobject",
                "-delimiter",
                "-encoding",
                "-quotefields",
                "-usequotes",
            ]),
        "export-clixml" => CmdletPathConfig::new(Write)
            .paths(PROVIDER_PATHS)
            .switches(&["-force", "-noclobber", "-whatif", "-confirm"])
            .values(&["-inputobject", "-depth", "-encoding"]),
        "new-item" => CmdletPathConfig::new(Write)
            .paths(PROVIDER_PATHS)
            .leaf_only(&["-name"])
            .switches(&["-force", "-whatif", "-confirm", "-usetransaction"])
            .values(&["-itemtype", "-value", "-credential", "-type"]),
        "copy-item" => CmdletPathConfig::new(Write)
            .paths(&["-path", "-literalpath", "-pspath", "-lp", "-destination"])
            .switches(&[
                "-container",
                "-force",
                "-passthru",
                "-recurse",
                "-whatif",
                "-confirm",
                "-usetransaction",
            ])
            .values(&[
                "-filter",
                "-include",
                "-exclude",
                "-credential",
                "-fromsession",
                "-tosession",
            ]),
        "move-item" => CmdletPathConfig::new(Write)
            .paths(&["-path", "-literalpath", "-pspath", "-lp", "-destination"])
            .switches(&[
                "-force",
                "-passthru",
                "-whatif",
                "-confirm",
                "-usetransaction",
            ])
            .values(&["-filter", "-include", "-exclude", "-credential"]),
        "rename-item" => CmdletPathConfig::new(Write)
            .paths(PROVIDER_PATHS)
            .switches(&[
                "-force",
                "-passthru",
                "-whatif",
                "-confirm",
                "-usetransaction",
            ])
            .values(&["-newname", "-credential", "-filter", "-include", "-exclude"]),
        "set-item" => CmdletPathConfig::new(Write)
            .paths(PROVIDER_PATHS)
            .switches(&[
                "-force",
                "-passthru",
                "-whatif",
                "-confirm",
                "-usetransaction",
            ])
            .values(&["-value", "-credential", "-filter", "-include", "-exclude"]),
        // ─── Read operations ──────────────────────────────────────────────
        "get-content" => CmdletPathConfig::new(Read)
            .paths(PROVIDER_PATHS)
            .switches(&[
                "-force",
                "-usetransaction",
                "-wait",
                "-raw",
                "-asbytestream",
            ])
            .values(&[
                "-readcount",
                "-totalcount",
                "-tail",
                "-first",
                "-head",
                "-last",
                "-filter",
                "-include",
                "-exclude",
                "-credential",
                "-delimiter",
                "-encoding",
                "-stream",
            ]),
        "get-childitem" => CmdletPathConfig::new(Read)
            .paths(PROVIDER_PATHS)
            .switches(&[
                "-recurse",
                "-force",
                "-name",
                "-usetransaction",
                "-followsymlink",
                "-directory",
                "-file",
                "-hidden",
                "-readonly",
                "-system",
            ])
            .values(&[
                "-filter",
                "-include",
                "-exclude",
                "-depth",
                "-attributes",
                "-credential",
            ]),
        "get-item" => CmdletPathConfig::new(Read)
            .paths(PROVIDER_PATHS)
            .switches(&["-force", "-usetransaction"])
            .values(&["-filter", "-include", "-exclude", "-credential", "-stream"]),
        "get-itemproperty" | "get-itempropertyvalue" => CmdletPathConfig::new(Read)
            .paths(PROVIDER_PATHS)
            .switches(&["-usetransaction"])
            .values(&["-name", "-filter", "-include", "-exclude", "-credential"]),
        "get-filehash" => CmdletPathConfig::new(Read)
            .paths(PROVIDER_PATHS)
            .values(&["-algorithm", "-inputstream"]),
        "get-acl" => CmdletPathConfig::new(Read)
            .paths(PROVIDER_PATHS)
            .switches(&["-audit", "-allcentralaccesspolicies", "-usetransaction"])
            .values(&["-inputobject", "-filter", "-include", "-exclude"]),
        "format-hex" => CmdletPathConfig::new(Read)
            .paths(PROVIDER_PATHS)
            .switches(&["-raw"])
            .values(&["-inputobject", "-encoding", "-count", "-offset"]),
        "test-path" => CmdletPathConfig::new(Read)
            .paths(PROVIDER_PATHS)
            .switches(&["-isvalid", "-usetransaction"])
            .values(&[
                "-filter",
                "-include",
                "-exclude",
                "-pathtype",
                "-credential",
                "-olderthan",
                "-newerthan",
            ]),
        "resolve-path" => CmdletPathConfig::new(Read)
            .paths(PROVIDER_PATHS)
            .switches(&["-relative", "-usetransaction", "-force"])
            .values(&["-credential", "-relativebasepath"]),
        "convert-path" => CmdletPathConfig::new(Read)
            .paths(PROVIDER_PATHS)
            .switches(&["-usetransaction"]),
        "select-string" => CmdletPathConfig::new(Read)
            .paths(PROVIDER_PATHS)
            .switches(&[
                "-simplematch",
                "-casesensitive",
                "-quiet",
                "-list",
                "-notmatch",
                "-allmatches",
                "-noemphasis",
                "-raw",
            ])
            .values(&[
                "-inputobject",
                "-pattern",
                "-include",
                "-exclude",
                "-encoding",
                "-context",
                "-culture",
            ]),
        "set-location" | "push-location" => CmdletPathConfig::new(Read)
            .paths(PROVIDER_PATHS)
            .switches(&["-passthru", "-usetransaction"])
            .values(&["-stackname"]),
        "pop-location" => CmdletPathConfig::new(Read)
            .switches(&["-passthru", "-usetransaction"])
            .values(&["-stackname"]),
        "select-xml" => CmdletPathConfig::new(Read).paths(PROVIDER_PATHS).values(&[
            "-xml",
            "-content",
            "-xpath",
            "-namespace",
        ]),
        "get-winevent" => CmdletPathConfig::new(Read)
            .paths(&["-path"])
            .switches(&["-force", "-oldest"])
            .values(&[
                "-listlog",
                "-logname",
                "-listprovider",
                "-providername",
                "-maxevents",
                "-computername",
                "-credential",
                "-filterxpath",
                "-filterxml",
                "-filterhashtable",
            ]),
        // ─── Output-parameter write cmdlets ───────────────────────────────
        "invoke-webrequest" => CmdletPathConfig::new(Write)
            .paths(&["-outfile", "-infile"])
            .positional_skip(1)
            .optional_write()
            .switches(&[
                "-allowinsecureredirect",
                "-allowunencryptedauthentication",
                "-disablekeepalive",
                "-nobodyprogress",
                "-passthru",
                "-preservefileauthorizationmetadata",
                "-resume",
                "-skipcertificatecheck",
                "-skipheadervalidation",
                "-skiphttperrorcheck",
                "-usebasicparsing",
                "-usedefaultcredentials",
            ])
            .values(&[
                "-uri",
                "-method",
                "-body",
                "-contenttype",
                "-headers",
                "-maximumredirection",
                "-maximumretrycount",
                "-proxy",
                "-proxycredential",
                "-retryintervalsec",
                "-sessionvariable",
                "-timeoutsec",
                "-token",
                "-transferencoding",
                "-useragent",
                "-websession",
                "-credential",
                "-authentication",
                "-certificate",
                "-certificatethumbprint",
                "-form",
                "-httpversion",
            ]),
        "invoke-restmethod" => CmdletPathConfig::new(Write)
            .paths(&["-outfile", "-infile"])
            .positional_skip(1)
            .optional_write()
            .switches(&[
                "-allowinsecureredirect",
                "-allowunencryptedauthentication",
                "-disablekeepalive",
                "-followrellink",
                "-nobodyprogress",
                "-passthru",
                "-preservefileauthorizationmetadata",
                "-resume",
                "-skipcertificatecheck",
                "-skipheadervalidation",
                "-skiphttperrorcheck",
                "-usebasicparsing",
                "-usedefaultcredentials",
            ])
            .values(&[
                "-uri",
                "-method",
                "-body",
                "-contenttype",
                "-headers",
                "-maximumfollowrellink",
                "-maximumredirection",
                "-maximumretrycount",
                "-proxy",
                "-proxycredential",
                "-responseheaderstvariable",
                "-retryintervalsec",
                "-sessionvariable",
                "-statuscodevariable",
                "-timeoutsec",
                "-token",
                "-transferencoding",
                "-useragent",
                "-websession",
                "-credential",
                "-authentication",
                "-certificate",
                "-certificatethumbprint",
                "-form",
                "-httpversion",
            ]),
        "expand-archive" => CmdletPathConfig::new(Write)
            .paths(&[
                "-path",
                "-literalpath",
                "-pspath",
                "-lp",
                "-destinationpath",
            ])
            .switches(&["-force", "-passthru", "-whatif", "-confirm"]),
        "compress-archive" => CmdletPathConfig::new(Write)
            .paths(&[
                "-path",
                "-literalpath",
                "-pspath",
                "-lp",
                "-destinationpath",
            ])
            .switches(&["-force", "-update", "-passthru", "-whatif", "-confirm"])
            .values(&["-compressionlevel"]),
        "set-itemproperty" => CmdletPathConfig::new(Write)
            .paths(PROVIDER_PATHS)
            .switches(&[
                "-passthru",
                "-force",
                "-whatif",
                "-confirm",
                "-usetransaction",
            ])
            .values(&[
                "-name",
                "-value",
                "-type",
                "-filter",
                "-include",
                "-exclude",
                "-credential",
                "-inputobject",
            ]),
        "new-itemproperty" => CmdletPathConfig::new(Write)
            .paths(PROVIDER_PATHS)
            .switches(&["-force", "-whatif", "-confirm", "-usetransaction"])
            .values(&[
                "-name",
                "-value",
                "-propertytype",
                "-type",
                "-filter",
                "-include",
                "-exclude",
                "-credential",
            ]),
        "remove-itemproperty" | "clear-item" => CmdletPathConfig::new(Write)
            .paths(PROVIDER_PATHS)
            .switches(&["-force", "-whatif", "-confirm", "-usetransaction"])
            .values(&["-name", "-filter", "-include", "-exclude", "-credential"]),
        "export-alias" => CmdletPathConfig::new(Write)
            .paths(PROVIDER_PATHS)
            .switches(&[
                "-append",
                "-force",
                "-noclobber",
                "-passthru",
                "-whatif",
                "-confirm",
            ])
            .values(&["-name", "-description", "-scope", "-as"]),
        _ => return None,
    };
    Some(config)
}

// ============================================================================
// Deps seam
// ============================================================================

/// `isPathAllowed`'s answer (`pathValidation.ts:54-57`).
#[derive(Clone, Debug)]
pub(crate) struct PathCheckResult {
    pub allowed: bool,
    pub decision_reason: Option<PermissionDecisionReason>,
}

/// Everything this module imports from outside itself.
///
/// * `path_allowed` is `isPathAllowed` (`pathValidation.ts:863`) — deny rules,
///   the write safety checks, the working-directory arm, allow rules.
/// * `deny_rule_for_path` is the deny half of `matchingRuleForInput`, used by
///   [`check_deny_rule_for_guessed_path`] (`:984`): a best-effort check for
///   paths obscured by `::`, backticks or a pipeline source that must never
///   auto-allow.
/// * `resolve_path` is `safeResolvePath(getFsImplementation(), path)` →
///   `(resolvedPath, isCanonical)`.
pub(crate) struct PowerShellPathValidationDeps<'a> {
    pub platform_windows: bool,
    pub homedir: &'a dyn Fn() -> String,
    pub resolve_path: &'a dyn Fn(&str) -> (String, bool),
    pub path_allowed: &'a dyn Fn(&str, FileOperationType) -> PathCheckResult,
    pub deny_rule_for_path: &'a dyn Fn(&str, FileOperationType) -> Option<PermissionRule>,
    pub get_directory_for_path: &'a dyn Fn(&str) -> String,
    pub create_read_rule_suggestion: &'a dyn Fn(&str) -> Option<Value>,
}

// ============================================================================
// JSON access — legacy field names
// ============================================================================

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

fn flag(value: &Value, key: &str) -> bool {
    value.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn array<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn optional_text_at(values: &[Value], index: usize) -> Option<&str> {
    values.get(index).and_then(Value::as_str)
}

fn arg_at(args: &[Value], index: usize) -> &str {
    args.get(index).and_then(Value::as_str).unwrap_or("")
}

/// `isNullRedirectionTarget` (`parser.ts:1703`): `$null` / `${null}` after
/// trim and lowercase. `$null` cannot be reassigned.
fn is_null_redirection_target(target: &str) -> bool {
    let target = target.trim().to_lowercase();
    target == "$null" || target == "${null}"
}

/// `isPowerShellParameter` (`parser.ts:1647`). The AST element type is ground
/// truth when present; the dash fallback covers callers without it.
fn is_power_shell_parameter(arg: &str, element_type: Option<&str>) -> bool {
    match element_type {
        Some(element_type) => element_type == "Parameter",
        None => arg
            .chars()
            .next()
            .is_some_and(|c| matches!(c, '-' | '\u{2013}' | '\u{2014}' | '\u{2015}')),
    }
}

// ============================================================================
// Small path helpers (`pathValidation.ts:772-1008`)
// ============================================================================

/// `matchesParam` — exact, or a PowerShell unambiguous prefix (`-Lit` →
/// `-LiteralPath`). `paramLower` carries its leading dash.
fn matches_param(param_lower: &str, param_list: &[&str]) -> bool {
    param_list.iter().any(|candidate| {
        *candidate == param_lower
            || (param_lower.chars().count() > 1 && candidate.starts_with(param_lower))
    })
}

/// `hasComplexColonValue` — expression constructs that mask the real path in a
/// colon-bound value the AST reports as a single `Parameter`.
fn has_complex_colon_value(raw_value: &str) -> bool {
    raw_value.contains(',')
        || raw_value.starts_with('(')
        || raw_value.starts_with('[')
        || raw_value.contains('`')
        || raw_value.contains("@(")
        || raw_value.starts_with("@{")
        || raw_value.contains('$')
}

/// `path.replace(/^['"]|['"]$/g, '')` — at most one quote at each end.
fn strip_surrounding_quote(path: &str) -> String {
    let mut text = path;
    if let Some(rest) = text.strip_prefix('\'').or_else(|| text.strip_prefix('"')) {
        text = rest;
    }
    if let Some(rest) = text.strip_suffix('\'').or_else(|| text.strip_suffix('"')) {
        text = rest;
    }
    text.to_owned()
}

/// `isDangerousRemovalPath` (`utils/permissions/pathValidation.ts:331`). The
/// raw-path caller checks the tilde-expanded, backslash-normalised form
/// because `safeResolvePath` canonicalises `C:/` and defeats the comparisons.
fn is_dangerous_removal_path(resolved: &str, homedir: &str) -> bool {
    let forward: String = {
        let mut out = String::with_capacity(resolved.len());
        let mut previous_sep = false;
        for ch in resolved.chars() {
            if ch == '/' || ch == '\\' {
                if !previous_sep {
                    out.push('/');
                }
                previous_sep = true;
            } else {
                out.push(ch);
                previous_sep = false;
            }
        }
        out
    };
    if forward == "*" || forward.ends_with("/*") {
        return true;
    }
    let normalized = if forward == "/" {
        forward
    } else {
        forward.trim_end_matches('/').to_owned()
    };
    if normalized == "/" {
        return true;
    }
    let bytes = normalized.as_bytes();
    let drive_root = bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
        || bytes.len() == 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'/';
    if drive_root {
        return true;
    }
    let normalized_home: String = {
        let mut out = String::new();
        let mut previous_sep = false;
        for ch in homedir.chars() {
            if ch == '/' || ch == '\\' {
                if !previous_sep {
                    out.push('/');
                }
                previous_sep = true;
            } else {
                out.push(ch);
                previous_sep = false;
            }
        }
        out
    };
    if normalized == normalized_home {
        return true;
    }
    if js_dirname(&normalized, true) == "/" {
        return true;
    }
    // `^[A-Za-z]:/[^/]+$`.
    bytes.len() > 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && bytes[2] == b'/'
        && !normalized[3..].contains('/')
}

/// `isDangerousRemovalRawPath` (`pathValidation.ts:840`).
pub(crate) fn is_dangerous_removal_raw_path(
    file_path: &str,
    homedir: &str,
    platform_windows: bool,
) -> bool {
    let expanded = crate::tools::expand_tilde(
        &strip_surrounding_quote(file_path),
        homedir,
        platform_windows,
    );
    is_dangerous_removal_path(&expanded, homedir)
}

/// `dangerousRemovalDeny` (`pathValidation.ts:848`).
pub(crate) fn dangerous_removal_deny(path: &str) -> PermissionResult {
    PermissionResult {
        behavior: PermissionBehavior::Deny,
        message: Some(format!(
            "Remove-Item on system path '{path}' is blocked. This path is protected from removal."
        )),
        decision_reason: Some(PermissionDecisionReason::Other {
            reason: "Removal targets a protected system path".to_owned(),
        }),
        suggestions: None,
        updated_input: None,
        blocked_path: None,
    }
}

/// `checkDenyRuleForGuessedPath` (`pathValidation.ts:984`) — deny only, never
/// auto-allow. `None` means "fall through to ask", not "allowed".
fn check_deny_rule_for_guessed_path(
    stripped_path: &str,
    cwd: &str,
    operation: FileOperationType,
    deps: &PowerShellPathValidationDeps<'_>,
) -> Option<(String, PermissionRule)> {
    // Null bytes make expandPath throw in legacy; defend here.
    if stripped_path.is_empty() || stripped_path.contains('\0') {
        return None;
    }
    let tilde_expanded =
        crate::tools::expand_tilde(stripped_path, &(deps.homedir)(), deps.platform_windows);
    let absolute = if js_is_absolute(&tilde_expanded, deps.platform_windows) {
        tilde_expanded
    } else {
        js_resolve(cwd, &tilde_expanded, deps.platform_windows)
    };
    let (resolved_path, _) = (deps.resolve_path)(&absolute);
    let rule = (deps.deny_rule_for_path)(&resolved_path, operation)?;
    Some((resolved_path, rule))
}

/// `isPathAllowed` (`pathValidation.ts:863`) through the seam.
fn is_path_allowed(
    resolved_path: &str,
    operation: FileOperationType,
    deps: &PowerShellPathValidationDeps<'_>,
) -> PathCheckResult {
    (deps.path_allowed)(resolved_path, operation)
}

/// Output-redirection safety message (`pathValidation.ts:2016`).
fn redirection_blocked_message(resolved_path: &str, working_directories: &[String]) -> String {
    format!(
        "Output redirection to '{resolved_path}' was blocked. For security, Claude Code may only write to files in the allowed working directories for this session: {}.",
        format_directory_list(working_directories)
    )
}

/// `validatePath` (`pathValidation.ts:1013`).
fn validate_path(
    file_path: &str,
    cwd: &str,
    operation: FileOperationType,
    deps: &PowerShellPathValidationDeps<'_>,
) -> ResolvedPathCheckResult {
    let clean_path = crate::tools::expand_tilde(
        &strip_surrounding_quote(file_path),
        &(deps.homedir)(),
        deps.platform_windows,
    );
    // PowerShell Core normalises backslashes; Node's resolve does not.
    let normalized_path = clean_path.replace('\\', "/");

    let refused = |reason: String, resolved: String| ResolvedPathCheckResult {
        allowed: false,
        resolved_path: resolved,
        decision_reason: Some(PermissionDecisionReason::Other { reason }),
    };

    // SECURITY: backtick is PowerShell's escape character and defeats Node's
    // isAbsolute. Redirection targets keep raw `.Extent.Text`.
    if normalized_path.contains('`') {
        let stripped = normalized_path.replace('`', "");
        if let Some((resolved, rule)) =
            check_deny_rule_for_guessed_path(&stripped, cwd, operation, deps)
        {
            return ResolvedPathCheckResult {
                allowed: false,
                resolved_path: resolved,
                decision_reason: Some(PermissionDecisionReason::Rule { rule }),
            };
        }
        return refused(
            "Backtick escape characters in paths cannot be statically validated and require manual approval".to_owned(),
            normalized_path,
        );
    }

    // SECURITY: module-qualified provider paths
    // (`Microsoft.PowerShell.Core\FileSystem::/etc/passwd`).
    if let Some(index) = normalized_path.find("::") {
        let after_provider = &normalized_path[index + 2..];
        if let Some((resolved, rule)) =
            check_deny_rule_for_guessed_path(after_provider, cwd, operation, deps)
        {
            return ResolvedPathCheckResult {
                allowed: false,
                resolved_path: resolved,
                decision_reason: Some(PermissionDecisionReason::Rule { rule }),
            };
        }
        return refused(
            "Module-qualified provider paths (::) cannot be statically validated and require manual approval".to_owned(),
            normalized_path,
        );
    }

    // SECURITY: UNC paths can start a network request and leak credentials.
    {
        let lower = normalized_path.to_lowercase();
        if normalized_path.starts_with("//")
            || lower.contains("davwwwroot")
            || lower.contains("@ssl@")
        {
            return refused(
                "UNC paths are blocked because they can trigger network requests and credential leakage"
                    .to_owned(),
                normalized_path,
            );
        }
    }

    // SECURITY: shell expansion syntax.
    if normalized_path.contains('$') || normalized_path.contains('%') {
        return refused(
            "Variable expansion syntax in paths requires manual approval".to_owned(),
            normalized_path,
        );
    }

    // SECURITY: non-filesystem providers (`env:`, `HKLM:`, `alias:`, …). On
    // Windows the 2+ character rule lets native drive letters through.
    if provider_path_regex(deps.platform_windows).is_match(&normalized_path) {
        return refused(
            format!(
                "Path '{normalized_path}' uses a non-filesystem provider and requires manual approval"
            ),
            normalized_path,
        );
    }

    // SECURITY: glob patterns.
    if glob_pattern_regex().is_match(&normalized_path) {
        if matches!(
            operation,
            FileOperationType::Write | FileOperationType::Create
        ) {
            return refused(
                "Glob patterns are not allowed in write operations. Please specify an exact file path."
                    .to_owned(),
                normalized_path,
            );
        }

        // A read glob that traverses: resolve the WHOLE pattern and validate
        // where it lands (catches `/project/*/../../../etc/shadow`).
        if contains_path_traversal(&normalized_path) {
            let absolute = if js_is_absolute(&normalized_path, deps.platform_windows) {
                normalized_path
            } else {
                js_resolve(cwd, &normalized_path, deps.platform_windows)
            };
            let (resolved_path, _) = (deps.resolve_path)(&absolute);
            let result = is_path_allowed(&resolved_path, operation, deps);
            return ResolvedPathCheckResult {
                allowed: result.allowed,
                resolved_path,
                decision_reason: result.decision_reason,
            };
        }

        // Plain read glob: only the base directory is realpathed; glob
        // expansion itself (and any symlink in it) is unvalidatable.
        let base_path = get_glob_base_directory(&normalized_path);
        let absolute_base = if js_is_absolute(&base_path, deps.platform_windows) {
            base_path
        } else {
            js_resolve(cwd, &base_path, deps.platform_windows)
        };
        let (resolved_path, _) = (deps.resolve_path)(&absolute_base);
        if let Some(rule) = (deps.deny_rule_for_path)(&resolved_path, operation) {
            return ResolvedPathCheckResult {
                allowed: false,
                resolved_path,
                decision_reason: Some(PermissionDecisionReason::Rule { rule }),
            };
        }
        return refused(
            "Glob patterns in paths cannot be statically validated — symlinks inside the glob expansion are not examined. Requires manual approval."
                .to_owned(),
            resolved_path,
        );
    }

    // Resolve and run the shared allow/deny check.
    let absolute_path = if js_is_absolute(&normalized_path, deps.platform_windows) {
        normalized_path
    } else {
        js_resolve(cwd, &normalized_path, deps.platform_windows)
    };
    let (resolved_path, _) = (deps.resolve_path)(&absolute_path);
    let result = is_path_allowed(&resolved_path, operation, deps);
    ResolvedPathCheckResult {
        allowed: result.allowed,
        resolved_path,
        decision_reason: result.decision_reason,
    }
}

/// `getGlobBaseDirectory` (`pathValidation.ts:1266`) — note the trailing
/// separator is kept, unlike the Bash port's helper.
fn get_glob_base_directory(file_path: &str) -> String {
    let Some(index) = file_path
        .char_indices()
        .find(|(_, ch)| matches!(ch, '*' | '?' | '[' | ']'))
        .map(|(index, _)| index)
    else {
        return file_path.to_owned();
    };
    let before = &file_path[..index];
    let last_separator = before.rfind(['/', '\\']);
    match last_separator {
        None => ".".to_owned(),
        Some(index) => {
            let base = &before[..=index];
            if base.is_empty() {
                "/".to_owned()
            } else {
                base.to_owned()
            }
        }
    }
}

// ============================================================================
// extractPathsFromCommand (`pathValidation.ts:1304`)
// ============================================================================

/// `SAFE_PATH_ELEMENT_TYPES` — only statically-known string values.
const SAFE_PATH_ELEMENT_TYPES: &[&str] = &["StringConstant", "Parameter"];

struct ExtractedPaths {
    paths: Vec<String>,
    operation_type: FileOperationType,
    has_unvalidatable_path_arg: bool,
    optional_write: bool,
}

fn extract_paths_from_command(
    command: &Value,
    _deps: &PowerShellPathValidationDeps<'_>,
) -> ExtractedPaths {
    let canonical = resolve_to_canonical(text(command, "name"));
    let Some(config) = cmdlet_path_config(&canonical) else {
        return ExtractedPaths {
            paths: Vec::new(),
            operation_type: FileOperationType::Read,
            has_unvalidatable_path_arg: false,
            optional_write: false,
        };
    };

    let switch_params: Vec<&str> = config
        .known_switches
        .iter()
        .chain(COMMON_SWITCHES.iter())
        .copied()
        .collect();
    let value_params: Vec<&str> = config
        .known_value_params
        .iter()
        .chain(COMMON_VALUE_PARAMS.iter())
        .copied()
        .collect();

    let args = array(command, "args");
    let element_types = command.get("elementTypes").and_then(Value::as_array);
    let mut paths: Vec<String> = Vec::new();
    let mut has_unvalidatable_path_arg = false;
    let mut positionals_seen = 0usize;
    let arg_type_is_unsafe = |arg_index: usize| {
        element_types
            .and_then(|types| optional_text_at(types, arg_index + 1))
            .is_some_and(|element_type| !SAFE_PATH_ELEMENT_TYPES.contains(&element_type))
    };

    let mut index = 0usize;
    while index < args.len() {
        let arg = arg_at(args, index);
        if arg.is_empty() {
            index += 1;
            continue;
        }

        let arg_element_type = element_types.and_then(|types| optional_text_at(types, index + 1));
        if is_power_shell_parameter(arg, arg_element_type) {
            // Colon syntax: `-Path:C:\secret`. Normalise a Unicode dash first
            // (pathParams are stored with ASCII `-`).
            let normalized: String = format!("-{}", arg.chars().skip(1).collect::<String>());
            let colon_index = normalized
                .char_indices()
                .skip(1)
                .find(|(_, ch)| *ch == ':')
                .map(|(index, _)| index);
            let param_name = match colon_index {
                Some(index) => &normalized[..index],
                None => normalized.as_str(),
            };
            let param_lower = param_name.to_lowercase();

            if matches_param(&param_lower, config.path_params) {
                let mut value: Option<String> = None;
                if let Some(colon) = colon_index {
                    let raw_value = &arg[colon + 1..];
                    if has_complex_colon_value(raw_value) {
                        has_unvalidatable_path_arg = true;
                    } else {
                        value = Some(raw_value.to_owned());
                    }
                } else {
                    let next_value = args.get(index + 1).and_then(Value::as_str);
                    let next_type =
                        element_types.and_then(|types| optional_text_at(types, index + 2));
                    if let Some(next_value) = next_value
                        && !is_power_shell_parameter(next_value, next_type)
                    {
                        value = Some(next_value.to_owned());
                        if arg_type_is_unsafe(index + 1) {
                            has_unvalidatable_path_arg = true;
                        }
                        index += 1;
                    }
                }
                if let Some(value) = value {
                    paths.push(value);
                }
            } else if matches_param(&param_lower, config.leaf_only_path_params) {
                let mut value: Option<String> = None;
                if let Some(colon) = colon_index {
                    let raw_value = &arg[colon + 1..];
                    if has_complex_colon_value(raw_value) {
                        has_unvalidatable_path_arg = true;
                    } else {
                        value = Some(raw_value.to_owned());
                    }
                } else {
                    let next_value = args.get(index + 1).and_then(Value::as_str);
                    let next_type =
                        element_types.and_then(|types| optional_text_at(types, index + 2));
                    if let Some(next_value) = next_value
                        && !is_power_shell_parameter(next_value, next_type)
                    {
                        value = Some(next_value.to_owned());
                        if arg_type_is_unsafe(index + 1) {
                            has_unvalidatable_path_arg = true;
                        }
                        index += 1;
                    }
                }
                if let Some(value) = value {
                    if value.contains('/') || value.contains('\\') || value == "." || value == ".."
                    {
                        // PowerShell resolves -Name relative to -Path, which
                        // this validator cannot follow: ask.
                        has_unvalidatable_path_arg = true;
                    } else {
                        paths.push(value);
                    }
                }
            } else if matches_param(&param_lower, &switch_params) {
                // A switch takes no value; never consume the next arg.
            } else if matches_param(&param_lower, &value_params) {
                if let Some(colon) = colon_index {
                    let raw_value = &arg[colon + 1..];
                    if has_complex_colon_value(raw_value) {
                        has_unvalidatable_path_arg = true;
                    }
                } else {
                    let next_arg = args.get(index + 1).and_then(Value::as_str);
                    let next_type =
                        element_types.and_then(|types| optional_text_at(types, index + 2));
                    if let Some(next_arg) = next_arg
                        && !is_power_shell_parameter(next_arg, next_type)
                    {
                        if arg_type_is_unsafe(index + 1) {
                            has_unvalidatable_path_arg = true;
                        }
                        index += 1;
                    }
                }
            } else {
                // Unknown parameter: the invocation is not understood, so ask.
                // A colon-bound value is still extracted so deny rules fire.
                has_unvalidatable_path_arg = true;
                if let Some(colon) = colon_index {
                    let raw_value = &arg[colon + 1..];
                    if !has_complex_colon_value(raw_value) {
                        paths.push(raw_value.to_owned());
                    }
                }
            }
            index += 1;
            continue;
        }

        // Positional arguments are paths.
        if positionals_seen < config.positional_skip {
            positionals_seen += 1;
            index += 1;
            continue;
        }
        positionals_seen += 1;
        if arg_type_is_unsafe(index) {
            has_unvalidatable_path_arg = true;
        }
        paths.push(arg.to_owned());
        index += 1;
    }

    ExtractedPaths {
        paths,
        operation_type: config.operation_type,
        has_unvalidatable_path_arg,
        optional_write: config.optional_write,
    }
}

// ============================================================================
// checkPathConstraints (`pathValidation.ts:1528`)
// ============================================================================

/// `checkPathConstraints`.
///
/// Two passes on purpose: a deny on statement 2 must beat an ask on statement
/// 1, so the loop never returns the first ask immediately.
pub(crate) fn check_path_constraints(
    parsed: &Value,
    cwd: &str,
    working_directories: &[String],
    compound_command_has_cd: bool,
    deps: &PowerShellPathValidationDeps<'_>,
) -> PermissionResult {
    // No AST (or a failed parse) => legacy's `parsed.valid === false` branch.
    if !flag(parsed, "valid") {
        return PermissionResult::passthrough("Cannot validate paths for unparsed command");
    }

    let mut first_ask: Option<PermissionResult> = None;
    for statement in array(parsed, "statements") {
        let result = check_path_constraints_for_statement(
            statement,
            working_directories,
            cwd,
            compound_command_has_cd,
            deps,
        );
        if result.behavior == PermissionBehavior::Deny {
            return result;
        }
        if result.behavior == PermissionBehavior::Ask && first_ask.is_none() {
            first_ask = Some(result);
        }
    }

    first_ask.unwrap_or_else(|| {
        PermissionResult::passthrough("All path constraints validated successfully")
    })
}

/// `checkPathConstraintsForStatement`.
fn check_path_constraints_for_statement(
    statement: &Value,
    working_directories: &[String],
    cwd: &str,
    compound_command_has_cd: bool,
    deps: &PowerShellPathValidationDeps<'_>,
) -> PermissionResult {
    let mut first_ask: Option<PermissionResult> = None;

    // SECURITY (BashTool parity): a cwd change in ANY statement makes every
    // relative path in this statement resolve against a stale cwd. Legacy
    // refuses READS too (finding #27); deny matching below still runs.
    if compound_command_has_cd {
        first_ask = Some(PermissionResult {
            behavior: PermissionBehavior::Ask,
            message: Some(
                "Compound command changes working directory (Set-Location/Push-Location/Pop-Location/New-PSDrive) — relative paths cannot be validated against the original cwd and require manual approval"
                    .to_owned(),
            ),
            decision_reason: Some(PermissionDecisionReason::Other {
                reason: "Compound command contains cd with path operation — manual approval required to prevent path resolution bypass"
                    .to_owned(),
            }),
            suggestions: None,
            updated_input: None,
            blocked_path: None,
        });
    }

    let mut has_expression_pipeline_source = false;
    let mut pipeline_source_text: Option<String> = None;

    for command in array(statement, "commands") {
        if text(command, "elementType") != "CommandAst" {
            has_expression_pipeline_source = true;
            pipeline_source_text = Some(text(command, "text").to_owned());
            continue;
        }

        let extracted = extract_paths_from_command(command, deps);
        let canonical = resolve_to_canonical(text(command, "name"));

        // A downstream cmdlet receiving a piped path cannot be validated. A
        // deny rule on the source text still fires first (finding #23).
        if has_expression_pipeline_source {
            if let Some(source_text) = pipeline_source_text.as_deref() {
                let stripped = strip_surrounding_quote(source_text);
                if let Some((resolved, rule)) =
                    check_deny_rule_for_guessed_path(&stripped, cwd, extracted.operation_type, deps)
                {
                    return PermissionResult {
                        behavior: PermissionBehavior::Deny,
                        message: Some(format!(
                            "{canonical} targeting '{resolved}' was blocked by a deny rule"
                        )),
                        decision_reason: Some(PermissionDecisionReason::Rule { rule }),
                        suggestions: None,
                        updated_input: None,
                        blocked_path: None,
                    };
                }
            }
            if first_ask.is_none() {
                first_ask = Some(PermissionResult {
                    behavior: PermissionBehavior::Ask,
                    message: Some(format!(
                        "{canonical} receives its path from a pipeline expression source that cannot be statically validated and requires manual approval"
                    )),
                    decision_reason: None,
                    suggestions: None,
                    updated_input: None,
                    blocked_path: None,
                });
            }
            // Fall through: deny rules on extracted paths still run.
        }

        // Complex argument types (array literal, subexpression, unknown
        // parameter) cannot be statically validated.
        if extracted.has_unvalidatable_path_arg && first_ask.is_none() {
            first_ask = Some(PermissionResult {
                behavior: PermissionBehavior::Ask,
                message: Some(format!(
                    "{canonical} uses a parameter or complex path expression (array literal, subexpression, unknown parameter, etc.) that cannot be statically validated and requires manual approval"
                )),
                decision_reason: None,
                suggestions: None,
                updated_input: None,
                blocked_path: None,
            });
        }

        // A write cmdlet that extracted no target is not optimistically safe.
        if extracted.operation_type != FileOperationType::Read
            && !extracted.optional_write
            && extracted.paths.is_empty()
            && cmdlet_path_config(&canonical).is_some()
        {
            if first_ask.is_none() {
                first_ask = Some(PermissionResult {
                    behavior: PermissionBehavior::Ask,
                    message: Some(format!(
                        "{canonical} is a write operation but no target path could be determined; requires manual approval"
                    )),
                    decision_reason: None,
                    suggestions: None,
                    updated_input: None,
                    blocked_path: None,
                });
            }
            continue;
        }

        let is_removal = canonical == "remove-item";
        for file_path in &extracted.paths {
            // Hard-deny removal of system-critical paths (Bash parity). The RAW
            // path is checked first because safeResolvePath would canonicalise
            // `C:/` and defeat the string comparisons.
            if is_removal
                && is_dangerous_removal_raw_path(
                    file_path,
                    &(deps.homedir)(),
                    deps.platform_windows,
                )
            {
                return dangerous_removal_deny(file_path);
            }

            let result = validate_path(file_path, cwd, extracted.operation_type, deps);

            if is_removal && is_dangerous_removal_path(&result.resolved_path, &(deps.homedir)()) {
                return dangerous_removal_deny(&result.resolved_path);
            }

            if !result.allowed && first_ask.is_none() {
                first_ask = Some(blocked_path_result(
                    &canonical,
                    &result,
                    extracted.operation_type,
                    working_directories,
                    deps,
                ));
            }
            // A deny rule is categorical: return it immediately.
            if !result.allowed
                && matches!(
                    result.decision_reason,
                    Some(PermissionDecisionReason::Rule { .. })
                )
            {
                return blocked_path_result(
                    &canonical,
                    &result,
                    extracted.operation_type,
                    working_directories,
                    deps,
                );
            }
        }
    }

    // Nested commands from control flow.
    for command in array(statement, "nestedCommands") {
        let extracted = extract_paths_from_command(command, deps);
        let canonical = resolve_to_canonical(text(command, "name"));

        if extracted.has_unvalidatable_path_arg && first_ask.is_none() {
            first_ask = Some(PermissionResult {
                behavior: PermissionBehavior::Ask,
                message: Some(format!(
                    "{canonical} uses a parameter or complex path expression (array literal, subexpression, unknown parameter, etc.) that cannot be statically validated and requires manual approval"
                )),
                decision_reason: None,
                suggestions: None,
                updated_input: None,
                blocked_path: None,
            });
        }

        if extracted.operation_type != FileOperationType::Read
            && !extracted.optional_write
            && extracted.paths.is_empty()
            && cmdlet_path_config(&canonical).is_some()
        {
            if first_ask.is_none() {
                first_ask = Some(PermissionResult {
                    behavior: PermissionBehavior::Ask,
                    message: Some(format!(
                        "{canonical} is a write operation but no target path could be determined; requires manual approval"
                    )),
                    decision_reason: None,
                    suggestions: None,
                    updated_input: None,
                    blocked_path: None,
                });
            }
            continue;
        }

        let is_removal = canonical == "remove-item";
        for file_path in &extracted.paths {
            if is_removal
                && is_dangerous_removal_raw_path(
                    file_path,
                    &(deps.homedir)(),
                    deps.platform_windows,
                )
            {
                return dangerous_removal_deny(file_path);
            }

            let result = validate_path(file_path, cwd, extracted.operation_type, deps);

            if is_removal && is_dangerous_removal_path(&result.resolved_path, &(deps.homedir)()) {
                return dangerous_removal_deny(&result.resolved_path);
            }

            if !result.allowed && first_ask.is_none() {
                first_ask = Some(blocked_path_result(
                    &canonical,
                    &result,
                    extracted.operation_type,
                    working_directories,
                    deps,
                ));
            }
            if !result.allowed
                && matches!(
                    result.decision_reason,
                    Some(PermissionDecisionReason::Rule { .. })
                )
            {
                return blocked_path_result(
                    &canonical,
                    &result,
                    extracted.operation_type,
                    working_directories,
                    deps,
                );
            }
        }

        // Belt-and-suspenders: a control-flow statement whose pipeline source
        // cannot be validated asks even if the path loop produced nothing.
        if has_expression_pipeline_source && first_ask.is_none() {
            first_ask = Some(PermissionResult {
                behavior: PermissionBehavior::Ask,
                message: Some(format!(
                    "{canonical} appears inside a control-flow or chain statement where piped expression sources cannot be statically validated and requires manual approval"
                )),
                decision_reason: None,
                suggestions: None,
                updated_input: None,
                blocked_path: None,
            });
        }
    }

    // Redirections on nested commands (`&&` / `||` chains).
    for command in array(statement, "nestedCommands") {
        for redirection in array(command, "redirections") {
            if flag(redirection, "isMerging") {
                continue;
            }
            let target = text(redirection, "target");
            if target.is_empty() || is_null_redirection_target(target) {
                continue;
            }
            let result = validate_path(target, cwd, FileOperationType::Create, deps);
            if !result.allowed {
                let message =
                    redirection_blocked_message(&result.resolved_path, working_directories);
                if matches!(
                    result.decision_reason,
                    Some(PermissionDecisionReason::Rule { .. })
                ) {
                    return PermissionResult {
                        behavior: PermissionBehavior::Deny,
                        message: Some(message),
                        decision_reason: result.decision_reason,
                        suggestions: None,
                        updated_input: None,
                        blocked_path: None,
                    };
                }
                if first_ask.is_none() {
                    first_ask = Some(PermissionResult {
                        behavior: PermissionBehavior::Ask,
                        message: Some(message),
                        decision_reason: result.decision_reason,
                        suggestions: Some(vec![serde_json::json!({
                            "type": "addDirectories",
                            "directories": [(deps.get_directory_for_path)(&result.resolved_path)],
                            "destination": "session",
                        })]),
                        updated_input: None,
                        blocked_path: Some(result.resolved_path),
                    });
                }
            }
        }
    }

    // Statement-level file redirections.
    for redirection in array(statement, "redirections") {
        if flag(redirection, "isMerging") {
            continue;
        }
        let target = text(redirection, "target");
        if target.is_empty() || is_null_redirection_target(target) {
            continue;
        }
        let result = validate_path(target, cwd, FileOperationType::Create, deps);
        if !result.allowed {
            let message = redirection_blocked_message(&result.resolved_path, working_directories);
            if matches!(
                result.decision_reason,
                Some(PermissionDecisionReason::Rule { .. })
            ) {
                return PermissionResult {
                    behavior: PermissionBehavior::Deny,
                    message: Some(message),
                    decision_reason: result.decision_reason,
                    suggestions: None,
                    updated_input: None,
                    blocked_path: None,
                };
            }
            if first_ask.is_none() {
                first_ask = Some(PermissionResult {
                    behavior: PermissionBehavior::Ask,
                    message: Some(message),
                    decision_reason: result.decision_reason,
                    suggestions: Some(vec![serde_json::json!({
                        "type": "addDirectories",
                        "directories": [(deps.get_directory_for_path)(&result.resolved_path)],
                        "destination": "session",
                    })]),
                    updated_input: None,
                    blocked_path: Some(result.resolved_path),
                });
            }
        }
    }

    first_ask.unwrap_or_else(|| {
        PermissionResult::passthrough("All path constraints validated successfully")
    })
}

/// The `!allowed` branch shared by the main and nested path loops: message,
/// deny-vs-ask precedence, and the suggestion list.
fn blocked_path_result(
    canonical: &str,
    result: &ResolvedPathCheckResult,
    operation: FileOperationType,
    working_directories: &[String],
    deps: &PowerShellPathValidationDeps<'_>,
) -> PermissionResult {
    let message = match &result.decision_reason {
        Some(PermissionDecisionReason::Other { reason })
        | Some(PermissionDecisionReason::SafetyCheck { reason, .. }) => reason.clone(),
        _ => format!(
            "{canonical} targeting '{}' was blocked. For security, Claude Code may only access files in the allowed working directories for this session: {}.",
            result.resolved_path,
            format_directory_list(working_directories)
        ),
    };

    if matches!(
        result.decision_reason,
        Some(PermissionDecisionReason::Rule { .. })
    ) {
        return PermissionResult {
            behavior: PermissionBehavior::Deny,
            message: Some(message),
            decision_reason: result.decision_reason.clone(),
            suggestions: None,
            updated_input: None,
            blocked_path: None,
        };
    }

    let directory = (deps.get_directory_for_path)(&result.resolved_path);
    let mut suggestions: Vec<Value> = Vec::new();
    if operation == FileOperationType::Read {
        if let Some(suggestion) = (deps.create_read_rule_suggestion)(&directory) {
            suggestions.push(suggestion);
        }
    } else {
        suggestions.push(serde_json::json!({
            "type": "addDirectories",
            "directories": [directory],
            "destination": "session",
        }));
    }
    if matches!(
        operation,
        FileOperationType::Write | FileOperationType::Create
    ) {
        suggestions.push(serde_json::json!({
            "type": "setMode",
            "mode": "acceptEdits",
            "destination": "session",
        }));
    }

    PermissionResult {
        behavior: PermissionBehavior::Ask,
        message: Some(message),
        decision_reason: result.decision_reason.clone(),
        suggestions: Some(suggestions),
        updated_input: None,
        blocked_path: Some(result.resolved_path.clone()),
    }
}

/// `hasCdSubCommand` (`powershellPermissions.ts:1127-1129`):
/// `allSubCommands.length > 1 && some(isCwdChangingCmdlet)`, where
/// `allSubCommands` (`:539-605`) holds only `CommandAst` elements from
/// statements and their nested commands. A standalone `Set-Location` is not a
/// TOCTOU risk (bug #25), so the length gate is load-bearing.
pub(crate) fn has_cd_sub_command(parsed: &Value, platform_windows: bool) -> bool {
    let mut count = 0usize;
    let mut has_cd = false;
    let mut scan = |command: &Value| {
        if text(command, "elementType") != "CommandAst" {
            return;
        }
        count += 1;
        if crate::tools::powershell_readonly_validation::is_cwd_changing_cmdlet(
            text(command, "name"),
            platform_windows,
        ) {
            has_cd = true;
        }
    };
    for statement in array(parsed, "statements") {
        for command in array(statement, "commands") {
            scan(command);
        }
        for command in array(statement, "nestedCommands") {
            scan(command);
        }
    }
    count > 1 && has_cd
}

// ============================================================================
// getFileRedirections (`parser.ts:1713`)
// ============================================================================

/// `getFileRedirections(parsed).length > 0` — the decision that sits between
/// the read-only allow and `checkPermissionMode` in
/// `powershellToolHasPermission` (`powershellPermissions.ts:1332-1342`).
///
/// `getAllRedirections` (`parser.ts:1507`) reads statement redirections plus
/// nested-command redirections. Direct command redirections are not included
/// there; the parser mirrors them onto the statement, and this port relies on
/// that same shape.
pub(crate) fn has_file_redirections(parsed: &Value) -> bool {
    let check = |redirections: &[Value]| -> bool {
        redirections.iter().any(|redirection| {
            !flag(redirection, "isMerging") && {
                let target = text(redirection, "target");
                !target.is_empty() && !is_null_redirection_target(target)
            }
        })
    };
    for statement in array(parsed, "statements") {
        if check(array(statement, "redirections")) {
            return true;
        }
        for command in array(statement, "nestedCommands") {
            if check(array(command, "redirections")) {
                return true;
            }
        }
    }
    false
}

// ============================================================================
// Tests
// ============================================================================

























































































































































































































































































































































































































































































































































































































































 
