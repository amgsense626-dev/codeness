//! Workspace management system for handling multiple projects and contexts.
//!
//! This module provides:
//! - Multiple workspace creation, deletion, and switching
//! - Session state persistence per workspace
//! - Workspace configuration and templates
//! - Quick-switch functionality
//! - Workspace selector UI

use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::{SystemTime, UNIX_EPOCH},
};

/// Maximum number of workspaces to maintain (prevents unbounded growth)
const MAX_WORKSPACES: usize = 50;

/// Maximum serialized size for workspace and session-state documents.
///
/// The workspace count is bounded, but session metadata and per-workspace
/// context values can still grow independently, so keep the persisted document
/// itself bounded as well.
const MAX_WORKSPACE_DOCUMENT_BYTES: u64 = 16 * 1024 * 1024;

/// Maximum length for workspace name
const MAX_WORKSPACE_NAME_LEN: usize = 100;

/// Workspace filename in config directory
const WORKSPACES_FILE: &str = "workspaces.json";

/// Session state filename in config directory
const SESSION_STATE_FILE: &str = "workspace_sessions.json";

/// Workspace configuration structure
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceConfig {
    /// Unique identifier for the workspace
    pub id: String,
    /// Human-readable workspace name
    pub name: String,
    /// Root directory path for the workspace
    pub path: PathBuf,
    /// Creation timestamp (seconds since \`UNIX_EPOCH\`).
    pub created_at: u64,
    /// Last accessed timestamp
    pub last_accessed: u64,
    /// Custom workspace settings (key-value pairs)
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub settings: BTreeMap<String, String>,
    /// Associated template name (if created from template)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl WorkspaceConfig {
    /// Create a new workspace configuration
    pub fn new(id: String, name: String, path: PathBuf) -> Result<Self> {
        if name.is_empty() || name.len() > MAX_WORKSPACE_NAME_LEN {
            bail!("workspace name must be 1-{MAX_WORKSPACE_NAME_LEN} characters");
        }

        // Validate that the path exists and is a directory
        let canonical_path = path
            .canonicalize()
            .with_context(|| format!("workspace path does not exist: {}", path.display()))?;

        if !canonical_path.is_dir() {
            bail!(
                "workspace path is not a directory: {}",
                canonical_path.display()
            );
        }

        let now = current_timestamp();
        Ok(Self {
            id,
            name,
            path: canonical_path,
            created_at: now,
            last_accessed: now,
            settings: BTreeMap::new(),
            template: None,
        })
    }

    /// Update the last-accessed timestamp
    pub fn touch(&mut self) {
        self.last_accessed = current_timestamp();
    }

    /// Set a workspace setting
    pub fn set_setting(&mut self, key: String, value: String) {
        self.settings.insert(key, value);
    }

    /// Get a workspace setting
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn get_setting(&self, key: &str) -> Option<String> {
        self.settings.get(key).cloned()
    }

    /// Remove a workspace setting
    pub fn remove_setting(&mut self, key: &str) {
        self.settings.remove(key);
    }
}

/// Workspace session state - persists session context per workspace
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceSessionState {
    /// Last active session ID in this workspace
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_session_id: Option<String>,
    /// Open sessions in this workspace
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub session_ids: Vec<String>,
    /// Branch name when in this workspace (for git contexts)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Custom workspace context (can store arbitrary data)
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub context: BTreeMap<String, serde_json::Value>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl WorkspaceSessionState {
    /// Add a session ID to the workspace
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn add_session(&mut self, session_id: String) {
        if !self.session_ids.contains(&session_id) {
            self.session_ids.push(session_id.clone());
        }
        self.last_session_id = Some(session_id);
    }

    /// Remove a session ID from the workspace
    pub fn remove_session(&mut self, session_id: &str) {
        self.session_ids.retain(|id| id != session_id);
        if self
            .last_session_id
            .as_ref()
            .is_some_and(|id| id == session_id)
        {
            self.last_session_id = self.session_ids.last().cloned();
        }
    }

    /// Get the last active session in this workspace
    pub fn get_last_session(&self) -> Option<String> {
        self.last_session_id.clone()
    }

    /// Set custom context value
    pub fn set_context(&mut self, key: String, value: serde_json::Value) {
        self.context.insert(key, value);
    }

    /// Get custom context value
    pub fn get_context(&self, key: &str) -> Option<serde_json::Value> {
        self.context.get(key).cloned()
    }
}

/// Workspace template for quick creation
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceTemplate {
    /// Template identifier
    pub id: String,
    /// Template display name
    pub name: String,
    /// Template description
    pub description: String,
    /// Default settings to apply
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub settings: BTreeMap<String, String>,
    /// Environment variables to set
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env_vars: BTreeMap<String, String>,
}

impl WorkspaceTemplate {
    /// Create a new workspace template
    pub fn new(id: String, name: String, description: String) -> Self {
        Self {
            id,
            name,
            description,
            settings: BTreeMap::new(),
            env_vars: BTreeMap::new(),
        }
    }

    /// Add a setting to the template
    pub fn with_setting(mut self, key: String, value: String) -> Self {
        self.settings.insert(key, value);
        self
    }

    /// Add an environment variable to the template
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn with_env(mut self, key: String, value: String) -> Self {
        self.env_vars.insert(key, value);
        self
    }
}

/// Workspace manager - handles CRUD operations and persistence
#[derive(Clone)]
pub struct WorkspaceManager {
    workspaces: Arc<Mutex<BTreeMap<String, WorkspaceConfig>>>,
    sessions: Arc<Mutex<BTreeMap<String, WorkspaceSessionState>>>,
    templates: Arc<Mutex<BTreeMap<String, WorkspaceTemplate>>>,
    config_dir: PathBuf,
    current_workspace: Arc<Mutex<Option<String>>>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl WorkspaceManager {
    /// Create a new workspace manager
    pub fn new(config_dir: PathBuf) -> Result<Self> {
        // Ensure config directory exists
        fs::create_dir_all(&config_dir).with_context(|| {
            format!(
                "failed to create config directory: {}",
                config_dir.display()
            )
        })?;

        let manager = Self {
            workspaces: Arc::new(Mutex::new(BTreeMap::new())),
            sessions: Arc::new(Mutex::new(BTreeMap::new())),
            templates: Arc::new(Mutex::new(BTreeMap::new())),
            config_dir,
            current_workspace: Arc::new(Mutex::new(None)),
        };

        manager.load_workspaces()?;
        manager.load_session_states()?;
        manager.initialize_default_templates()?;

        Ok(manager)
    }

    /// Create a new workspace
    pub fn create_workspace(
        &self,
        name: String,
        path: PathBuf,
        template_id: Option<String>,
    ) -> Result<String> {
        // Resolve the template before taking the workspace lock; the template
        // lock is never nested under it, so the two maps cannot deadlock.
        let template = match template_id {
            Some(template_id) => {
                let templates = self
                    .templates
                    .lock()
                    .map_err(|_| anyhow::anyhow!("template lock poisoned"))?;
                templates
                    .get(&template_id)
                    .map(|template| (template_id, template.settings.clone()))
            }
            None => None,
        };

        // Generate unique workspace ID
        let id = uuid_short();

        // Create workspace config
        let mut config = WorkspaceConfig::new(id.clone(), name, path)?;

        // Apply template if specified
        if let Some((template_id, settings)) = template {
            config.template = Some(template_id);
            for (key, value) in settings {
                config.set_setting(key, value);
            }
        }

        let mut workspaces = self
            .workspaces
            .lock()
            .map_err(|_| anyhow::anyhow!("workspace lock poisoned"))?;

        if workspaces.len() >= MAX_WORKSPACES {
            bail!("maximum number of workspaces ({MAX_WORKSPACES}) reached");
        }

        workspaces.insert(id.clone(), config);
        // Roll the in-memory insert back when the commit fails, so a caller that
        // sees an error cannot still observe a workspace that was never saved.
        if let Err(error) = self.write_workspaces_map(&workspaces) {
            workspaces.remove(&id);
            return Err(error);
        }

        Ok(id)
    }

    /// Delete a workspace
    pub fn delete_workspace(&self, workspace_id: &str) -> Result<()> {
        let mut workspaces = self
            .workspaces
            .lock()
            .map_err(|_| anyhow::anyhow!("workspace lock poisoned"))?;

        let Some(removed_config) = workspaces.remove(workspace_id) else {
            bail!("workspace not found: {workspace_id}");
        };
        // Always lock workspaces before sessions; no path takes them in the
        // opposite order, so holding both across the two commits is safe.
        let mut sessions = self
            .sessions
            .lock()
            .map_err(|_| anyhow::anyhow!("session lock poisoned"))?;
        let removed_session = sessions.remove(workspace_id);

        if let Err(error) = self.write_workspaces_map(&workspaces) {
            workspaces.insert(workspace_id.to_string(), removed_config);
            if let Some(state) = removed_session {
                sessions.insert(workspace_id.to_string(), state);
            }
            return Err(error);
        }
        if let Err(error) = self.write_session_states_map(&sessions) {
            // The workspace document was already committed. Restore both maps
            // and rewrite the first document so memory and disk agree again.
            workspaces.insert(workspace_id.to_string(), removed_config);
            if let Some(state) = removed_session.clone() {
                sessions.insert(workspace_id.to_string(), state);
            }
            let _ = self.write_workspaces_map(&workspaces);
            return Err(error);
        }
        drop(sessions);
        drop(workspaces);

        // Check if this is the current workspace. `current_workspace` is
        // process state, not a persisted document, so it is updated last.
        let mut current = self
            .current_workspace
            .lock()
            .map_err(|_| anyhow::anyhow!("current workspace lock poisoned"))?;
        if current.as_deref() == Some(workspace_id) {
            *current = None;
        }

        Ok(())
    }

    /// Switch to a workspace
    pub fn switch_workspace(&self, workspace_id: &str) -> Result<()> {
        let mut workspaces = self
            .workspaces
            .lock()
            .map_err(|_| anyhow::anyhow!("workspace lock poisoned"))?;

        let Some(previous) = workspaces.get(workspace_id).cloned() else {
            bail!("workspace not found: {workspace_id}");
        };

        // Update last accessed time
        if let Some(config) = workspaces.get_mut(workspace_id) {
            config.touch();
        }
        if let Err(error) = self.write_workspaces_map(&workspaces) {
            workspaces.insert(workspace_id.to_string(), previous);
            return Err(error);
        }
        drop(workspaces);

        // Set as current workspace
        let mut current = self
            .current_workspace
            .lock()
            .map_err(|_| anyhow::anyhow!("current workspace lock poisoned"))?;
        *current = Some(workspace_id.to_string());

        Ok(())
    }

    /// Get the current workspace ID
    pub fn current_workspace(&self) -> Result<Option<String>> {
        self.current_workspace
            .lock()
            .map(|current| current.clone())
            .map_err(|_| anyhow::anyhow!("current workspace lock poisoned"))
    }

    /// Get a workspace configuration
    pub fn get_workspace(&self, workspace_id: &str) -> Result<Option<WorkspaceConfig>> {
        self.workspaces
            .lock()
            .map_err(|_| anyhow::anyhow!("workspace lock poisoned"))
            .map(|workspaces| workspaces.get(workspace_id).cloned())
    }

    /// List all workspaces
    pub fn list_workspaces(&self) -> Result<Vec<WorkspaceConfig>> {
        self.workspaces
            .lock()
            .map_err(|_| anyhow::anyhow!("workspace lock poisoned"))
            .map(|workspaces| {
                let mut list: Vec<_> = workspaces.values().cloned().collect();
                // Sort by last accessed (most recent first)
                list.sort_by_key(|workspace| std::cmp::Reverse(workspace.last_accessed));
                list
            })
    }

    /// Get session state for a workspace
    pub fn get_session_state(&self, workspace_id: &str) -> Result<WorkspaceSessionState> {
        self.sessions
            .lock()
            .map_err(|_| anyhow::anyhow!("session lock poisoned"))
            .map(|sessions| sessions.get(workspace_id).cloned().unwrap_or_default())
    }

    /// Update session state for a workspace
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn update_session_state(
        &self,
        workspace_id: &str,
        state: WorkspaceSessionState,
    ) -> Result<()> {
        let mut sessions = self
            .sessions
            .lock()
            .map_err(|_| anyhow::anyhow!("session lock poisoned"))?;
        let previous = sessions.insert(workspace_id.to_string(), state);
        if let Err(error) = self.write_session_states_map(&sessions) {
            match previous {
                Some(previous) => {
                    sessions.insert(workspace_id.to_string(), previous);
                }
                None => {
                    sessions.remove(workspace_id);
                }
            }
            return Err(error);
        }

        Ok(())
    }

    /// Save workspace to a session's metadata
    pub fn save_workspace_to_session(&self, workspace_id: &str, session_id: &str) -> Result<()> {
        let mut sessions = self
            .sessions
            .lock()
            .map_err(|_| anyhow::anyhow!("session lock poisoned"))?;
        let previous = sessions.get(workspace_id).cloned();

        let state = sessions
            .entry(workspace_id.to_string())
            .or_insert_with(WorkspaceSessionState::default);

        state.add_session(session_id.to_string());
        if let Err(error) = self.write_session_states_map(&sessions) {
            match previous {
                Some(previous) => {
                    sessions.insert(workspace_id.to_string(), previous);
                }
                None => {
                    sessions.remove(workspace_id);
                }
            }
            return Err(error);
        }

        Ok(())
    }

    /// Load workspaces from disk
    fn load_workspaces(&self) -> Result<()> {
        let path = self.config_dir.join(WORKSPACES_FILE);
        let workspaces: BTreeMap<String, WorkspaceConfig> =
            read_json_map_or_recover(&path, "workspaces")?;

        let mut ws = self
            .workspaces
            .lock()
            .map_err(|_| anyhow::anyhow!("workspace lock poisoned"))?;
        *ws = workspaces;

        Ok(())
    }

    /// Save workspaces to disk
    fn save_workspaces(&self) -> Result<()> {
        let workspaces = self
            .workspaces
            .lock()
            .map_err(|_| anyhow::anyhow!("workspace lock poisoned"))?;
        self.write_workspaces_map(&workspaces)
    }

    /// Load session states from disk
    fn load_session_states(&self) -> Result<()> {
        let path = self.config_dir.join(SESSION_STATE_FILE);
        let sessions: BTreeMap<String, WorkspaceSessionState> =
            read_json_map_or_recover(&path, "workspace sessions")?;

        let mut ss = self
            .sessions
            .lock()
            .map_err(|_| anyhow::anyhow!("session lock poisoned"))?;
        *ss = sessions;

        Ok(())
    }

    /// Save session states to disk
    fn save_session_states(&self) -> Result<()> {
        let sessions = self
            .sessions
            .lock()
            .map_err(|_| anyhow::anyhow!("session lock poisoned"))?;
        self.write_session_states_map(&sessions)
    }

    /// Commit a workspace map while the caller already holds its lock.
    fn write_workspaces_map(&self, workspaces: &BTreeMap<String, WorkspaceConfig>) -> Result<()> {
        let path = self.config_dir.join(WORKSPACES_FILE);
        let value = serde_json::to_value(workspaces).context("failed to serialize workspaces")?;
        write_json_atomic(&path, &value)
    }

    /// Commit a session-state map while the caller already holds its lock.
    fn write_session_states_map(
        &self,
        sessions: &BTreeMap<String, WorkspaceSessionState>,
    ) -> Result<()> {
        let path = self.config_dir.join(SESSION_STATE_FILE);
        let value =
            serde_json::to_value(sessions).context("failed to serialize workspace sessions")?;
        write_json_atomic(&path, &value)
    }

    /// Initialize default templates
    fn initialize_default_templates(&self) -> Result<()> {
        let mut templates = self
            .templates
            .lock()
            .map_err(|_| anyhow::anyhow!("template lock poisoned"))?;

        // Only initialize if empty
        if !templates.is_empty() {
            return Ok(());
        }

        // Default workspace template
        let default = WorkspaceTemplate::new(
            "default".to_string(),
            "Default Workspace".to_string(),
            "Standard workspace with default settings".to_string(),
        );
        templates.insert("default".to_string(), default);

        // Python project template
        let python = WorkspaceTemplate::new(
            "python".to_string(),
            "Python Project".to_string(),
            "Workspace optimized for Python development".to_string(),
        )
        .with_setting("language".to_string(), "python".to_string())
        .with_setting("venv_enabled".to_string(), "true".to_string());
        templates.insert("python".to_string(), python);

        // Rust project template
        let rust = WorkspaceTemplate::new(
            "rust".to_string(),
            "Rust Project".to_string(),
            "Workspace optimized for Rust development".to_string(),
        )
        .with_setting("language".to_string(), "rust".to_string())
        .with_setting("cargo_enabled".to_string(), "true".to_string());
        templates.insert("rust".to_string(), rust);

        Ok(())
    }

    /// Get all available templates
    pub fn list_templates(&self) -> Result<Vec<WorkspaceTemplate>> {
        self.templates
            .lock()
            .map_err(|_| anyhow::anyhow!("template lock poisoned"))
            .map(|templates| templates.values().cloned().collect())
    }
}

/// Get the global workspace manager instance
static WORKSPACE_MANAGER: OnceLock<Mutex<Option<Arc<WorkspaceManager>>>> = OnceLock::new();

/// Initialize the global workspace manager
pub fn init_workspace_manager(config_dir: PathBuf) -> Result<()> {
    let manager = WorkspaceManager::new(config_dir)?;
    let lock = WORKSPACE_MANAGER.get_or_init(|| Mutex::new(None));
    let mut guard = lock
        .lock()
        .map_err(|_| anyhow::anyhow!("workspace manager lock poisoned during init"))?;
    *guard = Some(Arc::new(manager));
    Ok(())
}

/// Get the global workspace manager
pub fn get_workspace_manager() -> Result<Arc<WorkspaceManager>> {
    let lock = WORKSPACE_MANAGER
        .get()
        .ok_or_else(|| anyhow::anyhow!("workspace manager not initialized"))?;

    let guard = lock
        .lock()
        .map_err(|_| anyhow::anyhow!("workspace manager lock poisoned"))?;

    guard
        .as_ref()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("workspace manager not initialized"))
}

// --- Utility functions ---

/// Atomically write JSON to a file (using tempfile + rename pattern)
fn write_json_atomic(path: &Path, value: &Value) -> Result<()> {
    write_json_atomic_with_limit(path, value, MAX_WORKSPACE_DOCUMENT_BYTES)
}

fn write_json_atomic_with_limit(path: &Path, value: &Value, max_bytes: u64) -> Result<()> {
    let parent = path
        .parent()
        .context("workspace file has no parent directory")?;
    let data = serde_json::to_vec_pretty(value).context("failed to serialize JSON")?;
    ensure_workspace_document_size(data.len() as u64, max_bytes)?;
    fs::create_dir_all(parent)?;
    crate::fs_atomic::write_atomic(path, &data, &crate::fs_atomic::WriteOptions::default())
}

fn ensure_workspace_document_size(size: u64, max_bytes: u64) -> Result<()> {
    if size > max_bytes {
        bail!("workspace document exceeds the {max_bytes}-byte size limit");
    }
    Ok(())
}

/// Read one workspace map. A malformed document is moved aside rather than
/// making every `/workspace` command fail forever; the backup keeps the bytes
/// an operator may want to repair. A missing document is the ordinary first-run
/// empty map. Read errors (permissions, an unexpected directory) are still
/// reported with their path.
fn read_json_map_or_recover<T: DeserializeOwned>(
    path: &Path,
    label: &str,
) -> Result<BTreeMap<String, T>> {
    read_json_map_or_recover_with_limit(path, label, MAX_WORKSPACE_DOCUMENT_BYTES)
}

fn read_json_map_or_recover_with_limit<T: DeserializeOwned>(
    path: &Path,
    label: &str,
    max_bytes: u64,
) -> Result<BTreeMap<String, T>> {
    let Some(bytes) = read_workspace_document(path, label, max_bytes)? else {
        return Ok(BTreeMap::new());
    };
    let data = String::from_utf8(bytes).with_context(|| {
        format!(
            "workspace {label} file is not valid UTF-8: {}",
            path.display()
        )
    })?;
    match serde_json::from_str(&data) {
        Ok(map) => Ok(map),
        Err(error) => {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |duration| duration.as_millis());
            let backup = path.with_extension(format!("json.corrupt.{stamp}"));
            match fs::rename(path, &backup) {
                Ok(()) => eprintln!(
                    "codeness: could not parse workspace {label} file {}: {error}; \
                     the corrupt file was preserved at {}",
                    path.display(),
                    backup.display()
                ),
                Err(rename_error) => eprintln!(
                    "codeness: could not parse workspace {label} file {}: {error}; \
                     it could not be moved aside ({rename_error})",
                    path.display()
                ),
            }
            Ok(BTreeMap::new())
        }
    }
}

fn read_workspace_document(path: &Path, label: &str, max_bytes: u64) -> Result<Option<Vec<u8>>> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(error) => {
            return Err(error).with_context(|| {
                format!("failed to read workspace {label} file: {}", path.display())
            });
        }
    };
    let metadata = file.metadata().with_context(|| {
        format!(
            "failed to inspect workspace {label} file: {}",
            path.display()
        )
    })?;
    let bytes = read_workspace_document_from_reader(file, metadata.len(), max_bytes)
        .with_context(|| format!("failed to read workspace {label} file: {}", path.display()))?;
    Ok(Some(bytes))
}

fn read_workspace_document_from_reader(
    mut reader: impl Read,
    metadata_len: u64,
    max_bytes: u64,
) -> io::Result<Vec<u8>> {
    if metadata_len > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "workspace document is {metadata_len} bytes, exceeding the {max_bytes}-byte size limit"
            ),
        ));
    }
    let capacity = usize::try_from(metadata_len).unwrap_or(0);
    let mut bytes = Vec::with_capacity(capacity);
    reader
        .by_ref()
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("workspace document grew beyond the {max_bytes}-byte size limit while reading"),
        ));
    }
    Ok(bytes)
}

#[cfg(test)]
mod document_bounds_tests {
    use super::{
        read_json_map_or_recover_with_limit, read_workspace_document_from_reader,
        write_json_atomic_with_limit,
    };
    use std::io::{self, Cursor, Read};

    struct CountingReader {
        inner: Cursor<Vec<u8>>,
        consumed: usize,
    }

    impl Read for CountingReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let read = self.inner.read(buffer)?;
            self.consumed += read;
            Ok(read)
        }
    }

    #[test]
    fn workspace_document_reader_accepts_exact_limit() {
        let directory = tempfile::tempdir().expect("workspace config directory");
        let path = directory.path().join("workspaces.json");
        let data = br#"{"one":{"value":1}}"#;
        std::fs::write(&path, data).expect("write exact-size map");

        let map: std::collections::BTreeMap<String, serde_json::Value> =
            read_json_map_or_recover_with_limit(&path, "workspaces", data.len() as u64)
                .expect("exact-limit document can load");
        assert_eq!(map["one"]["value"], 1);
        assert!(path.exists());
    }

    #[test]
    fn oversized_workspace_document_is_a_read_error_and_is_not_moved_as_corrupt() {
        let directory = tempfile::tempdir().expect("workspace config directory");
        let path = directory.path().join("workspaces.json");
        let data = br#"{"one":{"value":1}}"#;
        std::fs::write(&path, data).expect("write oversized map");

        let error = read_json_map_or_recover_with_limit::<
            std::collections::BTreeMap<String, serde_json::Value>,
        >(&path, "workspaces", data.len() as u64 - 1)
        .expect_err("size limit is a read error");
        assert!(format!("{error:#}").contains("size limit"));
        assert_eq!(std::fs::read(&path).unwrap(), data);
        assert_eq!(
            std::fs::read_dir(directory.path()).unwrap().count(),
            1,
            "oversized input must not be renamed as corrupt"
        );
    }

    #[test]
    fn growing_workspace_document_stops_after_limit_plus_one() {
        let bytes = b"0123456789".to_vec();
        let mut reader = CountingReader {
            inner: Cursor::new(bytes),
            consumed: 0,
        };
        let error = read_workspace_document_from_reader(&mut reader, 1, 4)
            .expect_err("document growth beyond the cap is rejected");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(reader.consumed, 5, "only cap plus one byte is read");
    }

    #[test]
    fn oversized_initial_metadata_is_rejected_without_reading() {
        let mut reader = CountingReader {
            inner: Cursor::new(b"0123456789".to_vec()),
            consumed: 0,
        };
        let error = read_workspace_document_from_reader(&mut reader, 5, 4)
            .expect_err("oversized metadata is rejected before reading");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(reader.consumed, 0);
    }

    #[test]
    fn workspace_writer_uses_the_same_document_limit() {
        let directory = tempfile::tempdir().expect("workspace config directory");
        let path = directory.path().join("workspaces.json");
        let value = serde_json::json!({"a": "x"});
        let encoded = serde_json::to_vec_pretty(&value).unwrap();
        write_json_atomic_with_limit(&path, &value, encoded.len() as u64)
            .expect("exact-size serialization is writable");
        let before = std::fs::read(&path).unwrap();

        let error = write_json_atomic_with_limit(&path, &value, encoded.len() as u64 - 1)
            .expect_err("one-byte smaller limit rejects serialization");
        assert!(format!("{error:#}").contains("size limit"));
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
}

/// Generate a short unique ID
fn uuid_short() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hash, Hasher};

    let mut hasher = RandomState::new().build_hasher();
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .hash(&mut hasher);
    std::thread::current().id().hash(&mut hasher);

    let hash = hasher.finish();
    format!("ws_{hash:x}")
}

/// Get current timestamp in seconds
fn current_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}
