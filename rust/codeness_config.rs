//! Codeness global metadata and secure provider store.
//! Selection writes change IDs only; provider credentials never enter public DTOs.

use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde_json::Value;

use super::ApiFormat;
use crate::provider_types::ProviderKind;

/// Provider sidecars carry ids, provider metadata, and API keys. The shared
/// private-credential reader enforces this bound before parsing and again after
/// decryption.
const MAX_PROVIDER_CREDENTIAL_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Default)]
pub(crate) struct Provider {
    pub id: String,
    pub name: String,
    pub kind: Option<ProviderKind>,
    pub responses: Option<bool>,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub model: Option<String>,
    pub saved_models: Vec<String>,
}

impl Provider {
    pub fn api_format(&self) -> ApiFormat {
        match self.kind {
            Some(ProviderKind::OpenAiChat) if self.responses == Some(true) => {
                ApiFormat::OpenaiResponses
            }
            Some(ProviderKind::OpenAiChat) => ApiFormat::Openai,
            _ => ApiFormat::Anthropic,
        }
    }

    pub fn wire_override(&self) -> Option<ProviderKind> {
        (self.kind == Some(ProviderKind::Gemini)).then_some(ProviderKind::Gemini)
    }

    pub fn stored_key_precedes_codeness_env(&self) -> bool {
        matches!(
            self.kind,
            Some(ProviderKind::OpenAiChat | ProviderKind::Gemini)
        )
    }
}

#[derive(Default)]
pub(super) struct Providers {
    pub current_id: Option<String>,
    pub entries: Vec<Provider>,
}

impl Providers {
    pub fn current(&self) -> Option<&Provider> {
        self.entries
            .iter()
            .find(|entry| Some(&entry.id) == self.current_id.as_ref())
            .or_else(|| self.entries.first())
    }
}

fn string(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn saved_models(value: &Value) -> Vec<String> {
    let mut models = Vec::new();
    for item in value.as_array().into_iter().flatten() {
        if let Some(model) = item.as_str().map(str::trim) {
            if !model.is_empty() && !models.iter().any(|old| old == model) {
                models.push(model.to_owned());
            }
        }
    }
    models
}

fn normalize_entry(value: &Value, index: usize) -> Option<Provider> {
    if !value.is_object() {
        return None;
    }
    let kind = match value.get("provider").and_then(Value::as_str) {
        Some("anthropic") => Some(ProviderKind::Anthropic),
        Some("openai") => Some(ProviderKind::OpenAiChat),
        Some("gemini") => Some(ProviderKind::Gemini),
        _ => None,
    };
    let responses = match value.get("openaiCompatMode").and_then(Value::as_str) {
        Some("responses") => Some(true),
        Some("chat_completions") => Some(false),
        _ if kind == Some(ProviderKind::OpenAiChat) => Some(false),
        _ => None,
    };
    Some(Provider {
        id: string(value, "id")
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| format!("provider-{}-{}", index + 1, crate::api::new_uuid())),
        name: string(value, "name")
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_default(),
        kind,
        responses,
        base_url: string(value, "baseURL"),
        api_key: string(value, "apiKey"),
        model: string(value, "model"),
        saved_models: saved_models(&value["savedModels"]),
    })
}

fn provider_list(value: &Value, source: &str) -> Vec<Provider> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(index, value)| {
            let mut entry = normalize_entry(value, index)?;
            // Legacy assigns a fresh UUID on every read. Stable, source-scoped
            // temporary IDs let a read-only catalog resolve its own rows.
            if string(value, "id").is_none_or(|id| id.trim().is_empty()) {
                entry.id = format!("provider-{}-legacy-{source}", index + 1);
            }
            Some(entry)
        })
        .collect()
}

fn finalize(mut entries: Vec<Provider>, preferred: Option<String>) -> Providers {
    for (index, entry) in entries.iter_mut().enumerate() {
        if entry.name.is_empty() {
            entry.name = format!("Provider {}", index + 1);
        }
    }
    let current_id = preferred
        .filter(|id| entries.iter().any(|entry| &entry.id == id))
        .or_else(|| entries.first().map(|entry| entry.id.clone()));
    Providers {
        current_id,
        entries,
    }
}

fn legacy_entry(value: &Value) -> Option<Provider> {
    let entry = normalize_entry(value, 0)?;
    let populated = entry.kind.is_some()
        || entry.responses.is_some()
        || [&entry.base_url, &entry.api_key, &entry.model]
            .iter()
            .any(|field| field.as_ref().is_some_and(|value| !value.is_empty()))
        || value["savedModels"]
            .as_array()
            .is_some_and(|models| models.iter().any(Value::is_string));
    populated.then_some(entry)
}

fn merge(global: &Value, secure: &Value) -> Providers {
    let global_entries =
        finalize(provider_list(&global["customApiProviders"], "global"), None).entries;
    let endpoint = &secure["customApiEndpoint"];
    let secure_entries = finalize(
        provider_list(&endpoint["providers"], "secure"),
        string(endpoint, "currentProviderId"),
    );
    if global_entries.is_empty() && secure_entries.entries.is_empty() {
        // A providers-shaped secure object is not also an old single endpoint.
        let old_secure = if endpoint.get("providers").is_some() {
            None
        } else {
            legacy_entry(endpoint)
        };
        let entry = old_secure
            .or_else(|| legacy_entry(&global["customApiEndpoint"]))
            .map(|mut entry| {
                entry.id = "provider-1-legacy-single".to_owned();
                entry
            });
        return finalize(entry.into_iter().collect(), None);
    }

    let mut entries: Vec<_> = global_entries
        .into_iter()
        .map(|mut entry| {
            // JS Map keeps the final value when secure IDs are duplicated.
            if let Some(secret) = secure_entries
                .entries
                .iter()
                .rev()
                .find(|secret| secret.id == entry.id)
            {
                entry.api_key = secret.api_key.clone().or(entry.api_key);
                entry.base_url = secret.base_url.clone().or(entry.base_url);
                entry.model = secret.model.clone().or(entry.model);
                entry.kind = secret.kind.or(entry.kind);
                entry.responses = secret.responses.or(entry.responses);
                // Missing secure savedModels normalizes to [], not undefined.
                entry.saved_models = secret.saved_models.clone();
            }
            entry
        })
        .collect();
    for entry in secure_entries.entries {
        if !entries.iter().any(|existing| existing.id == entry.id) {
            entries.push(entry);
        }
    }
    finalize(
        entries,
        string(global, "currentCustomApiProviderId").or(secure_entries.current_id),
    )
}

fn read_json(path: &Path) -> Value {
    fs::read_to_string(path)
        .ok()
        .and_then(|contents| serde_json::from_str(&contents).ok())
        .unwrap_or(Value::Null)
}

/// Read the protected provider sidecar. A missing file is the legacy absent
/// document; corruption, oversize, and malformed/unsupported envelopes are
/// hard errors so a caller cannot overwrite an unreadable credential store with
/// an empty one.
fn read_secure_json(path: &Path) -> Result<Value> {
    match fs::metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Value::Null),
        Err(error) => {
            return Err(error).with_context(|| {
                format!("could not read provider credentials {}", path.display())
            });
        }
    }
    let bytes = crate::auth::read_private_credential_file(
        path,
        MAX_PROVIDER_CREDENTIAL_BYTES,
        "provider credentials",
        "remove or restore the secure provider store before changing providers",
    )?;
    serde_json::from_slice(&bytes).with_context(|| {
        format!(
            "invalid provider credentials {}; remove or restore the secure provider \
             store before changing providers",
            path.display()
        )
    })
}

pub(super) fn read_all(root: &Path) -> anyhow::Result<Providers> {
    Ok(merge(
        &read_json(&root.join(".claude.json")),
        &read_secure_json(&root.join(".credentials.json"))?,
    ))
}

// Match config_transaction::acquire's one-level leaf-symlink / canonical-parent
// rule, including dangling links. This is a lock key, not general file identity.
fn provider_lock_key(path: &Path) -> Result<PathBuf> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let resolved = match fs::read_link(path) {
        Ok(link) if link.is_absolute() => link,
        Ok(link) => parent.join(link),
        Err(_) => path.to_path_buf(),
    };
    let resolved_parent = resolved
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let target = fs::canonicalize(resolved_parent)?.join(
        resolved
            .file_name()
            .context("config path has no file name")?,
    );
    let mut name = target
        .file_name()
        .context("config path has no file name")?
        .to_os_string();
    name.push(".lock");
    Ok(target.with_file_name(name))
}

fn distinct_provider_lock_keys(private: &Path, public: &Path) -> Result<()> {
    if private == public {
        bail!("Codeness provider documents resolve to the same sibling lock");
    }
    Ok(())
}

fn reject_linked_provider_leaf(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            #[cfg(windows)]
            let reparse = {
                use std::os::windows::fs::MetadataExt;
                metadata.file_attributes() & 0x400 != 0
            };
            #[cfg(not(windows))]
            let reparse = false;
            if metadata.file_type().is_symlink() || reparse {
                bail!(
                    "refusing linked/reparse Codeness provider document or lock: {}",
                    path.display()
                );
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).context("could not inspect Codeness provider document or lock");
        }
    }
    Ok(())
}

fn checked_provider_lock_keys(root: &Path) -> Result<(PathBuf, PathBuf)> {
    let private = root.join(".credentials.json");
    let public = root.join(".claude.json");
    let private_key = provider_lock_key(&private)?;
    let public_key = provider_lock_key(&public)?;
    distinct_provider_lock_keys(&private_key, &public_key)?;
    // Unlike the lock resolver, the public atomic writer replaces a final
    // symlink itself. Reject these leaves instead of locking a different target.
    // Parent aliases are canonicalized above; hard links and hostile path swaps
    // are not covered by this cooperating-writer protocol.
    for path in [&private, &public, &private_key, &public_key] {
        reject_linked_provider_leaf(path)?;
    }
    Ok((private_key, public_key))
}

fn with_provider_documents_locked<T>(root: &Path, action: impl FnOnce() -> Result<T>) -> Result<T> {
    // The existing lock helper also creates its parent before resolving it.
    fs::create_dir_all(root)?;
    let keys = checked_provider_lock_keys(root)?;
    // Match main::persist_provider_api_key: private first, then public. Neither
    // the action nor its writers may reacquire these locks through update_*.
    crate::config::with_document_lock(&root.join(".credentials.json"), || {
        if checked_provider_lock_keys(root)? != keys {
            bail!("Codeness provider lock paths changed during acquisition");
        }
        crate::config::with_document_lock(&root.join(".claude.json"), || {
            if checked_provider_lock_keys(root)? != keys {
                bail!("Codeness provider lock paths changed during acquisition");
            }
            action()
        })
    })
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(super) fn read_current(root: &Path) -> anyhow::Result<Option<Provider>> {
    Ok(read_all(root)?.current().cloned())
}

/// Read the stored credential for ONE native provider profile from the native
/// secure sidecar (`{root}/.credentials.json`).
///
/// `--import-legacy-providers` writes imported keys here in the legacy sidecar
/// shape (`{customApiEndpoint:{providers:[{id,apiKey}]}}`,
/// `legacy_config::write_secure_sidecar`), because the settings document must
/// never carry one. Without this reader the imported key was write-only: the
/// native resolver only consulted `api_key_env`, so a fresh explicit import
/// produced a profile whose requests failed with `selected provider has no API
/// key` even though the key was on disk.
///
/// Matching is by exact id and never falls back to the first entry — borrowing
/// another profile's credential would send the wrong account's key. Duplicate
/// ids resolve the way the JS `Map` merge does: the last row wins.
pub(super) fn read_native_stored_api_key(root: &Path, id: &str) -> Option<String> {
    match read_secure_json(&root.join(".credentials.json")) {
        Ok(credentials) => private_key_for_provider(&credentials, id),
        Err(error) => {
            eprintln!("Warning: could not read the stored provider credential: {error:#}");
            None
        }
    }
}

/// Native profile ids are opaque strings, not legacy-normalized ids. Reject
/// blank ids as the native validator does, but never trim a valid identity.
fn private_key_for_provider(credentials: &Value, id: &str) -> Option<String> {
    if id.trim().is_empty() {
        return None;
    }
    let entry = credentials
        .get("customApiEndpoint")
        .and_then(|endpoint| endpoint.get("providers"))
        .and_then(Value::as_array)?
        .iter()
        .rev()
        .find(|entry| entry.get("id").and_then(Value::as_str) == Some(id))?;
    string(entry, "apiKey").filter(|key| !key.trim().is_empty())
}

/// Compatibility catalogs normalize ids in provider_list. Preserve that lookup
/// policy here; native consumers must use read_native_stored_api_key instead.
pub(super) fn read_stored_api_key(root: &Path, id: &str) -> Option<String> {
    match read_stored_api_key_checked(root, id) {
        Ok(key) => key,
        Err(error) => {
            eprintln!("Warning: could not read the stored provider credential: {error:#}");
            None
        }
    }
}

fn read_stored_api_key_checked(root: &Path, id: &str) -> Result<Option<String>> {
    let credentials = read_secure_json(&root.join(".credentials.json"))?;
    Ok(private_key_for_legacy_provider(&credentials, id))
}

fn private_key_for_legacy_provider(credentials: &Value, id: &str) -> Option<String> {
    let wanted = id.trim();
    if wanted.is_empty() {
        return None;
    }
    let Some(entry) = credentials
        .get("customApiEndpoint")
        .and_then(|endpoint| endpoint.get("providers"))
        .and_then(Value::as_array)
        .and_then(|entries| {
            entries
                .iter()
                .rev()
                .find(|entry| string(entry, "id").is_some_and(|stored| stored.trim() == wanted))
        })
    else {
        return None;
    };
    string(entry, "apiKey").filter(|key| !key.trim().is_empty())
}

pub(super) fn write_json_atomic(path: &Path, value: &Value, secure: bool) -> Result<()> {
    write_bytes_atomic(path, &serde_json::to_vec_pretty(value)?, secure)
}

fn write_bytes_atomic(path: &Path, contents: &[u8], secure: bool) -> Result<()> {
    if secure {
        // Never replace an unreadable credential sidecar with a fresh one.
        read_secure_json(path)?;
        if let Some(warning) = crate::auth::write_private_credential_file(path, contents)? {
            eprintln!("{warning}");
        }
        return Ok(());
    }
    let parent = path
        .parent()
        .context("configuration file has no parent directory")?;
    fs::create_dir_all(parent)?;
    crate::fs_atomic::write_atomic(path, contents, &Default::default())
        .with_context(|| format!("could not replace configuration {}", path.display()))
}

/// Restrict a just-written credential file to the current user on Windows.
///
/// `secure` marks files that carry provider API keys (`.credentials.json`); the
/// public `.claude.json` store never sets it. Windows `std::fs::Permissions`
/// cannot express an access control, so the only real restriction is the DACL.
/// [`crate::auth::tighten_windows_acl`] drops inheritance and grants full
/// control to the current user, SYSTEM and Administrators only. A failure is
/// reported rather than swallowed: like `auth.rs`, the write still succeeds
/// (the plaintext credential is already on disk) but the operator is told that
/// other accounts may be able to read it. Non-Windows builds have no ACL step.
fn selection_document(path: &Path) -> Result<(Option<Vec<u8>>, Value)> {
    let original = match fs::read(path) {
        Ok(contents) => Some(contents),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(error).with_context(|| format!("could not read {}", path.display()));
        }
    };
    let value = original
        .as_ref()
        .map(|contents| serde_json::from_slice::<Value>(contents))
        .transpose()
        .with_context(|| format!("invalid configuration JSON {}", path.display()))?
        .unwrap_or_else(|| serde_json::json!({}));
    if !value.is_object() {
        bail!("configuration must be a JSON object: {}", path.display());
    }
    Ok((original, value))
}

fn secure_document(path: &Path) -> Result<Value> {
    let value = read_secure_json(path)?;
    if value.is_null() {
        return Ok(serde_json::json!({}));
    }
    if !value.is_object() {
        bail!(
            "secure provider credentials must be a JSON object: {}",
            path.display()
        );
    }
    Ok(value)
}

pub(super) fn select_provider(root: &Path, id: &str) -> Result<()> {
    select_provider_with_writer(root, id, write_json_atomic)
}

fn select_provider_with_writer(
    root: &Path,
    id: &str,
    mut write: impl FnMut(&Path, &Value, bool) -> Result<()>,
) -> Result<()> {
    with_provider_documents_locked(root, || {
        select_provider_unlocked_with_writer(root, id, &mut write)
    })
}

fn select_provider_unlocked_with_writer(
    root: &Path,
    id: &str,
    mut write: impl FnMut(&Path, &Value, bool) -> Result<()>,
) -> Result<()> {
    let catalog = read_all(root)?;
    if !catalog.entries.iter().any(|entry| entry.id == id) {
        bail!("unknown Codeness provider id: {id}");
    }
    let global_path = root.join(".claude.json");
    let secure_path = root.join(".credentials.json");
    let (global_original, mut global) = selection_document(&global_path)?;
    let mut secure = secure_document(&secure_path)?;
    apply_provider_selection(&mut global, &mut secure, id)?;

    // Both locks remain held through the returned-error rollback. This still
    // is not a crash-safe transaction across the two files. Injected writers
    // must not reenter a locking writer, and Err must mean no target commit.
    write(&global_path, &global, false)?;
    if let Err(error) = write(&secure_path, &secure, true) {
        let rollback = rollback_public_document_unlocked(&global_path, global_original.as_deref());
        return match rollback {
            Ok(()) => Err(error)
                .context("could not save secure provider selection; global selection restored"),
            Err(rollback) => Err(error).context(format!(
                "could not save secure provider selection; global rollback also failed: {rollback}"
            )),
        };
    }
    Ok(())
}

fn apply_provider_selection(global: &mut Value, secure: &mut Value, id: &str) -> Result<()> {
    global.as_object_mut().expect("validated object").insert(
        "currentCustomApiProviderId".to_owned(),
        Value::String(id.to_owned()),
    );
    let endpoint = secure
        .as_object_mut()
        .expect("validated object")
        .entry("customApiEndpoint")
        .or_insert_with(|| serde_json::json!({}));
    endpoint
        .as_object_mut()
        .context("customApiEndpoint must be a JSON object")?
        .insert("currentProviderId".to_owned(), Value::String(id.to_owned()));

    Ok(())
}

// Preserve the original bytes, not a parsed/reserialized approximation. The
// caller retains both locks, so a cooperating writer cannot publish between
// the original snapshot and this returned-error compensation.
fn rollback_public_document_unlocked(path: &Path, original: Option<&[u8]>) -> Result<()> {
    rollback_public_document_with(
        original,
        |contents| write_bytes_atomic(path, contents, false),
        || fs::remove_file(path).map_err(anyhow::Error::from),
    )
}

fn rollback_public_document_with(
    original: Option<&[u8]>,
    restore: impl FnOnce(&[u8]) -> Result<()>,
    remove: impl FnOnce() -> Result<()>,
) -> Result<()> {
    match original {
        Some(contents) => restore(contents),
        None => remove(),
    }
}

/// Edit a key against the current raw stores, not a catalog captured by the UI.
/// The caller supplies an exact provider id; key edits never select a provider.
pub(crate) fn update_provider_api_key(root: &Path, id: &str, api_key: &str) -> Result<()> {
    with_provider_documents_locked(root, || update_provider_api_key_unlocked(root, id, api_key))
}

fn update_provider_api_key_unlocked(root: &Path, id: &str, api_key: &str) -> Result<()> {
    let global_path = root.join(".claude.json");
    let secure_path = root.join(".credentials.json");
    let (global_original, mut global) = selection_document(&global_path)?;
    let mut secure = secure_document(&secure_path)?;
    apply_provider_api_key(&mut global, &mut secure, id, api_key)?;

    // Like selection/list persistence, both guards cover the second commit and
    // returned-error compensation. Low-level writers must remain nonlocking.
    write_json_atomic(&global_path, &global, false)?;
    if let Err(error) = write_json_atomic(&secure_path, &secure, true) {
        let rollback = rollback_public_document_unlocked(&global_path, global_original.as_deref());
        return match rollback {
            Ok(()) => Err(error)
                .context("could not save secure provider key; global provider metadata restored"),
            Err(rollback) => Err(error).context(format!(
                "could not save secure provider key; global rollback also failed: {rollback}"
            )),
        };
    }
    Ok(())
}

// Key editing cannot safely normalize malformed rows or synthetic legacy ids
// and then serialize them back. Validate raw identities without dropping rows.
fn key_edit_rows<'a>(value: Option<&'a Value>, field: &str) -> Result<&'a [Value]> {
    let Some(value) = value else {
        return Ok(&[]);
    };
    let rows = value
        .as_array()
        .with_context(|| format!("{field} must be a JSON array"))?;
    for row in rows {
        let id = row
            .as_object()
            .and_then(|row| row.get("id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty() && id.trim() == *id);
        if id.is_none() {
            bail!(
                "{field} key edits require object rows with explicit nonempty unpadded string ids"
            );
        }
    }
    Ok(rows)
}

fn apply_provider_api_key(
    global: &mut Value,
    secure: &mut Value,
    id: &str,
    api_key: &str,
) -> Result<()> {
    let global_object = global
        .as_object()
        .context("configuration must be a JSON object")?;
    let secure_object = secure
        .as_object()
        .context("secure provider credentials must be a JSON object")?;
    let public_rows = key_edit_rows(
        global_object.get("customApiProviders"),
        "customApiProviders",
    )?;
    let endpoint = secure_object
        .get("customApiEndpoint")
        .map(|value| {
            value
                .as_object()
                .context("customApiEndpoint must be a JSON object")
        })
        .transpose()?;
    let private_rows = key_edit_rows(
        endpoint.and_then(|endpoint| endpoint.get("providers")),
        "customApiEndpoint.providers",
    )?;
    let matches = |row: &&Value| row.get("id").and_then(Value::as_str) == Some(id);
    let public_target = public_rows.iter().filter(matches).collect::<Vec<_>>();
    let private_target_exists = private_rows
        .iter()
        .any(|row| row.get("id").and_then(Value::as_str) == Some(id));
    if public_target.is_empty() && !private_target_exists {
        bail!("unknown Codeness provider id: {id}");
    }

    // A new private row would otherwise mask public savedModels with [] in
    // merge(). Carry that one effective field without rebuilding either list.
    let shadow_models = if !private_target_exists && !api_key.is_empty() {
        let models = saved_models(&public_target[0]["savedModels"]);
        if public_target
            .iter()
            .any(|row| saved_models(&row["savedModels"]) != models)
        {
            bail!("cannot key-edit duplicate public provider ids with different savedModels");
        }
        Some(models)
    } else {
        None
    };

    // All identity/shape checks precede mutation. Do not replace raw provider
    // objects: their unknown fields (including private-only extras) stay put.
    if let Some(rows) = global
        .as_object_mut()
        .expect("validated object")
        .get_mut("customApiProviders")
        .and_then(Value::as_array_mut)
    {
        for row in rows {
            if row.get("id").and_then(Value::as_str) == Some(id) {
                row.as_object_mut()
                    .expect("validated object")
                    .remove("apiKey");
            }
        }
    }
    if private_target_exists {
        for row in secure["customApiEndpoint"]["providers"]
            .as_array_mut()
            .expect("validated array")
        {
            if row.get("id").and_then(Value::as_str) == Some(id) {
                let row = row.as_object_mut().expect("validated object");
                if api_key.is_empty() {
                    row.remove("apiKey");
                } else {
                    row.insert("apiKey".into(), Value::String(api_key.to_owned()));
                }
            }
        }
    } else if let Some(models) = shadow_models {
        let endpoint = secure
            .as_object_mut()
            .expect("validated object")
            .entry("customApiEndpoint")
            .or_insert_with(|| serde_json::json!({}))
            .as_object_mut()
            .expect("validated object");
        endpoint
            .entry("providers")
            .or_insert_with(|| serde_json::json!([]))
            .as_array_mut()
            .expect("validated array")
            .push(serde_json::json!({"id": id, "apiKey": api_key, "savedModels": models}));
    }

    // Reuse the real legacy approval fold, but NEVER commit its normalized
    // provider lists or selection. Only the effective current key is needed.
    let catalog = merge(global, secure);
    if let Some(current) = catalog.current() {
        let next = serde_json::json!({
            "currentProviderId": current.id,
            "providers": [{"id": current.id, "apiKey": current.api_key}],
        });
        let approval = crate::custom_api_storage::persist_custom_api_providers(&next, global);
        if let Some(responses) = approval.public_patch.get("customApiKeyResponses") {
            global
                .as_object_mut()
                .expect("validated object")
                .insert("customApiKeyResponses".into(), responses.clone());
        }
    }
    Ok(())
}

/// Update or create the login-flow provider in both Codeness stores.
///
/// Mirrors `persistCustomApiProviders` (`src/utils/customApiStorage.ts:294-324`):
/// the public store keeps the provider list without `apiKey`, the secure store
/// keeps the full entries, and both name the same current provider.
pub(crate) fn upsert_custom_api_provider(
    root: &Path,
    kind: Option<ProviderKind>,
    responses: Option<bool>,
    base_url: &str,
    api_key: &str,
    model: &str,
) -> Result<Provider> {
    with_provider_documents_locked(root, || {
        upsert_custom_api_provider_unlocked(root, kind, responses, base_url, api_key, model)
    })
}

fn upsert_custom_api_provider_unlocked(
    root: &Path,
    kind: Option<ProviderKind>,
    responses: Option<bool>,
    base_url: &str,
    api_key: &str,
    model: &str,
) -> Result<Provider> {
    let mut providers = read_all(root)?;
    let index = providers
        .current_id
        .as_ref()
        .and_then(|id| providers.entries.iter().position(|entry| &entry.id == id))
        .or_else(|| (!providers.entries.is_empty()).then_some(0));
    let mut entry = match index.and_then(|index| providers.entries.get(index).cloned()) {
        Some(entry) => entry,
        None => Provider {
            id: "provider-1-oauth".to_owned(),
            name: "Provider 1".to_owned(),
            ..Provider::default()
        },
    };
    entry.kind = kind.or(entry.kind);
    entry.responses = responses.or(entry.responses);
    if !base_url.trim().is_empty() {
        entry.base_url = Some(base_url.trim().to_owned());
    }
    if !api_key.trim().is_empty() {
        entry.api_key = Some(api_key.trim().to_owned());
    }
    if !model.trim().is_empty() {
        entry.model = Some(model.trim().to_owned());
    }
    if let Some(model) = entry.model.as_ref().filter(|model| !model.is_empty()) {
        if !entry.saved_models.iter().any(|saved| saved == model) {
            entry.saved_models.push(model.clone());
        }
    }
    if let Some(index) = index {
        providers.entries[index] = entry.clone();
    } else {
        providers.entries.push(entry.clone());
    }
    providers.current_id = Some(entry.id.clone());
    persist_providers_unlocked(root, &providers)?;
    Ok(entry)
}

fn provider_format(format: &str) -> Result<(Option<ProviderKind>, Option<bool>)> {
    match format.trim().to_ascii_lowercase().as_str() {
        "anthropic" => Ok((Some(ProviderKind::Anthropic), None)),
        "openai" | "openai-chat" | "chat_completions" => {
            Ok((Some(ProviderKind::OpenAiChat), Some(false)))
        }
        "openai-responses" | "openai_responses" | "responses" => {
            Ok((Some(ProviderKind::OpenAiChat), Some(true)))
        }
        "gemini" => Ok((Some(ProviderKind::Gemini), None)),
        other => bail!("unknown provider format: {other}"),
    }
}

fn resolve_provider(providers: &Providers, target: &str) -> Result<usize> {
    let target = target.trim();
    let target = target.strip_prefix('#').unwrap_or(target);
    if let Ok(index) = target.parse::<usize>() {
        return index
            .checked_sub(1)
            .filter(|index| *index < providers.entries.len())
            .with_context(|| format!("provider was not found: {target}"));
    }
    providers
        .entries
        .iter()
        .position(|entry| entry.id == target)
        .with_context(|| format!("provider was not found: {target}"))
}

pub(crate) fn add_provider(
    root: &Path,
    name: &str,
    format: &str,
    base_url: &str,
    model: &str,
) -> Result<Provider> {
    let name = name.trim();
    if name.is_empty() || name.chars().any(char::is_control) {
        bail!("provider name must be nonempty and have no control characters");
    }
    provider_format(format)?;
    with_provider_documents_locked(root, || {
        add_provider_unlocked(root, name, format, base_url, model)
    })
}

fn add_provider_unlocked(
    root: &Path,
    name: &str,
    format: &str,
    base_url: &str,
    model: &str,
) -> Result<Provider> {
    let name = name.trim();
    if name.is_empty() || name.chars().any(char::is_control) {
        bail!("provider name must be nonempty and have no control characters");
    }
    let (kind, responses) = provider_format(format)?;
    let mut providers = read_all(root)?;
    let id = format!(
        "provider-{}-{}",
        providers.entries.len() + 1,
        crate::api::new_uuid()
    );
    let entry = Provider {
        id: id.clone(),
        name: name.to_owned(),
        kind,
        responses,
        base_url: (!base_url.trim().is_empty()).then(|| base_url.trim().to_owned()),
        model: (!model.trim().is_empty()).then(|| model.trim().to_owned()),
        saved_models: (!model.trim().is_empty())
            .then(|| vec![model.trim().to_owned()])
            .unwrap_or_default(),
        ..Provider::default()
    };
    providers.entries.push(entry.clone());
    if providers.current_id.is_none() {
        providers.current_id = Some(id);
    }
    persist_providers_unlocked(root, &providers)?;
    Ok(entry)
}

pub(crate) fn rename_provider(root: &Path, target: &str, name: &str) -> Result<()> {
    let name = name.trim();
    if name.is_empty() || name.chars().any(char::is_control) {
        bail!("provider name must be nonempty and have no control characters");
    }
    with_provider_documents_locked(root, || rename_provider_unlocked(root, target, name))
}

fn rename_provider_unlocked(root: &Path, target: &str, name: &str) -> Result<()> {
    let name = name.trim();
    if name.is_empty() || name.chars().any(char::is_control) {
        bail!("provider name must be nonempty and have no control characters");
    }
    let mut providers = read_all(root)?;
    let index = resolve_provider(&providers, target)?;
    providers.entries[index].name = name.to_owned();
    persist_providers_unlocked(root, &providers)
}

pub(crate) fn remove_provider(root: &Path, target: &str) -> Result<()> {
    with_provider_documents_locked(root, || remove_provider_unlocked(root, target))
}

fn remove_provider_unlocked(root: &Path, target: &str) -> Result<()> {
    let mut providers = read_all(root)?;
    let index = resolve_provider(&providers, target)?;
    let removed = providers.entries.remove(index);
    if providers.current_id.as_deref() == Some(removed.id.as_str()) {
        providers.current_id = providers.entries.first().map(|entry| entry.id.clone());
    }
    persist_providers_unlocked(root, &providers)
}

pub(crate) fn set_provider(
    root: &Path,
    target: &str,
    name: Option<&str>,
    format: Option<&str>,
    base_url: Option<Option<&str>>,
    model: Option<Option<&str>>,
) -> Result<()> {
    with_provider_documents_locked(root, || {
        set_provider_unlocked(root, target, name, format, base_url, model)
    })
}

fn set_provider_unlocked(
    root: &Path,
    target: &str,
    name: Option<&str>,
    format: Option<&str>,
    base_url: Option<Option<&str>>,
    model: Option<Option<&str>>,
) -> Result<()> {
    let mut providers = read_all(root)?;
    let index = resolve_provider(&providers, target)?;
    let entry = &mut providers.entries[index];
    if let Some(name) = name {
        let name = name.trim();
        if name.is_empty() || name.chars().any(char::is_control) {
            bail!("provider name must be nonempty and have no control characters");
        }
        entry.name = name.to_owned();
    }
    if let Some(format) = format {
        let (kind, responses) = provider_format(format)?;
        entry.kind = kind;
        entry.responses = responses;
    }
    if let Some(base_url) = base_url {
        entry.base_url = base_url
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned);
    }
    if let Some(model) = model {
        entry.model = model
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned);
        if let Some(model) = entry.model.clone() {
            if !entry.saved_models.iter().any(|saved| saved == &model) {
                entry.saved_models.push(model);
            }
        }
    }
    persist_providers_unlocked(root, &providers)
}

/// Mirror `add-model` / `remove-model` onto a Codeness provider when the store has
/// an entry at `target` (1-based index or id); otherwise report `None` so the
/// native-only config keeps working.
pub(crate) fn try_update_saved_model(
    root: &Path,
    target: &str,
    model: &str,
    add: bool,
    create: bool,
) -> Result<Option<(Provider, bool)>> {
    let model = model.trim();
    if model.is_empty() {
        bail!("model id must be nonempty");
    }
    with_provider_documents_locked(root, || {
        try_update_saved_model_unlocked(root, target, model, add, create)
    })
}

fn try_update_saved_model_unlocked(
    root: &Path,
    target: &str,
    model: &str,
    add: bool,
    create: bool,
) -> Result<Option<(Provider, bool)>> {
    let model = model.trim();
    if model.is_empty() {
        bail!("model id must be nonempty");
    }
    let mut providers = read_all(root)?;
    let index = match resolve_provider(&providers, target) {
        Ok(index) => index,
        // Legacy's `/add-model` with index 0 on an empty store creates
        // `Provider 1` and inserts it at the front (`add-model.ts:35-43`).
        Err(_) if create && providers.entries.is_empty() => {
            let id = format!("provider-1-{}", crate::api::new_uuid());
            providers.entries.insert(
                0,
                Provider {
                    id: id.clone(),
                    name: "Provider 1".to_owned(),
                    ..Provider::default()
                },
            );
            providers.current_id = Some(id);
            0
        }
        Err(_) => return Ok(None),
    };
    let entry = &mut providers.entries[index];
    let existing = entry.saved_models.iter().any(|saved| saved == model);
    if add {
        if !existing {
            entry.saved_models.push(model.to_owned());
        }
        entry.model = Some(model.to_owned());
    } else {
        if !existing {
            bail!("saved model not found: {model}");
        }
        entry.saved_models.retain(|saved| saved != model);
        // `remove-model.ts:46-47`: removing the active model promotes the
        // first remaining saved model, and removing the last one clears it.
        if entry.model.as_deref() == Some(model) {
            entry.model = entry.saved_models.first().cloned();
        }
    }
    let updated = entry.clone();
    let is_current = providers.current_id.as_deref() == Some(updated.id.as_str());
    persist_providers_unlocked(root, &providers)?;
    Ok(Some((updated, is_current)))
}

/// Read-only half of [`try_update_saved_model`]: the same target resolution and
/// "model not in the saved list" rejection, without writing either store. The
/// native config is written only after this returns `Ok` (or `Ok(None)` when
/// there is no Codeness store to mirror into), so a Codeness-side rejection can no
/// longer leave the native file half-updated.
pub(crate) fn try_validate_saved_model(
    root: &Path,
    target: &str,
    model: &str,
    add: bool,
    create: bool,
) -> Result<Option<()>> {
    let model = model.trim();
    if model.is_empty() {
        bail!("model id must be nonempty");
    }
    let providers = read_all(root)?;
    let index = match resolve_provider(&providers, target) {
        Ok(index) => index,
        Err(_) if create && providers.entries.is_empty() => return Ok(Some(())),
        Err(_) => return Ok(None),
    };
    if !add {
        let entry = &providers.entries[index];
        if !entry.saved_models.iter().any(|saved| saved == model) {
            bail!("saved model not found: {model}");
        }
    }
    Ok(Some(()))
}

fn provider_json(provider: &Provider, include_key: bool) -> Value {
    let (name, mode) = match provider.kind {
        Some(ProviderKind::OpenAiChat | ProviderKind::OpenAiResponses) => (
            "openai",
            Some(if provider.responses == Some(true) {
                "responses"
            } else {
                "chat_completions"
            }),
        ),
        Some(ProviderKind::Gemini) => ("gemini", None),
        _ => ("anthropic", None),
    };
    let mut object = serde_json::Map::new();
    object.insert("id".into(), Value::String(provider.id.clone()));
    object.insert("name".into(), Value::String(provider.name.clone()));
    object.insert("provider".into(), Value::String(name.into()));
    if let Some(mode) = mode {
        object.insert("openaiCompatMode".into(), Value::String(mode.into()));
    }
    if let Some(value) = provider.base_url.as_ref().filter(|value| !value.is_empty()) {
        object.insert("baseURL".into(), Value::String(value.clone()));
    }
    if include_key {
        if let Some(value) = provider.api_key.as_ref().filter(|value| !value.is_empty()) {
            object.insert("apiKey".into(), Value::String(value.clone()));
        }
    }
    if let Some(value) = provider.model.as_ref().filter(|value| !value.is_empty()) {
        object.insert("model".into(), Value::String(value.clone()));
    }
    object.insert(
        "savedModels".into(),
        Value::Array(
            provider
                .saved_models
                .iter()
                .map(|model| Value::String(model.clone()))
                .collect(),
        ),
    );
    Value::Object(object)
}

// Only mutation inners holding both document locks may call this function.
fn persist_providers_unlocked(root: &Path, providers: &Providers) -> Result<()> {
    let global_path = root.join(".claude.json");
    let secure_path = root.join(".credentials.json");
    let (global_original, mut global) = selection_document(&global_path)?;
    let mut secure = secure_document(&secure_path)?;
    apply_provider_list(&mut global, &mut secure, providers)?;

    write_json_atomic(&global_path, &global, false)?;
    if let Err(error) = write_json_atomic(&secure_path, &secure, true) {
        let rollback = rollback_public_document_unlocked(&global_path, global_original.as_deref());
        return match rollback {
            Ok(()) => Err(error)
                .context("could not save secure provider list; global provider list restored"),
            Err(rollback) => Err(error).context(format!(
                "could not save secure provider list; global rollback also failed: {rollback}"
            )),
        };
    }
    Ok(())
}

fn apply_provider_list(
    global: &mut Value,
    secure: &mut Value,
    providers: &Providers,
) -> Result<()> {
    let public = providers
        .entries
        .iter()
        .map(|entry| provider_json(entry, false))
        .collect::<Vec<_>>();
    let private = providers
        .entries
        .iter()
        .map(|entry| provider_json(entry, true))
        .collect::<Vec<_>>();
    let global_object = global.as_object_mut().expect("validated object");
    global_object.insert("customApiProviders".into(), Value::Array(public));
    global_object.insert(
        "currentCustomApiProviderId".into(),
        providers
            .current_id
            .clone()
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    let endpoint = secure
        .as_object_mut()
        .expect("validated object")
        .entry("customApiEndpoint")
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    let endpoint = endpoint
        .as_object_mut()
        .context("customApiEndpoint must be a JSON object")?;
    endpoint.insert("providers".into(), Value::Array(private));
    endpoint.insert(
        "currentProviderId".into(),
        providers
            .current_id
            .clone()
            .map(Value::String)
            .unwrap_or(Value::Null),
    );

    Ok(())
}

#[cfg(test)]
#[path = "../tests/codeness_transaction_regressions.rs"]
mod transaction_regressions;
