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











































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































































 
