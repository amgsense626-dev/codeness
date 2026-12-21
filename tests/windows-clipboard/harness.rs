#![cfg(all(test, windows))]

#[allow(dead_code)]
#[path = "../../rust/image_paste.rs"]
mod image_paste;
#[allow(dead_code)]
#[path = "../../rust/image_resizer.rs"]
mod image_resizer;

mod native_clipboard_tests {
    use std::cell::RefCell;
    use std::ffi::c_void;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::ptr::null_mut;
    use std::thread::sleep;
    use std::time::Duration;

    use super::image_paste::{ClipboardReader, Win32Clipboard};

    const CF_TEXT: u32 = 1;
    const CF_OEMTEXT: u32 = 7;
    const CF_UNICODETEXT: u32 = 13;
    const CF_LOCALE: u32 = 16;
    const OPT_IN: &str = "CODENESS_RUN_NATIVE_CLIPBOARD";
    const SENTINEL: &str =
        "Codeness clipboard sentinel — 你好, café, 😀\r\nsecond line's apostrophe\r\n第三行";
    const OPEN_ATTEMPTS: usize = 5;
    const RETRY_DELAY: Duration = Duration::from_millis(10);

    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenClipboard(owner: *mut c_void) -> i32;
        fn EmptyClipboard() -> i32;
        fn CloseClipboard() -> i32;
        fn EnumClipboardFormats(format: u32) -> u32;
        fn GetClipboardSequenceNumber() -> u32;
    }

    fn is_plain_text_format(format: u32) -> bool {
        matches!(format, CF_TEXT | CF_OEMTEXT | CF_UNICODETEXT | CF_LOCALE)
    }

    fn is_plain_text_only_formats(formats: &[u32]) -> bool {
        formats.contains(&CF_UNICODETEXT)
            && formats.iter().all(|format| is_plain_text_format(*format))
    }

    fn clipboard_formats() -> Option<Vec<u32>> {
        for attempt in 0..OPEN_ATTEMPTS {
            // SAFETY: A null owner requests the current desktop clipboard.
            if unsafe { OpenClipboard(null_mut()) } != 0 {
                let mut formats = Vec::new();
                let mut format = 0;
                let completed = loop {
                    // SAFETY: The clipboard is open and the previous format is
                    // either zero or a format returned by this call.
                    format = unsafe { EnumClipboardFormats(format) };
                    if format == 0 {
                        // Win32 documents that EnumClipboardFormats sets last
                        // error to ERROR_SUCCESS (0) when no formats remain.
                        break std::io::Error::last_os_error().raw_os_error() == Some(0);
                    }
                    formats.push(format);
                };
                // SAFETY: This branch owns the successful clipboard open and
                // closes it exactly once.
                unsafe {
                    CloseClipboard();
                }
                return completed.then_some(formats);
            }
            if attempt + 1 < OPEN_ATTEMPTS {
                sleep(RETRY_DELAY);
            }
        }
        None
    }

    fn clear_native_clipboard() -> bool {
        for attempt in 0..OPEN_ATTEMPTS {
            // SAFETY: A null owner requests the current desktop clipboard.
            if unsafe { OpenClipboard(null_mut()) } != 0 {
                // SAFETY: This branch owns the successful clipboard open.
                let emptied = unsafe { EmptyClipboard() } != 0;
                // SAFETY: This branch owns the successful clipboard open and
                // closes it exactly once.
                unsafe {
                    CloseClipboard();
                }
                return emptied;
            }
            if attempt + 1 < OPEN_ATTEMPTS {
                sleep(RETRY_DELAY);
            }
        }
        false
    }

    trait NativeClipboardOps {
        fn sequence_number(&self) -> u32;
        fn read_text(&self) -> Option<String>;
        fn write_text(&self, text: &str) -> bool;
        fn formats(&self) -> Option<Vec<u32>>;
        fn clear(&self) -> bool;
    }

    struct Win32ClipboardOps<'a>(&'a Win32Clipboard);

    impl NativeClipboardOps for Win32ClipboardOps<'_> {
        fn sequence_number(&self) -> u32 {
            // SAFETY: Querying the clipboard sequence number has no pointer
            // preconditions and never opens or modifies the clipboard.
            unsafe { GetClipboardSequenceNumber() }
        }

        fn read_text(&self) -> Option<String> {
            self.0.read_text()
        }

        fn write_text(&self, text: &str) -> bool {
            self.0.write_text(text)
        }

        fn formats(&self) -> Option<Vec<u32>> {
            clipboard_formats()
        }

        fn clear(&self) -> bool {
            clear_native_clipboard()
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum WriteSentinelOutcome {
        Written,
        SkippedChangedBeforeWrite,
        Failed,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum RestoreOutcome {
        NotNeeded,
        Restored,
        LeftNewerContent,
        Failed,
    }

    struct ClipboardRestoreGuard<'a, C: NativeClipboardOps> {
        clipboard: &'a C,
        original_seq: u32,
        original_formats: Vec<u32>,
        original_text: Option<String>,
        write_attempted: bool,
        write_succeeded: bool,
        restored_or_settled: bool,
    }

    impl<'a, C: NativeClipboardOps> ClipboardRestoreGuard<'a, C> {
        fn capture(clipboard: &'a C) -> Option<Self> {
            let seq_before = clipboard.sequence_number();
            let original_text = clipboard.read_text();
            let original_formats = clipboard.formats()?;
            let seq_after = clipboard.sequence_number();
            if seq_before != seq_after {
                eprintln!(
                    "SKIP native clipboard round-trip; clipboard changed during initial capture"
                );
                return None;
            }
            let is_empty = original_formats.is_empty() && original_text.is_none();
            let is_plain_text =
                original_text.is_some() && is_plain_text_only_formats(&original_formats);
            if !is_empty && !is_plain_text {
                eprintln!("SKIP native clipboard round-trip; clipboard is not safely text-only");
                return None;
            }
            Some(Self {
                clipboard,
                original_seq: seq_after,
                original_formats,
                original_text,
                write_attempted: false,
                write_succeeded: false,
                restored_or_settled: false,
            })
        }

        fn still_original(&self) -> bool {
            self.clipboard.sequence_number() == self.original_seq
                && self.clipboard.read_text() == self.original_text
                && self.clipboard.formats().as_deref() == Some(self.original_formats.as_slice())
        }

        fn write_sentinel(&mut self) -> WriteSentinelOutcome {
            if !self.still_original() {
                eprintln!("SKIP native clipboard round-trip; clipboard changed before the write");
                return WriteSentinelOutcome::SkippedChangedBeforeWrite;
            }
            self.write_attempted = true;
            self.write_succeeded = self.clipboard.write_text(SENTINEL);
            if self.write_succeeded {
                WriteSentinelOutcome::Written
            } else {
                WriteSentinelOutcome::Failed
            }
        }

        fn restore_now(&mut self) -> RestoreOutcome {
            if self.restored_or_settled {
                return RestoreOutcome::NotNeeded;
            }
            self.restored_or_settled = true;
            if !self.write_attempted {
                return RestoreOutcome::NotNeeded;
            }
            let current_text = self.clipboard.read_text();
            let Some(current_formats) = self.clipboard.formats() else {
                eprintln!(
                    "could not inspect Windows clipboard during restore; leaving clipboard untouched"
                );
                return RestoreOutcome::Failed;
            };
            let already_original = match &self.original_text {
                None => current_text.is_none() && current_formats.is_empty(),
                Some(expected) => {
                    current_text.as_deref() == Some(expected.as_str())
                        && is_plain_text_only_formats(&current_formats)
                }
            };
            if already_original {
                return RestoreOutcome::NotNeeded;
            }
            let owns_current_clipboard = self.write_succeeded
                && current_text.as_deref() == Some(SENTINEL)
                && is_plain_text_only_formats(&current_formats);
            let needs_failed_write_recovery = self.write_attempted
                && !self.write_succeeded
                && current_text.is_none()
                && current_formats.is_empty();
            if !owns_current_clipboard && !needs_failed_write_recovery {
                eprintln!(
                    "native clipboard changed during the test; leaving the newer clipboard content"
                );
                return RestoreOutcome::LeftNewerContent;
            }
            let restored = match self.original_text.as_deref() {
                Some(text) => self.clipboard.write_text(text),
                None => self.clipboard.clear(),
            };
            if restored {
                RestoreOutcome::Restored
            } else {
                eprintln!("failed to restore the Windows clipboard after the native test");
                RestoreOutcome::Failed
            }
        }
    }

    impl<C: NativeClipboardOps> Drop for ClipboardRestoreGuard<'_, C> {
        fn drop(&mut self) {
            let _ = self.restore_now();
        }
    }

    #[test]
    fn native_clipboard_text_round_trip_is_opt_in() {
        if std::env::var(OPT_IN).ok().as_deref() != Some("1") {
            eprintln!("SKIP native clipboard round-trip; set {OPT_IN}=1 to opt in");
            return;
        }

        let clipboard = Win32Clipboard::new();
        let ops = Win32ClipboardOps(&clipboard);
        let Some(mut restore) = ClipboardRestoreGuard::capture(&ops) else {
            return;
        };
        let original_text = restore.original_text.clone();
        match restore.write_sentinel() {
            WriteSentinelOutcome::Written => {}
            WriteSentinelOutcome::SkippedChangedBeforeWrite => return,
            WriteSentinelOutcome::Failed => {
                panic!("Win32Clipboard::write_text must accept the sentinel");
            }
        }
        assert_eq!(
            clipboard.read_text().as_deref(),
            Some(SENTINEL),
            "Win32Clipboard::read_text must preserve Unicode, CRLF, and apostrophe content"
        );
        match restore.restore_now() {
            RestoreOutcome::Restored | RestoreOutcome::NotNeeded => {}
            RestoreOutcome::LeftNewerContent => return,
            RestoreOutcome::Failed => {
                panic!("failed to restore the Windows clipboard after the native test");
            }
        }
        assert_eq!(
            clipboard.read_text(),
            original_text,
            "clipboard text was restored"
        );
        let restored_formats = ops.formats().expect("clipboard formats remain readable");
        if original_text.is_some() {
            assert!(
                is_plain_text_only_formats(&restored_formats),
                "restored plain-text clipboard must stay text-only, got {restored_formats:?}"
            );
        } else {
            assert!(
                restored_formats.is_empty(),
                "originally empty clipboard must remain empty, got {restored_formats:?}"
            );
        }
    }

    struct FakeClipboardState {
        seq: u32,
        text: Option<String>,
        formats: Vec<u32>,
        write_calls: usize,
        clear_calls: usize,
        read_calls: usize,
        format_calls: usize,
        fail_next_write_after_empty: bool,
        bump_seq_on_next_formats: bool,
    }

    struct FakeNativeClipboard {
        state: RefCell<FakeClipboardState>,
    }

    impl FakeNativeClipboard {
        fn empty() -> Self {
            Self {
                state: RefCell::new(FakeClipboardState {
                    seq: 1,
                    text: None,
                    formats: Vec::new(),
                    write_calls: 0,
                    clear_calls: 0,
                    read_calls: 0,
                    format_calls: 0,
                    fail_next_write_after_empty: false,
                    bump_seq_on_next_formats: false,
                }),
            }
        }

        fn with_plain_text(text: &str, formats: Vec<u32>) -> Self {
            Self {
                state: RefCell::new(FakeClipboardState {
                    seq: 10,
                    text: Some(text.to_owned()),
                    formats,
                    write_calls: 0,
                    clear_calls: 0,
                    read_calls: 0,
                    format_calls: 0,
                    fail_next_write_after_empty: false,
                    bump_seq_on_next_formats: false,
                }),
            }
        }

        fn with_raw(text: Option<&str>, formats: Vec<u32>) -> Self {
            Self {
                state: RefCell::new(FakeClipboardState {
                    seq: 20,
                    text: text.map(str::to_owned),
                    formats,
                    write_calls: 0,
                    clear_calls: 0,
                    read_calls: 0,
                    format_calls: 0,
                    fail_next_write_after_empty: false,
                    bump_seq_on_next_formats: false,
                }),
            }
        }

        fn external_set(&self, text: Option<&str>, formats: Vec<u32>) {
            let mut state = self.state.borrow_mut();
            state.seq += 1;
            state.text = text.map(str::to_owned);
            state.formats = formats;
        }
    }

    impl NativeClipboardOps for FakeNativeClipboard {
        fn sequence_number(&self) -> u32 {
            self.state.borrow().seq
        }

        fn read_text(&self) -> Option<String> {
            let mut state = self.state.borrow_mut();
            state.read_calls += 1;
            state.text.clone()
        }

        fn write_text(&self, text: &str) -> bool {
            let mut state = self.state.borrow_mut();
            state.write_calls += 1;
            if state.fail_next_write_after_empty {
                state.fail_next_write_after_empty = false;
                state.seq += 1;
                state.text = None;
                state.formats.clear();
                return false;
            }
            state.seq += 2;
            state.text = Some(text.to_owned());
            // Mirror Windows synthesized formats produced by SetClipboardData(CF_UNICODETEXT).
            state.formats = vec![CF_UNICODETEXT, CF_LOCALE, CF_TEXT, CF_OEMTEXT];
            true
        }

        fn formats(&self) -> Option<Vec<u32>> {
            let mut state = self.state.borrow_mut();
            state.format_calls += 1;
            if state.bump_seq_on_next_formats {
                state.bump_seq_on_next_formats = false;
                state.seq += 1;
            }
            Some(state.formats.clone())
        }

        fn clear(&self) -> bool {
            let mut state = self.state.borrow_mut();
            state.clear_calls += 1;
            state.seq += 1;
            state.text = None;
            state.formats.clear();
            true
        }
    }

    #[test]
    fn guard_round_trips_and_restores_plain_text_with_synthesized_formats() {
        for initial_formats in [
            vec![CF_UNICODETEXT, CF_LOCALE, CF_TEXT, CF_OEMTEXT],
            vec![CF_TEXT, CF_LOCALE, CF_OEMTEXT, CF_UNICODETEXT],
        ] {
            let fake = FakeNativeClipboard::with_plain_text("hello\r\nworld", initial_formats);
            let mut guard = ClipboardRestoreGuard::capture(&fake)
                .expect("plain text with synthesized formats must be accepted");
            assert_eq!(guard.write_sentinel(), WriteSentinelOutcome::Written);
            assert_eq!(fake.read_text().as_deref(), Some(SENTINEL));
            drop(guard);
            assert_eq!(fake.read_text().as_deref(), Some("hello\r\nworld"));
            assert!(is_plain_text_only_formats(&fake.state.borrow().formats));
            assert_eq!(fake.state.borrow().clear_calls, 0);
        }
    }

    #[test]
    fn guard_restores_empty_string_text_distinct_from_empty_clipboard() {
        let fake = FakeNativeClipboard::with_plain_text(
            "",
            vec![CF_UNICODETEXT, CF_LOCALE, CF_TEXT, CF_OEMTEXT],
        );
        let mut guard =
            ClipboardRestoreGuard::capture(&fake).expect("empty string plain text is accepted");
        assert_eq!(guard.write_sentinel(), WriteSentinelOutcome::Written);
        drop(guard);
        assert_eq!(fake.read_text().as_deref(), Some(""));
        assert!(is_plain_text_only_formats(&fake.state.borrow().formats));
        assert_eq!(fake.state.borrow().clear_calls, 0);
    }

    #[test]
    fn guard_clears_originally_empty_clipboard_on_drop() {
        let fake = FakeNativeClipboard::empty();
        let mut guard =
            ClipboardRestoreGuard::capture(&fake).expect("empty clipboard must be accepted");
        assert_eq!(guard.write_sentinel(), WriteSentinelOutcome::Written);
        assert_eq!(fake.read_text().as_deref(), Some(SENTINEL));
        drop(guard);
        assert_eq!(fake.read_text(), None);
        assert!(fake.state.borrow().formats.is_empty());
        assert_eq!(fake.state.borrow().clear_calls, 1);
    }

    #[test]
    fn guard_restores_clipboard_when_test_panics() {
        let text_fake = FakeNativeClipboard::with_plain_text(
            "keep me",
            vec![CF_UNICODETEXT, CF_LOCALE, CF_TEXT, CF_OEMTEXT],
        );
        let result = catch_unwind(AssertUnwindSafe(|| {
            let mut guard = ClipboardRestoreGuard::capture(&text_fake).unwrap();
            assert_eq!(guard.write_sentinel(), WriteSentinelOutcome::Written);
            panic!("simulated panic mid-test");
        }));
        assert!(result.is_err());
        assert_eq!(text_fake.read_text().as_deref(), Some("keep me"));
        assert!(is_plain_text_only_formats(
            &text_fake.state.borrow().formats
        ));

        let empty_fake = FakeNativeClipboard::empty();
        let empty_result = catch_unwind(AssertUnwindSafe(|| {
            let mut guard = ClipboardRestoreGuard::capture(&empty_fake).unwrap();
            assert_eq!(guard.write_sentinel(), WriteSentinelOutcome::Written);
            panic!("simulated panic with empty original clipboard");
        }));
        assert!(empty_result.is_err());
        assert_eq!(empty_fake.read_text(), None);
        assert!(empty_fake.state.borrow().formats.is_empty());
    }

    #[test]
    fn guard_skips_non_text_and_inconsistent_clipboards_without_writing() {
        let cases = [
            // Image DIB
            FakeNativeClipboard::with_raw(None, vec![8]),
            // File drop CF_HDROP
            FakeNativeClipboard::with_raw(None, vec![15]),
            // Rich text (HTML registered format alongside text)
            FakeNativeClipboard::with_raw(
                Some("rich"),
                vec![CF_UNICODETEXT, CF_LOCALE, CF_TEXT, CF_OEMTEXT, 0xC001],
            ),
            // Stray CF_LOCALE without CF_UNICODETEXT
            FakeNativeClipboard::with_raw(None, vec![CF_LOCALE]),
            // Oversized text where CF_UNICODETEXT is present but read_text returns None
            FakeNativeClipboard::with_raw(
                None,
                vec![CF_UNICODETEXT, CF_LOCALE, CF_TEXT, CF_OEMTEXT],
            ),
        ];
        for fake in cases {
            assert!(ClipboardRestoreGuard::capture(&fake).is_none());
            assert_eq!(fake.state.borrow().write_calls, 0);
            assert_eq!(fake.state.borrow().clear_calls, 0);
        }

        // Concurrent modification during capture
        let racing = FakeNativeClipboard::with_plain_text(
            "before",
            vec![CF_UNICODETEXT, CF_LOCALE, CF_TEXT, CF_OEMTEXT],
        );
        racing.state.borrow_mut().bump_seq_on_next_formats = true;
        assert!(ClipboardRestoreGuard::capture(&racing).is_none());
        assert_eq!(racing.state.borrow().write_calls, 0);
        assert_eq!(racing.state.borrow().clear_calls, 0);
    }

    #[test]
    fn guard_skips_when_clipboard_changes_before_write_and_drop_is_noop() {
        let fake = FakeNativeClipboard::with_plain_text(
            "before",
            vec![CF_UNICODETEXT, CF_LOCALE, CF_TEXT, CF_OEMTEXT],
        );
        let mut guard = ClipboardRestoreGuard::capture(&fake).unwrap();
        fake.external_set(
            Some("external"),
            vec![CF_UNICODETEXT, CF_LOCALE, CF_TEXT, CF_OEMTEXT],
        );
        assert_eq!(
            guard.write_sentinel(),
            WriteSentinelOutcome::SkippedChangedBeforeWrite
        );
        drop(guard);
        assert_eq!(fake.read_text().as_deref(), Some("external"));
        assert_eq!(fake.state.borrow().write_calls, 0);
        assert_eq!(fake.state.borrow().clear_calls, 0);
    }

    #[test]
    fn guard_leaves_newer_clipboard_content_when_changed_after_write() {
        let fake = FakeNativeClipboard::with_plain_text(
            "before",
            vec![CF_UNICODETEXT, CF_LOCALE, CF_TEXT, CF_OEMTEXT],
        );
        let mut guard = ClipboardRestoreGuard::capture(&fake).unwrap();
        assert_eq!(guard.write_sentinel(), WriteSentinelOutcome::Written);
        fake.external_set(Some("newer"), vec![CF_UNICODETEXT, CF_LOCALE, 0xC010]);
        assert_eq!(guard.restore_now(), RestoreOutcome::LeftNewerContent);
        assert_eq!(fake.state.borrow().text.as_deref(), Some("newer"));
        assert_eq!(
            fake.state.borrow().formats,
            vec![CF_UNICODETEXT, CF_LOCALE, 0xC010]
        );
        assert_eq!(fake.state.borrow().write_calls, 1);
        assert_eq!(fake.state.borrow().clear_calls, 0);
    }

    #[test]
    fn guard_recovers_original_text_after_failed_write_that_emptied_clipboard() {
        let fake = FakeNativeClipboard::with_plain_text(
            "before",
            vec![CF_UNICODETEXT, CF_LOCALE, CF_TEXT, CF_OEMTEXT],
        );
        let mut guard = ClipboardRestoreGuard::capture(&fake).unwrap();
        fake.state.borrow_mut().fail_next_write_after_empty = true;
        assert_eq!(guard.write_sentinel(), WriteSentinelOutcome::Failed);
        assert_eq!(fake.read_text(), None);
        drop(guard);
        assert_eq!(fake.read_text().as_deref(), Some("before"));
        assert!(is_plain_text_only_formats(&fake.state.borrow().formats));
    }

    #[test]
    fn guard_drop_without_write_attempt_does_not_touch_clipboard() {
        let fake = FakeNativeClipboard::with_plain_text(
            "untouched",
            vec![CF_UNICODETEXT, CF_LOCALE, CF_TEXT, CF_OEMTEXT],
        );
        let guard = ClipboardRestoreGuard::capture(&fake).unwrap();
        let reads_after_capture = fake.state.borrow().read_calls;
        let formats_after_capture = fake.state.borrow().format_calls;
        drop(guard);
        assert_eq!(fake.state.borrow().read_calls, reads_after_capture);
        assert_eq!(fake.state.borrow().format_calls, formats_after_capture);
        assert_eq!(fake.state.borrow().write_calls, 0);
        assert_eq!(fake.state.borrow().clear_calls, 0);
    }
}
