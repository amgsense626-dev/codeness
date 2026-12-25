//! Sandbox host probing, `/sandbox` command surface, and `/doctor` sandbox section.
//!
//! Extracted from `rust/commands.rs` so the sandbox UI/status/doctor helpers
//! live in a focused module while `crate::commands` re-exports the exact same
//! public API.
//!
//! Port of `src/commands/sandbox-toggle/sandbox-toggle.tsx:10-82` (the command
//! body) and `src/components/sandbox/SandboxDoctorSection.tsx:5-39` (the
//! `/doctor` section) on top of `rust/sandbox.rs`. Settings writes target the
//! local settings source, exactly where the legacy adapter's
//! `setSandboxSettings`/`addToExcludedCommands` write
//! (`updateSettingsForSource('localSettings', …)`,
//! `src/utils/sandbox/sandbox-adapter.ts:679-690, 864-871`).

use anyhow::{Result, bail};

use super::SlashState;

/// Host facts the sandbox surfaces read, mirroring `getPlatform()`
/// (`src/utils/platform.ts:11-49`), `getWslVersion()` (`src/utils/platform.ts:51-79`),
/// and `SandboxManager.isSupportedPlatform()` / `checkDependencies()`
/// (`@anthropic-ai/sandbox-runtime dist/sandbox/sandbox-manager.js:266-301`, read
/// through `src/utils/sandbox/sandbox-adapter.ts:451-493`).
#[derive(Clone, Debug)]
pub struct SandboxHost {
    /// Legacy `getPlatform()`: `windows` on Windows, `wsl` for Linux under a
    /// Microsoft kernel, else `linux`/`macos`/`unknown`.
    pub platform: crate::sandbox::Platform,
    /// `isSupportedPlatform()`: macOS, plain Linux and WSL2 are supported;
    /// WSL1, Windows and unknown platforms are not.
    pub supported_platform: bool,
    /// `checkDependencies()`: `errors` block sandboxing, `warnings` degrade it.
    pub dependency_check: crate::sandbox::SandboxDependencyCheck,
}

impl SandboxHost {
    /// The real host answer for the machine this binary runs on — never a
    /// guess. On Windows this reports `windows` and unsupported, which is what
    /// legacy `shouldUseSandbox` then resolves to `false`.
    pub fn detect() -> Self {
        let platform = sandbox_host_platform();
        let supported_platform = sandbox_supported_platform(platform);
        Self {
            platform,
            supported_platform,
            dependency_check: sandbox_check_dependencies(platform, supported_platform),
        }
    }
}

/// Windows-only build: the host is always Windows.
pub fn sandbox_host_platform() -> crate::sandbox::Platform {
    crate::sandbox::Platform::Windows
}

/// `isSupportedPlatform()` on the Windows-only build: Windows native is
/// not a sandboxable platform (legacy's `sandbox_runtime` is mac/linux
/// only), so this is always false.
pub fn sandbox_supported_platform(_platform: crate::sandbox::Platform) -> bool {
    false
}

/// Legacy `/sandbox` `isHidden` on this build
/// (`src/commands/sandbox-toggle/index.ts:39-44`):
/// `!SandboxManager.isSupportedPlatform() || !SandboxManager.isPlatformInEnabledList()`.
///
/// Both inputs are build constants here: [`sandbox_host_platform`] is always
/// `Windows` and [`sandbox_supported_platform`] always `false`, so the first
/// term decides and the answer is constant `true`. That is why the registry may
/// treat this one runtime getter as a fixed display filter (see
/// [`crate::command_registry::is_legacy_hidden`]) without contradicting its rule
/// about per-host/per-session getters.
///
/// `isHidden` filters display only: legacy's dispatcher resolves against the
/// unfiltered command array (`src/commands.ts:696-727`), so `/sandbox` stays
/// registered, callable and on the SDK `slash_commands` wire.
///
/// The `enabledPlatforms` term is unreachable while platform support is a build
/// constant. Whoever adds the first supported backend must add it here (it reads
/// the merged settings, as `isPlatformInEnabledList` does) and revisit this
/// constant in the same change.
pub(crate) fn sandbox_command_hidden() -> bool {
    !sandbox_supported_platform(sandbox_host_platform())
}

/// `checkDependencies()` on the Windows-only build: `supported_platform`
/// is always false on Windows, so this always reports the single
/// `Unsupported platform` error. The rg/bwrap/socat probing for supported
/// hosts was deleted with the macOS/Linux sandbox code it served.
pub fn sandbox_check_dependencies(
    _platform: crate::sandbox::Platform,
    supported_platform: bool,
) -> crate::sandbox::SandboxDependencyCheck {
    let _ = supported_platform;
    crate::sandbox::SandboxDependencyCheck {
        errors: vec!["Unsupported platform".to_owned()],
        warnings: Vec::new(),
    }
}

/// The settings views the sandbox surfaces read: the merged chain
/// (`getSettings_DEPRECATED()`), the local source
/// (`getSettingsForSource('localSettings')`, the write target) and the two
/// lock sources of `areSandboxSettingsLockedByPolicy`
/// (`src/utils/sandbox/sandbox-adapter.ts:679-690, 835-837, 519-526`).
pub(super) struct SandboxSettingsViews {
    pub(super) merged: crate::sandbox::SettingsView,
    local: Option<crate::sandbox::SettingsView>,
    flag: Option<crate::sandbox::SettingsView>,
    policy: Option<crate::sandbox::SettingsView>,
    /// Which settings documents this load REFUSED, carried out of the loader
    /// rather than thrown away with `.settings`.
    ///
    /// They are CARRIED HERE and NOT PRINTED, because [`SandboxSettingsViews::read`]
    /// is not one surface but four: `doctor_details`, `sandbox_text_in`
    /// (`/sandbox`), `sandbox_description` (the `/help` and `completion`
    /// descriptions), and the session-start command catalog. Each user-facing
    /// caller that wants the news asks for it via
    /// [`report_sandbox_settings_refusals`].
    errors: Vec<crate::config::ValidationError>,
}

impl SandboxSettingsViews {
    pub(super) fn read(paths: &crate::config::SettingsPaths) -> Self {
        // Remote/MDM/HKCU policy sources are not loaded on the slash surface;
        // the managed settings file is still read through the policy source.
        let policy_sources = crate::config::PolicySources::default();
        let loaded = crate::config::load_settings_with_errors(
            paths,
            &crate::config::SettingSource::ALL,
            &policy_sources,
            None,
        );
        Self {
            merged: crate::sandbox::SettingsView::new(loaded.settings),
            errors: loaded.errors,
            local: crate::config::settings_for_source(
                paths,
                crate::config::SettingSource::Local,
                &policy_sources,
            )
            .map(crate::sandbox::SettingsView::new),
            flag: crate::config::settings_for_source(
                paths,
                crate::config::SettingSource::Flag,
                &policy_sources,
            )
            .map(crate::sandbox::SettingsView::new),
            policy: crate::config::settings_for_source(
                paths,
                crate::config::SettingSource::Policy,
                &policy_sources,
            )
            .map(crate::sandbox::SettingsView::new),
        }
    }
}

/// Say on stderr which settings documents the sandbox view load refused.
///
/// A deliberate no-op on every surface but `doctor_details`.
/// `report_settings_errors` deduplicates per distinct set of lines.
pub(super) fn report_sandbox_settings_refusals(views: &SandboxSettingsViews) {
    if views.errors.is_empty() {
        return;
    }
    crate::config::report_settings_errors(&crate::config::SettingsWithErrors {
        // The document is already in `views.merged`; only the refusals are news,
        // and `report_settings_errors` reads `.errors` alone.
        settings: serde_json::Value::Null,
        errors: views.errors.clone(),
    });
}

/// All-default views, used when the settings chain cannot even be located.
fn sandbox_default_views() -> SandboxSettingsViews {
    SandboxSettingsViews {
        merged: crate::sandbox::SettingsView::new(serde_json::json!({})),
        local: None,
        flag: None,
        policy: None,
        errors: Vec::new(),
    }
}

/// `figures` glyphs, the values of the `tick`, `warning` and `circle` entries
/// the legacy description getter uses.
const SANDBOX_ICON_TICK: &str = "\u{2714}";
const SANDBOX_ICON_WARNING: &str = "\u{26A0}";
const SANDBOX_ICON_CIRCLE: &str = "\u{25EF}";

/// `SandboxManager.isSandboxingEnabled()` as a boolean, with the real
/// `supported_platform` and dependency results fed into the `rust/sandbox.rs`
/// port.
///
/// THIS IS NOT THE ANSWER THE EXECUTOR GIVES. Pair every use of it with
/// [`sandbox_session_wraps`] before anything is claimed to the user.
fn sandbox_is_effectively_enabled(views: &SandboxSettingsViews, host: &SandboxHost) -> bool {
    crate::sandbox::js_truthy(&crate::sandbox::is_sandboxing_enabled(
        &views.merged,
        host.supported_platform,
        &host.dependency_check,
        Some(&views.merged),
        host.platform,
    ))
}

/// Whether this process's installed sandbox gate will actually wrap a command.
fn sandbox_session_wraps() -> bool {
    crate::tools::shell_tools::sandbox_gate_settings()
        .is_some_and(|settings| settings.sandboxing_enabled)
}

/// `SandboxManager.isAutoAllowBashIfSandboxedEnabled()`.
fn sandbox_auto_allow_enabled(views: &SandboxSettingsViews) -> bool {
    crate::sandbox::js_truthy(&crate::sandbox::is_auto_allow_bash_if_sandboxed_enabled(
        &views.merged,
    ))
}

/// Effective sandbox auto-allow for Bash: `true` only when sandboxing is
/// effectively enabled on a supported host AND `autoAllowBashIfSandboxed` is
/// truthy. Always `false` on Windows (`supported_platform == false`).
pub(super) fn sandbox_effective_auto_allow(
    views: &SandboxSettingsViews,
    host: &SandboxHost,
) -> bool {
    crate::sandbox::is_sandbox_auto_allow_effective(
        &views.merged,
        host.supported_platform,
        &host.dependency_check,
        Some(&views.merged),
        host.platform,
    )
}

/// The legacy `/sandbox` description getter
/// (`src/commands/sandbox-toggle/index.ts:7-37`), kept truthful when the host
/// cannot enforce sandboxing (unsupported platform such as Windows, or missing
/// sandbox runtime).
fn sandbox_status_line(views: &SandboxSettingsViews, host: &SandboxHost) -> String {
    sandbox_status_line_enforced(views, host, sandbox_session_wraps())
}

/// The status line with the enforcement answer supplied rather than read from
/// the process-global gate, so both states are assertable without installing a
/// `true` gate that a concurrently running `execute` test could see.
fn sandbox_status_line_enforced(
    views: &SandboxSettingsViews,
    host: &SandboxHost,
    enforced: bool,
) -> String {
    let requested_in_settings =
        crate::sandbox::js_truthy(&crate::sandbox::get_sandbox_enabled_setting(&views.merged));
    let configured = sandbox_is_effectively_enabled(views, host);
    let auto_allow = sandbox_auto_allow_enabled(views);
    let allow_unsandboxed = crate::sandbox::js_truthy(
        &crate::sandbox::are_unsandboxed_commands_allowed(&views.merged),
    );
    let locked = crate::sandbox::are_sandbox_settings_locked_by_policy(
        views.flag.as_ref(),
        views.policy.as_ref(),
    );
    let unsupported_requested = !host.supported_platform && requested_in_settings;
    // `unsupported_requested` and `configured && !enforced` are both security
    // mismatches where settings ask for a sandbox that cannot run, so neither
    // may render a neutral circle or tick: both get the ⚠ warning glyph.
    let icon = if !host.dependency_check.errors.is_empty()
        || unsupported_requested
        || (configured && !enforced)
    {
        SANDBOX_ICON_WARNING
    } else if configured {
        SANDBOX_ICON_TICK
    } else {
        SANDBOX_ICON_CIRCLE
    };
    let mut status = if unsupported_requested {
        "sandbox unavailable on Windows (no OS sandbox \u{2014} commands run unsandboxed)"
            .to_owned()
    } else if configured {
        let mut s = if auto_allow {
            "sandbox enabled (auto-allow)".to_owned()
        } else {
            "sandbox enabled".to_owned()
        };
        if allow_unsandboxed {
            s.push_str(", fallback allowed");
        }
        if !enforced {
            // The clause a reader must not be able to skim past: the settings
            // ask for a sandbox, this session is not running one, so neither
            // the network nor the filesystem restrictions apply.
            s.push_str(", NOT ENFORCED (no sandbox runtime \u{2014} commands run direct)");
        }
        s
    } else {
        "sandbox disabled".to_owned()
    };
    if locked {
        status.push_str(" (managed)");
    }
    format!("{icon} {status} (\u{23CE} to configure)")
}

/// The `(mode, label)` pairs of the legacy mode menu
/// (`src/components/sandbox/SandboxSettings.tsx:61-96`), verbatim.
fn sandbox_mode_labels() -> [(&'static str, &'static str); 3] {
    [
        ("auto-allow", "Sandbox BashTool, with auto-allow"),
        ("regular", "Sandbox BashTool, with regular permissions"),
        ("disabled", "No Sandbox"),
    ]
}

/// The non-interactive form of the legacy `<SandboxSettings>` menu: the status
/// line plus the same option labels, with the current mode marked.
fn sandbox_menu_text(views: &SandboxSettingsViews, host: &SandboxHost) -> String {
    sandbox_menu_text_enforced(views, host, sandbox_session_wraps())
}

fn sandbox_menu_text_enforced(
    views: &SandboxSettingsViews,
    host: &SandboxHost,
    enforced: bool,
) -> String {
    let enabled = sandbox_is_effectively_enabled(views, host);
    let current = if !enabled {
        "disabled"
    } else if sandbox_auto_allow_enabled(views) {
        "auto-allow"
    } else {
        "regular"
    };
    let mut lines = vec![
        sandbox_status_line_enforced(views, host, enforced),
        "Available modes:".to_owned(),
    ];
    for (mode, label) in sandbox_mode_labels() {
        lines.push(format!(
            "  {mode} — {label}{}",
            if mode == current { " (current)" } else { "" }
        ));
    }
    lines.push(
        "Use `/sandbox auto-allow|regular|disabled` to change the mode, or `/sandbox exclude \
         \"command pattern\"` to exclude a command."
            .to_owned(),
    );
    lines.join("\n")
}

/// `SandboxManager.setSandboxSettings` (`sandbox-adapter.ts:669-691`) plus the
/// menu confirmation texts (`SandboxSettings.tsx:119-137`), verbatim.
fn sandbox_apply_mode(
    paths: &crate::config::SettingsPaths,
    views: &SandboxSettingsViews,
    mode: &str,
) -> Result<String> {
    let (enabled, auto_allow, confirmation) = match mode {
        "auto-allow" => (
            true,
            true,
            "\u{2713} Sandbox enabled with auto-allow for bash commands",
        ),
        "regular" => (
            true,
            false,
            "\u{2713} Sandbox enabled with regular bash permissions",
        ),
        "disabled" => (false, false, "\u{25CB} Sandbox disabled"),
        other => bail!("unknown sandbox mode {other}"),
    };
    let existing_sandbox = views
        .local
        .as_ref()
        .and_then(|settings| settings.get(&["sandbox"]));
    let merged = crate::sandbox::merge_sandbox_settings(
        existing_sandbox,
        &crate::sandbox::SandboxSettingsOptions {
            enabled: Some(enabled),
            auto_allow_bash_if_sandboxed: Some(auto_allow),
            allow_unsandboxed_commands: None,
        },
    );
    crate::config::update_settings_for_source(
        paths,
        crate::config::SettingSource::Local,
        &serde_json::json!({ "sandbox": merged }),
    )?;
    Ok(confirmation.to_owned())
}

/// `commandPattern.replace(/^["']|["']$/g, '')`: one leading and one trailing
/// quote come off (`sandbox-toggle.tsx:61`).
fn sandbox_strip_quotes(value: &str) -> String {
    let mut text = value;
    if let Some(rest) = text.strip_prefix(['"', '\'']) {
        text = rest;
    }
    if let Some(rest) = text.strip_suffix(['"', '\'']) {
        text = rest;
    }
    text.to_owned()
}

/// The local settings path made relative to the working directory, with the
/// host separator (Node `relative(cwd, …)`); the `.codeness` literal is the
/// fallback for a missing path (`sandbox-toggle.tsx:67-68`).
fn sandbox_local_settings_relative(paths: &crate::config::SettingsPaths) -> String {
    let relative = paths
        .project_settings_file(crate::config::SettingSource::Local)
        .and_then(|file| {
            file.strip_prefix(&paths.cwd)
                .ok()
                .map(|relative| relative.to_string_lossy().into_owned())
        });
    match relative {
        Some(relative) if !relative.is_empty() => relative,
        _ => ".codeness/settings.local.json".replace('/', std::path::MAIN_SEPARATOR_STR),
    }
}

/// `addToExcludedCommands` (`sandbox-adapter.ts:828-874`) through the rust port,
/// then the legacy confirmation with the settings path made relative
/// (`sandbox-toggle.tsx:51-70`).
fn sandbox_exclude_command(
    paths: &crate::config::SettingsPaths,
    views: &SandboxSettingsViews,
    command_pattern: &str,
) -> Result<String> {
    let clean_pattern = sandbox_strip_quotes(command_pattern);
    let existing = views
        .local
        .as_ref()
        .map(crate::sandbox::SettingsView::as_value);
    let result = crate::sandbox::add_to_excluded_commands(&clean_pattern, None, existing);
    if let Some(updated_sandbox) = result.updated_sandbox_settings {
        crate::config::update_settings_for_source(
            paths,
            crate::config::SettingSource::Local,
            &serde_json::json!({ "sandbox": updated_sandbox }),
        )?;
    }
    Ok(format!(
        "Added \"{clean_pattern}\" to excluded commands in {}",
        sandbox_local_settings_relative(paths)
    ))
}

/// Windows-only build: sandboxing is unsupported on Windows, so this is
/// the only message.
fn sandbox_unsupported_platform_message(_platform: crate::sandbox::Platform) -> String {
    "Error: Sandboxing is currently only supported on macOS, Linux, and WSL2.".to_owned()
}

/// `/sandbox [auto-allow|regular|disabled|exclude "command pattern"]` — port
/// of `src/commands/sandbox-toggle/sandbox-toggle.tsx:10-82`.
pub fn sandbox_text(state: &SlashState, args: &str) -> Result<String> {
    sandbox_text_with_host(state, &SandboxHost::detect(), args)
}

/// Same, with the host facts supplied (tests, callers that already probed).
pub fn sandbox_text_with_host(
    state: &SlashState,
    host: &SandboxHost,
    args: &str,
) -> Result<String> {
    sandbox_text_in(&state.settings(), host, args)
}

/// Same, with the settings paths supplied.
pub fn sandbox_text_in(
    paths: &crate::config::SettingsPaths,
    host: &SandboxHost,
    args: &str,
) -> Result<String> {
    // sandbox-toggle.tsx:14-20. Checked before the settings chain is read; the
    // legacy command returns the same message before touching anything.
    if !host.supported_platform {
        return Ok(sandbox_unsupported_platform_message(host.platform));
    }
    let views = SandboxSettingsViews::read(paths);
    // sandbox-toggle.tsx:26-30 (undocumented `sandbox.enabledPlatforms`).
    if !crate::sandbox::is_platform_in_enabled_list(Some(&views.merged), host.platform) {
        return Ok(format!(
            "Error: Sandboxing is disabled for this platform ({}) via the enabledPlatforms setting.",
            host.platform.as_str()
        ));
    }
    // sandbox-toggle.tsx:33-37.
    if crate::sandbox::are_sandbox_settings_locked_by_policy(
        views.flag.as_ref(),
        views.policy.as_ref(),
    ) {
        return Ok(
            "Error: Sandbox settings are overridden by a higher-priority configuration and \
             cannot be changed locally."
                .to_owned(),
        );
    }
    let trimmed = crate::sandbox::js_trim(args);
    if trimmed.is_empty() {
        // Legacy shows `<SandboxSettings …/>` here; this CLI prints the same
        // status line and mode labels instead.
        return Ok(sandbox_menu_text(&views, host));
    }
    let subcommand = trimmed.split(' ').next().unwrap_or_default();
    match subcommand {
        "exclude" => {
            let rest: String = trimmed.chars().skip("exclude ".chars().count()).collect();
            let command_pattern = crate::sandbox::js_trim(&rest);
            if command_pattern.is_empty() {
                return Ok(
                    "Error: Please provide a command pattern to exclude (e.g., /sandbox exclude \
                     \"npm run test:*\")"
                        .to_owned(),
                );
            }
            sandbox_exclude_command(paths, &views, command_pattern)
        }
        "auto-allow" | "regular" | "disabled" => sandbox_apply_mode(paths, &views, subcommand),
        // The legacy list is `Available subcommand: exclude`; the Rust CLI also
        // takes the three menu modes, so the list names them.
        other => Ok(format!(
            "Error: Unknown subcommand \"{other}\". Available subcommands: auto-allow, regular, \
             disabled, exclude"
        )),
    }
}

/// The `/sandbox` entry shown by `/help` and the suggestion list: the legacy
/// dynamic description getter evaluated against the real host and settings.
pub fn sandbox_description() -> String {
    let host = SandboxHost::detect();
    let views = crate::config::SettingsPaths::resolve()
        .map(|paths| SandboxSettingsViews::read(&paths))
        .unwrap_or_else(|_| sandbox_default_views());
    sandbox_status_line(&views, &host)
}

/// `SandboxDoctorSection` (`src/components/sandbox/SandboxDoctorSection.tsx:5-39`)
/// as the plain-text block `/doctor` prints.
///
/// Returns `None` when sandbox is not enabled in settings or when a supported
/// platform has a clean dependency check. On unsupported platforms (Windows),
/// when `sandbox.enabled` is configured `true`, this returns an explicit
/// warning section rather than silently returning `None`, making clear that
/// OS-level sandboxing is unavailable and tool permissions do not replace OS
/// isolation.
pub fn sandbox_doctor_section(
    supported_platform: bool,
    sandbox_enabled_in_settings: bool,
    dependency_check: &crate::sandbox::SandboxDependencyCheck,
) -> Option<String> {
    if !sandbox_enabled_in_settings {
        return None;
    }
    if !supported_platform {
        let mut lines = vec![
            "Sandbox".to_owned(),
            "└ Status: Unavailable on Windows (no OS-level sandbox)".to_owned(),
            "└ Warning: sandbox.enabled is true, but OS-level sandboxing is unavailable on Windows; commands run WITHOUT OS sandbox isolation.".to_owned(),
            "└ Tool permissions do not replace OS-level isolation.".to_owned(),
        ];
        for error in &dependency_check.errors {
            if !error.eq_ignore_ascii_case("Unsupported platform") {
                lines.push(format!("└ {error}"));
            }
        }
        lines.extend(
            dependency_check
                .warnings
                .iter()
                .map(|warning| format!("└ {warning}")),
        );
        return Some(format!("{}\n", lines.join("\n")));
    }
    let has_errors = !dependency_check.errors.is_empty();
    let has_warnings = !dependency_check.warnings.is_empty();
    if !has_errors && !has_warnings {
        return None;
    }
    let status = if has_errors {
        "Missing dependencies"
    } else {
        "Available (with warnings)"
    };
    let mut lines = vec!["Sandbox".to_owned(), format!("└ Status: {status}")];
    lines.extend(
        dependency_check
            .errors
            .iter()
            .map(|error| format!("└ {error}")),
    );
    lines.extend(
        dependency_check
            .warnings
            .iter()
            .map(|warning| format!("└ {warning}")),
    );
    if has_errors {
        lines.push("└ Run /sandbox for install instructions".to_owned());
    }
    Some(format!("{}\n", lines.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::{Platform, SandboxDependencyCheck, SettingsView};

    fn views_with(merged: serde_json::Value) -> SandboxSettingsViews {
        SandboxSettingsViews {
            merged: SettingsView::new(merged),
            local: None,
            flag: None,
            policy: None,
            errors: Vec::new(),
        }
    }

    fn windows_host() -> SandboxHost {
        SandboxHost::detect()
    }

    #[test]
    fn doctor_section_warns_on_windows_when_sandbox_enabled_in_settings() {
        let host = windows_host();
        assert!(!host.supported_platform);

        let section = sandbox_doctor_section(host.supported_platform, true, &host.dependency_check)
            .expect("Windows with sandbox.enabled=true must not silently return None");

        assert!(section.starts_with("Sandbox\n"));
        assert!(section.contains("Unavailable on Windows"));
        assert!(section.contains("OS-level sandboxing is unavailable on Windows"));
        assert!(section.contains("Tool permissions do not replace OS-level isolation"));
    }

    #[test]
    fn doctor_section_is_none_when_sandbox_disabled_in_settings() {
        let host = windows_host();
        assert_eq!(
            sandbox_doctor_section(host.supported_platform, false, &host.dependency_check),
            None
        );
        assert_eq!(
            sandbox_doctor_section(true, false, &SandboxDependencyCheck::default()),
            None
        );
    }

    #[test]
    fn doctor_section_preserves_supported_platform_dependency_reporting() {
        let clean = SandboxDependencyCheck::default();
        assert_eq!(sandbox_doctor_section(true, true, &clean), None);

        let warn_only = SandboxDependencyCheck {
            errors: Vec::new(),
            warnings: vec!["optional helper missing".to_owned()],
        };
        let warn_section =
            sandbox_doctor_section(true, true, &warn_only).expect("warning section expected");
        assert!(warn_section.contains("Available (with warnings)"));
        assert!(warn_section.contains("optional helper missing"));
        assert!(!warn_section.contains("Run /sandbox for install instructions"));

        let missing = SandboxDependencyCheck {
            errors: vec!["bwrap not found".to_owned()],
            warnings: Vec::new(),
        };
        let err_section =
            sandbox_doctor_section(true, true, &missing).expect("error section expected");
        assert!(err_section.contains("Missing dependencies"));
        assert!(err_section.contains("bwrap not found"));
        assert!(err_section.contains("Run /sandbox for install instructions"));
    }

    #[test]
    fn status_line_warns_explicitly_on_windows_when_sandbox_enabled() {
        let views = views_with(serde_json::json!({
            "sandbox": {
                "enabled": true,
                "autoAllowBashIfSandboxed": true
            }
        }));
        // Even if dependency errors were empty or `enforced` were passed true,
        // an unsupported platform with sandbox.enabled=true must warn explicitly.
        let hosts = [
            windows_host(),
            SandboxHost {
                platform: Platform::Windows,
                supported_platform: false,
                dependency_check: SandboxDependencyCheck::default(),
            },
        ];
        for host in hosts {
            for enforced in [false, true] {
                let line = sandbox_status_line_enforced(&views, &host, enforced);
                assert!(
                    line.starts_with(SANDBOX_ICON_WARNING),
                    "expected warning glyph, got: {line}"
                );
                assert!(
                    line.contains("unavailable on Windows"),
                    "expected explicit Windows unavailability warning, got: {line}"
                );
                assert!(
                    line.contains("no OS sandbox"),
                    "expected explicit no OS sandbox notice, got: {line}"
                );
                assert!(
                    !line.contains("sandbox disabled"),
                    "must not downgrade configured-on-Windows to bare disabled: {line}"
                );
                assert!(
                    !line.contains("sandbox enabled"),
                    "must never claim sandbox enabled on Windows: {line}"
                );
            }
        }
    }

    #[test]
    fn status_line_appends_managed_when_locked_on_windows() {
        let mut views = views_with(serde_json::json!({
            "sandbox": { "enabled": true }
        }));
        views.policy = Some(SettingsView::new(serde_json::json!({
            "sandbox": { "enabled": true }
        })));
        let line = sandbox_status_line_enforced(&views, &windows_host(), false);
        assert!(line.starts_with(SANDBOX_ICON_WARNING));
        assert!(line.contains("unavailable on Windows"));
        assert!(line.contains("(managed)"));
    }

    #[test]
    fn status_line_stays_disabled_on_windows_when_sandbox_not_configured() {
        let views = views_with(serde_json::json!({}));
        let line = sandbox_status_line_enforced(&views, &windows_host(), false);
        assert!(line.contains("sandbox disabled"), "got: {line}");
        assert!(!line.contains("sandbox enabled"), "got: {line}");
    }

    #[test]
    fn status_line_preserves_supported_platform_enforced_and_unenforced_states() {
        let views = views_with(serde_json::json!({
            "sandbox": {
                "enabled": true,
                "autoAllowBashIfSandboxed": true
            }
        }));
        let supported_host = SandboxHost {
            platform: Platform::Windows,
            supported_platform: true,
            dependency_check: SandboxDependencyCheck::default(),
        };

        let unenforced = sandbox_status_line_enforced(&views, &supported_host, false);
        assert!(unenforced.starts_with(SANDBOX_ICON_WARNING));
        assert!(unenforced.contains("NOT ENFORCED"));

        let enforced = sandbox_status_line_enforced(&views, &supported_host, true);
        assert!(enforced.starts_with(SANDBOX_ICON_TICK));
        assert!(enforced.contains("sandbox enabled (auto-allow)"));
        assert!(!enforced.contains("NOT ENFORCED"));
    }

    #[test]
    fn windows_effective_auto_allow_is_always_false() {
        let views = views_with(serde_json::json!({
            "sandbox": {
                "enabled": true,
                "autoAllowBashIfSandboxed": true
            }
        }));
        assert!(!sandbox_effective_auto_allow(&views, &windows_host()));
    }
}
