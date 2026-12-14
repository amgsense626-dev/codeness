//! Port of the legacy `src/tools/BashTool/pathValidation.ts` — path-argument
//! validation for the shell tools.
//!
//! The legacy module's dependencies that live outside this port
//! (`validatePath`, `allWorkingDirectories`, `getDirectoryForPath`,
//! `createReadRuleSuggestion`, `stripSafeWrappers`, and the path resolvers)
//! are injected through [`PathValidationDeps`]. The `stripSafeWrappers` and
//! argv-level wrapper strippers are ported here because the path checker is
//! their only production consumer inside this module set; the differential
//! corpus in the tests was captured from the legacy tree under bun 1.4.0.

use super::bash_semantics::{
    BashInput, PermissionBehavior, PermissionDecisionReason, PermissionResult, ShellToken,
    parse_shell_tokens, preserve_env, split_command_deprecated,
};
use super::readonly_validation::{
    ExtractedRedirections, OutputRedirection, RedirectionOperator, extract_output_redirections,
};
use regex::Regex;
use std::{fs, io::Read, path::Path, sync::OnceLock};

// ============================================================================
// Types and tables.
// ============================================================================

/// `PathCommand`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathCommand {
    Cd,
    Ls,
    Find,
    Mkdir,
    Touch,
    Rm,
    Rmdir,
    Mv,
    Cp,
    Cat,
    Head,
    Tail,
    Sort,
    Uniq,
    Wc,
    Cut,
    Paste,
    Column,
    Tr,
    File,
    Stat,
    Diff,
    Awk,
    Strings,
    Hexdump,
    Od,
    Base64,
    Nl,
    Grep,
    Rg,
    Sed,
    Git,
    Jq,
    Sha256sum,
    Sha1sum,
    Md5sum,
}

impl PathCommand {
    /// The command word that selects this extractor.
    pub fn name(self) -> &'static str {
        match self {
            PathCommand::Cd => "cd",
            PathCommand::Ls => "ls",
            PathCommand::Find => "find",
            PathCommand::Mkdir => "mkdir",
            PathCommand::Touch => "touch",
            PathCommand::Rm => "rm",
            PathCommand::Rmdir => "rmdir",
            PathCommand::Mv => "mv",
            PathCommand::Cp => "cp",
            PathCommand::Cat => "cat",
            PathCommand::Head => "head",
            PathCommand::Tail => "tail",
            PathCommand::Sort => "sort",
            PathCommand::Uniq => "uniq",
            PathCommand::Wc => "wc",
            PathCommand::Cut => "cut",
            PathCommand::Paste => "paste",
            PathCommand::Column => "column",
            PathCommand::Tr => "tr",
            PathCommand::File => "file",
            PathCommand::Stat => "stat",
            PathCommand::Diff => "diff",
            PathCommand::Awk => "awk",
            PathCommand::Strings => "strings",
            PathCommand::Hexdump => "hexdump",
            PathCommand::Od => "od",
            PathCommand::Base64 => "base64",
            PathCommand::Nl => "nl",
            PathCommand::Grep => "grep",
            PathCommand::Rg => "rg",
            PathCommand::Sed => "sed",
            PathCommand::Git => "git",
            PathCommand::Jq => "jq",
            PathCommand::Sha256sum => "sha256sum",
            PathCommand::Sha1sum => "sha1sum",
            PathCommand::Md5sum => "md5sum",
        }
    }

    /// `SUPPORTED_PATH_COMMANDS` / `PATH_EXTRACTORS` key order.
    pub fn all() -> &'static [PathCommand] {
        use PathCommand::*;
        &[
            Cd, Ls, Find, Mkdir, Touch, Rm, Rmdir, Mv, Cp, Cat, Head, Tail, Sort, Uniq, Wc, Cut,
            Paste, Column, Tr, File, Stat, Diff, Awk, Strings, Hexdump, Od, Base64, Nl, Grep, Rg,
            Sed, Git, Jq, Sha256sum, Sha1sum, Md5sum,
        ]
    }

    pub fn from_name(name: &str) -> Option<PathCommand> {
        PathCommand::all()
            .iter()
            .copied()
            .find(|command| command.name() == name)
    }
}

/// `FileOperationType`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileOperationType {
    Read,
    Write,
    Create,
}

/// `ACTION_VERBS`.
pub fn action_verb(command: PathCommand) -> &'static str {
    use PathCommand::*;
    match command {
        Cd => "change directories to",
        Ls => "list files in",
        Find => "search files in",
        Mkdir => "create directories in",
        Touch => "create or modify files in",
        Rm => "remove files from",
        Rmdir => "remove directories from",
        Mv => "move files to/from",
        Cp => "copy files to/from",
        Cat => "concatenate files from",
        Head => "read the beginning of files from",
        Tail => "read the end of files from",
        Sort => "sort contents of files from",
        Uniq => "filter duplicate lines from files in",
        Wc => "count lines/words/bytes in files from",
        Cut => "extract columns from files in",
        Paste => "merge files from",
        Column => "format files from",
        Tr => "transform text from files in",
        File => "examine file types in",
        Stat => "read file stats from",
        Diff => "compare files from",
        Awk => "process text from files in",
        Strings => "extract strings from files in",
        Hexdump => "display hex dump of files from",
        Od => "display octal dump of files from",
        Base64 => "encode/decode files from",
        Nl => "number lines in files from",
        Grep => "search for patterns in files from",
        Rg => "search for patterns in files from",
        Sed => "edit files in",
        Git => "access files with git from",
        Jq => "process JSON from files in",
        Sha256sum => "compute SHA-256 checksums for files in",
        Sha1sum => "compute SHA-1 checksums for files in",
        Md5sum => "compute MD5 checksums for files in",
    }
}

/// `COMMAND_OPERATION_TYPE`.
pub fn command_operation_type(command: PathCommand) -> FileOperationType {
    use FileOperationType::*;
    use PathCommand::*;
    match command {
        Mkdir | Touch => Create,
        Rm | Rmdir | Mv | Cp | Sed => Write,
        _ => Read,
    }
}

// ============================================================================
// `PATH_EXTRACTORS`.
// ============================================================================

/// `filterOutFlags`.
pub fn filter_out_flags(args: &[String]) -> Vec<String> {
    let mut result: Vec<String> = Vec::new();
    let mut after_double_dash = false;
    for arg in args {
        if after_double_dash {
            result.push(arg.clone());
        } else if arg == "--" {
            after_double_dash = true;
        } else if !arg.starts_with('-') {
            result.push(arg.clone());
        }
    }
    result
}

/// `parsePatternCommand` — grep/rg style commands (pattern then paths).
fn parse_pattern_command(
    args: &[String],
    flags_with_args: &[&str],
    defaults: &[&str],
    grep_exclude_from: bool,
) -> (Vec<String>, bool) {
    let mut paths: Vec<String> = Vec::new();
    let mut pattern_found = false;
    let mut after_double_dash = false;
    let mut complete = true;

    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];

        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            i += 1;
            continue;
        }

        if !after_double_dash && arg.starts_with("--") {
            let (flag, inline) = arg
                .split_once('=')
                .map_or((arg.as_str(), None), |(flag, value)| (flag, Some(value)));
            let is_pattern_file = flag == "--file";
            if is_pattern_file || (grep_exclude_from && flag == "--exclude-from") {
                let value = if let Some(value) = inline {
                    Some(value)
                } else {
                    i += 1;
                    args.get(i).map(String::as_str)
                };
                if let Some(value) = value.filter(|value| !value.is_empty()) {
                    paths.push(value.to_owned());
                    pattern_found |= is_pattern_file;
                } else {
                    complete = false;
                }
                i += 1;
                continue;
            }
            if ["--regexp"].contains(&flag) {
                pattern_found = true;
            }
            if flags_with_args.contains(&flag) && inline.is_none() {
                i += 1;
                if i >= args.len() {
                    complete = false;
                }
            }
            i += 1;
            continue;
        }

        if !after_double_dash && arg.starts_with('-') && arg.len() > 1 {
            let short = &arg[1..];
            for (offset, option) in short.char_indices() {
                let flag = format!("-{option}");
                let attached = &short[offset + option.len_utf8()..];
                if option == 'f' {
                    pattern_found = true;
                    if attached.is_empty() {
                        i += 1;
                        if let Some(value) = args.get(i).filter(|value| !value.is_empty()) {
                            paths.push(value.clone());
                        } else {
                            complete = false;
                        }
                    } else {
                        paths.push(attached.to_owned());
                    }
                    break;
                }
                if flags_with_args.contains(&flag.as_str()) {
                    if option == 'e' {
                        pattern_found = true;
                    }
                    if attached.is_empty() {
                        i += 1;
                        if i >= args.len() {
                            complete = false;
                        }
                    }
                    break;
                }
            }
            i += 1;
            continue;
        }

        // First non-flag is pattern, rest are paths.
        if !pattern_found {
            pattern_found = true;
            i += 1;
            continue;
        }
        paths.push(arg.clone());
        i += 1;
    }

    let paths = if paths.is_empty() {
        defaults.iter().map(|s| s.to_string()).collect()
    } else {
        paths
    };
    (paths, complete)
}

fn parse_grep_command(args: &[String]) -> (Vec<String>, bool) {
    const FLAGS: &[&str] = &[
        "-e",
        "--regexp",
        "-f",
        "--file",
        "--exclude",
        "--include",
        "--exclude-dir",
        "--include-dir",
        "-m",
        "--max-count",
        "-A",
        "--after-context",
        "-B",
        "--before-context",
        "-C",
        "--context",
    ];
    parse_pattern_command(args, FLAGS, &[], true)
}

fn parse_rg_command(args: &[String]) -> (Vec<String>, bool) {
    const FLAGS: &[&str] = &[
        "-e",
        "--regexp",
        "-f",
        "--file",
        "-t",
        "--type",
        "-T",
        "--type-not",
        "-g",
        "--glob",
        "-m",
        "--max-count",
        "--max-depth",
        "-r",
        "--replace",
        "-A",
        "--after-context",
        "-B",
        "--before-context",
        "-C",
        "--context",
    ];
    parse_pattern_command(args, FLAGS, &["."], false)
}

fn parse_find_command(args: &[String]) -> (Vec<String>, bool) {
    const PATH_FLAGS: &[&str] = &[
        "-newer",
        "-anewer",
        "-cnewer",
        "-mnewer",
        "-samefile",
        "-path",
        "-wholename",
        "-ilname",
        "-lname",
        "-ipath",
        "-iwholename",
        "-files0-from",
    ];
    let newer_pattern = Regex::new(r"^-newer[acmBt][acmtB]$").ok();
    let mut paths: Vec<String> = Vec::new();
    let mut found_non_global_flag = false;
    let mut after_double_dash = false;
    let mut complete = true;

    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg.is_empty() {
            i += 1;
            continue;
        }

        if after_double_dash {
            paths.push(arg.clone());
            i += 1;
            continue;
        }

        if arg == "--" {
            after_double_dash = true;
            i += 1;
            continue;
        }

        if arg.starts_with("-files0-from=") {
            complete = false;
            found_non_global_flag = true;
            i += 1;
            continue;
        }

        if arg.starts_with('-') {
            if ["-H", "-L", "-P"].contains(&arg.as_str()) {
                i += 1;
                continue;
            }

            found_non_global_flag = true;
            let is_newer = newer_pattern
                .as_ref()
                .is_some_and(|regex| regex.is_match(arg));
            if PATH_FLAGS.contains(&arg.as_str()) || is_newer {
                if let Some(next_arg) = args.get(i + 1).filter(|value| !value.is_empty()) {
                    paths.push(next_arg.clone());
                    i += 1;
                } else if arg == "-files0-from" {
                    complete = false;
                }
            }
            i += 1;
            continue;
        }

        if !found_non_global_flag {
            paths.push(arg.clone());
        }
        i += 1;
    }
    let paths = if paths.is_empty() {
        vec![".".to_string()]
    } else {
        paths
    };
    (paths, complete)
}

fn parse_jq_command(args: &[String]) -> (Vec<String>, bool) {
    let mut paths = Vec::new();
    let mut filter_found = false;
    let mut after_double_dash = false;
    let mut complete = true;
    let mut index = 0;

    while index < args.len() {
        let arg = &args[index];
        if !after_double_dash && arg == "--" {
            after_double_dash = true;
            index += 1;
            continue;
        }

        if !after_double_dash && arg.starts_with("--") {
            let (flag, inline) = arg
                .split_once('=')
                .map_or((arg.as_str(), None), |(flag, value)| (flag, Some(value)));
            if flag == "--from-file" {
                let value = if let Some(value) = inline {
                    Some(value)
                } else {
                    args.get(index + 1).map(String::as_str)
                };
                if let Some(value) = value.filter(|value| !value.is_empty()) {
                    paths.push(value.to_owned());
                    filter_found = true;
                    index += usize::from(inline.is_none()) + 1;
                } else {
                    complete = false;
                    break;
                }
                continue;
            }
            if matches!(flag, "--rawfile" | "--slurpfile" | "--argfile") {
                if inline.is_some() {
                    complete = false;
                    break;
                }
                let name = args.get(index + 1).filter(|value| !value.is_empty());
                let file = args.get(index + 2).filter(|value| !value.is_empty());
                if let (Some(_), Some(file)) = (name, file) {
                    paths.push(file.clone());
                    index += 3;
                } else {
                    complete = false;
                    break;
                }
                continue;
            }
            if matches!(flag, "--arg" | "--argjson") {
                if inline.is_some() || index + 2 >= args.len() {
                    complete = false;
                    break;
                }
                index += 3;
                continue;
            }
            if flag == "--expression" {
                if inline.is_some() {
                    filter_found = true;
                    index += 1;
                } else if index + 1 < args.len() {
                    filter_found = true;
                    index += 2;
                } else {
                    complete = false;
                    break;
                }
                continue;
            }
            if matches!(flag, "--indent" | "--library-path") {
                if inline.is_some() {
                    index += 1;
                } else if index + 1 < args.len() {
                    index += 2;
                } else {
                    complete = false;
                    break;
                }
                continue;
            }
            index += 1;
            continue;
        }

        if !after_double_dash && arg.starts_with('-') && arg.len() > 1 {
            let short = &arg[1..];
            for (offset, option) in short.char_indices() {
                let attached = &short[offset + option.len_utf8()..];
                if option == 'f' {
                    filter_found = true;
                    if attached.is_empty() {
                        if let Some(value) = args.get(index + 1).filter(|value| !value.is_empty()) {
                            paths.push(value.clone());
                            index += 1;
                        } else {
                            complete = false;
                        }
                    } else {
                        paths.push(attached.to_owned());
                    }
                    break;
                }
                if option == 'L' {
                    if attached.is_empty() {
                        if index + 1 < args.len() {
                            index += 1;
                        } else {
                            complete = false;
                        }
                    }
                    break;
                }
                if !matches!(
                    option,
                    's' | 'r'
                        | 'j'
                        | 'c'
                        | 'C'
                        | 'M'
                        | 'a'
                        | 'S'
                        | 'R'
                        | 'n'
                        | 'e'
                        | 'b'
                        | 'h'
                        | 'V'
                ) {
                    complete = false;
                    break;
                }
            }
            if !complete {
                break;
            }
            index += 1;
            continue;
        }

        if !filter_found {
            filter_found = true;
        } else {
            paths.push(arg.clone());
        }
        index += 1;
    }

    (paths, complete)
}

/// `PATH_EXTRACTORS[command](args)`.
pub fn path_extract(command: PathCommand, args: &[String], homedir: &str) -> Vec<String> {
    use PathCommand::*;
    match command {
        // cd: special case - all args form one path
        Cd => {
            if args.is_empty() {
                vec![homedir.to_string()]
            } else {
                vec![args.join(" ")]
            }
        }

        // ls: filter flags, default to current dir
        Ls => {
            let paths = filter_out_flags(args);
            if paths.is_empty() {
                vec![".".to_string()]
            } else {
                paths
            }
        }

        // find: collect paths until hitting a real flag, also check
        // path-taking flags.
        Find => parse_find_command(args).0,

        // All simple commands: just filter out flags.
        Mkdir | Touch | Rm | Rmdir | Mv | Cp | Cat | Head | Tail | Sort | Uniq | Wc | Cut
        | Paste | Column | File | Stat | Diff | Awk | Strings | Hexdump | Od | Base64 | Nl
        | Sha256sum | Sha1sum | Md5sum => filter_out_flags(args),

        // tr: special case - skip character sets.
        Tr => {
            let has_delete = args
                .iter()
                .any(|a| a == "-d" || a == "--delete" || (a.starts_with('-') && a.contains('d')));
            let non_flags = filter_out_flags(args);
            let skip = if has_delete { 1 } else { 2 };
            non_flags.into_iter().skip(skip).collect()
        }

        // grep: pattern then paths, defaults to stdin.
        Grep => {
            let paths = parse_grep_command(args).0;
            // Special: if -r/-R flag present and no paths, use current dir.
            if paths.is_empty()
                && args
                    .iter()
                    .any(|a| ["-r", "-R", "--recursive"].contains(&a.as_str()))
            {
                return vec![".".to_string()];
            }
            paths
        }

        // rg: pattern then paths, defaults to current dir.
        Rg => parse_rg_command(args).0,

        // sed: processes files in-place or reads from stdin.
        Sed => {
            let mut paths: Vec<String> = Vec::new();
            let mut skip_next = false;
            let mut script_found = false;
            let mut after_double_dash = false;

            let mut i = 0;
            while i < args.len() {
                if skip_next {
                    skip_next = false;
                    i += 1;
                    continue;
                }

                let arg = &args[i];
                if arg.is_empty() {
                    i += 1;
                    continue;
                }

                if !after_double_dash && arg == "--" {
                    after_double_dash = true;
                    i += 1;
                    continue;
                }

                // Handle flags (only before `--`).
                if !after_double_dash && arg.starts_with('-') {
                    // -f flag: next arg is a script file that needs validation.
                    if ["-f", "--file"].contains(&arg.as_str()) {
                        if let Some(script_file) = args.get(i + 1) {
                            paths.push(script_file.clone());
                            skip_next = true;
                        }
                        script_found = true;
                    }
                    // -e flag: next arg is expression, not a file.
                    else if ["-e", "--expression"].contains(&arg.as_str()) {
                        skip_next = true;
                        script_found = true;
                    }
                    // Combined flags like -ie or -nf.
                    else if arg.contains('e') || arg.contains('f') {
                        script_found = true;
                    }
                    i += 1;
                    continue;
                }

                // First non-flag is the script (if not already found).
                if !script_found {
                    script_found = true;
                    i += 1;
                    continue;
                }

                // Rest are file paths.
                paths.push(arg.clone());
                i += 1;
            }

            paths
        }

        // jq: filter then file paths (similar to grep).
        Jq => parse_jq_command(args).0,

        // git: handle subcommands that access arbitrary files outside the repo.
        Git => {
            // git diff --no-index is special - it explicitly compares files
            // outside git's control.
            if args.first().map(String::as_str) == Some("diff")
                && args.iter().any(|a| a == "--no-index")
            {
                // SECURITY: accepts `--` before file paths.
                let file_paths = filter_out_flags(&args[1..]);
                return file_paths.into_iter().take(2).collect();
            }
            // Other git commands operate within the repository context.
            Vec::new()
        }
    }
}

/// `COMMAND_VALIDATOR` — blocks commands whose flags could bypass path
/// extraction (`--target-directory=PATH`).
pub fn command_validator(command: PathCommand) -> Option<fn(&[String]) -> bool> {
    match command {
        PathCommand::Mv | PathCommand::Cp => {
            Some(|args: &[String]| !args.iter().any(|arg| arg.starts_with('-')))
        }
        _ => None,
    }
}

// ============================================================================
// Path helpers from `utils/permissions/pathValidation.ts` and `utils/path.ts`.
// ============================================================================

/// `expandTilde`.
pub fn expand_tilde(path: &str, homedir: &str, platform_windows: bool) -> String {
    if path == "~" || path.starts_with("~/") || (platform_windows && path.starts_with("~\\")) {
        let rest: String = path.chars().skip(1).collect();
        return format!("{homedir}{rest}");
    }
    path.to_string()
}

/// `isDangerousRemovalPath`.
pub fn is_dangerous_removal_path(
    resolved_path: &str,
    homedir: &str,
    platform_windows: bool,
) -> bool {
    // Callers pass both slash forms; collapse runs so C:\\Windows does not
    // bypass the drive-child check.
    let forward_slashed = collapse_slashes(resolved_path);

    if forward_slashed == "*" || forward_slashed.ends_with("/*") {
        return true;
    }

    let normalized_path = if forward_slashed == "/" {
        forward_slashed.clone()
    } else {
        forward_slashed
            .strip_suffix('/')
            .map(str::to_string)
            .unwrap_or(forward_slashed)
    };

    if normalized_path == "/" {
        return true;
    }

    if is_windows_drive_root(&normalized_path) {
        return true;
    }

    let normalized_home = collapse_slashes(homedir);
    if normalized_path == normalized_home {
        return true;
    }

    // Direct children of root: /usr, /tmp, /etc (but not /usr/local).
    let parent_dir = js_dirname(&normalized_path, platform_windows);
    if parent_dir == "/" {
        return true;
    }

    if is_windows_drive_child(&normalized_path) {
        return true;
    }

    false
}

/// `/[\\/]+/g` → `/`.
fn collapse_slashes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last_was_slash = false;
    for c in text.chars() {
        if c == '\\' || c == '/' {
            if !last_was_slash {
                out.push('/');
            }
            last_was_slash = true;
        } else {
            out.push(c);
            last_was_slash = false;
        }
    }
    out
}

/// `WINDOWS_DRIVE_ROOT_REGEX = /^[A-Za-z]:\/?$/`.
fn is_windows_drive_root(path: &str) -> bool {
    let chars: Vec<char> = path.chars().collect();
    match chars.len() {
        2 => chars[0].is_ascii_alphabetic() && chars[1] == ':',
        3 => chars[0].is_ascii_alphabetic() && chars[1] == ':' && chars[2] == '/',
        _ => false,
    }
}

/// `WINDOWS_DRIVE_CHILD_REGEX = /^[A-Za-z]:\/[^/]+$/`.
fn is_windows_drive_child(path: &str) -> bool {
    let chars: Vec<char> = path.chars().collect();
    if chars.len() < 4 {
        return false;
    }
    chars[0].is_ascii_alphabetic()
        && chars[1] == ':'
        && chars[2] == '/'
        && chars[3..].iter().all(|c| *c != '/')
}

/// `formatDirectoryList`.
pub fn format_directory_list(directories: &[String]) -> String {
    const MAX_DIRS_TO_LIST: usize = 5;
    let dir_count = directories.len();

    let quoted = |dirs: &[String]| -> String {
        dirs.iter()
            .map(|dir| format!("'{dir}'"))
            .collect::<Vec<_>>()
            .join(", ")
    };

    if dir_count <= MAX_DIRS_TO_LIST {
        return quoted(directories);
    }

    let first_dirs = quoted(&directories[..MAX_DIRS_TO_LIST]);
    format!("{first_dirs}, and {} more", dir_count - MAX_DIRS_TO_LIST)
}

/// Node `path.isAbsolute` for the given platform.
pub fn js_is_absolute(path: &str, platform_windows: bool) -> bool {
    let chars: Vec<char> = path.chars().collect();
    if chars.is_empty() {
        return false;
    }
    if platform_windows {
        if chars[0] == '/' || chars[0] == '\\' {
            return true;
        }
        return chars.len() >= 3
            && chars[0].is_ascii_alphabetic()
            && chars[1] == ':'
            && (chars[2] == '/' || chars[2] == '\\');
    }
    chars[0] == '/'
}

/// Node `path.resolve(cwd, path)` for the given platform.
pub fn js_resolve(cwd: &str, path: &str, platform_windows: bool) -> String {
    if platform_windows {
        let cwd = cwd.replace('/', "\\");
        let drive: String = {
            let chars: Vec<char> = cwd.chars().collect();
            if chars.len() >= 2 && chars[1] == ':' && chars[0].is_ascii_alphabetic() {
                chars[..2].iter().collect()
            } else {
                String::new()
            }
        };

        let chars: Vec<char> = path.chars().collect();
        let has_drive = chars.len() >= 2 && chars[1] == ':' && chars[0].is_ascii_alphabetic();
        let root_relative = !chars.is_empty() && (chars[0] == '/' || chars[0] == '\\');

        let combined = if has_drive {
            let path_drive: String = chars[..2].iter().collect();
            let rest: String = chars[2..].iter().collect();
            let rest_rooted = rest.starts_with('\\') || rest.starts_with('/');
            if rest_rooted {
                path.replace('/', "\\")
            } else if !drive.is_empty() && path_drive.eq_ignore_ascii_case(&drive) {
                // Drive-relative on the cwd's own drive: Node/Windows resolve
                // this against that drive's current directory, which for the
                // process's own drive is the cwd (`C:\base\dir` + `C:a` →
                // `C:\base\dir\a`, oracle `normpath-win-oracle7.ts`). Treating
                // it as a rooted path (`C:\a`) put a workspace-relative operand
                // outside the workspace.
                format!("{cwd}\\{}", rest.replace('/', "\\"))
            } else {
                // A foreign drive's current directory is not tracked here, so
                // use Node's fallback: that drive's root.
                format!("{path_drive}\\{}", rest.replace('/', "\\"))
            }
        } else if root_relative {
            format!("{drive}\\{}", path.replace('/', "\\"))
        } else {
            format!("{cwd}\\{}", path.replace('/', "\\"))
        };
        return normalize_windows(&combined);
    }

    if path.starts_with('/') {
        normalize_posix(path)
    } else {
        normalize_posix(&format!("{cwd}/{path}"))
    }
}

/// Normalize a POSIX path: resolve `.` and `..` segments.
fn normalize_posix(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut segments: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if !segments.is_empty() && *segments.last().unwrap() != ".." {
                    segments.pop();
                } else if !absolute {
                    segments.push("..");
                }
            }
            other => segments.push(other),
        }
    }
    let joined = segments.join("/");
    if absolute {
        format!("/{joined}")
    } else if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

/// Normalize a Windows path: backslash separators, resolved `.`/`..`.
fn normalize_windows(path: &str) -> String {
    let drive_len = {
        let chars: Vec<char> = path.chars().collect();
        if chars.len() >= 2 && chars[1] == ':' && chars[0].is_ascii_alphabetic() {
            2
        } else {
            0
        }
    };
    let (drive, rest) = path.split_at(drive_len);
    let absolute = rest.starts_with('\\');
    let mut segments: Vec<&str> = Vec::new();
    for segment in rest.split('\\') {
        match segment {
            "" | "." => {}
            ".." => {
                if !segments.is_empty() && *segments.last().unwrap() != ".." {
                    segments.pop();
                } else if !absolute {
                    segments.push("..");
                }
            }
            other => segments.push(other),
        }
    }
    let joined = segments.join("\\");
    if absolute || !drive.is_empty() {
        format!("{drive}\\{joined}")
    } else if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

/// Node `path.dirname` for the given platform (enough of win32 semantics for
/// removal-path checks: drive roots, drive children and POSIX-style paths).
pub fn js_dirname(path: &str, platform_windows: bool) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let is_sep = |c: char| c == '/' || (platform_windows && c == '\\');
    let chars: Vec<char> = path.chars().collect();

    let root_len = if platform_windows {
        if chars.len() >= 2 && chars[1] == ':' && chars[0].is_ascii_alphabetic() {
            if chars.len() > 2 && is_sep(chars[2]) {
                3
            } else {
                2
            }
        } else if is_sep(chars[0]) {
            1
        } else {
            0
        }
    } else if is_sep(chars[0]) {
        1
    } else {
        0
    };

    // Trim trailing separators down to the root length.
    let mut len = chars.len();
    while len > root_len && is_sep(chars[len - 1]) {
        len -= 1;
    }

    // Find the last separator at or after the root.
    let mut end = len;
    let mut found = false;
    while end > root_len {
        if is_sep(chars[end - 1]) {
            found = true;
            break;
        }
        end -= 1;
    }

    if !found {
        if root_len == 0 {
            return ".".to_string();
        }
        return chars[..root_len].iter().collect();
    }

    // The directory is everything before that separator, with trailing
    // separators trimmed to the root length.
    let mut cut = end - 1;
    while cut > root_len && is_sep(chars[cut - 1]) {
        cut -= 1;
    }
    chars[..cut].iter().collect()
}

// ============================================================================
// `stripSafeWrappers` (bashPermissions.ts) and its helper tables.
// ============================================================================

/// `SAFE_ENV_VARS`.
pub const SAFE_ENV_VARS: &[&str] = &[
    "GOEXPERIMENT",
    "GOOS",
    "GOARCH",
    "CGO_ENABLED",
    "GO111MODULE",
    "RUST_BACKTRACE",
    "RUST_LOG",
    "NODE_ENV",
    "PYTHONUNBUFFERED",
    "PYTHONDONTWRITEBYTECODE",
    "PYTEST_DISABLE_PLUGIN_AUTOLOAD",
    "PYTEST_DEBUG",
    "CODENESS_API_KEY",
    "LANG",
    "LANGUAGE",
    "LC_ALL",
    "LC_CTYPE",
    "LC_TIME",
    "CHARSET",
    "TERM",
    "COLORTERM",
    "NO_COLOR",
    "FORCE_COLOR",
    "TZ",
    "LS_COLORS",
    "LSCOLORS",
    "GREP_COLOR",
    "GREP_COLORS",
    "GCC_COLORS",
    "TIME_STYLE",
    "BLOCK_SIZE",
    "BLOCKSIZE",
];

/// `ANT_ONLY_SAFE_ENV_VARS`.
pub const ANT_ONLY_SAFE_ENV_VARS: &[&str] = &[
    "KUBECONFIG",
    "DOCKER_HOST",
    "AWS_PROFILE",
    "CLOUDSDK_CORE_PROJECT",
    "CLUSTER",
    "COO_CLUSTER",
    "COO_CLUSTER_NAME",
    "COO_NAMESPACE",
    "COO_LAUNCH_YAML_DRY_RUN",
    "SKIP_NODE_VERSION_CHECK",
    "EXPECTTEST_ACCEPT",
    "CI",
    "GIT_LFS_SKIP_SMUDGE",
    "CUDA_VISIBLE_DEVICES",
    "JAX_PLATFORMS",
    "COLUMNS",
    "TMUX",
    "POSTGRESQL_VERSION",
    "FIRESTORE_EMULATOR_HOST",
    "HARNESS_QUIET",
    "TEST_CROSSCHECK_LISTS_MATCH_UPDATE",
    "DBT_PER_DEVELOPER_ENVIRONMENTS",
    "STATSIG_FORD_DB_CHECKS",
    "ANT_ENVIRONMENT",
    "ANT_SERVICE",
    "MONOREPO_ROOT_DIR",
    "PYENV_VERSION",
    "PGPASSWORD",
    "GH_TOKEN",
    "GROWTHBOOK_API_KEY",
];

/// `stripCommentLines`: drop lines that are empty or start with `#`; when all
/// lines are comments, return the original command.
fn strip_comment_lines(command: &str) -> String {
    let lines: Vec<&str> = command.split('\n').collect();
    let non_comment_lines: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|line| {
            let trimmed = line.trim();
            !trimmed.is_empty() && !trimmed.starts_with('#')
        })
        .collect();

    if non_comment_lines.is_empty() {
        return command.to_string();
    }

    non_comment_lines.join("\n")
}

/// `ENV_VAR_PATTERN = /^([A-Za-z_][A-Za-z0-9_]*)=([A-Za-z0-9_./:-]+)[ \t]+/`.
/// Returns the matched variable name.
fn match_env_var_prefix(command: &str) -> Option<(String, usize)> {
    let bytes: Vec<char> = command.chars().collect();
    let mut i = 0;
    if i >= bytes.len() || !(bytes[i].is_ascii_alphabetic() || bytes[i] == '_') {
        return None;
    }
    i += 1;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == '_') {
        i += 1;
    }
    if bytes.get(i) != Some(&'=') {
        return None;
    }
    let name: String = bytes[..i].iter().collect();
    i += 1;
    let value_start = i;
    while i < bytes.len()
        && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], '_' | '.' | '/' | ':' | '-'))
    {
        i += 1;
    }
    if i == value_start {
        return None;
    }
    if !matches!(bytes.get(i), Some(' ') | Some('\t')) {
        return None;
    }
    // The pattern consumes the value plus one whitespace character.
    Some((name, i + 1))
}

/// `stripSafeWrappers`.
pub fn strip_safe_wrappers(command: &str, user_type_is_ant: bool) -> String {
    let mut stripped = command.to_string();
    let mut previous_stripped = String::new();

    // Phase 1: Strip leading env vars and comments only.
    while stripped != previous_stripped {
        previous_stripped = stripped.clone();
        stripped = strip_comment_lines(&stripped);

        if let Some((var_name, consumed)) = match_env_var_prefix(&stripped) {
            let is_ant_only_safe =
                user_type_is_ant && ANT_ONLY_SAFE_ENV_VARS.contains(&var_name.as_str());
            if SAFE_ENV_VARS.contains(&var_name.as_str()) || is_ant_only_safe {
                stripped = stripped.chars().skip(consumed).collect();
            }
        }
    }

    // Phase 2: Strip wrapper commands and comments only. Do NOT strip env vars.
    previous_stripped = String::new();
    while stripped != previous_stripped {
        previous_stripped = stripped.clone();
        stripped = strip_comment_lines(&stripped);
        stripped = strip_wrapper_patterns(&stripped);
    }

    stripped.trim().to_string()
}

/// The six `SAFE_WRAPPER_PATTERNS` anchors, applied as `String.replace` with
/// the `g` flag.
fn strip_wrapper_patterns(command: &str) -> String {
    let mut text = command.to_string();
    text = strip_timeout_prefix(&text);
    text = strip_time_prefix(&text);
    text = strip_nice_prefix(&text);
    text = strip_stdbuf_prefix(&text);
    text = strip_nohup_prefix(&text);
    text = strip_env_prefix(&text);
    text
}

/// `/^timeout[ \t]+(?:(?:--(?:foreground|preserve-status|verbose)|--(?:kill-after|signal)=[A-Za-z0-9_.+-]+|--(?:kill-after|signal)[ \t]+[A-Za-z0-9_.+-]+|-v|-[ks][ \t]+[A-Za-z0-9_.+-]+|-[ks][A-Za-z0-9_.+-]+)[ \t]+)*(?:--[ \t]+)?\d+(?:\.\d+)?[smhd]?[ \t]+/`
fn strip_timeout_prefix(command: &str) -> String {
    let chars: Vec<char> = command.chars().collect();
    let mut i = 0;
    if !starts_with_at(&chars, i, "timeout") {
        return command.to_string();
    }
    i += "timeout".chars().count();
    if !matches!(chars.get(i), Some(' ') | Some('\t')) {
        return command.to_string();
    }
    i += 1;
    while matches!(chars.get(i), Some(' ') | Some('\t')) {
        i += 1;
    }

    // Zero or more flags.
    loop {
        let Some((next, consumed)) = match_timeout_flag(&chars, i) else {
            break;
        };
        i = next;
        if consumed {
            // Consume the horizontal whitespace after the flag.
            if !matches!(chars.get(i), Some(' ') | Some('\t')) {
                return command.to_string();
            }
            while matches!(chars.get(i), Some(' ') | Some('\t')) {
                i += 1;
            }
        }
    }

    // Optional `--`.
    if chars.get(i) == Some(&'-') && chars.get(i + 1) == Some(&'-') {
        let mut j = i + 2;
        if !matches!(chars.get(j), Some(' ') | Some('\t')) {
            return command.to_string();
        }
        while matches!(chars.get(j), Some(' ') | Some('\t')) {
            j += 1;
        }
        i = j;
    }

    // Duration.
    let duration_start = i;
    while chars.get(i).is_some_and(|c| c.is_ascii_digit()) {
        i += 1;
    }
    if i == duration_start {
        return command.to_string();
    }
    if chars.get(i) == Some(&'.') {
        let mut j = i + 1;
        while chars.get(j).is_some_and(|c| c.is_ascii_digit()) {
            j += 1;
        }
        if j > i + 1 {
            i = j;
        }
    }
    if chars
        .get(i)
        .is_some_and(|c| matches!(c, 's' | 'm' | 'h' | 'd'))
    {
        i += 1;
    }
    if !matches!(chars.get(i), Some(' ') | Some('\t')) {
        return command.to_string();
    }
    while matches!(chars.get(i), Some(' ') | Some('\t')) {
        i += 1;
    }
    chars[i..].iter().collect()
}

/// One timeout flag match at `index`; `consumed` reports whether the match
/// ends with the required trailing whitespace.
fn match_timeout_flag(chars: &[char], index: usize) -> Option<(usize, bool)> {
    let rest: String = chars[index..].iter().collect();
    for flag in ["--foreground", "--preserve-status", "--verbose"] {
        if rest.starts_with(flag)
            && matches!(
                chars.get(index + flag.chars().count()),
                Some(' ') | Some('\t')
            )
        {
            let mut i = index + flag.chars().count();
            while matches!(chars.get(i), Some(' ') | Some('\t')) {
                i += 1;
            }
            return Some((i, false));
        }
    }
    for flag in ["--kill-after=", "--signal="] {
        if let Some(value) = rest.strip_prefix(flag) {
            let value_len = value
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '+' | '-'))
                .count();
            if value_len > 0 {
                let mut i = index + flag.chars().count() + value_len;
                if matches!(chars.get(i), Some(' ') | Some('\t')) {
                    while matches!(chars.get(i), Some(' ') | Some('\t')) {
                        i += 1;
                    }
                    return Some((i, false));
                }
            }
        }
    }
    for flag in ["--kill-after", "--signal"] {
        if rest.starts_with(flag) {
            let after = index + flag.chars().count();
            if matches!(chars.get(after), Some(' ') | Some('\t')) {
                let mut i = after;
                while matches!(chars.get(i), Some(' ') | Some('\t')) {
                    i += 1;
                }
                let value_len = chars[i..]
                    .iter()
                    .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '+' | '-'))
                    .count();
                if value_len > 0 {
                    let mut j = i + value_len;
                    if matches!(chars.get(j), Some(' ') | Some('\t')) {
                        while matches!(chars.get(j), Some(' ') | Some('\t')) {
                            j += 1;
                        }
                        return Some((j, false));
                    }
                }
            }
        }
    }
    if rest.starts_with("-v") && matches!(chars.get(index + 2), Some(' ') | Some('\t')) {
        let mut i = index + 2;
        while matches!(chars.get(i), Some(' ') | Some('\t')) {
            i += 1;
        }
        return Some((i, false));
    }
    for flag in ["-k", "-s"] {
        if rest.starts_with(flag) {
            let after = index + 2;
            if matches!(chars.get(after), Some(' ') | Some('\t')) {
                let mut i = after;
                while matches!(chars.get(i), Some(' ') | Some('\t')) {
                    i += 1;
                }
                let value_len = chars[i..]
                    .iter()
                    .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '+' | '-'))
                    .count();
                if value_len > 0 {
                    let mut j = i + value_len;
                    if matches!(chars.get(j), Some(' ') | Some('\t')) {
                        while matches!(chars.get(j), Some(' ') | Some('\t')) {
                            j += 1;
                        }
                        return Some((j, false));
                    }
                }
            }
            // Fused form: -k9, -sTERM.
            let value_len = rest[2..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '+' | '-'))
                .count();
            if value_len > 0 {
                let mut j = index + 2 + value_len;
                if matches!(chars.get(j), Some(' ') | Some('\t')) {
                    while matches!(chars.get(j), Some(' ') | Some('\t')) {
                        j += 1;
                    }
                    return Some((j, false));
                }
            }
        }
    }
    None
}

/// `/^time[ \t]+(?:--[ \t]+)?/`.
fn strip_time_prefix(command: &str) -> String {
    let chars: Vec<char> = command.chars().collect();
    let mut i = 0;
    if !starts_with_at(&chars, i, "time") {
        return command.to_string();
    }
    i += 4;
    if !matches!(chars.get(i), Some(' ') | Some('\t')) {
        return command.to_string();
    }
    while matches!(chars.get(i), Some(' ') | Some('\t')) {
        i += 1;
    }
    if chars.get(i) == Some(&'-')
        && chars.get(i + 1) == Some(&'-')
        && matches!(chars.get(i + 2), Some(' ') | Some('\t'))
    {
        i += 2;
        while matches!(chars.get(i), Some(' ') | Some('\t')) {
            i += 1;
        }
    }
    chars[i..].iter().collect()
}

/// `/^nice(?:[ \t]+-n[ \t]+-?\d+|[ \t]+-\d+)?[ \t]+(?:--[ \t]+)?/`.
fn strip_nice_prefix(command: &str) -> String {
    let chars: Vec<char> = command.chars().collect();
    let mut i = 0;
    if !starts_with_at(&chars, i, "nice") {
        return command.to_string();
    }
    i += 4;
    if !matches!(chars.get(i), Some(' ') | Some('\t')) {
        return command.to_string();
    }
    // Optional adjustment.
    let mut j = i;
    while matches!(chars.get(j), Some(' ') | Some('\t')) {
        j += 1;
    }
    if starts_with_at(&chars, j, "-n") {
        let mut k = j + 2;
        if matches!(chars.get(k), Some(' ') | Some('\t')) {
            while matches!(chars.get(k), Some(' ') | Some('\t')) {
                k += 1;
            }
            if chars.get(k) == Some(&'-') {
                k += 1;
            }
            let digit_start = k;
            while chars.get(k).is_some_and(|c| c.is_ascii_digit()) {
                k += 1;
            }
            if k > digit_start && matches!(chars.get(k), Some(' ') | Some('\t')) {
                i = k;
            }
        }
    } else if chars.get(j) == Some(&'-') {
        let mut k = j + 1;
        let digit_start = k;
        while chars.get(k).is_some_and(|c| c.is_ascii_digit()) {
            k += 1;
        }
        if k > digit_start && matches!(chars.get(k), Some(' ') | Some('\t')) {
            i = k;
        }
    }
    if i == 4 {
        // No adjustment consumed: `nice cmd`.
    }
    while matches!(chars.get(i), Some(' ') | Some('\t')) {
        i += 1;
    }
    if chars.get(i) == Some(&'-')
        && chars.get(i + 1) == Some(&'-')
        && matches!(chars.get(i + 2), Some(' ') | Some('\t'))
    {
        i += 2;
        while matches!(chars.get(i), Some(' ') | Some('\t')) {
            i += 1;
        }
    }
    chars[i..].iter().collect()
}

/// `/^stdbuf(?:[ \t]+-[ioe][LN0-9]+)+[ \t]+(?:--[ \t]+)?/`.
fn strip_stdbuf_prefix(command: &str) -> String {
    let chars: Vec<char> = command.chars().collect();
    let mut i = 0;
    if !starts_with_at(&chars, i, "stdbuf") {
        return command.to_string();
    }
    i += 6;
    let mut matched_any = false;
    loop {
        if !matches!(chars.get(i), Some(' ') | Some('\t')) {
            break;
        }
        let mut j = i;
        while matches!(chars.get(j), Some(' ') | Some('\t')) {
            j += 1;
        }
        if chars.get(j) != Some(&'-')
            || !matches!(chars.get(j + 1), Some('i') | Some('o') | Some('e'))
        {
            break;
        }
        let mut k = j + 2;
        let value_start = k;
        while chars
            .get(k)
            .is_some_and(|c| matches!(c, 'L' | 'N' | '0'..='9'))
        {
            k += 1;
        }
        if k == value_start {
            break;
        }
        i = k;
        matched_any = true;
    }
    if !matched_any {
        return command.to_string();
    }
    if !matches!(chars.get(i), Some(' ') | Some('\t')) {
        return command.to_string();
    }
    while matches!(chars.get(i), Some(' ') | Some('\t')) {
        i += 1;
    }
    if chars.get(i) == Some(&'-')
        && chars.get(i + 1) == Some(&'-')
        && matches!(chars.get(i + 2), Some(' ') | Some('\t'))
    {
        i += 2;
        while matches!(chars.get(i), Some(' ') | Some('\t')) {
            i += 1;
        }
    }
    chars[i..].iter().collect()
}

/// `/^nohup[ \t]+(?:--[ \t]+)?/`.
fn strip_nohup_prefix(command: &str) -> String {
    let chars: Vec<char> = command.chars().collect();
    let mut i = 0;
    if !starts_with_at(&chars, i, "nohup") {
        return command.to_string();
    }
    i += 5;
    if !matches!(chars.get(i), Some(' ') | Some('\t')) {
        return command.to_string();
    }
    while matches!(chars.get(i), Some(' ') | Some('\t')) {
        i += 1;
    }
    if chars.get(i) == Some(&'-')
        && chars.get(i + 1) == Some(&'-')
        && matches!(chars.get(i + 2), Some(' ') | Some('\t'))
    {
        i += 2;
        while matches!(chars.get(i), Some(' ') | Some('\t')) {
            i += 1;
        }
    }
    chars[i..].iter().collect()
}

/// `/^env[ \t]+(?:(?:-[i0v]|(?:-u[ \t]+[A-Za-z_][A-Za-z0-9_]*)|(?:[A-Za-z_][A-Za-z0-9_]*=[A-Za-z0-9_./:-]+))[ \t]+)*/`
/// Strips the `env` command prefix along with its flags and variable assignments.
fn strip_env_prefix(command: &str) -> String {
    let chars: Vec<char> = command.chars().collect();
    let mut i = 0;
    if !starts_with_at(&chars, i, "env") {
        return command.to_string();
    }
    i += 3;
    if !matches!(chars.get(i), Some(' ') | Some('\t')) {
        return command.to_string();
    }
    while matches!(chars.get(i), Some(' ') | Some('\t')) {
        i += 1;
    }

    // Strip flags and variable assignments
    loop {
        let start = i;

        // Check for VAR=VALUE pattern
        if chars
            .get(i)
            .is_some_and(|c| c.is_ascii_alphabetic() || *c == '_')
        {
            let var_start = i;
            i += 1;
            while chars
                .get(i)
                .is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_')
            {
                i += 1;
            }
            if chars.get(i) == Some(&'=') {
                // This is a variable assignment, skip the value
                i += 1;
                while chars.get(i).is_some_and(|c| {
                    c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | ':' | '-')
                }) {
                    i += 1;
                }
                // Must be followed by whitespace
                if !matches!(chars.get(i), Some(' ') | Some('\t')) {
                    // Not a valid env pattern, return original
                    return command.to_string();
                }
                while matches!(chars.get(i), Some(' ') | Some('\t')) {
                    i += 1;
                }
                continue;
            } else {
                // Not a variable assignment, reset and break
                i = var_start;
                break;
            }
        }

        // Check for flags: -i, -0, -v
        if chars.get(i) == Some(&'-') {
            if matches!(chars.get(i + 1), Some('i') | Some('0') | Some('v')) {
                i += 2;
                if !matches!(chars.get(i), Some(' ') | Some('\t')) {
                    return command.to_string();
                }
                while matches!(chars.get(i), Some(' ') | Some('\t')) {
                    i += 1;
                }
                continue;
            } else if chars.get(i + 1) == Some(&'u') {
                // -u FLAG requires an argument
                i += 2;
                if !matches!(chars.get(i), Some(' ') | Some('\t')) {
                    return command.to_string();
                }
                while matches!(chars.get(i), Some(' ') | Some('\t')) {
                    i += 1;
                }
                // Skip the variable name
                if !chars
                    .get(i)
                    .is_some_and(|c| c.is_ascii_alphabetic() || *c == '_')
                {
                    return command.to_string();
                }
                i += 1;
                while chars
                    .get(i)
                    .is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_')
                {
                    i += 1;
                }
                if !matches!(chars.get(i), Some(' ') | Some('\t')) {
                    return command.to_string();
                }
                while matches!(chars.get(i), Some(' ') | Some('\t')) {
                    i += 1;
                }
                continue;
            } else {
                // Unknown flag, fail closed
                return command.to_string();
            }
        }

        // No more flags or assignments
        if i == start {
            break;
        }
    }

    // Must have consumed something and have a command remaining
    if i >= chars.len() {
        return command.to_string();
    }

    chars[i..].iter().collect()
}

fn starts_with_at(chars: &[char], index: usize, text: &str) -> bool {
    let mut i = index;
    for c in text.chars() {
        if chars.get(i) != Some(&c) {
            return false;
        }
        i += 1;
    }
    true
}

// ============================================================================
// Validators.
// ============================================================================

/// The fields of `ToolPermissionContext` the ported code reads directly. The
/// rules live behind the injected `validate_path`.
#[derive(Clone, Debug, Default)]
pub struct ToolPermissionContext {
    /// `mode`: `default`, `acceptEdits`, `plan`, ...
    pub mode: String,
    /// `additionalWorkingDirectories` keys.
    pub additional_working_directories: Vec<String>,
    /// `getOriginalCwd()`.
    pub original_cwd: String,
}

/// `ResolvedPathCheckResult` — what `validatePath` returns.
#[derive(Clone, Debug)]
pub struct ResolvedPathCheckResult {
    pub allowed: bool,
    pub resolved_path: String,
    pub decision_reason: Option<PermissionDecisionReason>,
}

/// A shell AST redirect (`Redirect` from utils/bash/ast.ts).
#[derive(Clone, Debug)]
pub struct AstRedirect {
    /// The operator: `>`, `>|`, `&>`, `>>`, `&>>`, `>&`, `<`, `<<`, `<&`, `<<<`.
    pub op: String,
    pub target: String,
}

/// A shell AST simple command (`SimpleCommand` from utils/bash/ast.ts), as far
/// as the argv path needs it.
#[derive(Clone, Debug)]
pub struct SimpleCommandArgv {
    pub argv: Vec<String>,
    /// The command's raw text span (`cmd.text`).
    pub text: String,
}

/// Everything `pathValidation.ts` imports from outside this module set.
pub struct PathValidationDeps<'a> {
    pub platform_windows: bool,
    pub user_type_is_ant: bool,
    /// `homedir()`.
    pub homedir: &'a dyn Fn() -> String,
    /// `validatePath` from utils/permissions/pathValidation.ts.
    pub validate_path: &'a dyn Fn(
        &str,
        &str,
        &ToolPermissionContext,
        FileOperationType,
    ) -> ResolvedPathCheckResult,
    /// `getDirectoryForPath` from utils/path.ts.
    pub get_directory_for_path: &'a dyn Fn(&str) -> String,
    /// `createReadRuleSuggestion` from PermissionUpdate.ts.
    pub create_read_rule_suggestion: &'a dyn Fn(&str) -> Option<serde_json::Value>,
}

/// `allWorkingDirectories`: `Set([getOriginalCwd(), ...additional] )`.
fn all_working_directories(context: &ToolPermissionContext) -> Vec<String> {
    let mut dirs: Vec<String> = Vec::new();
    dirs.push(context.original_cwd.clone());
    for dir in &context.additional_working_directories {
        if !dirs.contains(dir) {
            dirs.push(dir.clone());
        }
    }
    dirs
}

/// `checkDangerousRemovalPaths`.
fn check_dangerous_removal_paths(
    command: PathCommand,
    args: &[String],
    cwd: &str,
    deps: &PathValidationDeps<'_>,
) -> PermissionResult {
    let homedir = (deps.homedir)();
    let paths = path_extract(command, args, &homedir);
    let name = command.name();

    for path in paths {
        // Expand tilde and resolve to an absolute path (without resolving
        // symlinks: dangerous paths like /tmp must be caught even when /tmp is
        // a symlink).
        let unquoted = strip_surrounding_quotes(&path);
        let clean_path = expand_tilde(&unquoted, &homedir, deps.platform_windows);
        let absolute_path = if js_is_absolute(&clean_path, deps.platform_windows) {
            clean_path
        } else {
            js_resolve(cwd, &clean_path, deps.platform_windows)
        };

        if is_dangerous_removal_path(&absolute_path, &homedir, deps.platform_windows) {
            return PermissionResult {
                behavior: PermissionBehavior::Ask,
                message: Some(format!(
                    "Dangerous {name} operation detected: '{absolute_path}'\n\nThis command would remove a critical system directory. This requires explicit approval and cannot be auto-allowed by permission rules."
                )),
                decision_reason: Some(PermissionDecisionReason::SafetyCheck {
                    reason: format!("Dangerous {name} operation on critical path: {absolute_path}"),
                    classifier_approvable: false,
                }),
                suggestions: Some(Vec::new()),
                updated_input: None,
                blocked_path: None,
            };
        }
    }

    // No dangerous paths found.
    PermissionResult::passthrough(&format!(
        "No dangerous removals detected for {name} command"
    ))
}

/// `path.replace(/^['"]|['"]$/g, '')` — one leading and one trailing quote.
fn strip_surrounding_quotes(path: &str) -> String {
    let mut text = path;
    if let Some(rest) = text.strip_prefix('\'').or_else(|| text.strip_prefix('"')) {
        text = rest;
    }
    if let Some(rest) = text.strip_suffix('\'').or_else(|| text.strip_suffix('"')) {
        text = rest;
    }
    text.to_string()
}

/// Keep the first useful ask, but never hide a mandatory safety check behind
/// an ordinary (permission-rule-overridable) ask. Callers still scan for denies.
fn remember_path_ask(first_ask: &mut Option<PermissionResult>, result: PermissionResult) {
    if result.behavior == PermissionBehavior::Ask
        && (first_ask.is_none()
            || (matches!(
                result.decision_reason,
                Some(PermissionDecisionReason::SafetyCheck { .. })
            ) && !matches!(
                first_ask.as_ref().and_then(|ask| ask.decision_reason.as_ref()),
                Some(PermissionDecisionReason::SafetyCheck { .. })
            )))
    {
        *first_ask = Some(result);
    }
}

fn find_files0_from_operands(args: &[String]) -> Vec<String> {
    let mut files = Vec::new();
    let mut after_double_dash = false;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--" && !after_double_dash {
            after_double_dash = true;
            index += 1;
            continue;
        }
        if !after_double_dash && arg == "-files0-from" {
            if let Some(value) = args.get(index + 1) {
                files.push(value.clone());
            }
            index += 1;
        }
        index += 1;
    }
    files
}

fn read_find_files0_list(path: &Path) -> Result<Vec<String>, String> {
    const MAX_LIST_BYTES: u64 = 1024 * 1024;
    let file = fs::File::open(path).map_err(|error| error.to_string())?;
    let mut bytes = Vec::new();
    file.take(MAX_LIST_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_LIST_BYTES {
        return Err(format!("list exceeds {MAX_LIST_BYTES} bytes"));
    }
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let text = std::str::from_utf8(&bytes).map_err(|error| error.to_string())?;
    let trailing_nul = text.ends_with('\0');
    let mut entries: Vec<&str> = text.split('\0').collect();
    if trailing_nul {
        entries.pop();
    }
    if entries.iter().any(|entry| entry.is_empty()) {
        return Err("list contains an empty path".to_owned());
    }
    Ok(entries.into_iter().map(str::to_owned).collect())
}

fn file_option_operands_complete(command: PathCommand, args: &[String]) -> bool {
    match command {
        PathCommand::Grep => parse_grep_command(args).1,
        PathCommand::Rg => parse_rg_command(args).1,
        PathCommand::Find => parse_find_command(args).1,
        PathCommand::Jq => parse_jq_command(args).1,
        _ => true,
    }
}

/// `validateCommandPaths`.
fn validate_command_paths(
    command: PathCommand,
    args: &[String],
    cwd: &str,
    context: &ToolPermissionContext,
    compound_command_has_cd: Option<bool>,
    operation_type_override: Option<FileOperationType>,
    deps: &PathValidationDeps<'_>,
) -> PermissionResult {
    let homedir = (deps.homedir)();
    let paths = path_extract(command, args, &homedir);
    let operation_type = operation_type_override.unwrap_or_else(|| command_operation_type(command));
    let name = command.name();
    let mut first_ask = None;

    // SECURITY: command-specific validators (mv/cp block ALL flags).
    if let Some(validator) = command_validator(command)
        && !validator(args)
    {
        remember_path_ask(
            &mut first_ask,
            PermissionResult {
                behavior: PermissionBehavior::Ask,
                message: Some(format!(
                    "{name} with flags requires manual approval to ensure path safety. For security, Claude Code cannot automatically validate {name} commands that use flags, as some flags like --target-directory=PATH can bypass path validation."
                )),
                decision_reason: Some(PermissionDecisionReason::Other {
                    reason: format!("{name} command with flags requires manual approval"),
                }),
                suggestions: None,
                updated_input: None,
                blocked_path: None,
            },
        );
    }

    if !file_option_operands_complete(command, args) {
        remember_path_ask(
            &mut first_ask,
            PermissionResult {
                behavior: PermissionBehavior::Ask,
                message: Some(format!(
                    "{name} has a file option with a missing operand; manual approval is required to ensure path safety."
                )),
                decision_reason: Some(PermissionDecisionReason::Other {
                    reason: format!("{name} file option is missing its required operand"),
                }),
                suggestions: None,
                updated_input: None,
                blocked_path: None,
            },
        );
    }

    // SECURITY: Block write operations in compound commands containing 'cd'.
    if compound_command_has_cd == Some(true) && operation_type != FileOperationType::Read {
        remember_path_ask(
            &mut first_ask,
            PermissionResult {
                behavior: PermissionBehavior::Ask,
                message: Some(
                    "Commands that change directories and perform write operations require explicit approval to ensure paths are evaluated correctly. For security, Claude Code cannot automatically determine the final working directory when 'cd' is used in compound commands."
                        .to_string(),
                ),
                decision_reason: Some(PermissionDecisionReason::Other {
                    reason:
                        "Compound command contains cd with write operation - manual approval required to prevent path resolution bypass"
                            .to_string(),
                }),
                suggestions: None,
                updated_input: None,
                blocked_path: None,
            },
        );
    }

    let find_list_files = if command == PathCommand::Find {
        find_files0_from_operands(args)
    } else {
        Vec::new()
    };
    let mut readable_find_lists = Vec::new();
    let mut handle_result = |result: ResolvedPathCheckResult| -> Option<PermissionResult> {
        if result.allowed {
            return None;
        }
        let working_dirs = all_working_directories(context);
        let dir_list_str = format_directory_list(&working_dirs);
        let message = match &result.decision_reason {
            Some(PermissionDecisionReason::Other { reason })
            | Some(PermissionDecisionReason::SafetyCheck { reason, .. }) => reason.clone(),
            _ => format!(
                "{name} in '{}' was blocked. For security, Claude Code may only {} the allowed working directories for this session: {dir_list_str}.",
                result.resolved_path,
                action_verb(command)
            ),
        };

        if matches!(
            result.decision_reason,
            Some(PermissionDecisionReason::Rule { .. })
        ) {
            return Some(PermissionResult {
                behavior: PermissionBehavior::Deny,
                message: Some(message),
                decision_reason: result.decision_reason,
                suggestions: None,
                updated_input: None,
                blocked_path: None,
            });
        }

        remember_path_ask(
            &mut first_ask,
            PermissionResult {
                behavior: PermissionBehavior::Ask,
                message: Some(message),
                decision_reason: result.decision_reason,
                suggestions: None,
                updated_input: None,
                blocked_path: Some(result.resolved_path),
            },
        );
        None
    };

    for path in paths {
        let result = (deps.validate_path)(&path, cwd, context, operation_type);
        if find_list_files.contains(&path) && result.allowed {
            readable_find_lists.push(result.resolved_path.clone());
        }
        if let Some(result) = handle_result(result) {
            return result;
        }
    }

    for list in readable_find_lists {
        match read_find_files0_list(Path::new(&list)) {
            Ok(entries) => {
                for entry in entries {
                    let result = (deps.validate_path)(&entry, cwd, context, operation_type);
                    if let Some(result) = handle_result(result) {
                        return result;
                    }
                }
            }
            Err(reason) => {
                let result = ResolvedPathCheckResult {
                    allowed: false,
                    resolved_path: list.clone(),
                    decision_reason: Some(PermissionDecisionReason::Other {
                        reason: format!(
                            "find -files0-from list '{list}' cannot be fully validated: {reason}"
                        ),
                    }),
                };
                if let Some(result) = handle_result(result) {
                    return result;
                }
            }
        }
    }

    first_ask.unwrap_or_else(|| {
        PermissionResult::passthrough(&format!("Path validation passed for {name} command"))
    })
}

/// `createPathChecker`'s returned function.
fn create_path_checker(
    command: PathCommand,
    operation_type_override: Option<FileOperationType>,
    args: &[String],
    cwd: &str,
    context: &ToolPermissionContext,
    compound_command_has_cd: Option<bool>,
    deps: &PathValidationDeps<'_>,
) -> PermissionResult {
    // First check normal path validation (which includes explicit deny rules).
    let mut result = validate_command_paths(
        command,
        args,
        cwd,
        context,
        compound_command_has_cd,
        operation_type_override,
        deps,
    );

    // If explicitly denied, respect that.
    if result.behavior == PermissionBehavior::Deny {
        return result;
    }

    // Check for dangerous removal paths AFTER explicit deny rules. Do not
    // replace a mandatory SafetyCheck with an ordinary, overridable ask.
    if matches!(command, PathCommand::Rm | PathCommand::Rmdir) {
        let dangerous_path_result = check_dangerous_removal_paths(command, args, cwd, deps);
        if dangerous_path_result.behavior != PermissionBehavior::Passthrough
            && !matches!(
                result.decision_reason,
                Some(PermissionDecisionReason::SafetyCheck { .. })
            )
        {
            return dangerous_path_result;
        }
    }

    if result.behavior == PermissionBehavior::Passthrough {
        return result;
    }

    // If it's an ask decision, add suggestions based on the operation type.
    if result.behavior == PermissionBehavior::Ask {
        let operation_type =
            operation_type_override.unwrap_or_else(|| command_operation_type(command));
        let mut suggestions: Vec<serde_json::Value> = Vec::new();

        if let Some(blocked_path) = &result.blocked_path {
            let dir_path = (deps.get_directory_for_path)(blocked_path);
            if operation_type == FileOperationType::Read {
                // For read operations, suggest a Read rule for the directory.
                if let Some(suggestion) = (deps.create_read_rule_suggestion)(&dir_path) {
                    suggestions.push(suggestion);
                }
            } else {
                // For write/create operations, suggest adding the directory.
                suggestions.push(serde_json::json!({
                    "type": "addDirectories",
                    "directories": [dir_path],
                    "destination": "session",
                }));
            }
        }

        // For write operations, also suggest enabling accept-edits mode.
        if matches!(
            operation_type,
            FileOperationType::Write | FileOperationType::Create
        ) {
            suggestions.push(serde_json::json!({
                "type": "setMode",
                "mode": "acceptEdits",
                "destination": "session",
            }));
        }

        result.suggestions = Some(suggestions);
    }

    result
}

/// `parseCommandArguments` — shell-quote tokens with globs mapped to strings.
fn parse_command_arguments(cmd: &str) -> Vec<String> {
    let Ok(tokens) = parse_shell_tokens(cmd, &preserve_env) else {
        // Malformed shell syntax, return empty array.
        return Vec::new();
    };
    let mut extracted: Vec<String> = Vec::new();
    for token in tokens {
        match token {
            ShellToken::Str(text) => extracted.push(text),
            ShellToken::Glob(pattern) => extracted.push(pattern),
            ShellToken::Op(_) | ShellToken::Comment(_) => {}
        }
    }
    extracted
}

/// `validateSinglePathCommand`.
fn validate_single_path_command(
    cmd: &str,
    cwd: &str,
    context: &ToolPermissionContext,
    compound_command_has_cd: Option<bool>,
    deps: &PathValidationDeps<'_>,
) -> PermissionResult {
    // SECURITY: Strip wrapper commands (timeout, nice, nohup, time) before
    // extracting the base command.
    let stripped_cmd = strip_safe_wrappers(cmd, deps.user_type_is_ant);

    // Parse command into arguments, handling quotes and globs.
    let extracted_args = parse_command_arguments(&stripped_cmd);
    let Some((base_cmd, args)) = extracted_args.split_first() else {
        return PermissionResult::passthrough("Empty command - no paths to validate");
    };

    let Some(command) = PathCommand::from_name(base_cmd) else {
        return PermissionResult::passthrough(&format!(
            "Command '{base_cmd}' is not a path-restricted command"
        ));
    };

    // For read-only sed commands, validate file paths as read operations.
    let operation_type_override = if command == PathCommand::Sed
        && super::bash_semantics::sed_command_is_allowed_by_allowlist(&stripped_cmd, false)
    {
        Some(FileOperationType::Read)
    } else {
        None
    };

    create_path_checker(
        command,
        operation_type_override,
        args,
        cwd,
        context,
        compound_command_has_cd,
        deps,
    )
}

/// `validateSinglePathCommandArgv`.
fn validate_single_path_command_argv(
    cmd: &SimpleCommandArgv,
    cwd: &str,
    context: &ToolPermissionContext,
    compound_command_has_cd: Option<bool>,
    deps: &PathValidationDeps<'_>,
) -> PermissionResult {
    let argv = strip_wrappers_from_argv(&cmd.argv);
    let Some((base_cmd, args)) = argv.split_first() else {
        return PermissionResult::passthrough("Empty command - no paths to validate");
    };

    let Some(command) = PathCommand::from_name(base_cmd) else {
        return PermissionResult::passthrough(&format!(
            "Command '{base_cmd}' is not a path-restricted command"
        ));
    };

    // sed read-only override: use .text for the allowlist check since it takes
    // a string; `.text` is the raw tree-sitter span, so strip wrappers here too.
    let operation_type_override = if command == PathCommand::Sed
        && super::bash_semantics::sed_command_is_allowed_by_allowlist(
            &strip_safe_wrappers(&cmd.text, deps.user_type_is_ant),
            false,
        ) {
        Some(FileOperationType::Read)
    } else {
        None
    };

    create_path_checker(
        command,
        operation_type_override,
        args,
        cwd,
        context,
        compound_command_has_cd,
        deps,
    )
}

/// `validateOutputRedirections`.
fn validate_output_redirections(
    redirections: &[OutputRedirection],
    cwd: &str,
    context: &ToolPermissionContext,
    compound_command_has_cd: Option<bool>,
    deps: &PathValidationDeps<'_>,
) -> PermissionResult {
    let mut first_ask = None;
    // SECURITY: Block output redirections in compound commands containing 'cd'.
    if compound_command_has_cd == Some(true) && !redirections.is_empty() {
        remember_path_ask(
            &mut first_ask,
            PermissionResult {
                behavior: PermissionBehavior::Ask,
                message: Some(
                    "Commands that change directories and write via output redirection require explicit approval to ensure paths are evaluated correctly. For security, Claude Code cannot automatically determine the final working directory when 'cd' is used in compound commands."
                        .to_string(),
                ),
                decision_reason: Some(PermissionDecisionReason::Other {
                    reason:
                        "Compound command contains cd with output redirection - manual approval required to prevent path resolution bypass"
                            .to_string(),
                }),
                suggestions: None,
                updated_input: None,
                blocked_path: None,
            },
        );
    }

    for redirection in redirections {
        // /dev/null is always safe - it discards output.
        if redirection.target == "/dev/null" {
            continue;
        }

        // Treat > and >> as create operations.
        let result =
            (deps.validate_path)(&redirection.target, cwd, context, FileOperationType::Create);

        if !result.allowed {
            let working_dirs = all_working_directories(context);
            let dir_list_str = format_directory_list(&working_dirs);

            let message = match &result.decision_reason {
                Some(PermissionDecisionReason::Other { reason })
                | Some(PermissionDecisionReason::SafetyCheck { reason, .. }) => reason.clone(),
                Some(PermissionDecisionReason::Rule { .. }) => format!(
                    "Output redirection to '{}' was blocked by a deny rule.",
                    result.resolved_path
                ),
                _ => format!(
                    "Output redirection to '{}' was blocked. For security, Claude Code may only write to files in the allowed working directories for this session: {dir_list_str}.",
                    result.resolved_path
                ),
            };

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

            let directory = (deps.get_directory_for_path)(&result.resolved_path);
            remember_path_ask(
                &mut first_ask,
                PermissionResult {
                    behavior: PermissionBehavior::Ask,
                    message: Some(message),
                    decision_reason: result.decision_reason,
                    suggestions: Some(vec![serde_json::json!({
                        "type": "addDirectories",
                        "directories": [directory],
                        "destination": "session",
                    })]),
                    updated_input: None,
                    blocked_path: Some(result.resolved_path),
                },
            );
        }
    }

    first_ask.unwrap_or_else(|| PermissionResult::passthrough("No unsafe redirections found"))
}

/// `astRedirectsToOutputRedirections`.
pub fn ast_redirects_to_output_redirections(
    redirects: &[AstRedirect],
) -> (Vec<OutputRedirection>, bool) {
    let mut redirections: Vec<OutputRedirection> = Vec::new();
    for redirect in redirects {
        match redirect.op.as_str() {
            ">" | ">|" | "&>" => redirections.push(OutputRedirection {
                target: redirect.target.clone(),
                operator: RedirectionOperator::Gt,
            }),
            ">>" | "&>>" => redirections.push(OutputRedirection {
                target: redirect.target.clone(),
                operator: RedirectionOperator::GtGt,
            }),
            ">&" => {
                // >&N (digits only) is fd duplication; >&file is a file write.
                if !redirect.target.chars().all(|c| c.is_ascii_digit())
                    || redirect.target.is_empty()
                {
                    redirections.push(OutputRedirection {
                        target: redirect.target.clone(),
                        operator: RedirectionOperator::Gt,
                    });
                }
            }
            // Input redirects — skip.
            _ => {}
        }
    }
    // AST targets are fully resolved — no dangerous redirections are possible.
    (redirections, false)
}

/// `checkPathConstraints`.
pub fn check_path_constraints(
    input: &BashInput,
    cwd: &str,
    context: &ToolPermissionContext,
    compound_command_has_cd: Option<bool>,
    ast_redirects: Option<&[AstRedirect]>,
    ast_commands: Option<&[SimpleCommandArgv]>,
    deps: &PathValidationDeps<'_>,
) -> PermissionResult {
    let mut first_ask = None;
    // SECURITY: Process substitution >(cmd) can execute commands that write to
    // files without those files appearing as redirect targets.
    if ast_commands.is_none() && process_substitution_regex().is_match(&input.command) {
        remember_path_ask(
            &mut first_ask,
            PermissionResult {
                behavior: PermissionBehavior::Ask,
                message: Some(
                    "Process substitution (>(...) or <(...)) can execute arbitrary commands and requires manual approval"
                        .to_string(),
                ),
                decision_reason: Some(PermissionDecisionReason::Other {
                    reason: "Process substitution requires manual approval".to_string(),
                }),
                suggestions: None,
                updated_input: None,
                blocked_path: None,
            },
        );
    }

    // SECURITY: When AST-derived redirects are available, use them directly.
    let ExtractedRedirections {
        redirections,
        has_dangerous_redirection,
        ..
    } = match ast_redirects {
        Some(redirects) => {
            let (redirections, has_dangerous) = ast_redirects_to_output_redirections(redirects);
            ExtractedRedirections {
                command_without_redirections: String::new(),
                redirections,
                has_dangerous_redirection: has_dangerous,
            }
        }
        None => extract_output_redirections(&input.command),
    };

    // SECURITY: If a redirection target contains shell expansion syntax,
    // require manual approval.
    if has_dangerous_redirection {
        remember_path_ask(
            &mut first_ask,
            PermissionResult {
                behavior: PermissionBehavior::Ask,
                message: Some("Shell expansion syntax in paths requires manual approval".to_string()),
                decision_reason: Some(PermissionDecisionReason::Other {
                    reason: "Shell expansion syntax in paths requires manual approval".to_string(),
                }),
                suggestions: None,
                updated_input: None,
                blocked_path: None,
            },
        );
    }

    let redirection_result =
        validate_output_redirections(&redirections, cwd, context, compound_command_has_cd, deps);
    if redirection_result.behavior == PermissionBehavior::Deny {
        return redirection_result;
    }
    remember_path_ask(&mut first_ask, redirection_result);

    // SECURITY: When AST-derived commands are available, iterate them with
    // pre-parsed argv instead of re-parsing.
    if let Some(commands) = ast_commands {
        for cmd in commands {
            let result =
                validate_single_path_command_argv(cmd, cwd, context, compound_command_has_cd, deps);
            if result.behavior == PermissionBehavior::Deny {
                return result;
            }
            remember_path_ask(&mut first_ask, result);
        }
    } else {
        for cmd in split_command_deprecated(&input.command) {
            let result =
                validate_single_path_command(&cmd, cwd, context, compound_command_has_cd, deps);
            if result.behavior == PermissionBehavior::Deny {
                return result;
            }
            remember_path_ask(&mut first_ask, result);
        }
    }

    // Only defer to other permission checks after every known path was scanned.
    first_ask.unwrap_or_else(|| {
        PermissionResult::passthrough("All path commands validated successfully")
    })
}

/// `/[<>]\s*\(/` — the process-substitution shape, either direction.
///
/// The detector has to cover BOTH directions. `<(cmd)` only ever *reads* a
/// command's output, but `>(cmd)` feeds a pipe into `cmd`, which executes it —
/// the write side is the one that can mutate the filesystem, so missing it is
/// the dangerous half.
///
/// The previous alternation required two `>` before the `(`
/// (`>>\s*>\s*\(`, `>\s*>\s*\(`), so a plain `>(...)` matched nothing. With the
/// tree-sitter AST unavailable on this host the caller always takes this
/// fallback (`crate::tools::check_bash_permission` passes `None, None`), and the
/// redirection extractor treats `>` followed by an `Op("(")` token as neither a
/// simple target nor a dangerous expansion, so nothing else raised an ask
/// either: `tee >(sh -c …) file` reached the mode baseline instead of the
/// "process substitution requires manual approval" prompt.
fn process_substitution_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| Regex::new(r"[<>]\s*\(").expect("static process substitution regex"))
}

// ============================================================================
// Argv-level safe-wrapper stripping (timeout, nice, stdbuf, env, time, nohup).
// ============================================================================

/// `TIMEOUT_FLAG_VALUE_RE = /^[A-Za-z0-9_.+-]+$/`.
fn timeout_flag_value_ok(value: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '+' | '-'))
}

/// `skipTimeoutFlags`.
fn skip_timeout_flags(a: &[String]) -> Option<usize> {
    let mut i = 1;
    while i < a.len() {
        let arg = &a[i];
        let next = a.get(i + 1);
        if arg == "--foreground" || arg == "--preserve-status" || arg == "--verbose" {
            i += 1;
        } else if is_kill_after_or_signal_fused(arg) {
            i += 1;
        } else if (arg == "--kill-after" || arg == "--signal")
            && next.is_some_and(|value| timeout_flag_value_ok(value))
        {
            i += 2;
        } else if arg == "--" {
            i += 1;
            break; // end-of-options marker
        } else if arg.starts_with("--") {
            return None;
        } else if arg == "-v" {
            i += 1;
        } else if (arg == "-k" || arg == "-s")
            && next.is_some_and(|value| timeout_flag_value_ok(value))
        {
            i += 2;
        } else if is_short_k_or_s_fused(arg) {
            i += 1;
        } else if arg.starts_with('-') {
            return None;
        } else {
            break;
        }
    }
    Some(i)
}

/// `/^--(?:kill-after|signal)=[A-Za-z0-9_.+-]+$/`.
fn is_kill_after_or_signal_fused(arg: &str) -> bool {
    for flag in ["--kill-after=", "--signal="] {
        if let Some(value) = arg.strip_prefix(flag) {
            return timeout_flag_value_ok(value);
        }
    }
    false
}

/// `/^-[ks][A-Za-z0-9_.+-]+$/`.
fn is_short_k_or_s_fused(arg: &str) -> bool {
    let chars: Vec<char> = arg.chars().collect();
    chars.len() > 2
        && chars[0] == '-'
        && matches!(chars[1], 'k' | 's')
        && chars[2..]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '+' | '-'))
}

/// `skipStdbufFlags`.
fn skip_stdbuf_flags(a: &[String]) -> Option<usize> {
    let mut i = 1;
    while i < a.len() {
        let arg = &a[i];
        let chars: Vec<char> = arg.chars().collect();
        let short_flag = chars.len() == 2 && chars[0] == '-' && matches!(chars[1], 'i' | 'o' | 'e');
        if short_flag && i + 1 < a.len() {
            i += 2;
        } else if chars.len() > 2
            && chars[0] == '-'
            && matches!(chars[1], 'i' | 'o' | 'e')
            && !arg.starts_with("--")
        {
            i += 1;
        } else if arg.starts_with("--input=")
            || arg.starts_with("--output=")
            || arg.starts_with("--error=")
        {
            i += 1;
        } else if arg.starts_with('-') {
            return None; // unknown flag: fail closed
        } else {
            break;
        }
    }
    if i > 1 && i < a.len() { Some(i) } else { None }
}

/// `skipEnvFlags`.
fn skip_env_flags(a: &[String]) -> Option<usize> {
    let mut i = 1;
    while i < a.len() {
        let arg = &a[i];
        if arg.contains('=') && !arg.starts_with('-') {
            i += 1;
        } else if arg == "-i" || arg == "-0" || arg == "-v" {
            i += 1;
        } else if arg == "-u" && i + 1 < a.len() {
            i += 2;
        } else if arg.starts_with('-') {
            return None; // -S/-C/-P/unknown: fail closed
        } else {
            break;
        }
    }
    if i < a.len() { Some(i) } else { None }
}

/// `stripWrappersFromArgv`.
pub fn strip_wrappers_from_argv(argv: &[String]) -> Vec<String> {
    let mut a: Vec<String> = argv.to_vec();
    loop {
        let first = a.first().map(String::as_str);
        match first {
            Some("time") | Some("nohup") => {
                let skip = if a.get(1).map(String::as_str) == Some("--") {
                    2
                } else {
                    1
                };
                a = a[skip.min(a.len())..].to_vec();
            }
            Some("timeout") => {
                let Some(index) = skip_timeout_flags(&a) else {
                    return a;
                };
                let Some(duration) = a.get(index) else {
                    return a;
                };
                if !is_timeout_duration(duration) {
                    return a;
                }
                a = a[index + 1..].to_vec();
            }
            Some("nice") => {
                let second = a.get(1).map(String::as_str);
                let third = a.get(2).map(String::as_str);
                if second == Some("-n") && third.is_some_and(is_signed_integer) {
                    let skip = if a.get(3).map(String::as_str) == Some("--") {
                        4
                    } else {
                        3
                    };
                    a = a[skip.min(a.len())..].to_vec();
                } else if second.is_some_and(is_negative_integer) {
                    let skip = if third == Some("--") { 3 } else { 2 };
                    a = a[skip.min(a.len())..].to_vec();
                } else {
                    let skip = if second == Some("--") { 2 } else { 1 };
                    a = a[skip.min(a.len())..].to_vec();
                }
            }
            Some("stdbuf") => {
                let Some(index) = skip_stdbuf_flags(&a) else {
                    return a;
                };
                a = a[index..].to_vec();
            }
            Some("env") => {
                let Some(index) = skip_env_flags(&a) else {
                    return a;
                };
                a = a[index..].to_vec();
            }
            _ => return a,
        }
        if a.is_empty() {
            return a;
        }
    }
}

/// `/^-?\d+$/`.
fn is_signed_integer(text: &str) -> bool {
    let rest = text.strip_prefix('-').unwrap_or(text);
    !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit())
}

/// `/^-\d+$/`.
fn is_negative_integer(text: &str) -> bool {
    text.strip_prefix('-')
        .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
}

/// `/^\d+(?:\.\d+)?[smhd]?$/`.
fn is_timeout_duration(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    let digit_start = i;
    while i < chars.len() && chars[i].is_ascii_digit() {
        i += 1;
    }
    if i == digit_start {
        return false;
    }
    if i < chars.len() && chars[i] == '.' {
        let mut j = i + 1;
        while j < chars.len() && chars[j].is_ascii_digit() {
            j += 1;
        }
        if j > i + 1 {
            i = j;
        }
    }
    if i < chars.len() && matches!(chars[i], 's' | 'm' | 'h' | 'd') {
        i += 1;
    }
    i == chars.len()
}


















































































































































































































































































































































































































































































































 
