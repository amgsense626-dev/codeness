//! Bun's `argv[0]` dispatch for the embedded find/grep wrappers.
//!
//! `src/utils/bash/ShellSnapshot.ts` appends functions that invoke
//! `process.execPath` with `ARGV0=bfs` / `ARGV0=ugrep` (the MSYS/Windows arm)
//! or `exec -a bfs|ugrep` (the `exec -a` arm). Bun's own binary catches those
//! names and runs the search tools compiled into it. This binary has no copies
//! of bfs/ugrep, so pointing the wrappers at `current_exe` used to shadow
//! `find`/`grep` with a program that could not answer.
//!
//! This module is the Rust arm of that contract. It runs before clap and only
//! when the process was invoked as one of the three wrapper names, so normal
//! `codeness` argv is untouched. There are no embedded binaries to run, so the
//! dispatch resolves the closest available host tool instead:
//!
//! * `rg` -> the configured ripgrep command (vendored by default);
//! * `bfs` -> a host `bfs`, else GNU `find` (the wrapper's
//!   `-regextype findutils-default` is a GNU find option);
//! * `ugrep` -> a host `ugrep`, else GNU `grep`, with the two ugrep-only flags
//!   in the wrapper (`--ignore-files`, `--hidden`) removed because GNU grep
//!   rejects them. The remaining prepends (`-G`, `-I`, `--exclude-dir=...`)
//!   are supported by GNU grep.
//!
//! The gate itself is unchanged: `EMBEDDED_SEARCH_TOOLS` and the entrypoint
//! check still decide whether the wrappers are emitted
//! ([`crate::attachments::has_embedded_search_tools`]). This module only makes
//! the emitted wrapper executable. The fallbacks are a named Rust adaptation,
//! not legacy byte-for-byte behavior: a host without bfs/ugrep gets GNU
//! find/grep semantics, with hidden-file and gitignore filtering not applied.

use crate::ripgrep::{Environment, config, which};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;

/// The three names Bun dispatches on. `rg` is not emitted by
/// `createFindGrepShellIntegration`, but `createRipgrepShellIntegration`'s
/// `argv0` arm uses the same mechanism, so the dispatcher understands it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EmbeddedTool {
    Rg,
    Bfs,
    Ugrep,
}

impl EmbeddedTool {
    fn name(self) -> &'static str {
        match self {
            Self::Rg => "rg",
            Self::Bfs => "bfs",
            Self::Ugrep => "ugrep",
        }
    }
}

/// The wrapper name a process was invoked as: its real `argv[0]` first, then
/// the `ARGV0` environment variable the MSYS arm sets. `None` for a normal
/// `codeness` invocation, which is what keeps the dispatcher out of the CLI.
pub(crate) fn requested_tool(program: &OsStr, argv0_env: Option<&OsStr>) -> Option<EmbeddedTool> {
    let program_name = Path::new(program)
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or_default();
    tool_from_name(program_name)
        .or_else(|| argv0_env.and_then(OsStr::to_str).and_then(tool_from_name))
}

fn tool_from_name(name: &str) -> Option<EmbeddedTool> {
    let lower = name.to_ascii_lowercase();
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    match stem {
        "rg" => Some(EmbeddedTool::Rg),
        "bfs" => Some(EmbeddedTool::Bfs),
        "ugrep" => Some(EmbeddedTool::Ugrep),
        _ => None,
    }
}

/// Run the dispatched tool and return its exit code; `None` means this is a
/// normal codeness invocation. Called from `main` before the panic hook and
/// clap, mirroring Bun's pre-application dispatch.
pub(crate) fn run_as_embedded_tool() -> Option<i32> {
    let mut arguments = std::env::args_os();
    let program = arguments.next()?;
    let argv0 = std::env::var_os("ARGV0");
    let tool = requested_tool(&program, argv0.as_deref())?;
    let args: Vec<OsString> = arguments.collect();
    Some(run(tool, &args))
}

fn run(tool: EmbeddedTool, args: &[OsString]) -> i32 {
    let path = std::env::var_os("PATH");
    let pathext = std::env::var("PATHEXT").ok();
    let environment = Environment {
        path_var: path.as_deref(),
        pathext: pathext.as_deref(),
        ..Environment::default()
    };
    let Some(target) = resolve_target(tool, args, &environment) else {
        eprintln!(
            "codeness: embedded {} tool is unavailable on this host",
            tool.name()
        );
        return 127;
    };
    match Command::new(&target.program).args(&target.args).status() {
        Ok(status) => status.code().unwrap_or(1),
        Err(error) => {
            eprintln!(
                "codeness: could not start embedded {} tool {}: {error}",
                tool.name(),
                target.program.display()
            );
            127
        }
    }
}

struct Target {
    program: PathBuf,
    args: Vec<OsString>,
}

/// Resolve the process and argv to run, preferring the name the wrapper
/// intended and falling back to the GNU tool it shadows.
fn resolve_target(
    tool: EmbeddedTool,
    args: &[OsString],
    environment: &Environment<'_>,
) -> Option<Target> {
    let (program, fallback) = match tool {
        EmbeddedTool::Rg => (PathBuf::from(config().command.clone()), false),
        EmbeddedTool::Bfs => match which("bfs", environment) {
            Some(program) => (program, false),
            None => (which("find", environment)?, true),
        },
        EmbeddedTool::Ugrep => match which("ugrep", environment) {
            Some(program) => (program, false),
            None => (which("grep", environment)?, true),
        },
    };
    Some(Target {
        program,
        args: translated_args(tool, args, fallback),
    })
}

/// GNU `grep` does not understand the two ugrep-only flags the wrapper
/// prepends. A real `ugrep` gets the argv unchanged.
fn translated_args(tool: EmbeddedTool, args: &[OsString], fallback: bool) -> Vec<OsString> {
    if tool != EmbeddedTool::Ugrep || !fallback {
        return args.to_vec();
    }
    args.iter()
        .filter(|arg| {
            let arg = arg.as_os_str();
            arg != OsStr::new("--ignore-files") && arg != OsStr::new("--hidden")
        })
        .cloned()
        .collect()
}





















































































































 
