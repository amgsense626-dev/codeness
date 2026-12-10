use super::{
    STREAM_BAND_MAX_BYTES, copy_layout::MessageRow, markdown::stream_fence::FencePrefix,
    preview_display::DisplayCarry, theme::Theme, ui,
};

#[derive(Clone, Debug, Default)]
pub(super) struct PreviewText {
    raw: String,
    display: DisplayCarry,
    fence: FencePrefix,
}

impl PreviewText {
    pub(super) fn raw(&self) -> &str {
        &self.raw
    }

    pub(super) fn clear(&mut self) {
        self.raw.clear();
        self.display = DisplayCarry::default();
        self.fence = FencePrefix::default();
    }

    pub(super) fn push(&mut self, delta: &str) {
        let keep_old = STREAM_BAND_MAX_BYTES.saturating_sub(delta.len());
        let cut_old = self
            .raw
            .ceil_char_boundary(self.raw.len().saturating_sub(keep_old));
        let cut_new = delta.ceil_char_boundary(delta.len().saturating_sub(STREAM_BAND_MAX_BYTES));
        if cut_old != 0 {
            self.display
                .scan(&self.raw[..cut_old], |ch| self.fence.scan_char(ch));
            self.raw.drain(..cut_old);
        }
        if cut_new != 0 {
            self.display
                .scan(&delta[..cut_new], |ch| self.fence.scan_char(ch));
        }
        self.raw.push_str(&delta[cut_new..]);
    }

    pub(super) fn visible(&self) -> std::borrow::Cow<'_, str> {
        self.display.suffix(&self.raw)
    }

    pub(super) fn rows(&self, width: u16, theme: &Theme) -> Vec<MessageRow> {
        let text = self.visible();
        ui::assistant_tail_rows(&text, width, theme, self.fence.lead(&text))
    }

    


     
}



















































































































 
