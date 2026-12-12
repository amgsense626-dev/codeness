//! `src/utils/markdownConfigLoader.ts` — the shared Markdown configuration
//! loader: which `.claude` generations exist, how a project's ancestor
//! directories are walked, how frontmatter tool lists are normalised, and how
//! a description is recovered from a Markdown body.
//!
//! The module is deliberately dependency-free (std only). `Cargo.toml` declares
//! a binary and no library, so `tests/markdown_walk_fixture.rs` cannot
//! `use codeness::…`; mounting this file with `#[path]` is how the fixture drives
//! the walked tree without copying its rules. That constraint is also why the
//! tokenizer in [`parse_tool_list_from_cli`] exists as its own copy of
//! `permissions::parse_tool_list_from_cli` (`rust/permissions.rs:1419`,
//! itself a port of `parseToolListFromCLI`, `permissionSetup.ts:813-870`).
//!
//! `dead_code` is allowed at module scope because the legacy-named entry points
//! and the constant are part of the ported surface: the binary's owners call the
//! generation-aware forms ([`project_dirs_with_subdir`],
//! [`parse_slash_command_tools_from_frontmatter`]), while the exact legacy twins
//! ([`get_project_dirs_up_to_home`], [`CLAUDE_CONFIG_DIRECTORIES`]) are
//! exercised by the mounted fixture and kept addressable for the callers legacy
//! has (`src/hooks/fileSuggestions.ts:447` consumes
//! [`config_markdown_files`] through
//! `tty::file_suggestions::candidates_with_config_roots`).
//!
//! The r142 additions port the rest of `loadMarkdownFilesForSubdir`: the
//! managed/user/project root list ([`markdown_roots`]), the file-identity
//! dedupe ([`file_identity`]), the worktree main-repo fallback inside
//! [`project_subdir_groups`], and the Markdown walk behind
//! [`config_markdown_files`].

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

/// `CLAUDE_CONFIG_DIRECTORIES` (`markdownConfigLoader.ts:29-36`): the
/// subdirectories a `.claude` (or `.codeness`) directory may carry. Legacy
/// appends `templates` behind `feature('TEMPLATES')`; this reconstructed build
/// has no bundler feature flags and no ported loader reads a `templates`
/// directory, so the unconditional five are the whole list.
pub const CLAUDE_CONFIG_DIRECTORIES: [&str; 5] =
    ["commands", "agents", "output-styles", "skills", "workflows"];

// ---------------------------------------------------------------------------
// description extraction (`markdownConfigLoader.ts:52-69`)
// ---------------------------------------------------------------------------

/// `extractDescriptionFromMarkdown` (`markdownConfigLoader.ts:52-69`): the
/// first non-empty line of the body, with a leading ATX heading marker
/// stripped (`/^#+\s+(.+)$/`, `:61-62`), truncated to 100 UTF-16 units the way
/// JS `String.length` measures them and suffixed with `...` as
/// `substring(0, 97) + '...'` does (`:65`).
pub fn extract_description_from_markdown(content: &str, default_description: &str) -> String {
    for line in content.split('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let text = heading_text(trimmed).unwrap_or(trimmed);
        let units: Vec<u16> = text.encode_utf16().collect();
        if units.len() > 100 {
            let mut end = 97;
            // JS `substring` counts UTF-16 code units and may split a surrogate
            // pair. Rust must not, so back off one unit — one character shorter
            // than legacy for a description that lands there, and never a
            // panic or replacement character.
            if (0xD800..=0xDBFF).contains(&units[end - 1]) {
                end -= 1;
            }
            return format!("{}...", String::from_utf16_lossy(&units[..end]));
        }
        return text.to_owned();
    }
    default_description.to_owned()
}

/// The text after a `#`…`#` run followed by whitespace. `None` when the line
/// is not such a heading, or is only a marker (`"##"`), matching the regex's
/// mandatory `(.+)` capture.
fn heading_text(line: &str) -> Option<&str> {
    let hashes = line.bytes().take_while(|byte| *byte == b'#').count();
    if hashes == 0 {
        return None;
    }
    let rest = &line[hashes..];
    let text = rest.trim_start();
    if text.is_empty() || text.len() == rest.len() {
        None
    } else {
        Some(text)
    }
}

// ---------------------------------------------------------------------------
// frontmatter values and tool lists (`markdownConfigLoader.ts:77-140`)
// ---------------------------------------------------------------------------

/// The two YAML shapes `parseToolListString` accepts for a value: a scalar
/// string or a list of strings (`markdownConfigLoader.ts:88-95`). Anything
/// non-string inside a list is dropped, which the Rust list cannot carry in the
/// first place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FrontmatterField {
    Scalar(String),
    /// `key:` with nothing after it (YAML null) is represented as
    /// `Scalar(String::new())`; `key: []` and a block list are `List`.
    List(Vec<String>),
}

impl FrontmatterField {
    /// The value as the legacy scalar arm sees it. A list has no scalar form —
    /// `coerceDescriptionToString` rejects arrays (`frontmatterParser.ts:318`) —
    /// so callers that need a string treat it as absent.
    pub fn as_scalar(&self) -> Option<&str> {
        match self {
            Self::Scalar(value) => Some(value),
            Self::List(_) => None,
        }
    }

    fn strings(&self) -> Vec<String> {
        match self {
            Self::Scalar(value) if value.is_empty() => Vec::new(),
            Self::Scalar(value) => vec![value.clone()],
            Self::List(items) => items
                .iter()
                .filter(|item| !item.is_empty())
                .cloned()
                .collect(),
        }
    }
}

/// Read one top-level key from a leading `---` frontmatter block.
///
/// Legacy parses the block with a YAML parser (`parseFrontmatter`,
/// `frontmatterParser.ts:391-429`). The keys this loader needs are scalars and
/// string lists, so the reader below covers those shapes and nothing else:
/// `key: value`, `key: [a, b]`, `key:` plus indented `- item` lines, and
/// `key:`/`key: null`/`key: ~` as the empty scalar. A `description: >` folded
/// block or a multi-line plain scalar is not expanded; no ported command,
/// agent or skill fixture relies on one.
pub fn frontmatter_field(text: &str, key: &str) -> Option<FrontmatterField> {
    let (frontmatter, _) = split_frontmatter(text)?;
    let mut lines = frontmatter.lines();
    while let Some(line) = lines.next() {
        let line = line.trim_end_matches('\r');
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name != key {
            continue;
        }
        let value = value.trim();
        if value.is_empty() || value == "null" || value == "~" {
            let mut items = Vec::new();
            while let Some(next) = lines.clone().next() {
                let next = next.trim_end_matches('\r');
                let indented = next.trim_start();
                if next.len() == indented.len() {
                    break;
                }
                let Some(item) = indented.strip_prefix('-') else {
                    break;
                };
                if !item.starts_with(char::is_whitespace) {
                    break;
                }
                items.push(unquote(item.trim()));
                lines.next();
            }
            return Some(if items.is_empty() {
                FrontmatterField::Scalar(String::new())
            } else {
                FrontmatterField::List(items)
            });
        }
        if let Some(inner) = value
            .strip_prefix('[')
            .and_then(|inner| inner.strip_suffix(']'))
        {
            return Some(FrontmatterField::List(split_flow_items(inner)));
        }
        return Some(FrontmatterField::Scalar(unquote(value)));
    }
    None
}

/// `parseFrontmatter`'s delimiter split (`frontmatterParser.ts:123-145`):
/// `(frontmatter, body)`. The opening `---` line may carry trailing whitespace
/// (`FRONTMATTER_REGEX`'s `\s*`) and the closing delimiter is a line that is
/// `---` after trimming trailing whitespace. A leading `---` with no closing
/// delimiter is `None`, which legacy renders as "no frontmatter, whole document
/// is content" (`:136-142`).
pub fn split_frontmatter(text: &str) -> Option<(&str, &str)> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let rest = text.strip_prefix("---")?;
    let (opening, after_opening) = rest.split_once('\n')?;
    if !opening.trim().is_empty() {
        return None;
    }
    let mut offset = 0;
    for line in after_opening.split_inclusive('\n') {
        let field = line.trim_end_matches(['\r', '\n']);
        if field.trim_end() == "---" {
            return Some((
                &after_opening[..offset],
                &after_opening[offset + line.len()..],
            ));
        }
        offset += line.len();
    }
    None
}

/// Split the inside of a YAML flow list, keeping commas inside parentheses
/// with their tool (`Bash(git add:*)`), and quotes from splitting an item.
fn split_flow_items(inner: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut current = String::new();
    let mut in_parens = false;
    let mut quote: Option<char> = None;
    for character in inner.chars() {
        match quote {
            Some(open) if character == open => {
                quote = None;
            }
            Some(_) => current.push(character),
            None => match character {
                '\'' | '"' => quote = Some(character),
                '(' => {
                    in_parens = true;
                    current.push(character);
                }
                ')' => {
                    in_parens = false;
                    current.push(character);
                }
                ',' if !in_parens => {
                    let item = unquote(current.trim());
                    if !item.is_empty() {
                        items.push(item);
                    }
                    current.clear();
                }
                _ => current.push(character),
            },
        }
    }
    let item = unquote(current.trim());
    if !item.is_empty() {
        items.push(item);
    }
    items
}

fn unquote(value: &str) -> String {
    let unquoted = value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .or_else(|| {
            value
                .strip_prefix('\'')
                .and_then(|value| value.strip_suffix('\''))
        })
        .unwrap_or(value);
    if unquoted == value {
        value.to_owned()
    } else {
        unquoted.replace("\\\"", "\"").replace("\\\\", "\\")
    }
}

/// `parseToolListString` (`markdownConfigLoader.ts:77-106`).
///
/// `None` means the key was absent; everything else, including an empty scalar
/// or list, is `Some`. A parsed list containing `*` collapses to exactly
/// `["*"]` (`:102-104`).
pub(crate) fn parse_tool_list_string(value: Option<&FrontmatterField>) -> Option<Vec<String>> {
    let value = value?;
    let tools_array = value.strings();
    if tools_array.is_empty() {
        return Some(Vec::new());
    }
    let parsed = parse_tool_list_from_cli(&tools_array);
    if parsed.iter().any(|tool| tool == "*") {
        return Some(vec!["*".to_owned()]);
    }
    Some(parsed)
}

/// `parseAgentToolsFromFrontmatter` (`markdownConfigLoader.ts:113-126`):
/// missing = all tools (`None`), empty = no tools (`Some(vec![])`), and an
/// explicit `*` means all tools (`None`) too.
pub fn parse_agent_tools_from_frontmatter(value: Option<&FrontmatterField>) -> Option<Vec<String>> {
    let parsed = parse_tool_list_string(value)?;
    if parsed.iter().any(|tool| tool == "*") {
        return None;
    }
    Some(parsed)
}

/// `parseSlashCommandToolsFromFrontmatter` (`markdownConfigLoader.ts:132-140`):
/// missing or empty = no tools.
pub fn parse_slash_command_tools_from_frontmatter(value: Option<&FrontmatterField>) -> Vec<String> {
    parse_tool_list_string(value).unwrap_or_default()
}

/// `parseToolListFromCLI` (`permissionSetup.ts:813-870`), character for
/// character: `,` and ` ` separate tools except inside `(...)`, entries are
/// trimmed, empty strings contribute nothing, and a stray `)` closes the paren
/// state (no nesting counter).
pub fn parse_tool_list_from_cli(tools: &[String]) -> Vec<String> {
    fn push_trimmed(result: &mut Vec<String>, current: &mut String) {
        let trimmed = current.trim();
        if !trimmed.is_empty() {
            result.push(trimmed.to_owned());
        }
        current.clear();
    }

    let mut result = Vec::new();
    for tool_string in tools {
        if tool_string.is_empty() {
            continue;
        }
        let mut current = String::new();
        let mut in_parens = false;
        for character in tool_string.chars() {
            match character {
                '(' => {
                    in_parens = true;
                    current.push(character);
                }
                ')' => {
                    in_parens = false;
                    current.push(character);
                }
                ',' if !in_parens => push_trimmed(&mut result, &mut current),
                ' ' if !in_parens => {
                    if !current.trim().is_empty() {
                        push_trimmed(&mut result, &mut current);
                    }
                }
                other => current.push(other),
            }
        }
        if !current.trim().is_empty() {
            result.push(current.trim().to_owned());
        }
    }
    result
}

// ---------------------------------------------------------------------------
// project ancestor walk (`markdownConfigLoader.ts:191-289`)
// ---------------------------------------------------------------------------

/// `resolveStopBoundary` with the session project root defaulted to `cwd`,
/// which is what every caller in this tree can know about its own session.
pub fn resolve_stop_boundary(cwd: &Path) -> Option<PathBuf> {
    resolve_stop_boundary_in(cwd, cwd)
}

/// `resolveStopBoundary` (`markdownConfigLoader.ts:191-220`).
///
/// The walk normally stops at the nearest `.git` above `cwd`. It is widened to
/// the session's git root only when the nearest `.git` belongs to a *different*
/// canonical repository (a submodule or vendored clone, not a worktree) that
/// sits inside the session's project tree; worktrees stay on the nearest `.git`
/// because their canonical root resolves back to the same repository.
pub fn resolve_stop_boundary_in(cwd: &Path, session_root: &Path) -> Option<PathBuf> {
    let cwd_git_root = find_git_root(cwd);
    let session_git_root = find_git_root(session_root);
    let Some(cwd_git_root) = cwd_git_root else {
        return None;
    };
    let Some(session_git_root) = session_git_root else {
        return Some(cwd_git_root);
    };
    if canonical_git_root(cwd).is_some_and(|root| paths_agree(&root, &session_git_root)) {
        return Some(cwd_git_root);
    }
    if !paths_agree(&cwd_git_root, &session_git_root) && is_inside(&cwd_git_root, &session_git_root)
    {
        return Some(session_git_root);
    }
    Some(cwd_git_root)
}

/// `getProjectDirsUpToHome` (`markdownConfigLoader.ts:234-289`): every existing
/// `<ancestor>/.claude/<subdir>` from `cwd` upwards, most specific first,
/// stopping **before** home (home is loaded as the user root) and **after** the
/// git boundary, so the repository root itself is probed and nothing above it
/// is. The walk also probes the filesystem root once, exactly like legacy's
/// loop, which ends on `parent === current` (`:281-283`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_project_dirs_up_to_home(subdir: &str, cwd: &Path) -> Vec<PathBuf> {
    get_project_dirs_up_to_home_in(subdir, cwd, home_dir().as_deref(), None)
}

/// [`get_project_dirs_up_to_home`] with the home and session root supplied by
/// the caller, so a test never reads the operator's real home and an owner can
/// hand in [`crate::config::home_dir`] rather than a second resolution rule.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_project_dirs_up_to_home_in(
    subdir: &str,
    cwd: &Path,
    home: Option<&Path>,
    session_root: Option<&Path>,
) -> Vec<PathBuf> {
    project_subdir_groups(&[".claude"], subdir, cwd, home, session_root)
        .into_iter()
        .flatten()
        .collect()
}

/// The ancestor walk grouped by directory, so an owner that gives one
/// generation precedence over another (this port's `.codeness` before `.claude`)
/// can keep the generations together and reverse whole ancestors if its dedupe
/// rule needs shallowest-first.
pub fn project_subdir_groups(
    generations: &[&str],
    subdir: &str,
    cwd: &Path,
    home: Option<&Path>,
    session_root: Option<&Path>,
) -> Vec<Vec<PathBuf>> {
    let cwd = absolute(cwd);
    let home_path = home.map(absolute);
    let home = home_path.as_deref().map(DirectoryBoundary::new);
    let stop = match session_root {
        Some(root) => resolve_stop_boundary_in(&cwd, root),
        None => resolve_stop_boundary(&cwd),
    };
    let mut groups = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut current: Option<&Path> = Some(cwd.as_path());
    while let Some(directory) = current {
        if home.as_ref().is_some_and(|home| home.matches(directory)) {
            return groups;
        }
        let mut group = Vec::new();
        for generation in generations {
            let candidate = directory.join(generation).join(subdir);
            if !candidate.exists() {
                continue;
            }
            let key = comparison_key(&candidate);
            if seen.contains(&key) {
                continue;
            }
            seen.push(key);
            group.push(candidate);
        }
        if !group.is_empty() {
            groups.push(group);
        }
        if stop
            .as_deref()
            .is_some_and(|stop| paths_agree(directory, stop))
        {
            break;
        }
        match directory.parent() {
            Some(parent) if !paths_agree(parent, directory) => current = Some(parent),
            _ => break,
        }
    }
    append_worktree_fallback(generations, subdir, &cwd, &mut groups, &mut seen);
    groups
}

/// `loadMarkdownFilesForSubdir`'s worktree fallback
/// (`markdownConfigLoader.ts:307-335`): a linked worktree whose own
/// `<generation>/<subdir>` is absent still reads the main repository's copy.
///
/// `getProjectDirsUpToHome` stops at the worktree root — that is where its
/// `.git` file is — so the main repository is never reached by the walk. The
/// fallback is added only when the worktree root's copy is absent: a normal
/// `git worktree add` checks out the full tree, and loading both copies would
/// duplicate every command/agent (`anthropics/claude-code#29599`, `#28182`,
/// `#26992`). Legacy appends the main copy to the end of `projectDirs`, and it
/// does not stat it — `loadMarkdownFiles` of a missing directory yields [] —
/// so a nonexistent main copy is harmless.
///
/// The check is per generation so this port's `.codeness` and legacy's `.claude`
/// can each fall back independently (legacy has only `.claude`).
fn append_worktree_fallback(
    generations: &[&str],
    subdir: &str,
    cwd: &Path,
    groups: &mut Vec<Vec<PathBuf>>,
    seen: &mut Vec<String>,
) {
    let Some(git_root) = find_git_root(cwd) else {
        return;
    };
    let Some(canonical_root) =
        crate::git_state::linked_worktree_main_root(&git_root).map(plain_path)
    else {
        return;
    };
    if DirectoryBoundary::new(&git_root).matches(&canonical_root) {
        return;
    }
    for generation in generations {
        let worktree_subdir = git_root.join(generation).join(subdir);
        if groups
            .iter()
            .flatten()
            .any(|directory| paths_agree(directory, &worktree_subdir))
        {
            continue;
        }
        let main_subdir = canonical_root.join(generation).join(subdir);
        let key = comparison_key(&main_subdir);
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        groups.push(vec![main_subdir]);
    }
}

/// [`get_project_dirs_up_to_home`] for the generations this port reads: the
/// legacy `.claude` name and the Rust-native `.codeness`, in precedence order.
pub fn project_dirs_with_subdir(
    generations: &[&str],
    subdir: &str,
    cwd: &Path,
    home: Option<&Path>,
    session_root: Option<&Path>,
) -> Vec<PathBuf> {
    project_subdir_groups(generations, subdir, cwd, home, session_root)
        .into_iter()
        .flatten()
        .collect()
}

// ---------------------------------------------------------------------------
// managed/user/project roots (`markdownConfigLoader.ts:297-378`)
// ---------------------------------------------------------------------------

/// The `source` legacy stamps on every file a root contributes
/// (`markdownConfigLoader.ts:337-371`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkdownSource {
    /// `getManagedFilePath()/.claude/<subdir>`, always loaded.
    Managed,
    /// `getClaudeConfigHomeDir()/<subdir>` plus this port's `.claude` /
    /// `.codeness` compatibility roots, gated on `userSettings`.
    User,
    /// The ancestor walk, gated on `projectSettings`.
    Project,
}

/// One directory `loadMarkdownFilesForSubdir` reads, with the source legacy
/// attributes its files to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MarkdownRoot {
    pub path: PathBuf,
    pub source: MarkdownSource,
}

/// The three enabled gates `loadMarkdownFilesForSubdir` consults. Managed is
/// unconditionally loaded in legacy; callers still pass it explicitly so a
/// test can withhold every root.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MarkdownSourceGates {
    pub managed: bool,
    pub user: bool,
    pub project: bool,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl MarkdownSourceGates {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub const ALL: Self = Self {
        managed: true,
        user: true,
        project: true,
    };

    pub const PROJECT_ONLY: Self = Self {
        managed: false,
        user: false,
        project: true,
    };
}

/// Everything `loadMarkdownFilesForSubdir` needs to know about the host.
///
/// The names follow legacy: [`legacy_home`](Self::legacy_home) is
/// `getClaudeConfigHomeDir()` (`$CLAUDE_CONFIG_DIR`, else `~/.codeness`), and
/// [`managed_base`](Self::managed_base) is `getManagedFilePath()`. The
/// [`rust_home`](Self::rust_home) field is this port's `~/.codeness` extension,
/// which legacy does not have.
#[derive(Clone, Copy, Debug)]
pub struct MarkdownRootInputs<'a> {
    pub subdir: &'a str,
    pub generations: &'a [&'a str],
    pub cwd: &'a Path,
    pub home: Option<&'a Path>,
    pub legacy_home: Option<&'a Path>,
    pub rust_home: Option<&'a Path>,
    pub managed_base: Option<&'a Path>,
    pub session_root: Option<&'a Path>,
    pub gates: MarkdownSourceGates,
}

/// The managed and user halves of `loadMarkdownFilesForSubdir`, in legacy's
/// combine order (`markdownConfigLoader.ts:337-378`):
///
/// 1. managed — `<managed>/.claude/<subdir>`, first and always;
/// 2. user — this port's `~/.codeness/<subdir>` first (the same precedence
///    `.codeness` has at project level, and the order `skills::skill_roots_for`
///    already uses), then `~/.codeness/.claude/<subdir>`, then legacy's single
///    `getClaudeConfigHomeDir()/<subdir>`, then the `~/.claude` and `~/.codeness`
///    compatibility generations under the filesystem home.
///
/// Duplicate paths are removed first-wins, so a default `CODENESS_CONFIG_DIR`
/// that resolves to `~/.codeness` does not occupy two precedence slots.
pub fn managed_and_user_roots(inputs: &MarkdownRootInputs<'_>) -> Vec<MarkdownRoot> {
    let mut roots = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut push = |path: Option<PathBuf>, source: MarkdownSource| {
        let Some(path) = path else {
            return;
        };
        let key = comparison_key(&path);
        if seen.contains(&key) {
            return;
        }
        seen.push(key);
        roots.push(MarkdownRoot { path, source });
    };
    if inputs.gates.managed {
        push(
            inputs
                .managed_base
                .map(|base| base.join(".claude").join(inputs.subdir)),
            MarkdownSource::Managed,
        );
    }
    if inputs.gates.user {
        if let Some(rust_home) = inputs.rust_home {
            push(Some(rust_home.join(inputs.subdir)), MarkdownSource::User);
            push(
                Some(rust_home.join(".claude").join(inputs.subdir)),
                MarkdownSource::User,
            );
        }
        push(
            inputs.legacy_home.map(|home| home.join(inputs.subdir)),
            MarkdownSource::User,
        );
        if let Some(home) = inputs.home {
            for generation in inputs.generations {
                push(
                    Some(home.join(generation).join(inputs.subdir)),
                    MarkdownSource::User,
                );
            }
        }
    }
    roots
}

/// The complete root list `loadMarkdownFilesForSubdir` builds: managed, user,
/// then the project walk (most-specific first). Consumers that resolve a name
/// first-wins over this list reproduce legacy's precedence.
pub fn markdown_roots(inputs: &MarkdownRootInputs<'_>) -> Vec<MarkdownRoot> {
    let mut roots = managed_and_user_roots(inputs);
    if inputs.gates.project {
        for path in project_dirs_with_subdir(
            inputs.generations,
            inputs.subdir,
            inputs.cwd,
            inputs.home,
            inputs.session_root,
        ) {
            roots.push(MarkdownRoot {
                path,
                source: MarkdownSource::Project,
            });
        }
    }
    roots
}

// ---------------------------------------------------------------------------
// file identity (`markdownConfigLoader.ts:159-172`)
// ---------------------------------------------------------------------------

/// `getFileIdentity` (`markdownConfigLoader.ts:159-172`): the physical file a
/// discovered path refers to, so a file reached through two configuration
/// roots (a symlinked `~/.claude`, a hard link, a junction) is loaded once.
///
/// On Windows the identity is the volume serial number plus the file index,
/// the closest analogue of Node's `stats.dev` + `stats.ino`. Those two fields
/// are still unstable in `std::os::windows::fs::MetadataExt` on this toolchain,
/// so they are read from `GetFileInformationByHandle`. The open uses
/// `FILE_FLAG_OPEN_REPARSE_POINT`, as legacy uses `lstat`, so the identity
/// belongs to the discovered entry rather than to a link target; a directory
/// component in the path is still followed by path resolution.
///
/// Fallback, and the one deliberate divergence: when a filesystem reports no
/// usable index (both fields zero — some network/removable filesystems), legacy
/// returns `null` and disables dedupe for that file. This port falls back to a
/// canonicalized-path identity, which still dedupes two paths that resolve to
/// the same file and otherwise degrades to the path-based behaviour the walk
/// already had. A hard link on such a filesystem cannot be detected and is
/// loaded twice, exactly as legacy would.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FileIdentity(String);

pub fn file_identity(path: &Path) -> Option<FileIdentity> {
    platform_file_identity(path)
}

/// Legacy's fail-open rule (`markdownConfigLoader.ts:391-407`): a file whose
/// identity cannot be computed is loaded; an already-seen identity is dropped.
/// The first root in `markdown_roots` order therefore wins.
pub fn first_sighting(path: &Path, seen: &mut HashSet<FileIdentity>) -> bool {
    match file_identity(path) {
        Some(identity) => seen.insert(identity),
        None => true,
    }
}

/// `std::os::windows::fs::MetadataExt::{volume_serial_number, file_index}` are
/// still behind the unstable `windows_by_handle` feature on this toolchain
/// (rustc 1.98.1), so the same two fields are read through the underlying
/// `GetFileInformationByHandle` call. `output_styles.rs:432-473` already uses
/// this exact shape for the same lstat-identity need; the open flags are
/// metadata-only with `FILE_FLAG_OPEN_REPARSE_POINT` so a symlink reports its
/// own identity, matching Node's `lstat`.
#[cfg(windows)]
fn platform_file_identity(path: &Path) -> Option<FileIdentity> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};

    #[repr(C)]
    #[derive(Default)]
    struct FileInformation {
        attributes: u32,
        creation_time: [u32; 2],
        access_time: [u32; 2],
        write_time: [u32; 2],
        volume_serial: u32,
        size_high: u32,
        size_low: u32,
        links: u32,
        index_high: u32,
        index_low: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandle(
            handle: *mut std::ffi::c_void,
            info: *mut FileInformation,
        ) -> i32;
    }

    // `FILE_FLAG_OPEN_REPARSE_POINT` (0x0020_0000) without following the link,
    // `share_mode(7)` = read | write | delete.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .access_mode(0)
        .share_mode(7)
        .custom_flags(0x0020_0000)
        .open(path)
        .ok()?;
    let mut info = FileInformation::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return None;
    }
    let volume = u64::from(info.volume_serial);
    let index = (u64::from(info.index_high) << 32) | u64::from(info.index_low);
    if volume == 0 && index == 0 {
        return canonical_path_identity(path);
    }
    Some(FileIdentity(format!("{volume}:{index}")))
}

fn canonical_path_identity(path: &Path) -> Option<FileIdentity> {
    let canonical = std::fs::canonicalize(path).ok()?;
    Some(FileIdentity(format!("path:{}", comparison_key(&canonical))))
}

// ---------------------------------------------------------------------------
// the files behind the roots (`loadMarkdownFiles`, `markdownConfigLoader.ts:546-609`)
// ---------------------------------------------------------------------------

/// Every Markdown file under `directory`, following directory symlinks the way
/// legacy's `ripgrep --follow` / `findMarkdownFilesNative` does, and deduping
/// by [`file_identity`] across the whole call. Directories are cycled through
/// their canonical path and depth-capped; read errors are skipped individually,
/// as legacy logs and continues.
fn collect_markdown_files(
    directory: &Path,
    boundary: &Path,
    depth: usize,
    visited_dirs: &mut HashSet<String>,
    seen_files: &mut HashSet<FileIdentity>,
    files: &mut Vec<PathBuf>,
) {
    /// Legacy's walk is uncapped (`findMarkdownFilesNative`); a cap this high
    /// only stops a pathological symlink tree that path canonicalization did
    /// not already cycle out.
    const MAX_DEPTH: usize = 32;
    const MAX_FILES: usize = 10_000;
    if depth > MAX_DEPTH || files.len() >= MAX_FILES {
        return;
    }
    // `metadata` follows symlinks, matching ripgrep's `--follow`.
    let Ok(metadata) = std::fs::metadata(directory) else {
        return;
    };
    if !metadata.is_dir() {
        return;
    }
    let key = std::fs::canonicalize(directory)
        .map(|path| comparison_key(&path))
        .unwrap_or_else(|_| comparison_key(directory));
    if !std::fs::canonicalize(directory).is_ok_and(|canonical| canonical.starts_with(boundary)) {
        return;
    }
    if !visited_dirs.insert(key) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        if metadata.is_dir() {
            collect_markdown_files(&path, boundary, depth + 1, visited_dirs, seen_files, files);
            continue;
        }
        if !metadata.is_file() || path.extension().and_then(|ext| ext.to_str()) != Some("md") {
            continue;
        }
        if !std::fs::canonicalize(&path).is_ok_and(|canonical| canonical.starts_with(boundary)) {
            continue;
        }
        if first_sighting(&path, seen_files) {
            files.push(path);
        }
    }
}

/// `getClaudeConfigFiles` (`fileSuggestions.ts:445-455`): the Markdown files
/// behind every [`CLAUDE_CONFIG_DIRECTORIES`] subdirectory, in the same order
/// `Promise.all` flattens the per-subdir lists. The consumer is the `@`-file
/// completion list; `file_suggestions::candidates_with_config_files` merges the
/// result into its candidates.
pub fn config_markdown_files(inputs: &MarkdownRootInputs<'_>) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut seen_files = HashSet::new();
    let mut visited_dirs = HashSet::new();
    for subdir in CLAUDE_CONFIG_DIRECTORIES {
        let mut subdir_inputs = *inputs;
        subdir_inputs.subdir = subdir;
        for root in markdown_roots(&subdir_inputs) {
            let Ok(boundary) = root.path.canonicalize() else {
                continue;
            };
            collect_markdown_files(
                &root.path,
                &boundary,
                0,
                &mut visited_dirs,
                &mut seen_files,
                &mut files,
            );
        }
    }
    files
}

/// `homedir()` as legacy resolves it: `USERPROFILE` while non-empty, then the
/// known folder (`src/utils/envUtils.ts:10`; the same order
/// `config::home_dir` implements in `rust/config.rs:25-40`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
}

/// `findGitRoot` (`src/utils/git.ts:27-109`): the nearest directory at or above
/// `start` holding a `.git` entry, which is a directory in a normal checkout and
/// a file inside a worktree or submodule.
pub fn find_git_root(start: &Path) -> Option<PathBuf> {
    let start = absolute(start);
    let mut current: Option<&Path> = Some(start.as_path());
    while let Some(directory) = current {
        if directory.join(".git").exists() {
            return Some(directory.to_path_buf());
        }
        current = directory.parent();
    }
    None
}

/// `findCanonicalGitRoot` (`src/utils/git.ts:123-210`): for a linked worktree,
/// follow `.git` → `gitdir:` → `commondir` to the main repository's working
/// directory. Submodules (no `commondir`) and standalone clones fall through
/// unchanged. The implementation lives in [`crate::git_state`]; this wrapper
/// only strips the Windows verbatim prefix so the fallback and the boundary
/// comparisons use the same plain spelling as the ancestor walk
/// (`std::fs::canonicalize` returns `\\?\C:\...`).
pub fn canonical_git_root(start: &Path) -> Option<PathBuf> {
    crate::git_state::find_canonical_git_root(start).map(plain_path)
}

/// Strip the Windows verbatim prefix from a canonicalized path.
///
/// `std::fs::canonicalize` returns `\\?\C:\...`; the ancestor walk, the git
/// root and every owner construct `C:\...`, and a mixed comparison would make
/// the worktree fallback append the same directory under two spellings. UNC
/// verbatim paths (`\\?\UNC\server\share`) become the ordinary
/// `\\server\share` form. A non-UTF-8 path passes through unchanged.
fn plain_path(path: PathBuf) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path;
    };
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    match text.strip_prefix(r"\\?\") {
        Some(rest) => PathBuf::from(rest),
        None => path,
    }
}

/// `path.resolve()` — absolute and lexically normalised, without following
/// symlinks.
fn absolute(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The key legacy's `normalizePathForComparison` produces:
/// `normalizePathForComparison` (`src/utils/file.ts`) compares case-insensitively
/// on Windows and separator-insensitively. Used for the home and git-root
/// boundaries, never to order output.
fn comparison_key(path: &Path) -> String {
    let text = path.to_string_lossy().replace('/', "\\");
    if cfg!(windows) {
        text.to_lowercase()
    } else {
        text
    }
}

fn paths_agree(left: &Path, right: &Path) -> bool {
    comparison_key(left) == comparison_key(right)
}

pub(crate) struct DirectoryBoundary<'a> {
    path: &'a Path,
    canonical: Option<PathBuf>,
}

impl<'a> DirectoryBoundary<'a> {
    pub(crate) fn new(path: &'a Path) -> Self {
        Self {
            path,
            canonical: std::fs::canonicalize(path).ok(),
        }
    }

    pub(crate) fn matches(&self, directory: &Path) -> bool {
        paths_agree(self.path, directory)
            || self.canonical.as_ref().is_some_and(|boundary| {
                std::fs::canonicalize(directory).is_ok_and(|actual| paths_agree(boundary, &actual))
            })
    }
}

/// `normalized.startsWith(nParent + sep)` — a real descendant, not a sibling
/// whose name merely shares a prefix.
fn is_inside(path: &Path, ancestor: &Path) -> bool {
    let path = comparison_key(path);
    let ancestor = comparison_key(ancestor);
    path.strip_prefix(&ancestor)
        .is_some_and(|rest| rest.starts_with('\\'))
}






























































 
