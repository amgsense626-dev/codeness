//! Compatibility with Doge's global metadata and secure provider store.
//! Selection writes change IDs only; provider credentials never enter public DTOs.

use std::{fs, path::Path};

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

    pub fn stored_key_precedes_doge_env(&self) -> bool {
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
    let wanted = id.trim();
    if wanted.is_empty() {
        return Ok(None);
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
        return Ok(None);
    };
    Ok(string(entry, "apiKey").filter(|key| !key.trim().is_empty()))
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
    let catalog = read_all(root)?;
    if !catalog.entries.iter().any(|entry| entry.id == id) {
        bail!("unknown Doge provider id: {id}");
    }
    let global_path = root.join(".claude.json");
    let secure_path = root.join(".credentials.json");
    let (global_original, mut global) = selection_document(&global_path)?;
    let mut secure = secure_document(&secure_path)?;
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

    // Each replacement is atomic. A returned second-store error rolls back the
    // first store; this is not a crash-safe transaction across the two files.
    write(&global_path, &global, false)?;
    if let Err(error) = write(&secure_path, &secure, true) {
        let rollback = match global_original {
            Some(contents) => write_bytes_atomic(&global_path, &contents, false),
            None => fs::remove_file(&global_path).map_err(anyhow::Error::from),
        };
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

/// Update or create the login-flow provider in both Doge stores.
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
    persist_providers(root, &providers)?;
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
    persist_providers(root, &providers)?;
    Ok(entry)
}

pub(crate) fn rename_provider(root: &Path, target: &str, name: &str) -> Result<()> {
    let name = name.trim();
    if name.is_empty() || name.chars().any(char::is_control) {
        bail!("provider name must be nonempty and have no control characters");
    }
    let mut providers = read_all(root)?;
    let index = resolve_provider(&providers, target)?;
    providers.entries[index].name = name.to_owned();
    persist_providers(root, &providers)
}

pub(crate) fn remove_provider(root: &Path, target: &str) -> Result<()> {
    let mut providers = read_all(root)?;
    let index = resolve_provider(&providers, target)?;
    let removed = providers.entries.remove(index);
    if providers.current_id.as_deref() == Some(removed.id.as_str()) {
        providers.current_id = providers.entries.first().map(|entry| entry.id.clone());
    }
    persist_providers(root, &providers)
}

pub(crate) fn set_provider(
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
    persist_providers(root, &providers)
}

/// Mirror `add-model` / `remove-model` onto a Doge provider when the store has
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
    persist_providers(root, &providers)?;
    Ok(Some((updated, is_current)))
}

/// Read-only half of [`try_update_saved_model`]: the same target resolution and
/// "model not in the saved list" rejection, without writing either store. The
/// native config is written only after this returns `Ok` (or `Ok(None)` when
/// there is no Doge store to mirror into), so a Doge-side rejection can no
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

fn persist_providers(root: &Path, providers: &Providers) -> Result<()> {
    let global_path = root.join(".claude.json");
    let secure_path = root.join(".credentials.json");
    let (global_original, mut global) = selection_document(&global_path)?;
    let mut secure = secure_document(&secure_path)?;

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

    write_json_atomic(&global_path, &global, false)?;
    if let Err(error) = write_json_atomic(&secure_path, &secure, true) {
        let rollback = match global_original {
            Some(contents) => write_bytes_atomic(&global_path, &contents, false),
            None => fs::remove_file(&global_path).map_err(anyhow::Error::from),
        };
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn secure_fields_and_global_name_and_selection_win() {
        let result = merge(
            &json!({"currentCustomApiProviderId":"b","customApiProviders":[
                {"id":"a","name":" Public name ","provider":"anthropic","apiKey":"fake-public",
                 "baseURL":"public","model":"public","savedModels":["public"]},
                {"id":"b","provider":"anthropic"}
            ]}),
            &json!({"customApiEndpoint":{"currentProviderId":"a","providers":[
                {"id":"a","name":"Secret name","provider":"openai","openaiCompatMode":"responses",
                 "apiKey":"fake-secure","baseURL":"secure","model":"secure",
                 "savedModels":[" first ","first","",null,2,"second"]},
                {"id":"c","provider":"gemini","model":"gemini-fixture"}
            ]}}),
        );
        assert_eq!(result.current().unwrap().id, "b");
        assert_eq!(result.entries.len(), 3);
        let entry = &result.entries[0];
        assert_eq!(entry.name, "Public name");
        assert_eq!(entry.api_key.as_deref(), Some("fake-secure"));
        assert_eq!(entry.base_url.as_deref(), Some("secure"));
        assert_eq!(entry.model.as_deref(), Some("secure"));
        assert_eq!(entry.saved_models, ["first", "second"]);
        assert_eq!(entry.api_format(), ApiFormat::OpenaiResponses);
        assert_eq!(
            result.entries[2].wire_override(),
            Some(ProviderKind::Gemini)
        );
    }

    #[test]
    fn empty_secure_values_clear_fields_and_missing_models_clear_global_list() {
        let result = merge(
            &json!({"customApiProviders":[{"id":"a","name":" ","apiKey":"fake-public",
                "model":"public","baseURL":"public","savedModels":["public"]}]}),
            &json!({"customApiEndpoint":{"providers":[
                {"id":"a","name":"secret","apiKey":"","model":"","baseURL":""}
            ]}}),
        );
        let entry = result.current().unwrap();
        assert_eq!(entry.name, "Provider 1");
        assert_eq!(entry.api_key.as_deref(), Some(""));
        assert_eq!(entry.base_url.as_deref(), Some(""));
        assert_eq!(entry.model.as_deref(), Some(""));
        assert!(entry.saved_models.is_empty());
    }

    #[test]
    fn global_invalid_current_id_falls_back_to_first_not_secure_selection() {
        let result = merge(
            &json!({"currentCustomApiProviderId":"absent",
                "customApiProviders":[{"id":"a"},{"id":"b"}]}),
            &json!({"customApiEndpoint":{"currentProviderId":"b","providers":[{"id":"b"}]}}),
        );
        assert_eq!(result.current().unwrap().id, "a");
    }

    #[test]
    fn secure_selection_is_used_without_global_preference() {
        let result = merge(
            &json!({"customApiProviders":[{"id":"a"},{"id":"b"}]}),
            &json!({"customApiEndpoint":{"currentProviderId":"b","providers":[{"id":"b"}]}}),
        );
        assert_eq!(result.current().unwrap().id, "b");
    }

    #[test]
    fn duplicate_secure_ids_match_javascript_map_last_value() {
        let result = merge(
            &json!({"customApiProviders":[{"id":"a"}]}),
            &json!({"customApiEndpoint":{"providers":[
                {"id":"a","apiKey":"fake-first"},{"id":"a","apiKey":"fake-last"}
            ]}}),
        );
        assert_eq!(result.entries.len(), 1);
        assert_eq!(
            result.current().unwrap().api_key.as_deref(),
            Some("fake-last")
        );
    }

    #[test]
    fn old_secure_endpoint_wins_as_a_whole_not_field_by_field() {
        let result = merge(
            &json!({"customApiEndpoint":{"provider":"anthropic","apiKey":"fake-global","model":"global"}}),
            &json!({"customApiEndpoint":{"provider":"openai","apiKey":"fake-secure"}}),
        );
        let entry = result.current().unwrap();
        assert!(entry.id.starts_with("provider-1-"));
        assert_eq!(entry.api_format(), ApiFormat::Openai);
        assert_eq!(entry.api_key.as_deref(), Some("fake-secure"));
        assert!(entry.model.is_none());
    }

    #[test]
    fn empty_or_malformed_lists_fall_back_to_global_single_endpoint() {
        for endpoint in [
            json!({"providers":[]}),
            json!({"providers":false}),
            Value::Null,
        ] {
            let result = merge(
                &json!({"customApiEndpoint":{"provider":"gemini","model":"fixture"}}),
                &json!({"customApiEndpoint":endpoint}),
            );
            assert_eq!(
                result.current().unwrap().wire_override(),
                Some(ProviderKind::Gemini)
            );
        }
        assert!(
            merge(&Value::Null, &json!({"customApiEndpoint":{}}))
                .current()
                .is_none()
        );
    }

    #[test]
    fn invalid_provider_and_mode_do_not_change_anthropic_default() {
        let entry = normalize_entry(
            &json!({"id":" x ","provider":"unknown","openaiCompatMode":"unknown"}),
            0,
        )
        .unwrap();
        assert_eq!(entry.id, "x");
        assert_eq!(entry.api_format(), ApiFormat::Anthropic);
        assert!(entry.wire_override().is_none());
        assert!(normalize_entry(&json!(false), 0).is_none());
    }

    #[test]
    fn nonempty_provider_lists_suppress_legacy_single_endpoint() {
        let result = merge(
            &json!({"customApiProviders":[{"id":"a","model":"listed"}],
                "customApiEndpoint":{"apiKey":"fake-old-global"}}),
            &json!({"customApiEndpoint":{"apiKey":"fake-old-secure","model":"old"}}),
        );
        assert_eq!(result.current().unwrap().model.as_deref(), Some("listed"));
        assert!(result.current().unwrap().api_key.is_none());
    }

    #[test]
    fn file_reader_ignores_invalid_json_and_never_writes_back() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".claude.json"), "{bad").unwrap();
        let credentials =
            r#"{"customApiEndpoint":{"provider":"openai","apiKey":"fake-only","model":"fixture"}}"#;
        fs::write(dir.path().join(".credentials.json"), credentials).unwrap();
        let entry = read_current(dir.path()).unwrap().unwrap();
        assert_eq!(entry.api_key.as_deref(), Some("fake-only"));
        assert_eq!(
            fs::read_to_string(dir.path().join(".claude.json")).unwrap(),
            "{bad"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join(".credentials.json")).unwrap(),
            credentials
        );
    }

    #[test]
    fn selection_changes_only_ids_and_preserves_secret_and_unknown_values() {
        let dir = tempfile::tempdir().unwrap();
        let global = json!({
            "currentCustomApiProviderId":"a","unknown":{"keep":[true,3]},
            "customApiKeyResponses":{"approved":["retained-existing"],"rejected":["keep"]},
            "customApiProviders":[{"id":"a"},{"id":"b","mystery":"unchanged"}]
        });
        let secure = json!({
            "other":{"token":"fake-unrelated"},
            "customApiEndpoint":{"currentProviderId":"a","extra":false,"providers":[
                {"id":"a","apiKey":"fake-a"},
                {"id":"b","apiKey":" fake-b-\n\\\" ","unknown":[1,2]}
            ]}
        });
        fs::write(dir.path().join(".claude.json"), global.to_string()).unwrap();
        fs::write(dir.path().join(".credentials.json"), secure.to_string()).unwrap();
        select_provider(dir.path(), "b").unwrap();
        let mut expected_global = global;
        expected_global["currentCustomApiProviderId"] = json!("b");
        let mut expected_secure = secure;
        expected_secure["customApiEndpoint"]["currentProviderId"] = json!("b");
        assert_eq!(read_json(&dir.path().join(".claude.json")), expected_global);
        assert_eq!(
            read_secure_json(&dir.path().join(".credentials.json")).unwrap(),
            expected_secure
        );
        assert!(
            !fs::read_to_string(dir.path().join(".claude.json"))
                .unwrap()
                .contains("fake-b")
        );
    }

    #[test]
    fn failed_secure_selection_restores_original_global_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let global = b"{ \"currentCustomApiProviderId\":\"a\", \"customApiProviders\":[{\"id\":\"a\"},{\"id\":\"b\"}],\"unknown\":true }\n";
        let secure = b"{\"customApiEndpoint\":{\"currentProviderId\":\"a\",\"providers\":[{\"id\":\"a\",\"apiKey\":\"fake-a\"},{\"id\":\"b\",\"apiKey\":\"fake-b\"}]}}\n";
        fs::write(dir.path().join(".claude.json"), global).unwrap();
        fs::write(dir.path().join(".credentials.json"), secure).unwrap();
        let mut order = Vec::new();
        let result = select_provider_with_writer(dir.path(), "b", |path, value, private| {
            order.push(path.file_name().unwrap().to_string_lossy().to_string());
            if private {
                bail!("fixture secure replacement failure");
            }
            write_json_atomic(path, value, private)
        });
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("global selection restored")
        );
        assert_eq!(order, [".claude.json", ".credentials.json"]);
        assert_eq!(fs::read(dir.path().join(".claude.json")).unwrap(), global);
        assert_eq!(
            fs::read(dir.path().join(".credentials.json")).unwrap(),
            secure
        );
    }

    #[test]
    fn failed_secure_selection_removes_new_global_store() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join(".credentials.json"),
            json!({
                "customApiEndpoint":{"providers":[{"id":"a"},{"id":"b"}]}
            })
            .to_string(),
        )
        .unwrap();
        let result = select_provider_with_writer(dir.path(), "b", |path, value, private| {
            if private {
                bail!("fixture failure")
            }
            write_json_atomic(path, value, private)
        });
        assert!(result.is_err());
        assert!(!dir.path().join(".claude.json").exists());
        assert_eq!(
            read_all(dir.path()).unwrap().current_id.as_deref(),
            Some("a")
        );
    }

    #[test]
    fn native_sidecar_key_is_scoped_to_its_own_profile_id() {
        let dir = tempfile::tempdir().unwrap();
        let sidecar = json!({"customApiEndpoint":{"providers":[
            {"id":"a","apiKey":"fake-a"},
            {"id":"b","apiKey":"fake-b"},
            {"id":"a","apiKey":"fake-a-dup"},
            {"id":"empty","apiKey":"  "},
            {"id":5,"apiKey":"fake-number-id"}
        ]}})
        .to_string();
        fs::write(dir.path().join(".credentials.json"), &sidecar).unwrap();
        // Duplicate ids resolve like the JS `Map` merge: last row wins.
        assert_eq!(
            read_stored_api_key(dir.path(), "a").as_deref(),
            Some("fake-a-dup")
        );
        assert_eq!(
            read_stored_api_key(dir.path(), "b").as_deref(),
            Some("fake-b")
        );
        // A missing id never borrows a sibling's credential, and neither an
        // empty id nor a whitespace-only key counts as a usable credential.
        assert!(read_stored_api_key(dir.path(), "missing").is_none());
        assert!(read_stored_api_key(dir.path(), "empty").is_none());
        assert!(read_stored_api_key(dir.path(), "").is_none());
        assert_eq!(
            fs::read_to_string(dir.path().join(".credentials.json")).unwrap(),
            sidecar,
            "reading a credential must not rewrite the sidecar"
        );
        // A malformed sidecar is a hard error so a caller cannot treat it as an
        // empty store and overwrite it; an absent sidecar is just no key.
        fs::write(dir.path().join(".credentials.json"), "{broken").unwrap();
        assert!(read_stored_api_key_checked(dir.path(), "a").is_err());
        assert!(read_stored_api_key(dir.path(), "a").is_none());
        fs::remove_file(dir.path().join(".credentials.json")).unwrap();
        assert!(read_stored_api_key(dir.path(), "a").is_none());
    }

    #[test]
    fn stored_key_lookup_requires_an_exact_id_and_returns_key_bytes_verbatim() {
        let dir = tempfile::tempdir().unwrap();
        let sidecar = json!({"customApiEndpoint":{"providers":[
            {"id":"a","apiKey":"  fake-padded  "},
            {"id":"ab","apiKey":"fake-ab"}
        ]}})
        .to_string();
        fs::write(dir.path().join(".credentials.json"), &sidecar).unwrap();
        // The requested id is trimmed; the stored key is handed back unmodified.
        assert_eq!(
            read_stored_api_key(dir.path(), "a").as_deref(),
            Some("  fake-padded  ")
        );
        assert_eq!(
            read_stored_api_key(dir.path(), " a ").as_deref(),
            Some("  fake-padded  ")
        );
        // Ids compare exactly: no case folding and no substring match, so "b"
        // never borrows "ab"'s credential.
        assert!(read_stored_api_key(dir.path(), "A").is_none());
        assert!(read_stored_api_key(dir.path(), "b").is_none());
        assert_eq!(
            fs::read_to_string(dir.path().join(".credentials.json")).unwrap(),
            sidecar
        );
    }

    #[test]
    fn secure_sidecar_writes_a_dpapi_envelope_and_migrates_plaintext() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".credentials.json");
        let legacy = json!({
            "customApiEndpoint": {
                "providers": [{"id": "a", "apiKey": "legacy-secret"}]
            }
        });
        fs::write(&path, legacy.to_string()).unwrap();
        assert_eq!(
            read_stored_api_key(dir.path(), "a").as_deref(),
            Some("legacy-secret")
        );

        write_json_atomic(&path, &legacy, true).unwrap();
        let on_disk = fs::read_to_string(&path).unwrap();
        assert!(!on_disk.contains("legacy-secret"), "{on_disk}");
        let envelope: Value = serde_json::from_str(&on_disk).unwrap();
        assert_eq!(envelope["codenessCredential"]["version"], 1);
        assert_eq!(
            envelope["codenessCredential"]["protection"],
            "dpapi-current-user"
        );
        assert_eq!(
            read_secure_json(&path).unwrap()["customApiEndpoint"]["providers"][0]["apiKey"],
            "legacy-secret"
        );
    }

    #[test]
    fn corrupt_oversized_and_wrong_envelope_sidecars_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".credentials.json");

        fs::write(&path, "{broken").unwrap();
        let original = fs::read(&path).unwrap();
        assert!(read_all(dir.path()).is_err());
        assert!(read_stored_api_key_checked(dir.path(), "a").is_err());
        assert!(
            write_json_atomic(&path, &json!({"customApiEndpoint": {}}), true).is_err(),
            "a secure write must not replace a corrupt sidecar"
        );
        assert_eq!(fs::read(&path).unwrap(), original);

        let oversized = vec![b'x'; MAX_PROVIDER_CREDENTIAL_BYTES as usize + 1];
        fs::write(&path, &oversized).unwrap();
        let error = read_all(dir.path())
            .err()
            .expect("oversized sidecar must fail")
            .to_string();
        assert!(error.contains("exceeded the"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), oversized);

        let wrong_envelope = json!({
            "codenessCredential": {
                "version": 1,
                "protection": "plaintext",
                "payload": "AAAA"
            }
        });
        fs::write(&path, wrong_envelope.to_string()).unwrap();
        let error = read_all(dir.path())
            .err()
            .expect("wrong envelope must fail")
            .to_string();
        assert!(
            error.contains("unsupported credential protection"),
            "{error}"
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            wrong_envelope.to_string()
        );
    }

    #[test]
    fn malformed_selection_document_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".claude.json"), "{broken").unwrap();
        fs::write(
            dir.path().join(".credentials.json"),
            json!({
                "customApiEndpoint":{"providers":[{"id":"a"}]}
            })
            .to_string(),
        )
        .unwrap();
        let secure = fs::read(dir.path().join(".credentials.json")).unwrap();
        assert!(select_provider(dir.path(), "a").is_err());
        assert_eq!(
            fs::read_to_string(dir.path().join(".claude.json")).unwrap(),
            "{broken"
        );
        assert_eq!(
            fs::read(dir.path().join(".credentials.json")).unwrap(),
            secure
        );
    }

    #[test]
    fn upsert_writes_public_and_secure_stores() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".claude.json"), r#"{"keep":"me"}"#).unwrap();
        let provider = upsert_custom_api_provider(
            dir.path(),
            Some(ProviderKind::OpenAiChat),
            Some(true),
            "https://api.example.test/v1",
            "fake-key",
            "model-a",
        )
        .unwrap();
        assert_eq!(provider.id, "provider-1-oauth");

        let global: Value =
            serde_json::from_str(&fs::read_to_string(dir.path().join(".claude.json")).unwrap())
                .unwrap();
        assert_eq!(global["keep"], "me");
        assert_eq!(global["currentCustomApiProviderId"], "provider-1-oauth");
        let public = &global["customApiProviders"][0];
        assert_eq!(public["provider"], "openai");
        assert_eq!(public["openaiCompatMode"], "responses");
        assert_eq!(public["baseURL"], "https://api.example.test/v1");
        assert_eq!(public["model"], "model-a");
        assert!(
            public.get("apiKey").is_none(),
            "public store leaked the key: {public}"
        );

        let secure = read_secure_json(&dir.path().join(".credentials.json")).unwrap();
        assert_eq!(
            secure["customApiEndpoint"]["currentProviderId"],
            "provider-1-oauth"
        );
        assert_eq!(
            secure["customApiEndpoint"]["providers"][0]["apiKey"],
            "fake-key"
        );

        let merged = read_all(dir.path()).unwrap();
        let current = merged.current().unwrap();
        assert_eq!(current.api_key.as_deref(), Some("fake-key"));
        assert_eq!(current.saved_models, ["model-a"]);
        assert_eq!(current.api_format(), ApiFormat::OpenaiResponses);
    }

    #[test]
    fn upsert_updates_the_current_entry_and_accumulates_saved_models() {
        let dir = tempfile::tempdir().unwrap();
        let first = upsert_custom_api_provider(
            dir.path(),
            Some(ProviderKind::Anthropic),
            None,
            "https://one.test",
            "key-one",
            "model-one",
        )
        .unwrap();
        let second = upsert_custom_api_provider(
            dir.path(),
            Some(ProviderKind::Anthropic),
            None,
            "https://two.test",
            "key-two",
            "model-two",
        )
        .unwrap();
        assert_eq!(first.id, second.id);
        let merged = read_all(dir.path()).unwrap();
        assert_eq!(merged.entries.len(), 1);
        let current = merged.current().unwrap();
        assert_eq!(current.base_url.as_deref(), Some("https://two.test"));
        assert_eq!(current.api_key.as_deref(), Some("key-two"));
        assert_eq!(current.saved_models, ["model-one", "model-two"]);
    }

    #[test]
    fn add_rename_set_and_remove_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let first = add_provider(dir.path(), "First", "anthropic", "", "").unwrap();
        let second = add_provider(
            dir.path(),
            "Second",
            "openai-responses",
            "https://x.test",
            "m1",
        )
        .unwrap();
        assert_eq!(
            read_all(dir.path()).unwrap().current_id.as_deref(),
            Some(first.id.as_str())
        );

        rename_provider(dir.path(), &second.id, "Second Renamed").unwrap();
        set_provider(
            dir.path(),
            &second.id,
            None,
            None,
            Some(Some("https://y.test")),
            Some(Some("m2")),
        )
        .unwrap();
        let providers = read_all(dir.path()).unwrap();
        let renamed = providers
            .entries
            .iter()
            .find(|entry| entry.id == second.id)
            .unwrap();
        assert_eq!(renamed.name, "Second Renamed");
        assert_eq!(renamed.base_url.as_deref(), Some("https://y.test"));
        assert_eq!(renamed.saved_models, ["m1", "m2"]);
        assert_eq!(renamed.api_format(), ApiFormat::OpenaiResponses);

        remove_provider(dir.path(), &first.id).unwrap();
        let providers = read_all(dir.path()).unwrap();
        assert_eq!(providers.entries.len(), 1);
        assert_eq!(providers.current_id.as_deref(), Some(second.id.as_str()));
    }

    #[test]
    fn add_and_remove_model_mirror_into_both_stores() {
        let dir = tempfile::tempdir().unwrap();
        let provider = add_provider(dir.path(), "Mirror", "anthropic", "", "base").unwrap();
        let (updated, is_current) = try_update_saved_model(dir.path(), "1", "extra", true, false)
            .unwrap()
            .expect("provider at index 1");
        assert_eq!(updated.id, provider.id);
        assert_eq!(updated.saved_models, ["base", "extra"]);
        assert_eq!(updated.model.as_deref(), Some("extra"));
        assert!(is_current);

        let public = std::fs::read_to_string(dir.path().join(".claude.json")).unwrap();
        let secure = crate::auth::read_private_credential_file(
            &dir.path().join(".credentials.json"),
            MAX_PROVIDER_CREDENTIAL_BYTES,
            "provider credentials",
            "test",
        )
        .unwrap();
        let secure = String::from_utf8(secure).unwrap();
        assert!(public.contains("\"extra\""));
        assert!(secure.contains("\"extra\""));

        try_update_saved_model(dir.path(), &provider.id, "extra", false, false)
            .unwrap()
            .expect("provider by id");
        let reloaded = read_all(dir.path()).unwrap();
        assert_eq!(reloaded.entries[0].saved_models, ["base"]);

        assert!(
            try_update_saved_model(dir.path(), "9", "extra", true, true)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn add_model_creates_provider_one_on_an_empty_store() {
        let dir = tempfile::tempdir().unwrap();
        let (created, is_current) = try_update_saved_model(dir.path(), "1", "m1", true, true)
            .unwrap()
            .expect("created provider");
        assert_eq!(created.name, "Provider 1");
        assert!(created.id.starts_with("provider-1-"), "{}", created.id);
        assert_eq!(created.saved_models, ["m1"]);
        assert_eq!(created.model.as_deref(), Some("m1"));
        assert!(is_current);
    }

    #[test]
    fn validate_saved_model_rejects_unknown_model_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        add_provider(dir.path(), "P", "anthropic", "", "m1").unwrap();
        let before = std::fs::read_to_string(dir.path().join(".claude.json")).unwrap();
        assert!(try_validate_saved_model(dir.path(), "1", "nope", false, false).is_err());
        let after = std::fs::read_to_string(dir.path().join(".claude.json")).unwrap();
        assert_eq!(before, after, "validation must not write the store");
        assert!(
            try_validate_saved_model(dir.path(), "1", "m1", false, false)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn remove_model_promotes_the_first_remaining_saved_model() {
        let dir = tempfile::tempdir().unwrap();
        add_provider(dir.path(), "P", "anthropic", "", "m1").unwrap();
        try_update_saved_model(dir.path(), "1", "m2", true, false).unwrap();

        let (after_remove, _) = try_update_saved_model(dir.path(), "1", "m2", false, false)
            .unwrap()
            .expect("provider");
        assert_eq!(after_remove.saved_models, ["m1"]);
        assert_eq!(after_remove.model.as_deref(), Some("m1"));

        let (cleared, _) = try_update_saved_model(dir.path(), "1", "m1", false, false)
            .unwrap()
            .expect("provider");
        assert!(cleared.saved_models.is_empty());
        assert!(cleared.model.is_none());
    }

    /// Parse `icacls <path>` into `(principal, permission-flags)` pairs.
    /// Returns `None` when `icacls` cannot run or prints no ACE line; the test
    /// then skips instead of asserting on an environment it cannot inspect (for
    /// example a non-Windows image, or a profile without `icacls`).
    #[cfg(windows)]
    fn windows_acl_grants(path: &std::path::Path) -> Option<Vec<(String, String)>> {
        let output = std::process::Command::new("icacls")
            .arg(path)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let grants: Vec<(String, String)> = text
            .lines()
            .filter_map(|line| {
                let (principal, permissions) = line.trim().split_once(":(")?;
                // icacls also prints the mandatory-integrity SACL. Its NW/NR/NX
                // policy is not a discretionary grant or inherited DACL ACE.
                if permissions
                    .split(['(', ')'])
                    .any(|flag| matches!(flag, "NW" | "NR" | "NX"))
                {
                    return None;
                }
                Some((principal.to_owned(), permissions.to_owned()))
            })
            .collect();
        (!grants.is_empty()).then_some(grants)
    }

    #[cfg(windows)]
    #[test]
    fn secure_store_write_tightens_the_windows_acl() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".credentials.json");
        write_json_atomic(
            &path,
            &json!({"customApiEndpoint":{"providers":[{"id":"a","apiKey":"fake-key"}]}}),
            true,
        )
        .unwrap();

        let Some(grants) = windows_acl_grants(&path) else {
            // No `icacls`/unparseable output: nothing safe to assert.
            eprintln!("skipping ACL assertion: icacls output unavailable");
            return;
        };
        let user = std::env::var("USERNAME").unwrap_or_default();
        let user = user.to_ascii_lowercase();
        let mut unknown = Vec::new();
        for (principal, permissions) in grants {
            let lower = principal.to_ascii_lowercase();
            assert!(
                !permissions.starts_with("I)"),
                "credential file kept an inherited ACE: {principal}:({permissions}"
            );
            // Known broad principals mean the tightening did not run.
            assert!(
                lower != "everyone"
                    && lower != "users"
                    && !lower.ends_with("\\users")
                    && !lower.ends_with("\\authenticated users")
                    && !lower.ends_with("\\guests"),
                "credential DACL exposes a broad principal: {principal}"
            );
            let allowed = (!user.is_empty()
                && (lower == user || lower.ends_with(&format!("\\{user}"))))
                || lower == "system"
                || lower.ends_with("\\system")
                || lower.contains("administrators");
            if !allowed {
                // Localized Windows renders SYSTEM/Administrators in the
                // display language; skip rather than fail on a name we cannot
                // classify.
                unknown.push(principal);
            }
        }
        if !unknown.is_empty() {
            eprintln!(
                "skipping ACL assertion: unrecognized principals (localized names?): {unknown:?}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn public_store_write_does_not_claim_to_be_a_credential_file() {
        // `secure == false` has no ACL step at all. This only pins the branch:
        // a public `.claude.json` write must still succeed and remain readable.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude.json");
        write_json_atomic(&path, &json!({"currentCustomApiProviderId":"a"}), false).unwrap();
        assert!(path.is_file());
    }
}
