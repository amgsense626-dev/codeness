//! The explicit legacy import owns only customApiEndpoint.providers, not the
//! surrounding private credential document. No file, auth or backup operations.

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value};

/// Edit the latest decoded object supplied by the private-document transaction.
/// The import replaces the WHOLE list: no ID merge/dedup or retention of old
/// provider rows. Empty input explicitly installs an empty list, even when the
/// endpoint was absent. Keep the original permissive id/apiKey projection.
pub(super) fn replace_providers(document: &mut Value, secure_entries: &[Value]) -> Result<()> {
    let object = document
        .as_object_mut()
        .context("private credential document must be a JSON object")?;
    if object
        .get("customApiEndpoint")
        .is_some_and(|endpoint| !endpoint.is_object())
    {
        // Do not normalize null/scalars/arrays into an object and lose data.
        // Report schema only, never credential content.
        bail!("private credential customApiEndpoint must be a JSON object");
    }

    let mut providers = Vec::with_capacity(secure_entries.len());
    for entry in secure_entries {
        let mut provider = Map::new();
        if let Some(id) = entry.get("id") {
            provider.insert("id".to_owned(), id.clone());
        }
        if let Some(key) = entry.get("apiKey") {
            provider.insert("apiKey".to_owned(), key.clone());
        }
        providers.push(Value::Object(provider));
    }
    let endpoint = object
        .entry("customApiEndpoint")
        .or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut()
        .context("private credential customApiEndpoint must be a JSON object")?;
    endpoint.insert("providers".to_owned(), Value::Array(providers));
    Ok(())
}

#[cfg(test)]
#[path = "../tests/legacy_sidecar_regressions.rs"]
mod tests;
