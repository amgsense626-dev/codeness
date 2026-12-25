use std::sync::{Arc, Mutex};

use super::{InteractiveState, pending_effort::PendingEffort};
use crate::permissions::PermissionMode as Mode;
use anyhow::{Result, ensure};

#[derive(Clone, Debug)]
pub(crate) struct LiveControls {
    mode: Arc<Mutex<ModeState>>,
    pub(crate) slash_enabled: bool,
    pub(crate) effort: PendingEffort,
}

#[derive(Debug)]
struct ModeState {
    current: Mode,
    granted: bool,
    allowed: bool,
}

impl LiveControls {
    pub(crate) fn new(initial: Mode, granted: bool, allowed: bool) -> Self {
        let granted = granted && allowed;
        let current = if initial == Mode::BypassPermissions && !granted {
            Mode::Default
        } else {
            initial
        };
        Self {
            mode: Arc::new(Mutex::new(ModeState {
                current,
                granted,
                allowed,
            })),
            slash_enabled: true,
            effort: PendingEffort::default(),
        }
    }

    pub(crate) fn mode(&self) -> Mode {
        self.mode.lock().unwrap_or_else(|p| p.into_inner()).current
    }

    pub(crate) fn cycle(&self) -> Mode {
        let mut m = self.mode.lock().unwrap_or_else(|p| p.into_inner());
        // Local sessions may reach bypass from the keyboard without the
        // startup-only `--allow-dangerously-skip-permissions` grant. Policy
        // (`disableBypassPermissionsMode`) and remote sessions still gate it
        // through `allowed`; entering bypass remains visible in the prompt.
        m.current = InteractiveState::next_permission_mode(m.current, m.allowed);
        m.current
    }

    pub(crate) fn set_bypass(&self, enabled: bool) -> Result<Mode> {
        let mut m = self.mode.lock().unwrap_or_else(|p| p.into_inner());
        ensure!(
            !enabled || m.allowed,
            "Bypass permissions is disabled by policy or unavailable in this session."
        );
        m.granted = enabled;
        if enabled {
            m.current = Mode::BypassPermissions;
        } else if m.current == Mode::BypassPermissions {
            m.current = Mode::Default;
        }
        Ok(m.current)
    }

    pub(crate) fn validate_host_mode(&self, mode: Mode) -> Result<()> {
        let state = self.mode.lock().unwrap_or_else(|p| p.into_inner());
        ensure!(
            mode != Mode::BypassPermissions || state.allowed,
            "Bypass permissions is disabled by policy or unavailable in this session."
        );
        Ok(())
    }

    pub(crate) fn enter_plan(&self) -> bool {
        let mut m = self.mode.lock().unwrap_or_else(|p| p.into_inner());
        std::mem::replace(&mut m.current, Mode::Plan) != Mode::Plan
    }

    pub(crate) fn set_host_mode(&self, mode: Mode) -> Mode {
        let mut m = self.mode.lock().unwrap_or_else(|p| p.into_inner());
        m.current = if mode == Mode::BypassPermissions && !(m.granted && m.allowed) {
            Mode::Default
        } else {
            mode
        };
        m.current
    }
}
