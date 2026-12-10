//! Conservative file-write target discovery for Bash and PowerShell commands.
//!
//! Legacy's `fileHistoryTrackEdit` (`src/utils/fileHistory.ts:86-193`) is called
//! by the editing tools *before* they write, so the pre-edit bytes are in the
//! checkpoint store. Legacy never calls it for an ordinary Bash execution:
//! `BashTool.tsx:392-393` sits inside `applySedEdit`, which only runs for the
//! internal `_simulatedSedEdit` path. Rust tracks more (see
//! `docs/rust-rewrite/lanes/r148/filehistshell.md`): before a shell call runs,
//! the command's statically visible write targets are handed to the same
//! pre-edit store. That is what lets `/rewind` restore a file a shell script
//! rewrote.
//!
//! This module only *finds* candidate paths. It never executes a command and
//! never touches the filesystem; [`crate::file_history::FileHistory`] resolves
//! relative paths against the session cwd and reads referenced script bodies
//! (bounded) through [`ShellScan::scripts`].
//!
//! Deliberately omitted because the target cannot be named statically:
//! command substitution, variables (`$FILE`, `$env:FILE`), globs and brace
//! expansion, process substitution, `eval` bodies, aliases and functions,
//! binaries that write themselves (`python`, `node`, ...), paths computed
//! inside a script from arguments or variables, and relative paths written
//! after a script changes directory (the caller resolves them against the
//! session cwd, not the script's runtime cwd). A wrong guess is worse than a
//! missed one: the checkpoint store would carry a backup for a path the command
//! never wrote.

use super::bash_semantics::{
    ShellToken, parse_sed_edit_command, parse_shell_tokens, preserve_env, shell_write_targets,
    split_command_deprecated,
};
use super::powershell_ast::{resolve_alias, strip_module_prefix};

/// The shell dialect a command is written in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellDialect {
    Bash,
    PowerShell,
}

/// A script body a command hands control to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScriptSource {
    /// `bash -c '…'`, `powershell -Command '…'`, `iex '…'`.
    Inline(String),
    /// `bash build.sh`, `./build.sh`, `source env.sh`, `-File build.ps1`.
    File(String),
}

/// One nested script invocation, tagged with the dialect its body is written
/// in so the caller can re-scan it with the same parser.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NestedScript {
    pub dialect: ShellDialect,
    pub source: ScriptSource,
}

/// Result of scanning one command.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShellScan {
    /// Static path candidates, in first-seen order.
    pub targets: Vec<String>,
    /// Scripts the command may execute. The caller reads `File` bodies and
    /// recurses (with its own depth and size bounds).
    pub scripts: Vec<NestedScript>,
}

/// Scan `command` for statically visible write targets and nested scripts.
pub fn scan(dialect: ShellDialect, command: &str) -> ShellScan {
    match dialect {
        ShellDialect::Bash => bash_scan(command),
        ShellDialect::PowerShell => powershell_scan(command),
    }
}

// ============================================================================
// Bash
// ============================================================================

fn bash_scan(command: &str) -> ShellScan {
    let mut scan = ShellScan {
        targets: bash_targets(command),
        scripts: Vec::new(),
    };
    for subcommand in split_command_deprecated(command) {
        let Some(command_words) = bash_command_words(&subcommand) else {
            continue;
        };
        let name = command_words.name.as_str();
        if matches!(name, "source" | ".") {
            if let Some(path) = first_positional(&command_words.args) {
                push_script(
                    &mut scan.scripts,
                    ShellDialect::Bash,
                    ScriptSource::File(path),
                );
            }
            continue;
        }
        if is_bash_interpreter(name) {
            if let Some(source) = bash_interpreter_script(&command_words.args) {
                push_script(&mut scan.scripts, ShellDialect::Bash, source);
            }
            continue;
        }
        if matches!(name, "powershell" | "pwsh") {
            if let Some(source) = powershell_interpreter_script(&command_words.args) {
                push_script(&mut scan.scripts, ShellDialect::PowerShell, source);
            }
            continue;
        }
        if let Some(dialect) = direct_script_dialect(name) {
            push_script(
                &mut scan.scripts,
                dialect,
                ScriptSource::File(command_words.raw.clone()),
            );
        }
    }
    dedupe_scripts(&mut scan.scripts);
    scan
}

/// The pieces of one simple command, with wrapper prefixes removed.
struct CommandWords {
    /// The first word as written (`./build.sh` keeps its `./`).
    raw: String,
    /// The basename in lower case, `.exe` stripped (`bash`, `rewrite.sh`).
    name: String,
    args: Vec<String>,
}

fn bash_command_words(subcommand: &str) -> Option<CommandWords> {
    let words = bash_words(subcommand);
    let mut index = 0;
    while index < words.len() {
        let word = &words[index];
        if is_assignment(word) {
            index += 1;
            continue;
        }
        let name = command_basename(word);
        match name.as_str() {
            "command" | "builtin" | "exec" | "env" | "nohup" | "time" => {
                index += 1;
                continue;
            }
            "sudo" => {
                index += 1;
                while index < words.len()
                    && (words[index].starts_with('-') || is_assignment(&words[index]))
                {
                    index += 1;
                }
                continue;
            }
            _ => {
                return Some(CommandWords {
                    raw: word.clone(),
                    name,
                    args: words[index + 1..].to_vec(),
                });
            }
        }
    }
    None
}

fn bash_words(subcommand: &str) -> Vec<String> {
    match parse_shell_tokens(subcommand, &preserve_env) {
        Ok(tokens) => tokens
            .into_iter()
            .filter_map(|token| match token {
                ShellToken::Str(text) => Some(text),
                // A glob is a dynamic target; it survives to the static filter
                // below (which drops `*`, `?`, `[`), so it cannot be mistaken
                // for a literal path.
                ShellToken::Glob(pattern) => Some(pattern),
                ShellToken::Op(_) | ShellToken::Comment(_) => None,
            })
            .collect(),
        Err(_) => Vec::new(),
    }
}

fn bash_targets(command: &str) -> Vec<String> {
    let mut targets = shell_write_targets(command);
    if let Some(edit) = parse_sed_edit_command(command) {
        push_bash_target(&mut targets, edit.file_path);
    }
    for subcommand in split_command_deprecated(command) {
        let Some(command_words) = bash_command_words(&subcommand) else {
            continue;
        };
        let args = &command_words.args;
        match command_words.name.as_str() {
            "tee" => {
                for path in positional_args(args) {
                    push_bash_target(&mut targets, path);
                }
            }
            // `cp`/`install` mutate the destination; the sources are read.
            "cp" | "install" => {
                if let Some(directory) = value_flag_value(args, &["-t", "--target-directory"]) {
                    push_bash_target(&mut targets, directory);
                } else if let Some(destination) = last_positional(args) {
                    push_bash_target(&mut targets, destination);
                }
            }
            // `mv` makes the source disappear and the destination appear.
            "mv" => {
                if let Some(directory) = value_flag_value(args, &["-t", "--target-directory"]) {
                    push_bash_target(&mut targets, directory);
                }
                for path in positional_args(args) {
                    push_bash_target(&mut targets, path);
                }
            }
            "rm" | "unlink" => {
                for path in positional_args(args) {
                    push_bash_target(&mut targets, path);
                }
            }
            "touch" => {
                for path in positional_without_value_flags(
                    args,
                    &["-d", "--date", "-r", "--reference", "-t"],
                ) {
                    push_bash_target(&mut targets, path);
                }
            }
            "truncate" => {
                for path in
                    positional_without_value_flags(args, &["-s", "--size", "-r", "--reference"])
                {
                    push_bash_target(&mut targets, path);
                }
            }
            "chmod" => {
                // The first positional is the mode (`755`, `+x`), not a path.
                let mut paths = positional_args(args);
                if !paths.is_empty() {
                    paths.remove(0);
                }
                for path in paths {
                    push_bash_target(&mut targets, path);
                }
            }
            "dd" => {
                for arg in args {
                    if let Some(path) = arg.strip_prefix("of=") {
                        push_bash_target(&mut targets, path);
                    }
                }
            }
            _ => {}
        }
    }
    targets
}

fn is_bash_interpreter(name: &str) -> bool {
    matches!(
        name,
        "bash" | "sh" | "zsh" | "dash" | "ksh" | "ash" | "fish" | "busybox"
    )
}

fn bash_interpreter_script(args: &[String]) -> Option<ScriptSource> {
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--" {
            index += 1;
            continue;
        }
        if arg == "-c" || arg == "--command" {
            return args
                .get(index + 1)
                .map(|script| ScriptSource::Inline(script.clone()));
        }
        if arg.starts_with('-') && !arg.starts_with("--") && arg.len() > 2 && arg[1..].contains('c')
        {
            // Combined short flags such as `-lc`, `-ic`, `-ec`.
            return args
                .get(index + 1)
                .map(|script| ScriptSource::Inline(script.clone()));
        }
        if matches!(arg.as_str(), "-O" | "-o" | "--rcfile" | "--init-file") {
            index += 2;
            continue;
        }
        if arg.starts_with('-') {
            index += 1;
            continue;
        }
        return Some(ScriptSource::File(arg.clone()));
    }
    None
}

fn powershell_interpreter_script(args: &[String]) -> Option<ScriptSource> {
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        let lower = arg.to_ascii_lowercase();
        match lower.as_str() {
            "-command" | "-c" => {
                return args
                    .get(index + 1)
                    .map(|script| ScriptSource::Inline(script.clone()));
            }
            "-file" | "-f" => {
                return args
                    .get(index + 1)
                    .map(|script| ScriptSource::File(script.clone()));
            }
            "-encodedcommand" | "-e" | "-ec" => {
                if let Some(decoded) = args
                    .get(index + 1)
                    .and_then(|encoded| decode_powershell_encoded_command(encoded))
                {
                    return Some(ScriptSource::Inline(decoded));
                }
                return None;
            }
            "-executionpolicy" | "-windowstyle" | "-workingdirectory" | "-inputformat"
            | "-outputformat" => {
                index += 2;
                continue;
            }
            _ => {}
        }
        if arg.starts_with('-') {
            index += 1;
            continue;
        }
        return Some(ScriptSource::File(arg.clone()));
    }
    None
}

/// `-EncodedCommand` is base64 over UTF-16LE (`powershell.exe /?`); decoding it
/// is the only way to see what the command will run.
fn decode_powershell_encoded_command(encoded: &str) -> Option<String> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let bytes = STANDARD.decode(encoded.trim()).ok()?;
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    String::from_utf16(&units).ok()
}

fn direct_script_dialect(name: &str) -> Option<ShellDialect> {
    if name.ends_with(".sh") || name.ends_with(".bash") || name.ends_with(".zsh") {
        Some(ShellDialect::Bash)
    } else if name.ends_with(".ps1") || name.ends_with(".psm1") {
        Some(ShellDialect::PowerShell)
    } else {
        None
    }
}

// ============================================================================
// PowerShell
// ============================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
enum PsItem {
    Word(String),
    Redirect,
    Separator,
}

#[derive(Default)]
struct PsSegment {
    words: Vec<String>,
    redirect_targets: Vec<String>,
}

fn powershell_scan(command: &str) -> ShellScan {
    let mut scan = ShellScan::default();
    for segment in ps_segments(command) {
        for target in &segment.redirect_targets {
            push_powershell_target(&mut scan.targets, target);
        }
        let Some((name, args)) = ps_command(&segment.words) else {
            continue;
        };
        for target in powershell_cmdlet_targets(&name, args) {
            push_powershell_target(&mut scan.targets, target);
        }
        if matches!(name.as_str(), "powershell" | "pwsh") {
            if let Some(source) = powershell_interpreter_script(args) {
                push_script(&mut scan.scripts, ShellDialect::PowerShell, source);
            }
        } else if matches!(name.as_str(), "invoke-expression" | "iex") {
            if let Some(script) = first_positional(args) {
                push_script(
                    &mut scan.scripts,
                    ShellDialect::PowerShell,
                    ScriptSource::Inline(script),
                );
            }
        } else if name == "." {
            if let Some(path) = first_positional(args) {
                push_script(
                    &mut scan.scripts,
                    ShellDialect::PowerShell,
                    ScriptSource::File(path),
                );
            }
        } else if is_bash_interpreter(&name) {
            if let Some(source) = bash_interpreter_script(args) {
                push_script(&mut scan.scripts, ShellDialect::Bash, source);
            }
        } else if let Some(dialect) = direct_script_dialect(&name) {
            push_script(
                &mut scan.scripts,
                dialect,
                ScriptSource::File(segment.words[0].clone()),
            );
        }
    }
    dedupe_scripts(&mut scan.scripts);
    scan
}

fn ps_segments(command: &str) -> Vec<PsSegment> {
    let items = lex_powershell(command);
    let mut segments = Vec::new();
    let mut segment = PsSegment::default();
    let mut pending_redirect = false;
    for item in items {
        match item {
            PsItem::Separator => {
                if !segment.words.is_empty() || !segment.redirect_targets.is_empty() {
                    segments.push(std::mem::take(&mut segment));
                }
                pending_redirect = false;
            }
            PsItem::Redirect => {
                pending_redirect = true;
            }
            PsItem::Word(word) => {
                if pending_redirect {
                    pending_redirect = false;
                    if is_static_powershell_path(&word) {
                        segment.redirect_targets.push(word);
                    }
                } else {
                    segment.words.push(word);
                }
            }
        }
    }
    if !segment.words.is_empty() || !segment.redirect_targets.is_empty() {
        segments.push(segment);
    }
    segments
}

fn lex_powershell(command: &str) -> Vec<PsItem> {
    let chars: Vec<char> = command.chars().collect();
    let mut items = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut index = 0;
    while index < chars.len() {
        let character = chars[index];
        match character {
            '\'' => {
                in_word = true;
                index += 1;
                while index < chars.len() {
                    if chars[index] == '\'' {
                        if chars.get(index + 1) == Some(&'\'') {
                            word.push('\'');
                            index += 2;
                            continue;
                        }
                        index += 1;
                        break;
                    }
                    word.push(chars[index]);
                    index += 1;
                }
            }
            '"' => {
                in_word = true;
                index += 1;
                while index < chars.len() {
                    if chars[index] == '`' && index + 1 < chars.len() {
                        word.push(chars[index + 1]);
                        index += 2;
                        continue;
                    }
                    if chars[index] == '"' {
                        index += 1;
                        break;
                    }
                    word.push(chars[index]);
                    index += 1;
                }
            }
            '`' => {
                if index + 1 < chars.len() {
                    word.push(chars[index + 1]);
                    index += 2;
                } else {
                    index += 1;
                }
                in_word = true;
            }
            ' ' | '\t' | '\r' => {
                flush_ps_word(&mut items, &mut word, &mut in_word);
                index += 1;
            }
            '\n' | ';' => {
                flush_ps_word(&mut items, &mut word, &mut in_word);
                items.push(PsItem::Separator);
                index += 1;
            }
            '|' => {
                flush_ps_word(&mut items, &mut word, &mut in_word);
                index += if chars.get(index + 1) == Some(&'|') {
                    2
                } else {
                    1
                };
                items.push(PsItem::Separator);
            }
            '&' => {
                flush_ps_word(&mut items, &mut word, &mut in_word);
                if chars.get(index + 1) == Some(&'&') {
                    index += 2;
                    items.push(PsItem::Separator);
                } else {
                    index += 1;
                    items.push(PsItem::Word("&".to_string()));
                }
            }
            '>' => {
                // `2>`, `2>>`, `*>` and `*>>` carry their stream selector.
                let descriptor = in_word
                    && !word.is_empty()
                    && word.chars().all(|c| c.is_ascii_digit() || c == '*');
                if descriptor {
                    word.clear();
                    in_word = false;
                } else {
                    flush_ps_word(&mut items, &mut word, &mut in_word);
                }
                index += 1;
                if chars.get(index) == Some(&'>') {
                    index += 1;
                }
                items.push(PsItem::Redirect);
            }
            _ => {
                word.push(character);
                in_word = true;
                index += 1;
            }
        }
    }
    flush_ps_word(&mut items, &mut word, &mut in_word);
    items
}

fn flush_ps_word(items: &mut Vec<PsItem>, word: &mut String, in_word: &mut bool) {
    if *in_word {
        items.push(PsItem::Word(std::mem::take(word)));
        *in_word = false;
    }
}

fn ps_command(words: &[String]) -> Option<(String, &[String])> {
    let mut index = 0;
    while index < words.len() {
        let word = &words[index];
        if word == "&" {
            index += 1;
            continue;
        }
        if word.starts_with('-') {
            index += 1;
            continue;
        }
        let name = canonical_powershell_name(word);
        return Some((name, &words[index + 1..]));
    }
    None
}

fn canonical_powershell_name(raw: &str) -> String {
    let name = strip_module_prefix(raw).to_ascii_lowercase();
    resolve_alias(&name).unwrap_or(name)
}

fn powershell_cmdlet_targets(name: &str, args: &[String]) -> Vec<String> {
    match name {
        "set-content"
        | "add-content"
        | "clear-content"
        | "out-file"
        | "tee-object"
        | "export-csv"
        | "export-clixml"
        | "set-item"
        | "clear-item"
        | "remove-item"
        | "remove-itemproperty"
        | "set-itemproperty"
        | "new-item" => {
            let mut targets = named_values(args, &["path", "literalpath", "filepath"]);
            // A named path consumes that parameter slot; the remaining
            // positional is the value for Set-Content/Add-Content, not a path.
            if targets.is_empty()
                && let Some(path) = first_positional(args)
            {
                targets.push(path);
            }
            targets
        }
        // Copy-Item reads the source and writes the destination; `-Path` and
        // `-LiteralPath` name the source and must not be backed up as targets.
        "copy-item" => {
            let mut targets = named_values(args, &["destination"]);
            if targets.is_empty()
                && let Some(path) = last_positional(args)
            {
                targets.push(path);
            }
            targets
        }
        // Move-Item removes the source and creates the destination.
        "move-item" => {
            let mut targets = named_values(args, &["path", "literalpath", "destination"]);
            targets.extend(all_positional(args));
            targets
        }
        // Rename-Item's second positional is a new name inside the same
        // directory, not a path; only the item being renamed is mutated.
        "rename-item" => {
            let mut targets = named_values(args, &["path", "literalpath"]);
            if targets.is_empty()
                && let Some(path) = first_positional(args)
            {
                targets.push(path);
            }
            targets
        }
        _ => Vec::new(),
    }
}

/// Values of the given named parameters, including the `-Path:value` spelling.
fn named_values(args: &[String], names: &[&str]) -> Vec<String> {
    let mut values = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        let Some(parameter) = arg.strip_prefix('-') else {
            index += 1;
            continue;
        };
        let (parameter, inline_value) = match parameter.split_once(':') {
            Some((name, value)) => (name, Some(value.to_string())),
            None => (parameter, None),
        };
        let parameter = parameter.to_ascii_lowercase();
        if names.contains(&parameter.as_str()) {
            if let Some(value) = inline_value {
                if is_static_powershell_path(&value) {
                    values.push(value);
                }
            } else if let Some(value) = args.get(index + 1) {
                if is_static_powershell_path(value) {
                    values.push(value.clone());
                }
                index += 1;
            }
        } else if powershell_parameter_takes_value(&parameter) && inline_value.is_none() {
            index += 1;
        }
        index += 1;
    }
    values
}

fn powershell_parameter_takes_value(parameter: &str) -> bool {
    matches!(
        parameter,
        "value"
            | "encoding"
            | "filter"
            | "include"
            | "exclude"
            | "credential"
            | "stream"
            | "delimiter"
            | "width"
            | "inputobject"
            | "itemtype"
            | "name"
            | "newname"
            | "totalcount"
            | "first"
            | "last"
            | "skip"
            | "index"
            | "property"
            | "expandproperty"
            | "membertype"
            | "type"
            | "language"
            | "namespace"
            | "assemblyname"
            | "root"
            | "drive"
            | "scope"
            | "option"
            | "description"
            | "displayname"
            | "confirm"
            | "erroraction"
            | "warningaction"
            | "informationaction"
            | "errorvariable"
            | "warningvariable"
            | "outvariable"
            | "outbuffer"
            | "pipelinevariable"
    )
}

fn first_positional(args: &[String]) -> Option<String> {
    positional_iter(args).next()
}

fn last_positional(args: &[String]) -> Option<String> {
    positional_iter(args).last()
}

fn all_positional(args: &[String]) -> Vec<String> {
    positional_iter(args).collect()
}

fn positional_iter(args: &[String]) -> impl Iterator<Item = String> + '_ {
    let mut positional = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if let Some(parameter) = arg.strip_prefix('-') {
            let (parameter, inline_value) = match parameter.split_once(':') {
                Some((name, value)) => (name, Some(value)),
                None => (parameter, None),
            };
            if powershell_parameter_takes_value(&parameter.to_ascii_lowercase())
                && inline_value.is_none()
            {
                index += 1;
            }
            index += 1;
            continue;
        }
        if is_static_powershell_path(arg) {
            positional.push(arg.clone());
        }
        index += 1;
    }
    positional.into_iter()
}

// ============================================================================
// Shared filters and helpers
// ============================================================================

/// `path` is a candidate the command could name: no expansion, no glob, no
/// redirection-ish punctuation, no stream handles.
fn is_static_bash_path(path: &str) -> bool {
    if path.is_empty()
        || path == "-"
        || path == "/dev/null"
        || path.eq_ignore_ascii_case("nul")
        || path.eq_ignore_ascii_case("/dev/stdout")
        || path.eq_ignore_ascii_case("/dev/stderr")
        || path.starts_with('~')
    {
        return false;
    }
    !path.chars().any(|character| {
        matches!(
            character,
            '$' | '`'
                | '*'
                | '?'
                | '['
                | ']'
                | '{'
                | '}'
                | '('
                | ')'
                | '<'
                | '>'
                | '&'
                | '\n'
                | '\r'
                | '\0'
        )
    })
}

fn is_static_powershell_path(path: &str) -> bool {
    if is_static_bash_path(path) {
        return !path.chars().any(|character| matches!(character, '|' | ';'));
    }
    // PowerShell stream handles (`&1`, `&2`) and `$null` are not paths.
    false
}

fn push_bash_target(targets: &mut Vec<String>, candidate: impl Into<String>) {
    push_static_target(targets, candidate.into(), is_static_bash_path);
}

fn push_powershell_target(targets: &mut Vec<String>, candidate: impl Into<String>) {
    // PowerShell parameter values accept comma-separated arrays
    // (`-Path a.txt,b.txt`).
    let candidate = candidate.into();
    for part in candidate.split(',') {
        push_static_target(targets, part.trim().to_string(), is_static_powershell_path);
    }
}

fn push_static_target(targets: &mut Vec<String>, candidate: String, is_static: fn(&str) -> bool) {
    let candidate = candidate.trim_matches('\'').trim_matches('"');
    if is_static(candidate) && !targets.iter().any(|target| target == candidate) {
        targets.push(candidate.to_string());
    }
}

fn push_script(scripts: &mut Vec<NestedScript>, dialect: ShellDialect, source: ScriptSource) {
    let script = NestedScript { dialect, source };
    if !scripts.iter().any(|existing| existing == &script) {
        scripts.push(script);
    }
}

fn dedupe_scripts(scripts: &mut Vec<NestedScript>) {
    let mut unique: Vec<NestedScript> = Vec::with_capacity(scripts.len());
    for script in scripts.drain(..) {
        if !unique.iter().any(|existing| existing == &script) {
            unique.push(script);
        }
    }
    *scripts = unique;
}

fn positional_args(args: &[String]) -> Vec<String> {
    args.iter()
        .filter(|arg| !arg.starts_with('-') && !is_assignment(arg))
        .filter(|arg| is_static_bash_path(arg.as_str()))
        .cloned()
        .collect()
}

/// The value following one of `flags` (`cp -t dir`, `mv --target-directory=dir`).
fn value_flag_value(args: &[String], flags: &[&str]) -> Option<String> {
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if flags.contains(&arg.as_str()) {
            return args
                .get(index + 1)
                .filter(|value| is_static_bash_path(value))
                .cloned();
        }
        for flag in flags {
            let prefix = format!("{flag}=");
            if let Some(value) = arg.strip_prefix(&prefix)
                && is_static_bash_path(value)
            {
                return Some(value.to_string());
            }
        }
        index += 1;
    }
    None
}

fn positional_without_value_flags(args: &[String], value_flags: &[&str]) -> Vec<String> {
    let mut paths = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if value_flags.contains(&arg.as_str()) {
            index += 2;
            continue;
        }
        if arg.starts_with('-') || is_assignment(arg) {
            index += 1;
            continue;
        }
        if is_static_bash_path(arg) {
            paths.push(arg.clone());
        }
        index += 1;
    }
    paths
}

fn is_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && name
            .chars()
            .next()
            .is_some_and(|character| character.is_ascii_alphabetic() || character == '_')
        && name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '_')
}

fn command_basename(word: &str) -> String {
    let normalized = word.replace('\\', "/");
    let name = normalized.rsplit('/').next().unwrap_or(&normalized);
    let name = name.strip_suffix(".exe").unwrap_or(name);
    name.to_ascii_lowercase()
}















































































































































 
