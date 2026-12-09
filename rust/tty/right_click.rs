use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

use crossterm::event::{Event, MouseButton, MouseEventKind};

pub(super) fn remote_environment_with(
    mut lookup: impl FnMut(&str) -> Option<std::ffi::OsString>,
) -> bool {
    ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
        .into_iter()
        .any(|name| lookup(name).is_some_and(|value| !value.is_empty()))
}

pub(super) fn remote_environment() -> bool {
    remote_environment_with(|name| std::env::var_os(name))
}

#[derive(Debug)]
pub(super) struct ApplicationFocus(AtomicBool);

impl ApplicationFocus {
    pub(super) const fn new() -> Self {
        Self(AtomicBool::new(true))
    }

    pub(super) fn active(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    pub(super) fn observe(&self, event: &Event) {
        match event {
            Event::FocusLost => self.0.store(false, Ordering::SeqCst),
            Event::FocusGained => self.0.store(true, Ordering::SeqCst),
            _ => {}
        }
    }

    pub(super) fn reset(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

pub(super) fn application_focus() -> &'static ApplicationFocus {
    static FOCUS: ApplicationFocus = ApplicationFocus::new();
    &FOCUS
}

pub(super) fn capture_effect(
    out: &mut impl io::Write,
    command: impl FnOnce(&mut dyn io::Write) -> io::Result<()>,
) -> io::Result<()> {
    command(out)?;
    out.flush()
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct CaptureState {
    requested: bool,
    active: bool,
    restore_owed: bool,
}

impl CaptureState {
    pub(super) fn new(requested: bool) -> Self {
        Self {
            requested,
            active: false,
            restore_owed: false,
        }
    }

    pub(super) fn active(&self) -> bool {
        self.active
    }

    pub(super) fn enable_with(&mut self, enable_and_flush: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        if !self.requested || self.active {
            return Ok(());
        }
        self.restore_owed = true;
        enable_and_flush()?;
        self.active = true;
        Ok(())
    }

    pub(super) fn release_with(&mut self, disable_and_flush: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        self.active = false;
        if self.restore_owed {
            disable_and_flush()?;
            self.restore_owed = false;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RightClickPolicy {
    pub native_windows: bool,
    pub remote: bool,
    pub capture_active: bool,
    pub mouse_disabled: bool,
    pub clicks_disabled: bool,
    pub text_focused: bool,
    pub application_focused: bool,
    pub owner_active: bool,
    pub modal_active: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum OwnedMousePaste {
    NotClaimed,
    NoText,
    Paste(Event),
}

pub(super) fn owned_right_click_paste(
    event: &Event,
    policy: RightClickPolicy,
    read_text_once: impl FnOnce() -> Option<String>,
) -> OwnedMousePaste {
    if !policy.native_windows
        || policy.remote
        || !policy.capture_active
        || policy.mouse_disabled
        || policy.clicks_disabled
        || !policy.text_focused
        || !policy.application_focused
        || !policy.owner_active
        || policy.modal_active
        || !matches!(event, Event::Mouse(mouse)
            if mouse.kind == MouseEventKind::Down(MouseButton::Right)
                && mouse.modifiers.is_empty())
    {
        return OwnedMousePaste::NotClaimed;
    }
    match read_text_once().filter(|text| !text.is_empty()) {
        Some(text) => OwnedMousePaste::Paste(Event::Paste(text)),
        None => OwnedMousePaste::NoText,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent};
    use std::cell::Cell;
    use std::collections::VecDeque;
    use std::rc::Rc;

    fn policy() -> RightClickPolicy {
        RightClickPolicy {
            native_windows: true,
            remote: false,
            capture_active: true,
            mouse_disabled: false,
            clicks_disabled: false,
            text_focused: true,
            application_focused: true,
            owner_active: true,
            modal_active: false,
        }
    }

    fn mouse(kind: MouseEventKind, modifiers: KeyModifiers) -> Event {
        Event::Mouse(MouseEvent { kind, modifiers, column: 7, row: 2 })
    }

    fn right_down() -> Event {
        mouse(MouseEventKind::Down(MouseButton::Right), KeyModifiers::empty())
    }

    #[test]
    fn capture_failure_never_claims_active_and_still_owes_partial_restore() {
        let mut state = CaptureState::new(true);
        assert!(!state.active());
        let error = state.enable_with(|| Err(io::Error::other("fake enable/flush failure"))).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert!(!state.active());
        assert!(state.restore_owed);
        let restores = Cell::new(0);
        state.release_with(|| { restores.set(restores.get() + 1); Ok(()) }).unwrap();
        state.release_with(|| { restores.set(restores.get() + 1); Ok(()) }).unwrap();
        assert_eq!(restores.get(), 1);
        assert!(!state.restore_owed);
    }

    #[test]
    fn disabled_capture_never_touches_terminal_and_handoff_tracks_success() {
        let mut disabled = CaptureState::new(false);
        disabled.enable_with(|| panic!("disabled capture must not enable")).unwrap();
        disabled.release_with(|| panic!("disabled capture must not restore")).unwrap();
        assert!(!disabled.active());
        let mut state = CaptureState::new(true);
        let enables = Cell::new(0);
        state.enable_with(|| { enables.set(enables.get() + 1); Ok(()) }).unwrap();
        state.enable_with(|| { enables.set(enables.get() + 1); Ok(()) }).unwrap();
        assert!(state.active());
        assert_eq!(enables.get(), 1);
        state.release_with(|| Ok(())).unwrap();
        assert!(!state.active());
        state.enable_with(|| Err(io::Error::other("fake restore failure"))).unwrap_err();
        assert!(!state.active());
        state.release_with(|| Err(io::Error::other("fake disable failure"))).unwrap_err();
        assert!(!state.active());
        assert!(state.restore_owed);
        state.release_with(|| Ok(())).unwrap();
        assert!(!state.restore_owed);
    }

    #[test]
    fn only_owned_local_captured_text_focused_right_down_reads_clipboard() {
        let baseline = policy();
        let mut alternatives = Vec::new();
        for field in 0..9 {
            let mut rejected = baseline;
            match field {
                0 => rejected.native_windows = false,
                1 => rejected.remote = true,
                2 => rejected.capture_active = false,
                3 => rejected.mouse_disabled = true,
                4 => rejected.clicks_disabled = true,
                5 => rejected.text_focused = false,
                6 => rejected.owner_active = false,
                7 => rejected.modal_active = true,
                8 => rejected.application_focused = false,
                _ => unreachable!(),
            }
            alternatives.push(rejected);
        }
        for rejected in alternatives {
            assert_eq!(owned_right_click_paste(&right_down(), rejected, || panic!("denied policy read clipboard")), OwnedMousePaste::NotClaimed);
        }
        for button in [MouseButton::Left, MouseButton::Middle] {
            assert_eq!(owned_right_click_paste(&mouse(MouseEventKind::Down(button), KeyModifiers::empty()), baseline, || panic!("non-right press read clipboard")), OwnedMousePaste::NotClaimed);
        }
        for kind in [MouseEventKind::Up(MouseButton::Right), MouseEventKind::Drag(MouseButton::Right), MouseEventKind::Moved, MouseEventKind::ScrollUp, MouseEventKind::ScrollDown, MouseEventKind::ScrollLeft, MouseEventKind::ScrollRight] {
            assert_eq!(owned_right_click_paste(&mouse(kind, KeyModifiers::empty()), baseline, || panic!("non-down event read clipboard")), OwnedMousePaste::NotClaimed);
        }
        for modifiers in [KeyModifiers::SHIFT, KeyModifiers::ALT, KeyModifiers::CONTROL, KeyModifiers::SUPER, KeyModifiers::HYPER, KeyModifiers::META, KeyModifiers::SHIFT | KeyModifiers::CONTROL] {
            assert_eq!(owned_right_click_paste(&mouse(MouseEventKind::Down(MouseButton::Right), modifiers), baseline, || panic!("modified event read clipboard")), OwnedMousePaste::NotClaimed);
        }
        for event in [Event::FocusGained, Event::FocusLost, Event::Resize(80, 24), Event::Paste("existing paste".into()), Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()))] {
            assert_eq!(owned_right_click_paste(&event, baseline, || panic!("non-mouse event read clipboard")), OwnedMousePaste::NotClaimed);
        }
    }

    #[test]
    fn owned_event_is_read_once_without_consuming_prefetched_enter_or_crossing_modal() {
        let reads = Rc::new(Cell::new(0));
        let local_reader = reads.clone();
        let enter = Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()));
        let mut queue = VecDeque::from([right_down(), enter.clone()]);
        let event = queue.pop_front().unwrap();
        let converted = owned_right_click_paste(&event, policy(), || {
            local_reader.set(local_reader.get() + 1);
            Some("甲\r\n乙\n".into())
        });
        assert_eq!(reads.get(), 1);
        assert_eq!(converted, OwnedMousePaste::Paste(Event::Paste("甲\r\n乙\n".into())));
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.pop_front(), Some(enter));
        let mut modal = policy();
        modal.modal_active = true;
        assert_eq!(owned_right_click_paste(&right_down(), modal, || panic!("modal read clipboard")), OwnedMousePaste::NotClaimed);
        assert_eq!(owned_right_click_paste(&Event::FocusGained, policy(), || panic!("resume replayed stale clipboard read")), OwnedMousePaste::NotClaimed);
    }

    #[test]
    fn missing_or_empty_text_is_claimed_without_synthesizing_input_or_submit() {
        for payload in [None, Some(String::new())] {
            let reads = Cell::new(0);
            assert_eq!(owned_right_click_paste(&right_down(), policy(), || { reads.set(reads.get() + 1); payload }), OwnedMousePaste::NoText);
            assert_eq!(reads.get(), 1);
        }
        assert_eq!(owned_right_click_paste(&right_down(), policy(), || Some(" \t\n".into())), OwnedMousePaste::Paste(Event::Paste(" \t\n".into())));
    }

    #[test]
    fn every_policy_combination_and_modifier_mask_obeys_the_read_invariant() {
        for mask in 0u16..512 {
            let candidate = RightClickPolicy {
                native_windows: mask & 1 != 0,
                remote: mask & 2 != 0,
                capture_active: mask & 4 != 0,
                mouse_disabled: mask & 8 != 0,
                clicks_disabled: mask & 16 != 0,
                text_focused: mask & 32 != 0,
                application_focused: mask & 256 != 0,
                owner_active: mask & 64 != 0,
                modal_active: mask & 128 != 0,
            };
            let reads = Cell::new(0);
            let outcome = owned_right_click_paste(&right_down(), candidate, || { reads.set(reads.get() + 1); Some("payload".into()) });
            let expected_reads = usize::from(mask == (1 | 4 | 32 | 64 | 256));
            assert_eq!(reads.get(), expected_reads, "policy mask={mask}");
            assert_eq!(matches!(outcome, OwnedMousePaste::Paste(_)), expected_reads == 1);
        }
        for bits in 0..=KeyModifiers::all().bits() {
            let modifiers = KeyModifiers::from_bits_truncate(bits);
            let reads = Cell::new(0);
            let event = mouse(MouseEventKind::Down(MouseButton::Right), modifiers);
            owned_right_click_paste(&event, policy(), || { reads.set(reads.get() + 1); Some("payload".into()) });
            assert_eq!(reads.get(), usize::from(modifiers.is_empty()), "modifiers={modifiers:?}");
        }
    }

    #[test]
    fn every_nonempty_ssh_marker_blocks_local_clipboard_without_requiring_the_others() {
        for marker in ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"] {
            let mut candidate = policy();
            candidate.remote = remote_environment_with(|name| {
                (name == marker).then(|| std::ffi::OsString::from("remote-session"))
            });
            assert!(candidate.remote, "{marker}");
            assert_eq!(
                owned_right_click_paste(&right_down(), candidate, || panic!("SSH read local clipboard")),
                OwnedMousePaste::NotClaimed,
                "{marker}"
            );
        }
        assert!(!remote_environment_with(|_| None));
        assert!(!remote_environment_with(|_| Some(std::ffi::OsString::new())));
        assert!(remote_environment_with(|name| (name == "SSH_TTY").then(|| std::ffi::OsString::from("/dev/pts/3"))));
    }

    #[test]
    fn lost_application_focus_survives_surface_and_thread_handoffs_until_focus_gained() {
        let focus = std::sync::Arc::new(ApplicationFocus::new());
        focus.observe(&Event::FocusLost);
        let busy_focus = std::sync::Arc::clone(&focus);
        std::thread::spawn(move || {
            for event in [right_down(), Event::Resize(80, 24), Event::Paste("other owner event".into())] {
                busy_focus.observe(&event);
                let mut candidate = policy();
                candidate.application_focused = busy_focus.active();
                assert_eq!(owned_right_click_paste(&right_down(), candidate, || panic!("unfocused busy owner read clipboard")), OwnedMousePaste::NotClaimed);
            }
        }).join().unwrap();
        assert!(!focus.active());
        let mut idle = policy();
        idle.application_focused = focus.active();
        assert_eq!(owned_right_click_paste(&right_down(), idle, || panic!("unfocused idle owner read clipboard")), OwnedMousePaste::NotClaimed);
        focus.observe(&Event::FocusGained);
        idle.application_focused = focus.active();
        assert_eq!(owned_right_click_paste(&right_down(), idle, || Some("editable".into())), OwnedMousePaste::Paste(Event::Paste("editable".into())));
    }

    #[test]
    fn every_short_focus_event_sequence_obeys_the_latch_and_reads_only_focused_right_down() {
        let events = [Event::FocusLost, Event::FocusGained, right_down(), Event::Resize(80, 24), Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()))];
        for sequence in 0usize..625 {
            let focus = ApplicationFocus::new();
            let mut expected_focus = true;
            let mut encoded = sequence;
            let reads = Cell::new(0);
            for _ in 0..4 {
                let event = &events[encoded % events.len()];
                encoded /= events.len();
                focus.observe(event);
                match event {
                    Event::FocusLost => expected_focus = false,
                    Event::FocusGained => expected_focus = true,
                    _ => {}
                }
                assert_eq!(focus.active(), expected_focus);
                let mut candidate = policy();
                candidate.application_focused = focus.active();
                let before = reads.get();
                let outcome = owned_right_click_paste(event, candidate, || { reads.set(reads.get() + 1); Some("draft".into()) });
                let expected_read = expected_focus && event == &right_down();
                assert_eq!(reads.get() - before, usize::from(expected_read), "sequence={sequence}");
                assert_eq!(matches!(outcome, OwnedMousePaste::Paste(_)), expected_read);
            }
        }
    }

    #[test]
    fn unwind_during_enable_leaves_only_the_existing_guard_restore_obligation() {
        let mut state = CaptureState::new(true);
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = state.enable_with(|| panic!("fake partial command panic"));
        }));
        assert!(panic.is_err());
        assert!(!state.active());
        assert!(state.restore_owed);
        let restores = Cell::new(0);
        state.release_with(|| { restores.set(restores.get() + 1); Ok(()) }).unwrap();
        assert_eq!(restores.get(), 1);
        assert!(!state.restore_owed);
    }

    #[test]
    fn successful_command_but_failed_flush_never_claims_capture_enabled() {
        struct Writer { writes: usize, flushes: usize }
        impl io::Write for Writer {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.writes += 1;
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                self.flushes += 1;
                Err(io::Error::other("fixture flush failure"))
            }
        }
        let mut out = Writer {writes:0,flushes:0};
        let mut state = CaptureState::new(true);
        assert!(state.enable_with(|| capture_effect(&mut out, |out| out.write_all(b"fake mouse enable"))).is_err());
        assert!(!state.active());
        assert!(state.restore_owed);
        assert_eq!((out.writes,out.flushes),(1,1));
        state.release_with(||Ok(())).unwrap();
    }

    #[test]
    fn failed_command_skips_flush_and_keeps_capture_inactive() {
        struct NoFlush;
        impl io::Write for NoFlush {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> { Err(io::Error::other("fixture command write failure")) }
            fn flush(&mut self) -> io::Result<()> { panic!("a failed command must not be reported as a successful flush") }
        }
        let mut state = CaptureState::new(true);
        assert!(state.enable_with(|| capture_effect(&mut NoFlush, |out| out.write_all(b"fake mouse enable"))).is_err());
        assert!(!state.active());
        assert!(state.restore_owed);
        state.release_with(||Ok(())).unwrap();
    }
}
