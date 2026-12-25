//! ModelPicker and CustomSelect state, with no credentials in the UI contract.
//!
//! The render follows legacy's two components: `src/components/ModelPicker.tsx`
//! (the chrome around the list) and `src/components/CustomSelect/select.tsx`'s
//! two-column layout (`select.tsx:492-531`, `TwoColumnRow` `:660-689`), which is
//! what the picker selects because its options carry descriptions and no `input`
//! row. `NOTES.md` records the side-by-side comparison and what is still missing.
use std::ops::Range;

use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use serde_json::Value;

use super::theme;

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const NO_PREFERENCE: &str = "__NO_PREFERENCE__";
pub const VISIBLE_OPTIONS: usize = 12;

/// `ModelPicker.tsx:273` — the dim line under the title.
pub const HEADER: &str = "Choose a model for this session and future CodeNess sessions. For other model names, specify with --model.";
/// `ModelPicker.tsx:268`.
pub const TITLE: &str = "Select model";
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
    pub supports_xhigh: bool,
    pub supports_none: bool,
    pub default: EffortLevel,
}

impl Default for ModelEffort {
    fn default() -> Self {
        Self {
            supported: false,
            supports_max: false,
            supports_xhigh: false,
            supports_none: false,
            default: EffortLevel::High,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelPickerOption {
    /// None is a real Default selection, never the string "default".
    pub model: Option<String>,
    pub is_literal_model: bool,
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
    pub is_literal_model: bool,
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
                is_literal_model: false,
                provider_id: catalog.initial_provider_id.clone(),
                label: catalog
                    .current_label
                    .clone()
                    .unwrap_or_else(|| initial.clone()),
                description: "Current model".to_owned(),
                effort: catalog.current_effort,
            });
        }
        let mut selected = selected
            .or_else(|| {
                catalog
                    .options
                    .iter()
                    .position(|option| option.provider_id == catalog.initial_provider_id)
            })
            .or_else(|| (!catalog.options.is_empty()).then_some(0));
        if selected.is_some_and(|index| {
            catalog.options[index].provider_id != catalog.initial_provider_id
                && !catalog.options[index].effort.supported
        }) {
            selected = catalog.options.iter().position(|option| {
                option.provider_id == catalog.initial_provider_id && option.effort.supported
            });
        }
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

    fn move_focus(&mut self, next: bool, page: bool, page_size: usize) {
        let Some(focused) = self.focused else { return };
        let row_count = self.catalog.options.len();
        let count = page_size.max(1).min(row_count);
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
        self.focus_row(target, start, count);
    }

    fn focus_row(&mut self, row: usize, preferred_start: usize, page_size: usize) {
        let total = self.catalog.options.len();
        let count = page_size.max(1).min(total);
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
        self.focus_row(index, self.visible.start, VISIBLE_OPTIONS);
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
        if caps.supports_xhigh || caps.supports_max {
            levels.push(EffortLevel::Xhigh);
        }
        if caps.supports_max && !levels.contains(&EffortLevel::Max) {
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
            is_literal_model: option.is_literal_model,
            provider_id: option.provider_id.clone(),
            selected_effort: (self.toggled_effort && option.effort.supported)
                .then_some(self.effort)
                .flatten(),
        })
    }

    pub fn apply(&mut self, input: PickerInput) -> PickerOutcome {
        self.apply_at_width(input, 80)
    }

    pub fn apply_at_width(&mut self, input: PickerInput, width: u16) -> PickerOutcome {
        let page_size = self.visible_count(width);
        match input {
            PickerInput::Next => self.move_focus(true, false, page_size),
            PickerInput::Previous => self.move_focus(false, false, page_size),
            PickerInput::PageDown => self.move_focus(true, true, page_size),
            PickerInput::PageUp => self.move_focus(false, true, page_size),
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
            (Some(EffortLevel::Xhigh), Some(option)) if !option.effort.supports_xhigh => {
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

    fn visible_count(&self, width: u16) -> usize {
        if width <= 40 { 6 } else { VISIBLE_OPTIONS }
    }

    fn rendered_range(&self, width: u16) -> Range<usize> {
        let total = self.catalog.options.len();
        let limit = self.visible_count(width);
        let count = total.min(limit);
        if count == 0 {
            return 0..0;
        }
        let focused = self.focused.unwrap_or(0).min(total - 1);
        let start = focused
            .saturating_add(1)
            .saturating_sub(count)
            .min(total - count);
        start..start + count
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
        let width = width.max(1);
        let total = self.catalog.options.len();
        let range = self.rendered_range(width);
        let (subtle, primary, focus_style, selected_style) = picker_palette(theme);
        let inset = usize::from(width >= 16);
        let mut lines = Vec::new();
        let mut title = vec![
            Span::raw(" ".repeat(inset)),
            Span::styled(
                TITLE,
                theme
                    .style("remember")
                    .unwrap_or(primary)
                    .add_modifier(Modifier::BOLD),
            ),
        ];
        let count = format!("{total} models");
        if usize::from(width)
            >= inset + Span::raw(TITLE).width() + Span::raw(count.as_str()).width() + 2
        {
            title.push(Span::raw(" ".repeat(usize::from(width).saturating_sub(
                inset + Span::raw(TITLE).width() + Span::raw(count.as_str()).width(),
            ))));
            title.push(Span::styled(count, subtle));
        }
        lines.push(Line::from(title));
        if total > 0 && usize::from(width) >= 32 {
            lines.push(Line::from(vec![
                Span::raw(" ".repeat(inset)),
                Span::styled(
                    format!("Models {}–{} of {}", range.start + 1, range.end, total),
                    subtle,
                ),
            ]));
        } else if total == 0 {
            lines.push(Line::from(Span::styled(
                format!("{}No models available", " ".repeat(inset)),
                subtle,
            )));
        }
        if let Some(model) = self.catalog.session_model.as_deref() {
            let detail = format!("Session override · {}", single_line(model));
            lines.push(Line::from(vec![
                Span::raw(" ".repeat(inset)),
                Span::styled(
                    super::truncate_to_width(&detail, usize::from(width).saturating_sub(inset)),
                    subtle,
                ),
            ]));
        }

        let index_width = total.max(1).to_string().len();
        let details_width = match width {
            0..=40 => 0,
            41..=63 => 14.min(usize::from(width) / 3),
            _ => 28.min(usize::from(width) / 3),
        };
        let row_fixed = inset + index_width + 8 + details_width;
        let label_width = usize::from(width).saturating_sub(row_fixed).max(1);
        let mut focus_row = None;
        for index in range.clone() {
            let Some(option) = self.catalog.options.get(index) else {
                continue;
            };
            let focused = self.focused == Some(index);
            let selected = self.selected == Some(index);
            if focused {
                focus_row = Some(lines.len());
            }
            let marker = if focused { "›" } else { " " };
            let label = super::truncate_to_width(&single_line(&option.label), label_width);
            let label_padding = label_width.saturating_sub(Span::raw(label.as_str()).width());
            let mut metadata = single_line(&option.description);
            if metadata.is_empty() {
                metadata = option.provider_id.clone().unwrap_or_default();
            } else if let Some(provider) = option
                .provider_id
                .as_deref()
                .filter(|value| !value.is_empty())
                && !metadata.contains(provider)
            {
                metadata.push_str(" · ");
                metadata.push_str(provider);
            }
            let metadata = super::truncate_to_width(&metadata, details_width);
            let mut row = vec![
                Span::raw(" ".repeat(inset)),
                Span::styled(marker, if focused { focus_style } else { subtle }),
                Span::raw(" "),
                Span::styled(
                    format!("{:>width$}.", index + 1, width = index_width),
                    subtle,
                ),
                Span::raw(" "),
                Span::styled(
                    label,
                    if focused {
                        focus_style
                    } else if selected {
                        selected_style
                    } else {
                        primary
                    },
                ),
                Span::raw(" ".repeat(label_padding + 1)),
                Span::styled(if selected { "✓" } else { " " }, selected_style),
            ];
            if details_width > 0 {
                row.push(Span::raw("  "));
                row.push(Span::styled(metadata, subtle));
            }
            lines.push(Line::from(row));
        }

        if let Some(option) = self.focused_option() {
            if option.effort.supported {
                let level = if self.catalog.app_effort.is_none()
                    && !self.toggled_effort
                    && self.effort.is_none()
                {
                    "Auto".to_owned()
                } else {
                    self.display_effort()
                        .map(|value| capitalize(value.as_str()))
                        .unwrap_or_else(|| "Auto".to_owned())
                };
                let effort = format!("Reasoning · {level} effort · ←/→ adjust");
                lines.push(Line::from(vec![
                    Span::raw(" ".repeat(inset)),
                    Span::styled(
                        super::truncate_to_width(&effort, usize::from(width).saturating_sub(inset)),
                        subtle,
                    ),
                ]));
            }
        }

        if usize::from(width) >= 64 {
            if let Some(notice) = &self.catalog.fast_mode_notice {
                let text = match notice {
                    FastModeNotice::TurnOn { model } => format!("Fast · Use /fast with {model}"),
                    FastModeNotice::On { model } => format!("Fast mode ON · {model} only · /fast"),
                };
                lines.push(Line::from(vec![
                    Span::raw(" ".repeat(inset)),
                    Span::styled(
                        super::truncate_to_width(&text, usize::from(width).saturating_sub(inset)),
                        subtle,
                    ),
                ]));
            }
        }
        let cancel = single_line(cancel_shortcut);
        let footer_room = usize::from(width).saturating_sub(inset);
        let full_footer = format!("↑/↓ navigate · Enter select · {cancel} cancel");
        let compact_footer = format!("↑↓ move · Enter · {cancel}");
        let footer = if cancel_shortcut.starts_with("Press ") {
            super::truncate_to_width(&cancel, footer_room)
        } else if Span::raw(full_footer.as_str()).width() <= footer_room {
            full_footer
        } else if Span::raw(compact_footer.as_str()).width() <= footer_room {
            compact_footer
        } else {
            super::truncate_to_width(&cancel, footer_room)
        };
        lines.push(Line::from(vec![
            Span::raw(" ".repeat(inset)),
            Span::styled(footer, subtle),
        ]));
        super::ui::dialog_frame_with_focus(lines, width, focus_row)
    }
}

/// `lodash.capitalize`: first character upper-cased, the rest lower-cased.
fn picker_palette(theme: &theme::Theme) -> (Style, Style, Style, Style) {
    let subtle = theme
        .style("subtle")
        .unwrap_or_else(|| Style::default().add_modifier(Modifier::DIM));
    let primary = theme.style("text").unwrap_or_default();
    let focus = theme
        .style("suggestion")
        .unwrap_or_default()
        .add_modifier(Modifier::BOLD);
    let selected = theme.style("success").unwrap_or(focus);
    (subtle, primary, focus, selected)
}

fn capitalize(text: &str) -> String {
    let mut characters = text.chars();
    match characters.next() {
        Some(first) => {
            first.to_uppercase().collect::<String>() + &characters.as_str().to_lowercase()
        }
        None => String::new(),
    }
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
mod model_picker_render_tests {
    use super::{
        EffortLevel, ModelEffort, ModelPickerCatalog, ModelPickerOption, ModelPickerOrigin,
        ModelPickerState, PickerInput,
    };
    use crate::tty::{theme::Theme, ui::Rendered};
    use ratatui::layout::Position;

    fn catalog() -> ModelPickerCatalog {
        let options = (1..=11)
            .map(|index| ModelPickerOption {
                model: Some(format!("model-{index:02}")),
                is_literal_model: false,
                provider_id: Some("magpie".to_owned()),
                label: format!("Model {index:02}"),
                description: "via magpie".to_owned(),
                effort: ModelEffort::default(),
            })
            .collect();
        ModelPickerCatalog {
            options,
            initial: Some("model-11".to_owned()),
            initial_provider_id: Some("magpie".to_owned()),
            current_label: Some("Model 11".to_owned()),
            current_effort: ModelEffort {
                supported: true,
                supports_max: true,
                supports_xhigh: true,
                supports_none: false,
                default: EffortLevel::High,
            },
            ..ModelPickerCatalog::default()
        }
    }

    fn rows(rendered: &Rendered) -> Vec<String> {
        (0..rendered.buffer.area.height)
            .map(|y| {
                let mut row = String::new();
                for x in 0..rendered.buffer.area.width {
                    if let Some(cell) = rendered.buffer.cell(Position::new(x, y)) {
                        row.push_str(cell.symbol());
                    }
                }
                row
            })
            .collect()
    }

    #[test]
    fn picker_shows_all_models_on_standard_widths_and_scrolls_on_compact_widths() {
        let picker = ModelPickerState::new(catalog(), ModelPickerOrigin::SlashCommand);
        let theme = Theme::default();
        for (width, visible_count) in [(30, 6), (40, 6), (80, 11), (120, 11)] {
            let rendered = picker.render_with_theme(width, "Esc", &theme);
            let row_text = rows(&rendered);
            let models = row_text.iter().filter(|row| row.contains("Model ")).count();
            assert_eq!(rendered.buffer.area.width, width);
            assert_eq!(models, visible_count);
            assert!(rendered.focus().is_some());
        }
    }

    #[test]
    fn compact_page_navigation_matches_the_six_visible_rows() {
        let mut picker = ModelPickerState::new(catalog(), ModelPickerOrigin::SlashCommand);
        picker.focused = Some(0);
        picker.apply_at_width(super::PickerInput::PageDown, 30);
        assert_eq!(picker.focused, Some(6));
        picker.apply_at_width(super::PickerInput::PageUp, 30);
        assert_eq!(picker.focused, Some(0));
    }

    #[test]
    fn xhigh_is_visible_and_cycles_between_high_and_max() {
        let mut catalog = catalog();
        catalog.options[0].effort = ModelEffort {
            supported: true,
            supports_max: true,
            supports_xhigh: true,
            supports_none: false,
            default: EffortLevel::Xhigh,
        };
        catalog.options[1].effort = ModelEffort::default();
        let mut picker = ModelPickerState::new(catalog, ModelPickerOrigin::SlashCommand);
        picker.focus_row(0, 0, super::VISIBLE_OPTIONS);
        assert_eq!(picker.display_effort(), Some(EffortLevel::Xhigh));
        assert!(
            rows(&picker.render_with_theme(100, "Esc", &Theme::default()))
                .iter()
                .any(|row| row.contains("Xhigh effort"))
        );

        picker.apply_at_width(PickerInput::IncreaseEffort, 100);
        assert_eq!(picker.display_effort(), Some(EffortLevel::Max));
        picker.apply_at_width(PickerInput::DecreaseEffort, 100);
        assert_eq!(picker.display_effort(), Some(EffortLevel::Xhigh));
        picker.apply_at_width(PickerInput::DecreaseEffort, 100);
        assert_eq!(picker.display_effort(), Some(EffortLevel::High));
    }

    #[test]
    fn unsupported_gateway_models_do_not_hide_effort_for_the_active_provider() {
        let mut catalog = catalog();
        catalog.initial = Some("custom-model".to_owned());
        catalog.initial_provider_id = Some("magpie".to_owned());
        catalog.app_effort = Some(serde_json::json!("xhigh"));
        let option_count = catalog.options.len();
        let picker = ModelPickerState::new(catalog, ModelPickerOrigin::SlashCommand);
        assert_eq!(picker.focused, Some(option_count));
        assert_eq!(picker.display_effort(), Some(EffortLevel::Xhigh));
    }
}
