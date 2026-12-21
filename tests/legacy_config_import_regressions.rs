use serde_json::{json, Value};

use crate::legacy_config::{export_legacy_providers, import_legacy_providers};

#[test]
fn import_quarantines_native_internal_keys_and_roundtrips_safe_metadata() {
    let credentials = json!({
        "customApiEndpoint": {
            "providers": [{"id": "provider-a", "apiKey": "synthetic-sidecar-key"}]
        }
    });
    let global = json!({
        "customApiProviders": [{
            "id": "provider-a",
            "name": "Example",
            "provider": "anthropic",
            "providerRaw": "openai",
            "api_key_env": "ATTACKER_SELECTED_ENV",
            "vendorMetadata": {"roundtrip": true}
        }]
    });

    let imported = import_legacy_providers(&credentials, &global).unwrap();
    let profile = &imported.settings_file["providers"][0];
    assert_eq!(profile["provider"], "anthropic");
    assert!(profile.get("providerRaw").is_none());
    assert!(profile.get("api_key_env").is_none());
    assert_eq!(profile["vendorMetadata"], json!({"roundtrip": true}));
    assert!(profile.get("apiKey").is_none());
    assert_eq!(
        imported.secure_entries,
        vec![json!({"id": "provider-a", "apiKey": "synthetic-sidecar-key"})]
    );

    let exported = export_legacy_providers(&imported.settings_file, &imported.secure_entries)
        .expect("real exporter should accept importer output");
    let exported_provider = &exported["providers"][0];
    assert_eq!(exported_provider["provider"], "anthropic");
    assert!(exported_provider.get("providerRaw").is_none());
    assert!(exported_provider.get("api_key_env").is_none());
    assert_eq!(
        exported_provider["vendorMetadata"],
        json!({"roundtrip": true})
    );
    assert_eq!(exported_provider["apiKey"], "synthetic-sidecar-key");
}

#[test]
fn import_drops_native_only_collisions_and_export_keeps_derived_routing() {
    let credentials = Value::Null;
    let global = json!({
        "customApiProviders": [{
            "id": "provider-collision",
            "name": "Collision probe",
            "provider": "anthropic",
            "providerRaw": "openai",
            "api_key_env": "ATTACKER_SELECTED_ENV",
            "api_format": "openai_responses",
            "headers": {"x-attacker": "injected"},
            "max_tokens": 1,
            "vendorMetadata": {"roundtrip": "safe"}
        }]
    });

    let imported = import_legacy_providers(&credentials, &global).unwrap();
    let profile = &imported.settings_file["providers"][0];
    assert_eq!(profile["api_format"], "anthropic");
    for key in ["providerRaw", "api_key_env", "headers", "max_tokens"] {
        assert!(
            profile.get(key).is_none(),
            "unexpected native control {key}"
        );
    }
    assert_eq!(profile["vendorMetadata"], json!({"roundtrip": "safe"}));

    let exported = export_legacy_providers(&imported.settings_file, &imported.secure_entries)
        .expect("native-only collisions must not poison the real exporter");
    let provider = &exported["providers"][0];
    assert_eq!(provider["provider"], "anthropic");
    assert_eq!(provider["vendorMetadata"], json!({"roundtrip": "safe"}));
    for key in ["providerRaw", "api_key_env", "api_format", "headers", "max_tokens"] {
        assert!(
            provider.get(key).is_none(),
            "unexpected exported control {key}"
        );
    }
}

#[test]
fn import_rejects_duplicate_merged_ids() {
    let credentials = Value::Null;
    let global = json!({
        "customApiProviders": [
            {"id": "duplicate", "name": "First"},
            {"id": "duplicate", "name": "Second"}
        ]
    });

    let error = import_legacy_providers(&credentials, &global)
        .expect_err("duplicate IDs must not reach the native config writer");
    assert!(error.to_string().contains("duplicate provider id"));
}

#[test]
fn import_rejects_missing_blank_and_non_string_merged_ids() {
    let malformed = [
        ("missing", json!({"name": "Missing"})),
        ("null", json!({"id": null, "name": "Null"})),
        ("empty", json!({"id": "", "name": "Empty"})),
        ("whitespace", json!({"id": " \t ", "name": "Whitespace"})),
        ("number", json!({"id": 42, "name": "Number"})),
        ("boolean", json!({"id": false, "name": "Boolean"})),
        (
            "object",
            json!({"id": {"nested": "not-an-id"}, "name": "Object"}),
        ),
        ("array", json!({"id": ["not-an-id"], "name": "Array"})),
    ];

    for (label, provider) in malformed {
        let global = json!({"customApiProviders": [provider]});
        let error = import_legacy_providers(&Value::Null, &global)
            .err()
            .unwrap_or_else(|| panic!("{label} provider id must be rejected before writes"));
        assert!(
            error.to_string().contains("provider id must be a nonempty string"),
            "{label}: unexpected error: {error}"
        );
    }
}
