//! Plugin discovery, marketplace resolution, installation state and activation.
//!
//! Three layers, mirroring the legacy TypeScript modules:
//!
//! * **Discovery** (`load` / `discover`) reads `.claude-plugin/plugin.json`
//!   manifests into immutable descriptors.
//! * **Marketplace** (`load_marketplace_manifest`, `available_plugins`)
//!   resolves `known_marketplaces.json` plus the cached `marketplace.json`
//!   documents into a list of installable plugins.
//! * **Installation state** (`installed_plugins.json` V2 and the
//!   `enabledPlugins` map in `config.json`) records what is on disk and what is
//!   active, matching `src/utils/plugins/installedPluginsManager.ts` and
//!   `active_plugin_dirs`.
//!
//! Activation of a plugin's components (markdown commands, skills, stdio /
//! HTTP / SSE MCP servers, command and HTTP hooks) is validated and loaded
//! here. Components that need a runner this CLI does not have (LSP servers,
//! prompt/agent hooks) fail explicitly instead of being silently skipped.
use crate::fs_atomic::WriteOptions;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs,
    io::Read,
    path::{Path, PathBuf},
    time::Duration,
};

pub const BUILTIN_MARKETPLACE_NAME: &str = "builtin";
/// Schema version written to `installed_plugins.json`, matching the legacy V2
/// file format.
pub const INSTALLED_PLUGINS_SCHEMA_VERSION: u32 = 2;

/// Upper bound for a plugin or marketplace manifest. Manifests are small
/// metadata documents; accepting an unbounded read lets a malformed local or
/// downloaded tree exhaust memory before validation ever sees it.
const MAX_PLUGIN_MANIFEST_BYTES: u64 = 4 * 1024 * 1024;
/// Upper bound for a hooks JSON document referenced by a plugin.
const MAX_PLUGIN_HOOKS_BYTES: u64 = 4 * 1024 * 1024;
/// Plugin configuration documents share the public-config cap used by the
/// settings loader.
const MAX_PLUGIN_CONFIG_BYTES: u64 = crate::config_transaction::MAX_PUBLIC_CONFIG_BYTES;

/// Read a plugin-owned configuration document through its opened file handle.
fn read_plugin_config_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    crate::config_transaction::read_bounded_document(
        path,
        MAX_PLUGIN_CONFIG_BYTES,
        "plugin configuration",
    )
}

fn write_plugin_config_json(path: &Path, value: &Value) -> Result<()> {
    let text = serde_json::to_string_pretty(value)?;
    if text.len() as u64 > MAX_PLUGIN_CONFIG_BYTES {
        bail!(
            "plugin configuration {} exceeds {} MiB",
            path.display(),
            MAX_PLUGIN_CONFIG_BYTES / (1024 * 1024)
        );
    }
    write_atomic(path, &text)
}
// ---------------------------------------------------------------------------
// plugin manifests and discovery
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ComponentAvailability {
    Available,
    Unavailable(String),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginComponent {
    pub kind: String,
    pub source: String,
    pub availability: ComponentAvailability,
    pub activation: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginDependency {
    pub name: String,
    pub version: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginDescriptor {
    pub name: String,
    pub version: Option<String>,
    pub description: Option<String>,
    pub root: PathBuf,
    pub manifest: PathBuf,
    /// The manifest's `permissions` key, echoed for `plugin validate` output
    /// only. NOT a legacy manifest field (no `PluginManifestSchema` sub-schema
    /// declares it — see [`parse_permissions`] for the audit) and it gates
    /// nothing here or in legacy; it is stripped by the legacy schema.
    pub permissions: Vec<String>,
    pub dependencies: Vec<PluginDependency>,
    pub components: Vec<PluginComponent>,
    /// The parsed `author` object, matching `PluginAuthorSchema`.
    ///
    /// Only `name`/`email`/`url` survive: the schema is a plain `z.object`, so
    /// legacy's parsed value strips any other author key ([`parse_author`]).
    pub author: Option<Value>,
    /// Raw `homepage` / `repository` / `license` / `keywords`.
    pub metadata: PluginManifestMetadata,
    /// Raw `userConfig` schema, matching `PluginManifestUserConfigSchema`.
    pub user_config: Option<Value>,
    /// Allowlisted plugin settings (`plugin.settings`, `pluginLoader.ts:1761-1767`):
    /// `<root>/settings.json` wins over `manifest.settings`
    /// (`loadPluginSettings`, `pluginLoader.ts:1807-1849`) and only the `agent`
    /// key survives the allowlist (`PluginSettingsSchema`,
    /// `pluginLoader.ts:1776-1800`; `types.ts:775-781`). [`merge_plugin_settings`]
    /// is the legacy consumer of a loaded plugin list.
    pub settings: Option<Value>,
    /// Plugin id this descriptor was materialized under (`name@marketplace`).
    ///
    /// `--plugin-dir` plugins have none (legacy synthesizes `name@inline` at
    /// load time, which is deliberately *not* a real marketplace). The id is
    /// what keys the persistent data dir, the option storage, and the
    /// versioned cache, so installing from a marketplace records it.
    pub plugin_id: Option<String>,
}

/// Non-component manifest fields that `plugin validate` and the option storage
/// need verbatim (`schemas.ts:274-320`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PluginManifestMetadata {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub homepage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keywords: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginDiagnostic {
    pub path: PathBuf,
    pub message: String,
    /// Manifest field path the report is about (`ValidationError.path`).
    pub field: String,
    /// `'error'` | `'warning'`, so a caller can render both without guessing.
    pub severity: PluginDiagnosticSeverity,
    /// `PluginError.validationError` for the reports that have one — today the
    /// `lsp-config-invalid` family (`lspPluginIntegration.ts:77-104`). Legacy
    /// keeps this string *beside* the text it logs, and the two differ for a
    /// read/parse failure: the log says `Failed to read/parse …`, while the
    /// error object records `Failed to parse JSON: …`. `None` for the
    /// manifest/marketplace findings, whose legacy shape has no second string.
    pub validation_error: Option<String>,
    /// The `PluginError.type` tag for the rows legacy models as a union
    /// (`src/types/plugin.ts:73-122`). Today only the MCPB family carries one;
    /// the manifest/marketplace rows have no tag in legacy either.
    pub kind: Option<PluginDiagnosticKind>,
}

/// `PluginError.type` values reachable from the MCPB loader
/// (`mcpPluginIntegration.ts:95-123`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PluginDiagnosticKind {
    McpbDownloadFailed,
    McpbInvalidManifest,
    McpbExtractFailed,
}

/// Severity of a [`PluginDiagnostic`] as `claude plugin validate` renders them
/// in two separate blocks (`src/cli/handlers/plugins.ts:73-98`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PluginDiagnosticSeverity {
    Error,
    Warning,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DiscoveryReport {
    pub plugins: Vec<PluginDescriptor>,
    pub diagnostics: Vec<PluginDiagnostic>,
}

#[derive(Deserialize)]
struct RawManifest {
    name: String,
    version: Option<String>,
    description: Option<String>,
    dependencies: Option<Value>,
    permissions: Option<Value>,
    commands: Option<Value>,
    skills: Option<Value>,
    hooks: Option<Value>,
    agents: Option<Value>,
    #[serde(rename = "mcpServers")]
    mcp_servers: Option<Value>,
    /// `lspServers` is the manifest field
    /// (`PluginManifestLspServerSchema`, `schemas.ts:797-820`). A bare `lsp`
    /// key is *not* a legacy field: unknown top-level keys are stripped by
    /// `PluginManifestSchema`, so a probe of `{"name":"p","lsp":{...}}`
    /// parses to `{"name":"p"}` — there is deliberately no alias here.
    #[serde(rename = "lspServers")]
    lsp_servers: Option<Value>,
    #[serde(rename = "outputStyles")]
    output_styles: Option<Value>,
    channels: Option<Value>,
    author: Option<Value>,
    homepage: Option<String>,
    repository: Option<String>,
    license: Option<String>,
    keywords: Option<Vec<String>>,
    #[serde(rename = "userConfig")]
    user_config: Option<Value>,
    settings: Option<Value>,
}

/// Expand one manifest component key into its components.
///
/// Legacy accepts three shapes for `commands` — a path, an array of paths, and
/// (commands only) an object mapping names to metadata
/// (`PluginManifestCommandsSchema`, `schemas.ts:428-451`); `agents`, `skills`
/// and `outputStyles` accept a path or an array (`:462-503`, `:486-506`,
/// `:509-525`). Before this expansion every one of those keys was funnelled
/// through the single-value [`relative_component`], whose `as_str()` fallback
/// turned any array into the kind's **default directory** — so
/// `{"commands": ["./extra/a.md"]}` loaded `commands/` and never read `extra/`.
///
/// The array form is exactly legacy's path loop
/// (`pluginLoader.ts:1508-1530` for commands, `validatePluginPaths`
/// `:1265-1307` for the rest): one component per listed path, in manifest
/// order, keeping only paths that exist. A missing or non-string entry is
/// dropped — legacy records a `path-not-found` *error* and still loads the
/// plugin (`:1287-1303`), it never throws — and duplicates collapse on the
/// resolved path, the key `isDuplicatePath` uses (`fsOperations.ts:187-198`),
/// so the same file listed twice loads once.
///
/// Only the four markdown components are expanded. `hooks`, `mcpServers`,
/// `lspServers` and `channels` are activation-driven and each already resolves
/// its own raw manifest value, so splitting them into several components here
/// would be inert at best and would multiply `/reload-plugins`'s per-component
/// hook count at worst (`commands.rs::reload_plugins_refresh`).
fn relative_components(root: &Path, kind: &str, value: &Value) -> Vec<PluginComponent> {
    if !matches!(kind, "commands" | "skills" | "agents" | "outputStyles") {
        return vec![relative_component(root, kind, value)];
    }
    let Value::Array(items) = value else {
        return vec![relative_component(root, kind, value)];
    };
    let mut seen = BTreeSet::new();
    let mut components = Vec::new();
    let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    for item in items {
        let Some(source) = item.as_str() else {
            continue;
        };
        // `canonicalize` doubles as the existence check: a path legacy's
        // `pathExists` would reject cannot be resolved and is skipped.
        let Ok(resolved) = root.join(source).canonicalize() else {
            continue;
        };
        if !resolved.starts_with(&canonical_root) {
            continue;
        }
        if !seen.insert(resolved) {
            continue;
        }
        components.push(relative_component(
            root,
            kind,
            &Value::String(source.to_owned()),
        ));
    }
    components
}

fn relative_component(root: &Path, kind: &str, value: &Value) -> PluginComponent {
    let source = value
        .as_str()
        .unwrap_or(match kind {
            "commands" => "commands/",
            "skills" => "skills/",
            "agents" => "agents/",
            "hooks" => "hooks/hooks.json",
            "outputStyles" => "output-styles/",
            _ => "manifest",
        })
        .to_owned();
    let path = root.join(&source);
    let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let escaped = path
        .canonicalize()
        .is_ok_and(|resolved| !resolved.starts_with(&canonical_root));
    let availability = if matches!(kind, "lsp" | "channels") {
        ComponentAvailability::Unavailable(format!(
            "{kind} activation is owned by the integration layer"
        ))
    } else if escaped {
        ComponentAvailability::Unavailable(format!(
            "component source escapes the plugin root: {source}"
        ))
    } else if path.exists() || value.is_object() || value.is_array() {
        ComponentAvailability::Available
    } else {
        ComponentAvailability::Unavailable(format!("component source does not exist: {source}"))
    };
    PluginComponent {
        kind: kind.to_owned(),
        source,
        availability,
        activation: "explicit-integration-required".into(),
    }
}

fn parse_dependencies(value: Option<Value>) -> Result<Vec<PluginDependency>> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let values = value
        .as_array()
        .context("plugin dependencies must be an array")?;
    values
        .iter()
        .map(|entry| {
            // `DependencyRefSchema` (`schemas.ts:1367-1390`) normalizes every
            // accepted form down to a plain "name" or "name@mkt" string: the
            // trailing `@^1.2` range and the object form's `version` are both
            // silently dropped, and `{name, marketplace}` folds into
            // `name@marketplace`. Downstream (`qualifyDependency`,
            // `verifyAndDemote`) never sees a version.
            if let Some(raw) = entry.as_str() {
                let name = normalize_dependency_ref(raw)?;
                return Ok(PluginDependency {
                    name: name.clone(),
                    version: dependency_version_suffix(raw),
                });
            }
            let object = entry
                .as_object()
                .context("plugin dependency must be a string or object")?;
            let name = object
                .get("name")
                .and_then(Value::as_str)
                .context("plugin dependency name is missing")?;
            validate_dependency_name(name)?;
            let marketplace = object.get("marketplace").and_then(Value::as_str);
            if let Some(marketplace) = marketplace {
                validate_dependency_name(marketplace)?;
            }
            Ok(PluginDependency {
                name: match marketplace {
                    Some(marketplace) => format!("{name}@{marketplace}"),
                    None => name.to_owned(),
                },
                version: object
                    .get("version")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            })
        })
        .collect()
}

/// `DependencyRefSchema`'s `DEP_REF_REGEX` (`schemas.ts:1348`): a name, an
/// optional `@marketplace`, and an optional trailing `@^range` (which the
/// transform strips). Anything else is a schema error.
fn normalize_dependency_ref(raw: &str) -> Result<String> {
    validate_dependency_ref_chars(raw)?;
    Ok(raw
        .split_once("@^")
        .map_or_else(|| raw.to_owned(), |(head, _)| head.to_owned()))
}

/// The dropped `@^range`, kept only so `plugin validate` and the JSON listing
/// can show the author what they wrote.
fn dependency_version_suffix(raw: &str) -> Option<String> {
    raw.split_once("@^").map(|(_, range)| format!("^{range}"))
}

fn validate_dependency_ref_chars(value: &str) -> Result<()> {
    if !is_dependency_ref(value) {
        bail!("Dependency must be a plugin name, optionally qualified with @marketplace: {value}");
    }
    Ok(())
}

/// `DEP_REF_REGEX` (`schemas.ts:1348`),
/// `/^[a-z0-9][-a-z0-9._]*(@[a-z0-9][-a-z0-9._]*)?(@\^[^@]*)?$/i`, written as a
/// matcher instead of a compiled regex so the module stays regex-free.
fn is_dependency_ref(value: &str) -> bool {
    fn name_part(s: &str) -> bool {
        let mut chars = s.chars();
        matches!(chars.next(), Some(c) if c.is_ascii_alphanumeric())
            && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'))
    }
    fn version_range(s: &str) -> bool {
        // `[^@]*` after the caret — the caret is required, the rest may be empty
        // (`plugin@mkt@^` is accepted and normalizes to `plugin@mkt`).
        s.starts_with('^') && !s.contains('@')
    }
    if name_part(value) {
        return true;
    }
    let Some((head, tail)) = value.split_once('@') else {
        return false;
    };
    if !name_part(head) {
        return false;
    }
    // `name@^range`
    if version_range(tail) {
        return true;
    }
    // `name@mkt` and `name@mkt@^range`
    match tail.split_once('@') {
        Some((marketplace, range)) => name_part(marketplace) && version_range(range),
        None => name_part(tail),
    }
}

fn validate_dependency_name(name: &str) -> Result<()> {
    if !is_dependency_name(name) {
        bail!("invalid plugin reference: {name}");
    }
    Ok(())
}

/// `/^[a-z0-9][-a-z0-9._]*$/i` — first char alphanumeric, rest alphanumeric or
/// one of `- . _`. Shared by the dependency parser and the manifest validator.
fn is_dependency_name(name: &str) -> bool {
    !name.is_empty()
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'))
}

/// Parse the manifest's `permissions` array for display only.
///
/// **This value gates nothing, and in legacy it is not even a field.**
/// `PluginManifestSchema` (`schemas.ts:884-898`) is the union of eleven
/// sub-schemas (`Metadata`, `Hooks`, `Commands`, `Agents`, `Skills`, `OutputStyles`,
/// Channels,
/// `McpServer`, `LspServer`, `Settings`, `UserConfig`); none of them declares
/// `permissions`, and `PluginManifestMetadataSchema` (`schemas.ts:274-320`) ends
/// at `dependencies`. Unknown top-level keys are then *silently stripped*
/// (`schemas.ts:875-882`), so a plugin.json carrying `permissions` loses the key
/// before any legacy code can read it — there is no consumer to be found: the
/// only `permission`-ish hits under `src/utils/plugins/` are the *ignored*
/// per-agent `permissionMode` frontmatter (`loadPluginAgents.ts:153-168`), hook
/// event names (`loadPluginHooks.ts`), and `toolPermissionContext` built from a
/// **skill's** `allowed-tools` frontmatter, never from the manifest
/// (`loadPluginCommands.ts:386-391`). `claude plugin validate` goes further and
/// *rejects* the key as an unrecognized field (`validatePlugin.ts:247` applies
/// `.strict()` locally for exactly this typo-feedback reason).
///
/// So an enforcement gate here would be a restriction legacy does not have,
/// and the real legacy constraints on third-party plugin code live elsewhere:
/// the install-time trust boundary (manifest-level hooks/mcpServers allowed,
/// per-agent-file escalation dropped), the *managed* policy surfaces
/// `strictPluginOnlyCustomization`/`isRestrictedToPluginOnly`
/// (`settings/pluginOnlyPolicy.ts:19-27` — which locks user/project sources to
/// plugin-only, the opposite polarity), `settings.permissions.allow/deny/ask`,
/// and `isPluginBlockedByPolicy` (`pluginPolicy.ts:17-20`).
///
/// Because legacy strips the key, a *non-conforming* shape must not fail the
/// load either: `"permissions": "read"` used to brick an otherwise-valid plugin
/// here (`discover`'s `Err` arm turns a `load` error into a dropped plugin)
/// while legacy loaded it happily. Malformed input is therefore discarded
/// leniently — a non-array yields nothing and non-string entries are dropped.
/// (Contrast a *real* field such as `keywords`, where legacy's schema does
/// require `string[]` and a type mismatch legitimately fails: stripping is
/// about unknown keys, not about excusing bad shapes on declared fields.)
fn parse_permissions(value: Option<Value>) -> Vec<String> {
    value
        .as_ref()
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| item.as_str().map(str::to_owned))
        .collect()
}

/// One legacy schema violation, flattened to the pair legacy prints for users:
/// `error.path.join('.')` and `error.message` (`formatZodErrors`,
/// `validatePlugin.ts:73-80`; the load path at `pluginLoader.ts:1186-1206`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestIssue {
    pub path: String,
    pub message: String,
}

impl ManifestIssue {
    /// `err.path.length > 0 ? `${err.path.join('.')}: ${err.message}` : err.message`
    pub fn render(&self) -> String {
        if self.path.is_empty() {
            self.message.clone()
        } else {
            format!("{}: {}", self.path, self.message)
        }
    }
}

/// `issues.map(…).join(', ')` — the tail of legacy's invalid-manifest error.
pub fn render_manifest_issues(issues: &[ManifestIssue]) -> String {
    issues
        .iter()
        .map(ManifestIssue::render)
        .collect::<Vec<_>>()
        .join(", ")
}

/// A [`Violation`] as zod models it, before flattening to [`ManifestIssue`].
///
/// `soft` mirrors zod's `issue.continue` flag: format/min/refine failures keep
/// parsing (`continue: true`) while type, literal, key and union failures stop
/// the branch. `handleUnionResults` (`zod/v4/core/schemas.js:920-950`) uses that
/// distinction to decide whether a union reports `Invalid input` or the single
/// branch whose checks failed — which is why `mcpServers.a.command` surfaces
/// "Command cannot be empty" while `mcpServers` itself reports `Invalid input`
/// for an unknown-total failure. Matching it keeps the user-visible paths equal.
#[derive(Clone, Debug)]
struct Violation {
    path: Vec<String>,
    message: String,
    soft: bool,
}

impl Violation {
    fn hard(path: &[String], message: impl Into<String>) -> Self {
        Self {
            path: path.to_vec(),
            message: message.into(),
            soft: false,
        }
    }

    fn soft(path: &[String], message: impl Into<String>) -> Self {
        Self {
            path: path.to_vec(),
            message: message.into(),
            soft: true,
        }
    }
}

/// `HOOK_EVENTS` (`src/entrypoints/sdk/coreSchemas.ts:355-382`), the key set of
/// `HooksSchema` (`src/schemas/hooks.ts:211-213`).
const HOOK_EVENTS: [&str; 27] = [
    "PreToolUse",
    "PostToolUse",
    "PostToolUseFailure",
    "Notification",
    "UserPromptSubmit",
    "SessionStart",
    "SessionEnd",
    "Stop",
    "StopFailure",
    "SubagentStart",
    "SubagentStop",
    "PreCompact",
    "PostCompact",
    "PermissionRequest",
    "PermissionDenied",
    "Setup",
    "TeammateIdle",
    "TaskCreated",
    "TaskCompleted",
    "Elicitation",
    "ElicitationResult",
    "ConfigChange",
    "WorktreeCreate",
    "WorktreeRemove",
    "InstructionsLoaded",
    "CwdChanged",
    "FileChanged",
];

/// `PluginManifestSchema` (`schemas.ts:884-898`), hand-rolled.
///
/// Legacy parses `plugin.json` through this schema before any component is
/// read, and a failure means the plugin does not load at all
/// (`loadPluginManifest`, `pluginLoader.ts:1168-1206`). This port carries no
/// zod, so the checks below reproduce the schema branch by branch, including
/// the message zod emits and the resulting value where the schema coerces
/// (`mcpServers` `args: []`, `dependencies` normalization).
///
/// Covered: metadata (`name`, `version`, `description`, `author`, `homepage`,
/// `repository`, `license`, `keywords`, `dependencies`), `commands` (all three
/// arms plus `CommandMetadataSchema`'s source/content refine), `agents`,
/// `skills`, `outputStyles`, inline `hooks` (event enum, matchers, all four
/// hook kinds), inline `mcpServers` (all eight server kinds, including the
/// nested `oauth` block), `channels` (strict entries and their `userConfig`),
/// `settings`, and `userConfig` (identifier keys, strict options, the `default`
/// union).
///
/// Also covered, since the manifest spelling rules decide whether a plugin
/// loads at all: `RelativePath`'s `./` prefix and the `RelativeJSONPath`
/// (`.json`), `RelativeMarkdownPath` (`.md`), `McpbPath` (`.mcpb`/`.dxt`, local
/// or URL) and `RelativeCommandPath` (either) refinements
/// (`schemas.ts:159-203`), and the per-server fields of inline `lspServers`
/// records (`LspServerConfigSchema`, `:708-788`).
///
/// Residual: zod reports a union's nested issues only when every failing check
/// is a check (`continue: true`); an `invalid_type`, `invalid_key`,
/// `unrecognized_keys` or bad enum collapses the field to one `Invalid input`.
/// [`union_violations`] models that split with [`Violation::soft`], so a bad
/// inline server surfaces its exact message when it is a check failure (an
/// empty `command`, a space, an empty `extensionToLanguage`, a bad timeout) and
/// the field-level `lspServers: Invalid input` when it is a shape failure.
///
/// Unknown top-level keys are stripped, as legacy's `z.object` does — the
/// non-strict `PluginManifestSchema` note at `schemas.ts:875-882` is explicit
/// that only `userConfig` options, `channels` entries and `lspServers` configs
/// stay strict. `permissions` is therefore not validated at all.
pub fn validate_manifest_value(value: &Value) -> Vec<ManifestIssue> {
    validate_manifest_object(value)
        .into_iter()
        .map(|violation| ManifestIssue {
            path: violation.path.join("."),
            message: violation.message,
        })
        .collect()
}

fn validate_manifest_object(value: &Value) -> Vec<Violation> {
    let Some(object) = value.as_object() else {
        return vec![type_violation(&[], "object", Some(value))];
    };
    let mut issues = Vec::new();
    validate_manifest_name(object, &mut issues);
    for field in ["version", "description", "repository", "license"] {
        optional_string(object, field, &[], &mut issues);
    }
    if let Some(homepage) = object.get("homepage") {
        let path = child_path(&[], "homepage");
        match homepage.as_str() {
            None => issues.push(type_violation(&path, "string", Some(homepage))),
            Some(url) if !is_url(url) => issues.push(Violation::soft(&path, "Invalid URL")),
            Some(_) => {}
        }
    }
    if let Some(author) = object.get("author") {
        validate_author(author, &mut issues);
    }
    if let Some(keywords) = object.get("keywords") {
        validate_keywords(keywords, &mut issues);
    }
    if let Some(dependencies) = object.get("dependencies") {
        validate_dependencies(dependencies, &mut issues);
    }
    if let Some(hooks) = object.get("hooks") {
        issues.extend(validate_hooks(&["hooks".to_owned()], hooks));
    }
    if let Some(commands) = object.get("commands") {
        issues.extend(validate_commands(&["commands".to_owned()], commands));
    }
    if let Some(agents) = object.get("agents") {
        issues.extend(validate_path_or_paths(
            &["agents".to_owned()],
            agents,
            Some(".md"),
        ));
    }
    if let Some(skills) = object.get("skills") {
        issues.extend(validate_path_or_paths(&["skills".to_owned()], skills, None));
    }
    if let Some(output_styles) = object.get("outputStyles") {
        issues.extend(validate_path_or_paths(
            &["outputStyles".to_owned()],
            output_styles,
            None,
        ));
    }
    if let Some(channels) = object.get("channels") {
        issues.extend(validate_channels(&["channels".to_owned()], channels));
    }
    if let Some(mcp_servers) = object.get("mcpServers") {
        issues.extend(validate_mcp_servers(
            &["mcpServers".to_owned()],
            mcp_servers,
        ));
    }
    if let Some(lsp_servers) = object.get("lspServers") {
        issues.extend(validate_lsp_servers(
            &["lspServers".to_owned()],
            lsp_servers,
        ));
    }
    if let Some(settings) = object.get("settings") {
        let path = vec!["settings".to_owned()];
        if !settings.is_object() {
            issues.push(type_violation(&path, "record", Some(settings)));
        }
    }
    if let Some(user_config) = object.get("userConfig") {
        issues.extend(validate_user_config_record(
            &["userConfig".to_owned()],
            user_config,
            true,
        ));
    }
    issues
}

fn validate_manifest_name(object: &serde_json::Map<String, Value>, issues: &mut Vec<Violation>) {
    let path = vec!["name".to_owned()];
    let Some(value) = object.get("name") else {
        issues.push(type_violation(&path, "string", None));
        return;
    };
    let Some(name) = value.as_str() else {
        issues.push(type_violation(&path, "string", Some(value)));
        return;
    };
    // `.min(1, 'Plugin name cannot be empty')` then the kebab-case refinement.
    // Legacy rejects only spaces (`schemas.ts:276-285`) — other characters pass,
    // which is why `load` no longer applies the identifier charset here.
    if name.is_empty() {
        issues.push(Violation::soft(&path, "Plugin name cannot be empty"));
    } else if name.contains(' ') {
        issues.push(Violation::soft(
            &path,
            "Plugin name cannot contain spaces. Use kebab-case (e.g., \"my-plugin\")",
        ));
    }
}

fn validate_author(value: &Value, issues: &mut Vec<Violation>) {
    let path = vec!["author".to_owned()];
    let Some(author) = value.as_object() else {
        issues.push(type_violation(&path, "object", Some(value)));
        return;
    };
    let name_path = child_path(&path, "name");
    match author.get("name") {
        None => issues.push(type_violation(&name_path, "string", None)),
        Some(name) => match name.as_str() {
            None => issues.push(type_violation(&name_path, "string", Some(name))),
            Some("") => issues.push(Violation::soft(&name_path, "Author name cannot be empty")),
            Some(_) => {}
        },
    }
    for field in ["email", "url"] {
        optional_string(author, field, &path, issues);
    }
}

fn validate_keywords(value: &Value, issues: &mut Vec<Violation>) {
    let path = vec!["keywords".to_owned()];
    let Some(items) = value.as_array() else {
        issues.push(type_violation(&path, "array", Some(value)));
        return;
    };
    for (index, item) in items.iter().enumerate() {
        if !item.is_string() {
            issues.push(type_violation(
                &index_path(&path, index),
                "string",
                Some(item),
            ));
        }
    }
}

fn validate_dependencies(value: &Value, issues: &mut Vec<Violation>) {
    let path = vec!["dependencies".to_owned()];
    let Some(items) = value.as_array() else {
        issues.push(type_violation(&path, "array", Some(value)));
        return;
    };
    for (index, entry) in items.iter().enumerate() {
        // `DependencyRefSchema` is a union whose both arms end in `.transform()`,
        // so *every* failure — bad regex included — aborts both branches and the
        // union reports `Invalid input` at the element path
        // (`schemas.ts:1367-1395`; measured under bun for `['@bad']`, `['']`,
        // `[1]`, `[{name:'@bad'}]`).
        if !is_dependency_entry(entry) {
            issues.push(Violation::hard(&index_path(&path, index), "Invalid input"));
        }
    }
}

fn is_dependency_entry(value: &Value) -> bool {
    match value {
        Value::String(raw) => is_dependency_ref(raw),
        Value::Object(object) => {
            let Some(name) = object.get("name").and_then(Value::as_str) else {
                return false;
            };
            if !is_dependency_name(name) {
                return false;
            }
            match object.get("marketplace") {
                None => true,
                Some(Value::String(marketplace)) => is_dependency_name(marketplace),
                // `marketplace` is the only other declared field; the object is
                // `.loose()`, so unknown keys are ignored.
                Some(_) => false,
            }
        }
        _ => false,
    }
}

fn validate_hooks(path: &[String], value: &Value) -> Vec<Violation> {
    // `hooks` is a `RelativeJSONPath` (so `./x.json`), an inline `HooksSchema`
    // record, or an array of either (`schemas.ts:348-373`).
    union_violations(
        path,
        vec![
            match value.as_str() {
                Some(text) => relative_path_violations(path, text, Some(".json")),
                None => vec![type_violation(path, "string", Some(value))],
            },
            validate_hooks_record(path, value),
            match value.as_array() {
                Some(items) => items
                    .iter()
                    .enumerate()
                    .flat_map(|(index, item)| {
                        let entry = index_path(path, index);
                        union_violations(
                            &entry,
                            vec![
                                match item.as_str() {
                                    Some(text) => {
                                        relative_path_violations(&entry, text, Some(".json"))
                                    }
                                    None => {
                                        vec![type_violation(&entry, "string", Some(item))]
                                    }
                                },
                                validate_hooks_record(&entry, item),
                            ],
                        )
                    })
                    .collect(),
                None => vec![type_violation(path, "array", Some(value))],
            },
        ],
    )
}

fn validate_hooks_record(path: &[String], value: &Value) -> Vec<Violation> {
    // `HooksSchema` is `z.partialRecord(z.enum(HOOK_EVENTS), …)`: an unknown
    // event is `invalid_key` ("Invalid key in record") and a non-array value is
    // `expected array`.
    let Some(events) = value.as_object() else {
        return vec![type_violation(path, "object", Some(value))];
    };
    let mut issues = Vec::new();
    for (event, matchers) in events {
        let event_path = child_path(path, event);
        if !HOOK_EVENTS.contains(&event.as_str()) {
            issues.push(Violation::hard(&event_path, "Invalid key in record"));
            continue;
        }
        let Some(matchers) = matchers.as_array() else {
            issues.push(type_violation(&event_path, "array", Some(matchers)));
            continue;
        };
        for (index, matcher) in matchers.iter().enumerate() {
            issues.extend(validate_hook_matcher(
                &index_path(&event_path, index),
                matcher,
            ));
        }
    }
    issues
}

fn validate_hook_matcher(path: &[String], value: &Value) -> Vec<Violation> {
    let Some(matcher) = value.as_object() else {
        return vec![type_violation(path, "object", Some(value))];
    };
    let mut issues = Vec::new();
    optional_string(matcher, "matcher", path, &mut issues);
    let hooks_path = child_path(path, "hooks");
    match matcher.get("hooks") {
        None => issues.push(type_violation(&hooks_path, "array", None)),
        Some(hooks) => match hooks.as_array() {
            None => issues.push(type_violation(&hooks_path, "array", Some(hooks))),
            Some(items) => {
                for (index, hook) in items.iter().enumerate() {
                    issues.extend(validate_hook_command(&index_path(&hooks_path, index), hook));
                }
            }
        },
    }
    issues
}

fn validate_hook_command(path: &[String], value: &Value) -> Vec<Violation> {
    union_violations(
        path,
        vec![
            validate_command_hook(path, value),
            validate_prompt_hook(path, value),
            validate_http_hook(path, value),
            validate_agent_hook(path, value),
        ],
    )
}

/// A hook/MCP `type` discriminator. A different literal aborts that union branch
/// (`invalid_value`), which is what makes a bad enum collapse to `Invalid input`.
fn discriminator_mismatch(
    object: &serde_json::Map<String, Value>,
    path: &[String],
    expected: &str,
) -> Option<Violation> {
    let type_path = child_path(path, "type");
    match object.get("type").and_then(Value::as_str) {
        Some(found) if found == expected => None,
        Some(_) => Some(Violation::hard(
            &type_path,
            format!("Invalid input: expected \"{expected}\""),
        )),
        None => Some(type_violation(&type_path, "string", None)),
    }
}

fn validate_command_hook(path: &[String], value: &Value) -> Vec<Violation> {
    let Some(object) = value.as_object() else {
        return vec![type_violation(path, "object", Some(value))];
    };
    if let Some(mismatch) = discriminator_mismatch(object, path, "command") {
        return vec![mismatch];
    }
    let mut issues = Vec::new();
    required_string(object, "command", path, &mut issues);
    optional_string(object, "if", path, &mut issues);
    if let Some(shell) = object.get("shell") {
        let shell_path = child_path(path, "shell");
        match shell.as_str() {
            Some("bash" | "powershell") => {}
            Some(_) => issues.push(Violation::hard(
                &shell_path,
                "Invalid option: expected one of \"bash\"|\"powershell\"",
            )),
            None => issues.push(type_violation(&shell_path, "string", Some(shell))),
        }
    }
    optional_positive_number(object, "timeout", path, &mut issues);
    optional_string(object, "statusMessage", path, &mut issues);
    optional_boolean(object, "once", path, &mut issues);
    optional_boolean(object, "async", path, &mut issues);
    optional_boolean(object, "asyncRewake", path, &mut issues);
    issues
}

fn validate_prompt_hook(path: &[String], value: &Value) -> Vec<Violation> {
    let Some(object) = value.as_object() else {
        return vec![type_violation(path, "object", Some(value))];
    };
    if let Some(mismatch) = discriminator_mismatch(object, path, "prompt") {
        return vec![mismatch];
    }
    let mut issues = Vec::new();
    required_string(object, "prompt", path, &mut issues);
    optional_string(object, "if", path, &mut issues);
    optional_positive_number(object, "timeout", path, &mut issues);
    optional_string(object, "model", path, &mut issues);
    optional_string(object, "statusMessage", path, &mut issues);
    optional_boolean(object, "once", path, &mut issues);
    issues
}

fn validate_http_hook(path: &[String], value: &Value) -> Vec<Violation> {
    let Some(object) = value.as_object() else {
        return vec![type_violation(path, "object", Some(value))];
    };
    if let Some(mismatch) = discriminator_mismatch(object, path, "http") {
        return vec![mismatch];
    }
    let mut issues = Vec::new();
    let url_path = child_path(path, "url");
    match object.get("url") {
        None => issues.push(type_violation(&url_path, "string", None)),
        Some(url) => match url.as_str() {
            None => issues.push(type_violation(&url_path, "string", Some(url))),
            Some(url) if !is_url(url) => issues.push(Violation::soft(&url_path, "Invalid URL")),
            Some(_) => {}
        },
    }
    optional_string(object, "if", path, &mut issues);
    optional_positive_number(object, "timeout", path, &mut issues);
    record_of_strings(object, "headers", path, &mut issues);
    array_of_strings(object, "allowedEnvVars", path, &mut issues);
    optional_string(object, "statusMessage", path, &mut issues);
    optional_boolean(object, "once", path, &mut issues);
    issues
}

fn validate_agent_hook(path: &[String], value: &Value) -> Vec<Violation> {
    let Some(object) = value.as_object() else {
        return vec![type_violation(path, "object", Some(value))];
    };
    if let Some(mismatch) = discriminator_mismatch(object, path, "agent") {
        return vec![mismatch];
    }
    let mut issues = Vec::new();
    required_string(object, "prompt", path, &mut issues);
    optional_string(object, "if", path, &mut issues);
    optional_positive_number(object, "timeout", path, &mut issues);
    optional_string(object, "model", path, &mut issues);
    optional_string(object, "statusMessage", path, &mut issues);
    optional_boolean(object, "once", path, &mut issues);
    issues
}

fn validate_commands(path: &[String], value: &Value) -> Vec<Violation> {
    union_violations(
        path,
        vec![
            // `RelativeCommandPath` is itself a union (`./x.md` or `./x`), so its
            // failures are `invalid_union` — hard — and collapse the outer union.
            match value.as_str() {
                Some(text) => relative_command_path(path, text),
                None => vec![type_violation(path, "string", Some(value))],
            },
            match value.as_array() {
                Some(items) => items
                    .iter()
                    .enumerate()
                    .flat_map(|(index, item)| {
                        let entry = index_path(path, index);
                        match item.as_str() {
                            Some(text) => relative_command_path(&entry, text),
                            None => vec![type_violation(&entry, "string", Some(item))],
                        }
                    })
                    .collect(),
                None => vec![type_violation(path, "array", Some(value))],
            },
            validate_command_metadata_record(path, value),
        ],
    )
}

fn validate_command_metadata_record(path: &[String], value: &Value) -> Vec<Violation> {
    let Some(entries) = value.as_object() else {
        return vec![type_violation(path, "record", Some(value))];
    };
    let mut issues = Vec::new();
    for (name, metadata) in entries {
        let entry_path = child_path(path, name);
        let Some(metadata) = metadata.as_object() else {
            issues.push(type_violation(&entry_path, "object", Some(metadata)));
            continue;
        };
        for field in ["content", "description", "argumentHint", "model"] {
            optional_string(metadata, field, &entry_path, &mut issues);
        }
        match metadata.get("source") {
            None => {}
            Some(source) => {
                let source_path = child_path(&entry_path, "source");
                match source.as_str() {
                    None => issues.push(type_violation(&source_path, "string", Some(source))),
                    Some(text) => issues.extend(relative_command_path(&source_path, text)),
                }
            }
        }
        array_of_strings(metadata, "allowedTools", &entry_path, &mut issues);
        // `CommandMetadataSchema`'s refine runs on the parsed object, where an
        // absent optional is `undefined` and an empty string is falsy: exactly
        // one of the two must be truthy (`schemas.ts:409-415`). A shape failure
        // above aborts the branch, so this mirrors zod's ordering.
        let source = metadata.get("source").and_then(Value::as_str).unwrap_or("");
        let content = metadata
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("");
        if source.is_empty() == content.is_empty() {
            issues.push(Violation::soft(
                &entry_path,
                "Command must have either \"source\" (file path) or \"content\" (inline markdown), but not both",
            ));
        }
    }
    issues
}

/// `agents` (`.md`), `skills` and `outputStyles` (`./` only) accept a path or an
/// array of paths (`schemas.ts:460-524`). A bare spelling is a check failure on
/// the string arm, so zod reports it at the field (or at its array index) unless
/// the other arm aborts harder.
fn validate_path_or_paths(path: &[String], value: &Value, suffix: Option<&str>) -> Vec<Violation> {
    union_violations(
        path,
        vec![
            match value.as_str() {
                Some(text) => relative_path_violations(path, text, suffix),
                None => vec![type_violation(path, "string", Some(value))],
            },
            match value.as_array() {
                Some(items) => items
                    .iter()
                    .enumerate()
                    .flat_map(|(index, item)| {
                        let entry = index_path(path, index);
                        match item.as_str() {
                            Some(text) => relative_path_violations(&entry, text, suffix),
                            None => vec![type_violation(&entry, "string", Some(item))],
                        }
                    })
                    .collect(),
                None => vec![type_violation(path, "array", Some(value))],
            },
        ],
    )
}

fn validate_channels(path: &[String], value: &Value) -> Vec<Violation> {
    let Some(entries) = value.as_array() else {
        return vec![type_violation(path, "array", Some(value))];
    };
    let mut issues = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let entry_path = index_path(path, index);
        let Some(object) = entry.as_object() else {
            issues.push(type_violation(&entry_path, "object", Some(entry)));
            continue;
        };
        let server_path = child_path(&entry_path, "server");
        match object.get("server") {
            None => issues.push(type_violation(&server_path, "string", None)),
            Some(server) => match server.as_str() {
                None => issues.push(type_violation(&server_path, "string", Some(server))),
                Some("") => issues.push(Violation::soft(
                    &server_path,
                    "Too small: expected string to have >=1 characters",
                )),
                Some(_) => {}
            },
        }
        optional_string(object, "displayName", &entry_path, &mut issues);
        if let Some(user_config) = object.get("userConfig") {
            issues.extend(validate_user_config_record(
                &child_path(&entry_path, "userConfig"),
                user_config,
                // `channels[].userConfig` is a plain string-keyed record; only
                // the top-level field constrains keys to identifiers
                // (`schemas.ts:688-694` vs `:632-654`).
                false,
            ));
        }
        issues.extend(unrecognized_keys(
            object,
            &entry_path,
            &["server", "displayName", "userConfig"],
        ));
    }
    issues
}

fn validate_user_config_record(
    path: &[String],
    value: &Value,
    identifier_keys: bool,
) -> Vec<Violation> {
    let Some(entries) = value.as_object() else {
        return vec![type_violation(path, "record", Some(value))];
    };
    let mut issues = Vec::new();
    for (key, option) in entries {
        let key_path = child_path(path, key);
        if identifier_keys && !is_user_config_key(key) {
            // zod discards the regex's custom message for `invalid_key` and
            // reports this one; measured against the real schema.
            issues.push(Violation::hard(&key_path, "Invalid key in record"));
            continue;
        }
        issues.extend(validate_user_config_option(&key_path, option));
    }
    issues
}

/// `/^[A-Za-z_]\w*$/` with JavaScript `\w` (`[A-Za-z0-9_]`).
fn is_user_config_key(key: &str) -> bool {
    let mut chars = key.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn validate_user_config_option(path: &[String], value: &Value) -> Vec<Violation> {
    let Some(object) = value.as_object() else {
        return vec![type_violation(path, "object", Some(value))];
    };
    let mut issues = Vec::new();
    let type_path = child_path(path, "type");
    match object.get("type") {
        None => issues.push(type_violation(&type_path, "string", None)),
        Some(kind) => match kind.as_str() {
            Some("string" | "number" | "boolean" | "directory" | "file") => {}
            Some(_) => issues.push(Violation::hard(
                &type_path,
                "Invalid option: expected one of \"string\"|\"number\"|\"boolean\"|\"directory\"|\"file\"",
            )),
            None => issues.push(type_violation(&type_path, "string", Some(kind))),
        },
    }
    required_string(object, "title", path, &mut issues);
    required_string(object, "description", path, &mut issues);
    optional_boolean(object, "required", path, &mut issues);
    if let Some(default) = object.get("default") {
        issues.extend(validate_user_config_default(
            &child_path(path, "default"),
            default,
        ));
    }
    optional_boolean(object, "multiple", path, &mut issues);
    optional_boolean(object, "sensitive", path, &mut issues);
    optional_number(object, "min", path, &mut issues);
    optional_number(object, "max", path, &mut issues);
    issues.extend(unrecognized_keys(
        object,
        path,
        &[
            "type",
            "title",
            "description",
            "required",
            "default",
            "multiple",
            "sensitive",
            "min",
            "max",
        ],
    ));
    issues
}

fn validate_user_config_default(path: &[String], value: &Value) -> Vec<Violation> {
    union_violations(
        path,
        vec![
            string_branch(path, value),
            if value.is_number() {
                Vec::new()
            } else {
                vec![type_violation(path, "number", Some(value))]
            },
            if value.is_boolean() {
                Vec::new()
            } else {
                vec![type_violation(path, "boolean", Some(value))]
            },
            match value.as_array() {
                Some(items) => items
                    .iter()
                    .enumerate()
                    .filter(|&(_, item)| !item.is_string())
                    .map(|(index, item)| {
                        type_violation(&index_path(path, index), "string", Some(item))
                    })
                    .collect(),
                None => vec![type_violation(path, "array", Some(value))],
            },
        ],
    )
}

fn validate_mcp_servers(path: &[String], value: &Value) -> Vec<Violation> {
    // `mcpServers`: `RelativeJSONPath`, a `McpbPath` (`./x.mcpb`/`.dxt` or an
    // URL ending in those), a record of `McpServerConfigSchema`, or an array of
    // those (`schemas.ts:543-572`).
    union_violations(
        path,
        vec![
            match value.as_str() {
                Some(text) => relative_path_violations(path, text, Some(".json")),
                None => vec![type_violation(path, "string", Some(value))],
            },
            match value.as_str() {
                Some(text) => mcpb_path_violations(path, text),
                None => vec![type_violation(path, "string", Some(value))],
            },
            validate_mcp_server_record(path, value),
            match value.as_array() {
                Some(items) => items
                    .iter()
                    .enumerate()
                    .flat_map(|(index, item)| {
                        let entry = index_path(path, index);
                        union_violations(
                            &entry,
                            vec![
                                match item.as_str() {
                                    Some(text) => {
                                        relative_path_violations(&entry, text, Some(".json"))
                                    }
                                    None => vec![type_violation(&entry, "string", Some(item))],
                                },
                                match item.as_str() {
                                    Some(text) => mcpb_path_violations(&entry, text),
                                    None => vec![type_violation(&entry, "string", Some(item))],
                                },
                                validate_mcp_server_record(&entry, item),
                            ],
                        )
                    })
                    .collect(),
                None => vec![type_violation(path, "array", Some(value))],
            },
        ],
    )
}

fn validate_mcp_server_record(path: &[String], value: &Value) -> Vec<Violation> {
    let Some(servers) = value.as_object() else {
        return vec![type_violation(path, "record", Some(value))];
    };
    let mut issues = Vec::new();
    for (name, config) in servers {
        issues.extend(validate_mcp_server_config(&child_path(path, name), config));
    }
    issues
}

fn validate_mcp_server_config(path: &[String], value: &Value) -> Vec<Violation> {
    // `McpServerConfigSchema` (`src/services/mcp/types.ts:25-121`): eight
    // `z.object` variants (unknown keys stripped) discriminated by `type`.
    // `stdio`'s `type` is optional for backwards compatibility.
    union_violations(
        path,
        vec![
            validate_mcp_stdio(path, value),
            validate_mcp_remote(path, value, "sse"),
            validate_mcp_ide(path, value, "sse-ide", false),
            validate_mcp_ide(path, value, "ws-ide", true),
            validate_mcp_remote(path, value, "http"),
            validate_mcp_remote(path, value, "ws"),
            validate_mcp_sdk(path, value),
            validate_mcp_claudeai_proxy(path, value),
        ],
    )
}

fn validate_mcp_stdio(path: &[String], value: &Value) -> Vec<Violation> {
    let Some(object) = value.as_object() else {
        return vec![type_violation(path, "object", Some(value))];
    };
    if let Some(kind) = object.get("type") {
        let kind_path = child_path(path, "type");
        if kind.as_str() != Some("stdio") {
            return vec![Violation::hard(
                &kind_path,
                "Invalid input: expected \"stdio\"",
            )];
        }
    }
    let mut issues = Vec::new();
    let command_path = child_path(path, "command");
    match object.get("command") {
        None => issues.push(type_violation(&command_path, "string", None)),
        Some(command) => match command.as_str() {
            None => issues.push(type_violation(&command_path, "string", Some(command))),
            Some("") => issues.push(Violation::soft(&command_path, "Command cannot be empty")),
            Some(_) => {}
        },
    }
    array_of_strings(object, "args", path, &mut issues);
    record_of_strings(object, "env", path, &mut issues);
    issues
}

/// `sse`, `http` and `ws` share `{ type, url, headers?, headersHelper? }`;
/// `sse` and `http` additionally carry `oauth`.
fn validate_mcp_remote(path: &[String], value: &Value, expected: &str) -> Vec<Violation> {
    let Some(object) = value.as_object() else {
        return vec![type_violation(path, "object", Some(value))];
    };
    if let Some(mismatch) = discriminator_mismatch(object, path, expected) {
        return vec![mismatch];
    }
    let mut issues = Vec::new();
    required_string(object, "url", path, &mut issues);
    record_of_strings(object, "headers", path, &mut issues);
    optional_string(object, "headersHelper", path, &mut issues);
    if matches!(expected, "sse" | "http")
        && let Some(oauth) = object.get("oauth")
    {
        issues.extend(validate_mcp_oauth(&child_path(path, "oauth"), oauth));
    }
    issues
}

fn validate_mcp_oauth(path: &[String], value: &Value) -> Vec<Violation> {
    // `McpOAuthConfigSchema` (`types.ts:41-56`).
    let Some(object) = value.as_object() else {
        return vec![type_violation(path, "object", Some(value))];
    };
    let mut issues = Vec::new();
    optional_string(object, "clientId", path, &mut issues);
    optional_positive_integer(object, "callbackPort", path, &mut issues);
    if let Some(url) = object.get("authServerMetadataUrl") {
        let url_path = child_path(path, "authServerMetadataUrl");
        match url.as_str() {
            None => issues.push(type_violation(&url_path, "string", Some(url))),
            Some(url) => {
                // `.url().startsWith('https://')` runs both checks, so both
                // messages can appear for one value (measured).
                if !is_url(url) {
                    issues.push(Violation::soft(&url_path, "Invalid URL"));
                }
                if !url.starts_with("https://") {
                    issues.push(Violation::soft(
                        &url_path,
                        "authServerMetadataUrl must use https://",
                    ));
                }
            }
        }
    }
    optional_boolean(object, "xaa", path, &mut issues);
    issues
}

fn validate_mcp_ide(
    path: &[String],
    value: &Value,
    expected: &str,
    auth_token: bool,
) -> Vec<Violation> {
    let Some(object) = value.as_object() else {
        return vec![type_violation(path, "object", Some(value))];
    };
    if let Some(mismatch) = discriminator_mismatch(object, path, expected) {
        return vec![mismatch];
    }
    let mut issues = Vec::new();
    required_string(object, "url", path, &mut issues);
    required_string(object, "ideName", path, &mut issues);
    if auth_token {
        optional_string(object, "authToken", path, &mut issues);
    }
    optional_boolean(object, "ideRunningInWindows", path, &mut issues);
    issues
}

fn validate_mcp_sdk(path: &[String], value: &Value) -> Vec<Violation> {
    let Some(object) = value.as_object() else {
        return vec![type_violation(path, "object", Some(value))];
    };
    if let Some(mismatch) = discriminator_mismatch(object, path, "sdk") {
        return vec![mismatch];
    }
    let mut issues = Vec::new();
    required_string(object, "name", path, &mut issues);
    issues
}

fn validate_mcp_claudeai_proxy(path: &[String], value: &Value) -> Vec<Violation> {
    let Some(object) = value.as_object() else {
        return vec![type_violation(path, "object", Some(value))];
    };
    if let Some(mismatch) = discriminator_mismatch(object, path, "claudeai-proxy") {
        return vec![mismatch];
    }
    let mut issues = Vec::new();
    required_string(object, "url", path, &mut issues);
    required_string(object, "id", path, &mut issues);
    issues
}

fn validate_lsp_servers(path: &[String], value: &Value) -> Vec<Violation> {
    // `lspServers`: `RelativeJSONPath`, a record of `LspServerConfigSchema`, or
    // an array of either (`schemas.ts:797-820`). The per-server field rules are
    // enforced here — at load — because legacy's manifest parse is the only gate
    // an inline entry ever passes through.
    union_violations(
        path,
        vec![
            match value.as_str() {
                Some(text) => relative_path_violations(path, text, Some(".json")),
                None => vec![type_violation(path, "string", Some(value))],
            },
            validate_lsp_record(path, value),
            match value.as_array() {
                Some(items) => items
                    .iter()
                    .enumerate()
                    .flat_map(|(index, item)| {
                        let entry = index_path(path, index);
                        union_violations(
                            &entry,
                            vec![
                                match item.as_str() {
                                    Some(text) => {
                                        relative_path_violations(&entry, text, Some(".json"))
                                    }
                                    None => vec![type_violation(&entry, "string", Some(item))],
                                },
                                validate_lsp_record(&entry, item),
                            ],
                        )
                    })
                    .collect(),
                None => vec![type_violation(path, "array", Some(value))],
            },
        ],
    )
}

fn validate_lsp_record(path: &[String], value: &Value) -> Vec<Violation> {
    let Some(servers) = value.as_object() else {
        return vec![type_violation(path, "record", Some(value))];
    };
    let mut issues = Vec::new();
    for (name, config) in servers {
        issues.extend(validate_lsp_server_config(&child_path(path, name), config));
    }
    issues
}

/// `LspServerConfigSchema` (`schemas.ts:708-788`), field for field, in zod's
/// message spelling.
///
/// The `soft`/`hard` split is load-bearing: `command: ""`, a spaced command, an
/// empty `extensionToLanguage`, a bad extension *value* and a non-positive
/// timeout are all checks (`continue: true`), so zod reports them at their exact
/// path even through the enclosing `lspServers` union. Every shape failure —
/// missing `command`, an unknown key, a transport outside the enum, an extension
/// key without its dot — aborts the record arm and collapses the field to
/// `lspServers: Invalid input`. Both behaviours are measured against the real
/// schema, not inferred.
fn validate_lsp_server_config(path: &[String], value: &Value) -> Vec<Violation> {
    let Some(object) = value.as_object() else {
        return vec![type_violation(path, "object", Some(value))];
    };
    let mut issues = Vec::new();
    let command_path = child_path(path, "command");
    match object.get("command") {
        None => issues.push(type_violation(&command_path, "string", None)),
        Some(command) => match command.as_str() {
            None => issues.push(type_violation(&command_path, "string", Some(command))),
            Some("") => issues.push(Violation::soft(
                &command_path,
                "Too small: expected string to have >=1 characters",
            )),
            // `cmd.includes(' ') && !cmd.startsWith('/')`: commands with spaces
            // must use `args` instead (`schemas.ts:713-725`).
            Some(text) if text.contains(' ') && !text.starts_with('/') => {
                issues.push(Violation::soft(
                    &command_path,
                    "Command should not contain spaces. Use args array for arguments.",
                ));
            }
            Some(_) => {}
        },
    }
    if let Some(args) = object.get("args") {
        let args_path = child_path(path, "args");
        match args.as_array() {
            None => issues.push(type_violation(&args_path, "array", Some(args))),
            Some(items) => {
                for (index, item) in items.iter().enumerate() {
                    let item_path = index_path(&args_path, index);
                    match item.as_str() {
                        None => issues.push(type_violation(&item_path, "string", Some(item))),
                        Some("") => issues.push(Violation::soft(
                            &item_path,
                            "Too small: expected string to have >=1 characters",
                        )),
                        Some(_) => {}
                    }
                }
            }
        }
    }
    let extensions_path = child_path(path, "extensionToLanguage");
    match object.get("extensionToLanguage") {
        None => issues.push(type_violation(&extensions_path, "record", None)),
        Some(Value::Object(entries)) => {
            for (extension, language) in entries {
                let entry_path = child_path(&extensions_path, extension);
                // `fileExtension()`: `.min(2)` plus `.startsWith('.')`. The
                // record reports one `invalid_key` for the key and skips the
                // value, however many key checks failed (`schemas.js`
                // `$ZodRecord`), so the message never names the rule.
                if extension.chars().count() < 2 || !extension.starts_with('.') {
                    issues.push(Violation::hard(&entry_path, "Invalid key in record"));
                    continue;
                }
                match language.as_str() {
                    None => issues.push(type_violation(&entry_path, "string", Some(language))),
                    Some("") => issues.push(Violation::soft(
                        &entry_path,
                        "Too small: expected string to have >=1 characters",
                    )),
                    Some(_) => {}
                }
            }
            if entries.is_empty() {
                issues.push(Violation::soft(
                    &extensions_path,
                    "extensionToLanguage must have at least one mapping",
                ));
            }
        }
        Some(other) => issues.push(type_violation(&extensions_path, "record", Some(other))),
    }
    if let Some(transport) = object.get("transport")
        && !matches!(transport.as_str(), Some("stdio" | "socket"))
    {
        // `z.enum` outside its values is `invalid_value` — hard, so the whole
        // field collapses even though the message is precise.
        issues.push(Violation::hard(
            &child_path(path, "transport"),
            "Invalid option: expected one of \"stdio\"|\"socket\"",
        ));
    }
    record_of_strings(object, "env", path, &mut issues);
    optional_string(object, "workspaceFolder", path, &mut issues);
    optional_positive_integer(object, "startupTimeout", path, &mut issues);
    optional_positive_integer(object, "shutdownTimeout", path, &mut issues);
    optional_boolean(object, "restartOnCrash", path, &mut issues);
    if let Some(restarts) = object.get("maxRestarts") {
        let restarts_path = child_path(path, "maxRestarts");
        match restarts.as_f64() {
            None => issues.push(type_violation(&restarts_path, "number", Some(restarts))),
            Some(number) if number.fract() != 0.0 => {
                issues.push(type_violation(&restarts_path, "int", Some(restarts)));
            }
            Some(number) if number < 0.0 => issues.push(Violation::soft(
                &restarts_path,
                "Too small: expected number to be >=0",
            )),
            Some(_) => {}
        }
    }
    issues.extend(unrecognized_keys(
        object,
        path,
        &[
            "command",
            "args",
            "extensionToLanguage",
            "transport",
            "env",
            "initializationOptions",
            "settings",
            "workspaceFolder",
            "startupTimeout",
            "shutdownTimeout",
            "restartOnCrash",
            "maxRestarts",
        ],
    ));
    issues
}

fn is_url(value: &str) -> bool {
    // `z.string().url()` is WHATWG `URL.canParse` in zod v4. Written by hand
    // because this port carries no `url` crate: a scheme, no whitespace, and a
    // host for the special schemes is enough to match every case the schema
    // accepts in practice (`mailto:`/`urn:` pass, `//x`/`https://`/`a b` fail).
    let Some((scheme, rest)) = value.split_once(':') else {
        return false;
    };
    let mut chars = scheme.chars();
    let scheme_ok = matches!(chars.next(), Some(c) if c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    if !scheme_ok || rest.is_empty() || value.chars().any(char::is_whitespace) {
        return false;
    }
    match scheme.to_ascii_lowercase().as_str() {
        "http" | "https" | "ws" | "wss" | "ftp" => rest
            .strip_prefix("//")
            .and_then(|authority| authority.split(['/', '?', '#']).next())
            .is_some_and(|host| !host.is_empty()),
        "file" => rest.starts_with("//"),
        _ => true,
    }
}

fn json_type_name(value: Option<&Value>) -> &'static str {
    match value {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

fn type_violation(path: &[String], expected: &str, value: Option<&Value>) -> Violation {
    Violation::hard(
        path,
        format!(
            "Invalid input: expected {expected}, received {}",
            json_type_name(value)
        ),
    )
}

fn child_path(path: &[String], key: &str) -> Vec<String> {
    let mut child = path.to_vec();
    child.push(key.to_owned());
    child
}

fn index_path(path: &[String], index: usize) -> Vec<String> {
    child_path(path, &index.to_string())
}

/// A bare `string` arm of a union: succeeds for strings, hard-fails otherwise.
fn string_branch(path: &[String], value: &Value) -> Vec<Violation> {
    if value.is_string() {
        Vec::new()
    } else {
        vec![type_violation(path, "string", Some(value))]
    }
}

/// `RelativePath` (`schemas.ts:162`) plus an optional `endsWith` suffix.
///
/// `startsWith`/`endsWith` are checks (`continue: true`), so they are `soft`:
/// zod collects both and can still surface them through an enclosing union,
/// which is why `agents: "agents/a.txt"` reports two messages and
/// `skills: "skills"` reports one.
fn relative_path_violations(path: &[String], value: &str, suffix: Option<&str>) -> Vec<Violation> {
    let mut issues = Vec::new();
    if !value.starts_with("./") {
        issues.push(Violation::soft(
            path,
            "Invalid string: must start with \"./\"",
        ));
    }
    if let Some(suffix) = suffix
        && !value.ends_with(suffix)
    {
        issues.push(Violation::soft(
            path,
            format!("Invalid string: must end with \"{suffix}\""),
        ));
    }
    issues
}

/// `RelativeCommandPath` (`schemas.ts:198-203`): a `.md` path or any relative
/// path. Both arms fail on their checks for a bare spelling, so the inner union
/// is hard and `commands` collapses to `Invalid input` — the message zod prints
/// for a bare command path.
fn relative_command_path(path: &[String], value: &str) -> Vec<Violation> {
    union_violations(
        path,
        vec![
            relative_path_violations(path, value, Some(".md")),
            relative_path_violations(path, value, None),
        ],
    )
}

/// `McpbPath` (`schemas.ts:173-188`): a `./x.mcpb`/`.dxt` local path or a URL
/// ending in either. Each arm carries the same checks, so a failure on both
/// (bare, or a URL with the wrong suffix) is a hard inner union; the outer
/// `mcpServers` union then falls back to the `RelativeJSONPath` message.
fn mcpb_path_violations(path: &[String], value: &str) -> Vec<Violation> {
    let suffix_ok = value.ends_with(".mcpb") || value.ends_with(".dxt");
    let mut local = relative_path_violations(path, value, None);
    if !suffix_ok {
        local.push(Violation::soft(
            path,
            "MCPB file path must end with .mcpb or .dxt",
        ));
    }
    let mut remote = Vec::new();
    if !is_url(value) {
        remote.push(Violation::soft(path, "Invalid URL"));
    }
    if !suffix_ok {
        remote.push(Violation::soft(
            path,
            "MCPB URL must end with .mcpb or .dxt",
        ));
    }
    union_violations(path, vec![local, remote])
}

/// zod's `handleUnionResults`: first success wins; if exactly one branch failed
/// only in its checks (`soft`), that branch's issues are the user-visible ones;
/// otherwise the union reports `Invalid input` at its own path.
fn union_violations(path: &[String], branches: Vec<Vec<Violation>>) -> Vec<Violation> {
    if branches.iter().any(Vec::is_empty) {
        return Vec::new();
    }
    let mut soft = branches
        .iter()
        .filter(|issues| issues.iter().all(|issue| issue.soft));
    let first = soft.next();
    let second = soft.next();
    match (first, second) {
        (Some(only), None) => only.clone(),
        _ => vec![Violation::hard(path, "Invalid input")],
    }
}

fn required_string(
    object: &serde_json::Map<String, Value>,
    field: &str,
    path: &[String],
    issues: &mut Vec<Violation>,
) {
    let field_path = child_path(path, field);
    match object.get(field) {
        None => issues.push(type_violation(&field_path, "string", None)),
        Some(value) => {
            if !value.is_string() {
                issues.push(type_violation(&field_path, "string", Some(value)));
            }
        }
    }
}

fn optional_string(
    object: &serde_json::Map<String, Value>,
    field: &str,
    path: &[String],
    issues: &mut Vec<Violation>,
) {
    if let Some(value) = object.get(field)
        && !value.is_string()
    {
        issues.push(type_violation(
            &child_path(path, field),
            "string",
            Some(value),
        ));
    }
}

fn optional_boolean(
    object: &serde_json::Map<String, Value>,
    field: &str,
    path: &[String],
    issues: &mut Vec<Violation>,
) {
    if let Some(value) = object.get(field)
        && !value.is_boolean()
    {
        issues.push(type_violation(
            &child_path(path, field),
            "boolean",
            Some(value),
        ));
    }
}

fn optional_number(
    object: &serde_json::Map<String, Value>,
    field: &str,
    path: &[String],
    issues: &mut Vec<Violation>,
) {
    if let Some(value) = object.get(field)
        && !value.is_number()
    {
        issues.push(type_violation(
            &child_path(path, field),
            "number",
            Some(value),
        ));
    }
}

/// `z.number().positive()`: a non-number is a type failure, a non-positive
/// number is a check failure ("Too small: expected number to be >0").
fn optional_positive_number(
    object: &serde_json::Map<String, Value>,
    field: &str,
    path: &[String],
    issues: &mut Vec<Violation>,
) {
    let Some(value) = object.get(field) else {
        return;
    };
    let field_path = child_path(path, field);
    let Some(number) = value.as_f64() else {
        issues.push(type_violation(&field_path, "number", Some(value)));
        return;
    };
    if number <= 0.0 {
        issues.push(Violation::soft(
            &field_path,
            "Too small: expected number to be >0",
        ));
    }
}

/// `z.number().int().positive()`.
fn optional_positive_integer(
    object: &serde_json::Map<String, Value>,
    field: &str,
    path: &[String],
    issues: &mut Vec<Violation>,
) {
    let Some(value) = object.get(field) else {
        return;
    };
    let field_path = child_path(path, field);
    let Some(number) = value.as_f64() else {
        issues.push(type_violation(&field_path, "number", Some(value)));
        return;
    };
    if number.fract() != 0.0 {
        issues.push(type_violation(&field_path, "int", Some(value)));
    } else if number <= 0.0 {
        issues.push(Violation::soft(
            &field_path,
            "Too small: expected number to be >0",
        ));
    }
}

fn array_of_strings(
    object: &serde_json::Map<String, Value>,
    field: &str,
    path: &[String],
    issues: &mut Vec<Violation>,
) {
    let Some(value) = object.get(field) else {
        return;
    };
    let field_path = child_path(path, field);
    let Some(items) = value.as_array() else {
        issues.push(type_violation(&field_path, "array", Some(value)));
        return;
    };
    for (index, item) in items.iter().enumerate() {
        if !item.is_string() {
            issues.push(type_violation(
                &index_path(&field_path, index),
                "string",
                Some(item),
            ));
        }
    }
}

fn record_of_strings(
    object: &serde_json::Map<String, Value>,
    field: &str,
    path: &[String],
    issues: &mut Vec<Violation>,
) {
    let Some(value) = object.get(field) else {
        return;
    };
    let field_path = child_path(path, field);
    let Some(entries) = value.as_object() else {
        issues.push(type_violation(&field_path, "record", Some(value)));
        return;
    };
    for (key, entry) in entries {
        if !entry.is_string() {
            issues.push(type_violation(
                &child_path(&field_path, key),
                "string",
                Some(entry),
            ));
        }
    }
}

/// `strictObject`'s `unrecognized_keys`, with zod's singular/plural wording.
fn unrecognized_keys(
    object: &serde_json::Map<String, Value>,
    path: &[String],
    allowed: &[&str],
) -> Vec<Violation> {
    let keys = object
        .keys()
        .filter(|key| !allowed.contains(&key.as_str()))
        .map(|key| format!("\"{key}\""))
        .collect::<Vec<_>>();
    match keys.len() {
        0 => Vec::new(),
        1 => vec![Violation::hard(
            path,
            format!("Unrecognized key: {}", keys[0]),
        )],
        _ => vec![Violation::hard(
            path,
            format!("Unrecognized keys: {}", keys.join(", ")),
        )],
    }
}

/// `PluginAuthorSchema` (`schemas.ts:251-266`): a plain `z.object({name, email?,
/// url?})`, **not** `.passthrough()`, so legacy's *parsed* value never carries
/// an author key outside those three. Probed with
/// `PluginAuthorSchema().safeParse({name:'Tester',email:'t@example.com',
/// url:'https://e.x','x-extra':1,twitter:'@t'}).data`, which is exactly
/// `{name:'Tester',email:'t@example.com',url:'https://e.x'}`.
///
/// [`validate_manifest_value`] has already rejected a non-object author and a
/// non-string `email`/`url` by the time [`load`] gets here, so an absent field
/// and a mistyped one are both "not in the parsed value"; the fallbacks only
/// matter for callers that build a descriptor from a manifest they did not
/// validate.
fn parse_author(value: Option<&Value>) -> Option<Value> {
    let author = value?.as_object()?;
    let mut parsed = serde_json::Map::new();
    for field in ["name", "email", "url"] {
        if let Some(text) = author.get(field).and_then(Value::as_str) {
            parsed.insert(field.to_owned(), Value::String(text.to_owned()));
        }
    }
    Some(Value::Object(parsed))
}

pub fn load(directory: &Path) -> Result<PluginDescriptor> {
    let manifest = if directory.is_file() {
        directory.to_path_buf()
    } else {
        directory.join(".claude-plugin/plugin.json")
    };
    if directory.is_dir() {
        let root = directory
            .canonicalize()
            .with_context(|| format!("could not resolve plugin root {}", directory.display()))?;
        let resolved_manifest = manifest
            .canonicalize()
            .with_context(|| format!("plugin manifest is missing: {}", manifest.display()))?;
        if !resolved_manifest.starts_with(&root) {
            bail!(
                "plugin manifest escaped the plugin root: {}",
                manifest.display()
            );
        }
    }
    let text = read_text_with_limit(&manifest, MAX_PLUGIN_MANIFEST_BYTES, "plugin manifest")?;
    let value: Value = serde_json::from_str(&text).map_err(|error| {
        anyhow::anyhow!(
            "Plugin {} has a corrupt manifest file at {}.\n\nJSON parse error: {error}",
            manifest_label(&manifest),
            manifest.display()
        )
    })?;
    // `loadPluginManifest` (`pluginLoader.ts:1168-1206`): schema first, then the
    // descriptor. Legacy throws
    // `Plugin <name> has an invalid manifest file at <path>.\n\nValidation errors: <path>: <message>, …`
    // and the plugin never loads at all.
    let issues = validate_manifest_value(&value);
    if !issues.is_empty() {
        bail!(
            "Plugin {} has an invalid manifest file at {}.\n\nValidation errors: {}",
            manifest_plugin_name(&value, &manifest),
            manifest.display(),
            render_manifest_issues(&issues)
        );
    }
    let raw: RawManifest = serde_json::from_value(value)
        .with_context(|| format!("invalid plugin manifest {}", manifest.display()))?;
    let root = manifest
        .parent()
        .and_then(Path::parent)
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let mut components = Vec::new();
    for (kind, value) in [
        ("commands", raw.commands),
        ("skills", raw.skills),
        ("agents", raw.agents),
        ("hooks", raw.hooks),
        ("outputStyles", raw.output_styles),
        ("channels", raw.channels),
        ("mcp", raw.mcp_servers),
        ("lsp", raw.lsp_servers),
    ] {
        if let Some(value) = value {
            components.extend(relative_components(&root, kind, &value));
        }
    }
    Ok(PluginDescriptor {
        author: parse_author(raw.author.as_ref()),
        metadata: PluginManifestMetadata {
            homepage: raw.homepage,
            repository: raw.repository,
            license: raw.license,
            keywords: raw.keywords.unwrap_or_default(),
        },
        user_config: raw.user_config,
        settings: load_plugin_settings(&root, raw.settings.as_ref()),
        plugin_id: None,
        name: raw.name,
        version: raw.version,
        description: raw.description,
        root,
        manifest,
        permissions: parse_permissions(raw.permissions),
        dependencies: parse_dependencies(raw.dependencies)?,
        components,
    })
}

/// Directory name of the plugin a manifest path belongs to, for the *corrupt*
/// manifest line when the manifest's own `name` cannot be read.
fn manifest_label(manifest: &Path) -> String {
    manifest
        .parent()
        .and_then(Path::parent)
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .map(str::to_owned)
        .unwrap_or_else(|| manifest.display().to_string())
}

/// `pluginName` in legacy's invalid-manifest line. `loadPluginManifest` takes it
/// from the caller (the directory being loaded), but the manifest's own name is
/// the same value once the name field parsed; fall back to the directory when it
/// did not.
fn manifest_plugin_name(value: &Value, manifest: &Path) -> String {
    value
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| manifest_label(manifest))
}

/// Strict variant for `claude plugin validate`, which calls
/// `PluginManifestSchema().strict()` locally to turn unknown top-level keys into
/// errors (`validatePlugin.ts:243-247`) even though the load path strips them.
/// Same messages; only unknown top-level keys differ.
pub fn validate_manifest_value_strict(value: &Value) -> Vec<ManifestIssue> {
    let Some(object) = value.as_object() else {
        return validate_manifest_value(value);
    };
    let parser_fields = [
        "name",
        "version",
        "description",
        "author",
        "homepage",
        "repository",
        "license",
        "keywords",
        "dependencies",
        "hooks",
        "commands",
        "agents",
        "skills",
        "outputStyles",
        "channels",
        "mcpServers",
        "lspServers",
        "settings",
        "userConfig",
    ];
    // `permissions` is not a legacy field either; the validator command strips
    // marketplace-only keys but flags `permissions` as unrecognized, which is
    // exactly what `.strict()` does here.
    let mut issues = validate_manifest_value(value);
    issues.extend(
        unrecognized_keys(object, &[], &parser_fields)
            .into_iter()
            .map(|violation| ManifestIssue {
                path: violation.path.join("."),
                message: violation.message,
            }),
    );
    issues
}

/// Validate a plugin or marketplace *identifier* component (a directory name).
///
/// Manifest `name` fields are validated by [`validate_manifest_value`] instead:
/// legacy's schema rejects only empty names and spaces (`schemas.ts:276-285`),
/// while identifiers keep the historical charset restriction this port uses to
/// decide whether a directory name is an id at all (`derive_plugin_id`).
fn validate_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.contains(' ')
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        bail!("plugin name must be nonempty and contain only letters, numbers, '-', '_' or '.'")
    }
    Ok(())
}

/// Allowlist filter for plugin settings (`parsePluginSettings`,
/// `pluginLoader.ts:1788-1800`).
///
/// `PluginSettingsSchema` is `SettingsSchema().pick({agent: true}).strip()`
/// (`pluginLoader.ts:1776-1782`), and `agent` is an optional *string*
/// (`types.ts:775-781`). So the only document that survives is
/// `{"agent": "<string>"}`; a document without `agent` keeps nothing
/// (`undefined`), and a non-string `agent` or a non-object document fails the
/// schema and drops the whole document.
fn plugin_settings_allowlist(raw: &Value) -> Option<Value> {
    match raw.as_object()?.get("agent") {
        Some(Value::String(agent)) => Some(serde_json::json!({ "agent": agent })),
        _ => None,
    }
}

/// `loadPluginSettings` (`pluginLoader.ts:1802-1849`): `<root>/settings.json`
/// takes priority over `manifest.settings`; both go through the allowlist and
/// anything filtered out yields `None`.
///
/// Legacy logs a debug/warn line for a missing-but-inaccessible or unparseable
/// `settings.json` (`pluginLoader.ts:1825-1833`) and falls through to the
/// manifest either way; this module has no logger, so the fallback is silent
/// like the `isFsInaccessible` branch.
pub fn load_plugin_settings(root: &Path, manifest_settings: Option<&Value>) -> Option<Value> {
    let settings_json = root.join("settings.json");
    if let Ok(Some(content)) = read_plugin_config_bytes(&settings_json)
        && let Ok(parsed) = serde_json::from_slice::<Value>(&content)
        && let Some(filtered) = plugin_settings_allowlist(&parsed)
    {
        return Some(filtered);
    }
    manifest_settings.and_then(plugin_settings_allowlist)
}

/// `mergePluginSettings` (`pluginLoader.ts:3250-3275`): later plugins override
/// earlier ones for the same key, and `None` means no plugin carried settings.
///
/// Legacy installs the merged record as the base layer of the settings cascade
/// (`cachePluginSettings`, `pluginLoader.ts:3281-3295`), which is what makes
/// plugin `agent` settings effective. Wiring that layer is deliberately left to
/// the caller that owns the session settings; legacy logs an override line per
/// clobbered key, which this module cannot do.
pub fn merge_plugin_settings(descriptors: &[PluginDescriptor]) -> Option<Value> {
    let mut merged: Option<serde_json::Map<String, Value>> = None;
    for descriptor in descriptors {
        let Some(entries) = descriptor.settings.as_ref().and_then(Value::as_object) else {
            continue;
        };
        let merged = merged.get_or_insert_with(serde_json::Map::new);
        for (key, value) in entries {
            merged.insert(key.clone(), value.clone());
        }
    }
    merged.map(Value::Object)
}

/// `getVersionedCachePathIn` (`pluginLoader.ts:139-166`): the version-scoped
/// cache directory under any base plugins dir (the primary one, or a seed).
///
/// ```text
/// {baseDir}/cache/{sanitizedMarketplace}/{sanitizedPlugin}/{sanitizedVersion}
/// ```
///
/// Three different sanitizer character classes, all reproduced exactly:
/// marketplace and plugin use `[^a-zA-Z0-9\-_]` → `-`, and the version uses the
/// wider `[^a-zA-Z0-9\-_.]` → `-` so a real semver `1.2.3` survives while path
/// traversal through `..`/`.` segments still gets flattened. Legacy parses the
/// id leniently (no validation) and applies two `||` fallbacks — a missing
/// marketplace becomes `'unknown'`, an empty plugin name falls back to the whole
/// id — so this function never errors on a malformed id; it sanitizes it.
///
/// The join is Node's `path.join`, which **normalizes** the segments it is
/// given: empty segments and `.` are dropped and `..` pops the previous
/// component. That is observable, and the legacy probe
/// (`getVersionedCachePathIn('BASE', 'demo@tools', '..')`) returns
/// `BASE/cache/tools` — *not* `BASE/cache/tools/demo/..` — while a version of
/// `.` returns `BASE/cache/tools/demo`. Only the **version** component can
/// contain `.`/`..` at all (the other two sanitizers map every `.` to `-`), so
/// a hostile manifest version such as `..` resolves to the marketplace level in
/// legacy, and must resolve there here as well, because the string is recorded
/// as `installPath` and compared against the sweep's literal directory paths.
pub fn get_versioned_cache_path_in(base_dir: &Path, plugin_id: &str, version: &str) -> PathBuf {
    let (name, marketplace) = split_plugin_id_lenient(plugin_id);
    let sanitized_marketplace = sanitize_cache_component(
        marketplace
            .filter(|value| !value.is_empty())
            .unwrap_or("unknown"),
        false,
    );
    // `pluginName || pluginId` (`pluginLoader.ts:154`): an id with no name part
    // sanitizes the whole id rather than an empty segment.
    let plugin_component = if name.is_empty() { plugin_id } else { name };
    let sanitized_plugin = sanitize_cache_component(plugin_component, false);
    let sanitized_version = sanitize_cache_component(version, true);
    let mut path = base_dir.join(PLUGIN_CACHE_SUBDIR);
    for component in [sanitized_marketplace, sanitized_plugin, sanitized_version] {
        // `path.join` semantics for the three segments the two sanitizers can
        // still produce: `''` (an id with no plugin part), and — from the
        // version class alone — `.` and `..`.
        match component.as_str() {
            "" | "." => {}
            ".." => {
                path.pop();
            }
            _ => path.push(component),
        }
    }
    path
}

/// `getVersionedCachePath` (`pluginLoader.ts:172-177`) for a given plugins dir.
pub fn get_versioned_cache_path(plugins_dir: &Path, plugin_id: &str, version: &str) -> PathBuf {
    get_versioned_cache_path_in(plugins_dir, plugin_id, version)
}

/// `getVersionedZipCachePath` (`pluginLoader.ts:183-188`): the same path with
/// `.zip` appended — the reason an unsuppressed directory sweep would destroy
/// the cache (`cacheUtils.ts:75-80`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_versioned_zip_cache_path(plugins_dir: &Path, plugin_id: &str, version: &str) -> PathBuf {
    let mut path = get_versioned_cache_path(plugins_dir, plugin_id, version).into_os_string();
    path.push(".zip");
    PathBuf::from(path)
}

/// `parsePluginIdentifier` (`pluginIdentifier.ts:51-57`) in its *lenient* form:
/// `split('@')` takes only the first two fields, so `a@b@c` yields
/// `{name:'a', marketplace:'b'}` and the third segment is dropped. No
/// validation — unlike [`parse_plugin_identifier`], which is the gate used by
/// the install/uninstall surface.
fn split_plugin_id_lenient(identifier: &str) -> (&str, Option<&str>) {
    match identifier.split_once('@') {
        Some((name, marketplace)) => (name, marketplace.split('@').next()),
        None => (identifier, None),
    }
}

/// Legacy `replace(/[^a-zA-Z0-9\-_]/g, '-')`, plus the extra `.` when
/// `allow_dot` is set (the version component only).
///
/// The legacy regex has no `u` flag, so it runs over **UTF-16 code units**: an
/// astral character (an emoji, a flag pair) is a surrogate pair and becomes
/// **two** dashes, while a BMP character such as `é` becomes one. Probe
/// (`getVersionedCachePathIn('BASE','a😀@m','1')` under bun) returns
/// `BASE\cache\m\a--\1`, and `pluginDataDirPath('demo😀@tools')` returns
/// `demo---tools`. Iterating `chars()` would produce one dash and a path
/// neither legacy nor a legacy-written state file would agree with.
fn sanitize_cache_component(value: &str, allow_dot: bool) -> String {
    value
        .encode_utf16()
        .map(|unit| match u8::try_from(unit) {
            Ok(ascii)
                if ascii.is_ascii_alphanumeric()
                    || matches!(ascii, b'-' | b'_')
                    || (allow_dot && ascii == b'.') =>
            {
                ascii as char
            }
            _ => '-',
        })
        .collect()
}

/// Validate a plugin or marketplace identifier (`name@marketplace`).
pub fn parse_plugin_identifier(identifier: &str) -> Result<(String, String)> {
    let (plugin, marketplace) = identifier
        .split_once('@')
        .with_context(|| format!("plugin identifier is invalid: {identifier}"))?;
    validate_name(plugin)?;
    validate_name(marketplace)?;
    Ok((plugin.to_owned(), marketplace.to_owned()))
}

/// Derive the id a candidate directory is materialized under.
///
/// Three shapes reach this function, and legacy gives each a `source`:
///
/// * a **version-cache** content directory —
///   `cache/{sanitizedMarketplace}/{sanitizedPlugin}/{sanitizedVersion}`
///   ([`get_versioned_cache_path_in`]) — whose *name* is the version, so the id
///   is rebuilt from the two levels above it ([`plugin_id_from_cache_layout`]).
///   The id is what keys the persistent data dir, the stored options and the
///   version cache (`pluginDirectories.ts:99`, `pluginOptionsStorage.ts:340`,
///   `pluginLoader.ts:176`).
/// * a **pre-switch** flat directory, named `{name}@{marketplace}` (the shape
///   [`legacy_install_root`] documents), so the directory name *is* the id.
/// * a **`--plugin-dir` / project-level** directory, whose name is arbitrary —
///   legacy loads those through `loadSessionOnlyPlugins` and sets
///   `plugin.source = \`${plugin.name}@inline\`` from the *manifest* name
///   (`pluginLoader.ts:2965`, after replacing the `${dirName}@inline`
///   placeholder at `:2959`). `inline` is the sentinel
///   `qualifyDependency` refuses to build ids against
///   (`dependencyResolver.ts:44`), so nothing downstream can mistake it for a
///   real marketplace.
fn derive_plugin_id(candidate: &Path, name: &str) -> String {
    let directory_name = candidate
        .file_name()
        .map(|value| value.to_string_lossy().into_owned())
        .unwrap_or_default();
    if directory_name.contains('@') && parse_plugin_identifier(&directory_name).is_ok() {
        return directory_name;
    }
    // A version-cache directory is named after the *version*, so the id comes
    // from elsewhere: the two path levels above it.
    if let Some(identifier) = plugin_id_from_cache_layout(candidate) {
        return identifier;
    }
    build_plugin_id(name, Some(INLINE_MARKETPLACE))
}

/// Rebuild the marketplace id a `cache/{m}/{p}/{v}` content directory was
/// installed under, from its path shape.
///
/// The names are the sanitized forms (`pluginLoader.ts:145-152` maps
/// `[^a-zA-Z0-9\-_]` to `-`), so an id whose plugin or marketplace contained a
/// dot comes back with `-` in its place — a known loss, and the only honest
/// answer available, because legacy never derives an id from a path at all (it
/// reads the `enabledPlugins` key and looks up `installPath`,
/// `pluginLoader.ts:2051-2059`) and `discover` is handed directories, not ids.
/// Returning the sanitized id still beats `name@inline`, which would claim the
/// plugin came from a `--plugin-dir` and would then be rejected by
/// `qualifyDependency` (`dependencyResolver.ts:44`).
fn plugin_id_from_cache_layout(candidate: &Path) -> Option<String> {
    let plugin_dir = candidate.parent()?;
    let marketplace_dir = plugin_dir.parent()?;
    let cache_dir = marketplace_dir.parent()?;
    if cache_dir.file_name()? != PLUGIN_CACHE_SUBDIR {
        return None;
    }
    let plugin = plugin_dir.file_name()?.to_string_lossy().into_owned();
    let marketplace = marketplace_dir.file_name()?.to_string_lossy().into_owned();
    let identifier = format!("{plugin}@{marketplace}");
    parse_plugin_identifier(&identifier)
        .ok()
        .map(|_| identifier)
}

pub fn discover(directories: &[PathBuf]) -> DiscoveryReport {
    let mut report = DiscoveryReport::default();
    let mut names = BTreeSet::new();
    for directory in directories {
        let candidates = plugin_candidates(directory);
        for candidate in candidates {
            match load(&candidate) {
                Ok(descriptor) if !names.insert(descriptor.name.clone()) => {
                    report.diagnostics.push(PluginDiagnostic {
                        path: candidate,
                        message: format!("duplicate plugin name: {}", descriptor.name),
                        field: String::new(),
                        severity: PluginDiagnosticSeverity::Error,
                        validation_error: None,
                        kind: None,
                    });
                }
                Ok(mut descriptor) => {
                    descriptor.plugin_id = Some(derive_plugin_id(&candidate, &descriptor.name));
                    report.plugins.push(descriptor);
                }
                Err(error) => report.diagnostics.push(PluginDiagnostic {
                    path: candidate,
                    message: error.to_string(),
                    field: String::new(),
                    severity: PluginDiagnosticSeverity::Error,
                    validation_error: None,
                    kind: None,
                }),
            }
        }
    }
    report.plugins.sort_by(|a, b| a.name.cmp(&b.name));
    report
}

/// Materialize a descriptor under the id it was loaded as.
///
/// Legacy `createPluginFromPath` sets `LoadedPlugin.source` to the
/// `name@marketplace` id (`pluginLoader.ts:874`, and for `--plugin-dir` plugins
/// `plugin.source = \`${plugin.name}@inline\`` at `pluginLoader.ts:2965`, after
/// the temporary `${dirName}@inline` is replaced by the real manifest name).
/// That string is the key for the persistent data dir
/// (`pluginDirectories.ts:99`), the stored options
/// (`pluginOptionsStorage.ts:340`), and the version-scoped cache
/// (`pluginLoader.ts:176`), so `load()` alone cannot produce it — the caller
/// knows the marketplace, `load()` only knows the manifest.
///
/// Rewrites nothing but the id, which is why it takes `&mut self`-free shape.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn with_plugin_id(mut descriptor: PluginDescriptor, plugin_id: &str) -> PluginDescriptor {
    descriptor.plugin_id = Some(plugin_id.to_owned());
    descriptor
}

/// Inline (`--plugin-dir`) marketplace sentinel — `dependencyResolver.ts:25`
/// `INLINE_MARKETPLACE`. It is *not* a real marketplace: `qualifyDependency`
/// (`dependencyResolver.ts:44`) deliberately leaves bare dependencies
/// unqualified when the declaring plugin is `@inline`, because fabricating
/// `dep@inline` could never match an installed id.
pub const INLINE_MARKETPLACE: &str = "inline";

/// `buildPluginId` (`pluginIdentifier.ts:65-67`): `name@marketplace`, or the
/// bare `name` when there is no marketplace.
pub fn build_plugin_id(name: &str, marketplace: Option<&str>) -> String {
    match marketplace {
        Some(marketplace) if !marketplace.is_empty() => format!("{name}@{marketplace}"),
        _ => name.to_owned(),
    }
}

/// `plugin.source` for a `--plugin-dir` plugin: `{manifest name}@inline`
/// (`pluginLoader.ts:2965`), where the name comes from the manifest and *not*
/// from the directory name (`:2959` is only the pre-manifest placeholder).
pub fn inline_plugin_id(descriptor: &PluginDescriptor) -> String {
    build_plugin_id(&descriptor.name, Some(INLINE_MARKETPLACE))
}

pub fn plugin_candidates(directory: &Path) -> Vec<PathBuf> {
    if directory.join(".claude-plugin/plugin.json").is_file() {
        return vec![directory.to_path_buf()];
    }
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut candidates = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.join(".claude-plugin/plugin.json").is_file() {
            candidates.push(path);
        } else if entry.file_name() == PLUGIN_CACHE_SUBDIR {
            // Legacy content layout: `cache/{marketplace}/{plugin}/{version}`
            // (`pluginLoader.ts:139-166`), walked the same three levels the
            // orphan sweep walks (`cacheUtils.ts:96-112`). Two loops deep
            // because the version directory is the plugin root; the
            // `{version}.zip` siblings of zip-cache mode fail the manifest
            // check below and are ignored, which is why the sweep skips them.
            for marketplace in read_subdirs(&path) {
                if is_transaction_directory(&marketplace) {
                    continue;
                }
                let marketplace_path = path.join(marketplace);
                for plugin in read_subdirs(&marketplace_path) {
                    if is_transaction_directory(&plugin) {
                        continue;
                    }
                    let plugin_path = marketplace_path.join(plugin);
                    candidates.extend(
                        read_subdirs(&plugin_path)
                            .into_iter()
                            .filter(|version| !is_transaction_directory(version))
                            .map(|version| plugin_path.join(version))
                            .filter(|version| version.join(".claude-plugin/plugin.json").is_file()),
                    );
                }
            }
        } else if entry.file_name() == LEGACY_INSTALL_SUBDIR {
            // Pre-refactor installs live one level below this directory. Only
            // read here — nothing writes it any more (see
            // [`legacy_install_root`]) — so a tree whose migration failed
            // still surfaces in `plugin list` instead of vanishing. Keep the
            // recursion narrow so arbitrary nested project data is never
            // interpreted as plugin roots.
            candidates.extend(
                fs::read_dir(path)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| path.join(".claude-plugin/plugin.json").is_file()),
            );
        }
    }
    candidates
}

fn is_transaction_directory(name: &str) -> bool {
    name.starts_with(".stage-") || name.starts_with(".replaced-")
}

/// Return user-callable plugin skills as metadata. Only a plugin's own
/// canonical skills directory is read; execution and permission checks remain
/// with the session integration. Names are qualified to avoid project clashes.
pub fn plugin_skills(descriptor: &PluginDescriptor) -> Result<Vec<crate::skills::SkillDocument>> {
    let root = descriptor
        .root
        .canonicalize()
        .context("plugin root disappeared")?;
    let mut documents = Vec::new();
    for component in descriptor
        .components
        .iter()
        .filter(|component| component.kind == "skills")
    {
        if !matches!(component.availability, ComponentAvailability::Available) {
            bail!(
                "plugin {} skills are not available: {}",
                descriptor.name,
                component.source
            );
        }
        let source = root
            .join(&component.source)
            .canonicalize()
            .with_context(|| format!("plugin skill source disappeared: {}", component.source))?;
        if !source.starts_with(&root) || !source.is_dir() {
            bail!("plugin skill source must be a directory inside the plugin root");
        }
        for document in crate::skills::discover(&[source.clone()]) {
            if !document.path.starts_with(&source) {
                bail!("plugin skill path escaped its source directory");
            }
            if document.metadata.user_invocable {
                documents.push(document);
            }
        }
    }
    documents.sort_by(|a, b| a.metadata.name.cmp(&b.metadata.name));
    Ok(documents)
}

pub fn invoke_plugin_skill(
    descriptor: &PluginDescriptor,
    name: &str,
    arguments: &str,
) -> Result<crate::skills::SkillInvocation> {
    let document = plugin_skills(descriptor)?
        .into_iter()
        .find(|document| document.metadata.name == name)
        .with_context(|| format!("plugin {} skill not found: {name}", descriptor.name))?;
    let mut invocation = document.invoke(arguments)?;
    invocation.name = format!("{}:{}", descriptor.name, invocation.name);
    invocation.source = Some(crate::skills::SkillSource::Plugin);
    Ok(invocation)
}

/// Validate the component subset the Rust CLI can activate.
///
/// Markdown commands, `SKILL.md` files, local stdio/HTTP/SSE MCP servers, and
/// command/HTTP hooks can be activated after canonical-path validation. LSP
/// servers, channels, and prompt/agent hooks require their own integration
/// runner and must not be silently treated as active.
pub fn validate_prompt_activation(descriptor: &PluginDescriptor) -> Result<()> {
    for component in &descriptor.components {
        match component.kind.as_str() {
            "commands" | "skills" | "agents" | "outputStyles"
                if matches!(component.availability, ComponentAvailability::Available) => {}
            "commands" | "skills" | "agents" | "outputStyles" => {
                bail!(
                    "plugin {} {} component is unavailable: {}",
                    descriptor.name,
                    component.kind,
                    component.source
                );
            }
            "mcp" => {
                load_plugin_mcp_servers(descriptor)?;
            }
            "hooks" => {
                load_plugin_hooks(descriptor)?;
            }
            other => {
                bail!(
                    "plugin {} component activation is unavailable for {other}",
                    descriptor.name
                );
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// plugin MCP servers (stdio, HTTP, SSE)
// ---------------------------------------------------------------------------

/// Collect the MCP servers a plugin declares, in every transport the Rust CLI
/// speaks.
///
/// Claude plugins may put server definitions in `.mcp.json`, in a manifest
/// `mcpServers` object, in a relative JSON file referenced by that field, or in
/// a local `.mcpb` / `.dxt` bundle ([`load_mcpb_bundle`]). A remote `mcpServers`
/// URL remains an explicit error because this CLI has no bundle download path.
///
/// Bundle failures are reported by
/// [`load_plugin_mcp_servers_with_diagnostics`] and skip that one source, the
/// way legacy's per-bundle `try/catch` (`mcpPluginIntegration.ts:39-123`)
/// records a `PluginError` and keeps loading the plugin's other servers.
pub fn load_plugin_mcp_servers(
    descriptor: &PluginDescriptor,
) -> Result<Vec<crate::mcp::McpServerEntry>> {
    Ok(load_plugin_mcp_servers_with_diagnostics(descriptor)?.0)
}

/// [`load_plugin_mcp_servers`] plus the per-bundle diagnostics legacy collects
/// into its `PluginError[]`. A malformed bundle never aborts the plugin's other
/// MCP servers; the message here is the legacy-shaped error from
/// [`load_mcpb_bundle`].
pub fn load_plugin_mcp_servers_with_diagnostics(
    descriptor: &PluginDescriptor,
) -> Result<(Vec<crate::mcp::McpServerEntry>, Vec<PluginDiagnostic>)> {
    let root = descriptor
        .root
        .canonicalize()
        .context("plugin root disappeared")?;
    let manifest: Value = serde_json::from_str(&read_text_with_limit(
        &descriptor.manifest,
        MAX_PLUGIN_MANIFEST_BYTES,
        "plugin manifest",
    )?)
    .with_context(|| format!("invalid plugin manifest {}", descriptor.manifest.display()))?;

    let mut servers = BTreeMap::<String, Value>::new();
    let mut diagnostics = Vec::new();
    let default_path = root.join(".mcp.json");
    if default_path.is_file() {
        merge_mcp_file(&root, &default_path, &mut servers, &mut diagnostics)?;
    }
    if let Some(spec) = manifest.get("mcpServers") {
        merge_mcp_spec(&root, spec, &mut servers, &mut diagnostics)?;
    }

    let mut entries = Vec::new();
    for (server_name, value) in servers {
        let object = value
            .as_object()
            .with_context(|| format!("plugin MCP server '{server_name}' must be an object"))?;
        // Legacy `addPluginScopeToServers` names plugin servers
        // `plugin:{plugin}:{server}`; `normalizeNameForMCP` then renders the
        // colons as underscores when the public tool name is built, so the
        // model sees `mcp__plugin_demo_fixture__fixture_echo`.
        let qualified = format!("plugin:{}:{}", descriptor.name, server_name);
        let mut scoped = value.clone();
        scoped
            .as_object_mut()
            .context("plugin MCP server must be an object")?
            .insert("name".into(), Value::String(qualified.clone()));
        let kind = object
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("stdio");
        let entry = match kind {
            "stdio" => {
                if object
                    .get("command")
                    .and_then(Value::as_str)
                    .is_none_or(|command| command.trim().is_empty())
                {
                    bail!(
                        "plugin {} MCP server '{}' must define a stdio command",
                        descriptor.name,
                        server_name
                    );
                }
                crate::mcp::McpServerEntry::Stdio(
                    serde_json::from_value(scoped).context("invalid plugin stdio MCP config")?,
                )
            }
            "http" => crate::mcp::McpServerEntry::Http(
                serde_json::from_value(scoped).context("invalid plugin HTTP MCP config")?,
            ),
            "sse" => crate::mcp::McpServerEntry::Sse(
                serde_json::from_value(scoped).context("invalid plugin SSE MCP config")?,
            ),
            other => bail!(
                "plugin {} MCP server '{}' uses unsupported transport '{}'",
                descriptor.name,
                server_name,
                other
            ),
        };
        entries.push(entry);
    }
    Ok((entries, diagnostics))
}

/// Stdio-only view of a plugin's MCP servers, retained for callers that have
/// not yet moved to [`load_plugin_mcp_servers`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn load_stdio_mcp_configs(
    descriptor: &PluginDescriptor,
) -> Result<Vec<crate::mcp::McpServerConfig>> {
    let mut configs = Vec::new();
    for entry in load_plugin_mcp_servers(descriptor)? {
        match entry {
            crate::mcp::McpServerEntry::Stdio(config) => configs.push(config),
            other => bail!(
                "plugin {} MCP server '{}' uses transport '{}'; use load_plugin_mcp_servers",
                descriptor.name,
                other.name(),
                other.transport_label()
            ),
        }
    }
    Ok(configs)
}

fn merge_mcp_spec(
    root: &Path,
    spec: &Value,
    servers: &mut BTreeMap<String, Value>,
    diagnostics: &mut Vec<PluginDiagnostic>,
) -> Result<()> {
    match spec {
        Value::String(path) => {
            // A `.mcpb`/`.dxt` URL is the only URL form legacy treats as
            // installable (`isMcpbSource`, `mcpbHandler.ts:79-82`); every
            // other remote URL stays an explicit error.
            if path.ends_with(".mcpb") || path.ends_with(".dxt") {
                return merge_mcp_bundle(root, path, servers, diagnostics);
            }
            if path.contains("://") {
                bail!("plugin MCP remote URL sources are unavailable: {path}");
            }
            let file = safe_plugin_path(root, path)?;
            merge_mcp_file(root, &file, servers, diagnostics)
        }
        Value::Array(items) => {
            for item in items {
                merge_mcp_spec(root, item, servers, diagnostics)?;
            }
            Ok(())
        }
        Value::Object(entries) => {
            for (name, value) in entries {
                servers.insert(name.clone(), value.clone());
            }
            Ok(())
        }
        _ => bail!("plugin mcpServers must be an object, array, or relative JSON path"),
    }
}

fn merge_mcp_file(
    root: &Path,
    path: &Path,
    servers: &mut BTreeMap<String, Value>,
    diagnostics: &mut Vec<PluginDiagnostic>,
) -> Result<()> {
    let path = path.canonicalize()?;
    if !path.starts_with(root) || !path.is_file() {
        bail!("plugin MCP config must be a file inside the plugin root");
    }
    let value: Value = serde_json::from_str(&read_text_with_limit(
        &path,
        MAX_PLUGIN_CONFIG_BYTES,
        "plugin MCP config",
    )?)
    .with_context(|| format!("invalid plugin MCP config {}", path.display()))?;
    let spec = value.get("mcpServers").unwrap_or(&value);
    merge_mcp_spec(root, spec, servers, diagnostics)
}

/// Merge one `.mcpb` / `.dxt` source. Legacy's `loadMcpServersFromMcpb`
/// (`mcpPluginIntegration.ts:34-124`) catches every failure for one bundle,
/// pushes a `PluginError` and returns `null`; this mirrors that radius: the
/// bundle contributes nothing and its siblings still load. A bundle whose
/// manifest declares required `user_config` returns legacy's `needs-config`
/// status, which is also a skip (the server is withheld until the user saves
/// the values) and not an error.
fn merge_mcp_bundle(
    root: &Path,
    source: &str,
    servers: &mut BTreeMap<String, Value>,
    diagnostics: &mut Vec<PluginDiagnostic>,
) -> Result<()> {
    match load_mcpb_bundle(root, source, None) {
        Ok(McpbBundleOutcome::Ready(bundle)) => {
            servers.insert(bundle.server_name, bundle.config);
        }
        Ok(McpbBundleOutcome::NeedsConfig(needs)) => {
            crate::log_debug(&needs.prompt_message(source));
        }
        Err(error) => diagnostics.push(mcpb_diagnostic(root, source, &error)),
    }
    Ok(())
}

fn mcpb_diagnostic(root: &Path, source: &str, error: &anyhow::Error) -> PluginDiagnostic {
    let message = error.to_string();
    PluginDiagnostic {
        path: root.join(source),
        field: "mcpServers".to_owned(),
        severity: PluginDiagnosticSeverity::Error,
        validation_error: Some(message.clone()),
        kind: Some(mcpb_failure_kind(source, &message)),
        message,
    }
}

/// `loadMcpServersFromMcpb`'s error classification (`mcpPluginIntegration.ts:95-123`):
/// a failed download, a manifest/configuration fault, or an extraction fault.
pub fn mcpb_failure_kind(source: &str, message: &str) -> PluginDiagnosticKind {
    let remote = source.starts_with("http://") || source.starts_with("https://");
    if remote && (message.contains("download") || message.contains("network")) {
        PluginDiagnosticKind::McpbDownloadFailed
    } else if message.contains("manifest") || message.contains("user configuration") {
        PluginDiagnosticKind::McpbInvalidManifest
    } else {
        PluginDiagnosticKind::McpbExtractFailed
    }
}

// ---------------------------------------------------------------------------
// MCPB / DXT plugin bundles — utils/plugins/mcpbHandler.ts, utils/dxt/*
// ---------------------------------------------------------------------------

/// Cache directory legacy keeps beside the plugin (`getMcpbCacheDir`,
/// `mcpbHandler.ts:100-102`). Extraction lands in
/// `<plugin>/.mcpb-cache/<sha256(source bytes)[:16]>`.
pub const MCPB_CACHE_DIR: &str = ".mcpb-cache";

/// Zip-bomb limits, verbatim from `unzipFile`'s `validateZipFile`
/// (`src/utils/dxt/zip.ts:7-13`). The compression-ratio check uses the whole
/// archive size as its denominator, exactly like legacy.
const MCPB_MAX_FILE_SIZE: u64 = 512 * 1024 * 1024;
const MCPB_MAX_TOTAL_SIZE: u64 = 1024 * 1024 * 1024;
const MCPB_MAX_FILE_COUNT: usize = 100_000;
const MCPB_MAX_COMPRESSION_RATIO: f64 = 50.0;
/// A whole archive larger than the total extraction budget cannot pass the
/// checks below, and reading it first would defeat the limit.
const MCPB_MAX_ARCHIVE_SIZE: u64 = MCPB_MAX_TOTAL_SIZE;
/// `manifest.json` is parsed and kept in memory; cap it separately from the
/// ordinary payload files.
const MCPB_MAX_MANIFEST_SIZE: usize = 4 * 1024 * 1024;
/// Marker written only after every archive entry has been extracted.
const MCPB_COMPLETE_MARKER: &str = ".mcpb-complete";

const ZIP_EOCD_SIGNATURE: u32 = 0x0605_4b50;
const ZIP_CENTRAL_SIGNATURE: u32 = 0x0201_4b50;
const ZIP_LOCAL_SIGNATURE: u32 = 0x0403_4b50;

/// A bundle whose manifest produced a runnable MCP server config.
#[derive(Clone, Debug, PartialEq)]
pub struct McpbLoadedBundle {
    /// `manifest.name`; legacy uses it as the MCP server name
    /// (`mcpPluginIntegration.ts:70`).
    pub server_name: String,
    pub manifest_version: String,
    /// The resolved `server.mcp_config` object (`command`/`args`/`env`).
    pub config: Value,
    pub extracted_path: PathBuf,
    pub content_hash: String,
}

/// Legacy's `McpbNeedsConfigResult` (`mcpbHandler.ts:50-58`). The prompt fields
/// are the `/plugin` UI's job (§8); this carries the data such a UI would need.
#[derive(Clone, Debug, PartialEq)]
pub struct McpbNeedsConfig {
    pub manifest_name: String,
    pub manifest_version: String,
    pub extracted_path: PathBuf,
    pub content_hash: String,
    /// `manifest.user_config`, unchanged.
    pub config_schema: Value,
    /// Values the caller supplied (legacy's `savedConfig || {}`; this entry
    /// point has no settings store, so a caller's values double as saved ones).
    pub existing_config: Value,
    /// `validateUserConfig` messages (`mcpbHandler.ts:346-408`).
    pub validation_errors: Vec<String>,
}

impl McpbNeedsConfig {
    /// The legacy log line a needs-config bundle emits
    /// (`mcpPluginIntegration.ts:55-61`): the server is withheld, not failed,
    /// and the user is pointed at the configure UI.
    pub fn prompt_message(&self, source: &str) -> String {
        format!(
            "MCPB {source} requires user configuration. User can configure via: /plugin → Manage plugins → {} → Configure",
            self.manifest_name
        )
    }
}

/// What [`load_mcpb_bundle`] found, mirroring `McpbLoadResult |
/// McpbNeedsConfigResult` (`mcpbHandler.ts:40-58`).
#[derive(Clone, Debug, PartialEq)]
pub enum McpbBundleOutcome {
    Ready(McpbLoadedBundle),
    NeedsConfig(McpbNeedsConfig),
}

/// One central-directory entry of the bundle archive.
///
/// The maker's `host_os` and `external_attributes` fields are not carried:
/// they only fed the Unix exec-bit restore, and Windows has no POSIX file mode
/// to set (legacy's `parseZipModes`, `src/utils/dxt/zip.ts:160-203`, is a
/// Unix-only concern).
struct BundleEntry {
    name: String,
    method: u16,
    flags: u16,
    /// Central-directory CRC-32 of the *uncompressed* payload. Legacy's
    /// `unzipFile` inflates through fflate, which verifies this field; the
    /// in-tree reader checks it too so a corrupted payload that still inflates
    /// to the declared length cannot be extracted as if it were intact.
    crc32: u32,
    compressed_size: u64,
    uncompressed_size: u64,
    local_header_offset: u64,
}

/// The network half of a remote `.mcpb` / `.dxt` source. Production is
/// [`ReqwestMcpbDownloadTransport`]; tests inject a recorder so no test bundle
/// is fetched from the network.
pub trait McpbDownloadTransport {
    fn download(&self, url: &str) -> Result<Vec<u8>>;
}

/// `axios.get(url, { timeout: 120000 })` (`mcpbHandler.ts:488-494`).
/// Remote executable bundles require HTTPS and never follow redirects so a
/// bundle URL cannot silently pivot to another origin; use local bundle files
/// for development.
const MCPB_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);

/// `axios.get(url, { responseType: 'arraybuffer' })`
/// (`mcpbHandler.ts:488-524`).
pub struct ReqwestMcpbDownloadTransport {
    client: reqwest::blocking::Client,
}

impl ReqwestMcpbDownloadTransport {
    pub fn new() -> Result<Self> {
        let client = reqwest::blocking::Client::builder()
            .timeout(MCPB_DOWNLOAD_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .https_only(true)
            .build()
            .context("could not create the MCPB download HTTP client")?;
        Ok(Self { client })
    }
}

impl McpbDownloadTransport for ReqwestMcpbDownloadTransport {
    fn download(&self, url: &str) -> Result<Vec<u8>> {
        validate_remote_mcpb_source(url)?;
        let response = self.client.get(url).send()?;
        let status = response.status();
        if status.is_redirection() {
            bail!("HTTP {status} redirect; redirects are not followed");
        }
        if !status.is_success() {
            bail!("HTTP {status}");
        }
        if response
            .content_length()
            .is_some_and(|length| length > MCPB_MAX_ARCHIVE_SIZE)
        {
            bail!(
                "MCPB download exceeds {} MiB",
                MCPB_MAX_ARCHIVE_SIZE / (1024 * 1024)
            );
        }
        read_all_limited(response, MCPB_MAX_ARCHIVE_SIZE)
    }
}

/// Local sources never download; reaching this transport is a wiring bug.
struct LocalOnlyMcpbTransport;

impl McpbDownloadTransport for LocalOnlyMcpbTransport {
    fn download(&self, url: &str) -> Result<Vec<u8>> {
        bail!("remote MCPB bundle sources are unavailable: {url}")
    }
}

/// Recognize both legacy HTTP schemes as remote sources so insecure HTTP is
/// rejected by the transport policy rather than interpreted as a local path.
fn is_remote_mcpb_source(source: &str) -> bool {
    source.starts_with("http://") || source.starts_with("https://")
}

fn validate_remote_mcpb_source(source: &str) -> Result<()> {
    let parsed = reqwest::Url::parse(source).context("invalid remote MCPB URL")?;
    if parsed.scheme() != "https" || parsed.host_str().is_none() {
        bail!("Remote MCPB bundles require HTTPS; use a local bundle file for development");
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("Remote MCPB URLs must not contain embedded credentials");
    }
    Ok(())
}

/// Port of `loadMcpbFile` (`mcpbHandler.ts:698-967`).
///
/// Local sources are read from the plugin root; HTTPS sources are downloaded
/// through [`McpbDownloadTransport`] into
/// `.mcpb-cache/<sha256(source)[:8]>.mcpb` with a metadata sidecar, so a second
/// load reuses the extraction without another request. Both paths validate the
/// ZIP, `manifest.json` and `server.mcp_config` before publishing
/// `.mcpb-cache/<content hash>` (a temp directory renamed into place, so an
/// interrupted extraction never looks complete).
///
/// Deliberate gaps, each with a legacy behaviour this CLI cannot reproduce:
/// * **Saved user config** — legacy merges `settings.pluginConfigs[id]
///   .mcpServers[server]` with secure storage (`loadMcpServerUserConfig`,
///   `:141-172`). The plugin loader has no config root in hand, so saved values
///   are only what `user_config` passes; without them a bundle with required
///   options returns [`McpbBundleOutcome::NeedsConfig`].
/// * **Cache metadata spelling** — legacy names the remote sidecar
///   `<md5(source)[:8]>.metadata.json` (`:104-113`); this build uses the
///   sha256 prefix instead because no md5 dependency is present. Local reuse is
///   content-addressed (same hash ⇒ same bytes), so it needs no sidecar.
///
/// CRC-32 fields are verified against the central directory, and every entry's
/// decompressed length must match its declared size.
pub fn load_mcpb_bundle(
    plugin_root: &Path,
    source: &str,
    user_config: Option<&Value>,
) -> Result<McpbBundleOutcome> {
    if is_remote_mcpb_source(source) {
        let transport = ReqwestMcpbDownloadTransport::new()?;
        load_mcpb_bundle_with_transport(plugin_root, source, user_config, false, &transport)
    } else {
        load_mcpb_bundle_with_transport(
            plugin_root,
            source,
            user_config,
            false,
            &LocalOnlyMcpbTransport,
        )
    }
}

/// [`load_mcpb_bundle`] with the download transport injected and legacy's
/// `forceConfigDialog` flag exposed. Tests pass a recorder (or a
/// never-download transport for the cache-hit path); production uses
/// [`ReqwestMcpbDownloadTransport`].
pub fn load_mcpb_bundle_with_transport(
    plugin_root: &Path,
    source: &str,
    user_config: Option<&Value>,
    force_config_dialog: bool,
    transport: &dyn McpbDownloadTransport,
) -> Result<McpbBundleOutcome> {
    let root = plugin_root
        .canonicalize()
        .with_context(|| format!("plugin root disappeared: {}", plugin_root.display()))?;
    let cache_dir = root.join(MCPB_CACHE_DIR);
    fs::create_dir_all(&cache_dir)
        .with_context(|| format!("could not create MCPB cache {}", cache_dir.display()))?;
    let (manifest, content_hash, extracted_path) = if is_remote_mcpb_source(source) {
        load_remote_mcpb_bundle(&cache_dir, source, transport)?
    } else {
        load_local_mcpb_bundle(&root, source)?
    };
    finish_mcpb_bundle(
        manifest,
        content_hash,
        extracted_path,
        user_config,
        force_config_dialog,
    )
}

fn load_local_mcpb_bundle(root: &Path, source: &str) -> Result<(Value, String, PathBuf)> {
    let path = mcpb_local_path(root, source)?;
    let metadata = fs::metadata(&path)
        .with_context(|| format!("could not stat MCPB file {}", path.display()))?;
    if metadata.len() > MCPB_MAX_ARCHIVE_SIZE {
        bail!(
            "MCPB file {} exceeds {} MiB",
            path.display(),
            MCPB_MAX_ARCHIVE_SIZE / (1024 * 1024)
        );
    }
    let archive = fs::File::open(&path)
        .with_context(|| format!("could not read MCPB file {}", path.display()))?;
    let archive = read_all_limited(archive, MCPB_MAX_ARCHIVE_SIZE)
        .with_context(|| format!("could not read MCPB file {}", path.display()))?;
    let content_hash = mcpb_content_hash(&archive);
    let entries = parse_zip_entries(&archive)?;
    validate_bundle_entries(&entries, archive.len())?;
    let manifest_entry = entries
        .iter()
        .find(|entry| entry.name == "manifest.json")
        .context("No manifest.json found in MCPB file")?;
    let manifest = parse_mcpb_manifest(&bundle_manifest_data(&archive, manifest_entry)?)?;
    let extracted_path = root.join(MCPB_CACHE_DIR).join(&content_hash);
    ensure_bundle_extracted(&archive, &entries, &extracted_path)?;
    // Legacy builds `extractPath` from the plain `plugin.path`; keeping the
    // canonical `\\?\` spelling would leak it into server argv/env through
    // `${__dirname}`.
    Ok((manifest, content_hash, plain_path(&extracted_path)))
}

fn load_remote_mcpb_bundle(
    cache_dir: &Path,
    source: &str,
    transport: &dyn McpbDownloadTransport,
) -> Result<(Value, String, PathBuf)> {
    // Enforce the source policy before cache lookup too: an old HTTP cache
    // must not retain an exception to the executable-bundle transport policy.
    validate_remote_mcpb_source(source)?;
    if let Some(metadata) = load_mcpb_metadata(cache_dir, source) {
        if let Some(cached) = load_cached_remote_bundle(cache_dir, source, &metadata) {
            return Ok(cached);
        }
        // A sidecar that fails these checks is stale or tampered with. Do not
        // trust it; refetch and overwrite it below.
        let _ = fs::remove_file(mcpb_metadata_path(cache_dir, source));
    }
    let archive = transport
        .download(source)
        .map_err(|error| anyhow::anyhow!("Failed to download MCPB file from {source}: {error}"))?;
    if archive.len() as u64 > MCPB_MAX_ARCHIVE_SIZE {
        bail!(
            "MCPB download from {source} exceeds {} MiB",
            MCPB_MAX_ARCHIVE_SIZE / (1024 * 1024)
        );
    }
    let download_path = cache_dir.join(format!("{}.mcpb", mcpb_source_hash(source)));
    crate::fs_atomic::write_atomic(&download_path, &archive, &WriteOptions::default())
        .with_context(|| format!("could not write MCPB download {}", download_path.display()))?;
    let content_hash = mcpb_content_hash(&archive);
    let entries = parse_zip_entries(&archive)?;
    validate_bundle_entries(&entries, archive.len())?;
    let manifest_entry = entries
        .iter()
        .find(|entry| entry.name == "manifest.json")
        .context("No manifest.json found in MCPB file")?;
    let manifest = parse_mcpb_manifest(&bundle_manifest_data(&archive, manifest_entry)?)?;
    let extracted_path = cache_dir.join(&content_hash);
    ensure_bundle_extracted(&archive, &entries, &extracted_path)?;
    save_mcpb_metadata(cache_dir, source, &content_hash, &extracted_path)?;
    Ok((manifest, content_hash, plain_path(&extracted_path)))
}

/// Read a URL-keyed cache entry only when every recorded value still agrees
/// with bytes under the plugin-owned cache directory.
fn load_cached_remote_bundle(
    cache_dir: &Path,
    source: &str,
    metadata: &Value,
) -> Option<(Value, String, PathBuf)> {
    if metadata.get("source").and_then(Value::as_str) != Some(source) {
        return None;
    }
    let content_hash = metadata.get("contentHash")?.as_str()?;
    if content_hash.len() != 16 || !content_hash.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return None;
    }
    let cache_root = cache_dir.canonicalize().ok()?;
    let recorded = PathBuf::from(metadata.get("extractedPath")?.as_str()?);
    let extracted = recorded.canonicalize().ok()?;
    if extracted.parent() != Some(cache_root.as_path())
        || extracted.file_name().and_then(|name| name.to_str()) != Some(content_hash)
        || fs::symlink_metadata(&recorded)
            .ok()?
            .file_type()
            .is_symlink()
    {
        return None;
    }
    let marker = read_text_with_limit(
        &extracted.join(MCPB_COMPLETE_MARKER),
        128,
        "MCPB completion marker",
    )
    .ok()?;
    if marker.trim() != content_hash {
        return None;
    }
    let download_path = cache_dir.join(format!("{}.mcpb", mcpb_source_hash(source)));
    let archive = fs::File::open(&download_path).ok()?;
    let archive = read_all_limited(archive, MCPB_MAX_ARCHIVE_SIZE).ok()?;
    if mcpb_content_hash(&archive) != content_hash {
        return None;
    }
    let entries = parse_zip_entries(&archive).ok()?;
    validate_bundle_entries(&entries, archive.len()).ok()?;
    let manifest_entry = entries.iter().find(|entry| entry.name == "manifest.json")?;
    let archive_manifest =
        parse_mcpb_manifest(&bundle_manifest_data(&archive, manifest_entry).ok()?).ok()?;
    let manifest_path = extracted.join("manifest.json");
    let metadata = fs::symlink_metadata(&manifest_path).ok()?;
    if !metadata.file_type().is_file() {
        return None;
    }
    let manifest_bytes =
        read_all_limited(fs::File::open(&manifest_path).ok()?, MCPB_MAX_ARCHIVE_SIZE).ok()?;
    let extracted_manifest = parse_mcpb_manifest(&manifest_bytes).ok()?;
    if archive_manifest != extracted_manifest {
        return None;
    }
    Some((
        archive_manifest,
        content_hash.to_owned(),
        plain_path(&extracted),
    ))
}

fn finish_mcpb_bundle(
    manifest: Value,
    content_hash: String,
    extension_path: PathBuf,
    user_config: Option<&Value>,
    force_config_dialog: bool,
) -> Result<McpbBundleOutcome> {
    let manifest_name = manifest
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let manifest_version = manifest
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if manifest.get("server").and_then(Value::as_object).is_none() {
        bail!("MCPB manifest for \"{manifest_name}\" does not define a server configuration");
    }

    if let Some(schema) = manifest
        .get("user_config")
        .and_then(Value::as_object)
        .filter(|schema| !schema.is_empty())
    {
        let provided = user_config
            .filter(|value| value.is_object())
            .cloned()
            .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
        let validation_errors = validate_mcpb_user_config(&provided, schema);
        if force_config_dialog || !validation_errors.is_empty() {
            return Ok(McpbBundleOutcome::NeedsConfig(McpbNeedsConfig {
                manifest_name,
                manifest_version,
                extracted_path: extension_path,
                content_hash,
                config_schema: Value::Object(schema.clone()),
                existing_config: provided,
                validation_errors,
            }));
        }
        let config = mcpb_server_config(&manifest, &extension_path, Some(&provided))?;
        return Ok(McpbBundleOutcome::Ready(McpbLoadedBundle {
            server_name: manifest_name,
            manifest_version,
            config,
            extracted_path: extension_path,
            content_hash,
        }));
    }

    let config = mcpb_server_config(&manifest, &extension_path, None)?;
    Ok(McpbBundleOutcome::Ready(McpbLoadedBundle {
        server_name: manifest_name,
        manifest_version,
        config,
        extracted_path: extension_path,
        content_hash,
    }))
}

/// Legacy's remote cache key: `<hash(source)[:8]>.metadata.json`
/// (`mcpbHandler.ts:104-113`), with sha256 replacing md5.
fn mcpb_source_hash(source: &str) -> String {
    let digest = Sha256::digest(source.as_bytes());
    format!("{digest:x}")[..8].to_owned()
}

fn mcpb_metadata_path(cache_dir: &Path, source: &str) -> PathBuf {
    cache_dir.join(format!("{}.metadata.json", mcpb_source_hash(source)))
}

fn load_mcpb_metadata(cache_dir: &Path, source: &str) -> Option<Value> {
    let text = read_text_with_limit(
        &mcpb_metadata_path(cache_dir, source),
        MAX_PLUGIN_CONFIG_BYTES,
        "plugin bundle metadata",
    )
    .ok()?;
    serde_json::from_str(&text).ok()
}

fn save_mcpb_metadata(
    cache_dir: &Path,
    source: &str,
    content_hash: &str,
    extracted_path: &Path,
) -> Result<()> {
    let cached_at = crate::attachments::now_iso8601();
    let metadata = serde_json::json!({
        "source": source,
        "contentHash": content_hash,
        "extractedPath": plain_path(extracted_path).to_string_lossy(),
        "cachedAt": cached_at,
        "lastChecked": cached_at,
    });
    let path = mcpb_metadata_path(cache_dir, source);
    write_atomic(&path, &serde_json::to_string_pretty(&metadata)?)
        .with_context(|| format!("could not save MCPB cache metadata {}", path.display()))
}

/// `join(pluginPath, source)` with the containment checks this module already
/// applies to plugin-relative paths. The missing-file message is legacy's
/// (`mcpbHandler.ts:824`).
fn mcpb_local_path(root: &Path, source: &str) -> Result<PathBuf> {
    if source.is_empty()
        || Path::new(source).is_absolute()
        || has_windows_drive_prefix(source)
        || source.split(['/', '\\']).any(|part| part == "..")
    {
        bail!("plugin path must be relative and stay inside the plugin root");
    }
    let joined = root.join(source);
    if !joined.is_file() {
        bail!("MCPB file not found: {}", joined.display());
    }
    let canonical = joined.canonicalize()?;
    if !canonical.starts_with(root) {
        bail!("plugin path escaped the plugin root");
    }
    Ok(canonical)
}

fn has_windows_drive_prefix(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// Read at most `limit` bytes, rejecting a stream that tries to produce more.
fn read_all_limited(mut reader: impl Read, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .by_ref()
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .context("could not read bundle stream")?;
    if bytes.len() as u64 > limit {
        bail!(
            "bundle exceeds the {} MiB size limit",
            limit / (1024 * 1024)
        );
    }
    Ok(bytes)
}

/// `mcpbHandler.ts:93-95`: sha256 hex, first 16 characters.
fn mcpb_content_hash(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    format!("{digest:x}")[..16].to_owned()
}

fn zip_bytes<const N: usize>(data: &[u8], offset: usize) -> Result<[u8; N]> {
    let end = offset
        .checked_add(N)
        .context("invalid ZIP: offset overflow")?;
    data.get(offset..end)
        .and_then(|bytes| bytes.try_into().ok())
        .context("invalid ZIP: truncated structure")
}

fn zip_u16(data: &[u8], offset: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(zip_bytes(data, offset)?))
}

fn zip_u32(data: &[u8], offset: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(zip_bytes(data, offset)?))
}

/// Walk the central directory. This is the same record legacy's
/// `parseZipModes` reads (`src/utils/dxt/zip.ts:160-203`), extended to carry
/// what extraction needs (method, sizes, local-header offset).
fn parse_zip_entries(data: &[u8]) -> Result<Vec<BundleEntry>> {
    if data.len() < 22 {
        bail!("invalid ZIP: file is too short to hold an end-of-central-directory record");
    }
    let mut eocd = None;
    let mut cursor = data.len() - 22;
    let floor = data.len().saturating_sub(22 + 0xffff);
    loop {
        if zip_u32(data, cursor)? == ZIP_EOCD_SIGNATURE {
            eocd = Some(cursor);
            break;
        }
        if cursor == floor {
            break;
        }
        cursor -= 1;
    }
    let eocd = eocd.context("invalid ZIP: end of central directory not found")?;
    let entry_count = zip_u16(data, eocd + 10)? as usize;
    let directory_offset = zip_u32(data, eocd + 16)? as u64;
    let directory_size = zip_u32(data, eocd + 12)? as u64;
    if entry_count == usize::from(u16::MAX)
        || directory_offset == u64::from(u32::MAX)
        || directory_size == u64::from(u32::MAX)
    {
        bail!("invalid ZIP: ZIP64 archives are unavailable");
    }
    let mut offset = directory_offset as usize;
    let mut entries = Vec::with_capacity(entry_count.min(1024));
    for _ in 0..entry_count {
        if zip_u32(data, offset)? != ZIP_CENTRAL_SIGNATURE {
            bail!("invalid ZIP: bad central directory entry");
        }
        let flags = zip_u16(data, offset + 8)?;
        let method = zip_u16(data, offset + 10)?;
        let crc32 = zip_u32(data, offset + 16)?;
        let compressed_size = u64::from(zip_u32(data, offset + 20)?);
        let uncompressed_size = u64::from(zip_u32(data, offset + 24)?);
        let name_len = zip_u16(data, offset + 28)? as usize;
        let extra_len = zip_u16(data, offset + 30)? as usize;
        let comment_len = zip_u16(data, offset + 32)? as usize;
        let local_header_offset = u64::from(zip_u32(data, offset + 42)?);
        if compressed_size == u64::from(u32::MAX)
            || uncompressed_size == u64::from(u32::MAX)
            || local_header_offset == u64::from(u32::MAX)
        {
            bail!("invalid ZIP: ZIP64 archives are unavailable");
        }
        let name_start = offset
            .checked_add(46)
            .context("invalid ZIP: central directory offset overflow")?;
        let name_end = name_start
            .checked_add(name_len)
            .context("invalid ZIP: central directory name overflow")?;
        let name = data
            .get(name_start..name_end)
            .context("invalid ZIP: truncated central directory name")?;
        let name = std::str::from_utf8(name)
            .context("invalid ZIP: entry name is not valid UTF-8")?
            .to_owned();
        entries.push(BundleEntry {
            name,
            method,
            flags,
            crc32,
            compressed_size,
            uncompressed_size,
            local_header_offset,
        });
        offset = name_end
            .checked_add(extra_len)
            .and_then(|next| next.checked_add(comment_len))
            .context("invalid ZIP: central directory entry overflow")?;
    }
    Ok(entries)
}

/// `validateZipFile` (`src/utils/dxt/zip.ts:63-102`) plus the path-safety rule
/// `isPathSafe` applies (`:44-58`). Every entry is checked before the first byte
/// is written, so a zip-slip archive leaves no partial extraction behind.
fn validate_bundle_entries(entries: &[BundleEntry], archive_len: usize) -> Result<()> {
    let mut total_uncompressed = 0u64;
    let mut names = ZipEntryIndex::default();
    for (index, entry) in entries.iter().enumerate() {
        if index + 1 > MCPB_MAX_FILE_COUNT {
            bail!(
                "Archive contains too many files: {} (max: {MCPB_MAX_FILE_COUNT})",
                index + 1
            );
        }
        let parts = match zip_entry_parts(&entry.name) {
            Some(parts) => parts,
            None => bail!(
                "Unsafe file path detected: \"{}\". Path traversal, absolute paths, Windows reserved device names, alternate data streams, control characters, and trailing dots/spaces are not allowed.",
                entry.name
            ),
        };
        // A root-ish directory entry (`./`, `dir/.`) has no components and is
        // skipped by every extractor; it cannot collide with anything.
        if !parts.is_empty() {
            names.insert(
                &entry.name,
                &parts,
                entry.name.ends_with('/') || entry.name.ends_with('\\'),
            )?;
        }
        if entry.flags & 0x1 != 0 {
            bail!(
                "invalid ZIP: encrypted entry \"{}\" is unsupported",
                entry.name
            );
        }
        if entry.method != 0 && entry.method != 8 {
            bail!(
                "invalid ZIP: entry \"{}\" uses unsupported compression method {}",
                entry.name,
                entry.method
            );
        }
        if entry.uncompressed_size > MCPB_MAX_FILE_SIZE {
            bail!(
                "File \"{}\" is too large: {}MB (max: {}MB)",
                entry.name,
                entry.uncompressed_size.div_ceil(1024 * 1024),
                MCPB_MAX_FILE_SIZE / (1024 * 1024)
            );
        }
        total_uncompressed = total_uncompressed.saturating_add(entry.uncompressed_size);
        if total_uncompressed > MCPB_MAX_TOTAL_SIZE {
            bail!(
                "Archive total size is too large: {}MB (max: {}MB)",
                total_uncompressed.div_ceil(1024 * 1024),
                MCPB_MAX_TOTAL_SIZE / (1024 * 1024)
            );
        }
        let ratio = total_uncompressed as f64 / archive_len.max(1) as f64;
        if ratio > MCPB_MAX_COMPRESSION_RATIO {
            bail!(
                "Suspicious compression ratio detected: {ratio:.1}:1 (max: {}:1). This may be a zip bomb.",
                MCPB_MAX_COMPRESSION_RATIO as u64
            );
        }
    }
    Ok(())
}

/// Split one archive entry into normalized path components, or `None` when the
/// name is unsafe to extract on Windows.
///
/// Legacy's `isPathSafe` (`zip.ts:44-58`) rejects traversal, absolute paths and
/// drive-relative names. This adds the Windows-only hazards a POSIX zip reader
/// does not have to care about:
///
/// * device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`-`COM9`, `LPT1`-`LPT9`),
///   case-insensitively and before the first dot (`CON.txt` still names CON),
///   including the `COM¹`/`COM²`/`COM³`/`LPT¹`/`LPT²`/`LPT³` spellings Windows
///   treats as digits;
/// * `:` anywhere (NTFS alternate data streams and drive-relative spellings);
/// * control characters, including NUL;
/// * components ending in `.` or ` `, which Windows silently strips so
///   `evil.txt.` would overwrite `evil.txt`.
///
/// `.` components are dropped and both separators are accepted, so callers all
/// see the same component list extraction will use. An entry made only of
/// separators/`.` yields an empty vector: it is a root-ish directory entry that
/// extractors skip.
fn zip_entry_parts(name: &str) -> Option<Vec<String>> {
    if name.is_empty()
        || name.starts_with('/')
        || name.starts_with('\\')
        || Path::new(name).is_absolute()
        || has_windows_drive_prefix(name)
    {
        return None;
    }
    let mut parts = Vec::new();
    for part in name.split(['/', '\\']) {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." || !zip_component_is_safe(part) {
            return None;
        }
        parts.push(part.to_owned());
    }
    Some(parts)
}

/// One path component, checked against the Windows filename rules that make a
/// zip entry resolve somewhere other than the name it declares.
fn zip_component_is_safe(part: &str) -> bool {
    if part.ends_with('.') || part.ends_with(' ') {
        return false;
    }
    if part.chars().any(|ch| ch.is_control() || ch == ':') {
        return false;
    }
    !is_windows_device_name(part)
}

/// `CON`/`PRN`/`AUX`/`NUL` and `COM`/`LPT` followed by 1-9 (or the superscript
/// ¹/²/³, which Windows also accepts). The check is on the stem before the
/// first dot because `CON.txt` still opens the CON device.
fn is_windows_device_name(component: &str) -> bool {
    let stem = component.split('.').next().unwrap_or(component);
    let stem = stem.trim_end_matches(|ch| ch == ' ' || ch == '.');
    let upper = stem.to_ascii_uppercase();
    matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CLOCK$")
        || upper
            .strip_prefix("COM")
            .or_else(|| upper.strip_prefix("LPT"))
            .is_some_and(|rest| {
                matches!(
                    rest,
                    "1" | "2"
                        | "3"
                        | "4"
                        | "5"
                        | "6"
                        | "7"
                        | "8"
                        | "9"
                        | "\u{00b9}"
                        | "\u{00b2}"
                        | "\u{00b3}"
                )
            })
}

/// Case-insensitive, separator-normalized view of the archive's names.
///
/// `explicit` records the type an entry declared (true = it ended in a
/// separator, so it is a directory entry); `implied_directories` accumulates
/// every strict prefix of a processed path, which is what catches a later file
/// that claims a name an earlier entry already used as a directory.
#[derive(Default)]
struct ZipEntryIndex {
    explicit: HashMap<String, bool>,
    implied_directories: HashSet<String>,
}

impl ZipEntryIndex {
    fn insert(&mut self, original: &str, parts: &[String], is_directory: bool) -> Result<()> {
        let key = parts
            .iter()
            .map(|part| part.to_lowercase())
            .collect::<Vec<_>>()
            .join("/");
        if let Some(&existing_is_directory) = self.explicit.get(&key) {
            let kind = if existing_is_directory {
                "directory"
            } else {
                "file"
            };
            if existing_is_directory == is_directory {
                bail!(
                    "Unsafe file path detected: \"{original}\". Duplicate entry after case-insensitive path normalization (normalized \"{key}\")."
                );
            }
            bail!(
                "Unsafe file path detected: \"{original}\". Entry is both a file and a directory after case-insensitive path normalization (first seen as a {kind}, normalized \"{key}\")."
            );
        }
        if !is_directory && self.implied_directories.contains(&key) {
            bail!(
                "Unsafe file path detected: \"{original}\". A file cannot also be a directory prefix of another entry (normalized \"{key}\")."
            );
        }
        let prefixes = proper_path_prefixes(&key);
        for prefix in &prefixes {
            if self.explicit.get(prefix) == Some(&false) {
                bail!(
                    "Unsafe file path detected: \"{original}\". Entry traverses through the file \"{prefix}\"."
                );
            }
        }
        self.explicit.insert(key.clone(), is_directory);
        if is_directory {
            self.implied_directories.insert(key);
        }
        self.implied_directories.extend(prefixes);
        Ok(())
    }
}

/// Every proper directory prefix of a normalized `a/b/c` key: `a`, `a/b`.
fn proper_path_prefixes(key: &str) -> Vec<String> {
    let mut prefixes = Vec::new();
    let mut search_from = 0;
    while let Some(offset) = key[search_from..].find('/') {
        let boundary = search_from + offset;
        prefixes.push(key[..boundary].to_owned());
        search_from = boundary + 1;
    }
    prefixes
}

/// Inflate (method 8) or copy (method 0) one entry. The output is capped at the
/// declared uncompressed size plus one byte, so a lying header cannot make the
/// reader allocate more than the size the limits above approved.
fn bundle_entry_data(archive: &[u8], entry: &BundleEntry) -> Result<Vec<u8>> {
    let local = entry.local_header_offset as usize;
    if zip_u32(archive, local)? != ZIP_LOCAL_SIGNATURE {
        bail!("invalid ZIP: bad local header for \"{}\"", entry.name);
    }
    let name_len = zip_u16(archive, local + 26)? as usize;
    let extra_len = zip_u16(archive, local + 28)? as usize;
    let data_start = local
        .checked_add(30)
        .and_then(|start| start.checked_add(name_len))
        .and_then(|start| start.checked_add(extra_len))
        .context("invalid ZIP: local header offset overflow")?;
    let data_end = data_start
        .checked_add(entry.compressed_size as usize)
        .context("invalid ZIP: entry size overflow")?;
    let raw = archive
        .get(data_start..data_end)
        .with_context(|| format!("invalid ZIP: truncated data for \"{}\"", entry.name))?;
    let output = match entry.method {
        0 => raw.to_vec(),
        8 => {
            let mut decoder = flate2::read::DeflateDecoder::new(raw);
            let mut limited = decoder.by_ref().take(entry.uncompressed_size + 1);
            let mut output = Vec::with_capacity(entry.uncompressed_size.min(1 << 20) as usize);
            limited
                .read_to_end(&mut output)
                .with_context(|| format!("invalid ZIP: could not inflate \"{}\"", entry.name))?;
            output
        }
        other => bail!(
            "invalid ZIP: entry \"{}\" uses unsupported compression method {other}",
            entry.name
        ),
    };
    if output.len() as u64 != entry.uncompressed_size {
        bail!(
            "invalid ZIP: entry \"{}\" declared {} bytes but decoded {}",
            entry.name,
            entry.uncompressed_size,
            output.len()
        );
    }
    let actual = crc32_ieee(&output);
    if actual != entry.crc32 {
        bail!(
            "invalid ZIP: entry \"{}\" failed its CRC-32 check (central directory {:08x}, decoded {actual:08x})",
            entry.name,
            entry.crc32
        );
    }
    Ok(output)
}

fn bundle_manifest_data(archive: &[u8], entry: &BundleEntry) -> Result<Vec<u8>> {
    if entry.uncompressed_size > MCPB_MAX_MANIFEST_SIZE as u64 {
        bail!(
            "MCPB manifest.json exceeds {} MiB",
            MCPB_MAX_MANIFEST_SIZE / (1024 * 1024)
        );
    }
    bundle_entry_data(archive, entry)
}

/// CRC-32 (IEEE 802.3, reflected polynomial `0xEDB88320`), the checksum a ZIP
/// central directory carries. `zipped` bytes are hashed as the standard
/// `crc32("123456789") == 0xcbf43926` vector requires.
const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut index = 0;
    while index < 256 {
        let mut value = index as u32;
        let mut bit = 0;
        while bit < 8 {
            value = if value & 1 != 0 {
                (value >> 1) ^ 0xEDB8_8320
            } else {
                value >> 1
            };
            bit += 1;
        }
        table[index] = value;
        index += 1;
    }
    table
};

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc = (crc >> 8) ^ CRC32_TABLE[((crc ^ u32::from(byte)) & 0xFF) as usize];
    }
    crc ^ 0xFFFF_FFFF
}

/// Publish the extracted tree at `extract_dir`, reusing a complete earlier
/// extraction (same content hash ⇒ same bytes). The temp directory lives beside
/// the destination so the publish is a same-volume rename.
fn ensure_bundle_extracted(
    archive: &[u8],
    entries: &[BundleEntry],
    extract_dir: &Path,
) -> Result<()> {
    let marker = mcpb_content_hash(archive);
    // A real directory (not a symlink to one) holding the manifest marker is a
    // completed extraction. Checking the link itself keeps a planted symlink
    // from being adopted as the published tree.
    let complete_extraction = || {
        let Ok(metadata) = fs::symlink_metadata(extract_dir) else {
            return false;
        };
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return false;
        }
        let manifest = fs::symlink_metadata(extract_dir.join("manifest.json"))
            .is_ok_and(|metadata| metadata.file_type().is_file());
        let marker_matches = read_text_with_limit(
            &extract_dir.join(MCPB_COMPLETE_MARKER),
            128,
            "MCPB completion marker",
        )
        .is_ok_and(|value| value.trim() == marker.as_str());
        manifest && marker_matches
    };
    if complete_extraction() {
        return Ok(());
    }
    let cache_dir = extract_dir
        .parent()
        .context("MCPB cache path has no parent")?;
    fs::create_dir_all(cache_dir)?;
    let staging = tempfile::Builder::new()
        .prefix(".mcpb-extract-")
        .tempdir_in(cache_dir)
        .context("could not stage MCPB extraction")?;
    extract_bundle_entries(archive, entries, staging.path())?;
    fs::write(staging.path().join(MCPB_COMPLETE_MARKER), &marker)
        .context("could not mark the MCPB extraction complete")?;
    // Publish. A concurrent extractor of the same content hash may win the
    // rename; its tree is byte-identical, so adopting it is correct. An
    // incomplete directory (an interrupted earlier extraction) is removed and
    // the rename retried; a symlink at the hash path is unlinked, never
    // followed, so its target cannot be emptied.
    // Bounded so a genuinely un-renamable destination (permissions, an open
    // handle) still fails promptly instead of spinning.
    let deadline = std::time::Instant::now() + Duration::from_millis(250);
    let last_error = loop {
        if complete_extraction() {
            return Ok(());
        }
        // `symlink_metadata` inspects the link itself (and also catches a
        // dangling link, which `exists` reports as absent). A link is unlinked
        // rather than recursed into, so its target is never emptied.
        match fs::symlink_metadata(extract_dir) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                // Windows needs RemoveDirectory for a directory reparse point;
                // Unix needs unlink. Try both without following the link.
                let _ = fs::remove_dir(extract_dir).or_else(|_| fs::remove_file(extract_dir));
            }
            Ok(metadata) if metadata.is_dir() => {
                let _ = fs::remove_dir_all(extract_dir);
            }
            Ok(_) => {
                let _ = fs::remove_file(extract_dir);
            }
            Err(_) => {}
        }
        match fs::rename(staging.path(), extract_dir) {
            Ok(()) => return Ok(()),
            Err(error) => {
                if complete_extraction() {
                    return Ok(());
                }
                if std::time::Instant::now() >= deadline {
                    break error;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    };
    Err(last_error).with_context(|| {
        format!(
            "could not publish MCPB extraction {}",
            extract_dir.display()
        )
    })
}

/// Port of `extractMcpbContents` (`mcpbHandler.ts:550-617`): directory entries
/// are skipped and parent directories are created implicitly. Legacy restores
/// the `+x` bit from a Unix-made central directory (`parseZipModes`,
/// `src/utils/dxt/zip.ts:160-203`) and tolerates the permission error
/// (`:600-605`); Windows has no POSIX mode, so the bytes are written and the
/// archive's mode bits are ignored. The zip-slip and size guards still run
/// before the first write.
fn extract_bundle_entries(
    archive: &[u8],
    entries: &[BundleEntry],
    destination: &Path,
) -> Result<()> {
    for entry in entries {
        if entry.name.ends_with('/') || entry.name.ends_with('\\') {
            continue;
        }
        let mut relative = PathBuf::new();
        for part in entry.name.split(['/', '\\']) {
            if part.is_empty() || part == "." {
                continue;
            }
            relative.push(part);
        }
        if relative.as_os_str().is_empty() {
            continue;
        }
        let target = destination.join(&relative);
        if !target.starts_with(destination) {
            bail!(
                "Unsafe file path detected: \"{}\". Path traversal or absolute paths are not allowed.",
                entry.name
            );
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&target, bundle_entry_data(archive, entry)?)?;
    }
    Ok(())
}

/// `parseAndValidateManifestFromBytes` (`src/utils/dxt/helpers.ts:56-61`) plus
/// the subset of `McpbManifestSchema` (v0.1-v0.4) that decides whether a bundle
/// can become a server: every supported version requires the same
/// `name`/`version`/`description`/`author.name`/`server` fields. The messages
/// follow zod's `field: message` flattening so the prefix stays
/// `Invalid manifest: …` (`helpers.ts:20-31`).
fn parse_mcpb_manifest(bytes: &[u8]) -> Result<Value> {
    if bytes.len() > MCPB_MAX_MANIFEST_SIZE {
        bail!(
            "MCPB manifest.json exceeds {} MiB",
            MCPB_MAX_MANIFEST_SIZE / (1024 * 1024)
        );
    }
    let text = std::str::from_utf8(bytes).context("MCPB manifest.json must be UTF-8")?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let manifest: Value = serde_json::from_str(text)
        .map_err(|error| anyhow::anyhow!("Invalid JSON in manifest.json: {error}"))?;
    validate_mcpb_manifest(&manifest)?;
    Ok(manifest)
}

fn validate_mcpb_manifest(manifest: &Value) -> Result<()> {
    let Some(object) = manifest.as_object() else {
        bail!("Invalid manifest: expected an object");
    };
    let mut problems = Vec::new();
    if let Some(version) = object
        .get("manifest_version")
        .or_else(|| object.get("dxt_version"))
    {
        if !matches!(version.as_str(), Some("0.1" | "0.2" | "0.3" | "0.4")) {
            problems.push("manifest_version: Invalid manifest version".to_owned());
        }
    }
    for field in ["name", "version", "description"] {
        if object
            .get(field)
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            problems.push(format!("{field}: Required"));
        }
    }
    match object.get("author").and_then(Value::as_object) {
        Some(author) => {
            if author
                .get("name")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
            {
                problems.push("author.name: Required".to_owned());
            }
        }
        None => problems.push("author: Required".to_owned()),
    }
    match object.get("server").and_then(Value::as_object) {
        Some(server) => {
            match server.get("type").and_then(Value::as_str) {
                Some("python" | "node" | "binary") => {}
                Some(_) => problems.push("server.type: Invalid enum value".to_owned()),
                None => problems.push("server.type: Required".to_owned()),
            }
            if server
                .get("entry_point")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
            {
                problems.push("server.entry_point: Required".to_owned());
            }
            validate_mcpb_mcp_config(server.get("mcp_config"), &mut problems);
        }
        None => problems.push("server: Required".to_owned()),
    }
    if let Some(user_config) = object.get("user_config") {
        match user_config.as_object() {
            Some(schema) => validate_mcpb_config_schema(schema, &mut problems),
            None => problems.push("user_config: Expected an object".to_owned()),
        }
    }
    if problems.is_empty() {
        return Ok(());
    }
    bail!("Invalid manifest: {}", problems.join("; "))
}

fn validate_mcpb_mcp_config(value: Option<&Value>, problems: &mut Vec<String>) {
    let Some(config) = value.and_then(Value::as_object) else {
        problems.push("server.mcp_config: Required".to_owned());
        return;
    };
    if config
        .get("command")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        problems.push("server.mcp_config.command: Required".to_owned());
    }
    if let Some(args) = config.get("args") {
        let valid = args
            .as_array()
            .is_some_and(|args| args.iter().all(Value::is_string));
        if !valid {
            problems.push("server.mcp_config.args: Expected an array of strings".to_owned());
        }
    }
    if let Some(env) = config.get("env") {
        let valid = env
            .as_object()
            .is_some_and(|env| env.values().all(Value::is_string));
        if !valid {
            problems.push("server.mcp_config.env: Expected an object of strings".to_owned());
        }
    }
}

fn validate_mcpb_config_schema(
    schema: &serde_json::Map<String, Value>,
    problems: &mut Vec<String>,
) {
    for (key, option) in schema {
        let Some(option) = option.as_object() else {
            problems.push(format!("user_config.{key}: Expected an object"));
            continue;
        };
        if !matches!(
            option.get("type").and_then(Value::as_str),
            Some("string" | "number" | "boolean" | "directory" | "file")
        ) {
            problems.push(format!("user_config.{key}.type: Invalid enum value"));
        }
        for field in ["title", "description"] {
            if option.get(field).and_then(Value::as_str).is_none() {
                problems.push(format!("user_config.{key}.{field}: Required"));
            }
        }
    }
}

/// Port of `validateUserConfig` (`mcpbHandler.ts:346-408`), including its
/// "absent" test (`undefined` or `''`, so JSON `null` falls through to the type
/// check) and its message wording.
fn validate_mcpb_user_config(
    values: &Value,
    schema: &serde_json::Map<String, Value>,
) -> Vec<String> {
    let empty = serde_json::Map::new();
    let values = values.as_object().unwrap_or(&empty);
    let mut errors = Vec::new();
    for (key, field) in schema {
        let Some(field) = field.as_object() else {
            continue;
        };
        let title = field.get("title").and_then(Value::as_str).unwrap_or(key);
        let value = values.get(key);
        let absent = match value {
            None => true,
            Some(Value::String(text)) => text.is_empty(),
            Some(_) => false,
        };
        if field.get("required").and_then(Value::as_bool) == Some(true) && absent {
            errors.push(format!("{title} is required but not provided"));
            continue;
        }
        if absent {
            continue;
        }
        let value = value.expect("absent handled above");
        match field.get("type").and_then(Value::as_str).unwrap_or("") {
            "string" => {
                if let Some(items) = value.as_array() {
                    if field.get("multiple").and_then(Value::as_bool) != Some(true) {
                        errors.push(format!("{title} must be a string, not an array"));
                    } else if !items.iter().all(Value::is_string) {
                        errors.push(format!("{title} must be an array of strings"));
                    }
                } else if !value.is_string() {
                    errors.push(format!("{title} must be a string"));
                }
            }
            "number" => match value.as_f64() {
                Some(number) => {
                    if let Some(min) = field.get("min").and_then(Value::as_f64) {
                        if number < min {
                            errors.push(format!("{title} must be at least {min}"));
                        }
                    }
                    if let Some(max) = field.get("max").and_then(Value::as_f64) {
                        if number > max {
                            errors.push(format!("{title} must be at most {max}"));
                        }
                    }
                }
                None => errors.push(format!("{title} must be a number")),
            },
            "boolean" => {
                if !value.is_boolean() {
                    errors.push(format!("{title} must be a boolean"));
                }
            }
            "file" | "directory" => {
                if !value.is_string() {
                    errors.push(format!("{title} must be a path string"));
                }
            }
            _ => {}
        }
    }
    errors
}

/// Port of `getMcpConfigForManifest` (`@anthropic-ai/mcpb`
/// `dist/shared/config.js:69-131`): base `mcp_config`, then the current
/// platform's `platform_overrides`, then `${…}` substitution. Legacy passes
/// `pathSeparator: '/'` (`mcpbHandler.ts:421-427`), so both `${pathSeparator}`
/// and `${/}` resolve to `/` regardless of host.
fn mcpb_server_config(
    manifest: &Value,
    extension_path: &Path,
    provided_user_config: Option<&Value>,
) -> Result<Value> {
    let name = manifest
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some(mcp_config) = manifest
        .get("server")
        .and_then(|server| server.get("mcp_config"))
        .and_then(Value::as_object)
    else {
        bail!("Failed to generate MCP server configuration from manifest \"{name}\"");
    };
    let mut fields = serde_json::Map::new();
    for field in ["command", "args", "env"] {
        if let Some(value) = mcp_config.get(field) {
            fields.insert(field.to_owned(), value.clone());
        }
    }
    if let Some(overrides) = mcp_config
        .get("platform_overrides")
        .and_then(Value::as_object)
    {
        if let Some(overrides) = overrides.get(mcpb_platform()).and_then(Value::as_object) {
            for field in ["command", "args", "env"] {
                if let Some(value) = overrides.get(field) {
                    fields.insert(field.to_owned(), value.clone());
                }
            }
        }
    }
    let variables = mcpb_variables(
        extension_path,
        manifest.get("user_config").and_then(Value::as_object),
        provided_user_config,
    );
    Ok(replace_mcpb_variables(&Value::Object(fields), &variables))
}

/// `process.platform` spelling used by `platform_overrides`. This build targets
/// Windows only, so legacy's `win32` overrides are always the ones selected
/// (`dist/shared/config.js:69-131`).
fn mcpb_platform() -> &'static str {
    "win32"
}

/// `getSystemDirectories` (`src/utils/systemDirectories.ts:27-74`) for the
/// Windows-only build: `USERPROFILE` when set, else the home directory.
fn mcpb_system_directories() -> [(&'static str, String); 4] {
    let home = dirs::home_dir().unwrap_or_default();
    mcpb_system_directories_from(&home, std::env::var_os("USERPROFILE").map(PathBuf::from))
}

/// Legacy's Windows branch (`systemDirectories.ts:35-45`): folder paths hang off
/// `USERPROFILE || homedir()` so localized folder names still resolve, while
/// `HOME` itself stays the home directory. An empty `USERPROFILE` is falsy in
/// JS and falls back to the home directory.
fn mcpb_system_directories_from(
    home: &Path,
    user_profile: Option<PathBuf>,
) -> [(&'static str, String); 4] {
    let base = user_profile
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| home.to_path_buf());
    [
        ("HOME", home.to_string_lossy().into_owned()),
        (
            "DESKTOP",
            base.join("Desktop").to_string_lossy().into_owned(),
        ),
        (
            "DOCUMENTS",
            base.join("Documents").to_string_lossy().into_owned(),
        ),
        (
            "DOWNLOADS",
            base.join("Downloads").to_string_lossy().into_owned(),
        ),
    ]
}

/// Variables `replaceVariables` sees: `__dirname`, `pathSeparator`, `/`, the
/// four system directories, then `user_config.*` merged from schema defaults
/// and the caller's values (`config.js:91-127`).
fn mcpb_variables(
    extension_path: &Path,
    schema: Option<&serde_json::Map<String, Value>>,
    provided: Option<&Value>,
) -> Vec<(String, Value)> {
    let mut variables: Vec<(String, Value)> = vec![
        (
            "__dirname".to_owned(),
            Value::String(extension_path.to_string_lossy().into_owned()),
        ),
        ("pathSeparator".to_owned(), Value::String("/".to_owned())),
        ("/".to_owned(), Value::String("/".to_owned())),
    ];
    for (name, path) in mcpb_system_directories() {
        variables.push((name.to_owned(), Value::String(path)));
    }
    let mut merged = serde_json::Map::new();
    if let Some(schema) = schema {
        for (key, option) in schema {
            if let Some(default) = option.get("default") {
                merged.insert(key.clone(), default.clone());
            }
        }
    }
    if let Some(Value::Object(provided)) = provided {
        for (key, value) in provided {
            merged.insert(key.clone(), value.clone());
        }
    }
    for (key, value) in merged {
        let converted = match value {
            Value::Array(items) => Value::Array(
                items
                    .iter()
                    .map(|item| Value::String(mcpb_js_string(item)))
                    .collect(),
            ),
            Value::Bool(flag) => Value::String(if flag { "true" } else { "false" }.to_owned()),
            other => Value::String(mcpb_js_string(&other)),
        };
        variables.push((format!("user_config.{key}"), converted));
    }
    variables
}

/// `String(value)` for the scalar shapes a `user_config` default/value admits.
fn mcpb_js_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "null".to_owned(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => number.to_string(),
        Value::Array(items) => items
            .iter()
            .map(mcpb_js_string)
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_owned(),
    }
}

/// Port of `replaceVariables` (`config.js:12-68`). An array element that is
/// exactly `${user_config.KEY}` expands inline when the value is an array; a
/// missing or empty-string/empty-array replacement keeps the literal reference
/// (JS truthiness at `config.js:38`).
fn replace_mcpb_variables(value: &Value, variables: &[(String, Value)]) -> Value {
    match value {
        Value::String(text) => {
            let mut resolved = text.clone();
            for (key, replacement) in variables {
                let pattern = format!("${{{key}}}");
                if !resolved.contains(&pattern) {
                    continue;
                }
                if let Value::String(replacement) = replacement {
                    resolved = resolved.replace(&pattern, replacement);
                }
            }
            Value::String(resolved)
        }
        Value::Array(items) => {
            let mut resolved = Vec::with_capacity(items.len());
            for item in items {
                if let Some(key) = array_variable_key(item) {
                    if let Some((_, replacement)) = variables.iter().find(|(name, _)| name == key) {
                        match replacement {
                            Value::Array(values) if !values.is_empty() => {
                                resolved.extend(values.iter().cloned());
                                continue;
                            }
                            Value::String(text) if !text.is_empty() => {
                                resolved.push(Value::String(text.clone()));
                                continue;
                            }
                            _ => {}
                        }
                    }
                }
                resolved.push(replace_mcpb_variables(item, variables));
            }
            Value::Array(resolved)
        }
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), replace_mcpb_variables(value, variables)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn array_variable_key(item: &Value) -> Option<&str> {
    let text = item.as_str()?;
    let key = text.strip_prefix("${user_config.")?.strip_suffix('}')?;
    (!key.is_empty() && !key.contains('}')).then_some(key)
}

// ---------------------------------------------------------------------------
// plugin LSP servers — utils/plugins/lspPluginIntegration.ts
// ---------------------------------------------------------------------------

/// The file every plugin's LSP servers are read from first
/// (`lspPluginIntegration.ts:64`: `join(plugin.path, '.lsp.json')`).
pub const LSP_CONFIG_FILENAME: &str = ".lsp.json";

/// What `getAllLspServers()` returns per plugin after
/// `addPluginScopeToLspServers` (`lspPluginIntegration.ts:298-315`): the map key
/// is `plugin:{pluginName}:{serverName}`. Same spelling the MCP port uses at
/// [`load_plugin_mcp_servers`] (`:893`), and it is what `LspServerPool::new`
/// registers, so the pool's server names and legacy's match.
pub fn scoped_lsp_server_name(plugin_name: &str, server_name: &str) -> String {
    format!("plugin:{plugin_name}:{server_name}")
}

/// A resolved server list: scoped name → config, in legacy's merge order. This is
/// exactly what [`crate::tools::lsp_tool::LspServerPool::new`] takes.
pub type ResolvedLspServers = Vec<(String, crate::tools::lsp_tool::LspServerConfig)>;

/// Result of resolving LSP servers across a set of plugin directories.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PluginLspServerReport {
    /// Scoped name → config, in legacy's merge order, already filtered down to the
    /// servers that would actually register ([`registrable_lsp_servers`]).
    pub servers: ResolvedLspServers,
    /// One entry per rejected declaration: legacy's `PluginError` of type
    /// `'lsp-config-invalid'`, carried in the diagnostic shape this module
    /// already uses so a caller can render them without a second error type.
    pub diagnostics: Vec<PluginDiagnostic>,
}

/// zod's `z.number().int().positive()` applied to a JSON value: `5000` and
/// `5000.0` are both accepted (JSON has no int/float distinction and
/// `Number.isInteger(5000.0)` is true), while `0`, `-1` and `1.5` are not.
/// `Value::as_u64()` would reject the `5000.0` spelling and diverge, so the
/// comparison goes through `f64`.
fn json_positive_int(value: &Value) -> bool {
    value
        .as_f64()
        .is_some_and(|number| number > 0.0 && number.fract() == 0.0)
}

/// zod's `z.number().int().nonnegative()`, same reasoning; `maxRestarts: 0` is
/// legal (`schemas.ts:781-786`).
fn json_nonnegative_int(value: &Value) -> bool {
    value
        .as_f64()
        .is_some_and(|number| number >= 0.0 && number.fract() == 0.0)
}

/// The rules `LspServerConfigSchema` (`schemas.ts:708-788`) enforces that the Rust
/// `LspServerConfig` struct cannot: `z.strictObject` rejects unknown keys,
/// `fileExtension()` requires a leading dot and a second character,
/// `nonEmptyString()` rejects `""`, and `transport` is a closed enum. Without this
/// pass, a config legacy hides (a typo'd extra key — oracle case `H`, and a bare
/// `ts` extension key — oracle case `M`) would advertise here, which is a false
/// positive on the one predicate that decides whether the tool is offered.
///
/// Checks that serde/`validate_server_config` already make on the same value
/// (`command` non-empty, `extensionToLanguage` non-empty) are deliberately not
/// duplicated.
fn lsp_schema_problem(server_name: &str, value: &Value) -> Option<String> {
    const KNOWN: [&str; 12] = [
        "command",
        "args",
        "extensionToLanguage",
        "transport",
        "env",
        "initializationOptions",
        "settings",
        "workspaceFolder",
        "startupTimeout",
        "shutdownTimeout",
        "restartOnCrash",
        "maxRestarts",
    ];
    let Some(object) = value.as_object() else {
        // The schema is an object; anything else is `invalid_type`.
        return Some(format!(
            "Invalid input: expected object, received {} (server \"{server_name}\")",
            match value {
                Value::Null => "null",
                Value::Bool(_) => "boolean",
                Value::Number(_) => "number",
                Value::String(_) => "string",
                Value::Array(_) => "array",
                Value::Object(_) => "object",
            }
        ));
    };
    let unknown: Vec<String> = object
        .keys()
        .filter(|key| !KNOWN.contains(&key.as_str()))
        .map(|key| format!("'{key}'"))
        .collect();
    if !unknown.is_empty() {
        return Some(format!(
            "Unrecognized key(s) in object: {} (server \"{server_name}\")",
            unknown.join(", ")
        ));
    }
    if let Some(args) = object.get("args") {
        let bad = !args.is_array()
            || args.as_array().is_some_and(|items| {
                items
                    .iter()
                    .any(|item| item.as_str().is_none_or(str::is_empty))
            });
        if bad {
            return Some(format!(
                "Invalid input: expected an array of non-empty strings for args (server \"{server_name}\")"
            ));
        }
    }
    if let Some(mapping) = object.get("extensionToLanguage") {
        let bad = !mapping.is_object()
            || mapping.as_object().is_some_and(|entries| {
                entries.iter().any(|(extension, language)| {
                    !extension.starts_with('.')
                        || extension.chars().count() < 2
                        || language.as_str().is_none_or(str::is_empty)
                })
            });
        if bad {
            return Some(format!(
                "File extensions must start with dot (e.g., \".ts\", not \"ts\") (server \"{server_name}\")"
            ));
        }
    }
    if let Some(transport) = object.get("transport")
        && !matches!(transport.as_str(), Some("stdio" | "socket"))
    {
        return Some(format!(
            "Invalid enum value for transport (server \"{server_name}\")"
        ));
    }
    for key in ["startupTimeout", "shutdownTimeout"] {
        if let Some(timeout) = object.get(key)
            && !json_positive_int(timeout)
        {
            return Some(format!(
                "{key} must be a positive integer (server \"{server_name}\")"
            ));
        }
    }
    if let Some(max_restarts) = object.get("maxRestarts")
        && !json_nonnegative_int(max_restarts)
    {
        return Some(format!(
            "maxRestarts must be a non-negative integer (server \"{server_name}\")"
        ));
    }
    None
}

/// Insert `(name, config)` into an ordered merge, reproducing
/// `Object.assign(servers, …)` on a plain object (`lspPluginIntegration.ts:73`,
/// `:117`): a repeated key keeps the position of its FIRST appearance and takes
/// the LATER value. Proven by oracle cases `A` and `C`
/// (`.tmp-vim-probe/lsp-plugin-sources-oracle.ts`): `.lsp.json` keys come first
/// in their own order, manifest keys after, and a collision resolves to the
/// manifest value at the `.lsp.json` slot. Position matters because
/// `LSPServerManager` routes an extension to the first server that claimed it
/// (`LSPServerManager.ts:107-117`).
fn merge_lsp_servers(
    servers: &mut Vec<(String, crate::tools::lsp_tool::LspServerConfig)>,
    incoming: Vec<(String, crate::tools::lsp_tool::LspServerConfig)>,
) {
    for (name, config) in incoming {
        match servers.iter_mut().find(|(existing, _)| *existing == name) {
            Some(slot) => slot.1 = config,
            None => servers.push((name, config)),
        }
    }
}

/// Apply the *whole* `LspServerConfigSchema` to one entry: the rules serde
/// cannot express ([`lsp_schema_problem`]) plus the ones it can (`command`
/// present, non-empty and unspaced, `extensionToLanguage` present and
/// non-empty). zod runs both identically for a `.lsp.json` and for an inline
/// record — only the *blast radius* of a failure differs between the two call
/// sites, which is what [`load_lsp_document`] and [`load_lsp_inline_entries`]
/// each encode.
///
/// Takes the order-preserving `Json` node rather than a `Value` so callers never
/// have to alphabetize a record to reach this function; the conversion to `Value`
/// happens here, for one config, where key order is irrelevant (legacy stores
/// `extensionToLanguage` in a plain object and the Rust struct in a `HashMap`).
///
/// Deliberately does NOT include the `restartOnCrash`/`shutdownTimeout` throws
/// that [`crate::tools::lsp_tool::validate_server_config`] also makes: those happen
/// later, in `createLSPServerInstance` (`LSPServerInstance.ts:95-103`), inside
/// `LSPServerManager.initialize`'s per-server `try/catch` (`:136-144`), so one such
/// server must not take its siblings with it. See [`registrable_lsp_servers`].
fn parse_lsp_entry(
    name: &str,
    node: &crate::tools::json_ordered::Json,
) -> Result<crate::tools::lsp_tool::LspServerConfig, String> {
    let value: Value = serde_json::from_str(&node.to_string_indent(0)).unwrap_or(Value::Null);
    if let Some(problem) = lsp_schema_problem(name, &value) {
        return Err(problem);
    }
    let config: crate::tools::lsp_tool::LspServerConfig = match serde_json::from_value(value) {
        Ok(config) => config,
        Err(error) => return Err(format!("{error} (server \"{name}\")")),
    };
    // zod's remaining required-field rules, mirrored so a config that serde filled
    // with `#[serde(default)]` is not accepted where legacy would reject it:
    // `command: z.string().min(1).refine(no spaces unless absolute)`
    // (`schemas.ts:710-728`), `extensionToLanguage: … .refine(len > 0)` (`:733-740`).
    if config.command.is_empty() {
        return Err(format!(
            "Invalid input: expected a non-empty string, received \"\" (server \"{name}\")"
        ));
    }
    if config.command.contains(' ') && !config.command.starts_with('/') {
        return Err(format!(
            "Command should not contain spaces. Use args array for arguments. (server \"{name}\")"
        ));
    }
    if config.extension_to_language.is_empty() {
        return Err(format!(
            "extensionToLanguage must have at least one mapping (server \"{name}\")"
        ));
    }
    Ok(config)
}

/// Load one `.lsp.json`-shaped document (the file form, used at both
/// `lspPluginIntegration.ts:68-70` and `:164-166`): ONE
/// `z.record(string, LspServerConfigSchema()).safeParse`, so a single bad entry
/// rejects the entire document and its valid siblings are lost with it. Oracle
/// `K`: `good` did not survive `bad`'s failure (result `undefined`, 1 error);
/// oracle `L`: the same pair written inline survives this loop, though
/// `PluginManifestSchema` has already rejected the manifest that carried it —
/// the loop is a second gate for descriptors that did not come from
/// [`load`], not a way around the first.
///
/// An empty object is `Ok(vec![])` — zero servers, no error, since
/// `Object.keys(servers).length > 0` is what turns the record into `undefined`
/// (`:121`), and `undefined` and `{}` both mean "contribute nothing".
fn load_lsp_document(
    parsed: &crate::tools::json_ordered::Json,
) -> Result<Vec<(String, crate::tools::lsp_tool::LspServerConfig)>, String> {
    // Iterated through the order-preserving model, NOT a `serde_json::Value`:
    // without the `preserve_order` feature that type stores objects in a
    // `BTreeMap`, while legacy's `Object.entries` order is insertion order — which
    // is what `LSPServerManager` uses to route an extension to the FIRST server
    // that claimed it (`LSPServerManager.ts:107-117`). Oracle `C` proves the order
    // survives (`.lsp.json`'s `z` before the manifest's `a`). Alphabetizing here
    // would silently change which server answers for a contested extension.
    let Some(entries) = parsed.as_object() else {
        return Err("Invalid input: expected record".to_string());
    };
    let mut accepted = Vec::new();
    let mut problems = Vec::new();
    for (name, node) in entries {
        match parse_lsp_entry(name, node) {
            Ok(config) => accepted.push((name.clone(), config)),
            Err(problem) => problems.push(problem),
        }
    }
    if problems.is_empty() {
        Ok(accepted)
    } else {
        // zod aggregates every issue in one `result.error.message`.
        Err(problems.join("; "))
    }
}

/// Parse and load a `.lsp.json`-shaped file from disk, keeping the read, parse and
/// validation failures distinct the way legacy's `catch` and `safeParse` arms do.
fn load_lsp_document_file(
    path: &Path,
) -> Result<Vec<(String, crate::tools::lsp_tool::LspServerConfig)>, LspDocumentFailure> {
    let text = read_text_with_limit(path, MAX_PLUGIN_CONFIG_BYTES, "plugin LSP document")
        .map_err(|error| LspDocumentFailure::Read(error.to_string()))?;
    let parsed = crate::tools::json_ordered::Json::parse(&text)
        .map_err(|error| LspDocumentFailure::Parse(error.to_string()))?;
    load_lsp_document(&parsed).map_err(LspDocumentFailure::Validation)
}

/// Load the inline manifest form (`lspPluginIntegration.ts:200-218`): a loop over
/// `Object.entries(decl)`, each entry validated and inserted independently, so a
/// bad entry is reported under its own name and the good ones survive (oracle `L`,
/// whose error carried `serverName: "bad"` rather than `".lsp.json"`). A manifest
/// from [`load`] cannot reach this with a bad entry — `lspServers` is validated by
/// `PluginManifestSchema` first — so this is a defensive re-check, exactly as it
/// is in legacy.
fn load_lsp_inline_entries(
    declaration: &crate::tools::json_ordered::Json,
) -> (
    Vec<(String, crate::tools::lsp_tool::LspServerConfig)>,
    Vec<(String, String)>,
) {
    let Some(entries) = declaration.as_object() else {
        return (
            Vec::new(),
            vec![(
                String::new(),
                "Invalid input: expected record, received a non-object inline lspServers entry"
                    .to_string(),
            )],
        );
    };
    let mut accepted = Vec::new();
    let mut problems = Vec::new();
    for (name, node) in entries {
        match parse_lsp_entry(name, node) {
            Ok(config) => accepted.push((name.clone(), config)),
            Err(problem) => problems.push((name.clone(), problem)),
        }
    }
    (accepted, problems)
}

/// Layer 4: drop the configs that would not survive registration, which legacy
/// checks AFTER env resolution, so a server whose only fault is one of these does
/// not count toward "a pool exists". This is what keeps the advertising predicate
/// honest: a plugin whose only server sets `restartOnCrash` registers ZERO
/// instances, `isLspConnected()` is false, and legacy hides the tool.
///
/// These are exactly the four throws reachable from `initialize()`'s per-server
/// body, in source order — `!config.command` (`LSPServerManager.ts:92-96`),
/// empty/absent `extensionToLanguage` (`:97-104`), then
/// `createLSPServerInstance`'s `restartOnCrash` / `shutdownTimeout`
/// (`LSPServerInstance.ts:95-103`) — and the `try/catch` at `:136-144` drops only
/// that server, so the rest of the map still registers.
///
/// Deliberately NOT `validate_server_config`, even though the Rust pool runs that
/// (`rust/tools/lsp_tool.rs:1500`): it also bundles zod's "command should not
/// contain spaces" rule, which in legacy runs at *schema* time on the raw value
/// (`schemas.ts:713-725`), before `resolvePluginLspEnvironment` expands `${VAR}`.
/// The shape probe showed exactly that case — `command: "${LSP_ORACLE_SPACEY}"`
/// with the var set to `has space` passed zod and reached the scoped output with a
/// spaced command, and legacy registers it. Re-checking the rule post-resolution
/// here would drop a server legacy keeps, so the space rule stays only in
/// [`parse_lsp_entry`] where it belongs. The pool's use of it is a divergence in
/// that module, not something this predicate should copy.
///
/// Returns the survivors and one `(name, reason)` per dropped server.
///
/// Scope note: this filters *registration* only. `initialize()` populates the
/// extension→server map (`:107-117`) BEFORE calling `createLSPServerInstance`
/// (`:120`), and the catch does not undo it, so a dropped server still leaves its
/// extensions routed to a name with no instance — a call-path artifact of legacy,
/// invisible to `isLspConnected()`, which reads the instance map (`:104-105`). That
/// is the right target for an advertising predicate.
fn registrable_lsp_servers(
    servers: Vec<(String, crate::tools::lsp_tool::LspServerConfig)>,
) -> (
    Vec<(String, crate::tools::lsp_tool::LspServerConfig)>,
    Vec<(String, String)>,
) {
    let mut kept = Vec::new();
    let mut dropped = Vec::new();
    for (name, config) in servers {
        let reason = if config.command.is_empty() {
            Some(format!("Server {name} missing required 'command' field"))
        } else if config.extension_to_language.is_empty() {
            Some(format!(
                "Server {name} missing required 'extensionToLanguage' field"
            ))
        } else if config.restart_on_crash.is_some() {
            Some(format!(
                "LSP server '{name}': restartOnCrash is not yet implemented. Remove this field from the configuration."
            ))
        } else if config.shutdown_timeout.is_some() {
            Some(format!(
                "LSP server '{name}': shutdownTimeout is not yet implemented. Remove this field from the configuration."
            ))
        } else {
            None
        };
        match reason {
            None => kept.push((name, config)),
            Some(reason) => dropped.push((name, reason)),
        }
    }
    (kept, dropped)
}

/// One rejected LSP declaration, in the two strings legacy keeps apart: the text
/// it writes to the log and the `validationError` it records on the
/// `lsp-config-invalid` `PluginError` (`lspPluginIntegration.ts:77-104`).
struct LspSourceError {
    message: String,
    validation_error: String,
}

/// Which declaration a failure belongs to. The wrapper legacy puts around the
/// underlying zod/JSON text depends on it: `Failed to read/parse .lsp.json in
/// plugin {name}` for the default file, `Failed to read/parse LSP config from
/// {decl} in plugin {name}` for a manifest path, and `… inline server "{name}" …`
/// for an inline record entry (`lspPluginIntegration.ts:75,90,171,190,207`).
#[derive(Clone, Copy)]
enum LspSource<'a> {
    /// `<plugin>/.lsp.json`
    DefaultFile,
    /// A `manifest.lspServers` path declaration (`./other.json`).
    ManifestFile(&'a str),
    /// One entry of an inline `manifest.lspServers` record.
    Inline(&'a str),
}

/// A failure from [`load_lsp_document_file`], before it is attributed to a
/// source. Legacy's `catch` distinguishes the read/parse arm from the zod
/// `safeParse` arm because their recorded `validationError` differs.
enum LspDocumentFailure {
    Read(String),
    Parse(String),
    Validation(String),
}

impl LspSource<'_> {
    /// `catch` around `readFile`/`jsonParse` (`lspPluginIntegration.ts:86-106`,
    /// `:184-199`).
    fn read_failure(self, plugin: &str, detail: &str) -> LspSourceError {
        let message = match self {
            LspSource::DefaultFile => {
                format!("Failed to read/parse .lsp.json in plugin {plugin}: {detail}")
            }
            LspSource::ManifestFile(declaration) => {
                format!(
                    "Failed to read/parse LSP config from {declaration} in plugin {plugin}: {detail}"
                )
            }
            LspSource::Inline(name) => {
                format!(
                    "Failed to read/parse LSP config from inline server \"{name}\" in plugin {plugin}: {detail}"
                )
            }
        };
        LspSourceError {
            message,
            validation_error: format!("Failed to parse JSON: {detail}"),
        }
    }

    /// The `safeParse` arm (`lspPluginIntegration.ts:75-84`, `:171-180`,
    /// `:207-215`).
    fn validation_failure(self, plugin: &str, detail: &str) -> LspSourceError {
        let message = match self {
            LspSource::DefaultFile => {
                format!("LSP config validation failed for .lsp.json in plugin {plugin}: {detail}")
            }
            LspSource::ManifestFile(declaration) => {
                format!(
                    "LSP config validation failed for {declaration} in plugin {plugin}: {detail}"
                )
            }
            LspSource::Inline(name) => {
                format!(
                    "LSP config validation failed for inline server \"{name}\" in plugin {plugin}: {detail}"
                )
            }
        };
        LspSourceError {
            message,
            validation_error: detail.to_owned(),
        }
    }

    fn document_failure(self, plugin: &str, failure: LspDocumentFailure) -> LspSourceError {
        match failure {
            LspDocumentFailure::Read(detail) | LspDocumentFailure::Parse(detail) => {
                self.read_failure(plugin, &detail)
            }
            LspDocumentFailure::Validation(detail) => self.validation_failure(plugin, &detail),
        }
    }
}

fn lsp_diagnostic(path: &Path, server_name: &str, problem: LspSourceError) -> PluginDiagnostic {
    PluginDiagnostic {
        path: path.to_path_buf(),
        message: problem.message,
        field: format!("lspServers.{server_name}"),
        severity: PluginDiagnosticSeverity::Error,
        validation_error: Some(problem.validation_error),
        kind: None,
    }
}

/// A report that has only the one string legacy logs (a whole-plugin resolution
/// throw, or a registration-time drop).
fn lsp_diagnostic_text(path: &Path, server_name: &str, message: &str) -> PluginDiagnostic {
    PluginDiagnostic {
        path: path.to_path_buf(),
        message: message.to_owned(),
        field: format!("lspServers.{server_name}"),
        severity: PluginDiagnosticSeverity::Error,
        validation_error: None,
        kind: None,
    }
}

/// `validatePathWithinPlugin` (`lspPluginIntegration.ts:28-45`) plus the
/// `RelativeJSONPath` shape the manifest schema requires
/// (`schemas.ts:162` `z.string().startsWith('./')`, `:167` `.endsWith('.json')`,
/// applied at `:799-802`). Proven by oracle `R`: `PluginManifestSchema` accepts
/// `"./ok.json"` and rejects `"other.json"`, `"../up.json"` and `"/abs.json"` with
/// `must start with "./"`.
///
/// One recorded divergence in *classification*, not outcome. Legacy rejects the
/// whole manifest at load (`pluginLoader.ts:987-1004` throws on a
/// `PluginManifestSchema` failure), so a plugin declaring `lspServers:
/// "other.json"` is not enabled at all and loses its commands, skills and MCP
/// servers too. The Rust `load()` does not run the zod manifest schema — that is a
/// separate, larger parity question — so here a bad path yields zero LSP servers
/// from that declaration and a diagnostic, leaving the plugin's other components
/// alone. Tightening `load()` to match is not this lane's call to make silently.
///
/// Also note the guard is stricter than legacy's own traversal check
/// (`rel.startsWith('..')` on the *resolved* path, so `./a/../../b.json` is allowed
/// when it lands back inside the root) because it reuses [`safe_plugin_path`],
/// which canonicalizes and therefore also rejects a path that does not exist.
/// Legacy reads such a path and reports a parse failure instead; either way the
/// declaration contributes zero servers.
fn lsp_path_within_plugin(root: &Path, declaration: &str) -> Result<PathBuf> {
    if !declaration.starts_with("./") || !declaration.ends_with(".json") {
        bail!("Invalid path: must be relative and within plugin directory");
    }
    // Legacy blocks a traversal here and `continue`s to the next declaration
    // (`lspPluginIntegration.ts:145-157`); the message is the one it logs at
    // `:146`.
    if declaration.split(['/', '\\']).any(|part| part == "..")
        || Path::new(declaration).is_absolute()
    {
        bail!("Invalid path: must be relative and within plugin directory");
    }
    // `root` here is the plain form discovery keeps for `${CLAUDE_PLUGIN_ROOT}`
    // (no `\\?\`); `safe_plugin_path` compares against a canonicalized path, so
    // hand it the canonical root instead of letting the prefix defeat the
    // containment test.
    let contained_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    safe_plugin_path(&contained_root, declaration)
}

/// Port of `loadPluginLspServers` (`lspPluginIntegration.ts:57-122`) plus
/// `loadLspServersFromManifest` (`:127-222`) for one plugin. Returns the
/// **unscoped** configs (legacy's `Record<string, LspServerConfig>`) in merge
/// order; the `plugin:{name}:` prefix is added later, by
/// [`add_plugin_scope_to_lsp_servers`], exactly as legacy splits it.
///
/// Two sources, in this order (`:63` then `:108`):
/// 1. `<root>/.lsp.json` — optional; `ENOENT` is skipped silently (`:86`), any
///    other read/parse/validation failure contributes nothing and is reported.
/// 2. `manifest.lspServers` — a `./x.json` path, an inline record, or an array
///    mixing both (`schemas.ts:797-820`).
///
/// A failure in either source never aborts the other (oracle `F`), and a plugin
/// with neither source contributes zero servers with zero diagnostics (oracle `I`).
/// The two layers differ in blast radius, and that difference is the whole point
/// of [`load_lsp_document`] vs [`load_lsp_inline_entries`].
pub fn load_plugin_lsp_servers(
    descriptor: &PluginDescriptor,
) -> (
    Vec<(String, crate::tools::lsp_tool::LspServerConfig)>,
    Vec<PluginDiagnostic>,
) {
    let mut diagnostics = Vec::new();
    // The root string legacy's `plugin.path` carries: absolute, no Rust verbatim
    // prefix. Since r124 the `${CLAUDE_PLUGIN_ROOT}` substitution used a
    // canonicalized path, which on Windows is `\\?\C:\...` — a string Node never
    // produces and a server can see in its argv/env.
    let root = plain_plugin_root(&descriptor.root);
    let mut servers = Vec::new();

    // 1. `<root>/.lsp.json` — the optional file. Absent is silent (`:86-87`);
    // present-and-bad is reported against the literal name `'.lsp.json'`
    // (`:80`, `:98`). `metadata` rather than `is_file`: legacy swallows ENOENT
    // and nothing else, so a directory or an unreadable file at that name is a
    // reported failure, not an absent source. (Measured on this host: reading a
    // directory fails with EISDIR in Node and a `PermissionDenied` io error here.)
    let default_path = root.join(LSP_CONFIG_FILENAME);
    match fs::metadata(&default_path) {
        Ok(_) => match load_lsp_document_file(&default_path) {
            Ok(configs) => merge_lsp_servers(&mut servers, configs),
            Err(failure) => diagnostics.push(lsp_diagnostic(
                &default_path,
                LSP_CONFIG_FILENAME,
                LspSource::DefaultFile.document_failure(&descriptor.name, failure),
            )),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => diagnostics.push(lsp_diagnostic(
            &default_path,
            LSP_CONFIG_FILENAME,
            LspSource::DefaultFile.read_failure(&descriptor.name, &error.to_string()),
        )),
    }

    // 2. `manifest.lspServers`. Read through the order-preserving model for the
    // same reason as the file form: the inline record's key order is what decides
    // extension routing. `load()` already parsed this manifest once, so a failure
    // to re-read it means the directory changed under us; contribute nothing rather
    // than guess.
    let declaration = read_text_with_limit(
        &descriptor.manifest,
        MAX_PLUGIN_MANIFEST_BYTES,
        "plugin manifest",
    )
    .ok()
    .and_then(|text| crate::tools::json_ordered::Json::parse(&text).ok())
    .and_then(|parsed| parsed.get("lspServers").cloned())
    .filter(|node| node != &crate::tools::json_ordered::Json::Null);
    let Some(declaration) = declaration else {
        return (servers, diagnostics);
    };
    use crate::tools::json_ordered::Json as Ordered;
    let mut from_manifest = Vec::new();
    // A bare string, a bare record, or an array mixing the two
    // (`schemas.ts:799-818`, normalized to an array at
    // `lspPluginIntegration.ts:139`).
    let declarations: Vec<&Ordered> = match &declaration {
        Ordered::Array(items) => items.iter().collect(),
        other => vec![other],
    };
    for item in declarations {
        // `typeof decl === 'string'` at `lspPluginIntegration.ts:142`.
        match item {
            Ordered::String(path) => match lsp_path_within_plugin(&root, path) {
                // File form: one document, all-or-nothing (oracle `K`).
                Ok(file) => match load_lsp_document_file(&file) {
                    Ok(configs) => from_manifest.extend(configs),
                    Err(failure) => diagnostics.push(lsp_diagnostic(
                        &root,
                        path,
                        LspSource::ManifestFile(path.as_str())
                            .document_failure(&descriptor.name, failure),
                    )),
                },
                // Oracle `E`: traversal is reported and this declaration is
                // skipped; sibling declarations in an array still load (`:157`).
                // The recorded text is the one legacy puts on the error object
                // (`validationError`, `:151`); it logs the security line beside it.
                Err(error) => diagnostics.push(lsp_diagnostic(
                    &root,
                    path,
                    LspSource::ManifestFile(path.as_str())
                        .validation_failure(&descriptor.name, &error.to_string()),
                )),
            },
            // Inline form: per-entry, survivors kept (oracle `L`).
            node => {
                let (accepted, problems) = load_lsp_inline_entries(node);
                for (name, problem) in problems {
                    diagnostics.push(lsp_diagnostic(
                        &root,
                        &name,
                        LspSource::Inline(name.as_str())
                            .validation_failure(&descriptor.name, &problem),
                    ));
                }
                from_manifest.extend(accepted);
            }
        }
    }
    merge_lsp_servers(&mut servers, from_manifest);
    (servers, diagnostics)
}

/// The path string legacy's `plugin.path` holds: absolute and plain. Discovery
/// hands `descriptor.root` in already-usable form, so only the `\\?\` form is
/// stripped — the same normalization
/// `agents.rs::strip_windows_verbatim_prefix` makes for the `@include` renderer.
/// It must NOT canonicalize: on Windows that returns the 8.3 short name for a
/// temp/profile path (`ADMINI~1`), while legacy injects the discovered path
/// verbatim into `CLAUDE_PLUGIN_ROOT` (`lspPluginIntegration.ts:267`).
fn plain_plugin_root(root: &Path) -> PathBuf {
    plain_path(root)
}

/// [`plain_plugin_root`]'s string normalization, for a path already known to be
/// absolute (the MCPB extraction directory).
fn plain_path(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path.to_path_buf()
}

/// Port of `addPluginScopeToLspServers` (`lspPluginIntegration.ts:298-315`):
/// prefix each name with `plugin:{pluginName}:` so two plugins shipping a server
/// of the same name do not overwrite each other. Legacy also stamps
/// `scope: 'dynamic'` and `source: pluginName` on each config
/// (`:307-311`); both are dropped here on evidence, not convenience —
/// `LspServerConfig` has no such fields (`rust/tools/lsp_tool.rs:530-560`) and
/// `ScopedLspServerConfig` is `Record<string, unknown>`
/// (`src/services/lsp/types.ts:1`), with nothing in `src/services/lsp/` or
/// `src/tools/LSPTool/` ever reading `.scope` or `.source` off an LSP config
/// (grep: the only hits are `diag.source`, a diagnostic field).
pub fn add_plugin_scope_to_lsp_servers(
    servers: Vec<(String, crate::tools::lsp_tool::LspServerConfig)>,
    plugin_name: &str,
) -> Vec<(String, crate::tools::lsp_tool::LspServerConfig)> {
    servers
        .into_iter()
        .map(|(name, config)| (scoped_lsp_server_name(plugin_name, &name), config))
        .collect()
}

/// Port of `resolvePluginLspEnvironment` (`lspPluginIntegration.ts:229-292`):
/// substitute `${CLAUDE_PLUGIN_ROOT}` / `${CLAUDE_PLUGIN_DATA}`, then
/// `${user_config.KEY}`, then general `${VAR}`/`${VAR:-default}` expansion, over
/// `command`, every `args` element, every `env` value except the two injected
/// plugin paths, and `workspaceFolder` — in that order (`:237-251`).
///
/// The ordering is load-bearing in one case the caller must not paper over:
/// a `${user_config.X}` reference in a config whose manifest does NOT declare
/// `userConfig` is left literal (`:343-345` gates the lookup, oracle `Q1`), but if
/// the manifest DOES declare it and the key is not saved,
/// `substituteUserConfigVariables` throws (`pluginOptionsStorage.ts:362-366`) and
/// `config.ts:33-41` swallows that **per plugin** — the whole plugin contributes
/// zero servers, which is oracle `Q2`. That throw surfaces here as `Err` and is
/// the reason the two public entry points below differ.
///
/// `CLAUDE_PLUGIN_DATA` uses [`plugin_data_dir_path`] (pure) rather than
/// [`get_plugin_data_dir`] (which `mkdir`s), so evaluating the advertising
/// predicate never creates a directory. Legacy calls the mkdir variant eagerly
/// here (`:268`, `pluginDirectories.ts:108-123`); the substituted *string* is the
/// same either way, and the value is only ever an environment variable, so the
/// divergence is the side effect and nothing observable about it.
fn resolve_plugin_lsp_environment(
    mut config: crate::tools::lsp_tool::LspServerConfig,
    plugin_root: &Path,
    plugin_source: &str,
    plugins_dir: &Path,
    user_config: Option<&Value>,
) -> Result<crate::tools::lsp_tool::LspServerConfig> {
    let root_text = plugin_root.to_string_lossy().into_owned();
    let data_text = plugin_data_dir_path(plugins_dir, plugin_source)
        .to_string_lossy()
        .into_owned();
    // `substitutePluginVariables` normalizes `\` to `/` on win32
    // (`pluginOptionsStorage.ts:330-331`: `process.platform === 'win32' ? …`);
    // this port only builds for Windows, so the fold is unconditional. It applies
    // to the two *substituted* values only — the injected `CLAUDE_PLUGIN_ROOT`
    // env entry is the raw `plugin.path` (`lspPluginIntegration.ts:267`), which
    // is what the shape probe printed with backslashes intact.
    let forward = |value: &str| value.replace('\\', "/");

    let resolve = |value: &str| -> Result<String> {
        // `substitutePluginVariables` replaces the two plugin paths *in the input*
        // (pluginOptionsStorage.ts:332-342), so the string starts as `value`.
        let mut resolved = value
            .replace("${CLAUDE_PLUGIN_ROOT}", &forward(&root_text))
            .replace("${CLAUDE_PLUGIN_DATA}", &forward(&data_text));
        if let Some(user_config) = user_config {
            // `substituteUserConfigVariables`: every `${user_config.KEY}` must be
            // present in the saved values or this throws (`:362-366`).
            while let Some(start) = resolved.find("${user_config.") {
                let rest = &resolved[start + "${user_config.".len()..];
                let Some(end) = rest.find('}') else { break };
                let key = &rest[..end];
                let Some(replacement) = user_config.get(key).and_then(|value| match value {
                    Value::String(text) => Some(text.clone()),
                    Value::Null | Value::Bool(_) | Value::Number(_) => Some(value.to_string()),
                    // `String(object)` in JS, i.e. "[object Object]".
                    other => Some(other.to_string()),
                }) else {
                    bail!(
                        "Missing required user configuration value: {key}. This should have been validated before variable substitution."
                    );
                };
                resolved = format!(
                    "{}{replacement}{}",
                    &resolved[..start],
                    &resolved[start + "${user_config.".len() + end + 1..]
                );
            }
        }
        // `expandEnvVarsInString` last (`:247`); a reference with no value and no
        // default stays verbatim, which is why `LSP_ORACLE_MISSING` came back
        // unchanged in the shape probe.
        Ok(crate::mcp::expand_env_vars_in_string(&resolved).expanded)
    };

    if !config.command.is_empty() {
        config.command = resolve(&config.command)?;
    }
    if let Some(args) = config.args.as_mut() {
        for arg in args.iter_mut() {
            *arg = resolve(arg)?;
        }
    }
    let mut env = config.env.take().unwrap_or_default();
    // The two injected keys are added BEFORE the loop and skipped by it
    // (`:266-275`), so a plugin cannot override `CLAUDE_PLUGIN_ROOT` and have it
    // expanded against itself.
    let mut merged = std::collections::HashMap::new();
    merged.insert(
        "CLAUDE_PLUGIN_ROOT".to_string(),
        plugin_root.to_string_lossy().into_owned(),
    );
    merged.insert(
        "CLAUDE_PLUGIN_DATA".to_string(),
        plugin_data_dir_path(plugins_dir, plugin_source)
            .to_string_lossy()
            .into_owned(),
    );
    for (key, value) in env.drain() {
        merged.insert(key, value);
    }
    for key in merged.keys().cloned().collect::<Vec<_>>() {
        if key == "CLAUDE_PLUGIN_ROOT" || key == "CLAUDE_PLUGIN_DATA" {
            continue;
        }
        let value = merged[&key].clone();
        merged.insert(key, resolve(&value)?);
    }
    config.env = Some(merged);
    if let Some(folder) = config.workspace_folder.take() {
        config.workspace_folder = Some(resolve(&folder)?);
    }
    Ok(config)
}

/// Saved `${user_config.KEY}` values for a plugin, or `None` when its manifest
/// declares no `userConfig` schema. Legacy reads them through
/// `loadPluginOptions(getPluginStorageId(plugin))` (`lspPluginIntegration.ts:344`),
/// which merges `settings.pluginConfigs[id].options` with keychain secrets
/// (`pluginOptionsStorage.ts:56-93`). Only the settings-file half is portable
/// here — the Rust CLI has no secure-storage backend, so a `sensitive: true`
/// option resolves to nothing and the caller's `Err` path (a whole-plugin dropout,
/// oracle `Q2`) is what an operator of this build actually sees for such a plugin.
fn plugin_user_config(config_root: &Path, plugin_source: &str) -> Option<Value> {
    let bytes = read_plugin_config_bytes(&config_root.join("settings.json"))
        .ok()
        .flatten()?;
    let settings = serde_json::from_slice::<Value>(&bytes).ok()?;
    settings
        .get("pluginConfigs")?
        .get(plugin_source)?
        .get("options")
        .cloned()
}

/// Port of `getPluginLspServers` (`lspPluginIntegration.ts:322-358`): the two
/// sources of [`load_plugin_lsp_servers`], then environment resolution, then the
/// `plugin:{name}:{server}` scope.
///
/// `Err` is the oracle-`Q2` case — a config referencing a `${user_config.KEY}` the
/// plugin declared but never filled in. Legacy lets it escape to
/// `config.ts:33-41`, which drops the *plugin* and keeps the others, so callers
/// that enumerate several directories must catch per plugin rather than abort.
pub fn plugin_lsp_servers(
    descriptor: &PluginDescriptor,
    config_root: &Path,
    plugins_dir: &Path,
) -> (Result<ResolvedLspServers, String>, Vec<PluginDiagnostic>) {
    let (unscoped, diagnostics) = load_plugin_lsp_servers(descriptor);
    let source = descriptor
        .plugin_id
        .clone()
        .unwrap_or_else(|| inline_plugin_id(descriptor));
    // The gate, not an optimization: without it every plugin would read the
    // option store and any `${user_config.X}` reference would throw
    // (`lspPluginIntegration.ts:337-345`).
    //
    // The gate is TRUTHINESS ONLY — legacy reads `if (plugin.manifest.userConfig)`
    // with no emptiness check, so a manifest declaring `"userConfig": {}` passes it
    // (`lsp-userconfig-gate-oracle.ts` P4: `undefined` → keys `["plugin:demo:s"]`,
    // `{}` → `THREW: "Missing required user configuration value: TOKEN"`, and
    // `PluginManifestSchema` accepts `{}`). Only JSON `null` is falsy alongside an
    // absent field; every value the manifest schema admits is a record, and `{}` is
    // a truthy record.
    //
    // The store lookup itself NEVER returns "no values object" once the gate
    // passes: legacy `loadPluginOptions` is `settings.pluginConfigs?.[id]?.options
    // ?? {}` merged with keychain secrets (`pluginOptionsStorage.ts:56-77`), so an
    // unsaved plugin gets `{}` — and `{}` makes every `${user_config.X}` reference
    // throw. Returning `None` for "declared but nothing saved" (the shape this had
    // before) silently skips substitution and lets a plugin legacy drops survive.
    let user_config = descriptor
        .user_config
        .as_ref()
        .filter(|schema| !schema.is_null())
        .map(|_| {
            plugin_user_config(config_root, &source)
                .unwrap_or_else(|| Value::Object(serde_json::Map::new()))
        });
    let root = plain_plugin_root(&descriptor.root);
    let base = root.as_path();
    let mut scoped = Vec::new();
    for (name, config) in unscoped {
        // The throw is per plugin, not per server: legacy propagates it out of
        // `getPluginLspServers` and `config.ts:33-41` drops the whole plugin.
        match resolve_plugin_lsp_environment(
            config,
            base,
            &source,
            plugins_dir,
            user_config.as_ref(),
        ) {
            Ok(resolved) => scoped.push((name, resolved)),
            Err(error) => return (Err(error.to_string()), diagnostics),
        }
    }
    // `:357` — scope is applied after resolution, so a substitution never sees a
    // prefixed name.
    (
        Ok(add_plugin_scope_to_lsp_servers(scoped, &descriptor.name)),
        diagnostics,
    )
}

/// Port of `getAllLspServers()` (`src/services/lsp/config.ts:15-79`) over an
/// explicit list of plugin directories, then the registration filter
/// `LSPServerManager.initialize` applies to the merged result.
///
/// Three distinct failure radii, in the order legacy applies them:
/// * per plugin — a resolution throw drops that plugin and keeps the others
///   (`config.ts:33-41`);
/// * merge order — later plugins win a name collision via `Object.assign`
///   (`config.ts:45-62`), unreachable in practice because keys are scoped by
///   plugin name and [`discover`] rejects a duplicate name, but the ordering is
///   kept stable (`discover` sorts by name, `:664`) so extension routing is
///   deterministic;
/// * per server — a config `createLSPServerInstance` throws on is dropped without
///   taking its siblings (`LSPServerManager.ts:136-144`), which is why this runs
///   AFTER the merge, not inside the per-plugin loop.
pub fn resolve_all_plugin_lsp_servers(
    directories: &[PathBuf],
    config_root: &Path,
    plugins_dir: &Path,
) -> PluginLspServerReport {
    let mut report = PluginLspServerReport::default();
    let discovery = discover(directories);
    for descriptor in &discovery.plugins {
        let (servers, diagnostics) = plugin_lsp_servers(descriptor, config_root, plugins_dir);
        report.diagnostics.extend(diagnostics);
        match servers {
            Ok(servers) => merge_lsp_servers(&mut report.servers, servers),
            Err(error) => report.diagnostics.push(lsp_diagnostic_text(
                &descriptor.manifest,
                &descriptor.name,
                &error,
            )),
        }
    }
    let (kept, dropped) = registrable_lsp_servers(std::mem::take(&mut report.servers));
    report.servers = kept;
    for (name, reason) in dropped {
        report.diagnostics.push(lsp_diagnostic_text(
            Path::new(LSP_CONFIG_FILENAME),
            &name,
            &reason,
        ));
    }
    report.diagnostics.extend(discovery.diagnostics);
    report
}

/// The predicate the `LSP` advertising gate needs, from one resolved pass:
/// **would legacy register at least one server?** Returns the configs too so the
/// caller builds its `LspServerPool` from the same data rather than resolving
/// twice (the "one pass" the decision doc asks for,
/// `LSP_ADVERTISE_DECISION.md:160-163`).
///
/// This is legacy's bar, not an approximation. `isLspConnected()`
/// (`manager.ts:100-110`) asks for a non-empty server map with one entry not in
/// `error`, and `LSPServerManager.initialize()` only *creates* instances
/// (`LSPServerManager.ts:120-121`) which start in `'stopped'`
/// (`LSPServerInstance.ts:113`) — the child spawns lazily on first use
/// (`LSPServerManager.ts:215-233`). A configured, never-started server therefore
/// satisfies it, which the advertise probe recorded directly
/// (`isLspConnected with 1 STOPPED server: true`).
///
/// The caller still owes two things this cannot know: the `ENABLE_LSP_TOOL` env
/// gate, and the `--bare`/`CLAUDE_CODE_SIMPLE` half, under which
/// `initializeLspServerManager()` returns before making a manager at all
/// (`manager.ts:148-150`), so a pool built while bare would advertise something
/// legacy hides.
pub fn lsp_server_configs_for_advertising(
    directories: &[PathBuf],
    config_root: &Path,
    plugins_dir: &Path,
) -> Vec<(String, crate::tools::lsp_tool::LspServerConfig)> {
    resolve_all_plugin_lsp_servers(directories, config_root, plugins_dir).servers
}

/// Boolean view of [`lsp_server_configs_for_advertising`] for a caller that only
/// gates and does not need the pool.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn lsp_server_configs_present(
    directories: &[PathBuf],
    config_root: &Path,
    plugins_dir: &Path,
) -> bool {
    !lsp_server_configs_for_advertising(directories, config_root, plugins_dir).is_empty()
}

// ---------------------------------------------------------------------------
// plugin hooks
// ---------------------------------------------------------------------------

/// Load a plugin's hooks into the Rust process-hook runner.
///
/// The hooks document uses the legacy settings shape, so parsing, matcher
/// semantics, `if` conditions, `once`, `async` and the exit-code contract all
/// come from [`crate::hooks`]. `${CLAUDE_PLUGIN_ROOT}` is expanded to the
/// canonical plugin root, which is also the working directory for command
/// hooks. Hook types without a runner (prompt, agent) are reported through
/// `ProcessHooks::unsupported` rather than dropped.
pub fn load_plugin_hooks(descriptor: &PluginDescriptor) -> Result<crate::hooks::ProcessHooks> {
    let root = descriptor
        .root
        .canonicalize()
        .context("plugin root disappeared")?;
    let mut hooks = crate::hooks::ProcessHooks::new();
    // `loadedHookPaths` (`pluginLoader.ts:1615`): legacy tracks every hooks file
    // already merged, keyed on `realpath`, and seeds the set with the standard
    // `hooks/hooks.json` because that file is read unconditionally below
    // (`:1619-1628`). The set is what stops a manifest from re-emitting a file
    // the plugin has already contributed — the standard file named again, or
    // the same additional file listed twice — which is observable, since hooks
    // accumulate into a list rather than a name-keyed map
    // (`hooks.rs::ProcessHooks::add_command`).
    //
    // Canonical paths, not the manifest's spelling: a symlink, a `.`/`..`
    // segment or a different letter case all reach the same file, and legacy
    // resolves before comparing (`:1690`). `canonicalize` here is the same
    // operation `safe_plugin_path` already performs on each path it returns.
    let mut loaded_hook_paths: HashSet<PathBuf> = HashSet::new();
    let default_path = root.join("hooks").join("hooks.json");
    if default_path.is_file() {
        merge_plugin_hook_file(
            descriptor,
            &root,
            &default_path,
            &mut hooks,
            &mut loaded_hook_paths,
        )
        .with_context(|| format!("plugin {} hooks are invalid", descriptor.name))?;
    }

    let manifest: Value = serde_json::from_str(&read_text_with_limit(
        &descriptor.manifest,
        MAX_PLUGIN_MANIFEST_BYTES,
        "plugin manifest",
    )?)?;
    if let Some(spec) = manifest.get("hooks") {
        merge_plugin_hook_spec(descriptor, &root, spec, &mut hooks, &mut loaded_hook_paths)
            .with_context(|| format!("plugin {} hooks are invalid", descriptor.name))?;
    }

    // Stamp the plugin root and expand the template variable, matching
    // `execCommandHook`'s `${CLAUDE_PLUGIN_ROOT}` substitution.
    //
    // `command.source` carries the plugin **id**, not the bare manifest name:
    // legacy registers plugin hooks as `pluginId: plugin.source`
    // (`loadPluginHooks.ts:77-79`), and `plugin.source` is `name@marketplace`
    // (`pluginLoader.ts:874`) or `name@inline` for `--plugin-dir` plugins
    // (`:2965`). The id is what the persistent data dir is keyed by —
    // `getPluginDataDir` sanitizes the whole id into `data/{name}-{marketplace}`
    // (`pluginDirectories.ts:92-100`) — so a bare name here would resolve
    // `${CLAUDE_PLUGIN_DATA}` to the wrong directory once a runner consumes it.
    let plugin_root = root.to_string_lossy().into_owned();
    let plugin_source = descriptor
        .plugin_id
        .clone()
        .unwrap_or_else(|| inline_plugin_id(descriptor));
    hooks.map_commands(|_, command| {
        command.cwd = Some(root.clone());
        command.source = Some(plugin_source.clone());
        command.program = command
            .program
            .replace("${CLAUDE_PLUGIN_ROOT}", &plugin_root);
        command.args = command
            .args
            .iter()
            .map(|arg| arg.replace("${CLAUDE_PLUGIN_ROOT}", &plugin_root))
            .collect();
        if let Some(url) = &command.http_url {
            command.http_url = Some(url.replace("${CLAUDE_PLUGIN_ROOT}", &plugin_root));
        }
        // Messages and dedup keys read `command_text()`, which prefers the
        // unwrapped configured command (`crate::hooks::HookCommand`). Expand the
        // template there too, or a plugin hook would report the literal
        // `${CLAUDE_PLUGIN_ROOT}` where legacy shows the expanded path.
        if let Some(raw) = &mut command.display_command {
            *raw = raw.replace("${CLAUDE_PLUGIN_ROOT}", &plugin_root);
        }
    });
    Ok(hooks)
}

fn merge_plugin_hook_spec(
    descriptor: &PluginDescriptor,
    root: &Path,
    spec: &Value,
    hooks: &mut crate::hooks::ProcessHooks,
    loaded_paths: &mut HashSet<PathBuf>,
) -> Result<()> {
    match spec {
        Value::String(path) => {
            // `validatePluginPaths` records a `path-not-found` error and keeps
            // loading the plugin (`pluginLoader.ts:1265-1307`); the hooks file
            // is never handed to `loadPluginHooks`, whose first line throws
            // for a missing path (`:1228-1232`). A stale manifest entry must
            // therefore drop that one source, not fail the plugin — in
            // `main.rs` a `?` here aborts the whole session's plugin set.
            //
            // `safe_plugin_path` canonicalizes, so its first failure on a
            // missing entry is `NotFound`; every other failure (absolute path,
            // `..`, escape) is still fatal.
            let path = match safe_plugin_path(root, path) {
                Ok(path) => path,
                Err(error)
                    if error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
                {
                    return Ok(());
                }
                Err(error) => return Err(error),
            };
            if !path.is_file() {
                return Ok(());
            }
            merge_plugin_hook_file(descriptor, root, &path, hooks, loaded_paths)
        }
        Value::Array(items) => {
            for item in items {
                merge_plugin_hook_spec(descriptor, root, item, hooks, loaded_paths)?;
            }
            Ok(())
        }
        Value::Object(_) => {
            let loaded = crate::hooks::load_hooks_settings(spec)?;
            hooks.extend(&loaded);
            Ok(())
        }
        _ => bail!("plugin hooks must be an object, array, or relative JSON path"),
    }
}

fn merge_plugin_hook_file(
    descriptor: &PluginDescriptor,
    root: &Path,
    path: &Path,
    hooks: &mut crate::hooks::ProcessHooks,
    loaded_paths: &mut HashSet<PathBuf>,
) -> Result<()> {
    let path = path.canonicalize()?;
    if !path.starts_with(root) || !path.is_file() {
        bail!("plugin hooks file must be inside the plugin root");
    }
    // Legacy skips a repeat outright (`pluginLoader.ts:1690`) — the file is not
    // re-read and its hooks are not merged a second time. Insert-then-check, so
    // the first sighting wins and every later one is a no-op.
    if !loaded_paths.insert(path.clone()) {
        return Ok(());
    }
    let value: Value = serde_json::from_str(&read_text_with_limit(
        &path,
        MAX_PLUGIN_HOOKS_BYTES,
        "plugin hooks file",
    )?)
    .with_context(|| format!("invalid plugin hooks file {}", path.display()))?;
    merge_plugin_hook_spec(descriptor, root, &value, hooks, loaded_paths)
}

fn safe_plugin_path(root: &Path, relative: &str) -> Result<PathBuf> {
    if relative.is_empty()
        || Path::new(relative).is_absolute()
        || relative.contains("://")
        || relative.split(['/', '\\']).any(|part| part == "..")
    {
        bail!("plugin path must be relative and stay inside the plugin root");
    }
    let path = root.join(relative);
    let canonical = path.canonicalize()?;
    if !canonical.starts_with(root) {
        bail!("plugin path escaped the plugin root");
    }
    Ok(canonical)
}

// ---------------------------------------------------------------------------
// marketplace documents
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MarketplaceOwner {
    pub name: Option<String>,
    pub email: Option<String>,
    pub url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MarketplacePlugin {
    pub name: String,
    /// Raw `source` value: a relative path string, or an object with a
    /// `source` discriminator. The schema's object arms are `npm`, `pip`,
    /// `url`, `github` and `git-subdir` (`schemas.ts:1062-1161`);
    /// `directory`, `file` and `git` are not kinds at all — legacy spells a git
    /// repository `url` (`pluginLoader.ts:948`), so that is the only spelling
    /// this field admits.
    ///
    /// A string source **must** start with `./` — `PluginSourceSchema`'s only
    /// string arm is `RelativePath` (`schemas.ts:162`), so a bare spelling never
    /// parses ([`parse_marketplace_manifest`] hard-fails and
    /// [`validate_marketplace`] reports it at `plugins.<i>.source`).
    pub source: Value,
    pub description: Option<String>,
    pub version: Option<String>,
    pub category: Option<String>,
    pub tags: Vec<String>,
    /// Require the plugin folder to contain its own manifest.
    pub strict: bool,
    /// Dependencies declared by the entry itself.
    ///
    /// `PluginMarketplaceEntrySchema` is `PluginManifestSchema().partial()
    /// .extend({...})` (`schemas.ts:1254-1284`), so the entry may carry the
    /// manifest's `dependencies` field, and an install driven from the entry
    /// has to install that closure. Parsed by the same [`parse_dependencies`]
    /// the plugin manifest uses, so `demo@tools@^1.2` normalizes identically
    /// in both shapes (`DependencyRefSchema`, `schemas.ts:1367-1390`).
    pub dependencies: Vec<PluginDependency>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MarketplaceManifest {
    pub name: String,
    pub owner: Option<MarketplaceOwner>,
    pub plugins: Vec<MarketplacePlugin>,
    pub force_remove_deleted_plugins: bool,
    /// `metadata.pluginRoot`: base directory for relative plugin sources.
    pub plugin_root: Option<String>,
    pub description: Option<String>,
    pub allow_cross_marketplace_dependencies_on: Vec<String>,
    /// Directory the manifest was read from; relative sources resolve here.
    pub root: PathBuf,
    pub manifest_path: PathBuf,
}

/// `MarketplaceNameSchema` (`schemas.ts:216-246`) with the schema's own
/// messages, first failure wins in the schema's refine order. Legacy runs this
/// inside `PluginMarketplaceSchema().safeParse`, which is the **load gate**
/// (`parseFileWithSchema` throws `ConfigParseError: Invalid schema: ...`), so
/// [`parse_marketplace_manifest`] hard-fails on it and
/// [`validate_marketplace`] reports it as a problem.
///
/// The path-safety refine matters beyond cosmetics: the marketplace name is a
/// directory name under `marketplaces/` (`marketplaceManager.ts:1709` joins it
/// onto the cache dir, guarded there by the same rule) and, in
/// `known_marketplaces.json`, a JSON key next to the sentinels `inline` and
/// `builtin` this CLI builds ids with.
fn marketplace_name_problem(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        return Some("Marketplace must have a name");
    }
    if name.contains(' ') {
        return Some(
            "Marketplace name cannot contain spaces. Use kebab-case (e.g., \"my-marketplace\")",
        );
    }
    if name.contains('/') || name.contains('\\') || name.contains("..") || name == "." {
        return Some(
            "Marketplace name cannot contain path separators (/ or \\), \"..\" sequences, or be \".\"",
        );
    }
    if is_blocked_official_name(name) {
        return Some("Marketplace name impersonates an official Anthropic/Claude marketplace");
    }
    if name.to_lowercase() == "inline" {
        return Some("Marketplace name \"inline\" is reserved for --plugin-dir session plugins");
    }
    if name.to_lowercase() == BUILTIN_MARKETPLACE_NAME {
        return Some("Marketplace name \"builtin\" is reserved for built-in plugins");
    }
    None
}

/// `ALLOWED_OFFICIAL_MARKETPLACE_NAMES` (`schemas.ts:19-28`): reserved for
/// Anthropic's own marketplaces, and therefore exempt from the impersonation
/// check.
const ALLOWED_OFFICIAL_MARKETPLACE_NAMES: [&str; 8] = [
    "claude-code-marketplace",
    "claude-code-plugins",
    "claude-plugins-official",
    "anthropic-marketplace",
    "anthropic-plugins",
    "agent-skills",
    "life-sciences",
    "knowledge-work-plugins",
];

/// `isBlockedOfficialName` (`schemas.ts:87-101`): the allowlist (compared
/// lowercased), then a ban on every character outside printable ASCII
/// (homograph defence, `NON_ASCII_PATTERN`), then
/// `BLOCKED_OFFICIAL_NAME_PATTERN` (`schemas.ts:71-72`):
///
/// ```text
/// /(?:official[^a-z0-9]*(anthropic|claude)
///  |(?:anthropic|claude)[^a-z0-9]*official
///  |^(?:anthropic|claude)[^a-z0-9]*(marketplace|plugins|official))/i
/// ```
///
/// Spelled as a matcher so the module stays regex-free. Under `/i`, `[^a-z0-9]`
/// is "any character that is not an ASCII letter or digit", so each alternative
/// is "keyword, skip non-alphanumerics, keyword" — the skip cannot jump over an
/// alphanumeric, and once the non-ASCII check above has passed the text is
/// plain ASCII, which is why `as_bytes` slices are safe here.
fn is_blocked_official_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    if ALLOWED_OFFICIAL_MARKETPLACE_NAMES.contains(&lower.as_str()) {
        return false;
    }
    if name
        .chars()
        .any(|character| !matches!(character, '\u{20}'..='\u{7E}'))
    {
        return true;
    }
    let text = lower.as_bytes();
    let skip_non_alphanumeric = |mut index: usize| {
        while index < text.len() && !text[index].is_ascii_alphanumeric() {
            index += 1;
        }
        index
    };
    let matches_at =
        |index: usize, word: &[u8]| text.get(index..).is_some_and(|rest| rest.starts_with(word));
    // `official … anthropic|claude`, any occurrence.
    let mut search_from = 0;
    while let Some(found) = text[search_from..]
        .windows(b"official".len())
        .position(|window| window == b"official")
    {
        let position = search_from + found;
        let next = skip_non_alphanumeric(position + b"official".len());
        if matches_at(next, b"anthropic") || matches_at(next, b"claude") {
            return true;
        }
        search_from = position + 1;
    }
    // `anthropic|claude … official`, any occurrence.
    for head in [b"anthropic".as_slice(), b"claude".as_slice()] {
        let mut search_from = 0;
        while let Some(found) = text[search_from..]
            .windows(head.len())
            .position(|window| window == head)
        {
            let position = search_from + found;
            let next = skip_non_alphanumeric(position + head.len());
            if matches_at(next, b"official") {
                return true;
            }
            search_from = position + 1;
        }
    }
    // `^anthropic|claude … marketplace|plugins|official`.
    for head in [b"anthropic".as_slice(), b"claude".as_slice()] {
        if matches_at(0, head) {
            let next = skip_non_alphanumeric(head.len());
            if matches_at(next, b"marketplace")
                || matches_at(next, b"plugins")
                || matches_at(next, b"official")
            {
                return true;
            }
        }
    }
    false
}

/// Resolve a marketplace manifest from a path that *already names* a manifest
/// file, or from a directory containing `.claude-plugin/marketplace.json`
/// (preferred) or `marketplace.json`.
///
/// This is the **cached-read** resolver and it deliberately has **no extension
/// requirement**, because legacy's cached reader has none: `readCachedMarketplace`
/// (`marketplaceManager.ts:2058-2074`) tries `installLocation/.claude-plugin/
/// marketplace.json`, and on `ENOENT`/`ENOTDIR` falls back to `installLocation`
/// itself — with no suffix test anywhere. That fallback is load-bearing for a
/// `url` marketplace, because legacy's own add path renames the downloaded
/// `{tempName}.json` to `finalCachePath = join(cacheDir, marketplace.name)`
/// (`:1709`, renamed at `:1738`), i.e. an **extensionless** file. Probed:
/// a `url` entry whose `installLocation` is `marketplaces/url-bare` reads OK
/// under legacy, so a suffix gate here would reject state legacy itself wrote.
///
/// The strict `.json` rule that *does* exist in legacy belongs to the **add
/// input** boundary, not to this function — see [`add_local_marketplace`] and
/// `parseMarketplaceInput.ts:126-140`. Collapsing the two gates into this one
/// was the defect: it made the read path as strict as the add path.
pub fn marketplace_manifest_path(path: &Path) -> Result<PathBuf> {
    if path.is_file() {
        return Ok(path.to_path_buf());
    }
    if path.is_dir() {
        let nested = path.join(".claude-plugin").join("marketplace.json");
        if nested.is_file() {
            return Ok(nested);
        }
        let flat = path.join("marketplace.json");
        if flat.is_file() {
            return Ok(flat);
        }
        bail!(
            "marketplace directory is missing .claude-plugin/marketplace.json: {}",
            path.display()
        );
    }
    bail!("marketplace path does not exist: {}", path.display())
}

pub fn load_marketplace_manifest(path: &Path) -> Result<MarketplaceManifest> {
    let manifest_path = marketplace_manifest_path(path)?;
    let value: Value = serde_json::from_str(&read_text_with_limit(
        &manifest_path,
        MAX_PLUGIN_MANIFEST_BYTES,
        "marketplace manifest",
    )?)
    .with_context(|| format!("invalid marketplace manifest {}", manifest_path.display()))?;
    let root = manifest_path
        .parent()
        .map(|parent| {
            // `.claude-plugin/marketplace.json` -> the plugin root above it.
            if parent.file_name().and_then(|name| name.to_str()) == Some(".claude-plugin") {
                parent.parent().unwrap_or(parent).to_path_buf()
            } else {
                parent.to_path_buf()
            }
        })
        .unwrap_or_else(|| PathBuf::from("."));
    // Canonicalize so relative plugin sources can be containment-checked
    // against a resolved root.
    let root = root.canonicalize().unwrap_or(root);
    let canonical_manifest = manifest_path
        .canonicalize()
        .with_context(|| format!("could not resolve {}", manifest_path.display()))?;
    if !canonical_manifest.starts_with(&root) {
        bail!(
            "marketplace manifest escaped the marketplace root: {}",
            manifest_path.display()
        );
    }
    parse_marketplace_manifest(&value, root, manifest_path)
}

/// One field of a `PluginSourceSchema` object arm, as the schema declares it.
#[derive(Clone, Copy)]
enum SourceField {
    /// `z.string()` — required, rejects a missing field.
    RequiredString,
    /// `z.string().min(1)` — `git-subdir`'s `path`.
    RequiredNonEmptyString,
    /// `z.string().optional()`
    OptionalString,
    /// `z.string().url().optional()`
    OptionalUrl,
    /// `gitSha().optional()`
    OptionalGitSha,
}

/// `PluginSourceSchema` (`schemas.ts:1062-1161`) applied to one marketplace
/// entry's `source`.
///
/// The union has one string arm (`RelativePath`, `z.string().startsWith('./')`,
/// `schemas.ts:162`) and exactly five object arms: `npm`, `pip`, `url`,
/// `github`, `git-subdir`. There is no `directory`, `file` or `git` object arm —
/// each is rejected with a bare `Invalid input` at the source path.
///
/// `url` is the schema's only git spelling: legacy's executor reads it through
/// `installFromGit` (`pluginLoader.ts:948`), and that is what the fetch path and
/// the integration fixture `tests/plugin_fetch_lane_r83.rs` use for clones.
///
/// Probed against the real schema under bun (`PluginSourceSchema().safeParse`):
///
/// ```text
/// "./a"                                            -> OK
/// "a"                                              -> Invalid string: must start with "./"
/// 42                                               -> Invalid input
/// {"source":"directory","path":"x"}                -> Invalid input
/// {"source":"file","path":"x"}                     -> Invalid input
/// {"source":"git","url":"u"}                       -> Invalid input
/// {"source":"npm"}                                 -> Invalid input
/// {"source":"npm","package":42}                    -> Invalid input
/// {"source":"npm","package":"x","version":5}       -> Invalid input
/// {"source":"npm","package":"x","registry":"nope"} -> registry: Invalid URL
/// {"source":"git-subdir","url":"u"}                -> Invalid input
/// {"source":"git-subdir","url":"u","path":""}      -> path: Too small: expected string to have >=1 characters
/// {"source":"url","url":"u","sha":"abc"}           -> sha: Too small: expected string to have >=40 characters,
///                                                     sha: Must be a full 40-character lowercase git commit SHA
/// ```
///
/// [`union_violations`] reproduces that split: a branch failing a shape check is
/// hard and loses the union, while a lone branch failing only checks keeps its
/// own paths and messages. Unknown keys are stripped, as `z.object` does, so an
/// extra field never rejects an entry.
fn plugin_source_violations(path: &[String], value: &Value) -> Vec<Violation> {
    let string_arm = match value {
        Value::String(text) => relative_path_violations(path, text, None),
        _ => vec![type_violation(path, "string", Some(value))],
    };
    let Some(object) = value.as_object() else {
        return union_violations(path, vec![string_arm]);
    };
    union_violations(
        path,
        vec![
            string_arm,
            // `package` is `NpmPackageNameSchema().or(z.string())`
            // (`schemas.ts:1070-1074`), so any string is accepted.
            source_object_arm(
                path,
                object,
                "npm",
                &[
                    ("package", SourceField::RequiredString),
                    ("version", SourceField::OptionalString),
                    ("registry", SourceField::OptionalUrl),
                ],
            ),
            source_object_arm(
                path,
                object,
                "pip",
                &[
                    ("package", SourceField::RequiredString),
                    ("version", SourceField::OptionalString),
                    ("registry", SourceField::OptionalUrl),
                ],
            ),
            source_object_arm(
                path,
                object,
                "url",
                &[
                    ("url", SourceField::RequiredString),
                    ("ref", SourceField::OptionalString),
                    ("sha", SourceField::OptionalGitSha),
                ],
            ),
            source_object_arm(
                path,
                object,
                "github",
                &[
                    ("repo", SourceField::RequiredString),
                    ("ref", SourceField::OptionalString),
                    ("sha", SourceField::OptionalGitSha),
                ],
            ),
            source_object_arm(
                path,
                object,
                "git-subdir",
                &[
                    ("url", SourceField::RequiredString),
                    ("path", SourceField::RequiredNonEmptyString),
                    ("ref", SourceField::OptionalString),
                    ("sha", SourceField::OptionalGitSha),
                ],
            ),
        ],
    )
}

/// One object arm of [`plugin_source_violations`]: the `source` literal, then
/// the fields the arm declares.
fn source_object_arm(
    path: &[String],
    object: &serde_json::Map<String, Value>,
    kind: &str,
    fields: &[(&str, SourceField)],
) -> Vec<Violation> {
    match object.get("source") {
        Some(Value::String(found)) if found == kind => {}
        // A literal mismatch aborts the branch. Its own message never reaches
        // the caller: a hard failure in every branch is what makes the union
        // report `Invalid input` at the source path.
        Some(_) => {
            return vec![Violation::hard(
                &child_path(path, "source"),
                format!("Invalid input: expected \"{kind}\""),
            )];
        }
        None => {
            return vec![type_violation(&child_path(path, "source"), "string", None)];
        }
    }
    let mut issues = Vec::new();
    for &(field, shape) in fields {
        let field_path = child_path(path, field);
        let value = object.get(field);
        match (shape, value) {
            (SourceField::RequiredString | SourceField::RequiredNonEmptyString, None) => {
                issues.push(type_violation(&field_path, "string", None));
            }
            (SourceField::RequiredString, Some(value)) if !value.is_string() => {
                issues.push(type_violation(&field_path, "string", Some(value)));
            }
            (SourceField::RequiredNonEmptyString, Some(Value::String(text))) => {
                if text.is_empty() {
                    issues.push(Violation::soft(
                        &field_path,
                        "Too small: expected string to have >=1 characters",
                    ));
                }
            }
            (SourceField::RequiredNonEmptyString, Some(value)) => {
                issues.push(type_violation(&field_path, "string", Some(value)));
            }
            (SourceField::OptionalString, Some(value)) if !value.is_string() => {
                issues.push(type_violation(&field_path, "string", Some(value)));
            }
            (SourceField::OptionalUrl, Some(Value::String(text))) => {
                if !is_url(text) {
                    issues.push(Violation::soft(&field_path, "Invalid URL"));
                }
            }
            (SourceField::OptionalUrl, Some(value)) => {
                issues.push(type_violation(&field_path, "string", Some(value)));
            }
            (SourceField::OptionalGitSha, Some(value)) => {
                issues.extend(git_sha_violations(&field_path, value));
            }
            _ => {}
        }
    }
    issues
}

/// `gitSha` (`schemas.ts:1046-1054`): `.length(40)` then the lowercase-hex
/// regex. Both are checks (`continue: true`), so a bad SHA surfaces both
/// messages instead of the union's `Invalid input`.
fn git_sha_violations(path: &[String], value: &Value) -> Vec<Violation> {
    let Some(sha) = value.as_str() else {
        return vec![type_violation(path, "string", Some(value))];
    };
    let mut issues = Vec::new();
    match sha.chars().count() {
        length if length < 40 => issues.push(Violation::soft(
            path,
            "Too small: expected string to have >=40 characters",
        )),
        length if length > 40 => issues.push(Violation::soft(
            path,
            "Too big: expected string to have <=40 characters",
        )),
        _ => {}
    }
    if !(sha.len() == 40
        && sha
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
    {
        issues.push(Violation::soft(
            path,
            "Must be a full 40-character lowercase git commit SHA",
        ));
    }
    issues
}

/// Parse an already-decoded marketplace document. `root` is the directory
/// relative plugin sources resolve against.
pub fn parse_marketplace_manifest(
    value: &Value,
    root: PathBuf,
    manifest_path: PathBuf,
) -> Result<MarketplaceManifest> {
    let object = value
        .as_object()
        .context("marketplace manifest must be a JSON object")?;
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .context("marketplace manifest requires a name")?;
    // `PluginMarketplaceSchema`'s name refines (`schemas.ts:216-246`): legacy
    // refuses to load such a marketplace at all, so this is a hard error, not a
    // `validate_marketplace` note.
    if let Some(problem) = marketplace_name_problem(name) {
        bail!("{problem}");
    }
    let owner = object.get("owner").and_then(|owner| {
        owner.as_object().map(|owner| MarketplaceOwner {
            name: owner.get("name").and_then(Value::as_str).map(str::to_owned),
            email: owner
                .get("email")
                .and_then(Value::as_str)
                .map(str::to_owned),
            url: owner.get("url").and_then(Value::as_str).map(str::to_owned),
        })
    });
    let plugins = object
        .get("plugins")
        .and_then(Value::as_array)
        .context("marketplace manifest requires a plugins array")?;
    let mut parsed = Vec::with_capacity(plugins.len());
    for (index, entry) in plugins.iter().enumerate() {
        let entry = entry
            .as_object()
            .context("marketplace plugin entry must be an object")?;
        let plugin_name = entry
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty())
            .context("marketplace plugin entry requires a name")?;
        // `PluginMarketplaceEntrySchema` (`schemas.ts:1254-1285`): the only
        // name refine is the space rule — unlike the marketplace name, a plugin
        // entry name may contain path separators and dots (the install cache
        // sanitizes them per component).
        if plugin_name.contains(' ') {
            bail!("Plugin name cannot contain spaces. Use kebab-case (e.g., \"my-plugin\")");
        }
        let source = entry
            .get("source")
            .cloned()
            .with_context(|| format!("marketplace plugin '{plugin_name}' requires a source"))?;
        // `PluginSourceSchema` (`schemas.ts:1062-1161`) is the gate legacy
        // applies to every entry source when it parses the document through
        // `PluginMarketplaceSchema` (`parseFileWithSchema`,
        // `marketplaceManager.ts:1372-1406`), before anything is cached, so this
        // is a load failure. The envelope below is that function's
        // `Invalid schema: <file> <path>: <message>` text (`:1399`), with the
        // issues joined the way it joins them (`, `).
        let source_path = vec!["plugins".to_owned(), index.to_string(), "source".to_owned()];
        let source_issues = plugin_source_violations(&source_path, &source);
        if !source_issues.is_empty() {
            bail!(
                "Invalid schema: {} {}",
                manifest_path.display(),
                source_issues
                    .iter()
                    .map(|issue| format!("{}: {}", issue.path.join("."), issue.message))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        parsed.push(MarketplacePlugin {
            name: plugin_name.to_owned(),
            source,
            description: entry
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_owned),
            version: entry
                .get("version")
                .and_then(Value::as_str)
                .map(str::to_owned),
            category: entry
                .get("category")
                .and_then(Value::as_str)
                .map(str::to_owned),
            tags: entry
                .get("tags")
                .and_then(Value::as_array)
                .map(|tags| {
                    tags.iter()
                        .filter_map(|tag| tag.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default(),
            strict: entry.get("strict").and_then(Value::as_bool).unwrap_or(true),
            dependencies: parse_dependencies(entry.get("dependencies").cloned())?,
        });
    }
    let metadata = object.get("metadata");
    Ok(MarketplaceManifest {
        name: name.to_owned(),
        owner,
        plugins: parsed,
        force_remove_deleted_plugins: object
            .get("forceRemoveDeletedPlugins")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        plugin_root: metadata
            .and_then(|metadata| metadata.get("pluginRoot"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        description: metadata
            .and_then(|metadata| metadata.get("description"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        allow_cross_marketplace_dependencies_on: object
            .get("allowCrossMarketplaceDependenciesOn")
            .and_then(Value::as_array)
            .map(|names| {
                names
                    .iter()
                    .filter_map(|name| name.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default(),
        root,
        manifest_path,
    })
}

/// Schema- and content-level validation of an already-decoded marketplace
/// document, the way `claude plugin validate` reports it.
///
/// Errors carry the `PluginMarketplaceSchema` refines plus the duplicate-name
/// check (`validatePlugin.ts:428-439`) and the `PluginSourceSchema` spelling of
/// each entry's `source`; warnings mirror
/// `validateMarketplaceManifest`'s warning block (`validatePlugin.ts:414-498`):
/// an empty `plugins` array, a missing `metadata.description`, and a
/// local-source entry whose declared version disagrees with the plugin's own
/// manifest — the case `calculatePluginVersion` silently resolves in favor of
/// the manifest. Severities let a caller print the legacy error/warning blocks
/// without guessing (`src/cli/handlers/plugins.ts:73-98`).
pub fn validate_marketplace(manifest: &MarketplaceManifest) -> Vec<PluginDiagnostic> {
    let mut diagnostics = Vec::new();
    if let Some(problem) = marketplace_name_problem(&manifest.name) {
        diagnostics.push(marketplace_diagnostic(
            manifest,
            "name",
            problem,
            PluginDiagnosticSeverity::Error,
        ));
    }
    if manifest.owner.is_none() {
        diagnostics.push(marketplace_diagnostic(
            manifest,
            "owner",
            "marketplace manifest requires an owner",
            PluginDiagnosticSeverity::Error,
        ));
    }
    if manifest.plugins.is_empty() {
        diagnostics.push(marketplace_diagnostic(
            manifest,
            "plugins",
            "Marketplace has no plugins defined",
            PluginDiagnosticSeverity::Warning,
        ));
    }
    let mut seen = BTreeSet::new();
    for (index, plugin) in manifest.plugins.iter().enumerate() {
        if !seen.insert(plugin.name.as_str()) {
            diagnostics.push(marketplace_diagnostic(
                manifest,
                format!("plugins.{index}.name"),
                format!(
                    "Duplicate plugin name \"{}\" found in marketplace",
                    plugin.name
                ),
                PluginDiagnosticSeverity::Error,
            ));
        }
        if plugin.name.contains(' ') {
            diagnostics.push(marketplace_diagnostic(
                manifest,
                format!("plugins.{index}.name"),
                "Plugin name cannot contain spaces. Use kebab-case (e.g., \"my-plugin\")",
                PluginDiagnosticSeverity::Error,
            ));
        }
        // `PluginSourceSchema` (`schemas.ts:1062-1161`), the same union the
        // loader gates on. Reporting its issues — instead of a private list of
        // "known kinds" — keeps `plugin validate`'s error block equal to what
        // legacy's safeParse produces for a manifest assembled without
        // [`parse_marketplace_manifest`]: a bare string keeps its `./` message,
        // and a `directory`/`file` object — neither of which is a schema arm —
        // is the union's own `Invalid input` at `plugins.<i>.source`.
        let source_path = vec!["plugins".to_owned(), index.to_string(), "source".to_owned()];
        for issue in plugin_source_violations(&source_path, &plugin.source) {
            diagnostics.push(marketplace_diagnostic(
                manifest,
                issue.path.join("."),
                issue.message,
                PluginDiagnosticSeverity::Error,
            ));
        }
        // Version mismatch warning (`validatePlugin.ts:441-487`): only local
        // string sources are checked — remote sources would need cloning — and
        // an unreadable plugin.json is someone else's error to report.
        if let Some(entry_version) = &plugin.version
            && let Value::String(source) = &plugin.source
            && source.starts_with("./")
            && let Ok(raw) = read_text_with_limit(
                &manifest
                    .root
                    .join(source)
                    .join(".claude-plugin/plugin.json"),
                MAX_PLUGIN_MANIFEST_BYTES,
                "plugin manifest",
            )
            && let Ok(parsed) = serde_json::from_str::<Value>(&raw)
            && let Some(manifest_version) = parsed.get("version").and_then(Value::as_str)
            && manifest_version != entry_version
        {
            diagnostics.push(marketplace_diagnostic(
                manifest,
                format!("plugins.{index}.version"),
                format!(
                    "Entry declares version \"{entry_version}\" but {source}/.claude-plugin/plugin.json says \"{manifest_version}\". \
                     At install time, plugin.json wins (calculatePluginVersion precedence) — the entry version is silently ignored. \
                     Update this entry to \"{manifest_version}\" to match."
                ),
                PluginDiagnosticSeverity::Warning,
            ));
        }
    }
    if manifest.description.is_none() {
        diagnostics.push(marketplace_diagnostic(
            manifest,
            "metadata.description",
            "No marketplace description provided. Adding a description helps users understand what this marketplace offers",
            PluginDiagnosticSeverity::Warning,
        ));
    }
    diagnostics
}

/// One [`PluginDiagnostic`] about a marketplace document. The `path` is always
/// the manifest the finding belongs to; `field` is the legacy `ValidationError`
/// path shape (`plugins.0.name`, `metadata.description`, ...), as
/// `plugins.ts:81` renders it (`error.path: error.message`).
fn marketplace_diagnostic(
    manifest: &MarketplaceManifest,
    field: impl Into<String>,
    message: impl Into<String>,
    severity: PluginDiagnosticSeverity,
) -> PluginDiagnostic {
    PluginDiagnostic {
        path: manifest.manifest_path.clone(),
        message: message.into(),
        field: field.into(),
        severity,
        validation_error: None,
        kind: None,
    }
}

/// Resolve a plugin's on-disk source directory for **local** sources.
///
/// This is the containment-checked resolver for the one source kind that needs
/// no fetch: the relative path string (`RelativePath`, the union's only string
/// arm). `PluginSourceSchema` has no `directory`, `file` or `git` object arm, so
/// there is no object form that resolves in place. Remote kinds (`github`,
/// `url`, `npm`, `pip`, `git-subdir`) belong to
/// [`materialize_plugin_source`], which fetches first and then applies the same
/// containment rules to the fetched tree. They fail here with a message naming
/// that entry point so a caller can never mistake this function for the full
/// resolver.
pub fn resolve_local_plugin_source(
    manifest: &MarketplaceManifest,
    plugin: &MarketplacePlugin,
) -> Result<PathBuf> {
    let base = match &manifest.plugin_root {
        Some(root) => {
            let root = root.trim_start_matches("./");
            let candidate = manifest.root.join(root);
            if !candidate.starts_with(&manifest.root) {
                bail!("marketplace metadata.pluginRoot escaped the marketplace root");
            }
            candidate
        }
        None => manifest.root.clone(),
    };
    let relative = match &plugin.source {
        Value::String(path) => path.clone(),
        Value::Object(object) => match object.get("source").and_then(Value::as_str) {
            Some(kind @ ("github" | "url" | "npm" | "pip" | "git-subdir")) => bail!(
                "plugin {} source '{}' is remote: resolve it through \
                 plugins::materialize_plugin_source, which performs the fetch",
                plugin.name,
                kind
            ),
            // `directory`, `file` and `git` have no `PluginSourceSchema` arm, so
            // [`parse_marketplace_manifest`] rejects them before install.
            // Legacy's executor would land on `cachePlugin`'s default arm
            // (`pluginLoader.ts:962`).
            Some(_) => bail!(
                "plugin {} source: Unsupported plugin source type",
                plugin.name
            ),
            None => bail!(
                "plugin {} source object requires a source field",
                plugin.name
            ),
        },
        _ => bail!("plugin {} source must be a string or object", plugin.name),
    };
    let candidate = base.join(relative.trim_start_matches("./"));
    let canonical = candidate.canonicalize().with_context(|| {
        format!(
            "plugin {} source does not exist: {}",
            plugin.name,
            candidate.display()
        )
    })?;
    if !canonical.starts_with(&manifest.root) {
        bail!(
            "plugin {} source escaped the marketplace root: {}",
            plugin.name,
            relative
        );
    }
    Ok(canonical)
}

// ---------------------------------------------------------------------------
// known marketplaces
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct KnownMarketplace {
    pub name: String,
    /// Raw source object (`{"source": "url", "url": ...}` or `{"source": "file",
    /// "path": ...}`), matching the legacy `known_marketplaces.json` entry.
    pub source: Value,
    pub install_location: PathBuf,
    /// `lastUpdated` ISO-8601 stamp, written by `addMarketplaceSource`
    /// (`marketplaceManager.ts:1917`) and refreshed by `refreshMarketplace`
    /// (`marketplaceManager.ts:2298`). `None` for an entry written before this
    /// field existed, so a rewrite leaves such an entry without a stale stamp.
    pub last_updated: Option<String>,
    /// `autoUpdate` (`setMarketplaceAutoUpdate`,
    /// `marketplaceManager.ts:1917-1918`): `None` when the file never recorded
    /// a choice, which is what lets [`is_marketplace_auto_update`] apply the
    /// official-marketplace default. Dropping this field on read would turn
    /// autoupdate back on for a marketplace the user explicitly turned off.
    #[serde(rename = "autoUpdate", skip_serializing_if = "Option::is_none")]
    pub auto_update: Option<bool>,
}

// ---------------------------------------------------------------------------
// plugin source fetch — src/utils/plugins/pluginLoader.ts
// ---------------------------------------------------------------------------

/// Environment variable that pins the git executable used for plugin fetches.
///
/// Not a legacy name: legacy resolves git with `whichSync('git') || 'git'`
/// (`src/utils/git.ts:212-216`). It exists here for the same reason the tests
/// need it — a process whose `PATH` has no git must be provable to fail with
/// the *git-missing* message rather than whatever a half-configured clone
/// produces, and a test cannot remove git from the host's `PATH`.
pub const PLUGIN_GIT_EXE_ENV: &str = "CODENESS_PLUGIN_GIT_EXE";

/// `GIT_NO_PROMPT_ENV` (`marketplaceManager.ts:510-513`): a fetch must fail
/// rather than block on a credential prompt that no one is there to answer.
const GIT_TERMINAL_PROMPT: &str = "0";
/// Keep submodule and redirect fetches on transports this installer validates.
const GIT_ALLOWED_PROTOCOLS: &str = "https:http:file:ssh";

/// What a fetched plugin source produced.
///
/// `path` is the directory that holds the plugin tree (after applying the
/// source's `path` subdirectory, if any). `cleanup` names the fetched root that
/// the caller must remove once it has copied the tree — legacy deletes the
/// temporary cache directory the same way (`cachePlugin`'s `rm` in the catch
/// block, `pluginLoader.ts:929-941`, and the `.git` removal at
/// `pluginInstallationHelpers.ts:328-331`).
#[derive(Debug)]
pub struct FetchedPluginSource {
    pub path: PathBuf,
    pub cleanup: Option<PathBuf>,
    /// HEAD of the clone, captured before `.git` is removed. Legacy uses it as
    /// the version when neither `plugin.json` nor the marketplace entry names
    /// one (`calculatePluginVersion` step 3/4, `pluginVersioning.ts:64-97`), and
    /// records it in `installed_plugins.json` as `gitCommitSha`.
    pub git_commit_sha: Option<String>,
}

/// Fetch a plugin source that is not on the local filesystem.
///
/// Mirrors `cachePlugin` (`pluginLoader.ts:918-965`) for the kinds that can be
/// implemented without a new crate dependency:
///
/// * `github` — availability check, shallow clone into a temporary directory,
///   verify the clone contains a plugin manifest, then hand the tree back.
///   `installFromGitHub` (`pluginLoader.ts:645-678`) synthesizes the URL and
///   delegates to `gitClone` (`:536-643`).
/// * `url` — legacy treats this as a **git** URL (`pluginLoader.ts:947-948`,
///   `installFromGit(source.url, …)`), not an archive download. It is the
///   schema's only git spelling, so a clone over `url` is the same fetch path
///   the `github` arm uses; an archive URL is refused by the named bail because
///   unpacking it needs a zip/tar reader this crate does not have.
/// * `npm` / `pip` — a package-manager install into a temporary directory,
///   gated on that manager being on `PATH`. Legacy supports npm and throws
///   "Python package plugins are not yet supported" for pip (`:959-960`).
///
/// The returned tree is **untrusted input**. Nothing in this function executes
/// anything from it: git and the package manager are the system binaries, and
/// the tree is only ever read/copied afterwards. Validation of the plugin
/// manifest is the caller's step ([`load`], which every install path already
/// runs on the staged tree).
/// `git_override` is the value of [`PLUGIN_GIT_EXE_ENV`], or `None` to read it
/// from the environment. It is a parameter rather than a hidden `env::var` read
/// so tests can exercise the "git is absent" and "git is absent but the source
/// is local" paths without mutating process-global state from a
/// multi-threaded test binary.
pub fn fetch_plugin_source(
    source: &Value,
    temp_root: &Path,
    git_override: Option<PathBuf>,
) -> Result<FetchedPluginSource> {
    let object = source.as_object().context(
        "plugin source must be a relative path or source object; \
         a fetched source is always an object",
    )?;
    let kind = object
        .get("source")
        .and_then(Value::as_str)
        .context("plugin source object is missing source")?;
    match kind {
        "github" => {
            let repo = object
                .get("repo")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .context("GitHub plugin source is missing repo")?;
            // `installFromGitHub` (`pluginLoader.ts:667-676`): the repo must be
            // `owner/name` over a fixed character set BEFORE it is pasted into
            // an SSH URL, so a crafted repo cannot add its own URL syntax.
            if !is_github_repo(repo) {
                bail!("Invalid GitHub repository format: {repo}. Expected format: owner/repo");
            }
            let git_url = if crate::analytics::is_env_truthy(
                std::env::var("CLAUDE_CODE_REMOTE").ok().as_deref(),
            ) {
                format!("https://github.com/{repo}.git")
            } else {
                format!("git@github.com:{repo}.git")
            };
            clone_plugin_repository(&git_url, object, temp_root, git_override.clone())
        }
        "url" => {
            // `validateGitUrl` (`pluginLoader.ts:468-490`): only https/http/
            // file and `git@host:` URLs. The check runs before the URL reaches
            // git so a shell-ish or `ext::` transport never gets the chance.
            let url = object
                .get("url")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .context("git plugin source is missing url")?;
            validate_git_url(url)?;
            clone_plugin_repository(url, object, temp_root, git_override.clone())
        }
        "npm" => fetch_package_source("npm", object, temp_root),
        "pip" => {
            // Legacy's own state (`pluginLoader.ts:959-960`) — a named bail, not
            // an absence. This port keeps the same refusal so a pip source is
            // never half-materialized.
            bail!("Python package plugins are not yet supported")
        }
        "git-subdir" => {
            let url = object
                .get("url")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .context("git-subdir plugin source is missing url")?;
            let subdir = object
                .get("path")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .context("git-subdir plugin source is missing path")?;
            if path_escapes(subdir) {
                bail!("git-subdir plugin path is unsafe: {subdir}");
            }
            // `resolveGitSubdirUrl` (`pluginLoader.ts:684-691`): GitHub
            // shorthand or any validated git URL.
            let git_url = if is_github_repo(url) {
                if crate::analytics::is_env_truthy(
                    std::env::var("CLAUDE_CODE_REMOTE").ok().as_deref(),
                ) {
                    format!("https://github.com/{url}.git")
                } else {
                    format!("git@github.com:{url}.git")
                }
            } else {
                validate_git_url(url)?;
                url.to_owned()
            };
            let fetched =
                clone_plugin_repository(&git_url, object, temp_root, git_override.clone())?;
            let root = fetched
                .cleanup
                .clone()
                .unwrap_or_else(|| fetched.path.clone());
            let subdir_path = root.join(subdir);
            let canonical = subdir_path.canonicalize().with_context(|| {
                format!(
                    "git-subdir plugin source has no '{}' directory in the clone",
                    subdir
                )
            })?;
            // The subdirectory must be inside the clone; `..` was refused above,
            // and a symlink inside the clone is the remaining way out.
            if !canonical.starts_with(&root) || !canonical.is_dir() {
                bail!("git-subdir plugin source is outside the cloned repository");
            }
            Ok(FetchedPluginSource {
                path: canonical,
                cleanup: fetched.cleanup,
                git_commit_sha: fetched.git_commit_sha,
            })
        }
        other => bail!("plugin source '{other}' is unavailable in the Rust CLI"),
    }
}

/// `installFromGitHub`'s repo test (`pluginLoader.ts:667-673`), byte-for-byte:
/// exactly one `/`, and every character an ASCII alphanumeric or `-_.` or the
/// separator itself.
fn is_github_repo(repo: &str) -> bool {
    let mut parts = repo.split('/');
    let (Some(owner), Some(name), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    !owner.is_empty()
        && !name.is_empty()
        && repo
            .chars()
            .all(|value| value.is_ascii_alphanumeric() || matches!(value, '-' | '_' | '.' | '/'))
}

/// `validateGitUrl` (`pluginLoader.ts:468-490`). Accepts `https:`, `http:`,
/// `file:` and `git@host:` URLs and refuses everything else with legacy's
/// message, so `ext::sh -c …` and `ssh://`-with-a-command cannot reach git.
fn validate_git_url(url: &str) -> Result<()> {
    if is_scp_like_git_url(url) {
        return Ok(());
    }
    match reqwest::Url::parse(url) {
        Ok(parsed) => {
            if matches!(parsed.scheme(), "https" | "http" | "file") {
                Ok(())
            } else {
                bail!(
                    "Invalid git URL protocol: {}:. Only HTTPS, HTTP, file:// and SSH (git@) URLs are supported.",
                    parsed.scheme()
                )
            }
        }
        Err(_) => bail!("Invalid git URL: {url}"),
    }
}

/// `^git@[a-zA-Z0-9.-]+:` from `validateGitUrl`'s fallback.
fn is_scp_like_git_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("git@") else {
        return false;
    };
    let Some((host, path)) = rest.split_once(':') else {
        return false;
    };
    !host.is_empty()
        && !path.is_empty()
        && host
            .chars()
            .all(|value| value.is_ascii_alphanumeric() || matches!(value, '.' | '-'))
}

/// Clone `git_url` into a temporary directory under `temp_root`, honouring the
/// source object's `ref` and `sha`.
///
/// Mirrors `gitClone` (`pluginLoader.ts:536-643`):
/// availability check → `git clone --depth 1 --recurse-submodules
/// --shallow-submodules [--branch ref] [--no-checkout]` → for a `sha`, a shallow
/// `fetch --depth 1 origin <sha>` with an `--unshallow` fallback, then
/// `checkout <sha>` → require a plugin manifest → return the tree.
///
/// A `sha` without a valid 40-hex spelling is refused before git sees it, which
/// is the same constraint `gitSha()` puts on the schema (`schemas.ts:1046-1054`)
/// and the reason a SHA cannot be used to smuggle a revision expression.
fn clone_plugin_repository(
    git_url: &str,
    source: &serde_json::Map<String, Value>,
    temp_root: &Path,
    git_override: Option<PathBuf>,
) -> Result<FetchedPluginSource> {
    let reference = source.get("ref").and_then(Value::as_str);
    // Validate the arguments BEFORE the availability check, so a malformed
    // source is reported as malformed on every host, whether or not git is
    // installed.
    let sha = match source.get("sha").and_then(Value::as_str) {
        Some(sha) => {
            if sha.len() != 40 || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
                bail!("plugin source sha must be a full 40-character hexadecimal commit SHA");
            }
            Some(sha)
        }
        None => None,
    };
    let git = resolve_git_executable(git_override.as_deref())?;
    let temp = unique_fetch_dir(temp_root, "git")?;
    let mut args = vec![
        "-c".to_owned(),
        "protocol.ext.allow=never".to_owned(),
        "clone".to_owned(),
        "--depth".to_owned(),
        "1".to_owned(),
        "--recurse-submodules".to_owned(),
        "--shallow-submodules".to_owned(),
    ];
    if let Some(reference) = reference {
        args.push("--branch".to_owned());
        args.push(reference.to_owned());
    }
    if sha.is_some() {
        // `gitClone`'s `--no-checkout` when a SHA will be checked out later.
        args.push("--no-checkout".to_owned());
    }
    args.push("--".to_owned());
    args.push(git_url.to_owned());
    args.push(temp.to_string_lossy().into_owned());
    let clone = run_git(&git, &args, None)?;
    if !clone.status_success {
        let _ = remove_tree(&temp);
        bail!(
            "Failed to clone repository: {}",
            git_failure_text(&clone, git_url)
        );
    }
    if let Some(sha) = sha {
        let shallow = run_git(
            &git,
            &["fetch", "--depth", "1", "origin", sha]
                .map(str::to_owned)
                .to_vec(),
            Some(&temp),
        )?;
        if !shallow.status_success {
            // Servers without arbitrary-SHA fetch support: try the full history.
            let unshallow = run_git(
                &git,
                &["fetch".to_owned(), "--unshallow".to_owned()],
                Some(&temp),
            )?;
            if !unshallow.status_success {
                let _ = remove_tree(&temp);
                bail!(
                    "Failed to fetch commit {sha}: {}",
                    git_failure_text(&unshallow, git_url)
                );
            }
        }
        let checkout = run_git(&git, &["checkout".to_owned(), sha.to_owned()], Some(&temp))?;
        if !checkout.status_success {
            let _ = remove_tree(&temp);
            bail!(
                "Failed to checkout commit {sha}: {}",
                git_failure_text(&checkout, git_url)
            );
        }
        let revision = head_revision(&git, &temp);
        if revision.eq_ignore_ascii_case(sha) {
            // Pinned as requested.
        } else {
            let _ = remove_tree(&temp);
            bail!("Fetched commit does not match the pinned SHA {sha} (HEAD is {revision})");
        }
    }
    // A clone with no manifest is not a plugin. Legacy reaches the same verdict
    // one step later — `cachePlugin` throws
    // "Plugin has an invalid manifest file at …" / "Failed to parse manifest"
    // (`pluginLoader.ts:993-1033`) — but it does so after copying the whole tree
    // into the cache. Checking here keeps a bad remote from ever landing in the
    // cache, and the caller's own [`load`] still validates the content.
    if !has_plugin_manifest(&temp) {
        let _ = remove_tree(&temp);
        bail!(
            "plugin source repository does not contain a plugin manifest \
             (.claude-plugin/plugin.json or plugin.json)"
        );
    }
    // Captured now, because the caller removes the fetch scratch — and with it
    // `.git` — before the versioned copy is written, exactly as legacy removes
    // `.git` from the cached tree (`pluginInstallationHelpers.ts:328-331`).
    let revision = head_revision(&git, &temp);
    Ok(FetchedPluginSource {
        path: temp.clone(),
        cleanup: Some(temp),
        git_commit_sha: Some(revision),
    })
}

/// `git rev-parse HEAD` inside a finished clone, or `"unknown"` when the clone
/// has no readable HEAD.
///
/// Legacy reads the same value through `getHeadForDir` (`gitFilesystem.ts`,
/// used by `calculatePluginVersion`, `pluginVersioning.ts:70-97`) and falls back
/// rather than failing an otherwise good install, which is why this cannot
/// return an error.
fn head_revision(git: &str, directory: &Path) -> String {
    let mut command = std::process::Command::new(git);
    command
        .args(["rev-parse", "HEAD"])
        .current_dir(directory)
        .env("GIT_TERMINAL_PROMPT", GIT_TERMINAL_PROMPT)
        .env("GIT_ASKPASS", "")
        .env("GIT_ALLOW_PROTOCOL", GIT_ALLOWED_PROTOCOLS)
        .stdin(std::process::Stdio::null());
    match command.output() {
        Ok(output) if output.status.success() => {
            let sha = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            if sha.is_empty() {
                UNKNOWN_PLUGIN_VERSION.to_owned()
            } else {
                sha
            }
        }
        _ => UNKNOWN_PLUGIN_VERSION.to_owned(),
    }
}

/// `installFromNpm` (`pluginLoader.ts:492-526`), plus the pip arm of this
/// port's own `commands.rs` path: install into a temporary prefix with scripts
/// disabled, then return the package directory.
///
/// npm is gated on the binary being on `PATH`; a missing manager is a named
/// failure, never a silent success. `--ignore-scripts` is load-bearing security:
/// a fetched package must not execute its own install hooks, and legacy's
/// `npm install` (`pluginLoader.ts:512`) does not pass it — this port is
/// stricter, deliberately, because the package is untrusted input.
fn fetch_package_source(
    manager: &str,
    source: &serde_json::Map<String, Value>,
    temp_root: &Path,
) -> Result<FetchedPluginSource> {
    let package = source
        .get("package")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .context("package plugin source is missing package")?;
    if !command_on_path(manager) {
        bail!("{manager} plugin source requires {manager} to be installed and on PATH");
    }
    let version = source.get("version").and_then(Value::as_str);
    let registry = source.get("registry").and_then(Value::as_str);
    let temp = unique_fetch_dir(temp_root, manager)?;
    let mut command = std::process::Command::new(manager);
    command.args([
        "install",
        "--prefix",
        &temp.to_string_lossy(),
        "--no-save",
        "--ignore-scripts",
        "--no-audit",
        "--no-fund",
    ]);
    let spec = version
        .map(|version| format!("{package}@{version}"))
        .unwrap_or_else(|| package.to_owned());
    command.arg(spec);
    if let Some(registry) = registry {
        command.args(["--registry", registry]);
    }
    let output = command
        .output()
        .with_context(|| format!("{manager} plugin install requires {manager}"))?;
    if !output.status.success() {
        let _ = remove_tree(&temp);
        bail!(
            "{manager} plugin install failed for '{package}': {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let package_path = npm_package_dir(&temp, package);
    let Ok(canonical) = package_path.canonicalize() else {
        let _ = remove_tree(&temp);
        bail!("{manager} package did not materialize a plugin directory");
    };
    Ok(FetchedPluginSource {
        path: canonical,
        cleanup: Some(temp),
        git_commit_sha: None,
    })
}

/// `{prefix}/node_modules/{package}`, with the scoped `@scope/name` split out
/// the way npm lays it out.
fn npm_package_dir(prefix: &Path, package: &str) -> PathBuf {
    let modules = prefix.join("node_modules");
    match package
        .strip_prefix('@')
        .and_then(|rest| rest.split_once('/'))
    {
        Some((scope, name)) => modules.join(format!("@{scope}")).join(name),
        None => modules.join(package),
    }
}

/// True when `directory` (or one of the two manifest locations legacy checks)
/// is a plugin tree.
fn has_plugin_manifest(directory: &Path) -> bool {
    directory.join(".claude-plugin/plugin.json").is_file()
        || directory.join("plugin.json").is_file()
}

/// A `..` path component, in either separator spelling.
fn path_escapes(path: &str) -> bool {
    path.split(['/', '\\']).any(|part| part == "..")
}

/// `whichSync(command)`: walk `PATH`, and on Windows try every `PATHEXT`
/// extension (`src/utils/which.ts:12-30`). Legacy's own
/// `isCommandAvailable` (`gitAvailability.ts:21-27`) is this same lookup.
pub fn command_on_path(command: &str) -> bool {
    if let Some(override_path) = std::env::var_os(PLUGIN_GIT_EXE_ENV)
        && command == "git"
        && !override_path.is_empty()
    {
        return Path::new(&override_path).is_file();
    }
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    let extensions: Vec<String> = std::env::var("PATHEXT")
        .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_owned())
        .split(';')
        .filter(|extension| !extension.is_empty())
        .map(str::to_owned)
        .collect();
    for directory in std::env::split_paths(&path) {
        if directory.join(command).is_file() {
            return true;
        }
        for extension in &extensions {
            if directory.join(format!("{command}{extension}")).is_file() {
                return true;
            }
            if directory
                .join(format!("{command}{}", extension.to_lowercase()))
                .is_file()
            {
                return true;
            }
        }
    }
    false
}

/// The git binary, or legacy's availability error.
///
/// `checkGitAvailable` is called by the legacy install path before a clone
/// (`pluginLoader.ts:725-730` uses it verbatim for `git-subdir`), and the
/// message there is the shape reused here.
fn resolve_git_executable(git_override: Option<&Path>) -> Result<String> {
    let configured = match git_override {
        Some(path) => Some(path.to_path_buf()),
        None => std::env::var_os(PLUGIN_GIT_EXE_ENV).map(PathBuf::from),
    };
    if let Some(override_path) = configured {
        if !override_path.is_file() {
            bail!(
                "{PLUGIN_GIT_EXE_ENV} points at {} which is not a file; \
                 plugin sources that need git cannot be fetched",
                override_path.display()
            );
        }
        return Ok(override_path.to_string_lossy().into_owned());
    }
    if !command_on_path("git") {
        bail!(
            "git is required to fetch github/url plugin sources but was not found on PATH. \
             Install git and try again."
        );
    }
    Ok("git".to_owned())
}

/// One finished `git` invocation.
struct GitInvocation {
    status_success: bool,
    stderr: String,
    stderr_truncated: bool,
}

/// Keep only the newest part of plugin git stderr. Progress output may be
/// arbitrarily large, but the useful failure detail is usually near the end.
const MAX_PLUGIN_GIT_STDERR_BYTES: usize = 64 * 1024;

/// Drain an entire reader while retaining at most the requested byte limit
/// from its tail. Continuing to read after the cap is reached is essential:
/// otherwise a child that fills its stderr pipe can block before it exits.
fn read_capped_tail(reader: &mut impl Read, limit: usize) -> (Vec<u8>, bool) {
    let mut retained = Vec::with_capacity(limit);
    let mut buffer = [0u8; 8192];
    let mut total_bytes = 0usize;
    let mut truncated = false;
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                total_bytes = total_bytes.saturating_add(count);
                truncated = total_bytes > limit;
                if count >= limit {
                    retained.clear();
                    retained.extend_from_slice(&buffer[count - limit..count]);
                    continue;
                }
                let overflow = retained.len().saturating_add(count).saturating_sub(limit);
                if overflow > 0 {
                    retained.drain(..overflow);
                    truncated = true;
                }
                retained.extend_from_slice(&buffer[..count]);
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    (retained, truncated)
}

/// Run `git` with the no-prompt environment, captured output and a bounded wait.
///
/// The timeout matches legacy's `getPluginGitTimeoutMs`
/// (`marketplaceManager.ts:515-526`): `CLAUDE_CODE_PLUGIN_GIT_TIMEOUT_MS` when
/// it parses to a positive integer, else 120 s. Legacy's `execFileNoThrowWithCwd`
/// kills the child at the deadline; this does the same.
fn run_git(git: &str, args: &[String], cwd: Option<&Path>) -> Result<GitInvocation> {
    let mut command = std::process::Command::new(git);
    command
        .args(args)
        .env("GIT_TERMINAL_PROMPT", GIT_TERMINAL_PROMPT)
        .env("GIT_ASKPASS", "")
        .env("GIT_ALLOW_PROTOCOL", GIT_ALLOWED_PROTOCOLS)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    let mut child = command.spawn().with_context(|| {
        format!("could not run {git}: git is required to fetch github/url plugin sources")
    })?;
    let mut pipe = child
        .stderr
        .take()
        .context("git stderr pipe was not captured")?;
    // Drain stderr on its own thread: a chatty clone that fills the pipe buffer
    // would otherwise block forever while this thread waits on `try_wait`.
    let reader =
        std::thread::spawn(move || read_capped_tail(&mut pipe, MAX_PLUGIN_GIT_STDERR_BYTES));
    let timeout = plugin_git_timeout();
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    bail!(
                        "git clone timed out after {}s. The repository may be too large for the \
                         current timeout; set CLAUDE_CODE_PLUGIN_GIT_TIMEOUT_MS to increase it.",
                        timeout.as_secs()
                    );
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = reader.join();
                return Err(error).context("git wait failed");
            }
        }
    };
    let (stderr, stderr_truncated) = reader.join().unwrap_or_default();
    Ok(GitInvocation {
        status_success: status.success(),
        stderr: String::from_utf8_lossy(&stderr).trim().to_owned(),
        stderr_truncated,
    })
}

/// `getPluginGitTimeoutMs` (`marketplaceManager.ts:515-526`).
fn plugin_git_timeout() -> std::time::Duration {
    let parsed = std::env::var("CLAUDE_CODE_PLUGIN_GIT_TIMEOUT_MS")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|value| *value > 0);
    std::time::Duration::from_millis(parsed.unwrap_or(120_000))
}

/// The failure text legacy puts after its own prefix (`pluginLoader.ts:558-566`
/// throws `Failed to clone repository: ${stderr}`). An empty stderr falls back
/// to the exit description, because git can fail without writing one
/// (`marketplaceManager.ts:975-982`), and the URL is redacted before it is
/// embedded — `redactUrlCredentials` (`marketplaceManager.ts:1213-1232`).
fn git_failure_text(invocation: &GitInvocation, git_url: &str) -> String {
    let redacted = redact_url_credentials(git_url);
    let mut message = if invocation.stderr.trim().is_empty() {
        format!(
            "git exited with a failure status and wrote no stderr (source: {redacted}). \
             Run with --debug to see the full command."
        )
    } else {
        invocation.stderr.replace(git_url, &redacted)
    };
    if invocation.stderr_truncated {
        message
            .push_str("\n[git stderr truncated; showing the last 64 KiB to keep output bounded]");
    }
    message
}

// `redactUrlCredentials` (`marketplaceManager.ts:1213-1232`): on http(s) URLs
// both user and password become `***`; anything else passes through.
#[cfg(test)]
mod plugin_git_stderr_tests {
    use super::{GitInvocation, MAX_PLUGIN_GIT_STDERR_BYTES, git_failure_text, read_capped_tail};
    use std::io::{self, Read};

    struct RepeatedBytes {
        remaining: usize,
    }

    impl Read for RepeatedBytes {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            let count = output.len().min(self.remaining);
            output[..count].fill(b'x');
            self.remaining -= count;
            Ok(count)
        }
    }

    #[test]
    fn plugin_git_stderr_drains_large_output_with_bounded_retention() {
        let total = 128 * 1024 * 1024;
        let mut input = RepeatedBytes { remaining: total };
        let (retained, truncated) = read_capped_tail(&mut input, MAX_PLUGIN_GIT_STDERR_BYTES);

        assert_eq!(retained.len(), MAX_PLUGIN_GIT_STDERR_BYTES);
        assert!(retained.iter().all(|byte| *byte == b'x'));
        assert!(truncated);
        assert_eq!(input.remaining, 0, "the pipe must be fully drained");
    }

    #[test]
    fn plugin_git_stderr_marks_only_actual_truncation() {
        let mut exact = &b"abcd"[..];
        let (retained, truncated) = read_capped_tail(&mut exact, 4);
        assert_eq!(retained, b"abcd");
        assert!(!truncated);

        let mut over = &b"abcde"[..];
        let (retained, truncated) = read_capped_tail(&mut over, 4);
        assert_eq!(retained, b"bcde");
        assert!(truncated);
    }

    #[test]
    fn plugin_git_failure_diagnostic_discloses_truncated_stderr() {
        let invocation = GitInvocation {
            status_success: false,
            stderr: "fatal: fetch failed".to_owned(),
            stderr_truncated: true,
        };
        let text = git_failure_text(&invocation, "https://example.invalid/repo.git");
        assert!(text.contains("fatal: fetch failed"));
        assert!(text.contains("stderr truncated"));
        assert!(text.contains("last 64 KiB"));
    }
}

fn redact_url_credentials(url: &str) -> String {
    let Ok(mut parsed) = reqwest::Url::parse(url) else {
        return url.to_owned();
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return url.to_owned();
    }
    if parsed.username().is_empty() && parsed.password().is_none() {
        return url.to_owned();
    }
    if !parsed.username().is_empty() {
        let _ = parsed.set_username("***");
    }
    if parsed.password().is_some() {
        let _ = parsed.set_password(Some("***"));
    }
    parsed.to_string()
}

/// A unique, not-yet-existing directory under `temp_root` for one fetch.
///
/// `temp_root` is the plugin cache directory the caller already owns (legacy
/// stages inside `cache/`, `pluginLoader.ts:917-921`), so the fetch is on the
/// same filesystem as the final versioned path and the rename cannot hit EXDEV.
fn unique_fetch_dir(temp_root: &Path, kind: &str) -> Result<PathBuf> {
    fs::create_dir_all(temp_root)
        .with_context(|| format!("could not create {}", temp_root.display()))?;
    let path = temp_root.join(format!(
        ".fetch-{kind}-{}-{}",
        std::process::id(),
        now_millis()
    ));
    if path.exists() {
        bail!("fetch scratch directory already exists: {}", path.display());
    }
    Ok(path)
}

/// Materialize a marketplace entry's source: the relative path string resolves
/// in place, and remote kinds (`github`/`url`/`npm`/`pip`/`git-subdir`, plus
/// the `git` spelling legacy's `cachePlugin` does not have) are fetched into a
/// scratch directory under the plugin cache.
///
/// This is the single resolver both install entry points share —
/// [`install_plugin`] and `codeness plugin install`'s
/// `commands.rs::materialize_plugin_source` — so a source kind can never be
/// remote in one and local in the other. Legacy splits the same work between
/// `cachePlugin` (`pluginLoader.ts:918-965`) for remote sources and
/// `validatePathWithinBase` + `copyDir` for local ones
/// (`pluginInstallationHelpers.ts:87-107`, `pluginLoader.ts:414-434`); the
/// containment guarantee is preserved here by delegating local resolution to
/// [`resolve_local_plugin_source`].
///
/// The caller owns `cleanup` and must remove it after copying the tree. On
/// failure the fetched tree is removed here, so a bad remote never leaves
/// scratch behind.
pub fn materialize_plugin_source(
    config_root: &Path,
    manifest: &MarketplaceManifest,
    plugin: &MarketplacePlugin,
) -> Result<FetchedPluginSource> {
    materialize_plugin_source_with_git(config_root, manifest, plugin, None)
}

/// [`materialize_plugin_source`] with the git executable supplied explicitly
/// (see [`fetch_plugin_source`] for why this is a parameter).
pub fn materialize_plugin_source_with_git(
    config_root: &Path,
    manifest: &MarketplaceManifest,
    plugin: &MarketplacePlugin,
    git_override: Option<PathBuf>,
) -> Result<FetchedPluginSource> {
    let kind = plugin
        .source
        .as_object()
        .and_then(|object| object.get("source"))
        .and_then(Value::as_str);
    if !matches!(kind, Some("github" | "url" | "npm" | "pip" | "git-subdir")) {
        // A relative string source resolves in place, with the containment
        // checks `resolve_local_plugin_source` applies. An object that is not
        // one of the fetchable kinds (a `directory`/`file`/`git` object, say)
        // has no schema arm and is refused there.
        return Ok(FetchedPluginSource {
            path: resolve_local_plugin_source(manifest, plugin)?,
            cleanup: None,
            git_commit_sha: None,
        });
    }
    let scratch = plugin_content_root(config_root).join(PLUGIN_CACHE_SUBDIR);
    fetch_plugin_source(&plugin.source, &scratch, git_override)
}

/// `{config_root}/plugins`.
///
/// Deliberately the *unresolved* form, because it is where the two **state
/// files** live (`installed_plugins.json`, `known_marketplaces.json`) and every
/// reader must agree on it. The duplication this used to guard against — a
/// second, older copy of the plugins root inside `commands.rs`
/// (`marketplace_config_path`, commands.rs:2467) — is gone: that function now
/// calls [`known_marketplaces_path`] here, so `codeness plugin install` and
/// activation cannot disagree about where the marketplace list and the
/// installation records are.
///
/// **Content** does *not* use this function: it follows the fully resolved
/// legacy `getPluginsDirectory` (`pluginDirectories.ts:53-63`), which also
/// applies `CLAUDE_CODE_PLUGIN_CACHE_DIR` and the cowork switch, so that the
/// orphan sweep can walk it. See [`plugin_content_root`].
pub fn plugins_directory(config_root: &Path) -> PathBuf {
    config_root.join(PLUGINS_DIR_NAME)
}

pub fn known_marketplaces_path(config_root: &Path) -> PathBuf {
    plugins_directory(config_root).join("known_marketplaces.json")
}

pub fn marketplace_cache_dir(config_root: &Path) -> PathBuf {
    plugins_directory(config_root).join("marketplaces")
}

pub fn read_known_marketplaces(config_root: &Path) -> Result<BTreeMap<String, KnownMarketplace>> {
    let path = known_marketplaces_path(config_root);
    let value = match read_plugin_config_bytes(&path) {
        Ok(Some(bytes)) => serde_json::from_slice::<Value>(&bytes)
            .with_context(|| format!("invalid marketplace configuration {}", path.display()))?,
        Ok(None) => Value::Null,
        Err(error) => {
            return Err(error).with_context(|| format!("could not read {}", path.display()));
        }
    };
    let Some(entries) = value.as_object() else {
        return Ok(BTreeMap::new());
    };
    let mut marketplaces = BTreeMap::new();
    for (name, entry) in entries {
        let Some(entry) = entry.as_object() else {
            continue;
        };
        let Some(install_location) = entry.get("installLocation").and_then(Value::as_str) else {
            continue;
        };
        marketplaces.insert(
            name.clone(),
            KnownMarketplace {
                name: name.clone(),
                source: entry.get("source").cloned().unwrap_or(Value::Null),
                install_location: PathBuf::from(install_location),
                last_updated: entry
                    .get("lastUpdated")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                auto_update: entry.get("autoUpdate").and_then(Value::as_bool),
            },
        );
    }
    Ok(marketplaces)
}

/// Write `known_marketplaces.json`, preserving the legacy entry shape.
pub fn write_known_marketplaces(
    config_root: &Path,
    marketplaces: &BTreeMap<String, KnownMarketplace>,
) -> Result<()> {
    let path = known_marketplaces_path(config_root);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", parent.display()))?;
    }
    let mut object = serde_json::Map::new();
    for (name, marketplace) in marketplaces {
        let mut entry = serde_json::json!({
            "source": marketplace.source,
            "installLocation": marketplace.install_location.to_string_lossy(),
        });
        if let Some(last_updated) = &marketplace.last_updated
            && let Some(entry) = entry.as_object_mut()
        {
            entry.insert("lastUpdated".into(), Value::String(last_updated.clone()));
        }
        if let Some(auto_update) = marketplace.auto_update
            && let Some(entry) = entry.as_object_mut()
        {
            entry.insert("autoUpdate".into(), Value::Bool(auto_update));
        }
        object.insert(name.clone(), entry);
    }
    write_plugin_config_json(&path, &Value::Object(object))?;
    Ok(())
}

/// Register a marketplace that already lives on disk (a `marketplace.json`
/// file or a directory containing one).
///
/// The **add** boundary is stricter than the cached-read resolver on purpose.
/// `parseMarketplaceInput.ts:126-140` accepts a file input only when the path
/// ends in `.json` (`:127-133`, error `File path must point to a .json file
/// (marketplace.json), but got: …`) and otherwise records `directory`
/// (`:134-135`). That gate lives here rather than inside
/// [`marketplace_manifest_path`] because the two legacy call sites have
/// different strictness: refusing an extensionless *user argument* is correct,
/// while refusing an extensionless *cached file legacy itself wrote* is not.
pub fn add_local_marketplace(
    config_root: &Path,
    path: &Path,
    requested_name: Option<&str>,
) -> Result<KnownMarketplace> {
    if path.is_file() && path.extension().and_then(|value| value.to_str()) != Some("json") {
        bail!(
            "File path must point to a .json file (marketplace.json), but got: {}",
            path.display()
        );
    }
    let manifest = load_marketplace_manifest(path)?;
    if let Some(requested) = requested_name
        && requested != manifest.name
    {
        bail!(
            "marketplace name mismatch: manifest declares '{}', requested '{requested}'",
            manifest.name
        );
    }
    let name = manifest.name.clone();
    // `parseMarketplaceInput.ts:126-135` records the kind of the INPUT path -- a
    // directory is `directory`, a .json file is `file` -- and the install
    // location is that same resolved input path, not the manifest inside it.
    //
    // Legacy resolves with `path.resolve` (`parseMarketplaceInput.ts:104-106`),
    // which only makes the path absolute and normalizes separators/`..`; it does
    // NOT resolve symlinks or Windows short names the way `fs.realpathSync`
    // (and Rust's `canonicalize`) would. The difference is observable because
    // `seedDirFor` compares install locations as plain strings against
    // `getPluginSeedDirs()` (`marketplaceManager.ts:496-503`), so a canonicalized
    // location can stop matching a seed dir that legacy does match. Resolve the
    // Node way and use `exists` as the existence check `fs.stat` provides.
    let resolved = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .context("could not read the current directory")?
            .join(path)
    };
    let canonical = PathBuf::from(crate::sandbox::host_normalize(
        &resolved.to_string_lossy(),
        cfg!(windows),
    ));
    if !canonical.exists() {
        bail!("marketplace disappeared: {}", path.display());
    }
    let source_kind = if canonical.is_dir() {
        "directory"
    } else {
        "file"
    };
    let mut known = read_known_marketplaces(config_root)?;
    known.insert(
        name.clone(),
        KnownMarketplace {
            name: name.clone(),
            source: serde_json::json!({
                "source": source_kind,
                "path": canonical.to_string_lossy(),
            }),
            install_location: canonical,
            // `addMarketplaceSource` records `lastUpdated: new Date()
            // .toISOString()` on every add (`marketplaceManager.ts:1914-1918`).
            last_updated: Some(now_iso8601()),
            // A user-added local marketplace starts on the default: legacy's
            // `isMarketplaceAutoUpdate` falls back to "official only", so
            // writing nothing is what keeps third-party marketplaces off.
            auto_update: None,
        },
    );
    write_known_marketplaces(config_root, &known)?;
    known
        .remove(&name)
        .context("marketplace entry disappeared after write")
}

/// Remove a marketplace from the configuration and perform legacy's full
/// `removeMarketplaceSource` cleanup (`marketplaceManager.ts:1937-2050`).
///
/// Steps, in legacy's order:
///
/// 1. The entry must exist, else `Marketplace '${name}' not found`
///    (`marketplaceManager.ts:1939-1941`).
/// 2. A seed-registered entry refuses removal with the re-registration
///    guidance (`marketplaceManager.ts:1943-1951`).
/// 3. Remove it from `known_marketplaces.json`.
/// 4. Only the marketplace's own cache goes —
///    `{marketplacesDir}/{name}` and `{marketplacesDir}/{name}.json`
///    (`marketplaceManager.ts:1961-1967`) — never the user's own directory at
///    `installLocation`.
/// 5. The **user-settings** leg of the settings cleanup: the marketplace key
///    leaves `extraKnownMarketplaces` and every `plugin@name` id leaves
///    `enabledPlugins` (`marketplaceManager.ts:1971-2028`). Legacy repeats
///    this for the project and local sources too; those legs need the caller's
///    working directory, which this entry point does not have (see the wiring
///    note on [`remove_marketplace_in`] and
///    [`cleanup_marketplace_project_settings`]).
/// 6. Every plugin installed from the marketplace leaves
///    `installed_plugins.json` ([`remove_all_plugins_for_marketplace`],
///    `installedPluginsManager.ts:746-780`); each orphaned version is stamped
///    `.orphaned_at` (`cacheUtils.ts:56-64`) and each removed id loses its
///    stored options ([`delete_plugin_options`],
///    `pluginOptionsStorage.ts:210-272`) and its `${CLAUDE_PLUGIN_DATA}`
///    directory (`pluginDirectories.ts:168-178`).
///
/// Steps 5-6 are best-effort cleanup: legacy logs a settings-write failure
/// and continues (`marketplaceManager.ts:2018-2028`), and
/// [`delete_plugin_options`] never throws, so a cleanup failure never turns
/// a completed removal into a reported error.
pub fn remove_marketplace(config_root: &Path, name: &str) -> Result<KnownMarketplace> {
    remove_marketplace_in(config_root, name, &PluginDirEnv::from_env())
}

/// [`remove_marketplace`] with the plugin-directory environment supplied, so
/// the seed-registry guard and the data-dir resolution are testable without
/// mutating the process environment (the `uninstall_plugin_scope_in`
/// convention in this module).
///
/// **Wiring note (project/local settings legs).** Legacy cleans
/// `extraKnownMarketplaces`/`enabledPlugins` in the user, project and local
/// settings sources alike (`marketplaceManager.ts:1973-2028`). This function
/// cleans only the user leg, because it receives `config_root` but no working
/// directory, and the project/local legs live at
/// `{cwd}/.claude/settings.json` and `{cwd}/.claude/settings.local.json`.
/// The two legs live in [`cleanup_marketplace_project_settings`], which a
/// caller holding a cwd must call itself — the CLI's
/// `remove_marketplace_text_in` in `commands.rs` (at the time of writing it
/// calls [`remove_marketplace`] around `commands.rs:2153-2169` without the
/// project/local legs) should, after a successful removal, call
/// `cleanup_marketplace_project_settings(&cwd, name)` with the session cwd
/// (`getOriginalCwd()` in legacy, `settings.ts:244-248`). Neither file may
/// fail the removal: both legs are best-effort, so the call site must ignore
/// any error there rather than propagating it.
pub fn remove_marketplace_in(
    config_root: &Path,
    name: &str,
    env: &PluginDirEnv,
) -> Result<KnownMarketplace> {
    let mut known = read_known_marketplaces(config_root)?;
    // `getSeedDir` guard (`marketplaceManager.ts:1943-1951`): a marketplace
    // registered from a read-only seed directory resurrects on next startup,
    // so removing it is a category error, checked before anything is written.
    let entry = known
        .get(name)
        .with_context(|| format!("Marketplace '{name}' not found"))?;
    if let Some(seed_dir) = seed_dir_for(env, &entry.install_location) {
        bail!(
            "Marketplace '{name}' is registered from the read-only seed directory \
             ({}) and will be re-registered on next startup. \
             To stop using its plugins: claude plugin disable <plugin>@{name}",
            seed_dir.display()
        );
    }
    let removed = known
        .remove(name)
        .with_context(|| format!("Marketplace '{name}' not found"))?;
    write_known_marketplaces(config_root, &known)?;
    let cache_dir = marketplace_cache_dir(config_root);
    remove_tree(&cache_dir.join(name))?;
    let json_cache = cache_dir.join(format!("{name}.json"));
    match fs::remove_file(&json_cache) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error)
                .with_context(|| format!("could not remove {}", json_cache.display()));
        }
    }
    // The extra cleanup. Nothing below may fail the removal: legacy has
    // already written the config away by this point and treats the rest as
    // best-effort cleanup.
    cleanup_marketplace_user_settings(config_root, name);
    let (orphaned_paths, removed_plugin_ids) =
        remove_all_plugins_for_marketplace(config_root, name).unwrap_or_default();
    for path in &orphaned_paths {
        // Best-effort, matching the uninstall path's note-carrying shape in
        // legacy (`cacheUtils.ts:59-63` swallows the write error into a log).
        let _ = mark_plugin_version_orphaned_now(path);
    }
    let plugins_dir = env.plugins_directory(config_root);
    for plugin_id in &removed_plugin_ids {
        delete_plugin_options(config_root, plugin_id);
        // `deletePluginDataDir` (`pluginDirectories.ts:168-178`): the failure
        // note is returned for display, and removal continues.
        let _ = delete_plugin_data_dir(&plugins_dir, plugin_id);
    }
    Ok(removed)
}

/// `seedDirFor` (`marketplaceManager.ts:496-503`): the seed directory an
/// install location sits in, if any. Legacy compares install locations as
/// strings against `getPluginSeedDirs()` — equality or a `sep`-bounded
/// prefix — without canonicalization, so this does the same on the lossy
/// spelling rather than chasing symlinks it never chased.
fn seed_dir_for(env: &PluginDirEnv, install_location: &Path) -> Option<PathBuf> {
    let location = install_location.to_string_lossy();
    let separator = std::path::MAIN_SEPARATOR.to_string();
    env.seed_dirs().into_iter().find(|seed| {
        let seed = seed.to_string_lossy();
        location == seed || location.starts_with(&format!("{seed}{separator}"))
    })
}

/// Remove every `installed_plugins.json` entry whose id ends in
/// `@{marketplace_name}` (`installedPluginsManager.ts:746-780`).
///
/// Returns the orphaned install paths (unioned across entries, like the
/// legacy `Set`) and the removed ids, both in sorted order. The state file is
/// saved once, and only when something was removed. Unlike
/// [`load_installed_plugins`]'s `parse_plugin_identifier` validation, legacy
/// matches by suffix only, so an id the parser would reject is still removed
/// when it ends in the suffix; the suffix check below does exactly that.
pub fn remove_all_plugins_for_marketplace(
    config_root: &Path,
    marketplace_name: &str,
) -> Result<(Vec<PathBuf>, Vec<String>)> {
    let suffix = format!("@{marketplace_name}");
    let mut installed = load_installed_plugins(config_root)?;
    let mut orphaned: BTreeSet<PathBuf> = BTreeSet::new();
    let mut removed_ids: Vec<String> = Vec::new();
    for id in installed.plugins.keys().cloned().collect::<Vec<_>>() {
        if !id.ends_with(&suffix) {
            continue;
        }
        if let Some(entries) = installed.plugins.remove(&id) {
            for entry in &entries {
                orphaned.insert(entry.install_path.clone());
            }
            removed_ids.push(id);
        }
    }
    if !removed_ids.is_empty() {
        removed_ids.sort();
        save_installed_plugins(config_root, &installed)?;
    }
    Ok((orphaned.into_iter().collect(), removed_ids))
}

/// Delete all stored option values for one plugin (`pluginOptionsStorage.ts:210-272`).
///
/// The non-sensitive half leaves `pluginConfigs[plugin_id]` in the user
/// settings (`{config_root}/settings.json` — the same document
/// [`plugin_user_config`] reads); the sensitive half leaves
/// `pluginSecrets[plugin_id]` and every `pluginSecrets[plugin_id/...]` entry
/// (per-server composite keys from the MCPB user-config split) in the secure
/// storage document. The secure document is the Rust CLI's own
/// [`crate::mcp::MCP_OAUTH_STORE_FILENAME`] file (the MCP OAuth side of that
/// document already has the same `config_root`; legacy keeps both subtrees in
/// one `.credentials.json`, `plainTextStorage.ts:13-17`).
///
/// Best-effort by contract: legacy logs and never throws ("current
/// uninstall succeeded; don't surface a confusing failure"), so a missing or
/// unparseable file means "nothing stored" rather than an error, exactly as
/// `storage.read()` returning `null` does.
pub fn delete_plugin_options(config_root: &Path, plugin_id: &str) {
    delete_settings_plugin_options(config_root, plugin_id);
    delete_secure_plugin_secrets(config_root, plugin_id);
}

/// The settings half of [`delete_plugin_options`]: drop
/// `pluginConfigs[plugin_id]` from `{config_root}/settings.json`.
///
/// Legacy writes this as an `undefined` merge (`pluginOptionsStorage.ts:229-245`);
/// a direct key removal is the same net effect for a document this CLI
/// rewrites whole. A sibling staying behind keeps the parent object, even
/// when it becomes empty, matching the merge's shape.
fn delete_settings_plugin_options(config_root: &Path, plugin_id: &str) {
    let path = config_root.join("settings.json");
    let Ok(Some(bytes)) = read_plugin_config_bytes(&path) else {
        return;
    };
    let Ok(mut document) = serde_json::from_slice::<Value>(&bytes) else {
        return;
    };
    let Some(object) = document.as_object_mut() else {
        return;
    };
    let Some(configs) = object.get_mut("pluginConfigs") else {
        return;
    };
    let Some(configs) = configs.as_object_mut() else {
        return;
    };
    if configs.remove(plugin_id).is_none() {
        return;
    }
    // Nothing stored means nothing written: a file that never had the id
    // keeps its exact bytes rather than being reformatted by the cleanup.
    let Ok(text) = serde_json::to_string_pretty(&document) else {
        return;
    };
    if text.len() as u64 > MAX_PLUGIN_CONFIG_BYTES {
        return;
    }
    let _ = write_atomic(&path, &text);
}

/// The secure-storage half of [`delete_plugin_options`]: drop
/// `pluginSecrets[plugin_id]` and `pluginSecrets[plugin_id/...]` from the
/// Rust secure document (`pluginOptionsStorage.ts:247-271`).
///
/// `/` is a safe composite prefix because plugin ids are `name@marketplace`
/// and never contain `/`, so `starts_with(plugin_id + "/")` cannot pick up a
/// different plugin's secrets — the comment legacy puts on its own filter.
fn delete_secure_plugin_secrets(config_root: &Path, plugin_id: &str) {
    let path = crate::mcp::McpOAuthStore::path_in(config_root);
    let Ok(Some(bytes)) = read_plugin_config_bytes(&path) else {
        return;
    };
    let Ok(mut document) = serde_json::from_slice::<Value>(&bytes) else {
        return;
    };
    let Some(object) = document.as_object_mut() else {
        return;
    };
    let Some(secrets) = object.get_mut("pluginSecrets") else {
        return;
    };
    let Some(secrets) = secrets.as_object_mut() else {
        return;
    };
    let prefix = format!("{plugin_id}/");
    let removed = secrets.remove(plugin_id).is_some();
    let composite: Vec<String> = secrets
        .keys()
        .filter(|key| key.starts_with(&prefix))
        .cloned()
        .collect();
    let composite_count = composite.len();
    for key in composite {
        secrets.remove(&key);
    }
    if !removed && composite_count == 0 {
        return;
    }
    if secrets.is_empty() {
        // Legacy stores `undefined` (the key disappears) when nothing
        // survives (`pluginOptionsStorage.ts:259-264`).
        object.remove("pluginSecrets");
    }
    // The secure document's POSIX `chmod 0600` (`plainTextStorage.ts:44-69`,
    // mirrored by `McpOAuthStore::save`) has no Windows equivalent — the single
    // flag `Permissions` carries there is read-only, not access control — so the
    // unix arm was deleted with the non-Windows targets (round 120).
    let _ = write_atomic(&path, &serde_json::to_string(&document).unwrap_or_default());
}

/// The user-settings leg of `removeMarketplaceSource`'s settings cleanup
/// (`marketplaceManager.ts:1971-2028`): drop `extraKnownMarketplaces[name]`
/// from `{config_root}/settings.json` and every `enabledPlugins` key ending
/// in `@{name}` from `{config_root}/config.json` (where this CLI keeps the
/// map — [`enabled_plugin_ids`]).
///
/// Best-effort for all cases, the same discipline as
/// [`delete_plugin_options`]: a missing or unparseable file is simply not
/// cleaned. The project/local legs are owed at the call site; see
/// [`remove_marketplace_in`].
fn cleanup_marketplace_user_settings(config_root: &Path, name: &str) {
    remove_key_from_settings_object(
        &config_root.join("settings.json"),
        "extraKnownMarketplaces",
        name,
        None,
    );
    let suffix = format!("@{name}");
    remove_key_from_settings_object(
        &config_root.join("config.json"),
        "enabledPlugins",
        "",
        Some(&suffix),
    );
}

/// The project/local legs of `removeMarketplaceSource`'s settings cleanup
/// (`marketplaceManager.ts:1971-2028`): the same two removals the user leg
/// does, applied to `{cwd}/.claude/settings.json` (project) and
/// `{cwd}/.claude/settings.local.json` (local), in that order — the file
/// pair `getSettingsForSource('projectSettings' | 'localSettings')` reads
/// (`settings.ts:283-307`). Legacy iterates all three sources and only
/// writes a file whose `extraKnownMarketplaces`/`enabledPlugins` actually
/// changed (`marketplaceManager.ts:1983-2028`), logging a settings-write
/// failure and continuing; this function keeps that discipline by never
/// failing at all.
///
/// Best-effort for all cases, the same as [`remove_marketplace_in`]'s other
/// legs: a missing, unparseable, or unwritable file is not cleaned and is
/// not an error. Both stems live in the same document in these two files
/// (unlike the user leg, where this CLI keeps `enabledPlugins` in
/// `config.json`); sibling keys and the file's other content survive
/// verbatim.
///
/// Public because the caller that owns the working directory is the only
/// one that can supply it: `commands.rs`'s `remove_marketplace_text_in`
/// resolves the cwd (`getOriginalCwd()` in legacy) and must call this
/// after [`remove_marketplace`] succeeds, ignoring any error there. The
/// project root must be a plain directory path — never a file — for either
/// leg to find a document.
pub fn cleanup_marketplace_project_settings(project_root: &Path, name: &str) {
    let settings_dir = project_root.join(".claude");
    for file_name in ["settings.json", "settings.local.json"] {
        let path = settings_dir.join(file_name);
        remove_key_from_settings_object(&path, "extraKnownMarketplaces", name, None);
        let suffix = format!("@{name}");
        remove_key_from_settings_object(&path, "enabledPlugins", "", Some(&suffix));
    }
}

/// Remove one key set from a JSON document at `path`: either one key
/// (`remove` set) or every key with a suffix (`suffix` set). The parent
/// object is kept even when emptied, matching legacy's `undefined` merge.
/// A missing or unparseable file, or a document without the stem, is left
/// byte-for-byte untouched.
fn remove_key_from_settings_object(path: &Path, stem: &str, key: &str, suffix: Option<&str>) {
    let Ok(Some(bytes)) = read_plugin_config_bytes(path) else {
        return;
    };
    let Ok(mut document) = serde_json::from_slice::<Value>(&bytes) else {
        return;
    };
    let Some(object) = document.as_object_mut() else {
        return;
    };
    let Some(parent) = object.get_mut(stem) else {
        return;
    };
    let Some(parent) = parent.as_object_mut() else {
        return;
    };
    let before = parent.len();
    if let Some(suffix) = suffix {
        parent.retain(|candidate, _| !candidate.ends_with(suffix));
    } else {
        parent.remove(key);
    }
    if parent.len() == before {
        return;
    }
    let Ok(text) = serde_json::to_string_pretty(&document) else {
        return;
    };
    let _ = write_atomic(path, &text);
}

// ---------------------------------------------------------------------------
// available plugins
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AvailablePlugin {
    pub id: String,
    pub name: String,
    pub marketplace: String,
    pub version: Option<String>,
    pub description: Option<String>,
    pub category: Option<String>,
    pub tags: Vec<String>,
    pub installed: bool,
    pub enabled: bool,
    pub manifest_path: PathBuf,
}

/// List every plugin declared by every known marketplace, annotated with
/// install and enable state.
pub fn available_plugins(config_root: &Path) -> Result<Vec<AvailablePlugin>> {
    let installed = load_installed_plugins(config_root)?;
    let enabled = enabled_plugin_ids(config_root)?;
    let mut available = Vec::new();
    for (name, marketplace) in read_known_marketplaces(config_root)? {
        let manifest = match load_marketplace_manifest(&marketplace.install_location) {
            Ok(manifest) => manifest,
            Err(_) => continue,
        };
        for plugin in &manifest.plugins {
            let id = format!("{}@{name}", plugin.name);
            available.push(AvailablePlugin {
                id: id.clone(),
                name: plugin.name.clone(),
                marketplace: name.clone(),
                version: plugin.version.clone(),
                description: plugin.description.clone(),
                category: plugin.category.clone(),
                tags: plugin.tags.clone(),
                installed: installed.is_installed(&id),
                enabled: enabled.contains(&id),
                manifest_path: manifest.manifest_path.clone(),
            });
        }
    }
    available.sort_by(|left, right| left.id.cmp(&right.id));
    Ok(available)
}

// ---------------------------------------------------------------------------
// installation state (`installed_plugins.json`, schema V2)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginScope {
    Managed,
    User,
    Project,
    Local,
}

impl PluginScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Managed => "managed",
            Self::User => "user",
            Self::Project => "project",
            Self::Local => "local",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "managed" => Ok(Self::Managed),
            "user" => Ok(Self::User),
            "project" => Ok(Self::Project),
            "local" => Ok(Self::Local),
            other => bail!("unsupported plugin scope: {other}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginInstallationEntry {
    pub scope: PluginScope,
    #[serde(rename = "projectPath", skip_serializing_if = "Option::is_none")]
    pub project_path: Option<PathBuf>,
    #[serde(rename = "installPath")]
    pub install_path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(rename = "installedAt", skip_serializing_if = "Option::is_none")]
    pub installed_at: Option<String>,
    #[serde(rename = "lastUpdated", skip_serializing_if = "Option::is_none")]
    pub last_updated: Option<String>,
    #[serde(rename = "gitCommitSha", skip_serializing_if = "Option::is_none")]
    pub git_commit_sha: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct InstalledPlugins {
    /// Plugin id (`name@marketplace`) to its per-scope installations.
    pub plugins: BTreeMap<String, Vec<PluginInstallationEntry>>,
}

impl InstalledPlugins {
    pub fn is_installed(&self, id: &str) -> bool {
        self.plugins
            .get(id)
            .is_some_and(|entries| !entries.is_empty())
    }

    /// The installation matching a scope, if any.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn installation(&self, id: &str, scope: PluginScope) -> Option<&PluginInstallationEntry> {
        self.plugins
            .get(id)?
            .iter()
            .find(|entry| entry.scope == scope)
    }

    /// The installation matching both scope and project path, which is the
    /// identity legacy uses (`inst.scope === scope && inst.projectPath ===
    /// projectPath`, `pluginOperations.ts:459-462`, `:871-874`). User-scope
    /// entries carry no project path, so a caller passing `None` matches them.
    pub fn installation_at(
        &self,
        id: &str,
        scope: PluginScope,
        project_path: Option<&Path>,
    ) -> Option<&PluginInstallationEntry> {
        self.plugins
            .get(id)?
            .iter()
            .find(|entry| entry.scope == scope && entry.project_path.as_deref() == project_path)
    }

    /// The scope legacy reports for an id when the caller did not name one:
    /// `getPluginInstallationFromV2` (`pluginOperations.ts:258-298`) checks
    /// `local` then `project` **at the current working directory**, then
    /// `user`, and only then the first recorded entry.
    ///
    /// The pre-fix shape (`entries.first()`) answers `user` for a
    /// `[user, project]` list, so `plugin uninstall … --scope local` named the
    /// wrong scope and never reached the project-scope branch that points at
    /// `.codeness/settings.json` (`pluginOperations.ts:483-497`).
    pub fn reported_scope(&self, id: &str, cwd: &Path) -> Option<PluginScope> {
        let entries = self.plugins.get(id)?;
        let at_cwd = |scope: PluginScope| {
            entries
                .iter()
                .find(|entry| entry.scope == scope && entry.project_path.as_deref() == Some(cwd))
        };
        at_cwd(PluginScope::Local)
            .or_else(|| at_cwd(PluginScope::Project))
            .or_else(|| {
                entries
                    .iter()
                    .find(|entry| entry.scope == PluginScope::User)
            })
            .or_else(|| entries.first())
            .map(|entry| entry.scope)
    }

    /// Add or replace the installation for a plugin id at one scope.
    pub fn add(&mut self, id: &str, entry: PluginInstallationEntry) {
        let entries = self.plugins.entry(id.to_owned()).or_default();
        match entries
            .iter_mut()
            .find(|existing| existing.scope == entry.scope)
        {
            Some(existing) => *existing = entry,
            None => entries.push(entry),
        }
    }

    /// Add or replace one installation keyed by scope **and** project path.
    ///
    /// [`Self::add`] keys on scope only, which is the shape the old user-only
    /// CLI needed. Legacy keeps a list per plugin and matches the pair, so the
    /// same id can legitimately be installed at `project` scope in two
    /// different working directories (`installedPluginsManager.ts:537-573`).
    pub fn add_at(&mut self, id: &str, entry: PluginInstallationEntry) {
        let entries = self.plugins.entry(id.to_owned()).or_default();
        match entries.iter_mut().find(|existing| {
            existing.scope == entry.scope
                && existing.project_path.as_deref() == entry.project_path.as_deref()
        }) {
            Some(existing) => *existing = entry,
            None => entries.push(entry),
        }
    }

    /// Remove the installation matching a scope and project path, returning it.
    pub fn remove_at(
        &mut self,
        id: &str,
        scope: PluginScope,
        project_path: Option<&Path>,
    ) -> Option<PluginInstallationEntry> {
        let entries = self.plugins.get_mut(id)?;
        let index = entries.iter().position(|entry| {
            entry.scope == scope && entry.project_path.as_deref() == project_path
        })?;
        let removed = entries.remove(index);
        if entries.is_empty() {
            self.plugins.remove(id);
        }
        Some(removed)
    }

    /// Remove every installation of a plugin id, returning how many were
    /// removed.
    pub fn remove(&mut self, id: &str) -> usize {
        self.plugins.remove(id).map_or(0, |entries| entries.len())
    }

    pub fn installed_ids(&self) -> Vec<String> {
        self.plugins.keys().cloned().collect()
    }
}

pub fn installed_plugins_path(config_root: &Path) -> PathBuf {
    plugins_directory(config_root).join("installed_plugins.json")
}

/// Every plugin id the state file records.
pub fn installed_plugin_ids(config_root: &Path) -> Vec<String> {
    load_installed_plugins(config_root)
        .map(|installed| installed.installed_ids())
        .unwrap_or_default()
}

/// The path `installed_plugins.json` records for an id, whether or not it is on
/// disk. Legacy distinguishes the two cases (`plugin-cache-miss` is reported
/// with the recorded path, `pluginLoader.ts:2130-2138`), so callers that must
/// check containment before touching the filesystem need the raw value.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn recorded_content_path(config_root: &Path, plugin_id: &str) -> Option<PathBuf> {
    resolve_installed_content_path(&load_installed_plugins(config_root).ok()?, plugin_id)
}

/// The plugins directory plugin **content** lives under, resolved through the
/// legacy `getPluginsDirectory` precedence (`pluginDirectories.ts:53-63`).
///
/// Content deliberately follows the *resolved* root — the same root the orphan
/// sweep walks (`cleanup_orphaned_plugin_versions` calls
/// `env.try_plugins_directory`) and the same root `active_plugin_dirs` already
/// used for its install lookups — because a version cache the sweep cannot see
/// is a cache that is never reaped. The two **state files**
/// (`installed_plugins.json`, `known_marketplaces.json`) stay under the
/// unresolved [`plugins_directory`]; moving them is a separate decision (see
/// the note on [`plugins_directory`]) and is *not* a content-layout question.
pub fn plugin_content_root(config_root: &Path) -> PathBuf {
    plugins_directory_from_env(config_root)
}

/// `getVersionedCachePath` (`pluginLoader.ts:172-177`) on the live environment.
/// This is **the** location of a plugin's downloaded content:
/// `{pluginsDir}/cache/{sanitizedMarketplace}/{sanitizedPlugin}/{sanitizedVersion}`.
pub fn plugin_content_dir(config_root: &Path, plugin_id: &str, version: &str) -> PathBuf {
    get_versioned_cache_path(&plugin_content_root(config_root), plugin_id, version)
}

/// The parent of the version component — `{pluginsDir}/cache/{m}/{p}` — which
/// is how [`get_versioned_cache_path`] itself is spelled by
/// `probeSeedCacheAnyVersion` (`pluginLoader.ts:226`, `dirname(...)`).
pub fn plugin_content_family_dir(config_root: &Path, plugin_id: &str) -> PathBuf {
    get_versioned_cache_path(&plugin_content_root(config_root), plugin_id, "_")
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| plugin_content_root(config_root))
}

/// Directory a plugin id installs into: the version-scoped cache
/// (`getVersionedCachePath`, `pluginLoader.ts:139-166`).
///
/// The validating face of [`plugin_content_dir`]: the install surface rejects a
/// malformed id instead of letting it land in the `unknown` bucket, which is
/// where the lenient sanitizer inside [`get_versioned_cache_path_in`] would put
/// it. Called by [`move_staged_plugin_to_versioned_cache`], the single mutator
/// of version-cache content.
///
/// The version is a parameter because it is only known after the tree has been
/// read — legacy runs `calculatePluginVersion` *after* `cachePlugin` and then
/// renames into this path ([`stage_plugin_content_dir`] +
/// [`move_staged_plugin_to_versioned_cache`]).
pub fn plugin_install_dir(config_root: &Path, plugin_id: &str, version: &str) -> Result<PathBuf> {
    parse_plugin_identifier(plugin_id)?;
    Ok(plugin_content_dir(config_root, plugin_id, version))
}

/// Pre-refactor Rust content root (`{pluginsDir}/installed/{name}@{marketplace}`,
/// one flat directory per id, no version dimension).
///
/// Only two things read it now: [`migrate_legacy_install_layout`], which moves
/// its contents into the version cache, and [`plugin_candidates`], which still
/// lists such a tree so `plugin list` cannot go blank on a tree that failed to
/// migrate. **Nothing writes here any more** — an install that wrote to the
/// flat root would put content outside the orphan sweep's walk and inside no
/// versioned path.
pub fn legacy_install_root(config_root: &Path) -> PathBuf {
    plugin_content_root(config_root).join(LEGACY_INSTALL_SUBDIR)
}

/// Directory name of the pre-refactor flat content root.
pub const LEGACY_INSTALL_SUBDIR: &str = "installed";

/// `version = 'unknown'` (`installedPluginsManager.ts:1190`,
/// `registerPluginInstallation`'s `info.version || 'unknown'`, and
/// `calculatePluginVersion`'s last resort at `pluginVersioning.ts:105`): the
/// version segment used when nothing on disk or in the marketplace entry names
/// one.
pub const UNKNOWN_PLUGIN_VERSION: &str = "unknown";

/// Create an empty staging directory for a plugin tree that is being
/// materialized, under the cache root.
///
/// Legacy stages the same way: `cachePlugin` writes to a temporary directory
/// **inside `cache/`** (`pluginLoader.ts:917-922`, name from
/// `generateTemporaryCacheNameForPlugin` at `:905`) and
/// `cacheAndRegisterPlugin` only then renames it into
/// `cache/{m}/{p}/{v}` (`pluginInstallationHelpers.ts:142-202`), because the
/// version — and therefore the destination name — is not known until the
/// manifest has been read.
///
/// The name starts with a dot so it can never collide with a real versioned
/// path: the marketplace and plugin cache components are sanitized with
/// `[^a-zA-Z0-9\-_]` → `-` (`pluginLoader.ts:145-152`), so no id can produce a
/// component beginning with `.`.
///
/// Known and shared with legacy: a *concurrent* orphan sweep walks
/// `cache/*` as marketplaces and calls `removeIfEmpty` on each, and
/// `read_subdirs` counts directories only, so a staging tree that has files but
/// no subdirectories yet is exactly what that pass deletes
/// (`cacheUtils.ts:108-111,179-196`). Legacy's `temp_*` staging directories
/// have the same exposure; the sweep is a detached startup task and an install
/// is a separate invocation, so the window is a race in both implementations
/// rather than a difference between them.
pub fn stage_plugin_content_dir(config_root: &Path, suffix: &str) -> Result<PathBuf> {
    let cache = plugin_content_root(config_root).join(PLUGIN_CACHE_SUBDIR);
    fs::create_dir_all(&cache).with_context(|| format!("could not create {}", cache.display()))?;
    let sanitized = sanitize_cache_component(suffix, false);
    tempfile::Builder::new()
        .prefix(&format!(".stage-{sanitized}-"))
        .tempdir_in(&cache)
        .map(tempfile::TempDir::keep)
        .with_context(|| {
            format!(
                "could not create a staging directory under {}",
                cache.display()
            )
        })
}

/// Rename a fully materialized tree from `staged` into its versioned cache path,
/// replacing whatever is already at that version.
///
/// Mirrors `pluginInstallationHelpers.ts:165-202`: `mkdir` the parent,
/// `rm -rf` the destination, then `rename`. Because two installations (or two
/// scopes) may legitimately point at the same version directory, an existing
/// destination is replaced wholesale rather than merged.
///
/// The id is validated here rather than trusted from the caller. Legacy guards
/// the same step with `validatePathWithinBase`
/// (`pluginInstallationHelpers.ts:87-107`) instead of relying on every caller to
/// have parsed the id, and for good reason: an unvalidated id does not fail, it
/// silently lands in the `unknown` marketplace bucket
/// (`get_versioned_cache_path_in`'s `marketplace || 'unknown'`), which is a
/// plugin that installs, loads, and then cannot be found by id again.
///
/// Returns the final path. `staged` must not be inside the destination — the
/// staging names produced by [`stage_plugin_content_dir`] cannot be, since a
/// sanitized cache component never starts with `.`.
pub fn move_staged_plugin_to_versioned_cache(
    config_root: &Path,
    plugin_id: &str,
    version: &str,
    staged: &Path,
) -> Result<PathBuf> {
    let published = publish_staged_plugin_cache(config_root, plugin_id, version, staged)?;
    let destination = published.destination.clone();
    // Cleanup of the superseded tree is best-effort and never changes the
    // result of a publish that already succeeded.
    let _ = published.commit();
    Ok(destination)
}

/// A staged tree published into the version cache, with the previous tree kept
/// beside it until the caller has durably recorded the new installation.
pub(crate) struct PublishedPluginCache {
    pub destination: PathBuf,
    previous: Option<PathBuf>,
}

impl PublishedPluginCache {
    /// Remove the superseded tree after the installation record has been saved.
    pub(crate) fn commit(mut self) -> Result<()> {
        if let Some(previous) = self.previous.take() {
            remove_tree(&previous)?;
        }
        Ok(())
    }

    /// Undo publication while retaining the previous tree. Used when recording
    /// the installation fails after the content has already been swapped in.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub(crate) fn rollback(mut self) -> Result<()> {
        remove_tree(&self.destination)?;
        if let Some(previous) = self.previous.take() {
            fs::rename(&previous, &self.destination).with_context(|| {
                format!(
                    "could not restore previous plugin version {}",
                    previous.display()
                )
            })?;
        }
        Ok(())
    }
}

/// Publish a staged tree without deleting the tree it replaces. The caller
/// commits (deletes the backup) only after the state file is written, so a
/// failed install or state write cannot erase the previously working version.
pub(crate) fn publish_staged_plugin_cache(
    config_root: &Path,
    plugin_id: &str,
    version: &str,
    staged: &Path,
) -> Result<PublishedPluginCache> {
    let destination = plugin_install_dir(config_root, plugin_id, version)?;
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", parent.display()))?;
    }
    let previous = match fs::symlink_metadata(&destination) {
        Ok(_) => {
            let backup = destination.with_file_name(format!(
                ".replaced-{}-{}-{}",
                std::process::id(),
                now_millis(),
                destination
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("version")
            ));
            fs::rename(&destination, &backup).with_context(|| {
                format!(
                    "could not move existing cached version {} out of the way",
                    destination.display()
                )
            })?;
            Some(backup)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(error).with_context(|| {
                format!("could not inspect cached version {}", destination.display())
            });
        }
    };

    let published = match fs::rename(staged, &destination) {
        Ok(()) => Ok(()),
        Err(_) => {
            // A cross-device rename (a seed/override dir on another volume)
            // falls back to a copy, then drops the staging tree. Clean up a
            // partial copy before restoring the previous tree.
            copy_plugin_tree(staged, &destination).and_then(|()| remove_tree(staged))
        }
    };
    match published {
        Ok(()) => Ok(PublishedPluginCache {
            destination,
            previous,
        }),
        Err(error) => {
            let _ = remove_tree(&destination);
            if let Some(previous) = &previous {
                let _ = fs::rename(previous, &destination);
            }
            Err(error).with_context(|| {
                format!(
                    "could not publish {} to {}",
                    staged.display(),
                    destination.display()
                )
            })
        }
    }
}

/// Record (or replace) one installation in `installed_plugins.json`.
///
/// `installed_plugins.json` is legacy's **state file**, not a content directory
/// (`installedPluginsManager.ts`, `cacheUtils.ts:133-147` reads its
/// `installPath` values to decide what the sweep must not delete), so every
/// writer of version-cache content has to go through here or the sweep will
/// reap a live plugin.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn record_installation(
    config_root: &Path,
    plugin_id: &str,
    entry: PluginInstallationEntry,
) -> Result<()> {
    parse_plugin_identifier(plugin_id)?;
    let mut installed = load_installed_plugins(config_root)?;
    installed.add(plugin_id, entry);
    save_installed_plugins(config_root, &installed)
}

/// Record the user-scope installation of content that is already on disk.
///
/// The one thing every writer of version-cache content must do next, because
/// `installed_plugins.json` is what keeps the orphan sweep off a live plugin
/// (`cacheUtils.ts:133-147`) and what the loader reads back
/// (`pluginLoader.ts:2051-2059`). Timestamps are the legacy ISO-8601 strings
/// (`getCurrentTimestamp`, `pluginInstallationHelpers.ts:73-75`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn record_user_installation(
    config_root: &Path,
    plugin_id: &str,
    install_path: &Path,
    version: &str,
) -> Result<()> {
    record_user_installation_with_sha(config_root, plugin_id, install_path, version, None)
}

/// [`record_user_installation`] plus the `gitCommitSha` field.
///
/// Legacy records the SHA of a fetched git source
/// (`cacheAndRegisterPlugin` → `installedPluginsManager.ts`'s
/// `registerPluginInstallation`, fed by `getGitCommitSha`/the cached
/// `gitCommitSha`). The fetcher captures it before the scratch clone is
/// removed, so the install path can record it here.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn record_user_installation_with_sha(
    config_root: &Path,
    plugin_id: &str,
    install_path: &Path,
    version: &str,
    git_commit_sha: Option<&str>,
) -> Result<()> {
    record_scoped_installation_with_sha(
        config_root,
        plugin_id,
        PluginScope::User,
        None,
        install_path,
        version,
        git_commit_sha,
    )
}

/// Record one installation at an explicit scope (and project path, for
/// `project`/`local`), replacing the entry with the same pair.
///
/// This is `registerPluginInstallation`'s scope+projectPath identity
/// (`installedPluginsManager.ts:400-430`): the user-scope writer above is the
/// `projectPath === undefined` case of this function.
pub fn record_scoped_installation_with_sha(
    config_root: &Path,
    plugin_id: &str,
    scope: PluginScope,
    project_path: Option<&Path>,
    install_path: &Path,
    version: &str,
    git_commit_sha: Option<&str>,
) -> Result<()> {
    parse_plugin_identifier(plugin_id)?;
    let stamp = now_iso8601();
    let mut installed = load_installed_plugins(config_root)?;
    installed.add_at(
        plugin_id,
        PluginInstallationEntry {
            scope,
            project_path: project_path.map(Path::to_path_buf),
            install_path: install_path.to_path_buf(),
            version: Some(version.to_owned()),
            installed_at: Some(stamp.clone()),
            last_updated: Some(stamp),
            git_commit_sha: git_commit_sha.map(str::to_owned),
        },
    );
    save_installed_plugins(config_root, &installed)
}

/// Repoint one installation at a new version, leaving every other scope's
/// record untouched.
///
/// `updateInstallationPathOnDisk` (`installedPluginsManager.ts:537-573`)
/// updates `installPath`, `version` and `lastUpdated`, and only touches
/// `gitCommitSha` when the caller supplied one. Returns `false` when no record
/// matches the scope/project pair, which legacy logs and ignores rather than
/// failing the update.
pub fn update_installation_path(
    config_root: &Path,
    plugin_id: &str,
    scope: PluginScope,
    project_path: Option<&Path>,
    new_path: &Path,
    new_version: &str,
    git_commit_sha: Option<&str>,
) -> Result<bool> {
    parse_plugin_identifier(plugin_id)?;
    let mut installed = load_installed_plugins(config_root)?;
    let Some(entry) = installed.plugins.get_mut(plugin_id).and_then(|entries| {
        entries
            .iter_mut()
            .find(|entry| entry.scope == scope && entry.project_path.as_deref() == project_path)
    }) else {
        return Ok(false);
    };
    entry.install_path = new_path.to_path_buf();
    entry.version = Some(new_version.to_owned());
    entry.last_updated = Some(now_iso8601());
    if let Some(sha) = git_commit_sha {
        entry.git_commit_sha = Some(sha.to_owned());
    }
    save_installed_plugins(config_root, &installed)?;
    Ok(true)
}

/// Drop every installation record for a plugin id, persisting the state file.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn forget_installation(config_root: &Path, plugin_id: &str) -> Result<usize> {
    parse_plugin_identifier(plugin_id)?;
    let mut installed = load_installed_plugins(config_root)?;
    let removed = installed.remove(plugin_id);
    if removed == 0 {
        return Ok(0);
    }
    save_installed_plugins(config_root, &installed)?;
    Ok(removed)
}

/// Where an installed plugin's content actually lives, per the state file.
///
/// Legacy's cache-only loader reads exactly this field and emits
/// `plugin-cache-miss` when it is absent or gone
/// (`pluginLoader.ts:2098-2140`); it never guesses a directory from the id.
pub fn resolve_installed_content_path(
    installed: &InstalledPlugins,
    plugin_id: &str,
) -> Option<PathBuf> {
    installed
        .plugins
        .get(plugin_id)
        .and_then(|entries| entries.first())
        .map(|entry| entry.install_path.clone())
}

/// The one directory a plugin id's content can be found in, for callers that
/// have only the id (`plugin enable`, `plugin uninstall`, `plugin list
/// --available`).
///
/// **The installation record is the only authority**, and a record whose
/// directory is gone is treated as not installed. Both halves are legacy's:
/// `uninstallPlugin` answers "not installed in {scope}" from
/// `installed_plugins.json` alone (`pluginOperations.ts:480-501`) and
/// `loadPluginFromMarketplaceEntryCacheOnly` reports `plugin-cache-miss` for a
/// recorded path that no longer exists (`pluginLoader.ts:2130-2138`). Nothing
/// probes the cache tree for "a directory that looks installed":
/// `resolvePluginPath`'s versionless fallback (`pluginLoader.ts:266-287`) goes
/// to the *legacy non-versioned* `cache/{plugin}` path, and the any-version
/// probe (`probeSeedCacheAnyVersion`, `:220-238`) is a **seed**-directory
/// mechanism for BYOC boots where the version is only knowable after cloning —
/// neither one licenses guessing an installed plugin from the primary cache.
/// Content with no record is therefore invisible here and is reaped by the
/// orphan sweep, which is exactly legacy's outcome.
pub fn installed_content_dir(config_root: &Path, plugin_id: &str) -> Option<PathBuf> {
    if parse_plugin_identifier(plugin_id).is_err() {
        return None;
    }
    migrate_legacy_install_layout(config_root);
    let installed = load_installed_plugins(config_root).ok()?;
    resolve_installed_content_path(&installed, plugin_id).filter(|path| path.is_dir())
}

/// What [`migrate_legacy_install_layout`] moved, so a caller can report it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LayoutMigration {
    /// `(plugin id, new content path)` for every installation re-pointed.
    pub relocated: Vec<(String, PathBuf)>,
    /// Flat directories with no installation record at all. Legacy's
    /// [`cleanupLegacyCache`] precedent deletes these; this CLI parks them in
    /// the versioned cache as `unknown` so the 7-day sweep reaps them instead
    /// (see [`migrate_legacy_install_layout`]).
    pub unreferenced: Vec<(String, PathBuf)>,
    /// Lines legacy would have logged for a move that failed.
    pub notes: Vec<String>,
}

/// Move the pre-refactor flat content tree
/// (`{pluginsDir}/installed/{name}@{marketplace}`) into the legacy versioned
/// cache (`{pluginsDir}/cache/{m}/{p}/{v}`) and rewrite `installPath`
/// accordingly.
///
/// **Policy: relocate the content, never delete it, and never re-download it.**
/// The reason is legacy's own two precedents, applied to the one case where
/// they differ:
///
/// * After a *version upgrade* legacy keeps the superseded version directory,
///   stamps it `.orphaned_at` (`marketplaceManager.ts:2040-2041`,
///   `installedPluginsManager.ts:760-770`) and lets the 7-day sweep reap it
///   (`cacheUtils.ts:74-116`). Nothing is ever deleted out from under the user.
/// * The one time legacy actually changed layouts — V1 `installed_plugins.json`
///   to V2 — it recomputed each `installPath` with `getVersionedCachePath`
///   *instead of* honoring the old one, and then deleted legacy cache
///   directories that no installation referenced (`migrateV1ToV2` and
///   `cleanupLegacyCache`, `installedPluginsManager.ts:192-305`). It could
///   afford to destroy them because its content is always re-fetchable from a
///   marketplace.
///
/// This CLI's flat tree is a copy of a *local* marketplace directory that may
/// have moved or gone away, so "invalidate and reinstall" can fail in a way
/// legacy's cannot, and silently breaking a working plugin on upgrade is worse
/// than parking a stale copy. Hence: a directory that some record still
/// references is **moved** to the version its record names (or `unknown` when
/// the record has none — the same value `registerPluginInstallation` falls back
/// to, `pluginInstallationHelpers.ts:248`); a directory no record references is
/// moved too, into `unknown`, where the orphan sweep sees it and reaps it after
/// 7 days. Both cases preserve data and both converge on exactly the disk state
/// legacy reaches.
///
/// Idempotent and cheap when there is nothing to do: the flat root's absence is
/// the common case and returns early. It runs on every plugin-layout touch
/// point (activation and the marketplace commands) so a half-migrated tree is
/// not reachable from a CLI entry point.
pub fn migrate_legacy_install_layout(config_root: &Path) -> LayoutMigration {
    let mut migration = LayoutMigration::default();
    let flat_root = legacy_install_root(config_root);
    if !flat_root.is_dir() {
        return migration;
    }
    let mut installed = match load_installed_plugins(config_root) {
        Ok(installed) => installed,
        Err(error) => {
            // Without the state file there is no version to migrate *to*, and
            // guessing one would rewrite a user's paths from nothing. Legacy
            // bails on the same read (`cacheUtils.ts:133-147`).
            migration
                .notes
                .push(format!("Failed to load installed plugins: {error}"));
            return migration;
        }
    };
    let mut changed = false;

    // 1. Every recorded installation whose installPath is inside the flat root.
    for (id, entries) in &mut installed.plugins {
        for entry in entries {
            if !entry.install_path.starts_with(&flat_root) {
                continue;
            }
            let version = entry
                .version
                .clone()
                .unwrap_or_else(|| UNKNOWN_PLUGIN_VERSION.to_owned());
            match relocate_flat_install(&entry.install_path, config_root, id, &version) {
                Ok(destination) => {
                    if destination != entry.install_path {
                        entry.install_path = destination.clone();
                        changed = true;
                        migration.relocated.push((id.clone(), destination));
                    }
                }
                Err(note) => migration.notes.push(note),
            }
        }
    }

    // 2. Flat directories on disk that no record mentions.
    let referenced: BTreeSet<PathBuf> = installed
        .plugins
        .values()
        .flatten()
        .map(|entry| entry.install_path.clone())
        .collect();
    if let Ok(entries) = fs::read_dir(&flat_root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() || referenced.contains(&path) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            // The flat root was only ever written as `{name}@{marketplace}`, so
            // a directory whose name is not a valid id is not ours to interpret
            // — leave it exactly where it is.
            if parse_plugin_identifier(&name).is_err() {
                migration
                    .notes
                    .push(format!("Left unrecognized directory {}", path.display()));
                continue;
            }
            match relocate_flat_install(&path, config_root, &name, UNKNOWN_PLUGIN_VERSION) {
                Ok(destination) => {
                    // The state file is untouched here — this directory had no
                    // record — so `changed` stays false and the parked content
                    // is left for the sweep to stamp and reap.
                    migration.unreferenced.push((name, destination));
                }
                Err(note) => migration.notes.push(note),
            }
        }
    }

    // The orphan mark goes *after* the state rewrite, because a relocated path
    // that is still installed must not keep a marker (Pass 1 of the sweep
    // removes it anyway, `cacheUtils.ts:89-93`, but stamping a live plugin even
    // transiently is wrong).
    if changed {
        if let Err(error) = save_installed_plugins(config_root, &installed) {
            migration
                .notes
                .push(format!("Failed to rewrite installed plugins: {error}"));
        }
    }
    // An empty flat root goes, so the next call takes the early return.
    if flat_root.is_dir() && fs::read_dir(&flat_root).is_ok_and(|mut d| d.next().is_none()) {
        let _ = fs::remove_dir(&flat_root);
    }
    migration
}

/// Move one flat directory into `cache/{m}/{p}/{version}`.
///
/// A versioned destination that already exists wins over the flat copy (the
/// plugin was reinstalled after the layout switched, so the cache holds the
/// newer tree); the flat leftover is then deleted, which is the state legacy
/// reaches after the sweep reaps an orphan. Returns the final path, or a note
/// describing the failure — never an error, so a bad entry cannot abort the
/// whole migration or take down activation.
fn relocate_flat_install(
    source: &Path,
    config_root: &Path,
    plugin_id: &str,
    version: &str,
) -> std::result::Result<PathBuf, String> {
    let destination = plugin_content_dir(config_root, plugin_id, version);
    if destination == source {
        return Ok(destination);
    }
    if destination.exists() {
        return match remove_tree(source) {
            Ok(()) => Ok(destination),
            Err(error) => Err(format!(
                "Failed to discard superseded install {}: {error}",
                source.display()
            )),
        };
    }
    if let Some(parent) = destination.parent() {
        if let Err(error) = fs::create_dir_all(parent) {
            return Err(format!("Failed to create {}: {error}", parent.display()));
        }
    }
    match fs::rename(source, &destination) {
        Ok(()) => Ok(destination),
        Err(_) => match copy_plugin_tree(source, &destination) {
            Ok(()) => match remove_tree(source) {
                Ok(()) => Ok(destination),
                Err(error) => Err(format!(
                    "Copied {} to {} but could not remove the original: {error}",
                    source.display(),
                    destination.display()
                )),
            },
            Err(error) => Err(format!(
                "Failed to migrate {} to {}: {error}",
                source.display(),
                destination.display()
            )),
        },
    }
}

pub fn load_installed_plugins(config_root: &Path) -> Result<InstalledPlugins> {
    let path = installed_plugins_path(config_root);
    let text = match read_plugin_config_bytes(&path) {
        Ok(Some(bytes)) => String::from_utf8(bytes)
            .with_context(|| format!("installed plugin state {} must be UTF-8", path.display()))?,
        Ok(None) => {
            return Ok(InstalledPlugins::default());
        }
        Err(error) => {
            return Err(error).with_context(|| format!("could not read {}", path.display()));
        }
    };
    let value: Value = serde_json::from_str(&text)
        .with_context(|| format!("invalid installed plugin state {}", path.display()))?;
    if let Some(version) = value.get("version").and_then(Value::as_u64)
        && version != INSTALLED_PLUGINS_SCHEMA_VERSION as u64
    {
        bail!(
            "unsupported installed_plugins.json version {version}; expected {INSTALLED_PLUGINS_SCHEMA_VERSION}"
        );
    }
    let mut installed = InstalledPlugins::default();
    let Some(plugins) = value.get("plugins").and_then(Value::as_object) else {
        return Ok(installed);
    };
    for (id, entries) in plugins {
        parse_plugin_identifier(id)?;
        let Some(entries) = entries.as_array() else {
            bail!("installed plugin '{id}' must map to an array of installations");
        };
        let mut parsed = Vec::with_capacity(entries.len());
        for entry in entries {
            let entry = entry
                .as_object()
                .with_context(|| format!("installed plugin '{id}' entry must be an object"))?;
            let scope = entry
                .get("scope")
                .and_then(Value::as_str)
                .with_context(|| format!("installed plugin '{id}' entry requires a scope"))?;
            let install_path = entry
                .get("installPath")
                .and_then(Value::as_str)
                .with_context(|| format!("installed plugin '{id}' entry requires installPath"))?;
            parsed.push(PluginInstallationEntry {
                scope: PluginScope::parse(scope)?,
                project_path: entry
                    .get("projectPath")
                    .and_then(Value::as_str)
                    .map(PathBuf::from),
                install_path: PathBuf::from(install_path),
                version: entry
                    .get("version")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                installed_at: entry
                    .get("installedAt")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                last_updated: entry
                    .get("lastUpdated")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                git_commit_sha: entry
                    .get("gitCommitSha")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            });
        }
        installed.plugins.insert(id.clone(), parsed);
    }
    Ok(installed)
}

pub fn save_installed_plugins(config_root: &Path, installed: &InstalledPlugins) -> Result<()> {
    let path = installed_plugins_path(config_root);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", parent.display()))?;
    }
    let value = serde_json::json!({
        "version": INSTALLED_PLUGINS_SCHEMA_VERSION,
        "plugins": installed.plugins,
    });
    write_plugin_config_json(&path, &value)?;
    Ok(())
}

/// Atomically replace one plugin state/document file through
/// [`crate::fs_atomic::write_atomic`]. The old fixed `path.with_extension("tmp")`
/// name was predictable: two writers could race on the same temp file, and a
/// leftover `.tmp` was indistinguishable from content to a later reader.
fn write_atomic(path: &Path, text: &str) -> Result<()> {
    crate::fs_atomic::write_atomic(path, text.as_bytes(), &WriteOptions::default())
}

/// Read a bounded JSON/text document and reject non-UTF-8 input.
///
/// `fs::read_to_string` is unbounded, so a hostile local marketplace or plugin
/// can allocate arbitrary memory before the JSON parser reports an error. The
/// metadata check also catches the common case without reading the file.
fn read_text_with_limit(path: &Path, limit: u64, label: &str) -> Result<String> {
    let bytes = crate::config_transaction::read_bounded_document(path, limit, label)?
        .with_context(|| format!("could not read {label} {}: file is missing", path.display()))?;
    String::from_utf8(bytes).with_context(|| format!("{label} {} must be UTF-8", path.display()))
}

/// Copy a plugin tree, refusing symlinks so an installed plugin can never
/// point outside its own directory.
pub fn copy_plugin_tree(source: &Path, destination: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(source)
        .with_context(|| format!("could not stat {}", source.display()))?;
    if metadata.file_type().is_symlink() {
        bail!(
            "plugin source contains unsupported symlink: {}",
            source.display()
        );
    }
    if metadata.is_dir() {
        fs::create_dir_all(destination)
            .with_context(|| format!("could not create {}", destination.display()))?;
        let mut entries: Vec<_> = fs::read_dir(source)?.flatten().collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            copy_plugin_tree(&entry.path(), &destination.join(entry.file_name()))?;
        }
        return Ok(());
    }
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::copy(source, destination)
        .with_context(|| format!("could not copy {}", source.display()))?;
    Ok(())
}

/// Remove a `.git` directory from a staged plugin tree.
///
/// Legacy does exactly this after copying into the cache: `rm(gitPath, {
/// recursive: true, force: true })` on `join(cachePath, '.git')`
/// (`pluginInstallationHelpers.ts:328-331`). A `.git` in the versioned cache
/// would be dead weight at best and, for a fetched clone, a full second copy of
/// the history at worst — and the version was already read from it.
///
/// Shared by [`install_staged_plugin`] and the CLI's own install path
/// (`commands.rs::install_local_plugin`) so neither can forget it.
pub fn strip_git_directory(staged: &Path) -> Result<()> {
    let git_dir = staged.join(".git");
    match fs::symlink_metadata(&git_dir) {
        Ok(_) => remove_tree(&git_dir),
        Err(_) => Ok(()),
    }
}

/// Install a plugin from a known marketplace.
///
/// Content lands at the legacy versioned cache path
/// `{pluginsDir}/cache/{sanitizedMarketplace}/{sanitizedPlugin}/{sanitizedVersion}`
/// (`getVersionedCachePath`, `pluginLoader.ts:139-177`), recorded in the
/// **state file** `installed_plugins.json` as `installPath` — which is what
/// `loadPluginFromMarketplaceEntryCacheOnly` reads back
/// (`pluginLoader.ts:2098-2140`) and what the orphan sweep protects
/// (`cacheUtils.ts:133-147`). When the marketplace entry is not `strict`, a
/// manifest is synthesized from the entry so the installed directory is
/// loadable either way.
///
/// Order matches `cacheAndRegisterPlugin` (`pluginInstallationHelpers.ts:128-226`):
/// materialize → compute the version from what was materialized (`calculatePluginVersion`:
/// manifest version, then marketplace entry version, then `'unknown'`) → rename
/// into the versioned path → record the state. The version cannot be known
/// before the tree exists, which is exactly why the install goes through a
/// staging directory.
///
/// Two legacy guards run first. `assertInstallableScope` refuses the `managed`
/// scope (`pluginOperations.ts:90-98`), and zip-cache mode
/// (`CLAUDE_CODE_PLUGIN_USE_ZIP_CACHE`) is refused because this CLI cannot
/// reproduce it — see [`ensure_zip_cache_mode_supported`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn install_plugin(
    config_root: &Path,
    plugin_id: &str,
    scope: PluginScope,
) -> Result<PluginInstallationEntry> {
    ensure_installable_scope(scope)?;
    ensure_zip_cache_mode_supported(&PluginDirEnv::from_env())?;
    let (plugin_name, marketplace_name) = parse_plugin_identifier(plugin_id)?;
    // `installResolvedPlugin`'s policy gate (`pluginInstallationHelpers.ts:365-368`):
    // a managed-settings `enabledPlugins[pluginId] === false` blocks the install
    // at every scope before any content is fetched or recorded. This is the
    // same chokepoint-purpose check as legacy's, so a blocked plugin cannot
    // reach the cache even when a caller skipped its own guard.
    if is_plugin_blocked_by_policy_in(
        &crate::config::SettingsPaths::for_default_dir(config_root),
        plugin_id,
    ) {
        bail!(
            "Plugin \"{plugin_id}\" is blocked by your organization's policy and cannot be installed"
        );
    }
    let known = read_known_marketplaces(config_root)?;
    let marketplace = known.get(&marketplace_name).with_context(|| {
        format!(
            "marketplace '{marketplace_name}' is not configured (known: {})",
            known.keys().cloned().collect::<Vec<_>>().join(", ")
        )
    })?;
    let manifest = load_marketplace_manifest(&marketplace.install_location)?;
    let plugin = manifest
        .plugins
        .iter()
        .find(|plugin| plugin.name == plugin_name)
        .with_context(|| {
            format!("plugin '{plugin_name}' not found in marketplace '{marketplace_name}'")
        })?;
    // Local sources resolve in place; remote kinds are fetched into a scratch
    // directory under the cache first (see [`materialize_plugin_source`]).
    let fetched = materialize_plugin_source(config_root, &manifest, plugin)?;

    // Stage under the cache root, then rename into the versioned path — never
    // write straight into `cache/{m}/{p}/{v}`, because an interrupted install
    // would leave a directory that looks like a live version of the plugin.
    let staged = stage_plugin_content_dir(config_root, &format!("install-{plugin_id}"))?;
    let outcome = install_staged_plugin(
        config_root,
        plugin_id,
        scope,
        plugin,
        &fetched.path,
        &staged,
        fetched.git_commit_sha.as_deref(),
    );
    // The fetch scratch is ours whether the install worked or not: the staged
    // copy already holds everything the versioned path needs.
    if let Some(cleanup) = &fetched.cleanup {
        let _ = remove_tree(cleanup);
    }
    if outcome.is_err() {
        // On success `move_staged_plugin_to_versioned_cache` consumed it; on
        // any failure it is still there and must not survive as a fake version.
        let _ = remove_tree(&staged);
    }
    outcome
}

/// `assertInstallableScope` (`pluginOperations.ts:90-98`): plugins cannot be
/// installed to `managed` scope (that one is written only from managed
/// settings), and the message lists the three scopes that can.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn ensure_installable_scope(scope: PluginScope) -> Result<()> {
    if matches!(scope, PluginScope::Managed) {
        bail!(
            "Invalid scope \"{}\". Must be one of: user, project, local",
            scope.as_str()
        );
    }
    Ok(())
}

/// Refuse the zip-cache install mode (`CLAUDE_CODE_PLUGIN_USE_ZIP_CACHE`).
///
/// **Evidence that the mode is reachable, not dead.** In legacy the conversion
/// at `pluginInstallationHelpers.ts:204-209` is gated by
/// `isPluginZipCacheEnabled()` alone — not by the source kind — and
/// `cacheAndRegisterPlugin` is the path every install takes, including a
/// marketplace entry whose source is a relative local directory
/// (`installResolvedPlugin` resolves `localSourcePath` and calls it,
/// `pluginInstallationHelpers.ts:458-473`). The mode is *skipped* for local
/// *marketplaces* by the headless reconciler
/// (`isMarketplaceSourceSupportedByZipCache` excludes `file`/`directory`,
/// `zipCache.ts:402-406`), but a relative local source inside a supported
/// (cloned) marketplace still reaches the conversion. So it cannot be
/// dismissed as unreachable for local sources.
///
/// **Why this CLI refuses instead.** Reproducing it needs a zip writer (this
/// crate has none) and a matching read path: legacy extracts a recorded `.zip`
/// at load time (`pluginLoader.ts:2143`, `:2383`), while [`load`] reads
/// directories, so a `.zip` path recorded here could never be loaded again.
/// Recording a plain directory in that mode instead would silently diverge
/// from a legacy tree the user may share. The orphan sweep already skips the
/// whole mode (`cleanup_orphaned_plugin_versions`), so the mode is consistently
/// "explicitly unsupported" rather than half-supported.
///
/// **Dependency evidence (option B).** The lock has no `zip`, `tar`, or `zstd`
/// crate, and `flate2` supplies only raw DEFLATE, not a ZIP container. The
/// MCPB reader added beside [`load_mcpb_bundle`] now owns a *read* path
/// (EOCD/central directory/local headers, stored + deflate, path-traversal and
/// zip-bomb guards), and `flate2` is a direct dependency for it. This mode
/// still cannot be supported: it needs a ZIP **writer** at install
/// (`convertDirectoryToZipInPlace`, `zipCache.ts:203-318`, including Unix mode
/// bits in `external_attr`), and its load path is a session temp directory
/// that a later `load` reads (`pluginLoader.ts:2143-2165`), not a per-bundle
/// content-addressed cache. Naming the refusal is the auditable choice here
/// rather than shipping a mode whose recorded `.zip` install path this CLI
/// could never load.
///
/// The exact legacy behaviour this refusal stands in for, in order:
/// `cacheAndRegisterPlugin` moves the staged plugin into
/// `cache/{marketplace}/{plugin}/{version}` then, when the env is truthy,
/// `convertDirectoryToZipInPlace` replaces that directory with
/// `{same path}.zip` — collect every file under the directory (skipping
/// `.git`, resolving symlinked files, skipping symlinked dirs),
/// `zipSync(..., { level: 6 })` with Unix mode bits (`os: 3`,
/// `attrs: mode << 16`), atomic tmp+rename write, delete the directory —
/// and records the `.zip` path as `installPath` in `installed_plugins.json`
/// (`pluginInstallationHelpers.ts:167-209`, `src/utils/plugins/zipCache.ts:
/// 203-318`). At load, `extractZipToDirectory` inflates that archive into a
/// per-session temp dir (`getSessionPluginCachePath`) before [`load`]-equivalent
/// reads it, restoring `+x` from the central directory, and a corrupt entry
/// is deleted so the next install recreates it (`pluginLoader.ts:2143-2165`,
/// `:2383-2401`). This CLI does none of that: it stays on directory-shaped
/// installs and refuses when the env is set, so a legacy-shared `plugins/`
/// tree is never misread as directory-shaped here.
///
/// Public because the CLI's own install path (`commands.rs::install_local_plugin`)
/// reaches the same conversion point — `cacheAndRegisterPlugin` is the single
/// cache writer every install path uses (`pluginInstallationHelpers.ts:458-473`)
/// — so both entry points must refuse the mode, not just [`install_plugin`].
pub fn ensure_zip_cache_mode_supported(env: &PluginDirEnv) -> Result<()> {
    if env.zip_cache_enabled() {
        bail!(
            "plugin zip-cache mode ({PLUGIN_ZIP_CACHE_ENV}) is not supported by this CLI: \
             it needs a zip writer/reader this build has no dependency for \
             (directory -> .zip at install, .zip -> session temp dir at load); \
             unset {PLUGIN_ZIP_CACHE_ENV} to install plugins"
        );
    }
    Ok(())
}

/// The body of [`install_plugin`], once the staging directory exists.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn install_staged_plugin(
    config_root: &Path,
    plugin_id: &str,
    scope: PluginScope,
    plugin: &MarketplacePlugin,
    source: &Path,
    staged: &Path,
    git_commit_sha: Option<&str>,
) -> Result<PluginInstallationEntry> {
    if source.is_dir() {
        copy_plugin_tree(source, staged)?;
        strip_git_directory(staged)?;
    } else {
        // A single-file source is a plugin manifest; keep the conventional
        // `.claude-plugin/plugin.json` layout around it.
        let manifest_dir = staged.join(".claude-plugin");
        fs::create_dir_all(&manifest_dir)?;
        fs::copy(source, manifest_dir.join("plugin.json"))?;
    }

    let installed_manifest = staged.join(".claude-plugin/plugin.json");
    if !installed_manifest.is_file() {
        if plugin.strict {
            bail!(
                "plugin '{plugin_id}' is strict but its source has no .claude-plugin/plugin.json"
            );
        }
        // Only the fields the entry actually declares. `serde_json::json!`
        // would turn the `Option`s into `null`, and `PluginManifestSchema`
        // rejects `"description": null` ("expected string, received null"),
        // so a synthesized manifest has to omit absent fields the way legacy's
        // `{...}` spread does.
        let mut synthesized = serde_json::Map::new();
        synthesized.insert("name".into(), Value::String(plugin.name.clone()));
        if let Some(version) = plugin.version.clone() {
            synthesized.insert("version".into(), Value::String(version));
        }
        if let Some(description) = plugin.description.clone() {
            synthesized.insert("description".into(), Value::String(description));
        }
        fs::create_dir_all(
            installed_manifest
                .parent()
                .context("installed manifest has no parent")?,
        )?;
        fs::write(
            &installed_manifest,
            serde_json::to_string_pretty(&Value::Object(synthesized))?,
        )?;
    }
    // Validate the staged tree and derive the version from it. Priority matches
    // `calculatePluginVersion` (`pluginVersioning.ts:36-106`): manifest version,
    // then the marketplace entry's, then the fetched git SHA (shortened to 12
    // characters, `:68-97`), then `'unknown'`. The local-source git probe
    // legacy runs at `:90-97` is deliberately absent: a local marketplace's own
    // checkout says nothing about the plugin's version and this CLI records no
    // `gitCommitSha` for a tree it did not fetch.
    let descriptor = load(staged)
        .with_context(|| format!("installed plugin '{plugin_id}' is invalid"))
        .map(|descriptor| with_plugin_id(descriptor, plugin_id))?;
    let version = descriptor
        .version
        .clone()
        .or_else(|| plugin.version.clone())
        .or_else(|| git_commit_sha.map(|sha| sha.chars().take(12).collect::<String>()))
        .unwrap_or_else(|| UNKNOWN_PLUGIN_VERSION.to_owned());
    // The descriptor's root names the staging path that the rename is about to
    // invalidate, so only its fields are used from here on.
    drop(descriptor);
    let mut installed = load_installed_plugins(config_root)?;
    let published = publish_staged_plugin_cache(config_root, plugin_id, &version, staged)?;
    let destination = published.destination.clone();
    let entry = PluginInstallationEntry {
        scope,
        project_path: match scope {
            PluginScope::Project | PluginScope::Local => std::env::current_dir().ok(),
            _ => None,
        },
        install_path: destination.clone(),
        version: Some(version),
        installed_at: Some(now_iso8601()),
        last_updated: Some(now_iso8601()),
        git_commit_sha: git_commit_sha.map(str::to_owned),
    };
    installed.add(plugin_id, entry.clone());
    if let Err(error) = save_installed_plugins(config_root, &installed) {
        published
            .rollback()
            .context("could not roll back plugin content after a state write failure")?;
        return Err(error);
    }
    // The state file is already durable; failing to delete the hidden backup
    // must not turn a successful install into an error.
    let _ = published.commit();
    Ok(entry)
}

/// Remove a plugin's installed directory and installation records.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn uninstall_plugin(config_root: &Path, plugin_id: &str) -> Result<usize> {
    uninstall_plugin_scope(config_root, plugin_id, false).map(|outcome| outcome.removed_scopes)
}

/// Uninstall, then apply the side effects legacy runs on the last scope
/// (`pluginOperations.ts:519-541`): remove the record from
/// `installed_plugins.json`, stamp the version no installation points at with
/// `.orphaned_at` ([`mark_plugin_version_orphaned`]), with `delete_data_dir`
/// remove the persistent `${CLAUDE_PLUGIN_DATA}` directory, and always wipe
/// the stored plugin options ([`delete_plugin_options`]).
///
/// Both are best-effort by contract — orphan marking swallows its write error
/// (`cacheUtils.ts:59-63`) and data-dir removal must never surface as "uninstall
/// failed" (`pluginDirectories.ts:162-167`) — so their failures arrive in
/// [`UninstallOutcome::notes`] rather than as an `Err`.
///
/// The version directory itself is **left on disk**, which is exactly what
/// legacy does (`pluginOperations.ts:525-527` marks and never unlinks): the
/// 7-day sweep reaps it, so a reinstall of the same version is a cache hit and a
/// mistake is recoverable. Before the cache-layout switch this CLI deleted the
/// content here instead, which was only safe because the flat directory held one
/// plugin and nothing else — a versioned cache directory is shared by every
/// scope that names that version, so deleting it from one uninstall could take
/// out another installation's content. Now that content is version-scoped, the
/// mark-and-leave behaviour is both the legacy one and the only correct one, and
/// it is what gives the orphan sweep something to sweep.
///
/// `last_scope` is always true because this CLI exposes only the `user` scope
/// for uninstall (`commands.rs:1244`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn uninstall_plugin_scope(
    config_root: &Path,
    plugin_id: &str,
    delete_data_dir: bool,
) -> Result<UninstallOutcome> {
    uninstall_plugin_scope_in(
        config_root,
        plugin_id,
        delete_data_dir,
        &PluginDirEnv::from_env(),
    )
}

/// Same, with the directory environment supplied so the data-dir side of an
/// uninstall is testable without mutating the process environment. Both the
/// live [`uninstall_plugin_scope`] and the removal itself resolve the plugins
/// directory through the legacy `getPluginsDirectory` precedence, and the
/// reported data-dir path is spelled by the environment's own
/// [`PluginDirEnv::plugin_data_dir_path`] — the same pure path
/// `getPluginDataDirSize`/`deletePluginDataDir` operate on
/// (`pluginDirectories.ts:92-100`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn uninstall_plugin_scope_in(
    config_root: &Path,
    plugin_id: &str,
    delete_data_dir: bool,
    env: &PluginDirEnv,
) -> Result<UninstallOutcome> {
    parse_plugin_identifier(plugin_id)?;
    let plugins_dir = env.plugins_directory(config_root);
    migrate_legacy_install_layout(config_root);
    let mut installed = load_installed_plugins(config_root)?;
    // Legacy removes one scope's record and orphans the version only when
    // nothing else points at it any more (`isLastScope`).
    let install_paths: Vec<PathBuf> = installed
        .plugins
        .get(plugin_id)
        .map(|entries| {
            entries
                .iter()
                .map(|entry| entry.install_path.clone())
                .collect()
        })
        .unwrap_or_default();
    let removed = installed.remove(plugin_id);
    if removed == 0 {
        bail!("plugin '{plugin_id}' is not installed");
    }
    save_installed_plugins(config_root, &installed)?;
    let mut outcome = UninstallOutcome {
        removed_scopes: removed,
        last_scope: true,
        ..UninstallOutcome::default()
    };
    // The pre-switch flat directory is not version-scoped, so it is still this
    // plugin's private property and goes with the record; the versioned cache
    // path stays for the sweep.
    let flat = flat_install_dir_for(config_root, plugin_id);
    if flat.is_dir() {
        remove_tree(&flat)
            .with_context(|| format!("could not remove install directory {}", flat.display()))?;
    }
    for path in install_paths {
        if !path.exists() {
            // Nothing to mark: either the state file named a path that was
            // already deleted by hand, or a sweep reaped it first. Legacy's
            // `writeFile` would fail here and log; the note is that log.
            outcome.notes.push(format!(
                "Skipped .orphaned_at for {}: install directory {} no longer exists",
                plugin_id,
                path.display()
            ));
            continue;
        }
        match mark_plugin_version_orphaned_now(&path) {
            None => outcome.orphaned.push(path),
            Some(note) => outcome.notes.push(note),
        }
    }
    if delete_data_dir {
        // `getPluginDataDirSize` first, then `deletePluginDataDir` — the order
        // the interactive uninstall uses (`ManagePlugins.tsx:1057-1072`: the
        // size decides whether the confirm dialog is shown, and the delete
        // only runs after). There is no dialog here, so the measured size is
        // carried on the outcome for the caller to report. `None` means the
        // dir was absent or empty, the same "skip the prompt" answer legacy
        // gets (`pluginDirectories.ts:156-159`).
        let bytes = get_plugin_data_dir_size(&plugins_dir, plugin_id)
            .ok()
            .flatten()
            .map(|(bytes, _)| bytes);
        if let Some(note) = delete_plugin_data_dir(&plugins_dir, plugin_id) {
            outcome.notes.push(note);
        } else {
            outcome.data_dir_removed = Some(env.plugin_data_dir_path(config_root, plugin_id));
            outcome.data_dir_bytes = bytes;
        }
    }
    // Last scope: `deletePluginOptions` (`pluginOperations.ts:528-541`), run
    // outside the `deleteDataDir` guard because it needs only the id — the
    // stored options outlive every install of the plugin otherwise. It never
    // throws, so the uninstall's success stands either way.
    delete_plugin_options(config_root, plugin_id);
    Ok(outcome)
}

/// Remove **one** installation (scope + project path) and apply the last-scope
/// side effects only when no installation of the id remains.
///
/// This is the scoped face of [`uninstall_plugin_scope_in`], which removes
/// every record at once and was the correct shape while the CLI exposed only
/// `user`. With project/local installs live, removing the whole list would
/// uninstall a plugin from a scope the user never named. The order is
/// legacy's `uninstallPluginOp` (`pluginOperations.ts:505-541`): remove the
/// settings key, drop the V2 record for this scope, then — only if
/// `isLastScope` — mark the version orphaned, wipe stored options and delete
/// the data directory.
pub fn uninstall_plugin_entry_in(
    config_root: &Path,
    plugin_id: &str,
    scope: PluginScope,
    project_path: Option<&Path>,
    delete_data_dir: bool,
    env: &PluginDirEnv,
) -> Result<UninstallOutcome> {
    parse_plugin_identifier(plugin_id)?;
    let plugins_dir = env.plugins_directory(config_root);
    migrate_legacy_install_layout(config_root);
    let mut installed = load_installed_plugins(config_root)?;
    let Some(removed) = installed.remove_at(plugin_id, scope, project_path) else {
        bail!(
            "plugin '{plugin_id}' is not installed at {} scope",
            scope.as_str()
        );
    };
    let last_scope = !installed.is_installed(plugin_id);
    save_installed_plugins(config_root, &installed)?;
    let mut outcome = UninstallOutcome {
        removed_scopes: 1,
        last_scope,
        ..UninstallOutcome::default()
    };
    if !last_scope {
        // Another scope still points at this id: its content is live, so the
        // version must not be marked and the shared data dir must survive.
        return Ok(outcome);
    }
    let flat = flat_install_dir_for(config_root, plugin_id);
    if flat.is_dir() {
        remove_tree(&flat)
            .with_context(|| format!("could not remove install directory {}", flat.display()))?;
    }
    let path = removed.install_path;
    if !path.exists() {
        outcome.notes.push(format!(
            "Skipped .orphaned_at for {}: install directory {} no longer exists",
            plugin_id,
            path.display()
        ));
    } else {
        match mark_plugin_version_orphaned_now(&path) {
            None => outcome.orphaned.push(path),
            Some(note) => outcome.notes.push(note),
        }
    }
    if delete_data_dir {
        let bytes = get_plugin_data_dir_size(&plugins_dir, plugin_id)
            .ok()
            .flatten()
            .map(|(bytes, _)| bytes);
        if let Some(note) = delete_plugin_data_dir(&plugins_dir, plugin_id) {
            outcome.notes.push(note);
        } else {
            outcome.data_dir_removed = Some(env.plugin_data_dir_path(config_root, plugin_id));
            outcome.data_dir_bytes = bytes;
        }
    }
    delete_plugin_options(config_root, plugin_id);
    Ok(outcome)
}

/// Where the pre-refactor flat directory for an id would have been.
fn flat_install_dir_for(config_root: &Path, plugin_id: &str) -> PathBuf {
    legacy_install_root(config_root).join(plugin_id)
}

/// What one uninstall did, so the caller can print legacy's warnings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UninstallOutcome {
    pub removed_scopes: usize,
    /// No installation of this id remained after removal, so the version was
    /// eligible for the orphan mark and data-dir cleanup.
    pub last_scope: bool,
    /// Version directories successfully stamped with `.orphaned_at`.
    pub orphaned: Vec<PathBuf>,
    pub data_dir_removed: Option<PathBuf>,
    /// Bytes the removed data dir held, measured before deletion with
    /// [`get_plugin_data_dir_size`] — the number the interactive confirm
    /// dialog shows (`ManagePlugins.tsx:1064-1070`). `None` when nothing was
    /// removed or the dir was absent/empty.
    pub data_dir_bytes: Option<u64>,
    pub notes: Vec<String>,
}

fn now_iso8601() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap()
}

// ---------------------------------------------------------------------------
// enable / disable state (`config.json` -> `enabledPlugins`)
// ---------------------------------------------------------------------------

pub fn config_path(config_root: &Path) -> PathBuf {
    config_root.join("config.json")
}

/// Read the enable-state document, recovering from a corrupt file.
///
/// This is on the startup path — `active_plugin_dirs` runs at `main.rs:213`,
/// before provider resolution — and a hand-edited or half-written
/// `~/.codeness/config.json` used to abort the whole CLI here: `codeness -p`
/// exited 1 with `invalid configuration JSON …` and stayed bricked until the
/// user repaired the file by hand. Legacy's `getConfig`
/// (`src/utils/config.ts:1470-1621`) never throws for a malformed file: it
/// warns, backs the bytes up, and returns defaults. So this read now goes
/// through [`crate::config::read_config_document_or_default`] and is
/// infallible for a malformed or unreadable file, yielding what a missing file
/// already yielded (`Value::Null`). A UTF-8 BOM is stripped first (legacy
/// `:1476`), so a PowerShell-authored config is valid rather than corrupted.
fn read_config(config_root: &Path) -> Result<Value> {
    Ok(crate::config::read_config_document_or_default(
        &config_path(config_root),
        &config_root.join("backups"),
    ))
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn write_config(config_root: &Path, value: &Value) -> Result<()> {
    let path = config_path(config_root);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    write_atomic(&path, &serde_json::to_string_pretty(value)?)?;
    Ok(())
}

/// Plugin ids explicitly enabled in `config.json`.
///
/// Entries whose key does not parse as `plugin@marketplace` are skipped rather
/// than rejected, matching the filter `loadPluginsFromMarketplaces` applies to
/// the same map (`pluginLoader.ts:1906-1910`: `PluginIdSchema().safeParse(key)`
/// must succeed). This map is read on the startup path
/// (`active_plugin_dirs`, `main.rs:129`), so a stale or hand-edited key is
/// inert state, not a reason to refuse to start.
pub fn enabled_plugin_ids(config_root: &Path) -> Result<BTreeSet<String>> {
    let value = read_config(config_root)?;
    let Some(entries) = value
        .get("enabledPlugins")
        .or_else(|| value.get("enabled_plugins"))
        .and_then(Value::as_object)
    else {
        return Ok(BTreeSet::new());
    };
    let mut enabled = BTreeSet::new();
    for (identifier, enabled_value) in entries {
        if enabled_value.as_bool() == Some(true) && parse_plugin_identifier(identifier).is_ok() {
            enabled.insert(identifier.clone());
        }
    }
    Ok(enabled)
}

/// Enable or disable a plugin by writing `enabledPlugins` in `config.json`.
/// A disabled plugin keeps its `false` entry so the choice survives restarts.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn set_plugin_enabled(config_root: &Path, plugin_id: &str, enabled: bool) -> Result<()> {
    parse_plugin_identifier(plugin_id)?;
    let mut value = read_config(config_root)?;
    if !value.is_object() {
        value = Value::Object(serde_json::Map::new());
    }
    let object = value
        .as_object_mut()
        .context("plugin configuration must be a JSON object")?;
    let entry = object
        .entry("enabledPlugins")
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    if !entry.is_object() {
        *entry = Value::Object(serde_json::Map::new());
    }
    entry
        .as_object_mut()
        .context("enabledPlugins must be a JSON object")?
        .insert(plugin_id.to_owned(), Value::Bool(enabled));
    write_config(config_root, &value)
}

/// Enable or disable every installed plugin at once.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn set_all_plugins_enabled(config_root: &Path, enabled: bool) -> Result<Vec<String>> {
    let installed = load_installed_plugins(config_root)?;
    let ids = installed.installed_ids();
    for id in &ids {
        set_plugin_enabled(config_root, id, enabled)?;
    }
    Ok(ids)
}

/// Return explicit session plugin directories plus enabled user installations.
///
/// Installed plugins are only activated when their `enabledPlugins` entry is
/// true. `--bare` keeps the Rust CLI isolated from the default config, while
/// explicit `--plugin-dir` entries remain active in either mode. Built-in
/// plugins (`{name}@builtin`) are not installations — they are handled by
/// [`builtin_plugin_states`] — so activation ignores their entries, exactly as
/// `loadPluginsFromMarketplaces` does (`pluginLoader.ts:1911-1913`).
///
/// The content directory is resolved the way legacy resolves it — from the
/// `installPath` recorded in `installed_plugins.json`
/// (`pluginLoader.ts:2051-2059`, read back by
/// `loadPluginFromMarketplaceEntryCacheOnly` at `:2098-2140`) — and, when no
/// record names one, by probing `cache/{marketplace}/{plugin}/` for a single
/// version directory, which is `probeSeedCacheAnyVersion`'s rule
/// (`pluginLoader.ts:220-238`: exactly one version, otherwise ambiguous).
///
/// The install root is resolved through the legacy
/// `getPluginsDirectory` precedence (`pluginDirectories.ts:53-63`), so
/// `CLAUDE_CODE_PLUGIN_CACHE_DIR` and the cowork switch move it the same way
/// they move it in the TypeScript.
pub fn active_plugin_dirs(options: &crate::cli_args::Options) -> Result<Vec<PathBuf>> {
    let config_root = std::env::var_os("CODENESS_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| crate::config::home_dir().map(|path| path.join(".codeness")))
        .context("cannot locate the home directory; set CODENESS_CONFIG_DIR")?;
    active_plugin_dirs_from(options, &config_root)
}

fn active_plugin_dirs_from(
    options: &crate::cli_args::Options,
    config_root: &Path,
) -> Result<Vec<PathBuf>> {
    let mut directories = options.plugin_dir.clone();
    if options.bare {
        return Ok(directories);
    }
    // A tree written before the cache-layout switch is relocated on read, so
    // an upgrade never silently uninstalls the user's plugins. See
    // [`migrate_legacy_install_layout`] for why relocation and not invalidation.
    migrate_legacy_install_layout(config_root);
    // A corrupt `installed_plugins.json` must not brick startup. Legacy's
    // `loadInstalledPluginsV2` catches every read/parse/schema error and proceeds
    // with empty state (`installedPluginsManager.ts:352-362`), so the activation
    // path does the same — the warning and the backup come from the shared
    // recovering reader.
    //
    // The write paths keep the fallible `load_installed_plugins`: a save that
    // could not read the state it is about to replace must abort rather than
    // silently overwrite it, which is stricter than legacy on purpose. Nothing
    // that ever ran was bricks-the-CLI strict about this file.
    let installed = match load_installed_plugins(config_root) {
        Ok(installed) => installed,
        Err(error) => {
            let path = installed_plugins_path(config_root);
            if path.is_file() {
                crate::config::warn_and_backup_corrupted_config(
                    &path,
                    &config_root.join("backups"),
                );
            }
            eprintln!(
                "codeness: could not load installed plugin state ({}); continuing with none. {error}",
                path.display()
            );
            InstalledPlugins::default()
        }
    };
    for identifier in enabled_plugin_ids(config_root)? {
        // Built-in plugins are not installations. `getBuiltinPlugins()`
        // materializes them with the `builtin` sentinel in place of a path
        // (`builtinPlugins.ts:57-102`) and `loadPluginsFromMarketplaces`
        // excludes their entries from the marketplace loader
        // (`pluginLoader.ts:1911-1913`), so an enabled `{name}@builtin` entry
        // has no directory to resolve and must not be reported as a cache miss.
        // Probe against the real modules: the loader's predicate keeps
        // `demo@tools` and drops `alpha@builtin`; `@builtin` matches
        // case-sensitively, so `beta@BUILTIN` stays an ordinary marketplace id.
        if is_builtin_plugin_id(&identifier) {
            continue;
        }
        // The record is the whole answer, as in legacy
        // (`pluginLoader.ts:2051-2059` → `installEntry.installPath`): an
        // enabled id with no record, or a record whose content is gone, is a
        // `plugin-cache-miss` (`:2130-2138`), not something to go looking for
        // in the cache tree.
        let directory = match resolve_installed_content_path(&installed, &identifier)
            .filter(|path| path.is_dir())
        {
            Some(directory) => directory,
            None => bail!(
                "enabled plugin '{}' is missing from {}",
                identifier,
                plugin_content_family_dir(config_root, &identifier).display()
            ),
        };
        if !directories.iter().any(|existing| existing == &directory) {
            directories.push(directory);
        }
    }
    Ok(directories)
}

// `probeSeedCache` / `probeSeedCacheAnyVersion` (`pluginLoader.ts:195-238`)
// are **not** implemented here, and that is deliberate rather than an omission:
// they let the *full* loader (which would otherwise clone or download) take a
// pre-provisioned tree from `CLAUDE_CODE_PLUGIN_SEED_DIR` instead, and this CLI
// installs only from local marketplace directories, so there is no fetch for a
// seed to short-circuit. The cache-only loader that activation mirrors
// (`pluginLoader.ts:2098-2140`) never consults seeds at all — it reads
// `installPath` and reports `plugin-cache-miss`. Adding a seed read to the
// resolver would therefore *diverge* from legacy, not converge on it: content
// with no record is an orphan for the sweep, not an installation.
// [`plugin_seed_dirs`] stays available for the fetch path when one lands.

// ---------------------------------------------------------------------------
// built-in plugins
// ---------------------------------------------------------------------------

/// A plugin that ships with the CLI. Built-in plugins appear alongside
/// marketplace plugins and can be enabled or disabled by the user; their id is
/// `{name}@builtin`.
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct BuiltinPluginDefinition {
    pub name: String,
    pub description: String,
    pub version: Option<String>,
    pub default_enabled: bool,
    pub skills: Vec<String>,
    pub mcp_servers: Vec<String>,
    pub hooks_events: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct BuiltinPluginState {
    pub id: String,
    pub name: String,
    pub description: String,
    pub version: Option<String>,
    pub enabled: bool,
    pub skills: Vec<String>,
    pub mcp_servers: Vec<String>,
    pub hooks_events: Vec<String>,
}

/// Whether a plugin id refers to the built-in marketplace.
pub fn is_builtin_plugin_id(plugin_id: &str) -> bool {
    plugin_id.ends_with(&format!("@{BUILTIN_MARKETPLACE_NAME}"))
}

/// Resolve the enabled/disabled state of every registered built-in plugin.
///
/// Precedence matches `getBuiltinPlugins` (`builtinPlugins.ts:71-76`):
/// `userSetting !== undefined ? userSetting === true : (defaultEnabled ?? true)`.
/// A **present** entry is the user's decision and only the boolean `true`
/// enables it — the definition's default applies solely when the key is absent.
/// The settings schema admits `string[]` values alongside booleans
/// (`types.ts:593-598`), so an array-valued entry means "defined, not `true`"
/// and must disable the plugin rather than fall back to the default. The
/// previous `as_bool().unwrap_or(default)` treated every non-boolean (arrays,
/// `null`, strings) as absent and re-enabled a plugin the user had turned off.
///
/// One documented edge: a malformed value like `null` fails the legacy settings
/// schema and makes the whole settings source unreadable (so legacy falls back
/// to the default). This CLI reads `config.json` raw, so a malformed value
/// counts as present-and-disabled — one step stricter, never silently enabling.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn builtin_plugin_states(
    config_root: &Path,
    definitions: &[BuiltinPluginDefinition],
) -> Result<Vec<BuiltinPluginState>> {
    let value = read_config(config_root)?;
    let user_settings = value
        .get("enabledPlugins")
        .or_else(|| value.get("enabled_plugins"))
        .and_then(Value::as_object);
    let mut states = Vec::with_capacity(definitions.len());
    for definition in definitions {
        let id = format!("{}@{BUILTIN_MARKETPLACE_NAME}", definition.name);
        let enabled = match user_settings.and_then(|settings| settings.get(&id)) {
            Some(value) => value.as_bool() == Some(true),
            None => definition.default_enabled,
        };
        states.push(BuiltinPluginState {
            id,
            name: definition.name.clone(),
            description: definition.description.clone(),
            version: definition.version.clone(),
            enabled,
            skills: definition.skills.clone(),
            mcp_servers: definition.mcp_servers.clone(),
            hooks_events: definition.hooks_events.clone(),
        });
    }
    states.sort_by(|left, right| left.id.cmp(&right.id));
    Ok(states)
}

/// Turn an enabled built-in plugin's skill names into skill documents by
/// resolving them against the bundled skill registry.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn builtin_plugin_skills(
    config_root: &Path,
    definitions: &[BuiltinPluginDefinition],
) -> Result<Vec<crate::skills::SkillDocument>> {
    let mut documents = Vec::new();
    for state in builtin_plugin_states(config_root, definitions)? {
        if !state.enabled {
            continue;
        }
        for name in &state.skills {
            if let Some(document) = crate::skills::bundled_skill_document(name) {
                documents.push(document);
            }
        }
    }
    documents.sort_by(|left, right| left.metadata.name.cmp(&right.metadata.name));
    Ok(documents)
}

// ---------------------------------------------------------------------------
// dependencies
// ---------------------------------------------------------------------------

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn dependency_conflicts(descriptors: &[PluginDescriptor]) -> Vec<String> {
    let versions: BTreeMap<&str, BTreeSet<Option<&str>>> = descriptors
        .iter()
        .filter_map(|p| p.version.as_deref().map(|v| (p.name.as_str(), v)))
        .fold(BTreeMap::new(), |mut map, (name, version)| {
            map.entry(name).or_default().insert(Some(version));
            map
        });
    versions
        .into_iter()
        .filter(|(_, versions)| versions.len() > 1)
        .map(|(name, versions)| format!("plugin {name} has conflicting versions: {versions:?}"))
        .collect()
}

/// Plugin dependencies that no enabled plugin satisfies.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn missing_dependencies(
    descriptors: &[PluginDescriptor],
    enabled: &BTreeSet<String>,
) -> Vec<String> {
    let available: BTreeSet<&str> = descriptors
        .iter()
        .map(|descriptor| descriptor.name.as_str())
        .collect();
    let mut missing = Vec::new();
    for descriptor in descriptors {
        for dependency in &descriptor.dependencies {
            let satisfied_by_available = available.contains(dependency.name.as_str());
            let satisfied_by_enabled = enabled.iter().any(|id| {
                id.split_once('@').map(|(name, _)| name) == Some(dependency.name.as_str())
            });
            if !satisfied_by_available && !satisfied_by_enabled {
                missing.push(format!(
                    "plugin {} depends on missing plugin {}",
                    descriptor.name, dependency.name
                ));
            }
        }
    }
    missing
}

/// `qualifyDependency` (`dependencyResolver.ts:39-55`): a bare dependency
/// inherits the declaring plugin's marketplace, except for `@inline` plugins
/// (loaded from `--plugin-dir`), whose dependencies stay bare so they can only
/// match by name.
pub fn qualify_dependency(dependency: &str, declaring_plugin_id: &str) -> String {
    if dependency.contains('@') {
        return dependency.to_owned();
    }
    match declaring_plugin_id.split_once('@') {
        Some((_, marketplace)) if marketplace != INLINE_MARKETPLACE => {
            format!("{dependency}@{marketplace}")
        }
        _ => dependency.to_owned(),
    }
}

/// `findReverseDependents` (`dependencyResolver.ts:244-263`): the manifest
/// names of *enabled* plugins that declare `plugin_id` as a dependency.
///
/// The caller supplies only enabled plugins, keyed by their plugin id
/// (`name@marketplace`), because "enabled" is a settings question this module
/// does not own. A qualified dependency must match the full id; a bare one
/// (only possible for an `@inline` declaring plugin) matches the target's bare
/// name, exactly legacy's `marketplace ? qualified === pluginId : qualified ===
/// targetName`. The target itself is never its own dependent.
pub fn find_reverse_dependents(
    plugins: &[(String, PluginDescriptor)],
    plugin_id: &str,
) -> Vec<String> {
    let target_name = plugin_id
        .split_once('@')
        .map_or(plugin_id, |(name, _)| name);
    plugins
        .iter()
        .filter(|(source, _)| source.as_str() != plugin_id)
        .filter(|(source, descriptor)| {
            descriptor.dependencies.iter().any(|dependency| {
                let qualified = qualify_dependency(&dependency.name, source.as_str());
                if qualified.contains('@') {
                    qualified == plugin_id
                } else {
                    qualified == target_name
                }
            })
        })
        .map(|(_, descriptor)| descriptor.name.clone())
        .collect()
}

/// `formatDependencyCountSuffix` (`dependencyResolver.ts:289-299`): the
/// install confirmation's ` (+ N dependencies)` tail, singular for one.
pub fn dependency_count_suffix(count: usize) -> String {
    match count {
        0 => String::new(),
        1 => " (+ 1 dependency)".to_owned(),
        count => format!(" (+ {count} dependencies)"),
    }
}

/// `formatReverseDependentsSuffix` (`dependencyResolver.ts:300-305`): the
/// uninstall/disable confirmation's ` — warning: required by A, B` tail. The
/// em dash is legacy's CLI spelling, not the middot used in the UI banner.
pub fn reverse_dependents_suffix(dependents: &[String]) -> String {
    if dependents.is_empty() {
        return String::new();
    }
    format!(" \u{2014} warning: required by {}", dependents.join(", "))
}

// ===========================================================================
// plugin directory resolution — src/utils/plugins/pluginDirectories.ts
// ===========================================================================

/// `PLUGINS_DIR` (`pluginDirectories.ts:22`).
pub const PLUGINS_DIR_NAME: &str = "plugins";
/// `COWORK_PLUGINS_DIR` (`pluginDirectories.ts:23`).
pub const COWORK_PLUGINS_DIR_NAME: &str = "cowork_plugins";
/// `CLAUDE_CODE_PLUGIN_CACHE_DIR` — full override of the plugins base dir
/// (`pluginDirectories.ts:58`).
pub const PLUGIN_CACHE_DIR_ENV: &str = "CLAUDE_CODE_PLUGIN_CACHE_DIR";
/// `CLAUDE_CODE_USE_COWORK_PLUGINS` — env fallback for the `--cowork` flag
/// (`pluginDirectories.ts:40`).
pub const USE_COWORK_PLUGINS_ENV: &str = "CLAUDE_CODE_USE_COWORK_PLUGINS";
/// `CLAUDE_CODE_PLUGIN_SEED_DIR` — read-only seed layers
/// (`pluginDirectories.ts:87`).
pub const PLUGIN_SEED_DIR_ENV: &str = "CLAUDE_CODE_PLUGIN_SEED_DIR";
/// `CLAUDE_CODE_PLUGIN_USE_ZIP_CACHE` — cache stored as `.zip` files, which
/// disables directory-shaped orphan GC (`zipCache.ts` `isPluginZipCacheEnabled`).
pub const PLUGIN_ZIP_CACHE_ENV: &str = "CLAUDE_CODE_PLUGIN_USE_ZIP_CACHE";
/// Sub-directory under the plugins dir holding version-scoped caches
/// (`pluginLoader.ts:126-128`), needed by orphan cleanup.
pub const PLUGIN_CACHE_SUBDIR: &str = "cache";
/// Sub-directory holding the persistent per-plugin data dirs
/// (`pluginDirectories.ts:99`).
pub const PLUGIN_DATA_SUBDIR: &str = "data";

/// `isEnvTruthy` on a raw value (`envUtils.ts`): trim + lowercase, then one of
/// `1|true|yes|on`. An unset or empty value is false.
fn env_truthy(value: Option<&str>) -> bool {
    matches!(
        value
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// The environment-and-session inputs the legacy directory helpers read
/// implicitly, gathered so every path decision is testable and explicit:
/// `--cowork` session state (`bootstrap/state.ts:1260`), the four
/// `CLAUDE_CODE_PLUGIN*` variables, and the OS home used by `expandTilde`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PluginDirEnv {
    /// `getUseCoworkPlugins()` — set by the `--cowork` CLI flag.
    pub use_cowork_plugins: bool,
    /// `process.env.CLAUDE_CODE_PLUGIN_CACHE_DIR`.
    pub cache_dir_override: Option<String>,
    /// `process.env.CLAUDE_CODE_USE_COWORK_PLUGINS`.
    pub use_cowork_env: Option<String>,
    /// `process.env.CLAUDE_CODE_PLUGIN_SEED_DIR`.
    pub seed_dir: Option<String>,
    /// `process.env.CLAUDE_CODE_PLUGIN_USE_ZIP_CACHE`.
    pub zip_cache: Option<String>,
    /// `os.homedir()` — `None` when the platform cannot name a home directory.
    pub home: Option<PathBuf>,
}

/// `path.delimiter` — `;` on Windows (`pluginDirectories.ts:88`); this port has
/// no non-Windows target.
pub const PATH_DELIMITER: char = ';';

impl PluginDirEnv {
    /// `expandTilde` (`pathValidation.ts:80-89`): only a bare `~`, a `~/`
    /// prefix, and (on Windows) a `~\` prefix expand; everything else is
    /// returned verbatim.
    ///
    /// Legacy is `homedir() + path.slice(1)` — string concatenation. The
    /// leading separator of the remainder has to be stripped before joining,
    /// because `PathBuf::push` treats a path that starts with a separator as
    /// rooted and would replace the home directory instead of extending it.
    pub fn expand_tilde(&self, path: &str) -> Option<PathBuf> {
        let windows_prefix = path.starts_with("~\\");
        if path == "~" || path.starts_with("~/") || windows_prefix {
            let home = self.home.as_ref()?;
            let remainder = path[1..].trim_start_matches(['/', '\\']);
            if remainder.is_empty() {
                return Some(home.clone());
            }
            let mut expanded = home.clone();
            expanded.push(remainder);
            return Some(expanded);
        }
        Some(PathBuf::from(path))
    }

    /// Read the live process environment. The `--cowork` session flag defaults
    /// to false because the Rust CLI has no such flag yet; use
    /// [`PluginDirEnv::from_env_with_cowork`] once one exists.
    pub fn from_env() -> Self {
        Self::from_env_with_cowork(false)
    }

    /// Read the live process environment with an explicit `--cowork` state.
    pub fn from_env_with_cowork(use_cowork_plugins: bool) -> Self {
        let read = |name: &str| {
            std::env::var_os(name)
                .map(|value| value.to_string_lossy().into_owned())
                .filter(|value| !value.is_empty())
        };
        Self {
            use_cowork_plugins,
            cache_dir_override: read(PLUGIN_CACHE_DIR_ENV),
            use_cowork_env: read(USE_COWORK_PLUGINS_ENV),
            seed_dir: read(PLUGIN_SEED_DIR_ENV),
            zip_cache: read(PLUGIN_ZIP_CACHE_ENV),
            home: crate::config::home_dir(),
        }
    }

    /// `getPluginsDirectoryName` (`pluginDirectories.ts:34-44`). Priority is
    /// session flag, then environment variable, then `plugins`.
    pub fn directory_name(&self) -> &'static str {
        if self.use_cowork_plugins {
            return COWORK_PLUGINS_DIR_NAME;
        }
        if env_truthy(self.use_cowork_env.as_deref()) {
            return COWORK_PLUGINS_DIR_NAME;
        }
        PLUGINS_DIR_NAME
    }

    /// `getPluginsDirectory` (`pluginDirectories.ts:53-63`), fallible form.
    ///
    /// `config_root` is the caller's config home (`~/.codeness` for the Rust
    /// CLI — no former-brand home is adopted automatically). A
    /// `CLAUDE_CODE_PLUGIN_CACHE_DIR` override replaces the whole path, so the
    /// cowork/`config_root` choice stops mattering while it is set, exactly as
    /// in legacy. Tilde expansion is applied because the override may arrive
    /// through a settings `env` block, where no shell expanded it (gh-30794).
    pub fn try_plugins_directory(&self, config_root: &Path) -> Result<PathBuf> {
        if let Some(raw) = self.cache_dir_override.as_deref() {
            return self.expand_tilde(raw).with_context(|| {
                format!(
                    "cannot expand ~ in {PLUGIN_CACHE_DIR_ENV}; no home directory is available: {raw}"
                )
            });
        }
        Ok(config_root.join(self.directory_name()))
    }

    /// `getPluginsDirectory`, infallible form used by the path helpers below.
    ///
    /// Only differs from [`PluginDirEnv::try_plugins_directory`] in the case
    /// legacy cannot reach (`~` in the override with no OS home): the value is
    /// passed through unexpanded and the caller's next filesystem operation
    /// reports the real error, instead of this function inventing a path.
    pub fn plugins_directory(&self, config_root: &Path) -> PathBuf {
        self.try_plugins_directory(config_root)
            .unwrap_or_else(|_| PathBuf::from(self.cache_dir_override.clone().unwrap_or_default()))
    }

    /// `getPluginSeedDirs` (`pluginDirectories.ts:85-90`): split on the
    /// platform delimiter, drop empty segments, expand `~` in each. Unset
    /// yields an empty list. A segment with `~` that cannot be expanded is
    /// dropped rather than passed through, because a seed layer that does not
    /// resolve would otherwise be treated as a cache miss forever.
    pub fn seed_dirs(&self) -> Vec<PathBuf> {
        let Some(raw) = self.seed_dir.as_deref() else {
            return Vec::new();
        };
        raw.split(PATH_DELIMITER)
            .filter(|segment| !segment.is_empty())
            .filter_map(|segment| self.expand_tilde(segment))
            .collect()
    }

    /// `isPluginZipCacheEnabled` (`zipCache.ts`).
    pub fn zip_cache_enabled(&self) -> bool {
        env_truthy(self.zip_cache.as_deref())
    }

    /// `getPluginCachePath` (`pluginLoader.ts:126-128`) for this environment.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn cache_path(&self, config_root: &Path) -> PathBuf {
        self.plugins_directory(config_root)
            .join(PLUGIN_CACHE_SUBDIR)
    }

    /// `pluginDataDirPath` (`pluginDirectories.ts:98-100`) for this
    /// environment. Pure — creates nothing.
    pub fn plugin_data_dir_path(&self, config_root: &Path, plugin_id: &str) -> PathBuf {
        plugin_data_dir_path(&self.plugins_directory(config_root), plugin_id)
    }
}

/// `getPluginsDirectory()` on the live environment, where `config_root` is the
/// caller's config home.
pub fn plugins_directory_from_env(config_root: &Path) -> PathBuf {
    PluginDirEnv::from_env().plugins_directory(config_root)
}

/// `getPluginSeedDirs()` on the live environment.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn plugin_seed_dirs() -> Vec<PathBuf> {
    PluginDirEnv::from_env().seed_dirs()
}

/// `pluginDataDirPath` (`pluginDirectories.ts:98-100`) under an explicit
/// plugins directory. Pure path, no `mkdir` — for display, e.g. the uninstall
/// confirmation prompt.
pub fn plugin_data_dir_path(plugins_dir: &Path, plugin_id: &str) -> PathBuf {
    plugins_dir
        .join(PLUGIN_DATA_SUBDIR)
        .join(sanitize_plugin_id(plugin_id))
}

/// `sanitizePluginId` (`pluginDirectories.ts:92-95`): the same character class
/// as the install-cache sanitizer in `pluginLoader.ts` — every character that
/// is not ASCII alphanumeric, `-` or `_` becomes `-`.
///
/// Like [`sanitize_cache_component`] this follows the legacy regex's UTF-16
/// code-unit semantics, so an astral character yields two dashes. Probe:
/// `pluginDataDirPath('a😀b')` → `a--b`, `pluginDataDirPath('héllo@tools')` →
/// `h-llo-tools`, `pluginDataDirPath('a🇦🇧b')` → `a----b`.
pub fn sanitize_plugin_id(plugin_id: &str) -> String {
    plugin_id
        .encode_utf16()
        .map(|unit| match u8::try_from(unit) {
            Ok(ascii) if ascii.is_ascii_alphanumeric() || matches!(ascii, b'-' | b'_') => {
                ascii as char
            }
            _ => '-',
        })
        .collect()
}

/// `getPluginDataDir` (`pluginDirectories.ts:119-123`): the persistent
/// per-plugin data directory exposed to plugins as `${CLAUDE_PLUGIN_DATA}`.
/// Unlike the version-scoped cache it survives plugin updates and is only
/// removed on a last-scope uninstall. Legacy creates the directory on call, so
/// a failure is a real error here rather than a silent skip.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_plugin_data_dir(plugins_dir: &Path, plugin_id: &str) -> Result<PathBuf> {
    let dir = plugin_data_dir_path(plugins_dir, plugin_id);
    fs::create_dir_all(&dir)
        .with_context(|| format!("could not create plugin data directory {}", dir.display()))?;
    Ok(dir)
}

/// Size of one plugin's data directory for the uninstall confirmation prompt
/// (`pluginDirectories.ts:130-160`). `None` means absent or empty so the caller
/// can skip the prompt entirely.
///
/// Recursive walk, not a hot path. Per-entry `stat` failures (a broken symlink,
/// a raced delete) are skipped without abandoning the walk — legacy added that
/// guard because otherwise one broken link made the whole size lookup fail and
/// the data got deleted without a prompt.
pub fn get_plugin_data_dir_size(
    plugins_dir: &Path,
    plugin_id: &str,
) -> Result<Option<(u64, String)>> {
    let dir = plugin_data_dir_path(plugins_dir, plugin_id);
    let mut bytes = 0u64;
    if let Err(error) = walk_dir_size(&dir, &mut bytes) {
        if is_fs_inaccessible(&error) {
            return Ok(None);
        }
        return Err(error)
            .with_context(|| format!("could not measure plugin data dir {}", dir.display()));
    }
    if bytes == 0 {
        return Ok(None);
    }
    Ok(Some((bytes, crate::mcp::format_file_size(bytes as usize))))
}

fn walk_dir_size(path: &Path, bytes: &mut u64) -> std::io::Result<()> {
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let full = entry.path();
        if entry.file_type()?.is_dir() {
            walk_dir_size(&full, bytes)?;
            continue;
        }
        // Per-entry catch: a broken symlink makes stat() throw ENOENT.
        // Without this, one broken link bubbles to the outer catch, the size
        // comes back null, the prompt is skipped, and the data is deleted.
        if let Ok(metadata) = fs::metadata(&full) {
            *bytes += metadata.len();
        }
    }
    Ok(())
}

/// `isFsInaccessible` (`errors.ts:186-195`): `ENOENT`, `EACCES`, `EPERM`,
/// `ENOTDIR`, `ELOOP`. The first three map onto `ErrorKind` on every platform;
/// `EPERM` and `ELOOP` arrive as `Uncategorized` on unix, so their raw codes are
/// the backstop. Anything else propagates, as legacy's `throw e` does.
fn is_fs_inaccessible(error: &std::io::Error) -> bool {
    if matches!(
        error.kind(),
        std::io::ErrorKind::NotFound
            | std::io::ErrorKind::PermissionDenied
            | std::io::ErrorKind::NotADirectory
    ) {
        return true;
    }
    // EPERM = 1 on unix and Windows; ELOOP = 40 (Linux) / 62 (macOS, FreeBSD).
    matches!(error.raw_os_error(), Some(1 | 40 | 62))
}

/// `deletePluginDataDir` (`pluginDirectories.ts:168-178`): best-effort cleanup
/// on last-scope uninstall. Legacy logs a warning and never throws, because the
/// uninstall itself already succeeded — so the failure text is *returned* to the
/// caller for display rather than swallowed here. `None` means deleted (or
/// nothing to delete); `Some(message)` is the legacy warn line.
pub fn delete_plugin_data_dir(plugins_dir: &Path, plugin_id: &str) -> Option<String> {
    let dir = plugin_data_dir_path(plugins_dir, plugin_id);
    match remove_tree(&dir) {
        Ok(()) => None,
        Err(error) => Some(format!(
            "Failed to delete plugin data dir {}: {}",
            dir.display(),
            error
        )),
    }
}

/// `rm(path, { recursive: true, force: true })` — a missing path is success.
///
/// Node's `rm` with `recursive` also unlinks a plain file, and two callers
/// depend on that: the `{name}.json` cache entry of a `url` marketplace is a
/// file, and `materialize_marketplace_source` clears that entry before the
/// atomic rename. Treating a file as a removal failure would have made a second
/// materialization of the same `url` marketplace impossible.
fn remove_tree(path: &Path) -> Result<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(directory_error) => {
            // Not a directory (or a directory we could not recurse into): try
            // the file removal `rm` would have performed. If that also fails the
            // caller gets the original directory error, which names the path.
            match fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(_) => Err(directory_error)
                    .with_context(|| format!("could not remove {}", path.display())),
            }
        }
    }
}

// ===========================================================================
// orphaned version lifecycle — src/utils/plugins/cacheUtils.ts
// ===========================================================================

/// `ORPHANED_AT_FILENAME` (`cacheUtils.ts:23`).
pub const ORPHANED_AT_FILENAME: &str = ".orphaned_at";
/// `CLEANUP_AGE_MS` (`cacheUtils.ts:24`) — 7 days, in milliseconds.
pub const CLEANUP_AGE_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// `getOrphanedAtPath` (`cacheUtils.ts:118-120`).
pub fn orphaned_at_path(version_path: &Path) -> PathBuf {
    version_path.join(ORPHANED_AT_FILENAME)
}

/// Milliseconds since the Unix epoch, matching the resolution of
/// `Date.now()` (`cacheUtils.ts:60`, `cacheUtils.ts:87`).
pub fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or_default()
}

/// `markPluginVersionOrphaned` (`cacheUtils.ts:56-64`). Called when a plugin is
/// uninstalled or updated to a new version. Writes the current millisecond
/// timestamp as the file body, but note that age is judged from the marker's
/// *mtime*, not its content (`cacheUtils.ts:157`). Legacy swallows a failed
/// write into a debug log line; that line is returned so the caller can surface
/// it instead of reporting a silent success.
pub fn mark_plugin_version_orphaned(version_path: &Path, now_ms: u64) -> Option<String> {
    match fs::write(orphaned_at_path(version_path), now_ms.to_string()) {
        Ok(()) => None,
        Err(error) => Some(format!(
            "Failed to write .orphaned_at: {}: {}",
            version_path.display(),
            error
        )),
    }
}

/// `markPluginVersionOrphaned` at the current time.
pub fn mark_plugin_version_orphaned_now(version_path: &Path) -> Option<String> {
    mark_plugin_version_orphaned(version_path, now_millis())
}

/// `processOrphanedPluginVersion` (`cacheUtils.ts:149-177`).
fn process_orphaned_plugin_version(
    version_path: &Path,
    now_ms: u64,
    notes: &mut Vec<String>,
    stamped: &mut Vec<PathBuf>,
    deleted: &mut Vec<PathBuf>,
) {
    let marker = orphaned_at_path(version_path);
    let orphaned_at = match fs::metadata(&marker) {
        Ok(metadata) => match metadata.modified() {
            Ok(time) => match time.duration_since(std::time::UNIX_EPOCH) {
                Ok(elapsed) => elapsed.as_millis() as u64,
                Err(_) => {
                    // Pre-epoch mtime. Legacy computes `now - mtimeMs` with a
                    // negative marker age, which always exceeds the 7-day
                    // window, so it deletes; 0 reproduces that outcome exactly
                    // instead of skipping silently.
                    0
                }
            },
            Err(error) => {
                notes.push(format!(
                    "Failed to stat orphaned marker: {}: {}",
                    version_path.display(),
                    error
                ));
                return;
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // No marker: stamp one (handles old versions and manual edits) and
            // leave the directory for a later sweep.
            if let Some(note) = mark_plugin_version_orphaned(version_path, now_ms) {
                notes.push(note);
            }
            stamped.push(version_path.to_path_buf());
            return;
        }
        Err(error) => {
            notes.push(format!(
                "Failed to stat orphaned marker: {}: {}",
                version_path.display(),
                error
            ));
            return;
        }
    };

    if now_ms.saturating_sub(orphaned_at) > CLEANUP_AGE_MS {
        match remove_tree(version_path) {
            Ok(()) => deleted.push(version_path.to_path_buf()),
            Err(error) => notes.push(format!(
                "Failed to delete orphaned version: {}: {}",
                version_path.display(),
                error
            )),
        }
    }
}

/// `readSubdirs` (`cacheUtils.ts:189-196`): directory names only, in
/// `readdir` order; every failure (missing, unreadable, not a directory)
/// yields an empty list, exactly as legacy's blanket `catch`.
fn read_subdirs(dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
        .collect()
}

/// `removeIfEmpty` (`cacheUtils.ts:179-187`). "Empty" means *no
/// subdirectories*, so a directory holding only loose files (including a
/// leftover `.orphaned_at`) is still removed — that is legacy behavior, and it
/// is why zip-cache mode has to skip the whole sweep.
fn remove_if_empty(dir: &Path, notes: &mut Vec<String>) -> bool {
    if !read_subdirs(dir).is_empty() {
        return false;
    }
    match remove_tree(dir) {
        Ok(()) => true,
        Err(error) => {
            notes.push(format!(
                "Failed to remove empty dir: {}: {}",
                dir.display(),
                error
            ));
            false
        }
    }
}

/// What one orphan sweep did. Legacy returns nothing and logs; the report is
/// the Rust-side equivalent so a caller can print it and a test can assert it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OrphanCleanupReport {
    /// True when the sweep returned early because the cache holds `.zip` files
    /// instead of directories (`cacheUtils.ts:78-80`).
    pub skipped_zip_cache: bool,
    /// True when `installed_plugins.json` could not be read, so both passes
    /// were abandoned (`cacheUtils.ts:83`).
    pub skipped_no_installed_state: bool,
    /// Markers deleted from installed versions (Pass 1).
    pub unmarked: Vec<PathBuf>,
    /// Orphans that had no marker and were stamped this run (Pass 2).
    pub stamped: Vec<PathBuf>,
    /// Orphans older than [`CLEANUP_AGE_MS`] and deleted (Pass 2).
    pub deleted: Vec<PathBuf>,
    /// Empty plugin/marketplace directories removed.
    pub removed_empty_dirs: Vec<PathBuf>,
    /// Debug/warning lines legacy would have logged.
    pub notes: Vec<String>,
}

/// `cleanupOrphanedPluginVersionsInBackground` (`cacheUtils.ts:74-116`),
/// parameterised so the clock and the on-disk state are testable.
///
/// Pass 1 removes `.orphaned_at` from every installed version path (a plugin
/// reinstalled after being orphaned must not keep its stale marker).
/// Pass 2 walks `cache/<marketplace>/<plugin>/<version>`; anything not in the
/// installed set gets a marker if it has none, and is deleted once that marker
/// is more than 7 days old. Afterwards, plugin and marketplace directories with
/// no remaining version subdirectories are removed.
///
/// The whole body is guarded, matching legacy's outer `try`/`catch`
/// (`cacheUtils.ts:113-115`): failures become [`OrphanCleanupReport::notes`]
/// rather than an error, because this runs detached from startup.
pub fn cleanup_orphaned_plugin_versions(
    env: &PluginDirEnv,
    config_root: &Path,
    installed: &InstalledPlugins,
    now_ms: u64,
) -> OrphanCleanupReport {
    let mut report = OrphanCleanupReport::default();
    if env.zip_cache_enabled() {
        report.skipped_zip_cache = true;
        return report;
    }
    let plugins_dir = match env.try_plugins_directory(config_root) {
        Ok(dir) => dir,
        Err(error) => {
            report
                .notes
                .push(format!("Plugin cache cleanup failed: {error}"));
            return report;
        }
    };
    let cache_path = plugins_dir.join(PLUGIN_CACHE_SUBDIR);
    let installed_versions: BTreeSet<PathBuf> = installed
        .plugins
        .values()
        .flatten()
        .map(|entry| entry.install_path.clone())
        .collect();

    // Pass 1: drop stale markers from installed versions.
    for path in &installed_versions {
        let marker = orphaned_at_path(path);
        match fs::remove_file(&marker) {
            Ok(()) => report.unmarked.push(path.clone()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => report.notes.push(format!(
                "Failed to remove .orphaned_at: {}: {}",
                path.display(),
                error
            )),
        }
    }

    // Pass 2: every cached version that is not installed is an orphan.
    for marketplace in read_subdirs(&cache_path) {
        let marketplace_path = cache_path.join(&marketplace);
        for plugin in read_subdirs(&marketplace_path) {
            let plugin_path = marketplace_path.join(&plugin);
            for version in read_subdirs(&plugin_path) {
                let version_path = plugin_path.join(&version);
                if installed_versions.contains(&version_path) {
                    continue;
                }
                process_orphaned_plugin_version(
                    &version_path,
                    now_ms,
                    &mut report.notes,
                    &mut report.stamped,
                    &mut report.deleted,
                );
            }
            remove_if_empty(&plugin_path, &mut report.notes);
            if !plugin_path.exists() {
                report.removed_empty_dirs.push(plugin_path);
            }
        }
        remove_if_empty(&marketplace_path, &mut report.notes);
        if !marketplace_path.exists() {
            report.removed_empty_dirs.push(marketplace_path);
        }
    }
    report
}
/// `cleanupOrphanedPluginVersionsInBackground()` on the live environment:
/// reads `installed_plugins.json` the way `getInstalledVersionPaths`
/// (`cacheUtils.ts:133-147`) does and skips the sweep when that read fails.
pub fn cleanup_orphaned_plugin_versions_from_env(config_root: &Path) -> OrphanCleanupReport {
    cleanup_orphaned_plugin_versions_from_env_at(config_root, now_millis())
}

/// Same, with the clock supplied (tests need a deterministic `now`).
pub fn cleanup_orphaned_plugin_versions_from_env_at(
    config_root: &Path,
    now_ms: u64,
) -> OrphanCleanupReport {
    let env = PluginDirEnv::from_env();
    let installed = match load_installed_plugins(config_root) {
        Ok(installed) => installed,
        Err(error) => {
            let mut report = OrphanCleanupReport::default();
            report.skipped_no_installed_state = true;
            report
                .notes
                .push(format!("Failed to load installed plugins: {error}"));
            return report;
        }
    };
    cleanup_orphaned_plugin_versions(&env, config_root, &installed, now_ms)
}

// ===========================================================================
// cache invalidation orchestration — cacheUtils.ts:26-50
// ===========================================================================

/// `clearAllCaches` (`cacheUtils.ts:44-50`) in the Rust process.
///
/// Legacy fans this out to nine memoized caches across eight modules
/// (`clearPluginCache`, `clearPluginCommandCache`, `clearPluginAgentCache`,
/// `clearPluginHookCache`, `pruneRemovedPluginHooks`, `clearPluginOptionsCache`,
/// `clearPluginOutputStyleCache`, `clearAllOutputStylesCache`,
/// `clearCommandsCache`, `clearAgentDefinitionsCache`, `clearPromptCache`,
/// `resetSentSkillNames`). The Rust CLI has no memoized plugin/command/agent/
/// prompt loader to invalidate — `discover`, `load_plugin_mcp_servers`,
/// `load_plugin_hooks`, `plugin_skills` and `bundled_skill_document` all read
/// from disk on every call — so the only state a legacy cache sweep resets in
/// this binary is the plugin hook set a session is holding. Dropping that
/// here is what makes "uninstalled plugins stop firing immediately"
/// (`cacheUtils.ts:31-38`, gh-36995) observable instead of waiting for a
/// reload. Hooks from newly-enabled plugins are deliberately NOT added: like
/// commands, agents and MCP they wait for `/reload-plugins`.
pub fn clear_plugin_hook_state(hooks: &mut crate::hooks::ProcessHooks) {
    *hooks = crate::hooks::ProcessHooks::new();
}

// ===========================================================================
// plugin activation — cachePluginSettings + loadPluginHooks
// ===========================================================================

/// Process-wide plugin settings base — the twin of legacy's module-level
/// `pluginSettingsBase` written by `setPluginSettingsBase`
/// (`pluginLoader.ts:3281-3283`) and dropped by `clearPluginSettingsBase`
/// (`clearPluginCache`, `pluginLoader.ts:3233-3241`).
///
/// `None` is legacy's `undefined` ("no plugin contributed settings") and is
/// deliberately distinct from an empty record: only a non-empty base busts the
/// session settings cache (`pluginLoader.ts:3284-3294`), which is the startup
/// perf win the legacy comment measures.
fn plugin_settings_base_cell() -> &'static std::sync::Mutex<Option<Value>> {
    static BASE: std::sync::OnceLock<std::sync::Mutex<Option<Value>>> = std::sync::OnceLock::new();
    BASE.get_or_init(|| std::sync::Mutex::new(None))
}

/// `getPluginSettingsBase`: the base layer the settings cascade starts from.
///
/// This is the *only* way a plugin's `settings.agent` becomes effective: the
/// cascade takes the document as the `plugin_base` argument of
/// [`crate::config::load_settings_with_errors`], which merges it before every
/// enabled source — legacy's lowest-priority plugin layer. A caller that passes
/// `None` there while this returns `Some` is exactly the measured gap: the
/// setting is merged and then thrown away.
pub fn plugin_settings_base() -> Option<Value> {
    plugin_settings_base_cell()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// `setPluginSettingsBase` plus the cache bust legacy performs only for a
/// non-empty merged record (`pluginLoader.ts:3281-3294`).
fn set_plugin_settings_base(settings: Option<Value>) {
    let cache_bust = settings
        .as_ref()
        .and_then(Value::as_object)
        .is_some_and(|entries| !entries.is_empty());
    *plugin_settings_base_cell()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = settings;
    if cache_bust {
        // A session result that already folded in the old base must not survive
        // the swap. The common case — no plugins, or plugins without settings —
        // deliberately skips this (`pluginLoader.ts:3284-3288`).
        crate::config::reset_settings_cache();
    }
}

/// `clearPluginSettingsBase` (`clearPluginCache`, `pluginLoader.ts:3233-3241`):
/// drop the base so a plugin that was uninstalled stops contributing.
pub fn clear_plugin_settings_base() {
    set_plugin_settings_base(None);
}

/// `cachePluginSettings` (`pluginLoader.ts:3281-3295`, called from
/// `loadAllPlugins` step 3 at `:3203-3204`): merge every loaded plugin's
/// allowlisted settings into the base layer and publish it.
///
/// Legacy merges only `enabledPlugins`; the descriptor slice this takes is the
/// caller's enabled set, so the filter stays at the call site that knows it.
pub fn cache_plugin_settings(descriptors: &[PluginDescriptor]) -> Option<Value> {
    let settings = merge_plugin_settings(descriptors);
    set_plugin_settings_base(settings.clone());
    settings
}

/// What one plugin load pass contributes to a session: the discovery report
/// (diagnostics included), the merged settings base, and the hooks the pass
/// contributes.
pub struct PluginPass {
    pub report: DiscoveryReport,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub settings: Option<Value>,
    pub hooks: crate::hooks::ProcessHooks,
}

/// [`load_plugin_hooks`] over a whole plugin set, in discovery order — the loop
/// `loadPluginHooks` runs over `enabled` (`loadPluginHooks.ts:124-136`).
fn plugin_pass_hooks(descriptors: &[PluginDescriptor]) -> Result<crate::hooks::ProcessHooks> {
    let mut hooks = crate::hooks::ProcessHooks::new();
    for descriptor in descriptors {
        hooks.extend(&load_plugin_hooks(descriptor)?);
    }
    Ok(hooks)
}

/// The plugin **load** path: `loadAllPlugins` step 3 (`cachePluginSettings`,
/// `pluginLoader.ts:3203-3204`) followed by `loadPluginHooks`
/// (`loadPluginHooks.ts:91-148`).
///
/// The order is legacy's and it is observable. `cachePluginSettings` runs while
/// `loadAllPlugins` resolves — before any hook is read — so `settings.agent` is
/// already the effective base when the hook set is resolved, and the published
/// base is what the session settings cascade reads next. Publishing first is
/// also why a hook failure here leaves the base set: legacy has already cached
/// it by the time `loadPluginHooks` throws.
///
/// A caller adopting this replaces its per-plugin `load_plugin_hooks` loop with
/// one pass and passes [`plugin_settings_base`] as the settings cascade's plugin
/// layer.
pub fn load_plugin_pass(directories: &[PathBuf]) -> Result<PluginPass> {
    let report = discover(directories);
    let settings = cache_plugin_settings(&report.plugins);
    let hooks = plugin_pass_hooks(&report.plugins)?;
    Ok(PluginPass {
        report,
        settings,
        hooks,
    })
}

/// The plugin **reload** path: `clearPluginCache` (`pluginLoader.ts:3225-3243`)
/// then the load pair, with legacy's clear-then-register hook swap
/// (`loadPluginHooks.ts:138-148`).
///
/// `plugin_hooks` must be the plugin half of the session's hook registry — the
/// accumulator a caller feeds plugin hooks into, not the merged settings-hooks
/// registry. That is what makes [`clear_plugin_hook_state`] the right clear: it
/// is `clearRegisteredPluginHooks` (`state.ts:1446-1461`) at this granularity,
/// dropping only what plugins registered.
///
/// The clear happens **after** the fresh set is known good, so a plugin whose
/// hooks no longer parse leaves the previous registrations working instead of
/// wiping them — the atomic swap legacy documents at `loadPluginHooks.ts:138-148`
/// (gh-29767: a non-atomic pair silently lost plugin `Stop` hooks). Without this
/// clear, `/reload-plugins` keeps every previously registered plugin hook and
/// re-registers the new set on top, so an uninstalled or edited plugin's hooks
/// fire forever.
///
/// Both halves of the swap are atomic together: the previous base and the
/// previous hook set stay live until [`load_plugin_pass`] succeeds. Legacy only
/// publishes a base once `loadAllPlugins` resolves (`cachePluginSettings`,
/// `pluginLoader.ts:3281-3295`; the cell itself is `settingsCache.ts:66-80`),
/// and a failed reload only feeds `error_count` while the previously applied
/// plugin state stays live (`refresh.ts:147-161`: "a failure doesn't lose the
/// plugin/command/agent data above"; the hook half is
/// `loadPluginHooks.ts:138-148`). An `Err` here is therefore a no-op for the
/// session: it never drops `settings.agent` and never hands a broken pass to a
/// caller that rebuilds state from it.
pub fn reload_plugin_pass(
    directories: &[PathBuf],
    plugin_hooks: &mut crate::hooks::ProcessHooks,
) -> Result<PluginPass> {
    // `clearPluginCache` drops the base first, so a plugin that disappeared or
    // lost its `settings.json` cannot keep contributing `settings.agent`. The
    // base that was live before the sweep is kept aside because
    // `load_plugin_pass` publishes the fresh one *before* it reads a hook — a
    // hook failure would otherwise leave this pass's base live and drop
    // `settings.agent` for the rest of the session.
    let previous_base = plugin_settings_base();
    clear_plugin_settings_base();
    let mut pass = match load_plugin_pass(directories) {
        Ok(pass) => pass,
        Err(error) => {
            set_plugin_settings_base(previous_base);
            return Err(error);
        }
    };
    clear_plugin_hook_state(plugin_hooks);
    plugin_hooks.extend(&pass.hooks);
    pass.hooks = plugin_hooks.clone();
    Ok(pass)
}

// ===========================================================================
// marketplace input parsing — parseMarketplaceInput.ts
// ===========================================================================

/// One recognized marketplace source, mirroring `MarketplaceSourceSchema`'s
/// discriminated union (`schemas.ts:906-976`).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum MarketplaceSourceInput {
    /// `{ source: 'git', url, ref? }`
    Git {
        url: String,
        git_ref: Option<String>,
    },
    /// `{ source: 'url', url }` — the `ref` fragment is dropped, as legacy
    /// returns only `urlWithoutFragment` on this arm (`parseMarketplaceInput.ts:103`).
    Url { url: String },
    /// `{ source: 'file', path }`
    File { path: PathBuf },
    /// `{ source: 'directory', path }`
    Directory { path: PathBuf },
    /// `{ source: 'github', repo, ref? }`
    Github {
        repo: String,
        git_ref: Option<String>,
    },
}

/// The three-way result legacy encodes as `MarketplaceSource | { error } |
/// null`: an unrecognized input is [`None`] from
/// [`parse_marketplace_input`], a recognized-but-invalid local path is
/// [`MarketplaceInput::Error`], and a usable source is
/// [`MarketplaceInput::Source`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum MarketplaceInput {
    Source(MarketplaceSourceInput),
    Error(String),
}

/// Port of `parseMarketplaceInput` (`parseMarketplaceInput.ts:36-172`).
///
/// Order matters and is preserved verbatim: git-SSH shape, HTTP(S) URLs,
/// Windows-aware local paths, then `owner/repo` shorthand. `None` means
/// "format unrecognized" (legacy's `null`), which is deliberately distinct
/// from [`MarketplaceInput::Error`] — only the local-path arm stats the
/// filesystem and can produce an error message.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn parse_marketplace_input(input: &str) -> Option<MarketplaceInput> {
    let trimmed = input.trim();
    if let Some((url, git_ref)) = ssh_marketplace_source(trimmed) {
        return Some(MarketplaceInput::Source(MarketplaceSourceInput::Git {
            url,
            git_ref,
        }));
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return Some(url_marketplace_source(trimmed));
    }
    let windows_path = trimmed.starts_with(".\\") || trimmed.starts_with("..\\") || {
        let bytes = trimmed.as_bytes();
        bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'/' | b'\\')
    };
    if trimmed.starts_with("./")
        || trimmed.starts_with("../")
        || trimmed.starts_with('/')
        || trimmed.starts_with('~')
        || windows_path
    {
        return Some(local_marketplace_source(trimmed));
    }
    if trimmed.contains('/') && !trimmed.starts_with('@') {
        if trimmed.contains(':') {
            return None;
        }
        let split = trimmed.find(['#', '@']);
        let (repo, git_ref) = match split {
            Some(index) if index + 1 < trimmed.len() => (
                trimmed[..index].to_owned(),
                Some(trimmed[index + 1..].to_owned()),
            ),
            _ => (trimmed.to_owned(), None),
        };
        return Some(MarketplaceInput::Source(MarketplaceSourceInput::Github {
            repo,
            git_ref,
        }));
    }
    None
}

/// `user@host:path(#ref)?` — any username matching `[a-zA-Z0-9._-]+`
/// (`parseMarketplaceInput.ts:52-65`), which covers GitHub Enterprise
/// certificate identities and self-hosted hosts.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn ssh_marketplace_source(trimmed: &str) -> Option<(String, Option<String>)> {
    let (body, git_ref) = match trimmed.split_once('#') {
        Some((body, reference)) => (body, Some(reference.to_owned())),
        None => (trimmed, None),
    };
    let (user_host, path) = body.split_once(':')?;
    // The path may contain further colons: legacy's `.+` after the first
    // separator matches them (`parseMarketplaceInput.ts:57`).
    if path.is_empty() {
        return None;
    }
    let (user, host) = user_host.split_once('@')?;
    if user.is_empty()
        || host.is_empty()
        || !user
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return None;
    }
    Some((body.to_owned(), git_ref))
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn url_marketplace_source(trimmed: &str) -> MarketplaceInput {
    let (url, git_ref) = match trimmed.split_once('#') {
        Some((url, reference)) => (url, Some(reference.to_owned())),
        None => (trimmed, None),
    };
    // `.git` suffix or Azure DevOps `/_git/` means "clone, do not fetch JSON"
    // (`parseMarketplaceInput.ts:77-89`, gh-31256 / CC-299).
    if url.ends_with(".git") || url.contains("/_git/") {
        return MarketplaceInput::Source(MarketplaceSourceInput::Git {
            url: url.to_owned(),
            git_ref,
        });
    }
    let host = url_hostname(url);
    if let Some(host) = host.as_deref()
        && (host == "github.com" || host == "www.github.com")
        && let Some(repo) = github_repo_from_url(url)
    {
        // `URL` lowercases the hostname, so the comparison is case-sensitive
        // after parsing; the path itself is not case-folded.
        debug_assert!(!repo.is_empty());
        let git_url = if url.ends_with(".git") {
            url.to_owned()
        } else {
            format!("{url}.git")
        };
        return MarketplaceInput::Source(MarketplaceSourceInput::Git {
            url: git_url,
            git_ref,
        });
    }
    MarketplaceInput::Source(MarketplaceSourceInput::Url {
        url: url.to_owned(),
    })
}

/// `new URL(url).hostname`: authority with userinfo and port removed,
/// lowercased (WHATWG URL property).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn url_hostname(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = host_port.split(':').next()?;
    if host.is_empty() {
        return None;
    }
    Some(host.to_ascii_lowercase())
}

/// `url.pathname.match(/^\/([^/]+\/[^/]+?)(\/|\.git|$)/)` — the first two path
/// segments, with a `.git` suffix stripped off the second.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn github_repo_from_url(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let slash = rest.find('/')?;
    let path = &rest[slash..];
    let path = path.split(['?', '#']).next().unwrap_or(path);
    let mut segments = path.trim_start_matches('/').split('/');
    let owner = segments.next().filter(|segment| !segment.is_empty())?;
    let repo = segments.next().filter(|segment| !segment.is_empty())?;
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    if repo.is_empty() {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn local_marketplace_source(trimmed: &str) -> MarketplaceInput {
    let expanded = if let Some(rest) = trimmed.strip_prefix('~') {
        match crate::config::home_dir() {
            Some(home) => format!("{}{rest}", home.to_string_lossy()),
            None => trimmed.to_owned(),
        }
    } else {
        trimmed.to_owned()
    };
    let path = resolve_lexical(Path::new(&expanded));
    let metadata = match fs::metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) => {
            // `isENOENT` is the only code with a dedicated message; every other
            // failure keeps the path and the OS error (legacy appends the
            // errno code, which Rust does not expose portably).
            let message = if error.kind() == std::io::ErrorKind::NotFound {
                format!("Path does not exist: {}", path.display())
            } else {
                format!("Cannot access path: {} ({error})", path.display())
            };
            return MarketplaceInput::Error(message);
        }
    };
    if metadata.is_file() {
        if path.to_string_lossy().ends_with(".json") {
            MarketplaceInput::Source(MarketplaceSourceInput::File { path })
        } else {
            MarketplaceInput::Error(format!(
                "File path must point to a .json file (marketplace.json), but got: {}",
                path.display()
            ))
        }
    } else if metadata.is_dir() {
        MarketplaceInput::Source(MarketplaceSourceInput::Directory { path })
    } else {
        MarketplaceInput::Error(format!(
            "Path is neither a file nor a directory: {}",
            path.display()
        ))
    }
}

/// `path.resolve` without filesystem access: make absolute against the cwd,
/// then fold `.` and `..` lexically (symlinks are not resolved, matching
/// Node's `resolve`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn resolve_lexical(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

// ===========================================================================
// plugin versioning paths — pluginVersioning.ts
// ===========================================================================

/// `getVersionFromPath` (`pluginVersioning.ts:116-143`): `.../plugins/cache/
/// {marketplace}/{plugin}/{version}` → `{version}`.
///
/// The split is on `/` verbatim, exactly like legacy's
/// `installPath.split('/')`. That is observable on Windows: a path stored with
/// backslashes has no `plugins/cache` pair to find and returns `None`, which is
/// what the TypeScript returns for the same input. Legacy exports this helper
/// with no in-tree consumer; the twin exists so a future Windows caller cannot
/// silently disagree with the reference implementation.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn get_version_from_path(install_path: &Path) -> Option<String> {
    let text = install_path.to_string_lossy();
    let parts = text
        .split('/')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    let cache_index = parts
        .windows(2)
        .position(|pair| pair[0] == "plugins" && pair[1] == "cache")?
        + 1;
    let after_cache = &parts[cache_index + 1..];
    if after_cache.len() < 3 {
        return None;
    }
    let version = after_cache[2];
    (!version.is_empty()).then(|| version.to_owned())
}

/// `isVersionedPath` (`pluginVersioning.ts:150-152`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_versioned_path(path: &Path) -> bool {
    get_version_from_path(path).is_some()
}

// ===========================================================================
// plugin lifecycle policy — pluginPolicy.ts / managedPlugins.ts /
// pluginBlocklist.ts
// ===========================================================================

/// `isPluginBlockedByPolicy` (`pluginPolicy.ts:17-20`): a managed-settings
/// `enabledPlugins[pluginId] === false` blocks install and enable at every
/// scope. `policy_settings` is the document
/// `getSettingsForSource('policySettings')` returns.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_plugin_blocked_by_policy(policy_settings: Option<&Value>, plugin_id: &str) -> bool {
    policy_settings
        .and_then(|settings| settings.get("enabledPlugins"))
        .and_then(Value::as_object)
        .and_then(|enabled| enabled.get(plugin_id))
        .is_some_and(|value| value.as_bool() == Some(false))
}

/// [`is_plugin_blocked_by_policy`] against the live policy chain
/// (`config.rs::settings_for_source` for `policySettings`, first source wins).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_plugin_blocked_by_policy_in(
    paths: &crate::config::SettingsPaths,
    plugin_id: &str,
) -> bool {
    let policy = crate::config::settings_for_source(
        paths,
        crate::config::SettingSource::Policy,
        &crate::config::local_policy_sources(paths),
    );
    is_plugin_blocked_by_policy(policy.as_ref(), plugin_id)
}

/// `getManagedPluginNames` (`managedPlugins.ts:8-30`): the plugin *names*
/// (not ids) with a boolean `enabledPlugins` entry in managed settings.
/// `None` when the policy declares no plugin entries at all.
///
/// Only `name@marketplace` boolean keys are protected; array-valued
/// `owner/repo` forms are not (`:19-27`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn managed_plugin_names(policy_settings: Option<&Value>) -> Option<BTreeSet<String>> {
    let enabled = policy_settings?.get("enabledPlugins")?.as_object()?;
    let mut names = BTreeSet::new();
    for (plugin_id, value) in enabled {
        if !value.is_boolean() || !plugin_id.contains('@') {
            continue;
        }
        if let Some(name) = plugin_id.split('@').next().filter(|name| !name.is_empty()) {
            names.insert(name.to_owned());
        }
    }
    (!names.is_empty()).then_some(names)
}

/// `detectDelistedPlugins` (`pluginBlocklist.ts:34-51`): installed ids from
/// `marketplace_name` that the marketplace manifest no longer lists.
///
/// Legacy iterates the `installedPlugins.plugins` object in insertion order;
/// [`InstalledPlugins`] keeps a `BTreeMap`, so the result is ordered by id.
/// Callers consume the set, not the order.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn detect_delisted_plugins(
    installed: &InstalledPlugins,
    manifest: &MarketplaceManifest,
    marketplace_name: &str,
) -> Vec<String> {
    let listed = manifest
        .plugins
        .iter()
        .map(|plugin| plugin.name.as_str())
        .collect::<BTreeSet<_>>();
    let suffix = format!("@{marketplace_name}");
    let mut delisted = Vec::new();
    for plugin_id in installed.plugins.keys() {
        let Some(plugin_name) = plugin_id.strip_suffix(&suffix) else {
            continue;
        };
        if !listed.contains(plugin_name) {
            delisted.push(plugin_id.clone());
        }
    }
    delisted
}

// ===========================================================================
// git availability — gitAvailability.ts
// ===========================================================================

/// Process-wide memo for [`check_git_available`], the twin of legacy's
/// `memoize`d `checkGitAvailable` (`gitAvailability.ts:43-45`). `None` means
/// "not probed yet"; `Some(false)` is also what [`mark_git_unavailable`]
/// installs for the rest of the session.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn git_availability_cache() -> &'static std::sync::Mutex<Option<bool>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Option<bool>>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(None))
}

/// `checkGitAvailable` (`gitAvailability.ts:43-45`): PATH lookup only, never
/// executes `git`, memoized for the process.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn check_git_available() -> bool {
    let mut cache = git_availability_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(available) = *cache {
        return available;
    }
    let available = command_on_path("git");
    *cache = Some(available);
    available
}

/// `markGitUnavailable` (`gitAvailability.ts:56-58`): force the memoized
/// answer to `false` after an exec-time failure the PATH probe cannot see.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn mark_git_unavailable() {
    *git_availability_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(false);
}

/// `clearGitAvailabilityCache` (`gitAvailability.ts:63-65`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn clear_git_availability_cache() {
    *git_availability_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

// ===========================================================================
// LSP plugin recommendations — lspRecommendation.ts
// ===========================================================================

/// `LspInfo` (`lspRecommendation.ts:46-49`): the extensions and command an
/// inline `lspServers` declaration advertises.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct LspPluginLspInfo {
    pub extensions: BTreeSet<String>,
    pub command: String,
}

/// `extractLspInfoFromManifest` (`lspRecommendation.ts:63-109`).
///
/// Only *inline* server records are readable before installation: a string
/// path refers to a file inside the plugin and is skipped, and array entries
/// that are strings are skipped individually (`:79-88`). Extensions are
/// collected from every server record's `extensionToLanguage` keys, lowercased;
/// the command is the first string `command` found. A declaration without both
/// a command and at least one extension yields `None`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn extract_lsp_info_from_manifest(lsp_servers: Option<&Value>) -> Option<LspPluginLspInfo> {
    let lsp_servers = lsp_servers?;
    match lsp_servers {
        Value::String(_) => None,
        Value::Array(items) => items
            .iter()
            .filter_map(|item| item.as_object())
            .find_map(extract_lsp_info_from_server_records),
        Value::Object(records) => extract_lsp_info_from_server_records(records),
        _ => None,
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn extract_lsp_info_from_server_records(
    records: &serde_json::Map<String, Value>,
) -> Option<LspPluginLspInfo> {
    let mut extensions = BTreeSet::new();
    let mut command: Option<String> = None;
    for config in records.values() {
        let Some(config) = config.as_object() else {
            continue;
        };
        if command.is_none()
            && let Some(found) = config.get("command").and_then(Value::as_str)
        {
            command = Some(found.to_owned());
        }
        if let Some(mapping) = config.get("extensionToLanguage").and_then(Value::as_object) {
            for extension in mapping.keys() {
                extensions.insert(extension.to_lowercase());
            }
        }
    }
    let command = command?;
    if extensions.is_empty() {
        return None;
    }
    Some(LspPluginLspInfo {
        extensions,
        command,
    })
}

// ===========================================================================
// plugin fetch telemetry — fetchTelemetry.ts
// ===========================================================================

/// `OFFICIAL_MARKETPLACE_NAME` (`officialMarketplace.ts:17`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const OFFICIAL_MARKETPLACE_NAME: &str = "claude-plugins-official";

/// The event `logPluginFetch` reports (`fetchTelemetry.ts:92`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const PLUGIN_FETCH_EVENT_NAME: &str = "tengu_plugin_remote_fetch";

/// `PluginFetchSource` (`fetchTelemetry.ts:20-26`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum PluginFetchSource {
    InstallCounts,
    MarketplaceClone,
    MarketplacePull,
    MarketplaceUrl,
    PluginClone,
    Mcpb,
}

impl PluginFetchSource {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InstallCounts => "install_counts",
            Self::MarketplaceClone => "marketplace_clone",
            Self::MarketplacePull => "marketplace_pull",
            Self::MarketplaceUrl => "marketplace_url",
            Self::PluginClone => "plugin_clone",
            Self::Mcpb => "mcpb",
        }
    }
}

/// `PluginFetchOutcome` (`fetchTelemetry.ts:28`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum PluginFetchOutcome {
    Success,
    Failure,
    CacheHit,
}

impl PluginFetchOutcome {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failure => "failure",
            Self::CacheHit => "cache_hit",
        }
    }
}

/// `KNOWN_PUBLIC_HOSTS` (`fetchTelemetry.ts:36-47`): the only hosts reported
/// by name. Everything else is bucketed so internal hostnames never reach
/// telemetry.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const KNOWN_PUBLIC_HOSTS: [&str; 10] = [
    "github.com",
    "raw.githubusercontent.com",
    "objects.githubusercontent.com",
    "gist.githubusercontent.com",
    "gitlab.com",
    "bitbucket.org",
    "codeberg.org",
    "dev.azure.com",
    "ssh.dev.azure.com",
    "storage.googleapis.com",
];

/// The scp-style spec arm of `extractHost` (`fetchTelemetry.ts:56-58`):
/// `/^[^@/]+@([^:/]+):/`. The host may itself contain `@` (the regex's
/// character class only excludes `:` and `/`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn scp_host(url_or_spec: &str) -> Option<&str> {
    let (user, rest) = url_or_spec.split_once('@')?;
    if user.is_empty() || user.contains('/') {
        return None;
    }
    let colon = rest.find(':')?;
    let host = &rest[..colon];
    (!host.is_empty() && !host.contains('/')).then_some(host)
}

/// The subset of `new URL(input).hostname` this telemetry needs, spelled
/// without a URL crate: scheme check, authority up to `/`, `?` or `#`, drop
/// userinfo and port, and keep an IPv6 literal's brackets off the host.
/// Inputs Node rejects (local paths, relative specs) yield `None`; that is the
/// legacy `catch { return 'unknown' }` arm.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn fetch_url_hostname(url_or_spec: &str) -> Option<&str> {
    let (scheme, rest) = url_or_spec.split_once("://")?;
    let mut scheme_chars = scheme.chars();
    if !scheme_chars.next()?.is_ascii_alphabetic()
        || !scheme_chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    if host_port.is_empty() {
        return scheme.eq_ignore_ascii_case("file").then_some("");
    }
    if let Some(bracketed) = host_port.strip_prefix('[') {
        let end = bracketed.find(']')?;
        return Some(&bracketed[..end]);
    }
    Some(host_port.split(':').next().unwrap_or(host_port))
}

/// `extractHost` (`fetchTelemetry.ts:52-69`): a known public host, `other`
/// for a parseable but unlisted host (do not leak private hostnames), or
/// `unknown` for a local path / unparseable spec.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn plugin_fetch_host(url_or_spec: &str) -> String {
    let Some(host) = scp_host(url_or_spec).or_else(|| fetch_url_hostname(url_or_spec)) else {
        return "unknown".to_owned();
    };
    let normalized = host.to_lowercase();
    if KNOWN_PUBLIC_HOSTS.contains(&normalized.as_str()) {
        normalized
    } else {
        "other".to_owned()
    }
}

/// `isOfficialRepo` (`fetchTelemetry.ts:76-78`): a substring test, so it is
/// true for both the GitHub repo and any URL path containing it.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn plugin_fetch_is_official_repo(url_or_spec: &str) -> bool {
    url_or_spec.contains(&format!("anthropics/{OFFICIAL_MARKETPLACE_NAME}"))
}

/// `classifyFetchError` (`fetchTelemetry.ts:107-137`), in the legacy order:
/// DNS before timeout because `gitClone` rewrites DNS failures to include the
/// word "timeout". Matching is case-insensitive substring, like the `/i`
/// regexes it stands in for.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn classify_plugin_fetch_error(error: &str) -> &'static str {
    let message = error.to_lowercase();
    let has_any = |needles: &[&str]| needles.iter().any(|needle| message.contains(needle));
    if has_any(&[
        "enotfound",
        "econnrefused",
        "eai_again",
        "could not resolve host",
        "connection refused",
    ]) {
        return "dns_or_refused";
    }
    if has_any(&["etimedout", "timed out", "timeout"]) {
        return "timeout";
    }
    if has_any(&[
        "econnreset",
        "socket hang up",
        "connection reset by peer",
        "remote end hung up",
    ]) {
        return "conn_reset";
    }
    if has_any(&["403", "401", "authentication", "permission denied"]) {
        return "auth";
    }
    if has_any(&["404", "not found", "repository not found"]) {
        return "not_found";
    }
    if has_any(&["certificate", "ssl", "tls", "unable to get local issuer"]) {
        return "tls";
    }
    if has_any(&["invalid response format", "invalid marketplace schema"]) {
        return "invalid_schema";
    }
    "other"
}

/// `logPluginFetch` (`fetchTelemetry.ts:86-104`): the metadata envelope for
/// [`PLUGIN_FETCH_EVENT_NAME`]. String values are bounded enums or a
/// hostname-only bucket, and `error_kind` is omitted when absent, matching the
/// conditional spread.
///
/// The caller owns the analytics sink: this returns the record to hand to
/// `analytics.rs`, whose `logEvent` twin takes an event name plus metadata.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn plugin_fetch_event(
    source: PluginFetchSource,
    url_or_spec: Option<&str>,
    outcome: PluginFetchOutcome,
    duration_ms: f64,
    error_kind: Option<&str>,
) -> Value {
    let mut event = serde_json::Map::new();
    event.insert("source".into(), source.as_str().into());
    event.insert(
        "host".into(),
        url_or_spec
            .map(plugin_fetch_host)
            .unwrap_or_else(|| "unknown".to_owned())
            .into(),
    );
    event.insert(
        "is_official".into(),
        url_or_spec
            .is_some_and(plugin_fetch_is_official_repo)
            .into(),
    );
    event.insert("outcome".into(), outcome.as_str().into());
    event.insert("duration_ms".into(), (duration_ms.round() as i64).into());
    if let Some(error_kind) = error_kind {
        event.insert("error_kind".into(), error_kind.into());
    }
    Value::Object(event)
}

// ===========================================================================
// plugin startup checks and headless install — performStartupChecks.tsx /
// headlessPluginInstall.ts
// ===========================================================================

/// The pure decision `performStartupChecks` (`performStartupChecks.tsx:27-66`)
/// makes before it hands control to the background installer.
///
/// Legacy logs and returns when the directory is not trusted, so nothing is
/// installed; a changed seed registration clears both caches and flips
/// `plugins.needsRefresh` (the updater is a no-op when it is already set);
/// the background install always starts for a trusted directory. The `catch`
/// around the install only logs, so no failure changes this plan.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct StartupPluginPlan {
    pub install_in_background: bool,
    pub clear_caches: bool,
    pub mark_needs_refresh: bool,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn plan_startup_plugin_checks(
    trusted: bool,
    seed_changed: bool,
    needs_refresh: bool,
) -> StartupPluginPlan {
    if !trusted {
        return StartupPluginPlan::default();
    }
    StartupPluginPlan {
        install_in_background: true,
        clear_caches: seed_changed,
        mark_needs_refresh: seed_changed && !needs_refresh,
    }
}

/// `installPluginsForHeadless`'s metrics (`headlessPluginInstall.ts:103-106`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct HeadlessInstallMetrics {
    pub marketplaces_installed: usize,
    pub delisted_count: usize,
}

/// The observable result of `installPluginsForHeadless`
/// (`headlessPluginInstall.ts:41-197`): whether callers must refresh plugin
/// state, which caches the function cleared, and the analytics metrics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct HeadlessInstallOutcome {
    pub plugins_changed: bool,
    pub clear_marketplaces_cache: bool,
    pub clear_plugin_cache: bool,
    pub metrics: HeadlessInstallMetrics,
}

/// The headless install decision, with the reconciler and delisting work
/// reduced to their counts.
///
/// At the top, a changed seed registration clears both caches and starts
/// `plugins_changed` at `seed_changed` (`headlessPluginInstall.ts:59-66`).
/// A reconcile with no declared marketplaces is skipped; otherwise
/// `installed + updated` is `marketplaces_installed`, clears both caches and
/// sets `plugins_changed` (`:115-152`). Any newly delisted plugin sets
/// `plugins_changed` and clears the plugin cache (`:172-180`). The trailing
/// `catch` returns `false` with the metrics collected so far; callers reach
/// that arm through [`headless_install_error_outcome`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn headless_install_outcome(
    seed_changed: bool,
    declared_marketplaces: usize,
    installed_marketplaces: usize,
    updated_marketplaces: usize,
    delisted_count: usize,
) -> HeadlessInstallOutcome {
    let mut outcome = HeadlessInstallOutcome {
        plugins_changed: seed_changed,
        clear_marketplaces_cache: seed_changed,
        clear_plugin_cache: seed_changed,
        metrics: HeadlessInstallMetrics::default(),
    };
    if declared_marketplaces > 0 {
        let marketplaces_changed = installed_marketplaces + updated_marketplaces;
        outcome.metrics.marketplaces_installed = marketplaces_changed;
        if marketplaces_changed > 0 {
            outcome.plugins_changed = true;
            outcome.clear_marketplaces_cache = true;
            outcome.clear_plugin_cache = true;
        }
    }
    outcome.metrics.delisted_count = delisted_count;
    if delisted_count > 0 {
        outcome.plugins_changed = true;
        outcome.clear_plugin_cache = true;
    }
    outcome
}

/// `installPluginsForHeadless`'s `catch` arm (`headlessPluginInstall.ts:
/// 191-195`): the function reports `false` and the `finally` still logs the
/// metrics collected before the failure.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn headless_install_error_outcome(metrics: HeadlessInstallMetrics) -> HeadlessInstallOutcome {
    HeadlessInstallOutcome {
        metrics,
        ..HeadlessInstallOutcome::default()
    }
}

// ===========================================================================
// delisting enforcement — pluginBlocklist.ts
// ===========================================================================

/// One plugin `detectAndUninstallDelistedPlugins` would uninstall
/// (`pluginBlocklist.ts:75-139`): the id, and the scopes to remove.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct DelistedPluginAction {
    pub plugin_id: String,
    pub scopes: Vec<PluginScope>,
}

/// `detectAndUninstallDelistedPlugins` (`pluginBlocklist.ts:63-139`) with the
/// marketplace loads, uninstall calls and flag write left to the caller: it
/// returns the uninstalls the loop would perform, in marketplace order and
/// then installed-id order.
///
/// Per marketplace: only `forceRemoveDeletedPlugins` manifests are enforced
/// (`:87`), an id already flagged is skipped (`:95`), and an id with no
/// user-controllable installation is skipped so enterprise-managed installs
/// stay put (`:98-103`). Only `user`/`project`/`local` scopes are removed
/// (`:106-110`). The caller flags each returned id afterwards, which is what
/// makes the next pass skip it.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn plan_delisted_plugin_uninstalls(
    installed: &InstalledPlugins,
    marketplaces: &[(String, MarketplaceManifest)],
    flagged: &BTreeSet<String>,
) -> Vec<DelistedPluginAction> {
    let mut actions = Vec::new();
    for (marketplace_name, manifest) in marketplaces {
        if !manifest.force_remove_deleted_plugins {
            continue;
        }
        for plugin_id in detect_delisted_plugins(installed, manifest, marketplace_name) {
            if flagged.contains(&plugin_id) {
                continue;
            }
            let Some(installations) = installed.plugins.get(&plugin_id) else {
                continue;
            };
            let user_controllable = |scope: PluginScope| {
                matches!(
                    scope,
                    PluginScope::User | PluginScope::Project | PluginScope::Local
                )
            };
            if !installations
                .iter()
                .any(|installation| user_controllable(installation.scope))
            {
                continue;
            }
            actions.push(DelistedPluginAction {
                plugin_id,
                scopes: installations
                    .iter()
                    .map(|installation| installation.scope)
                    .filter(|scope| user_controllable(*scope))
                    .collect(),
            });
        }
    }
    actions
}

// ===========================================================================
// session-start lifecycle wiring — performStartupChecks.tsx / pluginBlocklist.ts
// / managedPlugins.ts / pluginPolicy.ts
// ===========================================================================

/// The three inputs `performStartupChecks` reads before it starts the
/// background install: the trust dialog (`performStartupChecks.tsx:28`), the
/// seed-registration diff (`:42`) and the `plugins.needsRefresh` flag it only
/// *raises*, never lowers (`:50-59`). They live in AppState and in the trust
/// store, so the caller supplies them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PluginLifecycleInputs {
    pub trusted: bool,
    pub seed_changed: bool,
    pub needs_refresh: bool,
}

/// One run of the startup check: the plan it produced and whether *this* call
/// is the one that ran it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct StartupCheckRun {
    /// [`plan_startup_plugin_checks`]'s outcome — the legacy shape: install in
    /// the background, clear the caches, raise `needsRefresh`.
    pub plan: StartupPluginPlan,
    /// `false` on a repeat call inside one load. The side effects behind the
    /// plan (cache clears, `needsRefresh`) belong to the first run only.
    pub ran: bool,
}

/// `performStartupChecks`'s once-per-load guard. Legacy mounts it from one
/// effect (`REPL.tsx:833`) that has no other trigger, so the check runs once
/// per session start; a second run would re-clear the caches and re-raise
/// `needsRefresh` for no reason.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PluginStartupGate {
    plan: Option<StartupPluginPlan>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl PluginStartupGate {
    #[must_use]
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new() -> Self {
        Self::default()
    }

    /// Run [`plan_startup_plugin_checks`] at most once per gate (one gate per
    /// load). A repeat call reports the memoized decision with `ran: false`
    /// rather than re-deciding from inputs that may have moved on.
    pub fn run(&mut self, inputs: PluginLifecycleInputs) -> StartupCheckRun {
        if let Some(plan) = self.plan {
            return StartupCheckRun { plan, ran: false };
        }
        let plan =
            plan_startup_plugin_checks(inputs.trusted, inputs.seed_changed, inputs.needs_refresh);
        self.plan = Some(plan);
        StartupCheckRun { plan, ran: true }
    }

    #[must_use]
    pub fn plan(&self) -> Option<StartupPluginPlan> {
        self.plan
    }
}

/// The policy view the load path publishes: the managed plugin *names*
/// (`getManagedPluginNames`, `managedPlugins.ts:8-30` — the argument
/// `main.tsx:286-288` passes to `logPluginsEnabledForSession` /
/// `logPluginLoadErrors`) and the installed ids managed settings force-disable
/// (`isPluginBlockedByPolicy`, `pluginPolicy.ts:17-20`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PluginPolicyReport {
    pub managed_names: Option<BTreeSet<String>>,
    pub blocked: Vec<String>,
}

/// `getSettingsForSource('policySettings')` from the live chain — one reader so
/// the install gate, the enable path and this report cannot drift apart.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn policy_settings_in(paths: &crate::config::SettingsPaths) -> Option<Value> {
    crate::config::settings_for_source(
        paths,
        crate::config::SettingSource::Policy,
        &crate::config::local_policy_sources(paths),
    )
}

/// The managed/policy view of an installed set, from an already-resolved policy
/// document.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn plugin_policy_report(
    policy_settings: Option<&Value>,
    installed: &InstalledPlugins,
) -> PluginPolicyReport {
    PluginPolicyReport {
        managed_names: managed_plugin_names(policy_settings),
        blocked: installed
            .plugins
            .keys()
            .filter(|plugin_id| is_plugin_blocked_by_policy(policy_settings, plugin_id))
            .cloned()
            .collect(),
    }
}

/// [`plugin_policy_report`] against the live policy chain.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn plugin_policy_report_in(
    paths: &crate::config::SettingsPaths,
    installed: &InstalledPlugins,
) -> PluginPolicyReport {
    plugin_policy_report(policy_settings_in(paths).as_ref(), installed)
}

/// `getMarketplace(name)` for every known marketplace, in name order.
///
/// `detectAndUninstallDelistedPlugins` iterates
/// `loadKnownMarketplacesConfigSafe()` and wraps each marketplace in try/catch,
/// logging and continuing when one cannot be loaded
/// (`pluginBlocklist.ts:72-123`). A marketplace whose manifest will not parse is
/// therefore skipped here too, not surfaced as an error — a corrupt marketplace
/// must not void the whole delisting pass.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn known_marketplace_manifests(config_root: &Path) -> Vec<(String, MarketplaceManifest)> {
    let Ok(known) = read_known_marketplaces(config_root) else {
        return Vec::new();
    };
    let mut manifests = Vec::with_capacity(known.len());
    for (name, marketplace) in known {
        if let Ok(manifest) = load_marketplace_manifest(&marketplace.install_location) {
            manifests.push((name, manifest));
        }
    }
    manifests
}

// ===========================================================================
// official marketplace startup auto-install —
// officialMarketplaceStartupCheck.ts
// ===========================================================================
//
// Legacy runs this fire-and-forget on every REPL start
// (`useOfficialMarketplaceNotification` -> `REPL.tsx:800`): it installs
// Anthropic's official marketplace for new users, records the attempt and its
// failure reason in the global config, and retries temporary failures with
// exponential backoff. Every side effect — env kill-switch, known-marketplace
// store, policy, GCS mirror, git, config write, telemetry — is behind
// [`OfficialMarketplaceStartupHost`], so the state machine is provable offline
// and this module never touches the network by itself.

/// `CLAUDE_CODE_DISABLE_OFFICIAL_MARKETPLACE_AUTOINSTALL`
/// (`officialMarketplaceStartupCheck.ts:49`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const OFFICIAL_MARKETPLACE_AUTOINSTALL_DISABLE_ENV: &str =
    "CLAUDE_CODE_DISABLE_OFFICIAL_MARKETPLACE_AUTOINSTALL";

/// `OFFICIAL_MARKETPLACE_SOURCE.repo` (`officialMarketplace.ts:17`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const OFFICIAL_MARKETPLACE_REPO: &str = "anthropics/claude-plugins-official";

/// The GrowthBook kill switch around the git fallback (`:256`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const OFFICIAL_MARKETPLACE_GIT_FALLBACK_FEATURE: &str =
    "tengu_plugin_official_mkt_git_fallback";

/// `logEvent` name for every branch (`:174`, `:208`, `:245`, `:278`, `:321`,
/// `:353`, `:375`, `:425`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const OFFICIAL_MARKETPLACE_INSTALL_EVENT: &str = "tengu_official_marketplace_auto_install";

/// `RETRY_CONFIG.MAX_ATTEMPTS` (`:57`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const OFFICIAL_MARKETPLACE_RETRY_MAX_ATTEMPTS: u64 = 10;
/// `RETRY_CONFIG.INITIAL_DELAY_MS` (`:58`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const OFFICIAL_MARKETPLACE_RETRY_INITIAL_DELAY_MS: u64 = 60 * 60 * 1000;
/// `RETRY_CONFIG.BACKOFF_MULTIPLIER` (`:59`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const OFFICIAL_MARKETPLACE_RETRY_BACKOFF_MULTIPLIER: u64 = 2;
/// `RETRY_CONFIG.MAX_DELAY_MS` (`:60`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const OFFICIAL_MARKETPLACE_RETRY_MAX_DELAY_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// Global-config keys the state machine reads and writes.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const OFFICIAL_MARKETPLACE_ATTEMPTED_KEY: &str = "officialMarketplaceAutoInstallAttempted";
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const OFFICIAL_MARKETPLACE_INSTALLED_KEY: &str = "officialMarketplaceAutoInstalled";
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const OFFICIAL_MARKETPLACE_FAIL_REASON_KEY: &str = "officialMarketplaceAutoInstallFailReason";
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const OFFICIAL_MARKETPLACE_RETRY_COUNT_KEY: &str = "officialMarketplaceAutoInstallRetryCount";
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const OFFICIAL_MARKETPLACE_LAST_ATTEMPT_KEY: &str =
    "officialMarketplaceAutoInstallLastAttemptTime";
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const OFFICIAL_MARKETPLACE_NEXT_RETRY_KEY: &str = "officialMarketplaceAutoInstallNextRetryTime";

/// `OFFICIAL_MARKETPLACE_SOURCE` (`officialMarketplace.ts:15-18`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn official_marketplace_source() -> Value {
    serde_json::json!({ "source": "github", "repo": OFFICIAL_MARKETPLACE_REPO })
}

/// `OfficialMarketplaceSkipReason` (`:36-42`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum OfficialMarketplaceSkipReason {
    AlreadyAttempted,
    AlreadyInstalled,
    PolicyBlocked,
    GitUnavailable,
    GcsUnavailable,
    Unknown,
}

impl OfficialMarketplaceSkipReason {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AlreadyAttempted => "already_attempted",
            Self::AlreadyInstalled => "already_installed",
            Self::PolicyBlocked => "policy_blocked",
            Self::GitUnavailable => "git_unavailable",
            Self::GcsUnavailable => "gcs_unavailable",
            Self::Unknown => "unknown",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "already_attempted" => Self::AlreadyAttempted,
            "already_installed" => Self::AlreadyInstalled,
            "policy_blocked" => Self::PolicyBlocked,
            "git_unavailable" => Self::GitUnavailable,
            "gcs_unavailable" => Self::GcsUnavailable,
            "unknown" => Self::Unknown,
            _ => return None,
        })
    }
}

/// `OfficialMarketplaceCheckResult` (`:122-131`).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct OfficialMarketplaceCheckResult {
    pub installed: bool,
    pub skipped: bool,
    pub reason: Option<OfficialMarketplaceSkipReason>,
    pub config_save_failed: bool,
}

impl OfficialMarketplaceCheckResult {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn skipped(reason: OfficialMarketplaceSkipReason) -> Self {
        Self {
            installed: false,
            skipped: true,
            reason: Some(reason),
            config_save_failed: false,
        }
    }

    fn installed() -> Self {
        Self {
            installed: true,
            skipped: false,
            reason: None,
            config_save_failed: false,
        }
    }
}

/// The debug levels the legacy calls use: plain `logForDebugging`, the
/// `{ level: 'warn' }` variant on the GCS failure and git-fallback messages, and
/// the `{ level: 'error' }` variant on the two save-failure messages and on
/// `Failed to refresh marketplace`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum OfficialMarketplaceLogLevel {
    Debug,
    Warn,
    Error,
}

impl OfficialMarketplaceLogLevel {
    /// The `diagnostics::DebugLogLevel` this maps onto (`debug.ts:18-26`).
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn to_diagnostics(self) -> crate::diagnostics::DebugLogLevel {
        match self {
            Self::Debug => crate::diagnostics::DebugLogLevel::Debug,
            Self::Warn => crate::diagnostics::DebugLogLevel::Warn,
            Self::Error => crate::diagnostics::DebugLogLevel::Error,
        }
    }
}

/// One `tengu_official_marketplace_auto_install` payload. Booleans mirror the
/// conditional spread: a key is reported only when legacy sets it to `true`,
/// and `retry_count` only when the branch carries one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct OfficialMarketplaceInstallEvent {
    pub installed: bool,
    pub skipped: bool,
    pub policy_blocked: bool,
    pub via_gcs: bool,
    pub gcs_unavailable: bool,
    pub git_unavailable: bool,
    pub macos_xcrun_shim: bool,
    pub failed: bool,
    pub retry_count: Option<u64>,
}

impl OfficialMarketplaceInstallEvent {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn metadata(self) -> Value {
        let mut event = serde_json::Map::new();
        event.insert("installed".into(), self.installed.into());
        event.insert("skipped".into(), self.skipped.into());
        for (key, value) in [
            ("policy_blocked", self.policy_blocked),
            ("via_gcs", self.via_gcs),
            ("gcs_unavailable", self.gcs_unavailable),
            ("git_unavailable", self.git_unavailable),
            ("macos_xcrun_shim", self.macos_xcrun_shim),
            ("failed", self.failed),
        ] {
            if value {
                event.insert(key.into(), true.into());
            }
        }
        if let Some(retry_count) = self.retry_count {
            event.insert("retry_count".into(), retry_count.into());
        }
        Value::Object(event)
    }
}

/// `calculateNextRetryDelay` (`:66-71`): `min(1h * 2^retryCount, 1 week)`.
///
/// The first retry uses `retryCount = 1` because both callers increment the
/// stored count *before* computing the delay (`:265`, `:293`, `:394`), so the
/// first backoff step is two hours, not one.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn calculate_next_retry_delay(retry_count: u64) -> u64 {
    let exponent = u32::try_from(retry_count).unwrap_or(u32::MAX);
    let multiplier = 1u64.checked_shl(exponent).unwrap_or(u64::MAX);
    OFFICIAL_MARKETPLACE_RETRY_INITIAL_DELAY_MS
        .saturating_mul(multiplier)
        .min(OFFICIAL_MARKETPLACE_RETRY_MAX_DELAY_MS)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn config_bool(config: &Value, key: &str) -> bool {
    config.get(key).and_then(Value::as_bool).unwrap_or(false)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn config_u64(config: &Value, key: &str) -> u64 {
    config.get(key).and_then(Value::as_u64).unwrap_or(0)
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn config_set(config: &mut Value, key: &str, value: Value) {
    if let Some(object) = config.as_object_mut() {
        object.insert(key.to_owned(), value);
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn config_clear(config: &mut Value, key: &str) {
    if let Some(object) = config.as_object_mut() {
        object.remove(key);
    }
}

/// `shouldRetryInstallation` (`:76-117`), in legacy's order.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn should_retry_official_marketplace_install(config: &Value, now_ms: u64) -> bool {
    if !config_bool(config, OFFICIAL_MARKETPLACE_ATTEMPTED_KEY) {
        return true;
    }
    if config_bool(config, OFFICIAL_MARKETPLACE_INSTALLED_KEY) {
        return false;
    }
    let fail_reason = config
        .get(OFFICIAL_MARKETPLACE_FAIL_REASON_KEY)
        .and_then(Value::as_str);
    let retry_count = config_u64(config, OFFICIAL_MARKETPLACE_RETRY_COUNT_KEY);
    let next_retry_time = config
        .get(OFFICIAL_MARKETPLACE_NEXT_RETRY_KEY)
        .and_then(Value::as_u64);
    if retry_count >= OFFICIAL_MARKETPLACE_RETRY_MAX_ATTEMPTS {
        return false;
    }
    if fail_reason == Some("policy_blocked") {
        return false;
    }
    if next_retry_time.is_some_and(|next| now_ms < next) {
        return false;
    }
    matches!(
        fail_reason,
        Some("unknown" | "git_unavailable" | "gcs_unavailable") | None
    )
}

/// The config writes the four recording branches perform. Each mirrors one
/// `saveGlobalConfig(current => ({ ...current, ... }))` object exactly —
/// including the branches that leave the retry metadata untouched.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn record_auto_install_policy_blocked(config: &mut Value) {
    config_set(config, OFFICIAL_MARKETPLACE_ATTEMPTED_KEY, true.into());
    config_set(config, OFFICIAL_MARKETPLACE_INSTALLED_KEY, false.into());
    config_set(
        config,
        OFFICIAL_MARKETPLACE_FAIL_REASON_KEY,
        "policy_blocked".into(),
    );
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn record_auto_install_already_installed(config: &mut Value) {
    config_set(config, OFFICIAL_MARKETPLACE_ATTEMPTED_KEY, true.into());
    config_set(config, OFFICIAL_MARKETPLACE_INSTALLED_KEY, true.into());
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn record_auto_install_success(config: &mut Value) {
    config_set(config, OFFICIAL_MARKETPLACE_ATTEMPTED_KEY, true.into());
    config_set(config, OFFICIAL_MARKETPLACE_INSTALLED_KEY, true.into());
    for key in [
        OFFICIAL_MARKETPLACE_FAIL_REASON_KEY,
        OFFICIAL_MARKETPLACE_RETRY_COUNT_KEY,
        OFFICIAL_MARKETPLACE_LAST_ATTEMPT_KEY,
        OFFICIAL_MARKETPLACE_NEXT_RETRY_KEY,
    ] {
        config_clear(config, key);
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn record_auto_install_retry(
    config: &mut Value,
    fail_reason: &str,
    retry_count: u64,
    now_ms: u64,
    next_retry_ms: u64,
) {
    config_set(config, OFFICIAL_MARKETPLACE_ATTEMPTED_KEY, true.into());
    config_set(config, OFFICIAL_MARKETPLACE_INSTALLED_KEY, false.into());
    config_set(
        config,
        OFFICIAL_MARKETPLACE_FAIL_REASON_KEY,
        fail_reason.into(),
    );
    config_set(
        config,
        OFFICIAL_MARKETPLACE_RETRY_COUNT_KEY,
        retry_count.into(),
    );
    config_set(config, OFFICIAL_MARKETPLACE_LAST_ATTEMPT_KEY, now_ms.into());
    config_set(
        config,
        OFFICIAL_MARKETPLACE_NEXT_RETRY_KEY,
        next_retry_ms.into(),
    );
}

/// Every side effect of the startup check, injected.
///
/// The names follow the legacy call sites so a reader can line each method up
/// with the branch that calls it. `load_known_marketplaces` is called twice on
/// the GCS-success path (`:183`, `:228`), which is why it is a method rather
/// than a value handed to the runner.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait OfficialMarketplaceStartupHost {
    /// `isOfficialMarketplaceAutoInstallDisabled()` — `isEnvTruthy` on
    /// [`OFFICIAL_MARKETPLACE_AUTOINSTALL_DISABLE_ENV`].
    fn auto_install_disabled(&mut self) -> bool;
    /// `loadKnownMarketplacesConfig()`.
    fn load_known_marketplaces(&mut self) -> Result<BTreeMap<String, KnownMarketplace>>;
    /// `saveKnownMarketplacesConfig(known)`.
    fn save_known_marketplaces(
        &mut self,
        marketplaces: &BTreeMap<String, KnownMarketplace>,
    ) -> Result<()>;
    /// `getMarketplacesCacheDir()`.
    fn marketplaces_cache_dir(&mut self) -> PathBuf;
    /// `isSourceAllowedByPolicy(OFFICIAL_MARKETPLACE_SOURCE)`.
    fn is_source_allowed_by_policy(&mut self) -> bool;
    /// `fetchOfficialMarketplaceFromGcs(installLocation, cacheDir)`: `Some(sha)`
    /// on success (including the no-op sentinel hit), `None` on any failure.
    fn fetch_from_gcs(&mut self, install_location: &Path, cache_dir: &Path) -> Option<String>;
    /// `getFeatureValue_CACHED_MAY_BE_STALE(..._GIT_FALLBACK, true)`.
    fn git_fallback_enabled(&mut self) -> bool;
    /// `checkGitAvailable()`.
    fn git_available(&mut self) -> bool;
    /// `addMarketplaceSource(OFFICIAL_MARKETPLACE_SOURCE)`.
    fn add_marketplace_source(&mut self) -> Result<()>;
    /// `markGitUnavailable()`.
    fn mark_git_unavailable(&mut self);
    /// `saveGlobalConfig(...)`: persist the whole (already updated) document.
    fn save_config(&mut self, config: &Value) -> Result<()>;
    /// `logForDebugging`.
    fn log_debug(&mut self, message: &str, level: OfficialMarketplaceLogLevel);
    /// `logError`.
    fn log_error(&mut self, message: &str);
    /// `logEvent('tengu_official_marketplace_auto_install', ...)`.
    fn log_install_event(&mut self, event: OfficialMarketplaceInstallEvent);
    /// `Date.now()`.
    fn now_ms(&mut self) -> u64;
    /// `new Date().toISOString()`.
    fn now_iso8601(&mut self) -> String {
        now_iso8601()
    }
}

/// `checkAndInstallOfficialMarketplace` (`:147-439`), with every effect
/// injected.
///
/// `config` is the global-config document (`~/.codeness/.claude.json`); it is
/// updated in place with the same keys legacy writes and handed to
/// [`OfficialMarketplaceStartupHost::save_config`]. `config_save_failed` is
/// only ever `true` on the two branches whose legacy `saveGlobalConfig` call is
/// wrapped in its own `try` (`:299-320`, `:400-424`); a save failure on any
/// other branch propagates to the outer `catch` and becomes an `unknown`
/// retry, exactly like legacy.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn check_and_install_official_marketplace(
    host: &mut dyn OfficialMarketplaceStartupHost,
    config: &mut Value,
) -> OfficialMarketplaceCheckResult {
    let now_ms = host.now_ms();
    if !should_retry_official_marketplace_install(config, now_ms) {
        let raw_reason = config
            .get(OFFICIAL_MARKETPLACE_FAIL_REASON_KEY)
            .and_then(Value::as_str)
            .unwrap_or("already_attempted");
        host.log_debug(
            &format!("Official marketplace auto-install skipped: {raw_reason}"),
            OfficialMarketplaceLogLevel::Debug,
        );
        // `failReason ?? 'already_attempted'` is typed as the union; a
        // hand-edited value outside it is out of contract and reads as
        // `already_attempted` here.
        return OfficialMarketplaceCheckResult::skipped(
            OfficialMarketplaceSkipReason::parse(raw_reason)
                .unwrap_or(OfficialMarketplaceSkipReason::AlreadyAttempted),
        );
    }

    // Legacy closed over the config object it read at entry. The retry count
    // in the `catch` arm and the success event must come from that snapshot:
    // the `git_unavailable` branch has already written `retryCount + 1` into
    // the live document by then.
    let snapshot = config.clone();
    match run_official_marketplace_install(host, config, &snapshot) {
        Ok(result) => result,
        Err(error) => {
            let message = format!("{error:#}");
            if message.contains("xcrun: error:") {
                host.mark_git_unavailable();
                host.log_debug(
                    "Official marketplace auto-install: git is a non-functional macOS xcrun shim, treating as git_unavailable",
                    OfficialMarketplaceLogLevel::Debug,
                );
                host.log_install_event(OfficialMarketplaceInstallEvent {
                    skipped: true,
                    git_unavailable: true,
                    macos_xcrun_shim: true,
                    ..OfficialMarketplaceInstallEvent::default()
                });
                return OfficialMarketplaceCheckResult::skipped(
                    OfficialMarketplaceSkipReason::GitUnavailable,
                );
            }

            host.log_debug(
                &format!("Failed to auto-install official marketplace: {message}"),
                OfficialMarketplaceLogLevel::Error,
            );
            host.log_error(&message);

            let retry_count = config_u64(&snapshot, OFFICIAL_MARKETPLACE_RETRY_COUNT_KEY) + 1;
            let now_ms = host.now_ms();
            record_auto_install_retry(
                config,
                OfficialMarketplaceSkipReason::Unknown.as_str(),
                retry_count,
                now_ms,
                now_ms.saturating_add(calculate_next_retry_delay(retry_count)),
            );
            let mut config_save_failed = false;
            if let Err(save_error) = host.save_config(config) {
                config_save_failed = true;
                let save_message = format!("{save_error:#}");
                host.log_error(&save_message);
                // `${saveError}` on a Node `Error` renders "Error: <message>".
                host.log_debug(
                    &format!(
                        "Failed to save marketplace auto-install failure state: Error: {save_message}"
                    ),
                    OfficialMarketplaceLogLevel::Error,
                );
            }
            host.log_install_event(OfficialMarketplaceInstallEvent {
                skipped: true,
                failed: true,
                retry_count: Some(retry_count),
                ..OfficialMarketplaceInstallEvent::default()
            });
            OfficialMarketplaceCheckResult {
                installed: false,
                skipped: true,
                reason: Some(OfficialMarketplaceSkipReason::Unknown),
                config_save_failed,
            }
        }
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn run_official_marketplace_install(
    host: &mut dyn OfficialMarketplaceStartupHost,
    config: &mut Value,
    snapshot: &Value,
) -> Result<OfficialMarketplaceCheckResult> {
    // `:164-180` — env kill-switch. It records `policy_blocked` so the
    // retry predicate never tries again.
    if host.auto_install_disabled() {
        host.log_debug(
            "Official marketplace auto-install disabled via env var, skipping",
            OfficialMarketplaceLogLevel::Debug,
        );
        record_auto_install_policy_blocked(config);
        host.save_config(config)?;
        host.log_install_event(OfficialMarketplaceInstallEvent {
            skipped: true,
            policy_blocked: true,
            ..OfficialMarketplaceInstallEvent::default()
        });
        return Ok(OfficialMarketplaceCheckResult::skipped(
            OfficialMarketplaceSkipReason::PolicyBlocked,
        ));
    }

    // `:183-195` — already installed. Only the two flags are written; unlike
    // the success branches this one does not clear retry metadata.
    let known = host.load_known_marketplaces()?;
    if known.contains_key(OFFICIAL_MARKETPLACE_NAME) {
        host.log_debug(
            &format!(
                "Official marketplace '{OFFICIAL_MARKETPLACE_NAME}' already installed, skipping"
            ),
            OfficialMarketplaceLogLevel::Debug,
        );
        record_auto_install_already_installed(config);
        host.save_config(config)?;
        return Ok(OfficialMarketplaceCheckResult::skipped(
            OfficialMarketplaceSkipReason::AlreadyInstalled,
        ));
    }

    // `:198-214` — enterprise policy.
    if !host.is_source_allowed_by_policy() {
        host.log_debug(
            "Official marketplace blocked by enterprise policy, skipping",
            OfficialMarketplaceLogLevel::Debug,
        );
        record_auto_install_policy_blocked(config);
        host.save_config(config)?;
        host.log_install_event(OfficialMarketplaceInstallEvent {
            skipped: true,
            policy_blocked: true,
            ..OfficialMarketplaceInstallEvent::default()
        });
        return Ok(OfficialMarketplaceCheckResult::skipped(
            OfficialMarketplaceSkipReason::PolicyBlocked,
        ));
    }

    // `:216-251` — GCS mirror first: no git, no GitHub.
    let cache_dir = host.marketplaces_cache_dir();
    let install_location = cache_dir.join(OFFICIAL_MARKETPLACE_NAME);
    if host.fetch_from_gcs(&install_location, &cache_dir).is_some() {
        let mut known = host.load_known_marketplaces()?;
        known.insert(
            OFFICIAL_MARKETPLACE_NAME.to_owned(),
            KnownMarketplace {
                name: OFFICIAL_MARKETPLACE_NAME.to_owned(),
                source: official_marketplace_source(),
                install_location,
                last_updated: Some(host.now_iso8601()),
                auto_update: None,
            },
        );
        host.save_known_marketplaces(&known)?;
        record_auto_install_success(config);
        host.save_config(config)?;
        host.log_install_event(OfficialMarketplaceInstallEvent {
            installed: true,
            via_gcs: true,
            ..OfficialMarketplaceInstallEvent::default()
        });
        return Ok(OfficialMarketplaceCheckResult::installed());
    }

    // `:252-285` — GCS failed. The git fallback is a kill switch, and a
    // failure here is transient, so it records `gcs_unavailable` with backoff.
    if !host.git_fallback_enabled() {
        host.log_debug(
            "Official marketplace GCS failed; git fallback disabled by flag — skipping install",
            OfficialMarketplaceLogLevel::Debug,
        );
        let retry_count = config_u64(snapshot, OFFICIAL_MARKETPLACE_RETRY_COUNT_KEY) + 1;
        let now_ms = host.now_ms();
        record_auto_install_retry(
            config,
            OfficialMarketplaceSkipReason::GcsUnavailable.as_str(),
            retry_count,
            now_ms,
            now_ms.saturating_add(calculate_next_retry_delay(retry_count)),
        );
        host.save_config(config)?;
        host.log_install_event(OfficialMarketplaceInstallEvent {
            skipped: true,
            gcs_unavailable: true,
            retry_count: Some(retry_count),
            ..OfficialMarketplaceInstallEvent::default()
        });
        return Ok(OfficialMarketplaceCheckResult::skipped(
            OfficialMarketplaceSkipReason::GcsUnavailable,
        ));
    }

    // `:287-333` — git availability, with the save failure reported instead of
    // thrown.
    if !host.git_available() {
        host.log_debug(
            "Git not available, skipping official marketplace auto-install",
            OfficialMarketplaceLogLevel::Debug,
        );
        let retry_count = config_u64(snapshot, OFFICIAL_MARKETPLACE_RETRY_COUNT_KEY) + 1;
        let now_ms = host.now_ms();
        record_auto_install_retry(
            config,
            OfficialMarketplaceSkipReason::GitUnavailable.as_str(),
            retry_count,
            now_ms,
            now_ms.saturating_add(calculate_next_retry_delay(retry_count)),
        );
        let mut config_save_failed = false;
        if let Err(save_error) = host.save_config(config) {
            config_save_failed = true;
            let save_message = format!("{save_error:#}");
            host.log_error(&save_message);
            host.log_debug(
                &format!(
                    "Failed to save marketplace auto-install git_unavailable state: Error: {save_message}"
                ),
                OfficialMarketplaceLogLevel::Error,
            );
        }
        host.log_install_event(OfficialMarketplaceInstallEvent {
            skipped: true,
            git_unavailable: true,
            retry_count: Some(retry_count),
            ..OfficialMarketplaceInstallEvent::default()
        });
        return Ok(OfficialMarketplaceCheckResult {
            installed: false,
            skipped: true,
            reason: Some(OfficialMarketplaceSkipReason::GitUnavailable),
            config_save_failed,
        });
    }

    // `:335-358` — git install. The success event reports the count read at
    // entry (`previousRetryCount`), not the cleared value.
    host.log_debug(
        "Attempting to auto-install official marketplace",
        OfficialMarketplaceLogLevel::Debug,
    );
    host.add_marketplace_source()?;
    host.log_debug(
        "Successfully auto-installed official marketplace",
        OfficialMarketplaceLogLevel::Debug,
    );
    let previous_retry_count = config_u64(snapshot, OFFICIAL_MARKETPLACE_RETRY_COUNT_KEY);
    record_auto_install_success(config);
    host.save_config(config)?;
    host.log_install_event(OfficialMarketplaceInstallEvent {
        installed: true,
        retry_count: Some(previous_retry_count),
        ..OfficialMarketplaceInstallEvent::default()
    });
    Ok(OfficialMarketplaceCheckResult::installed())
}

// ---------------------------------------------------------------------------
// startup notifications — useOfficialMarketplaceNotification.tsx
// ---------------------------------------------------------------------------

/// `marketplace-config-save-failed` text (`useOfficialMarketplaceNotification.tsx:22`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MARKETPLACE_CONFIG_SAVE_FAILED_TEXT: &str =
    "Failed to save marketplace retry info · Check ~/.claude.json permissions";
/// `marketplace-installed` text (`:31`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MARKETPLACE_INSTALLED_TEXT: &str =
    "✓ Anthropic marketplace installed · /plugin to see available plugins";
/// `marketplace-install-failed` text (`:40`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MARKETPLACE_INSTALL_FAILED_TEXT: &str =
    "Failed to install Anthropic marketplace · Will retry on next startup";

/// One rendered startup notification, with the hook's key, priority and
/// timeout. The React `jsx` becomes plain [`Self::text`]; colours are the
/// component layer's concern.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct MarketplaceStartupNotification {
    pub key: &'static str,
    pub text: &'static str,
    pub priority: &'static str,
    pub timeout_ms: u64,
}

/// The notification list `_temp` returns (`:15-47`): config-save failure
/// first, then install success, else the `unknown` failure line. Nothing is
/// shown for `already_installed`, `policy_blocked`, `already_attempted` or
/// `git_unavailable` — the hook's trailing comment says so explicitly.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn official_marketplace_startup_notifications(
    result: &OfficialMarketplaceCheckResult,
) -> Vec<MarketplaceStartupNotification> {
    let mut notifications = Vec::new();
    if result.config_save_failed {
        notifications.push(MarketplaceStartupNotification {
            key: "marketplace-config-save-failed",
            text: MARKETPLACE_CONFIG_SAVE_FAILED_TEXT,
            priority: "immediate",
            timeout_ms: 10_000,
        });
    }
    if result.installed {
        notifications.push(MarketplaceStartupNotification {
            key: "marketplace-installed",
            text: MARKETPLACE_INSTALLED_TEXT,
            priority: "immediate",
            timeout_ms: 7_000,
        });
    } else if result.skipped && result.reason == Some(OfficialMarketplaceSkipReason::Unknown) {
        notifications.push(MarketplaceStartupNotification {
            key: "marketplace-install-failed",
            text: MARKETPLACE_INSTALL_FAILED_TEXT,
            priority: "immediate",
            timeout_ms: 8_000,
        });
    }
    notifications
}

// ---------------------------------------------------------------------------
// policy — marketplaceHelpers.ts
// ---------------------------------------------------------------------------

/// `blockedConstraintMatches` (`marketplaceHelpers.ts:371-381`): a missing or
/// empty constraint is a wildcard.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn marketplace_constraint_matches(blocked: Option<&str>, source: Option<&str>) -> bool {
    match blocked.filter(|value| !value.is_empty()) {
        None => true,
        Some(blocked) => Some(blocked) == source.filter(|value| !value.is_empty()),
    }
}

/// `extractGitHubRepoFromGitUrl` (`marketplaceHelpers.ts:348-364`): the two
/// GitHub URL spellings policy entries may use, with exactly two path
/// segments.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn github_repo_from_git_url(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("git@github.com:")
        .or_else(|| url.strip_prefix("https://github.com/"))
        .or_else(|| url.strip_prefix("http://github.com/"))?;
    let rest = rest.strip_suffix(".git").unwrap_or(rest);
    let (owner, repo) = rest.split_once('/')?;
    (!owner.is_empty() && !repo.is_empty() && !repo.contains('/'))
        .then(|| format!("{owner}/{repo}"))
}

/// One policy entry against the official source (a `github` source with no
/// `ref` or `path`). `allow_host_pattern` is set for the allowlist only:
/// `hostPattern` has no blocklist equivalent (`areSourcesEquivalentForBlocklist`
/// has no arm for it).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn policy_entry_matches_official_github(entry: &Value, allow_host_pattern: bool) -> bool {
    let Some(object) = entry.as_object() else {
        return false;
    };
    let source = object.get("source").and_then(Value::as_str);
    let git_ref = object.get("ref").and_then(Value::as_str);
    let path = object.get("path").and_then(Value::as_str);
    let wildcard_ref_path =
        marketplace_constraint_matches(git_ref, None) && marketplace_constraint_matches(path, None);
    match source {
        Some("github") => {
            object.get("repo").and_then(Value::as_str) == Some(OFFICIAL_MARKETPLACE_REPO)
                && wildcard_ref_path
        }
        Some("git") => {
            object
                .get("url")
                .and_then(Value::as_str)
                .and_then(github_repo_from_git_url)
                .is_some_and(|repo| repo == OFFICIAL_MARKETPLACE_REPO)
                && wildcard_ref_path
        }
        Some("hostPattern") if allow_host_pattern => object
            .get("hostPattern")
            .and_then(Value::as_str)
            .and_then(|pattern| regex::Regex::new(pattern).ok())
            .is_some_and(|pattern| pattern.is_match("github.com")),
        _ => false,
    }
}

/// `isSourceAllowedByPolicy(OFFICIAL_MARKETPLACE_SOURCE)`
/// (`marketplaceHelpers.ts:480-505`) from an already-resolved policy document:
/// blocklist first, then the strict allowlist. A present empty allowlist
/// denies everything, as legacy's `.some` does on `[]`.
///
/// A `strictKnownMarketplaces` that is not an array cannot appear in a
/// schema-validated settings file; this returns `false` for it (fail closed)
/// where legacy's `.some` would throw into the outer `catch`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn official_marketplace_allowed_by_policy(policy_settings: Option<&Value>) -> bool {
    let Some(settings) = policy_settings else {
        return true;
    };
    if let Some(blocked) = settings
        .get("blockedMarketplaces")
        .and_then(Value::as_array)
        && blocked
            .iter()
            .any(|entry| policy_entry_matches_official_github(entry, false))
    {
        return false;
    }
    let Some(allowlist) = settings.get("strictKnownMarketplaces") else {
        return true;
    };
    let Some(allowlist) = allowlist.as_array() else {
        return false;
    };
    allowlist
        .iter()
        .any(|entry| policy_entry_matches_official_github(entry, true))
}

/// `getFeatureValue_CACHED_MAY_BE_STALE('tengu_plugin_official_mkt_git_fallback', true)`
/// over the one channel this build has, merged settings'
/// `cachedGrowthBookFeatures` (the same channel `auto_dream` and the other
/// Rust gates read). There is no GrowthBook client here, and the env/config
/// overrides are ant-only (`growthbook.ts:157-207`), so an absent flag keeps
/// legacy's `true` default.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn official_marketplace_git_fallback_enabled(
    cached_growth_book_features: Option<&Value>,
) -> bool {
    cached_growth_book_features
        .and_then(|features| features.get(OFFICIAL_MARKETPLACE_GIT_FALLBACK_FEATURE))
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

// ===========================================================================
// background plugin autoupdate — pluginAutoupdate.ts
// ===========================================================================

/// `NO_AUTO_UPDATE_OFFICIAL_MARKETPLACES` (`schemas.ts:35`): reserved official
/// names that opt out of the auto-update default.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const NO_AUTO_UPDATE_OFFICIAL_MARKETPLACES: [&str; 1] = ["knowledge-work-plugins"];

/// `isMarketplaceAutoUpdate` (`schemas.ts:48-58`): the stored value wins,
/// otherwise only official marketplaces default on, minus the opt-outs.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_marketplace_auto_update(marketplace_name: &str, auto_update: Option<bool>) -> bool {
    auto_update.unwrap_or_else(|| {
        let normalized = marketplace_name.to_lowercase();
        is_official_marketplace(&normalized)
            && !NO_AUTO_UPDATE_OFFICIAL_MARKETPLACES.contains(&normalized.as_str())
    })
}

/// `getAutoUpdateEnabledMarketplaces` (`pluginAutoupdate.ts:84-102`): declared
/// settings intent (`extraKnownMarketplaces[name].autoUpdate`) overrides the
/// stored entry, which overrides the official default. The result is
/// lowercased, as legacy stores it.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn auto_update_enabled_marketplaces(
    known: &BTreeMap<String, KnownMarketplace>,
    declared_auto_update: &BTreeMap<String, Option<bool>>,
) -> BTreeSet<String> {
    let mut enabled = BTreeSet::new();
    for (name, entry) in known {
        let auto_update = declared_auto_update
            .get(name)
            .copied()
            .flatten()
            .unwrap_or_else(|| is_marketplace_auto_update(name, entry.auto_update));
        if auto_update {
            enabled.insert(name.to_lowercase());
        }
    }
    enabled
}

/// The `autoUpdate` half of `getDeclaredMarketplaces()`
/// (`marketplaceManager.ts:161-192`) from a merged settings document:
/// `extraKnownMarketplaces[name].autoUpdate`.
///
/// The implicit official entry declares no `autoUpdate` and is not needed here
/// — [`auto_update_enabled_marketplaces`] iterates the *known* marketplaces, so
/// the implicit entry could only add an entry the selector never visits. A
/// caller that also has `--add-dir` extras can merge them into the returned map
/// before the selection call.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn declared_marketplace_auto_update(
    settings: Option<&Value>,
) -> BTreeMap<String, Option<bool>> {
    settings
        .and_then(|settings| settings.get("extraKnownMarketplaces"))
        .and_then(Value::as_object)
        .map(|entries| {
            entries
                .iter()
                .map(|(name, entry)| {
                    (
                        name.clone(),
                        entry.get("autoUpdate").and_then(Value::as_bool),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

/// `isInstallationRelevantToCurrentProject`
/// (`installedPluginsManager.ts:800-808`): user/managed scopes are global;
/// project/local entries count only in the project they were installed from.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_installation_relevant_to_current_project(
    installation: &PluginInstallationEntry,
    current_project: &Path,
) -> bool {
    matches!(installation.scope, PluginScope::User | PluginScope::Managed)
        || installation.project_path.as_deref() == Some(current_project)
}

/// One plugin `updatePluginsForMarketplaces` (`pluginAutoupdate.ts:161-200`)
/// would attempt, with the installations relevant to this project.
#[derive(Clone, Debug, PartialEq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct PluginAutoUpdateTarget {
    pub plugin_id: String,
    pub installations: Vec<PluginInstallationEntry>,
}

/// The plugin/installation selection `updatePluginsForMarketplaces` performs
/// before it calls `updatePluginOp`: only ids whose marketplace is in the
/// auto-update set, and only installations relevant to the current project.
/// The updates themselves, and the "already up to date" filtering, stay with
/// the caller (`plugin_update_text_at`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn auto_update_plugin_targets(
    installed: &InstalledPlugins,
    auto_update_marketplaces: &BTreeSet<String>,
    current_project: &Path,
) -> Vec<PluginAutoUpdateTarget> {
    let mut targets = Vec::new();
    for (plugin_id, installations) in &installed.plugins {
        let Some((_, marketplace)) = plugin_id.split_once('@') else {
            continue;
        };
        if marketplace.is_empty() || !auto_update_marketplaces.contains(&marketplace.to_lowercase())
        {
            continue;
        }
        if installations.is_empty() {
            continue;
        }
        let relevant = installations
            .iter()
            .filter(|installation| {
                is_installation_relevant_to_current_project(installation, current_project)
            })
            .cloned()
            .collect::<Vec<_>>();
        if relevant.is_empty() {
            continue;
        }
        targets.push(PluginAutoUpdateTarget {
            plugin_id: plugin_id.clone(),
            installations: relevant,
        });
    }
    targets
}

// ===========================================================================
// official marketplace transport legs — officialMarketplaceGcs.ts,
// marketplaceManager.ts `refreshMarketplace`, and the production hosts
// ===========================================================================
//
// The startup decision machine above and the refresh flow below are pure: every
// side effect is a trait method. This section supplies the production half — the
// GCS mirror fetch, `ProcessOfficialMarketplaceStartupHost` and
// `ProcessMarketplaceRefreshHost` — while keeping both transports injectable, so
// no test reaches the network, git, or the operator's real config home.

/// `GCS_BASE` (`officialMarketplaceGcs.ts:28-29`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const GCS_MARKETPLACE_BASE_URL: &str =
    "https://downloads.claude.ai/claude-code-releases/plugins/claude-plugins-official";
/// The one host `tengu_plugin_remote_fetch` reports for this source (`:162`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const GCS_MARKETPLACE_HOST: &str = "downloads.claude.ai";
/// `ARC_PREFIX` (`:34`): the zip is seeded from the same artifact as the
/// titanium image, so its entries are seed-dir-relative.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const GCS_MARKETPLACE_ARC_PREFIX: &str = "marketplaces/claude-plugins-official/";
/// The `.gcs-sha` sentinel (`:94`) holding the last extracted SHA.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const GCS_MARKETPLACE_SENTINEL: &str = ".gcs-sha";
/// `axios.get(latest, { timeout: 10_000 })` (`:81-84`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const GCS_MARKETPLACE_LATEST_TIMEOUT_MS: u64 = 10_000;
/// `axios.get({sha}.zip, { timeout: 60_000 })` (`:107-110`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const GCS_MARKETPLACE_ZIP_TIMEOUT_MS: u64 = 60_000;
/// `tempfile` prefix for the unique extraction tree beside the install
/// location. A crash before the atomic swap leaves the tree behind, so every
/// fetch sweeps trees with this prefix that are past
/// [`GCS_MARKETPLACE_STAGING_MAX_AGE`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const GCS_MARKETPLACE_STAGING_PREFIX: &str = ".gcs-marketplace-staging-";
/// A live extraction is bounded by the 60 s download plus local extraction;
/// an hour is far longer than any legitimate install, so an older tree is a
/// crash leftover rather than a concurrent peer's work.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const GCS_MARKETPLACE_STAGING_MAX_AGE: Duration = Duration::from_secs(60 * 60);

/// One `tengu_plugin_remote_fetch` error bucket (`classifyGcsError`,
/// `officialMarketplaceGcs.ts:196-216`). The fs variants carry the errno name
/// because the dashboard keys on it; everything unlisted collapses to
/// [`Self::FsOther`] so cardinality stays bounded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum MarketplaceGcsFailureKind {
    Timeout,
    Http(u16),
    Network,
    Fs(&'static str),
    FsOther,
    ZipParse,
    EmptyLatest,
    Other,
}

impl MarketplaceGcsFailureKind {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn as_str(self) -> String {
        match self {
            Self::Timeout => "timeout".to_owned(),
            Self::Http(status) => format!("http_{status}"),
            Self::Network => "network".to_owned(),
            Self::Fs(code) => format!("fs_{code}"),
            Self::FsOther => "fs_other".to_owned(),
            Self::ZipParse => "zip_parse".to_owned(),
            Self::EmptyLatest => "empty_latest".to_owned(),
            Self::Other => "other".to_owned(),
        }
    }
}

/// A failed GCS request with the telemetry bucket already decided by the
/// transport, the way `axios.isAxiosError` decides it in legacy.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct MarketplaceGcsTransportError {
    pub kind: MarketplaceGcsFailureKind,
    pub message: String,
}

impl MarketplaceGcsTransportError {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(kind: MarketplaceGcsFailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for MarketplaceGcsTransportError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for MarketplaceGcsTransportError {}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub type MarketplaceGcsTransportResult<T> = std::result::Result<T, MarketplaceGcsTransportError>;

/// The two requests `fetchOfficialMarketplaceFromGcs` makes. Production is
/// [`ReqwestMarketplaceGcsTransport`]; tests inject a recorder so no test
/// downloads the mirror.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait MarketplaceGcsTransport {
    /// `GCS_BASE` (`officialMarketplaceGcs.ts:28-29`). [`fetch_official_marketplace_gcs_inner`]
    /// builds both request URLs from this rather than from the constant, so the
    /// loopback test can drive the **production** [`ReqwestMarketplaceGcsTransport`]
    /// against a local server and still assert the real request shape.
    /// Production inherits the CDN default, which is the only value legacy has.
    fn base_url(&self) -> &str {
        GCS_MARKETPLACE_BASE_URL
    }
    /// `axios.get(url, { responseType: 'text' })`.
    fn get_text(&mut self, url: &str, timeout: Duration) -> MarketplaceGcsTransportResult<String>;
    /// `axios.get(url, { responseType: 'arraybuffer' })`.
    fn get_bytes(&mut self, url: &str, timeout: Duration)
    -> MarketplaceGcsTransportResult<Vec<u8>>;
}

/// Maximum bytes read from the `latest` pointer text response.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const GCS_MARKETPLACE_LATEST_MAX_BYTES: u64 = 64 * 1024;
/// Maximum bytes read from an official marketplace ZIP archive response.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
const GCS_MARKETPLACE_ZIP_MAX_BYTES: u64 = 128 * 1024 * 1024;

/// The production GCS transport. Redirects are disabled (`Policy::none()`) and
/// response reads are capped so a misbehaving mirror cannot pivot origins or
/// exhaust memory.
///
/// `base_url` is a field rather than the constant so the loopback test can
/// point this *same* implementation at `http://127.0.0.1:<port>`; production
/// always goes through [`ReqwestMarketplaceGcsTransport::new`], so the only
/// value it ever holds there is [`GCS_MARKETPLACE_BASE_URL`].
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ReqwestMarketplaceGcsTransport {
    client: reqwest::blocking::Client,
    base_url: String,
    max_text_bytes: u64,
    max_archive_bytes: u64,
}

impl ReqwestMarketplaceGcsTransport {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new() -> Result<Self> {
        Self::with_base_url(GCS_MARKETPLACE_BASE_URL)
    }

    /// [`Self::new`] against an explicit mirror root. Not a legacy surface:
    /// the loopback test uses it so the production request path is exercised
    /// (headers, status mapping, body read) instead of a hand-written fake.
    ///
    /// Takes `&str` rather than `impl Into<String>` so a caller holding the
    /// base URL in a `String` passes `&base_url` through ordinary deref
    /// coercion instead of relying on a blanket `From<&String>`.
    pub fn with_base_url(base_url: &str) -> Result<Self> {
        Self::with_base_url_and_limits(
            base_url,
            GCS_MARKETPLACE_LATEST_MAX_BYTES,
            GCS_MARKETPLACE_ZIP_MAX_BYTES,
        )
    }

    fn with_base_url_and_limits(
        base_url: &str,
        max_text_bytes: u64,
        max_archive_bytes: u64,
    ) -> Result<Self> {
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_millis(GCS_MARKETPLACE_ZIP_TIMEOUT_MS))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("could not create the marketplace GCS HTTP client")?;
        Ok(Self {
            client,
            base_url: base_url.to_owned(),
            max_text_bytes,
            max_archive_bytes,
        })
    }

    fn get_limited(
        &self,
        url: &str,
        timeout: Duration,
        max_bytes: u64,
    ) -> MarketplaceGcsTransportResult<Vec<u8>> {
        let response = self
            .client
            .get(url)
            .timeout(timeout)
            .send()
            .map_err(map_reqwest_gcs_error)?;
        let status = response.status();
        if status.is_redirection() {
            return Err(MarketplaceGcsTransportError::new(
                MarketplaceGcsFailureKind::Http(status.as_u16()),
                format!("HTTP {status} redirect; redirects are not followed"),
            ));
        }
        if !status.is_success() {
            return Err(MarketplaceGcsTransportError::new(
                MarketplaceGcsFailureKind::Http(status.as_u16()),
                format!("HTTP {status}"),
            ));
        }
        if response
            .content_length()
            .is_some_and(|length| length > max_bytes)
        {
            return Err(MarketplaceGcsTransportError::new(
                MarketplaceGcsFailureKind::Other,
                format!("GCS response body exceeds {max_bytes} bytes"),
            ));
        }
        let mut bytes = Vec::new();
        response
            .take(max_bytes.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|error| {
                let kind = if error.kind() == std::io::ErrorKind::TimedOut {
                    MarketplaceGcsFailureKind::Timeout
                } else {
                    MarketplaceGcsFailureKind::Other
                };
                MarketplaceGcsTransportError::new(kind, error.to_string())
            })?;
        if bytes.len() as u64 > max_bytes {
            return Err(MarketplaceGcsTransportError::new(
                MarketplaceGcsFailureKind::Other,
                format!("GCS response body exceeds {max_bytes} bytes"),
            ));
        }
        Ok(bytes)
    }
}

impl MarketplaceGcsTransport for ReqwestMarketplaceGcsTransport {
    fn base_url(&self) -> &str {
        &self.base_url
    }

    fn get_text(&mut self, url: &str, timeout: Duration) -> MarketplaceGcsTransportResult<String> {
        let body = self.get_limited(url, timeout, self.max_text_bytes)?;
        String::from_utf8(body).map_err(|error| {
            MarketplaceGcsTransportError::new(MarketplaceGcsFailureKind::Other, error.to_string())
        })
    }

    fn get_bytes(
        &mut self,
        url: &str,
        timeout: Duration,
    ) -> MarketplaceGcsTransportResult<Vec<u8>> {
        self.get_limited(url, timeout, self.max_archive_bytes)
    }
}

/// `axios.isAxiosError`'s three buckets before a response exists (`:197-201`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn map_reqwest_gcs_error(error: reqwest::Error) -> MarketplaceGcsTransportError {
    let kind = if error.is_timeout() {
        MarketplaceGcsFailureKind::Timeout
    } else if error.is_status() {
        MarketplaceGcsFailureKind::Other
    } else {
        MarketplaceGcsFailureKind::Network
    };
    MarketplaceGcsTransportError::new(kind, error.to_string())
}

/// `classifyGcsError`'s fs arm (`:202-207`) over a `std::io::Error`. Windows
/// reports Win32 codes rather than POSIX errno values, so the two codes with a
/// distinct legacy bucket are matched by number on both platforms
/// (`ENOSPC`/`ERROR_DISK_FULL`) and the rest fall through `ErrorKind`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn gcs_io_failure_kind(error: &std::io::Error) -> MarketplaceGcsFailureKind {
    match error.raw_os_error() {
        Some(28 | 112) => return MarketplaceGcsFailureKind::Fs("ENOSPC"),
        _ => {}
    }
    match error.kind() {
        std::io::ErrorKind::PermissionDenied => MarketplaceGcsFailureKind::Fs("EACCES"),
        std::io::ErrorKind::NotFound => MarketplaceGcsFailureKind::Fs("ENOENT"),
        std::io::ErrorKind::NotADirectory => MarketplaceGcsFailureKind::Fs("ENOTDIR"),
        _ => MarketplaceGcsFailureKind::FsOther,
    }
}

/// The fs/zip half of `classifyGcsError` (`:202-215`). A message that is not an
/// `io::Error` but names the zip reader is a `zip_parse`; anything else is
/// `other`, the bucket legacy measured before splitting it.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn gcs_failure_from_error(error: &anyhow::Error) -> (MarketplaceGcsFailureKind, String) {
    let kind = match error.downcast_ref::<std::io::Error>() {
        Some(io) => gcs_io_failure_kind(io),
        None => {
            let message = format!("{error:#}");
            if message.contains("invalid ZIP") || message.to_lowercase().contains("unzip") {
                MarketplaceGcsFailureKind::ZipParse
            } else {
                MarketplaceGcsFailureKind::Other
            }
        }
    };
    (kind, format!("{error:#}"))
}

/// [`gcs_failure_from_error`] for a direct `fs::*` result. The call sites below
/// hold a bare `std::io::Error`, not the `anyhow::Error` the classifier takes;
/// wrapping it keeps the `downcast_ref::<std::io::Error>()` arm as the one that
/// decides the kind, so the io buckets (`EACCES`/`ENOENT`/`ENOTDIR`/other) are
/// reached exactly as they are for an error that already travelled through
/// `?`/`with_context`. Wrapping is lossless: `anyhow::Error::new(io)`
/// downcasts back to `std::io::Error`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn gcs_failure_from_io(error: std::io::Error) -> (MarketplaceGcsFailureKind, String) {
    gcs_failure_from_error(&anyhow::Error::new(error))
}

/// `outcome` of one fetch (`:73`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum MarketplaceGcsOutcome {
    Noop,
    Updated,
    Failed,
}

impl MarketplaceGcsOutcome {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Noop => "noop",
            Self::Updated => "updated",
            Self::Failed => "failed",
        }
    }
}

/// What [`fetch_official_marketplace_from_gcs`] did, including the fields the
/// `tengu_plugin_remote_fetch` record carries.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct MarketplaceGcsFetch {
    /// The SHA the mirror reported — `Some` for `noop` and `updated`, `None`
    /// for every failure.
    pub sha: Option<String>,
    pub outcome: MarketplaceGcsOutcome,
    /// Zip size, set once the download succeeded.
    pub bytes: Option<u64>,
    pub error_kind: Option<MarketplaceGcsFailureKind>,
    pub duration_ms: u64,
}

impl Default for MarketplaceGcsFetch {
    fn default() -> Self {
        Self {
            sha: None,
            outcome: MarketplaceGcsOutcome::Failed,
            bytes: None,
            error_kind: None,
            duration_ms: 0,
        }
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl MarketplaceGcsFetch {
    /// The trait's contract: `Some(sha)` on success (including the no-op
    /// sentinel hit), `None` on any failure.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn succeeded(&self) -> bool {
        self.sha.is_some()
    }

    /// `logEvent('tengu_plugin_remote_fetch', {...})` (`:159-168`), the
    /// marketplace-specific variant that also reports `source`, `host` and
    /// `is_official` (the shared [`plugin_fetch_event`] cannot).
    pub fn event(&self) -> Value {
        let mut event = serde_json::Map::new();
        event.insert("source".into(), "marketplace_gcs".into());
        event.insert("host".into(), GCS_MARKETPLACE_HOST.into());
        event.insert("is_official".into(), true.into());
        event.insert("outcome".into(), self.outcome.as_str().into());
        event.insert("duration_ms".into(), self.duration_ms.into());
        if let Some(bytes) = self.bytes {
            event.insert("bytes".into(), bytes.into());
        }
        if let Some(sha) = &self.sha {
            event.insert("sha".into(), sha.clone().into());
        }
        if let Some(kind) = self.error_kind {
            event.insert("error_kind".into(), kind.as_str().into());
        }
        Value::Object(event)
    }
}

/// Remove extraction staging trees left beside the install location by a
/// process that crashed between `tempdir` creation and the atomic swap.
///
/// Only directories carrying [`GCS_MARKETPLACE_STAGING_PREFIX`] and older than
/// `older_than` are candidates, so a concurrent fetch (whose tree is fresh) is
/// never reaped. Returns how many trees were removed; failures are left for the
/// next call rather than turning a cleanup problem into a fetch failure.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn cleanup_stale_gcs_staging_dirs(parent: &Path, older_than: Duration) -> usize {
    let Ok(entries) = fs::read_dir(parent) else {
        return 0;
    };
    let now = std::time::SystemTime::now();
    let mut removed = 0;
    for entry in entries.flatten() {
        if !entry
            .file_name()
            .to_string_lossy()
            .starts_with(GCS_MARKETPLACE_STAGING_PREFIX)
        {
            continue;
        }
        // `file_type` does not follow symlinks, so a link named like a staging
        // tree is never recursed into or removed as a directory.
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => {}
            _ => continue,
        }
        let Ok(modified) = entry.metadata().and_then(|metadata| metadata.modified()) else {
            continue;
        };
        if now.duration_since(modified).unwrap_or_default() < older_than {
            continue;
        }
        if remove_tree(&entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// The worker of [`fetch_official_marketplace_from_gcs`], with the containment
/// guard already applied.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct MarketplaceGcsDownload {
    sha: String,
    bytes: Option<u64>,
    updated: bool,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn fetch_official_marketplace_gcs_inner(
    install_location: &Path,
    transport: &mut dyn MarketplaceGcsTransport,
) -> std::result::Result<MarketplaceGcsDownload, (MarketplaceGcsFailureKind, String)> {
    // `GCS_BASE` comes from the transport so the production implementation is
    // the one the loopback test drives; a fake inherits the same default.
    let base_url = transport.base_url().trim_end_matches('/').to_owned();
    let latest = transport
        .get_text(
            &format!("{base_url}/latest"),
            Duration::from_millis(GCS_MARKETPLACE_LATEST_TIMEOUT_MS),
        )
        .map_err(|error| (error.kind, error.message))?;
    let sha = latest.trim().to_owned();
    if sha.is_empty() {
        return Err((
            MarketplaceGcsFailureKind::EmptyLatest,
            "latest pointer returned empty body".to_owned(),
        ));
    }

    let sentinel = install_location.join(GCS_MARKETPLACE_SENTINEL);
    let current = read_text_with_limit(&sentinel, 128, "marketplace sentinel")
        .ok()
        .map(|text| text.trim().to_owned());
    if current.as_deref() == Some(sha.as_str()) {
        return Ok(MarketplaceGcsDownload {
            sha,
            bytes: None,
            updated: false,
        });
    }

    let archive = transport
        .get_bytes(
            &format!("{base_url}/{sha}.zip"),
            Duration::from_millis(GCS_MARKETPLACE_ZIP_TIMEOUT_MS),
        )
        .map_err(|error| (error.kind, error.message))?;
    let bytes = archive.len() as u64;
    // The same `unzipFile` limits legacy's `unzipFile(zipBuf)` applies
    // (`src/utils/dxt/zip.ts:63-102`): zip-slip, encryption, method, sizes and
    // compression ratio, all checked before the first byte is written.
    let entries = parse_zip_entries(&archive).map_err(|error| gcs_failure_from_error(&error))?;
    validate_bundle_entries(&entries, archive.len())
        .map_err(|error| gcs_failure_from_error(&error))?;

    // Stage under a unique sibling directory, not a fixed `<install>.staging`.
    // The fixed name let two concurrent refreshes extract into the same tree,
    // so one process could publish a half-written file from the other. The
    // install location itself is only replaced at the end.
    let staging_parent = install_location.parent().ok_or((
        MarketplaceGcsFailureKind::FsOther,
        format!(
            "install location has no parent directory: {}",
            install_location.display()
        ),
    ))?;
    fs::create_dir_all(staging_parent).map_err(gcs_failure_from_io)?;
    let staging = tempfile::Builder::new()
        .prefix(GCS_MARKETPLACE_STAGING_PREFIX)
        .tempdir_in(staging_parent)
        .map_err(gcs_failure_from_io)?;
    let staging_path = staging.path().to_path_buf();
    for entry in &entries {
        let Some(relative) = entry.name.strip_prefix(GCS_MARKETPLACE_ARC_PREFIX) else {
            continue;
        };
        if relative.is_empty() || relative.ends_with('/') || relative.ends_with('\\') {
            // The prefix directory entry and any subdirectory entry.
            continue;
        }
        let mut target = staging_path.clone();
        for part in relative.split(['/', '\\']) {
            if part.is_empty() || part == "." {
                continue;
            }
            target.push(part);
        }
        if !target.starts_with(&staging_path) {
            return Err((
                MarketplaceGcsFailureKind::ZipParse,
                format!(
                    "Unsafe file path detected: \"{}\". Path traversal or absolute paths are not allowed.",
                    entry.name
                ),
            ));
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(gcs_failure_from_io)?;
        }
        let data =
            bundle_entry_data(&archive, entry).map_err(|error| gcs_failure_from_error(&error))?;
        fs::write(&target, data).map_err(gcs_failure_from_io)?;
    }
    fs::write(staging_path.join(GCS_MARKETPLACE_SENTINEL), &sha).map_err(gcs_failure_from_io)?;

    // The atomic swap: remove the old tree, then rename the staging tree in.
    // Brief window without an install location, acceptable for a background
    // refresh — a crash here is repaired by the next startup.
    remove_tree(install_location).map_err(|error| gcs_failure_from_error(&error))?;
    let staging_path = staging.keep();
    if let Err(error) = fs::rename(&staging_path, install_location) {
        let _ = remove_tree(&staging_path);
        return Err(gcs_failure_from_io(error));
    }

    Ok(MarketplaceGcsDownload {
        sha,
        bytes: Some(bytes),
        updated: true,
    })
}

/// Node's `path.resolve` (used by the guards below) through the in-tree
/// host-semantics resolver. It makes a path absolute and folds `.`/`..` without
/// dereferencing symlinks, which is what legacy compares against the cache dir.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn node_resolve_path(path: &Path) -> PathBuf {
    let cwd = std::env::current_dir()
        .map(|cwd| cwd.to_string_lossy().into_owned())
        .unwrap_or_else(|_| ".".to_owned());
    PathBuf::from(crate::sandbox::host_resolve(
        &[&path.to_string_lossy()],
        &cwd,
        cfg!(windows),
    ))
}

/// `installLocation` must live inside the marketplaces cache dir (`:57-65`).
/// Returns the resolved location, or `None` when legacy would refuse.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn install_location_inside_cache(install_location: &Path, cache_dir: &Path) -> Option<PathBuf> {
    let cache = node_resolve_path(cache_dir);
    let location = node_resolve_path(install_location);
    (location == cache || location.starts_with(&cache)).then_some(location)
}

/// `fetchOfficialMarketplaceFromGcs` (`officialMarketplaceGcs.ts:47-170`).
///
/// Fetches the `latest` pointer, compares it with the `.gcs-sha` sentinel,
/// downloads and extracts `{sha}.zip` into a unique staging directory beside
/// the install location and swaps it into place. The returned record is the telemetry payload; callers
/// decide the fallback from [`MarketplaceGcsFetch::succeeded`].
///
/// `waitForScrollIdle` (`:70`) has no counterpart here: the mount runs this on
/// a background thread, so there is no scroll loop to yield to.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn fetch_official_marketplace_from_gcs(
    install_location: &Path,
    marketplaces_cache_dir: &Path,
    transport: &mut dyn MarketplaceGcsTransport,
    log_debug: &mut dyn FnMut(&str, OfficialMarketplaceLogLevel),
) -> MarketplaceGcsFetch {
    let started = std::time::Instant::now();
    let mut fetch = MarketplaceGcsFetch::default();
    let Some(install_location) =
        install_location_inside_cache(install_location, marketplaces_cache_dir)
    else {
        log_debug(
            &format!(
                "fetchOfficialMarketplaceFromGcs: refusing path outside cache dir: {}",
                install_location.display()
            ),
            OfficialMarketplaceLogLevel::Error,
        );
        fetch.duration_ms = started.elapsed().as_millis() as u64;
        return fetch;
    };

    // Sweep crash leftovers before this fetch can create a new staging tree.
    // The age gate keeps a concurrent process's live extraction untouched.
    if let Some(parent) = install_location.parent() {
        let removed = cleanup_stale_gcs_staging_dirs(parent, GCS_MARKETPLACE_STAGING_MAX_AGE);
        if removed > 0 {
            log_debug(
                &format!(
                    "fetchOfficialMarketplaceFromGcs: removed {removed} stale staging \
                     director{}",
                    if removed == 1 { "y" } else { "ies" }
                ),
                OfficialMarketplaceLogLevel::Debug,
            );
        }
    }

    match fetch_official_marketplace_gcs_inner(&install_location, transport) {
        Ok(download) => {
            fetch.sha = Some(download.sha);
            fetch.bytes = download.bytes;
            fetch.outcome = if download.updated {
                MarketplaceGcsOutcome::Updated
            } else {
                MarketplaceGcsOutcome::Noop
            };
        }
        Err((kind, message)) => {
            log_debug(
                &format!("Official marketplace GCS fetch failed: {message}"),
                OfficialMarketplaceLogLevel::Warn,
            );
            fetch.error_kind = Some(kind);
        }
    }
    fetch.duration_ms = started.elapsed().as_millis() as u64;
    fetch
}

/// The process sinks a production host writes to. Injected so a test can run
/// the state machine without touching the debug log, the error log or the clock
/// — the same seam discipline as `PluginDirEnv`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ProcessHostIo<'a> {
    pub log_debug: Box<dyn FnMut(&str, OfficialMarketplaceLogLevel) + 'a>,
    pub log_error: Box<dyn FnMut(&str) + 'a>,
    pub log_install_event: Box<dyn FnMut(OfficialMarketplaceInstallEvent) + 'a>,
    pub now_ms: Box<dyn FnMut() -> u64 + 'a>,
    pub now_iso8601: Box<dyn FnMut() -> String + 'a>,
    /// `process.env[name]` — `None` when unset or empty.
    pub env_var: Box<dyn Fn(&str) -> Option<String> + 'a>,
    /// `checkGitAvailable()`.
    pub git_available: Box<dyn FnMut() -> bool + 'a>,
    /// `markGitUnavailable()`.
    pub mark_git_unavailable: Box<dyn FnMut() + 'a>,
}

impl ProcessHostIo<'static> {
    /// `logForDebugging` / `logError` / `logEvent` / `Date.now()` /
    /// `process.env` / the git availability probe.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn production() -> Self {
        Self {
            log_debug: Box::new(|message, level| {
                // Marketplace source URLs and git errors can echo embedded
                // credentials; the debug log is a durable, shareable file, so
                // scrub the same shapes the error sink scrubs.
                let message = crate::error_log::redact_credentials(message);
                crate::diagnostics::log_for_debugging(&message, level.to_diagnostics());
            }),
            log_error: Box::new(|message| crate::error_log::log_error(message)),
            // No analytics exporter exists in this build. The record is dropped
            // here for the same reason `plugin_fetch_event` returns its metadata
            // to the caller instead of exporting it.
            log_install_event: Box::new(|_| {}),
            now_ms: Box::new(now_millis),
            now_iso8601: Box::new(now_iso8601),
            env_var: Box::new(|name| std::env::var(name).ok().filter(|value| !value.is_empty())),
            git_available: Box::new(check_git_available),
            mark_git_unavailable: Box::new(mark_git_unavailable),
        }
    }
}

/// The production [`OfficialMarketplaceStartupHost`].
///
/// Every non-network leg maps one-to-one onto an existing function; the two
/// legs with no implementation in this tree are injected:
///
/// * `fetch_from_gcs` — [`fetch_official_marketplace_from_gcs`] plus
///   [`ReqwestMarketplaceGcsTransport`].
/// * `add_marketplace_source` — legacy's `addMarketplaceSource({source:
///   'github', repo: 'anthropics/claude-plugins-official'})`, i.e. a git clone
///   into the cache. `commands.rs::add_marketplace_text_in` prints CLI text, so
///   it cannot be reused; the caller supplies the non-printing equivalent.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ProcessOfficialMarketplaceStartupHost<'a> {
    config_root: PathBuf,
    paths: crate::config::SettingsPaths,
    policy: Option<Value>,
    cached_growth_book_features: Option<Value>,
    fetch_from_gcs: Box<dyn FnMut(&Path, &Path) -> Option<String> + 'a>,
    add_marketplace_source: Box<dyn FnMut(&Path) -> Result<()> + 'a>,
    io: ProcessHostIo<'a>,
}

impl<'a> ProcessOfficialMarketplaceStartupHost<'a> {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(
        config_root: impl Into<PathBuf>,
        paths: crate::config::SettingsPaths,
        policy: Option<Value>,
        cached_growth_book_features: Option<Value>,
        fetch_from_gcs: impl FnMut(&Path, &Path) -> Option<String> + 'a,
        add_marketplace_source: impl FnMut(&Path) -> Result<()> + 'a,
    ) -> Self {
        Self::with_io(
            config_root,
            paths,
            policy,
            cached_growth_book_features,
            fetch_from_gcs,
            add_marketplace_source,
            ProcessHostIo::production(),
        )
    }

    /// [`Self::new`] with the process sinks and clock supplied instead of the
    /// real ones.
    pub fn with_io(
        config_root: impl Into<PathBuf>,
        paths: crate::config::SettingsPaths,
        policy: Option<Value>,
        cached_growth_book_features: Option<Value>,
        fetch_from_gcs: impl FnMut(&Path, &Path) -> Option<String> + 'a,
        add_marketplace_source: impl FnMut(&Path) -> Result<()> + 'a,
        io: ProcessHostIo<'a>,
    ) -> Self {
        Self {
            config_root: config_root.into(),
            paths,
            policy,
            cached_growth_book_features,
            fetch_from_gcs: Box::new(fetch_from_gcs),
            add_marketplace_source: Box::new(add_marketplace_source),
            io,
        }
    }

    /// `getMarketplacesCacheDir()/claude-plugins-official` — the location both
    /// the GCS branch and `addMarketplaceSource` install into.
    pub fn official_install_location(&self) -> PathBuf {
        marketplace_cache_dir(&self.config_root).join(OFFICIAL_MARKETPLACE_NAME)
    }
}

impl OfficialMarketplaceStartupHost for ProcessOfficialMarketplaceStartupHost<'_> {
    fn auto_install_disabled(&mut self) -> bool {
        crate::config::is_env_truthy(
            &(self.io.env_var)(OFFICIAL_MARKETPLACE_AUTOINSTALL_DISABLE_ENV).unwrap_or_default(),
        )
    }

    fn load_known_marketplaces(&mut self) -> Result<BTreeMap<String, KnownMarketplace>> {
        read_known_marketplaces(&self.config_root)
    }

    fn save_known_marketplaces(
        &mut self,
        marketplaces: &BTreeMap<String, KnownMarketplace>,
    ) -> Result<()> {
        write_known_marketplaces(&self.config_root, marketplaces)
    }

    fn marketplaces_cache_dir(&mut self) -> PathBuf {
        marketplace_cache_dir(&self.config_root)
    }

    fn is_source_allowed_by_policy(&mut self) -> bool {
        official_marketplace_allowed_by_policy(self.policy.as_ref())
    }

    fn fetch_from_gcs(&mut self, install_location: &Path, cache_dir: &Path) -> Option<String> {
        (self.fetch_from_gcs)(install_location, cache_dir)
    }

    fn git_fallback_enabled(&mut self) -> bool {
        official_marketplace_git_fallback_enabled(self.cached_growth_book_features.as_ref())
    }

    fn git_available(&mut self) -> bool {
        (self.io.git_available)()
    }

    fn add_marketplace_source(&mut self) -> Result<()> {
        let install_location = self.official_install_location();
        (self.add_marketplace_source)(&install_location)
    }

    fn mark_git_unavailable(&mut self) {
        (self.io.mark_git_unavailable)()
    }

    fn save_config(&mut self, config: &Value) -> Result<()> {
        crate::config::update_global_config(
            &self.paths.legacy_global_config_file(),
            &crate::config::default_global_config(),
            Some(&self.paths.backup_dir()),
            |current| {
                for key in [
                    OFFICIAL_MARKETPLACE_ATTEMPTED_KEY,
                    OFFICIAL_MARKETPLACE_INSTALLED_KEY,
                    OFFICIAL_MARKETPLACE_FAIL_REASON_KEY,
                    OFFICIAL_MARKETPLACE_RETRY_COUNT_KEY,
                    OFFICIAL_MARKETPLACE_LAST_ATTEMPT_KEY,
                    OFFICIAL_MARKETPLACE_NEXT_RETRY_KEY,
                ] {
                    if let Some(value) = config.get(key) {
                        current[key] = value.clone();
                    } else if let Some(object) = current.as_object_mut() {
                        object.remove(key);
                    }
                }
                Ok(())
            },
        )
    }

    fn log_debug(&mut self, message: &str, level: OfficialMarketplaceLogLevel) {
        (self.io.log_debug)(message, level);
    }

    fn log_error(&mut self, message: &str) {
        (self.io.log_error)(message);
    }

    fn log_install_event(&mut self, event: OfficialMarketplaceInstallEvent) {
        (self.io.log_install_event)(event);
    }

    fn now_ms(&mut self) -> u64 {
        (self.io.now_ms)()
    }

    fn now_iso8601(&mut self) -> String {
        (self.io.now_iso8601)()
    }
}

/// The fire-and-forget startup step `useOfficialMarketplaceNotification`
/// performs: run the decision machine, then derive the notifications
/// (`officialMarketplaceStartupNotifications`, `:15-47`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct OfficialMarketplaceStartupOutcome {
    pub result: OfficialMarketplaceCheckResult,
    pub notifications: Vec<MarketplaceStartupNotification>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn run_official_marketplace_startup_check(
    host: &mut dyn OfficialMarketplaceStartupHost,
    config: &mut Value,
) -> OfficialMarketplaceStartupOutcome {
    let result = check_and_install_official_marketplace(host, config);
    let notifications = official_marketplace_startup_notifications(&result);
    OfficialMarketplaceStartupOutcome {
        result,
        notifications,
    }
}

/// `isLocalMarketplaceSource` (`schemas.ts:1236-1240`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_local_marketplace_source(source: &Value) -> bool {
    matches!(
        source.get("source").and_then(Value::as_str),
        Some("file" | "directory")
    )
}

/// Every side effect of [`refresh_marketplace`], injected.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub trait MarketplaceRefreshHost {
    fn load_known_marketplaces(&mut self) -> Result<BTreeMap<String, KnownMarketplace>>;
    fn save_known_marketplaces(
        &mut self,
        marketplaces: &BTreeMap<String, KnownMarketplace>,
    ) -> Result<()>;
    /// `getMarketplacesCacheDir()`.
    fn marketplaces_cache_dir(&mut self) -> PathBuf;
    /// `seedDirFor(installLocation)` (`marketplaceManager.ts:496-503`).
    fn seed_dir(&mut self, install_location: &Path) -> Option<PathBuf>;
    /// `fetchOfficialMarketplaceFromGcs(installLocation, cacheDir)`.
    fn fetch_from_gcs(&mut self, install_location: &Path, cache_dir: &Path) -> Option<String>;
    /// `getFeatureValue_CACHED_MAY_BE_STALE(..._GIT_FALLBACK, true)`.
    fn git_fallback_enabled(&mut self) -> bool;
    /// `cacheMarketplaceFromGit` / `cacheMarketplaceFromUrl`, i.e. the in-place
    /// update for this source (`:2467-2553`), including the GitHub SSH/HTTPS
    /// fallback and the `disableCredentialHelper` option.
    fn refresh_from_source(
        &mut self,
        name: &str,
        source: &Value,
        install_location: &Path,
        disable_credential_helper: bool,
    ) -> Result<()>;
    /// `readCachedMarketplace(installLocation)` — succeeds only when a readable
    /// `marketplace.json` is still there.
    fn validate_marketplace(&mut self, install_location: &Path) -> Result<()>;
    fn log_debug(&mut self, message: &str, level: OfficialMarketplaceLogLevel);
    fn now_iso8601(&mut self) -> String;
}

/// `refreshMarketplace(name, onProgress, {disableCredentialHelper})`
/// (`marketplaceManager.ts:2365-2575`).
///
/// The progress callback is not modelled: the CLI's caller prints the messages
/// itself, and the autoupdate pass passes `undefined`. `getMarketplace.cache
/// ?.delete(name)` has no counterpart because this port has no memoized
/// `getMarketplace`.
///
/// Every failure except the not-found guard is reported twice, exactly like
/// legacy: `Failed to refresh marketplace <name>: <message>` to the debug log at
/// error level, then the same text wrapped as the returned error.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn refresh_marketplace(
    host: &mut dyn MarketplaceRefreshHost,
    name: &str,
    disable_credential_helper: bool,
) -> Result<()> {
    let mut config = host.load_known_marketplaces()?;
    let available = config.keys().cloned().collect::<Vec<_>>().join(", ");
    let Some(entry) = config.get(name).cloned() else {
        bail!("Marketplace '{name}' not found. Available marketplaces: {available}");
    };

    if entry.source.get("source").and_then(Value::as_str) == Some("settings") {
        host.log_debug(
            &format!("Skipping refresh for settings-sourced marketplace '{name}' — no upstream"),
            OfficialMarketplaceLogLevel::Debug,
        );
        return Ok(());
    }

    let result = refresh_marketplace_in(host, name, &mut config, &entry, disable_credential_helper);
    if let Err(error) = result {
        let message = format!("{error:#}");
        host.log_debug(
            &format!("Failed to refresh marketplace {name}: {message}"),
            OfficialMarketplaceLogLevel::Error,
        );
        return Err(anyhow::anyhow!(
            "Failed to refresh marketplace '{name}': {message}"
        ));
    }
    Ok(())
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn refresh_marketplace_in(
    host: &mut dyn MarketplaceRefreshHost,
    name: &str,
    config: &mut BTreeMap<String, KnownMarketplace>,
    entry: &KnownMarketplace,
    disable_credential_helper: bool,
) -> Result<()> {
    let install_location = entry.install_location.clone();
    let source = entry.source.clone();

    // `:2400-2406` — seed-managed content is owned by the image.
    if let Some(seed_dir) = host.seed_dir(&install_location) {
        bail!(
            "Marketplace '{name}' is seed-managed ({}) and its content is controlled by the seed \
             image. To update: ask your admin to update the seed.",
            seed_dir.display()
        );
    }

    // `:2414-2426` — a remote source must live inside the cache dir; a
    // corrupted value must not make the git leg run in the user's project.
    if !is_local_marketplace_source(&source) {
        let cache_dir = host.marketplaces_cache_dir();
        let resolved_cache = node_resolve_path(&cache_dir);
        let resolved_location = node_resolve_path(&install_location);
        if resolved_location != resolved_cache && !resolved_location.starts_with(&resolved_cache) {
            bail!(
                "Marketplace '{name}' has a corrupted installLocation ({}) — expected a path \
                 inside {}. This can happen after cross-platform path writes or manual edits to \
                 known_marketplaces.json. Run: claude plugin marketplace remove \"{name}\" and \
                 re-add it.",
                install_location.display(),
                cache_dir.display()
            );
        }
    }

    // `:2432-2464` — the official marketplace comes from the GCS mirror. A GCS
    // failure with the kill switch off throws (callers count a non-throwing
    // return as "updated"), otherwise git is the fallback.
    if name == OFFICIAL_MARKETPLACE_NAME {
        let cache_dir = host.marketplaces_cache_dir();
        if host.fetch_from_gcs(&install_location, &cache_dir).is_some() {
            config.insert(
                name.to_owned(),
                KnownMarketplace {
                    last_updated: Some(host.now_iso8601()),
                    ..entry.clone()
                },
            );
            host.save_known_marketplaces(config)?;
            return Ok(());
        }
        if !host.git_fallback_enabled() {
            bail!("Official marketplace GCS fetch failed and git fallback is disabled");
        }
        host.log_debug(
            "Official marketplace GCS failed; falling back to git",
            OfficialMarketplaceLogLevel::Warn,
        );
    }

    match source.get("source").and_then(Value::as_str) {
        Some("github" | "git") => {
            host.refresh_from_source(name, &source, &install_location, disable_credential_helper)?;
            // `:2526-2545` — the repository may have been restructured or
            // deprecated; the marketplace file must still be there.
            if host.validate_marketplace(&install_location).is_err() {
                let source_display =
                    if source.get("source").and_then(Value::as_str) == Some("github") {
                        source
                            .get("repo")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned()
                    } else {
                        redact_url_credentials(
                            source
                                .get("url")
                                .and_then(Value::as_str)
                                .unwrap_or_default(),
                        )
                    };
                let reason = if name == "claude-code-plugins" {
                    "We've deprecated \"claude-code-plugins\" in favor of \"claude-plugins-official\"."
                } else {
                    "This marketplace may have been deprecated or moved to a new location."
                };
                bail!(
                    "The marketplace.json file is no longer present in this repository.\n\n\
                     {reason}\nSource: {source_display}\n\n\
                     You can remove this marketplace with: claude plugin marketplace remove \"{name}\""
                );
            }
        }
        Some("url") => {
            // `:2546-2553` — re-download to the existing file. Legacy does not
            // re-validate the document on this arm.
            host.refresh_from_source(name, &source, &install_location, disable_credential_helper)?;
        }
        Some("file" | "directory") => {
            // `:2554-2558` — nothing to pull; only check the file is still a
            // valid marketplace.
            host.validate_marketplace(&install_location)?;
        }
        _ => bail!("Unsupported marketplace source type for refresh"),
    }

    config.insert(
        name.to_owned(),
        KnownMarketplace {
            last_updated: Some(host.now_iso8601()),
            ..entry.clone()
        },
    );
    host.save_known_marketplaces(config)?;
    host.log_debug(
        &format!("Successfully refreshed marketplace: {name}"),
        OfficialMarketplaceLogLevel::Debug,
    );
    Ok(())
}

/// The refresh pass of `autoUpdateMarketplacesAndPluginsInBackground`
/// (`pluginAutoupdate.ts:244-266`). Legacy runs `Promise.allSettled`; this runs
/// the same refreshes sequentially (one background thread, no shared state) and
/// logs the same per-marketplace warning and summary line.
///
/// Returns the number of failed refreshes, which is what the summary counts.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn refresh_auto_update_marketplaces(
    host: &mut dyn MarketplaceRefreshHost,
    marketplaces: &BTreeSet<String>,
) -> usize {
    let mut failures = 0;
    for name in marketplaces {
        if let Err(error) = refresh_marketplace(host, name, true) {
            let message = format!("{error:#}");
            host.log_debug(
                &format!("Plugin autoupdate: failed to refresh marketplace {name}: {message}"),
                OfficialMarketplaceLogLevel::Warn,
            );
            failures += 1;
        }
    }
    if failures > 0 {
        host.log_debug(
            &format!("Plugin autoupdate: {failures} marketplace refresh(es) failed"),
            OfficialMarketplaceLogLevel::Warn,
        );
    }
    failures
}

/// The production [`MarketplaceRefreshHost`].
///
/// `refresh_from_source` is the one leg with no implementation in this tree
/// (`cacheMarketplaceFromGit` / `cacheMarketplaceFromUrl`), so the caller
/// supplies it; everything else maps onto an existing function.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct ProcessMarketplaceRefreshHost<'a> {
    config_root: PathBuf,
    env: PluginDirEnv,
    cached_growth_book_features: Option<Value>,
    fetch_from_gcs: Box<dyn FnMut(&Path, &Path) -> Option<String> + 'a>,
    refresh_from_source: Box<dyn FnMut(&str, &Value, &Path, bool) -> Result<()> + 'a>,
    io: ProcessHostIo<'a>,
}

impl<'a> ProcessMarketplaceRefreshHost<'a> {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn new(
        config_root: impl Into<PathBuf>,
        env: PluginDirEnv,
        cached_growth_book_features: Option<Value>,
        fetch_from_gcs: impl FnMut(&Path, &Path) -> Option<String> + 'a,
        refresh_from_source: impl FnMut(&str, &Value, &Path, bool) -> Result<()> + 'a,
    ) -> Self {
        Self::with_io(
            config_root,
            env,
            cached_growth_book_features,
            fetch_from_gcs,
            refresh_from_source,
            ProcessHostIo::production(),
        )
    }

    pub fn with_io(
        config_root: impl Into<PathBuf>,
        env: PluginDirEnv,
        cached_growth_book_features: Option<Value>,
        fetch_from_gcs: impl FnMut(&Path, &Path) -> Option<String> + 'a,
        refresh_from_source: impl FnMut(&str, &Value, &Path, bool) -> Result<()> + 'a,
        io: ProcessHostIo<'a>,
    ) -> Self {
        Self {
            config_root: config_root.into(),
            env,
            cached_growth_book_features,
            fetch_from_gcs: Box::new(fetch_from_gcs),
            refresh_from_source: Box::new(refresh_from_source),
            io,
        }
    }
}

impl MarketplaceRefreshHost for ProcessMarketplaceRefreshHost<'_> {
    fn load_known_marketplaces(&mut self) -> Result<BTreeMap<String, KnownMarketplace>> {
        read_known_marketplaces(&self.config_root)
    }

    fn save_known_marketplaces(
        &mut self,
        marketplaces: &BTreeMap<String, KnownMarketplace>,
    ) -> Result<()> {
        write_known_marketplaces(&self.config_root, marketplaces)
    }

    fn marketplaces_cache_dir(&mut self) -> PathBuf {
        marketplace_cache_dir(&self.config_root)
    }

    fn seed_dir(&mut self, install_location: &Path) -> Option<PathBuf> {
        seed_dir_for(&self.env, install_location)
    }

    fn fetch_from_gcs(&mut self, install_location: &Path, cache_dir: &Path) -> Option<String> {
        (self.fetch_from_gcs)(install_location, cache_dir)
    }

    fn git_fallback_enabled(&mut self) -> bool {
        official_marketplace_git_fallback_enabled(self.cached_growth_book_features.as_ref())
    }

    fn refresh_from_source(
        &mut self,
        name: &str,
        source: &Value,
        install_location: &Path,
        disable_credential_helper: bool,
    ) -> Result<()> {
        (self.refresh_from_source)(name, source, install_location, disable_credential_helper)
    }

    fn validate_marketplace(&mut self, install_location: &Path) -> Result<()> {
        load_marketplace_manifest(install_location).map(|_| ())
    }

    fn log_debug(&mut self, message: &str, level: OfficialMarketplaceLogLevel) {
        (self.io.log_debug)(message, level);
    }

    fn now_iso8601(&mut self) -> String {
        (self.io.now_iso8601)()
    }
}

// ===========================================================================
// marketplace source materialization — `cacheMarketplaceFromGit` /
// `cacheMarketplaceFromUrl` (marketplaceManager.ts:1084-1350) and the
// production hosts that wrap them
// ===========================================================================
//
// Until now the two hosts took `fetch_from_gcs`, `add_marketplace_source` and
// `refresh_from_source` as closures, so nothing in the tree actually cloned a
// marketplace: the decision machines were green and the production mount was
// missing (`.loop/24h-100/RESIDUALS.md` §D). The legs below are the production
// half, so `main.rs` only has to pass a config root and a cwd in.

/// `getCachePathForSource` (`marketplaceManager.ts:1355-1367`): the temporary
/// cache-directory name a source materializes under before it is renamed to
/// the manifest's own name. `url` and `git` have no derivable name in legacy
/// either, so they get the `temp_<ms>` spelling — which is why the rename step
/// below always runs for them.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn marketplace_cache_entry_name(source: &Value, now_ms: u64) -> String {
    match source.get("source").and_then(Value::as_str) {
        Some("github") => source
            .get("repo")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .replace('/', "-"),
        Some("npm") => source
            .get("package")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .replace('@', "")
            .replace('/', "-"),
        Some("file") => source
            .get("path")
            .and_then(Value::as_str)
            .map(|path| {
                Path::new(path)
                    .file_name()
                    .map(|name| name.to_string_lossy().replace(".json", ""))
                    .unwrap_or_default()
            })
            .unwrap_or_default(),
        Some("directory") => source
            .get("path")
            .and_then(Value::as_str)
            .map(|path| {
                Path::new(path)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default()
            })
            .unwrap_or_default(),
        _ => format!("temp_{now_ms}"),
    }
}

/// `gitSubmoduleUpdate` (`marketplaceManager.ts:609-644`): after a successful
/// pull, sync submodule working dirs so a marketplace that puts plugins in
/// submodules stays resolvable. Non-fatal by contract — legacy logs a warning
/// and continues — and skipped for sparse clones, which deliberately drop
/// `--recurse-submodules`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn git_submodule_update(
    git: &str,
    cwd: &Path,
    credential_args: &[String],
    report: &mut dyn FnMut(&str, OfficialMarketplaceLogLevel),
) {
    if !cwd.join(".gitmodules").is_file() {
        return;
    }
    let mut args = vec![
        "-c".to_owned(),
        "core.sshCommand=ssh -o BatchMode=yes -o StrictHostKeyChecking=yes".to_owned(),
    ];
    args.extend_from_slice(credential_args);
    for part in [
        "submodule",
        "update",
        "--init",
        "--recursive",
        "--depth",
        "1",
    ] {
        args.push(part.to_owned());
    }
    match run_git(git, &args, Some(cwd)) {
        Ok(result) if result.status_success => {}
        Ok(result) => report(
            &format!("git submodule update failed (non-fatal): {}", result.stderr),
            OfficialMarketplaceLogLevel::Warn,
        ),
        Err(error) => report(
            &format!("git submodule update failed (non-fatal): {error:#}"),
            OfficialMarketplaceLogLevel::Warn,
        ),
    }
}

/// `cacheMarketplaceFromGit` (`marketplaceManager.ts:1084-1178`).
///
/// Pull first — `gitPull` answers non-zero when `cache_path` is missing or has
/// no `.git`, which is the stat-before-operate TOCTOU check legacy avoids by
/// ordering the operations this way. On any pull failure the directory is
/// removed and re-cloned once; there is no internal retry loop beyond that.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn cache_marketplace_from_git(
    git_url: &str,
    cache_path: &Path,
    git_ref: Option<&str>,
    disable_credential_helper: bool,
    git_override: Option<&Path>,
    report: &mut dyn FnMut(&str, OfficialMarketplaceLogLevel),
) -> Result<()> {
    let git = resolve_git_executable(git_override)?;
    let credential_args: Vec<String> = if disable_credential_helper {
        vec!["-c".to_owned(), "credential.helper=".to_owned()]
    } else {
        Vec::new()
    };

    if cache_path.join(".git").is_dir() {
        let mut pull_args = credential_args.clone();
        pull_args.push("pull".to_owned());
        pull_args.push("origin".to_owned());
        match git_ref {
            Some(git_ref) => {
                // Explicit ref: `gitPull` fetches and checks out the ref before
                // pulling it, so a branch that appeared since the last clone is
                // visible. Any step failing falls through to the re-clone below,
                // which is what legacy does on a non-zero `gitPull`.
                let mut fetch = credential_args.clone();
                fetch.extend(["fetch".to_owned(), "origin".to_owned(), git_ref.to_owned()]);
                let mut checkout = credential_args.clone();
                checkout.extend(["checkout".to_owned(), git_ref.to_owned()]);
                pull_args.push(git_ref.to_owned());
                let fetched = run_git(&git, &fetch, Some(cache_path))?.status_success;
                let updated = fetched
                    && run_git(&git, &checkout, Some(cache_path))?.status_success
                    && run_git(&git, &pull_args, Some(cache_path))?.status_success;
                if updated {
                    git_submodule_update(&git, cache_path, &credential_args, report);
                    return Ok(());
                }
                report(
                    "git pull failed, will re-clone",
                    OfficialMarketplaceLogLevel::Warn,
                );
            }
            None => {
                pull_args.push("HEAD".to_owned());
                if run_git(&git, &pull_args, Some(cache_path))?.status_success {
                    git_submodule_update(&git, cache_path, &credential_args, report);
                    return Ok(());
                }
                report(
                    "git pull failed, will re-clone",
                    OfficialMarketplaceLogLevel::Warn,
                );
            }
        }
    }

    // `:1130-1149` — a stale or half-cloned directory blocks the clone, and the
    // failure message tells the user to delete it by hand (legacy's wording).
    if cache_path.exists() {
        remove_tree(cache_path).with_context(|| {
            format!(
                "Failed to clean up existing marketplace directory. Please manually delete the \
                 directory at {} and try again.",
                cache_path.display()
            )
        })?;
        report(
            &format!(
                "Found stale marketplace directory at {}, cleaning up to allow re-clone",
                cache_path.display()
            ),
            OfficialMarketplaceLogLevel::Warn,
        );
    }
    if let Some(parent) = cache_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", parent.display()))?;
    }

    // `gitClone` (`:803-843`): `--depth 1`, submodules on the non-sparse path,
    // fail-closed SSH, and no credential prompt.
    let mut args = vec![
        "-c".to_owned(),
        "core.sshCommand=ssh -o BatchMode=yes -o StrictHostKeyChecking=yes".to_owned(),
        "clone".to_owned(),
        "--depth".to_owned(),
        "1".to_owned(),
        "--recurse-submodules".to_owned(),
        "--shallow-submodules".to_owned(),
    ];
    if let Some(git_ref) = git_ref {
        args.push("--branch".to_owned());
        args.push(git_ref.to_owned());
    }
    args.push(git_url.to_owned());
    args.push(cache_path.to_string_lossy().into_owned());
    let clone = run_git(&git, &args, None)?;
    if !clone.status_success {
        // Best-effort: a partial tree is re-detected and removed next time.
        let _ = remove_tree(cache_path);
        bail!(
            "Failed to clone marketplace repository: {}",
            git_failure_text(&clone, git_url)
        );
    }
    Ok(())
}

/// `cacheMarketplaceFromUrl` (`marketplaceManager.ts:1256-1350`).
///
/// One conditional `User-Agent` last (`:1273-1277`), a 10 s timeout, legacy's
/// three named failures, then the document must pass the same
/// `PluginMarketplaceSchema` gate every reader uses —
/// [`parse_marketplace_manifest`] runs **before** the cache file is written, so
/// a rejected marketplace leaves nothing behind for the next reader to choke on.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn cache_marketplace_from_url(
    url: &str,
    cache_path: &Path,
    custom_headers: Option<&serde_json::Map<String, Value>>,
) -> Result<()> {
    cache_marketplace_from_url_with_limit(
        url,
        cache_path,
        custom_headers,
        MAX_PLUGIN_MANIFEST_BYTES,
    )
}

fn cache_marketplace_from_url_with_limit(
    url: &str,
    cache_path: &Path,
    custom_headers: Option<&serde_json::Map<String, Value>>,
    max_bytes: u64,
) -> Result<()> {
    let redacted = redact_url_credentials(url);
    let parsed =
        reqwest::Url::parse(url).with_context(|| format!("invalid marketplace URL: {url}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        bail!("marketplace URL must be an http(s) URL");
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("marketplace URL cannot contain embedded credentials");
    }
    let mut request = reqwest::blocking::Client::builder()
        .timeout(Duration::from_millis(10_000))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("could not create the marketplace HTTP client")?
        .get(parsed)
        // Legacy attaches this last so a custom header cannot override it.
        .header(reqwest::header::USER_AGENT, "Claude-Code-Plugin-Manager");
    if let Some(headers) = custom_headers {
        for (name, value) in headers {
            let header_name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
                .with_context(|| format!("invalid marketplace header name: {name}"))?;
            let header_value = value
                .as_str()
                .context("marketplace header values must be strings")?
                .parse::<reqwest::header::HeaderValue>()
                .with_context(|| format!("invalid marketplace header value: {name}"))?;
            request = request.header(header_name, header_value);
        }
    }
    let response = request.send().map_err(|error| {
        if error.is_timeout() {
            anyhow::anyhow!(
                "Request timed out while downloading marketplace from {redacted}. The server may \
                 be slow or unreachable.\n\nTechnical details: {error}"
            )
        } else if error.is_connect() {
            anyhow::anyhow!(
                "Could not connect to {redacted}. Please check your internet connection and \
                 verify the URL is correct.\n\nTechnical details: {error}"
            )
        } else {
            anyhow::anyhow!("Failed to download marketplace from {redacted}: {error}")
        }
    })?;
    let status = response.status();
    if status.is_redirection() {
        bail!(
            "HTTP {status} redirect while downloading marketplace from {redacted}; redirects are \
             not followed."
        );
    }
    if !status.is_success() {
        bail!(
            "HTTP {status} error while downloading marketplace from {redacted}. The marketplace \
             file may not exist at this URL."
        );
    }
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes)
    {
        bail!(
            "Failed to download marketplace from {redacted}: response body exceeds {max_bytes} \
             bytes"
        );
    }
    let mut bytes = Vec::new();
    response
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| {
            anyhow::anyhow!("Failed to download marketplace from {redacted}: {error}")
        })?;
    if bytes.len() as u64 > max_bytes {
        bail!(
            "Failed to download marketplace from {redacted}: response body exceeds {max_bytes} \
             bytes"
        );
    }
    // `:1316-1332` — the document is validated **before** the cache is touched,
    // so a rejected marketplace leaves no file behind for the next reader to
    // choke on. Legacy validates `response.data`; this validates the same bytes
    // through the shared reader, which is the gate every consumer uses.
    let text = String::from_utf8(bytes)
        .with_context(|| format!("marketplace URL returned non-UTF-8 bytes: {redacted}"))?;
    let value: Value = serde_json::from_str(&text)
        .with_context(|| format!("Invalid JSON from marketplace URL: {redacted}"))?;
    let root = cache_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    parse_marketplace_manifest(&value, root, cache_path.to_path_buf())
        .with_context(|| format!("Invalid marketplace schema from URL: {redacted}"))?;
    if let Some(parent) = cache_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", parent.display()))?;
    }
    write_atomic(cache_path, &serde_json::to_string_pretty(&value)?)?;
    Ok(())
}

/// `loadAndCacheMarketplace` (`marketplaceManager.ts:1433-1749`) for the
/// remote kinds, returning the `installLocation` it records.
///
/// The temporary name comes from [`marketplace_cache_entry_name`], the document
/// is re-read after materialization to learn the marketplace's **own** name,
/// and the temp path is renamed to `{cache}/{name}` — with the same strict
/// subdirectory guard legacy applies before the `rm` (`:1710-1720`). A rename
/// failure removes the temp tree rather than leaving two copies behind
/// (`:1750-1766`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn materialize_marketplace_source(
    cache_dir: &Path,
    source: &Value,
    git_override: Option<PathBuf>,
) -> Result<PathBuf> {
    let kind = source
        .get("source")
        .and_then(Value::as_str)
        .context("marketplace source is missing source kind")?;
    let git_ref = source.get("ref").and_then(Value::as_str);
    let mut quiet = |_: &str, _: OfficialMarketplaceLogLevel| {};
    fs::create_dir_all(cache_dir)
        .with_context(|| format!("could not create {}", cache_dir.display()))?;
    let temp_name = marketplace_cache_entry_name(source, now_millis());

    let temporary = match kind {
        "url" => {
            let url = source
                .get("url")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .context("URL marketplace source is missing url")?;
            let path = cache_dir.join(format!("{temp_name}.json"));
            let headers = source.get("headers").and_then(Value::as_object);
            cache_marketplace_from_url(url, &path, headers)?;
            path
        }
        "github" => {
            let repo = source
                .get("repo")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .context("GitHub marketplace source is missing repo")?;
            if !is_github_repo(repo) {
                bail!("Invalid GitHub repository format: {repo}. Expected format: owner/repo");
            }
            let ssh_url = format!("git@github.com:{repo}.git");
            let https_url = format!("https://github.com/{repo}.git");
            let path = cache_dir.join(&temp_name);
            // `:1466-1592` — remote mode has no SSH keys (CCR), so it goes
            // straight to HTTPS; otherwise the SSH probe picks the primary and
            // the other protocol is the single fallback.
            let primary_is_ssh = !crate::analytics::is_env_truthy(
                std::env::var("CLAUDE_CODE_REMOTE").ok().as_deref(),
            ) && github_ssh_likely_configured();
            let primary = if primary_is_ssh { &ssh_url } else { &https_url };
            let fallback = if primary_is_ssh { &https_url } else { &ssh_url };
            match cache_marketplace_from_git(
                primary,
                &path,
                git_ref,
                false,
                git_override.as_deref(),
                &mut quiet,
            ) {
                Ok(()) => {}
                Err(primary_error) => {
                    let _ = remove_tree(&path);
                    cache_marketplace_from_git(
                        fallback,
                        &path,
                        git_ref,
                        false,
                        git_override.as_deref(),
                        &mut quiet,
                    )
                    .with_context(|| format!("{primary_error:#}"))?;
                }
            }
            path
        }
        "git" => {
            let url = source
                .get("url")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .context("git marketplace source is missing url")?;
            validate_git_url(url)?;
            let path = cache_dir.join(&temp_name);
            cache_marketplace_from_git(
                url,
                &path,
                git_ref,
                false,
                git_override.as_deref(),
                &mut quiet,
            )?;
            path
        }
        other => bail!("marketplace source '{other}' has no production materialization"),
    };

    // `:1594-1615` — the manifest lives at the source's `path` when one is
    // given, else `.claude-plugin/marketplace.json` inside the materialized
    // tree. A `url` source is the document itself (legacy downloads exactly one
    // JSON file and reads it in place), so it has no nested manifest at all.
    let manifest_path = if kind == "url" {
        temporary.clone()
    } else {
        source
            .get("path")
            .and_then(Value::as_str)
            .map(|relative| {
                relative
                    .split('/')
                    .fold(temporary.clone(), |path, part| path.join(part))
            })
            .unwrap_or_else(|| temporary.join(".claude-plugin").join("marketplace.json"))
    };
    let manifest = load_marketplace_manifest(&manifest_path).with_context(|| {
        format!(
            "Failed to parse marketplace file at {}",
            manifest_path.display()
        )
    })?;
    let name = manifest.name.clone();
    let final_location = cache_dir.join(&name);
    if final_location != temporary {
        let resolved_final = node_resolve_path(&final_location);
        let resolved_cache = node_resolve_path(cache_dir);
        if resolved_final == resolved_cache || !resolved_final.starts_with(&resolved_cache) {
            let _ = remove_tree(&temporary);
            bail!("Marketplace name '{name}' resolves to a path outside the cache directory");
        }
        remove_tree(&final_location)?;
        if let Err(error) = fs::rename(&temporary, &final_location) {
            let _ = remove_tree(&temporary);
            return Err(error).with_context(|| {
                format!(
                    "Failed to finalize marketplace cache. Please manually delete the directory \
                     at {} if it exists and try again.",
                    final_location.display()
                )
            });
        }
    }
    Ok(final_location)
}

/// `isGitHubSshLikelyConfigured` (`marketplaceManager.ts:723-761`).
///
/// Fail-closed: `StrictHostKeyChecking=yes` means an unknown `github.com` host
/// key routes the user to HTTPS instead of silently populating `known_hosts`,
/// which is what blocks a network-level MITM on first contact. GitHub answers a
/// successful `-T` with exit 1 and "successfully authenticated"; any other
/// outcome (including the 3 s timeout or no `ssh` at all) means "use HTTPS".
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn github_ssh_likely_configured() -> bool {
    if !command_on_path("ssh") {
        return false;
    }
    let Ok(output) = std::process::Command::new("ssh")
        .args([
            "-T",
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=2",
            "-o",
            "StrictHostKeyChecking=yes",
            "git@github.com",
        ])
        .env("GIT_TERMINAL_PROMPT", GIT_TERMINAL_PROMPT)
        .env("GIT_ASKPASS", "")
        .stdin(std::process::Stdio::null())
        .output()
    else {
        return false;
    };
    if output.status.code() != Some(1) {
        return false;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    stdout.contains("successfully authenticated") || stderr.contains("successfully authenticated")
}

/// Register a marketplace that was materialized on disk, i.e. the config write
/// `addMarketplaceSource` performs after `loadAndCacheMarketplace`
/// (`marketplaceManager.ts:1913-1919`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn register_materialized_marketplace(
    config_root: &Path,
    source: &Value,
    install_location: &Path,
) -> Result<()> {
    let manifest = load_marketplace_manifest(install_location)?;
    let mut known = read_known_marketplaces(config_root)?;
    known.insert(
        manifest.name.clone(),
        KnownMarketplace {
            name: manifest.name,
            source: source.clone(),
            install_location: install_location.to_path_buf(),
            last_updated: Some(now_iso8601()),
            auto_update: None,
        },
    );
    write_known_marketplaces(config_root, &known)
}

/// The in-place update `refreshMarketplace` asks `cacheMarketplaceFromGit` /
/// `cacheMarketplaceFromUrl` for (`marketplaceManager.ts:2466-2561`).
///
/// The GitHub arm keeps legacy's SSH/HTTPS selection and its single fallback;
/// a `git` source uses its URL verbatim (no fallback is available there).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn refresh_marketplace_source(
    source: &Value,
    install_location: &Path,
    disable_credential_helper: bool,
    git_override: Option<&Path>,
    report: &mut dyn FnMut(&str, OfficialMarketplaceLogLevel),
) -> Result<()> {
    let kind = source
        .get("source")
        .and_then(Value::as_str)
        .context("marketplace source is missing source kind")?;
    let git_ref = source.get("ref").and_then(Value::as_str);
    match kind {
        "github" => {
            let repo = source
                .get("repo")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .context("GitHub marketplace source is missing repo")?;
            if !is_github_repo(repo) {
                bail!("Invalid GitHub repository format: {repo}. Expected format: owner/repo");
            }
            let ssh_url = format!("git@github.com:{repo}.git");
            let https_url = format!("https://github.com/{repo}.git");
            if crate::analytics::is_env_truthy(std::env::var("CLAUDE_CODE_REMOTE").ok().as_deref())
            {
                return cache_marketplace_from_git(
                    &https_url,
                    install_location,
                    git_ref,
                    disable_credential_helper,
                    git_override,
                    report,
                );
            }
            let ssh_configured = github_ssh_likely_configured();
            let primary = if ssh_configured { &ssh_url } else { &https_url };
            let fallback = if ssh_configured { &https_url } else { &ssh_url };
            if let Err(primary_error) = cache_marketplace_from_git(
                primary,
                install_location,
                git_ref,
                disable_credential_helper,
                git_override,
                report,
            ) {
                report(
                    &format!(
                        "Marketplace refresh failed with {} for {repo}, falling back to {}",
                        if ssh_configured { "SSH" } else { "HTTPS" },
                        if ssh_configured { "HTTPS" } else { "SSH" }
                    ),
                    OfficialMarketplaceLogLevel::Debug,
                );
                cache_marketplace_from_git(
                    fallback,
                    install_location,
                    git_ref,
                    disable_credential_helper,
                    git_override,
                    report,
                )
                .with_context(|| format!("{primary_error:#}"))?;
            }
            Ok(())
        }
        "git" => {
            let url = source
                .get("url")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .context("git marketplace source is missing url")?;
            validate_git_url(url)?;
            cache_marketplace_from_git(
                url,
                install_location,
                git_ref,
                disable_credential_helper,
                git_override,
                report,
            )
        }
        "url" => {
            let url = source
                .get("url")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .context("URL marketplace source is missing url")?;
            let headers = source.get("headers").and_then(Value::as_object);
            cache_marketplace_from_url(url, install_location, headers)
        }
        other => bail!("Unsupported marketplace source type for refresh: {other}"),
    }
}

/// The `addMarketplaceSource(OFFICIAL_MARKETPLACE_SOURCE)` leg the startup
/// check calls when the GCS mirror fails and git is the fallback: clone
/// `anthropics/claude-plugins-official` into `install_location` and register it.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn add_official_marketplace_source(
    config_root: &Path,
    install_location: &Path,
    git_override: Option<PathBuf>,
) -> Result<()> {
    let source = official_marketplace_source();
    let repo = OFFICIAL_MARKETPLACE_REPO;
    let cache_dir = install_location
        .parent()
        .context("official marketplace install location has no parent")?;
    fs::create_dir_all(cache_dir)
        .with_context(|| format!("could not create {}", cache_dir.display()))?;
    let mut quiet = |_: &str, _: OfficialMarketplaceLogLevel| {};
    let ssh_url = format!("git@github.com:{repo}.git");
    let https_url = format!("https://github.com/{repo}.git");
    let primary_is_ssh =
        !crate::analytics::is_env_truthy(std::env::var("CLAUDE_CODE_REMOTE").ok().as_deref())
            && github_ssh_likely_configured();
    let primary = if primary_is_ssh { &ssh_url } else { &https_url };
    let fallback = if primary_is_ssh { &https_url } else { &ssh_url };
    if let Err(primary_error) = cache_marketplace_from_git(
        primary,
        install_location,
        None,
        false,
        git_override.as_deref(),
        &mut quiet,
    ) {
        let _ = remove_tree(install_location);
        cache_marketplace_from_git(
            fallback,
            install_location,
            None,
            false,
            git_override.as_deref(),
            &mut quiet,
        )
        .with_context(|| format!("{primary_error:#}"))?;
    }
    register_materialized_marketplace(config_root, &source, install_location)
}

/// `fetchOfficialMarketplaceFromGcs` wired to the production transport, which
/// is exactly what the startup host's `fetch_from_gcs` leg needs.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn fetch_official_marketplace_from_gcs_production(
    install_location: &Path,
    cache_dir: &Path,
    log_debug: &mut dyn FnMut(&str, OfficialMarketplaceLogLevel),
) -> Option<String> {
    match ReqwestMarketplaceGcsTransport::new() {
        Ok(mut transport) => {
            let fetch = fetch_official_marketplace_from_gcs(
                install_location,
                cache_dir,
                &mut transport,
                log_debug,
            );
            fetch.sha
        }
        Err(error) => {
            log_debug(
                &format!("Official marketplace GCS fetch failed: {error:#}"),
                OfficialMarketplaceLogLevel::Warn,
            );
            None
        }
    }
}

impl ProcessOfficialMarketplaceStartupHost<'static> {
    /// The startup host `REPL.tsx:800` mounts, with every leg on the real
    /// process: the GCS mirror, the git fallback, the config document, the
    /// clock and the log sinks. `main.rs` builds this and calls
    /// [`run_official_marketplace_startup_check`].
    ///
    /// Both remote legs log through [`ProcessHostIo`] rather than reaching for
    /// `diagnostics` directly, so a caller that swaps the sinks keeps the
    /// GCS-failure and git-fallback warnings on the same channel as the rest of
    /// the state machine's output.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn production(
        config_root: PathBuf,
        paths: crate::config::SettingsPaths,
        policy: Option<Value>,
        cached_growth_book_features: Option<Value>,
    ) -> Self {
        let git_root = config_root.clone();
        Self::with_io(
            config_root,
            paths,
            policy,
            cached_growth_book_features,
            |install_location, cache_dir| {
                fetch_official_marketplace_from_gcs_production(
                    install_location,
                    cache_dir,
                    &mut |message, level| {
                        let message = crate::error_log::redact_credentials(message);
                        crate::diagnostics::log_for_debugging(&message, level.to_diagnostics());
                    },
                )
            },
            move |install_location| {
                add_official_marketplace_source(&git_root, install_location, None)
            },
            ProcessHostIo::production(),
        )
    }
}

impl ProcessMarketplaceRefreshHost<'static> {
    /// The refresh host the background autoupdate pass mounts, with the
    /// production GCS mirror, git/url materialization and process sinks.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn production(
        config_root: PathBuf,
        env: PluginDirEnv,
        cached_growth_book_features: Option<Value>,
    ) -> Self {
        Self::with_io(
            config_root,
            env,
            cached_growth_book_features,
            |install_location, cache_dir| {
                fetch_official_marketplace_from_gcs_production(
                    install_location,
                    cache_dir,
                    &mut |message, level| {
                        let message = crate::error_log::redact_credentials(message);
                        crate::diagnostics::log_for_debugging(&message, level.to_diagnostics());
                    },
                )
            },
            |_name, source, install_location, disable_credential_helper| {
                refresh_marketplace_source(
                    source,
                    install_location,
                    disable_credential_helper,
                    None,
                    &mut |message, level| {
                        let message = crate::error_log::redact_credentials(message);
                        crate::diagnostics::log_for_debugging(&message, level.to_diagnostics());
                    },
                )
            },
            ProcessHostIo::production(),
        )
    }
}

// ===========================================================================
// LSP plugin recommendation pipeline — lspRecommendation.ts
// ===========================================================================

/// `MAX_IGNORED_COUNT` (`lspRecommendation.ts:43`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const MAX_IGNORED_LSP_RECOMMENDATIONS: u32 = 5;

/// `isOfficialMarketplace` (`lspRecommendation.ts:48-50`): the lowercased name
/// is in `ALLOWED_OFFICIAL_MARKETPLACE_NAMES` (`schemas.ts:19-28`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_official_marketplace(name: &str) -> bool {
    ALLOWED_OFFICIAL_MARKETPLACE_NAMES.contains(&name.to_lowercase().as_str())
}

/// `LspPluginInfo` (`lspRecommendation.ts:160-166`) as the marketplace scan
/// produces it: an entry name/description plus the inline LSP info.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct LspRecommendationCandidate {
    pub plugin_id: String,
    pub plugin_name: String,
    pub marketplace_name: String,
    pub description: Option<String>,
    pub extensions: BTreeSet<String>,
    pub command: String,
}

/// `LspPluginRecommendation` (`lspRecommendation.ts:29-38`).
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub struct LspPluginRecommendation {
    pub plugin_id: String,
    pub plugin_name: String,
    pub marketplace_name: String,
    pub description: Option<String>,
    pub is_official: bool,
    pub extensions: Vec<String>,
    pub command: String,
}

/// `extname(filePath).toLowerCase()` (`lspRecommendation.ts:233`): the last
/// dot of the basename with its leading dot, or `None` when there is no dot
/// or the basename starts with it (Node's `extname` ignores a leading dot).
/// Both separators are accepted because this CLI is Windows-targeted.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn recommendation_extension(file_path: &str) -> Option<String> {
    let name = file_path.rsplit(['/', '\\']).next().unwrap_or(file_path);
    let dot = name.rfind('.')?;
    (dot > 0).then(|| name[dot..].to_lowercase())
}

/// `isLspRecommendationsDisabled` (`lspRecommendation.ts:351-360`): explicit
/// disable wins, otherwise the ignored count hitting the threshold does.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn is_lsp_recommendations_disabled(disabled: bool, ignored_count: u32) -> bool {
    disabled || ignored_count >= MAX_IGNORED_LSP_RECOMMENDATIONS
}

/// `addToNeverSuggest`'s list update (`lspRecommendation.ts:307-322`): append
/// unless already present, preserving order. `false` means the config did not
/// change.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn add_lsp_never_plugin(never: &mut Vec<String>, plugin_id: &str) -> bool {
    if never.iter().any(|existing| existing == plugin_id) {
        return false;
    }
    never.push(plugin_id.to_owned());
    true
}

/// `incrementIgnoredCount` (`lspRecommendation.ts:328-340`): the stored count
/// plus one, saturating at `u32::MAX` (legacy is unbounded; the threshold is
/// five, so the clamp is unreachable in practice).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn increment_lsp_ignored_count(count: u32) -> u32 {
    count.saturating_add(1)
}

/// `getMatchingLspPlugins` (`lspRecommendation.ts:218-303`) minus the
/// marketplace scan and config reads, which the caller owns.
///
/// Filters, in legacy order: global disable, the file's extension, the
/// never-suggest list, an installed id at any scope, and the injected binary
/// probe. Official-marketplace recommendations are sorted first; the sort is
/// stable, so marketplace order survives within each group.
///
/// Deviations: `extensions` is a `BTreeSet` here, so the returned list is
/// sorted rather than legacy's Set insertion order; candidate order is the
/// caller's marketplace order, which legacy likewise preserves.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn lsp_recommendations_for_file(
    file_path: &str,
    candidates: &[LspRecommendationCandidate],
    installed: &InstalledPlugins,
    never: &[String],
    disabled: bool,
    ignored_count: u32,
    binary_installed: impl Fn(&str) -> bool,
) -> Vec<LspPluginRecommendation> {
    if is_lsp_recommendations_disabled(disabled, ignored_count) {
        return Vec::new();
    }
    let Some(extension) = recommendation_extension(file_path) else {
        return Vec::new();
    };
    let mut recommendations = candidates
        .iter()
        .filter(|candidate| candidate.extensions.contains(&extension))
        .filter(|candidate| !never.iter().any(|id| id == &candidate.plugin_id))
        .filter(|candidate| !installed.is_installed(&candidate.plugin_id))
        .filter(|candidate| binary_installed(&candidate.command))
        .map(|candidate| LspPluginRecommendation {
            plugin_id: candidate.plugin_id.clone(),
            plugin_name: candidate.plugin_name.clone(),
            marketplace_name: candidate.marketplace_name.clone(),
            description: candidate.description.clone(),
            is_official: is_official_marketplace(&candidate.marketplace_name),
            extensions: candidate.extensions.iter().cloned().collect(),
            command: candidate.command.clone(),
        })
        .collect::<Vec<_>>();
    recommendations.sort_by_key(|recommendation| !recommendation.is_official);
    recommendations
}

// ===========================================================================
// appended implementations end here; `mod tests` follows at end of file
// ===========================================================================

#[cfg(test)]
mod http_hardening_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    fn spawn_loopback_response(raw_response: Vec<u8>) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept loopback client");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut request_buf = [0u8; 4096];
            let _ = stream.read(&mut request_buf);
            let _ = stream.write_all(&raw_response);
            let _ = stream.flush();
        });
        (format!("http://{addr}"), handle)
    }

    fn spawn_redirect_pair() -> (
        String,
        Arc<AtomicUsize>,
        std::thread::JoinHandle<()>,
        std::thread::JoinHandle<()>,
    ) {
        let target_listener = TcpListener::bind("127.0.0.1:0").expect("bind target");
        let target_addr = target_listener.local_addr().expect("target addr");
        let _ = target_listener.set_nonblocking(true);
        let target_hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&target_hits);
        let target_handle = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_millis(250);
            while std::time::Instant::now() < deadline {
                if let Ok((mut stream, _)) = target_listener.accept() {
                    hits_clone.fetch_add(1, Ordering::SeqCst);
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                    );
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });

        let redirect_listener = TcpListener::bind("127.0.0.1:0").expect("bind redirect");
        let redirect_addr = redirect_listener.local_addr().expect("redirect addr");
        let response = format!(
            "HTTP/1.1 302 Found\r\nLocation: http://{target_addr}/redirected\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let redirect_handle = std::thread::spawn(move || {
            let (mut stream, _) = redirect_listener.accept().expect("accept redirect client");
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        });

        (
            format!("http://{redirect_addr}/marketplace.json"),
            target_hits,
            redirect_handle,
            target_handle,
        )
    }

    #[test]
    fn gcs_transport_rejects_redirect_without_following() {
        let (url, target_hits, redirect_handle, target_handle) = spawn_redirect_pair();
        let mut transport =
            ReqwestMarketplaceGcsTransport::with_base_url(&url).expect("build gcs transport");
        let error = transport
            .get_text(&url, Duration::from_secs(5))
            .expect_err("redirect must be rejected");
        redirect_handle.join().expect("redirect server");
        target_handle.join().expect("target server");

        assert_eq!(error.kind, MarketplaceGcsFailureKind::Http(302));
        assert!(
            error.message.contains("redirects are not followed"),
            "unexpected error: {}",
            error.message
        );
        assert_eq!(
            target_hits.load(Ordering::SeqCst),
            0,
            "redirect target must never be contacted"
        );
    }

    #[test]
    fn gcs_transport_caps_text_and_archive_reads() {
        let payload = "a".repeat(256);
        let raw_text = format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{payload}");
        let (text_url, text_handle) = spawn_loopback_response(raw_text.into_bytes());
        let mut transport =
            ReqwestMarketplaceGcsTransport::with_base_url_and_limits(&text_url, 64, 64)
                .expect("build gcs transport");
        let text_err = transport
            .get_text(&text_url, Duration::from_secs(5))
            .expect_err("oversized text must be rejected");
        text_handle.join().expect("text server");
        assert_eq!(text_err.kind, MarketplaceGcsFailureKind::Other);
        assert!(
            text_err.message.contains("exceeds 64 bytes"),
            "unexpected text error: {}",
            text_err.message
        );

        let raw_bin = format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{payload}");
        let (bin_url, bin_handle) = spawn_loopback_response(raw_bin.into_bytes());
        let bin_err = transport
            .get_bytes(&bin_url, Duration::from_secs(5))
            .expect_err("oversized archive must be rejected");
        bin_handle.join().expect("bin server");
        assert_eq!(bin_err.kind, MarketplaceGcsFailureKind::Other);
        assert!(
            bin_err.message.contains("exceeds 64 bytes"),
            "unexpected bin error: {}",
            bin_err.message
        );
    }

    #[test]
    fn cache_marketplace_from_url_rejects_redirect_and_writes_no_file() {
        let (url, target_hits, redirect_handle, target_handle) = spawn_redirect_pair();
        let temp = tempfile::tempdir().expect("tempdir");
        let cache_path = temp.path().join("marketplace.json");
        let mut headers = serde_json::Map::new();
        headers.insert(
            "Authorization".to_owned(),
            Value::String("Bearer synthetic-marketplace-token".to_owned()),
        );

        let error = cache_marketplace_from_url_with_limit(&url, &cache_path, Some(&headers), 1024)
            .expect_err("redirect must be rejected");
        redirect_handle.join().expect("redirect server");
        target_handle.join().expect("target server");

        assert!(
            error.to_string().contains("redirects are not followed"),
            "unexpected error: {error}"
        );
        assert_eq!(
            target_hits.load(Ordering::SeqCst),
            0,
            "redirect target must never receive custom headers"
        );
        assert!(
            !cache_path.exists(),
            "rejected redirect must not leave a cache file"
        );
    }

    #[test]
    fn cache_marketplace_from_url_rejects_oversized_body_and_writes_no_file() {
        let payload = format!(
            "{{\"name\":\"big\",\"owner\":{{\"name\":\"o\"}},\"plugins\":[],\"pad\":\"{}\"}}",
            "z".repeat(256)
        );
        let raw = format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{payload}");
        let (url, handle) = spawn_loopback_response(raw.into_bytes());
        let temp = tempfile::tempdir().expect("tempdir");
        let cache_path = temp.path().join("marketplace.json");

        let error = cache_marketplace_from_url_with_limit(&url, &cache_path, None, 64)
            .expect_err("oversized body must be rejected");
        handle.join().expect("server thread");

        assert!(
            error.to_string().contains("exceeds 64 bytes"),
            "unexpected error: {error}"
        );
        assert!(
            !cache_path.exists(),
            "rejected oversized response must not leave a cache file"
        );
    }

    #[test]
    fn plugin_configuration_reader_rejects_sparse_oversized_files() {
        let directory = tempfile::tempdir().expect("temporary plugin config directory");
        let path = directory.path().join("settings.json");
        let file = std::fs::File::create(&path).expect("create sparse config fixture");
        file.set_len(MAX_PLUGIN_CONFIG_BYTES + 1)
            .expect("extend sparse config fixture");

        let error = read_plugin_config_bytes(&path)
            .expect_err("oversized plugin config must be rejected before allocation");
        assert!(error.to_string().contains("size limit"), "{error:#}");
    }
}
