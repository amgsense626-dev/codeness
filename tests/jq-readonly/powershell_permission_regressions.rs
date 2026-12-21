use serde_json::json;

use crate::bash_semantics::PermissionBehavior;
use crate::tools::powershell_path_validation::{PathCheckResult, PowerShellPathValidationDeps};

#[test]
fn mode_validation_module_is_reached_through_tools_and_fails_closed_without_a_parse() {
    let result = crate::tools::powershell_mode_validation::check_permission_mode(
        "Set-Content -Path target.txt -Value safe",
        &json!({"valid": false}),
        "acceptEdits",
        true,
    );

    assert_eq!(result.behavior, PermissionBehavior::Passthrough);
    assert_eq!(
        result.message.as_deref(),
        Some("Cannot validate mode for unparsed command")
    );
}

#[test]
fn path_validation_module_is_reached_through_tools_and_fails_closed_without_a_parse() {
    let home = || String::from("C:\\Users\\test");
    let resolve_path = |path: &str| (path.to_owned(), true);
    let path_allowed = |_path: &str, _operation| PathCheckResult {
        allowed: true,
        decision_reason: None,
    };
    let deny_rule_for_path = |_path: &str, _operation| None;
    let get_directory_for_path = |path: &str| path.to_owned();
    let create_read_rule_suggestion = |_path: &str| None;
    let deps = PowerShellPathValidationDeps {
        platform_windows: true,
        homedir: &home,
        resolve_path: &resolve_path,
        path_allowed: &path_allowed,
        deny_rule_for_path: &deny_rule_for_path,
        get_directory_for_path: &get_directory_for_path,
        create_read_rule_suggestion: &create_read_rule_suggestion,
    };

    let result = crate::tools::powershell_path_validation::check_path_constraints(
        &json!({"valid": false}),
        "C:\\repo",
        &[],
        false,
        &deps,
    );

    assert_eq!(result.behavior, PermissionBehavior::Passthrough);
    assert_eq!(
        result.message.as_deref(),
        Some("Cannot validate paths for unparsed command")
    );
}

#[test]
fn system_root_removal_remains_denied_after_the_module_move() {
    assert!(
        crate::tools::powershell_path_validation::is_dangerous_removal_raw_path(
            "C:\\Windows",
            "C:\\Users\\test",
            true,
        )
    );
    assert_eq!(
        crate::tools::powershell_path_validation::dangerous_removal_deny("C:/Windows").behavior,
        PermissionBehavior::Deny
    );
}
