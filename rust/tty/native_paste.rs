//! Match legacy Windows console paste records to the current clipboard.
//!
//! ConHost can synthesize ordinary-looking key records for a right-click
//! paste. These records do not carry paste provenance, so the only safe
//! positive classification available to this caller is an exact, complete
//! match against the clipboard snapshot. An ambiguous prefix is held briefly;
//! on expiry only the observed matching prefix is recovered as editable text.
//! Untagged physical Enter and a matching pasted CR remain indistinguishable.

use std::time::{Duration, Instant};

/// Native console input record fields needed for text-paste classification.
///
/// The Windows queue adapter should implement this for key records and return
/// `None` for mouse, resize, and other console records.
pub(super) trait KeyRecord {
    fn key_down(&self) -> bool;
    fn repeat_count(&self) -> u16;
    fn virtual_key(&self) -> u16;
    fn scan_code(&self) -> u16;
    fn character(&self) -> u16;
    fn modifiers(&self) -> u32;
}

/// Result of comparing the currently queued native records to a clipboard
/// snapshot. `consumed_records` ends at the paste tail, leaving later physical
/// input such as a hand-typed Enter in the queue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Classification {
    NoMatch,
    Wait(Duration),
    Matched {
        consumed_records: usize,
        text: String,
    },
    /// The full clipboard has not been observed. Insert only this proven
    /// prefix, diagnose recovery, and retain the snapshot for later polls.
    RecoveredPrefix {
        consumed_records: usize,
        text: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TailClassification {
    NotPending,
    Waiting,
    Boundary { record_index: usize },
    Matched { consumed_records: usize },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FirstRecord {
    virtual_key: u16,
    scan_code: u16,
    character: u16,
    modifiers: u32,
}

#[derive(Clone, Copy, Debug)]
struct Completion {
    consumed_records: usize,
    pending_lf: bool,
}

#[derive(Clone, Copy, Debug)]
struct WireRun {
    character: u16,
    start: usize,
    end: usize,
    minimum: usize,
    maximum: usize,
}

/// A host may drop the LF of each CRLF independently. Within a run of N LFs
/// after a CR this permits N or N-1 LFs, never fewer: the other LFs are separate
/// clipboard newlines. Runs avoid enumerating exponentially many wire views.
fn wire_run(units: &[u16], start: usize, collapse_crlf: bool) -> Option<WireRun> {
    let &character = units.get(start)?;
    let mut end = start + 1;
    while units.get(end) == Some(&character) {
        end += 1;
    }
    let maximum = end - start;
    let optional = collapse_crlf
        && character == u16::from(b'\n')
        && start > 0
        && units[start - 1] == u16::from(b'\r');
    Some(WireRun {
        character,
        start,
        end,
        minimum: maximum - usize::from(optional),
        maximum,
    })
}

#[derive(Clone, Copy, Debug)]
struct WireCursor {
    run: Option<WireRun>,
    position: usize,
    started: bool,
    viable: bool,
    completion: Option<Completion>,
}

impl WireCursor {
    fn new(expected: &[u16], collapse_crlf: bool) -> Self {
        Self {
            run: wire_run(expected, 0, collapse_crlf),
            position: 0,
            started: false,
            viable: true,
            completion: None,
        }
    }

    fn observe(
        &mut self,
        expected: &[u16],
        collapse_crlf: bool,
        character: u16,
        record_end: usize,
    ) {
        if !self.viable {
            return;
        }
        while let Some(run) = self.run {
            if run.character == character && self.position < run.maximum {
                self.position += 1;
                self.started = true;
                let final_run = run.end == expected.len();
                let optional_tail = collapse_crlf
                    && self.position == run.maximum
                    && run.character == u16::from(b'\r')
                    && expected.get(run.end..) == Some(&[u16::from(b'\n')][..]);
                if (final_run && self.position >= run.minimum) || optional_tail {
                    self.completion = Some(Completion {
                        consumed_records: record_end,
                        pending_lf: optional_tail || self.position < run.maximum,
                    });
                }
                return;
            }
            if self.position < run.minimum {
                break;
            }
            self.run = wire_run(expected, run.end, collapse_crlf);
            self.position = 0;
        }
        self.viable = false;
        // A following distinct key settles an optional LF, but remains queued.
        if let Some(completion) = self.completion.as_mut() {
            completion.pending_lf = false;
        }
    }

    fn key_up(&mut self, record_end: usize) {
        if self.viable {
            if let Some(completion) = self.completion.as_mut() {
                completion.consumed_records = record_end;
            }
        }
    }

    fn needs_more(&self) -> bool {
        self.viable
            && (self.completion.is_none() || self.completion.is_some_and(|done| done.pending_lf))
    }

    fn source_progress(&self) -> usize {
        self.run.map_or(0, |run| run.start + self.position)
    }

    fn expects_crlf_companion(&self, expected: &[u16]) -> bool {
        self.viable
            && self.run.is_some_and(|run| {
                run.character == u16::from(b'\r')
                    && self.position == run.maximum
                    && expected.get(run.end) == Some(&u16::from(b'\n'))
            })
    }
}

#[derive(Clone, Copy, Debug)]
struct MatchProgress {
    exact: WireCursor,
    legacy: WireCursor,
    previous_cr: bool,
    records: usize,
}

struct Scan {
    boundary: bool,
    key_boundary: bool,
}

impl MatchProgress {
    fn new(exact: &[u16], normalized: &[u16]) -> Self {
        Self {
            exact: WireCursor::new(exact, true),
            legacy: WireCursor::new(normalized, false),
            previous_cr: false,
            records: 0,
        }
    }

    fn scan<R: KeyRecord>(
        &mut self,
        records: &[Option<R>],
        exact: &[u16],
        normalized: &[u16],
    ) -> Scan {
        let base = self.records;
        let crlf_suffix = exact.ends_with(&[13, 10]);
        let mut result = Scan {
            boundary: false,
            key_boundary: false,
        };
        for (index, record) in records.iter().enumerate() {
            let Some(record) = record else {
                result.boundary = true;
                break;
            };
            let end = base + index + 1;
            if !record.key_down() {
                self.exact.key_up(end);
                self.legacy.key_up(end);
                self.records = end;
                continue;
            }
            let character = record.character();

            // ConPTY may encode the LF immediately following a pasted CR as
            // an adjacent Ctrl down, Ctrl+LF down/up, Ctrl up transaction.
            // Treat that exact four-record shape as one logical LF only while
            // this candidate has already consumed the clipboard CR and the
            // exact wire cursor is still waiting for its LF. A partial shape
            // is held for the next poll; every other Ctrl record is a normal
            // input boundary and remains queued for crossterm.
            if self.previous_cr
                && self.exact.expects_crlf_companion(exact)
                && self.legacy.viable
            {
                match ctrl_lf_scaffold(&records[index..]) {
                    CtrlLfScaffold::Complete => {
                        let logical_end = end + 3;
                        match preview_ctrl_lf_suffix(
                            &records[index..],
                            exact,
                            self.exact,
                            logical_end,
                        ) {
                            CtrlLfPreview::Incomplete => {
                                // Keep the Ctrl prefix at the queue head and
                                // retain this cursor for another bounded poll.
                                // The remaining clipboard suffix may simply
                                // not have arrived yet. If it never does, the
                                // normal retry deadline recovers only the
                                // already proven prefix before crossterm sees
                                // the still-queued physical Ctrl+Enter.
                                return result;
                            }
                            CtrlLfPreview::Mismatch => {
                                // A physical Ctrl+Enter followed by text that
                                // differs from the snapshot remains ordinary
                                // input, including all four modifier records.
                                result.boundary = true;
                                result.key_boundary = true;
                                break;
                            }
                            CtrlLfPreview::Complete => {}
                        }
                        self.exact.observe(exact, true, u16::from(b'\n'), logical_end);
                        // The normalized cursor consumed the LF when it saw
                        // the preceding CR. Finish that logical unit without
                        // feeding it a duplicate character.
                        self.legacy.key_up(logical_end);
                        if let Some(completion) = self.legacy.completion.as_mut() {
                            completion.pending_lf = false;
                        }
                        self.previous_cr = false;
                        self.records = logical_end;
                        // The loop's slice still contains the four scaffold
                        // records. They were consumed as a unit, so continue
                        // after them rather than reclassifying any as input.
                        let consumed = index + 4;
                        if consumed < records.len() {
                            let tail = self.scan(&records[consumed..], exact, normalized);
                            result.boundary |= tail.boundary;
                            result.key_boundary |= tail.key_boundary;
                        }
                        return result;
                    }
                    CtrlLfScaffold::Prefix => return result,
                    CtrlLfScaffold::Invalid(_) => {
                        result.boundary = true;
                        result.key_boundary = true;
                        break;
                    }
                    CtrlLfScaffold::NotApplicable => {}
                }
            }
            if record.repeat_count() != 1 || record.modifiers() & MODIFIER_MASK != 0 {
                result.boundary = true;
                result.key_boundary = true;
                break;
            }
            if character == 0 && record.virtual_key() == VK_SHIFT {
                self.records = end;
                continue;
            }
            if record.scan_code() == 0
                || !is_paste_character(character)
                || (character == 13 && self.exact.completion.is_some())
            {
                result.boundary = true;
                result.key_boundary = true;
                break;
            }
            let before = (self.exact, self.legacy, self.previous_cr);
            self.exact.observe(exact, true, character, end);
            if character == 10 && self.previous_cr {
                self.previous_cr = false;
                if self.legacy.completion.is_none() || crlf_suffix {
                    self.legacy.key_up(end);
                    if self.legacy.viable {
                        if let Some(completion) = self.legacy.completion.as_mut() {
                            completion.pending_lf = false;
                        }
                    }
                } else {
                    self.legacy.viable = false;
                }
            } else {
                self.previous_cr = character == 13;
                self.legacy.observe(
                    normalized,
                    false,
                    if self.previous_cr { 10 } else { character },
                    end,
                );
                if self.legacy.viable && self.previous_cr && crlf_suffix {
                    if let Some(completion) = self.legacy.completion.as_mut() {
                        completion.pending_lf = true;
                    }
                }
            }
            if !self.exact.viable && !self.legacy.viable && self.completion().is_none() {
                // Leave the first mismatching key in the queue. The already
                // observed prefix can still contain a CR that must stay draft.
                (self.exact, self.legacy, self.previous_cr) = before;
                result.boundary = true;
                result.key_boundary = true;
                break;
            }
            self.records = end;
            if !self.exact.viable && (!self.legacy.viable || self.exact.completion.is_some()) {
                result.boundary = true;
                result.key_boundary = true;
                break;
            }
        }
        result
    }

    fn completion(&self) -> Option<Completion> {
        self.exact.completion.or(self.legacy.completion)
    }

    fn has_prefix(&self) -> bool {
        (self.exact.viable && self.exact.started) || (self.legacy.viable && self.legacy.started)
    }
}

#[derive(Debug)]
struct Snapshot {
    exact: Vec<u16>,
    normalized: Vec<u16>,
    /// The candidate's records remain queued until completion or recovery.
    /// Retain cursor progress and scan only newly appended records, so retries
    /// never rediscover any long run already reached in the snapshot.
    waiting: MatchProgress,
    first: FirstRecord,
    started: Instant,
    attempts: u8,
    recovery: Option<MatchProgress>,
    emitted: usize,
    normalized_source: usize,
    normalized_progress: usize,
    normalized_previous_cr: bool,
}

impl Snapshot {
    fn prefix_text(&mut self, progress: &MatchProgress, complete: bool, finish: bool) -> String {
        let mut proven = self.normalized.len();
        if !complete {
            if progress.exact.viable {
                let source = progress.exact.source_progress();
                while self.normalized_source < source {
                    let character = self.exact[self.normalized_source];
                    if character != 10 || !self.normalized_previous_cr {
                        self.normalized_progress += 1;
                    }
                    self.normalized_previous_cr = character == 13;
                    self.normalized_source += 1;
                }
                proven = proven.min(self.normalized_progress);
            }
            if progress.legacy.viable {
                proven = proven.min(progress.legacy.source_progress());
            }
        }
        // A split supplementary character is not permission to emit its low
        // surrogate from the snapshot before that record has actually arrived.
        if !finish
            && proven > self.emitted
            && (0xd800..=0xdbff).contains(&self.normalized[proven - 1])
        {
            proven -= 1;
        }
        let text = String::from_utf16_lossy(&self.normalized[self.emitted..proven]);
        self.emitted = proven;
        text
    }
}

/// State for an ambiguous clipboard-matching prefix. The records themselves
/// stay in the console queue while this deadline is pending.
#[derive(Debug, Default)]
pub(super) struct Matcher {
    snapshot: Option<Snapshot>,
    /// A terminal CR may be the first half of a CRLF pair whose LF arrives
    /// after the bounded clipboard-match wait. Suppress only that exact LF.
    pending_crlf_lf: bool,
}

const RETRY_INTERVAL: Duration = Duration::from_millis(15);
const RETRY_BUDGET: Duration = Duration::from_millis(75);
const MAX_RETRIES: u8 = 5;
const VK_SHIFT: u16 = 0x10;
const VK_CONTROL: u16 = 0x11;
const VK_RETURN: u16 = 0x0d;
const SCAN_CONTROL: u16 = 29;
const SCAN_RETURN: u16 = 28;
const CTRL_MODIFIER: u32 = 0x08;
const MODIFIER_MASK: u32 = 0x0f;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CtrlLfScaffold {
    /// The first queued record is not the ConPTY Ctrl+LF prefix. Continue
    /// with the ordinary delayed-LF matcher.
    NotApplicable,
    /// A valid prefix is present, but all four adjacent records have not
    /// arrived yet. The queue must remain untouched until it is complete.
    Prefix,
    Complete,
    /// A Ctrl prefix was followed by a different record. The returned index
    /// is the first record that must remain available to ordinary input.
    Invalid(usize),
}

/// ConPTY's Ctrl+LF transaction used for a CRLF clipboard tail is a very
/// specific four-record sequence. Do not treat arbitrary Ctrl-modified text
/// as paste data: Ctrl+CR and Ctrl+letter must remain ordinary shortcuts.
fn ctrl_lf_scaffold<R: KeyRecord>(records: &[Option<R>]) -> CtrlLfScaffold {
    let Some(Some(first)) = records.first() else {
        return CtrlLfScaffold::NotApplicable;
    };
    let is_control_down = first.key_down()
        && first.repeat_count() == 1
        && first.virtual_key() == VK_CONTROL
        && first.scan_code() == SCAN_CONTROL
        && first.character() == 0
        && first.modifiers() == CTRL_MODIFIER;
    if !is_control_down {
        return CtrlLfScaffold::NotApplicable;
    }
    const SHAPE: [(bool, u16, u16, u16, u32); 4] = [
        (true, VK_CONTROL, SCAN_CONTROL, 0, CTRL_MODIFIER),
        (true, VK_RETURN, SCAN_RETURN, b'\n' as u16, CTRL_MODIFIER),
        (false, VK_RETURN, SCAN_RETURN, b'\n' as u16, CTRL_MODIFIER),
        (false, VK_CONTROL, SCAN_CONTROL, 0, 0),
    ];
    for (index, &(down, virtual_key, scan_code, character, modifiers)) in SHAPE.iter().enumerate().skip(1) {
        let Some(slot) = records.get(index) else {
            return CtrlLfScaffold::Prefix;
        };
        let Some(record) = slot else {
            return CtrlLfScaffold::Invalid(index);
        };
        if record.key_down() != down
            || record.repeat_count() != 1
            || record.virtual_key() != virtual_key
            || record.scan_code() != scan_code
            || record.character() != character
            || record.modifiers() != modifiers
        {
            return CtrlLfScaffold::Invalid(index);
        }
    }
    CtrlLfScaffold::Complete
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CtrlLfPreview {
    Incomplete,
    Complete,
    Mismatch,
}

/// A Ctrl+Enter keypress has the same four native records as ConPTY's pasted
/// Ctrl+LF. Before accepting it as paste, require the remaining clipboard
/// suffix to match through its end. If the clipboard ends at this CRLF there
/// is no distinguishing evidence, so preserve the physical shortcut.
fn preview_ctrl_lf_suffix<R: KeyRecord>(
    records: &[Option<R>],
    expected: &[u16],
    mut cursor: WireCursor,
    record_end: usize,
) -> CtrlLfPreview {
    let Some(run) = cursor.run else {
        return CtrlLfPreview::Mismatch;
    };
    if run.character != u16::from(b'\r')
        || cursor.position != run.maximum
        || expected.get(run.end) != Some(&u16::from(b'\n'))
        || run.end + 1 >= expected.len()
    {
        return CtrlLfPreview::Mismatch;
    }
    cursor.observe(expected, true, u16::from(b'\n'), record_end);
    if !cursor.viable {
        return CtrlLfPreview::Mismatch;
    }
    let mut index = 4;
    loop {
        if cursor.completion.is_some_and(|done| !done.pending_lf) {
            return CtrlLfPreview::Complete;
        }
        let Some(slot) = records.get(index) else {
            return CtrlLfPreview::Incomplete;
        };
        let Some(record) = slot else {
            return CtrlLfPreview::Mismatch;
        };
        let end = record_end.saturating_add(index - 4 + 1);
        if !record.key_down() {
            cursor.key_up(end);
            index += 1;
            continue;
        }
        if record.character() == 0
            && record.virtual_key() == VK_SHIFT
            && record.repeat_count() == 1
            && record.scan_code() != 0
            && record.modifiers() & (0x04 | 0x08) == 0
        {
            index += 1;
            continue;
        }
        if record.repeat_count() != 1
            || record.modifiers() & MODIFIER_MASK != 0
            || record.scan_code() == 0
            || !is_paste_character(record.character())
        {
            return CtrlLfPreview::Mismatch;
        }
        let was_pending = cursor.completion.is_some_and(|done| done.pending_lf);
        cursor.observe(expected, true, record.character(), end);
        if !cursor.viable {
            return if was_pending {
                CtrlLfPreview::Complete
            } else {
                CtrlLfPreview::Mismatch
            };
        }
        index += 1;
    }
}

impl Matcher {
    pub(super) fn has_pending_crlf_tail(&self) -> bool {
        self.pending_crlf_lf
    }

    pub(super) fn classify_crlf_tail<R: KeyRecord>(
        &mut self,
        records: &[Option<R>],
    ) -> TailClassification {
        if !self.pending_crlf_lf {
            return TailClassification::NotPending;
        }
        // This completed candidate has no remaining clipboard suffix. A
        // Ctrl+Enter tail is indistinguishable from a terminal Ctrl+LF paste,
        // so preserve the physical shortcut; recognition is only safe while
        // an active snapshot can validate text after the CRLF.
        for (index, record) in records.iter().enumerate() {
            let Some(record) = record else {
                // A resize/focus event is a hard boundary. Leave it for
                // crossterm and keep the pending LF check for the next poll.
                return TailClassification::Waiting;
            };
            if !record.key_down() || (record.character() == 0 && record.virtual_key() == VK_SHIFT) {
                continue;
            }
            if record.character() == u16::from(b'\n')
                && record.repeat_count() == 1
                && record.scan_code() != 0
                && record.modifiers() & MODIFIER_MASK == 0
            {
                let mut consumed_records = index + 1;
                for (tail_index, tail) in records.iter().enumerate().skip(consumed_records) {
                    match tail {
                        None => break,
                        Some(tail) if !tail.key_down() => consumed_records = tail_index + 1,
                        Some(tail) if tail.character() == 0 && tail.virtual_key() == VK_SHIFT => {}
                        Some(_) => break,
                    }
                }
                self.pending_crlf_lf = false;
                self.snapshot = None;
                return TailClassification::Matched { consumed_records };
            }
            // A different physical key ends the CRLF look-ahead and must
            // remain available to ordinary input handling below.
            self.pending_crlf_lf = false;
            self.snapshot = None;
            return TailClassification::Boundary {
                record_index: index,
            };
        }
        TailClassification::Waiting
    }

    /// Inspect a bounded native queue snapshot. The helper never consumes
    /// input; its caller consumes exactly `consumed_records` after a match.
    pub(super) fn classify<R: KeyRecord>(
        &mut self,
        records: &[Option<R>],
        clipboard: &str,
        now: Instant,
    ) -> Classification {
        match self.classify_crlf_tail(records) {
            TailClassification::Matched { consumed_records } => {
                return Classification::Matched {
                    consumed_records,
                    text: String::new(),
                };
            }
            TailClassification::Waiting => return Classification::NoMatch,
            TailClassification::NotPending | TailClassification::Boundary { .. } => {}
        }

        let mut snapshot = if let Some(snapshot) = self.snapshot.take() {
            snapshot
        } else {
            if clipboard.is_empty() {
                return Classification::NoMatch;
            }
            let Some(first) = first_record(records) else {
                return Classification::NoMatch;
            };
            let expected = clipboard.encode_utf16().next().expect("nonempty clipboard");
            let newline = |character| if character == 13 { 10 } else { character };
            if first.character != expected && newline(first.character) != newline(expected) {
                // Ordinary typing with an unrelated large clipboard must not
                // allocate or scan that clipboard merely to reject its head.
                return Classification::NoMatch;
            }
            if !clipboard.contains(['\r', '\n']) {
                return Classification::NoMatch;
            }
            let exact: Vec<u16> = clipboard.encode_utf16().collect();
            let normalized = normalized_utf16(clipboard, exact.len());
            let waiting = MatchProgress::new(&exact, &normalized);
            Snapshot {
                exact,
                normalized,
                waiting,
                first,
                started: now,
                attempts: 0,
                recovery: None,
                emitted: 0,
                normalized_source: 0,
                normalized_progress: 0,
                normalized_previous_cr: false,
            }
        };
        let recovering = snapshot.recovery.is_some();
        if !recovering && first_record(records) != Some(snapshot.first) {
            // Another input owner changed the retained head. It is no longer
            // evidence of the same candidate; leave the new head untouched.
            return Classification::NoMatch;
        }
        let mut progress = snapshot.recovery.take().unwrap_or(snapshot.waiting);
        let base = if recovering { progress.records } else { 0 };
        let offset = if recovering { 0 } else { progress.records };
        let Some(new_records) = records.get(offset..) else {
            // An independent owner removed part of the queued candidate. The
            // retained position no longer describes this queue; do not apply
            // it to a new head that happens to use the same character.
            return Classification::NoMatch;
        };
        let scan = progress.scan(new_records, &snapshot.exact, &snapshot.normalized);
        let completion = progress.completion();
        let waiting = !scan.boundary
            && (progress.exact.needs_more()
                || (progress.exact.completion.is_none() && progress.legacy.needs_more()));
        let can_retry = snapshot.attempts < MAX_RETRIES
            && now.saturating_duration_since(snapshot.started) < RETRY_BUDGET;
        if !recovering
            && can_retry
            && ((completion.is_some() && waiting)
                || (completion.is_none() && progress.has_prefix() && !scan.boundary))
        {
            snapshot.attempts += 1;
            snapshot.waiting = progress;
            self.snapshot = Some(snapshot);
            return Classification::Wait(RETRY_INTERVAL);
        }
        if let Some(completion) = completion {
            self.pending_crlf_lf = completion.pending_lf && !scan.key_boundary;
            let text = snapshot.prefix_text(&progress, true, true);
            let consumed_records = completion.consumed_records.saturating_sub(base);
            return if recovering {
                Classification::RecoveredPrefix {
                    consumed_records,
                    text,
                }
            } else {
                Classification::Matched {
                    consumed_records,
                    text,
                }
            };
        }
        if progress.has_prefix() {
            let consumed_records = progress.records - base;
            let text = snapshot.prefix_text(&progress, false, scan.key_boundary);
            if !scan.key_boundary {
                snapshot.recovery = Some(progress);
                self.snapshot = Some(snapshot);
            }
            if consumed_records > 0 || !text.is_empty() {
                return Classification::RecoveredPrefix {
                    consumed_records,
                    text,
                };
            }
        }
        Classification::NoMatch
    }

    /// A candidate owns one clipboard snapshot from its first wait through
    /// recovery. Callers must not reread the clipboard while this is true.
    pub(super) fn has_snapshot(&self) -> bool {
        self.snapshot.is_some()
    }

    pub(super) fn is_recovering(&self) -> bool {
        self.snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.recovery.is_some())
    }

    /// Only an input owner that has established a real key boundary may clear
    /// this state. A modal handoff alone is not such evidence: its unread CR
    /// could still be part of the recovering payload.
    pub(super) fn clear_snapshot(&mut self) {
        self.snapshot = None;
    }
}

fn first_record<R: KeyRecord>(records: &[Option<R>]) -> Option<FirstRecord> {
    records.iter().flatten().find_map(|record| {
        (record.key_down()
            && record.repeat_count() == 1
            && record.scan_code() != 0
            && record.character() != 0
            && record.modifiers() & MODIFIER_MASK == 0)
            .then_some(FirstRecord {
                virtual_key: record.virtual_key(),
                scan_code: record.scan_code(),
                character: record.character(),
                modifiers: record.modifiers(),
            })
    })
}

fn normalized_utf16(text: &str, maximum_units: usize) -> Vec<u16> {
    // Normalizing CRLF can only shorten this UTF-16 snapshot. One reservation
    // avoids retaining old and new allocations during repeated Vec growth.
    let mut result = Vec::with_capacity(maximum_units);
    let mut previous_cr = false;
    for character in text.encode_utf16() {
        if character != 10 || !previous_cr {
            result.push(if character == 13 { 10 } else { character });
        }
        previous_cr = character == 13;
    }
    result
}

fn is_paste_character(character: u16) -> bool {
    character == u16::from(b'\r')
        || character == u16::from(b'\n')
        || character == u16::from(b'\t')
        || character >= u16::from(b' ')
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{Classification, KeyRecord, Matcher, TailClassification};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Record {
        down: bool,
        repeat: u16,
        virtual_key: u16,
        scan_code: u16,
        character: u16,
        modifiers: u32,
    }

    impl KeyRecord for Record {
        fn key_down(&self) -> bool {
            self.down
        }

        fn repeat_count(&self) -> u16 {
            self.repeat
        }

        fn virtual_key(&self) -> u16 {
            self.virtual_key
        }

        fn scan_code(&self) -> u16 {
            self.scan_code
        }

        fn character(&self) -> u16 {
            self.character
        }

        fn modifiers(&self) -> u32 {
            self.modifiers
        }
    }

    fn text_records(text: &str, collapse_crlf: bool) -> Vec<Option<Record>> {
        let text = if collapse_crlf {
            text.replace("\r\n", "\r")
        } else {
            text.to_owned()
        };
        text.encode_utf16()
            .flat_map(|character| {
                let virtual_key = match character {
                    9 => 9,
                    13 | 10 => 13,
                    value => u16::from(value as u8),
                };
                let scan_code = if virtual_key == 13 {
                    28
                } else {
                    1 + u16::from(character % 100)
                };
                let key = Record {
                    down: true,
                    repeat: 1,
                    virtual_key,
                    scan_code,
                    character,
                    modifiers: 0,
                };
                [Some(key), Some(Record { down: false, ..key })]
            })
            .collect()
    }

    fn manual_enter() -> Option<Record> {
        Some(Record {
            down: true,
            repeat: 1,
            virtual_key: 13,
            scan_code: 28,
            character: 13,
            modifiers: 0,
        })
    }

    fn ctrl_lf_scaffold_records() -> Vec<Option<Record>> {
        [
            Record { down: true, repeat: 1, virtual_key: 17, scan_code: 29, character: 0, modifiers: 8 },
            Record { down: true, repeat: 1, virtual_key: 13, scan_code: 28, character: 10, modifiers: 8 },
            Record { down: false, repeat: 1, virtual_key: 13, scan_code: 28, character: 10, modifiers: 8 },
            Record { down: false, repeat: 1, virtual_key: 17, scan_code: 29, character: 0, modifiers: 0 },
        ].into_iter().map(Some).collect()
    }

    fn clipboard_with_ctrl_lf_tail() -> (String, Vec<Option<Record>>, usize) {
        let clipboard = "first\r\nSECOND".to_owned();
        let mut records = text_records("first\r", false);
        records.extend(ctrl_lf_scaffold_records());
        let mut shifted_s = vec![Some(Record {
            down: true, repeat: 1, virtual_key: 16, scan_code: 42,
            character: 0, modifiers: 0,
        })];
        let key = Record {
            down: true, repeat: 1, virtual_key: b'S' as u16, scan_code: 31,
            character: b'S' as u16, modifiers: 0x10,
        };
        shifted_s.extend([Some(key), Some(Record { down: false, ..key })]);
        shifted_s.push(Some(Record {
            down: false, repeat: 1, virtual_key: 16, scan_code: 42,
            character: 0, modifiers: 0,
        }));
        records.extend(shifted_s);
        records.extend(text_records("ECOND", false));
        let paste_records = records.len();
        records.push(manual_enter());
        (clipboard, records, paste_records)
    }

    #[test]
    fn matches_conhost_style_nonzero_scan_records_and_keeps_manual_enter() {
        for clipboard in ["first\r\nsecond", "first\nsecond", "\r\nbody\r\n"] {
            for collapse_crlf in [false, true] {
                let mut records = text_records(clipboard, collapse_crlf);
                let paste_len = records.len();
                records.push(manual_enter());
                let mut matcher = Matcher::default();
                let result = matcher.classify(&records, clipboard, Instant::now());
                let Classification::Matched {
                    consumed_records,
                    text,
                } = result
                else {
                    panic!("ConHost-style paste was not matched: {clipboard:?}");
                };
                assert_eq!(text, clipboard.replace("\r\n", "\n").replace('\r', "\n"));
                assert_eq!(consumed_records, paste_len);
                assert_eq!(records[consumed_records], manual_enter());
            }
        }
    }

    #[test]
    fn a_single_newline_clipboard_is_still_matched_as_draft_text() {
        let records = text_records("\r\n", false);
        let mut matcher = Matcher::default();
        assert_eq!(
            matcher.classify(&records, "\r\n", Instant::now()),
            Classification::Matched {
                consumed_records: records.len(),
                text: "\n".to_owned(),
            }
        );
    }

    #[test]
    fn a_late_crlf_companion_is_suppressed_across_resize_without_swallowing_enter() {
        let clipboard = "body\r\n";
        let prefix = text_records("body\r", false);
        let started = Instant::now();
        let mut matcher = Matcher::default();
        assert!(matches!(
            matcher.classify(&prefix, clipboard, started),
            Classification::Wait(_)
        ));
        assert_eq!(
            matcher.classify(&prefix, clipboard, started + Duration::from_millis(75)),
            Classification::Matched {
                consumed_records: prefix.len(),
                text: "body\n".to_owned(),
            }
        );

        let resize = vec![None];
        let mut after_resize = resize.clone();
        after_resize.extend(text_records("\n", false));
        after_resize.push(manual_enter());
        assert_eq!(
            matcher.classify(
                &after_resize,
                clipboard,
                started + Duration::from_millis(90)
            ),
            Classification::NoMatch,
            "the resize must remain a delivery boundary"
        );

        let late_lf = &after_resize[1..];
        assert_eq!(
            matcher.classify(late_lf, clipboard, started + Duration::from_millis(105)),
            Classification::Matched {
                consumed_records: 2,
                text: String::new(),
            },
            "the LF half of an already-inserted CRLF must not become Enter"
        );
        assert_eq!(late_lf[2], manual_enter());
    }

    #[test]
    fn every_record_split_stays_editable_and_classifies_only_a_complete_match() {
        let clipboard = "line one\r\nsecond line";
        let records = text_records(clipboard, true);
        for split in 0..=records.len() {
            let now = Instant::now();
            let mut matcher = Matcher::default();
            let first = &records[..split];
            let mut result = matcher.classify(first, clipboard, now);
            if split < records.len() {
                if let Classification::Matched {
                    consumed_records,
                    text,
                } = result
                {
                    assert_eq!(consumed_records, split);
                    assert_eq!(text, clipboard.replace("\r\n", "\n"));
                    assert!(
                        records[split..]
                            .iter()
                            .all(|record| record.is_some_and(|record| !record.key_down()))
                    );
                    continue;
                }
                assert!(matches!(
                    result,
                    Classification::Wait(_) | Classification::NoMatch
                ));
                let mut combined = first.to_vec();
                combined.extend_from_slice(&records[split..]);
                result = matcher.classify(&combined, clipboard, now + Duration::from_millis(15));
                assert!(matches!(result, Classification::Matched { .. }));
            } else {
                assert!(matches!(result, Classification::Matched { .. }));
            }
        }
    }

    #[test]
    fn mismatch_is_unconsumed_but_an_expired_prefix_stays_editable() {
        let mut matcher = Matcher::default();
        let mismatch = text_records("different\r", false);
        assert_eq!(
            matcher.classify(&mismatch, "expected\nbody", Instant::now()),
            Classification::NoMatch
        );

        let prefix = text_records("expected", false);
        let now = Instant::now();
        assert!(matches!(
            matcher.classify(&prefix, "expected\nbody", now),
            Classification::Wait(_)
        ));
        assert_eq!(
            matcher.classify(&prefix, "expected\nbody", now + Duration::from_millis(75)),
            Classification::RecoveredPrefix {
                consumed_records: prefix.len(),
                text: "expected".to_owned(),
            }
        );
        assert!(matcher.is_recovering());
    }

    #[test]
    fn shift_scaffold_and_utf16_surrogate_pairs_match_exactly() {
        let mut records = Vec::new();
        for character in "A👩‍💻\r\n尾".encode_utf16() {
            if character == u16::from(b'A') {
                records.push(Some(Record {
                    down: true,
                    repeat: 1,
                    virtual_key: 0x10,
                    scan_code: 42,
                    character: 0,
                    modifiers: 0,
                }));
            }
            let key = Record {
                down: true,
                repeat: 1,
                virtual_key: character,
                scan_code: if character == 13 { 28 } else { 31 },
                character,
                modifiers: 0,
            };
            records.extend([Some(key), Some(Record { down: false, ..key })]);
            if character == u16::from(b'A') {
                records.push(Some(Record {
                    down: false,
                    virtual_key: 0x10,
                    ..records[0].unwrap()
                }));
            }
        }
        let mut matcher = Matcher::default();
        assert!(matches!(
            matcher.classify(&records, "A👩‍💻\r\n尾", Instant::now()),
            Classification::Matched { .. }
        ));
    }

    #[test]
    fn conpty_ctrl_lf_after_matched_cr_is_folded_only_with_matching_clipboard_suffix() {
        let (clipboard, records, paste_records) = clipboard_with_ctrl_lf_tail();
        let mut matcher = Matcher::default();
        assert_eq!(
            matcher.classify(&records, &clipboard, Instant::now()),
            Classification::Matched {
                consumed_records: paste_records,
                text: "first\nSECOND".into(),
            }
        );
        assert_eq!(records[paste_records], manual_enter());
        assert!(!matcher.has_pending_crlf_tail());
    }

    #[test]
    fn conpty_ctrl_lf_scaffold_waits_across_every_native_record_split() {
        let (clipboard, records, paste_records) = clipboard_with_ctrl_lf_tail();
        for split in 1..paste_records {
            let now = Instant::now();
            let mut matcher = Matcher::default();
            let first = &records[..split];
            let initial = matcher.classify(first, &clipboard, now);
            match initial {
                Classification::Matched { consumed_records, text } => {
                    assert_eq!(text, "first\nSECOND", "split {split}");
                    assert_eq!(consumed_records, split, "split {split}");
                    assert!(records[split..paste_records].iter().all(|record| {
                        record.is_some_and(|record| !record.key_down())
                    }), "a complete match may leave only key-up records at split {split}");
                }
                Classification::Wait(_) => {
                    let result = matcher.classify(
                        &records,
                        "clipboard changed\n",
                        now + Duration::from_millis(15),
                    );
                    assert_eq!(
                        result,
                        Classification::Matched {
                            consumed_records: paste_records,
                            text: "first\nSECOND".into(),
                        },
                        "split {split}"
                    );
                }
                other => panic!("split Ctrl+LF scaffold escaped at {split}: {other:?}"),
            }
        }
    }

    #[test]
    fn a_physical_ctrl_enter_with_nonmatching_suffix_stays_queued() {
        let clipboard = "first\r\nSECOND";
        let mut records = text_records("first\r", false);
        let prefix_records = records.len();
        records.extend(ctrl_lf_scaffold_records());
        records.extend(text_records("different", false));
        records.push(manual_enter());

        let result = Matcher::default().classify(&records, clipboard, Instant::now());
        assert_eq!(
            result,
            Classification::RecoveredPrefix {
                consumed_records: prefix_records,
                text: "first\n".into(),
            }
        );
        assert_eq!(
            records[prefix_records],
            ctrl_lf_scaffold_records()[0],
            "the physical Ctrl+Enter key-down must remain queued"
        );
    }

    #[test]
    fn ctrl_lf_is_not_guessed_after_snapshot_tail_or_for_ctrl_cr_shortcuts() {
        let clipboard = "body\r\n";
        let prefix = text_records("body\r", false);
        let started = Instant::now();
        let mut matcher = Matcher::default();
        assert!(matches!(matcher.classify(&prefix, clipboard, started), Classification::Wait(_)));
        assert!(matches!(
            matcher.classify(&prefix, clipboard, started + Duration::from_millis(75)),
            Classification::Matched { .. }
        ));
        assert!(matcher.has_pending_crlf_tail());
        let ctrl_enter = ctrl_lf_scaffold_records();
        assert_eq!(
            matcher.classify_crlf_tail(&ctrl_enter),
            TailClassification::Boundary { record_index: 0 },
            "without a live clipboard suffix Ctrl+Enter remains physical input"
        );

        let mut physical_ctrl_cr = text_records("first\r", false);
        let prefix_len = physical_ctrl_cr.len();
        let mut shortcut = ctrl_lf_scaffold_records();
        let lf_down = shortcut[1].as_mut().unwrap();
        lf_down.character = 13;
        shortcut[2].as_mut().unwrap().character = 13;
        physical_ctrl_cr.extend(shortcut);
        physical_ctrl_cr.extend(text_records("SECOND", false));
        let result = Matcher::default().classify(
            &physical_ctrl_cr,
            "first\r\nSECOND",
            Instant::now(),
        );
        assert_eq!(
            result,
            Classification::RecoveredPrefix {
                consumed_records: prefix_len,
                text: "first\n".into(),
            },
            "Ctrl+CR is never reinterpreted as the clipboard's LF"
        );
        assert_eq!(physical_ctrl_cr[prefix_len], ctrl_lf_scaffold_records()[0]);
    }

    #[test]
    fn manual_key_modifiers_and_non_text_records_cannot_be_swallowed() {
        let mut matcher = Matcher::default();
        let mut records = text_records("body\r", false);
        if let Some(Some(record)) = records.first_mut() {
            record.modifiers = 0x08; // Ctrl+key is not paste text.
        }
        assert_eq!(
            matcher.classify(&records, "body\n", Instant::now()),
            Classification::NoMatch
        );

        let resize: Vec<Option<Record>> = vec![None];
        assert_eq!(
            matcher.classify(&resize, "body\n", Instant::now()),
            Classification::NoMatch
        );
    }
}
