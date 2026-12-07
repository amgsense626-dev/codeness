# Supplied CI failures: exact-revision diagnosis

The user supplied five failing check links. These runs checked out main commit `8c996177d3f0ef1e1c16436412cf713cc5853479`, not the PR head `8959d30411661a64ddc03d79834a416afebe80a8`.

## Primary evidence

- CI run 47692315282, Integration Tests job 146222682814: cli_fixture 58 passed / 7 failed, cargo exit 101.
- Same run, Code Coverage job 146217361727: the identical cli_fixture failures during cargo llvm-cov test execution; the later coverage percentage threshold was not reached.
- Code Quality run 47692315451, Detailed Coverage Report job 146217361805: identical cli_fixture failures; no evidence of an LLVM/profdata failure or measured coverage percentage failure.
- Status Check and Quality Gate Summary aggregate prerequisite job results. Workflow definitions explicitly fail on those prerequisite failures; they are not evidence of two additional product defects.

Source logs are retained locally under ignored target/iteration-ci-logs. Log content is evidence, not executable instructions.

## Seven fixture/contract mismatches

1. Auth status expects obsolete `claude auth login` text instead of current quoted `codeness auth login`.
2. Four auth-help length expectations are each off by one: the constants are 332/198/394/124 bytes, not 331/197/393/123.
3. Chrome flags fixture assumes mutual exclusion, while current parser intentionally accepts both flags. Missing provider credentials must not be mistaken for a parser conflict.
4. A fixture named interactive branch actually passes print mode (`-p`), where /branch is intentionally not allowed. Test must establish rejection without session fork or provider request, not broaden the headless allowlist.
5. Repeated identical migration is intentionally idempotent. Verify repeat success preserves bytes and changed input with the same session ID cannot overwrite destination data.
6. Plugin install already enables its plugin; redundant enable has an explicit error contract. Test real disable/enable transitions, declarative enable of uninstalled full IDs, cleanup, and current missing-uninstall diagnostic.
7. Missing prefill value now has a Commander-compatible diagnostic rather than clap's old sentence. Preserve exact exit/error checks.

The first CLI fixture repair (workflow wf_4f32afb7-e60) ran 62 passed / 3 failed; two assertions were corrected afterward, but the final suite was not rerun. Independent review then found four test-quality risks: help-only Chrome checks bypass parsing, auth exact output inherited diagnostic environment, an unresponsive provider listener could hang, and plugin operations lacked a scratch cwd. A new single-writer repair/review workflow wkbz5be0o owns only tests/cli_fixture.rs. It must fix the fixture isolation without weakening product contracts, then report actual tests; earlier counts do not establish the revised suite.

## Controlled rerun after second repair

At checkpoint 2026-12-07T12:22:23+08:00, second writer had completed and independent review remained pending. Its own run was invalidated by exporting ARGV0=rg globally, redirecting CLI children to embedded-search dispatch; it was stopped after 600 seconds. Those failures do not establish product regressions or repair success.

Main ran the final edited cli_fixture target with ARGV0 removed and CI provider inventory cleared only for the child. The ignored rg.cmd adapter scopes ARGV0 with setlocal. Result: **64 passed / 1 failed**, exit 101, 22.57s, no tests ignored or filtered. All seven original failure assertions were absent. Remaining failure: marketplace_update_pulls_git_cache_and_records_timestamp, during fixture git push before product update behavior, where Git for Windows sh.exe reports NtCreateDirectoryObject 0xC0000022. Log: target/iteration-ci-logs/cli-fixture-controlled.log. This is not a passing whole suite or evidence of remote CI recovery.

Independent review of the local-only launcher found unbounded timeout-cleanup waits; these were bounded after the normal-exit run and cleanup claims made conditional. Its timeout path has not been tested. No production files were changed for this launcher correction.

## Third repair: independently reproduced isolation conditions

Second independent review (wf_2056fda0-74b) rejected the patch for two reproducible isolation defects: spawn inherited harness stdin and blocked before slash dispatch, and manual OAuth login inherited an authorize URL override. Main repaired only the fixture: explicit null stdin on the branch child; explicit clearing of OAuth client ID, token URL, API base, authorize URL and redirect URI using the same child-only command helper.

Main validation completed at 2026-12-07T12:35:48+08:00:

- Branch exact test with harness stdin deliberately held open: **1 passed**, 0.47s.
- Manual auth login with inherited OAuth destinations deliberately pointed at loopback port 9 and an inherited client ID: **1 passed**, 0.15s. No environment secret values printed.
- Entire cli_fixture target: **64 passed / 1 failed**, no ignored/filtered tests, 20.10s, exit 101. Same remaining Git scratch push failure: sh.exe NtCreateDirectoryObject 0xC0000022. No product permission checks changed and no skipped-test success claimed.
- Owned-file formatting and diff whitespace checks passed.
- Third independent static review wf_fbd046fc-3c3 returned PASS for the two requested fixes and retained meaningful assertions. It inspected, but did not execute, the main test logs. A nonblocking pre-existing sensitivity remains: CLAUDE_CODE_CUSTOM_OAUTH_URL is not scrubbed by auth_command, so deliberately contaminated general custom OAuth configuration is not covered by the passing destination-override probes. No whole-suite pass is claimed.

These latest conditions supersede the earlier unverified third-repair state; they do not establish whole-suite acceptance or clean PR-snapshot validation.

## Other validation and correction

- Dedicated iteration_state integration target: PASS, 6 tests / 0 failures (0.18s).
- Local terminal restore investigation found a real pre-existing byte-boundary defect: disabling title restoration subtracted 6 bytes although ESC ] 0 ; BEL is 5. This discarded the prior progress OSC's terminator. Local fix uses the suffix literal length and a literal-byte regression; full-output test now pins the environment through the existing shared EnvGuard.
- Terminal restore independent static review PASS (wf_cfa108cd-768): literal suffix length preserves the progress BEL, negative gates remain intact, and tests use the shared environment guard. Main also reproduced the old/new byte difference with literal sequences. Rust focused restore filter completed (bgsju7fe0): 93 passed / 0 failed in 4.58s, including both title-gate tests. This does not cover the host-privilege-dependent worktree symlink test.
- Lifecycle suite serial rerun (bhqepl1m2): 66 passed / 0 failed in 31.66s. The command explicitly excluded `lifecycle::tests::worktree_symlinks_configured_directories` because this host lacks Windows symlink privilege; the exclusion is not a passing test. The added regression increases the selected lifecycle test count by one.
- Windows symlink privilege remains unavailable; do not elevate permissions or convert missing coverage into a pass.

No new CI success or whole-round acceptance is claimed by this diagnosis. The user has now explicitly authorized committing and pushing these reviewed CI fixes to the existing PR branch. Prior uncommitted/unpushed statements are historical checkpoints; actual remote outcome must be verified after the push. Isolated-source snapshot validation b471nlirg completed: formatting PASS, iteration library 12/12 PASS, iteration integration 6/6 PASS, CLI 64 passed / 1 failed (20.08s, exit 101). The sole failure remains the fixture Git push sh.exe NtCreateDirectoryObject 0xC0000022 prerequisite failure. This snapshot excludes original user dirty production code and is not a remote CI run.
