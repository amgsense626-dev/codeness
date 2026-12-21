"""Read-only source-shape checks; never executes Rust or touches config data."""

import argparse
import hashlib
import json
from pathlib import Path
import re


ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "rust/codeness_config.rs"
HEAD = re.compile(r"^(?:pub(?:\([^)]*\))? )?fn (\w+)\b", re.MULTILINE)
# Narrow lexer for this module's function bodies, not a Rust parser. In
# particular this does not claim support for arbitrary raw strings/macros.
TOKENS = re.compile(r'//[^\n]*|/\*.*?\*/|"(?:\\.|[^"\\])*"|[{}]', re.DOTALL)
TRIVIA = re.compile(r'//[^\n]*|/\*.*?\*/|"(?:\\.|[^"\\])*"', re.DOTALL)


def functions(source):
    result = {}
    for head in HEAD.finditer(source):
        opening = source.index("{", head.end())
        depth = 0
        for token in TOKENS.finditer(source, opening):
            if token[0] == "{":
                depth += 1
            elif token[0] == "}":
                depth -= 1
                if depth == 0:
                    result[head[1]] = {
                        "signature": source[head.start():opening].strip(),
                        "body": source[opening + 1:token.start()],
                        "line": source.count("\n", 0, head.start()) + 1,
                    }
                    break
        else:
            raise AssertionError(f"unterminated function: {head[1]}")
    return result


def compact(text):
    return re.sub(r"\s+", " ", text).strip()


def check(source, before=None):
    funcs = functions(source)
    checks = []

    def require(label, condition):
        if not condition:
            raise AssertionError(label)
        checks.append(label)

    def body(name):
        return funcs[name]["body"]

    def callers(name):
        pattern = re.compile(r"\b" + re.escape(name) + r"\s*\(")
        return {
            caller for caller, item in funcs.items()
            if pattern.search(TRIVIA.sub("", item["body"]))
        }

    mutations = [
        "upsert_custom_api_provider", "add_provider", "rename_provider",
        "remove_provider", "set_provider", "try_update_saved_model",
    ]
    key_mutations = ["update_provider_api_key"]
    inners = {name + "_unlocked" for name in mutations}
    boundary = body("with_provider_documents_locked")
    private = 'crate::config::with_document_lock(&root.join(".credentials.json"), || {'
    public = 'crate::config::with_document_lock(&root.join(".claude.json"), || {'
    recovery_entry = "recover_pending_provider_transaction_if_present"
    require("private_then_public_then_recovery_then_action", (
        boundary.count("crate::config::with_document_lock(") == 2
        and boundary.index(private) < boundary.index(public)
        < boundary.rindex("checked_provider_lock_keys(root)?")
        < boundary.index("ProviderDocumentLockScope::enter(root)")
        < boundary.index("recover_provider_transaction_unlocked(root)?")
        < boundary.index("action()")
    ))
    require("preflight_and_both_post_acquisition_key_checks", (
        boundary.count("checked_provider_lock_keys(root)?") == 3
        and boundary.index("checked_provider_lock_keys(root)?") < boundary.index(private)
        and boundary.count("!= keys") == 2
    ))
    require("missing_root_prepared_before_key_resolution", (
        boundary.index("fs::create_dir_all(root)?")
        < boundary.index("checked_provider_lock_keys(root)?")
    ))
    require("selection_public_entry_uses_preserved_writer_wrapper", (
        compact(body("select_provider"))
        == "select_provider_with_writer(root, id, write_json_atomic)"
    ))
    for wrapper in ["select_provider_with_writer"] + mutations + key_mutations:
        require(wrapper + "_locks_before_catalog_io", (
            body(wrapper).count("with_provider_documents_locked(root,") == 1
            and "read_all(" not in body(wrapper)
            and "selection_document(" not in body(wrapper)
            and "secure_document(" not in body(wrapper)
            and "secure_document_with_original(" not in body(wrapper)
        ))
    require("only_mutation_wrappers_and_recovery_enter_boundary_directly", (
        callers("with_provider_documents_locked")
        == {"select_provider_with_writer", *mutations, *key_mutations, recovery_entry}
    ))
    require("read_macro_delegates_to_boundary_for_catalog_and_credentials", (
        "with_provider_documents_locked($root, $action)" in TRIVIA.sub("", source)
        and callers("with_provider_documents_for_read!")
        == {"read_all", "read_secure_json_with_recovery"}
    ))
    recovery = body(recovery_entry)
    require("pending_recovery_reuses_held_locks_or_enters_boundary", (
        recovery.index("if !has_pending_provider_transaction(&root)?")
        < recovery.index("if provider_documents_locked(&root)")
        < recovery.index("return recover_provider_transaction_unlocked(&root)")
        < recovery.index("with_provider_documents_locked(&root, || Ok(()))")
        and callers("recover_provider_transaction_unlocked")
        == {recovery_entry, "with_provider_documents_locked", "abort_provider_transaction"}
    ))
    for entry in mutations:
        inner = entry + "_unlocked"
        require(inner + "_is_private_single_wrapper_target", (
            funcs[inner]["signature"].startswith("fn ")
            and callers(inner) == {entry}
        ))
        require(inner + "_reads_before_persist", (
            body(inner).count("read_all(root)?") == 1
            and body(inner).index("read_all(root)?")
            < body(inner).index("persist_providers_unlocked(root, &providers)")
        ))
    for entry in key_mutations:
        inner = entry + "_unlocked"
        require(inner + "_is_private_single_wrapper_target", (
            funcs[inner]["signature"].startswith("fn ")
            and callers(inner) == {entry}
        ))
    require("persist_only_reachable_from_six_locked_crud_inners", (
        callers("persist_providers_unlocked") == inners
    ))
    require("selection_inner_only_reachable_from_locked_writer_wrapper", (
        callers("select_provider_unlocked_with_writer") == {"select_provider_with_writer"}
    ))
    selection = body("select_provider_unlocked_with_writer")
    require("selection_catalog_before_validation_snapshot_and_commit", (
        selection.index("read_all(root)?")
        < selection.index("catalog.entries.iter().any(")
        < selection.index("selection_document(&global_path)?")
        < selection.index("commit_provider_transaction_with(")
    ))
    writers = {
        "select_provider_unlocked_with_writer": "write",
        "persist_providers_unlocked": "write_json_atomic",
        "update_provider_api_key_unlocked": "write_json_atomic",
    }
    for inner, writer in writers.items():
        text = compact(TRIVIA.sub("", body(inner)))
        require(inner + "_binds_journal_and_document_callbacks", (
            text.index("selection_document(&global_path)?")
            < text.index("secure_document_with_original(&secure_path)?")
            < text.index("commit_provider_transaction_with(")
            < text.index("begin_provider_transaction( root, global_original.as_deref(), &global, "
                         "private_original.as_deref(), &secure,")
            < text.index(f"ProviderWriteStage::Public => {writer}(&global_path, &global, false)")
            < text.index(f"ProviderWriteStage::Private => {writer}(&secure_path, &secure, true)")
            < text.index("|| rollback_public_document_unlocked(&global_path, global_original.as_deref())")
            < text.index("|journal| finish_provider_transaction(root, journal)")
            < text.index("|error| abort_provider_transaction(root, error)")
        ))
    for helper in ["commit_provider_transaction_with", "rollback_public_document_unlocked",
                   "finish_provider_transaction", "abort_provider_transaction"]:
        require(helper + "_only_called_by_all_commit_inners", callers(helper) == set(writers))
    require("journal_begin_only_by_commit_inners_and_test_fixture", (
        callers("begin_provider_transaction") == {*writers, "write_prepared_provider_transaction_for_test"}
        and "#[cfg(test)]\npub(super) fn write_prepared_provider_transaction_for_test(" in source
    ))
    commit = TRIVIA.sub("", body("commit_provider_transaction_with"))
    require("begin_then_public_then_private_with_rollback_then_finish", (
        commit.index("let journal = begin()?")
        < commit.index("if let Err(error) = write_stage(ProviderWriteStage::Public)")
        < commit.index("return Err(abort(error))")
        < commit.index("if let Err(error) = write_stage(ProviderWriteStage::Private)")
        < commit.index("return match rollback_public()")
        < commit.index("Ok(()) => Err(abort(error.context(messages.private_write_restored)))")
        < commit.index("if let Err(error) = finish(journal)")
        < commit.rindex("return Err(abort(error))")
    ))
    finish = body("finish_provider_transaction")
    require("journal_commit_written_before_removal", (
        callers("write_provider_transaction") == {"begin_provider_transaction", "finish_provider_transaction"}
        and callers("remove_provider_transaction")
        == {"finish_provider_transaction", "recover_provider_transaction_unlocked"}
        and finish.index("journal.phase = ProviderTransactionPhase::Committed")
        < finish.index("write_provider_transaction(&path, &journal)?")
        < finish.index("remove_provider_transaction(&path)")
    ))
    rollback = body("rollback_public_document_unlocked")
    require("compensation_uses_nonlocking_byte_writer_or_remove", (
        "write_bytes_atomic(path, contents, false)" in rollback
        and "fs::remove_file(path).map_err(anyhow::Error::from)" in rollback
        and "Some(contents) => restore(contents)" in body("rollback_public_document_with")
        and "None => remove()" in body("rollback_public_document_with")
    ))
    require("only_boundary_calls_document_lock_directly", {
        name for name, item in funcs.items()
        if "crate::config::with_document_lock(" in item["body"]
    } == {"with_provider_documents_locked"})
    require("no_nested_update_helpers", not re.search(
        r"\b(?:update_global_config|update_private_credential_document|config_transaction::update)\s*\(",
        TRIVIA.sub("", source),
    ))
    key = body("provider_lock_key")
    resolver = body("resolve_symlink_chain")
    require("bounded_link_chain_then_canonical_parent_then_sibling_suffix", (
        resolver.index("loop {") < resolver.index("fs::symlink_metadata(&resolved)")
        < resolver.index("links_followed += 1") < resolver.index("links_followed > MAX_SYMLINK_DEPTH")
        < resolver.index("fs::read_link(&resolved)") < resolver.index("if link.is_absolute()")
        < resolver.index("resolved = link;") < resolver.index("resolved = parent.join(link);")
        and key.index("resolve_symlink_chain(path)?")
        < key.index("fs::canonicalize(resolved_parent)?.join(") < key.index('name.push(".lock")')
    ))
    keys = body("checked_provider_lock_keys")
    require("resolved_keys_compared_before_link_leaf_checks", (
        keys.index("provider_lock_key(&private)?")
        < keys.index("distinct_provider_lock_keys(&private_key, &public_key)?")
        < keys.index("reject_linked_provider_leaf(path)?")
        < keys.index("reject_linked_provider_leaf(&journal)?")
        and "[&private, &public, &private_key, &public_key]" in keys
        and "if private == public" in body("distinct_provider_lock_keys")
    ))
    require("symlink_and_windows_reparse_leaves_rejected", (
        "fs::symlink_metadata(path)" in body("reject_linked_provider_leaf")
        and "metadata.file_type().is_symlink() || reparse" in body("reject_linked_provider_leaf")
        and "metadata.file_attributes() & 0x400 != 0" in body("reject_linked_provider_leaf")
    ))
    require("real_module_pure_regressions_wired", (
        '#[path = "../tests/codeness_transaction_regressions.rs"]\nmod transaction_regressions;'
        in source
    ))
    if before is not None:
        old = functions(before)
        unchanged = [
            "read_all", "write_json_atomic", "write_bytes_atomic",
            "selection_document", "secure_document", "provider_json",
            "merge", "provider_format", "resolve_provider", "try_validate_saved_model",
        ]
        for name in unchanged:
            require(name + "_source_preserved", (
                funcs[name]["signature"] == old[name]["signature"]
                and body(name) == old[name]["body"]
            ))
        require("selection_writer_signature_preserved", (
            funcs["select_provider_with_writer"]["signature"]
            == old["select_provider_with_writer"]["signature"]
        ))
        for name in mutations:
            old_body = old[name]["body"].replace(
                "persist_providers(root, &providers)",
                "persist_providers_unlocked(root, &providers)",
            )
            require(name + "_original_mutation_body_preserved_in_inner", (
                body(name + "_unlocked") == old_body
            ))
        selection_patch = old["select_provider_with_writer"]["body"].split(
            "    global.as_object_mut()", 1
        )[1].split("    // Each replacement is atomic.", 1)[0]
        require("selection_pure_patch_preserves_original_operations", (
            compact(body("apply_provider_selection"))
            == compact("    global.as_object_mut()" + selection_patch + "    Ok(())")
        ))
        list_patch = old["persist_providers"]["body"].split(
            "    let public = providers", 1
        )[1].split("    write_json_atomic(&global_path", 1)[0]
        require("list_pure_patch_preserves_original_operations", (
            compact(body("apply_provider_list"))
            == compact("    let public = providers" + list_patch + "    Ok(())")
        ))
    return {
        "scope": "source-shape only; not Rust parsing, compilation or behavior",
        "source": "rust/codeness_config.rs",
        "sha256": hashlib.sha256(SOURCE.read_bytes()).hexdigest(),
        "checks_passed": len(checks),
        "checks": checks,
        "mutation_entry_lines": {
            name: funcs[name]["line"] for name in ["select_provider"] + mutations + key_mutations
        },
        "rust_commands_executed": [],
        "dynamic_acceptance": "BLOCKED / NOT RUN",
    }


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--before", type=Path)
    args = parser.parse_args()
    baseline = args.before.read_text(encoding="utf-8") if args.before else None
    result = check(SOURCE.read_text(encoding="utf-8"), baseline)
    print(json.dumps(result, indent=2))
