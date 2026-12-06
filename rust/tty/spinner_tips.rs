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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tips::{ContentEnv, RelevanceFacts};
    use std::borrow::Cow;

    /// A store that never touches a file.
    fn store_at(num_startups: u64, history: &[(&str, u64)]) -> TipStore {
        TipStore::in_memory(
            num_startups,
            history
                .iter()
                .map(|(id, at)| (id.to_string(), *at))
                .collect(),
        )
    }

    fn inputs() -> TipInputs {
        TipInputs {
            spinner_tips_enabled: true,
            // An external, non-ant user: the smallest corpus, and the only one
            // whose eligibility set is stable across this build's feature flags.
            is_ant: false,
            now_ms: 1_700_000_000_000,
        }
    }

    fn facts(num_startups: u64) -> RelevanceFacts {
        RelevanceFacts {
            is_ant: false,
            num_startups,
            now_ms: 1_700_000_000_000,
            ..Default::default()
        }
    }

    fn env() -> ContentEnv {
        ContentEnv {
            cycle_mode_shortcut: "shift+tab".to_string(),
            image_paste_shortcut: "ctrl+v".to_string(),
            ..Default::default()
        }
    }

    /// The first tip a fresh external profile can be shown, so the tests below
    /// name a real selection rather than a made-up id.
    fn first_tip(store: &mut TipStore) -> String {
        let f = facts(store.num_startups);
        let inputs = inputs();
        tip_for_turn(inputs, store, None, &env()).expect("a fresh profile has eligible tips")
    }

    #[test]
    fn tips_disabled_shows_nothing() {
        let mut store = store_at(1, &[]);
        let off = TipInputs {
            spinner_tips_enabled: false,
            ..inputs()
        };
        assert_eq!(tip_for_turn(off, &mut store, None, &env()), None);
        // Nothing was recorded, so the history is untouched.
        assert!(store.history.is_empty());
    }

    #[test]
    fn first_eligible_tip_shows_with_legacy_prefix() {
        let mut store = store_at(1, &[]);
        let tip = first_tip(&mut store);
        assert!(!tip.is_empty());
        // Spinner.tsx:296 — `Tip: ${effectiveTip}`, one space after the colon.
        assert_eq!(tip_row(&tip, 200), format!("Tip: {tip}"));
        assert!(tip_row(&tip, 200).starts_with("Tip: "));
    }

    #[test]
    fn showing_a_tip_advances_the_rotation_to_a_different_one() {
        // The acceptance criterion for the whole lane: if the second call yields
        // the same tip, the feature is inert.
        let mut store = store_at(12, &[]);
        let f = facts(store.num_startups);
        let eligible = tips::get_relevant_tips(&f, &store.history, None);
        if eligible.len() < 2 {
            panic!("expected at least two eligible tips at numStartups=12, got {eligible:?}");
        }
        let first = tip_for_turn(inputs(), &mut store, None, &env()).expect("first");
        let second = tip_for_turn(inputs(), &mut store, None, &env()).expect("second");
        assert_ne!(first, second, "rotation did not advance: {first:?} twice");
        // And the recorded id is the tip that was shown.
        assert!(
            store.history.values().all(|at| *at == 12),
            "recording wrote the wrong clock value: {:?}",
            store.history
        );
        assert_eq!(store.history.len(), 2);
    }

    #[test]
    fn recording_at_the_same_startup_count_does_not_double_count() {
        // tipHistory.ts:7 — the save is skipped when the value is unchanged, so
        // a second pick of the same tip at the same numStartups changes nothing.
        let mut store = store_at(5, &[("git-worktrees", 5)]);
        let (after, changed) = store.history_after_showing("git-worktrees");
        assert!(!changed);
        assert_eq!(after.get("git-worktrees"), Some(&5));
        assert!(!store.record("git-worktrees"));
    }

    #[test]
    fn spinner_tips_override_wins() {
        let mut store = store_at(1, &[]);
        let custom = SpinnerTipsOverride {
            exclude_default: true,
            tips: vec![Cow::Borrowed("Only mine")],
        };
        assert_eq!(
            tip_for_turn(inputs(), &mut store, Some(&custom), &env()).as_deref(),
            Some("Only mine")
        );
        // The custom tip's id is recorded too, so a cooldown-free tip still
        // round-trips through history the way recordShownTip does.
        assert_eq!(store.history.get("custom-tip-0"), Some(&1));
    }

    #[test]
    fn a_custom_tip_without_exclude_default_loses_the_tie_to_a_builtin() {
        // The parity fact this pins: `tipRegistry.ts:685` appends the custom tips
        // *after* the filtered built-ins, and on a fresh profile every tip's
        // `sessions_since_last_shown` is `Infinity`, so the stable sort
        // (`tipScheduler.ts:28`, NaN-comparator → declaration order) keeps the
        // first built-in on top. So `spinnerTipsOverride` without
        // `excludeDefault` does NOT replace the tip -- it only adds one that is
        // reached after the built-ins have all been shown recently. Use
        // `excludeDefault: true` (asserted in [`spinner_tips_override_wins`]) to
        // actually override.
        let mut store = store_at(1, &[]);
        let custom = SpinnerTipsOverride {
            exclude_default: false,
            tips: vec![Cow::Borrowed("Mine")],
        };
        let shown = tip_for_turn(inputs(), &mut store, Some(&custom), &env()).expect("a tip");
        assert_ne!(
            shown, "Mine",
            "a custom tip unexpectedly beat the built-ins"
        );
        // It is still in the eligible set, and it is recorded under its own id
        // once the built-ins are exhausted.
        let f = facts(1);
        let eligible = tips::get_relevant_tips(&f, &BTreeMap::new(), Some(&custom));
        assert!(
            eligible.iter().any(|t| t.id == "custom-tip-0"),
            "the custom tip was not eligible at all: {eligible:?}"
        );
        assert_eq!(
            eligible.last().map(|t| t.id.as_ref()),
            Some("custom-tip-0"),
            "customs must be appended last"
        );
    }

    #[test]
    fn row_is_clipped_to_the_width_the_busy_line_has() {
        // The tip shares the status row's budget, so an over-long copy must not
        // push the frame wider than it was before this feature existed.
        let long = "x".repeat(40);
        let clipped = tip_row(&long, 20);
        assert_eq!(columns(&clipped), 20);
        assert!(clipped.ends_with('…'));
        assert!(clipped.starts_with("Tip: xxx"), "{clipped:?}");
        // A row that fits is returned verbatim — no ellipsis, no rewording.
        assert_eq!(tip_row("short tip", 80), "Tip: short tip");
        // Width counts the prefix: 5 columns fit "Tip:" plus the ellipsis, and
        // one column cannot hold anything of the body.
        assert_eq!(tip_row("body", 5), "Tip:…");
        assert_eq!(tip_row("body", 1), "…");
        // The prefix survives every clip that has room for it, so the row is
        // never mistaken for a different kind of status line.
        assert!(tip_row(&long, 10).starts_with("Tip: "));
    }

    #[test]
    fn embedded_newlines_cannot_add_a_row_to_the_band() {
        // Several plugin tips carry real newlines (rust/tips.rs:707-709). The
        // busy line is one row of a fixed-geometry band.
        let two_lines = "first\nsecond";
        let row = tip_row(two_lines, 200);
        assert!(!row.contains('\n'), "{row:?}");
        assert_eq!(row, "Tip: first second");
    }

    #[test]
    fn styled_row_is_dimmed_like_legacy() {
        let line = styled_tip_row("hello", 80);
        let span = &line.spans[0];
        assert_eq!(span.content, "Tip: hello");
        assert_eq!(
            span.style.fg,
            Some(ratatui::style::Color::DarkGray),
            "`<Text dimColor>`"
        );
    }

    #[test]
    fn history_of_ignores_non_numeric_entries() {
        let config: serde_json::Value =
            serde_json::from_str(r#"{"tipsHistory":{"a":3,"b":"nope","c":null}}"#).unwrap();
        let history = history_of(&config);
        assert_eq!(history.get("a"), Some(&3));
        assert!(!history.contains_key("b"));
        assert!(!history.contains_key("c"));
    }

    #[test]
    fn store_read_falls_back_to_defaults_without_a_config_file() {
        let dir =
            std::env::temp_dir().join(format!("codeness-tips-missing-{}", std::process::id()));
        let store = TipStore::read(&dir);
        assert_eq!(store.num_startups, 0);
        assert!(store.history.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn counter_persists_and_rotation_survives_a_reload() {
        // The end-to-end point of the wiring: bump the clock (legacy's
        // `main.tsx:3053`), show a tip, write it, read the file back in a *fresh*
        // store, and the next turn yields a different tip.
        let dir = temp_dir("rotation");
        std::fs::create_dir_all(&dir).unwrap();

        assert_eq!(
            advance_startup_counter(&dir, 0),
            Some(1),
            "a profile with no numStartups bumps from legacy's `?? 0`"
        );
        let mut store = TipStore::read(&dir);
        assert_eq!(store.num_startups, 1, "the bump must be readable");

        let first = tip_for_turn(inputs(), &mut store, None, &env()).expect("first");
        assert!(
            store.history.values().all(|at| *at == 1),
            "recorded at the wrong clock value: {:?}",
            store.history
        );
        assert_eq!(store.history.len(), 1, "exactly one tip was shown");

        // Next process, next startup.
        assert_eq!(advance_startup_counter(&dir, 0), Some(2));
        let mut reloaded = TipStore::read(&dir);
        assert_eq!(reloaded.num_startups, 2);
        assert_eq!(
            reloaded.history.values().collect::<Vec<_>>(),
            vec![&1],
            "tipsHistory did not come back out of the file"
        );
        let second = tip_for_turn(inputs(), &mut reloaded, None, &env()).expect("second");
        assert_ne!(first, second, "rotation lost across the reload");

        // And the file is still valid JSON with the shape legacy expects.
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("config.json")).unwrap())
                .unwrap();
        assert_eq!(raw["numStartups"], serde_json::json!(2));
        assert!(raw["tipsHistory"].is_object());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A unique temp directory for a file-backed test.
    fn temp_dir(label: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "codeness-tips-{label}-{}-{nanos}",
            std::process::id()
        ))
    }

    #[test]
    fn persisting_keeps_unrelated_config_keys() {
        let dir = std::env::temp_dir().join(format!(
            "codeness-tips-keep-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        // `theme` here is deliberately NOT "dark": `filter_default_values`
        // (`rust/config.rs:4122-4136`, legacy's same behaviour) drops any key
        // whose value equals the default, so a default-valued key is written out
        // and then disappears -- which is correct, and this asserts the surviving
        // half of it: a non-default key is preserved across a tip write.
        std::fs::write(
            dir.join("config.json"),
            r#"{"theme":"light","numStartups":7,"tipsHistory":{"old":3}}"#,
        )
        .unwrap();
        let mut store = TipStore::read(&dir);
        assert_eq!(store.num_startups, 7);
        assert_eq!(store.history.get("old"), Some(&3));
        assert!(store.record("git-worktrees"));
        let raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("config.json")).unwrap())
                .unwrap();
        assert_eq!(raw["theme"], serde_json::json!("light"));
        assert_eq!(raw["numStartups"], serde_json::json!(7));
        assert_eq!(raw["tipsHistory"]["old"], serde_json::json!(3));
        assert_eq!(raw["tipsHistory"]["git-worktrees"], serde_json::json!(7));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn spinner_settings_reads_the_two_keys_like_legacy() {
        let absent: serde_json::Value = serde_json::from_str("{}").unwrap();
        let (enabled, override_) = spinner_settings(&absent);
        assert!(enabled, "on unless explicitly false");
        assert!(override_.is_none());

        let off: serde_json::Value =
            serde_json::from_str(r#"{"spinnerTipsEnabled":false}"#).unwrap();
        assert!(!spinner_settings(&off).0);

        let over: serde_json::Value = serde_json::from_str(
            r#"{"spinnerTipsOverride":{"excludeDefault":true,"tips":["a","b"]}}"#,
        )
        .unwrap();
        let (_, override_) = spinner_settings(&over);
        let override_ = override_.expect("an override");
        assert!(override_.exclude_default);
        assert_eq!(override_.tips.len(), 2);

        // An empty tips array yields no override, which is what makes
        // `excludeDefault` inert on its own (tipRegistry.ts:674).
        let empty: serde_json::Value =
            serde_json::from_str(r#"{"spinnerTipsOverride":{"excludeDefault":true,"tips":[]}}"#)
                .unwrap();
        assert!(spinner_settings(&empty).1.is_none());
    }

    #[test]
    fn busy_line_does_not_render_a_configured_tip_or_reserve_its_row() {
        use crate::tty::{HistoryStore, InteractiveState, ui};
        let mut state =
            InteractiveState::with_history(HistoryStore::in_memory("fixture", None), (80, 24));
        state.busy = true;
        state.spinner_verb = "Working".into();
        let now = std::time::Instant::now();

        let bare = ui::lines(&ui::render(&state, 80, now).buffer);
        assert!(
            bare.iter().any(|l| l.contains(crate::tty::BUSY_ROW_HOOK)),
            "the busy row vanished: {bare:?}"
        );
        assert!(
            !bare.iter().any(|l| l.contains("Tip: ")),
            "a tip appeared without being picked: {bare:?}"
        );

        state
            .spinner_tip
            .set_tip(Some("Press shift+tab to plan".to_string()));
        let with_tip = ui::lines(&ui::render(&state, 80, now).buffer);
        assert!(
            !with_tip.iter().any(|row| row.contains("Tip: ")),
            "unexpected tip row: {with_tip:?}"
        );
        assert!(
            with_tip
                .iter()
                .any(|row| row.contains(crate::tty::BUSY_ROW_HOOK)),
            "the busy row vanished: {with_tip:?}"
        );
        assert_eq!(
            with_tip.len(),
            bare.len(),
            "a hidden tip must not consume a row"
        );
        assert_eq!(
            crate::tty::ui::viewport_height(&state, now) as usize,
            with_tip.len(),
            "viewport_height disagrees with what was drawn"
        );
    }

    #[test]
    fn tip_row_never_outlives_the_busy_line() {
        // Every branch of `status_line` that pre-empts the busy row must also
        // pre-empt the tip, or the frame would print an orphaned row.
        use crate::tty::{HistoryStore, InteractiveState, ui};
        let now = std::time::Instant::now();
        let mut state =
            InteractiveState::with_history(HistoryStore::in_memory("fixture", None), (80, 24));
        state.busy = true;
        state.spinner_tip.set_tip(Some("persist".to_string()));
        assert!(!state.busy_tip_shown());

        state.status = Some("host status".to_string());
        assert!(!state.busy_tip_shown(), "a host status owns the row");
        let drawn = ui::lines(&ui::render(&state, 80, now).buffer).join("\n");
        assert!(!drawn.contains("Tip: persist"), "{drawn}");
        state.status = None;

        state.search = Some(crate::tty::HistorySearch::default());
        assert!(!state.busy_tip_shown(), "reverse-i-search owns the row");
        state.search = None;

        state.suggestions = vec![crate::tty::Suggestion::command("help", "show help")];
        assert!(!state.busy_tip_shown(), "the suggestion list owns the row");
        state.suggestions.clear();
        assert!(!state.busy_tip_shown());

        // Not busy, no tip row -- even with a tip still held from last turn.
        state.busy = false;
        assert!(!state.busy_tip_shown());
    }

    #[test]
    fn the_guard_allows_exactly_one_pick_per_turn() {
        // REPL.tsx:1559-1565 — resetLoadingState runs twice per turn, and an
        // unguarded second pick would record twice and write the config twice.
        let dir = temp_dir("guard");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.json"), r#"{"numStartups":9}"#).unwrap();
        let settings: serde_json::Value = serde_json::from_str("{}").unwrap();
        let mut state = SpinnerTipState::load(&dir, &settings);

        state.pick_for_next_turn(0);
        let first = state.tip().map(str::to_string);
        assert!(first.is_some(), "a tip should have been picked");
        let history_after_one = TipStore::read(&dir).history.len();
        assert_eq!(
            TipStore::read(&dir).num_startups,
            10,
            "the startup clock should advance exactly once per process"
        );

        state.pick_for_next_turn(0);
        state.pick_for_next_turn(0);
        assert_eq!(
            state.tip(),
            first.as_deref(),
            "a repeated pick must retain the current turn's selected tip"
        );
        assert_eq!(
            TipStore::read(&dir).history.len(),
            history_after_one,
            "a second pick in the same turn recorded another tip"
        );
        assert_eq!(
            TipStore::read(&dir).num_startups,
            10,
            "the clock advanced twice in one process"
        );

        // A new turn does get a new tip.
        state.on_submit();
        state.pick_for_next_turn(0);
        assert_ne!(
            state.tip().map(str::to_string),
            first,
            "rotation stalled across turns"
        );
        assert_eq!(TipStore::read(&dir).history.len(), history_after_one + 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_store_that_cannot_be_read_yields_no_tip_rather_than_a_panic() {
        let mut state = SpinnerTipState::disabled();
        state.pick_for_next_turn(0);
        assert_eq!(state.tip(), None);
    }

    #[test]
    fn suppressed_tip_rotation_does_not_modify_global_history() {
        let dir = temp_dir("suppressed");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("config.json");
        let original = br#"{"numStartups":9,"tipsHistory":{"seen":8}}"#;
        std::fs::write(&file, original).unwrap();
        let settings: serde_json::Value = serde_json::from_str("{}").unwrap();
        let mut state = SpinnerTipState::load(&dir, &settings);
        state.suppress();
        assert!(
            state.store.is_none(),
            "suppression retained the config store"
        );
        assert!(
            state.settings.is_none(),
            "suppression retained tip settings"
        );
        state.pick_for_next_turn(0);
        state.pick_for_next_turn(0);
        assert_eq!(state.tip(), None);
        assert_eq!(std::fs::read(&file).unwrap(), original);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_suppressed_state_starts_without_reading_or_writing_tip_history() {
        let mut state = SpinnerTipState::suppressed();
        assert!(state.store.is_none());
        assert!(state.settings.is_none());
        state.pick_for_next_turn(0);
        state.on_submit();
        state.pick_for_next_turn(1);
        assert_eq!(state.tip(), None);
        assert!(state.store.is_none());
    }

    #[test]
    fn spinner_tips_enabled_false_is_respected_end_to_end() {
        let dir = temp_dir("off");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("config.json"), r#"{"numStartups":9}"#).unwrap();
        let settings: serde_json::Value =
            serde_json::from_str(r#"{"spinnerTipsEnabled":false}"#).unwrap();
        let mut state = SpinnerTipState::load(&dir, &settings);
        state.pick_for_next_turn(0);
        assert_eq!(state.tip(), None);
        // The clock still advances (legacy bumps it unconditionally), but no tip
        // is recorded, so the rotation state is untouched.
        let after = TipStore::read(&dir);
        assert_eq!(after.num_startups, 10);
        assert!(after.history.is_empty(), "{:?}", after.history);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nothing_is_shown_when_every_eligible_tip_is_on_cooldown() {
        // tipRegistry.ts:683 — the eligibility filter is
        // `getSessionsSinceLastShown(id) >= cooldownSessions`. Seeding history at
        // the current clock makes that `0 >= cooldown`, so every tip with a
        // non-zero cooldown drops out. Seeding *every* currently-eligible id (the
        // set depends on this build's feature gating, so it is read rather than
        // assumed) leaves nothing for the scheduler to pick.
        let num_startups = 40;
        let f = facts(num_startups);
        let eligible = tips::get_relevant_tips(&f, &BTreeMap::new(), None);
        let cooled: BTreeMap<String, u64> = eligible
            .iter()
            .filter(|t| t.cooldown_sessions > 0)
            .map(|t| (t.id.to_string(), num_startups))
            .collect();
        let left = tips::get_relevant_tips(&f, &cooled, None);
        assert!(
            left.iter().all(|t| t.cooldown_sessions == 0),
            "seeding did not clear the eligible set: {left:?}"
        );

        let mut store = TipStore::in_memory(num_startups, cooled);
        let shown = tip_for_turn(inputs(), &mut store, None, &env());
        if left.is_empty() {
            assert_eq!(shown, None, "a tip appeared from an empty eligible set");
        } else {
            // Zero-cooldown tips never go on hold, so with any left the row shows
            // one of them — and it is one of them.
            let text = shown.expect("a zero-cooldown tip is still eligible");
            let ids: Vec<String> = left
                .iter()
                .filter_map(|t| tip_text(t.id.as_ref(), None, &env()))
                .collect();
            assert!(ids.contains(&text), "{text:?} not among {ids:?}");
        }
    }

    /// r99 lane TTYPARITY — tip content and cooldowns vs the legacy registry.
    ///
    /// `tests/tty_tips_probe.ts` drives the REAL `getRelevantTips`
    /// (`tipRegistry.ts:668`) under bun with a dummy API key (several tips only
    /// become relevant when auth is present) and writes each relevant tip's
    /// resolved `content()` and `cooldownSessions`
    /// (`tests/golden/tty_tips_oracle.json`). This compares the port's
    /// `tips::tip_content` / `EXTERNAL_TIPS` against legacy for every id the
    /// probe made relevant. The env is pinned to what the probe saw — the
    /// `shift+tab` cycle shortcut and the `alt+v` image-paste shortcut — so the
    /// two sides resolve the same placeholder text.
    ///
    /// `guest-passes` / `overage-credit` are absent from BOTH sides: their
    /// `content()` throws without credentials, so the probe has no text for
    /// them and `tip_content` returning `None` there is the parity choice.
    #[test]
    fn tip_content_and_cooldowns_match_the_legacy_registry() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/golden/tty_tips_oracle.json");
        let raw = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
        let golden: serde_json::Value =
            serde_json::from_str(&raw).expect("the tips oracle must be valid JSON");

        let content_env = ContentEnv {
            cycle_mode_shortcut: "shift+tab".to_string(),
            image_paste_shortcut: "alt+v".to_string(),
            ..Default::default()
        };
        let cooldowns: std::collections::BTreeMap<&str, u32> = tips::EXTERNAL_TIPS
            .iter()
            .map(|spec| (spec.id, spec.cooldown_sessions))
            .collect();

        let mut mismatches: Vec<String> = Vec::new();
        let mut compared = 0usize;
        for (id, entry) in golden.as_object().expect("oracle is an object") {
            let Some(expected_content) = entry["content"].as_str() else {
                continue; // content() threw for this id in the probe's env
            };
            match tips::tip_content(id, &content_env) {
                Some(actual) if actual == expected_content => {}
                Some(actual) => mismatches.push(format!(
                    "{id}: content\n  port:   {actual:?}\n  golden: {expected_content:?}"
                )),
                None => mismatches.push(format!(
                    "{id}: port has no content, golden {expected_content:?}"
                )),
            }
            if let Some(expected_cooldown) = entry["cooldownSessions"].as_u64()
                && let Some(&actual) = cooldowns.get(id.as_str())
                && u64::from(actual) != expected_cooldown
            {
                mismatches.push(format!(
                    "{id}: cooldown port {actual} != golden {expected_cooldown}"
                ));
            }
            compared += 1;
        }
        assert!(
            compared >= 15,
            "only compared {compared} tips — the oracle or the env pinning is wrong"
        );
        assert!(
            mismatches.is_empty(),
            "{} tip comparison(s) diverged:\n\n{}",
            mismatches.len(),
            mismatches.join("\n\n")
        );
    }
}
