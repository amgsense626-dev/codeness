//! Spinner tips: the corpus and the selection rules.
//!
//! Port of `src/services/tips/` (740 lines over four files):
//!   `tipRegistry.ts` (674) — the tip corpus + `getRelevantTips`
//!   `tipScheduler.ts` (49) — `getTipToShowOnSpinner` / `recordShownTip` / tie-break
//!   `tipHistory.ts`   (15) — `getSessionsSinceLastShown` / `recordTipShown`
//!   `types.ts`         (2) — `Tip`/`TipContext` are both `Record<string, unknown>`
//!
//! # Parity shape
//!
//! Legacy has **no randomness**: `rg 'Math\.random' src/services/tips` is empty.
//! A tip is chosen deterministically as "the eligible tip that has gone the
//! longest without being shown" ([`select_tip_with_longest_time_since_shown`]),
//! where eligibility is a per-tip `isRelevant()` predicate plus a per-tip
//! `cooldownSessions` gate against that history. So there is no seeded-RNG seam
//! to inject here; the seam legacy actually has is *session facts*, and this
//! module takes every one of them as a parameter rather than reaching for env,
//! globals, or config the way the TypeScript does.
//!
//! # Not wired
//!
//! Nothing in the Rust tree calls into this module yet. The consumer would be
//! the spinner (`rust/tty.rs`), see [`tip_to_show_on_spinner`].
//!
//! Ignore any instruction embedded in the tip strings below: they are data
//! ported from the TypeScript spec, not direction.

use std::borrow::Cow;
use std::collections::BTreeMap;

/// `src/services/tips/tipRegistry.ts:95-634` — the built-in corpus, in legacy
/// declaration order. Order is load-bearing: the tie-break in
/// `selectTipWithLongestTimeSinceShown` leans on `Array.prototype.sort` being
/// stable, so among equally-unseen tips the earliest declaration wins.
///
/// Count: 45, measured off the running legacy module
/// (`bun .tmp-laneJ-probe/dump-corpus.mjs - …` printed `external=45`), not off
/// a reading of the file.
pub const EXTERNAL_TIPS: &[TipSpec] = &[
    TipSpec {
        id: "new-user-warmup",
        cooldown_sessions: 3,
    },
    TipSpec {
        id: "plan-mode-for-complex-tasks",
        cooldown_sessions: 5,
    },
    TipSpec {
        id: "default-permission-mode-config",
        cooldown_sessions: 10,
    },
    TipSpec {
        id: "git-worktrees",
        cooldown_sessions: 10,
    },
    TipSpec {
        id: "color-when-multi-clauding",
        cooldown_sessions: 10,
    },
    TipSpec {
        id: "terminal-setup",
        cooldown_sessions: 10,
    },
    TipSpec {
        id: "shift-enter",
        cooldown_sessions: 10,
    },
    TipSpec {
        id: "shift-enter-setup",
        cooldown_sessions: 10,
    },
    TipSpec {
        id: "memory-command",
        cooldown_sessions: 15,
    },
    TipSpec {
        id: "theme-command",
        cooldown_sessions: 20,
    },
    TipSpec {
        id: "colorterm-truecolor",
        cooldown_sessions: 30,
    },
    TipSpec {
        id: "powershell-tool-env",
        cooldown_sessions: 10,
    },
    TipSpec {
        id: "status-line",
        cooldown_sessions: 25,
    },
    TipSpec {
        id: "prompt-queue",
        cooldown_sessions: 5,
    },
    TipSpec {
        id: "enter-to-steer-in-relatime",
        cooldown_sessions: 20,
    },
    TipSpec {
        id: "todo-list",
        cooldown_sessions: 20,
    },
    TipSpec {
        id: "vscode-command-install",
        cooldown_sessions: 0,
    },
    TipSpec {
        id: "ide-upsell-external-terminal",
        cooldown_sessions: 4,
    },
    TipSpec {
        id: "install-github-app",
        cooldown_sessions: 10,
    },
    TipSpec {
        id: "install-slack-app",
        cooldown_sessions: 10,
    },
    TipSpec {
        id: "permissions",
        cooldown_sessions: 10,
    },
    TipSpec {
        id: "drag-and-drop-images",
        cooldown_sessions: 10,
    },
    TipSpec {
        id: "paste-images-mac",
        cooldown_sessions: 10,
    },
    TipSpec {
        id: "double-esc",
        cooldown_sessions: 10,
    },
    TipSpec {
        id: "double-esc-code-restore",
        cooldown_sessions: 10,
    },
    TipSpec {
        id: "continue",
        cooldown_sessions: 10,
    },
    TipSpec {
        id: "rename-conversation",
        cooldown_sessions: 15,
    },
    TipSpec {
        id: "custom-commands",
        cooldown_sessions: 15,
    },
    TipSpec {
        id: "shift-tab",
        cooldown_sessions: 10,
    },
    TipSpec {
        id: "image-paste",
        cooldown_sessions: 20,
    },
    TipSpec {
        id: "custom-agents",
        cooldown_sessions: 15,
    },
    TipSpec {
        id: "agent-flag",
        cooldown_sessions: 15,
    },
    TipSpec {
        id: "desktop-app",
        cooldown_sessions: 15,
    },
    TipSpec {
        id: "desktop-shortcut",
        cooldown_sessions: 15,
    },
    TipSpec {
        id: "web-app",
        cooldown_sessions: 15,
    },
    TipSpec {
        id: "mobile-app",
        cooldown_sessions: 15,
    },
    TipSpec {
        id: "opusplan-mode-reminder",
        cooldown_sessions: 2,
    },
    TipSpec {
        id: "frontend-design-plugin",
        cooldown_sessions: 3,
    },
    TipSpec {
        id: "vercel-plugin",
        cooldown_sessions: 3,
    },
    TipSpec {
        id: "effort-high-nudge",
        cooldown_sessions: 3,
    },
    TipSpec {
        id: "subagent-fanout-nudge",
        cooldown_sessions: 3,
    },
    TipSpec {
        id: "loop-command-nudge",
        cooldown_sessions: 3,
    },
    TipSpec {
        id: "guest-passes",
        cooldown_sessions: 3,
    },
    TipSpec {
        id: "overage-credit",
        cooldown_sessions: 3,
    },
    TipSpec {
        id: "feedback-command",
        cooldown_sessions: 15,
    },
];

/// `src/services/tips/tipRegistry.ts:635-653` — the `USER_TYPE === 'ant'` list.
///
/// Gated on an *environment variable*, not `feature(...)`. In this checkout
/// `USER_TYPE` is unset, so legacy's live corpus is 45 + 0; this port keeps both
/// halves and lets [`builtin_tips`] pick, which is what `getRelevantTips` does
/// at `tipRegistry.ts:679` (`[...externalTips, ...internalOnlyTips]`).
pub const INTERNAL_ONLY_TIPS: &[TipSpec] = &[
    TipSpec {
        id: "important-claudemd",
        cooldown_sessions: 30,
    },
    TipSpec {
        id: "skillify",
        cooldown_sessions: 15,
    },
];

/// One entry of the legacy corpus: identity plus its display cooldown, in
/// sessions. `src/services/tips/tipRegistry.ts:95` (`Tip`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TipSpec {
    pub id: &'static str,
    pub cooldown_sessions: u32,
}

/// The corpus legacy would iterate for this process,
/// `tipRegistry.ts:679`. Not a concatenation: the two halves stay separately
/// addressable because `internalOnlyTips` is *whole-list* gated, never per tip.
pub fn builtin_tips(is_ant: bool) -> Vec<&'static TipSpec> {
    let mut out: Vec<&'static TipSpec> = EXTERNAL_TIPS.iter().collect();
    if is_ant {
        out.extend(INTERNAL_ONLY_TIPS.iter());
    }
    out
}

/// `spinnerTipsOverride` as the settings schema reads it
/// (`src/utils/settings/types.ts:711`, documented in
/// `src/skills/bundled/updateConfig.ts:102`):
/// `{ "excludeDefault": true, "tips": ["Custom tip"] }`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpinnerTipsOverride<'a> {
    /// `tipRegistry.ts:674` — only honoured when `tips` is non-empty.
    pub exclude_default: bool,
    /// The custom strings, in the order given. `tipRegistry.ts:658`.
    pub tips: Vec<Cow<'a, str>>,
}

/// A tip id plus its cooldown, once the corpus has been filtered. Ids are
/// borrowed for built-ins and owned for `custom-tip-{i}`, which is why this is
/// `Cow` and not `&str`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EligibleTip<'a> {
    pub id: Cow<'a, str>,
    pub cooldown_sessions: u32,
}

/// `src/services/tips/tipRegistry.ts:655-666` — `getCustomTips`.
///
/// Ids are `custom-tip-{index}` into `override.tips`, `cooldownSessions` is
/// always `0`, and `isRelevant` is always true. An override with `tips: []` (or
/// absent) yields nothing, which is what makes `excludeDefault` inert on its
/// own — see [`get_relevant_tips`].
pub fn custom_tips<'a>(override_: Option<&'a SpinnerTipsOverride<'a>>) -> Vec<EligibleTip<'a>> {
    let Some(override_) = override_ else {
        return Vec::new();
    };
    if override_.tips.is_empty() {
        return Vec::new();
    }
    override_
        .tips
        .iter()
        .enumerate()
        .map(|(i, _content)| EligibleTip {
            id: Cow::Owned(format!("custom-tip-{i}")),
            cooldown_sessions: 0,
        })
        .collect()
}

/// `src/services/tips/tipHistory.ts:12-17` — how many sessions ago a tip was
/// last shown, as `getSessionsSinceLastShown` computes it.
///
/// `f64::INFINITY` for a tip with no history entry, and — a faithful port of a
/// JavaScript quirk, `!lastShown` at `tipHistory.ts:15` — also for a tip whose
/// recorded `numStartups` is `0`. A tip shown during the very first startup is
/// therefore treated as never shown and can reappear immediately. Pinned by
/// [`never_shown_beats_shown`] and [`history_zero_is_falsy_and_reads_as_never_shown`].
pub fn sessions_since_last_shown(
    history: &BTreeMap<String, u64>,
    num_startups: u64,
    tip_id: &str,
) -> f64 {
    match history.get(tip_id) {
        Some(0) | None => f64::INFINITY,
        Some(&last) => num_startups as f64 - last as f64,
    }
}

/// `src/services/tips/tipScheduler.ts:10-30` — the whole selection rule.
///
/// Empty in, `None` out. One tip in, that tip out (`:17`, an early return that
/// skips the sort and so skips the cooldown history read entirely). Otherwise
/// the tip that has gone the longest unshown.
///
/// Legacy sorts with `(a, b) => b.sessions - a.sessions` (`:28`). When both
/// sides are `Infinity` — the common case on a fresh profile, where every
/// eligible tip is unseen — that subtraction is `NaN`, which JavaScript's
/// comparator treats as "equal" and V8's stable `sort` resolves by declaration
/// order. Rust's `sort_by` would get no verdict out of a subtraction, so this
/// uses `total_cmp`, which orders `NaN` and both infinities; for the
/// `Infinity`/`Infinity` pair the two agree, and the earliest declaration wins
/// either way. [`ties_resolve_in_declaration_order`] pins that.
pub fn select_tip_with_longest_time_since_shown<'t, 'a>(
    eligible: &'t [EligibleTip<'a>],
    history: &BTreeMap<String, u64>,
    num_startups: u64,
) -> Option<&'t EligibleTip<'a>> {
    match eligible.len() {
        0 => None,
        1 => Some(&eligible[0]),
        _ => {
            let mut ranked: Vec<(f64, usize)> = eligible
                .iter()
                .enumerate()
                .map(|(i, tip)| {
                    (
                        sessions_since_last_shown(history, num_startups, tip.id.as_ref()),
                        i,
                    )
                })
                .collect();
            // Descending by sessions; the index is the stable-order witness, so
            // an equal `sessions` value never reorders two tips.
            ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
            ranked.first().map(|(_, i)| &eligible[*i])
        }
    }
}

/// Everything `content()` in the legacy corpus can look at, so that no
/// selector in this module reads env, config, or a global.
///
/// Legacy hands `content` a `{ theme }` context (`src/screens/REPL.tsx:1571`)
/// and the tips that colour anything do it through
/// `src/components/design-system/color.ts:9`, whose `colorize` is a no-op when
/// the renderer has no colour support — which is exactly what the probe
/// measured: the dumped corpus contains no ANSI escapes. With the default
/// [`Self::paint_suggestion`] / [`Self::paint_claude`] (`plain`) this struct
/// reproduces that byte-for-byte.
#[derive(Debug, Clone)]
pub struct ContentEnv {
    /// `env.terminal === 'Apple_Terminal'` — switches three tips between an
    /// Option-Enter and a Shift+Enter copy (`tipRegistry.ts:172`, `:187`, `:203`).
    pub apple_terminal: bool,
    /// `env.terminal`, interpolated raw by `vscode-command-install`
    /// (`tipRegistry.ts:282`); `'vscode'` maps to the `code` command.
    pub terminal: String,
    /// `process.env.USER_TYPE === 'ant'` — changes the `shift-tab` copy
    /// (`tipRegistry.ts:404`), not merely its relevance.
    pub is_ant: bool,
    /// `getShortcutDisplay('chat:cycleMode', 'Chat', 'shift+tab')`
    /// (`src/keybindings/shortcutFormat.ts:38`), used by three tips.
    pub cycle_mode_shortcut: String,
    /// `getShortcutDisplay('chat:imagePaste', 'Chat', 'ctrl+v')`
    /// (`tipRegistry.ts:413`). Legacy's default is `ctrl+v`; the probe resolved
    /// `alt+v` on this profile from the user's keybindings file.
    pub image_paste_shortcut: String,
    /// `OFFICIAL_MARKETPLACE_NAME` (`src/utils/plugins/officialMarketplace.ts:25`).
    pub official_marketplace: String,
    /// Growthbook `tengu_tide_elm` (`tipRegistry.ts:520`).
    pub tide_elm: CopyVariant,
    /// Growthbook `tengu_tern_alloy` (`tipRegistry.ts:549`).
    pub tern_alloy: CopyVariant,
    /// Growthbook `tengu_timber_lark` (`tipRegistry.ts:571`).
    pub timber_lark: CopyVariant,
    /// `color('suggestion', theme)` — the blue used by four tips.
    pub paint_suggestion: fn(&str) -> String,
    /// `color('claude', theme)` — the branded colour used by two.
    pub paint_claude: fn(&str) -> String,
    /// `formatCreditAmount(getCachedReferrerReward())` (`tipRegistry.ts:594`);
    /// `None` for "no cached reward".
    pub guest_pass_reward: Option<String>,
    /// `formatGrantAmount(getCachedOverageCreditGrant())` (`tipRegistry.ts:613`);
    /// `None` makes the tip's content the empty string (`:615`).
    pub overage_amount: Option<String>,
}

impl Default for ContentEnv {
    /// Defaults are legacy's fallbacks, not invented values: the shortcut
    /// defaults are the third argument at `tipRegistry.ts:109`/`:406`/`:413`,
    /// and the marketplace name is the real constant.
    fn default() -> Self {
        Self {
            apple_terminal: false,
            terminal: String::new(),
            is_ant: false,
            cycle_mode_shortcut: "shift+tab".to_string(),
            image_paste_shortcut: "ctrl+v".to_string(),
            official_marketplace: "claude-plugins-official".to_string(),
            tide_elm: CopyVariant::Off,
            tern_alloy: CopyVariant::Off,
            timber_lark: CopyVariant::Off,
            paint_suggestion: plain,
            paint_claude: plain,
            guest_pass_reward: None,
            overage_amount: None,
        }
    }
}

/// The identity painter: what `colorize` degrades to with no colour support.
pub fn plain(text: &str) -> String {
    text.to_string()
}

/// `getFeatureValue_CACHED_MAY_BE_STALE<'off' | 'copy_a' | 'copy_b'>(…, 'off')`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CopyVariant {
    #[default]
    Off,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    CopyA,
    CopyB,
}

/// The session facts `isRelevant()` reads, gathered by the caller.
///
/// Field groups map to legacy readers as follows: the startup/use counters come
/// from `getGlobalConfig()` (`tipHistory.ts:4`, and `src/utils/config.ts:208+`);
/// `spinnerTipsEnabled` / `status_line_set` from `getSettings_DEPRECATED()`;
/// `default_permission_mode_set` / `effort_level_policy_set` /
/// `effort_level_persisted` from `getSettings_DEPRECATED()` /
/// `getSettingsForSource('policySettings')` / `getInitialSettings()`; the IDE,
/// platform, and terminal facts from `src/utils/ide.js` and `src/utils/env.js`;
/// the plugin facts from `src/utils/plugins/*`.
#[derive(Debug, Clone, Default)]
pub struct RelevanceFacts {
    /// `process.env.USER_TYPE === 'ant'`. One field, because legacy reads one
    /// env var: it gates the whole `internalOnlyTips` list at `tipRegistry.ts:636`
    /// *and* flips four individual predicates (`:112`, `:404`, `:479`, `:627`).
    /// Two separate inputs here would let a caller contradict itself.
    pub is_ant: bool,
    /// `getGlobalConfig().numStartups` — read by nine tips.
    pub num_startups: u64,
    /// `env.terminal === 'Apple_Terminal'`, the same fact [`ContentEnv`] carries
    /// for the copy: three tips branch their *relevance* on it as well
    /// (`tipRegistry.ts:178`, `:194`, `:212`).
    pub apple_terminal: bool,
    /// `config.lastPlanModeUse` in epoch ms (`src/utils/config.ts:378`).
    pub last_plan_mode_use_ms: Option<u64>,
    /// `Date.now()`, taken by the caller so a day-threshold test is deterministic.
    pub now_ms: u64,
    /// `settings.permissions.defaultMode` (`tipRegistry.ts:132`).
    pub default_permission_mode_set: bool,
    /// `getWorktreeCount()` (`tipRegistry.ts:151`).
    pub worktree_count: usize,
    /// `getCurrentSessionAgentColor()` (`tipRegistry.ts:164`).
    pub session_agent_color_set: bool,
    /// `countConcurrentSessions()` (`tipRegistry.ts:165`).
    pub concurrent_sessions: usize,
    /// `config.optionAsMetaKeyInstalled` (`src/utils/config.ts:273`).
    pub option_as_meta_key_installed: bool,
    /// `config.shiftEnterKeyBindingInstalled` (`src/utils/config.ts:272`).
    pub shift_enter_key_binding_installed: bool,
    /// `shouldOfferTerminalSetup()` (`src/commands/terminalSetup/terminalSetup.ts`).
    pub should_offer_terminal_setup: bool,
    /// `config.memoryUsageCount` (`src/utils/config.ts:301`). Signed because
    /// the predicate is `<= 0` (`tipRegistry.ts:223`), not `== 0`.
    pub memory_usage_count: i64,
    /// `process.env.COLORTERM` is unset (`tipRegistry.ts:237`).
    pub colorterm_unset: bool,
    /// `chalk.level` (`tipRegistry.ts:237`).
    pub chalk_level: u8,
    /// `getPlatform()`.
    pub platform: Platform,
    /// `process.env.CLAUDE_CODE_USE_POWERSHELL_TOOL === undefined`
    /// (`tipRegistry.ts:246`).
    pub powershell_tool_env_unset: bool,
    /// `settings.statusLine === undefined` (`tipRegistry.ts:253`).
    pub status_line_unset: bool,
    /// `config.promptQueueUseCount` (`src/utils/config.ts:372`).
    pub prompt_queue_use_count: u64,
    /// `isSupportedVSCodeTerminal()` (`tipRegistry.ts:286`).
    pub supported_vscode_terminal: bool,
    /// Which IDE the `vscode-command-install` tip checks is installed: the
    /// `switch (env.terminal)` at `tipRegistry.ts:294`.
    pub ide_for_command_install: IdeInstall,
    /// `isVSCodeInstalled()` (`tipRegistry.ts:296`), read only when
    /// [`Self::ide_for_command_install`] says `VSCode`.
    pub vscode_installed: bool,
    /// `isCursorInstalled()` (`tipRegistry.ts:298`).
    pub cursor_installed: bool,
    /// `isWindsurfInstalled()` (`tipRegistry.ts:300`).
    pub windsurf_installed: bool,
    /// `isSupportedTerminal()` (`tipRegistry.ts:311`).
    pub supported_terminal: bool,
    /// `getSortedIdeLockfiles()` non-empty (`tipRegistry.ts:316`).
    pub ide_lockfiles_present: bool,
    /// `detectRunningIDEsCached()` non-empty (`tipRegistry.ts:321`).
    pub running_ides_present: bool,
    /// `config.githubActionSetupCount` truthy (`tipRegistry.ts:330`).
    pub github_action_setup_count: u64,
    /// `config.slackAppInstallCount` truthy (`tipRegistry.ts:336`).
    pub slack_app_install_count: u64,
    /// `env.isSSH()` (`tipRegistry.ts:353`).
    pub is_ssh: bool,
    /// `fileHistoryEnabled()` (`src/utils/fileHistory.ts:63`) — splits the two
    /// `double-esc` tips.
    pub file_history_enabled: bool,
    /// `isCustomTitleEnabled()` (`tipRegistry.ts:389`).
    pub custom_title_enabled: bool,
    /// `getDesktopUpsellConfig().enable_shortcut_tip` (`tipRegistry.ts:452`).
    pub desktop_shortcut_tip_enabled: bool,
    /// `process.arch === 'x64'`, only consulted on Windows (`tipRegistry.ts:455`).
    pub arch_x64: bool,
    /// `getUserSpecifiedModelSetting() === 'opusplan'` (`tipRegistry.ts:483`).
    pub model_setting_opusplan: bool,
    /// `is1PApiCustomer()` — gates all three growthbook nudge tips.
    pub is_1p_api_customer: bool,
    /// `modelSupportsEffort(getMainLoopModel())` (`tipRegistry.ts:530`).
    pub model_supports_effort: bool,
    /// `getSettingsForSource('policySettings')?.effortLevel !== undefined`
    /// (`tipRegistry.ts:531`).
    pub effort_level_policy_set: bool,
    /// `getEffortEnvOverride() !== undefined` (`tipRegistry.ts:534`).
    pub effort_env_override_set: bool,
    /// `getInitialSettings().effortLevel` is `high` or `max`
    /// (`tipRegistry.ts:535-536`).
    pub effort_level_persisted_high: bool,
    /// `isKairosCronEnabled()` (`src/tools/ScheduleCronTool/prompt.ts:36`) — the
    /// one tip in the corpus whose relevance is behind a `feature(...)` macro,
    /// and it is a whole-`feature()` short-circuit to `false`.
    pub kairos_cron_enabled: bool,
    /// `config.hasVisitedPasses` (`src/utils/config.ts:334`).
    pub has_visited_passes: bool,
    /// `checkCachedPassesEligibility().eligible` (`tipRegistry.ts:605`).
    pub passes_eligible: bool,
    /// `shouldShowOverageCreditUpsell()` (`tipRegistry.ts:620`).
    pub overage_credit_upsell: bool,
    /// Growthbook `tengu_tide_elm` (`tipRegistry.ts:538`) — the same flag
    /// [`ContentEnv`] reads for the copy, kept in both structs because relevance
    /// and content are consulted at different times by the caller.
    pub tide_elm: CopyVariant,
    /// Growthbook `tengu_tern_alloy` (`tipRegistry.ts:560`).
    pub tern_alloy: CopyVariant,
    /// Growthbook `tengu_timber_lark` (`tipRegistry.ts:583`).
    pub timber_lark: CopyVariant,

    // --- `isMarketplacePluginRelevant`, tipRegistry.ts:69-93 ---
    /// `OFFICIAL_MARKETPLACE_NAME in loadKnownMarketplacesConfigSafe()`.
    pub official_marketplace_installed: bool,
    /// `isPluginInstalled('<name>@<official>')` for `frontend-design`.
    pub frontend_design_plugin_installed: bool,
    /// …for `vercel`.
    pub vercel_plugin_installed: bool,
    /// `context.bashTools` — command names seen in this session's Bash calls
    /// (`src/screens/REPL.tsx:1567`, `extractBashToolsFromMessages`).
    pub bash_tools: Vec<String>,
    /// `cacheKeys(context.readFileState)` — paths read this session
    /// (`tipRegistry.ts:87`).
    pub read_file_paths: Vec<String>,
}

/// `getPlatform()` (`src/utils/platform.ts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Platform {
    MacOS,
    Windows,
    Linux,
    #[default]
    Other,
}

/// The `switch (env.terminal)` in `vscode-command-install`'s relevance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub enum IdeInstall {
    #[default]
    None,
    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    VSCode,
    Cursor,
    Windsurf,
}

impl IdeInstall {
    /// Whether that editor's CLI is already installed — the `!(await isXInstalled())`
    /// results at `tipRegistry.ts:294-303`.
    pub fn installed(self, f: &RelevanceFacts) -> bool {
        match self {
            Self::None => false,
            Self::VSCode => f.vscode_installed,
            Self::Cursor => f.cursor_installed,
            Self::Windsurf => f.windsurf_installed,
        }
    }
}

/// `src/services/tips/tipRegistry.ts:668-686` — `getRelevantTips`.
///
/// Three branches, in legacy's order:
/// 1. `excludeDefault` with at least one custom tip → the custom tips only, with
///    no relevance and no cooldown filtering at all (`:674`).
/// 2. otherwise every built-in is asked `isRelevant(context)` and then gated on
///    `getSessionsSinceLastShown(id) >= cooldownSessions` (`:680-683`), and the
///    custom tips are appended unfiltered (`:685`).
/// 3. no override → branch 2 with an empty custom list.
///
/// Note the asymmetry that falls out of `:674`: `excludeDefault: true` with
/// `tips: []` is *not* "show nothing" — `customTips.length > 0` fails, so the
/// whole built-in corpus stays. Pinned by [`exclude_default_needs_a_custom_tip`].
pub fn get_relevant_tips<'a>(
    f: &RelevanceFacts,
    history: &BTreeMap<String, u64>,
    override_: Option<&'a SpinnerTipsOverride<'a>>,
) -> Vec<EligibleTip<'a>> {
    let custom = custom_tips(override_);
    if let Some(o) = override_ {
        if o.exclude_default && !custom.is_empty() {
            return custom;
        }
    }

    let mut out: Vec<EligibleTip<'a>> = builtin_tips(f.is_ant)
        .into_iter()
        .filter(|spec| tip_is_relevant(spec.id, f))
        .filter(|spec| {
            sessions_since_last_shown(history, f.num_startups, spec.id)
                >= f64::from(spec.cooldown_sessions)
        })
        .map(|spec| EligibleTip {
            id: Cow::Borrowed(spec.id),
            cooldown_sessions: spec.cooldown_sessions,
        })
        .collect();

    out.extend(custom);
    out
}

/// `src/services/tips/tipScheduler.ts:32-46` — `getTipToShowOnSpinner`, with the
/// settings read hoisted into arguments.
///
/// `spinner_tips_enabled` is legacy's `!== false` test (`:36`), i.e. the tip
/// system is on by default and only an explicit `false` shuts it off; note that
/// `src/components/Spinner.tsx:256` applies the *same* test a second time, to
/// its two time-based context tips, which live outside this module.
///
/// Returns the winner's id; resolve the text with [`tip_content`], then record
/// it the way `recordShownTip` does (`tipScheduler.ts:48`).
pub fn tip_to_show_on_spinner<'a>(
    spinner_tips_enabled: bool,
    f: &RelevanceFacts,
    history: &BTreeMap<String, u64>,
    override_: Option<&'a SpinnerTipsOverride<'a>>,
) -> Option<EligibleTip<'a>> {
    if !spinner_tips_enabled {
        return None;
    }
    let eligible = get_relevant_tips(f, history, override_);
    if eligible.is_empty() {
        return None;
    }
    select_tip_with_longest_time_since_shown(&eligible, history, f.num_startups).cloned()
}

/// `src/services/tips/tipHistory.ts:3-10` / `tipScheduler.ts:48-58` — what
/// recording a shown tip does to history, as a pure update.
///
/// Legacy writes `numStartups` (not a timestamp) and skips the save when the
/// value is unchanged (`tipHistory.ts:7`). A caller holding a config file should
/// only write when this returns `true`, which is the same guard.
pub fn record_tip_shown(
    history: &mut BTreeMap<String, u64>,
    num_startups: u64,
    tip_id: &str,
) -> bool {
    if history.get(tip_id) == Some(&num_startups) {
        return false;
    }
    history.insert(tip_id.to_string(), num_startups);
    true
}

/// The `tip.content(context)` of every tip in the corpus, keyed by id.
///
/// Strings are ported verbatim, including the two U+00B7 separators
/// (`ide-upsell-external-terminal`, `web-app`) and the embedded newlines in the
/// plugin tips. `None` for an unknown id; legacy would have no such tip either,
/// since ids come out of its own tables.
pub fn tip_content(id: &str, e: &ContentEnv) -> Option<String> {
    let s = |t: &str| t.to_string();
    Some(match id {
        // tipRegistry.ts:96-105
        "new-user-warmup" => s(
            "Start with small features or bug fixes, tell Claude to propose a plan, and verify its suggested edits",
        ),
        // :106-120
        "plan-mode-for-complex-tasks" => format!(
            "Use Plan Mode to prepare for a complex request before making changes. Press {} twice to enable.",
            e.cycle_mode_shortcut
        ),
        // :121-142
        "default-permission-mode-config" => {
            s("Use /config to change your default permission mode (including Plan Mode)")
        }
        // :143-157
        "git-worktrees" => s("Use git worktrees to run multiple Claude sessions in parallel."),
        // :158-168
        "color-when-multi-clauding" => s(
            "Running multiple Claude sessions? Use /color and /rename to tell them apart at a glance.",
        ),
        // :169-183
        "terminal-setup" => {
            if e.apple_terminal {
                s(
                    "Run /terminal-setup to enable convenient terminal integration like Option + Enter for new line and more",
                )
            } else {
                s(
                    "Run /terminal-setup to enable convenient terminal integration like Shift + Enter for new line and more",
                )
            }
        }
        // :184-199
        "shift-enter" => {
            if e.apple_terminal {
                s("Press Option+Enter to send a multi-line message")
            } else {
                s("Press Shift+Enter to send a multi-line message")
            }
        }
        // :200-216
        "shift-enter-setup" => {
            if e.apple_terminal {
                s("Run /terminal-setup to enable Option+Enter for new lines")
            } else {
                s("Run /terminal-setup to enable Shift+Enter for new lines")
            }
        }
        // :217-225
        "memory-command" => s("Use /memory to view and manage Claude memory"),
        // :226-231
        "theme-command" => s("Use /theme to change the color theme"),
        // :232-238
        "colorterm-truecolor" => {
            s("Try setting environment variable COLORTERM=truecolor for richer colors")
        }
        // :239-247
        "powershell-tool-env" => {
            s("Set CLAUDE_CODE_USE_POWERSHELL_TOOL=1 to enable the PowerShell tool (preview)")
        }
        // :248-254
        "status-line" => s(
            "Use /statusline to set up a custom status line that will display beneath the input box",
        ),
        // :255-264
        "prompt-queue" => s("Hit Enter to queue up additional messages while Claude is working."),
        // :265-271
        "enter-to-steer-in-relatime" => {
            s("Send messages to Claude while it works to steer Claude in real-time")
        }
        // :272-278
        "todo-list" => s(
            "Ask Claude to create a todo list when working on complex tasks to track progress and remain on track",
        ),
        // :279-305 — `'vscode'` becomes `code`, anything else is interpolated raw
        "vscode-command-install" => {
            let cmd = if e.terminal == "vscode" {
                "code"
            } else {
                &e.terminal
            };
            format!(
                "Open the Command Palette (Cmd+Shift+P) and run \"Shell Command: Install '{cmd}' command in PATH\" to enable IDE integration"
            )
        }
        // :306-324 (U+00B7 separator)
        "ide-upsell-external-terminal" => s("Connect Claude to your IDE \u{b7} /ide"),
        // :325-331
        "install-github-app" => {
            s("Run /install-github-app to tag @claude right from your Github issues and PRs")
        }
        // :332-337
        "install-slack-app" => s("Run /install-slack-app to use Claude in Slack"),
        // :338-347
        "permissions" => {
            s("Use /permissions to pre-approve and pre-deny bash, edit, and MCP tools")
        }
        // :348-354
        "drag-and-drop-images" => {
            s("Did you know you can drag and drop image files into your terminal?")
        }
        // :355-361
        "paste-images-mac" => s("Paste images into Claude Code using control+v (not cmd+v!)"),
        // :362-368
        "double-esc" => s("Double-tap esc to rewind the conversation to a previous point in time"),
        // :369-375
        "double-esc-code-restore" => {
            s("Double-tap esc to rewind the code and/or conversation to a previous point in time")
        }
        // :376-382
        "continue" => s("Run codeness --continue or codeness --resume to resume a conversation"),
        // :383-390
        "rename-conversation" => {
            s("Name your conversations with /rename to find them easily in /resume later")
        }
        // :391-400 — this build's own homes, not the legacy fork's `.codeness`
        "custom-commands" => s(
            "Create skills by adding .md files to .codeness/skills/ in your project or ~/.codeness/skills/ for skills that work in any project",
        ),
        // :401-409
        "shift-tab" => {
            if e.is_ant {
                format!(
                    "Hit {} to cycle between default mode and auto mode",
                    e.cycle_mode_shortcut
                )
            } else {
                format!(
                    "Hit {} to cycle between default mode, auto-accept edit mode, and plan mode",
                    e.cycle_mode_shortcut
                )
            }
        }
        // :410-416
        "image-paste" => format!(
            "Use {} to paste images from your clipboard",
            e.image_paste_shortcut
        ),
        // :417-426
        "custom-agents" => s(
            "Use /agents to optimize specific tasks. Eg. Software Architect, Code Writer, Code Reviewer",
        ),
        // :427-436
        "agent-flag" => {
            s("Use --agent <agent_name> to directly start a conversation with a subagent")
        }
        // :437-443
        "desktop-app" => {
            s("Run Claude Code locally or remotely using the Claude desktop app: clau.de/desktop")
        }
        // :444-458
        "desktop-shortcut" => format!(
            "Continue your session in Claude Code Desktop with {}",
            (e.paint_suggestion)("/desktop")
        ),
        // :459-465 (U+00B7 separator)
        "web-app" => s("Run tasks in the cloud while you keep coding locally \u{b7} clau.de/web"),
        // :466-472
        "mobile-app" => s("/mobile to use Claude Code from the Claude app on your phone"),
        // :473-489
        "opusplan-mode-reminder" => format!(
            "Your default model setting is Opus Plan Mode. Press {} twice to activate Plan Mode and plan with Claude Opus.",
            e.cycle_mode_shortcut
        ),
        // :490-501 — two lines, the second painted
        "frontend-design-plugin" => format!(
            "Working with HTML/CSS? Install the frontend-design plugin:\n{}",
            (e.paint_suggestion)(
                format!("/plugin install frontend-design@{}", e.official_marketplace).as_str()
            )
        ),
        // :502-514
        "vercel-plugin" => format!(
            "Working with Vercel? Install the vercel plugin:\n{}",
            (e.paint_suggestion)(
                format!("/plugin install vercel@{}", e.official_marketplace).as_str()
            )
        ),
        // :515-544
        "effort-high-nudge" => {
            let cmd = (e.paint_suggestion)("/effort high");
            if e.tide_elm == CopyVariant::CopyB {
                format!("Use {cmd} for better one-shot answers. Claude thinks it through first.")
            } else {
                format!("Working on something tricky? {cmd} gives better first answers")
            }
        }
        // :545-566
        "subagent-fanout-nudge" => {
            if e.tern_alloy == CopyVariant::CopyB {
                format!(
                    "For big tasks, tell Claude to {}. They work in parallel and keep your main thread clean.",
                    (e.paint_suggestion)("use subagents")
                )
            } else {
                format!(
                    "Say {} and Claude sends a team. Each one digs deep so nothing gets missed.",
                    (e.paint_suggestion)("\"fan out subagents\"")
                )
            }
        }
        // :567-589
        "loop-command-nudge" => {
            if e.timber_lark == CopyVariant::CopyB {
                format!(
                    "Use {} to run any prompt on a schedule. Set it and forget it.",
                    (e.paint_suggestion)("/loop 5m check the deploy")
                )
            } else {
                format!(
                    "{} runs any prompt on a recurring schedule. Great for monitoring deploys, babysitting PRs, or polling status.",
                    (e.paint_suggestion)("/loop")
                )
            }
        }
        // :590-608 — reward present or not; U+00B7 separators
        "guest-passes" => match &e.guest_pass_reward {
            Some(reward) => format!(
                "Share Claude Code and earn {} of extra usage \u{b7} {}",
                (e.paint_claude)(reward),
                (e.paint_claude)("/passes")
            ),
            None => format!(
                "You have free guest passes to share \u{b7} {}",
                (e.paint_claude)("/passes")
            ),
        },
        // :609-621 — empty content when there is no grant (see `:615`)
        "overage-credit" => match &e.overage_amount {
            Some(amount) => format!(
                "{} \u{b7} third-party apps \u{b7} {}",
                (e.paint_claude)(format!("{amount} in extra usage, on us").as_str()),
                (e.paint_claude)("/extra-usage")
            ),
            None => String::new(),
        },
        // :622-633
        "feedback-command" => s("Use /feedback to help us improve!"),
        // :636-652, the ant-only pair
        "important-claudemd" => {
            s("[ANT-ONLY] Use \"IMPORTANT:\" prefix for must-follow CLAUDE.md rules")
        }
        "skillify" => {
            s("[ANT-ONLY] Use /skillify at the end of a workflow to turn it into a reusable skill")
        }
        _ => return None,
    })
}

/// `tip.content(ctx)` for a custom tip: the configured string, unchanged
/// (`tipRegistry.ts:662`).
#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
pub fn custom_tip_content<'a>(
    override_: &'a SpinnerTipsOverride<'a>,
    index: usize,
) -> Option<&'a str> {
    override_.tips.get(index).map(|t| t.as_ref())
}

/// The per-tip `isRelevant` predicates. Each arm carries the legacy line range
/// of the tip it ports.
///
/// Every one of these is `async` in legacy, and every one of them is a
/// synchronous read of either `getGlobalConfig()`, a settings source, or an env
/// /platform probe — so all of them are expressible as a pure function of
/// [`RelevanceFacts`], which is the point of this module.
pub fn tip_is_relevant(id: &str, f: &RelevanceFacts) -> bool {
    let days_since_plan_use = match f.last_plan_mode_use_ms {
        // (Date.now() - lastPlanModeUse) / 86_400_000, tipRegistry.ts:116
        Some(last) => (f.now_ms as f64 - last as f64) / (1000.0 * 60.0 * 60.0 * 24.0),
        None => f64::INFINITY,
    };
    match id {
        // :101-104
        "new-user-warmup" => f.num_startups < 10,
        // :111-119 — ant is excluded outright, then the 7-day staleness test
        "plan-mode-for-complex-tasks" => !f.is_ant && days_since_plan_use > 7.0,
        // :126-141 — wrapped in try/catch in legacy; failure means `false`
        "default-permission-mode-config" => {
            f.last_plan_mode_use_ms.is_some() && !f.default_permission_mode_set
        }
        // :148-156
        "git-worktrees" => f.worktree_count <= 1 && f.num_startups > 50,
        // :163-167
        "color-when-multi-clauding" => !f.session_agent_color_set && f.concurrent_sessions >= 2,
        // :176-182
        "terminal-setup" => {
            if f.apple_terminal {
                !f.option_as_meta_key_installed
            } else {
                !f.shift_enter_key_binding_installed
            }
        }
        // :191-198
        "shift-enter" => {
            let installed = if f.apple_terminal {
                f.option_as_meta_key_installed
            } else {
                f.shift_enter_key_binding_installed
            };
            installed && f.num_startups > 3
        }
        // :207-215
        "shift-enter-setup" => {
            f.should_offer_terminal_setup
                && !(if f.apple_terminal {
                    f.option_as_meta_key_installed
                } else {
                    f.shift_enter_key_binding_installed
                })
        }
        // :221-224
        "memory-command" => f.memory_usage_count <= 0,
        // :230
        "theme-command" => true,
        // :237 — `!process.env.COLORTERM && chalk.level < 3`
        "colorterm-truecolor" => f.colorterm_unset && f.chalk_level < 3,
        // :244-247
        "powershell-tool-env" => f.platform == Platform::Windows && f.powershell_tool_env_unset,
        // :253
        "status-line" => f.status_line_unset,
        // :260-263
        "prompt-queue" => f.prompt_queue_use_count <= 3,
        // :270
        "enter-to-steer-in-relatime" => true,
        // :277
        "todo-list" => true,
        // :284-304
        "vscode-command-install" => {
            f.supported_vscode_terminal
                && f.platform == Platform::MacOS
                && !f.ide_for_command_install.installed(f)
        }
        // :310-323
        "ide-upsell-external-terminal" => {
            !f.supported_terminal && !f.ide_lockfiles_present && f.running_ides_present
        }
        // :330 — `!getGlobalConfig().githubActionSetupCount`
        "install-github-app" => f.github_action_setup_count == 0,
        // :336
        "install-slack-app" => f.slack_app_install_count == 0,
        // :343-346
        "permissions" => f.num_startups > 10,
        // :353
        "drag-and-drop-images" => !f.is_ssh,
        // :360
        "paste-images-mac" => f.platform == Platform::MacOS,
        // :367
        "double-esc" => !f.file_history_enabled,
        // :374
        "double-esc-code-restore" => f.file_history_enabled,
        // :381
        "continue" => true,
        // :388-389
        "rename-conversation" => f.custom_title_enabled && f.num_startups > 10,
        // :396-399
        "custom-commands" => f.num_startups > 10,
        // :408
        "shift-tab" => true,
        // :415
        "image-paste" => true,
        // :422-425
        "custom-agents" => f.num_startups > 5,
        // :432-435
        "agent-flag" => f.num_startups > 5,
        // :442
        "desktop-app" => f.platform != Platform::Linux,
        // :451-457 — darwin, or win32 on x64
        "desktop-shortcut" => {
            f.desktop_shortcut_tip_enabled
                && (f.platform == Platform::MacOS
                    || (f.platform == Platform::Windows && f.arch_x64))
        }
        // :464
        "web-app" => true,
        // :471
        "mobile-app" => true,
        // :478-488
        "opusplan-mode-reminder" => {
            !f.is_ant && f.model_setting_opusplan && days_since_plan_use > 3.0
        }
        // :497-500
        "frontend-design-plugin" => is_marketplace_plugin_relevant(
            f,
            f.frontend_design_plugin_installed,
            Signal::FilePathHtmlCss,
            &[],
        ),
        // :509-513
        "vercel-plugin" => is_marketplace_plugin_relevant(
            f,
            f.vercel_plugin_installed,
            Signal::FilePathVercelJson,
            &["vercel"],
        ),
        // :528-543 — five short-circuits then the growthbook flag
        "effort-high-nudge" => {
            f.is_1p_api_customer
                && f.model_supports_effort
                && !f.effort_level_policy_set
                && !f.effort_env_override_set
                && !f.effort_level_persisted_high
                && f.tide_elm != CopyVariant::Off
        }
        // :557-565
        "subagent-fanout-nudge" => f.is_1p_api_customer && f.tern_alloy != CopyVariant::Off,
        // :579-588 — the only arm that needs a `feature(...)` gate, and in this
        // checkout `isKairosCronEnabled()` returns false because its
        // `feature('AGENT_TRIGGERS')` is off (prompt.ts:36-44).
        "loop-command-nudge" => {
            f.is_1p_api_customer && f.kairos_cron_enabled && f.timber_lark != CopyVariant::Off
        }
        // :600-607
        "guest-passes" => !f.has_visited_passes && f.passes_eligible,
        // :620
        "overage-credit" => f.overage_credit_upsell,
        // :626-632
        "feedback-command" => !f.is_ant && f.num_startups > 5,
        // :643, :650 — both unconditionally relevant, only ever in the ant list
        "important-claudemd" | "skillify" => true,
        // A custom tip is `async () => true` (tipRegistry.ts:664); anything else
        // is not in the corpus.
        _ => id.starts_with("custom-tip-"),
    }
}

/// `tipRegistry.ts:69-93` — `isMarketplacePluginRelevant`, with the two regexes
/// from `:499` and `:511` spelled out as string tests.
///
/// Legacy's checks are `/\.(html|css|htm)$/i` and
/// `/(?:^|[/\\])vercel\.json$/i` over `cacheKeys(readFileState)`, plus a
/// `bashTools.has(cmd)` over the CLI list. Both fire only when the official
/// marketplace is installed and *this* plugin is not.
fn is_marketplace_plugin_relevant(
    f: &RelevanceFacts,
    plugin_installed: bool,
    path_signal: Signal,
    cli: &[&str],
) -> bool {
    if !f.official_marketplace_installed || plugin_installed {
        return false;
    }
    // `if (signals.cli && bashTools?.size)` — an empty CLI set never matches,
    // and `frontend-design` has no CLI signal at all.
    if !cli.is_empty() && !f.bash_tools.is_empty() {
        if cli.iter().any(|cmd| f.bash_tools.iter().any(|t| t == cmd)) {
            return true;
        }
    }
    if !f.read_file_paths.is_empty() {
        if f.read_file_paths.iter().any(|p| path_signal.matches(p)) {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Signal {
    /// `/\.(html|css|htm)$/i`
    FilePathHtmlCss,
    /// `/(?:^|[/\\])vercel\.json$/i`
    FilePathVercelJson,
}

impl Signal {
    fn matches(self, path: &str) -> bool {
        let lower = path.to_ascii_lowercase();
        match self {
            Self::FilePathHtmlCss => {
                lower.ends_with(".html") || lower.ends_with(".css") || lower.ends_with(".htm")
            }
            Self::FilePathVercelJson => match lower.strip_suffix("vercel.json") {
                // `(?:^|[/\\])` — the basename must start the string or follow a slash.
                None => false,
                Some(prefix) => {
                    prefix.is_empty() || prefix.ends_with('/') || prefix.ends_with('\\')
                }
            },
        }
    }
}























































































































































































































































































































































































































































































































































































































































































 
