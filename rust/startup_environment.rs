use std::ffi::{OsStr, OsString};

use crate::headless_policy::STRICT_AUTOMATION_ENV;

pub const CONFIG_ROOT_ENV_VARS: [&str; 3] = [
    "CODENESS_CONFIG_DIR",
    "CLAUDE_CONFIG_DIR",
    "USERPROFILE",
];

#[derive(Clone, Debug)]
pub struct StartupEnvironment {
    values: Vec<(&'static str, Option<OsString>)>,
}

impl StartupEnvironment {
    pub fn capture() -> Self {
        Self {
            values: CONFIG_ROOT_ENV_VARS
                .into_iter()
                .chain([STRICT_AUTOMATION_ENV])
                .map(|name| (name, std::env::var_os(name)))
                .collect(),
        }
    }

    pub fn value(&self, name: &str) -> Option<&OsStr> {
        self.values
            .iter()
            .find(|(saved, _)| *saved == name)
            .and_then(|(_, value)| value.as_deref())
    }

    pub fn strict_automation(&self) -> Option<&OsStr> {
        self.value(STRICT_AUTOMATION_ENV)
    }

    pub fn guard(&self) -> StartupEnvironmentGuard<'_> {
        StartupEnvironmentGuard { environment: self }
    }

    fn restore(&self) {
        for (name, value) in &self.values {
            match value {
                Some(value) => unsafe { std::env::set_var(name, value) },
                None => unsafe { std::env::remove_var(name) },
            }
        }
    }
}

pub struct StartupEnvironmentGuard<'a> {
    environment: &'a StartupEnvironment,
}

impl Drop for StartupEnvironmentGuard<'_> {
    fn drop(&mut self) {
        self.environment.restore();
    }
}
