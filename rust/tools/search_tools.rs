//! Glob and Grep: workspace-scoped ripgrep-backed search.
use super::shell_tools::run_bounded_lines;
use super::workspace::Workspace;
use anyhow::{Result, bail};
use serde_json::Value;
use std::{path::Path, process::Command, time::Duration};

pub(crate) const PATTERN_LIMIT: usize = 4096;
pub(crate) const GLOB_RESULT_LIMIT: usize = 100;
/// Legacy's own default `head_limit` when the field is omitted
/// (`GrepTool.ts:108`). It is **not a maximum** 鈥?the executor used to read it as
/// one and bail above it, which legacy never does (see
/// [`execute`]'s `head_limit` match).
pub(crate) const GREP_RESULT_LIMIT: usize = 250;
pub(crate) const SEARCH_TIMEOUT: Duration = Duration::from_secs(15);

/// Description for the root-scoped ripgrep glob tool. The legacy prompt was
/// captured in an earlier development probe, but that probe and a verbatim
/// parity test are not present in this checkout. This version states the
/// supported behavior exposed by `execute`.
///
/// Line 3 鈥?"sorted by modification time" 鈥?is the reason this port comes with
/// an executor change: legacy's `glob()` passes `--sort=modified` to ripgrep
/// (`src/utils/glob.ts:94`) and this module did not, so the claim was false
/// here. Measured on a three-file fixture: without the flag rg yields
/// `old, new, mid`; with it `old, mid, new`. Shipping the description without
/// the flag would have advertised a behaviour the tool does not have, which is
/// worse than the previous one-line stub.
pub const GLOB_DESCRIPTION: &str = r#"- Match file paths using glob patterns
- Supports glob patterns like "**/*.js" or "src/**/*.ts"
- Returns matching file paths sorted by modification time
- Use this tool when you need to find files by name patterns
- When you are doing an open ended search that may require multiple rounds of globbing and grepping, use the Agent tool instead"#;

/// Legacy's `GrepTool.prompt()` output, verbatim
/// (`src/tools/GrepTool/GrepTool.ts:241-252`, on the wire as the tool
/// `description` per `src/utils/api.ts:169-176`).
///
/// Measured, not transcribed: `bun .tmp-r50l8-capture.ts` wrote
/// `.tmp-vim-probe/r50-l8/grep.txt` and reported **866 chars = 866 bytes** (pure
/// ASCII), sha256 `b51741096735333cfc72878140e2313c0acc9f73226149fc1855ac348df91df4`,
/// 11 lines, and 鈥?unlike Glob/Write/Read/Edit 鈥?**a trailing newline**. The
/// `r#"鈥?#` literal keeps it. The seven content lines are indented two spaces
/// under a `  Usage:` heading, which is legacy's own oddity (Glob's bullets are
/// unindented) and is preserved.
///
/// ## Claim-vs-behaviour, checked against [`execute`] before porting
///
/// * *"built on ripgrep"*, *"Supports full regex syntax"*, *"Pattern syntax:
///   Uses ripgrep (not grep) 鈥?literal braces need escaping"* 鈥?PASS: the pattern
///   reaches `rg` verbatim through `-e`, no translation layer.
/// * *"Filter files with glob parameter 鈥?or type parameter"* 鈥?PASS, `-g` per
///   [`glob_patterns`] and `--type` for `type`.
/// * *"Output modes: "content" shows matching lines, "files_with_matches" shows
///   only file paths (default), "count" shows match counts"* 鈥?PASS including the
///   **(default)**: [`OutputMode::parse`] returns `FilesWithMatches` when the
///   field is absent (`:60`), matching legacy's `.optional()` +
///   `output_mode ?? 'files_with_matches'`. This is the claim that would have
///   been a lie had the default been `content`, and it is asserted in
///   [`grep_description_claims_match_the_executor`] rather than by reading.
/// * *"Multiline matching: By default patterns match within single lines only.
///   For cross-line patterns like `struct \{[\s\S]*?field`, use
///   `multiline: true`"* 鈥?PASS, and the flag pair is the same one legacy uses
///   (`-U --multiline-dotall`, `GrepTool.ts:341-343`) 鈥?applied ONLY when the
///   input asks, exactly as the sentence says.
/// * *"Use Agent tool for open-ended searches requiring multiple rounds"* and
///   *"ALWAYS use Grep 鈥?NEVER invoke `grep` or `rg` as a Bash command"* 鈥?
///   normative advice, no executor surface. (The second is worth noting for
///   parity rather than code: this port's Grep always passes `--hidden` and
///   excludes VCS metadata directories, which a bare `rg` in Bash would not.)
pub const GREP_DESCRIPTION: &str = r#"A powerful search tool built on ripgrep

  Usage:
  - ALWAYS use Grep for search tasks. NEVER invoke `grep` or `rg` as a Bash command. The Grep tool has been optimized for correct permissions and access.
  - Supports full regex syntax (e.g., "log.*Error", "function\s+\w+")
  - Filter files with glob parameter (e.g., "*.js", "**/*.tsx") or type parameter (e.g., "js", "py", "rust")
  - Output modes: "content" shows matching lines, "files_with_matches" shows only file paths (default), "count" shows match counts
  - Use Agent tool for open-ended searches requiring multiple rounds
  - Pattern syntax: Uses ripgrep (not grep) - literal braces need escaping (use `interface\{\}` to find `interface{}` in Go code)
  - Multiline matching: By default patterns match within single lines only. For cross-line patterns like `struct \{[\s\S]*?field`, use `multiline: true`
"#;

/// Result cap when `head_limit` is omitted. The legacy default is 250
/// (`GrepTool.ts:108`) and the advertised schema says the same
/// (`tools/mod.rs:1356`); the executor must return that number. An explicit
/// `head_limit` (including legacy's `0` = unlimited escape hatch) still wins.
const GREP_DEFAULT_HEAD_LIMIT: usize = GREP_RESULT_LIMIT;

/// The three legacy output modes (`GrepTool.ts:53`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OutputMode {
    Content,
    FilesWithMatches,
    Count,
}

impl OutputMode {
    fn parse(input: &Value) -> Result<Self> {
        match input.get("output_mode") {
            None => Ok(Self::FilesWithMatches),
            Some(Value::String(mode)) => match mode.as_str() {
                "content" => Ok(Self::Content),
                "files_with_matches" => Ok(Self::FilesWithMatches),
                "count" => Ok(Self::Count),
                _ => bail!("output_mode must be content, files_with_matches or count"),
            },
            Some(_) => bail!("output_mode must be a string"),
        }
    }
}

/// Legacy's glob splitting (`GrepTool.ts:391-409`): whitespace separates
/// patterns, commas do too unless the pattern is a brace expansion, which rg
/// must receive whole.
fn glob_patterns(glob: &str) -> Vec<String> {
    let mut patterns = Vec::new();
    for raw in glob.split_whitespace() {
        if raw.contains('{') && raw.contains('}') {
            patterns.push(raw.to_owned());
        } else {
            patterns.extend(
                raw.split(',')
                    .filter(|pattern| !pattern.is_empty())
                    .map(str::to_owned),
            );
        }
    }
    patterns
}

/// The fixed ripgrep argv for a Glob search, as its own function so the
/// `--sort=modified` coupling is asserted **deterministically**.
///
/// An earlier version of the test asserted the returned order instead, and a
/// mutation probe proved that useless: with the flag deleted the test passed in
/// three of five runs, because `rg --files` without `--sort` emits whatever
/// order the directory yields and that order itself varies (observed both
/// creation order and its reverse across runs on NTFS). An emergent-order check
/// cannot guard a sort flag when the unsorted baseline is nondeterministic, so
/// what is pinned here is the argv legacy builds
/// (`src/utils/glob.ts:91-96`: `--files`, `--glob PATTERN`, `--sort=modified`).
pub(crate) fn glob_rg_args() -> [&'static str; 3] {
    ["--files", "--sort=modified", "-g"]
}

/// [`glob_rg_args`] with the flag the vendored ripgrep can refuse removed, in
/// the same order (`src/utils/glob.ts:91-96` minus `--sort=modified`). Kept
/// separate from the retry so "the retry is the legacy argv minus exactly one
/// flag" is asserted by value rather than by reading the builder.
fn glob_rg_args_without_sort() -> [&'static str; 2] {
    ["--files", "-g"]
}

/// ripgrep's own wording when `--sort=modified` is refused: the text after the
/// colon is the localized OS error (`... : Access is denied. (os error 5)`), so
/// only the invariant prefix is matched.
fn is_sort_rejection(stderr: &str) -> bool {
    stderr.contains("sorting by last modified isn't supported")
}

/// Later ripgrep globs take priority. Keep the VCS exclusions after all
/// caller-supplied filters, including when retrying without modification sort.
fn append_search_scope(cmd: &mut Command, relative: &Path) {
    const VCS_DIRS: &str = "{.git,.hg,.svn,.jj,.bzr,.sl}";
    // Match Windows metadata names regardless of case without changing the
    // caller's glob matching rules.
    let exclude = if cfg!(windows) { "--iglob" } else { "-g" };
    // Prune directory traversal and filter descendants even when the search
    // starts inside a metadata directory. A file named .git remains a file.
    cmd.arg(exclude).arg(format!("!{VCS_DIRS}/"));
    cmd.arg(exclude).arg(format!("!**/{VCS_DIRS}/**"));
    cmd.arg("--").arg(if relative.as_os_str().is_empty() {
        Path::new(".")
    } else {
        relative
    });
}

/// The Glob retry: the first attempt minus the one unsupported flag.
///
/// Built from the same [`crate::ripgrep::Config`] as the first attempt, so the
/// retry runs the binary the resolver picked: the vendored one on a host
/// without ripgrep on `PATH`, never a hard-coded `rg`.
fn glob_retry_command(
    rg: &crate::ripgrep::Config,
    workspace: &Workspace,
    pattern: &str,
    relative: &Path,
) -> Command {
    let mut retry = Command::new(&rg.command);
    retry.args(&rg.args);
    retry.current_dir(workspace.root()).args(["--hidden"]);
    // Same argv minus the one unsupported flag.
    retry.args(glob_rg_args_without_sort()).arg(pattern);
    append_search_scope(&mut retry, relative);
    retry
}

/// The vendored half of the "not found" message: the in-tree layout legacy
/// resolves (`ripgrep.ts:58-64`) and the beside-the-binary layout
/// [`crate::ripgrep::vendored`] walks first (see that module's docs).
fn vendored_location_text() -> String {
    let file = if cfg!(windows) { "rg.exe" } else { "rg" };
    match crate::ripgrep::platform_tag() {
        Some(tag) => format!(
            "`src/utils/vendor/ripgrep/{tag}/{file}` (or `vendor/ripgrep/{tag}/{file}` beside the executable)"
        ),
        None => format!(
            "`src/utils/vendor/ripgrep/<arch>-<platform>/{file}` (no vendored directory ships for {}-{})",
            std::env::consts::ARCH,
            std::env::consts::OS
        ),
    }
}

/// The failure when neither the vendored binary nor a `PATH` `rg` exists.
///
/// Legacy still returns the missing vendored path here and the spawn fails with
/// `ENOENT` (`ripgrep.ts:58-64`); the OS's "program not found" names neither
/// place the resolver actually consults, so this message does.
fn ripgrep_not_found(config: &crate::ripgrep::Config) -> anyhow::Error {
    anyhow::anyhow!(
        "ripgrep (rg) not found: looked for the vendored binary at {}, then `rg` on PATH; the resolver chose `{}`. Install ripgrep or set CODENESS_RIPGREP_PATH.",
        vendored_location_text(),
        config.command
    )
}

/// Fail before spawning when the resolved [`crate::ripgrep::Config`] names
/// nothing on this host: the clean-host case the vendored binary exists for.
///
/// The probe is the same one `/sandbox`'s `checkDependencies` uses
/// ([`crate::ripgrep::command_exists`]): an absolute vendored/override path is
/// checked directly, the bare `rg` through `PATH`.
fn ensure_ripgrep_available(
    config: &crate::ripgrep::Config,
    env: &crate::ripgrep::Environment<'_>,
) -> Result<()> {
    if crate::ripgrep::command_exists(config, env) {
        Ok(())
    } else {
        Err(ripgrep_not_found(config))
    }
}

/// [`ensure_ripgrep_available`] against this process's `PATH`/`PATHEXT`, which
/// is exactly what the subsequent spawn resolves against.
fn ensure_process_ripgrep(config: &crate::ripgrep::Config) -> Result<()> {
    let path_var = std::env::var_os("PATH");
    let pathext = std::env::var("PATHEXT").ok();
    ensure_ripgrep_available(
        config,
        &crate::ripgrep::Environment {
            path_var: path_var.as_deref(),
            pathext: pathext.as_deref(),
            ..crate::ripgrep::Environment::default()
        },
    )
}

/// Context rows do not correspond one-to-one with matches. Only bound plain
/// content searches, retaining an extra match to distinguish a full last page.
fn add_content_limits(
    cmd: &mut Command,
    input: &Value,
    offset: usize,
    max: usize,
    allow_match_limit: bool,
) -> Result<()> {
    // Validate all four fields before applying the existing precedence.
    let context = Workspace::non_negative_usize(input, "context")?;
    let context_c = Workspace::non_negative_usize(input, "-C")?;
    let before = Workspace::non_negative_usize(input, "-B")?;
    let after = Workspace::non_negative_usize(input, "-A")?;
    if let Some(context) = context.or(context_c) {
        cmd.args(["-C", &context.to_string()]);
    } else if before.is_some() || after.is_some() {
        if let Some(before) = before {
            cmd.args(["-B", &before.to_string()]);
        }
        if let Some(after) = after {
            cmd.args(["-A", &after.to_string()]);
        }
    } else if allow_match_limit
        && let Some(count) = offset.checked_add(max).and_then(|end| end.checked_add(1))
    {
        // rg limits each file separately. The global page is still sliced
        // after capture, in path order. Unlimited pages overflow the addition.
        cmd.args(["--max-count", &count.to_string()]);
    }
    Ok(())
}

/// Execute a `Glob` or `Grep` call.
pub(crate) fn execute(
    workspace: &Workspace,
    name: &str,
    input: &Value,
    cancelled: &impl Fn() -> bool,
) -> Result<String> {
    let pattern = Workspace::input_str(input, "pattern")?;
    if pattern.is_empty() || pattern.len() > PATTERN_LIMIT || pattern.contains('\0') {
        bail!("pattern must be a nonempty string of at most 4096 bytes without NUL");
    }
    let path = workspace.resolve_search(input)?;
    let mode = if name == "Glob" {
        OutputMode::FilesWithMatches
    } else {
        OutputMode::parse(input)?
    };
    let head_limit = Workspace::non_negative_usize(input, "head_limit")?;
    let max = if name == "Glob" {
        GLOB_RESULT_LIMIT
    } else {
        match head_limit {
            // Legacy: an explicit 0 means unlimited (`GrepTool.ts:116`).
            Some(0) => usize::MAX,
            // No upper bound. The old `Some(value) if value > 250 => bail!`
            // invented one: legacy's `applyHeadLimit` (`GrepTool.ts:110-128`)
            // only ever *slices*, and 250 is the default when the field is
            // **omitted**, not a ceiling on it. Measured against legacy's real
            // schema, `head_limit:100000 parses=true` and `head_limit:-1` /
            // `head_limit:2.5` parse too (`.tmp-r50l1-parse.ts`), and the wire
            // schema is a bare `{"type":"number"}`
            // (`.tmp-r50l1-schema.json`) 鈥?so a cap here refused input the
            // advertised schema had just told the model was legal.
            Some(value) => value,
            None => GREP_DEFAULT_HEAD_LIMIT,
        }
    };
    let offset = if name == "Grep" {
        Workspace::non_negative_usize(input, "offset")?.unwrap_or(0)
    } else {
        0
    };
    // Resolve `rg` the way legacy does 鈥?vendored first, then `PATH` 鈥?rather
    // than assuming a system binary. `crate::ripgrep` documents the chain and
    // the measured evidence. `rg.args` is legacy's `rgArgs` prepended to every
    // search (`ripgrep.ts:71-76`); both arms this port has leave it empty.
    let rg = crate::ripgrep::config();
    // A host with neither the vendored binary nor a `PATH` `rg` fails here,
    // naming both locations, instead of surfacing the spawn's bare ENOENT.
    ensure_process_ripgrep(rg)?;
    let mut cmd = Command::new(&rg.command);
    cmd.args(&rg.args);
    cmd.current_dir(workspace.root()).args(["--hidden"]);
    if name == "Glob" {
        if !path.is_dir() {
            bail!("Glob path must be a directory");
        }
        // `--sort=modified` is legacy's own flag (`src/utils/glob.ts:94`), and
        // it is what makes the third line of [`GLOB_DESCRIPTION`] ("Returns
        // matching file paths sorted by modification time") true. Pinned by
        // [`glob_rg_args`] rather than by observing output 鈥?see that function.
        cmd.args(glob_rg_args()).arg(pattern);
    } else {
        // Legacy's line-length cap (`GrepTool.ts:337-338`): `--max-columns 500`
        // and, unlike this port until R10, no `--max-columns-preview`. Without
        // the preview flag rg omits an over-long line entirely and prints
        // `[Omitted long matching line]` in its place; with it, rg prints a
        // truncated prefix instead, which no legacy transcript contains.
        // Applied to every Grep mode, as legacy does in one place before the
        // mode flags; `-l`/`-c` never print content so only content mode sees
        // the effect.
        // Offset pagination needs the same file order across invocations.
        cmd.args(["--max-columns", "500", "--sort=path"]);
        match mode {
            OutputMode::FilesWithMatches => {
                cmd.arg("-l");
            }
            OutputMode::Count => {
                cmd.arg("-c");
            }
            OutputMode::Content => {
                // Line numbering is legacy's `-n` (default true).
                if Workspace::optional_bool(input, "-n")?.unwrap_or(true) {
                    cmd.arg("-n");
                }
            }
        }
        if Workspace::optional_bool(input, "-i")?.unwrap_or(false) {
            cmd.arg("-i");
        }
        let multiline = Workspace::optional_bool(input, "multiline")?.unwrap_or(false);
        if multiline {
            cmd.args(["-U", "--multiline-dotall"]);
        }
        if mode == OutputMode::Content {
            // A command-line limit would override a user's ripgrep config.
            let allow_match_limit = !multiline && std::env::var_os("RIPGREP_CONFIG_PATH").is_none();
            add_content_limits(&mut cmd, input, offset, max, allow_match_limit)?;
        }
        if let Some(file_type) = Workspace::optional_str(input, "type")? {
            if !file_type.is_empty() {
                cmd.args(["--type", file_type]);
            }
        }
        if let Some(glob) = Workspace::optional_str(input, "glob")? {
            for glob in glob_patterns(glob) {
                cmd.arg("-g").arg(glob);
            }
        }
        // Explicit -e permits patterns beginning with a dash.
        cmd.arg("-e").arg(pattern);
    }
    // Pass a root-relative path so ripgrep emits root-relative filenames for
    // both filenames and content mode, on Windows and Unix alike.
    //
    // The workspace may have MORE than one root: `--add-dir` / session
    // additional directories are roots too, and `Workspace::resolve_search`
    // already accepted a path under any of them (`contains_path`). Such a path
    // is not under the PRIMARY root, so `strip_prefix` used to fail and this
    // arm bailed with "search path escaped workspace" — a misleading refusal
    // that made every `Grep`/`Glob` inside an additional directory unusable.
    // Pass it absolutely instead (ripgrep accepts an absolute operand with a
    // different working directory and prints absolute hits).
    let primary_relative = path.strip_prefix(workspace.root()).ok();
    let relative: &Path = match primary_relative {
        Some(relative) => relative,
        None => path.as_path(),
    };
    append_search_scope(&mut cmd, relative);
    let output = run_bounded_lines(cmd, cancelled, SEARCH_TIMEOUT, offset)?;
    // rg exit 1 means no matches; 2 means invalid pattern or search failure.
    //
    // One failure is not the user's fault and not a bad pattern: the vendored
    // ripgrep 14.1.1 shipped in `src/utils/vendor/ripgrep/x64-win32/` refuses
    // `--sort=modified` on Windows with `sorting by last modified isn't
    // supported 鈥?(os error 5)`, while 15.x accepts it. Legacy has the same
    // defect (it defaults to the vendored binary, `src/utils/ripgrep.ts:31-33`,
    // and passes the flag unconditionally, `src/utils/glob.ts:104`), so a
    // Windows user of the legacy CLI cannot `Glob` either.
    //
    // Measured twice, so the trigger is the stderr text rather than the
    // binary's identity: the vendored 14.1.1 refused the flag on 2026-11-22
    // (`.loop/windows-align/DEFECT-vendored-rg-sort.md`: os error 5 from an
    // access-denied stat taken while sorting), and accepted it on a clean temp
    // tree on 2026-11-24. A version check would be wrong in both directions,
    // so [`is_sort_rejection`] matches only what ripgrep says.
    //
    // Degrading here rather than shipping a broken tool: retry the identical
    // command without the sort flag and say so in the result. That keeps the
    // file list correct and the order unspecified, which is strictly better
    // than no list at all. The flag stays in the first attempt so a host with a
    // working rg keeps legacy's exact ordering.
    let mut output = output;
    let mut sort_degraded = false;
    // Own the message before reassigning `output`: `String::from_utf8_lossy`
    // borrows it, and the retry below needs the binding back.
    let rejected = if !output.status.success() && output.status.code() != Some(1) {
        Some(String::from_utf8_lossy(&output.stderr).into_owned())
    } else {
        None
    };
    if let Some(stderr) = rejected {
        if name == "Glob" && is_sort_rejection(&stderr) {
            output = run_bounded_lines(
                glob_retry_command(rg, workspace, pattern, relative),
                cancelled,
                SEARCH_TIMEOUT,
                offset,
            )?;
            sort_degraded = true;
            crate::diagnostics::log_for_debugging(
                &format!("Glob: ripgrep rejected --sort=modified, retried unsorted ({stderr})"),
                crate::diagnostics::DebugLogLevel::Warn,
            );
        }
    }
    if !output.status.success() && output.status.code() != Some(1) {
        bail!(
            "rg search failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let (lines, more_rows) = search_page(&text, workspace.root(), mode, max);
    // The reader has already skipped offset and kept complete rows. If the
    // requested page fits, disclose only its row limit. Otherwise name the
    // next offset so a caller can resume at the first omitted row.
    let stream_truncated = output.stdout_truncated && lines.len() < max;
    let limit_truncated = more_rows || (lines.len() == max && output.stdout_truncated);
    // Legacy's `formatLimitInfo` (`GrepTool.ts:134-142`) — `limit: N` only when
    // the slice truncated, `offset: M` whenever the caller paginated.
    let pagination = pagination_info(
        limit_truncated
            .then_some(max)
            .filter(|limit| *limit != usize::MAX),
        offset,
    );
    let mut body = match mode {
        // Legacy: `content || 'No matches found'`, then the pagination block
        // after a blank line (`GrepTool.ts:266-279`). There is no truncation
        // sentence in content mode — the pagination line is the whole marker.
        OutputMode::Content => {
            let mut body = lines.join("\n");
            if body.is_empty() {
                body.push_str("No matches found");
            }
            if !pagination.is_empty() {
                body.push_str(&format!(
                    "\n\n[Showing results with pagination = {pagination}]"
                ));
            }
            body
        }
        // Legacy: the raw `file:count` lines, then
        // `Found N total occurrences across M files.` with
        // ` with pagination = …` folded into the same sentence
        // (`GrepTool.ts:280-290`).
        OutputMode::Count => {
            let mut body = lines.join("\n");
            if !lines.is_empty() {
                let (matches, files) = count_totals(&lines);
                body.push_str(&format!(
                    "\n\nFound {matches} total {} across {files} {}.",
                    if matches == 1 {
                        "occurrence"
                    } else {
                        "occurrences"
                    },
                    plural_files(files as usize),
                ));
                if !pagination.is_empty() {
                    body.push_str(&format!(" with pagination = {pagination}"));
                }
            }
            body
        }
        // Glob has no count header: an empty list is `No files found`, and a
        // truncated list ends with the legacy sentence (`GlobTool.ts:182-195`).
        OutputMode::FilesWithMatches if name == "Glob" => {
            let mut body = lines.join("\n");
            if body.is_empty() {
                body.push_str("No files found");
            } else if limit_truncated {
                body.push_str(
                    "\n(Results are truncated. Consider using a more specific path or pattern.)",
                );
            }
            body
        }
        // Grep's default mode: the count header carries the pagination suffix
        // itself (`GrepTool.ts:294-305`): `Found 250 files limit: 250`.
        OutputMode::FilesWithMatches => {
            if lines.is_empty() {
                "No files found".to_owned()
            } else {
                let count = lines.len();
                let suffix = if pagination.is_empty() {
                    String::new()
                } else {
                    format!(" {pagination}")
                };
                format!(
                    "Found {count} {}{suffix}\n{}",
                    plural_files(count),
                    lines.join("\n")
                )
            }
        }
    };
    // Only an empty `count` run gets here (`content || 'No matches found'`,
    // `GrepTool.ts:275`); every other mode assigned its own empty text.
    if body.is_empty() {
        body.push_str("No matches found");
    }
    if stream_truncated {
        if name == "Grep" {
            let next = offset.saturating_add(lines.len());
            body.push_str(&format!(
                "\n(Note: ripgrep's output hit the capture limit. Continue with offset: {next}.)"
            ));
        } else {
            body.push_str(
                "\n(Note: ripgrep's output hit this port's capture limit, so this list may be incomplete.)",
            );
        }
    }
    // Disclose the degraded ordering instead of silently returning an
    // unspecified order under a description that promises modification-time
    // order (`GLOB_DESCRIPTION` line 3). A caller that needs the order has to
    // know it did not get it.
    if sort_degraded {
        body.push('\n');
        body.push_str(
            "(Note: this gap's ripgrep cannot sort by modification time, so results are unsorted.)",
        );
    }
    Ok(body)
}

/// Borrow just the requested page. A single lookahead distinguishes an exact
/// fit from a truncated page without formatting the rest of the capture.
fn search_page<'a>(
    text: &'a str,
    root: &Path,
    mode: OutputMode,
    limit: usize,
) -> (Vec<&'a str>, bool) {
    let mut rows = text.lines();
    let page = rows
        .by_ref()
        .take(limit)
        .map(|line| match mode {
            // Content preserves ripgrep's path prefix and context separators.
            OutputMode::Content => line,
            OutputMode::FilesWithMatches | OutputMode::Count => {
                let relative = Path::new(line)
                    .strip_prefix(root)
                    .ok()
                    .and_then(Path::to_str)
                    .unwrap_or(line);
                strip_search_root_prefix(relative)
            }
        })
        .collect();
    (page, rows.next().is_some())
}

/// `filename:count` lines as `(total matches, number of files)`
/// (`GrepTool.ts:499-512`). `rsplit_once` keeps a Windows drive prefix intact.
fn count_totals(lines: &[&str]) -> (u64, u64) {
    let mut matches = 0;
    let mut files = 0;
    for &line in lines {
        // rg -c prints a bare count for an explicit single-file operand.
        let count = line.rsplit_once(':').map_or(line, |(_, n)| n);
        if let Ok(count) = count.parse::<u64>() {
            matches += count;
            files += 1;
        }
    }
    (matches, files)
}

/// Legacy's `plural(n, 'file')` (`src/utils/stringUtils.ts:32-40`) in the two
/// places Grep uses it: the `Found N file(s)` header and the count sentence.
fn plural_files(count: usize) -> &'static str {
    if count == 1 { "file" } else { "files" }
}

/// Drop the `./` (or `.\`) that ripgrep prepends to a match when the search
/// root is the operand `.`.
///
/// `.` is what this module passes whenever the target is the workspace root,
/// because a bare `rg -e PATTERN` with no operand reads **stdin** instead of
/// the directory (measured: exit 1, no output, on ripgrep 15.2.0). ripgrep
/// then prints `./a.txt`, whereas legacy passes an absolute root and maps every
/// hit through `toRelativePath` (`src/utils/path.ts:95-99`), so its output is
/// `a.txt` — and that is the text the `Found N files` body is made of.
fn strip_search_root_prefix(path: &str) -> &str {
    path.strip_prefix("./")
        .or_else(|| path.strip_prefix(".\\"))
        .unwrap_or(path)
}

/// Legacy's `formatLimitInfo` (`GrepTool.ts:134-142`).
fn pagination_info(applied_limit: Option<usize>, applied_offset: usize) -> String {
    let mut parts = Vec::new();
    if let Some(limit) = applied_limit {
        parts.push(format!("limit: {limit}"));
    }
    if applied_offset > 0 {
        parts.push(format!("offset: {applied_offset}"));
    }
    parts.join(", ")
}

#[cfg(test)]
mod search_count_tests {
    use super::{
        Command, OutputMode, Path, add_content_limits, append_search_scope, count_totals,
        search_page,
    };
    use serde_json::json;

    #[test]
    fn search_scope_excludes_metadata_after_user_filters_and_before_the_operand() {
        let exclude = if cfg!(windows) { "--iglob" } else { "-g" };
        for (relative, operand) in [("", "."), ("-src", "-src")] {
            let mut cmd = Command::new("rg");
            cmd.args(["-g", "*.rs"]);
            append_search_scope(&mut cmd, Path::new(relative));
            assert!(cmd.get_args().eq([
                "-g",
                "*.rs",
                exclude,
                "!{.git,.hg,.svn,.jj,.bzr,.sl}/",
                exclude,
                "!**/{.git,.hg,.svn,.jj,.bzr,.sl}/**",
                "--",
                operand,
            ]));
        }
    }

    #[test]
    fn content_match_limit_includes_offset_and_one_lookahead() {
        for (offset, max, expected) in [(0, 250, "251"), (5957, 2, "5960")] {
            let mut cmd = Command::new("rg");
            add_content_limits(&mut cmd, &json!({}), offset, max, true).unwrap();
            assert!(cmd.get_args().eq(["--max-count", expected]));
        }
        for (offset, max, allowed) in [(0, usize::MAX, true), (usize::MAX, 1, true), (0, 1, false)]
        {
            let mut cmd = Command::new("rg");
            add_content_limits(&mut cmd, &json!({}), offset, max, allowed).unwrap();
            assert_eq!(cmd.get_args().count(), 0);
        }
    }

    #[test]
    fn content_context_preserves_precedence_and_validation() {
        let mut cmd = Command::new("rg");
        let input = json!({"context": 1, "-C": 2, "-B": 3, "-A": 4});
        add_content_limits(&mut cmd, &input, 0, 1, true).unwrap();
        assert!(cmd.get_args().eq(["-C", "1"]));
        let mut cmd = Command::new("rg");
        let input = json!({"-B": 3, "-A": 4});
        add_content_limits(&mut cmd, &input, 0, 1, true).unwrap();
        assert!(cmd.get_args().eq(["-B", "3", "-A", "4"]));
        let invalid = json!({"context": 1, "-A": null});
        assert!(add_content_limits(&mut cmd, &invalid, 0, 1, true).is_err());
    }

    #[test]
    fn content_page_preserves_prefixes_and_only_reports_omitted_rows() {
        let text = "./a:1:界\r\n--\n./a-3-next\n";
        let page = |limit| search_page(text, Path::new("."), OutputMode::Content, limit);
        assert_eq!(page(1), (vec!["./a:1:界"], true));
        assert_eq!(page(3), (vec!["./a:1:界", "--", "./a-3-next"], false));
        assert_eq!(page(usize::MAX), page(3));
    }

    #[test]
    fn count_page_normalizes_paths_and_counts_only_visible_rows() {
        let text = "./a:2\n.\\b:3\nroot/c:4\nother/d:5";
        let (rows, more) = search_page(text, Path::new("root"), OutputMode::Count, 3);
        assert_eq!(rows, ["a:2", "b:3", "c:4"]);
        assert!(more);
        assert_eq!(count_totals(&rows), (9, 3));
    }

    #[test]
    fn count_accepts_both_bare_and_path_prefixed_rows() {
        assert_eq!(count_totals(&["300"]), (300, 1));
        assert_eq!(count_totals(&[r"E:\one.txt:123", "two.txt:123"]), (246, 2));
    }
}
