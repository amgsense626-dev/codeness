use crate::bash_security::bash_command_is_safe_deprecated;
use crate::bash_semantics::{
    BashInput, PermissionBehavior, PermissionDecisionReason, PermissionResult,
    PermissionRule as ToolPermissionRule, PermissionRuleValue,
};
use crate::path_validation::{
    FileOperationType, PathCommand, PathValidationDeps, ResolvedPathCheckResult, SimpleCommandArgv,
    ToolPermissionContext, check_path_constraints, command_validator, path_extract,
    strip_wrappers_from_argv,
};
use crate::readonly_validation::jq_has_forbidden_file_option;
use crate::readonly_validation::{ReadOnlyDeps, check_read_only_constraints, is_command_read_only};

// These are classifier inputs only. No shell, jq process, script or file is run.
const FROM_FILE_CASES: &[&str] = &[
    "jq -nf payload.jq",
    "jq -rf payload.jq",
    "jq -cf payload.jq",
    "jq -fn payload.jq",
    "jq -fr payload.jq",
    "jq -fc payload.jq",
    "jq -nfr payload.jq",
    "jq -rfc payload.jq",
    "jq -nrcf payload.jq",
    "jq -fcnr payload.jq",
    "jq -n -rf payload.jq",
    "jq '.' -nf payload.jq",
    "jq '-nf' payload.jq",
    "jq \\-nf payload.jq",
    "jq -f payload.jq",
    "jq --from-file payload.jq",
    "jq --from-file=payload.jq",
    "jq --argfile name data.json '.'",
    // jq rejects these as unknown options, not attached script paths. Still
    // refuse the recognized -f prefix rather than auto-classify malformed argv.
    "jq -nfpayload.jq",
    "jq -rfpayload.jq",
    "jq -nf/path",
    "jq -nf./payload.jq",
    // --args/--jsonargs do not end jq option processing; only -- does.
    "jq --args -nf payload.jq",
    "jq --jsonargs -nf payload.jq",
    "jq --args '.' -nf payload.jq",
];

const SAFE_CASES: &[&str] = &[
    "jq -rn '.'",
    "jq -nr '.'",
    "jq -rc '.' data.json",
    "jq -cn '.'",
    "jq --raw-output '.' data.json",
    "jq --unbuffered '.' data.json",
    "jq --compact-output --null-input '.'",
    "jq -n '\"coffee\"'",
    "jq -rn '\"-nf\"'",
    "jq --arg foo -f '.'",
    "jq --arg foo -nf '.'",
    "jq --arg -nf value '.'",
    "jq --argjson foo -f '.'",
    "jq --argjson foo -nf '.'",
    "jq --arg foo -nf payload.jq",
    "jq --arg foo --rawfile '.'",
    "jq --arg foo --rawfile x '.'",
    "jq -- --rawfile '.'",
];

fn composed_behavior(command: &str, platform_windows: bool) -> PermissionBehavior {
    let security = |command: &str| bash_command_is_safe_deprecated(command).behavior;
    let is_git = |command: &str| crate::bash_semantics::is_normalized_git_command(command, false);
    let bare_repo = || -> bool { panic!("jq regression must not probe a git repository") };
    let sandbox = || false;
    let cwd = || "C:/synthetic-jq-regression".to_owned();
    let deps = ReadOnlyDeps {
        platform_windows,
        user_type_is_ant: false,
        bash_command_is_safe: &security,
        is_normalized_git_command: &is_git,
        is_current_directory_bare_git_repo: &bare_repo,
        is_sandboxing_enabled: &sandbox,
        get_cwd: &cwd,
        get_original_cwd: &cwd,
    };
    check_read_only_constraints(&BashInput::from_command(command), false, &deps).behavior
}

#[test]
fn security_battery_rejects_from_file_with_f_at_every_bundle_position() {
    for command in FROM_FILE_CASES {
        let result = bash_command_is_safe_deprecated(command);
        assert_eq!(
            result.behavior,
            PermissionBehavior::Ask,
            "{command}: {result:?}"
        );
        assert_eq!(
            result.is_bash_security_check_for_misparsing,
            Some(true),
            "{command}"
        );
    }
}

#[test]
fn readonly_classifier_and_composed_gate_reject_from_file_bundles() {
    for command in FROM_FILE_CASES {
        for windows in [false, true] {
            assert!(
                !is_command_read_only(command, windows, false),
                "{command}; windows={windows}"
            );
            assert_ne!(
                composed_behavior(command, windows),
                PermissionBehavior::Allow,
                "{command}; windows={windows}"
            );
        }
    }
}

#[test]
fn safe_bundles_and_literal_f_text_keep_the_readonly_fast_path() {
    for command in SAFE_CASES {
        let result = bash_command_is_safe_deprecated(command);
        assert_eq!(
            result.behavior,
            PermissionBehavior::Passthrough,
            "{command}: {result:?}"
        );
        for windows in [false, true] {
            assert!(
                is_command_read_only(command, windows, false),
                "{command}; windows={windows}"
            );
            assert_eq!(
                composed_behavior(command, windows),
                PermissionBehavior::Allow,
                "{command}; windows={windows}"
            );
        }
    }
}

#[test]
fn splitting_preserves_json_quotes_inside_shell_strings() {
    for command in [
        r#"jq -n '"coffee"'"#,
        r#"jq --argjson foo '"-nf"' '.'"#,
        r#"jq -n "'coffee'""#,
        r#"jq -n '["", "two words"]'"#,
        r#"jq -n '""''""'"#,
    ] {
        assert_eq!(
            crate::bash_semantics::split_command_deprecated(command),
            [command]
        );
    }
}

#[test]
fn jq_argv_scanner_consumes_option_operands_before_interpreting_flags() {
    for command in [
        "jq --arg foo -f '.'",
        "jq --arg foo -nf '.'",
        "jq --arg -nf value '.'",
        "jq --arg foo '-nf' '.'",
        "jq --arg foo \\-nf '.'",
        "jq --arg foo -- '.'",
        "jq --argjson foo '\"-nf\"' '.'",
        "jq --argjson foo -f '.'",
        "jq --argjson foo -nf '.'",
        "jq --argjson -nf 0 '.'",
        "jq --indent -nf '.'",
        "jq --arg foo -- -- -nf payload.jq",
        "jq --arg -- value -- -nf payload.jq",
        "jq -- -nf",
        "jq -n '\"-nf\"'",
        "jq -n '--' -rn",
        "jq --args '.' -- -nf",
        "jq --jsonargs '.' -- -nf",
    ] {
        assert!(!jq_has_forbidden_file_option(command), "{command}");
    }

    for command in [
        "jq --argjson foo 0 -rf payload.jq",
        "jq --arg foo -- -nf payload.jq",
        "jq --arg -- value -nf payload.jq",
        "jq --arg foo '-nf' -cf payload.jq",
        "jq --argjson foo 0 -nf payload.jq",
        "jq --indent 2 -nf payload.jq",
        "jq --args '.' -nf payload.jq",
        "jq --jsonargs '.' -nf payload.jq",
        "jq '-nf' payload.jq",
        "jq \\-nf payload.jq",
    ] {
        assert!(jq_has_forbidden_file_option(command), "{command}");
    }
    for command in [
        "jq -Lstuff '.'",
        "jq -nLstuff '.'",
        "jq --library-path modules '.'",
        "jq --rawfile name data.txt '.'",
        "jq --slurpfile name data.json '.'",
        "jq --argfile name data.json '.'",
    ] {
        assert!(jq_has_forbidden_file_option(command), "{command}");
    }
}

#[test]
fn arg_and_argjson_operands_are_not_reinterpreted_as_jq_options() {
    for command in [
        "jq --arg foo -f '.'",
        "jq --arg foo -nf '.'",
        "jq --arg -nf value '.'",
        "jq --argjson foo '\"-nf\"' '.'",
        "jq --argjson foo -f '.'",
        "jq --argjson foo -nf '.'",
    ] {
        assert_eq!(
            bash_command_is_safe_deprecated(command).behavior,
            PermissionBehavior::Passthrough,
            "{command}"
        );
        assert!(!jq_has_forbidden_file_option(command), "{command}");
        assert!(is_command_read_only(command, true, false), "{command}");
        assert_eq!(
            composed_behavior(command, true),
            PermissionBehavior::Allow,
            "{command}"
        );
    }
}

#[test]
fn existing_library_and_file_loading_blocks_are_not_removed() {
    for command in [
        "jq -L modules '.'",
        "jq --library-path modules '.'",
        "jq --rawfile name data.txt '.'",
        "jq --slurpfile name data.json '.'",
        "jq --argfile name data.json '.'",
        "jq --from-file=payload.jq",
    ] {
        assert_eq!(
            bash_command_is_safe_deprecated(command).behavior,
            PermissionBehavior::Ask,
            "{command}"
        );
        assert_ne!(
            composed_behavior(command, true),
            PermissionBehavior::Allow,
            "{command}"
        );
        assert!(jq_has_forbidden_file_option(command), "{command}");
    }
}

#[test]
fn complete_validator_uses_option_state_for_rawfile_and_from_file() {
    for command in [
        "jq --arg foo --rawfile '.'",
        "jq --arg foo --rawfile x '.'",
        "jq -- --rawfile '.'",
    ] {
        assert_eq!(
            bash_command_is_safe_deprecated(command).behavior,
            PermissionBehavior::Passthrough,
            "{command}"
        );
        assert_eq!(
            composed_behavior(command, true),
            PermissionBehavior::Allow,
            "{command}"
        );
    }

    for command in ["jq --rawfile x file '.'", "jq -nf payload.jq"] {
        assert_eq!(
            bash_command_is_safe_deprecated(command).behavior,
            PermissionBehavior::Ask,
            "{command}"
        );
        assert_ne!(
            composed_behavior(command, true),
            PermissionBehavior::Allow,
            "{command}"
        );
    }

    let safe_system_argument = "jq --arg x 'system()' '.'";
    assert_eq!(
        bash_command_is_safe_deprecated(safe_system_argument).behavior,
        PermissionBehavior::Passthrough,
        "system() in a consumed --arg value is not jq filter code"
    );
    assert_eq!(
        composed_behavior(safe_system_argument, true),
        PermissionBehavior::Allow,
        "consumed --arg data must retain the read-only fast path"
    );

    let system_filter = "jq 'system(\"not-run\")'";
    assert_eq!(
        bash_command_is_safe_deprecated(system_filter).behavior,
        PermissionBehavior::Ask,
        "jq system() protection must remain active"
    );
    assert_ne!(
        composed_behavior(system_filter, true),
        PermissionBehavior::Allow,
        "jq system() filter must not regain the read-only fast path"
    );
}

#[test]
fn uncertain_jq_shell_expansion_and_globs_fail_closed() {
    for command in [
        "jq $JQ_OPTIONS '.'",
        "jq \"$JQ_OPTIONS\" '.'",
        "jq *.jq",
        "jq [a]",
    ] {
        assert_eq!(
            bash_command_is_safe_deprecated(command).behavior,
            PermissionBehavior::Ask,
            "{command}"
        );
        assert!(!is_command_read_only(command, true, false), "{command}");
    }
}

#[test]
fn path_extractors_are_total_for_malformed_argv_shapes() {
    let malformed_argv = [
        vec![],
        vec!["".to_owned()],
        vec!["--".to_owned()],
        vec!["-".to_owned()],
        vec!["--unknown".to_owned(), "--".to_owned()],
        vec!["-x".to_owned(), "value".to_owned()],
        vec!["--target-directory".to_owned()],
        vec!["-e".to_owned()],
        vec!["--file".to_owned(), "--".to_owned()],
        vec!["–not-ascii-dash".to_owned(), "路径".to_owned()],
        vec!["pattern".to_owned(), "path with spaces".to_owned()],
    ];

    for command in PathCommand::all() {
        assert_eq!(PathCommand::from_name(command.name()), Some(*command));
        for args in &malformed_argv {
            let paths = path_extract(*command, args, "C:/Users/test");
            assert!(
                paths.iter().all(|path| !path.contains('\0')),
                "unexpected NUL in {command:?} paths for {args:?}: {paths:?}"
            );
        }
    }
}

#[test]
fn wrapper_stripping_keeps_unknown_or_incomplete_flag_inputs_unresolved() {
    let malformed_wrappers = [
        vec!["env", "--unrecognized", "cat", "file.txt"],
        vec!["env", "-u"],
        vec!["timeout", "--unrecognized", "5", "cat", "file.txt"],
        vec!["timeout", "-k"],
        vec!["timeout", "--signal"],
        vec!["stdbuf", "--unrecognized", "cat", "file.txt"],
        vec!["stdbuf", "-o"],
    ];

    for argv in malformed_wrappers {
        let argv = argv.into_iter().map(str::to_owned).collect::<Vec<_>>();
        assert_eq!(strip_wrappers_from_argv(&argv), argv, "{argv:?}");
    }

    for (argv, expected) in [
        (
            vec!["env", "SETTING=1", "cat", "file.txt"],
            vec!["cat", "file.txt"],
        ),
        (
            vec!["timeout", "5", "cat", "file.txt"],
            vec!["cat", "file.txt"],
        ),
        (
            vec!["stdbuf", "-oL", "cat", "file.txt"],
            vec!["cat", "file.txt"],
        ),
    ] {
        let argv = argv.into_iter().map(str::to_owned).collect::<Vec<_>>();
        let expected = expected.into_iter().map(str::to_owned).collect::<Vec<_>>();
        assert_eq!(strip_wrappers_from_argv(&argv), expected, "{argv:?}");
    }
}

fn path_validation_result(argv: Vec<String>) -> PermissionBehavior {
    let context = ToolPermissionContext {
        mode: "default".to_owned(),
        additional_working_directories: Vec::new(),
        original_cwd: "C:/synthetic-workspace".to_owned(),
    };
    let homedir = || "C:/Users/test".to_owned();
    let validate_path = |path: &str, _: &str, _: &ToolPermissionContext, _: FileOperationType| {
        ResolvedPathCheckResult {
            allowed: true,
            resolved_path: path.to_owned(),
            decision_reason: None,
        }
    };
    let get_directory_for_path = |path: &str| path.to_owned();
    let create_read_rule_suggestion = |_: &str| None;
    let deps = PathValidationDeps {
        platform_windows: true,
        user_type_is_ant: false,
        homedir: &homedir,
        validate_path: &validate_path,
        get_directory_for_path: &get_directory_for_path,
        create_read_rule_suggestion: &create_read_rule_suggestion,
    };
    let text = argv.join(" ");
    let command = SimpleCommandArgv { argv, text };
    let result = check_path_constraints(
        &BashInput::from_command(&command.text),
        "C:/synthetic-workspace",
        &context,
        Some(false),
        Some(&[]),
        Some(&[command]),
        &deps,
    );
    result.behavior
}

#[test]
fn copy_and_move_unknown_or_malformed_flags_require_manual_path_review() {
    for command in ["cp", "mv"] {
        for args in [
            vec!["--target-directory=/outside", "source.txt"],
            vec!["-T", "source.txt", "destination.txt"],
            vec!["--unrecognized"],
            vec!["--", "-dash-leading-name", "destination.txt"],
        ] {
            let argv: Vec<String> = std::iter::once(command.to_owned())
                .chain(args.into_iter().map(str::to_owned))
                .collect();
            assert_eq!(
                path_validation_result(argv.clone()),
                PermissionBehavior::Ask,
                "{argv:?}"
            );
        }

        let valid_argv = [command, "source.txt", "destination.txt"]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        assert_eq!(
            path_validation_result(valid_argv.clone()),
            PermissionBehavior::Passthrough,
            "{valid_argv:?}"
        );
    }

    for command in [PathCommand::Mv, PathCommand::Cp] {
        let validator = command_validator(command).expect("mv/cp need a path safety validator");
        for args in [
            vec!["--target-directory=/outside".to_owned()],
            vec!["-".to_owned()],
            vec!["--".to_owned()],
        ] {
            assert!(!validator(&args), "{command:?} {args:?}");
        }
        assert!(
            validator(&[]),
            "no flag is present in an empty argv for {command:?}"
        );
        assert!(validator(&[
            "source.txt".to_owned(),
            "destination.txt".to_owned()
        ]));
    }
}

#[test]
fn parser_none_and_command_prefixes_cannot_restore_readonly_auto_allow() {
    for command in [
        "jq -nf payload.jq # comment",
        "jq -nf payload.jq | cat",
        "echo ok && jq -nf payload.jq",
        "jq -nf payload.jq 2>&1",
        " jq -nf payload.jq",
        "jq\t-nf payload.jq",
        "j\\q -nf payload.jq",
        "'jq' -nf payload.jq",
        "command jq -nf payload.jq",
        "env jq -nf payload.jq",
        "timeout 1 jq -nf payload.jq",
        "jq.exe -nf payload.jq",
        "jq --arg x '--' '-nf' payload.jq",
        "jq --arg x -- -nf payload.jq",
    ] {
        for windows in [false, true] {
            assert_ne!(
                composed_behavior(command, windows),
                PermissionBehavior::Allow,
                "{command}; windows={windows}"
            );
        }
    }
}

fn synthetic_path_deny_reason() -> PermissionDecisionReason {
    PermissionDecisionReason::Rule {
        rule: ToolPermissionRule {
            source: "synthetic".to_owned(),
            rule_behavior: "deny".to_owned(),
            rule_value: PermissionRuleValue {
                tool_name: "Bash".to_owned(),
                rule_content: Some("rm:*".to_owned()),
            },
        },
    }
}

fn dangerous_removal_path_result(path_allowed: bool) -> PermissionResult {
    let context = ToolPermissionContext {
        mode: "default".to_owned(),
        additional_working_directories: Vec::new(),
        original_cwd: "C:/synthetic-workspace".to_owned(),
    };
    let homedir = || "C:/Users/test".to_owned();
    let validate_path = |path: &str, _: &str, _: &ToolPermissionContext, _: FileOperationType| {
        ResolvedPathCheckResult {
            allowed: path_allowed,
            resolved_path: path.to_owned(),
            decision_reason: (!path_allowed).then(synthetic_path_deny_reason),
        }
    };
    let get_directory_for_path = |_: &str| -> String {
        panic!("dangerous removal tests must not request directory suggestions")
    };
    let create_read_rule_suggestion = |_: &str| -> Option<serde_json::Value> {
        panic!("dangerous removal tests must not request read-rule suggestions")
    };
    let deps = PathValidationDeps {
        platform_windows: true,
        user_type_is_ant: false,
        homedir: &homedir,
        validate_path: &validate_path,
        get_directory_for_path: &get_directory_for_path,
        create_read_rule_suggestion: &create_read_rule_suggestion,
    };

    check_path_constraints(
        &BashInput::from_command("rm -rf /tmp"),
        "C:/synthetic-workspace",
        &context,
        Some(false),
        None,
        None,
        &deps,
    )
}

#[test]
fn dangerous_removal_is_classifier_unapprovable_safety_check_and_path_deny_still_wins() {
    let dangerous = dangerous_removal_path_result(true);
    assert_eq!(dangerous.behavior, PermissionBehavior::Ask);
    assert_eq!(
        dangerous.decision_reason,
        Some(PermissionDecisionReason::SafetyCheck {
            reason: "Dangerous rm operation on critical path: /tmp".to_owned(),
            classifier_approvable: false,
        })
    );

    let denied = dangerous_removal_path_result(false);
    assert_eq!(denied.behavior, PermissionBehavior::Deny);
    assert_eq!(denied.decision_reason, Some(synthetic_path_deny_reason()));
}
