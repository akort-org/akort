//! View-state types the session's fields are made of.

use gpui::SharedString;

use super::{AgentTarget, MenuAnchor};
use crate::v1;

/// Control Panel tabs in Cmd/Ctrl+1–6 order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PanelTab {
    #[default]
    Tree,
    Grid,
    Plan,
    Prs,
    NeedsYou,
    Details,
}

impl PanelTab {
    pub const ALL: [PanelTab; 6] = [
        PanelTab::Tree,
        PanelTab::Grid,
        PanelTab::Plan,
        PanelTab::Prs,
        PanelTab::NeedsYou,
        PanelTab::Details,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Tree => "Tree",
            Self::Grid => "Grid",
            Self::Plan => "Plan",
            Self::Prs => "PRs",
            Self::NeedsYou => "Needs you",
            Self::Details => "Details",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DetailsSubView {
    #[default]
    Resources,
    Ownership,
    Contracts,
    Stages,
    Watcher,
    Log,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RoutingTab {
    Registry,
    Matrix,
    Pools,
    Roles,
    Usage,
    Mcp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EnvTab {
    Machines,
    Connect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OnboardingStep {
    Connect,
    Project,
    Stages,
    Launch,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum OnboardingBatchPhase {
    #[default]
    Idle,
    Running,
    Succeeded,
    Failed,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OnboardingBatchState {
    pub phase: OnboardingBatchPhase,
    pub total: usize,
    pub completed: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub errors: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum WorkspaceImportOp {
    /// Previewed manifest: stage selected_item_ids -> commit.
    StageAndCommit {
        label: String,
        manifest_ref: v1::Ref,
        selected_item_ids: Vec<String>,
        policy: v1::DuplicatePolicy,
    },
    /// Already-staged manifest whose staged item selection matches picker: commit directly.
    CommitStaged {
        label: String,
        manifest_ref: v1::Ref,
    },
    /// Already-staged manifest with mismatched selection: cancel -> re-preview -> match -> stage -> commit.
    RestageAndCommit {
        label: String,
        manifest_ref: v1::Ref,
        source_ref: v1::Ref,
        selected_source_paths: Vec<String>,
        policy: v1::DuplicatePolicy,
    },
    /// Local repo/folder without a manifest: verified PreviewImport("repo", canonical_path) -> StageImport -> CommitImport.
    ImportLocalRepo {
        label: String,
        canonical_path: String,
    },
    /// Cancel an unselected manifest when background history retention is disabled.
    CancelUnselectedManifest {
        label: String,
        manifest_ref: v1::Ref,
    },
}

/// Management surfaces replace Coordinator + panel with a master list and detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ManagementView {
    Home,
    Routing(RoutingTab),
    Environments(EnvTab),
    Onboarding(OnboardingStep),
    Docs,
    Schedules,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SettingsTab {
    #[default]
    General,
    Remote,
    Routing,
    Keyboard,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoordinationAccountState {
    pub enabled: bool,
    pub signed_in: bool,
    pub server_url: String,
    pub user_initials: Option<String>,
    pub user_email: Option<String>,
    pub sync_error: Option<String>,
}

impl Default for CoordinationAccountState {
    fn default() -> Self {
        Self {
            enabled: false,
            signed_in: false,
            server_url: "https://sync.akort.dev".to_owned(),
            user_initials: None,
            user_email: None,
            sync_error: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RemoteConnectMode {
    #[default]
    TailscalePairing,
    CoordinationServer,
    DirectPublicIp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToastKind {
    Info,
    Undo,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToastUndoAction {
    CancelStagedHandoff {
        agent_id: String,
    },
    RepinGrid {
        agent_id: String,
    },
    ReconnectAccount {
        harness_key: String,
        account_id: String,
        pool_key: Option<String>,
    },
    OpenThread {
        mission_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToastItem {
    pub id: u64,
    pub kind: ToastKind,
    pub title: SharedString,
    pub detail: Option<SharedString>,
    pub action_label: Option<SharedString>,
    pub undo: Option<ToastUndoAction>,
    pub retry_label: Option<SharedString>,
    pub hovered: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PrSubTab {
    #[default]
    Overview,
    Checks,
    Guide,
    Threads,
    Changes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PlanSubView {
    #[default]
    Canvas,
    List,
    Findings,
    LandLane,
    Ownership,
}

/// A 256px L5 menu anchored at a window-space point for one agent.
#[derive(Debug, Clone, PartialEq)]
pub struct ContextMenuState {
    pub agent_id: String,
    pub position: (f32, f32),
    pub target: Option<AgentTarget>,
    pub selected_index: usize,
    pub window_id: Option<gpui::WindowId>,
}

impl ContextMenuState {
    pub fn anchor(&self) -> MenuAnchor {
        MenuAnchor::from(self.position)
    }

    /// True iff this menu belongs to `window_id` (headless/unscoped menus match the main window).
    pub fn matches_window(&self, window_id: gpui::WindowId, is_main_window: bool) -> bool {
        match self.window_id {
            Some(owner) => owner == window_id,
            None => is_main_window,
        }
    }
}

pub const SCHEDULE_CREATE_BUSY_KEY: &str = "__create__";
