use ratatui::text::Line;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum RowBreak {
    #[default]
    Hard,
    Soft(usize),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CopyLayout {
    pub prefix: usize,
    pub suffix: usize,
    pub before: RowBreak,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct CopyFrame {
    pub rows: Vec<String>,
    pub layouts: Vec<CopyLayout>,
}

impl CopyFrame {
    pub fn matches(&self, painted: &[String]) -> bool {
        self.rows.len() == painted.len()
            && self
                .rows
                .iter()
                .zip(painted)
                .all(|(source, visible)| source.trim_end() == visible.trim_end())
    }

    pub fn push(&mut self, text: String, layout: CopyLayout) {
        self.rows.push(text);
        self.layouts.push(layout);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MessageRow {
    pub line: Line<'static>,
    pub copy: CopyLayout,
}
