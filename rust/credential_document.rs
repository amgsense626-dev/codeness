//! Shared DPAPI credential envelopes, including managed API keys.
//! Credential writes and reads use the current Codeness format and entropy.

use anyhow::{Context, Result, bail};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::ops::{Deref, DerefMut};
use std::path::Path;
use std::sync::atomic::{Ordering, compiler_fence};

#[cfg(test)]
thread_local! {
    static THREAD_ZEROIZED_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_thread_zeroized_bytes() {
    THREAD_ZEROIZED_BYTES.with(|count| count.set(0));
}

#[cfg(test)]
pub(crate) fn thread_zeroized_bytes() -> usize {
    THREAD_ZEROIZED_BYTES.with(std::cell::Cell::get)
}

/// Overwrite `len` bytes starting at `ptr` using volatile writes followed by a
/// compiler memory fence so optimizing passes cannot elide the wipe as a dead
/// store before deallocation.
///
/// # Safety
/// `ptr` must be valid for writes of `len` contiguous bytes and must not be
/// aliased while this function runs.
unsafe fn zeroize_raw(ptr: *mut u8, len: usize) {
    if len == 0 {
        return;
    }
    for offset in 0..len {
        // SAFETY: caller guarantees `ptr..ptr.add(len)` is valid for unique writes.
        unsafe {
            std::ptr::write_volatile(ptr.add(offset), 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
    #[cfg(test)]
    THREAD_ZEROIZED_BYTES.with(|count| count.set(count.get().saturating_add(len)));
}

/// Overwrite every byte in `bytes` using volatile writes and a compiler fence.
#[cfg(any(windows, test))]
pub(crate) fn zeroize_slice(bytes: &mut [u8]) {
    if bytes.is_empty() {
        return;
    }
    // SAFETY: `bytes` is a uniquely borrowed live slice of `bytes.len()` bytes.
    unsafe {
        zeroize_raw(bytes.as_mut_ptr(), bytes.len());
    }
}

/// Overwrite both initialized and spare capacity bytes of a `Vec<u8>` before
/// clearing its length to zero.
fn zeroize_vec(bytes: &mut Vec<u8>) {
    let cap = bytes.capacity();
    if cap > 0 {
        // SAFETY: `bytes.as_mut_ptr()` points to a live allocation of `cap`
        // writable bytes uniquely owned by `bytes`.
        unsafe {
            zeroize_raw(bytes.as_mut_ptr(), cap);
        }
    }
    bytes.clear();
}

/// Recursively wipe all string leaves inside a `serde_json::Value` before it is
/// dropped.
pub(crate) fn zeroize_json_value(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(text) => {
            // SAFETY: `zeroize_vec` clears length to 0, which is valid UTF-8.
            unsafe {
                zeroize_vec(text.as_mut_vec());
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                zeroize_json_value(item);
            }
        }
        serde_json::Value::Object(map) => {
            for (_, entry) in map.iter_mut() {
                zeroize_json_value(entry);
            }
        }
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {}
    }
}

/// Heap-allocated byte buffer that deterministically zeroes its backing memory
/// (including spare capacity) on `Drop` and redacts its contents in `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ZeroizingBytes(Vec<u8>);

impl ZeroizingBytes {
    pub(crate) fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    /// Release the inner `Vec<u8>` at boundaries where an existing external
    /// signature requires an owned `Vec<u8>`.
    #[cfg_attr(test, allow(dead_code))]
    pub(crate) fn into_vec_unprotected(mut self) -> Vec<u8> {
        std::mem::take(&mut self.0)
    }
}

impl Deref for ZeroizingBytes {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<[u8]> for ZeroizingBytes {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl PartialEq<[u8]> for ZeroizingBytes {
    fn eq(&self, other: &[u8]) -> bool {
        self.0.as_slice() == other
    }
}

impl PartialEq<&[u8]> for ZeroizingBytes {
    fn eq(&self, other: &&[u8]) -> bool {
        self.0.as_slice() == *other
    }
}

impl<const N: usize> PartialEq<&[u8; N]> for ZeroizingBytes {
    fn eq(&self, other: &&[u8; N]) -> bool {
        self.0.as_slice() == other.as_slice()
    }
}

impl fmt::Debug for ZeroizingBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ZeroizingBytes")
            .field("len", &self.0.len())
            .field("data", &"[REDACTED]")
            .finish()
    }
}

impl Drop for ZeroizingBytes {
    fn drop(&mut self) {
        zeroize_vec(&mut self.0);
    }
}

/// Heap-allocated UTF-8 string that deterministically zeroes its backing memory
/// (including spare capacity) on `Drop` and redacts its contents in `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ZeroizingString(String);

impl ZeroizingString {
    pub(crate) fn new(value: String) -> Self {
        Self(value)
    }

    pub(crate) fn from_zeroizing_bytes(mut bytes: ZeroizingBytes) -> Result<Self> {
        let raw = std::mem::take(&mut bytes.0);
        match String::from_utf8(raw) {
            Ok(string) => Ok(Self(string)),
            Err(error) => {
                let utf8_err = error.utf8_error();
                let mut invalid = error.into_bytes();
                zeroize_vec(&mut invalid);
                Err(anyhow::Error::new(utf8_err))
            }
        }
    }

    /// Release the inner `String` at boundaries where an existing external
    /// struct requires an owned `String`.
    #[cfg_attr(test, allow(dead_code))]
    pub(crate) fn into_string_unprotected(mut self) -> String {
        std::mem::take(&mut self.0)
    }
}

impl Deref for ZeroizingString {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<str> for ZeroizingString {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl PartialEq<str> for ZeroizingString {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for ZeroizingString {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl PartialEq<String> for ZeroizingString {
    fn eq(&self, other: &String) -> bool {
        &self.0 == other
    }
}

impl fmt::Debug for ZeroizingString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ZeroizingString")
            .field("len", &self.0.len())
            .field("data", &"[REDACTED]")
            .finish()
    }
}

impl Drop for ZeroizingString {
    fn drop(&mut self) {
        // SAFETY: `zeroize_vec` clears length to 0, leaving valid UTF-8.
        unsafe {
            zeroize_vec(self.0.as_mut_vec());
        }
    }
}

/// RAII wrapper that recursively wipes all string leaves of a temporary
/// `serde_json::Value` on `Drop` and redacts its `Debug` output.
pub(crate) struct ZeroizingJsonValue(serde_json::Value);

impl ZeroizingJsonValue {
    pub(crate) fn new(value: serde_json::Value) -> Self {
        Self(value)
    }
}

impl Deref for ZeroizingJsonValue {
    type Target = serde_json::Value;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for ZeroizingJsonValue {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl fmt::Debug for ZeroizingJsonValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ZeroizingJsonValue([REDACTED])")
    }
}

impl Drop for ZeroizingJsonValue {
    fn drop(&mut self) {
        zeroize_json_value(&mut self.0);
    }
}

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
    use super::{DPAPI_CREDENTIAL_ENTROPY, ZeroizingBytes, zeroize_slice};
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
            // SAFETY: DPAPI allocated this buffer with LocalAlloc of `cb_data` bytes.
            unsafe {
                if output.cb_data > 0 {
                    let slice =
                        std::slice::from_raw_parts_mut(output.pb_data, output.cb_data as usize);
                    zeroize_slice(slice);
                }
                LocalFree(output.pb_data.cast());
            }
        }
        bytes
    }

    fn copy_output_zeroizing(output: DataBlob) -> ZeroizingBytes {
        ZeroizingBytes::new(copy_output(output))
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

    pub fn unprotect(ciphertext: &[u8]) -> Result<ZeroizingBytes> {
        unprotect_with(ciphertext, DPAPI_CREDENTIAL_ENTROPY)
    }

    fn unprotect_with(ciphertext: &[u8], entropy_bytes: &[u8]) -> Result<ZeroizingBytes> {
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
        Ok(copy_output_zeroizing(output))
    }
}

#[cfg(windows)]
fn protect_credential_payload(plaintext: &[u8]) -> Result<Vec<u8>> {
    dpapi::protect(plaintext)
}

#[cfg(windows)]
fn unprotect_credential_payload(ciphertext: &[u8]) -> Result<ZeroizingBytes> {
    dpapi::unprotect(ciphertext)
}

#[cfg(not(windows))]
fn protect_credential_payload(_plaintext: &[u8]) -> Result<Vec<u8>> {
    bail!("Windows DPAPI credential protection is unavailable on this target")
}

#[cfg(not(windows))]
fn unprotect_credential_payload(_ciphertext: &[u8]) -> Result<ZeroizingBytes> {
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
) -> Result<ZeroizingBytes> {
    if bytes.len() as u64 > max_bytes {
        bail!(
            "{what} {} exceeded the {max_bytes}-byte limit; {recovery}",
            path.display()
        );
    }
    let document = strip_utf8_bom(bytes);
    let value = ZeroizingJsonValue::new(
        serde_json::from_slice(document)
            .with_context(|| format!("invalid {what} {}; {recovery}", path.display()))?,
    );
    let envelope_value = value.get(CREDENTIAL_ENVELOPE_FIELD);
    let Some(envelope_value) = envelope_value else {
        // Other protected-envelope markers are unsupported, not plaintext
        // stores. Reject them before a caller can edit and overwrite a store
        // whose encrypted contents it has never decoded.
        if value
            .as_object()
            .is_some_and(|object| object.keys().any(|field| field.ends_with("Credential")))
        {
            bail!(
                "unsupported protected-credential envelope in {what} {}; {recovery}",
                path.display()
            );
        }
        return Ok(ZeroizingBytes::new(document.to_vec()));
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
pub(super) fn decode_managed_key(
    value: Option<&serde_json::Value>,
) -> Result<Option<ZeroizingString>> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    if let Some(key) = value.as_str() {
        return Ok((!key.is_empty()).then(|| ZeroizingString::new(key.to_owned())));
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
    let key = ZeroizingString::from_zeroizing_bytes(bytes)
        .context("protected managed API key is not UTF-8")?;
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
            if let Some(mut removed) = protected
                .as_object_mut()
                .context("global config is not an object")?
                .remove("primaryApiKey")
            {
                zeroize_json_value(&mut removed);
            }
        } else {
            let encoded = encode_managed_key(key)?;
            if let Some(mut previous) = protected
                .as_object_mut()
                .context("global config is not an object")?
                .insert("primaryApiKey".to_owned(), encoded)
            {
                zeroize_json_value(&mut previous);
            }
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
    let removed = config
        .as_object_mut()
        .context("global config is not an object")?
        .remove("primaryApiKey");
    if let Some(mut removed_value) = removed {
        zeroize_json_value(&mut removed_value);
        Ok(true)
    } else {
        Ok(false)
    }
}

/// Preserve backup bytes exactly unless they contain a legacy plaintext key.
/// Removing the key is safer than copying it to another general-purpose file.
pub(super) fn redact_config_backup(bytes: &[u8]) -> Result<Vec<u8>> {
    let document = strip_utf8_bom(bytes);
    let value: serde_json::Value = match serde_json::from_slice(document) {
        Ok(value) => value,
        Err(error) => match crate::jsonc::parse_config_jsonc(
            std::str::from_utf8(document).context("config backup is not valid UTF-8")?,
        ) {
            Some(value) => value,
            None => {
                // A truncated write can leave a complete object followed by invalid
                // bytes. Recover only that complete object, and only when it has a
                // plaintext key that must be removed. Never use this to copy an
                // arbitrary valid-looking prefix of a malformed document.
                let mut stream =
                    serde_json::Deserializer::from_slice(document).into_iter::<serde_json::Value>();
                let value = match stream.next() {
                    Some(Ok(value)) => value,
                    _ => {
                        return Err(anyhow::Error::new(error)).context(
                            "refusing to copy an invalid config into an unprotected backup",
                        );
                    }
                };
                if !value
                    .get("primaryApiKey")
                    .is_some_and(serde_json::Value::is_string)
                {
                    return Err(anyhow::Error::new(error))
                        .context("refusing to copy an invalid config into an unprotected backup");
                }
                value
            }
        },
    };
    let mut value = ZeroizingJsonValue::new(value);
    if value
        .get("primaryApiKey")
        .is_some_and(serde_json::Value::is_string)
    {
        let key = ZeroizingString::new(
            value["primaryApiKey"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        );
        if let Some(mut removed) = value
            .as_object_mut()
            .context("global config is not an object")?
            .remove("primaryApiKey")
        {
            zeroize_json_value(&mut removed);
        }
        remove_raw_key_approvals(&mut value, &key);
        return serde_json::to_vec_pretty(&*value).context("could not redact config backup");
    }
    Ok(bytes.to_vec())
}

#[cfg(test)]
#[path = "../tests/credential_document_regressions.rs"]
mod tests;
