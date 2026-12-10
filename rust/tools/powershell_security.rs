//! Port of `src/tools/PowerShellTool/powershellSecurity.ts` (1038 lines) — the
//! 24-validator security battery behind `powershellCommandIsSafe`, the entry
//! point the PowerShell permission engine calls for every command.
//!
//! Structure is deliberately the legacy one: a list of validators, each
//! returning `passthrough` or `ask` (legacy never returns `allow` — the union
//! is preserved for shape parity), walked in the literal order of
//! `validators[]` (`powershellSecurity.ts:1054-1079`), first `ask` wins. The
//! order is load-bearing: it decides WHICH message the user sees when several
//! checks would fire, and the corpus pins that (e.g. `cradle-pipe` reports
//! Invoke-Expression, not "downloads and executes remote code", because
//! `checkInvokeExpression` runs first).
//!
//! The whole battery is AST-based (`powershellSecurity.ts:1-9`): with
//! `parsed.valid == false` nothing matches and the entry point short-circuits
//! to `ask` with `Could not parse command for security analysis`.
//!
//! Faithfulness notes, each pinned by a corpus case in
//! [`super::powershell_security_corpus`]:
//!
//! * **Case folding.** Legacy calls `String.prototype.toLowerCase()` and then
//!   does exact `Set`/`Map` lookups, so every comparison here goes through
//!   [`js_to_lowercase`] (Rust's `str::to_lowercase`, which implements the same
//!   Unicode *full* mappings — e.g. U+212A KELVIN SIGN → `k`, U+0130 → `i̇`).
//!   `eq_ignore_ascii_case` is never used: it would disagree with legacy on
//!   non-ASCII input, and the corpus carries those cases (`pwsh-case`,
//!   `saps-kelvin`, `pwsh-nonascii`, `saps-colon-fold-runas`).
//! * **`psExeHasParamAbbreviation`** (`powershellSecurity.ts:83`) is the
//!   legacy wrapper that re-runs `commandHasArgAbbreviation` over args whose
//!   leading character is one of the four alternative parameter prefixes
//!   (`/`, en-dash, em-dash, horizontal bar) after normalizing it to `-`. It
//!   applies to EVERY cmdlet parameter check, not just pwsh.exe argv
//!   (`powershellSecurity.ts:74-82`), so every param predicate here uses
//!   [`ps_exe_has_param_abbreviation`].
//! * The legacy `/^[-–—―/]v[a-z]*:/i` and
//!   `/^[-–—―/]v[a-z]*:['"` ]*runas['"` ]*$/i` patterns
//!   (`powershellSecurity.ts:584`, `:601`) are evaluated by hand-rolled char
//!   scans ([`verb_colon_prefix`], [`matches_verb_runas`]) rather than the
//!   `regex` crate: the classes contain `/` and backtick, the fold semantics of
//!   `[a-z]` under `/i` must match ECMAScript's canonicalization exactly, and a
//!   scan is auditable line-by-line against the pattern.
//! * `args[i + 1] !== undefined` and `cmd.elementTypes?.[i + 1]` index the
//!   **aligned** `args` / `elementTypes` arrays, where `elementTypes[0]` is the
//!   command name — see [`PsCommandElement::element_type_at`].
//! * The legacy analytics/logging absent from this module: nothing here logs.
//!
//! Not ported (not this module's surface): the caller that produces
//! [`PsParsed`] (the pwsh-spawning `PARSE_SCRIPT_BODY` half of
//! [`super::powershell_ast`]), and `powershellPermissions.ts`, which composes
//! this result with the allowlist gate.

use super::powershell_ast::{
    CommandElementType, PipelineElementType, PsCommandElement, PsParsed,
    command_has_arg_abbreviation, common_aliases, derive_security_flags, get_all_commands,
    get_variables_by_scope, has_command_named,
};
use super::powershell_clm_types::is_clm_allowed_type;
use serde::{Deserialize, Serialize};

// ============================================================================
// Result type — `PowerShellSecurityResult` (`powershellSecurity.ts:30-33`)
// ============================================================================

/// Legacy `behavior` union. `allow` exists in the type but no validator in
/// this file ever produces it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PsSecurityBehavior {
    Passthrough,
    Ask,
    Allow,
}

/// `PowerShellSecurityResult` (`powershellSecurity.ts:30`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PsSecurityResult {
    pub behavior: PsSecurityBehavior,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl PsSecurityResult {
    fn passthrough() -> Self {
        Self {
            behavior: PsSecurityBehavior::Passthrough,
            message: None,
        }
    }

    fn ask(message: impl Into<String>) -> Self {
        Self {
            behavior: PsSecurityBehavior::Ask,
            message: Some(message.into()),
        }
    }
}

/// `String.prototype.toLowerCase()` — full Unicode mappings, matching Rust's
/// `str::to_lowercase` (see the module doc for the divergences the corpus
/// rules out).
fn js_to_lowercase(text: &str) -> String {
    text.to_lowercase()
}

fn char_first(text: &str) -> Option<char> {
    text.chars().next()
}

/// `s.length > 0 && SET.has(s[0])` with JS's UTF-16-first-code-unit read.
/// Astral characters make JS see a lone surrogate (never in these sets), and
/// `chars().next()` sees the whole char (also never in these sets), so the two
/// agree for every input.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn starts_with_any(text: &str, set: &[char]) -> bool {
    char_first(text).is_some_and(|c| set.contains(&c))
}

// ============================================================================
// PowerShell executables (`powershellSecurity.ts:35-57`)
// ============================================================================

/// `POWERSHELL_EXECUTABLES` (`powershellSecurity.ts:35`).
pub const POWERSHELL_EXECUTABLES: [&str; 4] = ["pwsh", "pwsh.exe", "powershell", "powershell.exe"];

/// `isPowerShellExecutable` (`powershellSecurity.ts:46`): the lowercase name,
/// or the basename after the last `/` or `\`.
pub fn is_power_shell_executable(name: &str) -> bool {
    let lower = js_to_lowercase(name);
    if POWERSHELL_EXECUTABLES.contains(&lower.as_str()) {
        return true;
    }
    // `Math.max(lower.lastIndexOf('/'), lower.lastIndexOf('\\'))` — the later of
    // the two separators. `rfind(['/', '\\'])` returns a BYTE index and both
    // separators are ASCII, so `split_at(idx + 1)` is the right slice.
    match lower.rfind(['/', '\\']) {
        Some(index) => {
            let (_, rest) = lower.split_at(index + 1);
            POWERSHELL_EXECUTABLES.contains(&rest)
        }
        None => false,
    }
}

/// `PS_ALT_PARAM_PREFIXES` (`powershellSecurity.ts:67`) — the characters
/// `psExeHasParamAbbreviation` normalizes to `-` before re-checking.
pub const PS_ALT_PARAM_PREFIXES: [char; 4] = ['/', '\u{2013}', '\u{2014}', '\u{2015}'];

/// `psExeHasParamAbbreviation` (`powershellSecurity.ts:83`): the plain
/// abbreviation check, then the same check over a synthetic command whose args
/// had an alternative parameter prefix rewritten to `-`.
pub fn ps_exe_has_param_abbreviation(
    cmd: &PsCommandElement,
    full_param: &str,
    min_prefix: &str,
) -> bool {
    if command_has_arg_abbreviation(cmd, full_param, min_prefix) {
        return true;
    }
    let normalized_args: Vec<String> = cmd
        .args
        .iter()
        .map(|a| match char_first(a) {
            Some(c) if PS_ALT_PARAM_PREFIXES.contains(&c) => {
                let mut chars = a.chars();
                chars.next();
                format!("-{}", chars.as_str())
            }
            _ => a.clone(),
        })
        .collect();
    let normalized = PsCommandElement {
        args: normalized_args,
        ..cmd.clone()
    };
    command_has_arg_abbreviation(&normalized, full_param, min_prefix)
}

/// `DOWNLOADER_NAMES` (`powershellSecurity.ts:216`).
pub const DOWNLOADER_NAMES: [&str; 6] = [
    "invoke-webrequest",
    "iwr",
    "invoke-restmethod",
    "irm",
    "new-object",
    "start-bitstransfer",
];

/// `isDownloader` (`powershellSecurity.ts:225`).
pub fn is_downloader(name: &str) -> bool {
    let lower = js_to_lowercase(name);
    DOWNLOADER_NAMES.contains(&lower.as_str())
}

/// `isIex` (`powershellSecurity.ts:229`).
pub fn is_iex(name: &str) -> bool {
    let lower = js_to_lowercase(name);
    lower == "invoke-expression" || lower == "iex"
}

/// `COMMON_ALIASES[lower] ?? lower`, lowercased — the `resolved` every
/// alias-aware validator computes (`powershellSecurity.ts:457`, `:504`).
fn resolve_to_canonical(lower_name: &str) -> String {
    common_aliases()
        .get(lower_name)
        .map(|target| js_to_lowercase(target))
        .unwrap_or_else(|| lower_name.to_string())
}

// ============================================================================
// Validators 1-8
// ============================================================================

/// `checkInvokeExpression` (`powershellSecurity.ts:106`).
pub fn check_invoke_expression(parsed: &PsParsed) -> PsSecurityResult {
    if has_command_named(parsed, "Invoke-Expression") {
        return PsSecurityResult::ask(
            "Command uses Invoke-Expression which can execute arbitrary code",
        );
    }
    PsSecurityResult::passthrough()
}

/// `checkDynamicCommandName` (`powershellSecurity.ts:143`): an allowlist on
/// `elementTypes[0] === 'StringConstant'` for every `CommandAst` element —
/// absent detail fails open (`powershellSecurity.ts:138-141`).
pub fn check_dynamic_command_name(parsed: &PsParsed) -> PsSecurityResult {
    for cmd in get_all_commands(parsed) {
        if cmd.element_type != PipelineElementType::CommandAst {
            continue;
        }
        match cmd.element_type_at(0) {
            Some(CommandElementType::StringConstant) | None => {}
            Some(_) => {
                return PsSecurityResult::ask(
                    "Command name is a dynamic expression which cannot be statically validated",
                );
            }
        }
    }
    PsSecurityResult::passthrough()
}

/// `checkEncodedCommand` (`powershellSecurity.ts:166`).
pub fn check_encoded_command(parsed: &PsParsed) -> PsSecurityResult {
    for cmd in get_all_commands(parsed) {
        if is_power_shell_executable(&cmd.name)
            && ps_exe_has_param_abbreviation(cmd, "-encodedcommand", "-e")
        {
            return PsSecurityResult::ask("Command uses encoded parameters which obscure intent");
        }
    }
    PsSecurityResult::passthrough()
}

/// `checkPwshCommandOrFile` (`powershellSecurity.ts:192`): ANY PowerShell
/// executable in command position, not just with `-Command`/`-File`.
pub fn check_pwsh_command_or_file(parsed: &PsParsed) -> PsSecurityResult {
    for cmd in get_all_commands(parsed) {
        if is_power_shell_executable(&cmd.name) {
            return PsSecurityResult::ask(
                "Command spawns a nested PowerShell process which cannot be validated",
            );
        }
    }
    PsSecurityResult::passthrough()
}

/// `checkDownloadCradles` (`powershellSecurity.ts:234`): the per-statement
/// piped cradle first, then the cross-statement split cradle.
pub fn check_download_cradles(parsed: &PsParsed) -> PsSecurityResult {
    for statement in &parsed.statements {
        let cmds = &statement.commands;
        if cmds.len() < 2 {
            continue;
        }
        let has_downloader = cmds.iter().any(|c| is_downloader(&c.name));
        let has_iex = cmds.iter().any(|c| is_iex(&c.name));
        if has_downloader && has_iex {
            return PsSecurityResult::ask("Command downloads and executes remote code");
        }
    }

    let all = get_all_commands(parsed);
    if all.iter().any(|c| is_downloader(&c.name)) && all.iter().any(|c| is_iex(&c.name)) {
        return PsSecurityResult::ask("Command downloads and executes remote code");
    }

    PsSecurityResult::passthrough()
}

/// `checkDownloadUtilities` (`powershellSecurity.ts:276`) — standalone LOLBAS
/// downloaders.
pub fn check_download_utilities(parsed: &PsParsed) -> PsSecurityResult {
    for cmd in get_all_commands(parsed) {
        let lower = js_to_lowercase(&cmd.name);
        if lower == "start-bitstransfer" {
            return PsSecurityResult::ask("Command downloads files via BITS transfer");
        }
        if lower == "certutil" || lower == "certutil.exe" {
            let has_urlcache = cmd.args.iter().any(|a| {
                let la = js_to_lowercase(a);
                la == "-urlcache" || la == "/urlcache"
            });
            if has_urlcache {
                return PsSecurityResult::ask("Command uses certutil to download from a URL");
            }
        }
        if lower == "bitsadmin" || lower == "bitsadmin.exe" {
            if cmd.args.iter().any(|a| js_to_lowercase(a) == "/transfer") {
                return PsSecurityResult::ask("Command downloads files via BITS transfer");
            }
        }
    }
    PsSecurityResult::passthrough()
}

/// `checkAddType` (`powershellSecurity.ts:321`).
pub fn check_add_type(parsed: &PsParsed) -> PsSecurityResult {
    if has_command_named(parsed, "Add-Type") {
        return PsSecurityResult::ask("Command compiles and loads .NET code");
    }
    PsSecurityResult::passthrough()
}

/// `checkComObject` (`powershellSecurity.ts:343`) — `-ComObject` in any
/// abbreviation or alternative-prefix form, plus the `-TypeName` extraction
/// that closes the string-arg CLM hole (`powershellSecurity.ts:361-365`).
pub fn check_com_object(parsed: &PsParsed) -> PsSecurityResult {
    for cmd in get_all_commands(parsed) {
        if js_to_lowercase(&cmd.name) != "new-object" {
            continue;
        }
        if ps_exe_has_param_abbreviation(cmd, "-comobject", "-com") {
            return PsSecurityResult::ask(
                "Command instantiates a COM object which may have execution capabilities",
            );
        }
        let type_name = extract_new_object_type_name(cmd);
        if let Some(name) = type_name {
            if !is_clm_allowed_type(&name) {
                return PsSecurityResult::ask(format!(
                    "New-Object instantiates .NET type '{name}' outside the ConstrainedLanguage allowlist"
                ));
            }
        }
    }
    PsSecurityResult::passthrough()
}

/// The `-TypeName` resolution loop of `checkComObject`
/// (`powershellSecurity.ts:365-420`): colon-bound `-t*`, space-separated
/// `-t* <value>`, then the positional-0 scan that skips value/switch params.
fn extract_new_object_type_name(cmd: &PsCommandElement) -> Option<String> {
    for i in 0..cmd.args.len() {
        let a = &cmd.args[i];
        let lower = js_to_lowercase(a);
        // Colon-bound form: -TypeName:Foo.Bar (`-t` prefix, then `:`).
        if lower.starts_with("-t") && lower.contains(':') {
            // `a.indexOf(':')` — first colon anywhere in the raw arg.
            if let Some(colon_idx) = a.find(':') {
                let param_part = &lower[..colon_idx];
                if "-typename".starts_with(param_part) {
                    return Some(a[colon_idx + 1..].to_string());
                }
            }
        }
        // Space-separated form: -TypeName Foo.Bar
        if lower.starts_with("-t")
            && "-typename".starts_with(&lower)
            && cmd.args.get(i + 1).is_some()
        {
            return Some(cmd.args[i + 1].clone());
        }
    }

    // Positional-0 binds to -TypeName; skip over named params first.
    // New-Object named params that consume a following value argument
    // (`powershellSecurity.ts:394`).
    const VALUE_PARAMS: [&str; 3] = ["-argumentlist", "-comobject", "-property"];
    // Switch params, no value argument (`powershellSecurity.ts:396`).
    const SWITCH_PARAMS: [&str; 1] = ["-strict"];
    let mut i = 0usize;
    while i < cmd.args.len() {
        let a = &cmd.args[i];
        if a.starts_with('-') {
            let lower = js_to_lowercase(a);
            // -TypeName variants are handled by the loop above.
            if lower.starts_with("-t") && "-typename".starts_with(&lower) {
                i += 2; // skip the value too
                continue;
            }
            // Colon-bound -Param:Value is a single token.
            if lower.contains(':') {
                i += 1;
                continue;
            }
            if SWITCH_PARAMS.contains(&lower.as_str()) {
                i += 1;
                continue;
            }
            if VALUE_PARAMS.contains(&lower.as_str()) {
                i += 2; // skip the value too
                continue;
            }
            // Unknown param — skip conservatively.
            i += 1;
            continue;
        }
        return Some(a.clone());
    }
    None
}

// ============================================================================
// Validators 9-14
// ============================================================================

/// `checkDangerousFilePathExecution` (`powershellSecurity.ts:452`).
pub fn check_dangerous_file_path_execution(parsed: &PsParsed) -> PsSecurityResult {
    for cmd in get_all_commands(parsed) {
        let lower = js_to_lowercase(&cmd.name);
        let resolved = resolve_to_canonical(&lower);
        if !filepath_execution_cmdlets().contains(&resolved.as_str()) {
            continue;
        }
        if ps_exe_has_param_abbreviation(cmd, "-filepath", "-f")
            || ps_exe_has_param_abbreviation(cmd, "-literalpath", "-l")
        {
            return PsSecurityResult::ask(format!(
                "{} -FilePath executes an arbitrary script file",
                cmd.name
            ));
        }
        // Positional binding: any non-dash StringConstant may bind to -FilePath.
        for i in 0..cmd.args.len() {
            let arg_type = cmd.element_type_at(i + 1);
            let arg = cmd.args.get(i);
            if arg_type == Some(CommandElementType::StringConstant)
                && arg.is_some_and(|a| !a.is_empty() && !a.starts_with('-'))
            {
                return PsSecurityResult::ask(format!(
                    "{} with positional string argument binds to -FilePath and executes a script file",
                    cmd.name
                ));
            }
        }
    }
    PsSecurityResult::passthrough()
}

/// `FILEPATH_EXECUTION_CMDLETS` (`utils/powershell/dangerousCmdlets.ts:17`).
pub fn filepath_execution_cmdlets() -> [&'static str; 4] {
    [
        "invoke-command",
        "start-job",
        "start-threadjob",
        "register-scheduledjob",
    ]
}

/// `checkForEachMemberName` (`powershellSecurity.ts:499`).
pub fn check_for_each_member_name(parsed: &PsParsed) -> PsSecurityResult {
    for cmd in get_all_commands(parsed) {
        let lower = js_to_lowercase(&cmd.name);
        let resolved = resolve_to_canonical(&lower);
        if resolved != "foreach-object" {
            continue;
        }
        if ps_exe_has_param_abbreviation(cmd, "-membername", "-m") {
            return PsSecurityResult::ask(
                "ForEach-Object -MemberName invokes methods by string name which cannot be validated",
            );
        }
        for i in 0..cmd.args.len() {
            let arg_type = cmd.element_type_at(i + 1);
            let arg = cmd.args.get(i);
            if arg_type == Some(CommandElementType::StringConstant)
                && arg.is_some_and(|a| !a.is_empty() && !a.starts_with('-'))
            {
                return PsSecurityResult::ask(
                    "ForEach-Object with positional string argument binds to -MemberName and invokes methods by name",
                );
            }
        }
    }
    PsSecurityResult::passthrough()
}

/// `checkStartProcess` (`powershellSecurity.ts:550`) — `-Verb RunAs` in space,
/// colon, children and regex forms, plus any PS-executable launch target.
pub fn check_start_process(parsed: &PsParsed) -> PsSecurityResult {
    for cmd in get_all_commands(parsed) {
        let lower = js_to_lowercase(&cmd.name);
        if lower != "start-process" && lower != "saps" && lower != "start" {
            continue;
        }
        // Vector 1a: space syntax.
        if ps_exe_has_param_abbreviation(cmd, "-Verb", "-v")
            && cmd.args.iter().any(|a| js_to_lowercase(a) == "runas")
        {
            return PsSecurityResult::ask("Command requests elevated privileges");
        }
        // Vector 1b(i): structural children[] match.
        for i in 0..cmd.args.len() {
            let arg_clean = cmd.args[i].replace('`', "");
            if !verb_colon_prefix(&arg_clean) {
                continue;
            }
            let Some(kids) = cmd.children_for(i) else {
                continue;
            };
            for child in kids {
                let normalized: String = child
                    .text
                    .chars()
                    .filter(|c| !matches!(c, '\'' | '"' | '`') && !js_is_whitespace(*c))
                    .collect();
                if js_to_lowercase(&normalized) == "runas" {
                    return PsSecurityResult::ask("Command requests elevated privileges");
                }
            }
        }
        // Vector 1b(ii): regex fallback.
        if cmd.args.iter().any(|a| {
            let clean = a.replace('`', "");
            matches_verb_runas(&clean)
        }) {
            return PsSecurityResult::ask("Command requests elevated privileges");
        }
        // Vector 2: launching a PowerShell executable.
        for arg in &cmd.args {
            let stripped = strip_outer_quotes(arg);
            if is_power_shell_executable(&stripped) {
                return PsSecurityResult::ask(
                    "Start-Process launches a nested PowerShell process which cannot be validated",
                );
            }
        }
    }
    PsSecurityResult::passthrough()
}

/// `arg.replace(/^['"]|['"]$/g, '')` (`powershellSecurity.ts:622`) — one
/// optional leading and one optional trailing quote character.
fn strip_outer_quotes(arg: &str) -> String {
    let mut chars: Vec<char> = arg.chars().collect();
    if chars.first().is_some_and(|c| matches!(c, '\'' | '"')) {
        chars.remove(0);
    }
    if chars.last().is_some_and(|c| matches!(c, '\'' | '"')) {
        chars.pop();
    }
    chars.into_iter().collect()
}

/// ECMAScript `\s` inside a regex without the `u` flag:
/// `[\t\n\v\f\r    -     　﻿]`.
fn js_is_whitespace(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{000B}' | '\u{000C}' | '\r' | ' ' | '\u{00A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// Would `/^[-–—―/]v[a-z]*:/i` match `arg_clean`
/// (`powershellSecurity.ts:584`)? Case-insensitively: a parameter dash, a
/// literal `v`, zero or more `a-z` letters, then a colon.
fn verb_colon_prefix(arg_clean: &str) -> bool {
    let chars: Vec<char> = arg_clean.chars().collect();
    let Some(&first) = chars.first() else {
        return false;
    };
    if !matches!(first, '-' | '\u{2013}' | '\u{2014}' | '\u{2015}' | '/') {
        return false;
    }
    let Some(&second) = chars.get(1) else {
        return false;
    };
    if !fold_eq(second, 'v') {
        return false;
    }
    let mut i = 2usize;
    while i < chars.len() && ascii_letter_fold_in_range(chars[i], 'a', 'z') {
        i += 1;
    }
    // `.*` is greedy but the pattern is fully anchored up to the colon, so the
    // maximal run is the only candidate: the next char must be the colon.
    chars.get(i) == Some(&':')
}

/// Would `/^[-–—―/]v[a-z]*:['"` ]*runas['"` ]*$/i` match
/// (`powershellSecurity.ts:601`)?
fn matches_verb_runas(clean: &str) -> bool {
    let chars: Vec<char> = clean.chars().collect();
    let mut i = 0usize;
    let step_prefix = |i: &mut usize| -> bool {
        let Some(&first) = chars.get(*i) else {
            return false;
        };
        if !matches!(first, '-' | '\u{2013}' | '\u{2014}' | '\u{2015}' | '/') {
            return false;
        }
        *i += 1;
        let Some(&second) = chars.get(*i) else {
            return false;
        };
        if !fold_eq(second, 'v') {
            return false;
        }
        *i += 1;
        while chars
            .get(*i)
            .is_some_and(|c| ascii_letter_fold_in_range(*c, 'a', 'z'))
        {
            *i += 1;
        }
        chars.get(*i) == Some(&':')
    };
    if !step_prefix(&mut i) {
        return false;
    }
    i += 1; // consume the colon
    // `['"` ]*` — quote, double quote, backtick, space. NOTHING ELSE: no tab,
    // no newline (contrast the children[] strip in the same function, whose
    // class does carry `\s`). Backticks are already gone from `clean`, but the
    // class is spelled faithfully anyway.
    let tail_char = |c: char| matches!(c, '\'' | '"' | '`' | ' ');
    let consume_tails = |i: &mut usize| {
        while chars.get(*i).is_some_and(|c| tail_char(*c)) {
            *i += 1;
        }
    };
    consume_tails(&mut i);
    // The literal `runas` — five case-insensitive characters.
    const RUNAS: [char; 5] = ['r', 'u', 'n', 'a', 's'];
    for expected in RUNAS {
        let Some(&got) = chars.get(i) else {
            return false;
        };
        if !fold_eq(got, expected) {
            return false;
        }
        i += 1;
    }
    consume_tails(&mut i);
    i == chars.len()
}

/// Case-insensitive equality for one character against an ASCII lowercase
/// pattern literal, using the ECMAScript rule that actually applies here: with
/// `/i` and no `u` flag, Annex B `CharacterHalfCanonicalize` compares
/// `input.toLowerCase()` (a *string*) against the already-lowercase pattern
/// character. Consequences, each verified against bun in
/// `saps-unicode-fold-verb` / `saps-colon-fold-runas` / `saps-kelvin`:
/// a Kelvin sign U+212A folds to `k`, U+017F (long s) does NOT fold to `s`,
/// and a multi-character mapping (İ → `i̇`) can never equal one pattern char.
fn fold_eq(got: char, expected: char) -> bool {
    debug_assert!(expected.is_ascii_lowercase());
    js_to_lowercase(&got.to_string()) == expected.to_string()
}

/// `[a-z]` under `/i` (`powershellSecurity.ts:584`, `:601`) — same
/// half-canonicalization rule, range-checked on the folded string.
fn ascii_letter_fold_in_range(c: char, lo: char, hi: char) -> bool {
    let folded = js_to_lowercase(&c.to_string());
    let mut chars = folded.chars();
    match (chars.next(), chars.next()) {
        (Some(one), None) => (lo..=hi).contains(&one),
        _ => false,
    }
}

/// `SAFE_SCRIPT_BLOCK_CMDLETS` (`powershellSecurity.ts:639`) — script blocks
/// piped to these are predicates or projections, not arbitrary execution.
/// `foreach-object` is deliberately absent (`powershellSecurity.ts:648-651`).
pub const SAFE_SCRIPT_BLOCK_CMDLETS: [&str; 8] = [
    "where-object",
    "sort-object",
    "select-object",
    "group-object",
    "format-table",
    "format-list",
    "format-wide",
    "format-custom",
];

/// `DANGEROUS_SCRIPT_BLOCK_CMDLETS` (`utils/powershell/dangerousCmdlets.ts:28`).
pub fn dangerous_script_block_cmdlets() -> [&'static str; 10] {
    [
        "invoke-command",
        "invoke-expression",
        "start-job",
        "start-threadjob",
        "register-scheduledjob",
        "register-engineevent",
        "register-objectevent",
        "register-wmievent",
        "new-pssession",
        "enter-pssession",
    ]
}

/// `MODULE_LOADING_CMDLETS` (`utils/powershell/dangerousCmdlets.ts:45`).
pub fn module_loading_cmdlets() -> [&'static str; 7] {
    [
        "import-module",
        "ipmo",
        "install-module",
        "save-module",
        "update-module",
        "install-script",
        "save-script",
    ]
}

/// `checkScriptBlockInjection` (`powershellSecurity.ts:663`).
pub fn check_script_block_injection(parsed: &PsParsed) -> PsSecurityResult {
    let security = derive_security_flags(parsed);
    if !security.has_script_blocks {
        return PsSecurityResult::passthrough();
    }

    for cmd in get_all_commands(parsed) {
        let lower = js_to_lowercase(&cmd.name);
        if dangerous_script_block_cmdlets().contains(&lower.as_str()) {
            return PsSecurityResult::ask(
                "Command contains script block with dangerous cmdlet that may execute arbitrary code",
            );
        }
    }

    // Every command must be a safe script-block consumer (directly or via an
    // alias) or the block is unvalidatable.
    let all_commands_safe = get_all_commands(parsed).iter().all(|cmd| {
        let lower = js_to_lowercase(&cmd.name);
        if SAFE_SCRIPT_BLOCK_CMDLETS.contains(&lower.as_str()) {
            return true;
        }
        match common_aliases().get(lower.as_str()) {
            Some(alias) => SAFE_SCRIPT_BLOCK_CMDLETS.contains(&js_to_lowercase(alias).as_str()),
            None => false,
        }
    });

    if all_commands_safe {
        return PsSecurityResult::passthrough();
    }

    PsSecurityResult::ask("Command contains script block that may execute arbitrary code")
}

// ============================================================================
// Validators 15-24 (the flag-only checks first, then the name sets)
// ============================================================================

/// `checkSubExpressions` (`powershellSecurity.ts:714`).
pub fn check_sub_expressions(parsed: &PsParsed) -> PsSecurityResult {
    if derive_security_flags(parsed).has_sub_expressions {
        return PsSecurityResult::ask("Command contains subexpressions $()");
    }
    PsSecurityResult::passthrough()
}

/// `checkExpandableStrings` (`powershellSecurity.ts:731`).
pub fn check_expandable_strings(parsed: &PsParsed) -> PsSecurityResult {
    if derive_security_flags(parsed).has_expandable_strings {
        return PsSecurityResult::ask(
            "Command contains expandable strings with embedded expressions",
        );
    }
    PsSecurityResult::passthrough()
}

/// `checkSplatting` (`powershellSecurity.ts:746`).
pub fn check_splatting(parsed: &PsParsed) -> PsSecurityResult {
    if derive_security_flags(parsed).has_splatting {
        return PsSecurityResult::ask("Command uses splatting (@variable)");
    }
    PsSecurityResult::passthrough()
}

/// `checkStopParsing` (`powershellSecurity.ts:761`).
pub fn check_stop_parsing(parsed: &PsParsed) -> PsSecurityResult {
    if derive_security_flags(parsed).has_stop_parsing {
        return PsSecurityResult::ask("Command uses stop-parsing token (--%)");
    }
    PsSecurityResult::passthrough()
}

/// `checkMemberInvocations` (`powershellSecurity.ts:776`).
pub fn check_member_invocations(parsed: &PsParsed) -> PsSecurityResult {
    if derive_security_flags(parsed).has_member_invocations {
        return PsSecurityResult::ask("Command invokes .NET methods");
    }
    PsSecurityResult::passthrough()
}

/// `checkTypeLiterals` (`powershellSecurity.ts:801`) — runs after the member
/// check so the more specific "which type" message wins
/// (`powershellSecurity.ts:796-800`).
pub fn check_type_literals(parsed: &PsParsed) -> PsSecurityResult {
    for t in parsed.type_literals.as_deref().unwrap_or(&[]) {
        if !is_clm_allowed_type(t) {
            return PsSecurityResult::ask(format!(
                "Command uses .NET type [{t}] outside the ConstrainedLanguage allowlist"
            ));
        }
    }
    PsSecurityResult::passthrough()
}

/// `checkInvokeItem` (`powershellSecurity.ts:822`).
pub fn check_invoke_item(parsed: &PsParsed) -> PsSecurityResult {
    for cmd in get_all_commands(parsed) {
        let lower = js_to_lowercase(&cmd.name);
        if lower == "invoke-item" || lower == "ii" {
            return PsSecurityResult::ask(
                "Invoke-Item opens files with the default handler (ShellExecute). On executable files this runs arbitrary code.",
            );
        }
    }
    PsSecurityResult::passthrough()
}

/// `SCHEDULED_TASK_CMDLETS` (`powershellSecurity.ts:844`).
pub const SCHEDULED_TASK_CMDLETS: [&str; 4] = [
    "register-scheduledtask",
    "new-scheduledtask",
    "new-scheduledtaskaction",
    "set-scheduledtask",
];

/// `checkScheduledTask` (`powershellSecurity.ts:851`) — the cmdlets plus
/// legacy `schtasks.exe /create|/change`.
pub fn check_scheduled_task(parsed: &PsParsed) -> PsSecurityResult {
    for cmd in get_all_commands(parsed) {
        let lower = js_to_lowercase(&cmd.name);
        if SCHEDULED_TASK_CMDLETS.contains(&lower.as_str()) {
            return PsSecurityResult::ask(format!(
                "{} creates or modifies a scheduled task (persistence primitive)",
                cmd.name
            ));
        }
        if lower == "schtasks" || lower == "schtasks.exe" {
            if cmd.args.iter().any(|a| {
                let la = js_to_lowercase(a);
                la == "/create" || la == "/change" || la == "-create" || la == "-change"
            }) {
                return PsSecurityResult::ask(
                    "schtasks with create/change modifies scheduled tasks (persistence primitive)",
                );
            }
        }
    }
    PsSecurityResult::passthrough()
}

/// `ENV_WRITE_CMDLETS` (`powershellSecurity.ts:888-906`) — 16 entries. `sc` is
/// deliberately absent (`powershellSecurity.ts:903`: it collides with sc.exe on
/// PS Core 7+, so the alias table's `sc → Set-Content` is not applied here).
pub fn env_write_cmdlets() -> [&'static str; 16] {
    [
        "set-item",
        "si",
        "new-item",
        "ni",
        "remove-item",
        "ri",
        "del",
        "rm",
        "rd",
        "rmdir",
        "erase",
        "clear-item",
        "cli",
        "set-content",
        "add-content",
        "ac",
    ]
}

/// `checkEnvVarManipulation` (`powershellSecurity.ts:908`).
pub fn check_env_var_manipulation(parsed: &PsParsed) -> PsSecurityResult {
    const MSG: &str = "Command modifies environment variables";
    let env_vars = get_variables_by_scope(parsed, "env");
    if env_vars.is_empty() {
        return PsSecurityResult::passthrough();
    }
    for cmd in get_all_commands(parsed) {
        if env_write_cmdlets().contains(&js_to_lowercase(&cmd.name).as_str()) {
            return PsSecurityResult::ask(MSG);
        }
    }
    if derive_security_flags(parsed).has_assignments && !env_vars.is_empty() {
        return PsSecurityResult::ask(MSG);
    }
    PsSecurityResult::passthrough()
}

/// `checkModuleLoading` (`powershellSecurity.ts:946`).
pub fn check_module_loading(parsed: &PsParsed) -> PsSecurityResult {
    for cmd in get_all_commands(parsed) {
        if module_loading_cmdlets().contains(&js_to_lowercase(&cmd.name).as_str()) {
            return PsSecurityResult::ask(
                "Command loads, installs, or downloads a PowerShell module or script, which can execute arbitrary code",
            );
        }
    }
    PsSecurityResult::passthrough()
}

/// `RUNTIME_STATE_CMDLETS` (`powershellSecurity.ts:971`).
pub const RUNTIME_STATE_CMDLETS: [&str; 8] = [
    "set-alias",
    "sal",
    "new-alias",
    "nal",
    "set-variable",
    "sv",
    "new-variable",
    "nv",
];

/// `checkRuntimeStateManipulation` (`powershellSecurity.ts:982`) — note the
/// name is lowercased FIRST, so the module-qualifier strip works on the
/// lowercase string and only on a backslash.
pub fn check_runtime_state_manipulation(parsed: &PsParsed) -> PsSecurityResult {
    for cmd in get_all_commands(parsed) {
        let raw = js_to_lowercase(&cmd.name);
        let lower = match raw.rfind('\\') {
            Some(idx) => &raw[idx + 1..],
            None => raw.as_str(),
        };
        if RUNTIME_STATE_CMDLETS.contains(&lower) {
            return PsSecurityResult::ask(
                "Command creates or modifies an alias or variable that can affect future command resolution",
            );
        }
    }
    PsSecurityResult::passthrough()
}

/// `WMI_SPAWN_CMDLETS` (`powershellSecurity.ts:1010`).
pub const WMI_SPAWN_CMDLETS: [&str; 3] = ["invoke-wmimethod", "iwmi", "invoke-cimmethod"];

/// `checkWmiProcessSpawn` (`powershellSecurity.ts:1016`).
pub fn check_wmi_process_spawn(parsed: &PsParsed) -> PsSecurityResult {
    for cmd in get_all_commands(parsed) {
        if WMI_SPAWN_CMDLETS.contains(&js_to_lowercase(&cmd.name).as_str()) {
            return PsSecurityResult::ask(format!(
                "{} can spawn arbitrary processes via WMI/CIM (Win32_Process Create)",
                cmd.name
            ));
        }
    }
    PsSecurityResult::passthrough()
}

// ============================================================================
// Entry point (`powershellSecurity.ts:1042`)
// ============================================================================

/// The validator chain, in the legacy literal's order
/// (`powershellSecurity.ts:1054-1079`). First `ask` wins.
pub const VALIDATORS: [(&str, fn(&PsParsed) -> PsSecurityResult); 24] = [
    ("checkInvokeExpression", check_invoke_expression),
    ("checkDynamicCommandName", check_dynamic_command_name),
    ("checkEncodedCommand", check_encoded_command),
    ("checkPwshCommandOrFile", check_pwsh_command_or_file),
    ("checkDownloadCradles", check_download_cradles),
    ("checkDownloadUtilities", check_download_utilities),
    ("checkAddType", check_add_type),
    ("checkComObject", check_com_object),
    (
        "checkDangerousFilePathExecution",
        check_dangerous_file_path_execution,
    ),
    ("checkInvokeItem", check_invoke_item),
    ("checkScheduledTask", check_scheduled_task),
    ("checkForEachMemberName", check_for_each_member_name),
    ("checkStartProcess", check_start_process),
    ("checkScriptBlockInjection", check_script_block_injection),
    ("checkSubExpressions", check_sub_expressions),
    ("checkExpandableStrings", check_expandable_strings),
    ("checkSplatting", check_splatting),
    ("checkStopParsing", check_stop_parsing),
    ("checkMemberInvocations", check_member_invocations),
    ("checkTypeLiterals", check_type_literals),
    ("checkEnvVarManipulation", check_env_var_manipulation),
    ("checkModuleLoading", check_module_loading),
    (
        "checkRuntimeStateManipulation",
        check_runtime_state_manipulation,
    ),
    ("checkWmiProcessSpawn", check_wmi_process_spawn),
];

/// `powershellCommandIsSafe` (`powershellSecurity.ts:1042`).
///
/// `_command` is unused by legacy (kept for API compat,
/// `powershellSecurity.ts:1038`); it is threaded through the Rust signature
/// anyway so the future call site reads the same.
pub fn powershell_command_is_safe(_command: &str, parsed: &PsParsed) -> PsSecurityResult {
    if !parsed.valid {
        return PsSecurityResult::ask("Could not parse command for security analysis");
    }

    for (_name, validator) in VALIDATORS {
        let result = validator(parsed);
        if result.behavior == PsSecurityBehavior::Ask {
            return result;
        }
    }

    PsSecurityResult::passthrough()
}

/// Which validator fires for `parsed` (its legacy function name), or `None`
/// when the chain passes. Debug/test aid: it is how a corpus mismatch gets
/// attributed without re-reading 24 functions.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn first_firing_validator(parsed: &PsParsed) -> Option<&'static str> {
    if !parsed.valid {
        return Some("parse-failure");
    }
    VALIDATORS
        .iter()
        .find(|(_, validator)| validator(parsed).behavior == PsSecurityBehavior::Ask)
        .map(|(name, _)| *name)
}






























































































































































































































































 
