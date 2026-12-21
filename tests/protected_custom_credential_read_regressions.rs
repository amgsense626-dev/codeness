use super::{custom_api_key_from_store, write_bounded_private_credential_file};
use serde_json::json;

#[test]
fn custom_provider_key_reads_both_plaintext_and_protected_storage() {
    let dir = tempfile::tempdir().unwrap();
    let key = "synthetic-protected-provider-key";
    let document = json!({"customApiEndpoint":{
        "providers":[{"id":"synthetic-provider","apiKey":key,"baseUrl":"https://example.test"}]
    }});
    std::fs::write(
        dir.path().join(".credentials.json"),
        serde_json::to_vec(&document).unwrap(),
    )
    .unwrap();
    assert_eq!(custom_api_key_from_store(dir.path()).as_deref(), Some(key));

    #[cfg(windows)]
    {
        let bytes = serde_json::to_vec(&document).unwrap();
        write_bounded_private_credential_file(
            &dir.path().join(".credentials.json"),
            &bytes,
            1024 * 1024,
        )
        .unwrap();
        assert_eq!(custom_api_key_from_store(dir.path()).as_deref(), Some(key));
    }
}
