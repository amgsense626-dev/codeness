//! Non-destructive compatibility with the pre-CodeNess `claudex` identity.
//!
//! The executable, environment prefix, and default home are now `codeness`.
//! Existing installations still carry `CLAUDEX_*` variables and `~/.claudex`;
//! dropping either would silently lose credentials or sessions. The bridge runs
//! once before any worker thread or configuration read:
//!
//! * each legacy environment variable seeds its modern spelling only when the
//!   modern name is absent (explicit modern configuration always wins);
//! * when neither config variable is set, a legacy home is adopted only if the
//!   modern home does not exist yet. New installations therefore get
//!   `~/.codeness`, while existing users keep their data in place.

const LEGACY_ENV_PREFIX: &str = "CLAUDEX_";
const MODERN_ENV_PREFIX: &str = "CODENESS_";
const MODERN_HOME: &str = ".codeness";
const LEGACY_HOME: &str = ".claudex";
const CONFIG_DIR_ENV: &str = "CODENESS_CONFIG_DIR";

pub(crate) fn install() {
    bridge_environment();
    adopt_legacy_home();
}

fn modern_env_name(legacy: &str) -> Option<String> {
    legacy
        .strip_prefix(LEGACY_ENV_PREFIX)
        .map(|suffix| format!("{MODERN_ENV_PREFIX}{suffix}"))
}

fn bridge_environment() {
    let legacy: Vec<(String, std::ffi::OsString)> = std::env::vars_os()
        .filter_map(|(name, value)| {
            let name = name.into_string().ok()?;
            modern_env_name(&name).map(|modern| (modern, value))
        })
        .collect();
    for (modern, value) in legacy {
        if std::env::var_os(&modern).is_none() {
            // SAFETY: `install` is called at the start of `main`, before any
            // application thread that reads the environment is spawned.
            unsafe { std::env::set_var(modern, value) };
        }
    }
}

fn adopt_legacy_home() {
    if std::env::var_os(CONFIG_DIR_ENV).is_some() {
        return;
    }
    let Some(home) = dirs::home_dir() else {
        return;
    };
    let modern = home.join(MODERN_HOME);
    let legacy = home.join(LEGACY_HOME);
    if !modern.exists() && legacy.exists() {
        // SAFETY: same single-threaded startup boundary as `bridge_environment`.
        unsafe { std::env::set_var(CONFIG_DIR_ENV, legacy) };
    }
}


















 
