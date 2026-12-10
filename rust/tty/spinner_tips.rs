//! The spinner tip: the production caller of [`crate::tips`].
//!
//! `rust/tips.rs` ported the whole tip corpus, the relevance predicates and the
//! rotation rule, but nothing in the built binary ever called into it. This
//! module is that missing caller: it reads the two persisted facts legacy reads,
//! asks `tips::` which tip to show, renders it the way `Spinner.tsx` renders it,
//! and records the showing so the next turn yields a different tip.
//!
//! ## What legacy does, and where
//!
//! * `src/components/Spinner.tsx:296` prints the row:
//!   `` `Tip: ${effectiveTip}` `` — the prefix is `Tip: `, in a `<Text dimColor>`,
//!   on its own line below the spinner animation row (`:281`, `:290-298`).
//! * `src/screens/REPL.tsx:1563-1595` picks the tip **once per turn** and records
//!   it immediately, guarded by `tipPickedThisTurnRef` (`:1562`) precisely because
//!   "resetLoadingState runs twice per turn ... [and] both calls pick a tip → two
//!   recordShownTip → two saveGlobalConfig writes back-to-back" (`:1559-1561`).
//!   The pick happens at the *start* of the turn, not when the row paints.
//! * `src/services/tips/tipHistory.ts:3-17` stores the rotation state in the
//!   global config as `tipsHistory[tipId] = numStartups`, and reads
//!   `numStartups` as the clock. `getSessionsSinceLastShown` is
//!   `numStartups - lastShown`.
//!
//! ## Why this module writes `numStartups`
//!
//! `numStartups` is legacy's rotation clock, bumped once per process at
//! `src/main.tsx:3053-3056`. The Rust port never wrote it, so every read of
//! [`tips::sessions_since_last_shown`] would see the same `num_startups` forever:
//! history would keep advancing, but `num_startups - lastShown` would stay `0`
//! and every cooldown-gated tip would go eligible again on the next turn — the
//! rotation would never actually turn. `advance_startup_counter` supplies the
//! bump this port is missing, and it belongs here rather than in a startup path
//! because the tip clock is the only thing in this build that reads the counter.
//!
//! ## The config-key question
//!
//! `tips::` takes its two persisted facts as arguments, so no new accessor is
//! needed: `crate::config::load_global_config` / `save_global_config` already
//! exist and already take the config directory piecewise. The asymmetry that
//! `GLOBAL_CONFIG_KEYS` invites one to misread is real in legacy and is not a
//! write filter: `src/utils/config.ts:661-703` lists `tipsHistory` (`:679`) but
//! not `numStartups`, and `isGlobalConfigKey` (`:707`) has **zero** call sites in
//! the legacy tree outside its own definition — so neither key is gated.
//! `rust/config.rs:7148` asserting `!is_global_config_key("numStartups")` is
//! therefore correct parity, and nothing here touches that list.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use ratatui::text::{Line, Span};

use crate::tips::{self, ContentEnv, RelevanceFacts, SpinnerTipsOverride};

/// Legacy's `spinnerTip === undefined` — no row at all.
pub type MaybeTip = Option<String>;

/// The two persisted facts `tipHistory.ts` reads, plus the file locations needed
/// to write them back. Built from a directory rather than from process state so
/// a test can point it at a temp dir; that is the whole seam.
#[derive(Debug, Clone)]
pub struct TipStore {
    /// The config directory holding `config.json` — legacy's
    /// `getGlobalClaudeFile()`'s parent, this port's `SettingsPaths::codeness_home`.
    pub dir: PathBuf,
    /// `getGlobalConfig().numStartups` (`tipHistory.ts:4`).
    pub num_startups: u64,
    /// `getGlobalConfig().tipsHistory` (`tipHistory.ts:6`, `:14`).
    pub history: BTreeMap<String, u64>,
    /// Whether [`Self::record`] writes through. `true` for a store that came from
    /// [`Self::read`]; the in-memory constructor turns it off so a unit test of
    /// the rotation rule cannot create a `config.json` in the process cwd.
    write_through: bool,
}

impl TipStore {
    /// An in-memory store: the rotation state is what the caller says it is and
    /// nothing is ever written. This is the constructor tests use.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn in_memory(num_startups: u64, history: BTreeMap<String, u64>) -> Self {
        Self {
            dir: PathBuf::new(),
            num_startups,
            history,
            write_through: false,
        }
    }

    /// Read the rotation state from `dir`, exactly the way
    /// `compact::is_auto_compact_enabled_for_process` (`rust/compact.rs:1428-1441`)
    /// reads its one key: resolve the file under the directory, fall back to
    /// `default_global_config()` for anything missing or unreadable.
    ///
    /// A directory that cannot be read is not an error here — tips are an
    /// enhancement, and the busy line must render either way. That is also what
    /// makes this testable: an empty temp dir yields the fresh-profile state
    /// (`num_startups == 0`, empty history) with no config file present.
    pub fn read(dir: &Path) -> Self {
        let defaults = crate::config::default_global_config();
        let loaded = Self::load(dir, &defaults);
        let config = loaded.unwrap_or_else(|| defaults.clone());
        let read = |key: &str| config.get(key).and_then(serde_json::Value::as_u64);
        Self {
            dir: dir.to_path_buf(),
            num_startups: read("numStartups").unwrap_or(0),
            history: history_of(&config),
            write_through: true,
        }
    }

    /// The config file, mirroring `rust/compact.rs:1433` and
    /// `rust/main.rs:4007` (`codeness_home.join("config.json")`).
    fn file(dir: &Path) -> PathBuf {
        dir.join("config.json")
    }

    fn load(dir: &Path, defaults: &serde_json::Value) -> Option<serde_json::Value> {
        let backups = dir.join("backups");
        Some(crate::config::load_global_config(&Self::file(dir), defaults, &backups, 0).config)
    }

    /// The merged in-memory state after `tip_id` has been shown at
    /// `num_startups` — the read-only half of [`Self::record`], split out so a
    /// test can assert rotation advances without touching a filesystem.
    ///
    /// `tips::record_tip_shown` already refuses to change history when the value
    /// is unchanged (`rust/tips.rs:698`, legacy's `tipHistory.ts:7`), so the
    /// returned flag doubles as legacy's "skip the save" guard.
    pub fn history_after_showing(&self, tip_id: &str) -> (BTreeMap<String, u64>, bool) {
        let mut history = self.history.clone();
        let changed = tips::record_tip_shown(&mut history, self.num_startups, tip_id);
        (history, changed)
    }

    /// `src/services/tips/tipHistory.ts:3-10` — `recordTipShown`.
    ///
    /// Writes `numStartups` (a counter, not a timestamp) under the tip's id, and
    /// skips the write entirely when that value is already recorded, which is
    /// legacy's `if (history[tipId] === numStartups) return c` (`:7`) — the same
    /// identity check `saveGlobalConfig` relies on to avoid a no-op save.
    ///
    /// Read-modify-write, so unrelated config keys survive. A failed write is
    /// swallowed on purpose: the in-memory history has already advanced, so this
    /// turn's rotation is correct, and a tip that cannot persist must not take
    /// the TUI down with it.
    pub fn record(&mut self, tip_id: &str) -> bool {
        let (history, changed) = self.history_after_showing(tip_id);
        if !changed {
            return false;
        }
        self.history = history;
        if self.write_through {
            self.persist();
        }
        true
    }

    fn persist(&self) {
        let defaults = crate::config::default_global_config();
        let Some(mut config) = Self::load(&self.dir, &defaults) else {
            return;
        };
        let Some(map) = config.as_object_mut() else {
            return;
        };
        map.insert(
            "numStartups".to_string(),
            serde_json::Value::from(self.num_startups),
        );
        map.insert(
            "tipsHistory".to_string(),
            serde_json::Value::Object(
                self.history
                    .iter()
                    .map(|(id, at)| (id.clone(), serde_json::Value::from(*at)))
                    .collect(),
            ),
        );
        let _ = crate::config::save_global_config(&Self::file(&self.dir), &config, &defaults);
    }
}

/// `src/main.tsx:3053-3056` — `numStartups: (current.numStartups ?? 0) + 1`.
///
/// Once per process. Returns the new value, or `None` when the config cannot be
/// written at all; callers then keep the counter they read, which degrades to
/// the pre-existing (inert) behaviour rather than to a wrong one.
///
/// Unlike [`TipStore::record`] this does *not* trust its own cache for the base
/// value: the file is re-read and the increment applied to what is on disk, so a
/// concurrent writer that bumped first is not clobbered. Legacy has the same
/// shape — `saveGlobalConfig` takes an updater over the locked current value
/// (`src/utils/config.ts:834-860`).
pub fn advance_startup_counter(dir: &Path, now_ms: u64) -> Option<u64> {
    let defaults = crate::config::default_global_config();
    let backups = dir.join("backups");
    let mut config =
        crate::config::load_global_config(&dir.join("config.json"), &defaults, &backups, now_ms)
            .config;
    let current = config
        .get("numStartups")
        .and_then(serde_json::Value::as_u64)?;
    let bumped = current.saturating_add(1);
    config
        .as_object_mut()?
        .insert("numStartups".to_string(), serde_json::Value::from(bumped));
    crate::config::save_global_config(&dir.join("config.json"), &config, &defaults).ok()?;
    Some(bumped)
}

/// What a tip needs besides the rotation state.
///
/// `is_ant` is the one field here that is *not* a caller argument in legacy:
/// `process.env.USER_TYPE === 'ant'` is read inside
/// `tipRegistry.ts:636` and decides whether `internalOnlyTips` is in the corpus
/// at all. The rest of [`RelevanceFacts`] is left at its default, which is what
/// a first-run external user on a terminal with no IDE attached sees; the fields
/// this build could genuinely answer (platform, terminal) are filled in by
/// [`facts_from_env`].
#[derive(Debug, Clone, Copy, Default)]
pub struct TipInputs {
    /// `settings.spinnerTipsEnabled !== false`
    /// (`tipScheduler.ts:36`, applied a second time at `Spinner.tsx:256`).
    pub spinner_tips_enabled: bool,
    pub is_ant: bool,
    /// `now_ms` for [`RelevanceFacts::now_ms`], taken by the caller so a
    /// day-threshold is deterministic.
    pub now_ms: u64,
}

/// [`RelevanceFacts`] from the process environment, for the real call site.
///
/// Deliberately not cached: this is read once per turn, and legacy's equivalents
/// are live `process.env` reads too.
pub fn facts_from_env(inputs: TipInputs, store: &TipStore) -> RelevanceFacts {
    let mut facts = RelevanceFacts::default();
    facts.is_ant = inputs.is_ant;
    facts.num_startups = store.num_startups;
    facts.now_ms = inputs.now_ms;
    facts.apple_terminal = std::env::var("TERM_PROGRAM").ok().as_deref() == Some("Apple_Terminal");
    facts.platform = match std::env::consts::OS {
        "macos" => tips::Platform::MacOS,
        "windows" => tips::Platform::Windows,
        "linux" => tips::Platform::Linux,
        _ => tips::Platform::Other,
    };
    facts
}

/// `src/screens/REPL.tsx:1571-1584` → `src/components/Spinner.tsx:296`, as one
/// pure step: pick the tip for this turn from `store`, resolve its text, and
/// record it so the next pick differs.
///
/// Order matters and is legacy's: select, then record (`recordShownTip` runs
/// *after* `setAppState`, `REPL.tsx:1580-1584`), and recording is what makes the
/// rotation advance. The returned string is the tip body only — `Tip: ` is added
/// once, by [`tip_row`].
pub fn pick_and_record(
    inputs: TipInputs,
    store: &mut TipStore,
    facts: &RelevanceFacts,
    override_: Option<&SpinnerTipsOverride<'_>>,
    env: &ContentEnv,
) -> MaybeTip {
    let Some(tip) = tips::tip_to_show_on_spinner(
        inputs.spinner_tips_enabled,
        facts,
        &store.history,
        override_,
    ) else {
        return None;
    };
    let text = tip_text(tip.id.as_ref(), override_, env);
    store.record(tip.id.as_ref());
    text
}

/// The text of a selected tip.
///
/// Built-in ids resolve through [`tips::tip_content`]. `custom-tip-{i}` is not
/// in that table by design (`rust/tips.rs:705-710`: unknown ids are `None`, and
/// legacy has no such tip either — the string lives in the user's settings,
/// `tipRegistry.ts:660-665`), so those ids are read back out of the override.
pub fn tip_text(
    id: &str,
    override_: Option<&SpinnerTipsOverride<'_>>,
    env: &ContentEnv,
) -> MaybeTip {
    if let Some(index) = id.strip_prefix("custom-tip-") {
        let index: usize = index.parse().ok()?;
        let custom = override_?;
        return custom.tips.get(index).map(|text| text.to_string());
    }
    tips::tip_content(id, env)
}

/// `src/components/Spinner.tsx:296` — `Tip: ${effectiveTip}`, and the width the
/// row must not exceed.
///
/// Legacy puts the row in a `<Box width="100%">` (`:290`), so the box owns the
/// clipping and the text is never truncated by the component. This port draws
/// one fixed-width status row inside a fixed-geometry band, so the caller's
/// `room` applies and the prefix counts against it.
pub fn tip_row(tip: &str, max_width: usize) -> String {
    let text = format!("Tip: {}", tip.replace(['\r', '\n'], " "));
    // `truncate_to_width` appends its own `…` and guarantees the result is no
    // wider than the budget it is given, so it is called once with the full
    // width rather than pre-subtracting one column (which would cost a column).
    crate::tty::truncate_to_width(&text, max_width)
}

/// Display columns of a row, the same measure `truncate_to_width` uses.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
fn columns(text: &str) -> usize {
    Span::raw(text).width()
}

/// The rendered row, dimmed like legacy's `<Text dimColor>` (`Spinner.tsx:295`).
pub fn styled_tip_row(tip: &str, max_width: usize) -> Line<'static> {
    Line::from(vec![Span::styled(
        tip_row(tip, max_width),
        ratatui::style::Style::default().fg(ratatui::style::Color::DarkGray),
    )])
}

/// The tip row as the footer painter wants it. Same thing as
/// [`styled_tip_row`], named for the call site.
pub fn tip_line(tip: &str, max_width: usize) -> Line<'static> {
    styled_tip_row(tip, max_width)
}

/// The per-turn decision, with the config side effects in the order the real
/// call site needs them: bump the clock (once per process, by the caller), read
/// the state, pick, record.
///
/// Returns the row's text (`None` for "no tip this turn") and leaves `store`
/// holding the post-record state, so the caller can keep it for the next turn
/// without re-reading the file.
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn tip_for_turn(
    inputs: TipInputs,
    store: &mut TipStore,
    override_: Option<&SpinnerTipsOverride<'_>>,
    env: &ContentEnv,
) -> MaybeTip {
    let facts = facts_from_env(inputs, store);
    pick_and_record(inputs, store, &facts, override_, env)
}

/// What the viewport needs, and the only thing the render path touches.
///
/// The store, settings and resolved content live here so the footer stays a pure
/// function of state — [`crate::tty::ui::render`] has no access to config, the
/// environment, or the clock, exactly like every other row it draws. The host
/// advances it between turns via [`SpinnerTipState::pick_for_next_turn`].
#[derive(Debug, Clone, Default)]
pub struct SpinnerTipState {
    /// The tip chosen for the current busy period, already clipped. `None` is
    /// legacy's `spinnerTip === undefined`: the row is not drawn at all.
    tip: MaybeTip,
    /// Rotation state, with the config file behind it when one could be read.
    store: Option<TipStore>,
    /// `settings.spinnerTipsEnabled` / `spinnerTipsOverride`, resolved once.
    settings: Option<(bool, Option<SpinnerTipsOverride<'static>>)>,
    /// The `content()` inputs, resolved once.
    env: ContentEnv,
    /// Legacy's `tipPickedThisTurnRef` (`REPL.tsx:1562`), which exists because
    /// `resetLoadingState` runs twice per turn and an unguarded second pick
    /// would write the config twice.
    picked_this_turn: bool,
    /// Once per process: whether the startup counter has been bumped.
    advanced_startups: bool,
    /// Rendering and rotation are disabled without loading tip history.
    suppressed: bool,
}

impl SpinnerTipState {
    /// A state with no config access at all. The footer then shows nothing, which
    /// is what a build that cannot read its config directory should do rather
    /// than guess at a rotation position.
    pub fn disabled() -> Self {
        Self::default()
    }

    /// A permanently hidden tip state with no config access or rotation store.
    pub fn suppressed() -> Self {
        Self {
            suppressed: true,
            ..Self::default()
        }
    }

    /// Resolve everything the tip system needs from `config_dir` (the
    /// `~/.codeness`-shaped directory legacy's global config lives in) and the
    /// merged settings object.
    ///
    /// Takes the directory and the settings as arguments — the same seam
    /// `PromptSuggestionController::new` uses at `rust/tty.rs:7180-7185` — so a
    /// test can point it at a temp dir and an in-memory settings document.
    pub fn load(config_dir: &Path, settings: &serde_json::Value) -> Self {
        let (enabled, override_) = spinner_settings(settings);
        Self {
            tip: None,
            store: Some(TipStore::read(config_dir)),
            settings: Some((enabled, override_)),
            env: ContentEnv::default(),
            picked_this_turn: false,
            advanced_startups: false,
            suppressed: false,
        }
    }

    /// The tip the footer should show, if any.
    pub fn tip(&self) -> Option<&str> {
        self.tip.as_deref()
    }

    /// Drop any selected tip and config-backed state so no future pick can
    /// advance or persist the rotation.
    pub fn suppress(&mut self) {
        *self = Self::suppressed();
    }

    /// Set the shown tip directly, bypassing selection. Used by the tests that
    /// assert on the rendered row and by a host that supplies its own tip.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn set_tip(&mut self, tip: MaybeTip) {
        self.tip = tip;
    }

    /// The whole per-turn sequence, called where legacy calls
    /// `pickNewSpinnerTip()` from `resetLoadingState` (`REPL.tsx:1613`) — that is,
    /// at the **end** of the turn that just finished, so the row appears during
    /// the next busy period.
    ///
    /// Idempotent within a turn: the second call in the same turn returns without
    /// selecting or saving, which is precisely the guard
    /// `REPL.tsx:1559-1561` documents. A call for a *new* turn bumps the startup
    /// clock first, because that is the only place in this build that reads it.
    pub fn pick_for_next_turn(&mut self, now_ms: u64) {
        if self.suppressed || self.picked_this_turn {
            return;
        }
        self.picked_this_turn = true;
        let Some(store) = self.store.as_mut() else {
            self.tip = None;
            return;
        };
        if !self.advanced_startups {
            // Legacy bumps once per *process* (`main.tsx:3053`); this is the
            // first turn of this process, so the counter advances before the
            // first pick. If the write fails the store keeps the value it read,
            // which is the pre-existing behaviour rather than a wrong one.
            if let Some(bumped) = advance_startup_counter(&store.dir, now_ms) {
                store.num_startups = bumped;
            }
            self.advanced_startups = true;
        }
        let (enabled, override_) = self.settings.clone().unwrap_or((false, None));
        let inputs = TipInputs {
            spinner_tips_enabled: enabled,
            is_ant: std::env::var("USER_TYPE").ok().as_deref() == Some("ant"),
            now_ms,
        };
        let facts = facts_from_env(inputs, store);
        self.tip = pick_and_record(inputs, store, &facts, override_.as_ref(), &self.env);
    }

    /// Called at submit: allow the next busy period to pick a fresh tip.
    /// `REPL.tsx:3394` — `tipPickedThisTurnRef.current = false`.
    pub fn on_submit(&mut self) {
        self.picked_this_turn = false;
    }
}
/// The two settings that gate the whole feature, from an already-merged settings
/// object.
///
/// `spinnerTipsEnabled` is legacy's `!== false` test — the feature is on unless
/// the user explicitly switched it off (`tipScheduler.ts:36`, and
/// `Spinner.tsx:256` repeats it). Returns `None` override only when the key is
/// absent or malformed, in which case the built-in corpus is used.
pub fn spinner_settings(
    settings: &serde_json::Value,
) -> (bool, Option<SpinnerTipsOverride<'static>>) {
    let enabled = settings
        .get("spinnerTipsEnabled")
        .and_then(serde_json::Value::as_bool)
        != Some(false);
    let override_ = settings.get("spinnerTipsOverride").and_then(|value| {
        let tips = value.get("tips")?.as_array()?;
        let tips = tips
            .iter()
            .filter_map(|tip| tip.as_str())
            .map(|tip| std::borrow::Cow::Owned(tip.to_string()))
            .collect::<Vec<_>>();
        if tips.is_empty() {
            return None;
        }
        Some(SpinnerTipsOverride {
            exclude_default: value
                .get("excludeDefault")
                .and_then(serde_json::Value::as_bool)
                == Some(true),
            tips,
        })
    });
    (enabled, override_)
}

/// `history_of` — `getGlobalConfig().tipsHistory` as a map, ignoring entries
/// whose value is not a non-negative integer (legacy would read them as
/// `undefined`-ish and treat the tip as never shown).
fn history_of(config: &serde_json::Value) -> BTreeMap<String, u64> {
    config
        .get("tipsHistory")
        .and_then(serde_json::Value::as_object)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|(id, at)| Some((id.clone(), at.as_u64()?)))
                .collect()
        })
        .unwrap_or_default()
}































































































































































































































































































































































































































































































































































































































































 
