//! Ink-compatible renderer: a port of `src/ink/{screen,output,log-update,
//! terminal,optimizer}.ts`.
//!
//! The legacy TUI is React/Ink. Its terminal bytes come from a pipeline that is
//! independent of React: `Output` collects write/clear/clip operations, applies
//! them to a packed cell `Screen`, and `LogUpdate` diffs the previous and next
//! screens, emitting only changed cells as relative cursor moves plus cached
//! style transitions. `terminal::writeDiffToTerminal` serialises the patch list.
//!
//! This module is that pipeline. It exists because the previous Rust renderer
//! painted a ratatui `Buffer` and reprinted the whole block every frame: same
//! text, very different bytes. Earlier port notes described a Bun-generated
//! renderer oracle, but its fixture and probe are absent from this checkout,
//! and this module has no replay test.
//!
//! Deliberately not ported here: `blit`/`shift`/`noSelect` (screen-reuse and
//! text-selection optimisations that never change the emitted bytes for a
//! freshly painted frame), React reconciliation, and Yoga layout. The first
//! production caller converts the existing viewport buffer into styled runs, so
//! the layout half stays where it is until the component tree is ported.

use std::collections::{HashMap, HashSet};

use ratatui::style::{Modifier, Style};

use super::{colour::colour_code, cursor::display_width};

// ---------------------------------------------------------------------------
// ANSI codes and the style pool
// ---------------------------------------------------------------------------

/// One SGR open code and the code that closes it, matching ansi-styles.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct AnsiCode {
    pub code: String,
    pub end_code: String,
}

impl AnsiCode {
    pub(crate) fn new(code: &str, end_code: &str) -> Self {
        Self {
            code: format!("\u{1b}[{code}m"),
            end_code: format!("\u{1b}[{end_code}m"),
        }
    }

    fn raw(code: String, end_code: String) -> Self {
        Self { code, end_code }
    }
}

const RESET_CODE: &str = "\u{1b}[0m";

fn end_code_set() -> &'static HashSet<&'static str> {
    static SET: std::sync::OnceLock<HashSet<&'static str>> = std::sync::OnceLock::new();
    SET.get_or_init(|| {
        [
            "\u{1b}[0m",
            "\u{1b}[22m",
            "\u{1b}[23m",
            "\u{1b}[24m",
            "\u{1b}[25m",
            "\u{1b}[27m",
            "\u{1b}[28m",
            "\u{1b}[29m",
            "\u{1b}[39m",
            "\u{1b}[49m",
            "\u{1b}[54m",
            "\u{1b}[55m",
            "\u{1b}[59m",
            "\u{1b}[65m",
            "\u{1b}[75m",
        ]
        .into_iter()
        .collect()
    })
}

fn is_intensity(code: &AnsiCode) -> bool {
    code.code == "\u{1b}[1m" || code.code == "\u{1b}[2m"
}

/// `reduceAnsiCodes`: the minimum start-code list that renders the same style.
fn reduce_ansi_codes(codes: &[AnsiCode]) -> Vec<AnsiCode> {
    let ends = end_code_set();
    let mut out: Vec<AnsiCode> = Vec::new();
    for code in codes {
        if code.code == RESET_CODE {
            out.clear();
        } else if ends.contains(code.code.as_str()) {
            out.retain(|existing| existing.end_code != code.code);
        } else if is_intensity(code) {
            if !out
                .iter()
                .any(|existing| existing.code == code.code && existing.end_code == code.end_code)
            {
                out.push(code.clone());
            }
        } else {
            out.retain(|existing| existing.end_code != code.end_code);
            out.push(code.clone());
        }
    }
    out
}

/// `diffAnsiCodes`: the codes needed to go from `from` to `to`.
fn diff_ansi_codes(from: &[AnsiCode], to: &[AnsiCode]) -> Vec<AnsiCode> {
    let end_codes_in_to: HashSet<&str> = to.iter().map(|c| c.end_code.as_str()).collect();
    let start_codes_in_to: HashSet<&str> = to.iter().map(|c| c.code.as_str()).collect();
    let start_codes_in_from: HashSet<&str> = from.iter().map(|c| c.code.as_str()).collect();

    let mut result: Vec<AnsiCode> = Vec::new();
    let kept: Vec<AnsiCode> = from
        .iter()
        .filter(|code| {
            if is_intensity(code) {
                !start_codes_in_to.contains(code.code.as_str())
            } else {
                !end_codes_in_to.contains(code.end_code.as_str())
            }
        })
        .cloned()
        .collect();
    // SGR 22 同时清除粗体和暗色；重新开启目标样式仍需要的强度属性。
    let resets_intensity = kept.iter().any(is_intensity);
    for code in reduce_ansi_codes(&kept).into_iter().rev() {
        result.push(AnsiCode::raw(code.end_code.clone(), code.code));
    }
    for code in to {
        if !start_codes_in_from.contains(code.code.as_str())
            || (resets_intensity && is_intensity(code))
        {
            result.push(code.clone());
        }
    }
    result
}

fn ansi_codes_to_string(codes: &[AnsiCode]) -> String {
    let mut seen = HashSet::new();
    let mut out = String::new();
    for code in codes {
        if seen.insert(code.code.as_str()) {
            out.push_str(&code.code);
        }
    }
    out
}

/// AnsiCode IDs with the visible-on-space flag in bit 0, like Ink's StylePool.
#[derive(Default)]
pub(crate) struct StylePool {
    ids: HashMap<String, u32>,
    styles: Vec<Vec<AnsiCode>>,
    transitions: HashMap<(u32, u32), String>,
    none: u32,
}

impl StylePool {
    pub(crate) fn new() -> Self {
        let mut pool = Self::default();
        pool.none = pool.intern(Vec::new());
        pool
    }

    pub(crate) fn intern(&mut self, styles: Vec<AnsiCode>) -> u32 {
        let key = styles
            .iter()
            .map(|code| code.code.as_str())
            .collect::<Vec<_>>()
            .join("\0");
        if let Some(id) = self.ids.get(&key) {
            return *id;
        }
        let raw_id = self.styles.len() as u32;
        let visible = if styles.is_empty() {
            false
        } else {
            styles.iter().any(|code| {
                matches!(
                    code.end_code.as_str(),
                    "\u{1b}[49m" | "\u{1b}[27m" | "\u{1b}[24m" | "\u{1b}[29m" | "\u{1b}[55m"
                )
            })
        };
        let id = (raw_id << 1) | u32::from(visible);
        self.styles.push(styles);
        self.ids.insert(key, id);
        id
    }

    pub(crate) fn get(&self, id: u32) -> &[AnsiCode] {
        self.styles
            .get((id >> 1) as usize)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub(crate) fn none(&self) -> u32 {
        self.none
    }

    /// Pre-serialised transition, cached by `(from, to)` like Ink.
    pub(crate) fn transition(&mut self, from: u32, to: u32) -> String {
        if from == to {
            return String::new();
        }
        if let Some(cached) = self.transitions.get(&(from, to)) {
            return cached.clone();
        }
        let codes = diff_ansi_codes(self.get(from), self.get(to));
        let text = ansi_codes_to_string(&codes);
        self.transitions.insert((from, to), text.clone());
        text
    }
}

/// The two attributes a terminal with no colour can still paint. Mirrors
/// `colour::MONOCHROME_VISIBILITY`, which is private to that module.
const MONOCHROME_VISIBILITY: Modifier = Modifier::UNDERLINED.union(Modifier::REVERSED);

/// The marker `ui` stamps on transcript selection cells so the Ink path can
/// still show the selection on a terminal that receives no colour.
///
/// Ratatui's `Cell` has no `sub_modifier`: `Cell::set_style` turns a style's
/// `sub_modifier` into "clear these bits" and `Cell::style()` always reports an
/// empty `sub_modifier`. The themed selection overlay records its inverse in
/// `sub_modifier` (`selection::SelectionStyle::Background`), so that marker can
/// never reach [`style_codes`] through the buffer. `HIDDEN` is emitted by no
/// encoder in this tree, which makes it free to carry the one bit: at level 0
/// [`style_codes`] turns it into SGR 7, and at colour levels it is ignored, so
/// those frames keep their exact bytes.
pub(crate) const MONOCHROME_SELECTION_MARKER: Modifier = Modifier::HIDDEN;

/// Build the SGR code list for a ratatui style at a chalk colour level.
///
/// Chalk emits one escape per attribute (`\x1b[1m\x1b[31m`), not the joined
/// `\x1b[1;31m` the old viewport encoder produced. The absent historical
/// single-attribute capture did not distinguish that case, while combined
/// styled frames use the separate escapes.
///
/// At level 0 every colour is dropped, but the two attributes that still read
/// without it — underline and reverse — survive, matching
/// [`colour::encode`](crate::tty::colour::encode). This is what keeps a find
/// hit, a focused dialog row and a transcript selection visible on a
/// monochrome terminal. Bold/dim/italic/strike stay silent there, matching the
/// recorded legacy behavior.
pub(crate) fn style_codes(level: i8, style: Style) -> Vec<AnsiCode> {
    let monochrome = level <= 0;
    let mut codes = Vec::new();
    let mut reversed = false;
    for (flag, open, close) in [
        (Modifier::BOLD, "1", "22"),
        (Modifier::DIM, "2", "22"),
        (Modifier::ITALIC, "3", "23"),
        (Modifier::UNDERLINED, "4", "24"),
        (Modifier::REVERSED, "7", "27"),
        (Modifier::CROSSED_OUT, "9", "29"),
    ] {
        if style.add_modifier.contains(flag) {
            if monochrome && !MONOCHROME_VISIBILITY.contains(flag) {
                continue;
            }
            reversed |= flag == Modifier::REVERSED;
            codes.push(AnsiCode::new(open, close));
        }
    }
    if monochrome {
        // The themed selection cannot paint its background here. Restore the
        // inverse signal from either carrier: the encoder-level `sub_modifier`
        // marker, or the buffer-level marker `ui` adds because `Cell` drops
        // `sub_modifier`.
        if !reversed
            && (style.sub_modifier.contains(Modifier::REVERSED)
                || style.add_modifier.contains(MONOCHROME_SELECTION_MARKER))
        {
            codes.push(AnsiCode::new("7", "27"));
        }
        return codes;
    }
    if let Some(code) = colour_code(level, style.fg, false) {
        codes.push(AnsiCode::new(&code, "39"));
    }
    if let Some(code) = colour_code(level, style.bg, true) {
        codes.push(AnsiCode::new(&code, "49"));
    }
    codes
}

// ---------------------------------------------------------------------------
// Screen
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CellWidth {
    Narrow,
    Wide,
    SpacerTail,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    SpacerHead,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Cell {
    pub ch: String,
    pub style_id: u32,
    pub width: CellWidth,
    pub hyperlink: Option<String>,
}

impl Cell {
    fn blank() -> Self {
        Self {
            ch: " ".to_owned(),
            style_id: 0,
            width: CellWidth::Narrow,
            hyperlink: None,
        }
    }

    fn spacer(width: CellWidth) -> Self {
        Self {
            ch: String::new(),
            style_id: 0,
            width,
            hyperlink: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    fn union(self, other: Rect) -> Rect {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        let right = (self.x + self.width).max(other.x + other.width);
        let bottom = (self.y + self.height).max(other.y + other.height);
        Rect {
            x,
            y,
            width: right - x,
            height: bottom - y,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Screen {
    pub width: i32,
    pub height: i32,
    cells: Vec<Cell>,
    damage: Option<Rect>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl Screen {
    pub(crate) fn new(width: i32, height: i32) -> Self {
        let width = width.max(0);
        let height = height.max(0);
        Self {
            width,
            height,
            cells: vec![Cell::blank(); (width * height) as usize],
            damage: None,
        }
    }

    fn index(&self, x: i32, y: i32) -> Option<usize> {
        if x < 0 || y < 0 || x >= self.width || y >= self.height {
            None
        } else {
            Some((y * self.width + x) as usize)
        }
    }

    pub(crate) fn cell_at(&self, x: i32, y: i32) -> Option<&Cell> {
        self.index(x, y).map(|index| &self.cells[index])
    }

    fn cell_mut(&mut self, x: i32, y: i32) -> Option<&mut Cell> {
        self.index(x, y).map(move |index| &mut self.cells[index])
    }

    fn is_empty_cell(&self, x: i32, y: i32) -> bool {
        match self.cell_at(x, y) {
            Some(cell) => {
                cell.ch == " "
                    && cell.style_id == 0
                    && cell.width == CellWidth::Narrow
                    && cell.hyperlink.is_none()
            }
            None => true,
        }
    }

    fn expand_damage(&mut self, rect: Rect) {
        self.damage = Some(match self.damage {
            Some(current) => current.union(rect),
            None => rect,
        });
    }

    pub(crate) fn set_cell_at(&mut self, x: i32, y: i32, cell: Cell) {
        if x < 0 || y < 0 || x >= self.width || y >= self.height {
            return;
        }
        let prev_width = self
            .cell_at(x, y)
            .map(|current| current.width)
            .unwrap_or(CellWidth::Narrow);
        if prev_width == CellWidth::Wide && cell.width != CellWidth::Wide {
            let spacer_x = x + 1;
            if spacer_x < self.width
                && self
                    .cell_at(spacer_x, y)
                    .is_some_and(|spacer| spacer.width == CellWidth::SpacerTail)
            {
                if let Some(spacer) = self.cell_mut(spacer_x, y) {
                    *spacer = Cell::blank();
                }
            }
        }
        let mut cleared_wide_x = -1;
        if prev_width == CellWidth::SpacerTail && cell.width != CellWidth::SpacerTail && x > 0 {
            if self
                .cell_at(x - 1, y)
                .is_some_and(|wide| wide.width == CellWidth::Wide)
            {
                if let Some(wide) = self.cell_mut(x - 1, y) {
                    *wide = Cell::blank();
                }
                cleared_wide_x = x - 1;
            }
        }
        let min_x = if cleared_wide_x >= 0 {
            cleared_wide_x.min(x)
        } else {
            x
        };
        if let Some(target) = self.cell_mut(x, y) {
            *target = cell.clone();
        }
        self.expand_damage(Rect {
            x: min_x,
            y,
            width: x - min_x + 1,
            height: 1,
        });
        if cell.width == CellWidth::Wide {
            let spacer_x = x + 1;
            if spacer_x < self.width {
                if self
                    .cell_at(spacer_x, y)
                    .is_some_and(|spacer| spacer.width == CellWidth::Wide)
                {
                    let orphan_x = spacer_x + 1;
                    if orphan_x < self.width
                        && self
                            .cell_at(orphan_x, y)
                            .is_some_and(|orphan| orphan.width == CellWidth::SpacerTail)
                    {
                        if let Some(orphan) = self.cell_mut(orphan_x, y) {
                            *orphan = Cell::blank();
                        }
                    }
                }
                if let Some(spacer) = self.cell_mut(spacer_x, y) {
                    *spacer = Cell::spacer(CellWidth::SpacerTail);
                }
                self.expand_damage(Rect {
                    x,
                    y,
                    width: spacer_x - x + 1,
                    height: 1,
                });
            }
        }
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    fn clear_region(&mut self, rect: Rect) {
        let start_x = rect.x.max(0);
        let start_y = rect.y.max(0);
        let max_x = (rect.x + rect.width).min(self.width);
        let max_y = (rect.y + rect.height).min(self.height);
        if start_x >= max_x || start_y >= max_y {
            return;
        }
        for y in start_y..max_y {
            for x in start_x..max_x {
                if let Some(cell) = self.cell_mut(x, y) {
                    *cell = Cell::blank();
                }
            }
        }
        self.expand_damage(Rect {
            x: start_x,
            y: start_y,
            width: max_x - start_x,
            height: max_y - start_y,
        });
    }

    fn read_line(&self, y: i32) -> String {
        let mut line = String::new();
        for x in 0..self.width {
            line.push_str(
                self.cell_at(x, y)
                    .map(|cell| cell.ch.as_str())
                    .unwrap_or(" "),
            );
        }
        line.trim_end().to_owned()
    }
}

// ---------------------------------------------------------------------------
// Output
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) struct Clip {
    pub x1: Option<i32>,
    pub x2: Option<i32>,
    pub y1: Option<i32>,
    pub y2: Option<i32>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn intersect_clip(parent: Option<Clip>, child: Clip) -> Clip {
    let Some(parent) = parent else {
        return child;
    };
    Clip {
        x1: max_defined(parent.x1, child.x1),
        x2: min_defined(parent.x2, child.x2),
        y1: max_defined(parent.y1, child.y1),
        y2: min_defined(parent.y2, child.y2),
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn max_defined(a: Option<i32>, b: Option<i32>) -> Option<i32> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (None, Some(b)) => Some(b),
        (Some(a), None) => Some(a),
        (None, None) => None,
    }
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn min_defined(a: Option<i32>, b: Option<i32>) -> Option<i32> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (None, Some(b)) => Some(b),
        (Some(a), None) => Some(a),
        (None, None) => None,
    }
}

/// A styled run: the exact text, style ID and hyperlink to place at `(x, y)`.
#[derive(Clone, Debug)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) struct StyledRun {
    pub text: String,
    pub style_id: u32,
    pub hyperlink: Option<String>,
}

#[derive(Clone, Debug)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
enum Op {
    Write {
        x: i32,
        y: i32,
        runs: Vec<StyledRun>,
    },
    Clear(Rect),
    Clip(Clip),
    Unclip,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) struct Output {
    width: i32,
    height: i32,
    screen: Screen,
    ops: Vec<Op>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl Output {
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub(crate) fn new(width: i32, height: i32) -> Self {
        Self {
            width,
            height,
            screen: Screen::new(width, height),
            ops: Vec::new(),
        }
    }

    pub(crate) fn write(&mut self, x: i32, y: i32, runs: Vec<StyledRun>) {
        if runs.iter().any(|run| !run.text.is_empty()) {
            self.ops.push(Op::Write { x, y, runs });
        }
    }

    pub(crate) fn clear(&mut self, rect: Rect) {
        self.ops.push(Op::Clear(rect));
    }

    pub(crate) fn clip(&mut self, clip: Clip) {
        self.ops.push(Op::Clip(clip));
    }

    pub(crate) fn unclip(&mut self) {
        self.ops.push(Op::Unclip);
    }

    pub(crate) fn get(mut self) -> Screen {
        for op in &self.ops {
            if let Op::Clear(rect) = op {
                let start_x = rect.x.max(0);
                let start_y = rect.y.max(0);
                let max_x = (rect.x + rect.width).min(self.width);
                let max_y = (rect.y + rect.height).min(self.height);
                if start_x < max_x && start_y < max_y {
                    self.screen.expand_damage(Rect {
                        x: start_x,
                        y: start_y,
                        width: max_x - start_x,
                        height: max_y - start_y,
                    });
                }
            }
        }

        let mut clips: Vec<Clip> = Vec::new();
        for op in &self.ops {
            match op {
                Op::Clear(_) => {}
                Op::Clip(clip) => clips.push(intersect_clip(clips.last().copied(), *clip)),
                Op::Unclip => {
                    clips.pop();
                }
                Op::Write { x, y, runs } => {
                    let clip = clips.last().copied();
                    write_runs(&mut self.screen, *x, *y, runs, clip);
                }
            }
        }

        self.screen
    }
}

/// Flatten runs into grapheme clusters with their style and link.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
struct Cluster {
    text: String,
    width: i32,
    style_id: u32,
    hyperlink: Option<String>,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn flatten_runs(runs: &[StyledRun]) -> Vec<Cluster> {
    let mut clusters = Vec::new();
    for run in runs {
        // `grapheme_boundaries` reports CHAR indices; the slice needs bytes.
        let boundaries = super::cursor::grapheme_boundaries(&run.text);
        let mut byte_offsets: Vec<usize> =
            run.text.char_indices().map(|(index, _)| index).collect();
        byte_offsets.push(run.text.len());
        for pair in boundaries.windows(2) {
            let text = &run.text[byte_offsets[pair[0]]..byte_offsets[pair[1]]];
            if text.is_empty() {
                continue;
            }
            clusters.push(Cluster {
                text: text.to_owned(),
                width: cluster_width(text),
                style_id: run.style_id,
                hyperlink: run.hyperlink.clone(),
            });
        }
    }
    clusters
}

/// A grapheme's terminal width with Ink's control-character rule: C0 controls
/// and DEL occupy no cell (a tab is width 0 to `Bun.stringWidth`, not a stop).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn cluster_width(text: &str) -> i32 {
    let Some(first) = text.chars().next() else {
        return 0;
    };
    let code = first as u32;
    if code <= 0x1f || code == 0x7f {
        return 0;
    }
    display_width(text) as i32
}

/// `stringWidth` for the classes the renderer measures, sharing the cluster
/// rule above so layout and cell writing cannot disagree.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) fn measure_width(text: &str) -> usize {
    let boundaries = super::cursor::grapheme_boundaries(text);
    let mut byte_offsets: Vec<usize> = text.char_indices().map(|(index, _)| index).collect();
    byte_offsets.push(text.len());
    boundaries
        .windows(2)
        .map(|pair| {
            cluster_width(&text[byte_offsets[pair[0]]..byte_offsets[pair[1]]]).max(0) as usize
        })
        .sum()
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn write_runs(screen: &mut Screen, mut x: i32, y: i32, runs: &[StyledRun], clip: Option<Clip>) {
    let mut clusters = flatten_runs(runs);
    let mut lines: Vec<Vec<Cluster>> = vec![Vec::new()];
    for cluster in clusters.drain(..) {
        if cluster.text == "\n" {
            lines.push(Vec::new());
        } else {
            lines
                .last_mut()
                .expect("one line always exists")
                .push(cluster);
        }
    }
    let mut y = y;
    if let Some(clip) = clip {
        let clip_horizontally = clip.x1.is_some() && clip.x2.is_some();
        let clip_vertically = clip.y1.is_some() && clip.y2.is_some();
        let total_width: i32 = lines
            .iter()
            .map(|line| line.iter().map(|cluster| cluster.width).sum::<i32>())
            .max()
            .unwrap_or(0);
        if clip_horizontally {
            if x + total_width <= clip.x1.unwrap() || x >= clip.x2.unwrap() {
                return;
            }
        }
        if clip_vertically {
            let height = lines.len() as i32;
            if y + height <= clip.y1.unwrap() || y >= clip.y2.unwrap() {
                return;
            }
        }
        if clip_horizontally {
            let x1 = clip.x1.unwrap();
            let x2 = clip.x2.unwrap();
            lines = lines
                .into_iter()
                .map(|line| slice_clusters(line, x, x1, x2))
                .collect();
            if x < x1 {
                x = x1;
            }
        }
        if clip_vertically {
            let y1 = clip.y1.unwrap();
            let y2 = clip.y2.unwrap();
            let from = if y < y1 { y1 - y } else { 0 } as usize;
            let height = lines.len() as i32;
            let to = if y + height > y2 { y2 - y } else { height } as usize;
            lines = lines
                .into_iter()
                .skip(from)
                .take(to.saturating_sub(from))
                .collect();
            if y < y1 {
                y = y1;
            }
        }
    }
    for (offset, line) in lines.iter().enumerate() {
        let line_y = y + offset as i32;
        if line_y >= screen.height {
            break;
        }
        let mut offset_x = x;
        for cluster in line {
            write_cluster(screen, &mut offset_x, line_y, cluster);
        }
    }
}

/// `sliceAnsi(line, from, to)` in display columns. Wide glyphs that cross the
/// right edge are retried one column earlier, matching Output.get().
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn slice_clusters(line: Vec<Cluster>, x: i32, clip_x1: i32, clip_x2: i32) -> Vec<Cluster> {
    let from = if x < clip_x1 { clip_x1 - x } else { 0 };
    let width: i32 = line.iter().map(|cluster| cluster.width).sum();
    let to = if x + width > clip_x2 {
        clip_x2 - x
    } else {
        width
    };
    if from >= to {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut column = 0;
    for cluster in line {
        let start = column;
        let end = column + cluster.width;
        if end <= from {
            column = end;
            continue;
        }
        if start >= to {
            break;
        }
        out.push(cluster);
        column = end;
    }
    let out_width: i32 = out.iter().map(|cluster| cluster.width).sum();
    if out_width > to - from && !out.is_empty() {
        out.pop();
    }
    out
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn write_cluster(screen: &mut Screen, offset_x: &mut i32, y: i32, cluster: &Cluster) {
    if cluster.text == "\t" {
        let stop = 8;
        let spaces = stop - (*offset_x % stop).max(0);
        for _ in 0..spaces {
            if *offset_x >= screen.width {
                break;
            }
            screen.set_cell_at(*offset_x, y, Cell::blank());
            *offset_x += 1;
        }
        return;
    }
    if cluster.width == 0 {
        return;
    }
    if cluster.width >= 2 && *offset_x + 2 > screen.width {
        screen.set_cell_at(*offset_x, y, Cell::spacer(CellWidth::SpacerHead));
        *offset_x += 1;
        return;
    }
    screen.set_cell_at(
        *offset_x,
        y,
        Cell {
            ch: cluster.text.clone(),
            style_id: cluster.style_id,
            width: if cluster.width >= 2 {
                CellWidth::Wide
            } else {
                CellWidth::Narrow
            },
            hyperlink: cluster.hyperlink.clone(),
        },
    );
    *offset_x += cluster.width;
}

// ---------------------------------------------------------------------------
// Diff
// ---------------------------------------------------------------------------

fn diff_each(
    prev: &Screen,
    next: &Screen,
    mut cb: impl FnMut(i32, i32, Option<&Cell>, Option<&Cell>) -> bool,
) -> bool {
    let region = if prev.width == 0 && prev.height == 0 {
        Rect {
            x: 0,
            y: 0,
            width: next.width,
            height: next.height,
        }
    } else {
        match (next.damage, prev.damage) {
            (Some(next_damage), Some(prev_damage)) => next_damage.union(prev_damage),
            (Some(next_damage), None) => next_damage,
            (None, Some(prev_damage)) => prev_damage,
            (None, None) => Rect {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            },
        }
    };
    let mut region = region;
    if prev.height > next.height {
        region = region.union(Rect {
            x: 0,
            y: next.height,
            width: prev.width,
            height: prev.height - next.height,
        });
    }
    if prev.width > next.width {
        region = region.union(Rect {
            x: next.width,
            y: 0,
            width: prev.width - next.width,
            height: prev.height,
        });
    }
    let max_height = prev.height.max(next.height);
    let max_width = prev.width.max(next.width);
    let end_y = (region.y + region.height).min(max_height);
    let end_x = (region.x + region.width).min(max_width);

    if prev.width == next.width && prev.height == next.height {
        let stride = prev.width as usize;
        for y in region.y..end_y {
            let base = y as usize * stride;
            let range = base + region.x as usize..base + end_x as usize;
            for (offset, (a, b)) in prev.cells[range.clone()]
                .iter()
                .zip(&next.cells[range])
                .enumerate()
            {
                if a != b && cb(region.x + offset as i32, y, Some(a), Some(b)) {
                    return true;
                }
            }
        }
        return false;
    }

    if prev.width == next.width {
        for y in region.y..end_y {
            let prev_in = y < prev.height;
            let next_in = y < next.height;
            for x in region.x..end_x.min(prev.width) {
                let removed = if prev_in { prev.cell_at(x, y) } else { None };
                let added = if next_in { next.cell_at(x, y) } else { None };
                match (prev_in, next_in) {
                    (true, true) => {
                        if removed != added && cb(x, y, removed, added) {
                            return true;
                        }
                    }
                    (true, false) => {
                        if cb(x, y, removed, None) {
                            return true;
                        }
                    }
                    (false, true) => {
                        if next.is_empty_cell(x, y) {
                            continue;
                        }
                        if cb(x, y, None, added) {
                            return true;
                        }
                    }
                    (false, false) => {}
                }
            }
        }
        return false;
    }

    for y in region.y..end_y {
        let prev_in = y < prev.height;
        let next_in = y < next.height;
        let prev_end_x = if prev_in {
            end_x.min(prev.width)
        } else {
            region.x
        };
        let next_end_x = if next_in {
            end_x.min(next.width)
        } else {
            region.x
        };
        let both_end_x = prev_end_x.min(next_end_x);
        for x in region.x..both_end_x {
            let removed = prev.cell_at(x, y);
            let added = next.cell_at(x, y);
            if removed != added && cb(x, y, removed, added) {
                return true;
            }
        }
        for x in both_end_x..prev_end_x {
            if cb(x, y, prev.cell_at(x, y), None) {
                return true;
            }
        }
        for x in both_end_x..next_end_x {
            if next.is_empty_cell(x, y) {
                continue;
            }
            if cb(x, y, None, next.cell_at(x, y)) {
                return true;
            }
        }
    }
    false
}

// ---------------------------------------------------------------------------
// LogUpdate
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub(crate) enum Patch {
    Stdout(String),
    Clear(i32),
    ClearTerminal,
    CursorHide,
    CursorShow,
    CursorMove(i32, i32),
    CursorTo(i32),
    CarriageReturn,
    Hyperlink(String),
    StyleStr(String),
}

#[derive(Clone, Debug)]
pub(crate) struct Frame {
    pub screen: Screen,
    pub viewport_width: i32,
    pub viewport_height: i32,
    pub cursor_x: i32,
    pub cursor_y: i32,
    pub cursor_visible: bool,
}

pub(super) fn reflow_line(cells: impl Iterator<Item = usize>, width: usize) -> (usize, usize) {
    let width = width.max(1);
    let (mut wraps, mut column) = (0, 0);
    for cells in cells {
        let cells = cells.min(width);
        if column + cells > width {
            wraps += 1;
            column = 0;
        }
        column += cells;
    }
    (wraps, column)
}

impl Frame {
    pub(super) fn caret_row_after_resize(&self, width: i32) -> i32 {
        let width = width.max(1);
        if width == self.viewport_width {
            return self.cursor_y;
        }
        // Terminals reflow soft-wrapped rows in both directions. When the
        // window widens, adjacent rows whose previous row reached the right
        // margin collapse back into one physical row. Counting only newly
        // added wraps (the old shrink-only calculation) left the erase cursor
        // too low after a widen, so the next paint could overwrite scrollback.
        // Group those continuation rows first, then count their rows at the
        // new width; explicit short lines remain separate hard rows.
        let mut cursor_row = 0i32;
        let mut logical_line = Vec::new();
        for y in 0..=self.cursor_y {
            let end = if y == self.cursor_y {
                self.cursor_x.min(self.screen.width)
            } else if y >= self.screen.height {
                0
            } else {
                (0..self.screen.width)
                    .rev()
                    .find(|&x| !self.screen.is_empty_cell(x, y))
                    .map_or(0, |x| x + 1)
            };
            logical_line.extend((0..end).filter_map(|x| {
                match self.screen.cell_at(x, y).map(|cell| cell.width) {
                    Some(CellWidth::Wide) => Some(2),
                    Some(CellWidth::SpacerTail | CellWidth::SpacerHead) => None,
                    _ => Some(1),
                }
            }));
            let cursor_line = y == self.cursor_y;
            // A previous row that filled the old right margin is a soft wrap;
            // the following physical row continues the same logical line.
            // The current cursor row is always the end of the portion we need
            // to map, including the terminal's pending-wrap cell when exact.
            let soft_wrap = !cursor_line && end >= self.screen.width;
            if !soft_wrap {
                let (wraps, column) = reflow_line(logical_line.drain(..), width as usize);
                if cursor_line {
                    return cursor_row + wraps as i32 + i32::from(column == width as usize);
                }
                cursor_row += wraps as i32 + 1;
            }
        }
        cursor_row
    }

    pub(crate) fn empty(viewport_width: i32, viewport_height: i32) -> Self {
        Self {
            screen: Screen::new(0, 0),
            viewport_width,
            viewport_height,
            cursor_x: 0,
            cursor_y: 0,
            cursor_visible: true,
        }
    }
}

struct VirtualScreen {
    cursor_x: i32,
    cursor_y: i32,
    viewport_width: i32,
    diff: Vec<Patch>,
}

impl VirtualScreen {
    fn txn(&mut self, patches: Vec<Patch>, dx: i32, dy: i32) {
        self.diff.extend(patches);
        self.cursor_x += dx;
        self.cursor_y += dy;
    }
}

/// `LogUpdate.render` for the main screen (the only mode this TUI uses).
pub(crate) fn render(
    prev: &Frame,
    next: &Frame,
    styles: &mut StylePool,
    alt_screen: bool,
    decstbm_safe: bool,
) -> Vec<Patch> {
    let mut diff = render_frame_diff(prev, next, styles, alt_screen, decstbm_safe);
    if prev.cursor_visible != next.cursor_visible {
        if next.cursor_visible {
            // Finish repainting before showing the caret, including after a reset.
            diff.push(Patch::CursorShow);
        } else {
            diff.insert(0, Patch::CursorHide);
        }
    }
    diff
}

fn render_frame_diff(
    prev: &Frame,
    next: &Frame,
    styles: &mut StylePool,
    alt_screen: bool,
    decstbm_safe: bool,
) -> Vec<Patch> {
    if next.viewport_height < prev.viewport_height
        || (prev.viewport_width != 0 && next.viewport_width != prev.viewport_width)
    {
        return full_reset(next, styles);
    }

    let cursor_at_bottom = prev.cursor_y >= prev.screen.height;
    let is_growing = next.screen.height > prev.screen.height;
    let prev_had_scrollback = cursor_at_bottom && prev.screen.height >= prev.viewport_height;
    let is_shrinking = next.screen.height < prev.screen.height;
    let next_fits_viewport = next.screen.height <= prev.viewport_height;

    if prev_had_scrollback && next_fits_viewport && is_shrinking {
        return full_reset(next, styles);
    }

    let mut scroll_patch: Vec<Patch> = Vec::new();
    if alt_screen && decstbm_safe {
        // The Rust viewport never emits scroll hints; kept for parity of shape.
        let _ = &mut scroll_patch;
    }

    if prev.screen.height >= prev.viewport_height
        && prev.screen.height > 0
        && cursor_at_bottom
        && !is_growing
    {
        let viewport_y = prev.screen.height - prev.viewport_height;
        let scrollback_rows = viewport_y + 1;
        let mut scrollback_change_y = -1;
        diff_each(&prev.screen, &next.screen, |_x, y, _removed, _added| {
            if y < scrollback_rows {
                scrollback_change_y = y;
                return true;
            }
            false
        });
        if scrollback_change_y >= 0 {
            return full_reset(next, styles);
        }
    }

    let mut screen = VirtualScreen {
        cursor_x: prev.cursor_x,
        cursor_y: prev.cursor_y,
        viewport_width: next.viewport_width,
        diff: Vec::new(),
    };

    let height_delta = next.screen.height.max(1) - prev.screen.height.max(1);
    let shrinking = height_delta < 0;
    let growing = height_delta > 0;

    if shrinking {
        let lines_to_clear = prev.screen.height - next.screen.height;
        if lines_to_clear > prev.viewport_height {
            return full_reset(next, styles);
        }
        let prev_x = screen.cursor_x;
        screen.txn(
            vec![Patch::Clear(lines_to_clear), Patch::CursorMove(0, -1)],
            -prev_x,
            -lines_to_clear,
        );
    }

    let cursor_restore_scroll = i32::from(prev_had_scrollback);
    let viewport_y = if growing {
        (prev.screen.height - prev.viewport_height + cursor_restore_scroll).max(0)
    } else {
        prev.screen.height.max(next.screen.height) - next.viewport_height + cursor_restore_scroll
    };

    let mut current_style_id = styles.none();
    let mut current_hyperlink: Option<String> = None;
    let mut needs_full_reset = false;

    diff_each(&prev.screen, &next.screen, |x, y, removed, added| {
        if growing && y >= prev.screen.height {
            return false;
        }
        if let Some(added) = added {
            if matches!(added.width, CellWidth::SpacerTail | CellWidth::SpacerHead) {
                return false;
            }
        }
        if let Some(removed) = removed {
            if matches!(removed.width, CellWidth::SpacerTail | CellWidth::SpacerHead)
                && added.is_none()
            {
                return false;
            }
        }
        if let Some(_added) = added {
            if next.screen.is_empty_cell(x, y) && removed.is_none() {
                return false;
            }
        }
        if y < viewport_y {
            needs_full_reset = true;
            return true;
        }
        move_cursor_to(&mut screen, x, y);
        if let Some(added) = added {
            current_hyperlink = transition_hyperlink(
                &mut screen.diff,
                &current_hyperlink,
                added.hyperlink.clone(),
            );
            let style_str = styles.transition(current_style_id, added.style_id);
            if write_cell_with_style_str(&mut screen, added, &style_str) {
                current_style_id = added.style_id;
            }
        } else if let Some(removed) = removed {
            let _ = removed;
            let style_id_to_reset = current_style_id;
            let hyperlink_to_reset = current_hyperlink.take();
            current_style_id = styles.none();
            let prev_x = screen.cursor_x;
            let mut patches = Vec::new();
            let style_str = styles.transition(style_id_to_reset, styles.none());
            if !style_str.is_empty() {
                patches.push(Patch::StyleStr(style_str));
            }
            if hyperlink_to_reset.is_some() {
                patches.push(Patch::Hyperlink(String::new()));
            }
            patches.push(Patch::Stdout(" ".to_owned()));
            let _ = prev_x;
            screen.txn(patches, 1, 0);
        }
        false
    });

    if needs_full_reset {
        return full_reset(next, styles);
    }

    current_style_id = transition_style(&mut screen.diff, styles, current_style_id, styles.none());
    current_hyperlink = transition_hyperlink(&mut screen.diff, &current_hyperlink, None);
    let _ = &current_style_id;
    let _ = &current_hyperlink;

    if growing {
        render_frame_slice(
            &mut screen,
            next,
            prev.screen.height,
            next.screen.height,
            styles,
        );
    }

    if !alt_screen {
        if next.cursor_y >= next.screen.height {
            let prev_x = screen.cursor_x;
            let prev_y = screen.cursor_y;
            let rows_to_create = next.cursor_y - prev_y;
            let mut patches = Vec::new();
            let (dx, dy);
            if rows_to_create > 0 {
                patches.push(Patch::CarriageReturn);
                for _ in 0..rows_to_create {
                    patches.push(Patch::Stdout("\n".to_owned()));
                }
                dx = -prev_x;
                dy = rows_to_create;
            } else {
                let dy_move = next.cursor_y - prev_y;
                if dy_move != 0 || prev_x != next.cursor_x {
                    patches.push(Patch::CarriageReturn);
                    patches.push(Patch::CursorMove(next.cursor_x, dy_move));
                }
                dx = next.cursor_x - prev_x;
                dy = dy_move;
            }
            screen.txn(patches, dx, dy);
        } else {
            move_cursor_to(&mut screen, next.cursor_x, next.cursor_y);
        }
    }

    let mut out = scroll_patch;
    out.extend(screen.diff);
    out
}

fn full_reset(frame: &Frame, styles: &mut StylePool) -> Vec<Patch> {
    let mut screen = VirtualScreen {
        cursor_x: 0,
        cursor_y: 0,
        viewport_width: frame.viewport_width,
        diff: Vec::new(),
    };
    render_frame_slice(&mut screen, frame, 0, frame.screen.height, styles);
    let mut out = vec![Patch::ClearTerminal];
    out.extend(screen.diff);
    out
}

fn render_frame_slice(
    screen: &mut VirtualScreen,
    frame: &Frame,
    start_y: i32,
    end_y: i32,
    styles: &mut StylePool,
) {
    let mut current_style_id = styles.none();
    let mut current_hyperlink: Option<String> = None;
    #[allow(unused_assignments)]
    let mut last_rendered_style_id: i64 = -1;

    for y in start_y..end_y {
        if screen.cursor_y < y {
            let rows_to_advance = y - screen.cursor_y;
            let prev_x = screen.cursor_x;
            let mut patches = vec![Patch::CarriageReturn];
            for _ in 0..rows_to_advance {
                patches.push(Patch::Stdout("\n".to_owned()));
            }
            screen.txn(patches, -prev_x, rows_to_advance);
        }
        last_rendered_style_id = -1;
        for x in 0..frame.screen.width {
            let Some(cell) = visible_cell_at(&frame.screen, x, y, last_rendered_style_id) else {
                continue;
            };
            move_cursor_to(screen, x, y);
            current_hyperlink =
                transition_hyperlink(&mut screen.diff, &current_hyperlink, cell.hyperlink.clone());
            let style_str = styles.transition(current_style_id, cell.style_id);
            if write_cell_with_style_str(screen, cell, &style_str) {
                current_style_id = cell.style_id;
                last_rendered_style_id = i64::from(cell.style_id);
            }
        }
        current_style_id =
            transition_style(&mut screen.diff, styles, current_style_id, styles.none());
        current_hyperlink = transition_hyperlink(&mut screen.diff, &current_hyperlink, None);
        if frame.viewport_height == 1 && y + 1 == frame.screen.height {
            continue;
        }
        let prev_x = screen.cursor_x;
        screen.txn(
            vec![Patch::CarriageReturn, Patch::Stdout("\n".to_owned())],
            -prev_x,
            1,
        );
    }

    transition_style(&mut screen.diff, styles, current_style_id, styles.none());
    transition_hyperlink(&mut screen.diff, &current_hyperlink, None);
}

fn visible_cell_at(screen: &Screen, x: i32, y: i32, last_rendered_style_id: i64) -> Option<&Cell> {
    let cell = screen.cell_at(x, y)?;
    if cell.ch.is_empty() {
        return None;
    }
    if cell.ch == " " && cell.hyperlink.is_none() && (cell.style_id & 1) == 0 {
        if cell.style_id == 0 || i64::from(cell.style_id) == last_rendered_style_id {
            return None;
        }
    }
    Some(cell)
}

fn transition_hyperlink(
    diff: &mut Vec<Patch>,
    current: &Option<String>,
    target: Option<String>,
) -> Option<String> {
    if current != &target {
        diff.push(Patch::Hyperlink(target.clone().unwrap_or_default()));
    }
    target
}

fn transition_style(
    diff: &mut Vec<Patch>,
    styles: &mut StylePool,
    current: u32,
    target: u32,
) -> u32 {
    let text = styles.transition(current, target);
    if !text.is_empty() {
        diff.push(Patch::StyleStr(text));
    }
    target
}

fn move_cursor_to(screen: &mut VirtualScreen, target_x: i32, target_y: i32) {
    let dx = target_x - screen.cursor_x;
    let dy = target_y - screen.cursor_y;
    let in_pending_wrap = screen.cursor_x >= screen.viewport_width;
    if in_pending_wrap || dy != 0 {
        let prev = (screen.cursor_x, screen.cursor_y);
        screen.txn(
            vec![Patch::CarriageReturn, Patch::CursorMove(target_x, dy)],
            dx,
            dy,
        );
        let _ = prev;
    } else {
        screen.txn(vec![Patch::CursorMove(dx, dy)], dx, dy);
    }
}

fn needs_width_compensation(text: &str) -> bool {
    let Some(cp) = text.chars().next() else {
        return false;
    };
    let cp = cp as u32;
    if (0x1fa70..=0x1faff).contains(&cp) || (0x1fb00..=0x1fbff).contains(&cp) {
        return true;
    }
    text.chars().any(|ch| ch as u32 == 0xfe0f)
}

fn write_cell_with_style_str(screen: &mut VirtualScreen, cell: &Cell, style_str: &str) -> bool {
    let cell_width = if cell.width == CellWidth::Wide { 2 } else { 1 };
    let px = screen.cursor_x;
    let vw = screen.viewport_width;
    if cell_width == 2 && px < vw && px + cell_width > vw {
        return false;
    }
    if !style_str.is_empty() {
        screen.diff.push(Patch::StyleStr(style_str.to_owned()));
    }
    let compensation =
        cell_width == 2 && px + cell_width < vw && needs_width_compensation(&cell.ch);
    if compensation {
        screen.diff.push(Patch::CursorTo(px + 2));
        screen.diff.push(Patch::Stdout(" ".to_owned()));
        screen.diff.push(Patch::CursorTo(px + 1));
    }
    screen.diff.push(Patch::Stdout(cell.ch.clone()));
    if compensation {
        screen.diff.push(Patch::CursorTo(px + cell_width + 1));
    }
    if px >= vw {
        screen.cursor_x = cell_width;
        screen.cursor_y += 1;
    } else {
        screen.cursor_x = px + cell_width;
    }
    true
}

// ---------------------------------------------------------------------------
// Patch optimisation and serialisation
// ---------------------------------------------------------------------------

pub(crate) fn optimize(diff: Vec<Patch>) -> Vec<Patch> {
    if diff.len() <= 1 {
        return diff;
    }
    let mut result: Vec<Patch> = Vec::new();
    for patch in diff {
        match &patch {
            Patch::Stdout(content) if content.is_empty() => continue,
            Patch::CursorMove(0, 0) => continue,
            Patch::Clear(0) => continue,
            _ => {}
        }
        if let Some(last) = result.last().cloned() {
            match (&last, &patch) {
                (Patch::CursorMove(x1, y1), Patch::CursorMove(x2, y2)) => {
                    let merged = Patch::CursorMove(x1 + x2, y1 + y2);
                    result.pop();
                    result.push(merged);
                    continue;
                }
                (Patch::CursorTo(_), Patch::CursorTo(_)) => {
                    result.pop();
                    result.push(patch);
                    continue;
                }
                (Patch::StyleStr(a), Patch::StyleStr(b)) => {
                    let merged = Patch::StyleStr(format!("{a}{b}"));
                    result.pop();
                    result.push(merged);
                    continue;
                }
                (Patch::Hyperlink(a), Patch::Hyperlink(b)) if a == b => continue,
                (Patch::CursorHide, Patch::CursorShow) | (Patch::CursorShow, Patch::CursorHide) => {
                    result.pop();
                    continue;
                }
                _ => {}
            }
        }
        result.push(patch);
    }
    result
}

pub(crate) fn erase_lines(count: i32) -> String {
    if count <= 0 {
        return String::new();
    }
    let mut out = String::new();
    for index in 0..count {
        out.push_str("\u{1b}[2K");
        if index < count - 1 {
            out.push_str("\u{1b}[1A");
        }
    }
    out.push_str("\u{1b}[G");
    out
}

fn cursor_move(x: i32, y: i32) -> String {
    let mut out = String::new();
    if x < 0 {
        out.push_str(&format!("\u{1b}[{}D", -x));
    } else if x > 0 {
        out.push_str(&format!("\u{1b}[{x}C"));
    }
    if y < 0 {
        out.push_str(&format!("\u{1b}[{}A", -y));
    } else if y > 0 {
        out.push_str(&format!("\u{1b}[{y}B"));
    }
    out
}

fn cursor_to(col: i32) -> String {
    format!("\u{1b}[{col}G")
}

fn osc8_id(url: &str) -> String {
    let mut hash: i32 = 0;
    for unit in url.encode_utf16() {
        hash = hash
            .wrapping_shl(5)
            .wrapping_sub(hash)
            .wrapping_add(i32::from(unit));
    }
    to_base36(hash as u32)
}

fn to_base36(mut value: u32) -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if value == 0 {
        return "0".to_owned();
    }
    let mut digits = Vec::new();
    while value > 0 {
        digits.push(DIGITS[(value % 36) as usize]);
        value /= 36;
    }
    digits.reverse();
    String::from_utf8(digits).expect("base36 is ascii")
}

pub(crate) fn hyperlink(uri: &str) -> String {
    if uri.is_empty() {
        return "\u{1b}]8;;\u{7}".to_owned();
    }
    format!("\u{1b}]8;id={};{uri}\u{7}", osc8_id(uri))
}

pub(crate) fn clear_terminal_sequence() -> String {
    let env = |key: &str| std::env::var(key).ok();
    let modern = env("WT_SESSION").is_some()
        || env("TERM_PROGRAM").as_deref() == Some("vscode")
            && env("TERM_PROGRAM_VERSION").is_some()
        || env("MSYSTEM").is_some()
        || env("TERM_PROGRAM").as_deref() == Some("mintty");
    if modern {
        "\u{1b}[2J\u{1b}[3J\u{1b}[H".to_owned()
    } else {
        "\u{1b}[2J\u{1b}[0f".to_owned()
    }
}

pub(crate) fn write_diff(diff: &[Patch], skip_sync_markers: bool) -> String {
    if diff.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    if !skip_sync_markers {
        out.push_str("\u{1b}[?2026h");
    }
    for patch in diff {
        match patch {
            Patch::Stdout(content) => out.push_str(content),
            Patch::Clear(count) => out.push_str(&erase_lines(*count)),
            Patch::ClearTerminal => out.push_str(&clear_terminal_sequence()),
            Patch::CursorHide => out.push_str("\u{1b}[?25l"),
            Patch::CursorShow => out.push_str("\u{1b}[?25h"),
            Patch::CursorMove(x, y) => out.push_str(&cursor_move(*x, *y)),
            Patch::CursorTo(col) => out.push_str(&cursor_to(*col)),
            Patch::CarriageReturn => out.push('\r'),
            Patch::Hyperlink(uri) => out.push_str(&hyperlink(uri)),
            Patch::StyleStr(text) => out.push_str(text),
        }
    }
    if !skip_sync_markers {
        out.push_str("\u{1b}[?2026l");
    }
    out
}
