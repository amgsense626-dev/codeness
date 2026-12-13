//! Shared DPAPI credential envelopes, including managed API keys.
//! Credential writes and reads use the current Codeness format and entropy.

use anyhow::{Context, Result, bail};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// New credential files wrap the JSON payload in a DPAPI envelope. The marker
/// and scheme are deliberately distinct from the legacy plaintext record so a
/// reader can migrate old files without guessing from the presence of token
/// fields.
const CREDENTIAL_ENVELOPE_FIELD: &str = "codenessCredential";
const CREDENTIAL_ENVELOPE_VERSION: u32 = 1;
const DPAPI_CURRENT_USER_PROTECTION: &str = "dpapi-current-user";
const DPAPI_CREDENTIAL_ENTROPY: &[u8] = b"codeness.credential.v1";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CredentialDocument<'a> {
    codeness_credential: CredentialEnvelope<'a>,
}

#[derive(Serialize)]
struct CredentialEnvelope<'a> {
    version: u32,
    protection: &'a str,
    payload: &'a str,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredCredentialEnvelope {
    version: u32,
    protection: String,
    payload: String,
}

#[cfg(windows)]
pub mod dpapi {
    use super::DPAPI_CREDENTIAL_ENTROPY;
    use anyhow::{Context, Result, bail};
    use std::ffi::c_void;
    use std::ptr::{null, null_mut};

    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;

    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CryptProtectData(
            data_in: *const DataBlob,
            description: *const u16,
            optional_entropy: *const DataBlob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            data_out: *mut DataBlob,
        ) -> i32;
        fn CryptUnprotectData(
            data_in: *const DataBlob,
            description: *mut *mut u16,
            optional_entropy: *const DataBlob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            data_out: *mut DataBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
    }

    fn blob(bytes: &[u8]) -> Result<DataBlob> {
        let length = u32::try_from(bytes.len())
            .context("credential payload exceeded the Windows DPAPI size limit")?;
        Ok(DataBlob {
            cb_data: length,
            pb_data: if bytes.is_empty() {
                null_mut()
            } else {
                bytes.as_ptr().cast_mut()
            },
        })
    }

    fn copy_output(output: DataBlob) -> Vec<u8> {
        let bytes = if output.pb_data.is_null() || output.cb_data == 0 {
            Vec::new()
        } else {
            // SAFETY: successful DPAPI calls return a LocalAlloc buffer of
            // exactly `cb_data` bytes.
            unsafe { std::slice::from_raw_parts(output.pb_data, output.cb_data as usize) }.to_vec()
        };
        if !output.pb_data.is_null() {
            // SAFETY: DPAPI allocated this buffer with LocalAlloc.
            unsafe {
                std::ptr::write_bytes(output.pb_data, 0, output.cb_data as usize);
                LocalFree(output.pb_data.cast());
            }
        }
        bytes
    }

    pub fn protect(plaintext: &[u8]) -> Result<Vec<u8>> {
        protect_with(plaintext, DPAPI_CREDENTIAL_ENTROPY)
    }

    pub(crate) fn protect_with(plaintext: &[u8], entropy_bytes: &[u8]) -> Result<Vec<u8>> {
        let input = blob(plaintext)?;
        let entropy = blob(entropy_bytes)?;
        let mut output = DataBlob {
            cb_data: 0,
            pb_data: null_mut(),
        };
        // SAFETY: all pointers reference live inputs/outputs for the duration of
        // the call, and no UI prompt is permitted.
        let protected = unsafe {
            CryptProtectData(
                &input,
                null(),
                &entropy,
                null_mut(),
                null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if protected == 0 {
            bail!(
                "Windows DPAPI encryption failed: {}. Run 'codeness auth login' again to re-create the credential file.",
                std::io::Error::last_os_error()
            );
        }
        Ok(copy_output(output))
    }

    pub fn unprotect(ciphertext: &[u8]) -> Result<Vec<u8>> {
        unprotect_with(ciphertext, DPAPI_CREDENTIAL_ENTROPY)
    }

    fn unprotect_with(ciphertext: &[u8], entropy_bytes: &[u8]) -> Result<Vec<u8>> {
        let input = blob(ciphertext)?;
        let entropy = blob(entropy_bytes)?;
        let mut output = DataBlob {
            cb_data: 0,
            pb_data: null_mut(),
        };
        // SAFETY: all pointers reference live inputs/outputs for the duration of
        // the call, and no UI prompt is permitted.
        let plaintext = unsafe {
            CryptUnprotectData(
                &input,
                null_mut(),
                &entropy,
                null_mut(),
                null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if plaintext == 0 {
            bail!(
                "Windows DPAPI decryption failed: {}. The credential file may belong to a different Windows user or machine; run 'codeness auth login' again to re-authenticate.",
                std::io::Error::last_os_error()
            );
        }
        Ok(copy_output(output))
    }
}

#[cfg(windows)]
fn protect_credential_payload(plaintext: &[u8]) -> Result<Vec<u8>> {
    dpapi::protect(plaintext)
}

#[cfg(windows)]
fn unprotect_credential_payload(ciphertext: &[u8]) -> Result<Vec<u8>> {
    dpapi::unprotect(ciphertext)
}

#[cfg(not(windows))]
fn protect_credential_payload(_plaintext: &[u8]) -> Result<Vec<u8>> {
    bail!("Windows DPAPI credential protection is unavailable on this target")
}

#[cfg(not(windows))]
fn unprotect_credential_payload(_ciphertext: &[u8]) -> Result<Vec<u8>> {
    bail!("Windows DPAPI credential protection is unavailable on this target")
}

fn strip_utf8_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)
}

/// Parse decoded private-store bytes. A malformed store must not become an
/// empty object and overwrite credentials that the caller failed to read.
pub(super) fn private_object(bytes: &[u8]) -> Result<serde_json::Value> {
    let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
    let value: serde_json::Value =
        serde_json::from_slice(bytes).context("invalid private credential document JSON")?;
    if !value.is_object() {
        bail!("private credential document must be a JSON object");
    }
    Ok(value)
}

pub(super) fn encode_credential_document(contents: &[u8]) -> Result<Vec<u8>> {
    let encrypted = protect_credential_payload(contents)
        .context("could not protect credential payload with Windows DPAPI")?;
    let payload = URL_SAFE_NO_PAD.encode(encrypted);
    let document = CredentialDocument {
        codeness_credential: CredentialEnvelope {
            version: CREDENTIAL_ENVELOPE_VERSION,
            protection: DPAPI_CURRENT_USER_PROTECTION,
            payload: &payload,
        },
    };
    serde_json::to_vec(&document).context("could not serialize the protected credential envelope")
}

/// Bound both decoded input and the on-disk envelope, including DPAPI/base64
/// overhead, so a successful write remains readable with the same limit.
pub(super) fn encode_bounded_credential_document(
    contents: &[u8],
    max_bytes: u64,
) -> Result<Vec<u8>> {
    if contents.len() as u64 > max_bytes {
        bail!("private credential document exceeded the size limit");
    }
    let protected = encode_credential_document(contents)?;
    if protected.len() as u64 > max_bytes {
        bail!("protected private credential document exceeded the size limit");
    }
    Ok(protected)
}

pub(super) fn decode_credential_document(
    bytes: &[u8],
    path: &Path,
    max_bytes: u64,
    what: &str,
    recovery: &str,
) -> Result<Vec<u8>> {
    if bytes.len() as u64 > max_bytes {
        bail!(
            "{what} {} exceeded the {max_bytes}-byte limit; {recovery}",
            path.display()
        );
    }
    let document = strip_utf8_bom(bytes);
    let value: serde_json::Value = serde_json::from_slice(document)
        .with_context(|| format!("invalid {what} {}; {recovery}", path.display()))?;
    let envelope_value = value.get(CREDENTIAL_ENVELOPE_FIELD);
    let Some(envelope_value) = envelope_value else {
        // Other protected-envelope markers are unsupported, not plaintext
        // stores. Reject them before a caller can edit and overwrite a store
        // whose encrypted contents it has never decoded.
        if value.as_object().is_some_and(|object| {
            object.keys().any(|field| field.ends_with("Credential"))
        }) {
            bail!(
                "unsupported protected-credential envelope in {what} {}; {recovery}",
                path.display()
            );
        }
        return Ok(document.to_vec());
    };
    let envelope: StoredCredentialEnvelope = serde_json::from_value(envelope_value.clone())
        .with_context(|| {
            format!(
                "invalid protected credential envelope in {what} {}; {recovery}",
                path.display()
            )
        })?;
    if envelope.version != CREDENTIAL_ENVELOPE_VERSION {
        bail!(
            "{what} {} uses unsupported protected-credential version {}; {recovery}",
            path.display(),
            envelope.version
        );
    }
    if envelope.protection != DPAPI_CURRENT_USER_PROTECTION {
        bail!(
            "{what} {} uses an unsupported credential protection scheme; {recovery}",
            path.display()
        );
    }
    let encrypted = URL_SAFE_NO_PAD
        .decode(envelope.payload.as_bytes())
        .with_context(|| {
            format!(
                "protected {what} {} has an invalid payload encoding; {recovery}",
                path.display()
            )
        })?;
    let plaintext = unprotect_credential_payload(&encrypted).with_context(|| {
        format!(
            "could not decrypt protected {what} {} for the current Windows user; {recovery}",
            path.display()
        )
    })?;
    if plaintext.len() as u64 > max_bytes {
        bail!(
            "decrypted {what} {} exceeded the {max_bytes}-byte limit; {recovery}",
            path.display()
        );
    }
    Ok(plaintext)
}

/// Protect a managed key using the same current-user DPAPI envelope as OAuth.
pub(super) fn encode_managed_key(key: &str) -> Result<serde_json::Value> {
    if key.len() > 16 * 1024 {
        bail!("managed API key exceeded the 16384-byte limit");
    }
    serde_json::from_slice(&encode_credential_document(key.as_bytes())?)
        .context("could not serialize protected managed API key")
}

/// Legacy strings remain readable for migration; malformed protected values
/// fail closed rather than silently behaving like an absent credential.
pub(super) fn decode_managed_key(value: Option<&serde_json::Value>) -> Result<Option<String>> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    if let Some(key) = value.as_str() {
        return Ok((!key.is_empty()).then(|| key.to_owned()));
    }
    if !value.is_object() || value.get(CREDENTIAL_ENVELOPE_FIELD).is_none() {
        bail!("invalid protected managed API key; run 'codeness auth login' again");
    }
    let encoded = serde_json::to_vec(value)?;
    let bytes = decode_credential_document(
        &encoded,
        Path::new("primaryApiKey"),
        64 * 1024,
        "managed API key",
        "run 'codeness auth login' again",
    )?;
    let key = String::from_utf8(bytes).context("protected managed API key is not UTF-8")?;
    Ok((!key.is_empty()).then_some(key))
}

/// Any global-config writer must protect legacy keys, not only /login. This
/// also prevents a stale caller from writing a plaintext snapshot back to disk.
pub(super) fn protect_global_config(config: &serde_json::Value) -> Result<serde_json::Value> {
    let mut protected = config.clone();
    if let Some(key) = config
        .get("primaryApiKey")
        .and_then(serde_json::Value::as_str)
    {
        if key.is_empty() {
            protected
                .as_object_mut()
                .context("global config is not an object")?
                .remove("primaryApiKey");
        } else {
            protected["primaryApiKey"] = encode_managed_key(key)?;
            remove_raw_key_approvals(&mut protected, key);
        }
    }
    Ok(protected)
}

/// Legacy's last-20-character approval is the entire secret for short keys.
/// Do not retain such full-key entries during encryption or backup redaction.
pub(super) fn remove_raw_key_approvals(config: &mut serde_json::Value, key: &str) {
    for list in ["approved", "rejected"] {
        if let Some(entries) = config
            .get_mut("customApiKeyResponses")
            .and_then(|value| value.get_mut(list))
            .and_then(serde_json::Value::as_array_mut)
        {
            entries.retain(|value| value.as_str() != Some(key));
        }
    }
}

/// Logout must be able to remove even an undecryptable/corrupt envelope.
/// Decryption is best-effort here solely to remove obsolete approval entries;
/// credential selection still treats an invalid envelope as an error.
pub(super) fn remove_managed_key(config: &mut serde_json::Value) -> Result<bool> {
    if let Ok(Some(key)) = decode_managed_key(config.get("primaryApiKey")) {
        remove_raw_key_approvals(config, &key);
    }
    Ok(config
        .as_object_mut()
        .context("global config is not an object")?
        .remove("primaryApiKey")
        .is_some())
}

/// Preserve backup bytes exactly unless they contain a legacy plaintext key.
/// Removing the key is safer than copying it to another general-purpose file.
pub(super) fn redact_config_backup(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut value: serde_json::Value = serde_json::from_slice(strip_utf8_bom(bytes))
        .context("refusing to copy an invalid config into an unprotected backup")?;
    if value
        .get("primaryApiKey")
        .is_some_and(serde_json::Value::is_string)
    {
        let key = value["primaryApiKey"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        value
            .as_object_mut()
            .context("global config is not an object")?
            .remove("primaryApiKey");
        remove_raw_key_approvals(&mut value, &key);
        return serde_json::to_vec_pretty(&value).context("could not redact config backup");
    }
    Ok(bytes.to_vec())
}

#[cfg(test)]
#[path = "../tests/credential_document_regressions.rs"]
mod tests;
