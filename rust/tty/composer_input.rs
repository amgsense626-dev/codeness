//! Preserve composer text while a non-text confirmation owns terminal input.

use std::collections::VecDeque;

use crossterm::event::Event;

#[derive(Default)]
pub(super) struct Inbox {
    pastes: VecDeque<(String, Option<&'static str>)>,
    notice: Option<&'static str>,
}

impl Inbox {
    pub(super) fn pending(&self, modal: bool) -> bool {
        !modal && !self.pastes.is_empty()
    }

    pub(super) fn take(&mut self, modal: bool) -> Option<Event> {
        if modal {
            return None;
        }
        let (text, notice) = self.pastes.pop_front()?;
        self.delivered(notice);
        Some(Event::Paste(text))
    }

    pub(super) fn delivered(&mut self, notice: Option<&'static str>) {
        // Every event selects an explicit notice source, including no notice.
        // A deferred event must never take a later native.ready event's notice.
        self.notice = notice;
    }

    pub(super) fn take_notice(&mut self) -> Option<&'static str> {
        self.notice.take()
    }

    pub(super) fn defer_nontext(
        &mut self,
        event: Event,
        notice: Option<&'static str>,
    ) -> Option<Event> {
        match event {
            Event::Paste(text) => {
                self.pastes.push_back((text, notice));
                None
            }
            event => Some(event),
        }
    }
}












































 
