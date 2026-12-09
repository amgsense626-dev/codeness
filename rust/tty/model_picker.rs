//! ModelPicker and CustomSelect state, with no credentials in the UI contract.
//!
//! The render follows legacy's two components: `src/components/ModelPicker.tsx`
//! (the chrome around the list) and `src/components/CustomSelect/select.tsx`'s
//! two-column layout (`select.tsx:492-531`, `TwoColumnRow` `:660-689`), which is
//! what the picker selects because its options carry descriptions and no `input`
//! row. `NOTES.md` records the side-by-side comparison and what is still missing.
use std::ops::Range;

use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use serde_json::Value;

use super::theme;

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const NO_PREFERENCE: &str = "__NO_PREFERENCE__";
pub const VISIBLE_OPTIONS: usize = 10;

/// `ModelPicker.tsx:273` — the dim line under the title.
pub const HEADER: &str = "Switch between models. Applies to this session and future Claude Code sessions. For other/previous model names, specify with --model.";
/// `ModelPicker.tsx:268`.
pub const TITLE: &str = "Select model";
/// `figures.pointer` / `figures.tick` / `figures.arrowUp` / `figures.arrowDown`,
/// measured from the pinned package rather than from the source's arrow names.
const POINTER: char = '\u{276f}';
const TICK: char = '\u{2714}';
const ARROW_DOWN: char = '\u{2193}';
const ARROW_UP: char = '\u{2191}';
/// `and {n} more…` — one U+2026, as `ModelPicker.tsx:316` spells it.
const ELLIPSIS: char = '\u{2026}';
/// `Divider.tsx:108`'s default `char`.
const DIVIDER: char = '\u{2500}';
/// `Pane.tsx:73` — the pane indents its content two columns on each side.
const PANE_PADDING: usize = 2;

pub use crate::model_tiers::ModelTier;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ModelPickerOrigin {
    #[default]
    Hotkey,
    SlashCommand,
    Tier(ModelTier),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EffortLevel {
    None,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl EffortLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }

    pub fn from_value(value: &Value, internal_user: bool) -> Self {
        match value.as_str() {
            Some("none") => Self::None,
            Some("low") => Self::Low,
            Some("medium") => Self::Medium,
            Some("high") => Self::High,
            Some("xhigh") => Self::Xhigh,
            Some("max") => Self::Max,
            _ if internal_user => match value.as_f64() {
                Some(number) if number <= 50.0 => Self::Low,
                Some(number) if number <= 85.0 => Self::Medium,
                Some(number) if number <= 100.0 => Self::High,
                Some(_) => Self::Max,
                None => Self::High,
            },
            _ => Self::High,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModelEffort {
    pub supported: bool,
    pub supports_max: bool,
    pub supports_none: bool,
    pub default: EffortLevel,
}

impl Default for ModelEffort {
    fn default() -> Self {
        Self {
            supported: false,
            supports_max: false,
            supports_none: false,
            default: EffortLevel::High,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelPickerOption {
    /// None is a real Default selection, never the string "default".
    pub model: Option<String>,
    pub provider_id: Option<String>,
    pub label: String,
    pub description: String,
    pub effort: ModelEffort,
}

impl ModelPickerOption {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn key(&self) -> String {
        let model = self.model.as_deref().unwrap_or(NO_PREFERENCE);
        match self.provider_id.as_deref().filter(|id| !id.is_empty()) {
            Some(provider) => format!("{model}\0{provider}"),
            None => model.to_owned(),
        }
    }
}

/// The two arms of `ModelPicker.tsx:343-345`, kept as data so the model name
/// comes from the host's model table instead of this renderer.
///
/// * `TurnOn` — neither fast mode nor a pending cooldown:
///   `Use **/fast** to turn on Fast mode ({model} only).`
/// * `On` — `showFastModeNotice` is true:
///   `Fast mode is **ON** and available with {model} only (/fast). Switching to
///   other models turn off fast mode.`
///
/// Legacy's third arm (`isFastModeEnabled() && isFastModeAvailable() &&
/// isFastModeCooldown()`) renders nothing, which is `None`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FastModeNotice {
    TurnOn { model: String },
    On { model: String },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelPickerCatalog {
    pub options: Vec<ModelPickerOption>,
    pub initial: Option<String>,
    pub initial_provider_id: Option<String>,
    pub session_model: Option<String>,
    pub current_label: Option<String>,
    /// `renderActiveModelSetting(mainLoopModel)` (`model.ts:371-380`), prebuilt
    /// by the host from the model table: the marketing name of the selected
    /// model, or `"{default display} (default)"` when nothing is selected.
    /// [`ModelPickerState::cancel_notice`] wraps it in the legacy sentence.
    pub cancel_notice: Option<String>,
    /// `ModelPicker.tsx:343-345`. `None` renders no row, which is legacy's
    /// disabled/cooldown arm.
    pub fast_mode_notice: Option<FastModeNotice>,
    pub current_effort: ModelEffort,
    /// AppState can contain a session-scoped CLI value or a numeric ant value.
    pub app_effort: Option<Value>,
    pub internal_user: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelPickerSelection {
    pub origin: ModelPickerOrigin,
    pub model: Option<String>,
    pub provider_id: Option<String>,
    /// Only a manual adjustment on an effort-capable selection changes effort.
    /// `None` keeps the session and settings; `Some(EffortLevel::None)` disables thinking.
    pub selected_effort: Option<EffortLevel>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PickerInput {
    Next,
    Previous,
    PageDown,
    PageUp,
    DecreaseEffort,
    IncreaseEffort,
    Accept,
    Cancel,
    Numeric(String),
    Ignore,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PickerOutcome {
    Redraw,
    Cancel,
    Select(ModelPickerSelection),
    Ignore,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelPickerState {
    pub origin: ModelPickerOrigin,
    pub catalog: ModelPickerCatalog,
    /// The row that Enter will choose.
    pub focused: Option<usize>,
    pub visible: Range<usize>,
    pub effort: Option<EffortLevel>,
    pub toggled_effort: bool,
    /// The active route on opening the picker, marked even after focus moves.
    selected: Option<usize>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl ModelPickerState {
    pub fn new(mut catalog: ModelPickerCatalog, origin: ModelPickerOrigin) -> Self {
        let mut selected = catalog.options.iter().position(|option| {
            option.model == catalog.initial && option.provider_id == catalog.initial_provider_id
        });
        if selected.is_none() {
            selected = catalog.options.iter().position(|option| {
                option.model == catalog.initial
                    && (option.provider_id.is_none() || catalog.initial_provider_id.is_none())
            });
        }
        if selected.is_none()
            && let Some(initial) = &catalog.initial
        {
            selected = Some(catalog.options.len());
            catalog.options.push(ModelPickerOption {
                model: Some(initial.clone()),
                provider_id: catalog.initial_provider_id.clone(),
                label: catalog
                    .current_label
                    .clone()
                    .unwrap_or_else(|| initial.clone()),
                description: "Current model".to_owned(),
                effort: catalog.current_effort,
            });
        }
        let selected = selected
            .or_else(|| {
                catalog
                    .options
                    .iter()
                    .position(|option| option.provider_id == catalog.initial_provider_id)
            })
            .or_else(|| (!catalog.options.is_empty()).then_some(0));
        let count = VISIBLE_OPTIONS.min(catalog.options.len());
        let start = selected.map_or(0, |row| (row + 1).saturating_sub(count));
        let effort = catalog
            .app_effort
            .as_ref()
            .map(|value| EffortLevel::from_value(value, catalog.internal_user));
        let mut picker = Self {
            origin,
            catalog,
            focused: selected,
            visible: start..start + count,
            effort,
            toggled_effort: false,
            selected,
        };
        picker.follow_focused_default();
        picker
    }

    pub fn focused_option(&self) -> Option<&ModelPickerOption> {
        self.focused
            .and_then(|index| self.catalog.options.get(index))
    }

    fn follow_focused_default(&mut self) {
        if !self.toggled_effort && self.catalog.app_effort.is_none() {
            if let Some(option) = self.focused_option() {
                self.effort = Some(option.effort.default);
            }
        }
    }

    fn move_focus(&mut self, next: bool, page: bool) {
        let Some(focused) = self.focused else { return };
        let row_count = self.catalog.options.len();
        let count = VISIBLE_OPTIONS.min(row_count);
        let target = if page {
            if next {
                focused.saturating_add(count).min(row_count - 1)
            } else {
                focused.saturating_sub(count)
            }
        } else if next {
            (focused + 1) % row_count
        } else {
            (focused + row_count - 1) % row_count
        };
        let start = match (page, next) {
            (true, true) => (target + 1).saturating_sub(count),
            (true, false) => target,
            (false, false) if target == self.visible.start => target.saturating_sub(1),
            _ => self.visible.start,
        };
        self.focus_row(target, start);
    }

    fn focus_row(&mut self, row: usize, preferred_start: usize) {
        let total = self.catalog.options.len();
        let count = VISIBLE_OPTIONS.min(total);
        let start = preferred_start.clamp((row + 1).saturating_sub(count), row.min(total - count));
        self.visible = start..start + count;
        self.focused = Some(row);
        self.follow_focused_default();
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn focus_key(&mut self, key: &str) -> PickerOutcome {
        if self
            .focused_option()
            .is_some_and(|option| option.key() == key)
        {
            return PickerOutcome::Ignore;
        }
        let Some(index) = self
            .catalog
            .options
            .iter()
            .position(|option| option.key() == key)
        else {
            return PickerOutcome::Ignore;
        };
        self.focus_row(index, self.visible.start);
        PickerOutcome::Redraw
    }

    fn cycle_effort(&mut self, right: bool) {
        let Some(option) = self.focused_option() else {
            return;
        };
        let caps = option.effort;
        if !caps.supported {
            return;
        }
        let mut levels = Vec::with_capacity(5);
        if caps.supports_none {
            levels.push(EffortLevel::None);
        }
        levels.extend([EffortLevel::Low, EffortLevel::Medium, EffortLevel::High]);
        if caps.supports_max {
            levels.push(EffortLevel::Max);
        }
        let current = self.effort.unwrap_or(caps.default);
        let index = levels
            .iter()
            .position(|level| *level == current)
            .unwrap_or_else(|| {
                levels
                    .iter()
                    .position(|level| *level == EffortLevel::High)
                    .unwrap()
            });
        let next = if right {
            (index + 1) % levels.len()
        } else {
            (index + levels.len() - 1) % levels.len()
        };
        self.effort = Some(levels[next]);
        self.toggled_effort = true;
    }

    fn selection(&self, index: usize) -> Option<ModelPickerSelection> {
        let option = self.catalog.options.get(index)?;
        Some(ModelPickerSelection {
            origin: self.origin,
            model: option.model.clone(),
            provider_id: option.provider_id.clone(),
            selected_effort: (self.toggled_effort && option.effort.supported)
                .then_some(self.effort)
                .flatten(),
        })
    }

    pub fn apply(&mut self, input: PickerInput) -> PickerOutcome {
        match input {
            PickerInput::Next => self.move_focus(true, false),
            PickerInput::Previous => self.move_focus(false, false),
            PickerInput::PageDown => self.move_focus(true, true),
            PickerInput::PageUp => self.move_focus(false, true),
            PickerInput::DecreaseEffort => self.cycle_effort(false),
            PickerInput::IncreaseEffort => self.cycle_effort(true),
            PickerInput::Cancel => return PickerOutcome::Cancel,
            PickerInput::Accept => {
                return self
                    .focused
                    .and_then(|index| self.selection(index))
                    .map(PickerOutcome::Select)
                    .unwrap_or(PickerOutcome::Ignore);
            }
            PickerInput::Numeric(text) => {
                return numeric_index(&text)
                    .and_then(|index| self.selection(index))
                    .map(PickerOutcome::Select)
                    .unwrap_or(PickerOutcome::Ignore);
            }
            PickerInput::Ignore => return PickerOutcome::Ignore,
        }
        PickerOutcome::Redraw
    }

    pub fn display_effort(&self) -> Option<EffortLevel> {
        match (self.effort, self.focused_option()) {
            (Some(EffortLevel::Max), Some(option)) if !option.effort.supports_max => {
                Some(EffortLevel::High)
            }
            (effort, _) => effort,
        }
    }

    /// `handleCancel`'s `onDone` text (`model.tsx:33-39`):
    /// `Kept model as ${renderActiveModelSetting(mainLoopModel)}`. The hotkey
    /// path passes no `onCancel`, so legacy prints nothing there; the notice is
    /// slash-command only. The label itself is catalog data — this method never
    /// invents a model name.
    pub fn cancel_notice(&self) -> Option<String> {
        (self.origin == ModelPickerOrigin::SlashCommand).then(|| {
            let label = self
                .catalog
                .cancel_notice
                .as_deref()
                .or(self.catalog.current_label.as_deref())
                .or(self.catalog.initial.as_deref())
                .unwrap_or("Default");
            format!("Kept model as {}", single_line(label))
        })
    }

    /// `EffortLevelIndicator` (`ModelPicker.tsx:419-444`): `none` renders the
    /// low symbol, a missing level does too, and an unknown level falls back to
    /// high (`EffortIndicator.ts:27-42`).
    fn effort_symbol(level: Option<EffortLevel>) -> char {
        match level {
            Some(EffortLevel::Low | EffortLevel::None) | None => '\u{25cb}',
            Some(EffortLevel::Medium) => '\u{25d0}',
            Some(EffortLevel::Xhigh | EffortLevel::Max) => '\u{25c9}',
            Some(EffortLevel::High) => '\u{25cf}',
        }
    }

    pub fn render(&self, width: u16, cancel_shortcut: &str) -> super::ui::Rendered {
        // One read per render, legacy's `useTheme()`-once rule. This module has
        // no `&InteractiveState`, so it takes the process palette directly; a
        // caller that holds `state.theme` should call [`Self::render_with_theme`]
        // with it instead.
        self.render_with_theme(width, cancel_shortcut, &theme::current())
    }

    /// [`Self::render`] with the palette supplied by the caller.
    ///
    /// The render rule is "resolve the setting once, thread the palette", which
    /// is what [`crate::tty::ui`]'s approval dialog does with
    /// `ApprovalDialog::lines`. Splitting the argument out is what lets a test
    /// drive a known palette instead of whatever `config.json` on this machine
    /// happens to say.
    pub fn render_with_theme(
        &self,
        width: u16,
        cancel_shortcut: &str,
        theme: &theme::Theme,
    ) -> super::ui::Rendered {
        let dim = Style::default().add_modifier(Modifier::DIM);
        let subtle = theme.style("subtle").unwrap_or(dim);
        let title = theme
            .style("remember")
            .unwrap_or_default()
            .add_modifier(Modifier::BOLD);
        let suggestion = theme.style("suggestion");
        let success = theme.style("success");
        // `Pane.tsx:73` indents content two columns. Every content row carries
        // it, and the overflow hint adds `paddingLeft={3}` on top
        // (`ModelPicker.tsx:316`).
        // Cache the indent string to avoid repeated allocations
        let indent_str = "  "; // PANE_PADDING = 2

        // `Pane color="permission"` draws a full-width divider above the content
        // (`Pane.tsx:55-80`), inside `paddingTop={1}`. The hotkey path adds a
        // `marginTop={1}` box around the picker on top of that
        // (`PromptInput.tsx:2056`); the `/model` path does not
        // (`model.tsx:135`), so only the Pane's own row is reproduced — the one
        // both paths share.
        // Cache divider to avoid repeated allocation in hot path
        let divider_width = usize::from(width.max(1));
        let divider = Line::from(Span::styled(
            DIVIDER.to_string().repeat(divider_width),
            theme
                .style("permission")
                .unwrap_or(Style::default().fg(Color::Cyan)),
        ));
        let mut lines = vec![Line::default(), divider];

        lines.push(Line::from(vec![
            Span::raw(indent_str),
            Span::styled(TITLE, title),
        ]));
        // Ink's `Text` word-wraps by default, and both of these lines are
        // `Text` in legacy (`ModelPicker.tsx:273`, `:284`). At 80 columns the
        // header runs to a second row, so wrapping here is what keeps the
        // sentence whole instead of clipping it — and the buffer height is
        // still `lines.len()`, so the erase count follows.
        let text_width = usize::from(width.max(1)).saturating_sub(PANE_PADDING * 2);
        let header = match self.origin {
            ModelPickerOrigin::Tier(tier) => tier.header(),
            _ => HEADER,
        };
        for row in wrap_words(header, text_width) {
            lines.push(Line::from(vec![
                Span::raw(indent_str),
                Span::styled(row, dim),
            ]));
        }
        if let Some(model) = &self.catalog.session_model {
            let session = format!(
                "Currently using {} for this session (set by plan mode). Selecting a model will undo this.",
                single_line(model)
            );
            for row in wrap_words(&session, text_width) {
                lines.push(Line::from(vec![
                    Span::raw(indent_str),
                    Span::styled(row, dim),
                ]));
            }
        }
        // `marginBottom={1}` on the header block.
        lines.push(Line::default());

        let total = self.catalog.options.len();
        let max_index_width = total.to_string().len();
        let index_width = max_index_width + 2;
        // A label is one row of its own. The global cell-based fallback would
        // wrap an over-wide label onto an unindented row that reads like a new
        // option, so clip it here instead; the description column below is
        // measured from the clipped width so both still fit.
        let label_room = usize::from(width.max(1)).saturating_sub(PANE_PADDING + 2 + index_width);
        // Avoid cloning the range - iterate directly
        let labels = (self.visible.start..self.visible.end)
            .map(|index| match self.catalog.options.get(index) {
                Some(option) => {
                    let selected = self.selected == Some(index);
                    let room = label_room
                        .saturating_sub(if selected { 2 } else { 0 })
                        .max(1);
                    (
                        super::truncate_to_width(&single_line(&option.label), room),
                        selected,
                    )
                }
                None => (String::new(), false),
            })
            .collect::<Vec<_>>();
        // `maxLabelWidth` is measured over the VISIBLE rows only
        // (`select.tsx:510-531`), so the description column moves as the list
        // scrolls — the same as legacy.
        let max_label_width = labels
            .iter()
            .map(|(label, selected)| {
                2 + index_width + Span::raw(label.as_str()).width() + if *selected { 2 } else { 0 }
            })
            .max()
            .unwrap_or(0);
        let description_room =
            usize::from(width).saturating_sub(PANE_PADDING + max_label_width + 2);
        let stack_description = description_room < 16;
        // Where the description column starts in every non-stacked row. The
        // padding below pins each row to `max_label_width`, so this is constant.
        let description_column = max_label_width + PANE_PADDING + 2;

        let mut focus_row = None;
        for (offset, index) in (self.visible.start..self.visible.end).enumerate() {
            let Some(option) = self.catalog.options.get(index) else {
                continue;
            };
            let (label, selected) = labels[offset].clone();
            let focused = self.focused == Some(index);
            if focused && focus_row.is_none() {
                focus_row = Some(lines.len());
            }
            // `select.tsx:569-570`: whether the whole list continues past this
            // viewport, not whether this row is last.
            let more_below = self.visible.end < total;
            let more_above = self.visible.start > 0;
            let first_visible = index == self.visible.start;
            let last_visible = index + 1 == self.visible.end;
            // `select.tsx:522`: focus wins, then the two scroll hints.
            let marker = if focused {
                Span::styled(POINTER.to_string(), suggestion.unwrap_or(dim))
            } else if more_below && last_visible {
                Span::styled(ARROW_DOWN.to_string(), dim)
            } else if more_above && first_visible {
                Span::styled(ARROW_UP.to_string(), dim)
            } else {
                Span::raw(" ")
            };
            // `select.tsx:522`: the index is the absolute 1-based position, padded
            // to `maxIndexWidth + 2`, and its own `<Text dimColor>` keeps it dim
            // even inside a coloured row.
            let index_text = format!("{:<width$}", format!("{}.", index + 1), width = index_width);
            let label_style = if selected {
                success.unwrap_or_default()
            } else if focused {
                suggestion.unwrap_or_default()
            } else {
                Style::default()
            };
            let mut spans = vec![
                Span::raw(indent_str),
                marker,
                Span::raw(" "),
                Span::styled(index_text, dim),
                Span::styled(label.clone(), label_style),
            ];
            if selected {
                spans.push(Span::raw(" "));
                spans.push(Span::styled(TICK.to_string(), success.unwrap_or_default()));
            }
            let mut description_rows = Vec::new();
            if !stack_description && !option.description.is_empty() {
                let cell = 2
                    + index_width
                    + Span::raw(label.as_str()).width()
                    + if selected { 2 } else { 0 };
                let padding = max_label_width.saturating_sub(cell) + 2;
                spans.push(Span::raw(" ".repeat(padding)));
                // Ink's `Text` word-wraps; the cell-based fallback in
                // `dialog_frame_with_focus` would split a word and start the
                // remainder at column 0. Wrap here instead so a narrow frame
                // keeps the description aligned under its own column.
                let description_style = label_style.add_modifier(Modifier::DIM);
                let mut rows =
                    wrap_words(&single_line(&option.description), description_room).into_iter();
                if let Some(first) = rows.next() {
                    spans.push(Span::styled(first, description_style));
                }
                for row in rows {
                    description_rows.push(Line::from(vec![
                        Span::raw(" ".repeat(description_column)),
                        Span::styled(row, description_style),
                    ]));
                }
            }
            lines.push(Line::from(spans));
            lines.extend(description_rows);
        }
        let hidden = total.saturating_sub(VISIBLE_OPTIONS);
        if hidden > 0 {
            lines.push(Line::from(vec![
                Span::raw(" ".repeat(PANE_PADDING + 3)),
                Span::styled(format!("and {hidden} more{ELLIPSIS}"), dim),
            ]));
        }
        // `marginBottom={1}` on the list block.
        lines.push(Line::default());
        if stack_description
            && let Some(option) = self.focused_option()
            && !option.description.is_empty()
        {
            for row in wrap_words(&single_line(&option.description), text_width) {
                lines.push(Line::from(vec![
                    Span::raw(indent_str),
                    Span::styled(row, dim),
                ]));
            }
        }

        let auto = self.catalog.app_effort.is_none() && !self.toggled_effort;
        if self
            .focused_option()
            .is_some_and(|option| option.effort.supported)
        {
            let displayed = if auto { None } else { self.display_effort() };
            let symbol_style = displayed
                .and_then(|_| theme.style("claude"))
                .unwrap_or(subtle);
            let level = displayed
                .map(|level| capitalize(level.as_str()))
                .unwrap_or_else(|| "Auto".into());
            let indicator = Span::styled(Self::effort_symbol(displayed).to_string(), symbol_style);
            let label = format!("{level} effort");
            // The adjustment hint is optional chrome. On a narrow terminal it
            // is dropped before the effort level it explains, so the block
            // keeps its one row instead of wrapping the dialog taller (and,
            // on a short terminal, pushing the footer out of the viewport).
            let mut spans = vec![
                Span::raw(indent_str),
                indicator,
                Span::raw(" "),
                Span::styled(label.clone(), dim),
            ];
            let hint = "\u{2190} \u{2192} to adjust";
            let used = 1 + 1 + Span::raw(label.as_str()).width();
            if used + 1 + Span::raw(hint).width() <= text_width {
                spans.push(Span::raw(" "));
                spans.push(Span::styled(hint, subtle));
            }
            lines.push(Line::from(spans));
        } else {
            let name = self
                .focused_option()
                .map(|option| single_line(&option.label))
                .unwrap_or_default();
            // Same priority on a narrow row: keep "Effort not supported",
            // drop the model name before the status itself.
            let unsupported = "Effort not supported";
            let with_name = format!("{unsupported} for {name}");
            let text =
                if name.is_empty() || 1 + 1 + Span::raw(with_name.as_str()).width() > text_width {
                    unsupported.to_owned()
                } else {
                    with_name
                };
            lines.push(Line::from(vec![
                Span::raw(indent_str),
                Span::styled(Self::effort_symbol(None).to_string(), subtle),
                Span::styled(format!(" {text}"), subtle),
            ]));
        }
        // `marginBottom={1}` on the effort block.
        lines.push(Line::default());

        // `ModelPicker.tsx:343-345`'s fast-mode note, with its own
        // `marginBottom={1}`. `.or_else(|| !cooldown)` is already decided by the
        // host; a cooldown or disabled build hands `None`.
        if let Some(notice) = &self.catalog.fast_mode_notice {
            let bold = dim.add_modifier(Modifier::BOLD);
            // Both sentences are one Ink `Text` (`ModelPicker.tsx:344`), so they
            // word-wrap like the header; the ON arm is longer than the pane at
            // 100 columns and takes a second row. The bold token is recoloured
            // by locating it inside each wrapped row, which keeps the spans
            // aligned after the break.
            let (text, token) = match notice {
                FastModeNotice::TurnOn { model } => (
                    format!("Use /fast to turn on Fast mode ({model} only)."),
                    "/fast",
                ),
                FastModeNotice::On { model } => (
                    format!(
                        "Fast mode is ON and available with {model} only (/fast). Switching to other models turn off fast mode."
                    ),
                    "ON",
                ),
            };
            for row in wrap_words(&text, text_width) {
                let mut spans = vec![Span::raw(indent_str)];
                match row.find(token) {
                    Some(at) => {
                        let (before, rest) = row.split_at(at);
                        let (word, after) = rest.split_at(token.len());
                        if !before.is_empty() {
                            spans.push(Span::styled(before.to_owned(), dim));
                        }
                        spans.push(Span::styled(word.to_owned(), bold));
                        if !after.is_empty() {
                            spans.push(Span::styled(after.to_owned(), dim));
                        }
                    }
                    None => spans.push(Span::styled(row, dim)),
                }
                lines.push(Line::from(spans));
            }
            lines.push(Line::default());
        }

        // The footer. `Press … again to exit` arrives prebuilt from the event
        // loop (`rust/tty.rs:6876-6883` hands `state.status` in while a double
        // press is armed).
        //
        // Otherwise `Byline` joins `KeyboardShortcutHint shortcut="Enter"
        // action="confirm"` ("Enter to confirm") and `ConfigurableShortcutHint
        // action="select:cancel" description="exit"` ("Esc to exit") with
        // " · " (`ModelPicker.tsx:353-356`).
        let footer = if cancel_shortcut.starts_with("Press ") {
            single_line(cancel_shortcut)
        } else {
            format!(
                "Enter to confirm \u{b7} {} to {}",
                single_line(cancel_shortcut),
                if matches!(self.origin, ModelPickerOrigin::Tier(_)) {
                    "back"
                } else {
                    "exit"
                }
            )
        };
        // On a narrow pane the exit key is the part users need; clip the
        // confirmation prose first instead of the tail that names it.
        let footer_room = usize::from(width.max(1)).saturating_sub(PANE_PADDING);
        let footer = if Span::raw(footer.as_str()).width() <= footer_room {
            footer
        } else if footer.starts_with("Press ") {
            super::truncate_to_width(&footer, footer_room)
        } else {
            let compact = format!("Enter \u{b7} {}", single_line(cancel_shortcut));
            if Span::raw(compact.as_str()).width() <= footer_room {
                compact
            } else {
                super::truncate_to_width(&single_line(cancel_shortcut), footer_room)
            }
        };
        lines.push(Line::from(vec![
            Span::raw(indent_str),
            Span::styled(footer, dim.add_modifier(Modifier::ITALIC)),
        ]));

        super::ui::dialog_frame_with_focus(lines, width, focus_row)
    }
}

/// `lodash.capitalize`: first character upper-cased, the rest lower-cased.
fn capitalize(text: &str) -> String {
    let mut characters = text.chars();
    match characters.next() {
        Some(first) => {
            first.to_uppercase().collect::<String>() + &characters.as_str().to_lowercase()
        }
        None => String::new(),
    }
}

/// Greedy word wrap at `width` display columns, the shape Ink's `Text` applies
/// to `ModelPicker.tsx`'s header and session lines. A single word wider than the
/// width is left whole rather than split: Ink breaks long words too, but nothing
/// on these two lines is a URL or a path, and a split word would read worse than
/// the clip this replaces.
fn wrap_words(text: &str, width: usize) -> Vec<String> {
    let room = width.max(1);
    let mut rows = Vec::new();
    let mut row = String::new();
    for word in text.split_whitespace() {
        let word_width = Span::raw(word).width();
        if row.is_empty() {
            row.push_str(word);
            continue;
        }
        if Span::raw(row.as_str()).width() + 1 + word_width <= room {
            row.push(' ');
            row.push_str(word);
        } else {
            rows.push(std::mem::take(&mut row));
            row.push_str(word);
        }
    }
    if !row.is_empty() {
        rows.push(row);
    }
    if rows.is_empty() {
        rows.push(String::new());
    }
    rows
}

fn single_line(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect()
}

fn numeric_index(text: &str) -> Option<usize> {
    if text.is_empty() {
        return None;
    }
    let normalized = text
        .chars()
        .map(|character| match character {
            '\u{ff10}'..='\u{ff19}' => {
                char::from_u32(character as u32 - 0xff10 + '0' as u32).unwrap()
            }
            other => other,
        })
        .collect::<String>();
    if !normalized.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    normalized.parse::<usize>().ok()?.checked_sub(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn option(
        model: Option<&str>,
        provider: Option<&str>,
        default: EffortLevel,
    ) -> ModelPickerOption {
        ModelPickerOption {
            model: model.map(str::to_owned),
            provider_id: provider.map(str::to_owned),
            label: model.unwrap_or("Default (recommended)").to_owned(),
            description: "fixture provider".to_owned(),
            effort: ModelEffort {
                supported: true,
                supports_max: false,
                supports_none: false,
                default,
            },
        }
    }

    fn picker(count: usize) -> ModelPickerState {
        ModelPickerState::new(
            ModelPickerCatalog {
                options: (0..count)
                    .map(|index| option(Some(&format!("model-{index}")), None, EffortLevel::High))
                    .collect(),
                ..Default::default()
            },
            ModelPickerOrigin::Hotkey,
        )
    }

    fn select(picker: &mut ModelPickerState, input: PickerInput) -> ModelPickerSelection {
        match picker.apply(input) {
            PickerOutcome::Select(selected) => selected,
            other => panic!("expected selection, got {other:?}"),
        }
    }

    /// The palette is pinned rather than read from this machine's `config.json`,
    /// so a colour assertion means the same thing on every box. `dark` is also
    /// `theme::DEFAULT_THEME`, the arm a box with no config resolves to.
    fn dark() -> theme::Theme {
        theme::Theme::from_name("dark")
    }

    fn render(picker: &ModelPickerState, width: u16) -> super::super::ui::Rendered {
        picker.render_with_theme(width, "Esc", &dark())
    }

    /// Rendered rows with the SGR sequences removed — the byte-capture shape
    /// `rust/tty.rs`'s approval-dialog tests use.
    fn plain_rows(rendered: &super::super::ui::Rendered) -> Vec<String> {
        super::super::ui::lines(&rendered.buffer)
            .iter()
            .map(|row| super::super::strip_ansi_sequences(row))
            .collect()
    }

    /// Index of the row carrying `needle`, so a test can name a row by what it
    /// says rather than by an offset that moves when the header wraps.
    fn row_with(rows: &[String], needle: &str) -> usize {
        rows.iter()
            .position(|row| row.contains(needle))
            .unwrap_or_else(|| panic!("no row contains {needle:?}: {rows:?}"))
    }

    /// The rendered option rows, in order, up to the overflow hint.
    fn option_rows(rows: &[String]) -> Vec<String> {
        rows.iter()
            .filter(|row| option_row_like(row))
            .cloned()
            .collect()
    }

    /// Row shape: optional `❯`/`↓`/`↑` marker, then `{n}.`.
    fn option_row_like(row: &str) -> bool {
        let trimmed = row.trim_start_matches([' ', POINTER, ARROW_DOWN, ARROW_UP]);
        trimmed.split_whitespace().next().is_some_and(|word| {
            word.strip_suffix('.').is_some_and(|digits| {
                !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
            })
        })
    }

    /// Index of the first option row — the chrome above it wraps, so its row
    /// number depends on the width.
    fn first_option_row(rows: &[String]) -> usize {
        rows.iter()
            .position(|row| option_row_like(row))
            .unwrap_or_else(|| panic!("no option rows: {rows:?}"))
    }

    #[test]
    fn provider_identity_does_not_deduplicate_identical_model_names() {
        let catalog = ModelPickerCatalog {
            initial: Some("same".into()),
            initial_provider_id: Some("b".into()),
            options: vec![
                option(Some("same"), Some("a"), EffortLevel::High),
                option(Some("same"), Some("b"), EffortLevel::High),
            ],
            ..Default::default()
        };
        assert_eq!(catalog.options[0].key(), "same\0a");
        assert_eq!(catalog.options[1].key(), "same\0b");
        let mut picker = ModelPickerState::new(catalog, ModelPickerOrigin::SlashCommand);
        assert_eq!(picker.focused, Some(1));
        let selected = select(&mut picker, PickerInput::Accept);
        assert_eq!(selected.model.as_deref(), Some("same"));
        assert_eq!(selected.provider_id.as_deref(), Some("b"));
        assert_eq!(selected.origin, ModelPickerOrigin::SlashCommand);
        assert_eq!(
            select(&mut picker, PickerInput::Numeric("1".into()))
                .provider_id
                .as_deref(),
            Some("a")
        );
    }

    #[test]
    fn a_bare_initial_model_focuses_its_matching_provider_row() {
        let catalog = ModelPickerCatalog {
            initial: Some("same".into()),
            options: vec![
                option(Some("first"), Some("a"), EffortLevel::Medium),
                option(Some("same"), Some("b"), EffortLevel::High),
            ],
            ..Default::default()
        };
        let picker = ModelPickerState::new(catalog, ModelPickerOrigin::SlashCommand);
        assert_eq!(picker.focused, Some(1));
        assert_eq!(picker.effort, Some(EffortLevel::High));
        assert_eq!(picker.catalog.options.len(), 2);
    }

    fn duplicate_picker() -> ModelPickerState {
        let mut first_duplicate = option(Some("dup"), Some("d"), EffortLevel::High);
        first_duplicate.label = "duplicate first".into();
        let mut later_duplicate = first_duplicate.clone();
        later_duplicate.label = "duplicate later".into();
        ModelPickerState::new(
            ModelPickerCatalog {
                initial: Some("first".into()),
                options: vec![
                    option(Some("first"), Some("f"), EffortLevel::High),
                    first_duplicate,
                    later_duplicate,
                    option(Some("last"), Some("l"), EffortLevel::High),
                ],
                ..Default::default()
            },
            ModelPickerOrigin::SlashCommand,
        )
    }

    #[test]
    fn duplicate_routes_have_one_pointer_and_each_row_can_be_selected() {
        let mut picker = duplicate_picker();
        picker.catalog.options[2].effort.supported = false;
        for (index, label) in [(1, "duplicate first"), (2, "duplicate later")] {
            picker.apply(PickerInput::Next);
            assert_eq!(picker.focused, Some(index));
            assert_eq!(picker.focused_option().unwrap().label, label);
            let rendered = render(&picker, 80);
            let rows = option_rows(&plain_rows(&rendered));
            assert_eq!(rows.iter().filter(|row| row.contains(POINTER)).count(), 1);
            assert!(rows[index].contains(POINTER) && rows[index].contains(label));
            assert!(rows[0].contains(TICK));
            assert!(picker.visible.contains(&index));
        }
        picker.toggled_effort = true;
        assert!(
            select(&mut picker, PickerInput::Numeric("2".into()))
                .selected_effort
                .is_some()
        );
        assert!(
            select(&mut picker, PickerInput::Numeric("3".into()))
                .selected_effort
                .is_none()
        );
        assert!(
            select(&mut picker, PickerInput::Accept)
                .selected_effort
                .is_none()
        );
        picker.apply(PickerInput::Previous);
        assert_eq!(picker.focused, Some(1));
        assert_eq!(picker.focus_key("dup\0d"), PickerOutcome::Ignore);
        assert_eq!(picker.focus_key("last\0l"), PickerOutcome::Redraw);
        assert_eq!(picker.focused, Some(3));
        assert_eq!(picker.focus_key("missing"), PickerOutcome::Ignore);
    }

    #[test]
    fn navigation_always_keeps_the_focused_physical_row_visible() {
        let mut options = vec![option(Some("first"), Some("f"), EffortLevel::High)];
        options.extend(std::iter::repeat_n(
            option(Some("dup"), Some("d"), EffortLevel::High),
            12,
        ));
        options.push(option(Some("last"), Some("l"), EffortLevel::Low));
        let mut picker = ModelPickerState::new(
            ModelPickerCatalog {
                options,
                initial: Some("last".into()),
                initial_provider_id: Some("l".into()),
                ..Default::default()
            },
            ModelPickerOrigin::SlashCommand,
        );
        assert_eq!(picker.focused, Some(13));
        for input in [
            PickerInput::Next,
            PickerInput::Previous,
            PickerInput::PageUp,
            PickerInput::PageDown,
        ] {
            for _ in 0..15 {
                picker.apply(input.clone());
                let focus = picker.focused.unwrap();
                assert!(picker.visible.contains(&focus));
                assert_eq!(picker.visible.len(), VISIBLE_OPTIONS);
                let rows = option_rows(&plain_rows(&render(&picker, 80)));
                assert_eq!(rows.len(), VISIBLE_OPTIONS);
                assert_eq!(rows.iter().filter(|row| row.contains(POINTER)).count(), 1);
                assert!(rows[focus - picker.visible.start].contains(POINTER));
            }
        }
        for (key, index) in [("dup\0d", 1), ("last\0l", 13), ("first\0f", 0)] {
            picker.focus_key(key);
            assert_eq!(picker.focused, Some(index));
            assert!(picker.visible.contains(&index));
        }
    }

    #[test]
    fn default_is_null_and_unknown_current_model_is_appended_and_focused() {
        let catalog = ModelPickerCatalog {
            options: vec![option(None, None, EffortLevel::High)],
            ..Default::default()
        };
        let mut picker = ModelPickerState::new(catalog.clone(), ModelPickerOrigin::Hotkey);
        assert_eq!(picker.catalog.options[0].key(), NO_PREFERENCE);
        assert_eq!(select(&mut picker, PickerInput::Accept).model, None);
        let picker = ModelPickerState::new(
            ModelPickerCatalog {
                initial: Some("PrivateCaseSensitive".into()),
                options: catalog.options,
                ..Default::default()
            },
            ModelPickerOrigin::Hotkey,
        );
        assert_eq!(picker.focused, Some(1));
        assert_eq!(
            picker.focused_option().unwrap().description,
            "Current model"
        );
        assert_eq!(
            picker.focused_option().unwrap().model.as_deref(),
            Some("PrivateCaseSensitive")
        );
    }

    #[test]
    fn arrows_wrap_and_scroll_by_the_source_boundaries() {
        let mut picker = picker(13);
        assert_eq!(picker.visible, 0..10);
        picker.apply(PickerInput::Previous);
        assert_eq!((picker.focused, picker.visible.clone()), (Some(12), 3..13));
        picker.apply(PickerInput::Next);
        assert_eq!((picker.focused, picker.visible.clone()), (Some(0), 0..10));
        for _ in 0..10 {
            picker.apply(PickerInput::Next);
        }
        assert_eq!((picker.focused, picker.visible.clone()), (Some(10), 1..11));
        for _ in 0..9 {
            picker.apply(PickerInput::Previous);
        }
        assert_eq!((picker.focused, picker.visible.clone()), (Some(1), 0..10));
    }

    #[test]
    fn pages_clamp_instead_of_wrapping_and_keep_source_viewport() {
        let mut picker = picker(23);
        picker.apply(PickerInput::PageDown);
        assert_eq!((picker.focused, picker.visible.clone()), (Some(10), 1..11));
        picker.apply(PickerInput::PageDown);
        assert_eq!((picker.focused, picker.visible.clone()), (Some(20), 11..21));
        picker.apply(PickerInput::PageDown);
        assert_eq!((picker.focused, picker.visible.clone()), (Some(22), 13..23));
        picker.apply(PickerInput::PageDown);
        assert_eq!(picker.focused, Some(22));
        picker.apply(PickerInput::PageUp);
        assert_eq!((picker.focused, picker.visible.clone()), (Some(12), 12..22));
        picker.apply(PickerInput::PageUp);
        assert_eq!((picker.focused, picker.visible.clone()), (Some(2), 2..12));
        picker.apply(PickerInput::PageUp);
        assert_eq!((picker.focused, picker.visible.clone()), (Some(0), 0..10));
    }

    #[test]
    fn numeric_selection_uses_the_full_list_and_normalizes_fullwidth_digits() {
        let mut picker = picker(23);
        assert_eq!(
            select(&mut picker, PickerInput::Numeric("\u{ff11}\u{ff12}".into()))
                .model
                .as_deref(),
            Some("model-11")
        );
        for text in ["0", "24", "1a", " 1", "", "999999999999999999999999999"] {
            assert_eq!(
                picker.apply(PickerInput::Numeric(text.into())),
                PickerOutcome::Ignore
            );
        }
    }

    #[test]
    fn picker_effort_defaults_follow_focus_but_unsupported_rows_do_not_commit() {
        let mut first = option(Some("first"), None, EffortLevel::Medium);
        first.effort.supports_max = true;
        let mut second = option(Some("second"), None, EffortLevel::High);
        second.effort.supported = false;
        let mut picker = ModelPickerState::new(
            ModelPickerCatalog {
                options: vec![first, second],
                ..Default::default()
            },
            ModelPickerOrigin::Hotkey,
        );
        assert_eq!(picker.effort, Some(EffortLevel::Medium));
        picker.apply(PickerInput::Next);
        assert_eq!(picker.effort, Some(EffortLevel::High));
        picker.apply(PickerInput::IncreaseEffort);
        assert!(!picker.toggled_effort);
        picker.apply(PickerInput::Previous);
        picker.apply(PickerInput::IncreaseEffort);
        picker.apply(PickerInput::IncreaseEffort);
        assert_eq!(picker.effort, Some(EffortLevel::Max));
        picker.apply(PickerInput::Next);
        assert_eq!(picker.effort, Some(EffortLevel::Max));
        assert_eq!(picker.display_effort(), Some(EffortLevel::High));
        assert_eq!(
            select(&mut picker, PickerInput::Accept).selected_effort,
            None
        );
    }

    #[test]
    fn effort_row_drops_the_adjust_hint_before_the_level_on_narrow_widths() {
        let picker = picker(2);
        let wide = plain_rows(&render(&picker, 60));
        let narrow = plain_rows(&render(&picker, 20));

        let wide_effort = row_with(&wide, "effort");
        assert!(wide[wide_effort].contains("to adjust"), "{wide:?}");
        assert!(wide[wide_effort].contains("Auto effort"), "{wide:?}");

        // The level survives; only the optional arrow hint is sacrificed.
        let narrow_effort = row_with(&narrow, "effort");
        assert!(narrow[narrow_effort].contains("Auto effort"), "{narrow:?}");
        assert!(
            !narrow.iter().any(|row| row.contains("to adjust")),
            "the hint must not wrap onto its own row: {narrow:?}"
        );
        assert!(
            narrow
                .iter()
                .all(|row| Span::raw(row.as_str()).width() <= 20),
            "{narrow:?}"
        );
    }

    #[test]
    fn picker_effort_none_is_an_explicit_selection() {
        let mut row = option(None, None, EffortLevel::High);
        row.effort.supports_none = true;
        let mut picker = ModelPickerState::new(
            ModelPickerCatalog {
                options: vec![row],
                ..Default::default()
            },
            ModelPickerOrigin::Hotkey,
        );
        picker.apply(PickerInput::IncreaseEffort);
        let selected = select(&mut picker, PickerInput::Accept);
        assert_eq!(selected.selected_effort, Some(EffortLevel::None));
    }

    #[test]
    fn picker_effort_enter_does_not_commit_auto_or_an_inherited_level() {
        for app_effort in [
            None,
            Some(json!("high")),
            Some(json!("medium")),
            Some(json!(75)),
        ] {
            let mut picker = ModelPickerState::new(
                ModelPickerCatalog {
                    options: vec![option(None, None, EffortLevel::High)],
                    app_effort,
                    ..Default::default()
                },
                ModelPickerOrigin::SlashCommand,
            );
            assert_eq!(
                select(&mut picker, PickerInput::Accept).selected_effort,
                None
            );
        }
    }

    #[test]
    fn picker_effort_manual_default_is_explicit_but_display_clamping_is_not() {
        let mut picker = picker(1);
        picker.apply(PickerInput::IncreaseEffort);
        picker.apply(PickerInput::DecreaseEffort);
        let selected = select(&mut picker, PickerInput::Accept);
        assert_eq!(selected.selected_effort, Some(EffortLevel::High));
        let mut picker = ModelPickerState::new(
            ModelPickerCatalog {
                options: vec![option(None, None, EffortLevel::High)],
                app_effort: Some(json!("max")),
                ..Default::default()
            },
            ModelPickerOrigin::Hotkey,
        );
        assert_eq!(picker.display_effort(), Some(EffortLevel::High));
        assert_eq!(picker.effort, Some(EffortLevel::Max));
        assert_eq!(
            select(&mut picker, PickerInput::Accept).selected_effort,
            None
        );
        picker.apply(PickerInput::IncreaseEffort);
        assert_eq!(picker.effort, Some(EffortLevel::Low));
    }

    #[test]
    fn explicit_xhigh_survives_picker_value_conversion() {
        let effort = EffortLevel::from_value(&json!("xhigh"), false);
        assert_eq!(effort, EffortLevel::Xhigh);
        assert_eq!(effort.as_str(), "xhigh");
        assert_eq!(ModelPickerState::effort_symbol(Some(effort)), '\u{25c9}');
    }

    #[test]
    fn numeric_effort_conversion_obeys_internal_user_ranges() {
        for (number, expected) in [
            (-1, EffortLevel::Low),
            (50, EffortLevel::Low),
            (51, EffortLevel::Medium),
            (85, EffortLevel::Medium),
            (86, EffortLevel::High),
            (100, EffortLevel::High),
            (101, EffortLevel::Max),
        ] {
            assert_eq!(EffortLevel::from_value(&json!(number), true), expected);
            assert_eq!(
                EffortLevel::from_value(&json!(number), false),
                EffortLevel::High
            );
        }
        assert_eq!(
            EffortLevel::from_value(&json!("bogus"), true),
            EffortLevel::High
        );
        assert_eq!(
            EffortLevel::from_value(&json!(50.5), true),
            EffortLevel::Medium
        );
    }

    #[test]
    fn picker_effort_numeric_selection_only_commits_a_manual_adjustment() {
        let mut picker = ModelPickerState::new(
            ModelPickerCatalog {
                options: vec![
                    option(Some("medium"), None, EffortLevel::Medium),
                    option(Some("high"), None, EffortLevel::High),
                ],
                ..Default::default()
            },
            ModelPickerOrigin::Hotkey,
        );
        let selected = select(&mut picker, PickerInput::Numeric("2".into()));
        assert_eq!(selected.model.as_deref(), Some("high"));
        assert_eq!(selected.selected_effort, None);
        assert_eq!(picker.focused, Some(0));

        picker.apply(PickerInput::DecreaseEffort);
        let selected = select(&mut picker, PickerInput::Numeric("2".into()));
        assert_eq!(selected.selected_effort, Some(EffortLevel::Low));
    }

    #[test]
    fn empty_catalog_is_safe_to_navigate_cancel_and_render() {
        let mut picker = picker(0);
        for input in [
            PickerInput::Next,
            PickerInput::Previous,
            PickerInput::PageUp,
            PickerInput::PageDown,
            PickerInput::DecreaseEffort,
        ] {
            picker.apply(input);
        }
        assert_eq!(picker.apply(PickerInput::Accept), PickerOutcome::Ignore);
        assert_eq!(picker.apply(PickerInput::Cancel), PickerOutcome::Cancel);
        let rendered = render(&picker, 1);
        assert_eq!(rendered.buffer.area.width, 1);
        assert_eq!(rendered.caret, None);
    }

    #[test]
    fn render_caps_visible_options_and_has_no_prompt_or_cursor_at_narrow_widths() {
        let picker = picker(25);
        // The height is the arithmetic of the chrome plus `VISIBLE_OPTIONS`
        // rows, and it grows with the header's wrap at narrow widths — which is
        // why it is read from the frame rather than asserted as one number.
        let wide = render(&picker, 80);
        let expected_height = plain_rows(&wide).len();
        assert_eq!(
            expected_height,
            // Pane's paddingTop, divider, title, 2 header rows, gap, 10 rows,
            // overflow, gap, effort, gap, footer
            1 + 1 + 1 + 2 + 1 + VISIBLE_OPTIONS + 1 + 1 + 1 + 1 + 1
        );
        for width in [1, 8, 20, 80] {
            let rendered = render(&picker, width);
            assert_eq!(rendered.buffer.area.width, width);
            assert_eq!(rendered.caret, None);
        }
        for width in [80, 20] {
            let rendered = render(&picker, width);
            let rows = plain_rows(&rendered);
            assert_eq!(rows.len() as u16, rendered.buffer.area.height);
            assert!(
                rows.len() < expected_height + 12,
                "narrow wrapping must not blow the frame up: {} rows at {width}",
                rows.len()
            );
        }
        let rendered = render(&picker, 80);
        let rows = plain_rows(&rendered);
        let text = rows.join("\n");
        assert!(text.contains("model-9"));
        assert!(!text.contains("model-10"));
        assert!(
            text.contains("and 15 more\u{2026}"),
            "legacy spells the overflow hint with one U+2026 (`ModelPicker.tsx:316`): {text}"
        );
        assert!(!text.contains("codeness>"));
        // The full frame, chrome included, in order. This is the assertion the
        // legacy comparison is about: a reader of the buffer sees the Pane's
        // leading row and divider, the title, the header, the pointer-rows, the
        // overflow hint, the effort line and the footer.
        assert_eq!(
            rows[0], "",
            "`Pane.tsx:74` wraps its content in `paddingTop={{1}}`"
        );
        assert_eq!(
            rows[1],
            "\u{2500}".repeat(80),
            "the Pane's divider spans the frame (`Pane.tsx:55-80`)"
        );
        assert_eq!(rows[2], format!("  {TITLE}"));
        // The header is one `Text` (`ModelPicker.tsx:273`), so it word-wraps;
        // at 80 columns it takes two rows and the sentence survives whole.
        assert_eq!(
            rows[3],
            "  Switch between models. Applies to this session and future Claude Code",
        );
        assert_eq!(
            rows[4],
            "  sessions. For other/previous model names, specify with --model."
        );
        assert_eq!(rows[5], "", "`marginBottom` is 1 on the header block");
        let first = first_option_row(&rows);
        assert_eq!(first, 6);
        // The list has 25 rows, so the index column is two digits wide and each
        // index is padded to `maxIndexWidth + 2` (`select.tsx:522`). The
        // description column is aligned from `maxLabelWidth` over the VISIBLE
        // rows (`select.tsx:510-531`).
        assert_eq!(
            rows[first], "  \u{276f} 1.  model-0 \u{2714}  fixture provider",
            "row 0 is both focused and selected: a 25-row list has no `initial`, so \
             CustomSelect's `defaultValue` falls to its first option \
             (`ModelPicker.tsx:126-134`)"
        );
        assert_eq!(
            rows[first + 1],
            "    2.  model-1    fixture provider",
            "an unfocused, unselected row: marker, padded index, label, padding, description"
        );
        assert_eq!(
            rows[first + 9],
            "  \u{2193} 10. model-9    fixture provider",
            "the last visible row of a longer list carries the down arrow"
        );
        assert_eq!(
            rows[first + VISIBLE_OPTIONS],
            "     and 15 more\u{2026}",
            "three extra columns on top of the pane's padding (`ModelPicker.tsx:316`)"
        );
        assert_eq!(
            rows[row_with(&rows, "effort")],
            "  \u{25cb} Auto effort \u{2190} \u{2192} to adjust"
        );
        assert_eq!(
            rows.last().unwrap(),
            "  Enter to confirm \u{b7} Esc to exit"
        );
    }

    #[test]
    fn the_mounted_selection_is_ticked_and_the_focused_row_is_pointed() {
        // Two things legacy paints that the port had neither of: the `✔` on the
        // value the list was mounted with (`select.tsx:521`) and the `❯` on the
        // focused row (`select.tsx:522`).
        let mut catalog = picker(3).catalog;
        catalog.initial = Some("model-1".to_owned());
        let mut picker = ModelPickerState::new(catalog, ModelPickerOrigin::SlashCommand);
        let rendered = render(&picker, 80);
        let rows = plain_rows(&rendered);
        let first = first_option_row(&rows);
        assert_eq!(rows[first], "    1. model-0    fixture provider");
        // `defaultValue` is `initialValue`, so row 1 is selected AND focused:
        // pointer in the marker column, tick after the label. Because the
        // selected row is the widest label column, every description aligns
        // past the tick.
        assert_eq!(
            rows[first + 1],
            "  \u{276f} 2. model-1 \u{2714}  fixture provider"
        );
        // The tick and the label follow `success`.
        let success = dark().color("success").unwrap();
        let row = (first + 1) as u16;
        let tick_column = (PANE_PADDING + 1 + 1 + 3 + "model-1".len() + 1) as u16;
        assert_eq!(
            rendered
                .buffer
                .cell(ratatui::layout::Position::new(tick_column, row))
                .unwrap()
                .symbol(),
            TICK.to_string(),
        );
        assert_eq!(
            rendered
                .buffer
                .cell(ratatui::layout::Position::new(tick_column, row))
                .unwrap()
                .fg,
            success,
            "`isSelected` paints `success` (`select.tsx:521`)"
        );
        assert_eq!(
            rendered
                .buffer
                .cell(ratatui::layout::Position::new(
                    (PANE_PADDING + 6) as u16,
                    row
                ))
                .unwrap()
                .fg,
            success,
            "the selected LABEL is `success` too, not just the tick"
        );
        // Moving focus keeps the tick where it was: selection does not follow
        // the cursor (`Select` only changes `value` on accept).
        picker.apply(PickerInput::Next);
        let rows_after = plain_rows(&render(&picker, 80));
        let first_after = first_option_row(&rows_after);
        assert!(
            rows_after[first_after + 1].contains(TICK),
            "the tick stays on the selected row, not the focused one: {:?}",
            rows_after[first_after + 1]
        );
        assert!(
            !rows_after[first_after + 1].contains(POINTER),
            "focus moved off row 1: {:?}",
            rows_after[first_after + 1]
        );
        assert_eq!(
            rows_after[first_after + 2],
            "  \u{276f} 3. model-2    fixture provider"
        );
    }

    #[test]
    fn a_provider_scoped_model_has_a_single_visible_selection_tick() {
        let mut catalog = picker(2).catalog;
        catalog.initial = Some("model-0".to_owned());
        catalog.options[0].provider_id = Some("p".to_owned());
        let picker = ModelPickerState::new(catalog, ModelPickerOrigin::SlashCommand);
        let rendered = render(&picker, 80);
        let rows = plain_rows(&rendered);
        let first = first_option_row(&rows);
        assert!(
            rows[first].contains(POINTER),
            "the row is focused: {:?}",
            rows[first]
        );
        assert!(rows[first].contains(TICK), "{rows:?}");
        assert_eq!(rows.iter().filter(|row| row.contains(TICK)).count(), 1);
    }

    #[test]
    fn the_scroll_hints_mark_the_viewport_edges_only_when_the_list_continues() {
        // `select.tsx:569-570`: `areMoreOptionsBelow = visibleToIndex <
        // options.length`, `areMoreOptionsAbove = visibleFromIndex > 0`; the
        // hint only replaces the marker on the first/last VISIBLE row.
        let mut picker = picker(25);
        let rendered = render(&picker, 80);
        let rows = plain_rows(&rendered);
        let first = first_option_row(&rows);
        assert_eq!(
            rows[first + VISIBLE_OPTIONS - 1],
            "  \u{2193} 10. model-9    fixture provider"
        );
        assert!(
            !rows[first].contains(ARROW_UP),
            "nothing is above the first viewport"
        );
        picker.apply(PickerInput::PageDown);
        let rendered = render(&picker, 80);
        let rows = plain_rows(&rendered);
        let first = first_option_row(&rows);
        assert!(
            rows[first].contains(ARROW_UP),
            "row 11 of the list is the viewport's first: {:?}",
            rows[first]
        );
        assert!(
            !rows[first + VISIBLE_OPTIONS - 1].contains(ARROW_DOWN),
            "the last row is focused here, so it shows the pointer, not the arrow"
        );
        // The final page: nothing below, and the last row still visible.
        for _ in 0..2 {
            picker.apply(PickerInput::PageDown);
        }
        let rows = plain_rows(&render(&picker, 80));
        assert!(
            !rows.iter().any(|row| row.contains(ARROW_DOWN)),
            "the tail of the list has nothing below: {rows:?}"
        );
    }

    #[test]
    fn the_effort_line_carries_the_symbol_and_says_when_effort_is_unsupported() {
        let mut supported = option(Some("opus"), None, EffortLevel::Medium);
        supported.effort.supports_max = true;
        let mut unsupported = option(Some("haiku"), None, EffortLevel::High);
        unsupported.effort.supported = false;
        let mut picker = ModelPickerState::new(
            ModelPickerCatalog {
                options: vec![supported, unsupported],
                ..Default::default()
            },
            ModelPickerOrigin::Hotkey,
        );
        let effort_row = |rows: &[String]| {
            rows.iter()
                .find(|row| row.to_lowercase().contains("effort"))
                .cloned()
                .unwrap_or_else(|| panic!("no effort row: {rows:?}"))
        };
        assert_eq!(
            effort_row(&plain_rows(&render(&picker, 80))),
            "  \u{25cb} Auto effort \u{2190} \u{2192} to adjust"
        );
        // Cycling to `max` changes the symbol (`EffortIndicator.ts:27-42`).
        picker.apply(PickerInput::IncreaseEffort);
        picker.apply(PickerInput::IncreaseEffort);
        assert_eq!(picker.effort, Some(EffortLevel::Max));
        assert_eq!(
            effort_row(&plain_rows(&render(&picker, 80))),
            "  \u{25c9} Max effort \u{2190} \u{2192} to adjust",
            "`max` is in the cycle only because the row supports it"
        );
        // The other arm: no cycle, symbol still shown
        // (`ModelPicker.tsx:333` else-branch).
        picker.apply(PickerInput::Next);
        assert_eq!(
            effort_row(&plain_rows(&render(&picker, 80))),
            "  \u{25cb} Effort not supported for haiku"
        );
    }

    #[test]
    fn the_header_session_line_and_footer_are_legacy_text() {
        let mut catalog = picker(2).catalog;
        catalog.session_model = Some("plan-model".to_owned());
        let picker = ModelPickerState::new(catalog, ModelPickerOrigin::SlashCommand);
        let rendered = render(&picker, 80);
        let rows = plain_rows(&rendered);
        assert_eq!(rows[2], "  Select model");
        // The header and session lines are one `Text` each, so they wrap; the
        // block ends at the first blank `marginBottom` row. Both are asserted by
        // rejoining what was wrapped, which is the shape that proves the text
        // survived whole rather than being clipped at the frame edge. The two
        // paragraphs are separated only by the wrap, so the header is split off
        // by its own last sentence.
        let block = rows
            .iter()
            .skip(3)
            .take_while(|row| !row.is_empty())
            .map(|row| row.trim_start())
            .collect::<Vec<_>>()
            .join(" ");
        let (header, session) = block
            .split_once(" Currently using ")
            .expect("the session line follows the header in the same block");
        assert_eq!(
            header, HEADER,
            "legacy's own header text (`ModelPicker.tsx:273`), wrapped not clipped"
        );
        assert_eq!(
            format!("Currently using {session}"),
            "Currently using plan-model for this session (set by plan mode). Selecting a model will undo this.",
            "the session-override sentence (`ModelPicker.tsx:284`)"
        );
        assert_eq!(
            rows.last().unwrap(),
            "  Enter to confirm \u{b7} Esc to exit",
            "a configured shortcut is echoed verbatim"
        );
        // The double-press notice arrives prebuilt and is printed alone.
        let armed = picker.render_with_theme(80, "Press Ctrl+C again to exit", &dark());
        assert_eq!(
            plain_rows(&armed).last().unwrap(),
            "  Press Ctrl+C again to exit"
        );
    }

    #[test]
    fn the_divider_title_and_roles_take_their_colour_from_the_palette() {
        // The roles legacy names, checked across all six palettes: `permission`
        // for the Pane divider, `remember` for the title, `suggestion` for the
        // focused row, `success` for the selected one, `inactive`/`subtle` for
        // the dim lines.
        for name in [
            "dark",
            "light",
            "dark-ansi",
            "light-ansi",
            "dark-daltonized",
            "light-daltonized",
        ] {
            let theme = theme::Theme::from_name(name);
            let mut catalog = picker(2).catalog;
            catalog.initial = Some("model-0".to_owned());
            let picker = ModelPickerState::new(catalog, ModelPickerOrigin::Hotkey);
            let rendered = picker.render_with_theme(80, "Esc", &theme);
            let cell = |column: usize, row: usize| {
                rendered
                    .buffer
                    .cell(ratatui::layout::Position::new(column as u16, row as u16))
                    .unwrap()
                    .fg
            };
            assert_eq!(
                cell(0, 1),
                theme.color("permission").unwrap(),
                "{name}: the Pane divider is `permission`"
            );
            assert_eq!(
                cell(PANE_PADDING, 2),
                theme.color("remember").unwrap(),
                "{name}: the title is `remember`"
            );
            let first = first_option_row(&plain_rows(&rendered));
            // Row 0 is focused and selected at once: the pointer is
            // `suggestion`, the label and tick are `success`.
            assert_eq!(
                cell(PANE_PADDING, first),
                theme.color("suggestion").unwrap(),
                "{name}: the focused pointer is `suggestion`"
            );
            assert_eq!(
                cell(PANE_PADDING + 5, first),
                theme.color("success").unwrap(),
                "{name}: the selected label wins over focus, as `select.tsx:522` orders it"
            );
            let effort = row_with(&plain_rows(&rendered), "Auto effort");
            assert_eq!(
                cell(PANE_PADDING, effort),
                theme.color("subtle").unwrap(),
                "{name}: automatic effort"
            );
            let mut picker = picker;
            picker.apply(PickerInput::IncreaseEffort);
            let explicit = picker.render_with_theme(80, "Esc", &theme);
            let effort = row_with(&plain_rows(&explicit), "effort");
            assert_eq!(
                explicit
                    .buffer
                    .cell(ratatui::layout::Position::new(
                        PANE_PADDING as u16,
                        effort as u16
                    ))
                    .unwrap()
                    .fg,
                theme.color("claude").unwrap(),
                "{name}: explicitly selected effort"
            );
        }
    }

    /// The capability list `default_options` builds: a Default row carrying the
    /// resolved default model and its price, then Fast / Balance / Quality rows
    /// labelled by capability and deployment with neutral descriptions. The
    /// fast-mode turn-on line sits above the footer's
    /// "Enter to confirm · Esc to exit".
    fn capability_catalog() -> ModelPickerCatalog {
        ModelPickerCatalog {
            options: vec![
                ModelPickerOption {
                    model: None,
                    provider_id: None,
                    label: "Default (recommended)".to_owned(),
                    description: "Use the default model (currently Sonnet 4.6) · $3/$15 per Mtok"
                        .to_owned(),
                    effort: ModelEffort {
                        supported: true,
                        default: EffortLevel::High,
                        ..Default::default()
                    },
                },
                ModelPickerOption {
                    model: Some("claude-haiku-4-5-20251001".to_owned()),
                    provider_id: None,
                    label: "Fast · Haiku 4.5".to_owned(),
                    description: "Fastest".to_owned(),
                    effort: ModelEffort {
                        supported: true,
                        default: EffortLevel::High,
                        ..Default::default()
                    },
                },
                ModelPickerOption {
                    model: Some("claude-sonnet-4-6".to_owned()),
                    provider_id: None,
                    label: "Balance · Sonnet 4.6".to_owned(),
                    description: "Best for everyday tasks".to_owned(),
                    effort: ModelEffort {
                        supported: true,
                        default: EffortLevel::High,
                        ..Default::default()
                    },
                },
                ModelPickerOption {
                    model: Some("claude-opus-4-6".to_owned()),
                    provider_id: None,
                    label: "Quality · Opus 4.6".to_owned(),
                    description: "Most capable".to_owned(),
                    effort: ModelEffort {
                        supported: true,
                        default: EffortLevel::High,
                        ..Default::default()
                    },
                },
            ],
            cancel_notice: Some("Sonnet 4.6 (default)".to_owned()),
            fast_mode_notice: Some(FastModeNotice::TurnOn {
                model: "Opus 4.6".to_owned(),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn capability_model_picker_frame_has_default_price_fast_notice_and_confirm_footer() {
        let picker = ModelPickerState::new(capability_catalog(), ModelPickerOrigin::SlashCommand);
        let rendered = render(&picker, 100);
        let rows = plain_rows(&rendered);
        // The four capability rows: Default keeps the resolved model and its
        // price; the tier rows pair a capability label with a neutral role.
        let first = first_option_row(&rows);
        let option_rows = &rows[first..first + 4];
        for (row, index, label, description) in [
            (
                &option_rows[0],
                "1.",
                "Default (recommended)",
                "Use the default model (currently Sonnet 4.6) · $3/$15 per Mtok",
            ),
            (&option_rows[1], "2.", "Fast · Haiku 4.5", "Fastest"),
            (
                &option_rows[2],
                "3.",
                "Balance · Sonnet 4.6",
                "Best for everyday tasks",
            ),
            (&option_rows[3], "4.", "Quality · Opus 4.6", "Most capable"),
        ] {
            assert!(
                row.contains(format!("{index} {label}").as_str()) && row.contains(description),
                "expected {index} {label:?} + {description:?}, got {row:?}"
            );
        }
        // Row 0 is both focused and selected (`defaultValue` is the first key
        // when nothing is mounted): pointer plus tick.
        assert!(option_rows[0].contains(POINTER) && option_rows[0].contains(TICK));
        // `ModelPicker.tsx:343-345` then the standalone footer, each separated
        // by its `marginBottom={1}`.
        let n = rows.len();
        assert_eq!(rows[n - 1], "  Enter to confirm \u{b7} Esc to exit");
        assert_eq!(rows[n - 2], "");
        assert_eq!(
            rows[n - 3],
            "  Use /fast to turn on Fast mode (Opus 4.6 only)."
        );
        assert_eq!(rows[n - 4], "");
        assert!(rows[n - 5].contains("Auto effort"));
        // The fast-mode key is bold inside the dim sentence (`<Text bold>`).
        let fast = (n - 3) as u16;
        let column = rows[n - 3].find("/fast").unwrap() as u16;
        assert!(
            rendered
                .buffer
                .cell(ratatui::layout::Position::new(column, fast))
                .unwrap()
                .modifier
                .contains(Modifier::BOLD),
            "`/fast` is `<Text bold>` inside the dim notice"
        );
        assert_eq!(
            picker.cancel_notice().as_deref(),
            Some("Kept model as Sonnet 4.6 (default)")
        );
    }

    #[test]
    fn cancel_notice_is_slash_only_and_falls_back_through_the_mounted_labels() {
        let hotkey = ModelPickerState::new(capability_catalog(), ModelPickerOrigin::Hotkey);
        assert_eq!(hotkey.cancel_notice(), None);
        let mut catalog = capability_catalog();
        catalog.cancel_notice = None;
        catalog.current_label = Some("Current fixture".to_owned());
        let slash = ModelPickerState::new(catalog, ModelPickerOrigin::SlashCommand);
        assert_eq!(
            slash.cancel_notice().as_deref(),
            Some("Kept model as Current fixture")
        );
        let mut catalog = capability_catalog();
        catalog.cancel_notice = None;
        catalog.current_label = None;
        catalog.initial = Some("claude-sonnet-4-6".to_owned());
        let slash = ModelPickerState::new(catalog, ModelPickerOrigin::SlashCommand);
        assert_eq!(
            slash.cancel_notice().as_deref(),
            Some("Kept model as claude-sonnet-4-6")
        );
    }

    /// The default row's description is longer than the description column at
    /// 60 and 80 columns. It must wrap at word boundaries and align every
    /// continuation under the column it started in; the cell-level fallback
    /// used to split "currently" and start the rest at column 0.
    #[test]
    fn capability_descriptions_wrap_under_their_column_on_narrow_frames() {
        let picker = ModelPickerState::new(capability_catalog(), ModelPickerOrigin::SlashCommand);
        for width in [60u16, 80] {
            let rendered = render(&picker, width);
            let rows = plain_rows(&rendered);
            assert!(
                rows.iter()
                    .all(|row| Span::raw(row.as_str()).width() <= usize::from(width)),
                "{width}: row too wide: {rows:?}"
            );
            let text = rows.join("\n");
            assert!(
                !text.contains("curren\ntly"),
                "{width}: the description was split mid-word: {rows:?}"
            );
            let first = first_option_row(&rows);
            let (label, _) = rows[first].split_once("Use the default model").unwrap();
            let column = Span::raw(label).width();
            let continuation = &rows[first + 1];
            assert_eq!(
                continuation.len() - continuation.trim_start_matches(' ').len(),
                column,
                "{width}: continuation does not align at column {column}: {continuation:?}"
            );
            assert!(
                continuation.contains("currently")
                    || continuation.contains("$3/$15")
                    || continuation.contains("per Mtok"),
                "{width}: unexpected continuation: {continuation:?}"
            );
        }
    }

    #[test]
    fn fast_mode_on_notice_matches_the_legacy_sentence() {
        let mut catalog = capability_catalog();
        catalog.fast_mode_notice = Some(FastModeNotice::On {
            model: "Opus 4.6".to_owned(),
        });
        let picker = ModelPickerState::new(catalog, ModelPickerOrigin::SlashCommand);
        let rows = plain_rows(&render(&picker, 100));
        // One Ink `Text`, so it wraps at the pane width; rejoin the rows to
        // prove the sentence survives whole rather than being clipped.
        let start = row_with(&rows, "Fast mode is");
        let joined = rows[start..]
            .iter()
            .take_while(|row| !row.is_empty())
            .map(|row| row.trim_start())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            joined,
            "Fast mode is ON and available with Opus 4.6 only (/fast). Switching to other models turn off fast mode."
        );
        assert!(
            rows[start..]
                .iter()
                .any(|row| row.contains("models turn off")),
            "the notice must not be clipped at the frame edge: {rows:?}"
        );
        // The footer still follows the notice's `marginBottom`.
        assert_eq!(
            rows.last().unwrap(),
            "  Enter to confirm \u{b7} Esc to exit"
        );
    }

    // --- resize / empty / oversized list safety ---------------------------

    #[test]
    fn render_survives_resize_for_empty_and_long_catalogs() {
        for count in [0usize, 1, 10, 11, 100] {
            let picker = picker(count);
            for width in [0u16, 1, 2, 8, 20, 40, 80, 120, 200] {
                let rendered = render(&picker, width);
                assert_eq!(rendered.buffer.area.width, width.max(1));
                assert_eq!(rendered.caret, None);
                let rows = plain_rows(&rendered);
                assert_eq!(rows.len() as u16, rendered.buffer.area.height);
                let options = option_rows(&rows).len();
                assert!(
                    options <= VISIBLE_OPTIONS,
                    "count={count} width={width}: {options} option rows"
                );
            }
        }
    }

    #[test]
    fn keyboard_walk_over_a_hundred_rows_stays_in_bounds() {
        let mut picker = picker(100);
        for step in 0..500 {
            let input = match step % 4 {
                0 => PickerInput::Next,
                1 => PickerInput::Previous,
                2 => PickerInput::PageDown,
                _ => PickerInput::PageUp,
            };
            assert_eq!(picker.apply(input), PickerOutcome::Redraw);
            let focused = picker.focused.expect("non-empty catalog");
            assert!(focused < picker.catalog.options.len());
            assert!(picker.visible.start <= picker.visible.end);
            assert!(picker.visible.end <= picker.catalog.options.len());
            // The focused row is always inside the rendered window.
            assert!(
                picker.visible.contains(&focused),
                "step={step} visible={:?} focused={focused}",
                picker.visible
            );
        }
    }

    #[test]
    fn numeric_selection_reaches_rows_past_the_visible_window() {
        let mut picker = picker(100);
        let selected = select(&mut picker, PickerInput::Numeric("100".to_owned()));
        assert_eq!(selected.model.as_deref(), Some("model-99"));
        assert!(picker.visible.contains(&picker.focused.unwrap()));
    }

    #[test]
    fn long_option_labels_are_one_row_and_never_overflow_at_narrow_widths() {
        let mut catalog = ModelPickerCatalog {
            options: (0..6)
                .map(|index| {
                    let mut option = option(
                        Some("raccoon/sn-deepseek-v4-1-flash-1017"),
                        None,
                        EffortLevel::High,
                    );
                    option.label = if index == 0 {
                        "\u{6a21}\u{578b}👩‍💻".repeat(24)
                    } else {
                        format!("deployment-{index}-with-a-very-long-label")
                    };
                    option.description = "provider description ".repeat(8);
                    option
                })
                .collect(),
            ..Default::default()
        };
        catalog.options[2].model = Some("same".into());
        catalog.options[2].provider_id = Some("p".into());
        let picker = ModelPickerState::new(catalog, ModelPickerOrigin::SlashCommand);
        for width in [24u16, 40, 60, 80, 120] {
            let rows = plain_rows(&render(&picker, width));
            assert!(
                rows.iter()
                    .all(|row| Span::raw(row.as_str()).width() <= usize::from(width)),
                "{width}: {rows:?}"
            );
            assert_eq!(
                option_rows(&rows).len(),
                picker.visible.len(),
                "{width}: a wrapped label became a phantom option: {rows:?}"
            );
            assert!(
                rows.iter()
                    .any(|row| row.contains('\u{2026}') || row.contains('\u{6a21}')),
                "{width}: long labels vanished: {rows:?}"
            );
        }
    }

    #[test]
    fn compact_footer_keeps_the_configured_cancel_shortcut() {
        let picker = picker(3);
        for shortcut in ["Ctrl+Q", "Alt+Backspace"] {
            for width in [16u16, 24, 40, 60, 80, 120] {
                let rows = plain_rows(&picker.render_with_theme(width, shortcut, &dark()));
                let footer = rows.last().expect("the picker has a footer");
                assert!(footer.contains(shortcut), "{width}: {footer:?}");
                assert!(!footer.contains("Esc"), "{width}: {footer:?}");
                assert!(Span::raw(footer.as_str()).width() <= usize::from(width));
            }
        }
    }

    #[test]
    fn empty_catalog_ignores_numeric_paste_selection() {
        let mut picker = picker(0);
        for text in ["", "0", "1", "12", "abc", "\u{ff11}\u{ff12}"] {
            assert_eq!(
                picker.apply(PickerInput::Numeric(text.to_owned())),
                PickerOutcome::Ignore,
                "numeric {text:?}"
            );
        }
        assert_eq!(picker.apply(PickerInput::Accept), PickerOutcome::Ignore);
        assert_eq!(picker.visible, 0..0);
        assert_eq!(picker.focused, None);
    }
}
