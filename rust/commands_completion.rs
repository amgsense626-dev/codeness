//! Shell completion generation (`codeness completion [bash|zsh|fish|powershell]`).
//!
//! Extracted from `rust/commands.rs` so the completion entry resolution,
//! shell-specific escaping, and script renderers live in a focused,
//! self-contained module while `crate::commands` keeps its exact CLI surface.

use anyhow::{Result, bail};

use crate::cli_args::GenericArgs;

/// CLI flag entries for the generated bash completion. Flags are kept here
/// because the command registry owns commands, not options; nothing in this
/// list is a second copy of a list that lives elsewhere.
const COMPLETION_BASH_FLAGS: &str = "--help --version --print --model --base-url --api-format --output-format --input-format --resume --continue --effort --thinking --max-turns --tools --allowed-tools --disallowed-tools";

/// CLI flag entries for the generated zsh completion, already in zsh's
/// `'flag[description]'` form.
const COMPLETION_ZSH_FLAGS: &str = "'--help[Show help]' '--version[Show version]' '--print[Print one response]' \
      '--model[Select model]' '--resume[Resume session]' '--continue[Continue session]' \
      '--effort[Set reasoning effort]' '--thinking[Set thinking mode]' '--max-turns[Limit tool turns]'";

/// CLI flag entries for the generated fish completion.
const COMPLETION_FISH_FLAGS: &str = "complete -c codeness -l help -d 'Show help'
complete -c codeness -l version -d 'Show version'
complete -c codeness -l print -s p -d 'Print one response and exit'
complete -c codeness -l model -d 'Select model'
complete -c codeness -l resume -s r -d 'Resume a Rust session'
complete -c codeness -l continue -s c -d 'Continue the latest Rust session'
complete -c codeness -l effort -d 'Set reasoning effort'
complete -c codeness -l thinking -d 'Set thinking mode'
complete -c codeness -l max-turns -d 'Limit tool turns'
";

/// One command offered by a generated completion script.
///
/// `description` is `None` when nothing in the code describes the name: a CLI
/// subcommand whose clap variant declares no help text, which is every one of
/// them today (see `codeness --help`, where each subcommand's column is empty).
/// Such an entry is offered bare rather than with invented wording, because a
/// hand-typed label is exactly the second copy of the list that let five zsh
/// labels go stale before commit 7dc3cf0.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CompletionEntry {
    name: String,
    description: Option<String>,
}

/// The completion labels of the two namespaces a shell can complete: the CLI
/// subcommands clap accepts (`codeness <name>`) and the slash commands
/// [`crate::command_registry`] advertises (`/name` inside the REPL).
///
/// They are not the same set, and the hand-typed lists this replaced silently
/// mixed them: `mcp`, `server`, `ssh`, `worktree`, `completion` and friends are
/// CLI subcommands the registry does not know, while `memory`, `cost`, `theme`
/// and friends are slash commands clap does not accept (`codeness memory` is
/// parsed as a prompt, not as a subcommand). Offering both is what the previous
/// script did and what shells expect from a single word list; the source of
/// every name is now code, so neither half can drift from it.
fn completion_entries() -> Vec<CompletionEntry> {
    use clap::CommandFactory;

    let mut entries: Vec<CompletionEntry> = crate::command_registry::shown_names_and_aliases()
        .into_iter()
        .filter_map(|name| {
            // `lookup` resolves an alias to its canonical spec. The label is
            // taken only for the canonical name: an alias like `remote` shares
            // its spelling with a CLI subcommand, and printing `/session`'s
            // description against it would tell the user that `codeness remote`
            // does something the CLI subcommand does not do.
            let (spec, availability) = match crate::command_registry::lookup(name) {
                Some(result) => result,
                None => {
                    // Registry inconsistency: advertised name not resolvable.
                    // Skip this entry rather than crashing completions.
                    return None;
                }
            };
            let description = if spec.name == name {
                Some(match availability {
                    crate::command_registry::Availability::Ready => {
                        crate::command_registry::builtin_description(spec.name)
                    }
                    // An unavailable command keeps offering its name but says so
                    // in its own words, and those words come from the registry's
                    // `Availability::Unavailable` reason -- the same text
                    // `crate::slash` appends to a listing for this command. The
                    // description is deliberately not used here: it records what
                    // the command would do, which for `insights` is a promise
                    // this build cannot keep (that is 7dc3cf0's point).
                    crate::command_registry::Availability::Unavailable(reason) => {
                        format!("unavailable: {reason}")
                    }
                })
            } else {
                None
            };
            Some(CompletionEntry {
                name: name.to_owned(),
                description,
            })
        })
        .collect();

    for subcommand in crate::cli_args::Options::command().get_subcommands() {
        let name = subcommand.get_name();
        if !entries.iter().any(|entry| entry.name == name) {
            entries.push(CompletionEntry {
                name: name.to_owned(),
                description: None,
            });
        }
    }
    entries.sort_by(|left, right| left.name.cmp(&right.name));
    entries
}

/// Quote one value as a zsh single-quoted literal. `_values` takes one literal
/// per space-separated argument, so the apostrophe in a real description
/// (`copy`'s "Copy Claude's last response…") has to survive as `'\''` or the
/// whole script fails to parse.
///
/// Brackets pass through untouched on purpose: `_values` splits a spec at the
/// FIRST `[`, so a description that contains brackets (`compact`, whose registry
/// text ends "Optional: /compact [instructions for summarization]") stays whole
/// apart from one trailing `]` that zsh itself strips. Rewriting the text to
/// avoid that would break the one property this generator exists to guarantee —
/// the label is the registry's string — so `completion_zsh_labels_match_the_registry`
/// pins the bracket case round-tripping instead.
fn quote_zsh(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Escape one value for a fish double-quoted string. Fish expands `\` and `$`
/// inside double quotes and ends the string at an unescaped `"`, so those three
/// are the whole hazard set (a backtick is NOT special in fish). None of the
/// registry's descriptions contains a `"` or a `$` today; escaping them anyway is
/// what keeps a future description from terminating the literal early.
fn quote_fish(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push('"');
    for character in value.chars() {
        if matches!(character, '\\' | '$' | '"') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped.push('"');
    escaped
}

/// Quote one value as a PowerShell single-quoted string, where an embedded
/// apostrophe doubles.
fn quote_powershell(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Render the completion script for one shell. Split out of
/// [`completion_command`] so a test can assert on the emitted text instead of
/// only on the exit status.
fn completion_script(shell: &str) -> Result<String> {
    completion_script_from(shell, &completion_entries())
}

/// The renderer, with the entry table handed in.
///
/// The seam exists for the tests: [`completion_entries`] reads
/// [`crate::command_registry::is_advertised`], which follows the legacy
/// `USER_TYPE === 'ant'` gate at call time, so calling it once per shell would
/// let another test's environment mutation change the table between shells and
/// make a cross-shell comparison meaningless. Rendering every shell from one
/// snapshot is what lets the tests assert on real emitted bytes.
fn completion_script_from(shell: &str, entries: &[CompletionEntry]) -> Result<String> {
    let script = match shell {
        "bash" => {
            let names = entries
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            format!(
                r#"_codeness_complete() {{
    local cur="${{COMP_WORDS[COMP_CWORD]}}"
    local commands="{names}"
    COMPREPLY=( $(compgen -W "$commands {COMPLETION_BASH_FLAGS}" -- "$cur") )
}}
complete -F _codeness_complete codeness
"#
            )
        }
        "zsh" => {
            let mut lines = Vec::with_capacity(entries.len() + 1);
            for entry in entries {
                lines.push(match &entry.description {
                    Some(description) => quote_zsh(&format!("{}[{}]", entry.name, description)),
                    None => quote_zsh(&entry.name),
                });
            }
            let mut body = lines.join(" \\\n      ");
            body.push_str(" \\\n      ");
            body.push_str(COMPLETION_ZSH_FLAGS);
            format!(
                "#compdef codeness
_arguments '*: :->args'
case $state in
  args)
    _values 'codeness command' \\
      {body}
    ;;
esac
"
            )
        }
        "fish" => {
            // fish attaches a description to an entire `-a` word list, not to a
            // word inside it, so one line cannot carry both halves of the table
            // without either losing the descriptions or offering every
            // described name twice. Described commands get one line each;
            // undescribed CLI subcommands stay on the single aggregate line the
            // previous script used, which is the only shape that offers them
            // bare.
            let mut script = String::new();
            let bare = entries
                .iter()
                .filter(|entry| entry.description.is_none())
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>();
            if !bare.is_empty() {
                script.push_str(&format!(
                    "complete -c codeness -f -a '{}'\n",
                    bare.join(" ")
                ));
            }
            // `-d` is only emitted where the registry actually describes the
            // command, so a bare CLI subcommand stays bare instead of gaining a
            // placeholder that reads like a description.
            for entry in entries.iter().filter_map(|entry| {
                entry
                    .description
                    .as_ref()
                    .map(|description| (&entry.name, description))
            }) {
                let (name, description) = entry;
                script.push_str(&format!(
                    "complete -c codeness -f -a {} -d {}\n",
                    quote_fish(name),
                    quote_fish(description)
                ));
            }
            script.push_str(COMPLETION_FISH_FLAGS);
            script
        }
        "powershell" | "pwsh" => {
            let names = entries
                .iter()
                .map(|entry| quote_powershell(&entry.name))
                .collect::<Vec<_>>()
                .join(",");
            format!(
                "$codenessCommands = @({names})
Register-ArgumentCompleter -Native -CommandName codeness -ScriptBlock {{
    param($wordToComplete, $commandAst, $cursorPosition)
    $codenessCommands | Where-Object {{ $_ -like \"$wordToComplete*\" }} |
        ForEach-Object {{ [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterValue', $_) }}
}}
"
            )
        }
        _ => bail!("unsupported completion shell {shell}"),
    };
    Ok(script)
}

pub(super) fn completion_command(args: &GenericArgs) -> Result<()> {
    if args.args.len() > 1 {
        bail!("usage: codeness completion [bash|zsh|fish|powershell]");
    }
    let shell = args
        .args
        .first()
        .map(|value| value.to_ascii_lowercase())
        .unwrap_or_else(|| "bash".to_owned());
    let script = completion_script(&shell)?;
    print!("{script}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_entries() -> Vec<CompletionEntry> {
        vec![
            CompletionEntry {
                name: "compact".to_owned(),
                description: Some("Compact conversation [optional instructions]".to_owned()),
            },
            CompletionEntry {
                name: "copy".to_owned(),
                description: Some(
                    "Copy Claude's last response ($HOME \"quoted\" \\path)".to_owned(),
                ),
            },
            CompletionEntry {
                name: "mcp".to_owned(),
                description: None,
            },
            CompletionEntry {
                name: "o'clock".to_owned(),
                description: None,
            },
        ]
    }

    #[test]
    fn completion_entries_include_sorted_unique_cli_and_slash_commands() {
        let entries = completion_entries();
        assert!(!entries.is_empty());

        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        assert_eq!(names, sorted, "completion entries must be sorted");
        sorted.dedup();
        assert_eq!(
            names.len(),
            sorted.len(),
            "completion entries must be unique"
        );

        assert!(
            names.contains(&"help"),
            "slash command 'help' should be present"
        );
        assert!(
            names.contains(&"completion"),
            "CLI subcommand 'completion' should be present"
        );
        let help = entries
            .iter()
            .find(|entry| entry.name == "help")
            .expect("help entry");
        assert!(help.description.is_some());
        let completion = entries
            .iter()
            .find(|entry| entry.name == "completion")
            .expect("completion entry");
        assert!(completion.description.is_none());
    }

    #[test]
    fn shell_quoting_escapes_special_characters() {
        assert_eq!(
            quote_zsh("copy[Copy Claude's output]"),
            "'copy[Copy Claude'\\''s output]'"
        );
        assert_eq!(
            quote_fish("path\\$HOME \"quoted\" `ok`"),
            "\"path\\\\\\$HOME \\\"quoted\\\" `ok`\""
        );
        assert_eq!(quote_powershell("o'clock"), "'o''clock'");
    }

    #[test]
    fn renders_all_supported_shells_and_rejects_unknown_shell() {
        let entries = sample_entries();

        let bash = completion_script_from("bash", &entries).expect("bash");
        assert!(bash.contains("local commands=\"compact copy mcp o'clock\""));
        assert!(bash.contains("complete -F _codeness_complete codeness"));

        let zsh = completion_script_from("zsh", &entries).expect("zsh");
        assert!(zsh.contains("'compact[Compact conversation [optional instructions]]'"));
        assert!(zsh.contains("'copy[Copy Claude'\\''s last response ($HOME \"quoted\" \\path)]'"));
        assert!(zsh.contains("'mcp'"));

        let fish = completion_script_from("fish", &entries).expect("fish");
        assert!(fish.contains("complete -c codeness -f -a 'mcp o'clock'\n"));
        assert!(fish.contains(
            "complete -c codeness -f -a \"copy\" -d \"Copy Claude's last response (\\$HOME \\\"quoted\\\" \\\\path)\"\n"
        ));

        let ps = completion_script_from("powershell", &entries).expect("powershell");
        let pwsh = completion_script_from("pwsh", &entries).expect("pwsh");
        assert_eq!(ps, pwsh);
        assert!(ps.contains("$codenessCommands = @('compact','copy','mcp','o''clock')"));

        let error = completion_script_from("tcsh", &entries).expect_err("unknown shell");
        assert!(
            error
                .to_string()
                .contains("unsupported completion shell tcsh")
        );
    }

    #[test]
    fn completion_command_rejects_extra_arguments() {
        let args = GenericArgs {
            args: vec!["bash".to_owned(), "extra".to_owned()],
        };
        let error = completion_command(&args).expect_err("extra args must fail");
        assert!(
            error
                .to_string()
                .contains("usage: codeness completion [bash|zsh|fish|powershell]")
        );
    }
}
