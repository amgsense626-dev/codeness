use std::{
    borrow::Cow,
    cell::RefCell,
    collections::{HashMap, VecDeque},
    mem::size_of,
    sync::Arc,
};

use ratatui::{style::Style, text::Span};

use crate::tty::{TranscriptKind, copy_layout::MessageRow, display_multiline_text, markdown};

const MAX_ENTRIES: usize = 256;
const MAX_BYTES: usize = 2 * 1024 * 1024;

fn uses_markdown(source: &str, role: TranscriptKind) -> bool {
    let text = display_multiline_text(source);
    match role {
        TranscriptKind::Assistant => markdown::message_has_syntax(&text),
        TranscriptKind::Thinking => markdown::has_markdown_syntax(&text),
        _ => false,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Layout {
    role: TranscriptKind,
    width: u16,
    marker: Style,
    body: Style,
    palette: &'static str,
}

struct CachedBody {
    layout: Layout,
    rows: Vec<MessageRow>,
    bytes: usize,
    last_pass: u64,
}

#[derive(Default)]
struct Entries {
    session: Option<Box<str>>,
    by_text: HashMap<Arc<str>, Vec<CachedBody>>,
    order: VecDeque<(Arc<str>, Layout)>,
    bytes: usize,
    pass: u64,
    pinned_bytes: usize,
}

impl Entries {
    fn get(&mut self, text: &str, layout: Layout) -> Option<Vec<MessageRow>> {
        let cached = self
            .by_text
            .get_mut(text)?
            .iter_mut()
            .find(|cached| cached.layout == layout)?;
        if cached.last_pass != self.pass {
            cached.last_pass = self.pass;
            self.pinned_bytes += cached.bytes;
        }
        Some(cached.rows.clone())
    }
}

#[derive(Default)]
pub(in crate::tty) struct TranscriptCache(RefCell<Entries>);

impl TranscriptCache {
    /// Called once at the start of each oldest-first transcript layout.
    pub(super) fn set_session(&self, session: Option<&str>) {
        let mut entries = self.0.borrow_mut();
        if entries.session.as_deref() != session {
            *entries = Entries {
                session: session.map(Box::from),
                ..Default::default()
            };
        }
        entries.pass = entries.pass.wrapping_add(1);
        entries.pinned_bytes = 0;
    }

    pub(super) fn rows(
        &self,
        text: &str,
        role: TranscriptKind,
        width: u16,
        marker: Style,
        body: Style,
        palette: &'static str,
        render: impl FnOnce() -> Vec<MessageRow>,
    ) -> Vec<MessageRow> {
        if text.len() > MAX_BYTES {
            return render();
        }
        let layout = Layout {
            role,
            width,
            marker,
            body,
            palette,
        };
        if let Some(rows) = self.0.borrow_mut().get(text, layout) {
            return rows;
        }
        if !uses_markdown(text, role) {
            return render();
        }
        let rows = render();
        let bytes = text.len()
            + size_of::<CachedBody>()
            + size_of::<(Arc<str>, Layout)>()
            + rows.len() * size_of::<MessageRow>()
            + rows
                .iter()
                .map(|row| {
                    row.line.spans.len() * size_of::<Span<'static>>()
                        + row
                            .line
                            .spans
                            .iter()
                            .map(|span| match &span.content {
                                Cow::Owned(text) => text.len(),
                                Cow::Borrowed(_) => 0,
                            })
                            .sum::<usize>()
                })
                .sum::<usize>();
        let mut entries = self.0.borrow_mut();
        // Skip impossible admissions before evicting rows needed later in this pass.
        if bytes > MAX_BYTES - entries.pinned_bytes {
            return rows;
        }
        let pass = entries.pass;
        while entries.order.len() >= MAX_ENTRIES || entries.bytes + bytes > MAX_BYTES {
            // Keep the rows already used in this pass. Otherwise a transcript just
            // over budget evicts every subsequent hit on the next sequential scan.
            if entries.pinned_bytes == entries.bytes {
                return rows;
            }
            let (old_text, old_layout) = entries.order.pop_front().expect("entry to evict");
            let variants = entries.by_text.get_mut(&old_text).expect("cached source");
            let at = variants
                .iter()
                .position(|cached| cached.layout == old_layout)
                .expect("cached layout");
            if variants[at].last_pass == pass {
                entries.order.push_back((old_text, old_layout));
                continue;
            }
            let old_bytes = variants.swap_remove(at).bytes;
            if variants.is_empty() {
                entries.by_text.remove(&old_text);
            }
            entries.bytes -= old_bytes;
        }
        let key = entries
            .by_text
            .get_key_value(text)
            .map_or_else(|| Arc::<str>::from(text), |(key, _)| Arc::clone(key));
        entries.order.push_back((Arc::clone(&key), layout));
        entries.by_text.entry(key).or_default().push(CachedBody {
            layout,
            rows: rows.clone(),
            bytes,
            last_pass: pass,
        });
        entries.bytes += bytes;
        entries.pinned_bytes += bytes;
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tty::{theme::Theme, ui::messages};

    #[test]
    fn repeated_long_layouts_reuse_markdown_until_width_or_session_changes() {
        let cache = TranscriptCache::default();
        let theme = Theme::from_name("dark");
        let scan = |session: &str, width| {
            cache.set_session(Some(session));
            let mut renders = 0;
            for index in 0..=MAX_ENTRIES {
                let text = format!("**item {index}**");
                let rows = cache.rows(
                    &text,
                    TranscriptKind::Assistant,
                    width,
                    Style::default(),
                    Style::default(),
                    theme.name,
                    || {
                        renders += 1;
                        messages::assistant_themed_rows(&text, width, &theme)
                    },
                );
                assert!(!rows.is_empty());
            }
            assert_eq!(cache.0.borrow().order.len(), MAX_ENTRIES);
            renders
        };
        assert_eq!(scan("one", 80), MAX_ENTRIES + 1);
        assert_eq!(scan("one", 80), 1);
        assert_eq!(scan("one", 60), MAX_ENTRIES + 1);
        assert_eq!(scan("one", 60), 1);
        assert_eq!(scan("two", 60), MAX_ENTRIES + 1);
    }

    #[test]
    fn byte_pressure_evicts_unused_rows_and_bypasses_overflow() {
        let cache = TranscriptCache::default();
        let load = |text: &str, bytes| {
            cache.rows(
                text,
                TranscriptKind::Assistant,
                80,
                Style::default(),
                Style::default(),
                "dark",
                || {
                    vec![MessageRow {
                        line: "x".repeat(bytes).into(),
                        copy: Default::default(),
                    }]
                },
            )
        };
        let chunk = MAX_BYTES / 3;
        cache.set_session(None);
        load("**keep**", chunk);
        load("**old**", chunk);
        cache.set_session(None);
        load("**keep**", chunk);
        load("**keep**", chunk);
        assert!(!load("**overflow**", 2 * chunk).is_empty());
        assert!(cache.0.borrow().by_text.contains_key("**old**"));
        load("**new**", chunk);
        let entries = cache.0.borrow();
        assert!(entries.bytes <= MAX_BYTES);
        assert_eq!(entries.order.len(), 2);
        assert!(entries.by_text.contains_key("**keep**"));
        assert!(entries.by_text.contains_key("**new**"));
    }
}
