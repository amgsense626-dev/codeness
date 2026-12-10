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






























































































































































































































































































 
