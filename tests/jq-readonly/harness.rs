#![cfg(test)]
#![allow(dead_code)]

#[path = "../../rust/permission_mode.rs"]
mod permission_mode;

#[path = "../../rust/tools/bash_security.rs"]
mod bash_security;
#[path = "../../rust/tools/bash_semantics.rs"]
mod bash_semantics;
#[path = "../../rust/tools/path_validation.rs"]
mod path_validation;
#[path = "../../rust/tools/readonly_validation.rs"]
mod readonly_validation;

// Compile the production PowerShell permission consumers in their canonical
// `tools` namespace. The parser/read-only helpers outside this slice are
// narrow test seams because these regressions exercise the unparsed-input
// fail-closed path and system-removal path checks below.
mod tools {
    pub use crate::bash_semantics::{
        BashInput, PermissionBehavior, PermissionDecisionReason, PermissionResult, PermissionRule,
    };
    pub use crate::path_validation::{
        FileOperationType, ResolvedPathCheckResult, expand_tilde, format_directory_list,
        js_dirname, js_is_absolute, js_resolve,
    };

    pub(crate) mod powershell_readonly_validation {
        pub const PIPELINE_TAIL_CMDLETS: &[&str] = &[];

        pub fn resolve_to_canonical(name: &str) -> String {
            name.to_ascii_lowercase()
        }

        pub fn is_cwd_changing_cmdlet(_name: &str, _platform_windows: bool) -> bool {
            false
        }

        pub fn is_safe_output_command(_name: &str) -> bool {
            false
        }
    }

    #[path = "../../../rust/tools/powershell_mode_validation.rs"]
    pub(crate) mod powershell_mode_validation;
    #[path = "../../../rust/tools/powershell_path_validation.rs"]
    pub(crate) mod powershell_path_validation;
}

#[path = "regressions.rs"]
mod regressions;

#[path = "powershell_permission_regressions.rs"]
mod powershell_permission_regressions;
