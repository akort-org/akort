use std::collections::HashMap;
use std::sync::OnceLock;

use akort_client::v1;
use gpui::Context;
use parking_lot::Mutex;

use crate::session::DesktopSession;

use super::projects_cache::EnvProjectsCache;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorkflowMode {
    Direct,
    OrchestrationFirst,
}

impl WorkflowMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Direct => "Direct",
            Self::OrchestrationFirst => "Orchestration-first",
        }
    }

    pub fn to_interaction_mode(self) -> v1::InteractionMode {
        match self {
            Self::Direct => v1::InteractionMode::Default,
            Self::OrchestrationFirst => v1::InteractionMode::Plan,
        }
    }
}

pub(super) struct StageSpec {
    pub name: &'static str,
    pub icon: &'static str,
    pub description: &'static str,
}

pub(super) const WORKFLOW_STAGES: [StageSpec; 6] = [
    StageSpec {
        name: "Research",
        icon: "telescope",
        description: "Explore the codebase and trace callers.",
    },
    StageSpec {
        name: "Spec",
        icon: "drafting-compass",
        description: "Lock interfaces and file boundaries first.",
    },
    StageSpec {
        name: "Build",
        icon: "code-xml",
        description: "Implement changes in focused lanes.",
    },
    StageSpec {
        name: "Review",
        icon: "scan-eye",
        description: "Cross-check diffs against contracts.",
    },
    StageSpec {
        name: "Verify",
        icon: "flask-conical",
        description: "Run targeted checks and visual tests.",
    },
    StageSpec {
        name: "Ship",
        icon: "git-merge",
        description: "Prepare clean commits and PR summaries.",
    },
];

pub(super) struct OnboardingUiState {
    pub workflow_mode: WorkflowMode,
    pub enabled_stages: [bool; 6],
    pub env_projects: HashMap<String, EnvProjectsCache>,
}

impl Default for OnboardingUiState {
    fn default() -> Self {
        Self {
            workflow_mode: WorkflowMode::OrchestrationFirst,
            enabled_stages: [true; 6],
            env_projects: HashMap::new(),
        }
    }
}

pub(super) fn ui_state() -> &'static Mutex<OnboardingUiState> {
    static STATE: OnceLock<Mutex<OnboardingUiState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(OnboardingUiState::default()))
}

pub fn reset_onboarding_ui_state() {
    *ui_state().lock() = OnboardingUiState::default();
}

pub fn workflow_mode() -> WorkflowMode {
    ui_state().lock().workflow_mode
}

pub fn set_workflow_mode(mode: WorkflowMode) {
    ui_state().lock().workflow_mode = mode;
}

pub fn enabled_workflow_stages() -> [bool; 6] {
    ui_state().lock().enabled_stages
}

fn stage_names_for(enabled: &[bool; 6]) -> Vec<String> {
    WORKFLOW_STAGES
        .iter()
        .enumerate()
        .filter(|&(idx, _)| enabled[idx])
        .map(|(_, spec)| spec.name.to_owned())
        .collect()
}

pub fn sync_workflow_to_session(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    let (mode, stages) = {
        let st = ui_state().lock();
        (st.workflow_mode, stage_names_for(&st.enabled_stages))
    };
    session.set_default_workflow(mode.to_interaction_mode(), stages, cx);
}

pub fn toggle_workflow_stage(index: usize) {
    if index >= WORKFLOW_STAGES.len() {
        return;
    }
    let mut st = ui_state().lock();
    let next = !st.enabled_stages[index];
    if next || st.enabled_stages.iter().filter(|&&on| on).count() > 1 {
        st.enabled_stages[index] = next;
    }
}
