//! Generated event traces exercise the production legacy-console classifier.
//!
//! These properties cover text preservation and exact queue boundaries. They
//! do not prove that an untagged legacy key is distinguishable from Enter, or
//! replace right-click acceptance in a real Windows terminal host.
//!
//! Fast local entry: `cargo test --lib native_paste_properties`. This same file
//! is also an integration target; neither entry copies the production parser.

#[path = "../rust/tty/native_paste.rs"]
#[allow(dead_code)]
mod native_paste;

use native_paste::{Classification, KeyRecord, Matcher, TailClassification};
use proptest::prelude::*;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug)]
struct Record {
    down: bool,
    character: u16,
    modifiers: u32,
}

impl KeyRecord for Record {
    fn key_down(&self) -> bool {
        self.down
    }
    fn repeat_count(&self) -> u16 {
        1
    }
    fn virtual_key(&self) -> u16 {
        if matches!(self.character, 10 | 13) {
            13
        } else {
            65
        }
    }
    fn scan_code(&self) -> u16 {
        28
    }
    fn character(&self) -> u16 {
        self.character
    }
    fn modifiers(&self) -> u32 {
        self.modifiers
    }
}

fn normalized(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

fn records(text: &str, collapse_crlf: bool) -> Vec<Option<Record>> {
    let wire = if collapse_crlf {
        text.replace("\r\n", "\r")
    } else {
        text.to_owned()
    };
    wire.encode_utf16()
        .flat_map(|character| {
            [true, false].map(|down| {
                Some(Record {
                    down,
                    character,
                    modifiers: 0,
                })
            })
        })
        .collect()
}

fn enter() -> Option<Record> {
    Some(Record {
        down: true,
        character: 13,
        modifiers: 0,
    })
}

#[test]
fn exhaustive_short_newline_runs_preserve_all_supported_full_queue_endpoints() {
    let alphabet = ['\r', '\n', 'x'];
    let now = Instant::now();
    for length in 1u32..=5 {
        for mut value in 0..3usize.pow(length) {
            let mut clipboard = String::new();
            for _ in 0..length {
                clipboard.push(alphabet[value % 3]);
                value /= 3;
            }
            if !clipboard.contains(['\r', '\n']) {
                continue;
            }
            let normalized = normalized(&clipboard);
            for wire in [
                clipboard.clone(),
                clipboard.replace("\r\n", "\r"),
                normalized.clone(),
                normalized.replace('\n', "\r"),
            ] {
                let mut queue = records(&wire, false);
                let paste_records = queue.len();
                queue.push(enter());
                assert_eq!(
                    Matcher::default().classify(&queue, &clipboard, now),
                    Classification::Matched {
                        consumed_records: paste_records,
                        text: normalized.clone()
                    },
                    "clipboard {clipboard:?}, wire {wire:?}"
                );
            }
        }
    }
}

// Enumerate host choices directly from original CRLF pairs, independently of
// the production run matcher. Non-CRLF units are never altered by this oracle.
fn selective_wire(text: &str, mut mask: u64) -> String {
    let mut wire = String::new();
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        wire.push(character);
        if character == '\r' && chars.peek() == Some(&'\n') {
            chars.next();
            if mask & 1 == 0 {
                wire.push('\n');
            }
            mask = mask.rotate_right(1);
        }
    }
    wire
}

#[test]
fn exhaustive_independent_crlf_choices_preserve_paste_and_manual_enter() {
    let alphabet = ['\r', '\n', 'x'];
    let now = Instant::now();
    for length in 1u32..=7 {
        for mut value in 0..3usize.pow(length) {
            let mut clipboard = String::new();
            for _ in 0..length {
                clipboard.push(alphabet[value % 3]);
                value /= 3;
            }
            if !clipboard.contains(['\r', '\n']) {
                continue;
            }
            let pair_count = clipboard.matches("\r\n").count();
            for mask in 0..1u64 << pair_count {
                let wire = selective_wire(&clipboard, mask);
                let mut queue = records(&wire, false);
                let paste_records = queue.len();
                queue.push(enter());
                let mut matcher = Matcher::default();
                assert_eq!(
                    matcher.classify(&queue, &clipboard, now),
                    Classification::Matched {
                        consumed_records: paste_records,
                        text: normalized(&clipboard)
                    },
                    "clipboard {clipboard:?}, wire {wire:?}, mask {mask}"
                );
                assert!(
                    !matcher.has_pending_crlf_tail(),
                    "manual Enter must settle clipboard {clipboard:?}, wire {wire:?}"
                );
            }
        }
    }
}

#[test]
fn selective_crlf_collapse_consumes_the_final_pasted_lf_not_manual_enter() {
    let mut queue = records("\r\r\n\n", false);
    let paste_records = queue.len();
    queue.push(enter());
    let mut matcher = Matcher::default();
    assert_eq!(
        matcher.classify(&queue, "\r\n\r\n\n", Instant::now()),
        Classification::Matched {
            consumed_records: paste_records,
            text: "\n\n\n".into()
        }
    );
    assert!(!matcher.has_pending_crlf_tail());
}

#[test]
fn manual_enter_after_collapsed_crlf_settles_the_pending_tail() {
    let mut queue = records("a\r", false);
    let paste_records = queue.len();
    queue.push(enter());
    let mut matcher = Matcher::default();
    assert_eq!(
        matcher.classify(&queue, "a\r\n", Instant::now()),
        Classification::Matched {
            consumed_records: paste_records,
            text: "a\n".into()
        }
    );
    assert!(!matcher.has_pending_crlf_tail());
    assert_eq!(
        matcher.classify_crlf_tail(&records("\n", false)),
        TailClassification::NotPending
    );
}

#[test]
fn translated_legacy_newlines_do_not_fall_through_to_submit() {
    for (clipboard, wire) in [
        ("one\ntwo", "one\rtwo"),
        ("a\r\nb", "a\nb"),
        ("a\r\nb\r\nc", "a\r\nb\rc"),
    ] {
        let mut queue = records(wire, false);
        let paste_records = queue.len();
        queue.push(enter());
        assert_eq!(
            Matcher::default().classify(&queue, clipboard, Instant::now()),
            Classification::Matched {
                consumed_records: paste_records,
                text: normalized(clipboard)
            },
            "clipboard {clipboard:?}, wire {wire:?}"
        );
    }
}

#[test]
fn incomplete_collapsed_view_cannot_override_a_complete_translation() {
    let mut queue = records("\r\r", false);
    let paste_records = queue.len();
    queue.push(enter());
    assert_eq!(
        Matcher::default().classify(&queue, "\r\n\n", Instant::now()),
        Classification::Matched {
            consumed_records: paste_records,
            text: "\n\n".into()
        }
    );

    let prefix = records("\r", false);
    let now = Instant::now();
    let mut matcher = Matcher::default();
    assert!(matches!(
        matcher.classify(&prefix, "\r\n\n", now),
        Classification::Wait(_)
    ));
    assert_eq!(
        matcher.classify(&prefix, "\r\n\n", now + Duration::from_millis(75)),
        Classification::RecoveredPrefix {
            consumed_records: prefix.len(),
            text: "\n".into(),
        }
    );
}

#[test]
fn lf_only_clipboard_does_not_claim_an_independent_lf_after_translated_cr() {
    let mut queue = records("a\r", false);
    let paste_records = queue.len();
    queue.extend(records("\n", false));
    queue.push(enter());
    let mut matcher = Matcher::default();
    assert_eq!(
        matcher.classify(&queue, "a\n", Instant::now()),
        Classification::Matched {
            consumed_records: paste_records,
            text: "a\n".into()
        }
    );
    assert!(!matcher.has_pending_crlf_tail());
    let mut split_matcher = Matcher::default();
    assert_eq!(
        split_matcher.classify(&queue[..paste_records], "a\n", Instant::now()),
        Classification::Matched {
            consumed_records: paste_records,
            text: "a\n".into()
        }
    );
    assert!(!split_matcher.has_pending_crlf_tail());
}

#[test]
fn mixed_newline_regressions_preserve_the_exact_paste_boundary() {
    for clipboard in ["\r\n\n", "\r\n\r\n", "\r\r\n", "\r\n\r", "\r\n\n\r\n"] {
        for collapse in [false, true] {
            let mut queue = records(clipboard, collapse);
            let paste_records = queue.len();
            queue.push(enter());
            assert_eq!(
                Matcher::default().classify(&queue, clipboard, Instant::now()),
                Classification::Matched {
                    consumed_records: paste_records,
                    text: normalized(clipboard)
                },
                "clipboard {clipboard:?}, collapse {collapse}"
            );
        }
    }
}

#[test]
fn resize_after_terminal_cr_keeps_the_late_lf_pending() {
    let clipboard = "body\r\n";
    let mut queue = records("body\r", false);
    let paste_records = queue.len();
    queue.push(None);
    let mut matcher = Matcher::default();
    assert_eq!(
        matcher.classify(&queue, clipboard, Instant::now()),
        Classification::Matched {
            consumed_records: paste_records,
            text: "body\n".into()
        }
    );
    assert!(matcher.has_pending_crlf_tail());
    assert_eq!(
        matcher.classify_crlf_tail::<Record>(&[None]),
        TailClassification::Waiting
    );
    let mut late = records("\n", false);
    late.push(enter());
    assert_eq!(
        matcher.classify_crlf_tail(&late),
        TailClassification::Matched {
            consumed_records: 2
        }
    );
    assert_eq!(late[2].unwrap().character, 13);
}

#[test]
fn a_terminal_crlf_match_never_consumes_a_second_lf_key() {
    let mut queue = records("body\r\n", false);
    let paste_records = queue.len();
    queue.extend(records("\n", false));
    queue.push(enter());
    assert_eq!(
        Matcher::default().classify(&queue, "body\r\n", Instant::now()),
        Classification::Matched {
            consumed_records: paste_records,
            text: "body\n".into()
        }
    );
}

#[test]
fn ambiguous_collapsed_tail_waits_for_the_preserved_view_then_suppresses_only_one_lf() {
    let now = Instant::now();
    let prefix = records("\r\n", false);
    let mut matcher = Matcher::default();
    assert!(matches!(
        matcher.classify(&prefix, "\r\n\n", now),
        Classification::Wait(_)
    ));
    assert_eq!(
        matcher.classify(&prefix, "\r\n\n", now + Duration::from_millis(75)),
        Classification::Matched {
            consumed_records: prefix.len(),
            text: "\n\n".into()
        }
    );
    let mut tail = records("\n", false);
    tail.extend(records("\n", false));
    assert_eq!(
        matcher.classify_crlf_tail(&tail),
        TailClassification::Matched {
            consumed_records: 2
        }
    );
    assert_eq!(
        matcher.classify_crlf_tail(&tail[2..]),
        TailClassification::NotPending
    );
}

#[test]
fn a_preserved_body_with_an_earlier_crlf_retains_its_delayed_final_lf() {
    let now = Instant::now();
    let prefix = records("a\r\nb\r", false);
    let mut matcher = Matcher::default();
    assert!(matches!(
        matcher.classify(&prefix, "a\r\nb\r\n", now),
        Classification::Wait(_)
    ));
    assert_eq!(
        matcher.classify(&prefix, "a\r\nb\r\n", now + Duration::from_millis(75)),
        Classification::Matched {
            consumed_records: prefix.len(),
            text: "a\nb\n".into()
        }
    );
    assert!(matcher.has_pending_crlf_tail());
}

fn recover_split(clipboard: &str, wire: &str, split: usize) {
    let all = records(wire, false);
    let prefix = &all[..split];
    let now = Instant::now();
    let mut matcher = Matcher::default();
    assert!(matches!(
        matcher.classify(prefix, clipboard, now),
        Classification::Wait(_)
    ));
    assert!(matcher.has_snapshot());
    let Classification::RecoveredPrefix {
        consumed_records,
        mut text,
    } = matcher.classify(
        prefix,
        "clipboard changed\n",
        now + Duration::from_millis(75),
    )
    else {
        panic!("expired prefix did not recover: {clipboard:?}, wire {wire:?}, split {split}");
    };
    assert_eq!(consumed_records, split);
    assert!(matcher.is_recovering());
    assert!(normalized(clipboard).starts_with(&text));
    let mut tail = all[split..].to_vec();
    let tail_records = tail.len();
    tail.push(enter());
    let Classification::RecoveredPrefix {
        consumed_records,
        text: rest,
    } = matcher.classify(&tail, "", now + Duration::from_millis(90))
    else {
        panic!("original snapshot did not finish: {clipboard:?}, wire {wire:?}, split {split}");
    };
    text.push_str(&rest);
    assert_eq!(consumed_records, tail_records);
    assert_eq!(text, normalized(clipboard));
    assert!(!matcher.has_snapshot());
    assert_eq!(tail[consumed_records].unwrap().character, 13);
}

#[test]
fn expired_prefix_recovery_preserves_independent_lfs_and_unicode_at_every_record_split() {
    for clipboard in ["a\rbZ", "\r\n\nbZ", "\r\n\r\n\nbZ", "a💡\r\n乙Z", "\n\r\nZ"] {
        for mask in 0..1u64 << clipboard.matches("\r\n").count() {
            let wire = selective_wire(clipboard, mask);
            // Keep the final sentinel down/up absent, so the prefix cannot
            // already prove a complete clipboard in either representation.
            for split in 1..records(&wire, false).len() - 1 {
                recover_split(clipboard, &wire, split);
            }
        }
    }
}

#[test]
fn recovered_prefix_stops_before_a_mismatching_physical_enter() {
    let now = Instant::now();
    let mut matcher = Matcher::default();
    let prefix = records("a\r", false);
    assert!(matches!(
        matcher.classify(&prefix, "a\rb", now),
        Classification::Wait(_)
    ));
    assert!(
        matches!(matcher.classify(&prefix, "", now + Duration::from_millis(75)),
        Classification::RecoveredPrefix { text, .. } if text == "a\n")
    );
    assert_eq!(
        matcher.classify(&[enter()], "", now + Duration::from_millis(90)),
        Classification::NoMatch
    );
    assert!(!matcher.has_snapshot());
}

#[test]
fn recovery_retains_a_split_surrogate_and_flushes_it_only_at_a_real_boundary() {
    let now = Instant::now();
    let all = records("💡Z", false);
    let prefix = &all[..2]; // Only the high-surrogate down/up has arrived.
    let mut matcher = Matcher::default();
    assert!(matches!(
        matcher.classify(prefix, "💡Z\n", now),
        Classification::Wait(_)
    ));
    assert_eq!(
        matcher.classify(prefix, "", now + Duration::from_millis(75)),
        Classification::RecoveredPrefix {
            consumed_records: 2,
            text: String::new()
        }
    );
    assert_eq!(
        matcher.classify::<Record>(&[None], "", now + Duration::from_millis(90)),
        Classification::NoMatch
    );
    assert!(matcher.is_recovering());
    assert_eq!(
        matcher.classify(&[enter()], "", now + Duration::from_millis(105)),
        Classification::RecoveredPrefix {
            consumed_records: 0,
            text: "�".into()
        }
    );
    assert!(!matcher.has_snapshot());
}

/// Deliver at least three nonempty native record batches. Unconsumed prefixes
/// stay queued across batches, as they do in PeekConsoleInput. Notification
/// records are dispatched only after the matcher leaves them untouched, and
/// key-up records that follow a completed clipboard are ordinary ignored input.
/// The oracle is the original text and the host's independent CRLF choices;
/// it does not reproduce the production run cursor or its progress bookkeeping.
fn recover_many_segments(
    clipboard: &str,
    mask: u64,
    schedule: &[(usize, bool, bool)],
) -> Result<(), proptest::test_runner::TestCaseError> {
    let wire = selective_wire(clipboard, mask);
    let all = records(&wire, false);
    let segments = schedule.len().min(all.len());
    prop_assert!(segments >= 3);
    let expected = normalized(clipboard);
    let start = Instant::now();
    let mut now = start;
    let mut matcher = Matcher::default();
    let mut queue = Vec::new();
    let mut position = 0;
    let mut text = String::new();
    let mut snapshot_seen = false;
    let mut recoveries = 0;

    for (segment, &(amount, timeout, notification)) in schedule[..segments].iter().enumerate() {
        let left = all.len() - position;
        let chunks_after = segments - segment - 1;
        let count = if chunks_after == 0 {
            left
        } else if segment == 0 {
            // Even a one-unit supplementary character cannot complete this
            // clipboard: the final Z is withheld until a later segment.
            1
        } else {
            1 + amount % (left - chunks_after)
        };
        if notification && segment != 0 {
            queue.push(None);
        }
        queue.extend_from_slice(&all[position..position + count]);
        position += count;
        now += Duration::from_millis(if timeout { 150 } else { 1 });
        let mut waits = 0;
        for poll in 0..all.len() + segments + 16 {
            if queue.is_empty() {
                break;
            }
            let current_clipboard = if snapshot_seen {
                "unrelated changed clipboard\n"
            } else {
                clipboard
            };
            let result = matcher.classify(&queue, current_clipboard, now);
            snapshot_seen |= matcher.has_snapshot();
            match result {
                Classification::Matched {
                    consumed_records,
                    text: chunk,
                }
                | Classification::RecoveredPrefix {
                    consumed_records,
                    text: chunk,
                } => {
                    prop_assert!(consumed_records <= queue.len());
                    prop_assert!(
                        queue[..consumed_records].iter().all(Option::is_some),
                        "notification consumed in segment {segment}, poll {poll}"
                    );
                    prop_assert!(
                        consumed_records > 0 || !chunk.is_empty(),
                        "zero-progress result in segment {segment}, poll {poll}"
                    );
                    if matcher.is_recovering() {
                        recoveries += 1;
                    }
                    text.push_str(&chunk);
                    prop_assert!(
                        expected.starts_with(&text),
                        "unobserved or duplicate text: clipboard {clipboard:?}, wire {wire:?}, segment {segment}, chunk {chunk:?}, text {text:?}"
                    );
                    queue.drain(..consumed_records);
                }
                Classification::Wait(delay) => {
                    // Force the first observed record through timeout recovery;
                    // later batches exercise both queued waits and long pauses.
                    if timeout || segment == 0 || segment + 1 == segments {
                        now += Duration::from_millis(75).max(delay);
                        waits += 1;
                        prop_assert!(waits <= 6, "unbounded retry in segment {segment}");
                    } else {
                        break;
                    }
                }
                Classification::NoMatch => match queue[0] {
                    None => {
                        // Model the broker handing a resize/focus record to its
                        // real owner, then polling the same matcher again.
                        queue.remove(0);
                    }
                    Some(record) if !record.down => {
                        queue.remove(0);
                    }
                    Some(record) => {
                        prop_assert!(
                            false,
                            "pasted key escaped to ordinary input: clipboard {clipboard:?}, wire {wire:?}, segment {segment}, char {}, text {text:?}",
                            record.character
                        );
                    }
                },
            }
        }
    }
    prop_assert_eq!(position, all.len());
    prop_assert!(queue.is_empty(), "undrained paste records: {queue:?}");
    prop_assert!(
        recoveries >= 1,
        "the trace did not exercise incremental recovery"
    );
    prop_assert_eq!(&text, &expected, "clipboard {:?}, wire {:?}", clipboard, wire);
    prop_assert!(!matcher.has_snapshot());
    prop_assert!(!matcher.has_pending_crlf_tail());

    // Deliver the independent physical Enter in a separate final batch. It
    // must remain available to the composer rather than fill a lost newline.
    queue.push(enter());
    prop_assert_eq!(
        matcher.classify(&queue, "", now + Duration::from_millis(150)),
        Classification::NoMatch
    );
    prop_assert_eq!(queue.len(), 1);
    prop_assert!(queue[0].is_some_and(|record| record.down && record.character == 13));
    Ok(())
}

#[test]
fn incremental_recovery_retains_text_across_every_record_and_interleaved_notifications() {
    for clipboard in ["a\rbZ", "\r\n\nbZ", "\r\n\r\n\nbZ", "💡\r\n乙Z", "a\n\r\nZ"] {
        let record_count = records(clipboard, false).len();
        for mask in 0..1u64 << clipboard.matches("\r\n").count() {
            for timeout in [false, true] {
                let schedule = vec![(0, timeout, true); record_count];
                recover_many_segments(clipboard, mask, &schedule).unwrap();
            }
        }
    }
}

#[test]
fn retained_waiting_candidate_does_not_revisit_previously_observed_records() {
    struct CountedRecord {
        record: Record,
        reads: std::cell::Cell<usize>,
    }
    impl KeyRecord for CountedRecord {
        fn key_down(&self) -> bool {
            self.reads.set(self.reads.get() + 1);
            self.record.key_down()
        }
        fn repeat_count(&self) -> u16 {
            self.record.repeat_count()
        }
        fn virtual_key(&self) -> u16 {
            self.record.virtual_key()
        }
        fn scan_code(&self) -> u16 {
            self.record.scan_code()
        }
        fn character(&self) -> u16 {
            self.record.character()
        }
        fn modifiers(&self) -> u32 {
            self.record.modifiers()
        }
    }
    let clipboard = format!("a{}\nZ", "b".repeat(65_536));
    let queue: Vec<_> = records(&format!("a{}", "b".repeat(100)), false)
        .into_iter()
        .map(|record| {
            record.map(|record| CountedRecord {
                record,
                reads: Default::default(),
            })
        })
        .collect();
    let reads = || {
        queue
            .iter()
            .flatten()
            .map(|record| record.reads.get())
            .sum::<usize>()
    };
    let now = Instant::now();
    let mut matcher = Matcher::default();
    assert!(matches!(
        matcher.classify(&queue, &clipboard, now),
        Classification::Wait(_)
    ));
    for retry in 1..=4 {
        let before = reads();
        assert!(matches!(
            matcher.classify(&queue, "", now + Duration::from_millis(retry * 5)),
            Classification::Wait(_)
        ));
        assert!(
            reads() - before <= 2,
            "retained retry revisited already-observed native records"
        );
    }
}

#[test]
fn a_shortened_waiting_queue_cannot_reuse_a_stale_record_offset() {
    let now = Instant::now();
    let mut matcher = Matcher::default();
    let queue = records("ab", false);
    assert!(matches!(
        matcher.classify(&queue, "ab\nZ", now),
        Classification::Wait(_)
    ));
    assert_eq!(
        matcher.classify(&queue[..1], "", now + Duration::from_millis(15)),
        Classification::NoMatch
    );
    assert!(!matcher.has_snapshot());
}

fn text() -> impl Strategy<Value = String> {
    prop::collection::vec(
        prop_oneof![
            4 => any::<char>().prop_filter("editable text", |c| !c.is_control()),
            1 => prop::sample::select(vec!['\r', '\n', '\t']),
        ],
        0..96,
    )
    .prop_map(|chars| chars.into_iter().collect())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn three_or_more_recovery_segments_preserve_unicode_newlines_and_manual_enter(
        before in text(), after in text(), mask in any::<u64>(),
        schedule in prop::collection::vec((any::<usize>(), any::<bool>(), any::<bool>()), 3..25),
    ) {
        let clipboard = format!("{before}\r\n{after}Z");
        recover_many_segments(&clipboard, mask, &schedule)?;
    }

    #[test]
    fn expired_prefix_uses_the_original_snapshot_and_never_consumes_the_later_enter(
        before in text(), after in text(), mask in any::<u64>(), at in any::<usize>(),
    ) {
        let clipboard = format!("{before}\r\n{after}Z");
        let wire = selective_wire(&clipboard, mask);
        let total = records(&wire, false).len();
        let split = 1 + at % (total - 2);
        recover_split(&clipboard, &wire, split);
    }

    #[test]
    fn recognized_multiline_paste_preserves_unicode_and_the_later_manual_enter(
        before in text(), after in text(), collapse_crlf in any::<bool>(),
        separator in prop::sample::select(vec!["\r\n", "\r", "\n"]),
    ) {
        let clipboard = format!("{before}{separator}{after}");
        let mut queue = records(&clipboard, collapse_crlf);
        let paste_records = queue.len();
        queue.push(enter());
        let result = Matcher::default().classify(&queue, &clipboard, Instant::now());
        match result {
            Classification::Matched { consumed_records, text } => {
                prop_assert_eq!(consumed_records, paste_records);
                prop_assert_eq!(text, normalized(&clipboard));
                prop_assert!(queue[consumed_records].is_some_and(|r| r.down && r.character == 13));
            }
            other => prop_assert!(false, "complete paste was not recognized: {other:?}"),
        }
    }

    #[test]
    fn independent_crlf_choices_preserve_unicode_and_manual_enter(
        before in text(), after in text(), mask in any::<u64>(),
    ) {
        let clipboard = format!("{before}\r\n{after}");
        let wire = selective_wire(&clipboard, mask);
        let mut queue = records(&wire, false);
        let paste_records = queue.len();
        queue.push(enter());
        let mut matcher = Matcher::default();
        prop_assert_eq!(matcher.classify(&queue, &clipboard, Instant::now()),
            Classification::Matched { consumed_records: paste_records, text: normalized(&clipboard) });
        prop_assert!(!matcher.has_pending_crlf_tail());
        prop_assert!(queue[paste_records].is_some_and(|r| r.down && r.character == 13));
    }

    #[test]
    fn host_wide_cr_or_lf_translation_preserves_text_and_manual_enter(
        before in text(), after in text(), use_cr in any::<bool>(),
    ) {
        let clipboard = format!("{before}\r\n{after}");
        let wire = if use_cr { normalized(&clipboard).replace('\n', "\r") } else { normalized(&clipboard) };
        let mut queue = records(&wire, false);
        let paste_records = queue.len();
        queue.push(enter());
        match Matcher::default().classify(&queue, &clipboard, Instant::now()) {
            Classification::Matched { consumed_records, text } => {
                prop_assert_eq!(consumed_records, paste_records);
                prop_assert_eq!(text, normalized(&clipboard));
                prop_assert!(queue[consumed_records].is_some_and(|r| r.down && r.character == 13));
            }
            other => prop_assert!(false, "translated paste was not recognized: {other:?}"),
        }
    }

    #[test]
    fn incomplete_ambiguous_prefix_is_never_reported_as_a_complete_paste(
        prefix in text(), suffix in text(), collapse_crlf in any::<bool>(),
    ) {
        // The sentinel makes the queue strictly shorter than the expected text,
        // even when CRLF is represented by one native key record.
        let clipboard = format!("{prefix}\n{suffix}END");
        let queue = records(&format!("{prefix}\n"), collapse_crlf);
        let now = Instant::now();
        let mut matcher = Matcher::default();
        prop_assert!(matches!(matcher.classify(&queue, &clipboard, now),
            Classification::NoMatch | Classification::Wait(_)));
        match matcher.classify(&queue, &clipboard, now + Duration::from_millis(75)) {
            Classification::RecoveredPrefix { consumed_records, text } => {
                prop_assert_eq!(consumed_records, queue.len());
                prop_assert!(normalized(&clipboard).starts_with(&text));
                prop_assert!(text.len() < normalized(&clipboard).len());
                prop_assert!(matcher.is_recovering());
            }
            other => prop_assert!(false, "incomplete observed prefix escaped recovery: {other:?}"),
        }
    }

    #[test]
    fn modified_physical_keys_cannot_be_claimed_as_clipboard_text(
        body in text(), modifier in prop::sample::select(vec![1u32, 2, 4, 8]),
    ) {
        let clipboard = format!("X{body}\n");
        let mut queue = records(&clipboard, false);
        queue[0].as_mut().unwrap().modifiers = modifier;
        prop_assert_eq!(Matcher::default().classify(&queue, &clipboard, Instant::now()),
            Classification::NoMatch);
    }

    #[test]
    fn a_delayed_crlf_tail_consumes_only_the_lf_and_not_the_next_manual_enter(body in text()) {
        let clipboard = format!("{body}\r\n");
        // Only the last LF is absent. Earlier line endings stay fully delivered.
        let prefix = records(&format!("{body}\r"), false);
        let now = Instant::now();
        let mut matcher = Matcher::default();
        prop_assert!(matches!(matcher.classify(&prefix, &clipboard, now), Classification::Wait(_)));
        match matcher.classify(&prefix, &clipboard, now + Duration::from_millis(75)) {
            Classification::Matched { consumed_records, text } => {
                prop_assert_eq!(consumed_records, prefix.len());
                prop_assert_eq!(text, normalized(&clipboard));
            }
            other => prop_assert!(false, "CRLF prefix did not settle: {other:?}"),
        }
        prop_assert_eq!(matcher.classify_crlf_tail::<Record>(&[None]), TailClassification::Waiting);
        let mut tail = records("\n", false);
        let lf_records = tail.len();
        tail.push(enter());
        prop_assert_eq!(matcher.classify_crlf_tail(&tail),
            TailClassification::Matched { consumed_records: lf_records });
        prop_assert!(tail[lf_records].is_some_and(|r| r.down && r.character == 13));
        prop_assert!(!matcher.has_pending_crlf_tail());
    }
}
