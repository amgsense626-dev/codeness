"""Historical pre-rebrand migration checks for sealed snapshots; not a current-suite gate."""

import argparse
import hashlib
import json
from pathlib import Path
import re

from check_source_wiring import functions


ROOT = Path(__file__).resolve().parents[2]
OLD_ROUTE = '''    let global_path = root.join(match catalog.backend {
        config::ProviderCatalogBackend::Doge => ".claude.json",
        config::ProviderCatalogBackend::Native => "config.json",
    });
'''
NEW_ROUTE = '''    if catalog.backend == config::ProviderCatalogBackend::Doge {
        return config::update_doge_provider_api_key(&root, provider_id, api_key);
    }
'''
OLD_NESTED = '''        if catalog.backend == config::ProviderCatalogBackend::Doge {
            // Fold approval metadata against the locked current global document,
            // not the snapshot captured before the credential editor opened.
            config::update_global_config(
                &global_path,
                &config::default_global_config(),
                Some(&root.join("backups")),
                |global| {
                    let persisted = custom_api_storage::persist_custom_api_providers(&next, global);
                    config::merge_settings(global, &persisted.public_patch);
                    Ok(())
                },
            )?;
        }
'''
BRIDGE = "pub(crate) use doge_config::update_provider_api_key as update_doge_provider_api_key;\n"
PURE_IMPORT = '''// The approval decision is the actual production pure module, not a copy or a
// simulated success. Its normalized provider output is not our commit input.
#[path = "../../rust/custom_api_storage.rs"]
mod custom_api_storage;

'''


def check(baseline_path):
    baseline = json.loads(baseline_path.read_text(encoding="utf-8"))
    old_bytes = {}
    checks = []

    def require(label, condition):
        if not condition:
            raise AssertionError(label)
        checks.append(label)

    for name, info in baseline["files"].items():
        data = (baseline_path.parent / info["snapshot"]).read_bytes()
        require(name + "_before_bytes_match", (
            len(data) == info["bytes"]
            and hashlib.sha256(data).hexdigest() == info["sha256"]
        ))
        old_bytes[name] = data
    for name, sha in baseline["protected_sources"].items():
        require(name + "_frozen_unchanged", hashlib.sha256((ROOT / name).read_bytes()).hexdigest() == sha)
    for name, sha in baseline["old_sealed_evidence"].items():
        require(name + "_old_evidence_unchanged", hashlib.sha256((ROOT / name).read_bytes()).hexdigest() == sha)

    current = {name: (ROOT / name).read_bytes() for name in old_bytes}
    before_main = old_bytes["rust/main.rs"].decode("utf-8")
    caller = re.search(r"^fn persist_provider_api_key\(.*?^}", before_main, re.M | re.S)[0]
    require("main_before_hunks_are_in_keyeditor_only", (
        caller.count(OLD_ROUTE) == caller.count(OLD_NESTED) == 1
        and before_main.count(OLD_ROUTE) == before_main.count(OLD_NESTED) == 1
    ))
    expected_main = before_main.replace(OLD_ROUTE, NEW_ROUTE, 1).replace(OLD_NESTED, "", 1)
    require("main_exactly_two_authorized_hunks_native_tail_inherited", (
        current["rust/main.rs"] == expected_main.encode("utf-8")
    ))
    expected_config = old_bytes["rust/config.rs"].replace(
        b"mod doge_config;\n", b"mod doge_config;\n" + BRIDGE.encode("utf-8"), 1
    )
    require("config_exactly_one_visible_bridge_line", current["rust/config.rs"] == expected_config)
    expected_harness = old_bytes["tests/doge-transaction/harness.rs"].replace(
        b"mod api {", PURE_IMPORT.encode("utf-8") + b"mod api {", 1
    )
    require("harness_only_adds_real_production_pure_module", (
        current["tests/doge-transaction/harness.rs"] == expected_harness
    ))
    require("regressions_preserve_all_inherited_source_prefix", (
        current["tests/doge_transaction_regressions.rs"].startswith(
            old_bytes["tests/doge_transaction_regressions.rs"]
        )
    ))

    before_doge = old_bytes["rust/doge_config.rs"].decode("utf-8")
    doge = current["rust/doge_config.rs"].decode("utf-8")
    old_funcs, new_funcs = functions(before_doge), functions(doge)
    for name, info in old_funcs.items():
        require(name + "_inherited_signature_and_body_unchanged", (
            new_funcs[name]["signature"] == info["signature"]
            and new_funcs[name]["body"] == info["body"]
        ))
    require("only_four_new_doge_functions", set(new_funcs) - set(old_funcs) == {
        "update_provider_api_key", "update_provider_api_key_unlocked",
        "key_edit_rows", "apply_provider_api_key",
    })
    wrapper = new_funcs["update_provider_api_key"]["body"]
    require("key_entry_delegates_only_inside_existing_double_lock", (
        "with_provider_documents_locked(root, || {" in wrapper
        and "update_provider_api_key_unlocked(root, id, api_key)" in wrapper
        and "read_all(" not in wrapper
        and "selection_document(" not in wrapper
    ))
    inner = new_funcs["update_provider_api_key_unlocked"]["body"]
    require("raw_reads_and_patch_precede_both_commits_and_compensation", (
        inner.index("selection_document(&global_path)?")
        < inner.index("secure_document(&secure_path)?")
        < inner.index("apply_provider_api_key(&mut global, &mut secure, id, api_key)?")
        < inner.index("write_json_atomic(&global_path, &global, false)?")
        < inner.index("write_json_atomic(&secure_path, &secure, true)")
        < inner.index("rollback_public_document_unlocked(&global_path, global_original.as_deref())")
    ))
    require("new_code_does_not_call_locking_updaters", all(
        token not in new_funcs[name]["body"]
        for name in set(new_funcs) - set(old_funcs)
        for token in ["update_private_credential_document(", "update_global_config(", "config_transaction::update("]
    ))
    rows = new_funcs["key_edit_rows"]["body"]
    require("raw_rows_validate_array_object_and_stable_exact_ids", (
        ".as_array()" in rows and ".as_object()" in rows
        and ".and_then(Value::as_str)" in rows
        and "!id.is_empty() && id.trim() == *id" in rows
        and "unwrap_or_default" not in rows
    ))
    apply = new_funcs["apply_provider_api_key"]["body"]
    require("both_raw_lists_checked_before_unknown_id_error_and_any_mutation", (
        apply.index("key_edit_rows(global_object.get(")
        < apply.index('"customApiEndpoint.providers"')
        < apply.index("public_target.is_empty() && !private_target_exists")
        < apply.index(".get_mut(\"customApiProviders\")")
    ))
    require("exact_id_not_index_or_old_catalog_target", (
        'row.get("id").and_then(Value::as_str) == Some(id)' in apply
        and "resolve_provider(" not in apply
    ))
    require("key_patch_never_commits_typed_projection_or_pure_generated_documents", all(
        token not in apply for token in [
            "provider_json(", "persist_providers_", "apply_provider_list(",
            "approval.secure_document", 'approval.public_patch.get("customApiProviders")',
        ]
    ))
    require("key_patch_does_not_write_selection_fields", (
        "currentCustomApiProviderId" not in apply
        and '.insert("currentProviderId"' not in apply
        and '["currentProviderId"] =' not in apply
    ))
    require("public_target_key_removed_without_replacing_raw_rows", (
        '.get_mut("customApiProviders")' in apply
        and 'row.as_object_mut().expect("validated object").remove("apiKey")' in apply
        and 'global["customApiProviders"] =' not in apply
    ))
    require("public_only_shadow_carries_saved_models_and_rejects_conflict", (
        'saved_models(&public_target[0]["savedModels"])' in apply
        and 'saved_models(&row["savedModels"]) != models' in apply
        and '"apiKey": api_key, "savedModels": models' in apply
    ))
    require("approval_uses_actual_pure_helper_only_response_patch_is_applied", (
        "let catalog = merge(global, secure)" in apply
        and "if let Some(current) = catalog.current()" in apply
        and "crate::custom_api_storage::persist_custom_api_providers(&next, global)" in apply
        and 'approval.public_patch.get("customApiKeyResponses")' in apply
        and '.insert("customApiKeyResponses".into(), responses.clone())' in apply
    ))
    regressions = current["tests/doge_transaction_regressions.rs"].decode("utf-8")
    return {
        "scope": "static source/byte checks only, not Rust parsing/typecheck or transaction behavior",
        "checks_passed": len(checks),
        "checks": checks,
        "candidate_hashes": {name: hashlib.sha256(data).hexdigest() for name, data in current.items()},
        "pure_rust_tests_authored_total_not_run_round2": regressions.count("#[test]"),
        "pure_rust_tests_added_not_run": regressions.count("#[test]") - old_bytes[
            "tests/doge_transaction_regressions.rs"
        ].decode("utf-8").count("#[test]"),
        "rust_commands_executed": [],
        "full_mock_executed": False,
        "dynamic_acceptance": "BLOCKED / NOT RUN",
    }


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", type=Path, required=True)
    args = parser.parse_args()
    print(json.dumps(check(args.baseline), indent=2))
