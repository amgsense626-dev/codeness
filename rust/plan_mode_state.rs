//! Plan-mode state and transitions, independent of tools and permission policy.

use crate::permission_mode::PermissionMode;
use std::path::{Path, PathBuf};

/// Plan-mode state: the current mode, the mode to restore on exit, and the plan
/// identity the model uses while planning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanModeState {
    mode: PermissionMode,
    pre_plan_mode: Option<PermissionMode>,
    has_exited_plan_mode: bool,
    in_agent_context: bool,
    plans_directory: PathBuf,
    plan_slug: Option<String>,
}

/// Outcome of entering plan mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanEntry {
    /// Plan mode was entered; the previous mode is remembered.
    Entered,
    /// Plan mode was already active, so nothing changed.
    AlreadyActive,
}

/// Outcome of leaving plan mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlanExit {
    /// The mode restored after leaving plan mode.
    pub restored: PermissionMode,
    /// True the first time a session leaves plan mode.
    pub first_exit: bool,
}

#[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
impl PlanModeState {
    pub fn new(plans_directory: PathBuf) -> Self {
        Self {
            mode: PermissionMode::Default,
            pre_plan_mode: None,
            has_exited_plan_mode: false,
            in_agent_context: false,
            plans_directory,
            plan_slug: None,
        }
    }

    pub fn mode(&self) -> PermissionMode {
        self.mode
    }

    #[allow(dead_code)] // PARK: awaiting wiring (TS->Rust migration)
    pub fn pre_plan_mode(&self) -> Option<PermissionMode> {
        self.pre_plan_mode
    }

    pub fn has_exited_plan_mode(&self) -> bool {
        self.has_exited_plan_mode
    }

    pub fn set_mode(&mut self, mode: PermissionMode) {
        self.mode = mode;
        if mode != PermissionMode::Plan {
            self.pre_plan_mode = None;
        }
    }

    pub fn plans_directory(&self) -> &Path {
        &self.plans_directory
    }

    pub fn set_plans_directory(&mut self, directory: PathBuf) {
        self.plans_directory = directory;
    }

    pub fn plan_slug(&self) -> Option<&str> {
        self.plan_slug.as_deref()
    }

    pub fn set_plan_slug(&mut self, slug: Option<String>) {
        self.plan_slug = slug;
    }

    pub fn in_agent_context(&self) -> bool {
        self.in_agent_context
    }

    pub fn set_in_agent_context(&mut self, value: bool) {
        self.in_agent_context = value;
    }

    /// `prepareContextForPlanMode` + `setMode('plan')`.
    pub fn enter(&mut self) -> anyhow::Result<PlanEntry> {
        if self.in_agent_context {
            anyhow::bail!("EnterPlanMode tool cannot be used in agent contexts");
        }
        if self.mode == PermissionMode::Plan {
            return Ok(PlanEntry::AlreadyActive);
        }
        self.pre_plan_mode = Some(self.mode);
        self.mode = PermissionMode::Plan;
        Ok(PlanEntry::Entered)
    }

    /// Leave plan mode, restoring the mode recorded on entry.
    pub fn exit(&mut self) -> PlanExit {
        let restored = self.pre_plan_mode.unwrap_or(PermissionMode::Default);
        let first_exit = !self.has_exited_plan_mode;
        self.has_exited_plan_mode = true;
        self.mode = restored;
        self.pre_plan_mode = None;
        PlanExit {
            restored,
            first_exit,
        }
    }
}

impl Default for PlanModeState {
    fn default() -> Self {
        Self::new(std::env::temp_dir().join("codeness-plans"))
    }
}
