// Pure tests of the real Codeness module. No directories, locks, credentials,
// encryption, threads, child processes or filesystem fixtures are used here.
use super::*;
use serde_json::json;
use std::cell::RefCell;

fn fixture() -> (Value, Value) {
    (
        json!({
            "customApiProviders": [{"id": "one", "name": "One", "provider": "openai"}],
            "currentCustomApiProviderId": "one",
            "unrelated": {"preserve": [1, true, "text"]}
        }),
        json!({
            "account": {"preserve": "synthetic-account"},
            "customApiEndpoint": {
                "providers": [{"id": "one", "apiKey": "synthetic-key", "savedModels": ["m1"]}],
                "currentProviderId": "one",
                "unrelatedEndpoint": {"preserve": true}
            }
        }),
    )
}

#[test]
fn selection_changes_only_the_two_selection_fields() {
    let (mut public, mut private) = fixture();
    let old_public = public.clone();
    let old_private = private.clone();
    apply_provider_selection(&mut public, &mut private, "two").unwrap();
    assert_eq!(public["currentCustomApiProviderId"], "two");
    assert_eq!(private["customApiEndpoint"]["currentProviderId"], "two");
    public["currentCustomApiProviderId"] = old_public["currentCustomApiProviderId"].clone();
    private["customApiEndpoint"]["currentProviderId"] =
        old_private["customApiEndpoint"]["currentProviderId"].clone();
    assert_eq!(public, old_public);
    assert_eq!(private, old_private);
}

#[test]
fn selection_creates_only_a_missing_endpoint_and_rejects_wrong_endpoint_type() {
    let mut public = json!({});
    let mut private = json!({"account": "keep"});
    apply_provider_selection(&mut public, &mut private, "one").unwrap();
    assert_eq!(
        private,
        json!({"account":"keep", "customApiEndpoint":{"currentProviderId":"one"}})
    );
    for endpoint in [Value::Null, json!([]), json!(false), json!("bad")] {
        let mut private = json!({"customApiEndpoint": endpoint});
        let error = apply_provider_selection(&mut public, &mut private, "one").unwrap_err();
        assert_eq!(error.to_string(), "customApiEndpoint must be a JSON object");
    }
}

#[test]
fn list_projection_preserves_unrelated_fields_and_never_projects_a_key_publicly() {
    let (mut public, mut private) = fixture();
    let providers = merge(&public, &private);
    apply_provider_list(&mut public, &mut private, &providers).unwrap();
    assert_eq!(public["unrelated"], json!({"preserve":[1,true,"text"]}));
    assert_eq!(private["account"], json!({"preserve":"synthetic-account"}));
    assert_eq!(
        private["customApiEndpoint"]["unrelatedEndpoint"],
        json!({"preserve":true})
    );
    assert!(public["customApiProviders"][0].get("apiKey").is_none());
    assert!(
        !serde_json::to_string(&public)
            .unwrap()
            .contains("synthetic-key")
    );
    assert_eq!(
        private["customApiEndpoint"]["providers"][0]["apiKey"],
        "synthetic-key"
    );
    assert_eq!(public["currentCustomApiProviderId"], "one");
    assert_eq!(private["customApiEndpoint"]["currentProviderId"], "one");
}

#[test]
fn public_projection_omits_keys_for_every_provider_kind_and_wire_mode() {
    for kind in [
        None,
        Some(ProviderKind::Anthropic),
        Some(ProviderKind::OpenAiChat),
        Some(ProviderKind::OpenAiResponses),
        Some(ProviderKind::Gemini),
        Some(ProviderKind::Bedrock),
        Some(ProviderKind::Vertex),
    ] {
        for responses in [None, Some(false), Some(true)] {
            let provider = Provider {
                id: "one".to_owned(),
                kind,
                responses,
                api_key: Some("synthetic-key".to_owned()),
                ..Provider::default()
            };
            assert!(provider_json(&provider, false).get("apiKey").is_none());
            assert_eq!(provider_json(&provider, true)["apiKey"], "synthetic-key");
        }
    }
}

#[test]
fn empty_list_clears_owned_fields_without_clearing_accounts_or_endpoint_extensions() {
    let (mut public, mut private) = fixture();
    apply_provider_list(&mut public, &mut private, &Providers::default()).unwrap();
    assert_eq!(public["customApiProviders"], json!([]));
    assert!(public["currentCustomApiProviderId"].is_null());
    assert_eq!(private["customApiEndpoint"]["providers"], json!([]));
    assert!(private["customApiEndpoint"]["currentProviderId"].is_null());
    assert!(private["account"].is_object());
    assert!(
        private["customApiEndpoint"]["unrelatedEndpoint"]["preserve"]
            .as_bool()
            .unwrap()
    );
}

#[test]
fn list_patch_rejects_malformed_endpoint_before_a_writer_can_be_called() {
    let mut public = json!({});
    let mut private = json!({"customApiEndpoint": []});
    let error = apply_provider_list(&mut public, &mut private, &Providers::default()).unwrap_err();
    assert_eq!(error.to_string(), "customApiEndpoint must be a JSON object");
}

#[test]
fn fresh_catalog_uses_latest_private_key_and_resolves_targets_with_existing_errors() {
    let (public, mut private) = fixture();
    private["customApiEndpoint"]["providers"][0]["apiKey"] = json!("synthetic-new-key");
    let catalog = merge(&public, &private);
    assert_eq!(
        catalog.entries[0].api_key.as_deref(),
        Some("synthetic-new-key")
    );
    assert_eq!(resolve_provider(&catalog, "#1").unwrap(), 0);
    assert_eq!(resolve_provider(&catalog, "one").unwrap(), 0);
    for target in ["0", "#2", "missing"] {
        let error = resolve_provider(&catalog, target).unwrap_err();
        let normalized = target.strip_prefix('#').unwrap_or(target);
        assert_eq!(
            error.to_string(),
            format!("provider was not found: {normalized}")
        );
    }
}

#[test]
fn rollback_restores_exact_original_bytes_including_whitespace_bom_and_non_json() {
    for original in [
        b"\xef\xbb\xbf{ \"x\": 1 }\r\n".as_slice(),
        b"\t{\n\"x\": true\n}\n".as_slice(),
        b"not parsed by rollback\0\xff".as_slice(),
        b"".as_slice(),
    ] {
        let restored = RefCell::new(None);
        rollback_public_document_with(
            Some(original),
            |bytes| {
                *restored.borrow_mut() = Some(bytes.to_vec());
                Ok(())
            },
            || panic!("an existing original must not select removal"),
        )
        .unwrap();
        assert_eq!(restored.into_inner(), Some(original.to_vec()));
    }
}

#[test]
fn absent_original_selects_removal_and_does_not_fabricate_json() {
    let calls = RefCell::new(Vec::new());
    rollback_public_document_with(
        None,
        |_| panic!("no original bytes exist"),
        || {
            calls.borrow_mut().push("remove");
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(calls.into_inner(), vec!["remove"]);
}

#[test]
fn failed_rollback_is_returned_without_attempting_the_other_branch() {
    let error = rollback_public_document_with(
        Some(b"original"),
        |_| bail!("synthetic restore failure"),
        || panic!("must not delete after failed restore"),
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "synthetic restore failure");
    let error = rollback_public_document_with(
        None,
        |_| panic!("must not restore invented bytes"),
        || bail!("synthetic removal failure"),
    )
    .unwrap_err();
    assert_eq!(error.to_string(), "synthetic removal failure");
}

#[test]
fn equal_resolved_lock_key_is_rejected_instead_of_reacquired() {
    let key = Path::new("canonical-root/same.json.lock");
    let error = distinct_provider_lock_keys(key, key).unwrap_err();
    assert_eq!(
        error.to_string(),
        "Codeness provider documents resolve to the same sibling lock"
    );
    // This pure test supplies already-resolved keys. It does not establish OS
    // alias resolution, file identity or any actual lock acquisition.
    distinct_provider_lock_keys(
        Path::new("canonical-root/.credentials.json.lock"),
        Path::new("canonical-root/.claude.json.lock"),
    )
    .unwrap();
}

// Round2 additions exercise only real pure patches. They do not acquire a lock
// or execute the new filesystem entry/commit path, and are NOT runtime evidence.
const EDITED_KEY: &str = "synthetic-edited-key-abcdefghijklmnopqrstuvwxyz";
const OTHER_KEY: &str = "synthetic-other-key-0123456789abcdefghijklmnop";

fn key_fixture() -> (Value, Value) {
    (
        json!({
            "customApiProviders": [
                {"id":"one", "name":"One", "provider":"openai",
                 "baseURL":"https://synthetic.invalid", "model":"m1", "savedModels":["m1"],
                 "publicExtra":{"nested":[null, true, {"x":1}]}},
                {"id":"two", "name":"Two", "provider":"anthropic", "otherExtra":7}
            ],
            "currentCustomApiProviderId":"one",
            "customApiKeyResponses":{"approved":["old"], "rejected":["keep"], "extra":"old"},
            "rootExtra":{"keep":[1, 2]}
        }),
        json!({
            "account":{"untouched":"synthetic-account"},
            "customApiEndpoint":{
                "providers":[
                    {"id":"one", "apiKey":"synthetic-original-key-abcdefghijklmnopqrstuv",
                     "savedModels":["m1"], "privateExtra":{"keep":[false, null]}},
                    {"id":"two", "apiKey":OTHER_KEY, "savedModels":["m2"], "privateOther":8}
                ],
                "currentProviderId":"one",
                "endpointExtra":{"keep":"verbatim"}
            }
        }),
    )
}

#[test]
fn key_edit_preserves_latest_selection_rename_and_raw_metadata() {
    let (mut public, mut private) = key_fixture();
    let ui_old_selected = merge(&public, &private).current_id;
    assert_eq!(ui_old_selected.as_deref(), Some("one"));
    // Simulate the INPUT of a later transaction, not a concurrent filesystem
    // schedule: selection and rename have already changed before this patch.
    apply_provider_selection(&mut public, &mut private, "two").unwrap();
    public["customApiProviders"][0]["name"] = json!("Latest rename");
    public["customApiProviders"][0]["newExtra"] = json!({"latest":true});
    let mut expected_public = public.clone();
    let mut expected_private = private.clone();
    expected_private["customApiEndpoint"]["providers"][0]["apiKey"] = json!(EDITED_KEY);
    let oracle = crate::custom_api_storage::persist_custom_api_providers(
        &json!({"currentProviderId":"two", "providers":[{"id":"two", "apiKey":OTHER_KEY}]}),
        &expected_public,
    );
    expected_public["customApiKeyResponses"] = oracle.public_patch["customApiKeyResponses"].clone();

    apply_provider_api_key(&mut public, &mut private, "one", EDITED_KEY).unwrap();
    assert_eq!(public, expected_public);
    assert_eq!(private, expected_private);
    assert_eq!(public["currentCustomApiProviderId"], "two");
    assert_eq!(private["customApiEndpoint"]["currentProviderId"], "two");
    assert!(!serde_json::to_string(&public).unwrap().contains(EDITED_KEY));
    assert!(
        !serde_json::to_string(&public)
            .unwrap()
            .contains("privateExtra")
    );
}

#[test]
fn key_approval_uses_real_legacy_fold_and_replaces_rejected_array() {
    let (mut public, mut private) = key_fixture();
    let suffix = "ghijklmnopqrstuvwxyz";
    public["customApiKeyResponses"] = json!({
        "approved":["old", "old"],
        "rejected":[suffix, "keep", suffix],
        "legacyExtra":"pure helper replaces this object"
    });
    apply_provider_api_key(&mut public, &mut private, "one", EDITED_KEY).unwrap();
    assert_eq!(
        public["customApiKeyResponses"],
        json!({"approved":["old", suffix], "rejected":["keep"]})
    );
    let response_after_set = public["customApiKeyResponses"].clone();
    apply_provider_api_key(&mut public, &mut private, "one", "").unwrap();
    assert_eq!(public["customApiKeyResponses"], response_after_set);
}

#[test]
fn key_clear_removes_all_duplicate_private_keys_and_public_fallback_only() {
    let (mut public, mut private) = key_fixture();
    public["customApiProviders"][0]["apiKey"] = json!("synthetic-public-fallback");
    let duplicate = json!({"id":"one", "apiKey":"synthetic-duplicate", "extra":[1, 2]});
    private["customApiEndpoint"]["providers"]
        .as_array_mut()
        .unwrap()
        .push(duplicate);
    let mut expected_public = public.clone();
    expected_public["customApiProviders"][0]
        .as_object_mut()
        .unwrap()
        .remove("apiKey");
    let mut expected_private = private.clone();
    for row in expected_private["customApiEndpoint"]["providers"]
        .as_array_mut()
        .unwrap()
    {
        if row["id"] == "one" {
            row.as_object_mut().unwrap().remove("apiKey");
        }
    }
    apply_provider_api_key(&mut public, &mut private, "one", "").unwrap();
    assert_eq!(public, expected_public);
    assert_eq!(private, expected_private);
    assert!(merge(&public, &private).entries[0].api_key.is_none());
}

#[test]
fn key_set_public_only_target_keeps_effective_saved_models_and_raw_extras() {
    let mut public = json!({
        "customApiProviders":[{"id":"one", "name":"Raw name", "provider":"openai",
            "openaiCompatMode":"responses", "baseURL":"synthetic-base", "model":"m1",
            "savedModels":[" m1 ", "m2", "m1"], "extra":{"keep":[false, null]}}]
    });
    let mut private = json!({"account":7, "customApiEndpoint":{"endpointExtra":[1]}});
    let raw_public_rows = public["customApiProviders"].clone();
    let before = merge(&public, &private);
    let expected_effective = provider_json(&before.entries[0], false);
    apply_provider_api_key(&mut public, &mut private, "one", EDITED_KEY).unwrap();
    assert_eq!(public["customApiProviders"], raw_public_rows);
    assert!(public.get("currentCustomApiProviderId").is_none());
    assert!(
        private["customApiEndpoint"]
            .get("currentProviderId")
            .is_none()
    );
    assert_eq!(private["customApiEndpoint"]["endpointExtra"], json!([1]));
    assert_eq!(private["account"], 7);
    let after = merge(&public, &private);
    assert_eq!(provider_json(&after.entries[0], false), expected_effective);
    assert_eq!(after.entries[0].saved_models, vec!["m1", "m2"]);
    assert_eq!(after.entries[0].api_key.as_deref(), Some(EDITED_KEY));
    apply_provider_api_key(&mut public, &mut private, "one", "").unwrap();
    assert_eq!(
        provider_json(&merge(&public, &private).entries[0], false),
        expected_effective
    );
}

#[test]
fn key_edit_rejects_removed_or_index_targets_without_mutating_documents() {
    let (mut public, mut private) = key_fixture();
    public["customApiProviders"]
        .as_array_mut()
        .unwrap()
        .remove(0);
    private["customApiEndpoint"]["providers"]
        .as_array_mut()
        .unwrap()
        .remove(0);
    let expected_public = public.clone();
    let expected_private = private.clone();
    for id in ["one", "#1", "1", "", " two "] {
        for key in [EDITED_KEY, ""] {
            let error = apply_provider_api_key(&mut public, &mut private, id, key).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("unknown Codeness provider id: {id}")
            );
            assert_eq!(public, expected_public);
            assert_eq!(private, expected_private);
        }
    }
}

#[test]
fn key_edit_numeric_id_is_an_id_not_a_catalog_index() {
    let mut public = json!({"customApiProviders":[{"id":"other"}, {"id":"1"}]});
    let mut private = json!({"customApiEndpoint":{"providers":[{"id":"1", "extra":9}]}});
    apply_provider_api_key(&mut public, &mut private, "1", EDITED_KEY).unwrap();
    assert_eq!(
        private["customApiEndpoint"]["providers"][0]["apiKey"],
        EDITED_KEY
    );
    assert_eq!(private["customApiEndpoint"]["providers"][0]["extra"], 9);
    assert_eq!(
        public["customApiProviders"],
        json!([{"id":"other"}, {"id":"1"}])
    );
}

#[test]
fn key_edit_rejects_malformed_and_synthetic_inputs_without_defaulting_them_empty() {
    let valid_public = json!({"customApiProviders":[{"id":"one"}]});
    let valid_private = json!({"customApiEndpoint":{"providers":[{"id":"one"}]}});
    let cases = [
        (json!([]), valid_private.clone()),
        (json!({"customApiProviders":null}), valid_private.clone()),
        (json!({"customApiProviders":[42]}), valid_private.clone()),
        (json!({"customApiProviders":[{}]}), valid_private.clone()),
        (
            json!({"customApiProviders":[{"id":""}]}),
            valid_private.clone(),
        ),
        (
            json!({"customApiProviders":[{"id":" one "}]}),
            valid_private.clone(),
        ),
        (valid_public.clone(), json!({"customApiEndpoint":null})),
        (valid_public.clone(), json!({"customApiEndpoint":[]})),
        (
            valid_public.clone(),
            json!({"customApiEndpoint":{"providers":{}}}),
        ),
        (
            valid_public,
            json!({"customApiEndpoint":{"providers":[{}]}}),
        ),
        (
            json!({}),
            json!({"customApiEndpoint":{"apiKey":"synthetic-legacy-key"}}),
        ),
    ];
    for (mut public, mut private) in cases {
        let original_public = public.clone();
        let original_private = private.clone();
        assert!(apply_provider_api_key(&mut public, &mut private, "one", EDITED_KEY).is_err());
        assert_eq!(public, original_public);
        assert_eq!(private, original_private);
    }
}

#[test]
fn key_clear_private_only_target_does_not_create_missing_public_fields() {
    let mut public = json!({"rootExtra":true});
    let mut private = json!({"customApiEndpoint":{
        "currentProviderId":"one", "providers":[{"id":"one", "apiKey":EDITED_KEY}], "extra":7
    }});
    let original_public = public.clone();
    apply_provider_api_key(&mut public, &mut private, "one", "").unwrap();
    assert_eq!(public, original_public);
    assert_eq!(private["customApiEndpoint"]["extra"], 7);
    assert_eq!(
        private["customApiEndpoint"]["providers"],
        json!([{"id":"one"}])
    );
}

#[test]
fn key_edit_preserves_mismatched_selection_and_does_not_trim_the_key() {
    let (mut public, mut private) = key_fixture();
    private["customApiEndpoint"]["currentProviderId"] = json!("two");
    let key = "  synthetic-nonempty-key-with-spaces-abcdefghijklmnop  ";
    apply_provider_api_key(&mut public, &mut private, "one", key).unwrap();
    assert_eq!(public["currentCustomApiProviderId"], "one");
    assert_eq!(private["customApiEndpoint"]["currentProviderId"], "two");
    assert_eq!(private["customApiEndpoint"]["providers"][0]["apiKey"], key);
}

#[test]
fn key_shadow_rejects_conflicting_duplicate_models_before_mutation() {
    let mut public = json!({"customApiProviders":[
        {"id":"one", "savedModels":["first"], "extra":1},
        {"id":"one", "savedModels":["second"], "extra":2}
    ]});
    let mut private = json!({"account":"keep"});
    let expected_public = public.clone();
    let expected_private = private.clone();
    let error = apply_provider_api_key(&mut public, &mut private, "one", EDITED_KEY).unwrap_err();
    assert_eq!(
        error.to_string(),
        "cannot key-edit duplicate public provider ids with different savedModels"
    );
    assert_eq!(public, expected_public);
    assert_eq!(private, expected_private);
}

#[test]
fn key_approval_retains_legacy_short_key_semantics_not_a_secrecy_claim() {
    let (mut public, mut private) = key_fixture();
    let key = "synthetic-short";
    apply_provider_api_key(&mut public, &mut private, "one", key).unwrap();
    // The actual legacy helper uses last-20 even for a short key. This pins the
    // inherited approval policy; it does NOT certify public has no key material.
    assert_eq!(
        public["customApiKeyResponses"]["approved"],
        json!(["old", key])
    );
    assert!(public["customApiProviders"][0].get("apiKey").is_none());
}

// These exercise the production lookup leaves on decoded synthetic documents.
// They do not execute config.rs's native consumer, credential I/O or DPAPI.
#[test]
fn native_private_key_lookup_keeps_trim_colliding_ids_separate() {
    let credentials = json!({"customApiEndpoint": {
        "currentProviderId":"alice",
        "providers":[
            {"id":"alice", "apiKey":"synthetic-old-alice"},
            {"id":"alice", "apiKey":"synthetic-current-alice"},
            {"id":" alice ", "apiKey":"  synthetic-padded-alice  "}
        ]
    }});
    assert_eq!(
        private_key_for_provider(&credentials, "alice").as_deref(),
        Some("synthetic-current-alice")
    );
    // The inherited trim-based lookup demonstrates the original counterexample.
    assert_eq!(
        private_key_for_legacy_provider(&credentials, "alice").as_deref(),
        Some("  synthetic-padded-alice  ")
    );
    assert_eq!(
        private_key_for_provider(&credentials, " alice ").as_deref(),
        Some("  synthetic-padded-alice  ")
    );
    for absent in [" alice", "alice ", "ALICE", "unknown", "", " \t\u{2003}"] {
        assert_eq!(private_key_for_provider(&credentials, absent), None);
    }
}

#[test]
fn generated_native_ids_cannot_borrow_a_trim_equivalent_rows_key() {
    // Exhaustively combine ASCII/Unicode identities and whitespace affixes.
    // Case and Unicode normalization are intentionally not identity transforms.
    let bases = ["alice", "Alice", "用户", "é", "e\u{301}"];
    let affixes = ["", " ", "\t", "\r\n", "\u{a0}", "\u{2003}", "\u{3000}"];
    let mut rows = Vec::new();
    for base in bases {
        for prefix in affixes {
            for suffix in affixes {
                let id = format!("{prefix}{base}{suffix}");
                let key = format!("synthetic-identity-key-{}", rows.len());
                rows.push(json!({"id":id, "apiKey":key}));
            }
        }
    }
    for reverse in [false, true] {
        let mut ordered = rows.clone();
        if reverse {
            ordered.reverse();
        }
        let credentials = json!({"customApiEndpoint":{"providers":ordered}});
        let before = credentials.clone();
        for row in &rows {
            let id = row["id"].as_str().unwrap();
            assert_eq!(
                private_key_for_provider(&credentials, id).as_deref(),
                row["apiKey"].as_str(),
                "wrong credential for {id:?}, reverse={reverse}"
            );
        }
        assert_eq!(credentials, before);
    }
    for missing in &rows {
        let id = missing["id"].as_str().unwrap();
        let remaining: Vec<_> = rows
            .iter()
            .filter(|row| row["id"] != missing["id"])
            .cloned()
            .collect();
        let credentials = json!({"customApiEndpoint":{"providers":remaining}});
        assert_eq!(
            private_key_for_provider(&credentials, id),
            None,
            "missing {id:?} borrowed another identity's credential"
        );
    }
}

#[test]
fn native_private_key_lookup_does_not_fall_back_past_an_exact_last_row() {
    for last_key in [Value::Null, json!(""), json!(" \t"), json!(42)] {
        let credentials = json!({"customApiEndpoint":{"providers":[
            {"id":"alice", "apiKey":"synthetic-obsolete-key"},
            {"id":"alice", "apiKey":last_key},
            {"id":" alice ", "apiKey":"synthetic-other-account"}
        ]}});
        assert_eq!(private_key_for_provider(&credentials, "alice"), None);
    }
    let credentials = json!({"customApiEndpoint":{"providers":[
        {"id":null, "apiKey":"synthetic-null-id"},
        {"id":42, "apiKey":"synthetic-number-id"},
        {"id":" \t", "apiKey":"synthetic-blank-id"},
        {"apiKey":"synthetic-missing-id"},
        false
    ]}});
    for id in ["", " \t", "42", "missing"] {
        assert_eq!(private_key_for_provider(&credentials, id), None);
    }
}

#[test]
fn legacy_private_key_lookup_retains_normalized_id_semantics() {
    let credentials = json!({"customApiEndpoint":{"providers":[
        {"id":"alice", "apiKey":"synthetic-legacy-first"},
        {"id":" alice ", "apiKey":"synthetic-legacy-last"}
    ]}});
    for id in ["alice", " alice ", "\talice\u{2003}"] {
        assert_eq!(
            private_key_for_legacy_provider(&credentials, id).as_deref(),
            Some("synthetic-legacy-last")
        );
    }
    assert_eq!(private_key_for_legacy_provider(&credentials, " \t"), None);
    let single = json!({"customApiEndpoint":{"providers":[
        {"id":" alice ", "apiKey":"synthetic-legacy-key"}
    ]}});
    let catalog = merge(&json!({}), &single);
    assert_eq!(catalog.entries[0].id, "alice");
    assert_eq!(private_key_for_provider(&single, "alice"), None);
    assert_eq!(
        private_key_for_legacy_provider(&single, "alice").as_deref(),
        Some("synthetic-legacy-key")
    );
}

fn transaction_journal_fixture() -> ProviderTransactionJournal {
    ProviderTransactionJournal::new(
        Some(br#"{"public":"before"}"#),
        &json!({"public":"after"}),
        Some(br#"{"private":"before"}"#),
        &json!({"private":"after"}),
    )
    .unwrap()
}

#[test]
fn prepared_transaction_journal_removes_cleanly_or_restores_any_partial_commit() {
    let journal = transaction_journal_fixture();
    let public_before = journal.public_before.as_deref();
    let private_before = journal.private_before.as_deref();
    let public_after = journal.public_after.as_slice();
    let private_after = journal.private_after.as_slice();

    assert_eq!(
        journal
            .recovery_action(public_before, private_before)
            .unwrap(),
        ProviderTransactionRecovery::RemoveMarker
    );
    assert_eq!(
        journal
            .recovery_action(public_after.into(), private_before)
            .unwrap(),
        ProviderTransactionRecovery::RestoreBefore
    );
    assert_eq!(
        journal
            .recovery_action(public_before, private_after.into())
            .unwrap(),
        ProviderTransactionRecovery::RestoreBefore
    );
    assert_eq!(
        journal
            .recovery_action(public_after.into(), private_after.into())
            .unwrap(),
        ProviderTransactionRecovery::RestoreBefore
    );
}

#[test]
fn committed_transaction_journal_only_accepts_the_complete_after_state() {
    let mut journal = transaction_journal_fixture();
    journal.phase = ProviderTransactionPhase::Committed;
    assert_eq!(
        journal
            .recovery_action(
                Some(journal.public_after.as_slice()),
                Some(journal.private_after.as_slice()),
            )
            .unwrap(),
        ProviderTransactionRecovery::RemoveMarker
    );
    assert!(
        journal
            .recovery_action(
                journal.public_before.as_deref(),
                journal.private_before.as_deref(),
            )
            .is_err()
    );
}

#[test]
fn transaction_journal_refuses_unexpected_document_contents() {
    let journal = transaction_journal_fixture();
    let error = journal
        .recovery_action(
            Some(br#"{"public":"concurrent"}"#),
            journal.private_before.as_deref(),
        )
        .unwrap_err();
    assert!(error.to_string().contains("unexpected document contents"));
}

#[test]
fn prepared_transaction_journal_handles_absent_before_documents() {
    let journal = ProviderTransactionJournal::new(
        None,
        &json!({"public":"after"}),
        None,
        &json!({"private":"after"}),
    )
    .unwrap();
    assert_eq!(
        journal.recovery_action(None, None).unwrap(),
        ProviderTransactionRecovery::RemoveMarker
    );
    assert_eq!(
        journal
            .recovery_action(Some(journal.public_after.as_slice()), None)
            .unwrap(),
        ProviderTransactionRecovery::RestoreBefore
    );
    assert!(
        journal
            .recovery_action(None, Some(br#"{"private":"unknown"}"#))
            .is_err()
    );
}

#[test]
fn transaction_journal_rejects_unknown_versions_and_invalid_snapshots() {
    let mut unknown_version = transaction_journal_fixture();
    unknown_version.version += 1;
    let error = unknown_version
        .recovery_action(
            unknown_version.public_before.as_deref(),
            unknown_version.private_before.as_deref(),
        )
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("unsupported Codeness provider transaction journal version")
    );

    let mut invalid_json = transaction_journal_fixture();
    invalid_json.public_after = b"[]".to_vec();
    let error = invalid_json
        .recovery_action(
            invalid_json.public_before.as_deref(),
            invalid_json.private_before.as_deref(),
        )
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("public_after provider transaction snapshot must be a JSON object")
    );

    let mut invalid_shape = transaction_journal_fixture();
    invalid_shape.private_before = Some(b"not-json".to_vec());
    let error = invalid_shape
        .recovery_action(
            invalid_shape.public_before.as_deref(),
            invalid_shape.private_before.as_deref(),
        )
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("invalid private_before provider transaction snapshot")
    );
}

#[test]
fn transaction_journal_rejects_oversized_snapshots_before_recovery() {
    let mut journal = transaction_journal_fixture();
    journal.public_after =
        format!("{{\"padding\":\"{}\"}}", "x".repeat(4 * 1024 * 1024)).into_bytes();
    let error = journal
        .recovery_action(
            journal.public_before.as_deref(),
            journal.private_before.as_deref(),
        )
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Codeness provider transaction snapshot exceeded its size limit")
    );
}

#[test]
fn transaction_journal_rejects_oversized_encoded_journals() {
    let mut journal = transaction_journal_fixture();
    journal.public_after = serde_json::to_vec_pretty(&json!({"padding":""})).unwrap();
    let public_len = journal.public_after.len();
    let journal_overhead = serde_json::to_vec(&journal).unwrap().len() - public_len;
    let target_public_len = MAX_PROVIDER_TRANSACTION_BYTES as usize - journal_overhead + 1;
    let padding_len = target_public_len
        - serde_json::to_vec_pretty(&json!({"padding":""}))
            .unwrap()
            .len();
    journal.public_after =
        serde_json::to_vec_pretty(&json!({"padding":"x".repeat(padding_len)})).unwrap();
    assert!(journal.public_after.len() <= MAX_PROVIDER_TRANSACTION_BYTES as usize);
    assert!(serde_json::to_vec(&journal).unwrap().len() > MAX_PROVIDER_TRANSACTION_BYTES as usize);

    let error = journal.validate().unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Codeness provider transaction journal exceeded its size limit")
    );
}

#[test]
fn provider_document_lock_scope_is_reentrant_per_root() {
    let root = Path::new("synthetic-provider-root");
    let other = Path::new("other-provider-root");
    assert!(!provider_documents_locked(root));
    {
        let _outer = ProviderDocumentLockScope::enter(root);
        assert!(provider_documents_locked(root));
        assert!(!provider_documents_locked(other));
        {
            let _inner = ProviderDocumentLockScope::enter(root);
            assert!(provider_documents_locked(root));
        }
        assert!(provider_documents_locked(root));
    }
    assert!(!provider_documents_locked(root));
}

struct EphemeralTestDir(PathBuf);

impl EphemeralTestDir {
    fn new(prefix: &str) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("codeness-{prefix}-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create synthetic test dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for EphemeralTestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(windows)]
fn create_file_symlink(original: &Path, link: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_file(original, link)
}

#[cfg(unix)]
fn create_file_symlink(original: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(original, link)
}

#[cfg(windows)]
fn create_dir_symlink(original: &Path, link: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_dir(original, link)
}

#[cfg(unix)]
fn create_dir_symlink(original: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(original, link)
}

#[test]
fn first_write_failure_aborts_prepared_journal_and_does_not_wedge_subsequent_updates() {
    let journal_slot: RefCell<Option<ProviderTransactionJournal>> = RefCell::new(None);
    let public_doc: RefCell<Option<Vec<u8>>> =
        RefCell::new(Some(br#"{"currentCustomApiProviderId":"one"}"#.to_vec()));
    let private_doc: RefCell<Option<Vec<u8>>> = RefCell::new(Some(
        br#"{"customApiEndpoint":{"currentProviderId":"one"}}"#.to_vec(),
    ));
    let events: RefCell<Vec<&'static str>> = RefCell::new(Vec::new());

    let run_abort = |primary: anyhow::Error| -> anyhow::Error {
        events.borrow_mut().push("abort");
        let journal = journal_slot
            .borrow()
            .clone()
            .expect("Prepared journal must exist when abort runs");
        let action = journal
            .recovery_action(
                public_doc.borrow().as_deref(),
                private_doc.borrow().as_deref(),
            )
            .expect("abort recovery must match Prepared journal state");
        match action {
            ProviderTransactionRecovery::RemoveMarker => {
                *journal_slot.borrow_mut() = None;
            }
            ProviderTransactionRecovery::RestoreBefore => {
                *private_doc.borrow_mut() = journal.private_before.clone();
                *public_doc.borrow_mut() = journal.public_before.clone();
                *journal_slot.borrow_mut() = None;
            }
        }
        primary
    };

    let messages = || ProviderTransactionMessages {
        private_write_restored: "private failed; public restored",
        private_write_rollback_failed_prefix: "private failed; rollback failed",
        finish_context: Some("finish failed"),
    };

    // Case 1: First write fails before modifying `.claude.json`.
    let public_after = json!({"currentCustomApiProviderId": "two"});
    let private_after = json!({"customApiEndpoint": {"currentProviderId": "two"}});
    let err = commit_provider_transaction_with(
        || {
            if journal_slot.borrow().is_some() {
                bail!("an unrecovered Codeness provider transaction journal already exists");
            }
            let journal = ProviderTransactionJournal::new(
                public_doc.borrow().as_deref(),
                &public_after,
                private_doc.borrow().as_deref(),
                &private_after,
            )?;
            *journal_slot.borrow_mut() = Some(journal.clone());
            events.borrow_mut().push("begin");
            Ok(journal)
        },
        |stage| match stage {
            ProviderWriteStage::Public => {
                events.borrow_mut().push("write_public_err");
                bail!("synthetic first-write failure")
            }
            ProviderWriteStage::Private => {
                panic!("second document write must not run after first write fails")
            }
        },
        || panic!("rollback_public must not run on first-write failure"),
        |_| panic!("finish must not run on first-write failure"),
        run_abort,
        messages(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("synthetic first-write failure"));
    assert!(
        journal_slot.borrow().is_none(),
        "orphan Prepared journal must be removed on first-write failure"
    );
    assert_eq!(*events.borrow(), vec!["begin", "write_public_err", "abort"]);

    // Case 2: First write lands public_after then returns an error (e.g. post-rename fsync failure).
    events.borrow_mut().clear();
    let expected_public_before = public_doc.borrow().clone();
    let err = commit_provider_transaction_with(
        || {
            if journal_slot.borrow().is_some() {
                bail!("an unrecovered Codeness provider transaction journal already exists");
            }
            let journal = ProviderTransactionJournal::new(
                public_doc.borrow().as_deref(),
                &public_after,
                private_doc.borrow().as_deref(),
                &private_after,
            )?;
            *journal_slot.borrow_mut() = Some(journal.clone());
            Ok(journal)
        },
        |stage| match stage {
            ProviderWriteStage::Public => {
                *public_doc.borrow_mut() = Some(serde_json::to_vec_pretty(&public_after)?);
                bail!("synthetic post-write error")
            }
            ProviderWriteStage::Private => {
                panic!("second document write must not run after first write fails")
            }
        },
        || panic!("rollback_public must not run on first-write failure"),
        |_| panic!("finish must not run on first-write failure"),
        run_abort,
        messages(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("synthetic post-write error"));
    assert!(journal_slot.borrow().is_none());
    assert_eq!(*public_doc.borrow(), expected_public_before);

    // Subsequent transaction succeeds without any recovery wedge.
    commit_provider_transaction_with(
        || {
            if journal_slot.borrow().is_some() {
                bail!("an unrecovered Codeness provider transaction journal already exists");
            }
            let journal = ProviderTransactionJournal::new(
                public_doc.borrow().as_deref(),
                &public_after,
                private_doc.borrow().as_deref(),
                &private_after,
            )?;
            *journal_slot.borrow_mut() = Some(journal.clone());
            Ok(journal)
        },
        |stage| match stage {
            ProviderWriteStage::Public => {
                *public_doc.borrow_mut() = Some(serde_json::to_vec_pretty(&public_after)?);
                Ok(())
            }
            ProviderWriteStage::Private => {
                *private_doc.borrow_mut() = Some(serde_json::to_vec_pretty(&private_after)?);
                Ok(())
            }
        },
        || panic!("rollback must not run when writes succeed"),
        |mut journal| {
            journal.phase = ProviderTransactionPhase::Committed;
            *journal_slot.borrow_mut() = None;
            Ok(())
        },
        run_abort,
        messages(),
    )
    .expect("subsequent update must succeed after aborted first-write failure");
    assert!(journal_slot.borrow().is_none());
    assert_eq!(
        *public_doc.borrow(),
        Some(serde_json::to_vec_pretty(&public_after).unwrap())
    );
    assert_eq!(
        *private_doc.borrow(),
        Some(serde_json::to_vec_pretty(&private_after).unwrap())
    );
}

#[test]
fn private_write_failure_with_successful_public_rollback_aborts_with_restored_context() {
    let (public_before, private_before) = fixture();
    let journal = ProviderTransactionJournal::new(
        Some(&serde_json::to_vec(&public_before).unwrap()),
        &json!({"currentCustomApiProviderId":"two"}),
        Some(&serde_json::to_vec(&private_before).unwrap()),
        &json!({"customApiEndpoint":{"currentProviderId":"two"}}),
    )
    .unwrap();
    let events = RefCell::new(Vec::new());
    let finish_called = RefCell::new(false);
    let abort_context = RefCell::new(None::<String>);

    let error = commit_provider_transaction_with(
        || {
            events.borrow_mut().push("begin");
            Ok(journal)
        },
        |stage| {
            events.borrow_mut().push(match stage {
                ProviderWriteStage::Public => "write_public",
                ProviderWriteStage::Private => "write_private",
            });
            match stage {
                ProviderWriteStage::Public => Ok(()),
                ProviderWriteStage::Private => {
                    Err(anyhow::anyhow!("synthetic private write failure"))
                }
            }
        },
        || {
            events.borrow_mut().push("rollback_public");
            Ok(())
        },
        |_| {
            *finish_called.borrow_mut() = true;
            Ok(())
        },
        |error| {
            events.borrow_mut().push("abort");
            *abort_context.borrow_mut() = Some(format!("{error:#}"));
            error
        },
        ProviderTransactionMessages {
            private_write_restored: "private write failed; public document restored",
            private_write_rollback_failed_prefix: "rollback failed; journal retained",
            finish_context: Some("finish failed"),
        },
    )
    .unwrap_err();

    assert!(format!("{error:#}").contains("synthetic private write failure"));
    assert!(
        abort_context.borrow().as_deref().is_some_and(
            |context| context.contains("private write failed; public document restored")
        )
    );
    assert!(!*finish_called.borrow());
    assert_eq!(
        *events.borrow(),
        vec![
            "begin",
            "write_public",
            "write_private",
            "rollback_public",
            "abort"
        ]
    );
}

#[test]
fn private_write_failure_rolls_back_public_and_retains_journal_when_rollback_fails() {
    let (public_before, private_before) = fixture();
    let journal = ProviderTransactionJournal::new(
        Some(&serde_json::to_vec(&public_before).unwrap()),
        &json!({"currentCustomApiProviderId":"two"}),
        Some(&serde_json::to_vec(&private_before).unwrap()),
        &json!({"customApiEndpoint":{"currentProviderId":"two"}}),
    )
    .unwrap();
    let finish_called = RefCell::new(false);
    let abort_called = RefCell::new(false);
    let error = commit_provider_transaction_with(
        || Ok(journal),
        |stage| match stage {
            ProviderWriteStage::Public => Ok(()),
            ProviderWriteStage::Private => Err(anyhow::anyhow!("synthetic private write failure")),
        },
        || Err(anyhow::anyhow!("synthetic rollback failure")),
        |_| {
            *finish_called.borrow_mut() = true;
            Ok(())
        },
        |error| {
            *abort_called.borrow_mut() = true;
            error
        },
        ProviderTransactionMessages {
            private_write_restored: "public restored",
            private_write_rollback_failed_prefix: "rollback failed; journal retained",
            finish_context: None,
        },
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("rollback failed; journal retained"));
    assert!(!*finish_called.borrow());
    assert!(!*abort_called.borrow());
}

#[test]
fn finish_failure_is_aborted_after_both_document_writes() {
    let journal = ProviderTransactionJournal::new(
        None,
        &json!({"currentCustomApiProviderId":"two"}),
        None,
        &json!({"customApiEndpoint":{"currentProviderId":"two"}}),
    )
    .unwrap();
    let writes = RefCell::new(Vec::new());
    let abort_called = RefCell::new(false);
    let error = commit_provider_transaction_with(
        || Ok(journal),
        |stage| {
            writes.borrow_mut().push(stage);
            Ok(())
        },
        || panic!("rollback must not run after both writes"),
        |_| Err(anyhow::anyhow!("synthetic finish failure")),
        |error| {
            *abort_called.borrow_mut() = true;
            error
        },
        ProviderTransactionMessages {
            private_write_restored: "unused",
            private_write_rollback_failed_prefix: "unused",
            finish_context: Some("finish failed"),
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("finish failed"));
    assert!(*abort_called.borrow());
    assert_eq!(
        *writes.borrow(),
        vec![ProviderWriteStage::Public, ProviderWriteStage::Private]
    );
}

#[test]
fn pending_journal_guard_detects_claude_json_and_ignores_non_provider_files() {
    let dir = EphemeralTestDir::new("pending-journal-guard");
    let root = dir.path();
    let claude_json = root.join(".claude.json");
    let other_json = root.join("config.json");
    let missing_dir_file = root.join("not-created-yet").join(".claude.json");
    let journal_path = provider_transaction_path(root);

    // Fast path: no journal present -> both recovery probe and post-lock guard succeed
    // without touching any lock or I/O stubs.
    recover_pending_provider_transaction_if_present(&claude_json).unwrap();
    recover_pending_provider_transaction_if_present(&other_json).unwrap();
    recover_pending_provider_transaction_if_present(&missing_dir_file).unwrap();
    ensure_no_pending_provider_transaction_under_public_lock(&claude_json).unwrap();
    ensure_no_pending_provider_transaction_under_public_lock(&other_json).unwrap();
    ensure_no_pending_provider_transaction_under_public_lock(&missing_dir_file).unwrap();

    // Seed a pending journal marker in `root`.
    fs::write(&journal_path, b"{}").unwrap();
    assert_eq!(
        provider_root_for_public_file(&claude_json).unwrap(),
        Some(fs::canonicalize(root).unwrap())
    );
    assert_eq!(provider_root_for_public_file(&other_json).unwrap(), None);
    assert!(has_pending_provider_transaction(root).unwrap());

    // Under-lock guard must fail closed for `.claude.json` while a journal exists,
    // without blocking unrelated config files.
    let err = ensure_no_pending_provider_transaction_under_public_lock(&claude_json).unwrap_err();
    assert!(
        err.to_string()
            .contains("pending Codeness provider transaction journal appeared")
    );
    ensure_no_pending_provider_transaction_under_public_lock(&other_json).unwrap();

    // Removing the journal clears the guard cleanly.
    fs::remove_file(&journal_path).unwrap();
    ensure_no_pending_provider_transaction_under_public_lock(&claude_json).unwrap();
}

#[test]
fn multi_hop_and_symlinked_root_lock_keys_and_reentrancy_are_normalized() {
    let dir = EphemeralTestDir::new("symlink-lock-key");
    let real_root = dir.path().join("real-root");
    let nested = real_root.join("sub");
    fs::create_dir_all(&nested).unwrap();

    let canonical_claude = real_root.join(".claude.json");
    let dotted_root = nested.join("..");
    let dotted_claude = dotted_root.join(".claude.json");

    // Parent path aliases (`..`) must normalize to the exact same lock key and
    // re-entrancy entry in `PROVIDER_DOCUMENT_LOCKED_ROOTS`.
    assert_eq!(
        provider_lock_key(&canonical_claude).unwrap(),
        provider_lock_key(&dotted_claude).unwrap()
    );
    {
        let _scope = ProviderDocumentLockScope::enter(&real_root);
        assert!(provider_documents_locked(&real_root));
        assert!(provider_documents_locked(&dotted_root));
    }
    assert!(!provider_documents_locked(&real_root));

    // Multi-hop directory and file symlinks (including dangling chains and cycle detection).
    let dir_link1 = dir.path().join("dir-link-1");
    let dir_link2 = dir.path().join("dir-link-2");
    match create_dir_symlink(&real_root, &dir_link1) {
        Ok(()) => {
            create_dir_symlink(&dir_link1, &dir_link2).unwrap();
            assert_eq!(
                provider_lock_key(&canonical_claude).unwrap(),
                provider_lock_key(&dir_link2.join(".claude.json")).unwrap()
            );
            assert_eq!(
                provider_root_for_public_file(&dir_link2.join(".claude.json")).unwrap(),
                Some(fs::canonicalize(&real_root).unwrap())
            );
            {
                let _scope = ProviderDocumentLockScope::enter(&dir_link2);
                assert!(provider_documents_locked(&real_root));
                assert!(provider_documents_locked(&dir_link1));
                assert!(provider_documents_locked(&dir_link2));
            }
            assert!(!provider_documents_locked(&real_root));
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {}
        Err(error) => panic!("unexpected dir symlink failure: {error}"),
    }

    // Multi-hop file symlink chain (dangling leaf: file_link2 -> file_link1 -> real_root/.claude.json).
    let file_link1 = dir.path().join("file-link-1.json");
    let file_link2 = dir.path().join("file-link-2.json");
    match create_file_symlink(&canonical_claude, &file_link1) {
        Ok(()) => {
            create_file_symlink(&file_link1, &file_link2).unwrap();
            assert_eq!(
                provider_lock_key(&file_link2).unwrap(),
                provider_lock_key(&canonical_claude).unwrap()
            );
            assert_eq!(
                provider_root_for_public_file(&file_link2).unwrap(),
                Some(fs::canonicalize(&real_root).unwrap())
            );

            // Symlink cycle must fail closed instead of looping or silently falling back.
            let loop_a = dir.path().join("loop-a.json");
            let loop_b = dir.path().join("loop-b.json");
            create_file_symlink(&loop_b, &loop_a).unwrap();
            create_file_symlink(&loop_a, &loop_b).unwrap();
            let err = provider_lock_key(&loop_a).unwrap_err();
            assert!(err.to_string().contains("too many symbolic links"));
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {}
        Err(error) => panic!("unexpected file symlink failure: {error}"),
    }
}
