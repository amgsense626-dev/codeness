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

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    #[test]
    fn modal_defers_text_in_order_but_delivers_the_distinct_confirmation_key() {
        let mut inbox = Inbox::default();
        for (text, notice) in [("甲\n", None), ("👩‍💻\n尾", Some("recovered"))] {
            assert!(
                inbox
                    .defer_nontext(Event::Paste(text.into()), notice)
                    .is_none()
            );
        }
        let enter = Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(inbox.defer_nontext(enter.clone(), None), Some(enter));
        for _ in 0..3 {
            assert!(!inbox.pending(true));
            assert_eq!(inbox.take(true), None);
            assert!(inbox.pending(false));
        }
        assert_eq!(inbox.take(false), Some(Event::Paste("甲\n".into())));
        assert_eq!(inbox.take_notice(), None);
        assert_eq!(inbox.take(false), Some(Event::Paste("👩‍💻\n尾".into())));
        assert_eq!(inbox.take_notice(), Some("recovered"));
        assert!(!inbox.pending(false));
    }

    #[test]
    fn a_deferred_event_without_notice_cannot_steal_the_next_native_notice() {
        let mut inbox = Inbox::default();
        inbox.defer_nontext(Event::Paste("first".into()), None);
        let native_ready = (Event::Paste("second".into()), Some("second warning"));
        assert_eq!(inbox.take(false), Some(Event::Paste("first".into())));
        assert_eq!(inbox.take_notice(), None);
        assert_eq!(native_ready.1, Some("second warning"));
        inbox.delivered(native_ready.1);
        assert_eq!(inbox.take_notice(), Some("second warning"));
        assert_eq!(inbox.take_notice(), None);
        inbox.delivered(None);
        assert_eq!(inbox.take_notice(), None);
    }
}
