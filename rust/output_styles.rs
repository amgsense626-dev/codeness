//! Output-style selection. The caller supplies effective settings and active
//! plugin paths; this loader never changes either store.
use std::{
    collections::HashSet,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use serde_json::Value;
use walkdir::WalkDir;

/// Output styles are short prompt fragments. A user/project/plugin tree must
/// not be able to inject an unbounded file into the system prompt.
const MAX_OUTPUT_STYLE_BYTES: u64 = 1024 * 1024;
const MAX_PLUGIN_MANIFEST_BYTES: u64 = 4 * 1024 * 1024;
const MAX_OUTPUT_STYLE_FILES: usize = 10_000;

use crate::config::{SettingSource, SettingsPaths};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputStyle {
    pub name: String,
    pub prompt: String,
    pub keep_coding_instructions: bool,
}

struct LoadedStyle {
    style: OutputStyle,
    forced_plugin: bool,
}

pub fn load(
    selected: &str,
    paths: &SettingsPaths,
    enabled: &[SettingSource],
    plugin_dirs: &[PathBuf],
) -> Result<Option<OutputStyle>> {
    load_with_home(
        selected,
        paths,
        enabled,
        plugin_dirs,
        crate::config::home_dir().as_deref(),
    )
}

/// Injectable home boundary so fixtures never depend on the operator's home.
pub fn load_with_home(
    selected: &str,
    paths: &SettingsPaths,
    enabled: &[SettingSource],
    plugin_dirs: &[PathBuf],
    home: Option<&Path>,
) -> Result<Option<OutputStyle>> {
    let mut styles = collect_styles(paths, enabled, plugin_dirs, home)?;
    if let Some(style) = styles
        .iter_mut()
        .filter_map(|(_, entry)| entry.as_mut())
        .find(|entry| entry.forced_plugin)
    {
        return Ok(Some(style.style.clone()));
    }
    let name = if selected.is_empty() {
        "default"
    } else {
        selected
    };
    Ok(styles
        .into_iter()
        .find(|(key, _)| key == name)
        .and_then(|(_, style)| style.map(|entry| entry.style)))
}

/// The shared collection behind [`load_with_home`] and [`available_names`]:
/// built-ins first, then plugin styles, then managed/user/project in legacy's
/// assignment order. Insertion order is the object-key order `getAllOutputStyles`
/// exposes, and assigning an existing name keeps its original position, which is
/// also what a JavaScript object does.
fn collect_styles(
    paths: &SettingsPaths,
    enabled: &[SettingSource],
    plugin_dirs: &[PathBuf],
    home: Option<&Path>,
) -> Result<Vec<(String, Option<LoadedStyle>)>> {
    let mut styles = vec![("default".to_owned(), None)];
    for name in ["Explanatory", "Learning"] {
        let style = builtin(name, unicode_supported(&|name| std::env::var(name).ok()))?
            .context("built-in output style is missing")?;
        assign(
            &mut styles,
            LoadedStyle {
                style,
                forced_plugin: false,
            },
        );
    }
    for style in plugin_styles(plugin_dirs) {
        assign(&mut styles, style);
    }

    // Identity priority is managed > user > project, before name precedence.
    // User read-through is a migration extension: legacy first, native last.
    let mut seen = HashSet::new();
    let managed = read_directory(
        &paths.managed_dir.join(".claude/output-styles"),
        None,
        &mut seen,
    );
    let mut user = Vec::new();
    if enabled.contains(&SettingSource::User) {
        for root in [&paths.legacy_home, &paths.codeness_home] {
            user.extend(read_directory(&root.join("output-styles"), None, &mut seen));
        }
    }
    let mut project = Vec::new();
    if enabled.contains(&SettingSource::Project) {
        for directory in project_directories(&paths.cwd, home) {
            project.extend(read_directory(&directory, None, &mut seen));
        }
    }
    // The source's comment is stale: the actual groups end with managed.
    // Project directories arrive near-first, so a later ancestor wins a name.
    for style in user.into_iter().chain(project).chain(managed) {
        assign(&mut styles, style);
    }
    Ok(styles)
}

/// `Object.keys(getAllOutputStyles(...))` (`src/cli/print.ts:4468`): every
/// selectable style name in legacy's insertion order, including `default`.
pub fn available_names(
    paths: &SettingsPaths,
    enabled: &[SettingSource],
    plugin_dirs: &[PathBuf],
    home: Option<&Path>,
) -> Result<Vec<String>> {
    Ok(collect_styles(paths, enabled, plugin_dirs, home)?
        .into_iter()
        .map(|(name, _)| name)
        .collect())
}

/// `hasCustomOutputStyle` (`outputStyles.ts:213-216`): an explicit settings
/// value that is not the default name. `None` (no setting) is not custom; any
/// other string — including one this loader cannot find — is.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn has_custom_output_style(selected: Option<&str>) -> bool {
    selected.is_some_and(|name| name != "default")
}

fn assign(styles: &mut Vec<(String, Option<LoadedStyle>)>, style: LoadedStyle) {
    if let Some((_, entry)) = styles
        .iter_mut()
        .find(|(name, _)| name == &style.style.name)
    {
        *entry = Some(style);
    } else {
        styles.push((style.style.name.clone(), Some(style)));
    }
}

fn builtin(name: &str, unicode: bool) -> Result<Option<OutputStyle>> {
    let assets: Value = serde_json::from_str(include_str!("prompts/output_styles.json"))?;
    let entry = &assets[if unicode { "main" } else { "fallback" }][name];
    if entry.is_null() {
        return Ok(None);
    }
    Ok(Some(OutputStyle {
        name: entry["name"]
            .as_str()
            .context("invalid built-in style name")?
            .to_owned(),
        prompt: entry["prompt"]
            .as_str()
            .context("invalid built-in style prompt")?
            .to_owned(),
        keep_coding_instructions: entry["keepCodingInstructions"].as_bool().unwrap_or(false),
    }))
}

fn unicode_supported(env: &impl Fn(&str) -> Option<String>) -> bool {
    let term = env("TERM");
    ["WT_SESSION", "TERMINUS_SUBLIME"]
        .iter()
        .any(|name| env(name).is_some_and(|value| !value.is_empty()))
        || env("ConEmuTask").as_deref() == Some("{cmd::Cmder}")
        || matches!(
            env("TERM_PROGRAM").as_deref(),
            Some("Terminus-Sublime" | "vscode")
        )
        || matches!(
            term.as_deref(),
            Some("xterm-256color" | "alacritty" | "rxvt-unicode" | "rxvt-unicode-256color")
        )
        || env("TERMINAL_EMULATOR").as_deref() == Some("JetBrains-JediTerm")
}

fn same_path(left: &Path, right: &Path) -> bool {
    let key = |path: &Path| {
        path.to_string_lossy()
            .trim_start_matches(r"\\?\")
            .replace('/', "\\")
            .to_lowercase()
    };
    key(left) == key(right)
}

/// Project config directories that may carry an `output-styles/` tree.
///
/// `.codeness` is this product's own home and must win the same way it does for
/// project skills, commands and settings (`skills::PROJECT_CONFIG_DIRS`). The
/// legacy `.claude` generation stays readable, and its entries are assigned
/// first so a `.codeness` style of the same name replaces it.
const PROJECT_STYLE_CONFIG_DIRS: [&str; 2] = [".claude", ".codeness"];

fn project_directories(cwd: &Path, home: Option<&Path>) -> Vec<PathBuf> {
    let git_root = crate::tools::find_git_root(cwd);
    let mut directories = Vec::new();
    for current in cwd.ancestors() {
        if home.is_some_and(|home| same_path(current, home)) {
            break;
        }
        for config_dir in PROJECT_STYLE_CONFIG_DIRS {
            let directory = current.join(config_dir).join("output-styles");
            if directory.is_dir() {
                directories.push(directory);
            }
        }
        if git_root
            .as_ref()
            .is_some_and(|root| same_path(current, root))
        {
            break;
        }
    }
    if let Some(root) = git_root {
        let canonical = canonical_git_root(&root);
        if !same_path(&canonical, &root) {
            for config_dir in PROJECT_STYLE_CONFIG_DIRS {
                if root.join(config_dir).join("output-styles").is_dir() {
                    continue;
                }
                let fallback = canonical.join(config_dir).join("output-styles");
                if !directories.contains(&fallback) {
                    directories.push(fallback);
                }
            }
        }
    }
    directories
}

fn canonical_git_root(root: &Path) -> PathBuf {
    // Callers pass a directory returned by `find_git_root`, so the delegate's
    // additional ancestor walk finds the same root. Keep the old contract for
    // an arbitrary input: no `.git` here means the input is its own fallback.
    if !root.join(".git").exists() {
        return root.to_path_buf();
    }
    // `git_state` owns the worktree `.git` → `gitdir:` → `commondir` walk and
    // its attacker-controlled-pointer validation; this function only supplies
    // the legacy `PathBuf` (not `Option`) fallback shape.
    crate::git_state::find_canonical_git_root(root).unwrap_or_else(|| root.to_path_buf())
}

fn read_directory(
    directory: &Path,
    plugin: Option<&str>,
    seen: &mut HashSet<(u64, u64)>,
) -> Vec<LoadedStyle> {
    let Ok(boundary) = directory.canonicalize() else {
        return Vec::new();
    };
    let mut files = WalkDir::new(directory)
        .follow_links(plugin.is_none())
        .max_depth(16)
        .sort_by_file_name()
        .into_iter()
        .filter_map(std::result::Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| entry.into_path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    if plugin.is_some() {
                        name.to_lowercase().ends_with(".md")
                    } else {
                        name.ends_with(".md")
                    }
                })
        })
        .collect::<Vec<_>>();
    files.sort();
    files.truncate(MAX_OUTPUT_STYLE_FILES);
    files
        .into_iter()
        .filter_map(|path| {
            let canonical = path.canonicalize().ok()?;
            if !canonical.starts_with(&boundary) {
                return None;
            }
            if let Some(identity) = file_identity(&path)
                && !seen.insert(identity)
            {
                return None;
            }
            read_style(&canonical, plugin)
        })
        .collect()
}

fn read_style(path: &Path, plugin: Option<&str>) -> Option<LoadedStyle> {
    let raw = String::from_utf8(read_file_with_limit(path, MAX_OUTPUT_STYLE_BYTES).ok()?).ok()?;
    // The shared memory parser strips BOMs, while output-style source does not
    // recognize frontmatter preceded by a BOM.
    let (fields, body) = if raw.starts_with('\u{feff}') {
        (Default::default(), raw)
    } else {
        crate::agents::parse_memory_frontmatter(&raw)
    };
    let filename = path.file_name()?.to_str()?;
    let filename = filename.strip_suffix(".md").unwrap_or(filename);
    let name = fields
        .get("name")
        .and_then(|value| string_scalar(value))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| filename.to_owned());
    let name = plugin.map_or_else(|| name.clone(), |plugin| format!("{plugin}:{name}"));
    Some(LoadedStyle {
        style: OutputStyle {
            name,
            prompt: body
                .trim_matches(|character: char| {
                    character.is_whitespace() || character == '\u{feff}'
                })
                .to_owned(),
            // Actual plugin loader ignores this flag even if frontmatter sets it.
            keep_coding_instructions: plugin.is_none()
                && fields
                    .get("keep-coding-instructions")
                    .is_some_and(|raw| true_flag(raw)),
        },
        forced_plugin: plugin.is_some()
            && fields
                .get("force-for-plugin")
                .is_some_and(|raw| true_flag(raw)),
    })
}

/// Read one file through a single opened handle. The handle metadata catches
/// ordinary oversize files, while `take(limit + 1)` also detects growth after
/// that check without allocating an unbounded replacement.
fn read_file_with_limit(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let file = fs::File::open(path)?;
    let metadata = file.metadata()?;
    if metadata.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} exceeds the {limit}-byte size limit", path.display()),
        ));
    }
    read_bytes_with_limit(file, limit)
}

fn read_bytes_with_limit(mut reader: impl Read, limit: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(usize::try_from(limit.min(1024 * 1024)).unwrap_or(0));
    reader
        .by_ref()
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("document grew beyond the {limit}-byte size limit while being read"),
        ));
    }
    Ok(bytes)
}

fn read_plugin_manifest(path: &Path) -> Value {
    crate::config_transaction::read_bounded_document(
        path,
        MAX_PLUGIN_MANIFEST_BYTES,
        "plugin manifest",
    )
    .ok()
    .flatten()
    .and_then(|bytes| String::from_utf8(bytes).ok())
    .and_then(|text| serde_json::from_str::<Value>(&text).ok())
    .unwrap_or(Value::Null)
}

fn string_scalar(raw: &str) -> Option<String> {
    let raw = scalar_without_comment(raw.trim());
    if raw.starts_with('"') {
        return serde_json::from_str::<String>(raw).ok();
    }
    if let Some(value) = raw
        .strip_prefix('\'')
        .and_then(|value| value.strip_suffix('\''))
    {
        return Some(value.replace("''", "'"));
    }
    // Existing parser is flat, not a full YAML interpreter. Block/collection/
    // anchor/tag names cannot be faithfully represented by this shared helper.
    if raw.is_empty()
        || matches!(raw, "null" | "Null" | "NULL" | "~")
        || raw.starts_with(['[', '{', '&', '*', '!', '|', '>'])
    {
        return None;
    }
    Some(raw.to_owned())
}

fn true_flag(raw: &str) -> bool {
    let raw = scalar_without_comment(raw.trim());
    if raw.starts_with(['"', '\'']) {
        return string_scalar(raw).as_deref() == Some("true");
    }
    matches!(raw, "true" | "True" | "TRUE")
}

fn scalar_without_comment(raw: &str) -> &str {
    let mut quote = None;
    let mut escaped = false;
    let mut whitespace = true;
    for (index, character) in raw.char_indices() {
        if escaped {
            escaped = false;
        } else if quote == Some('"') && character == '\\' {
            escaped = true;
        } else if quote == Some(character) {
            quote = None;
        } else if quote.is_none() && matches!(character, '"' | '\'') {
            quote = Some(character);
        } else if quote.is_none() && character == '#' && whitespace {
            return raw[..index].trim_end();
        }
        whitespace = character.is_whitespace();
    }
    raw
}

fn plugin_styles(directories: &[PathBuf]) -> Vec<LoadedStyle> {
    let mut styles = Vec::new();
    let mut seen_plugins = HashSet::new();
    for directory in directories {
        for candidate in crate::plugins::plugin_candidates(directory) {
            let Ok(plugin) = crate::plugins::load(&candidate) else {
                continue;
            };
            let Ok(root) = plugin.root.canonicalize() else {
                continue;
            };
            if !seen_plugins.insert(root.clone()) {
                continue;
            }
            let manifest = read_plugin_manifest(&plugin.manifest);
            let paths = match manifest.get("outputStyles") {
                None | Some(Value::Null) | Some(Value::Bool(false)) => {
                    vec![root.join("output-styles")]
                }
                Some(Value::String(value)) if value.is_empty() => vec![root.join("output-styles")],
                Some(Value::String(value)) => safe_component(&root, value).into_iter().collect(),
                Some(Value::Array(values)) => values
                    .iter()
                    .filter_map(Value::as_str)
                    .filter_map(|value| safe_component(&root, value))
                    .collect(),
                _ => Vec::new(),
            };
            let mut loaded_paths = HashSet::new();
            for path in paths {
                let files = if path.is_dir() {
                    WalkDir::new(&path)
                        .sort_by_file_name()
                        .into_iter()
                        .filter_map(std::result::Result::ok)
                        .filter(|entry| entry.file_type().is_file())
                        .map(|entry| entry.into_path())
                        .filter(|path| {
                            path.file_name()
                                .and_then(|name| name.to_str())
                                .is_some_and(|name| name.to_lowercase().ends_with(".md"))
                        })
                        .collect::<Vec<_>>()
                } else if path.to_string_lossy().ends_with(".md") {
                    vec![path]
                } else {
                    Vec::new()
                };
                for file in files {
                    let Ok(canonical) = file.canonicalize() else {
                        continue;
                    };
                    if !canonical.starts_with(&root) || !loaded_paths.insert(canonical) {
                        continue;
                    }
                    if let Some(style) = read_style(&file, Some(&plugin.name)) {
                        styles.push(style);
                    }
                }
            }
        }
    }
    styles
}

fn safe_component(root: &Path, relative: &str) -> Option<PathBuf> {
    if relative.is_empty()
        || Path::new(relative).is_absolute()
        || relative.contains("://")
        || relative.split(['/', '\\']).any(|part| part == "..")
    {
        return None;
    }
    let canonical = root.join(relative).canonicalize().ok()?;
    canonical.starts_with(root).then_some(canonical)
}

#[cfg(windows)]
fn file_identity(path: &Path) -> Option<(u64, u64)> {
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
    // Metadata-only access; OPEN_REPARSE_POINT matches source lstat identity.
    let file = fs::OpenOptions::new()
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
    let identity = (
        u64::from(info.volume_serial),
        (u64::from(info.index_high) << 32) | u64::from(info.index_low),
    );
    (identity != (0, 0)).then_some(identity)
}

#[cfg(test)]
mod builtin_style_tests {
    use std::collections::BTreeSet;
    use std::io::Cursor;
    use std::io::Write;

    use super::{builtin, read_bytes_with_limit, read_plugin_manifest, read_style};

    #[test]
    fn builtin_style_asset_has_stable_variants_and_required_fields() {
        let assets: serde_json::Value =
            serde_json::from_str(include_str!("prompts/output_styles.json"))
                .expect("built-in output styles should be valid JSON");
        let variants = assets
            .as_object()
            .expect("output styles should have platform variants");
        assert_eq!(
            variants.keys().map(String::as_str).collect::<BTreeSet<_>>(),
            BTreeSet::from(["fallback", "main"]),
        );

        let expected_fields = BTreeSet::from([
            "description",
            "keepCodingInstructions",
            "name",
            "prompt",
            "source",
        ]);
        for variant in ["main", "fallback"] {
            let styles = assets[variant]
                .as_object()
                .expect("variant should be an object");
            assert_eq!(
                styles.keys().map(String::as_str).collect::<BTreeSet<_>>(),
                BTreeSet::from(["default", "Explanatory", "Learning"]),
            );
            assert!(styles["default"].is_null());

            for name in ["Explanatory", "Learning"] {
                let entry = styles[name]
                    .as_object()
                    .expect("active built-in style should be an object");
                assert_eq!(
                    entry.keys().map(String::as_str).collect::<BTreeSet<_>>(),
                    expected_fields,
                );
                assert_eq!(entry["name"].as_str(), Some(name));
                assert_eq!(entry["source"].as_str(), Some("built-in"));
                assert!(
                    entry["description"]
                        .as_str()
                        .is_some_and(|value| !value.is_empty())
                );
                assert!(entry["keepCodingInstructions"].is_boolean());
                assert!(
                    entry["prompt"]
                        .as_str()
                        .is_some_and(|value| !value.is_empty())
                );
            }
        }
    }

    #[test]
    fn builtin_loader_returns_only_named_active_styles() {
        for unicode in [false, true] {
            assert!(
                builtin("default", unicode)
                    .expect("built-in asset should parse")
                    .is_none()
            );

            for name in ["Explanatory", "Learning"] {
                let style = builtin(name, unicode)
                    .expect("built-in asset should parse")
                    .expect("named style should be available");
                assert_eq!(style.name, name);
                assert!(!style.prompt.is_empty());
                assert!(style.keep_coding_instructions);
            }
        }
        assert!(
            builtin("unknown", true)
                .expect("built-in asset should parse")
                .is_none()
        );
    }

    #[test]
    fn output_style_section_is_absent_until_a_style_is_selected() {
        use crate::system_prompt::output_style_section;

        assert_eq!(output_style_section(None), None);

        let style = super::OutputStyle {
            name: "Example".to_owned(),
            prompt: "Use concise explanations.".to_owned(),
            keep_coding_instructions: false,
        };
        assert_eq!(
            output_style_section(Some(&style)).as_deref(),
            Some("# Output Style: Example\nUse concise explanations."),
        );
    }

    #[test]
    fn bounded_style_reader_accepts_exact_limit_and_rejects_growth_by_one_byte() {
        let exact = read_bytes_with_limit(Cursor::new(b"abcd"), 4)
            .expect("content exactly at the cap should be accepted");
        assert_eq!(exact, b"abcd");

        let error = read_bytes_with_limit(Cursor::new(b"abcde"), 4)
            .expect_err("one byte over the cap should be rejected");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn style_file_reader_uses_the_handle_limit_and_preserves_valid_style() {
        let directory = tempfile::tempdir().expect("create style fixture");
        let valid = directory.path().join("example.md");
        std::fs::write(&valid, "# Example style\nUse short answers.\n").expect("write valid style");
        let loaded = read_style(&valid, None).expect("read valid style");
        assert_eq!(loaded.style.name, "example");
        assert_eq!(loaded.style.prompt, "# Example style\nUse short answers.");

        let oversized = directory.path().join("oversized.md");
        let mut file = std::fs::File::create(&oversized).expect("create sparse style");
        file.write_all(b"x").expect("initialize sparse style");
        file.set_len(super::MAX_OUTPUT_STYLE_BYTES + 1)
            .expect("grow sparse style");
        assert!(read_style(&oversized, None).is_none());
    }

    #[test]
    fn plugin_manifest_reader_falls_back_for_oversized_manifest() {
        let directory = tempfile::tempdir().expect("create manifest fixture");
        let manifest = directory.path().join("plugin.json");
        std::fs::write(&manifest, r#"{"outputStyles":["styles"]}"#).expect("write valid manifest");
        assert_eq!(
            read_plugin_manifest(&manifest).get("outputStyles").unwrap(),
            &serde_json::json!(["styles"])
        );

        let mut file = std::fs::File::create(&manifest).expect("create sparse manifest");
        file.write_all(b"{").expect("initialize sparse manifest");
        file.set_len(super::MAX_PLUGIN_MANIFEST_BYTES + 1)
            .expect("grow sparse manifest");
        assert!(read_plugin_manifest(&manifest).is_null());
    }
}
