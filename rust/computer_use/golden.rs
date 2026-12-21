//! Checked-in golden baselines for the four `tests/*_oracle.ts` oracles.
//!
//! Those oracles print legacy ground truth to stdout and exit 0 whatever the
//! Rust port does, so until now the only copy of their values that anything
//! checked was a hand-copied literal: legacy could drift and `cargo test` would
//! stay green. Each file under `tests/golden/` is the verbatim stdout of one
//! oracle run under the bundled Bun (`bun-v1.3.5`), byte-identical across
//! repeated runs, and it is the authority for every assertion that reads it.
//!
//! Re-run a baseline only deliberately:
//! `Start-Process -FilePath .loop\tools\bun-v1.3.5\bun-windows-x64\bun.exe `
//! `-ArgumentList tests\<name>.ts -RedirectStandardOutput tests\golden\<name>.jsonl`
//! — a PowerShell `>` redirect must not be used: it prepends a UTF-8 BOM and
//! rewrites newlines as CRLF.
//!
//! This loader lives here rather than beside its consumers because
//! `rust/computer_use/**` is the only tree this lane may both edit and add
//! modules to. Tests below therefore reach ToolSearch, StructuredOutput and
//! the providers from outside over their public surfaces; every other
//! baseline is consumed inside the module it belongs to. Test-only, so a
//! production build carries none of it.

use serde_json::Value;

/// Every row of `tests/golden/<oracle>.jsonl`, in file order.
pub(crate) fn oracle_rows(oracle: &str) -> Vec<Value> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(format!("{oracle}.jsonl"));
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("cannot read golden {}: {error}", path.display()));
    let rows: Vec<Value> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str(line)
                .unwrap_or_else(|error| panic!("{oracle}.jsonl: bad JSON line {line:?}: {error}"))
        })
        .collect();
    assert!(
        !rows.is_empty(),
        "{oracle}.jsonl produced no rows — a truncated baseline is a red, not a pass"
    );
    rows
}

/// The first row of `tests/golden/<oracle>.jsonl` whose `key` field is `want`.
pub(crate) fn oracle_row(oracle: &str, key: &str, want: &str) -> Value {
    oracle_rows(oracle)
        .into_iter()
        .find(|row| row[key] == Value::String(want.to_owned()))
        .unwrap_or_else(|| panic!("{oracle}.jsonl has no row with {key} == {want:?}"))
}

/// The `computer_use_oracle.ts` row for `case == want`.
pub(crate) fn computer_use_row(want: &str) -> Value {
    oracle_row("computer_use_oracle", "case", want)
}

/// The `synthetic_output_oracle.ts` row for `name == want`.
pub(crate) fn synthetic_output_row(want: &str) -> Value {
    oracle_row("synthetic_output_oracle", "name", want)
}

/// The `error` of a `synthetic_output_oracle.ts` row with the shared
/// `Output does not match required schema: ` prefix removed, so it can drop
/// into an assertion that re-adds the prefix from the ported constant.
pub(crate) fn synthetic_output_diagnostic(name: &str) -> String {
    let row = synthetic_output_row(name);
    let message = row["error"]
        .as_str()
        .unwrap_or_else(|| panic!("{name} golden row has no string error: {row}"));
    let prefix = crate::tools::synthetic_output::SCHEMA_MISMATCH_PREFIX;
    message
        .strip_prefix(prefix)
        .unwrap_or_else(|| panic!("{name} golden error is not prefixed with {prefix:?}: {message}"))
        .to_owned()
}

/// Render a golden `[x, y, drag]` `moveMouse` triple the way the executor
/// tests render recorded calls (`args.join(", ")`).
pub(crate) fn move_triple(row: &Value, field: &str) -> String {
    let value = &row[field];
    let frame = value
        .as_array()
        .unwrap_or_else(|| panic!("computer_use_oracle {field} is not an array: {value}"));
    assert_eq!(frame.len(), 3, "a moveMouse call is (x, y, drag)");
    assert_eq!(
        frame[2], false,
        "animated moves are not drag-flagged: {field}"
    );
    let number = |index: usize| -> String {
        let raw = frame[index]
            .as_f64()
            .unwrap_or_else(|| panic!("computer_use_oracle {field}[{index}] is not a number"));
        // The oracle prints JS numbers, so an integral coordinate prints
        // without a fraction; the recorder joins `f64` args the same way.
        if raw.fract() == 0.0 {
            format!("{}", raw as i64)
        } else {
            format!("{raw}")
        }
    };
    format!("{}, {}, false", number(0), number(1))
}

/// How many times `name` appears in a `computer_use_oracle.ts` event receipt.
pub(crate) fn event_count(row: &Value, name: &str) -> usize {
    row["events"]
        .as_array()
        .unwrap_or_else(|| panic!("golden row has no events array: {row}"))
        .iter()
        .filter(|event| event.as_str() == Some(name))
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_baseline_has_the_row_count_the_oracle_prints() {
        // A silently truncated or reordered baseline would satisfy any
        // `find`-based assertion, so pin the shape of every file first.
        assert_eq!(oracle_rows("computer_use_oracle").len(), 6);
        assert_eq!(oracle_rows("tool_search_oracle").len(), 4);
        assert_eq!(oracle_rows("tool_search_adapter_oracle").len(), 1);
        assert_eq!(oracle_rows("synthetic_output_oracle").len(), 8);
    }

    #[test]
    fn synthetic_output_golden_matches_schema_errors() {
        use crate::tools::synthetic_output::create_synthetic_output_tool;
        use serde_json::json;

        for (name, schema, input) in [
            (
                "dependency",
                json!({"dependencies": {"a": ["b"]}}),
                json!({"a": 1}),
            ),
            (
                "multiple-triggers",
                json!({"dependencies": {"a": ["b", "c"], "z": ["b"]}}),
                json!({"z": 1, "a": 1}),
            ),
            (
                "schema-dependency",
                json!({"dependencies": {"a": {"required": ["b"]}}}),
                json!({"a": 1}),
            ),
            (
                "required-before-type",
                json!({"properties": {"a": {"type": "string"}}, "required": ["b"]}),
                json!({"a": 1}),
            ),
            (
                "array-order",
                json!({"items": {"properties": {"c": {"type": "string"}}, "required": ["c"]}}),
                json!([{"c": 1}, {}]),
            ),
        ] {
            let tool = create_synthetic_output_tool(&schema).unwrap();
            assert_eq!(
                tool.schema_diagnostics(&input),
                Some(synthetic_output_diagnostic(name)),
                "{name}"
            );
            let error = tool.call(&input).expect_err(name);
            assert_eq!(error.message, synthetic_output_row(name)["error"], "{name}");
        }
    }

    #[test]
    fn synthetic_output_golden_matches_untriggered_dependency() {
        use crate::tools::synthetic_output::create_synthetic_output_tool;
        use serde_json::json;

        let tool = create_synthetic_output_tool(&json!({"dependencies": {"a": ["b"]}})).unwrap();
        let result = tool.call(&json!({"b": 1})).unwrap();
        assert_eq!(
            result.to_json(),
            synthetic_output_row("no-trigger")["result"]
        );
    }

    #[test]
    fn tool_search_golden_drives_every_query_receipt() {
        // The oracle's pool is `Read` (not MCP), `mcp__one__fixture_echo` (MCP,
        // deferred) and `mcp__two__fixture_echo` (MCP with `alwaysLoad`). The
        // always-load tool is not deferred, which is why every row reports
        // `total_deferred_tools: 1`.
        let pool = vec![
            crate::tools::tool_search::SearchableTool::new("Read", "Read files")
                .with_deferred(false),
            crate::tools::tool_search::SearchableTool::new(
                "mcp__one__fixture_echo",
                "Echo a value",
            ),
        ];
        let deferred: Vec<_> = pool.iter().filter(|tool| tool.deferred).collect();
        for row in oracle_rows("tool_search_oracle") {
            let query = row["query"].as_str().unwrap();
            let output = crate::tools::tool_search::run(query, 5, &pool, &deferred, &[]);
            assert_eq!(
                output.to_json(),
                row["data"],
                "search data for {query:?} diverged from \
                 tests/golden/tool_search_oracle.jsonl"
            );
            assert_eq!(
                output.map_tool_result_to_block("s1"),
                row["wire"],
                "tool_result block for {query:?} diverged from \
                 tests/golden/tool_search_oracle.jsonl"
            );
        }
    }

    #[test]
    fn tool_search_adapter_golden_matches_all_three_provider_bodies() {
        // `tests/tool_search_adapter_oracle.ts` feeds each compatibility
        // adapter a ToolSearch turn whose tool_result carries a
        // `tool_reference` for a deferred tool declared with `defer_loading`.
        // The whole body is compared, not a path within it.
        let row = &oracle_rows("tool_search_adapter_oracle")[0];
        let messages = vec![
            crate::api::RichMessage::user("search"),
            crate::api::RichMessage {
                is_meta: None,
                role: "assistant".into(),
                content: vec![crate::api::ContentBlock::ToolUse(crate::tools::ToolCall {
                    id: "s1".into(),
                    name: "ToolSearch".into(),
                    input: serde_json::json!({"query": "echo"}),
                })],
            },
            crate::api::RichMessage {
                is_meta: None,
                role: "user".into(),
                content: vec![crate::api::ContentBlock::ToolReferences {
                    id: "s1".into(),
                    names: vec!["mcp__one__echo".into()],
                }],
            },
        ];
        let tool = crate::tools::ToolDefinition {
            name: "mcp__one__echo".into(),
            description: "echo".into(),
            function_description: None,
            input_schema: serde_json::json!({"type": "object"}),
            defer_loading: true,
            search_hint: None,
        };
        let options = crate::api::RichOptions {
            tools: vec![tool],
            ..Default::default()
        };
        // Every leg is compared even when an earlier one diverges: stopping at
        // the first mismatch would leave the later bodies unverified while
        // reading as "one known problem".
        let mut diverged: Vec<String> = Vec::new();
        for (kind, field) in [
            (crate::api::ProviderKind::Gemini, "gemini"),
            (crate::api::ProviderKind::OpenAiChat, "chat"),
            (crate::api::ProviderKind::OpenAiResponses, "responses"),
        ] {
            let body = crate::api::adapter_for(kind)
                .rich_body("fixture", 100, &messages, &options, false)
                .unwrap_or_else(|error| panic!("{field} body failed: {error}"));
            if body != row[field] {
                diverged.push(format!(
                    "{field} body diverged from tests/golden/tool_search_adapter_oracle.jsonl\n  \
                     port:   {body}\n  golden: {}",
                    row[field]
                ));
            }
        }
        assert!(diverged.is_empty(), "{}", diverged.join("\n"));
    }

    #[test]
    fn animation_golden_is_the_frame_receipt_the_executor_must_match() {
        // The same row `rust/computer_use/executor.rs` consumes; read back here
        // so the loader contract itself is covered.
        let row = computer_use_row("animation");
        assert_eq!(row["count"], 30, "frames at the 0.5s cap");
        assert_eq!(row["sleeps"], 30, "one sleep per frame interval");
        assert_eq!(move_triple(&row, "first"), "387, 0, false");
        assert_eq!(move_triple(&row, "middle"), "3500, 0, false");
        assert_eq!(move_triple(&row, "last"), "4000, 0, false");
    }

    /// The drained call the oracle drives, told apart the way its two rows are:
    /// `pending-native-call` is the one whose work ticks the pump itself
    /// (`tests/computer_use_oracle.ts:24`'s `tick!()`).
    struct DrainProbe {
        pump: crate::computer_use::drain::PumpState,
        /// Every `DrainEnv::tick` this port makes — the pump loop's own included.
        loop_ticks: std::sync::atomic::AtomicUsize,
    }

    impl crate::computer_use::drain::DrainEnv for DrainProbe {
        fn is_darwin(&self) -> bool {
            // The oracle's fake `process.platform` is `'darwin'` (`:20`), which
            // is the only branch whose pump is refcounted at all.
            true
        }
        fn pump(&self) -> &crate::computer_use::drain::PumpState {
            &self.pump
        }
        fn tick(&self) {
            self.loop_ticks
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        fn timeout(&self) -> std::time::Duration {
            // The port takes its budget through the trait so this does not sit
            // through legacy's 30s; the oracle never reaches its deadline.
            std::time::Duration::from_secs(5)
        }
    }

    #[test]
    fn drain_golden_pins_the_pump_lifecycle_around_a_native_call() {
        use crate::computer_use::drain::drain;
        use std::sync::Arc;

        for case in ["immediate-native-call", "pending-native-call"] {
            let row = oracle_row("computer_use_oracle", "case", case);
            // The oracle records `retain` in its fake `setInterval`, `work`
            // inside the drained call, `release` in `clearInterval` and `tick`
            // from `_drainMainRunLoop`. This port has no interval callback to
            // hook, so the same two lifecycle events are read off the pump's own
            // counters: `start_count` is the `retain`, `stop_count` the
            // `release`.
            let retains = event_count(&row, "retain");
            let releases = event_count(&row, "release");
            let work_runs = event_count(&row, "work");
            assert_eq!(work_runs, 1, "{case}: one drained call per row");
            let wants_tick = event_count(&row, "tick") > 0;

            let probe = Arc::new(DrainProbe {
                pump: crate::computer_use::drain::PumpState::new(),
                loop_ticks: std::sync::atomic::AtomicUsize::new(0),
            });
            let held = Arc::clone(&probe);
            let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let counter = Arc::clone(&ran);
            let value = drain(&probe, move || {
                // `retain` precedes `work` in the row, so the pump has to be
                // held by the time the native call starts.
                assert_eq!(
                    held.pump.pending(),
                    retains as i64,
                    "{case}: the pump is not retained before the call runs"
                );
                assert!(
                    held.pump.is_running(),
                    "{case}: retain must have started the pump"
                );
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                // A call that needs the run loop drained has to outlive one pump
                // interval; the oracle's pending row is the one that must tick.
                if wants_tick {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                7u8
            })
            .unwrap_or_else(|timeout| panic!("{case}: {timeout:?}"));

            assert_eq!(value, 7);
            assert_eq!(
                ran.load(std::sync::atomic::Ordering::SeqCst),
                work_runs,
                "{case}: the drained call ran once"
            );
            assert_eq!(
                probe.pump.start_count() as usize,
                retains,
                "{case}: one pump start per `retain` in the baseline"
            );
            assert_eq!(
                probe.pump.stop_count() as usize,
                releases,
                "{case}: one pump stop for the `release` in the baseline"
            );
            // `release` is last in the row, so nothing is left held afterwards.
            assert_eq!(probe.pump.pending(), 0, "{case}: pump not released");
            assert!(!probe.pump.is_running(), "{case}");
            // Only the direction the row asserts is checked. The port always
            // runs the work on a worker thread, so it cannot promise ZERO ticks
            // for a call that finishes immediately the way legacy's
            // single-threaded event loop does — see the lane report.
            if wants_tick {
                assert!(
                    probe.loop_ticks.load(std::sync::atomic::Ordering::SeqCst) > 0,
                    "{case}: the row records a tick while the call is in flight"
                );
            }
        }
    }

    /// A `LockEnv` that replays `tests/computer_use_oracle.ts:32-36`: the lock
    /// file starts out unparseable, and the *second* exclusive create loses to a
    /// competitor that appears at that instant. The oracle injects it from a
    /// `writeFile` counter and prints the count as `attempts`, so the same
    /// counter exists here and is compared to the row.
    struct RaceProbe {
        home: std::path::PathBuf,
        winner_bytes: Vec<u8>,
        creates: std::sync::atomic::AtomicUsize,
    }

    impl crate::computer_use::lock::LockEnv for RaceProbe {
        fn config_home(&self) -> std::path::PathBuf {
            self.home.clone()
        }
        fn session_id(&self) -> String {
            // `getSessionId: () => 's1'`, `pid: 11` (`:36`).
            "s1".to_owned()
        }
        fn pid(&self) -> i64 {
            11
        }
        fn now_ms(&self) -> u64 {
            0
        }
        fn is_process_running(&self, _pid: i64) -> bool {
            // The oracle's `process.kill` throws, i.e. no live owner.
            false
        }
        fn log_debug(&self, _message: &str) {}
        fn register_cleanup(
            &self,
            _hook: crate::computer_use::lock::CleanupHook,
        ) -> crate::computer_use::lock::Unregister {
            Box::new(|| {})
        }
        fn create_lock_file(&self, path: &std::path::Path, body: &[u8]) -> std::io::Result<()> {
            let attempt = self
                .creates
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            if attempt == 2 {
                // `if (++attempts === 2) stored = winner` (`:33`).
                std::fs::write(path, &self.winner_bytes)?;
            }
            // `if (stored !== undefined) throw EEXIST` (`:34`) — expressed as the
            // real O_EXCL predicate, because this port writes to a real tempdir.
            if path.exists() {
                return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists));
            }
            std::fs::write(path, body)
        }
    }

    #[test]
    fn recovery_race_golden_pins_the_loser_and_its_attempt_count() {
        use crate::computer_use::lock::{AcquireResult, LockEnv, try_acquire_lock};

        let rows: Vec<Value> = oracle_rows("computer_use_oracle")
            .into_iter()
            .filter(|row| row["case"] == Value::String("recovery-race".to_owned()))
            .collect();
        // Two rows, one per `winner` the oracle loops over (`:29`): a parseable
        // rival session and a half-written file.
        assert_eq!(rows.len(), 2, "one recovery-race row per injected winner");

        for row in rows {
            let winner = row["winner"].as_str().expect("winner is a string");
            let dir = tempfile::tempdir().expect("tempdir");
            let probe = RaceProbe {
                home: dir.path().to_path_buf(),
                winner_bytes: winner.as_bytes().to_vec(),
                creates: std::sync::atomic::AtomicUsize::new(0),
            };
            // The oracle's `stored = 'stale'` initial value (`:30`): a file that
            // is there but cannot be parsed, which sends both sides down the
            // corrupt-lock recovery branch. Seeded through the trait's own
            // `lock_path`, so it lands where the port will read it.
            std::fs::write(LockEnv::lock_path(&probe), "stale").expect("seed the stale lock");
            let result = try_acquire_lock(&probe, &|| {}).expect("acquire");

            let expected = &row["result"];
            assert_eq!(expected["kind"], "blocked", "{row}");
            let by = expected["by"].as_str().expect("blocking session id");
            assert_eq!(
                result,
                AcquireResult::Blocked { by: by.to_owned() },
                "recovery race against {winner:?} (baseline: {row})"
            );
            assert_eq!(
                probe.creates.load(std::sync::atomic::Ordering::SeqCst) as u64,
                row["attempts"].as_u64().expect("attempt count"),
                "one create per attempt, including the one the winner steals"
            );
        }
    }
}
