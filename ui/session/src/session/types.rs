//! View-state types the session's fields are made of.

use gpui::SharedString;

use super::{AgentTarget, MenuAnchor, StopTarget};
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
pub enum OnboardingStep {
    Connect,
    Project,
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

/// How opening the selected workspaces stands; their history is `HistoryImportState`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OnboardingBatchState {
    pub phase: OnboardingBatchPhase,
    pub total: usize,
    pub completed: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub errors: Vec<String>,
    /// Labels of folders that could not be opened now; their history import creates the project. Completed, but neither succeeded nor failed.
    pub deferred: Vec<String>,
}

/// One found login to copy into a new account.
#[derive(Debug, Clone, PartialEq)]
pub struct AccountCopyRequest {
    /// The row of Step 01 it belongs to.
    pub row_id: String,
    pub source: v1::AccountSource,
    pub import_source_path: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountCopyFailure {
    /// The host found no usable login where it was told to copy one.
    NoLogin,
    NameTaken,
    NotAllowed,
    Unsupported,
    NoAnswer,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountCopyState {
    Copying,
    Added { account_id: String },
    AlreadyConnected { account_id: String },
    Failed(AccountCopyFailure),
}

/// How the copy of one row of Step 01 stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountCopy {
    pub row_id: String,
    pub state: AccountCopyState,
}

/// Every copy of Step 01 so far; trying one row again replaces only its own entry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountsBatch {
    /// Stays set until the new accounts are read back.
    pub running: bool,
    pub copies: Vec<AccountCopy>,
}

impl AccountsBatch {
    pub fn state(&self, row_id: &str) -> Option<&AccountCopyState> {
        self.copies
            .iter()
            .find(|copy| copy.row_id == row_id)
            .map(|copy| &copy.state)
    }

    pub fn finished(&self) -> usize {
        self.copies
            .iter()
            .filter(|copy| copy.state != AccountCopyState::Copying)
            .count()
    }

    /// Drops the result of a row that now stands for something else.
    pub fn forget(&mut self, row_id: &str) {
        self.copies.retain(|copy| copy.row_id != row_id);
    }

    pub(super) fn set(&mut self, row_id: &str, state: AccountCopyState) {
        match self.copies.iter_mut().find(|copy| copy.row_id == row_id) {
            Some(copy) => copy.state = state,
            None => self.copies.push(AccountCopy {
                row_id: row_id.to_owned(),
                state,
            }),
        }
    }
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
        /// A history manifest covers this folder too, so its import creates the project if this cannot.
        has_history: bool,
    },
    /// Cancel an unselected manifest when background history retention is disabled.
    CancelUnselectedManifest {
        label: String,
        manifest_ref: v1::Ref,
    },
}

/// Full pages outside Settings that replace Coordinator + panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ManagementView {
    Home,
    Usage,
    Onboarding(OnboardingStep),
    Docs,
    Schedules,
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
    OpenThread {
        mission_id: String,
    },
    /// Stops the thread with the work that a person started after the first Stop.
    StopNewerWork(StopTarget),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToastItem {
    pub id: u64,
    pub kind: ToastKind,
    pub title: SharedString,
    pub detail: Option<SharedString>,
    pub action_label: Option<SharedString>,
    pub undo: Option<ToastUndoAction>,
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
