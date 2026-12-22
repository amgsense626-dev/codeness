//! Provider-published model limits, discovered from a deployment's own
//! `/models` listing.
//!
//! OpenAI-compatible gateways publish the facts the built-in catalogue cannot
//! know: a deployment id such as `scnet/SCNet-Max` carries its real
//! `context_window` (1M, say) and `max_output_tokens` (128k). The catalogue only
//! knows the model families it ships, so an unknown gateway id used to fall back
//! to the conservative 200k window and a 32k output default. That made a 1M
//! deployment show `Context 0/200000`, compact at 167k, and cap every response
//! at 32k — the tool silently used a fifth of the window the model really has.
//!
//! This module is the missing half of that pipeline:
//!
//! * [`parse_model_row`] reads the window from every spelling gateways use
//!   (`context_window`, `context_length`, `max_input_tokens`, `max_context_length`,
//!   `context_window_size`) and the output cap from `max_output_tokens` /
//!   `max_completion_tokens` / `top_provider.max_completion_tokens`.
//! * [`store`] / [`load_cached`] persist the answer per `(origin, model)` next to
//!   the config, so the window is known before the first request of the next
//!   process — no network round trip on the startup path.
//! * [`register`] / [`context_window_for`] hold the same answer in memory for the
//!   current process, which is how `compact::model_context_window` (a function
//!   that only receives a model id) learns the real window.
//!
//! A negative result is cached too, briefly: a deployment whose listing does not
//! mention the model must not make every launch pay the same failed request.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use serde_json::Value;

/// How long a positive answer (a row that published a window) stays valid.
const POSITIVE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// How long "this deployment did not publish this model" stays valid. Short
/// enough that a gateway coming up after the editor does not stay invisible for
/// a day, long enough that a dead endpoint costs one probe every few minutes.
const NEGATIVE_TTL: Duration = Duration::from_secs(15 * 60);

/// The per-model facts a `/models` row can supply.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct DeploymentLimits {
    /// Total input window the deployment will accept.
    pub context_window: Option<u64>,
    /// Largest `max_tokens` / `max_completion_tokens` the deployment accepts.
    pub max_output: Option<u64>,
}

impl DeploymentLimits {
    fn is_empty(&self) -> bool {
        self.context_window.is_none() && self.max_output.is_none()
    }
}

/// One registered deployment model: the origin it was discovered on plus the
/// limits it published.
#[derive(Clone, Debug)]
struct Entry {
    origin: String,
    model: String,
    limits: DeploymentLimits,
}

fn registry() -> &'static Mutex<Vec<Entry>> {
    static REGISTRY: OnceLock<Mutex<Vec<Entry>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(Vec::new()))
}

/// Normalise an origin for keying: a base URL and the same URL spelled with a
/// trailing slash are one deployment, and an origin is never meaningful with a
/// trailing separator.
fn normalize_origin(origin: &str) -> &str {
    origin.trim_end_matches('/')
}

/// Merge a later observation over an earlier one, field by field.
///
/// `store` and `register` are both partial-update surfaces: the reasoning-limit
/// retry writes `{ max_output: Some(..) }` alone, and a `/models` probe may
/// publish a window without an output cap. A missing field means "this update
/// did not observe it", never "forget it", so the earlier value is kept.
fn merge_limits(earlier: DeploymentLimits, later: DeploymentLimits) -> DeploymentLimits {
    DeploymentLimits {
        context_window: later.context_window.or(earlier.context_window),
        max_output: later.max_output.or(earlier.max_output),
    }
}

/// Remember what a deployment published for one model.
///
/// Later registrations of the same `(origin, model)` win, so a refresh after a
/// gateway upgrade is visible immediately. An updated entry also moves to the
/// back of the registry: a lookup that only has the model id (the compaction and
/// footer paths) takes the most recently observed entry, so switching gateways
/// does not leave a stale window answering for the new one. Entries are keyed by
/// the normalised origin and model, which is why the origin is stored rather
/// than dropped.
pub(crate) fn register(origin: &str, model: &str, limits: DeploymentLimits) {
    if model.is_empty() || limits.is_empty() {
        return;
    }
    let origin = normalize_origin(origin);
    let mut entries = registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(position) = entries
        .iter()
        .position(|entry| entry.model == model && entry.origin == origin)
    {
        let mut entry = entries.remove(position);
        entry.limits = merge_limits(entry.limits, limits);
        entries.push(entry);
        return;
    }
    entries.push(Entry {
        origin: origin.to_owned(),
        model: model.to_owned(),
        limits,
    });
}

/// Record that the active deployment did not publish facts for this model.
/// Model-only consumers then see the latest selected deployment's miss rather
/// than inheriting an older gateway's same-named model limits.
pub(crate) fn register_missing(origin: &str, model: &str) {
    if model.is_empty() {
        return;
    }
    let origin = normalize_origin(origin);
    let mut entries = registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    entries.retain(|entry| !(entry.model == model && entry.origin == origin));
    entries.push(Entry {
        origin: origin.to_owned(),
        model: model.to_owned(),
        limits: DeploymentLimits::default(),
    });
}

/// The registered limits for `model`, preferring an exact `origin` when the
/// caller knows which deployment it is talking to.
///
/// The model-only arm (no origin) is what compaction and the footer use; it
/// takes the most recently registered entry, matching [`register`]'s ordering,
/// rather than an arbitrary earlier one that may belong to a gateway this
/// process no longer talks to.
fn registered_limits(origin: Option<&str>, model: &str) -> Option<DeploymentLimits> {
    let entries = registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(origin) = origin {
        let origin = normalize_origin(origin);
        return entries
            .iter()
            .rev()
            .find(|entry| entry.model == model && entry.origin == origin)
            .map(|entry| entry.limits);
    }
    entries
        .iter()
        .rev()
        .find(|entry| entry.model == model)
        .map(|entry| entry.limits)
}

/// The window a deployment published for `model`, preferring `origin` when the
/// caller knows which deployment it is talking to.
pub(crate) fn context_window_for(origin: Option<&str>, model: &str) -> Option<u64> {
    registered_limits(origin, model).and_then(|limits| limits.context_window)
}

/// The largest output the deployment published for `model`.
pub(crate) fn max_output_for(origin: Option<&str>, model: &str) -> Option<u64> {
    registered_limits(origin, model).and_then(|limits| limits.max_output)
}

/// Read one `/models` row.
///
/// Gateways disagree on the field name, so every published spelling is tried in
/// order of specificity. A row that names its window in `max_input_tokens` but
/// not `context_window` is still a 1M deployment, and reading only one spelling
/// is what left such models on the 200k default.
pub(crate) fn parse_model_row(row: &Value) -> DeploymentLimits {
    let positive = |value: Option<&Value>| -> Option<u64> {
        let value = value?;
        if let Some(tokens) = value.as_u64() {
            return (tokens > 0).then_some(tokens);
        }
        // Some gateways emit the number as a JSON float (`1000000.0`) or as a
        // string (`"1000000"`, `"1e6"`). Reading only `as_u64`/decimal strings
        // left a published 1M window looking unpublished, which sent the model
        // back to the 200k default.
        let as_positive = |number: f64| -> Option<u64> {
            // Token limits are counts. A fractional value must not be
            // truncated and then win over a later valid alias. `u64::MAX as
            // f64` rounds up to 2^64, so the upper comparison is strict.
            (number.is_finite()
                && number > 0.0
                && number.fract() == 0.0
                && number < u64::MAX as f64)
                .then_some(number as u64)
        };
        if let Some(tokens) = value.as_f64().and_then(as_positive) {
            return Some(tokens);
        }
        let raw = value.as_str()?.trim();
        raw.parse::<u64>()
            .ok()
            .filter(|tokens| *tokens > 0)
            .or_else(|| raw.parse::<f64>().ok().and_then(as_positive))
    };
    let context_window = [
        "/context_window",
        "/context_length",
        "/max_input_tokens",
        "/max_context_length",
        "/context_window_size",
        "/top_provider/context_length",
    ]
    .iter()
    .find_map(|field| positive(row.pointer(field)));
    let max_output = [
        "/max_output_tokens",
        "/max_completion_tokens",
        "/max_tokens",
        "/top_provider/max_completion_tokens",
        "/output_token_limit",
    ]
    .iter()
    .find_map(|field| positive(row.pointer(field)));
    DeploymentLimits {
        context_window,
        max_output,
    }
}

/// One window for a listing whose exact model id is absent.
///
/// OpenAI-compatible gateways and local proxies often accept arbitrary alias
/// ids (`scnet/SCNet-Max`, `raccoon/sn-deepseek-...`) and route them to a
/// single backend; their `/models` rows then describe the backend, not the
/// alias. Only a UNIFORM window across every published row is safe to adopt —
/// a heterogeneous listing says nothing about an unknown id. Returns `None`
/// when the listing is empty, mixed, or publishes no window.
/// Cache root for discovered deployment limits.
pub(crate) fn cache_dir(config_dir: &Path) -> PathBuf {
    config_dir.join("cache").join("deployment-limits")
}

/// Cache file for one `(origin, model)` pair.
///
/// The digest covers the origin, so two gateways serving the same deployment id
/// never share an entry.
pub(crate) fn cache_path(config_dir: &Path, origin: &str, model: &str) -> PathBuf {
    use sha2::{Digest, Sha256};
    let identity = format!("{}\0{}", origin.trim_end_matches('/'), model);
    cache_dir(config_dir).join(format!("{:x}", Sha256::digest(identity.as_bytes())))
}

/// A cache file's contents plus whether it is still fresh.
struct Cached {
    limits: DeploymentLimits,
    fresh: bool,
}

fn read_cache(config_dir: &Path, origin: &str, model: &str) -> Option<Cached> {
    let path = cache_path(config_dir, origin, model);
    // Keep the no-symlink policy, but apply the byte limit to the file handle
    // that supplies the bytes. A metadata-then-fs::read sequence can race with
    // replacement or growth and allocate an arbitrarily larger cache file.
    let path_metadata = std::fs::symlink_metadata(&path).ok()?;
    if !path_metadata.is_file() {
        return None;
    }
    let file = File::open(&path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > 512 {
        return None;
    }
    let age = metadata
        .modified()
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok());
    let value: Value = serde_json::from_slice(&read_cache_bytes(file, 512)?).ok()?;
    let published = value.get("published").and_then(Value::as_bool)?;
    let limits = if published {
        DeploymentLimits {
            context_window: value.get("context_window").and_then(Value::as_u64),
            max_output: value.get("max_output").and_then(Value::as_u64),
        }
    } else {
        DeploymentLimits::default()
    };
    let ttl = if published {
        POSITIVE_TTL
    } else {
        NEGATIVE_TTL
    };
    Some(Cached {
        limits,
        fresh: age.is_some_and(|age| age < ttl),
    })
}

/// Read at most `max_bytes + 1` bytes from the already opened cache file. The
/// extra byte detects a file that grew after its handle metadata was checked.
fn read_cache_bytes(reader: impl Read, max_bytes: usize) -> Option<Vec<u8>> {
    let limit = u64::try_from(max_bytes).ok()?.saturating_add(1);
    let mut bytes = Vec::new();
    reader.take(limit).read_to_end(&mut bytes).ok()?;
    (bytes.len() <= max_bytes).then_some(bytes)
}

/// The cached answer for `(origin, model)` when it is still fresh.
///
/// Used both to prime the in-memory registry at startup and to skip a network
/// probe inside [`crate::api::ApiClient`]. A cached *negative* is not an answer
/// — it is the absence of one — so it returns `None`; callers that only need to
/// know whether a probe is owed use [`has_fresh_entry`].
pub(crate) fn load_cached(
    config_dir: &Path,
    origin: &str,
    model: &str,
) -> Option<DeploymentLimits> {
    let cached = read_cache(config_dir, origin, model)?;
    if !cached.fresh || cached.limits.is_empty() {
        return None;
    }
    Some(cached.limits)
}

/// Whether a fresh cache entry exists at all, including a cached negative.
///
/// A caller that would otherwise probe the deployment uses this to avoid paying
/// the same failed request on every launch.
pub(crate) fn has_fresh_entry(config_dir: &Path, origin: &str, model: &str) -> bool {
    read_cache(config_dir, origin, model).is_some_and(|cached| cached.fresh)
}

/// Persist one answer. A row that published nothing at all is stored as a
/// negative entry so the next process skips the probe (`published: false`).
///
/// A non-empty update is merged over the still-fresh cached value: the
/// reasoning-limit retry stores `max_output` alone, and rewriting the file with
/// `context_window: null` used to erase the 1M window the startup probe had just
/// discovered, so the next process read the model as the 200k default again.
pub(crate) fn store(
    config_dir: &Path,
    origin: &str,
    model: &str,
    limits: &DeploymentLimits,
) -> std::io::Result<()> {
    let path = cache_path(config_dir, origin, model);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // An empty update is an explicit "this deployment published nothing" (the
    // probe-failure path). Anything else is a partial or full observation and
    // keeps fields it did not mention.
    let limits = if limits.is_empty() {
        DeploymentLimits::default()
    } else {
        let earlier = read_cache(config_dir, origin, model)
            .filter(|cached| cached.fresh)
            .map(|cached| cached.limits)
            .unwrap_or_default();
        merge_limits(earlier, *limits)
    };
    let payload = if limits.is_empty() {
        serde_json::json!({ "published": false })
    } else {
        serde_json::json!({
            "published": true,
            "context_window": limits.context_window,
            "max_output": limits.max_output,
        })
    };
    // Write beside the destination and rename, so a reader never sees a partial
    // document (the same discipline `fs_atomic` uses elsewhere).
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, payload.to_string())?;
    std::fs::rename(&temporary, &path)
}

#[cfg(test)]
mod tests {
    use super::{
        DeploymentLimits, context_window_for, parse_model_row, read_cache_bytes, register,
        register_missing,
    };
    use serde_json::json;
    use std::io::Cursor;

    #[test]
    fn fractional_primary_limit_falls_back_to_the_next_valid_alias() {
        let limits = parse_model_row(&json!({
            "context_window": 1.9,
            "context_length": 1000
        }));

        assert_eq!(limits.context_window, Some(1000));
    }

    #[test]
    fn numeric_and_string_integer_float_limits_are_preserved() {
        assert_eq!(
            parse_model_row(&json!({ "context_window": 1_000_000.0 })).context_window,
            Some(1_000_000)
        );
        assert_eq!(
            parse_model_row(&json!({ "context_window": "1e6" })).context_window,
            Some(1_000_000)
        );
        assert_eq!(
            parse_model_row(&json!({ "context_window": "1000000.0" })).context_window,
            Some(1_000_000)
        );
    }

    #[test]
    fn fractional_and_out_of_range_limits_are_rejected_without_truncation() {
        assert_eq!(
            parse_model_row(&json!({ "context_window": 1.9 })).context_window,
            None
        );
        assert_eq!(
            parse_model_row(&json!({
                "context_window": 1.9,
                "context_length": "2.5"
            }))
            .context_window,
            None
        );
        assert_eq!(
            parse_model_row(&json!({ "context_window": 18_446_744_073_709_551_616.0 }))
                .context_window,
            None
        );
        assert_eq!(
            parse_model_row(&json!({ "context_window": u64::MAX })).context_window,
            Some(u64::MAX)
        );
    }

    #[test]
    fn negative_active_origin_does_not_reuse_an_older_gateways_limits() {
        let model = format!("provider/shared-name-{}", std::process::id());
        let old_origin = format!("gateway-old-{}", std::process::id());
        let new_origin = format!("gateway-new-{}", std::process::id());
        register(
            &old_origin,
            &model,
            DeploymentLimits {
                context_window: Some(1_000_000),
                max_output: Some(100_000),
            },
        );
        assert_eq!(context_window_for(None, &model), Some(1_000_000));
        register_missing(&new_origin, &model);
        assert_eq!(
            context_window_for(Some(&old_origin), &model),
            Some(1_000_000)
        );
        assert_eq!(context_window_for(None, &model), None);
    }

    #[test]
    fn cache_reader_accepts_exact_limit_and_rejects_growth_past_it() {
        let exact = vec![b'x'; 512];
        assert_eq!(
            read_cache_bytes(Cursor::new(exact), 512).unwrap().len(),
            512
        );

        // Models a cache that grew after the metadata check but before all of
        // its bytes were consumed from the already-open handle. The helper
        // reads at most the cap plus one byte, then rejects the extra byte.
        let grown = vec![b'x'; 513];
        assert!(read_cache_bytes(Cursor::new(grown), 512).is_none());
    }
}

/// Fill an in-memory map used by the differential tests and by diagnostics.
///
/// Kept small: the production lookups above are the real interface.
#[allow(dead_code)] // PARK: awaiting a diagnostics surface
pub(crate) fn snapshot() -> BTreeMap<(String, String), DeploymentLimits> {
    registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter()
        .map(|entry| ((entry.origin.clone(), entry.model.clone()), entry.limits))
        .collect()
}
