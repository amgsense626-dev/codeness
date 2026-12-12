//! Custom-API provider storage - the pure decision core of
//! `src/utils/customApiStorage.ts` (355 physical lines).
//!
//! Legacy stores user-added model providers in TWO places - the Codeness global
//! config (`.claude.json`, `customApiProviders`/`currentCustomApiProviderId`,
//! public metadata only, `apiKey` stripped at `customApiStorage.ts:294-324`)
//! and the secure store (on this host `plainTextStorage.ts`, i.e.
//! `{legacy_home}/.credentials.json` under `customApiEndpoint`) - and
//! `readCustomApiProvidersStorage` (`:214-249`) merges them on every read.
//! This module ports that merge plus the single-endpoint reader
//! (`readCustomApiStorage`, `:38-81`) and the entry factory
//! (`createCustomApiProviderEntry`, `:277-292`) with NO fs, NO env, NO clock:
//! every external fact (the two stored JSON documents, the preferred id) is a
//! parameter.
//!
//! ## What is NOT ported (and why that is honest)
//!
//! `persistCustomApiProviders`'s FILE side. The decision it encodes - public
//! metadata with `apiKey` omitted to `.claude.json`, full values to the secure
//! store, and the approved/rejected fingerprint fold - IS ported as
//! [`persist_custom_api_providers`](crate::custom_api_storage::persist_custom_api_providers), a pure function returning both documents.
//! What is absent is the write itself: `saveGlobalConfig` (`config.ts`) and
//! `plainTextStorage.update` (`plainTextStorage.ts:42-66`) are file I/O, which
//! this module stays out of. Wiring the returned pair into those two writers is
//! the audit's step 4 ("wire actual CLI/TUI model/provider paths"), not step 1.
//! `readCurrentCustomApiProvider` / `getCurrentCustomApiProviderIndex` are
//! two-liners over the merge output and live with their consumers, not here.
//!
//! ## Evidence
//!
//! Every behaviour pin is
//! `.tmp-vim-probe/custom-api-storage-providers-oracle.test.ts` - the REAL
//! legacy module run under bun with ONLY `crypto.randomUUID`, `config.js` and
//! `secureStorage/index.js` mocked - captured verbatim to
//! `tests/golden/custom_api_storage_oracle.jsonl` (64 rows).
//! `golden_corpus_replays_every_captured_case` replays every row through the
//! public functions below. The two WRITE-side and duplicate-id corpora were
//! captured the same way and ship with their probe scripts
//! (`tests/golden/custom_api_storage_persist_oracle.jsonl` +
//! `..._persist_oracle_probe.ts`, `..._merge_oracle.jsonl` +
//! `..._merge_oracle_probe.ts`) so they can be re-measured, not just trusted.
//! Legacy quirks that look like bugs but are the spec:
//!
//! * `readCustomApiStorage`'s providers path reads the *normalized* list
//!   (`readProvidersObject`), so ids are trimmed and a missing id got a UUID
//!   before the `id === currentProviderId` compare (`:44-45`).
//! * `savedModels` is string-FILTERED without trim in `readCustomApiStorage`
//!   (`:77-79`, so `' x '` survives whole) but trim+drop-blank in
//!   `normalizeSavedModels` (`:100-103`), and dedupe happens only in
//!   `finalizeProviders` (`:136-137`) - so `createCustomApiProviderEntry`
//!   output can contain duplicates.
//! * `currentProviderId` selection is JS-truthiness (`id && some(...)`): an
//!   empty-string preference falls back to the FIRST provider, it is not a live
//!   match attempt (`:140-144`).
//! * a secure store that says `apiKey: ""` WINS over a config `apiKey`
//!   (`??` is nullish-only, not falsy-only, `:184-190`).
//! * the legacy single-endpoint conversion (`convertLegacyConfigToProviderEntry`,
//!   `:153-166`) passes fields through with NO typeof filter, and its emptiness
//!   test is `Object.values(entry).some(...)` - `{apiKey: ""}` alone is EMPTY
//!   (falsy) there while `{apiKey: 123}` is not (truthy; the number then
//!   survives into the output).
//! * `mergeProviderSources` builds `new Map(...)` over the secure list (`:189`),
//!   so a duplicate secure id that MATCHES a config entry resolves to the LAST
//!   row, while a duplicate secure id with NO config entry keeps the FIRST
//!   (the append loop at `:204-208` only checks what is already merged). Both
//!   measured; see `merge_golden_corpus_replays_duplicate_and_precedence_edges`.
//!
//! ## Recorded divergences (never silently)
//!
//! 1. JS-truthy garbage on the config path makes legacy THROW (`name: 123` ->
//!    `provider.name?.trim` TypeError; `customApiProviders: "nope"` ->
//!    `.map` TypeError, `:219`); the port treats both as absent/default rather
//!    than crashing a config read. No capture (probe would throw, not print);
//!    stated, not certified.
//! 2. `customApiEndpoint: "x"` (a primitive) passes legacy's `!entry` and
//!    `Object.values("x")` yields `["x"]` - legacy converts a truthy char to a
//!    provider with no fields; the port returns null. Same throw-class.
//! 3. `randomUUID` is RFC-4122 v4 from `getrandom` here; the golden's
//!    `uuid-N` placeholders are normalized to `X` before comparison.

use serde_json::{Map, Value};

/// Legacy `CUSTOM_API_STORAGE_KEY` (`:32`).
const CUSTOM_API_STORAGE_KEY: &str = "customApiEndpoint";
/// Legacy `DEFAULT_PROVIDER_NAME_PREFIX` (`:33`).
const DEFAULT_PROVIDER_NAME_PREFIX: &str = "Provider";

fn js_is_object(value: &Value) -> bool {
    // The guards at :61, :105, :154, :167 read `x && typeof x === 'object'`,
    // and `typeof [] === 'object'` in JS. An array is therefore a JS object.
    value.is_object() || value.is_array()
}

fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|v| v != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// Legacy `normalizeSavedModels` (`:100-103`): string-filter, trim, drop
/// blanks. No dedupe - that is `finalizeProviders`' job.
fn normalize_saved_models(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|model| !model.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Legacy `new Set(...)` over the trim/`filter(Boolean)` map at `:137` -
/// insertion-order dedupe.
fn dedupe_keep_order(models: Vec<String>) -> Vec<String> {
    let mut seen: Vec<String> = Vec::with_capacity(models.len());
    let mut result: Vec<String> = Vec::with_capacity(models.len());
    for model in models {
        if seen.iter().any(|existing| existing == &model) {
            continue;
        }
        seen.push(model.clone());
        result.push(model);
    }
    result
}

fn default_provider_name(index: usize) -> String {
    format!("{DEFAULT_PROVIDER_NAME_PREFIX} {}", index + 1)
}

/// Legacy `isCustomApiProvider` (`:92-94`).
fn is_custom_api_provider(value: Option<&str>) -> bool {
    matches!(value, Some("openai") | Some("anthropic") | Some("gemini"))
}

/// Legacy `isOpenAICompatMode` (`:96-98`).
fn is_openai_compat_mode(value: Option<&str>) -> bool {
    matches!(value, Some("chat_completions") | Some("responses"))
}

/// RFC-4122 v4 shape for the three id-generation sites (`:120`, `:158`, `:279`).
fn new_uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_err() {
        // Degrade to a time-based value rather than fail a config read.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        bytes.copy_from_slice(&nanos.to_le_bytes()[..16]);
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = |range: &[u8]| -> String { range.iter().map(|byte| format!("{byte:02x}")).collect() };
    format!(
        "{}-{}-{}-{}-{}",
        hex(&bytes[0..4]),
        hex(&bytes[4..6]),
        hex(&bytes[6..8]),
        hex(&bytes[8..10]),
        hex(&bytes[10..16])
    )
}

/// One entry of the providers list. `None` fields drop out of serialization
/// exactly as `undefined`/`null` do in legacy's `JSON.stringify`; `extras`
/// carries unknown keys the config spread (`{...provider, ...}` at `:220`)
/// preserves.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderEntry {
    pub id: Option<Value>,
    pub name: Option<String>,
    pub provider: Option<Value>,
    pub openai_compat_mode: Option<Value>,
    pub base_url: Option<Value>,
    pub api_key: Option<Value>,
    pub model: Option<Value>,
    pub saved_models: Vec<String>,
    pub extras: Map<String, Value>,
}

fn present(value: Option<&Value>) -> Option<Value> {
    value.filter(|v| !v.is_null()).cloned()
}

impl ProviderEntry {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn new() -> Self {
        ProviderEntry {
            id: None,
            name: None,
            provider: None,
            openai_compat_mode: None,
            base_url: None,
            api_key: None,
            model: None,
            saved_models: Vec::new(),
            extras: Map::new(),
        }
    }

    fn id_str(&self) -> Option<&str> {
        self.id.as_ref().and_then(Value::as_str)
    }

    fn to_value(&self) -> Value {
        let mut object = self.extras.clone();
        for (key, value) in [
            ("id", &self.id),
            ("provider", &self.provider),
            ("openaiCompatMode", &self.openai_compat_mode),
            ("baseURL", &self.base_url),
            ("apiKey", &self.api_key),
            ("model", &self.model),
        ] {
            if let Some(value) = value {
                object.insert(key.to_owned(), value.clone());
            }
        }
        if let Some(name) = &self.name {
            object.insert("name".to_owned(), Value::String(name.clone()));
        }
        object.insert(
            "savedModels".to_owned(),
            Value::Array(
                self.saved_models
                    .iter()
                    .map(|m| Value::String(m.clone()))
                    .collect(),
            ),
        );
        Value::Object(object)
    }
}

/// Legacy `CustomApiProvidersStorageData`.
#[derive(Debug, Clone, PartialEq)]
pub struct ProvidersStorageData {
    pub current_provider_id: Option<Value>,
    pub providers: Vec<ProviderEntry>,
}

impl ProvidersStorageData {
    fn empty() -> Self {
        ProvidersStorageData {
            current_provider_id: None,
            providers: Vec::new(),
        }
    }
    fn to_value(&self) -> Value {
        let mut object = Map::new();
        if let Some(id) = &self.current_provider_id {
            object.insert("currentProviderId".to_owned(), id.clone());
        }
        object.insert(
            "providers".to_owned(),
            Value::Array(self.providers.iter().map(ProviderEntry::to_value).collect()),
        );
        Value::Object(object)
    }
}

/// Legacy `normalizeProviderEntry` (`:105-126`), the list reader. Returns
/// `None` where legacy returns `null` (value not a JS object).
fn normalize_provider_entry(value: &Value, fallback_index: usize) -> Option<ProviderEntry> {
    if !js_is_object(value) {
        return None;
    }
    let provider_str = value.get("provider").and_then(Value::as_str);
    // `:110-113`: stored mode must be a legal string, else the openai default,
    // else absent.
    let stored_mode = value
        .get("openaiCompatMode")
        .and_then(Value::as_str)
        .filter(|mode| is_openai_compat_mode(Some(mode)));
    let openai_compat_mode = stored_mode
        .or_else(|| {
            if provider_str == Some("openai") {
                Some("chat_completions")
            } else {
                None
            }
        })
        .map(str::to_owned)
        .map(Value::String);
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(|id| Value::String(id.to_owned()))
        .unwrap_or_else(|| {
            Value::String(format!("provider-{}-{}", fallback_index + 1, new_uuid_v4()))
        });
    Some(ProviderEntry {
        id: Some(id),
        name: value
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned),
        provider: if is_custom_api_provider(provider_str) {
            Some(Value::String(provider_str.unwrap().to_owned()))
        } else {
            None
        },
        openai_compat_mode,
        base_url: value
            .get("baseURL")
            .and_then(Value::as_str)
            .map(|v| Value::String(v.to_owned())),
        api_key: value
            .get("apiKey")
            .and_then(Value::as_str)
            .map(|v| Value::String(v.to_owned())),
        model: value
            .get("model")
            .and_then(Value::as_str)
            .map(|v| Value::String(v.to_owned())),
        saved_models: normalize_saved_models(value.get("savedModels")),
        extras: Map::new(),
    })
}

/// Legacy `finalizeProviders` (`:129-145`): fill blank names by index, dedupe
/// savedModels, resolve `currentProviderId` with JS truthiness.
fn finalize_providers(
    providers: Vec<ProviderEntry>,
    preferred: Option<&str>,
) -> ProvidersStorageData {
    let providers: Vec<ProviderEntry> = providers
        .into_iter()
        .enumerate()
        .map(|(index, mut entry)| {
            entry.name = Some(
                entry
                    .name
                    .as_deref()
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| default_provider_name(index)),
            );
            entry.saved_models = dedupe_keep_order(
                entry
                    .saved_models
                    .iter()
                    .map(|m| m.trim())
                    .filter(|m| !m.is_empty())
                    .map(str::to_owned)
                    .collect(),
            );
            entry
        })
        .collect();
    // `:140-144`: `preferred && some(id===preferred) ? preferred : providers[0]?.id`.
    let current_provider_id = match preferred {
        Some(preferred)
            if !preferred.is_empty()
                && providers
                    .iter()
                    .any(|entry| entry.id_str() == Some(preferred)) =>
        {
            Some(Value::String(preferred.to_owned()))
        }
        _ => providers.first().and_then(|entry| entry.id.clone()),
    };
    ProvidersStorageData {
        current_provider_id,
        providers,
    }
}

/// Legacy `readProvidersObject` (`:167-182`): `None` when the stored value is
/// not an object or lacks a `providers` key; otherwise the normalized list
/// (non-objects dropped) finalized with the stored current id.
fn read_providers_object(value: Option<&Value>) -> Option<ProvidersStorageData> {
    let value = value?;
    if !js_is_object(value) {
        return None;
    }
    let raw = value.as_object()?;
    if !raw.contains_key("providers") {
        return None;
    }
    let providers = value
        .get("providers")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .enumerate()
                .filter_map(|(index, item)| normalize_provider_entry(item, index))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let preferred = value.get("currentProviderId").and_then(Value::as_str);
    Some(finalize_providers(providers, preferred))
}

/// Legacy `===` between two possibly-absent ids: an absent or null id never
/// matches (`x === null` fails against every generated/normalized string id).
fn ids_match(a: &Option<Value>, b: &Option<Value>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a != &Value::Null && a == b,
        _ => false,
    }
}

/// Legacy `mergeProviderSources` (`:184-212`). Field precedence is `??`, so a
/// secure `""` beats a config value and a secure `null` falls through; secure
/// `savedModels` (possibly `[]`) replaces the config list; `name` keeps the
/// config side even when it is a generated fallback.
fn merge_provider_sources(
    config_providers: Vec<ProviderEntry>,
    secure_providers: Vec<ProviderEntry>,
    preferred: Option<&str>,
) -> ProvidersStorageData {
    let mut merged: Vec<ProviderEntry> = Vec::with_capacity(config_providers.len());
    for (index, provider) in config_providers.into_iter().enumerate() {
        // Legacy builds `new Map(secureProviders.map(p => [p.id, p]))`
        // (`:189`), and a Map holding a duplicate key keeps the LAST value.
        // `.find` would keep the first, so a secure store with two rows sharing
        // an id would resolve differently from legacy - and differently from
        // `codeness_config::merge`, which already documents the last-wins rule.
        let secure = secure_providers
            .iter()
            .rev()
            .find(|entry| ids_match(&entry.id, &provider.id));
        let ProviderEntry {
            id,
            name,
            provider: provider_ty,
            openai_compat_mode,
            base_url,
            api_key,
            model,
            saved_models,
            extras,
        } = provider;
        merged.push(ProviderEntry {
            id,
            name: name
                .or_else(|| secure.and_then(|e| e.name.clone()))
                .or_else(|| Some(default_provider_name(index))),
            provider: secure
                .and_then(|e| e.provider.clone())
                .filter(|v| !v.is_null())
                .or(provider_ty),
            openai_compat_mode: secure
                .and_then(|e| e.openai_compat_mode.clone())
                .filter(|v| !v.is_null())
                .or(openai_compat_mode),
            base_url: secure
                .and_then(|e| e.base_url.clone())
                .filter(|v| !v.is_null())
                .or(base_url),
            api_key: secure
                .and_then(|e| e.api_key.clone())
                .filter(|v| !v.is_null())
                .or(api_key),
            model: secure
                .and_then(|e| e.model.clone())
                .filter(|v| !v.is_null())
                .or(model),
            saved_models: match secure {
                Some(entry) => entry.saved_models.clone(),
                None => saved_models,
            },
            extras,
        });
    }
    for entry in secure_providers {
        if !merged.iter().any(|m| ids_match(&m.id, &entry.id)) {
            merged.push(entry);
        }
    }
    finalize_providers(merged, preferred)
}

/// Legacy `convertLegacyConfigToProviderEntry` (`:153-166`). Fields pass
/// through WITHOUT typeof filters; the emptiness gate is JS truthiness of
/// `Object.values`.
fn convert_legacy_entry(entry: &Value, fallback_name: &str) -> Option<ProviderEntry> {
    if !js_is_object(entry) {
        return None;
    }
    let values: Vec<&Value> = match entry {
        Value::Object(map) => map.values().collect(),
        Value::Array(items) => items.iter().collect(),
        _ => Vec::new(),
    };
    // `:156`: `Array.isArray(value) ? value.length > 0 : !!value` - an
    // EMPTY array is FALSE in the gate even though plain `!![]` is true.
    if !values.iter().any(|v| match v {
        Value::Array(items) => !items.is_empty(),
        other => js_truthy(other),
    }) {
        return None;
    }
    Some(ProviderEntry {
        id: Some(Value::String(format!("provider-1-{}", new_uuid_v4()))),
        name: Some(fallback_name.to_owned()),
        provider: present(entry.get("provider")),
        openai_compat_mode: present(entry.get("openaiCompatMode")),
        base_url: present(entry.get("baseURL")),
        api_key: present(entry.get("apiKey")),
        model: present(entry.get("model")),
        saved_models: normalize_saved_models(entry.get("savedModels")),
        extras: Map::new(),
    })
}

/// `readCustomApiStorage`'s providers branch (`:43-52`): the six named fields
/// plus always-present savedModels (defaults `[]`).
fn entry_to_read_shape(entry: &ProviderEntry) -> Value {
    let mut object = Map::new();
    for (key, value) in [
        ("provider", &entry.provider),
        ("openaiCompatMode", &entry.openai_compat_mode),
        ("baseURL", &entry.base_url),
        ("apiKey", &entry.api_key),
        ("model", &entry.model),
    ] {
        if let Some(value) = value {
            object.insert(key.to_owned(), value.clone());
        }
    }
    object.insert(
        "savedModels".to_owned(),
        Value::Array(
            entry
                .saved_models
                .iter()
                .map(|m| Value::String(m.clone()))
                .collect(),
        ),
    );
    Value::Object(object)
}

/// Legacy `readCustomApiStorage` (`:38-81`): a providers-shaped secure value
/// picks by current-id-else-first from the NORMALIZED list; otherwise the old
/// single-endpoint shape is typeof-filtered. Returns the JSON object legacy's
/// literal stringifies to (`savedModels` present except in the `{}` early-outs).
pub fn read_custom_api_storage(storage_data: &Value) -> Value {
    let raw = storage_data.get(CUSTOM_API_STORAGE_KEY);
    if let Some(providers_object) = read_providers_object(raw) {
        let picked = providers_object
            .current_provider_id
            .as_ref()
            .and_then(Value::as_str)
            .and_then(|current| {
                providers_object
                    .providers
                    .iter()
                    .find(|entry| entry.id_str() == Some(current))
            })
            .or_else(|| providers_object.providers.first());
        let Some(picked) = picked else {
            return Value::Object(Map::new());
        };
        return entry_to_read_shape(picked);
    }
    let Some(raw) = raw.filter(|v| js_is_object(v)) else {
        return Value::Object(Map::new());
    };
    let provider = raw
        .get("provider")
        .and_then(Value::as_str)
        .filter(|p| is_custom_api_provider(Some(p)))
        .map(str::to_owned);
    let openai_compat_mode = raw
        .get("openaiCompatMode")
        .and_then(Value::as_str)
        .filter(|m| is_openai_compat_mode(Some(m)))
        .or_else(|| {
            if provider.as_deref() == Some("openai") {
                Some("chat_completions")
            } else {
                None
            }
        })
        .map(str::to_owned);
    // `:70-75`: undefined fields drop out of the returned object.
    let mut object = Map::new();
    for (key, value) in [
        ("provider", &provider),
        ("openaiCompatMode", &openai_compat_mode),
        (
            "baseURL",
            &raw.get("baseURL")
                .and_then(Value::as_str)
                .map(str::to_owned),
        ),
        (
            "apiKey",
            &raw.get("apiKey").and_then(Value::as_str).map(str::to_owned),
        ),
        (
            "model",
            &raw.get("model").and_then(Value::as_str).map(str::to_owned),
        ),
    ] {
        if let Some(value) = value {
            object.insert(key.to_owned(), Value::String(value.clone()));
        }
    }
    // `:77-79` - filter strings ONLY: no trim, no drop-blank, no dedupe.
    let saved: Vec<String> = raw
        .get("savedModels")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    object.insert(
        "savedModels".to_owned(),
        Value::Array(saved.into_iter().map(Value::String).collect()),
    );
    Value::Object(object)
}

/// Legacy `readCustomApiProvidersStorage` (`:214-249`): merge the config and
/// secure lists when either has entries; otherwise fall back to the old
/// single-endpoint shape (storage first, then config). `storage_data` is the
/// parsed `{legacy_home}/.credentials.json`; `global_config` the parsed Codeness
/// `.claude.json`.
pub fn read_custom_api_providers_storage(storage_data: &Value, global_config: &Value) -> Value {
    let secure = read_providers_object(storage_data.get(CUSTOM_API_STORAGE_KEY));

    // Config entries: `{...provider, name:..., savedModels:...}` at `:219-225`,
    // then `finalizeProviders`. Divergence 1: legacy THROWS on a truthy
    // non-array `customApiProviders` (`:219` `.map is not a function`); the
    // port reads it as no config providers.
    let config_entries: Vec<ProviderEntry> = global_config
        .get("customApiProviders")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|item| {
                    let mut entry = ProviderEntry {
                        id: present(item.get("id")),
                        name: item.get("name").and_then(Value::as_str).map(str::to_owned),
                        provider: present(item.get("provider")),
                        openai_compat_mode: present(item.get("openaiCompatMode")),
                        base_url: present(item.get("baseURL")),
                        api_key: present(item.get("apiKey")),
                        model: present(item.get("model")),
                        saved_models: normalize_saved_models(item.get("savedModels")),
                        extras: Map::new(),
                    };
                    // Preserve unknown spread keys (the `...provider`).
                    if let Value::Object(map) = item {
                        for (key, value) in map {
                            if !matches!(
                                key.as_str(),
                                "id" | "name"
                                    | "provider"
                                    | "openaiCompatMode"
                                    | "baseURL"
                                    | "apiKey"
                                    | "model"
                                    | "savedModels"
                            ) {
                                entry.extras.insert(key.clone(), value.clone());
                            }
                        }
                    }
                    entry
                })
                .collect()
        })
        .unwrap_or_default();
    let config_preferred = global_config
        .get("currentCustomApiProviderId")
        .and_then(Value::as_str);
    let config_providers = finalize_providers(config_entries, config_preferred);

    if !config_providers.providers.is_empty()
        || secure.as_ref().is_some_and(|s| !s.providers.is_empty())
    {
        let secure = secure.unwrap_or_else(ProvidersStorageData::empty);
        let preferred = config_preferred
            .or_else(|| secure.current_provider_id.as_ref().and_then(Value::as_str));
        return merge_provider_sources(config_providers.providers, secure.providers, preferred)
            .to_value();
    }

    // Legacy single-endpoint fallback (`:243-248`): storage entry first, then
    // the config's raw `customApiEndpoint`.
    let legacy_storage_entry = read_custom_api_storage(storage_data);
    let from_storage = convert_legacy_entry(&legacy_storage_entry, &default_provider_name(0));
    let provider = from_storage.or_else(|| {
        global_config
            .get(CUSTOM_API_STORAGE_KEY)
            .and_then(|e| convert_legacy_entry(e, &default_provider_name(0)))
    });
    let preferred = provider
        .as_ref()
        .and_then(ProviderEntry::id_str)
        .map(str::to_owned);
    let providers = provider.map(|p| vec![p]).unwrap_or_default();
    finalize_providers(providers, preferred.as_deref()).to_value()
}

/// Legacy `createCustomApiProviderEntry` (`:277-292`): caller overrides pass
/// through with only the trim/default rules and `normalizeSavedModels`.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn create_custom_api_provider_entry(index: usize, overrides: &Value) -> Value {
    let id = overrides
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("provider-{}-{}", index + 1, new_uuid_v4()));
    let name = overrides
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| default_provider_name(index));
    let openai_compat_mode = present(overrides.get("openaiCompatMode")).or_else(|| {
        if overrides.get("provider").and_then(Value::as_str) == Some("openai") {
            Some(Value::String("chat_completions".to_owned()))
        } else {
            None
        }
    });
    let entry = ProviderEntry {
        id: Some(Value::String(id)),
        name: Some(name),
        provider: present(overrides.get("provider")),
        openai_compat_mode,
        base_url: present(overrides.get("baseURL")),
        api_key: present(overrides.get("apiKey")),
        model: present(overrides.get("model")),
        saved_models: normalize_saved_models(overrides.get("savedModels")),
        extras: Map::new(),
    };
    entry.to_value()
}

/// Legacy `formatCustomApiProviderType` (`:294-301`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn format_custom_api_provider_type(provider: Option<&str>) -> &'static str {
    match provider {
        Some("openai") => "OpenAI-compatible",
        Some("gemini") => "Gemini API",
        Some("anthropic") => "Anthropic-compatible",
        _ => "Not set",
    }
}

/// Legacy `formatCustomApiProviderIndex` (`:303-305`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn format_custom_api_provider_index(index: usize) -> String {
    format!("#{:03}", index + 1)
}

/// The two documents `persistCustomApiProviders` (`:294-324`) writes, kept
/// separate so the split is visible in the type rather than trusted to a caller.
#[derive(Debug, Clone, PartialEq)]
pub struct PersistedProviders {
    /// What goes to the PUBLIC global config (`.claude.json`). `apiKey` is
    /// removed from every entry (`:304-307`) — this is the two-store contract's
    /// whole point, and the field is what
    /// `persist_never_writes_an_api_key_to_the_public_document` pins.
    pub public_patch: Value,
    /// What goes to the secure store, under `customApiEndpoint` (`:323`).
    pub secure_document: Value,
}

/// `persistCustomApiProviders`'s input is a TYPED `CustomApiProviderEntry[]` on
/// the legacy side, so `finalizeProviders` there spreads it and re-checks
/// nothing. The JSON equivalent is a spread: known fields pass through raw (a
/// non-string value from the config-side merge survives, as it does in
/// legacy's `{...provider}`), unknown keys are kept, and only `name` /
/// `savedModels` are normalized by `finalize_providers`. Using
/// [`normalize_provider_entry`] here would be stricter than legacy and would
/// silently drop both unknown keys and raw values.
fn entry_from_raw(value: &Value) -> ProviderEntry {
    let mut entry = ProviderEntry {
        id: present(value.get("id")),
        // Divergence 1's class: a non-string `name` throws in legacy
        // (`name?.trim` on a number), so it reads as absent here.
        name: value.get("name").and_then(Value::as_str).map(str::to_owned),
        provider: present(value.get("provider")),
        openai_compat_mode: present(value.get("openaiCompatMode")),
        base_url: present(value.get("baseURL")),
        api_key: present(value.get("apiKey")),
        model: present(value.get("model")),
        saved_models: normalize_saved_models(value.get("savedModels")),
        extras: Map::new(),
    };
    if let Value::Object(map) = value {
        for (key, item) in map {
            if !matches!(
                key.as_str(),
                "id" | "name"
                    | "provider"
                    | "openaiCompatMode"
                    | "baseURL"
                    | "apiKey"
                    | "model"
                    | "savedModels"
            ) {
                entry.extras.insert(key.clone(), item.clone());
            }
        }
    }
    entry
}

/// Legacy `persistCustomApiProviders` (`:294-324`) minus the file writes.
///
/// `current_global` is the parsed `.claude.json` (for the fingerprint fold);
/// `next` is the caller's intended `{currentProviderId, providers}` in the
/// legacy camelCase shape. The returned `public_patch` carries ONLY the three
/// keys the legacy updater sets, so a caller must merge it into the existing
/// document rather than replace it (`{...current, ...}` at `:303`).
///
/// Faithful quirks, not tidy-ups:
/// * `finalizeProviders` runs FIRST, so the persisted list is finalized exactly
///   once (`:295`) — a caller's blank name becomes `Provider N`, and
///   `savedModels` is trimmed/deduped — and the secure store receives that same
///   finalized list, not the caller's raw input (`:323`).
/// * The fingerprint is `normalizeApiKeyForConfig(apiKey)` = `apiKey.slice(-20)`
///   (`authPortable.ts:17-19`), taken from the CURRENT provider's key. A
///   missing/empty key leaves `customApiKeyResponses` untouched entirely
///   (`:309` ternary), it does not clear it.
/// * `approved` is de-duplicated keeping first-insertion order and APPENDS the
///   new fingerprint; `rejected` drops only the new fingerprint and keeps the
///   rest. The whole `customApiKeyResponses` object is REPLACED, so any other
///   key on it (a hand-added one) is dropped — that is the legacy spread.
pub fn persist_custom_api_providers(next: &Value, current_global: &Value) -> PersistedProviders {
    let preferred = next.get("currentProviderId").and_then(|v| v.as_str());
    let finalized = finalize_providers(
        next.get("providers")
            .and_then(Value::as_array)
            .map(|items| items.iter().map(entry_from_raw).collect::<Vec<_>>())
            .unwrap_or_default(),
        preferred,
    );
    let secure_document = finalized.to_value();

    // `:296-301`: the current provider's key, `slice(-20)`.
    let normalized_key = finalized
        .current_provider_id
        .as_ref()
        .and_then(Value::as_str)
        .and_then(|current| {
            finalized
                .providers
                .iter()
                .find(|entry| entry.id_str() == Some(current))
        })
        .and_then(|entry| entry.api_key.as_ref())
        .and_then(Value::as_str)
        // `currentProvider?.apiKey ? ... : undefined` - an EMPTY key is falsy
        // in JS, so it takes the "leave responses alone" arm.
        .filter(|key| !key.is_empty())
        .map(|key| {
            // `slice(-20)` over UTF-16 units; char-based is equivalent for the
            // ASCII keys the API uses (same note as `auth.rs`).
            let tail: Vec<char> = key.chars().rev().take(20).collect();
            tail.into_iter().rev().collect::<String>()
        });

    // `:304-307`: `{...provider, apiKey: undefined}` — the spread keeps unknown
    // keys, only the secret goes.
    let public_providers: Vec<Value> = finalized
        .providers
        .iter()
        .map(|entry| {
            let mut object = entry.to_value();
            if let Value::Object(map) = &mut object {
                map.remove("apiKey");
            }
            object
        })
        .collect();

    let mut patch = Map::new();
    patch.insert(
        "customApiProviders".to_owned(),
        Value::Array(public_providers),
    );
    if let Some(current) = &finalized.current_provider_id {
        patch.insert("currentCustomApiProviderId".to_owned(), current.clone());
    }
    if let Some(normalized_key) = normalized_key {
        let existing = current_global.get("customApiKeyResponses");
        let existing_approved = existing
            .and_then(|r| r.get("approved"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let existing_rejected = existing
            .and_then(|r| r.get("rejected"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        // `[...new Set([...approved, normalizedKey])]`
        let mut approved: Vec<Value> = Vec::with_capacity(existing_approved.len() + 1);
        for value in existing_approved
            .into_iter()
            .chain(std::iter::once(Value::String(normalized_key.clone())))
        {
            if !approved.iter().any(|seen| seen == &value) {
                approved.push(value);
            }
        }
        // `rejected.filter(key => key !== normalizedKey)`
        let rejected: Vec<Value> = existing_rejected
            .into_iter()
            .filter(|key| key.as_str() != Some(normalized_key.as_str()))
            .collect();
        patch.insert(
            "customApiKeyResponses".to_owned(),
            serde_json::json!({"approved": approved, "rejected": rejected}),
        );
    }
    // `:309` ternary false arm: `customApiKeyResponses: current.customApiKeyResponses`
    // — the key is re-set to the value it already had, i.e. no patch needed.
    PersistedProviders {
        public_patch: Value::Object(patch),
        secure_document,
    }
}































































































































































































































































































































































































































































































































































































































 
