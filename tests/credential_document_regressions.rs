use super::*;
use serde_json::json;

fn decode(bytes: &[u8], limit: u64) -> Result<ZeroizingBytes> {
    decode_credential_document(
        bytes,
        Path::new("synthetic.json"),
        limit,
        "test credential",
        "relogin",
    )
}

#[test]
fn legacy_plaintext_documents_remain_readable() {
    let bytes = br#"{"accessToken":"synthetic-oauth-token"}"#;
    assert_eq!(decode(bytes, 4096).unwrap(), bytes);
    let mut bom = vec![0xef, 0xbb, 0xbf];
    bom.extend_from_slice(bytes);
    assert_eq!(decode(&bom, 4096).unwrap(), bytes);
}

#[test]
fn managed_legacy_missing_and_invalid_values_are_distinct() {
    assert_eq!(decode_managed_key(None).unwrap(), None);
    assert_eq!(decode_managed_key(Some(&json!(null))).unwrap(), None);
    assert_eq!(decode_managed_key(Some(&json!(""))).unwrap(), None);
    assert_eq!(
        decode_managed_key(Some(&json!("synthetic-key")))
            .unwrap()
            .as_deref(),
        Some("synthetic-key")
    );
    for invalid in [json!(true), json!(42), json!([]), json!({"payload":"bad"})] {
        assert!(decode_managed_key(Some(&invalid)).is_err());
    }
}

#[test]
fn malformed_protected_envelopes_fail_closed() {
    for invalid in [
        json!({"codenessCredential":null}),
        json!({"codenessCredential":{"version":2,"protection":"dpapi-current-user","payload":"AA"}}),
        json!({"codenessCredential":{"version":1,"protection":"plaintext","payload":"AA"}}),
        json!({"codenessCredential":{"version":1,"protection":"dpapi-current-user","payload":"invalid!"}}),
        json!({"codenessCredential":{"version":1,"protection":"dpapi-current-user","payload":"AA","extra":true}}),
    ] {
        assert!(decode(&serde_json::to_vec(&invalid).unwrap(), 4096).is_err());
        assert!(decode_managed_key(Some(&invalid)).is_err());
    }
}

#[test]
fn unsupported_protected_marker_is_never_reinterpreted_as_plaintext() {
    // Generic unsupported input: no retired brand alias or entropy constant.
    // Reject before a read-modify-write caller can overwrite undecoded data.
    for shape in [
        json!(null),
        json!({}),
        json!({"version":1,"protection":"dpapi-current-user","payload":"AA"}),
        json!({"version":"broken","payload":42}),
        json!([]),
        json!("corrupt"),
    ] {
        let document = json!({"retiredCredential":shape,"account":{"keep":true}});
        let error = decode(&serde_json::to_vec(&document).unwrap(), 4096).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("unsupported protected-credential envelope")
        );
    }
}

#[test]
fn encoded_document_size_is_bounded() {
    assert!(decode(br#"{"synthetic":"value"}"#, 4).is_err());
}

#[test]
fn backups_remove_plaintext_keys_and_keep_unrelated_fields() {
    let source = json!({"primaryApiKey":"synthetic-long-api-key-do-not-use", "projects":{"x":{"trusted":true}}});
    let bytes = redact_config_backup(&serde_json::to_vec(&source).unwrap()).unwrap();
    assert!(!String::from_utf8_lossy(&bytes).contains("synthetic-long-api-key-do-not-use"));
    let backup: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert!(backup.get("primaryApiKey").is_none());
    assert_eq!(backup["projects"], source["projects"]);
}

#[test]
fn backup_redaction_also_removes_full_short_key_approvals() {
    let source = json!({"primaryApiKey":"short-test-key", "customApiKeyResponses":{
        "approved":["short-test-key","keep-this-id"],"rejected":["short-test-key"]}});
    let bytes = redact_config_backup(&serde_json::to_vec(&source).unwrap()).unwrap();
    assert!(!String::from_utf8_lossy(&bytes).contains("short-test-key"));
    let backup: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        backup["customApiKeyResponses"]["approved"],
        json!(["keep-this-id"])
    );
}

#[test]
fn clean_backups_keep_exact_bytes_and_bad_json_is_not_copied() {
    let bytes = b"\xef\xbb\xbf{\n  \"projects\": {}\n}\n";
    assert_eq!(redact_config_backup(bytes).unwrap(), bytes);
    assert!(redact_config_backup(b"{broken plaintext").is_err());
    assert!(redact_config_backup(b"{\"projects\":{}} trailing").is_err());
}

#[test]
fn historical_jsonc_backups_remove_plaintext_keys() {
    let bytes = br#"{
  // Retain the non-sensitive setting, not this legacy credential.
  "primaryApiKey": "synthetic-jsonc-key",
  "customApiKeyResponses": {"approved": ["synthetic-jsonc-key", "keep"]},
  "projects": {"keep": true},
}"#;
    let redacted = redact_config_backup(bytes).unwrap();
    let text = String::from_utf8(redacted).unwrap();
    assert!(!text.contains("synthetic-jsonc-key"));
    let backup: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(backup["customApiKeyResponses"]["approved"], json!(["keep"]));
    assert_eq!(backup["projects"], json!({"keep": true}));
}

#[cfg(windows)]
#[test]
fn dpapi_managed_key_round_trip_has_no_plaintext_and_is_randomized() {
    let secret = "synthetic-managed-key-never-use-in-production";
    let first = encode_managed_key(secret).unwrap();
    let second = encode_managed_key(secret).unwrap();
    assert_ne!(first, second);
    assert!(!first.to_string().contains(secret));
    assert_eq!(
        decode_managed_key(Some(&first)).unwrap().as_deref(),
        Some(secret)
    );
    let bytes = serde_json::to_vec(&first).unwrap();
    assert_eq!(redact_config_backup(&bytes).unwrap(), bytes);
}

#[cfg(windows)]
#[test]
fn existing_oauth_envelope_round_trips_and_document_limit_is_enforced() {
    let source = br#"{"accessToken":"synthetic-token","refreshToken":"synthetic-refresh"}"#;
    let encoded = encode_credential_document(source).unwrap();
    assert_eq!(decode(&encoded, 4096).unwrap(), source);
    let encrypted = dpapi::protect(&vec![b'x'; 4096]).unwrap();
    let envelope = json!({"codenessCredential":{"version":1,"protection":"dpapi-current-user","payload":URL_SAFE_NO_PAD.encode(encrypted)}});
    // The encoded document itself is larger than plaintext in DPAPI. This
    // still exercises the strict size gate without depending on allocation.
    assert!(decode(&serde_json::to_vec(&envelope).unwrap(), 16).is_err());
}

#[cfg(windows)]
#[test]
fn current_dpapi_payload_decrypts_under_the_codeness_marker() {
    // The branding contract intentionally drops pre-rename entropy/marker
    // compatibility; exercise the current DPAPI payload, not a legacy fallback.
    let source = br#"{"accessToken":"synthetic-current"}"#;
    let encrypted = dpapi::protect(source).unwrap();
    let envelope = json!({"codenessCredential":{"version":1,"protection":"dpapi-current-user","payload":URL_SAFE_NO_PAD.encode(encrypted)}});
    assert_eq!(
        decode(&serde_json::to_vec(&envelope).unwrap(), 4096).unwrap(),
        source
    );
}

#[cfg(windows)]
#[test]
fn tampered_ciphertext_never_falls_back_to_plaintext() {
    let mut envelope = encode_managed_key("synthetic-tamper-key").unwrap();
    envelope["codenessCredential"]["payload"] = json!(URL_SAFE_NO_PAD.encode(b"not a DPAPI blob"));
    assert!(decode_managed_key(Some(&envelope)).is_err());
}

#[cfg(windows)]
#[test]
fn all_global_writers_protect_plaintext_snapshots_and_short_approvals() {
    let source = json!({"primaryApiKey":"short-test-key", "projects":{"keep":1},
        "customApiKeyResponses":{"approved":["short-test-key","keep"],"rejected":[]}});
    let protected = protect_global_config(&source).unwrap();
    assert!(!protected.to_string().contains("short-test-key"));
    assert_eq!(
        decode_managed_key(protected.get("primaryApiKey"))
            .unwrap()
            .as_deref(),
        Some("short-test-key")
    );
    assert_eq!(protected["projects"], source["projects"]);
    assert_eq!(source["primaryApiKey"], "short-test-key");
}

#[test]
fn oversized_managed_key_is_rejected_before_encryption() {
    assert!(encode_managed_key(&"x".repeat(16 * 1024 + 1)).is_err());
}

#[test]
fn logout_removes_even_corrupt_envelopes_and_cleans_raw_short_approvals() {
    for key in [
        json!("short-test-key"),
        json!({"codenessCredential":{"version":999}}),
    ] {
        let mut config = json!({"primaryApiKey":key, "keep":true,
            "customApiKeyResponses":{"approved":["short-test-key"]}});
        assert!(remove_managed_key(&mut config).unwrap());
        assert!(config.get("primaryApiKey").is_none());
        assert_eq!(config["keep"], true);
        assert!(!remove_managed_key(&mut config).unwrap());
    }
    let mut legacy = json!({"primaryApiKey":"short-test-key",
        "customApiKeyResponses":{"approved":["short-test-key"]}});
    remove_managed_key(&mut legacy).unwrap();
    assert!(!legacy.to_string().contains("short-test-key"));
}

#[test]
fn private_store_parser_preserves_unrelated_fields_and_accepts_bom() {
    let bytes =
        b"\xef\xbb\xbf{\"account\":{\"keep\":true},\"customApiEndpoint\":{\"providers\":[]}}";
    let object = private_object(bytes).unwrap();
    assert_eq!(object["account"], json!({"keep":true}));
    assert!(object["customApiEndpoint"]["providers"].is_array());
}

#[test]
fn malformed_private_store_is_never_an_empty_replacement() {
    for bytes in [
        b"{ broken".as_slice(),
        b"null",
        b"[]",
        b"true",
        b"\"text\"",
        b"",
    ] {
        assert!(private_object(bytes).is_err());
    }
}

#[test]
#[cfg(windows)]
fn private_store_edit_round_trip_keeps_existing_credentials_encrypted() {
    let original = json!({"account":{"access_token":"synthetic-existing-token"},"customApiEndpoint":{"providers":[{"id":"one","apiKey":"synthetic-provider-key"}]}});
    let stored = encode_credential_document(&serde_json::to_vec(&original).unwrap()).unwrap();
    let mut document = private_object(&decode(&stored, 1024 * 1024).unwrap()).unwrap();
    document["new-field"] = json!(true);
    let replacement = encode_credential_document(&serde_json::to_vec(&document).unwrap()).unwrap();
    let text = String::from_utf8_lossy(&replacement);
    assert!(!text.contains("synthetic-existing-token"));
    assert!(!text.contains("synthetic-provider-key"));
    let reread = private_object(&decode(&replacement, 1024 * 1024).unwrap()).unwrap();
    assert_eq!(reread["account"], original["account"]);
    assert_eq!(reread["customApiEndpoint"], original["customApiEndpoint"]);
    assert_eq!(reread["new-field"], true);
}

#[test]
#[cfg(windows)]
fn bounded_private_envelope_accounts_for_encryption_overhead() {
    let bytes = br#"{"synthetic":"value"}"#;
    assert!(encode_bounded_credential_document(bytes, bytes.len() as u64).is_err());
    let stored = encode_bounded_credential_document(bytes, 4096).unwrap();
    assert!(stored.len() <= 4096);
    assert_eq!(decode(&stored, 4096).unwrap(), bytes);
    assert!(encode_bounded_credential_document(&vec![b'x'; 4097], 4096).is_err());
}

#[test]
fn zeroize_slice_and_vec_overwrite_backing_memory_including_spare_capacity() {
    let mut slice_buf = b"synthetic-secret-slice-marker".to_vec();
    zeroize_slice(&mut slice_buf);
    for idx in 0..slice_buf.len() {
        // SAFETY: `slice_buf` is still live and initialized.
        let byte = unsafe { std::ptr::read_volatile(slice_buf.as_ptr().add(idx)) };
        assert_eq!(byte, 0, "slice byte {idx} was not zeroed");
    }

    let mut vec_buf = Vec::with_capacity(64);
    vec_buf.extend_from_slice(b"synthetic-secret-prefix-and-residual-tail-bytes");
    let capacity = vec_buf.capacity();
    assert!(capacity >= 64);
    // Truncate so residual secret bytes remain in spare capacity (`len..cap`).
    vec_buf.truncate(16);
    zeroize_vec(&mut vec_buf);
    assert!(vec_buf.is_empty());
    assert_eq!(vec_buf.capacity(), capacity);
    for idx in 0..capacity {
        // SAFETY: `vec_buf` keeps its live allocation of `capacity` bytes after `clear()`.
        let byte = unsafe { std::ptr::read_volatile(vec_buf.as_ptr().add(idx)) };
        assert_eq!(
            byte, 0,
            "vec byte {idx} (including spare capacity) was not zeroed"
        );
    }
}

#[test]
fn zeroize_json_value_overwrites_nested_string_leaves() {
    let mut doc = json!({
        "accessToken": "synthetic-oauth-access-token-value",
        "nested": [{"refreshToken": "synthetic-oauth-refresh-token-value"}]
    });
    let (access_ptr, access_cap) = match &doc["accessToken"] {
        serde_json::Value::String(s) => (s.as_ptr(), s.capacity()),
        other => panic!("expected string, got {other:?}"),
    };
    let (refresh_ptr, refresh_cap) = match &doc["nested"][0]["refreshToken"] {
        serde_json::Value::String(s) => (s.as_ptr(), s.capacity()),
        other => panic!("expected string, got {other:?}"),
    };
    assert!(access_cap > 0 && refresh_cap > 0);

    zeroize_json_value(&mut doc);

    assert_eq!(doc["accessToken"], json!(""));
    assert_eq!(doc["nested"][0]["refreshToken"], json!(""));
    // `zeroize_vec` clears length without deallocating, so both backing buffers
    // remain live until `doc` is dropped at the end of this function.
    for idx in 0..access_cap {
        // SAFETY: `doc["accessToken"]` still owns the allocation of `access_cap` bytes.
        let byte = unsafe { std::ptr::read_volatile(access_ptr.add(idx)) };
        assert_eq!(byte, 0, "accessToken byte {idx} was not zeroed");
    }
    for idx in 0..refresh_cap {
        // SAFETY: `doc["nested"][0]["refreshToken"]` still owns the allocation.
        let byte = unsafe { std::ptr::read_volatile(refresh_ptr.add(idx)) };
        assert_eq!(byte, 0, "refreshToken byte {idx} was not zeroed");
    }
}

#[test]
fn zeroizing_wrappers_wipe_on_drop_and_redact_debug() {
    let secret_bytes = b"synthetic-bytes-never-print-in-debug";
    let wrapped_bytes = ZeroizingBytes::new(secret_bytes.to_vec());
    let bytes_debug = format!("{wrapped_bytes:?}");
    assert!(bytes_debug.contains("[REDACTED]"));
    assert!(!bytes_debug.contains("synthetic-bytes"));
    assert!(!bytes_debug.contains(&format!("{}", secret_bytes[0])));

    reset_thread_zeroized_bytes();
    drop(wrapped_bytes);
    assert!(
        thread_zeroized_bytes() >= secret_bytes.len(),
        "ZeroizingBytes::drop must zeroize its full backing buffer"
    );

    let secret_str = "synthetic-string-never-print-in-debug";
    let wrapped_str = ZeroizingString::new(secret_str.to_owned());
    let str_debug = format!("{wrapped_str:?}");
    assert!(str_debug.contains("[REDACTED]"));
    assert!(!str_debug.contains("synthetic-string"));
    assert!(!str_debug.contains("never-print"));

    reset_thread_zeroized_bytes();
    drop(wrapped_str);
    assert!(
        thread_zeroized_bytes() >= secret_str.len(),
        "ZeroizingString::drop must zeroize its full backing buffer"
    );

    let secret_json = ZeroizingJsonValue::new(json!({
        "token": "synthetic-json-secret-token"
    }));
    let json_debug = format!("{secret_json:?}");
    assert!(json_debug.contains("[REDACTED]"));
    assert!(!json_debug.contains("synthetic-json-secret-token"));

    reset_thread_zeroized_bytes();
    drop(secret_json);
    assert!(
        thread_zeroized_bytes() >= "synthetic-json-secret-token".len(),
        "ZeroizingJsonValue::drop must zeroize string leaves"
    );
}

#[test]
fn zeroizing_string_from_invalid_utf8_wipes_plaintext_bytes_on_error() {
    let invalid = vec![0xFF, 0xFE, b's', b'e', b'c', b'r', b'e', b't'];
    let expected_len = invalid.len();
    reset_thread_zeroized_bytes();
    let err = ZeroizingString::from_zeroizing_bytes(ZeroizingBytes::new(invalid))
        .expect_err("invalid UTF-8 must fail");
    assert!(!err.to_string().contains("secret"));
    assert!(
        thread_zeroized_bytes() >= expected_len,
        "invalid UTF-8 plaintext bytes must be zeroed before returning error"
    );
}

#[cfg(windows)]
#[test]
fn dpapi_unprotect_and_decode_return_redacted_zeroizing_wrappers() {
    let secret = "synthetic-dpapi-zeroize-check-secret";
    let protected = dpapi::protect(secret.as_bytes()).unwrap();

    reset_thread_zeroized_bytes();
    let decrypted = dpapi::unprotect(&protected).unwrap();
    assert_eq!(&*decrypted, secret.as_bytes());
    let debug_text = format!("{decrypted:?}");
    assert!(debug_text.contains("[REDACTED]"));
    assert!(!debug_text.contains(secret));
    let before_drop = thread_zeroized_bytes();
    // DPAPI LocalAlloc buffer was already wiped during unprotect.
    assert!(before_drop >= secret.len());
    drop(decrypted);
    assert!(
        thread_zeroized_bytes() >= before_drop + secret.len(),
        "dropping DPAPI plaintext wrapper must zeroize heap buffer"
    );

    let encoded_key = encode_managed_key(secret).unwrap();
    let decoded_key = decode_managed_key(Some(&encoded_key)).unwrap().unwrap();
    assert_eq!(&*decoded_key, secret);
    let key_debug = format!("{decoded_key:?}");
    assert!(key_debug.contains("[REDACTED]"));
    assert!(!key_debug.contains(secret));

    reset_thread_zeroized_bytes();
    drop(decoded_key);
    assert!(
        thread_zeroized_bytes() >= secret.len(),
        "dropping decoded managed key must zeroize heap buffer"
    );
}
