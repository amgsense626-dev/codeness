//! Port of `src/tools/PowerShellTool/modeValidation.ts` (404 lines) — the
//! acceptEdits auto-allow called from `powershellToolHasPermission`
//! (`powershellPermissions.ts:1349`, decision 4.7).
//!
//! The legacy module imports four helpers from `readOnlyValidation.ts`
//! (`argLeaksValue`, `isAllowlistedPipelineTail`, `isCwdChangingCmdlet`,
//! `resolveToCanonical`) and three from `parser.ts` (`deriveSecurityFlags`,
//! `getPipelineSegments`, `PS_TOKENIZER_DASH_CHARS`). This port reuses the
//! plain-string helpers from [`crate::tools::powershell_readonly_validation`]
//! and reimplements the JSON-shaped ones over `serde_json::Value`, because the
//! typed AST is private to the `tools` module. The permission layer passes the
//! serialized form through this crate-visible tools module.
//!
//! `isAllowlistedPipelineTail` is narrowed to what its callers can reach here:
//! every one of the 11 tail cmdlets carries `allowAllFlags: true` plus
//! `additionalCommandIsDangerousCallback: argLeaksValue`
//! (`readOnlyValidation.ts:521-578`), so `isAllowlistedCommand` reduces to the
//! fail-closed argument-type whitelist this module applies. No flag table is
//! consulted for those entries by legacy either.
//!
//! ## Fail-closed direction
//!
//! The mode result is only ever `allow` or `passthrough`; every uncertainty
//! (security flag, unknown element type, path-like name, expression pipeline
//! source, cwd/link compound) returns `passthrough`, which the permission
//! layer turns into the ordinary baseline ask. A command this module refuses
//! to classify can therefore only be *less* likely to auto-allow than one it
//! classifies.

use serde_json::Value;

use crate::tools::powershell_readonly_validation::{
    PIPELINE_TAIL_CMDLETS, is_cwd_changing_cmdlet, is_safe_output_command, resolve_to_canonical,
};
use crate::tools::{BashInput, PermissionBehavior, PermissionDecisionReason, PermissionResult};

/// `ACCEPT_EDITS_ALLOWED_CMDLETS` (`modeValidation.ts:33-38`).
const ACCEPT_EDITS_ALLOWED_CMDLETS: &[&str] =
    &["set-content", "add-content", "remove-item", "clear-content"];

/// `LINK_ITEM_TYPES` (`modeValidation.ts:56`).
const LINK_ITEM_TYPES: &[&str] = &["symboliclink", "junction", "hardlink"];

/// `PS_TOKENIZER_DASH_CHARS` (`parser.ts:1627`).
const PS_TOKENIZER_DASH_CHARS: [char; 4] = ['-', '\u{2013}', '\u{2014}', '\u{2015}'];

/// `deriveSecurityFlags` (`parser.ts:1728`).
#[derive(Clone, Copy, Debug, Default)]
struct SecurityFlags {
    has_sub_expressions: bool,
    has_script_blocks: bool,
    has_splatting: bool,
    has_expandable_strings: bool,
    has_member_invocations: bool,
    has_assignments: bool,
    has_stop_parsing: bool,
}

impl SecurityFlags {
    fn any(self) -> bool {
        self.has_sub_expressions
            || self.has_script_blocks
            || self.has_member_invocations
            || self.has_splatting
            || self.has_assignments
            || self.has_stop_parsing
            || self.has_expandable_strings
    }
}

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

fn arg_at(args: &[Value], index: usize) -> &str {
    args.get(index).and_then(Value::as_str).unwrap_or("")
}

/// `getPipelineSegments` (`parser.ts:1690`) is `parsed.statements`.
fn get_pipeline_segments(parsed: &Value) -> &[Value] {
    array(parsed, "statements")
}

/// `deriveSecurityFlags` (`parser.ts:1728`) over the serialised AST.
fn derive_security_flags(parsed: &Value) -> SecurityFlags {
    let mut flags = SecurityFlags {
        has_stop_parsing: flag(parsed, "hasStopParsing"),
        ..SecurityFlags::default()
    };

    fn check_elements(command: &Value, flags: &mut SecurityFlags) {
        let Some(element_types) = command.get("elementTypes").and_then(Value::as_array) else {
            return;
        };
        for element_type in element_types {
            match element_type.as_str() {
                Some("ScriptBlock") => flags.has_script_blocks = true,
                Some("SubExpression") => flags.has_sub_expressions = true,
                Some("ExpandableString") => flags.has_expandable_strings = true,
                Some("MemberInvocation") => flags.has_member_invocations = true,
                _ => {}
            }
        }
    }

    for statement in array(parsed, "statements") {
        if text(statement, "statementType") == "AssignmentStatementAst" {
            flags.has_assignments = true;
        }
        for command in array(statement, "commands") {
            check_elements(command, &mut flags);
        }
        for command in array(statement, "nestedCommands") {
            check_elements(command, &mut flags);
        }
        if let Some(patterns) = statement.get("securityPatterns") {
            if flag(patterns, "hasMemberInvocations") {
                flags.has_member_invocations = true;
            }
            if flag(patterns, "hasSubExpressions") {
                flags.has_sub_expressions = true;
            }
            if flag(patterns, "hasExpandableStrings") {
                flags.has_expandable_strings = true;
            }
            if flag(patterns, "hasScriptBlocks") {
                flags.has_script_blocks = true;
            }
        }
    }

    for variable in array(parsed, "variables") {
        if flag(variable, "isSplatted") {
            flags.has_splatting = true;
            break;
        }
    }

    flags
}

/// `/[$(@{[]/` — the metacharacters that mark a non-static argument extent.
fn has_leak_marker(text: &str) -> bool {
    text.chars()
        .any(|c| matches!(c, '$' | '(' | '@' | '{' | '['))
}

/// `argLeaksValue` (`readOnlyValidation.ts:76-115`), plus the inline copy in
/// `isAllowlistedCommand` (`:1392-1424`) through `missing_types_is_leak`.
fn arg_leaks_value(command: &Value, missing_types_is_leak: bool) -> bool {
    let Some(element_types) = command.get("elementTypes").and_then(Value::as_array) else {
        return missing_types_is_leak;
    };
    let args = array(command, "args");
    for offset in 1..element_types.len() {
        let element_type = element_types[offset].as_str().unwrap_or("");
        let arg = arg_at(args, offset - 1);
        if element_type != "StringConstant" && element_type != "Parameter" {
            // ArrayLiteralAst (`Select-Object Name, Id`) also maps to 'Other';
            // a bare comma-list has no metachar and is not a leak.
            if !has_leak_marker(arg) {
                continue;
            }
            return true;
        }
        if element_type == "Parameter" {
            let children = command
                .get("children")
                .and_then(Value::as_array)
                .and_then(|children| children.get(offset - 1))
                .and_then(Value::as_array);
            match children {
                // `-Name:('payload' > file)` is a ParenExpressionAst child.
                Some(children) => {
                    if children
                        .iter()
                        .any(|child| text(child, "type") != "StringConstant")
                    {
                        return true;
                    }
                }
                // Fallback for parsers that do not populate `children`.
                None => {
                    if let Some(colon) = arg.find(':')
                        && colon > 0
                        && has_leak_marker(&arg[colon + 1..])
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// `isAllowlistedPipelineTail` (`readOnlyValidation.ts:1052-1061`) for the 11
/// migrated transformer cmdlets: name in the tail set, non-path `nameType`,
/// and `isAllowlistedCommand`'s fail-closed argument whitelist. All entries
/// are `allowAllFlags`, so there is no flag table to consult.
fn is_allowlisted_pipeline_tail(command: &Value) -> bool {
    let canonical = resolve_to_canonical(text(command, "name"));
    if !PIPELINE_TAIL_CMDLETS.contains(&canonical.as_str()) {
        return false;
    }
    // `isAllowlistedCommand` rejects `nameType: 'application'` (unless the raw
    // first token is `where.exe`, which can never be a tail cmdlet).
    if text(command, "nameType") == "application" {
        return false;
    }
    // elementTypes undefined ⇒ fail-closed (`readOnlyValidation.ts:1375`).
    let Some(element_types) = command.get("elementTypes").and_then(Value::as_array) else {
        return false;
    };
    let args = array(command, "args");
    for offset in 1..element_types.len() {
        let element_type = element_types[offset].as_str().unwrap_or("");
        let arg = arg_at(args, offset - 1);
        if element_type != "StringConstant" && element_type != "Parameter" {
            if !has_leak_marker(arg) {
                continue;
            }
            return false;
        }
        if element_type == "Parameter" {
            let children = command
                .get("children")
                .and_then(Value::as_array)
                .and_then(|children| children.get(offset - 1))
                .and_then(Value::as_array);
            match children {
                Some(children) => {
                    if children
                        .iter()
                        .any(|child| text(child, "type") != "StringConstant")
                    {
                        return false;
                    }
                }
                None => {
                    if let Some(colon) = arg.find(':')
                        && colon > 0
                        && has_leak_marker(&arg[colon + 1..])
                    {
                        return false;
                    }
                }
            }
        }
    }
    true
}

/// `isAcceptEditsAllowedCmdlet` (`modeValidation.ts:40-47`) — alias-aware.
fn is_accept_edits_allowed_cmdlet(name: &str) -> bool {
    let canonical = resolve_to_canonical(name);
    ACCEPT_EDITS_ALLOWED_CMDLETS.contains(&canonical.as_str())
}

/// `isItemTypeParamAbbrev` (`modeValidation.ts:64-69`).
fn is_item_type_param_abbrev(param: &str) -> bool {
    let length = param.chars().count();
    (length >= 3 && "-itemtype".starts_with(param)) || (length >= 3 && "-type".starts_with(param))
}

/// `isSymlinkCreatingCommand` (`modeValidation.ts:82-117`) — `New-Item
/// -ItemType SymbolicLink|Junction|HardLink` poisons later path resolution.
fn is_symlink_creating_command(command: &Value) -> bool {
    let canonical = resolve_to_canonical(text(command, "name"));
    if canonical != "new-item" {
        return false;
    }
    let args = array(command, "args");
    let mut index = 0usize;
    while index < args.len() {
        let raw = arg_at(args, index);
        if raw.is_empty() {
            index += 1;
            continue;
        }
        // PS 5.1 accepts `/` as a parameter prefix; U+2013/2014/2015 are
        // tokenizer dashes.
        let mut chars = raw.chars();
        let first = chars.next().unwrap_or(' ');
        let normalized = if PS_TOKENIZER_DASH_CHARS.contains(&first) || first == '/' {
            format!("-{}", chars.as_str())
        } else {
            raw.to_owned()
        };
        let lower = normalized.to_lowercase();
        // Split a colon-bound value: `-it:SymbolicLink`.
        let colon_index = lower
            .char_indices()
            .skip(1)
            .find(|(_, ch)| *ch == ':')
            .map(|(index, _)| index);
        let param_raw = match colon_index {
            Some(index) => &lower[..index],
            None => lower.as_str(),
        };
        let param = param_raw.replace('`', "");
        if !is_item_type_param_abbrev(&param) {
            index += 1;
            continue;
        }
        let raw_value = match colon_index {
            Some(index) => lower[index + 1..].to_owned(),
            None => args
                .get(index + 1)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase(),
        };
        // Backticks survive in the raw extent; strip them and any surrounding
        // quotes (`-it:'SymbolicLink'`).
        let mut value = raw_value.replace('`', "");
        if let Some(stripped) = value.strip_prefix('\'').or_else(|| value.strip_prefix('"')) {
            value = stripped.to_owned();
        }
        if let Some(stripped) = value.strip_suffix('\'').or_else(|| value.strip_suffix('"')) {
            value = stripped.to_owned();
        }
        if LINK_ITEM_TYPES.contains(&value.as_str()) {
            return true;
        }
        index += 1;
    }
    false
}

fn passthrough(message: &str) -> PermissionResult {
    PermissionResult::passthrough(message)
}

/// `checkPermissionMode` (`modeValidation.ts:132`).
pub(crate) fn check_permission_mode(
    command: &str,
    parsed: &Value,
    mode: &str,
    platform_windows: bool,
) -> PermissionResult {
    // Skip bypass and dontAsk modes (handled in the main permission flow).
    if mode == "bypassPermissions" || mode == "dontAsk" {
        return passthrough("Mode is handled in main permission flow");
    }
    if mode != "acceptEdits" {
        return passthrough("No mode-specific validation required");
    }
    if !flag(parsed, "valid") {
        return passthrough("Cannot validate mode for unparsed command");
    }

    // SECURITY: subexpressions, script blocks, member invocations, splatting,
    // assignments, stop-parsing and expandable strings can smuggle arbitrary
    // code through acceptEdits.
    if derive_security_flags(parsed).any() {
        return passthrough(
            "Command contains subexpressions, script blocks, or member invocations that require approval",
        );
    }

    let segments = get_pipeline_segments(parsed);
    if segments.is_empty() {
        return passthrough("No commands found to validate for acceptEdits mode");
    }

    // SECURITY: compound cwd-desync / link-create guards (BashTool parity).
    let total_commands: usize = segments
        .iter()
        .map(|segment| array(segment, "commands").len())
        .sum();
    if total_commands > 1 {
        let mut has_cd_command = false;
        let mut has_symlink_create = false;
        let mut has_write_command = false;
        for segment in segments {
            for command in array(segment, "commands") {
                if text(command, "elementType") != "CommandAst" {
                    continue;
                }
                let name = text(command, "name");
                if is_cwd_changing_cmdlet(name, platform_windows) {
                    has_cd_command = true;
                }
                if is_symlink_creating_command(command) {
                    has_symlink_create = true;
                }
                if is_accept_edits_allowed_cmdlet(name) {
                    has_write_command = true;
                }
            }
        }
        if has_cd_command && has_write_command {
            return passthrough(
                "Compound command contains a directory-changing command (Set-Location/Push-Location/Pop-Location) with a write operation — cannot auto-allow because path validation uses stale cwd",
            );
        }
        if has_symlink_create {
            return passthrough(
                "Compound command creates a filesystem link (New-Item -ItemType SymbolicLink/Junction/HardLink) — cannot auto-allow because path validation cannot follow just-created links",
            );
        }
    }

    for segment in segments {
        for command in array(segment, "commands") {
            if text(command, "elementType") != "CommandAst" {
                // Load-bearing for expression pipeline sources, control-flow
                // synthetics and non-PipelineAst redirection coverage.
                return passthrough(&format!(
                    "Pipeline contains expression source ({}) that cannot be statically validated",
                    text(command, "elementType")
                ));
            }
            let name = text(command, "name");
            // nameType is computed from the raw, pre-stripModulePrefix name.
            if text(command, "nameType") == "application" {
                return passthrough(&format!(
                    "Command '{name}' resolved from a path-like name and requires approval"
                ));
            }
            // elementTypes whitelist: bare Variable/Other elements have
            // runtime-determined values that checkPathConstraints would
            // resolve as literal cwd-relative paths.
            if let Some(element_types) = command.get("elementTypes").and_then(Value::as_array) {
                let args = array(command, "args");
                for offset in 1..element_types.len() {
                    let element_type = element_types[offset].as_str().unwrap_or("");
                    if element_type != "StringConstant" && element_type != "Parameter" {
                        return passthrough(&format!(
                            "Command argument has unvalidatable type ({element_type}) — variable paths cannot be statically resolved"
                        ));
                    }
                    if element_type == "Parameter" {
                        let arg = arg_at(args, offset - 1);
                        if let Some(colon) = arg.find(':')
                            && colon > 0
                            && has_leak_marker(&arg[colon + 1..])
                        {
                            return passthrough(
                                "Colon-bound parameter contains an expression that cannot be statically validated",
                            );
                        }
                    }
                }
            }
            // Safe output cmdlets and allowlisted tail transformers do not
            // change the semantics of the preceding command.
            if is_safe_output_command(name) || is_allowlisted_pipeline_tail(command) {
                continue;
            }
            if !is_accept_edits_allowed_cmdlet(name) {
                return passthrough(&format!(
                    "No mode-specific handling for '{name}' in acceptEdits mode"
                ));
            }
            if arg_leaks_value(command, false) {
                return passthrough(&format!(
                    "Arguments in '{name}' cannot be statically validated in acceptEdits mode"
                ));
            }
        }

        // Nested commands from control flow statements.
        for command in array(segment, "nestedCommands") {
            if text(command, "elementType") != "CommandAst" {
                return passthrough(&format!(
                    "Nested expression element ({}) cannot be statically validated",
                    text(command, "elementType")
                ));
            }
            let name = text(command, "name");
            if text(command, "nameType") == "application" {
                return passthrough(&format!(
                    "Nested command '{name}' resolved from a path-like name and requires approval"
                ));
            }
            if is_safe_output_command(name) || is_allowlisted_pipeline_tail(command) {
                continue;
            }
            if !is_accept_edits_allowed_cmdlet(name) {
                return passthrough(&format!(
                    "No mode-specific handling for '{name}' in acceptEdits mode"
                ));
            }
            if arg_leaks_value(command, false) {
                return passthrough(&format!(
                    "Arguments in nested '{name}' cannot be statically validated in acceptEdits mode"
                ));
            }
        }
    }

    // All commands are filesystem-modifying cmdlets — auto-allow.
    PermissionResult {
        behavior: PermissionBehavior::Allow,
        message: None,
        decision_reason: Some(PermissionDecisionReason::Mode {
            mode: "acceptEdits".to_owned(),
        }),
        suggestions: None,
        updated_input: Some(BashInput::from_command(command)),
        blocked_path: None,
    }
}

// ============================================================================
// Tests
// ============================================================================

































































































































































































































































































































































































 
