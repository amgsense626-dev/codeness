//! Codeness global metadata and secure provider store.
//! Selection writes change IDs only; provider credentials never enter public DTOs.

use std::{
    cell::RefCell,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::ApiFormat;
use crate::provider_types::ProviderKind;

/// Bound both the stored provider sidecar and its decoded JSON on read and write.
const MAX_PROVIDER_CREDENTIAL_BYTES: u64 = 1024 * 1024;
/// Bound each public snapshot and the complete protected transaction journal.
/// A provider update fails before either document changes when its recovery
/// record would exceed this bound.
pub(super) const MAX_PROVIDER_TRANSACTION_BYTES: u64 = 4 * 1024 * 1024;
/// Public provider metadata can grow beyond a transaction snapshot, but must
/// never become an unbounded allocation target.
pub(super) const MAX_PUBLIC_CONFIG_BYTES: u64 = 64 * 1024 * 1024;
const PROVIDER_TRANSACTION_VERSION: u32 = 1;
const PROVIDER_TRANSACTION_FILE: &str = ".codeness-provider-transaction.json";
const MAX_SYMLINK_DEPTH: usize = 40;

thread_local! {
    static PROVIDER_DOCUMENT_LOCKED_ROOTS: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
}

struct ProviderDocumentLockScope;

impl ProviderDocumentLockScope {
    fn enter(root: &Path) -> Self {
        let key = canonical_root_key(root);
        PROVIDER_DOCUMENT_LOCKED_ROOTS.with(|roots| roots.borrow_mut().push(key));
        Self
    }
}

impl Drop for ProviderDocumentLockScope {
    fn drop(&mut self) {
        PROVIDER_DOCUMENT_LOCKED_ROOTS.with(|roots| {
            roots.borrow_mut().pop();
        });
    }
}

fn provider_documents_locked(root: &Path) -> bool {
    let key = canonical_root_key(root);
    PROVIDER_DOCUMENT_LOCKED_ROOTS.with(|roots| roots.borrow().iter().any(|locked| locked == &key))
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ProviderTransactionPhase {
    Prepared,
    Committed,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProviderTransactionJournal {
    version: u32,
    phase: ProviderTransactionPhase,
    #[serde(with = "optional_provider_snapshot")]
    public_before: Option<Vec<u8>>,
    #[serde(with = "provider_snapshot")]
    public_after: Vec<u8>,
    #[serde(with = "optional_provider_snapshot")]
    private_before: Option<Vec<u8>>,
    #[serde(with = "provider_snapshot")]
    private_after: Vec<u8>,
}

mod provider_snapshot {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S>(snapshot: &[u8], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let snapshot = std::str::from_utf8(snapshot).map_err(serde::ser::Error::custom)?;
        snapshot.serialize(serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Vec<u8>, D::Error>
    where
        D: Deserializer<'de>,
    {
        String::deserialize(deserializer).map(String::into_bytes)
    }
}

mod optional_provider_snapshot {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S>(snapshot: &Option<Vec<u8>>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        snapshot
            .as_deref()
            .map(std::str::from_utf8)
            .transpose()
            .map_err(serde::ser::Error::custom)?
            .serialize(serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<Vec<u8>>, D::Error>
    where
        D: Deserializer<'de>,
    {
        Option::<String>::deserialize(deserializer).map(|snapshot| snapshot.map(String::into_bytes))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProviderTransactionRecovery {
    RemoveMarker,
    RestoreBefore,
}

impl ProviderTransactionJournal {
    fn new(
        public_before: Option<&[u8]>,
        public_after: &Value,
        private_before: Option<&[u8]>,
        private_after: &Value,
    ) -> Result<Self> {
        let journal = Self {
            version: PROVIDER_TRANSACTION_VERSION,
            phase: ProviderTransactionPhase::Prepared,
            public_before: public_before.map(<[u8]>::to_vec),
            public_after: serde_json::to_vec_pretty(public_after)
                .context("could not serialize public provider transaction snapshot")?,
            private_before: private_before.map(<[u8]>::to_vec),
            private_after: serde_json::to_vec_pretty(private_after)
                .context("could not serialize private provider transaction snapshot")?,
        };
        journal.validate()?;
        Ok(journal)
    }

    fn validate(&self) -> Result<()> {
        if self.version != PROVIDER_TRANSACTION_VERSION {
            bail!(
                "unsupported Codeness provider transaction journal version {}",
                self.version
            );
        }
        if !matches!(
            self.phase,
            ProviderTransactionPhase::Prepared | ProviderTransactionPhase::Committed
        ) {
            bail!("unsupported Codeness provider transaction journal phase");
        }
        if self
            .public_before
            .as_ref()
            .is_some_and(|snapshot| snapshot.len() as u64 > MAX_PROVIDER_TRANSACTION_BYTES)
            || self.public_after.len() as u64 > MAX_PROVIDER_TRANSACTION_BYTES
            || self
                .private_before
                .as_ref()
                .is_some_and(|snapshot| snapshot.len() as u64 > MAX_PROVIDER_CREDENTIAL_BYTES)
            || self.private_after.len() as u64 > MAX_PROVIDER_CREDENTIAL_BYTES
        {
            bail!("Codeness provider transaction snapshot exceeded its size limit");
        }
        for (name, snapshot) in [
            ("public_before", self.public_before.as_deref()),
            ("public_after", Some(self.public_after.as_slice())),
            ("private_before", self.private_before.as_deref()),
            ("private_after", Some(self.private_after.as_slice())),
        ] {
            if let Some(snapshot) = snapshot {
                let value: Value = serde_json::from_slice(snapshot)
                    .with_context(|| format!("invalid {name} provider transaction snapshot"))?;
                if !value.is_object() {
                    bail!("{name} provider transaction snapshot must be a JSON object");
                }
            }
        }
        if serde_json::to_vec(self)
            .context("could not serialize Codeness provider transaction journal")?
            .len() as u64
            > MAX_PROVIDER_TRANSACTION_BYTES
        {
            bail!("Codeness provider transaction journal exceeded its size limit");
        }
        Ok(())
    }

    fn recovery_action(
        &self,
        public_current: Option<&[u8]>,
        private_current: Option<&[u8]>,
    ) -> Result<ProviderTransactionRecovery> {
        self.validate()?;
        let public_before_match = public_current == self.public_before.as_deref();
        let private_before_match = private_current == self.private_before.as_deref();
        let public_after_match = public_current == Some(self.public_after.as_slice());
        let private_after_match = private_current == Some(self.private_after.as_slice());
        match self.phase {
            ProviderTransactionPhase::Prepared if public_before_match && private_before_match => {
                Ok(ProviderTransactionRecovery::RemoveMarker)
            }
            ProviderTransactionPhase::Prepared
                if (public_before_match || public_after_match)
                    && (private_before_match || private_after_match) =>
            {
                Ok(ProviderTransactionRecovery::RestoreBefore)
            }
            ProviderTransactionPhase::Committed if public_after_match && private_after_match => {
                Ok(ProviderTransactionRecovery::RemoveMarker)
            }
            _ => bail!(
                "Codeness provider transaction journal found unexpected document contents; refusing recovery"
            ),
        }
    }
}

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

pub(super) fn read_json(path: &Path) -> Value {
    read_public_document(path)
        .ok()
        .flatten()
        .and_then(|contents| serde_json::from_slice(&contents).ok())
        .unwrap_or(Value::Null)
}

pub(super) fn read_public_document(path: &Path) -> Result<Option<Vec<u8>>> {
    read_bounded_public_document(
        path,
        MAX_PUBLIC_CONFIG_BYTES,
        "public provider configuration",
    )
}

/// Read the protected provider sidecar bytes. A missing file is the legacy
/// absent document; corruption, oversize, and malformed/unsupported envelopes
/// are hard errors so a caller cannot overwrite an unreadable credential store
/// with an empty one.
#[cfg(not(test))]
type PrivateCredentialBytes = crate::auth::ZeroizingBytes;

#[cfg(test)]
struct PrivateCredentialBytes(Vec<u8>);

#[cfg(test)]
impl std::ops::Deref for PrivateCredentialBytes {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[cfg(test)]
impl Drop for PrivateCredentialBytes {
    fn drop(&mut self) {
        let cap = self.0.capacity();
        if cap > 0 {
            let ptr = self.0.as_mut_ptr();
            for offset in 0..cap {
                // SAFETY: `ptr..ptr.add(cap)` is uniquely owned live memory for `self.0`.
                unsafe {
                    std::ptr::write_volatile(ptr.add(offset), 0);
                }
            }
            std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
        }
        self.0.clear();
    }
}

#[cfg(not(test))]
fn read_private_credential_bytes(
    path: &Path,
    max_bytes: u64,
    what: &str,
    recovery: &str,
) -> Result<PrivateCredentialBytes> {
    crate::auth::read_private_credential_file_zeroizing(path, max_bytes, what, recovery)
}

// `tests/codeness-transaction/harness.rs` stubs `crate::auth::read_private_credential_file`
// (returning `Vec<u8>`) without exposing `read_private_credential_file_zeroizing`.
// Keep test builds compatible with that standalone harness while still volatile-zeroizing
// the returned buffer on drop.
#[cfg(test)]
fn read_private_credential_bytes(
    path: &Path,
    max_bytes: u64,
    what: &str,
    recovery: &str,
) -> Result<PrivateCredentialBytes> {
    Ok(PrivateCredentialBytes(
        crate::auth::read_private_credential_file(path, max_bytes, what, recovery)?,
    ))
}

fn read_secure_bytes(path: &Path) -> Result<Option<PrivateCredentialBytes>> {
    match fs::metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| {
                format!("could not read provider credentials {}", path.display())
            });
        }
    }
    Ok(Some(read_private_credential_bytes(
        path,
        MAX_PROVIDER_CREDENTIAL_BYTES,
        "provider credentials",
        "remove or restore the secure provider store before changing providers",
    )?))
}

fn read_secure_json(path: &Path) -> Result<Value> {
    let Some(bytes) = read_secure_bytes(path)? else {
        return Ok(Value::Null);
    };
    serde_json::from_slice(&bytes).with_context(|| {
        format!(
            "invalid provider credentials {}; remove or restore the secure provider \
             store before changing providers",
            path.display()
        )
    })
}

fn secure_document_with_original(path: &Path) -> Result<(Option<PrivateCredentialBytes>, Value)> {
    let Some(original) = read_secure_bytes(path)? else {
        return Ok((None, serde_json::json!({})));
    };
    let value: Value = serde_json::from_slice(&original).with_context(|| {
        format!(
            "invalid provider credentials {}; remove or restore the secure provider \
             store before changing providers",
            path.display()
        )
    })?;
    if !value.is_object() {
        bail!(
            "secure provider credentials must be a JSON object: {}",
            path.display()
        );
    }
    Ok((Some(original), value))
}

macro_rules! with_provider_documents_for_read {
    ($root:expr, $action:expr) => {
        with_provider_documents_locked($root, $action)
    };
}

pub(super) fn read_all(root: &Path) -> anyhow::Result<Providers> {
    if provider_documents_locked(root) {
        return read_all_unlocked(root);
    }
    with_provider_documents_for_read!(root, || read_all_unlocked(root))
}

fn read_all_unlocked(root: &Path) -> anyhow::Result<Providers> {
    Ok(merge(
        &read_json(&root.join(".claude.json")),
        &read_secure_json(&root.join(".credentials.json"))?,
    ))
}

/// Resolve the final file symlink chain up to `MAX_SYMLINK_DEPTH` hops, matching
/// `config_transaction::resolve_symlink_chain`. Dangling links resolve to their
/// (possibly not-yet-existing) final target; cycles or overly deep chains fail closed.
fn resolve_symlink_chain(path: &Path) -> Result<PathBuf> {
    let mut resolved = path.to_path_buf();
    let mut links_followed = 0;
    loop {
        let metadata = match fs::symlink_metadata(&resolved) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(resolved),
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("could not inspect config path {}", resolved.display())
                });
            }
        };
        if !metadata.file_type().is_symlink() {
            return Ok(resolved);
        }

        links_followed += 1;
        if links_followed > MAX_SYMLINK_DEPTH {
            bail!("too many symbolic links in config path {}", path.display());
        }
        let link = fs::read_link(&resolved)
            .with_context(|| format!("could not read config symlink {}", resolved.display()))?;
        if link.is_absolute() {
            resolved = link;
        } else {
            let parent = resolved
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            resolved = parent.join(link);
        }
    }
}

/// Normalize a provider config root for re-entrancy tracking in
/// `PROVIDER_DOCUMENT_LOCKED_ROOTS` so symlinked or relative aliases of the same
/// root directory map to the same canonical key.
fn canonical_root_key(root: &Path) -> PathBuf {
    if let Ok(canonical) = fs::canonicalize(root) {
        return canonical;
    }
    let resolved = resolve_symlink_chain(root).unwrap_or_else(|_| root.to_path_buf());
    if let Ok(canonical) = fs::canonicalize(&resolved) {
        return canonical;
    }
    let mut suffix = Vec::new();
    let mut current = resolved.as_path();
    while let Some(name) = current.file_name() {
        suffix.push(name.to_os_string());
        let parent = current
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        if let Ok(mut canonical) = fs::canonicalize(parent) {
            for component in suffix.into_iter().rev() {
                canonical.push(component);
            }
            return canonical;
        }
        if parent == Path::new(".") || parent == current {
            break;
        }
        current = parent;
    }
    resolved
}

// Match `config_transaction`'s bounded multi-hop leaf-symlink + canonical-parent
// rule, including dangling links. This is a lock key, not general file identity.
fn provider_lock_key(path: &Path) -> Result<PathBuf> {
    let resolved = resolve_symlink_chain(path)?;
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
    let journal = provider_transaction_path(root);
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
    reject_linked_provider_leaf(&journal)?;
    Ok((private_key, public_key))
}

fn provider_transaction_path(root: &Path) -> PathBuf {
    root.join(PROVIDER_TRANSACTION_FILE)
}

fn read_provider_transaction(path: &Path) -> Result<Option<ProviderTransactionJournal>> {
    let bytes = match fs::metadata(path) {
        Ok(metadata) => {
            if metadata.len() > MAX_PROVIDER_TRANSACTION_BYTES {
                bail!("Codeness provider transaction journal exceeded its size limit");
            }
            read_private_credential_bytes(
                path,
                MAX_PROVIDER_TRANSACTION_BYTES,
                "Codeness provider transaction journal",
                "restore or remove the provider transaction journal before changing providers",
            )?
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).context("could not inspect Codeness provider transaction journal");
        }
    };
    let journal: ProviderTransactionJournal =
        serde_json::from_slice(&bytes).context("invalid Codeness provider transaction journal")?;
    journal.validate()?;
    Ok(Some(journal))
}

fn write_provider_transaction(path: &Path, journal: &ProviderTransactionJournal) -> Result<()> {
    journal.validate()?;
    let bytes = serde_json::to_vec(journal)?;
    if bytes.len() as u64 > MAX_PROVIDER_TRANSACTION_BYTES {
        bail!("Codeness provider transaction journal exceeded its size limit");
    }
    if let Some(warning) = crate::auth::write_bounded_private_credential_file(
        path,
        &bytes,
        MAX_PROVIDER_TRANSACTION_BYTES,
    )? {
        eprintln!("{warning}");
    }
    Ok(())
}

fn remove_provider_transaction(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| {
            format!(
                "could not remove Codeness provider transaction journal {}",
                path.display()
            )
        }),
    }
}

pub(super) fn current_public_snapshot(path: &Path) -> Result<Option<Vec<u8>>> {
    read_bounded_public_document(
        path,
        MAX_PROVIDER_TRANSACTION_BYTES,
        "provider transaction snapshot",
    )
}

fn read_bounded_public_document(
    path: &Path,
    max_bytes: u64,
    kind: &str,
) -> Result<Option<Vec<u8>>> {
    crate::config_transaction::read_bounded_document(path, max_bytes, &format!("Codeness {kind}"))
}

fn restore_public_snapshot(path: &Path, snapshot: Option<&[u8]>) -> Result<()> {
    rollback_public_document_with(
        snapshot,
        |contents| write_bytes_atomic(path, contents, false),
        || match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        },
    )
}

fn restore_private_snapshot(path: &Path, snapshot: Option<&[u8]>) -> Result<()> {
    match snapshot {
        Some(contents) => write_bytes_atomic(path, contents, true),
        None => match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        },
    }
}

fn begin_provider_transaction(
    root: &Path,
    public_before: Option<&[u8]>,
    public_after: &Value,
    private_before: Option<&[u8]>,
    private_after: &Value,
) -> Result<ProviderTransactionJournal> {
    let journal = ProviderTransactionJournal::new(
        public_before,
        public_after,
        private_before,
        private_after,
    )?;
    let path = provider_transaction_path(root);
    reject_linked_provider_leaf(&path)?;
    match fs::symlink_metadata(&path) {
        Ok(_) => bail!("an unrecovered Codeness provider transaction journal already exists"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).context("could not inspect Codeness provider transaction journal");
        }
    }
    write_provider_transaction(&path, &journal)?;
    Ok(journal)
}

#[cfg(test)]
pub(super) fn write_prepared_provider_transaction_for_test(
    root: &Path,
    public_before: Option<&[u8]>,
    public_after: &Value,
    private_before: Option<&[u8]>,
    private_after: &Value,
) -> Result<()> {
    let _ = begin_provider_transaction(
        root,
        public_before,
        public_after,
        private_before,
        private_after,
    )?;
    Ok(())
}

fn finish_provider_transaction(root: &Path, mut journal: ProviderTransactionJournal) -> Result<()> {
    let path = provider_transaction_path(root);
    journal.phase = ProviderTransactionPhase::Committed;
    write_provider_transaction(&path, &journal)?;
    remove_provider_transaction(&path)
}

fn abort_provider_transaction(root: &Path, primary: anyhow::Error) -> anyhow::Error {
    match recover_provider_transaction_unlocked(root) {
        Ok(()) => primary,
        Err(recovery) => primary.context(format!(
            "provider transaction recovery failed; journal retained for retry: {recovery:#}"
        )),
    }
}

fn recover_provider_transaction_unlocked(root: &Path) -> Result<()> {
    let journal_path = provider_transaction_path(root);
    reject_linked_provider_leaf(&journal_path)?;
    let Some(journal) = read_provider_transaction(&journal_path)? else {
        return Ok(());
    };
    let public_path = root.join(".claude.json");
    let private_path = root.join(".credentials.json");
    let public_current = current_public_snapshot(&public_path)?;
    let private_current = read_secure_bytes(&private_path)?;
    match journal.recovery_action(public_current.as_deref(), private_current.as_deref())? {
        ProviderTransactionRecovery::RemoveMarker => remove_provider_transaction(&journal_path),
        ProviderTransactionRecovery::RestoreBefore => {
            restore_private_snapshot(&private_path, journal.private_before.as_deref())?;
            restore_public_snapshot(&public_path, journal.public_before.as_deref())?;
            remove_provider_transaction(&journal_path)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProviderWriteStage {
    Public,
    Private,
}

struct ProviderTransactionMessages {
    private_write_restored: &'static str,
    private_write_rollback_failed_prefix: &'static str,
    finish_context: Option<&'static str>,
}

fn commit_provider_transaction_with<J>(
    begin: impl FnOnce() -> Result<J>,
    mut write_stage: impl FnMut(ProviderWriteStage) -> Result<()>,
    rollback_public: impl FnOnce() -> Result<()>,
    finish: impl FnOnce(J) -> Result<()>,
    mut abort: impl FnMut(anyhow::Error) -> anyhow::Error,
    messages: ProviderTransactionMessages,
) -> Result<()> {
    let journal = begin()?;
    if let Err(error) = write_stage(ProviderWriteStage::Public) {
        return Err(abort(error));
    }
    if let Err(error) = write_stage(ProviderWriteStage::Private) {
        return match rollback_public() {
            Ok(()) => Err(abort(error.context(messages.private_write_restored))),
            Err(rollback) => Err(error).context(format!(
                "{}: {rollback}",
                messages.private_write_rollback_failed_prefix
            )),
        };
    }
    if let Err(error) = finish(journal) {
        let error = match messages.finish_context {
            Some(context) => error.context(context),
            None => error,
        };
        return Err(abort(error));
    }
    Ok(())
}

fn provider_root_for_public_file(file: &Path) -> Result<Option<PathBuf>> {
    let resolved = resolve_symlink_chain(file)?;
    if resolved.file_name() != Some(std::ffi::OsStr::new(".claude.json")) {
        return Ok(None);
    }
    let parent = resolved
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    match fs::canonicalize(parent) {
        Ok(canonical) => Ok(Some(canonical)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error)
            .with_context(|| format!("could not resolve config directory {}", parent.display())),
    }
}

fn has_pending_provider_transaction(root: &Path) -> Result<bool> {
    let journal_path = provider_transaction_path(root);
    match fs::symlink_metadata(&journal_path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).context("could not inspect Codeness provider transaction journal"),
    }
}

/// Recover any pending Codeness two-document provider transaction before a
/// non-provider `.claude.json` writer acquires `.claude.json.lock`.
///
/// Lock-ordering invariant:
/// Provider transactions ALWAYS acquire sibling locks in strict private
/// (`.credentials.json.lock`) -> public (`.claude.json.lock`) order. Non-provider
/// global-config writers MUST call this helper BEFORE acquiring `.claude.json.lock`
/// (never while holding `.claude.json.lock`), so recovery acquires both locks in
/// the same private-then-public order and cannot AB-BA deadlock with a concurrent
/// provider update.
pub(crate) fn recover_pending_provider_transaction_if_present(file: &Path) -> Result<()> {
    let Some(root) = provider_root_for_public_file(file)? else {
        return Ok(());
    };
    if !has_pending_provider_transaction(&root)? {
        return Ok(());
    }
    if provider_documents_locked(&root) {
        return recover_provider_transaction_unlocked(&root);
    }
    with_provider_documents_locked(&root, || Ok(()))
}

/// Lock-free post-lock check for non-provider `.claude.json` writers that
/// already hold `.claude.json.lock`.
///
/// Because `.claude.json.lock` is already held, this MUST NOT acquire
/// `.credentials.json.lock` (doing so would invert the private-then-public lock
/// order and risk AB-BA deadlock). If a provider transaction journal appeared in
/// the narrow window between `recover_pending_provider_transaction_if_present`
/// and acquiring `.claude.json.lock`, fail closed before mutating `.claude.json`
/// so a retry recovers it cleanly without wedging recovery.
pub(crate) fn ensure_no_pending_provider_transaction_under_public_lock(file: &Path) -> Result<()> {
    let Some(root) = provider_root_for_public_file(file)? else {
        return Ok(());
    };
    if has_pending_provider_transaction(&root)? {
        bail!(
            "pending Codeness provider transaction journal appeared while acquiring the global config lock for {}; retry after recovery",
            file.display()
        );
    }
    Ok(())
}

fn with_provider_documents_locked<T>(root: &Path, action: impl FnOnce() -> Result<T>) -> Result<T> {
    // The existing lock helper also creates its parent before resolving it.
    fs::create_dir_all(root)?;
    let keys = checked_provider_lock_keys(root)?;
    // Hold both sibling locks in private-then-public order through journal
    // recovery and the document action. Recheck their resolved paths after each
    // acquisition so an alias change fails before a write can proceed.
    crate::config::with_document_lock(&root.join(".credentials.json"), || {
        if checked_provider_lock_keys(root)? != keys {
            bail!("Codeness provider lock paths changed during acquisition");
        }
        crate::config::with_document_lock(&root.join(".claude.json"), || {
            if checked_provider_lock_keys(root)? != keys {
                bail!("Codeness provider lock paths changed during acquisition");
            }
            let _scope = ProviderDocumentLockScope::enter(root);
            recover_provider_transaction_unlocked(root)?;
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
    match read_secure_json_with_recovery(root) {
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
    let credentials = read_secure_json_with_recovery(root)?;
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
    let contents = serde_json::to_vec_pretty(value)?;
    if !secure {
        ensure_public_document_size(path, contents.len())?;
    }
    write_bytes_atomic(path, &contents, secure)
}

fn ensure_public_document_size(path: &Path, size: usize) -> Result<()> {
    if size as u64 > MAX_PUBLIC_CONFIG_BYTES {
        bail!(
            "configuration {} exceeds the {}-byte size limit",
            path.display(),
            MAX_PUBLIC_CONFIG_BYTES
        );
    }
    Ok(())
}

#[cfg(test)]
mod public_document_write_bound_tests {
    use super::*;

    #[test]
    fn public_document_writer_size_guard_accepts_exact_cap_and_rejects_one_byte_over() {
        let path = Path::new("synthetic-config.json");
        assert!(ensure_public_document_size(path, MAX_PUBLIC_CONFIG_BYTES as usize).is_ok());
        let error = ensure_public_document_size(path, MAX_PUBLIC_CONFIG_BYTES as usize + 1)
            .expect_err("one byte over the public cap must be rejected");
        assert!(error.to_string().contains("size limit"));
    }
}

fn write_bytes_atomic(path: &Path, contents: &[u8], secure: bool) -> Result<()> {
    if secure {
        // Never replace an unreadable credential sidecar with a fresh one.
        read_secure_json(path)?;
        if let Some(warning) = crate::auth::write_bounded_private_credential_file(
            path,
            contents,
            MAX_PROVIDER_CREDENTIAL_BYTES,
        )? {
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

fn selection_document(path: &Path) -> Result<(Option<Vec<u8>>, Value)> {
    let original = read_public_document(path)?;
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

fn read_secure_json_with_recovery(root: &Path) -> Result<Value> {
    if provider_documents_locked(root) {
        return read_secure_json(&root.join(".credentials.json"));
    }
    with_provider_documents_for_read!(root, || {
        read_secure_json(&root.join(".credentials.json"))
    })
}

pub(super) fn select_provider(root: &Path, id: &str) -> Result<()> {
    select_provider_with_writer(root, id, write_json_atomic)
}

pub(super) fn select_provider_with_writer(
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
    let (private_original, mut secure) = secure_document_with_original(&secure_path)?;
    apply_provider_selection(&mut global, &mut secure, id)?;
    commit_provider_transaction_with(
        || {
            begin_provider_transaction(
                root,
                global_original.as_deref(),
                &global,
                private_original.as_deref(),
                &secure,
            )
        },
        |stage| match stage {
            ProviderWriteStage::Public => write(&global_path, &global, false),
            ProviderWriteStage::Private => write(&secure_path, &secure, true),
        },
        || rollback_public_document_unlocked(&global_path, global_original.as_deref()),
        |journal| finish_provider_transaction(root, journal),
        |error| abort_provider_transaction(root, error),
        ProviderTransactionMessages {
            private_write_restored: "could not save secure provider selection; global selection restored",
            private_write_rollback_failed_prefix: "could not save secure provider selection; global rollback also failed; journal retained",
            finish_context: Some("could not finalize provider selection"),
        },
    )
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
    let (private_original, mut secure) = secure_document_with_original(&secure_path)?;
    apply_provider_api_key(&mut global, &mut secure, id, api_key)?;
    commit_provider_transaction_with(
        || {
            begin_provider_transaction(
                root,
                global_original.as_deref(),
                &global,
                private_original.as_deref(),
                &secure,
            )
        },
        |stage| match stage {
            ProviderWriteStage::Public => write_json_atomic(&global_path, &global, false),
            ProviderWriteStage::Private => write_json_atomic(&secure_path, &secure, true),
        },
        || rollback_public_document_unlocked(&global_path, global_original.as_deref()),
        |journal| finish_provider_transaction(root, journal),
        |error| abort_provider_transaction(root, error),
        ProviderTransactionMessages {
            private_write_restored: "could not save secure provider key; global metadata restored",
            private_write_rollback_failed_prefix: "could not save secure provider key; global rollback failed; journal retained",
            finish_context: None,
        },
    )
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
    let (private_original, mut secure) = secure_document_with_original(&secure_path)?;
    apply_provider_list(&mut global, &mut secure, providers)?;
    commit_provider_transaction_with(
        || {
            begin_provider_transaction(
                root,
                global_original.as_deref(),
                &global,
                private_original.as_deref(),
                &secure,
            )
        },
        |stage| match stage {
            ProviderWriteStage::Public => write_json_atomic(&global_path, &global, false),
            ProviderWriteStage::Private => write_json_atomic(&secure_path, &secure, true),
        },
        || rollback_public_document_unlocked(&global_path, global_original.as_deref()),
        |journal| finish_provider_transaction(root, journal),
        |error| abort_provider_transaction(root, error),
        ProviderTransactionMessages {
            private_write_restored: "could not save secure provider list; global list restored",
            private_write_rollback_failed_prefix: "could not save secure provider list; global rollback failed; journal retained",
            finish_context: None,
        },
    )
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
