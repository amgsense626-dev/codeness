//! Legacy's $5 spend warning — `src/components/CostThresholdDialog.tsx` (49 lines),
//! reached from `src/screens/REPL.tsx` when `getTotalCost() >= 5`.
//!
//! The legacy behaviour this port pins:
//!
//! * The dialog is shown **once per acknowledge cycle**: `REPL.tsx` tracks
//!   `haveShownCostDialog` (seeded from `getGlobalConfig().hasAcknowledgedCostThreshold`,
//!   `REPL.tsx:1538`) and fires `tengu_cost_threshold_reached` on first cross,
//!   setting the flag immediately — *even when the dialog does not render* — so
//!   the effect cannot re-fire on every message change ("200k+ spurious events
//!   observed", `REPL.tsx:2235-2245`). [`should_show_cost_dialog`] folds the
//!   three guards (below the $5 line, already acknowledged, no console billing
//!   access) so callers apply exactly one rule.
//! * The trigger line is `totalCost >= 5`, **inclusive**: spending exactly $5
//!   trips the dialog (`REPL.tsx:2236`).
//! * [`Dialog`]'s `onCancel` is the dialog's only exit, and the `Select`'s sole
//!   option ("Got it, thanks!", value `"ok"`) maps to the same callback
//!   (`CostThresholdDialog.tsx:23-42`). Both exits therefore collapse into ONE
//!   acknowledgement outcome — unlike `trust_dialog`'s three distinct exit
//!   codes, this dialog has nothing to keep apart. Acknowledgement writes
//!   `hasAcknowledgedCostThreshold: true` to the global config
//!   (`REPL.tsx:4806-4814`) and logs `tengu_cost_threshold_acknowledged`.
//! * The copy is legacy-verbatim: title `"You've spent $5 on the Anthropic
//!   API this session."`, body `"Learn more about how to monitor your
//!   spending:"` plus the docs link (`CostThresholdDialog.tsx:16,41`).
//! * Console-billing access is a separate gate (`utils/billing.ts`):
//!   `DISABLE_COST_WARNINGS` set, a subscription plan, no auth/token, or a
//!   non-admin/billing org/workspace role all suppress the dialog while the
//!   acknowledged flag is still marked. That gate is the caller's diagnosis
//!   ([`has_console_billing_access`] supplies the pure role check); this
//!   module only decides whether to show given reachability.
//! * The mount surface is [`post_turn_cost_check`]: one call per completed
//!   turn (legacy's effect depends on `[messages, showCostDialog,
//!   haveShownCostDialog]`, `REPL.tsx:2247`) which seeds the latch from the
//!   persisted acknowledgement, consumes the crossing, and reports `Show` /
//!   `Suppressed` / `Quiet`. [`acknowledge_at_home`] is the write side
//!   (`REPL.tsx:4809-4812`), so an acknowledged session is never asked again.
//!   Neither helper touches a terminal, so both are testable without one.
//!
//! NOT replicated, stated rather than implied: the `Dialog` box chrome
//! (border, colour, padding) and the `Select`/`Enter` hint are this port's
//! dialog idiom rather than legacy's Ink component; the `Link` renders as
//! text because this port emits no OSC 8 hyperlinks (a documented, port-wide
//! limitation), so the URL is displayed beside its text; and the two telemetry
//! events (`tengu_cost_threshold_reached`, `tengu_cost_threshold_acknowledged`)
//! are not sent, since this port's analytics layer is a separate surface.

use ratatui::widgets::Widget;
use std::io::{self, IsTerminal, Write};
use std::path::Path;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::queue;
use crossterm::style::Print;
use crossterm::terminal::{
    Clear, ClearType, disable_raw_mode, enable_raw_mode, size as terminal_size,
};

/// The threshold that trips the dialog (`REPL.tsx:2236`): $5 of session cost.
pub const COST_THRESHOLD_USD: f64 = 5.0;
/// The dialog's title (`CostThresholdDialog.tsx:41`).
pub const COST_TITLE: &str = "You've spent $5 on the Anthropic API this session.";
/// The body line above the link (`CostThresholdDialog.tsx:16`).
pub const COST_BODY: &str = "Learn more about how to monitor your spending:";
/// The link's text (`CostThresholdDialog.tsx:16`).
pub const COST_LINK_TEXT: &str = "https://code.claude.com/docs/en/costs";
/// The link's target. Shown as text because this port emits no OSC 8 hyperlinks.
pub const COST_LINK_URL: &str = "https://code.claude.com/docs/en/costs";
/// The sole option's label and value (`CostThresholdDialog.tsx:23-26`).
pub const COST_OPTION_LABEL: &str = "Got it, thanks!";
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub const COST_OPTION_VALUE: &str = "ok";
/// The pointer this port uses for the focused single option, as the prompt does.
const POINTER: &str = "\u{276f}";

/// Both exits collapse into one acknowledgement outcome, so this is the only
/// way [`CostThresholdDialog`] resolves. The distinction the caller keeps is
/// the *cause*, which is why this is a struct and not a `bool`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CostAck {
    /// The `Select` was chosen (`Enter` on the sole option).
    Selected,
    /// `Dialog`'s `onCancel` (`Esc` / `ctrl+c`).
    Cancelled,
}

impl CostAck {
    /// The `Select`'s own `value` string; both exits acknowledge identically,
    /// so the caller writes `hasAcknowledgedCostThreshold` either way.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn value(&self) -> &'static str {
        match self {
            Self::Selected => COST_OPTION_VALUE,
            Self::Cancelled => COST_OPTION_VALUE,
        }
    }
}

/// Whether the spend dialog must render (`REPL.tsx:2236`): over the $5 line,
/// not yet acknowledged, and reachable to a console-billed account. The
/// latched flag is set *before* the access check in legacy, so this folds
/// the exact ordering — the caller can ask once and apply the latch itself.
pub fn should_show_cost_dialog(
    total_cost_usd: f64,
    already_acknowledged: bool,
    has_billing_access: bool,
) -> bool {
    total_cost_usd >= COST_THRESHOLD_USD && !already_acknowledged && has_billing_access
}

/// The one-shot latch behind the `haveShownCostDialog` state (`REPL.tsx:1538`):
/// once a crossing has been *seen* (rendered or not) the effect must never
/// fire again. [`CostThresholdGate::check`] advances it on first hit, exactly
/// like legacy's `setHaveShownCostDialog(true)` on the first cross.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CostThresholdGate {
    latched: bool,
}

impl CostThresholdGate {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether a crossing has already been observed.
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn latched(&self) -> bool {
        self.latched
    }

    /// Evaluate the crossing: returns `true` exactly once — on the first
    /// call with `total_cost_usd >= COST_THRESHOLD_USD` — and advances the
    /// latch even when the dialog itself will not render (legacy sets the
    /// flag immediately so it cannot re-fire while the gate is closed).
    pub fn check(&mut self, total_cost_usd: f64) -> bool {
        if total_cost_usd < COST_THRESHOLD_USD || self.latched {
            return false;
        }
        self.latched = true;
        true
    }

    /// Seed the latch from the persisted acknowledgement. A config that
    /// already carries `hasAcknowledgedCostThreshold: true`
    /// (`REPL.tsx:1538`'s `useState` seed) must never trip again.
    pub fn seed_acknowledged(&mut self, acknowledged: bool) {
        if acknowledged {
            self.latched = true;
        }
    }
}

/// What one completed turn's cost check decided — legacy's effect at
/// `REPL.tsx:2235-2247`, the only place the dialog is raised from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PostTurnCost {
    /// Nothing happens this turn: below the $5 line, a crossing already
    /// consumed, or the persisted acknowledgement.
    Quiet,
    /// The host must render [`CostThresholdDialog`] (via [`run`]) and, on
    /// either exit, call [`acknowledge_at_home`].
    Show,
    /// The crossing was consumed but the account has no console billing
    /// access, so nothing renders and nothing is written — legacy's
    /// latch-only arm (`REPL.tsx:2239-2245`).
    Suppressed,
}

impl PostTurnCost {
    /// Whether the dialog must be rendered this turn.
    pub fn shows(&self) -> bool {
        matches!(self, Self::Show)
    }
}

/// The post-turn decision, one call per completed turn.
///
/// The ordering is legacy's, and it matters:
/// [`CostThresholdGate::seed_acknowledged`] is the `useState` seed
/// (`REPL.tsx:1538`), [`CostThresholdGate::check`] consumes the first crossing
/// *before* the billing gate is consulted (`REPL.tsx:2242`), and the rendered
/// answer is [`should_show_cost_dialog`] itself — this function never repeats
/// the threshold rule.
pub fn post_turn_cost_check(
    gate: &mut CostThresholdGate,
    total_cost_usd: f64,
    already_acknowledged: bool,
    has_billing_access: bool,
) -> PostTurnCost {
    gate.seed_acknowledged(already_acknowledged);
    if !gate.check(total_cost_usd) {
        return PostTurnCost::Quiet;
    }
    if should_show_cost_dialog(total_cost_usd, already_acknowledged, has_billing_access) {
        PostTurnCost::Show
    } else {
        PostTurnCost::Suppressed
    }
}

/// [`post_turn_cost_check`] with the persisted acknowledgement read from the
/// config home, so the host needs no config plumbing of its own: pass the
/// codeness home it already resolves (`config::SettingsPaths::resolve()`).
pub fn post_turn_cost_check_at_home(
    gate: &mut CostThresholdGate,
    total_cost_usd: f64,
    home: &Path,
    has_billing_access: bool,
) -> PostTurnCost {
    let acknowledged = load_acknowledged_from_home(home);
    post_turn_cost_check(gate, total_cost_usd, acknowledged, has_billing_access)
}

/// The global-config key the acknowledgement persists under
/// (`src/utils/config.ts:244`, written at `REPL.tsx:4811`).
pub const ACK_CONFIG_KEY: &str = "hasAcknowledgedCostThreshold";

/// Read the persisted acknowledgement out of a global-config object
/// (`getGlobalConfig().hasAcknowledgedCostThreshold`, absent = false).
pub fn acknowledged_in_config(global: &serde_json::Value) -> bool {
    global
        .get(ACK_CONFIG_KEY)
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

/// Mark the acknowledgement on a config object, preserving every other key
/// (legacy's `saveGlobalConfig(current => ({...current, ...}))` spread).
pub fn mark_acknowledged(global: &mut serde_json::Value) {
    if let Some(object) = global.as_object_mut() {
        object.insert(ACK_CONFIG_KEY.to_owned(), serde_json::json!(true));
    }
}

/// Load the global config from `<home>/config.json` and read its
/// acknowledgement. Absent or unreadable config reads as not-acknowledged,
/// so a first-run session still trips the dialog at $5.
pub fn load_acknowledged_from_home(home: &Path) -> bool {
    let file = home.join("config.json");
    let backup = home.join("backups");
    let defaults = crate::config::default_global_config();
    let config = crate::config::load_global_config(&file, &defaults, &backup, 0).config;
    acknowledged_in_config(&config)
}

/// Persist the acknowledgement to `<home>/config.json` — the port of the
/// `onDone` block at `REPL.tsx:4807-4814`.
///
/// The backup destination is passed explicitly: `save_global_config` derives
/// it from `codeness_home()` (`config.rs:7347`), which would drop a caller's
/// pre-write backup outside the home it was given — the exact hazard
/// `config.rs:7351-7357` names. Production's `home` IS the codeness home, so
/// the file and its backups land in the same place either way.
pub fn persist_acknowledged(home: &Path, global: &serde_json::Value) -> anyhow::Result<()> {
    let mut updated = global.clone();
    mark_acknowledged(&mut updated);
    let file = home.join("config.json");
    let backups = home.join("backups");
    let defaults = crate::config::default_global_config();
    crate::config::save_global_config_with_backup_dir(&file, &updated, &defaults, Some(&backups))
}

/// The whole acknowledgement write, config read included: legacy's
/// `saveGlobalConfig(current => ({...current, hasAcknowledgedCostThreshold:
/// true}))` (`REPL.tsx:4809-4812`). Merges over whatever `<home>/config.json`
/// already holds, so the session's other keys survive, and is idempotent.
///
/// This is the only write the dialog's exits perform — [`CostAck::Selected`]
/// and [`CostAck::Cancelled`] acknowledge identically, which is why the caller
/// needs no branch here.
pub fn acknowledge_at_home(home: &Path) -> anyhow::Result<()> {
    let file = home.join("config.json");
    let backups = home.join("backups");
    let defaults = crate::config::default_global_config();
    let current = crate::config::load_global_config(&file, &defaults, &backups, 0).config;
    persist_acknowledged(home, &current)
}

/// The `utils/billing.ts:10` full console-billing predicate, with the
/// process bindings its head reads: `DISABLE_COST_WARNINGS` env gate,
/// subscriber check, and the stored-oauth presence check.
pub fn console_billing_access_from_process(global: &serde_json::Value) -> bool {
    if crate::config::env_truthy("DISABLE_COST_WARNINGS") {
        return false;
    }
    if crate::auth::stored_subscriber_flags_from_process().0 {
        return false;
    }
    let auth_source = std::env::var("ANTHROPIC_AUTH_TOKEN").is_ok_and(|value| !value.is_empty());
    let has_api_key = std::env::var("ANTHROPIC_API_KEY").is_ok_and(|value| !value.is_empty());
    let has_stored_token = crate::auth::config_dir()
        .ok()
        .and_then(|dir| crate::auth::stored_access_token(&dir))
        .is_some_and(|token| !token.trim().is_empty());
    if !auth_source && !has_api_key && !has_stored_token {
        return false;
    }
    let oauth_account = global.get("oauthAccount");
    let org_role = oauth_account
        .and_then(|account| account.get("organizationRole"))
        .and_then(serde_json::Value::as_str);
    let workspace_role = oauth_account
        .and_then(|account| account.get("workspaceRole"))
        .and_then(serde_json::Value::as_str);
    has_console_billing_access_full(org_role, workspace_role)
}

/// The `utils/billing.ts:31` guard the pure role check never sees: a missing
/// org role OR a missing workspace role is no access (grandfathered
/// accounts that never re-authed since roles were added).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn roles_present(org_role: Option<&str>, workspace_role: Option<&str>) -> bool {
    matches!((org_role, workspace_role), (Some(_), Some(_)))
}

/// The `utils/billing.ts:10` full console-billing predicate's role half, with
/// the legacy `!org || !workspace` guard applied AND the billing.ts:34-36
/// grandfathered short-circuit. [`has_console_billing_access`] remains the
/// pure role membership test; this is the caller-facing whole.
pub fn has_console_billing_access_full(
    org_role: Option<&str>,
    workspace_role: Option<&str>,
) -> bool {
    if org_role.is_none() || workspace_role.is_none() {
        return false;
    }
    has_console_billing_access(org_role, workspace_role)
}

/// The `utils/billing.ts` role check, pure: `['admin','billing']` on the org
/// role or `['workspace_admin','workspace_billing']` on the workspace role.
/// Missing roles (grandfathered accounts, `billing.ts:34-36`) are no access.
pub fn has_console_billing_access(org_role: Option<&str>, workspace_role: Option<&str>) -> bool {
    if let Some(role) = org_role
        && (role == "admin" || role == "billing")
    {
        return true;
    }
    matches!(
        workspace_role,
        Some("workspace_admin") | Some("workspace_billing")
    )
}

/// The dialog model: a single focused option and interrupt-pending state.
/// `trust_dialog`'s three-outcome machine is deliberately not copied — here
/// Enter and Esc are the same acknowledgement, so the only state is whether
/// the option is highlighted and whether a first Ctrl-C armed the exit.
#[derive(Clone, Debug, Default)]
pub struct CostThresholdDialog {
    /// The sole option is always the focused row (the legacy `Select` has
    /// one option, so focus cannot move); kept for the render pointer.
    pub focused: bool,
    /// First `ctrl+c` arms this; a second one exits, matching
    /// `useExitOnCtrlCDWithKeybindings` (`Dialog.tsx`).
    pub interrupt_pending: bool,
}

impl CostThresholdDialog {
    pub fn new() -> Self {
        Self {
            focused: true,
            interrupt_pending: false,
        }
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn interrupt_pending(&self) -> bool {
        self.interrupt_pending
    }

    /// Feed one terminal keystroke. Returns the acknowledgement outcome, or
    /// `None` to keep painting. `Enter`/space accept; `Esc`/`ctrl+c` cancel
    /// (with the first `ctrl+c` only arming, the second acknowledging).
    pub fn handle_key_event(&mut self, key: &KeyEvent) -> Option<CostAck> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Enter | KeyCode::Char(' ') if !ctrl => Some(CostAck::Selected),
            KeyCode::Esc => Some(CostAck::Cancelled),
            KeyCode::Char('c') if ctrl => {
                if self.interrupt_pending {
                    Some(CostAck::Cancelled)
                } else {
                    self.interrupt_pending = true;
                    None
                }
            }
            KeyCode::Char('d') if ctrl => Some(CostAck::Cancelled),
            _ => None,
        }
        .map(|ack| {
            self.interrupt_pending = false;
            ack
        })
    }

    /// The dialog's text rows, matching the legacy copy byte-for-byte.
    pub fn lines(&self, width: usize) -> Vec<String> {
        let mut out = Vec::new();
        out.push(COST_TITLE.to_owned());
        out.push(String::new());
        out.push(COST_BODY.to_owned());
        out.push(crate::tty::truncate_to_width(
            &format!("{COST_LINK_TEXT}  {COST_LINK_URL}"),
            width.max(1),
        ));
        out.push(String::new());
        let marker = if self.focused { POINTER } else { " " };
        out.push(format!("{marker} {COST_OPTION_LABEL}"));
        out
    }

    pub fn render(&self, width: u16) -> crate::tty::ui::Rendered {
        let w = usize::from(width.max(1));
        let lines: Vec<ratatui::text::Line> = self
            .lines(w)
            .into_iter()
            .map(ratatui::text::Line::from)
            .collect();
        let height = lines.len() as u16;
        let mut buffer =
            ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, width.max(1), height));
        ratatui::widgets::Paragraph::new(lines).render(
            ratatui::layout::Rect::new(0, 0, width.max(1), height),
            &mut buffer,
        );
        crate::tty::ui::Rendered::new(buffer, None)
    }
}

/// Whether a keypress can arrive: the dialog's `run` requires a terminal stdin.
pub fn keypresses_can_arrive() -> bool {
    io::stdin().is_terminal()
}

/// Drive the dialog from the terminal's event stream, like
/// `cost_threshold_dialog::run` in the recovered module: raw mode is restored
/// on every exit, and a non-terminal stdin is refused before a single byte.
pub fn run<W: Write>(out: &mut W, dialog: &mut CostThresholdDialog) -> io::Result<CostAck> {
    if !keypresses_can_arrive() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cost threshold dialog requires a terminal",
        ));
    }
    let _input = super::NontextComposerGuard::new()?;
    enable_raw_mode()?;
    let _raw = RawGuard;
    run_with_events(
        out,
        dialog,
        super::poll_composer_event,
        super::read_nontext_composer_event,
    )
}

/// The production paint/input loop, separated from terminal acquisition so
/// broker deferrals and physical keys can be driven without changing raw mode.
fn run_with_events<W: Write>(
    out: &mut W,
    dialog: &mut CostThresholdDialog,
    mut poll: impl FnMut(std::time::Duration) -> io::Result<bool>,
    mut read: impl FnMut() -> io::Result<Option<Event>>,
) -> io::Result<CostAck> {
    loop {
        let rendered = dialog.render(terminal_size().map(|(w, _)| w).unwrap_or(80));
        queue!(
            out,
            Clear(ClearType::All),
            crossterm::cursor::MoveTo(0, 0),
            Print(crate::tty::ui::lines(&rendered.buffer).join("\r\n")),
        )?;
        out.flush()?;
        if !poll(std::time::Duration::from_millis(200))? {
            continue;
        }
        let Some(event) = read()? else { continue };
        let Event::Key(key) = event else { continue };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        if let Some(ack) = dialog.handle_key_event(&key) {
            return Ok(ack);
        }
    }
}

struct RawGuard;
impl Drop for RawGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
    }
}





















































































































































































































































































































































































 
