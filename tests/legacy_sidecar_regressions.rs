use super::*;
use serde_json::json;

// Pure edits of synthetic decoded documents, using the production merge leaf.
// These tests do not claim filesystem locking, encryption or commit coverage.

#[test]
fn preserves_unrelated_top_level_and_endpoint_fields() {
    let mut document = json!({
        "account": {"access_token": "synthetic-account", "future": [1, null]},
        "oauth": {"refresh": "synthetic-refresh"},
        "future-top-level": {"keep": true},
        "customApiEndpoint": {
            "currentProviderId": "keep-selection",
            "future-endpoint": {"nested": [false, 42]},
            "providers": [{"id": "old", "apiKey": "synthetic-old"}]
        }
    });
    let before = document.clone();
    replace_providers(
        &mut document,
        &[json!({"id": "new", "apiKey": "synthetic-new"})],
    )
    .unwrap();
    let mut expected = before;
    expected["customApiEndpoint"]["providers"] = json!([{"id": "new", "apiKey": "synthetic-new"}]);
    assert_eq!(document, expected);
}

#[test]
fn replaces_the_list_in_input_order_without_merging_or_deduplicating_ids() {
    let mut document = json!({"customApiEndpoint": {"providers": [
        {"id": "same", "apiKey": "synthetic-old", "old-field": true},
        {"id": "not-imported", "apiKey": "synthetic-remove"}
    ]}});
    let entries = [
        json!({"id": "second", "apiKey": "synthetic-2"}),
        json!({"id": "same", "apiKey": "synthetic-first"}),
        json!({"id": "same", "apiKey": "synthetic-last"}),
    ];
    replace_providers(&mut document, &entries).unwrap();
    assert_eq!(document["customApiEndpoint"]["providers"], json!(entries));
}

#[test]
fn projects_only_id_and_api_key_without_changing_existing_input_semantics() {
    let mut document = json!({});
    let entries = [
        json!({"id": "one", "apiKey": "synthetic", "name": "omit",
               "baseURL": "https://example.invalid", "apiKeyHelper": "omit",
               "primaryApiKey": "synthetic-do-not-copy", "extra": true}),
        json!({"apiKey": "synthetic-no-id"}),
        json!({"id": null, "apiKey": 7}),
        json!(false),
    ];
    let originals = entries.clone();
    replace_providers(&mut document, &entries).unwrap();
    assert_eq!(
        document,
        json!({"customApiEndpoint": {"providers": [
            {"id": "one", "apiKey": "synthetic"},
            {"apiKey": "synthetic-no-id"},
            {"id": null, "apiKey": 7},
            {}
        ]}})
    );
    assert_eq!(entries, originals);
}

#[test]
fn absent_endpoint_is_created_without_replacing_the_other_fields() {
    let mut document = json!({"account": {"keep": "synthetic"}, "custom": null});
    replace_providers(&mut document, &[json!({"id": "one"})]).unwrap();
    assert_eq!(
        document,
        json!({
            "account": {"keep": "synthetic"}, "custom": null,
            "customApiEndpoint": {"providers": [{"id": "one"}]}
        })
    );
}

#[test]
fn empty_import_explicitly_clears_providers_but_not_the_document_or_endpoint() {
    let mut document = json!({
        "account": {"keep": "synthetic"},
        "customApiEndpoint": {"keep": {"x": 1}, "providers": [
            {"id": "old", "apiKey": "synthetic-old"}
        ]}
    });
    replace_providers(&mut document, &[]).unwrap();
    assert_eq!(
        document,
        json!({
            "account": {"keep": "synthetic"},
            "customApiEndpoint": {"keep": {"x": 1}, "providers": []}
        })
    );
}

#[test]
fn empty_import_into_an_absent_endpoint_still_installs_an_empty_list() {
    for mut document in [json!({}), json!({"account": "synthetic"})] {
        let mut expected = document.clone();
        expected["customApiEndpoint"] = json!({"providers": []});
        replace_providers(&mut document, &[]).unwrap();
        assert_eq!(document, expected);
    }
}

#[test]
fn identical_projected_list_is_a_no_op_and_does_not_reorder_fields() {
    let entries = [json!({"id": "one", "apiKey": "synthetic", "name": "ignored"})];
    let mut document = json!({
        "first": {"keep": true},
        "customApiEndpoint": {
            "before": 1,
            "providers": [{"id": "one", "apiKey": "synthetic"}],
            "after": 2
        },
        "last": [null, 3]
    });
    let before = document.clone();
    let serialized = serde_json::to_vec(&document).unwrap();
    replace_providers(&mut document, &entries).unwrap();
    assert_eq!(document, before);
    assert_eq!(serde_json::to_vec(&document).unwrap(), serialized);
}

#[test]
fn already_empty_list_remains_a_no_op() {
    let mut document = json!({"keep": true, "customApiEndpoint": {"providers": [], "x": 1}});
    let before = document.clone();
    replace_providers(&mut document, &[]).unwrap();
    assert_eq!(document, before);
}

#[test]
fn non_object_root_fails_without_mutating_even_for_empty_import() {
    for original in [
        json!(null),
        json!(false),
        json!(42),
        json!("synthetic"),
        json!([]),
    ] {
        for entries in [vec![], vec![json!({"id": "new", "apiKey": "synthetic"})]] {
            let mut document = original.clone();
            let error = replace_providers(&mut document, &entries).unwrap_err();
            assert_eq!(
                error.to_string(),
                "private credential document must be a JSON object"
            );
            assert_eq!(document, original);
        }
    }
}

#[test]
fn non_object_existing_endpoint_fails_closed_without_leaking_contents() {
    for endpoint in [
        json!(null),
        json!(true),
        json!(3),
        json!("synthetic-private"),
        json!([]),
    ] {
        for entries in [vec![], vec![json!({"id": "new", "apiKey": "synthetic"})]] {
            let mut document = json!({"account": "synthetic-keep", "customApiEndpoint": endpoint});
            let before = document.clone();
            let error = replace_providers(&mut document, &entries).unwrap_err();
            assert_eq!(
                error.to_string(),
                "private credential customApiEndpoint must be a JSON object"
            );
            assert_eq!(document, before);
        }
    }
}

#[test]
fn only_the_owned_providers_field_is_replaced_even_when_its_old_shape_is_bad() {
    for providers in [json!(null), json!(false), json!(42), json!({"old": true})] {
        let mut document = json!({"customApiEndpoint": {"providers": providers, "keep": 1}});
        replace_providers(&mut document, &[json!({"id": "new"})]).unwrap();
        assert_eq!(
            document,
            json!({"customApiEndpoint": {
                "providers": [{"id": "new"}], "keep": 1
            }})
        );
    }
}
