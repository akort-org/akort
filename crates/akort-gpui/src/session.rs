//! `DesktopSession`: the one shared entity every window observes. It bridges store revisions into GPUI and owns device-local view state.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use akort_client::shadow::atlas::{
    AGENT_CLIENT, AGENT_EVENTS, AGENT_LOCATION_STREAM, AGENT_MAP_VIEW, MISSION_LIVE, PR_248,
    THREAD_MAP_VIEW,
};
use akort_client::{AkortStore, Command, Rpc, ScenarioInput, ShadowControls, StoreSnapshot};
use gpui::{
    AnyWindowHandle, App, AppContext as _, Bounds, ClipboardItem, Context, SharedString, Task,
    TitlebarOptions, Window, WindowBounds, WindowOptions, px, size,
};

mod agent;
mod chat_ux;
mod home;
mod projects;
pub use agent::{
    AgentAction, AgentPresentation, AgentRouteView, AgentTarget, GRID_PIN_LIMIT_ERROR,
    HandoffContextMode, HandoffTiming, MAX_GRID_PINS, MenuAnchor, OperationalStopKind,
    PinGridOutcome, ReceiptOutcome, StagedHandoff, apply_receipt_outcome,
    build_design_artifact_target, classify_receipt, clear_thread_draft_if_unchanged,
    close_inline_interest_pair, close_thread_interest_pair, default_context_mode,
    design_node_mission_id, format_receipt_issue, is_watcher_paused, open_inline_interest_pair,
    open_thread_interest_pair, operational_stop_kind, pin_or_toggle_grid_agent,
    resolve_agent_route_view, sorted_account_sources, sorted_import_manifests,
    sorted_model_approval_policies, sorted_thread_read_grants, thread_interests_live,
    to_proto_apply_timing, to_proto_context_policy, transcript_attachments_for_thread,
};

use crate::theme::AgentState;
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
    RestoreQueueItem {
        thread_id: String,
        text: String,
    },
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PopoutSurface {
    Tree,
    Grid,
    Plan,
    Prs,
    Agent,
}

impl PopoutSurface {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Tree => "Tree",
            Self::Grid => "Grid",
            Self::Plan => "Plan",
            Self::Prs => "PRs",
            Self::Agent => "Agent",
        }
    }
}

/// Immutable pop-out identity: a live match is focused, never duplicated.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WindowKey {
    pub mission_id: String,
    pub surface: PopoutSurface,
    pub target_id: String,
}

impl WindowKey {
    pub fn agent(mission_id: impl Into<String>, agent_id: impl Into<String>) -> Self {
        Self {
            mission_id: mission_id.into(),
            surface: PopoutSurface::Agent,
            target_id: agent_id.into(),
        }
    }

    pub fn tree(mission_id: impl Into<String>) -> Self {
        Self {
            mission_id: mission_id.into(),
            surface: PopoutSurface::Tree,
            target_id: "tree".to_owned(),
        }
    }

    pub fn grid(mission_id: impl Into<String>) -> Self {
        Self {
            mission_id: mission_id.into(),
            surface: PopoutSurface::Grid,
            target_id: "grid".to_owned(),
        }
    }

    pub fn plan(mission_id: impl Into<String>) -> Self {
        Self {
            mission_id: mission_id.into(),
            surface: PopoutSurface::Plan,
            target_id: "plan".to_owned(),
        }
    }

    pub fn prs(mission_id: impl Into<String>, pr_id: impl Into<String>) -> Self {
        Self {
            mission_id: mission_id.into(),
            surface: PopoutSurface::Prs,
            target_id: pr_id.into(),
        }
    }

    /// Stable, interest-ID-safe identity for per-window store subscriptions.
    pub fn interest_suffix(&self) -> String {
        let raw = format!(
            "{}-{}-{}",
            self.mission_id,
            self.surface.label(),
            self.target_id
        );
        raw.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect()
    }
}

/// Opening is reserved synchronously so repeat requests coalesce until the OS window exists.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WindowSlot {
    Opening,
    Open(AnyWindowHandle),
}

/// Every view stem the capture harness accepts, matching board numbers without `-dark`.
pub const VIEW_STEMS: [&str; 47] = [
    "101-focused",
    "102-veteran",
    "103-grid",
    "104-plan",
    "105-pools",
    "106-matrix",
    "108-prs",
    "109-needs-you",
    "110-resources",
    "111-ownership",
    "112-contracts",
    "113-inbox",
    "114-landing",
    "115-change",
    "116-mcp",
    "117-machines",
    "118-launch",
    "122-command-center-4k",
    "123-findings",
    "124-registry",
    "125-route-picker",
    "126-role-routing",
    "127-connect",
    "128-usage",
    "129-command-palette",
    "130-agent-menu",
    "131-inline-agent-chat",
    "201-portrait",
    "imports",
    "w2-tree",
    "w2-new-thread-popover",
    "w2-context-handoff",
    "w2-account-popover",
    "w2-environments-3mode",
    "w2-portrait",
    "w2-4k",
    "w2-onboarding-connect",
    "w2-onboarding-project",
    "w2-onboarding-stages",
    "w2-onboarding-launch",
    "w2-home",
    "w2-home-zero",
    "w2-thread-focus",
    "w2-settings",
    "w2-schedules",
    "w2-docs",
    "w2-inspector",
];

const TOAST_INFO_MS: u64 = 3_500;
const TOAST_UNDO_MS: u64 = 5_000;
const MAX_VISIBLE_TOASTS: usize = 5;
pub const SCHEDULE_CREATE_BUSY_KEY: &str = "__create__";

struct StagedSendRequest {
    label: &'static str,
    agent_id: String,
    thread_id: String,
    expected_draft: String,
    handoff: StagedHandoff,
}

pub struct DesktopSession {
    pub rt: Arc<tokio::runtime::Runtime>,
    pub store: AkortStore,
    pub shadow: Option<ShadowControls>,
    pub snapshot: Arc<StoreSnapshot>,
    pub backend_label: String,

    pub dev_mode: bool,
    pub sidebar_collapsed: bool,
    pub panel_collapsed: bool,
    threadless_tab_open: bool,
    pub active_mission_id: String,
    pub active_tab: PanelTab,
    pub previous_tab: PanelTab,
    pub active_details: DetailsSubView,
    pub active_management: Option<ManagementView>,
    pub onboarding_accounts_batch: OnboardingBatchState,
    pub onboarding_workspaces_batch: OnboardingBatchState,
    onboarding_accounts_batch_seq: u64,
    onboarding_workspaces_batch_seq: u64,
    pub default_interaction_mode: v1::InteractionMode,
    pub default_workflow_stages: Vec<String>,
    pub selected_schedule_id: Option<String>,
    pub schedule_form_open: bool,
    pub schedule_form_draft: crate::views::schedules::ScheduleFormDraft,
    pub schedule_form_draft_gen: u64,
    pub schedule_form_error: Option<String>,
    pub schedule_busy_ids: HashSet<String>,
    pub selected_agent_id: Option<String>,
    pub inline_agent: Option<AgentTarget>,
    pub inline_transcript_interest: Option<String>,
    pub inline_queue_interest: Option<String>,
    inline_interest_gen: u64,
    pub inline_steer_armed: bool,
    pub portrait_fraction: f32,
    pub drawer_open: bool,
    pub settings_open: bool,
    pub settings_tab: SettingsTab,
    pub new_thread_popover_open: bool,
    pub new_thread_initial_project_id: Option<String>,
    pub project_settings_project_id: Option<String>,
    pub project_settings_session_seq: u64,
    pub new_thread_submitting: bool,
    pub new_thread_submit_seq: u64,
    new_thread_open_seq: u64,
    pub account_popover_open: bool,
    pub route_picker_target_agent: Option<String>,
    pub staged_handoffs: HashMap<String, StagedHandoff>,
    backend_queued_handoffs: HashMap<String, String>,
    pub coordination_account: CoordinationAccountState,
    pub remote_connect_mode: RemoteConnectMode,
    pub tree_expanded_decks: HashSet<String>,
    pub pending_reveal_agent: Option<String>,
    pub recovery_drawer_open: bool,
    pub queue_editor_open: bool,
    pub toasts: Vec<ToastItem>,
    next_toast_id: u64,
    toast_timer_gen: HashMap<u64, u64>,
    pub capture_hover_agent: Option<String>,
    pub capture_menu_agent: Option<String>,
    pub capture_home_zero: bool,
    pub capture_design_inspector: bool,
    pub pinned_grid_ids: Vec<String>,
    pub selected_pr_id: String,
    pub pr_diff_open: bool,
    pub pr_sub_tab: PrSubTab,
    pub plan_sub_view: PlanSubView,
    pub composer_draft: String,
    pub composer_steer_native: bool,
    pub command_palette_open: bool,
    pub command_palette_query: String,
    pub palette_search_hits: Vec<v1::SearchHit>,
    pub palette_doc_hits: Vec<v1::DocSectionHit>,
    pub palette_search_loading: bool,
    pub palette_search_error: Option<String>,
    palette_search_gen: u64,
    palette_search_in_flight: bool,
    palette_search_pending: Option<String>,
    palette_search_last_query: Option<String>,
    pub projects: Vec<v1::Project>,
    pub projects_loaded: bool,
    pub projects_hydrated: bool,
    projects_fetch_in_flight: bool,
    pub fresh_onboarding_dismissed: bool,
    pub import_modal_open: bool,
    pub route_picker_open: bool,
    pub context_menu: Option<ContextMenuState>,
    pub recovery_banner_dismissed: bool,
    pub tree_zoom: f32,
    pub tree_pan: (f32, f32),
    pub tree_camera_custom: bool,
    pub tree_outline_mode: bool,
    pub tree_focused_subtree: Option<String>,
    pub window_registry: HashMap<WindowKey, WindowSlot>,
    pub main_window_id: Option<gpui::WindowId>,
    pub watcher_enabled_overrides: HashMap<String, bool>,
    /// Bumped on every mission switch; a delayed switch task applies only while it still matches.
    pub mission_switch_seq: u64,
    /// Last failed mutation or window open, shown until the next success.
    pub last_error: Option<String>,
    pub status_notice: Option<String>,

    _store_listener: Task<()>,
    _window_closed: gpui::Subscription,
}

impl DesktopSession {
    /// Builds the session from a bootstrapped store and bridges `store.changes()` into `cx.notify()` per revision.
    pub fn new(
        rt: Arc<tokio::runtime::Runtime>,
        store: AkortStore,
        shadow: Option<ShadowControls>,
        backend_label: impl Into<String>,
        active_mission_id: String,
        dev_mode: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let snapshot = store.snapshot();
        let mut changes = store.changes();
        let listener_store = store.clone();
        let store_listener = cx.spawn(async move |this, cx| {
            while changes.changed().await.is_ok() {
                let next = listener_store.snapshot();
                let alive = this.update(cx, |session, cx| {
                    if session.apply_store_snapshot(next, cx) {
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        });
        let window_closed = cx.on_window_closed({
            let this = cx.weak_entity();
            move |cx: &mut App, window_id| {
                this.update(cx, |session, cx| {
                    let before = session.window_registry.len();
                    session.window_registry.retain(|_, slot| {
                        !matches!(slot, WindowSlot::Open(handle) if handle.window_id() == window_id)
                    });
                    let menu_cleared = session
                        .context_menu
                        .as_ref()
                        .is_some_and(|menu| menu.window_id == Some(window_id));
                    if menu_cleared {
                        session.context_menu = None;
                    }
                    if session.window_registry.len() != before || menu_cleared {
                        cx.notify();
                    }
                })
                .ok();
            }
        });
        let pinned_grid_ids: Vec<String> = [
            AGENT_LOCATION_STREAM,
            AGENT_MAP_VIEW,
            AGENT_CLIENT,
            AGENT_EVENTS,
        ]
        .into_iter()
        .filter(|id| snapshot.agents.contains_key(*id))
        .map(str::to_owned)
        .collect();
        let selected_pr_id = if snapshot.prs.contains_key(PR_248) {
            PR_248.to_owned()
        } else {
            snapshot.prs.keys().next().cloned().unwrap_or_default()
        };
        let projects_hydrated = snapshot.projects_hydrated;
        let projects = if projects_hydrated {
            snapshot.projects.values().cloned().collect()
        } else {
            Vec::new()
        };
        let mut session = Self {
            rt,
            store,
            shadow,
            snapshot,
            backend_label: backend_label.into(),
            dev_mode,
            sidebar_collapsed: false,
            panel_collapsed: false,
            threadless_tab_open: false,
            active_mission_id,
            active_tab: PanelTab::Tree,
            previous_tab: PanelTab::Tree,
            active_details: DetailsSubView::Resources,
            active_management: None,
            onboarding_accounts_batch: OnboardingBatchState::default(),
            onboarding_workspaces_batch: OnboardingBatchState::default(),
            onboarding_accounts_batch_seq: 0,
            onboarding_workspaces_batch_seq: 0,
            default_interaction_mode: v1::InteractionMode::Default,
            default_workflow_stages: Vec::new(),
            selected_schedule_id: None,
            schedule_form_open: false,
            schedule_form_draft: crate::views::schedules::ScheduleFormDraft::default(),
            schedule_form_draft_gen: 0,
            schedule_form_error: None,
            schedule_busy_ids: HashSet::new(),
            selected_agent_id: None,
            inline_agent: None,
            inline_transcript_interest: None,
            inline_queue_interest: None,
            inline_interest_gen: 0,
            inline_steer_armed: false,
            portrait_fraction: crate::layout::PORTRAIT_TOP_FRACTION,
            drawer_open: false,
            settings_open: false,
            settings_tab: SettingsTab::General,
            new_thread_popover_open: false,
            new_thread_initial_project_id: None,
            project_settings_project_id: None,
            project_settings_session_seq: 0,
            new_thread_submitting: false,
            new_thread_submit_seq: 0,
            new_thread_open_seq: 0,
            account_popover_open: false,
            route_picker_target_agent: None,
            staged_handoffs: HashMap::new(),
            backend_queued_handoffs: HashMap::new(),
            coordination_account: CoordinationAccountState::default(),
            remote_connect_mode: RemoteConnectMode::default(),
            tree_expanded_decks: HashSet::new(),
            pending_reveal_agent: None,
            recovery_drawer_open: false,
            queue_editor_open: false,
            toasts: Vec::new(),
            next_toast_id: 0,
            toast_timer_gen: HashMap::new(),
            capture_hover_agent: None,
            capture_menu_agent: None,
            capture_home_zero: false,
            capture_design_inspector: false,
            pinned_grid_ids,
            selected_pr_id,
            pr_diff_open: false,
            pr_sub_tab: PrSubTab::Overview,
            plan_sub_view: PlanSubView::Canvas,
            composer_draft: String::new(),
            composer_steer_native: true,
            command_palette_open: false,
            command_palette_query: String::new(),
            palette_search_hits: Vec::new(),
            palette_doc_hits: Vec::new(),
            palette_search_loading: false,
            palette_search_error: None,
            palette_search_gen: 0,
            palette_search_in_flight: false,
            palette_search_pending: None,
            palette_search_last_query: None,
            projects,
            projects_loaded: false,
            projects_hydrated,
            projects_fetch_in_flight: false,
            fresh_onboarding_dismissed: false,
            import_modal_open: false,
            route_picker_open: false,
            context_menu: None,
            recovery_banner_dismissed: false,
            tree_zoom: 1.0,
            tree_pan: (0.0, 0.0),
            tree_camera_custom: false,
            tree_outline_mode: false,
            tree_focused_subtree: None,
            window_registry: HashMap::new(),
            main_window_id: None,
            watcher_enabled_overrides: HashMap::new(),
            mission_switch_seq: 0,
            last_error: None,
            status_notice: None,
            _store_listener: store_listener,
            _window_closed: window_closed,
        };
        session.composer_draft = session
            .coordinator_thread_id()
            .and_then(|thread| session.snapshot.drafts.get(&thread).cloned())
            .unwrap_or_default();
        session
    }

    pub fn with_dev_mode(mut self, dev_mode: bool) -> Self {
        self.dev_mode = dev_mode;
        self
    }

    pub fn set_dev_mode(&mut self, dev: bool, cx: &mut Context<Self>) {
        if self.dev_mode != dev {
            self.dev_mode = dev;
            cx.notify();
        }
    }

    // ---- selectors -------------------------------------------------------

    pub fn active_mission(&self) -> Option<&v1::Mission> {
        self.snapshot.missions.get(&self.active_mission_id)
    }

    pub fn active_project_id(&self) -> Option<String> {
        if let Some(id) = self
            .active_mission()
            .map(|m| m.project_id.trim())
            .filter(|id| !id.is_empty())
        {
            return Some(id.to_owned());
        }
        if let Some(id) = self
            .snapshot
            .missions
            .values()
            .map(|m| m.project_id.trim())
            .find(|id| !id.is_empty())
        {
            return Some(id.to_owned());
        }
        self.all_projects()
            .into_iter()
            .filter_map(|p| p.r#ref.map(|r| r.id))
            .find(|id| !id.trim().is_empty())
    }

    pub fn build_preview_target_for_agent(
        &self,
        target: Option<&AgentTarget>,
    ) -> (v1::Target, String) {
        let environment_id = if !self.snapshot.environment_id.trim().is_empty() {
            self.snapshot.environment_id.clone()
        } else {
            self.store.scope().environment_id.clone()
        };
        if let Some(agent_target) = target {
            let mission_id = (!agent_target.mission_id.trim().is_empty())
                .then(|| agent_target.mission_id.trim().to_owned())
                .or_else(|| {
                    let agent_id = agent_target.agent_id.trim();
                    if agent_id.is_empty() {
                        return None;
                    }
                    self.snapshot
                        .agent_mission(agent_id)
                        .or_else(|| self.store.snapshot().agent_mission(agent_id))
                });
            let project_id = mission_id.as_deref().and_then(|mid| {
                self.snapshot
                    .missions
                    .get(mid)
                    .map(|m| m.project_id.trim().to_owned())
                    .filter(|id| !id.is_empty())
                    .or_else(|| {
                        self.store
                            .snapshot()
                            .missions
                            .get(mid)
                            .map(|m| m.project_id.trim().to_owned())
                            .filter(|id| !id.is_empty())
                    })
            });
            let resolved_project_id = project_id.clone().unwrap_or_default();
            let proto_target = v1::Target {
                environment_id,
                project_id,
                mission_id,
                entity_id: (!agent_target.agent_id.trim().is_empty())
                    .then(|| agent_target.agent_id.trim().to_owned()),
                thread_id: (!agent_target.thread_id.trim().is_empty())
                    .then(|| agent_target.thread_id.trim().to_owned()),
                ..Default::default()
            };
            return (proto_target, resolved_project_id);
        }
        let mission_id =
            (!self.active_mission_id.trim().is_empty()).then(|| self.active_mission_id.clone());
        let project_id = self.active_project_id();
        let resolved_project_id = project_id.clone().unwrap_or_default();
        let proto_target = v1::Target {
            environment_id,
            project_id,
            mission_id,
            ..Default::default()
        };
        (proto_target, resolved_project_id)
    }

    pub fn build_preview_target(&self) -> v1::Target {
        self.build_preview_target_for_agent(None).0
    }

    pub fn render_design_preview(
        &self,
        req: v1::RenderDesignPreviewRequest,
    ) -> Rpc<v1::RenderDesignPreviewResponse> {
        self.store.client().render_design_preview(req)
    }

    pub fn agent(&self, agent_id: &str) -> Option<&v1::Agent> {
        self.snapshot.agents.get(agent_id)
    }

    pub fn agent_state(agent: &v1::Agent) -> Option<AgentState> {
        AgentState::from_wire(agent.state)
    }

    pub fn coordinator_agent_id(&self) -> Option<String> {
        self.active_mission().map(|m| m.root_id.clone())
    }

    pub fn coordinator_thread_id(&self) -> Option<String> {
        self.coordinator_thread_id_for_mission(&self.active_mission_id)
    }

    pub fn coordinator_thread_id_for_mission(&self, mission_id: &str) -> Option<String> {
        coordinator_thread_id_in_snapshot(&self.snapshot, mission_id)
    }

    /// The agent the composer and Steer target: the selection, else the mission's Coordinator.
    pub fn composer_target_agent_id(&self) -> Option<String> {
        self.selected_agent_id
            .clone()
            .or_else(|| self.coordinator_agent_id())
    }

    /// Latest turn observed on `thread_id`, used to fence Steer and Stop against stale turns.
    pub fn current_turn(&self, thread_id: &str) -> Option<String> {
        self.snapshot
            .transcript
            .values()
            .filter(|item| item.thread_id == thread_id)
            .max_by_key(|item| item.ordinal)
            .map(|item| item.turn_id.clone())
    }

    pub fn is_paused(&self) -> bool {
        self.active_mission()
            .and_then(|m| m.pause_phase)
            .and_then(|p| v1::PausePhase::try_from(p).ok())
            .is_some_and(|p| matches!(p, v1::PausePhase::Paused | v1::PausePhase::PausePending))
    }

    pub fn is_watcher_agent_paused(&self, agent_id: &str) -> bool {
        if let Some(&enabled) = self.watcher_enabled_overrides.get(agent_id) {
            return !enabled;
        }
        self.agent(agent_id).is_some_and(is_watcher_paused)
    }

    /// Store is live and the environment interest has applied its snapshot; capture waits for this.
    pub fn is_settled(&self) -> bool {
        settled(&self.snapshot)
    }

    pub fn is_shadow(&self) -> bool {
        self.shadow.is_some()
    }

    pub fn inline_interest_gen(&self) -> u64 {
        self.inline_interest_gen
    }

    pub fn mission_id_for_agent(&self, agent_id: &str) -> String {
        self.snapshot
            .agent_mission(agent_id)
            .or_else(|| self.store.snapshot().agent_mission(agent_id))
            .unwrap_or_else(|| self.active_mission_id.clone())
    }

    pub fn resolve_agent_target(&self, agent_id: &str) -> Option<AgentTarget> {
        let thread_id = self
            .snapshot
            .agents
            .get(agent_id)
            .map(|a| a.thread_id.clone())
            .or_else(|| {
                self.store
                    .snapshot()
                    .agents
                    .get(agent_id)
                    .map(|a| a.thread_id.clone())
            })?;
        Some(AgentTarget {
            mission_id: self.mission_id_for_agent(agent_id),
            agent_id: agent_id.to_owned(),
            thread_id,
        })
    }

    pub fn is_pinned_to_grid(&self, agent_id: &str) -> bool {
        self.pinned_grid_ids.iter().any(|id| id == agent_id)
    }

    pub fn can_pin_to_grid(&self) -> bool {
        self.pinned_grid_ids.len() < MAX_GRID_PINS
    }

    pub fn is_active_transcript_ready(&self) -> bool {
        if self.inline_agent.is_none() {
            return true;
        }
        match (
            self.inline_transcript_interest.as_deref(),
            self.inline_queue_interest.as_deref(),
        ) {
            (Some(transcript_id), Some(queue_id)) => {
                thread_interests_live(&self.snapshot, transcript_id, queue_id)
            }
            _ => false,
        }
    }

    pub fn open_thread_interests(
        &self,
        prefix: &str,
        mission_id: &str,
        thread_id: &str,
    ) -> (String, String) {
        open_thread_interest_pair(&self.store, prefix, mission_id, thread_id)
    }

    pub fn close_thread_interests(&self, transcript_id: &str, queue_id: &str) {
        close_thread_interest_pair(&self.store, transcript_id, queue_id);
    }

    pub fn active_popout_key(&self) -> Option<WindowKey> {
        let selected_mission = self
            .selected_agent_id
            .as_deref()
            .map(|id| self.mission_id_for_agent(id));
        agent::resolve_active_popout_key(
            self.settings_open,
            self.visible_management().is_some(),
            self.inline_agent.as_ref(),
            self.active_tab,
            &self.active_mission_id,
            self.selected_agent_id.as_deref(),
            selected_mission.as_deref(),
            &self.selected_pr_id,
        )
    }

    // ---- local view state -------------------------------------------------

    fn release_inline_agent(&mut self) {
        self.inline_agent = None;
        self.inline_steer_armed = false;
        close_inline_interest_pair(
            &self.store,
            &mut self.inline_transcript_interest,
            &mut self.inline_queue_interest,
        );
    }

    fn open_agent_inline_headless(&mut self, target: AgentTarget) {
        if self.active_tab != PanelTab::Tree {
            self.previous_tab = self.active_tab;
            self.active_tab = PanelTab::Tree;
        }
        self.active_management = None;
        self.settings_open = false;
        self.panel_collapsed = false;
        self.drawer_open = false;
        self.clear_main_window_context_menu();
        self.command_palette_open = false;
        self.command_palette_query.clear();
        self.reset_palette_search_state();
        self.import_modal_open = false;
        self.schedule_form_open = false;
        self.route_picker_open = false;
        self.selected_agent_id = Some(target.agent_id.clone());
        self.inline_steer_armed = false;
        let same_target = self.inline_agent.as_ref() == Some(&target)
            && self.inline_transcript_interest.is_some()
            && self.inline_queue_interest.is_some();
        if !same_target {
            open_inline_interest_pair(
                &self.store,
                &mut self.inline_interest_gen,
                &mut self.inline_transcript_interest,
                &mut self.inline_queue_interest,
                &target.mission_id,
                &target.thread_id,
            );
            self.inline_agent = Some(target);
        }
    }

    pub fn open_agent_inline(&mut self, target: AgentTarget, cx: &mut Context<Self>) {
        self.open_agent_inline_headless(target);
        cx.notify();
    }

    pub fn open_agent_inline_by_id(&mut self, agent_id: &str, cx: &mut Context<Self>) -> bool {
        let Some(target) = self.resolve_agent_target(agent_id) else {
            return false;
        };
        self.open_agent_inline(target, cx);
        true
    }

    pub fn back_to_tree(&mut self, cx: &mut Context<Self>) {
        self.release_inline_agent();
        self.active_tab = PanelTab::Tree;
        self.threadless_tab_open = false;
        self.active_management = None;
        self.settings_open = false;
        self.clear_main_window_context_menu();
        cx.notify();
    }

    pub fn set_portrait_fraction(&mut self, fraction: f32, cx: &mut Context<Self>) {
        let clamped = crate::layout::clamp_portrait_fraction(fraction);
        if (self.portrait_fraction - clamped).abs() > f32::EPSILON {
            self.portrait_fraction = clamped;
            cx.notify();
        }
    }

    pub fn set_drawer_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.drawer_open != open {
            self.drawer_open = open;
            if open {
                self.clear_main_window_context_menu();
            }
            cx.notify();
        }
    }

    pub fn toggle_drawer(&mut self, cx: &mut Context<Self>) {
        self.set_drawer_open(!self.drawer_open, cx);
    }

    pub fn set_settings_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.settings_open != open {
            self.settings_open = open;
            if open {
                self.threadless_tab_open = false;
                self.drawer_open = false;
                self.clear_main_window_context_menu();
                self.command_palette_open = false;
                self.command_palette_query.clear();
                self.reset_palette_search_state();
                self.import_modal_open = false;
                self.route_picker_open = false;
            }
            cx.notify();
        }
    }

    pub fn toggle_settings(&mut self, cx: &mut Context<Self>) {
        self.set_settings_open(!self.settings_open, cx);
    }

    pub fn set_settings_tab(&mut self, tab: SettingsTab, cx: &mut Context<Self>) {
        if self.settings_tab != tab {
            self.settings_tab = tab;
            cx.notify();
        }
    }

    fn apply_store_snapshot(&mut self, next: Arc<StoreSnapshot>, cx: &mut Context<Self>) -> bool {
        if next.revision == self.snapshot.revision {
            if next.projects_hydrated != self.projects_hydrated {
                self.projects_hydrated = next.projects_hydrated;
                if self.projects_hydrated {
                    self.projects = next.projects.values().cloned().collect();
                }
                return true;
            }
            return false;
        }
        let advanced_local: Vec<String> = self
            .staged_handoffs
            .keys()
            .filter(|agent_id| {
                !self.backend_queued_handoffs.contains_key(agent_id.as_str()) && {
                    let prev_gen = self
                        .snapshot
                        .pins
                        .get(agent_id.as_str())
                        .map_or(0, |p| p.generation);
                    let next_gen = next.pins.get(agent_id.as_str()).map_or(0, |p| p.generation);
                    next_gen > prev_gen
                }
            })
            .cloned()
            .collect();
        for agent_id in advanced_local {
            self.staged_handoffs.remove(&agent_id);
        }
        self.snapshot = next;
        self.projects_hydrated = self.snapshot.projects_hydrated;
        if self.projects_hydrated {
            self.projects = self.snapshot.projects.values().cloned().collect();
        }
        self.reconcile_backend_queued_handoffs(cx);
        true
    }

    fn reconcile_backend_queued_handoffs(&mut self, cx: &mut Context<Self>) {
        let mut settled = Vec::new();
        for (agent_id, command_id) in &self.backend_queued_handoffs {
            let Some(receipt) = self.snapshot.receipts.get(command_id) else {
                continue;
            };
            let phase = receipt
                .phase
                .and_then(|raw| v1::ReceiptPhase::try_from(raw).ok());
            match phase {
                Some(v1::ReceiptPhase::Completed) => {
                    settled.push((agent_id.clone(), Ok(())));
                }
                Some(v1::ReceiptPhase::Rejected) => {
                    let detail = if receipt.issue.is_some() {
                        format_receipt_issue("Queued route switch", receipt)
                    } else {
                        "Queued route switch was rejected".to_owned()
                    };
                    settled.push((agent_id.clone(), Err(detail)));
                }
                Some(v1::ReceiptPhase::Failed) => {
                    let detail = if receipt.issue.is_some() {
                        format_receipt_issue("Queued route switch", receipt)
                    } else {
                        "Queued route switch failed".to_owned()
                    };
                    settled.push((agent_id.clone(), Err(detail)));
                }
                Some(v1::ReceiptPhase::Accepted) | None => {}
            }
        }
        settled.sort_by(|a, b| a.0.cmp(&b.0));
        for (agent_id, outcome) in settled {
            self.backend_queued_handoffs.remove(&agent_id);
            let staged = self.staged_handoffs.remove(&agent_id);
            match outcome {
                Ok(()) => {
                    let title = match staged.as_ref().map(|h| h.display_label.as_str()) {
                        Some(label) if !label.is_empty() => format!("Switched route to {label}"),
                        _ => "Switched route".to_owned(),
                    };
                    self.push_info_toast(title, None, cx);
                }
                Err(message) => {
                    self.status_notice = None;
                    self.last_error = Some(message.clone());
                    self.push_error_toast(message, None, cx);
                }
            }
        }
    }

    pub fn is_handoff_backend_queued(&self, agent_id: &str) -> bool {
        self.backend_queued_handoffs.contains_key(agent_id)
    }

    #[cfg(test)]
    fn backend_queued_command_id(&self, agent_id: &str) -> Option<&str> {
        self.backend_queued_handoffs
            .get(agent_id)
            .map(String::as_str)
    }

    pub(crate) fn new_thread_open_seq(&self) -> u64 {
        self.new_thread_open_seq
    }

    fn set_new_thread_popover_open(&mut self, open: bool) {
        if self.new_thread_popover_open != open {
            self.new_thread_popover_open = open;
            self.new_thread_open_seq = self.new_thread_open_seq.wrapping_add(1);
        }
    }

    pub fn open_new_thread_popover(&mut self, cx: &mut Context<Self>) {
        self.open_new_thread_popover_for(None, cx);
    }

    pub fn close_new_thread_popover(&mut self, cx: &mut Context<Self>) {
        if self.new_thread_popover_open || self.new_thread_initial_project_id.is_some() {
            self.set_new_thread_popover_open(false);
            self.new_thread_initial_project_id = None;
            cx.notify();
        }
    }

    pub fn toggle_account_popover(&mut self, cx: &mut Context<Self>) {
        let next = !self.account_popover_open;
        if next {
            self.clear_main_window_context_menu();
            self.set_new_thread_popover_open(false);
            self.route_picker_open = false;
            self.command_palette_open = false;
            self.command_palette_query.clear();
        }
        self.account_popover_open = next;
        cx.notify();
    }

    pub fn close_account_popover(&mut self, cx: &mut Context<Self>) {
        if self.account_popover_open {
            self.account_popover_open = false;
            cx.notify();
        }
    }

    pub fn open_route_picker_for(&mut self, agent_id: Option<String>, cx: &mut Context<Self>) {
        self.clear_main_window_context_menu();
        self.set_new_thread_popover_open(false);
        self.new_thread_initial_project_id = None;
        self.clear_project_settings_state(cx);
        self.account_popover_open = false;
        self.command_palette_open = false;
        self.command_palette_query.clear();
        self.route_picker_target_agent = agent_id.or_else(|| self.composer_target_agent_id());
        self.route_picker_open = true;
        cx.notify();
    }

    pub fn toggle_tree_deck(&mut self, deck_id: &str, cx: &mut Context<Self>) {
        if !self.tree_expanded_decks.remove(deck_id) {
            self.tree_expanded_decks.insert(deck_id.to_owned());
        }
        cx.notify();
    }

    pub fn collapse_all_tree_decks(&mut self, cx: &mut Context<Self>) {
        if !self.tree_expanded_decks.is_empty() {
            self.tree_expanded_decks.clear();
            cx.notify();
        }
    }

    pub fn request_reveal_agent(&mut self, agent_id: String, cx: &mut Context<Self>) {
        self.panel_collapsed = false;
        self.pending_reveal_agent = Some(agent_id);
        cx.notify();
    }

    pub fn take_pending_reveal_agent(&mut self) -> Option<String> {
        self.pending_reveal_agent.take()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn push_toast(
        &mut self,
        kind: ToastKind,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        action_label: Option<SharedString>,
        undo: Option<ToastUndoAction>,
        retry_label: Option<SharedString>,
        cx: &mut Context<Self>,
    ) -> u64 {
        self.next_toast_id += 1;
        let id = self.next_toast_id;
        self.toasts.push(ToastItem {
            id,
            kind,
            title: title.into(),
            detail,
            action_label,
            undo,
            retry_label,
            hovered: false,
        });
        while self.toasts.len() > MAX_VISIBLE_TOASTS {
            let removed = self.toasts.remove(0);
            self.toast_timer_gen.remove(&removed.id);
        }
        self.schedule_toast_auto_dismiss(id, kind, cx);
        cx.notify();
        id
    }

    pub fn push_info_toast(
        &mut self,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut Context<Self>,
    ) -> u64 {
        self.push_toast(ToastKind::Info, title, detail, None, None, None, cx)
    }

    pub fn push_error_toast(
        &mut self,
        title: impl Into<SharedString>,
        detail: Option<SharedString>,
        cx: &mut Context<Self>,
    ) -> u64 {
        self.push_toast(ToastKind::Error, title, detail, None, None, None, cx)
    }

    pub fn push_undo_toast(
        &mut self,
        title: impl Into<SharedString>,
        action_label: impl Into<SharedString>,
        undo: ToastUndoAction,
        cx: &mut Context<Self>,
    ) -> u64 {
        self.push_toast(
            ToastKind::Undo,
            title,
            None,
            Some(action_label.into()),
            Some(undo),
            None,
            cx,
        )
    }

    fn schedule_toast_auto_dismiss(&mut self, id: u64, kind: ToastKind, cx: &mut Context<Self>) {
        let duration_ms = match kind {
            ToastKind::Info => TOAST_INFO_MS,
            ToastKind::Undo => TOAST_UNDO_MS,
            ToastKind::Error => return,
        };
        let entry = self.toast_timer_gen.entry(id).or_insert(0);
        *entry += 1;
        let generation = *entry;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(duration_ms))
                .await;
            this.update(cx, |session, cx| {
                if session.toast_timer_gen.get(&id).copied() != Some(generation) {
                    return;
                }
                if session
                    .toasts
                    .iter()
                    .find(|t| t.id == id)
                    .is_some_and(|t| !t.hovered)
                {
                    session.toasts.retain(|t| t.id != id);
                    session.toast_timer_gen.remove(&id);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    pub fn dismiss_toast(&mut self, id: u64, cx: &mut Context<Self>) {
        let before = self.toasts.len();
        self.toasts.retain(|t| t.id != id);
        self.toast_timer_gen.remove(&id);
        if self.toasts.len() != before {
            cx.notify();
        }
    }

    pub fn set_toast_hovered(&mut self, id: u64, hovered: bool, cx: &mut Context<Self>) {
        let Some(toast) = self.toasts.iter_mut().find(|t| t.id == id) else {
            return;
        };
        if toast.hovered == hovered {
            return;
        }
        toast.hovered = hovered;
        let kind = toast.kind;
        if hovered {
            let entry = self.toast_timer_gen.entry(id).or_insert(0);
            *entry += 1;
        } else {
            self.schedule_toast_auto_dismiss(id, kind, cx);
        }
        cx.notify();
    }

    pub fn trigger_toast_action(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(index) = self.toasts.iter().position(|t| t.id == id) else {
            return;
        };
        let toast = self.toasts.remove(index);
        self.toast_timer_gen.remove(&id);
        if let Some(undo) = toast.undo {
            match undo {
                ToastUndoAction::RestoreQueueItem { thread_id, text } => {
                    let rpc = self.store.enter_message(&thread_id, &text);
                    self.run_receipt_with_toast(
                        "restore queued item",
                        rpc,
                        Some("Restored queued item"),
                        cx,
                        |_, _, _| {},
                    );
                }
                ToastUndoAction::CancelStagedHandoff { agent_id } => {
                    self.cancel_staged_handoff(&agent_id, cx);
                }
                ToastUndoAction::RepinGrid { agent_id } => {
                    let _ = self.pin_to_grid(&agent_id, cx);
                }
                ToastUndoAction::ReconnectAccount {
                    harness_key,
                    account_id,
                    pool_key,
                } => {
                    self.reconnect_account(&harness_key, &account_id, pool_key, cx);
                }
            }
        }
        cx.notify();
    }

    pub fn clear_status_notice(&mut self, cx: &mut Context<Self>) {
        if self.status_notice.take().is_some() {
            cx.notify();
        }
    }

    pub fn set_tab(&mut self, tab: PanelTab, cx: &mut Context<Self>) {
        self.release_inline_agent();
        if self.active_tab != tab {
            self.previous_tab = self.active_tab;
            self.active_tab = tab;
        }
        self.threadless_tab_open = tab != PanelTab::Tree && self.active_mission().is_none();
        self.panel_collapsed = false;
        self.active_management = None;
        self.settings_open = false;
        self.drawer_open = false;
        cx.notify();
    }

    pub fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.sidebar_collapsed = !self.sidebar_collapsed;
        cx.notify();
    }

    /// Switches active mission and opens fresh tree, queue and transcript interests on the store.
    pub fn select_mission(&mut self, mission_id: String, cx: &mut Context<Self>) {
        self.mission_switch_seq += 1;
        let seq = self.mission_switch_seq;
        self.release_inline_agent();
        self.active_mission_id = mission_id.clone();
        self.threadless_tab_open = false;
        self.active_management = None;
        self.settings_open = false;
        self.drawer_open = false;
        self.set_new_thread_popover_open(false);
        self.new_thread_initial_project_id = None;
        self.clear_project_settings_state(cx);
        self.account_popover_open = false;
        self.import_modal_open = false;
        self.route_picker_target_agent = None;
        self.recovery_drawer_open = false;
        self.queue_editor_open = false;
        self.capture_hover_agent = None;
        self.capture_menu_agent = None;
        self.selected_agent_id = None;
        self.clear_main_window_context_menu();
        self.tree_focused_subtree = None;
        self.tree_expanded_decks.clear();
        self.pending_reveal_agent = None;
        self.tree_pan = (0.0, 0.0);
        self.tree_zoom = 1.0;
        self.tree_camera_custom = false;

        let Some(mission) = self.snapshot.missions.get(&mission_id).cloned() else {
            self.composer_draft.clear();
            cx.notify();
            return;
        };
        let root_id = mission.root_id.clone();
        let store = self.store.clone();
        open_mission_tree_interest(&store, &mission_id, &root_id);

        if let Some(thread_id) = self
            .snapshot
            .agents
            .get(&root_id)
            .map(|a| a.thread_id.clone())
        {
            open_coordinator_thread_interests(&store, &thread_id);
            self.composer_draft = self
                .snapshot
                .drafts
                .get(&thread_id)
                .cloned()
                .unwrap_or_default();
            cx.notify();
            return;
        }

        self.composer_draft.clear();
        let expected_gen = store
            .snapshot()
            .interest("tree")
            .map_or(0, |i| i.generation);
        let handle = self.rt.spawn(async move {
            let wait = store.wait_for({
                let root_id = root_id.clone();
                move |s| {
                    interest_live_at_least(s, "tree", expected_gen)
                        && s.agents.contains_key(&root_id)
                }
            });
            let snapshot = tokio::time::timeout(std::time::Duration::from_secs(10), wait)
                .await
                .ok()?
                .ok()?;
            let thread_id = snapshot.agents.get(&root_id)?.thread_id.clone();
            let draft = snapshot.drafts.get(&thread_id).cloned().unwrap_or_default();
            Some((thread_id, draft))
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Some((thread_id, draft))) = handle.await {
                this.update(cx, |session, cx| {
                    session.finish_mission_switch(seq, &thread_id, draft, cx);
                })
                .ok();
            }
        })
        .detach();
        cx.notify();
    }

    /// Opens the Coordinator's queue and transcript only if no later mission switch superseded `seq`.
    fn finish_mission_switch(
        &mut self,
        seq: u64,
        thread_id: &str,
        draft: String,
        cx: &mut Context<Self>,
    ) {
        if seq != self.mission_switch_seq {
            return;
        }
        open_coordinator_thread_interests(&self.store, thread_id);
        self.composer_draft = draft;
        cx.notify();
    }

    pub fn open_management(&mut self, view: Option<ManagementView>, cx: &mut Context<Self>) {
        if view.is_none() && matches!(self.active_management, Some(ManagementView::Onboarding(_))) {
            self.fresh_onboarding_dismissed = true;
        }
        self.active_management = view;
        self.threadless_tab_open = false;
        if view.is_some() {
            self.settings_open = false;
            self.drawer_open = false;
        }
        cx.notify();
    }

    /// Returns authoritative `StoreSnapshot.projects` once hydrated; falls back to legacy/onboarding cache before hydration.
    pub fn all_projects(&self) -> Vec<v1::Project> {
        if self.projects_hydrated {
            return self.snapshot.projects.values().cloned().collect();
        }
        let mut seen = HashSet::new();
        let mut merged = Vec::new();
        let cached =
            crate::views::onboarding::cached_projects_for_env(&self.snapshot.environment_id);
        for project in self
            .snapshot
            .projects
            .values()
            .chain(self.projects.iter())
            .chain(cached.iter())
        {
            let key = project
                .r#ref
                .as_ref()
                .map(|r| r.id.as_str())
                .filter(|id| !id.is_empty())
                .unwrap_or(project.name.as_str());
            if !key.is_empty() && seen.insert(key.to_owned()) {
                merged.push(project.clone());
            }
        }
        merged
    }

    pub fn is_fresh_empty_state(&self) -> bool {
        self.snapshot.missions.is_empty()
            && self.active_mission_id.is_empty()
            && self.all_projects().is_empty()
    }

    pub fn refresh_projects(&mut self, cx: &mut Context<Self>) {
        if self.projects_fetch_in_flight {
            return;
        }
        self.projects_fetch_in_flight = true;
        let records_rpc = self.store.refresh_projects();
        let client = self.store.client();
        let handle = self.rt.spawn(async move {
            match records_rpc.await {
                Ok(paged) => Ok((true, paged.rows)),
                Err(_) => client
                    .list_projects(v1::ListProjectsRequest { window: None })
                    .await
                    .map(|resp| (false, resp.rows)),
            }
        });
        cx.spawn(async move |this, cx| {
            let outcome = handle.await;
            this.update(cx, |session, cx| {
                session.projects_fetch_in_flight = false;
                let was_hydrated = session.projects_hydrated;
                let snapshot_changed = session.apply_store_snapshot(session.store.snapshot(), cx);
                if let Ok(Ok((hydrated_from_store, rows))) = outcome {
                    if !hydrated_from_store {
                        session.projects_hydrated = session.snapshot.projects_hydrated;
                    }
                    let next_projects = if session.projects_hydrated {
                        session.snapshot.projects.values().cloned().collect()
                    } else {
                        rows
                    };
                    let changed = session.projects != next_projects
                        || !session.projects_loaded
                        || session.projects_hydrated != was_hydrated
                        || snapshot_changed;
                    session.projects = next_projects;
                    session.projects_loaded = true;
                    if changed {
                        cx.notify();
                    }
                } else if snapshot_changed {
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    pub fn open_import_modal(&mut self, cx: &mut Context<Self>) {
        self.clear_main_window_context_menu();
        self.account_popover_open = false;
        self.route_picker_open = false;
        self.set_new_thread_popover_open(false);
        self.command_palette_open = false;
        self.command_palette_query.clear();
        self.reset_palette_search_state();
        self.import_modal_open = true;
        self.refresh_imports(cx);
        cx.notify();
    }

    pub fn close_import_modal(&mut self, cx: &mut Context<Self>) {
        if self.import_modal_open {
            self.import_modal_open = false;
            cx.notify();
        }
    }

    pub fn toggle_import_modal(&mut self, cx: &mut Context<Self>) {
        if self.import_modal_open {
            self.close_import_modal(cx);
        } else {
            self.open_import_modal(cx);
        }
    }

    pub fn search_query(&self, raw_query: &str, page: v1::PageRequest) -> Rpc<v1::SearchResponse> {
        self.store.search(raw_query, page)
    }

    pub(crate) fn reset_palette_search_state(&mut self) {
        self.palette_search_gen = self.palette_search_gen.wrapping_add(1);
        self.palette_search_pending = None;
        self.palette_search_loading = false;
        self.palette_search_error = None;
        self.palette_search_last_query = None;
        self.palette_search_hits.clear();
        self.palette_doc_hits.clear();
    }

    /// Single-flight SearchService (+ DocsService) query tracker for the ⌘K Command Palette.
    pub fn schedule_palette_search(&mut self, cx: &mut Context<Self>) {
        if !self.command_palette_open {
            self.reset_palette_search_state();
            return;
        }
        let query = self.command_palette_query.trim().to_owned();
        if self.palette_search_in_flight {
            self.palette_search_gen = self.palette_search_gen.wrapping_add(1);
            self.palette_search_pending = Some(query);
            self.palette_search_loading = true;
            return;
        }
        if self.palette_search_last_query.as_deref() == Some(query.as_str())
            && self.palette_search_error.is_none()
        {
            return;
        }
        self.dispatch_palette_search(query, cx);
    }

    fn dispatch_palette_search(&mut self, query: String, cx: &mut Context<Self>) {
        self.palette_search_gen = self.palette_search_gen.wrapping_add(1);
        let search_gen = self.palette_search_gen;
        self.palette_search_in_flight = true;
        self.palette_search_loading = true;
        self.palette_search_error = None;
        self.palette_search_pending = None;

        let trimmed = query.trim();
        let (doc_only, doc_needle) = if let Some(rest) = trimmed
            .strip_prefix("d:")
            .or_else(|| trimmed.strip_prefix("D:"))
        {
            (true, rest.trim().to_owned())
        } else if trimmed.starts_with(['>', '@', '#', '~'])
            || trimmed.starts_with("t:")
            || trimmed.starts_with("T:")
        {
            (false, String::new())
        } else {
            (false, trimmed.to_owned())
        };

        let search_rpc = (!doc_only).then(|| {
            self.search_query(
                trimmed,
                v1::PageRequest {
                    page_size: 20,
                    page_token: String::new(),
                },
            )
        });
        let docs_rpc = (!doc_needle.is_empty())
            .then(|| crate::views::docs::active_docs_project_id(self))
            .flatten()
            .map(|pid| {
                self.docs_search(
                    &pid,
                    &doc_needle,
                    None,
                    v1::PageRequest {
                        page_size: 10,
                        page_token: String::new(),
                    },
                )
            });

        let handle = self.rt.spawn(async move {
            let search_res = match search_rpc {
                Some(rpc) => Some(rpc.await),
                None => None,
            };
            let docs_res = match docs_rpc {
                Some(rpc) => Some(rpc.await),
                None => None,
            };
            (search_res, docs_res)
        });

        cx.spawn(async move |this, cx| {
            let outcome = handle.await;
            this.update(cx, |session, cx| {
                session.palette_search_in_flight = false;
                if !session.command_palette_open {
                    session.reset_palette_search_state();
                    return;
                }
                if let Some(pending) = session.palette_search_pending.take() {
                    session.dispatch_palette_search(pending, cx);
                    return;
                }
                if search_gen != session.palette_search_gen {
                    return;
                }
                session.palette_search_loading = false;
                session.palette_search_last_query = Some(query);
                match outcome {
                    Ok((search_res, docs_res)) => {
                        match search_res {
                            Some(Ok(resp)) => {
                                session.palette_search_hits = resp.rows;
                                session.palette_search_error = None;
                            }
                            Some(Err(error)) => {
                                session.palette_search_hits.clear();
                                session.palette_search_error = Some(error.to_string());
                            }
                            None => {
                                session.palette_search_hits.clear();
                                session.palette_search_error = None;
                            }
                        }
                        match docs_res {
                            Some(Ok(resp)) => {
                                session.palette_doc_hits = resp.rows;
                            }
                            Some(Err(_)) | None => {
                                session.palette_doc_hits.clear();
                            }
                        }
                    }
                    Err(join) => {
                        session.palette_search_hits.clear();
                        session.palette_doc_hits.clear();
                        session.palette_search_error = Some(join.to_string());
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub fn select_agent(&mut self, agent_id: Option<String>, cx: &mut Context<Self>) {
        self.selected_agent_id = agent_id;
        self.clear_main_window_context_menu();
        cx.notify();
    }

    /// Draft text is owned by thread ID in the store so every window and pop-out shares it.
    pub fn set_composer_draft(&mut self, text: String, cx: &mut Context<Self>) {
        if let Some(thread) = self.coordinator_thread_id() {
            self.store.set_draft(&thread, &text);
        }
        self.composer_draft = text;
        cx.notify();
    }

    pub fn thread_draft(&self, thread_id: &str) -> String {
        if self.coordinator_thread_id().as_deref() == Some(thread_id) {
            return self.composer_draft.clone();
        }
        self.store
            .snapshot()
            .drafts
            .get(thread_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn set_thread_draft(&mut self, thread_id: &str, text: String, cx: &mut Context<Self>) {
        self.store.set_draft(thread_id, &text);
        if self.coordinator_thread_id().as_deref() == Some(thread_id) {
            self.composer_draft = text;
        }
        cx.notify();
    }

    pub fn clear_thread_draft_if_unchanged(
        &mut self,
        thread_id: &str,
        submitted: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let coord = self.coordinator_thread_id();
        let cleared = clear_thread_draft_if_unchanged(
            &self.store,
            thread_id,
            submitted,
            coord.as_deref(),
            &mut self.composer_draft,
        );
        if cleared {
            cx.notify();
        }
        cleared
    }

    /// Appends `quote` to `mission_id`'s coordinator draft without clobbering another active mission.
    pub fn append_quote_for_mission(
        &mut self,
        mission_id: &str,
        quote: &str,
        cx: &mut Context<Self>,
    ) {
        apply_quote_for_mission(
            &self.store,
            &self.snapshot,
            &self.active_mission_id,
            &mut self.composer_draft,
            mission_id,
            quote,
        );
        cx.notify();
    }

    pub fn toggle_command_palette(&mut self, cx: &mut Context<Self>) {
        self.command_palette_open = !self.command_palette_open;
        if !self.command_palette_open {
            self.command_palette_query.clear();
            self.reset_palette_search_state();
        } else {
            self.schedule_palette_search(cx);
        }
        cx.notify();
    }

    fn is_main_window_id(&self, window_id: Option<gpui::WindowId>) -> bool {
        match (window_id, self.main_window_id) {
            (None, _) => true,
            (Some(owner), Some(main_id)) => owner == main_id,
            (Some(owner), None) => !self.window_registry.values().any(
                |slot| matches!(slot, WindowSlot::Open(handle) if handle.window_id() == owner),
            ),
        }
    }

    fn context_menu_owned_by_main_window(&self) -> bool {
        self.context_menu
            .as_ref()
            .is_some_and(|menu| self.is_main_window_id(menu.window_id))
    }

    fn clear_main_window_context_menu(&mut self) {
        if self.context_menu_owned_by_main_window() {
            self.context_menu = None;
        }
    }

    pub fn open_context_menu(
        &mut self,
        agent_id: String,
        position: (f32, f32),
        cx: &mut Context<Self>,
    ) {
        self.open_context_menu_in_window(agent_id, position, None, cx);
    }

    pub fn open_context_menu_in_window(
        &mut self,
        agent_id: String,
        position: (f32, f32),
        window_id: Option<gpui::WindowId>,
        cx: &mut Context<Self>,
    ) {
        let target = self.resolve_agent_target(&agent_id);
        if self.is_main_window_id(window_id) {
            self.selected_agent_id = Some(agent_id.clone());
        }
        self.context_menu = Some(ContextMenuState {
            agent_id,
            position,
            target,
            selected_index: 0,
            window_id,
        });
        cx.notify();
    }

    pub fn open_context_menu_for_target(
        &mut self,
        target: AgentTarget,
        anchor: MenuAnchor,
        cx: &mut Context<Self>,
    ) {
        self.open_context_menu_for_target_in_window(target, anchor, None, cx);
    }

    pub fn open_context_menu_for_target_in_window(
        &mut self,
        target: AgentTarget,
        anchor: MenuAnchor,
        window_id: Option<gpui::WindowId>,
        cx: &mut Context<Self>,
    ) {
        if self.is_main_window_id(window_id) {
            self.selected_agent_id = Some(target.agent_id.clone());
        }
        self.context_menu = Some(ContextMenuState {
            agent_id: target.agent_id.clone(),
            position: anchor.as_tuple(),
            target: Some(target),
            selected_index: 0,
            window_id,
        });
        cx.notify();
    }

    /// True when an overlay owned by the main window should suppress main-window primary CTAs.
    pub fn main_window_overlay_open(&self) -> bool {
        self.import_modal_open
            || self.command_palette_open
            || self.route_picker_open
            || self.new_thread_popover_open
            || self.project_settings_project_id.is_some()
            || self.account_popover_open
            || self.context_menu_owned_by_main_window()
    }

    /// Escape: unwinds the top overlay layer only.
    pub fn dismiss_top_layer(&mut self, cx: &mut Context<Self>) {
        use crate::views::shortcuts::{DismissState, DismissTarget, resolve_dismiss_state};

        if self.import_modal_open {
            self.import_modal_open = false;
            cx.notify();
            return;
        }
        let target = resolve_dismiss_state(&DismissState {
            context_menu_open: self.context_menu_owned_by_main_window(),
            account_popover_open: self.account_popover_open,
            new_thread_popover_open: self.new_thread_popover_open,
            project_settings_open: self.project_settings_project_id.is_some(),
            route_picker_open: self.route_picker_open,
            command_palette_open: self.command_palette_open,
            shell_dropdown_open: false,
            recovery_drawer_open: self.recovery_drawer_open,
            queue_editor_open: self.queue_editor_open,
            drawer_open: self.drawer_open,
            inline_agent_open: self.inline_agent.is_some(),
            focused_subtree_active: self.tree_focused_subtree.is_some(),
            selected_agent_active: self.selected_agent_id.is_some(),
            settings_open: self.settings_open,
            management_open: self.active_management.is_some(),
        });
        match target {
            Some(DismissTarget::ContextMenu) => self.clear_main_window_context_menu(),
            Some(DismissTarget::AccountPopover) => self.account_popover_open = false,
            Some(DismissTarget::NewThreadPopover) => {
                self.set_new_thread_popover_open(false);
                self.new_thread_initial_project_id = None;
            }
            Some(DismissTarget::ProjectSettings) => {
                self.clear_project_settings_state(cx);
            }
            Some(DismissTarget::RoutePicker) => {
                self.route_picker_open = false;
                self.route_picker_target_agent = None;
            }
            Some(DismissTarget::CommandPalette) => {
                self.command_palette_open = false;
                self.command_palette_query.clear();
                self.reset_palette_search_state();
            }
            Some(DismissTarget::ShellDropdown) => {}
            Some(DismissTarget::RecoveryDrawer) => self.recovery_drawer_open = false,
            Some(DismissTarget::QueueEditor) => self.queue_editor_open = false,
            Some(DismissTarget::SidebarDrawer) => self.drawer_open = false,
            Some(DismissTarget::InlineAgent) => self.release_inline_agent(),
            Some(DismissTarget::FocusedSubtree) => self.tree_focused_subtree = None,
            Some(DismissTarget::SelectedAgent) => self.selected_agent_id = None,
            Some(DismissTarget::Settings) => self.settings_open = false,
            Some(DismissTarget::ManagementView) => {
                if matches!(self.active_management, Some(ManagementView::Onboarding(_))) {
                    self.fresh_onboarding_dismissed = true;
                }
                self.active_management = None;
            }
            None => {}
        }
        cx.notify();
    }

    pub fn dismiss_recovery_banner(&mut self, cx: &mut Context<Self>) {
        self.recovery_banner_dismissed = true;
        if let Some(banner) = self.snapshot.recovery_banner() {
            self.store.dismiss_recovery(&banner.recovery_id);
        }
        cx.notify();
    }

    // ---- mutations -------------------------------------------------------

    /// Runs `rpc` on the tokio runtime and folds the outcome back on the GPUI thread.
    fn run<T: Send + 'static>(
        &mut self,
        label: &'static str,
        rpc: Rpc<T>,
        cx: &mut Context<Self>,
        on_ok: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
    ) {
        let handle = self.rt.spawn(rpc);
        cx.spawn(async move |this, cx| {
            let outcome = handle.await;
            this.update(cx, |session, cx| {
                match outcome {
                    Ok(Ok(value)) => {
                        session.last_error = None;
                        on_ok(session, value, cx);
                    }
                    Ok(Err(error)) => {
                        tracing::warn!(%error, action = label, "mutation failed");
                        session.status_notice = None;
                        session.last_error = Some(format!("{label}: {error}"));
                    }
                    Err(join) => {
                        session.status_notice = None;
                        session.last_error = Some(format!("{label}: {join}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Runs a receipt-returning mutation, invoking `on_done` with `Ok(receipt)` on acceptance or `Err(message)` on rejection/failure.
    fn run_receipt_with_result(
        &mut self,
        label: &'static str,
        rpc: Rpc<v1::Receipt>,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(&mut Self, Result<v1::Receipt, String>, &mut Context<Self>) + 'static,
    ) {
        let handle = self.rt.spawn(rpc);
        cx.spawn(async move |this, cx| {
            let outcome = handle.await;
            this.update(cx, |session, cx| {
                let result = match outcome {
                    Ok(Ok(receipt)) => match classify_receipt(label, &receipt) {
                        ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
                            session.last_error = None;
                            Ok(receipt)
                        }
                        ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
                            tracing::warn!(reason = %message, action = label, "receipt rejected");
                            session.status_notice = None;
                            session.last_error = Some(message.clone());
                            Err(message)
                        }
                    },
                    Ok(Err(error)) => {
                        let message = format!("{label}: {error}");
                        tracing::warn!(%error, action = label, "mutation failed");
                        session.status_notice = None;
                        session.last_error = Some(message.clone());
                        Err(message)
                    }
                    Err(join) => {
                        let message = format!("{label}: {join}");
                        session.status_notice = None;
                        session.last_error = Some(message.clone());
                        Err(message)
                    }
                };
                on_done(session, result, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Runs a receipt-returning mutation, invoking `on_ok` only on Accepted or Completed receipts.
    fn run_receipt(
        &mut self,
        label: &'static str,
        rpc: Rpc<v1::Receipt>,
        cx: &mut Context<Self>,
        on_ok: impl FnOnce(&mut Self, v1::Receipt, &mut Context<Self>) + 'static,
    ) {
        self.run_receipt_with_result(label, rpc, cx, move |session, result, cx| {
            if let Ok(receipt) = result {
                on_ok(session, receipt, cx);
            }
        });
    }

    fn fail(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.status_notice = None;
        self.last_error = Some(message.into());
        cx.notify();
    }

    fn run_receipt_with_toast(
        &mut self,
        label: &'static str,
        rpc: Rpc<v1::Receipt>,
        success_toast: Option<&'static str>,
        cx: &mut Context<Self>,
        on_ok: impl FnOnce(&mut Self, v1::Receipt, &mut Context<Self>) + 'static,
    ) {
        let handle = self.rt.spawn(rpc);
        cx.spawn(async move |this, cx| {
            let outcome = handle.await;
            this.update(cx, |session, cx| {
                match outcome {
                    Ok(Ok(receipt)) => match classify_receipt(label, &receipt) {
                        ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
                            session.last_error = None;
                            on_ok(session, receipt, cx);
                            if let Some(title) = success_toast {
                                session.push_info_toast(title, None, cx);
                            }
                        }
                        ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
                            tracing::warn!(reason = %message, action = label, "receipt rejected");
                            session.status_notice = None;
                            session.last_error = Some(message.clone());
                            session.push_error_toast(message, None, cx);
                        }
                    },
                    Ok(Err(error)) => {
                        let message = format!("{label}: {error}");
                        tracing::warn!(%error, action = label, "mutation failed");
                        session.status_notice = None;
                        session.last_error = Some(message.clone());
                        session.push_error_toast(message, None, cx);
                    }
                    Err(join) => {
                        let message = format!("{label}: {join}");
                        session.status_notice = None;
                        session.last_error = Some(message.clone());
                        session.push_error_toast(message, None, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_thread(
        &mut self,
        project_id: String,
        worktree_policy: v1::WorktreePolicy,
        env_id: String,
        prompt: String,
        starting_route: Option<v1::RouteTarget>,
        cx: &mut Context<Self>,
    ) {
        self.create_thread_with_callback(
            project_id,
            worktree_policy,
            env_id,
            prompt,
            starting_route,
            cx,
            |accepted, _| accepted,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_thread_with_callback(
        &mut self,
        project_id: String,
        worktree_policy: v1::WorktreePolicy,
        env_id: String,
        prompt: String,
        starting_route: Option<v1::RouteTarget>,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(bool, &mut Context<Self>) -> bool + 'static,
    ) {
        self.create_thread_with_folders_and_callback(
            project_id,
            worktree_policy,
            env_id,
            prompt,
            starting_route,
            Vec::new(),
            cx,
            on_done,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_thread_with_folders_and_callback(
        &mut self,
        project_id: String,
        worktree_policy: v1::WorktreePolicy,
        env_id: String,
        prompt: String,
        mut starting_route: Option<v1::RouteTarget>,
        target_folders: Vec<String>,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(bool, &mut Context<Self>) -> bool + 'static,
    ) {
        if self.new_thread_submitting {
            let _ = on_done(false, cx);
            return;
        }
        if let Some(route) = starting_route.as_mut() {
            if route.environment_id.is_empty() && !env_id.is_empty() {
                route.environment_id = env_id;
            }
            if route.execution_mode.is_none() {
                let local_env = self.snapshot.environment_id.as_str();
                let mode = if !route.environment_id.is_empty() && route.environment_id != local_env
                {
                    v1::RouteExecutionMode::RemoteInferenceLocalExecution
                } else {
                    v1::RouteExecutionMode::LocalExecution
                };
                route.execution_mode = Some(mode as i32);
            }
        }
        let trimmed = prompt.trim();
        let (goal, title) = if trimmed.is_empty() {
            ("", Some("Untitled thread".to_owned()))
        } else {
            (trimmed, Some(trimmed.chars().take(60).collect::<String>()))
        };
        let stages_ref = (!self.default_workflow_stages.is_empty()).then(|| {
            let joined = self
                .default_workflow_stages
                .iter()
                .map(|stage| stage.to_ascii_lowercase())
                .collect::<Vec<_>>()
                .join(",");
            v1::Ref {
                kind: "stages".to_owned(),
                id: format!("workflow:{joined}"),
                revision: 1,
                environment_id: self.snapshot.environment_id.clone(),
            }
        });
        let rpc = self.store.create_mission_with_stages_and_folders(
            &project_id,
            goal,
            stages_ref,
            title,
            v1::RuntimeMode::ApprovalRequired,
            self.default_interaction_mode,
            worktree_policy,
            starting_route,
            target_folders,
        );
        self.new_thread_submit_seq = self.new_thread_submit_seq.wrapping_add(1);
        let submit_seq = self.new_thread_submit_seq;
        let submit_open_seq = self.new_thread_open_seq;
        let submitted_while_open = self.new_thread_popover_open;
        self.new_thread_submitting = true;
        cx.notify();
        let handle = self.rt.spawn(rpc);
        cx.spawn(async move |this, cx| {
            let outcome = handle.await;
            this.update(cx, |session, cx| {
                let is_current_submit = session.new_thread_submit_seq == submit_seq;
                if is_current_submit {
                    session.new_thread_submitting = false;
                }
                match outcome {
                    Ok(Ok(receipt)) => match classify_receipt("create thread", &receipt) {
                        ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
                            session.last_error = None;
                            let popover_belongs = is_current_submit
                                && submitted_while_open
                                && session.new_thread_popover_open
                                && session.new_thread_open_seq == submit_open_seq;
                            let should_close = on_done(
                                if submitted_while_open {
                                    popover_belongs
                                } else {
                                    is_current_submit
                                },
                                cx,
                            );
                            if popover_belongs && should_close {
                                session.set_new_thread_popover_open(false);
                            }
                            session.apply_store_snapshot(session.store.snapshot(), cx);
                            if !session.new_thread_popover_open
                                && let Some(new_id) = receipt
                                    .result
                                    .as_ref()
                                    .map(|r| r.id.clone())
                                    .filter(|id| !id.is_empty())
                            {
                                session.select_mission(new_id, cx);
                            }
                            session.push_info_toast("Thread created", None, cx);
                        }
                        ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
                            tracing::warn!(reason = %message, action = "create thread", "receipt rejected");
                            let _ = on_done(false, cx);
                            session.status_notice = None;
                            session.last_error = Some(message.clone());
                            session.push_error_toast(message, None, cx);
                        }
                    },
                    Ok(Err(error)) => {
                        let message = format!("create thread: {error}");
                        tracing::warn!(%error, action = "create thread", "mutation failed");
                        let _ = on_done(false, cx);
                        session.status_notice = None;
                        session.last_error = Some(message.clone());
                        session.push_error_toast(message, None, cx);
                    }
                    Err(join) => {
                        let message = format!("create thread: {join}");
                        let _ = on_done(false, cx);
                        session.status_notice = None;
                        session.last_error = Some(message.clone());
                        session.push_error_toast(message, None, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub fn handoff_agent_route(
        &mut self,
        agent_id: &str,
        handoff: StagedHandoff,
        cx: &mut Context<Self>,
    ) {
        let is_running =
            self.agent(agent_id).and_then(Self::agent_state) == Some(AgentState::Running);
        self.route_picker_open = false;
        self.route_picker_target_agent = None;
        if handoff.timing == HandoffTiming::AfterCurrentTurn && !is_running {
            let label = handoff.display_label.clone();
            self.staged_handoffs.insert(agent_id.to_owned(), handoff);
            self.backend_queued_handoffs.remove(agent_id);
            self.push_undo_toast(
                format!("Staged switch to {label}"),
                "Undo",
                ToastUndoAction::CancelStagedHandoff {
                    agent_id: agent_id.to_owned(),
                },
                cx,
            );
            return;
        }
        let account_opt = (!handoff.account_key.is_empty()).then(|| handoff.account_key.clone());
        let rpc = self.store.set_agent_route(
            agent_id,
            handoff.target_route.clone(),
            to_proto_context_policy(handoff.context_mode),
            to_proto_apply_timing(handoff.timing),
            account_opt,
        );
        let agent_key = agent_id.to_owned();
        let display_label = handoff.display_label.clone();
        let handle = self.rt.spawn(rpc);
        cx.spawn(async move |this, cx| {
            let outcome = handle.await;
            this.update(cx, |session, cx| {
                match outcome {
                    Ok(Ok(receipt)) => {
                        let latest_snapshot = session.store.snapshot();
                        let effective = (!receipt.client_request_id.is_empty())
                            .then(|| latest_snapshot.receipts.get(&receipt.client_request_id))
                            .flatten()
                            .unwrap_or(&receipt);
                        match classify_receipt("switch route", effective) {
                            ReceiptOutcome::Completed => {
                                session.last_error = None;
                                session.staged_handoffs.remove(&agent_key);
                                session.backend_queued_handoffs.remove(&agent_key);
                                let title = if display_label.is_empty() {
                                    "Switched route".to_owned()
                                } else {
                                    format!("Switched route to {display_label}")
                                };
                                session.push_info_toast(title, None, cx);
                            }
                            ReceiptOutcome::Accepted => {
                                session.last_error = None;
                                session.staged_handoffs.insert(agent_key.clone(), handoff);
                                session
                                    .backend_queued_handoffs
                                    .insert(agent_key, receipt.client_request_id);
                                session.push_info_toast(
                                    "Route switch queued for next turn",
                                    None,
                                    cx,
                                );
                            }
                            ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
                                tracing::warn!(reason = %message, action = "switch route", "receipt rejected");
                                let preserves_earlier_queued = session
                                    .backend_queued_handoffs
                                    .get(&agent_key)
                                    .is_some_and(|existing_id| {
                                        existing_id != &receipt.client_request_id
                                    });
                                if !preserves_earlier_queued {
                                    session.staged_handoffs.remove(&agent_key);
                                    session.backend_queued_handoffs.remove(&agent_key);
                                }
                                session.status_notice = None;
                                session.last_error = Some(message.clone());
                                session.push_error_toast(message, None, cx);
                            }
                        }
                    }
                    Ok(Err(error)) => {
                        let message = format!("switch route: {error}");
                        tracing::warn!(%error, action = "switch route", "mutation failed");
                        if !session.backend_queued_handoffs.contains_key(&agent_key) {
                            session.staged_handoffs.remove(&agent_key);
                        }
                        session.status_notice = None;
                        session.last_error = Some(message.clone());
                        session.push_error_toast(message, None, cx);
                    }
                    Err(join) => {
                        let message = format!("switch route: {join}");
                        if !session.backend_queued_handoffs.contains_key(&agent_key) {
                            session.staged_handoffs.remove(&agent_key);
                        }
                        session.status_notice = None;
                        session.last_error = Some(message.clone());
                        session.push_error_toast(message, None, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub fn cancel_staged_handoff(&mut self, agent_id: &str, cx: &mut Context<Self>) {
        if self.backend_queued_handoffs.contains_key(agent_id) {
            return;
        }
        if self.staged_handoffs.remove(agent_id).is_some() {
            cx.notify();
        }
    }

    pub fn failback_agent(&mut self, agent_id: &str, cx: &mut Context<Self>) {
        let pin_generation = self
            .snapshot
            .pins
            .get(agent_id)
            .map_or(0, |pin| pin.generation);
        let rpc = self.store.failback(agent_id, pin_generation);
        self.run_receipt_with_toast(
            "switch back",
            rpc,
            Some("Switched back to primary route"),
            cx,
            |_, _, _| {},
        );
    }

    pub fn stop_all_agents(&mut self, cx: &mut Context<Self>) {
        let mission_id = self.active_mission_id.clone();
        let rpc = self.store.stop_all(&mission_id);
        self.run_receipt_with_toast(
            "stop all",
            rpc,
            Some("Stopped all running agents"),
            cx,
            |_, _, _| {},
        );
    }

    pub fn resume_active_tree(&mut self, cx: &mut Context<Self>) {
        let mission_id = self.active_mission_id.clone();
        let rpc = self.store.resume_tree(&mission_id);
        self.run_receipt_with_toast(
            "resume thread",
            rpc,
            Some("Resumed thread"),
            cx,
            |_, _, _| {},
        );
    }

    pub fn agent_id_for_thread(&self, thread_id: &str) -> Option<String> {
        if let Some(target) = self
            .inline_agent
            .as_ref()
            .filter(|t| t.thread_id == thread_id)
        {
            return Some(target.agent_id.clone());
        }
        self.snapshot
            .agents
            .iter()
            .find(|(_, agent)| agent.thread_id == thread_id)
            .map(|(id, _)| id.clone())
    }

    fn take_local_staged_handoff(&mut self, agent_id: &str) -> Option<StagedHandoff> {
        if self.backend_queued_handoffs.contains_key(agent_id) {
            None
        } else {
            self.staged_handoffs.remove(agent_id)
        }
    }

    fn dispatch_send_with_staged_handoff(
        &mut self,
        req: StagedSendRequest,
        send_fn: impl FnOnce(AkortStore) -> Rpc<v1::Receipt> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let StagedSendRequest {
            label,
            agent_id,
            thread_id,
            expected_draft,
            handoff,
        } = req;
        let store = self.store.clone();
        let agent_for_rpc = agent_id.clone();
        let route = handoff.target_route.clone();
        let policy = to_proto_context_policy(handoff.context_mode);
        let account_opt = (!handoff.account_key.is_empty()).then(|| handoff.account_key.clone());
        let rpc: Rpc<v1::Receipt> = Box::pin(async move {
            let route_receipt = store
                .set_agent_route(
                    &agent_for_rpc,
                    route,
                    policy,
                    v1::RouteApplyTiming::Immediate,
                    account_opt,
                )
                .await?;
            match classify_receipt("switch route", &route_receipt) {
                ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {}
                ReceiptOutcome::Rejected(_) | ReceiptOutcome::Failed(_) => {
                    return Ok(route_receipt);
                }
            }
            send_fn(store).await
        });
        let display_label = handoff.display_label.clone();
        let handle = self.rt.spawn(rpc);
        cx.spawn(async move |this, cx| {
            let outcome = handle.await;
            this.update(cx, |session, cx| {
                match outcome {
                    Ok(Ok(receipt)) => match classify_receipt(label, &receipt) {
                        ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
                            session.last_error = None;
                            session.clear_thread_draft_if_unchanged(
                                &thread_id,
                                &expected_draft,
                                cx,
                            );
                            session.push_info_toast(
                                format!("Switched to {display_label} and sent"),
                                None,
                                cx,
                            );
                        }
                        ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
                            session.staged_handoffs.entry(agent_id).or_insert(handoff);
                            session.status_notice = None;
                            session.last_error = Some(message.clone());
                            session.push_error_toast(message, None, cx);
                        }
                    },
                    Ok(Err(error)) => {
                        let message = format!("{label}: {error}");
                        session.staged_handoffs.entry(agent_id).or_insert(handoff);
                        session.status_notice = None;
                        session.last_error = Some(message.clone());
                        session.push_error_toast(message, None, cx);
                    }
                    Err(join) => {
                        let message = format!("{label}: {join}");
                        session.staged_handoffs.entry(agent_id).or_insert(handoff);
                        session.status_notice = None;
                        session.last_error = Some(message.clone());
                        session.push_error_toast(message, None, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub fn send_or_queue_for_target(
        &mut self,
        target: &AgentTarget,
        text: String,
        cx: &mut Context<Self>,
    ) {
        let trimmed = text.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }
        let thread_id = target.thread_id.clone();
        let expected_draft = self.expected_draft_snapshot(&thread_id, &text);
        if let Some(handoff) = self.take_local_staged_handoff(&target.agent_id) {
            let thread_for_rpc = thread_id.clone();
            let text_for_rpc = trimmed;
            self.dispatch_send_with_staged_handoff(
                StagedSendRequest {
                    label: "send",
                    agent_id: target.agent_id.clone(),
                    thread_id,
                    expected_draft,
                    handoff,
                },
                move |store| store.enter_message(&thread_for_rpc, &text_for_rpc),
                cx,
            );
            return;
        }
        let rpc = self.store.enter_message(&thread_id, &trimmed);
        self.run_receipt_with_toast("send", rpc, None, cx, move |session, _receipt, cx| {
            session.clear_thread_draft_if_unchanged(&thread_id, &expected_draft, cx);
        });
    }

    pub fn steer_queue_item(
        &mut self,
        target: &AgentTarget,
        item_id: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(turn) = self.current_turn(&target.thread_id) else {
            self.fail("steer: no active turn", cx);
            self.push_error_toast("steer: no active turn", None, cx);
            return;
        };
        let method = if self.composer_steer_native {
            v1::SteerMethod::SendNow
        } else {
            v1::SteerMethod::SafeRestart
        };
        let rpc = self.store.steer_agent(
            &target.agent_id,
            &turn,
            method,
            None,
            Some(item_id.to_owned()),
        );
        self.run_receipt_with_toast(
            "steer queued item",
            rpc,
            Some("Promoted queued item to steer"),
            cx,
            |_, _, _| {},
        );
    }

    pub fn toggle_watch_pr(&mut self, pr_id: &str, cx: &mut Context<Self>) {
        let watched = self.snapshot.prs.get(pr_id).is_some_and(|pr| pr.watched);
        let next = !watched;
        let rpc = self.store.watch_pr(pr_id, next);
        self.run_receipt_with_toast(
            "watch PR",
            rpc,
            Some("PR watch preference saved locally"),
            cx,
            |_, _, _| {},
        );
    }

    pub fn approve_pr(&mut self, pr_id: &str, head_sha: &str, cx: &mut Context<Self>) {
        let rpc = self.store.approve_pr(pr_id, head_sha);
        self.run_receipt_with_toast(
            "approve PR",
            rpc,
            Some("PR approval recorded locally"),
            cx,
            |_, _, _| {},
        );
    }

    pub fn run_ready_lanes(&mut self, node_ids: Vec<String>, cx: &mut Context<Self>) {
        let mission_id = self.active_mission_id.clone();
        let rpc = self.store.run_ready(&mission_id, node_ids);
        self.run_receipt_with_toast(
            "run ready lanes",
            rpc,
            Some("Started ready lanes"),
            cx,
            |_, _, _| {},
        );
    }

    pub fn reconnect_account(
        &mut self,
        harness_key: &str,
        account_id: &str,
        pool_key: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let rpc = self
            .store
            .connect_account(harness_key, account_id, pool_key.as_deref());
        self.run_receipt_with_toast(
            "reconnect account",
            rpc,
            Some("Account reconnect recorded locally"),
            cx,
            |_, _, _| {},
        );
    }

    pub fn handoff_thread_to_environment(&mut self, env_id: &str, cx: &mut Context<Self>) {
        let mission_id = self.active_mission_id.clone();
        let checkpoint_ref = self
            .coordinator_agent_id()
            .and_then(|root| self.snapshot.pins.get(&root))
            .and_then(|pin| pin.checkpoint_ref.clone());
        let handoff_fence = self
            .active_mission()
            .and_then(|m| m.r#ref.as_ref())
            .map_or(2, |r| r.revision.saturating_add(1).max(2));
        let rpc = self
            .store
            .handoff_mission(&mission_id, env_id, checkpoint_ref, handoff_fence);
        self.run_receipt_with_toast(
            "handoff thread",
            rpc,
            Some("Handed off thread"),
            cx,
            |_, _, _| {},
        );
    }

    fn expected_draft_snapshot(&self, thread_id: &str, text: &str) -> String {
        let current = self.thread_draft(thread_id);
        if current == text || current.trim() == text {
            current
        } else {
            text.to_owned()
        }
    }

    /// Enter: sends when the target is idle with no backlog, otherwise queues. Text clears only on a receipt.
    pub fn send_or_queue_draft(&mut self, cx: &mut Context<Self>) {
        let raw_draft = self.composer_draft.clone();
        let text = raw_draft.trim().to_owned();
        let Some(thread) = self.coordinator_thread_id() else {
            return self.fail("send: no Coordinator thread", cx);
        };
        if text.is_empty() {
            return;
        }
        if let Some(agent_id) = self.coordinator_agent_id()
            && let Some(handoff) = self.take_local_staged_handoff(&agent_id)
        {
            let thread_for_rpc = thread.clone();
            let text_for_rpc = text;
            self.dispatch_send_with_staged_handoff(
                StagedSendRequest {
                    label: "send",
                    agent_id,
                    thread_id: thread,
                    expected_draft: raw_draft,
                    handoff,
                },
                move |store| store.enter_message(&thread_for_rpc, &text_for_rpc),
                cx,
            );
            return;
        }
        let rpc = self.store.enter_message(&thread, &text);
        self.run_receipt("send", rpc, cx, move |session, _receipt, cx| {
            session.clear_thread_draft_if_unchanged(&thread, &raw_draft, cx);
        });
    }

    /// Explicit Steer on the current turn; a stale turn is rejected and the draft is preserved.
    pub fn steer_now(&mut self, cx: &mut Context<Self>) {
        let raw_draft = self.composer_draft.clone();
        let text = raw_draft.trim().to_owned();
        let Some(agent_id) = self.composer_target_agent_id() else {
            return self.fail("steer: no target agent", cx);
        };
        let Some(turn) = self
            .agent(&agent_id)
            .and_then(|a| self.current_turn(&a.thread_id))
        else {
            return self.fail("steer: no active turn", cx);
        };
        let method = if self.composer_steer_native {
            v1::SteerMethod::SendNow
        } else {
            v1::SteerMethod::SafeRestart
        };
        let body = (!text.is_empty()).then_some(text);
        let rpc = self.store.steer_agent(&agent_id, &turn, method, body, None);
        let coord_thread = self.coordinator_thread_id();
        self.run_receipt("steer", rpc, cx, move |session, _receipt, cx| {
            if let Some(coord) = coord_thread {
                session.clear_thread_draft_if_unchanged(&coord, &raw_draft, cx);
            } else if session.composer_draft == raw_draft {
                session.composer_draft.clear();
            }
        });
    }

    pub fn queue_thread(&mut self, target: &AgentTarget, text: String, cx: &mut Context<Self>) {
        let trimmed = text.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }
        let thread_id = target.thread_id.clone();
        let expected_draft = self.expected_draft_snapshot(&thread_id, &text);
        let rpc = self.store.enter_message(&thread_id, &trimmed);
        self.run_receipt("queue", rpc, cx, move |session, _receipt, cx| {
            session.clear_thread_draft_if_unchanged(&thread_id, &expected_draft, cx);
        });
    }

    pub fn steer_thread(&mut self, target: &AgentTarget, text: String, cx: &mut Context<Self>) {
        let trimmed = text.trim().to_owned();
        let thread_id = target.thread_id.clone();
        let expected_draft = self.expected_draft_snapshot(&thread_id, &text);
        let Some(turn) = self.current_turn(&thread_id) else {
            return self.fail("steer: no active turn", cx);
        };
        let method = if self.composer_steer_native {
            v1::SteerMethod::SendNow
        } else {
            v1::SteerMethod::SafeRestart
        };
        let body = (!trimmed.is_empty()).then_some(trimmed);
        let rpc = self
            .store
            .steer_agent(&target.agent_id, &turn, method, body, None);
        self.run_receipt("steer", rpc, cx, move |session, _receipt, cx| {
            session.inline_steer_armed = false;
            session.clear_thread_draft_if_unchanged(&thread_id, &expected_draft, cx);
        });
    }

    pub fn stop_thread(
        &mut self,
        target: &AgentTarget,
        stop_subtree: bool,
        cx: &mut Context<Self>,
    ) {
        if stop_subtree {
            let agent_ref = self.agent(&target.agent_id).and_then(|a| a.r#ref.clone());
            let request = agent::build_stop_subtree_request(&self.store, target, agent_ref);
            let rpc = self.store.submit(Command::StopSubtree(request));
            self.run_receipt("stop subtree", rpc, cx, |_, _, _| {});
            return;
        }
        let turn = self.current_turn(&target.thread_id).unwrap_or_default();
        let rpc = self.store.stop_agent(&target.agent_id, &turn);
        self.run_receipt("stop", rpc, cx, |_, _, _| {});
    }

    pub fn restart_agent_fresh(&mut self, target: &AgentTarget, cx: &mut Context<Self>) {
        let request = agent::build_restart_agent_request(&self.store, target);
        let rpc = self.store.submit(Command::RestartAgent(request));
        self.run_receipt("restart agent", rpc, cx, |session, _receipt, _cx| {
            session.status_notice = Some("Restart requested (fresh context)".to_owned());
        });
    }

    pub fn set_watcher_enabled(
        &mut self,
        target: &AgentTarget,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        let rpc = agent::set_watcher_enabled_rpc(&self.store, target, enabled);
        let label = if enabled {
            "resume watcher"
        } else {
            "pause watcher"
        };
        let notice = if enabled {
            "Watcher resumed"
        } else {
            "Watcher paused"
        };
        let agent_id = target.agent_id.clone();
        self.run_receipt(label, rpc, cx, move |session, _receipt, _cx| {
            session.watcher_enabled_overrides.insert(agent_id, enabled);
            session.status_notice = Some(notice.to_owned());
        });
    }

    pub fn disable_watcher(&mut self, target: &AgentTarget, cx: &mut Context<Self>) {
        self.set_watcher_enabled(target, false, cx);
    }

    pub fn pin_to_grid(&mut self, agent_id: &str, cx: &mut Context<Self>) -> PinGridOutcome {
        let outcome = pin_or_toggle_grid_agent(&mut self.pinned_grid_ids, agent_id);
        match outcome {
            PinGridOutcome::Pinned => {
                self.last_error = None;
                self.status_notice = Some("Pinned to Grid".to_owned());
                self.selected_agent_id = Some(agent_id.to_owned());
                self.set_tab(PanelTab::Grid, cx);
            }
            PinGridOutcome::Unpinned => {
                self.last_error = None;
                self.status_notice = Some("Unpinned from Grid".to_owned());
                cx.notify();
            }
            PinGridOutcome::AtLimit => {
                self.fail(GRID_PIN_LIMIT_ERROR, cx);
            }
        }
        outcome
    }

    pub fn dispatch_agent_action(
        &mut self,
        target: AgentTarget,
        action: AgentAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if action == AgentAction::PopOutWindow {
            self.context_menu = None;
            self.open_or_focus_popout(target.popout_key(), window, cx);
            return;
        }
        let _ = self.dispatch_agent_action_without_window(target, action, cx);
    }

    pub fn dispatch_agent_action_without_window(
        &mut self,
        target: AgentTarget,
        action: AgentAction,
        cx: &mut Context<Self>,
    ) -> bool {
        self.context_menu = None;
        match action {
            AgentAction::OpenInline => {
                self.open_agent_inline(target, cx);
                true
            }
            AgentAction::PopOutWindow => false,
            AgentAction::PinToGrid => {
                let _ = self.pin_to_grid(&target.agent_id, cx);
                true
            }
            AgentAction::SteerNow => {
                self.open_agent_inline(target, cx);
                self.inline_steer_armed = true;
                cx.notify();
                true
            }
            AgentAction::SwitchModel => {
                self.open_route_picker_for(Some(target.agent_id), cx);
                true
            }
            AgentAction::FocusSubtree => {
                self.tree_focused_subtree = Some(target.agent_id.clone());
                self.selected_agent_id = Some(target.agent_id);
                self.back_to_tree(cx);
                true
            }
            AgentAction::ViewDetailsAndLogs => {
                self.selected_agent_id = Some(target.agent_id);
                self.active_details = DetailsSubView::Log;
                self.set_tab(PanelTab::Details, cx);
                true
            }
            AgentAction::CopyThreadLink => {
                let link = target.canonical_thread_link();
                cx.write_to_clipboard(ClipboardItem::new_string(link));
                self.last_error = None;
                self.status_notice = Some("Copied thread link".to_owned());
                cx.notify();
                true
            }
            AgentAction::RestartFresh => {
                self.restart_agent_fresh(&target, cx);
                true
            }
            AgentAction::StopAgentOrSubtree => {
                match operational_stop_kind(self.agent(&target.agent_id)) {
                    OperationalStopKind::Watcher => {
                        let paused = self.is_watcher_agent_paused(&target.agent_id);
                        self.set_watcher_enabled(&target, paused, cx);
                    }
                    OperationalStopKind::Subtree => self.stop_thread(&target, true, cx),
                    OperationalStopKind::SingleAgent => self.stop_thread(&target, false, cx),
                }
                true
            }
        }
    }

    pub fn stop_agent(&mut self, agent_id: &str, cx: &mut Context<Self>) {
        let turn = self
            .agent(agent_id)
            .and_then(|a| self.current_turn(&a.thread_id))
            .unwrap_or_default();
        let rpc = self.store.stop_agent(agent_id, &turn);
        self.run_receipt("stop", rpc, cx, |_, _, _| {});
    }

    pub fn pause_or_resume_tree(&mut self, cx: &mut Context<Self>) {
        let mission = self.active_mission_id.clone();
        let rpc = if self.is_paused() {
            self.store.resume_tree(&mission)
        } else {
            self.store.pause_tree(&mission)
        };
        self.run_receipt("pause tree", rpc, cx, |_, _, _| {});
    }

    pub fn answer_request(
        &mut self,
        request_id: &str,
        answer: v1::RequestAnswer,
        cx: &mut Context<Self>,
    ) {
        let rpc = self.store.answer_request(request_id, answer);
        self.run_receipt("answer", rpc, cx, |_, _, _| {});
    }

    pub fn triage_follow_up(
        &mut self,
        finding_id: &str,
        disposition: v1::TriageDisposition,
        reason: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let rpc = self
            .store
            .triage_finding(finding_id, disposition, reason, None);
        self.run_receipt("triage", rpc, cx, |_, _, _| {});
    }

    pub fn land_lane(&mut self, node_id: &str, head_sha: &str, cx: &mut Context<Self>) {
        let rpc = self.store.land_lane(node_id, head_sha);
        self.run_receipt("land lane", rpc, cx, |_, _, _| {});
    }

    pub fn set_account_status(
        &mut self,
        harness_id: &str,
        account_id: &str,
        status: v1::AccountLifecycleStatus,
        drain_policy: v1::AccountDrainPolicy,
        cx: &mut Context<Self>,
    ) {
        let rpc = self
            .store
            .set_account_status(harness_id, account_id, status, drain_policy);
        self.run_receipt("account status", rpc, cx, |_, _, _| {});
    }

    pub fn set_fallback_policy(
        &mut self,
        policy: v1::FallbackPolicy,
        entries: Vec<v1::FallbackEntry>,
        cx: &mut Context<Self>,
    ) {
        let rpc = self.store.set_fallback_policy(policy, entries);
        self.run_receipt("fallback policy", rpc, cx, |_, _, _| {});
    }

    /// Resume all: resolves the full unresolved set by cursor and submits bounded groups with fresh keys.
    pub fn resume_all_recovery(&mut self, cx: &mut Context<Self>) {
        let Some(banner) = self.snapshot.recovery_banner() else {
            return;
        };
        let rpc = self.store.retry_unresolved(&banner.recovery_id);
        self.run("resume all", rpc, cx, |_, _, _| {});
    }

    /// Shadow demo controls only; a gRPC session has no fault driver.
    pub fn inject_scenario(&mut self, input: ScenarioInput, cx: &mut Context<Self>) {
        let Some(shadow) = self.shadow.clone() else {
            return self.fail("scenario: Shadow controls unavailable on gRPC", cx);
        };
        self.run("scenario", shadow.inject(input), cx, |_, _, _| {});
    }

    // ---- windows ---------------------------------------------------------

    /// Focuses a live pop-out for `key`, coalesces a pending open, or opens one sharing this session.
    pub fn open_or_focus_popout(
        &mut self,
        key: WindowKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.window_registry.get(&key).copied() {
            Some(WindowSlot::Opening) => return,
            Some(WindowSlot::Open(handle)) => {
                if handle
                    .update(cx, |_, window, _| window.activate_window())
                    .is_ok()
                {
                    return;
                }
                self.window_registry.remove(&key);
            }
            None => {}
        }
        self.window_registry
            .insert(key.clone(), WindowSlot::Opening);
        let title = self.popout_title(&key);
        let bounds = Bounds::centered(
            window.display(cx).map(|d| d.id()),
            size(px(1100.0), px(820.0)),
            cx,
        );
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some(title.into()),
                ..Default::default()
            }),
            app_id: Some("akort".to_owned()),
            ..Default::default()
        };
        let session = cx.entity();
        let view_key = key.clone();
        let task = cx.open_window(options, move |window, cx| {
            cx.new(|cx| crate::views::popout::PopoutView::new(session, view_key, window, cx))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |session, cx| {
                match result {
                    Ok(handle) => {
                        session
                            .window_registry
                            .insert(key, WindowSlot::Open(handle.into()));
                    }
                    Err(error) => {
                        session.window_registry.remove(&key);
                        session.last_error = Some(format!("open window: {error}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Project, mission, target and machine, per the window title contract.
    pub fn popout_title(&self, key: &WindowKey) -> String {
        let mission = self
            .snapshot
            .missions
            .get(&key.mission_id)
            .map_or(key.mission_id.as_str(), |m| m.title.as_str());
        let target = match key.surface {
            PopoutSurface::Agent => self
                .agent(&key.target_id)
                .map_or(key.target_id.as_str(), |a| a.title.as_str()),
            surface => surface.label(),
        };
        format!("{mission} · {target} · {}", self.snapshot.environment_id)
    }

    // ---- deterministic boards -------------------------------------------

    /// Configures the exact board state for a capture stem; unknown stems are rejected.
    pub fn apply_initial_view(&mut self, view_stem: &str) -> Result<(), String> {
        if !VIEW_STEMS.contains(&view_stem) {
            return Err(format!("unknown view `{view_stem}`"));
        }
        use ManagementView::{Environments, Onboarding, Routing};
        let mut tab = PanelTab::Tree;
        let mut management = None;
        self.release_inline_agent();
        self.settings_open = false;
        self.drawer_open = false;
        self.set_new_thread_popover_open(false);
        self.new_thread_submitting = false;
        self.new_thread_submit_seq = self.new_thread_submit_seq.wrapping_add(1);
        self.account_popover_open = false;
        self.route_picker_target_agent = None;
        self.recovery_drawer_open = false;
        self.queue_editor_open = false;
        self.tree_expanded_decks.clear();
        self.pending_reveal_agent = None;
        self.staged_handoffs.clear();
        self.backend_queued_handoffs.clear();
        self.capture_hover_agent = None;
        self.capture_menu_agent = None;
        self.reset_page_state();
        self.command_palette_open = false;
        self.command_palette_query.clear();
        self.reset_palette_search_state();
        self.import_modal_open = false;
        self.schedule_form_open = false;
        self.route_picker_open = false;
        self.selected_agent_id = None;
        self.context_menu = None;
        self.watcher_enabled_overrides.clear();
        self.tree_pan = (0.0, 0.0);
        self.tree_zoom = 1.0;
        self.tree_camera_custom = false;
        match view_stem {
            "101-focused" | "201-portrait" => {}
            "102-veteran" | "122-command-center-4k" => {
                self.capture_hover_agent = Some(AGENT_MAP_VIEW.to_owned());
            }
            "103-grid" => tab = PanelTab::Grid,
            "104-plan" => {
                tab = PanelTab::Plan;
                self.plan_sub_view = PlanSubView::Canvas;
            }
            "105-pools" => management = Some(Routing(RoutingTab::Pools)),
            "106-matrix" => management = Some(Routing(RoutingTab::Matrix)),
            "108-prs" => {
                tab = PanelTab::Prs;
                self.selected_pr_id = PR_248.to_owned();
                self.pr_sub_tab = PrSubTab::Overview;
            }
            "109-needs-you" | "113-inbox" => tab = PanelTab::NeedsYou,
            "110-resources" => {
                tab = PanelTab::Details;
                self.active_details = DetailsSubView::Resources;
            }
            "111-ownership" => {
                tab = PanelTab::Details;
                self.active_details = DetailsSubView::Ownership;
            }
            "112-contracts" => {
                tab = PanelTab::Details;
                self.active_details = DetailsSubView::Contracts;
            }
            "114-landing" => {
                tab = PanelTab::Plan;
                self.plan_sub_view = PlanSubView::LandLane;
            }
            "115-change" => {
                tab = PanelTab::Prs;
                self.selected_pr_id = PR_248.to_owned();
                self.pr_sub_tab = PrSubTab::Changes;
                self.pr_diff_open = true;
            }
            "116-mcp" => management = Some(Routing(RoutingTab::Mcp)),
            "117-machines" => management = Some(Environments(EnvTab::Machines)),
            "118-launch" => management = Some(Onboarding(OnboardingStep::Launch)),
            "123-findings" => {
                tab = PanelTab::Plan;
                self.plan_sub_view = PlanSubView::Findings;
            }
            "124-registry" => management = Some(Routing(RoutingTab::Registry)),
            "125-route-picker" => {
                self.selected_agent_id = Some(AGENT_MAP_VIEW.to_owned());
                self.route_picker_open = true;
            }
            "126-role-routing" => management = Some(Routing(RoutingTab::Roles)),
            "127-connect" => management = Some(Environments(EnvTab::Connect)),
            "128-usage" => management = Some(Routing(RoutingTab::Usage)),
            "129-command-palette" => self.command_palette_open = true,
            "130-agent-menu" => {
                self.selected_agent_id = Some(AGENT_MAP_VIEW.to_owned());
                self.capture_menu_agent = Some(AGENT_MAP_VIEW.to_owned());
                self.context_menu = Some(ContextMenuState {
                    agent_id: AGENT_MAP_VIEW.to_owned(),
                    position: (832.0, 468.0),
                    target: self.resolve_agent_target(AGENT_MAP_VIEW),
                    selected_index: 0,
                    window_id: None,
                });
            }
            "131-inline-agent-chat" => {
                let target = self
                    .resolve_agent_target(AGENT_MAP_VIEW)
                    .unwrap_or_else(|| AgentTarget {
                        mission_id: self.active_mission_id.clone(),
                        agent_id: AGENT_MAP_VIEW.to_owned(),
                        thread_id: THREAD_MAP_VIEW.to_owned(),
                    });
                self.open_agent_inline_headless(target);
            }
            "imports" => {
                self.hydrate_seeded_shadow_imports();
                self.import_modal_open = true;
            }
            "w2-tree" | "w2-4k" => {
                self.dev_mode = false;
                tab = PanelTab::Tree;
            }
            "w2-new-thread-popover" => {
                self.dev_mode = false;
                tab = PanelTab::Tree;
                self.set_new_thread_popover_open(true);
            }
            "w2-context-handoff" => {
                self.dev_mode = false;
                tab = PanelTab::Tree;
                let target = self
                    .resolve_agent_target(AGENT_MAP_VIEW)
                    .unwrap_or_else(|| AgentTarget {
                        mission_id: self.active_mission_id.clone(),
                        agent_id: AGENT_MAP_VIEW.to_owned(),
                        thread_id: THREAD_MAP_VIEW.to_owned(),
                    });
                self.open_agent_inline_headless(target);
                self.selected_agent_id = Some(AGENT_MAP_VIEW.to_owned());
                self.route_picker_target_agent = Some(AGENT_MAP_VIEW.to_owned());
                self.route_picker_open = true;
            }
            "w2-account-popover" => {
                self.dev_mode = false;
                tab = PanelTab::Tree;
                self.account_popover_open = true;
            }
            "w2-environments-3mode" => {
                self.dev_mode = false;
                management = Some(Environments(EnvTab::Connect));
                self.remote_connect_mode = RemoteConnectMode::TailscalePairing;
            }
            "w2-portrait" => {
                self.dev_mode = false;
                tab = PanelTab::Tree;
                self.portrait_fraction = 0.45;
            }
            "w2-onboarding-connect" => {
                self.dev_mode = false;
                self.active_mission_id.clear();
                management = Some(Onboarding(OnboardingStep::Connect));
            }
            "w2-onboarding-project" => {
                self.hydrate_seeded_shadow_imports();
                self.dev_mode = false;
                self.active_mission_id.clear();
                management = Some(Onboarding(OnboardingStep::Project));
            }
            "w2-onboarding-stages" => {
                self.dev_mode = false;
                self.active_mission_id.clear();
                management = Some(Onboarding(OnboardingStep::Stages));
            }
            "w2-onboarding-launch" => {
                self.dev_mode = false;
                self.active_mission_id.clear();
                management = Some(Onboarding(OnboardingStep::Launch));
            }
            _ => (tab, management) = self.apply_page_stem(view_stem),
        }
        self.previous_tab = PanelTab::Tree;
        self.active_tab = tab;
        self.active_management = management;
        Ok(())
    }
}

fn coordinator_thread_id_in_snapshot(snapshot: &StoreSnapshot, mission_id: &str) -> Option<String> {
    let root = &snapshot.missions.get(mission_id)?.root_id;
    snapshot.agents.get(root).map(|a| a.thread_id.clone())
}

fn append_quote_text(existing: &str, quote: &str) -> String {
    if existing.trim().is_empty() {
        quote.to_owned()
    } else {
        format!("{} {quote}", existing.trim_end())
    }
}

fn apply_quote_for_mission(
    store: &AkortStore,
    snapshot: &StoreSnapshot,
    active_mission_id: &str,
    composer_draft: &mut String,
    mission_id: &str,
    quote: &str,
) {
    let is_active = mission_id == active_mission_id;
    let coord_thread = coordinator_thread_id_in_snapshot(snapshot, mission_id);
    let store_draft = if is_active {
        None
    } else {
        coord_thread
            .as_deref()
            .and_then(|t| store.snapshot().drafts.get(t).cloned())
    };
    let existing = if is_active {
        composer_draft.as_str()
    } else {
        store_draft.as_deref().unwrap_or("")
    };
    let next = append_quote_text(existing, quote);
    if let Some(thread) = coord_thread {
        store.set_draft(&thread, &next);
    }
    if is_active {
        *composer_draft = next;
    }
}

/// Wave 4 seam: Wave 4 rows are not streamed as row deltas, so each mutation refreshes its collection on success.
impl DesktopSession {
    // ---- Wave 4 selectors ------------------------------------------------

    pub fn model_approval_policy(
        &self,
        role_key: &str,
        model_key: &str,
    ) -> Option<&v1::ModelApprovalPolicy> {
        self.snapshot
            .model_approval_policies
            .get(&(role_key.to_owned(), model_key.to_owned()))
    }

    pub fn model_approval_policies(&self) -> Vec<&v1::ModelApprovalPolicy> {
        sorted_model_approval_policies(&self.snapshot)
    }

    pub fn open_model_approvals(&self) -> Vec<(&v1::OwnerRequest, &v1::ModelApprovalBody)> {
        self.snapshot.open_model_approvals()
    }

    pub fn open_browser_origin_approvals(
        &self,
    ) -> Vec<(&v1::OwnerRequest, &v1::BrowserOriginApprovalBody)> {
        self.snapshot.open_browser_origin_approvals()
    }

    pub fn needs_you_kind(req: &v1::OwnerRequest) -> akort_client::NeedsYouKind {
        StoreSnapshot::needs_you_kind(req)
    }

    pub fn tab_bindings_for_mission(&self, mission_id: &str) -> Vec<&v1::BrowserTabBinding> {
        self.snapshot.tab_bindings_for_mission(mission_id)
    }

    pub fn tab_bindings_for_actor(&self, actor_id: &str) -> Vec<&v1::BrowserTabBinding> {
        self.snapshot.tab_bindings_for_actor(actor_id)
    }

    pub fn design_gate(&self, node_id: &str) -> Option<&v1::DesignGate> {
        self.snapshot.design_gate(node_id)
    }

    pub fn design_artifact(&self, artifact_id: &str) -> Option<&v1::DesignArtifact> {
        self.snapshot.design_artifact(artifact_id)
    }

    pub fn design_artifacts_for_node(&self, node_id: &str) -> Vec<&v1::DesignArtifact> {
        self.snapshot.design_artifacts_for_node(node_id)
    }

    pub fn plan_adoption(&self, node_id: &str) -> Option<&v1::PlanAdoption> {
        self.snapshot.plan_adoption(node_id)
    }

    pub fn plan_adoptions(&self) -> Vec<&v1::PlanAdoption> {
        self.snapshot.live_plan_adoptions()
    }

    pub fn adoptions_for_agent(&self, agent_id: &str) -> Vec<&v1::PlanAdoption> {
        self.snapshot.adoptions_for_agent(agent_id)
    }

    pub fn thread_read_grants(&self) -> Vec<&v1::ThreadReadGrant> {
        sorted_thread_read_grants(&self.snapshot)
    }

    pub fn active_thread_read_grants(&self, thread_id: &str) -> Vec<&v1::ThreadReadGrant> {
        self.snapshot.active_thread_read_grants(thread_id)
    }

    pub fn thread_read_grants_for_grantee(&self, grantee_id: &str) -> Vec<&v1::ThreadReadGrant> {
        self.snapshot.thread_read_grants_for_grantee(grantee_id)
    }

    pub fn account_sources(&self) -> Vec<&v1::AccountSource> {
        sorted_account_sources(&self.snapshot)
    }

    pub fn account_sources_for_harness(&self, harness_key: &str) -> Vec<&v1::AccountSource> {
        self.snapshot.account_sources_for_harness(harness_key)
    }

    pub fn account_source_status(
        &self,
        source_id: &str,
    ) -> Option<akort_client::AccountSourceStatus<'_>> {
        self.snapshot.account_source_status(source_id)
    }

    pub fn import_manifests(&self) -> Vec<&v1::ImportManifest> {
        sorted_import_manifests(&self.snapshot)
    }

    pub fn import_manifest(&self, manifest_id: &str) -> Option<&v1::ImportManifest> {
        self.snapshot.import_manifests.get(manifest_id)
    }

    pub fn import_items(&self, manifest_id: &str) -> Vec<&v1::ImportItem> {
        self.snapshot.import_items_for_manifest(manifest_id)
    }

    pub fn update_status(&self) -> Option<&v1::UpdateStatus> {
        self.snapshot.update_status()
    }

    pub fn update_phase(&self) -> Option<v1::UpdatePhase> {
        self.snapshot.update_phase()
    }

    pub fn has_available_update(&self) -> bool {
        self.snapshot.has_available_update()
    }

    pub fn has_staged_update(&self) -> bool {
        self.snapshot.has_staged_update()
    }

    pub fn pr_guide(&self, pr_id: &str) -> Vec<&v1::GuideEntry> {
        self.snapshot.pr_guide(pr_id)
    }

    pub fn is_pr_guide_stale(&self, pr_id: &str) -> bool {
        self.snapshot.is_pr_guide_stale(pr_id)
    }

    pub fn pr_checks(&self, pr_id: &str) -> Vec<&v1::PrCheck> {
        self.snapshot.pr_checks(pr_id)
    }

    pub fn pr_threads(&self, pr_id: &str) -> Vec<&v1::ReviewThread> {
        self.snapshot.pr_threads(pr_id)
    }

    pub fn pr_changes(&self, pr_id: &str) -> Vec<&v1::ChangedFile> {
        self.snapshot.pr_changes(pr_id)
    }

    pub fn pr_hunks(&self, file_id: &str) -> Vec<&v1::Hunk> {
        self.snapshot.pr_hunks(file_id)
    }

    pub fn thread_markers(&self, thread_id: &str) -> Vec<&v1::Marker> {
        self.snapshot.thread_markers(thread_id)
    }

    pub fn transcript_items_for_thread(&self, thread_id: &str) -> Vec<&v1::TranscriptItem> {
        self.snapshot.thread_transcript(thread_id)
    }

    pub fn transcript_attachments_for_thread(
        &self,
        thread_id: &str,
    ) -> Vec<(&v1::TranscriptItem, &v1::Attachment)> {
        transcript_attachments_for_thread(&self.snapshot, thread_id)
    }

    // ---- Wave 4 model approvals & browser bridge -------------------------

    pub fn refresh_model_approval_policy(
        &mut self,
        role_key: &str,
        model_key: &str,
        cx: &mut Context<Self>,
    ) {
        let rpc = self.store.model_approval_policy(role_key, model_key);
        self.run("refresh model approval policy", rpc, cx, |_, _, _| {});
    }

    pub fn set_model_approval_policy(
        &mut self,
        policy: v1::ModelApprovalPolicy,
        cx: &mut Context<Self>,
    ) {
        let (role_key, model_key) = (policy.role_key.clone(), policy.model_key.clone());
        let rpc = self.store.set_model_approval_policy(policy);
        self.run_receipt("model approval policy", rpc, cx, move |s, _, cx| {
            s.refresh_model_approval_policy(&role_key, &model_key, cx)
        });
    }

    pub fn approve_model(
        &mut self,
        request_id: &str,
        binding: v1::ModelApprovalBinding,
        cx: &mut Context<Self>,
    ) {
        let rpc = self.store.approve_model(request_id, binding);
        self.run_receipt("approve model", rpc, cx, |_, _, _| {});
    }

    pub fn deny_model(&mut self, request_id: &str, cx: &mut Context<Self>) {
        let rpc = self.store.deny_model(request_id);
        self.run_receipt("deny model", rpc, cx, |_, _, _| {});
    }

    pub fn answer_browser_origin_approval(
        &mut self,
        request_id: &str,
        decision: v1::ApprovalDecision,
        cx: &mut Context<Self>,
    ) {
        let rpc = self
            .store
            .answer_browser_origin_approval(request_id, decision);
        self.run_receipt("browser origin approval", rpc, cx, |_, _, _| {});
    }

    pub fn refresh_tab_bindings(&mut self, cx: &mut Context<Self>) {
        let rpc = self.store.refresh_tab_bindings();
        self.run("refresh tab bindings", rpc, cx, |_, _, _| {});
    }

    pub fn bind_tab(&mut self, binding: v1::BrowserTabBinding, cx: &mut Context<Self>) {
        let rpc = self.store.bind_tab(binding);
        self.run_receipt("bind tab", rpc, cx, |s, _, cx| s.refresh_tab_bindings(cx));
    }

    pub fn unbind_tab(&mut self, binding_id: &str, cx: &mut Context<Self>) {
        let rpc = self.store.unbind_tab(binding_id);
        self.run_receipt("unbind tab", rpc, cx, |s, _, cx| s.refresh_tab_bindings(cx));
    }

    /// Mints a bridge token for a view to display; token details never enter the snapshot.
    pub fn mint_bridge_token(
        &self,
        profile_id: &str,
        ttl_secs: Option<u32>,
    ) -> Rpc<v1::MintBridgeTokenResponse> {
        self.store.mint_bridge_token(profile_id, ttl_secs)
    }

    pub fn revoke_bridge_token(&mut self, token_id: &str, cx: &mut Context<Self>) {
        let rpc = self.store.revoke_bridge_token(token_id);
        self.run_receipt("revoke bridge token", rpc, cx, |s, _, cx| {
            s.refresh_tab_bindings(cx)
        });
    }

    // ---- Wave 4 design gate & inspector ----------------------------------

    pub fn refresh_design_gate(&mut self, node_id: &str, cx: &mut Context<Self>) {
        let rpc = self.store.design_gate(node_id);
        self.run("refresh design gate", rpc, cx, |_, _, _| {});
    }

    /// Streams artifact bytes for a view to consume; bytes never enter the snapshot.
    pub fn fetch_artifact(
        &self,
        target: v1::Target,
        artifact_id: &str,
        expected_sha256: &str,
    ) -> Rpc<akort_client::ArtifactStream> {
        self.store
            .fetch_artifact(target, artifact_id, expected_sha256, 0)
    }

    pub fn fetch_design_artifact(
        &self,
        node_id: &str,
        artifact_id: &str,
        expected_sha256: &str,
    ) -> Rpc<akort_client::ArtifactStream> {
        let target = build_design_artifact_target(
            &self.snapshot,
            &self.store.scope().environment_id,
            &self.active_mission_id,
            node_id,
        );
        self.fetch_artifact(target, artifact_id, expected_sha256)
    }

    fn run_design_receipt(
        &mut self,
        label: &'static str,
        node_id: &str,
        rpc: Rpc<v1::Receipt>,
        cx: &mut Context<Self>,
    ) {
        let node_id = node_id.to_owned();
        self.run_receipt(label, rpc, cx, move |s, _, cx| {
            s.refresh_design_gate(&node_id, cx)
        });
    }

    pub fn attach_design_path(
        &mut self,
        node_id: &str,
        path: &str,
        content_digest: &str,
        cx: &mut Context<Self>,
    ) {
        let rpc = self.store.attach_design_path(node_id, path, content_digest);
        self.run_design_receipt("attach design", node_id, rpc, cx);
    }

    pub fn attach_design_external(
        &mut self,
        node_id: &str,
        external_ref: &str,
        content_digest: &str,
        cx: &mut Context<Self>,
    ) {
        let rpc = self
            .store
            .attach_design_external(node_id, external_ref, content_digest);
        self.run_design_receipt("attach design", node_id, rpc, cx);
    }

    pub fn approve_design(
        &mut self,
        node_id: &str,
        reviewed_structural_revision: u64,
        artifact_revision: u64,
        content_digest: &str,
        cx: &mut Context<Self>,
    ) {
        let rpc = self.store.approve_design(
            node_id,
            reviewed_structural_revision,
            artifact_revision,
            content_digest,
        );
        self.run_design_receipt("approve design", node_id, rpc, cx);
    }

    pub fn revise_design(
        &mut self,
        node_id: &str,
        reviewed_structural_revision: u64,
        artifact_revision: u64,
        feedback: &str,
        cx: &mut Context<Self>,
    ) {
        let rpc = self.store.revise_design(
            node_id,
            reviewed_structural_revision,
            artifact_revision,
            feedback,
        );
        self.run_design_receipt("revise design", node_id, rpc, cx);
    }

    pub fn waive_design(
        &mut self,
        node_id: &str,
        reviewed_structural_revision: u64,
        reason: &str,
        cx: &mut Context<Self>,
    ) {
        let rpc = self
            .store
            .waive_design_gate(node_id, reviewed_structural_revision, reason);
        self.run_design_receipt("waive design gate", node_id, rpc, cx);
    }

    /// The daemon revokes a waiver through `ReviseDesign` aimed at the waiver's revision.
    pub fn revoke_design_waiver(
        &mut self,
        node_id: &str,
        reviewed_structural_revision: u64,
        waiver_revision: u64,
        reason: &str,
        cx: &mut Context<Self>,
    ) {
        let rpc = self.store.revise_design(
            node_id,
            reviewed_structural_revision,
            waiver_revision,
            reason,
        );
        self.run_design_receipt("revoke design waiver", node_id, rpc, cx);
    }

    // ---- Wave 4 adoption & cross-read ------------------------------------

    pub fn refresh_lane_inspection(&mut self, node_id: &str, cx: &mut Context<Self>) {
        let rpc = self.store.lane_inspection(node_id);
        self.run("refresh lane inspection", rpc, cx, |_, _, _| {});
    }

    pub fn adopt_agent(&mut self, node_id: &str, agent_id: &str, cx: &mut Context<Self>) {
        let rpc = self.store.adopt_agent(node_id, agent_id);
        let node_id = node_id.to_owned();
        self.run_receipt("adopt agent", rpc, cx, move |s, _, cx| {
            s.refresh_lane_inspection(&node_id, cx)
        });
    }

    pub fn refresh_thread_read_grants(&mut self, cx: &mut Context<Self>) {
        let rpc = self.store.refresh_thread_read_grants();
        self.run("refresh thread read grants", rpc, cx, |_, _, _| {});
    }

    pub fn create_thread_read_grant(
        &mut self,
        thread_id: &str,
        grantee_id: &str,
        grantee_kind: v1::ThreadReadGranteeKind,
        cx: &mut Context<Self>,
    ) {
        let rpc = self
            .store
            .create_thread_read_grant(thread_id, grantee_id, grantee_kind);
        self.run_receipt("grant thread read", rpc, cx, |s, _, cx| {
            s.refresh_thread_read_grants(cx)
        });
    }

    pub fn revoke_thread_read_grant(&mut self, grant_id: &str, cx: &mut Context<Self>) {
        let rpc = self.store.revoke_thread_read_grant(grant_id);
        self.run_receipt("revoke thread read", rpc, cx, |s, _, cx| {
            s.refresh_thread_read_grants(cx)
        });
    }

    // ---- Wave 4 account sources ------------------------------------------

    pub fn refresh_account_sources(&mut self, cx: &mut Context<Self>) {
        let rpc = self.store.refresh_account_sources();
        self.run("refresh account sources", rpc, cx, |_, _, _| {});
    }

    pub fn refresh_harnesses(&mut self, cx: &mut Context<Self>) {
        let rpc = self.store.refresh_harnesses();
        self.run("refresh harnesses", rpc, cx, |_, _, _| {});
    }

    pub fn reset_onboarding_batches(&mut self) {
        self.onboarding_accounts_batch_seq = self.onboarding_accounts_batch_seq.wrapping_add(1);
        self.onboarding_workspaces_batch_seq = self.onboarding_workspaces_batch_seq.wrapping_add(1);
        self.onboarding_accounts_batch = OnboardingBatchState::default();
        self.onboarding_workspaces_batch = OnboardingBatchState::default();
    }

    pub fn set_default_workflow(
        &mut self,
        mode: v1::InteractionMode,
        stages: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        self.default_interaction_mode = mode;
        self.default_workflow_stages = stages
            .into_iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        cx.notify();
    }

    pub fn add_named_account_sources_batch(
        &mut self,
        items: Vec<(String, v1::AccountSource, Option<String>)>,
        advance_on_success: Option<OnboardingStep>,
        cx: &mut Context<Self>,
    ) {
        if self.onboarding_accounts_batch.phase == OnboardingBatchPhase::Running {
            return;
        }
        let origin_step = match self.active_management {
            Some(ManagementView::Onboarding(step)) => Some(step),
            _ => None,
        };
        self.onboarding_accounts_batch_seq = self.onboarding_accounts_batch_seq.wrapping_add(1);
        let batch_seq = self.onboarding_accounts_batch_seq;
        if items.is_empty() {
            self.onboarding_accounts_batch = OnboardingBatchState {
                phase: OnboardingBatchPhase::Succeeded,
                total: 0,
                completed: 0,
                succeeded: 0,
                failed: 0,
                errors: Vec::new(),
            };
            if let (Some(origin), Some(step)) = (origin_step, advance_on_success)
                && self.active_management == Some(ManagementView::Onboarding(origin))
            {
                self.active_management = Some(ManagementView::Onboarding(step));
            }
            cx.notify();
            return;
        }
        self.onboarding_accounts_batch = OnboardingBatchState {
            phase: OnboardingBatchPhase::Running,
            total: items.len(),
            completed: 0,
            succeeded: 0,
            failed: 0,
            errors: Vec::new(),
        };
        cx.notify();

        let store = self.store.clone();
        let rt = self.rt.clone();
        cx.spawn(async move |this, cx| {
            for (label, source, import_source_path) in items {
                let item_store = store.clone();
                let item_label = label.clone();
                let outcome = rt
                    .spawn(async move {
                        let receipt = item_store
                            .add_account_source_with_import(source, import_source_path)
                            .await
                            .map_err(|e| format!("{item_label}: {e}"))?;
                        require_completed_receipt(&item_label, &receipt)
                    })
                    .await;
                let step_result = match outcome {
                    Ok(res) => res,
                    Err(join) => Err(format!("{label}: {join}")),
                };
                let alive = this.update(cx, |session, cx| {
                    if session.onboarding_accounts_batch_seq != batch_seq {
                        return false;
                    }
                    session.onboarding_accounts_batch.completed += 1;
                    match step_result {
                        Ok(()) => session.onboarding_accounts_batch.succeeded += 1,
                        Err(reason) => {
                            tracing::warn!(%reason, "onboarding account batch item failed");
                            session.onboarding_accounts_batch.failed += 1;
                            session.onboarding_accounts_batch.errors.push(reason);
                        }
                    }
                    cx.notify();
                    true
                });
                if !matches!(alive, Ok(true)) {
                    return;
                }
            }

            let refresh_store = store.clone();
            let _ = rt
                .spawn(async move {
                    if let Err(error) = refresh_store.refresh_account_sources().await {
                        tracing::warn!(%error, "onboarding account batch refresh_account_sources failed");
                    }
                    if let Err(error) = refresh_store.refresh_harnesses().await {
                        tracing::warn!(%error, "onboarding account batch refresh_harnesses failed");
                    }
                })
                .await;

            this.update(cx, |session, cx| {
                if session.onboarding_accounts_batch_seq != batch_seq {
                    return;
                }
                session.apply_store_snapshot(session.store.snapshot(), cx);
                let ok = session.onboarding_accounts_batch.failed == 0;
                session.onboarding_accounts_batch.phase = if ok {
                    OnboardingBatchPhase::Succeeded
                } else {
                    OnboardingBatchPhase::Failed
                };
                if ok
                    && let (Some(origin), Some(step)) = (origin_step, advance_on_success)
                    && session.active_management == Some(ManagementView::Onboarding(origin))
                {
                    session.active_management = Some(ManagementView::Onboarding(step));
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn run_account_source_receipt(
        &mut self,
        label: &'static str,
        rpc: Rpc<v1::Receipt>,
        cx: &mut Context<Self>,
    ) {
        self.run_receipt(label, rpc, cx, |s, _, cx| s.refresh_account_sources(cx));
    }

    pub fn add_account_source(&mut self, source: v1::AccountSource, cx: &mut Context<Self>) {
        let rpc = self.store.add_account_source(source);
        self.run_account_source_receipt("add account source", rpc, cx);
    }

    pub fn add_named_account_source(
        &mut self,
        mut source: v1::AccountSource,
        import_source_path: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.is_shadow()
            && source.kind == Some(v1::AccountSourceKind::Local as i32)
            && source.home_path.as_deref().is_none_or(str::is_empty)
        {
            let existing_id = source
                .r#ref
                .as_ref()
                .map(|r| r.id.as_str())
                .filter(|id| !id.is_empty())
                .map(str::to_owned);
            let account_id = existing_id.unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
            if source.r#ref.as_ref().is_none_or(|r| r.id.is_empty()) {
                source.r#ref = Some(v1::Ref {
                    kind: "account_sources".to_owned(),
                    id: account_id.clone(),
                    ..Default::default()
                });
            }
            let derived = format!(
                "/shadow/akort/accounts/{}/{}",
                source.harness_key, account_id
            );
            tracing::debug!(
                harness = %source.harness_key,
                account_id = %account_id,
                home_path = %derived,
                "deriving isolated shadow home_path for local account source"
            );
            source.home_path = Some(derived);
        }
        let rpc = self
            .store
            .add_account_source_with_import(source, import_source_path);
        self.run_account_source_receipt("add account source", rpc, cx);
    }

    pub fn update_account_source(&mut self, source: v1::AccountSource, cx: &mut Context<Self>) {
        let rpc = self.store.update_account_source(source);
        self.run_account_source_receipt("update account source", rpc, cx);
    }

    pub fn remove_account_source(&mut self, source_id: &str, cx: &mut Context<Self>) {
        let rpc = self.store.remove_account_source(source_id);
        self.run_account_source_receipt("remove account source", rpc, cx);
    }

    pub fn reorder_account_sources(
        &mut self,
        harness_key: &str,
        source_ids: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let rpc = self.store.reorder_account_sources(harness_key, source_ids);
        self.run_account_source_receipt("reorder account sources", rpc, cx);
    }

    pub fn launch_local_account_login(
        &mut self,
        source_id: &str,
        provider_key: &str,
        login_profile: Option<String>,
        callback_uri: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let rpc = self.store.launch_local_account_login(
            source_id,
            provider_key,
            login_profile,
            callback_uri,
        );
        self.run_account_source_receipt("launch local account login", rpc, cx);
    }

    pub fn scheduled_tasks_live_synced(&self) -> bool {
        settled(&self.snapshot) && !self.snapshot.stale.contains("scheduled_tasks")
    }

    fn refresh_scheduled_tasks_if_needed(&mut self, cx: &mut Context<Self>) {
        if !self.scheduled_tasks_live_synced() {
            self.refresh_scheduled_tasks(None, cx);
        }
    }

    pub fn refresh_scheduled_tasks(&mut self, project_id: Option<String>, cx: &mut Context<Self>) {
        let rpc = self.store.refresh_scheduled_tasks(project_id.as_deref());
        self.run("refresh scheduled tasks", rpc, cx, |_, _, _| {});
    }

    pub fn mutate_schedule_draft(
        &mut self,
        f: impl FnOnce(&mut crate::views::schedules::ScheduleFormDraft),
        cx: &mut Context<Self>,
    ) {
        f(&mut self.schedule_form_draft);
        self.schedule_form_draft_gen = self.schedule_form_draft_gen.wrapping_add(1);
        self.schedule_form_error = None;
        cx.notify();
    }

    pub fn reset_schedule_form_draft(&mut self, cx: &mut Context<Self>) {
        self.schedule_form_draft = crate::views::schedules::ScheduleFormDraft::default();
        self.schedule_form_draft_gen = self.schedule_form_draft_gen.wrapping_add(1);
        self.schedule_form_error = None;
        crate::views::schedules::sync_schedule_form_inputs(&self.schedule_form_draft, cx);
        cx.notify();
    }

    pub fn open_schedules(&mut self, cx: &mut Context<Self>) {
        self.schedule_form_open = false;
        self.open_management(Some(ManagementView::Schedules), cx);
        self.refresh_scheduled_tasks_if_needed(cx);
        if !self.projects_loaded {
            self.refresh_projects(cx);
        }
    }

    pub fn open_new_schedule_form(&mut self, cx: &mut Context<Self>) {
        self.schedule_form_open = true;
        self.open_management(Some(ManagementView::Schedules), cx);
        self.refresh_scheduled_tasks_if_needed(cx);
        if !self.projects_loaded {
            self.refresh_projects(cx);
        }
    }

    pub fn select_schedule(&mut self, task_id: String, cx: &mut Context<Self>) {
        self.selected_schedule_id = Some(task_id);
        self.schedule_form_open = false;
        if self.active_management != Some(ManagementView::Schedules) {
            self.open_management(Some(ManagementView::Schedules), cx);
            self.refresh_scheduled_tasks_if_needed(cx);
            if !self.projects_loaded {
                self.refresh_projects(cx);
            }
        } else {
            cx.notify();
        }
    }

    pub fn set_schedule_form_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.schedule_form_open != open {
            self.schedule_form_open = open;
            if !open {
                self.schedule_form_error = None;
            }
            cx.notify();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn run_schedule_receipt(
        &mut self,
        label: &'static str,
        busy_key: String,
        surface_form_error: bool,
        build_rpc: impl FnOnce(&AkortStore) -> Rpc<v1::Receipt>,
        success_toast: String,
        cx: &mut Context<Self>,
        on_ok: impl FnOnce(&mut Self, v1::Receipt, &mut Context<Self>) + 'static,
    ) {
        if !self.schedule_busy_ids.insert(busy_key.clone()) {
            return;
        }
        if surface_form_error {
            self.schedule_form_error = None;
        }
        cx.notify();
        let handle = self.rt.spawn(build_rpc(&self.store));
        cx.spawn(async move |this, cx| {
            let outcome = handle.await;
            this.update(cx, |session, cx| {
                session.schedule_busy_ids.remove(&busy_key);
                match outcome {
                    Ok(Ok(receipt)) => match classify_receipt(label, &receipt) {
                        ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
                            session.last_error = None;
                            if surface_form_error {
                                session.schedule_form_error = None;
                            }
                            on_ok(session, receipt, cx);
                            if !success_toast.is_empty() {
                                session.push_info_toast(success_toast, None, cx);
                            }
                            session.refresh_scheduled_tasks_if_needed(cx);
                        }
                        ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
                            tracing::warn!(reason = %message, action = label, "receipt rejected");
                            session.status_notice = None;
                            session.last_error = Some(message.clone());
                            if surface_form_error {
                                session.schedule_form_error = Some(message.clone());
                            }
                            session.push_error_toast(message, None, cx);
                        }
                    },
                    Ok(Err(error)) => {
                        let message = format!("{label}: {error}");
                        tracing::warn!(%error, action = label, "mutation failed");
                        session.status_notice = None;
                        session.last_error = Some(message.clone());
                        if surface_form_error {
                            session.schedule_form_error = Some(message.clone());
                        }
                        session.push_error_toast(message, None, cx);
                    }
                    Err(join) => {
                        let message = format!("{label}: {join}");
                        tracing::warn!(%join, action = label, "mutation task failed");
                        session.status_notice = None;
                        session.last_error = Some(message.clone());
                        if surface_form_error {
                            session.schedule_form_error = Some(message.clone());
                        }
                        session.push_error_toast(message, None, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub fn upsert_scheduled_task(
        &mut self,
        req: v1::UpsertScheduledTaskRequest,
        success_toast: impl Into<String>,
        on_success_close_form: bool,
        cx: &mut Context<Self>,
    ) {
        let busy_key = req
            .scheduled_task_id
            .clone()
            .unwrap_or_else(|| SCHEDULE_CREATE_BUSY_KEY.to_owned());
        let submit_draft_gen = self.schedule_form_draft_gen;
        self.run_schedule_receipt(
            "save schedule",
            busy_key,
            on_success_close_form,
            move |store| store.upsert_scheduled_task(req),
            success_toast.into(),
            cx,
            move |session, receipt, cx| {
                if let Some(id) = receipt
                    .result
                    .as_ref()
                    .map(|r| r.id.clone())
                    .filter(|id| !id.is_empty())
                {
                    session.selected_schedule_id = Some(id);
                }
                if on_success_close_form && session.schedule_form_draft_gen == submit_draft_gen {
                    session.reset_schedule_form_draft(cx);
                    session.schedule_form_open = false;
                }
            },
        );
    }

    pub fn toggle_scheduled_task_enabled(
        &mut self,
        task: &v1::ScheduledTask,
        cx: &mut Context<Self>,
    ) {
        let next_enabled = !task.enabled;
        let toast = if next_enabled {
            "Schedule resumed"
        } else {
            "Schedule paused"
        };
        let req = v1::UpsertScheduledTaskRequest {
            scheduled_task_id: Some(task.id.clone()),
            enabled: Some(next_enabled),
            ..Default::default()
        };
        self.upsert_scheduled_task(req, toast, false, cx);
    }

    pub fn run_scheduled_task_now(&mut self, task_id: String, cx: &mut Context<Self>) {
        let rpc_id = task_id.clone();
        self.run_schedule_receipt(
            "run schedule now",
            task_id,
            false,
            move |store| store.run_scheduled_task_now(rpc_id),
            "Schedule run started".to_owned(),
            cx,
            |_, _, _| {},
        );
    }

    pub fn delete_scheduled_task(&mut self, task_id: String, cx: &mut Context<Self>) {
        let target_id = task_id.clone();
        let rpc_id = task_id.clone();
        self.run_schedule_receipt(
            "delete schedule",
            task_id,
            false,
            move |store| store.delete_scheduled_task(rpc_id),
            "Schedule deleted".to_owned(),
            cx,
            move |session, _, _cx| {
                if session.selected_schedule_id.as_deref() == Some(target_id.as_str()) {
                    session.selected_schedule_id = None;
                }
            },
        );
    }

    fn hydrate_seeded_shadow_imports(&mut self) {
        let Some(shadow) = &self.shadow else {
            return;
        };
        shadow.seed_onboarding_imports();
        if tokio::runtime::Handle::try_current().is_err() {
            let store = self.store.clone();
            self.rt.block_on(async {
                if store.refresh_imports().await.is_ok() {
                    let snap = store.snapshot();
                    for manifest in snap.import_manifests.values() {
                        if let Some(manifest_ref) = manifest.r#ref.clone() {
                            let _ = store.import_items(manifest_ref).await;
                        }
                    }
                }
            });
            self.snapshot = self.store.snapshot();
        }
    }

    // ---- Wave 4 import pipeline ------------------------------------------

    pub fn refresh_imports(&mut self, cx: &mut Context<Self>) {
        let rpc = self.store.refresh_imports();
        self.run("refresh imports", rpc, cx, |_, _, _| {});
    }

    pub fn refresh_import_items(&mut self, manifest_ref: v1::Ref, cx: &mut Context<Self>) {
        let rpc = self.store.import_items(manifest_ref);
        self.run("refresh import items", rpc, cx, |_, _, _| {});
    }

    fn run_import_receipt(
        &mut self,
        label: &'static str,
        manifest_ref: Option<v1::Ref>,
        rpc: Rpc<v1::Receipt>,
        cx: &mut Context<Self>,
    ) {
        self.run_receipt(label, rpc, cx, move |s, receipt, cx| {
            s.refresh_imports(cx);
            let refresh_ref = manifest_ref.or_else(|| {
                receipt
                    .result
                    .filter(|r| r.kind == "imports" && !r.id.is_empty())
            });
            if let Some(manifest_ref) = refresh_ref {
                s.refresh_import_items(manifest_ref, cx);
            }
            if matches!(label, "commit import" | "remove import") {
                s.refresh_projects(cx);
                crate::views::routing::invalidate_mcp_cache(cx.entity_id());
            }
        });
    }

    pub fn create_project(&mut self, workspace_ref: v1::Ref, cx: &mut Context<Self>) {
        let rpc = self.store.create_project(workspace_ref);
        self.run_receipt("create project", rpc, cx, |s, _, cx| {
            s.refresh_projects(cx);
        });
    }

    pub fn preview_import(&mut self, source_ref: v1::Ref, cx: &mut Context<Self>) {
        let rpc = self.store.preview_import(source_ref);
        self.run_import_receipt("preview import", None, rpc, cx);
    }

    pub fn stage_import(
        &mut self,
        manifest_ref: v1::Ref,
        duplicate_policy: v1::DuplicatePolicy,
        cx: &mut Context<Self>,
    ) {
        let rpc = self
            .store
            .stage_import(manifest_ref.clone(), duplicate_policy);
        self.run_import_receipt("stage import", Some(manifest_ref), rpc, cx);
    }

    pub fn stage_import_selected(
        &mut self,
        manifest_ref: v1::Ref,
        duplicate_policy: v1::DuplicatePolicy,
        selected_item_ids: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let rpc = self.store.stage_import_selected(
            manifest_ref.clone(),
            duplicate_policy,
            selected_item_ids,
        );
        self.run_import_receipt("stage import", Some(manifest_ref), rpc, cx);
    }

    pub fn commit_import(&mut self, manifest_ref: v1::Ref, cx: &mut Context<Self>) {
        let rpc = self.store.commit_import(manifest_ref.clone());
        self.run_import_receipt("commit import", Some(manifest_ref), rpc, cx);
    }

    pub fn orchestrate_workspace_imports(
        &mut self,
        plans: Vec<(v1::Ref, Vec<String>, v1::DuplicatePolicy)>,
        cx: &mut Context<Self>,
    ) {
        self.run_workspace_import_step(plans, Vec::new(), cx);
    }

    pub fn run_workspace_import_batch(
        &mut self,
        ops: Vec<WorkspaceImportOp>,
        advance_on_success: Option<OnboardingStep>,
        cx: &mut Context<Self>,
    ) {
        if self.onboarding_workspaces_batch.phase == OnboardingBatchPhase::Running {
            return;
        }
        let origin_step = match self.active_management {
            Some(ManagementView::Onboarding(step)) => Some(step),
            _ => None,
        };
        self.onboarding_workspaces_batch_seq = self.onboarding_workspaces_batch_seq.wrapping_add(1);
        let batch_seq = self.onboarding_workspaces_batch_seq;
        if ops.is_empty() {
            self.onboarding_workspaces_batch = OnboardingBatchState {
                phase: OnboardingBatchPhase::Succeeded,
                total: 0,
                completed: 0,
                succeeded: 0,
                failed: 0,
                errors: Vec::new(),
            };
            if let (Some(origin), Some(step)) = (origin_step, advance_on_success)
                && self.active_management == Some(ManagementView::Onboarding(origin))
            {
                self.active_management = Some(ManagementView::Onboarding(step));
            }
            cx.notify();
            return;
        }
        self.onboarding_workspaces_batch = OnboardingBatchState {
            phase: OnboardingBatchPhase::Running,
            total: ops.len(),
            completed: 0,
            succeeded: 0,
            failed: 0,
            errors: Vec::new(),
        };
        cx.notify();

        let store = self.store.clone();
        let rt = self.rt.clone();
        let env_id = self.snapshot.environment_id.clone();
        cx.spawn(async move |this, cx| {
            let mut touched: HashMap<String, v1::Ref> = HashMap::new();
            for op in ops {
                let op_store = store.clone();
                let op_env = env_id.clone();
                let outcome = rt
                    .spawn(async move {
                        let mut op_touched = Vec::new();
                        let res =
                            execute_workspace_import_op(&op_store, &op_env, op, &mut op_touched)
                                .await;
                        (res, op_touched)
                    })
                    .await;
                let step_result = match outcome {
                    Ok((res, op_touched)) => {
                        for r in op_touched {
                            touched.insert(r.id.clone(), r);
                        }
                        res
                    }
                    Err(join) => Err(format!("workspace import task failed: {join}")),
                };
                let alive = this.update(cx, |session, cx| {
                    if session.onboarding_workspaces_batch_seq != batch_seq {
                        return false;
                    }
                    session.onboarding_workspaces_batch.completed += 1;
                    match step_result {
                        Ok(()) => session.onboarding_workspaces_batch.succeeded += 1,
                        Err(reason) => {
                            tracing::warn!(%reason, "onboarding workspace batch op failed");
                            session.onboarding_workspaces_batch.failed += 1;
                            session.onboarding_workspaces_batch.errors.push(reason);
                        }
                    }
                    cx.notify();
                    true
                });
                if !matches!(alive, Ok(true)) {
                    return;
                }
            }

            let refresh_store = store.clone();
            let touched_refs: Vec<v1::Ref> = touched.into_values().collect();
            let _ = rt
                .spawn(async move {
                    if let Err(error) = refresh_store.refresh_imports().await {
                        tracing::warn!(%error, "workspace batch refresh_imports failed");
                    }
                    for manifest_ref in touched_refs {
                        if let Err(error) = refresh_store.import_items(manifest_ref).await {
                            tracing::warn!(%error, "workspace batch import_items refresh failed");
                        }
                    }
                    if let Err(error) = refresh_store.refresh_projects().await {
                        tracing::warn!(%error, "workspace batch refresh_projects failed");
                    }
                })
                .await;

            this.update(cx, |session, cx| {
                if session.onboarding_workspaces_batch_seq != batch_seq {
                    return;
                }
                session.apply_store_snapshot(session.store.snapshot(), cx);
                session.refresh_projects(cx);
                crate::views::routing::invalidate_mcp_cache(cx.entity_id());
                let ok = session.onboarding_workspaces_batch.failed == 0;
                session.onboarding_workspaces_batch.phase = if ok {
                    OnboardingBatchPhase::Succeeded
                } else {
                    OnboardingBatchPhase::Failed
                };
                if ok
                    && let (Some(origin), Some(step)) = (origin_step, advance_on_success)
                    && session.active_management == Some(ManagementView::Onboarding(origin))
                {
                    session.active_management = Some(ManagementView::Onboarding(step));
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn finish_workspace_imports(&mut self, touched: Vec<v1::Ref>, cx: &mut Context<Self>) {
        if touched.is_empty() {
            return;
        }
        self.refresh_imports(cx);
        for manifest_ref in touched {
            self.refresh_import_items(manifest_ref, cx);
        }
        self.refresh_projects(cx);
        crate::views::routing::invalidate_mcp_cache(cx.entity_id());
    }

    fn run_workspace_import_step(
        &mut self,
        mut remaining: Vec<(v1::Ref, Vec<String>, v1::DuplicatePolicy)>,
        mut touched: Vec<v1::Ref>,
        cx: &mut Context<Self>,
    ) {
        if remaining.is_empty() {
            self.finish_workspace_imports(touched, cx);
            return;
        }
        let (manifest_ref, selected_item_ids, duplicate_policy) = remaining.remove(0);
        let stage_rpc = self.store.stage_import_selected(
            manifest_ref.clone(),
            duplicate_policy,
            selected_item_ids,
        );
        self.run_receipt_with_result("stage import", stage_rpc, cx, move |s, res, cx| {
            let Ok(staged) = res else {
                s.finish_workspace_imports(touched, cx);
                return;
            };
            let commit_ref = staged
                .result
                .filter(|r| r.kind == "imports" && !r.id.is_empty())
                .unwrap_or_else(|| v1::Ref {
                    revision: manifest_ref.revision.saturating_add(1),
                    ..manifest_ref.clone()
                });
            let commit_rpc = s.store.commit_import(commit_ref.clone());
            s.run_receipt_with_result("commit import", commit_rpc, cx, move |s, res, cx| {
                let Ok(committed) = res else {
                    s.finish_workspace_imports(touched, cx);
                    return;
                };
                let final_ref = committed
                    .result
                    .filter(|r| r.kind == "imports" && !r.id.is_empty())
                    .unwrap_or(commit_ref);
                touched.push(final_ref);
                s.run_workspace_import_step(remaining, touched, cx);
            });
        });
    }

    pub fn cancel_import(&mut self, manifest_ref: v1::Ref, cx: &mut Context<Self>) {
        let rpc = self.store.cancel_import(manifest_ref.clone());
        self.run_import_receipt("cancel import", Some(manifest_ref), rpc, cx);
    }

    pub fn remove_import(
        &mut self,
        copy_ref: v1::Ref,
        manifest_revision: u64,
        cx: &mut Context<Self>,
    ) {
        let rpc = self.store.remove_import(copy_ref, manifest_revision);
        self.run_import_receipt("remove import", None, rpc, cx);
    }

    // ---- Wave 4 update service -------------------------------------------

    pub fn refresh_update_status(&mut self, cx: &mut Context<Self>) {
        let rpc = self.store.refresh_update_status();
        self.run("refresh update status", rpc, cx, |_, _, _| {});
    }

    fn run_update_receipt(
        &mut self,
        label: &'static str,
        rpc: Rpc<v1::Receipt>,
        cx: &mut Context<Self>,
    ) {
        self.run_receipt(label, rpc, cx, |s, _, cx| s.refresh_update_status(cx));
    }

    pub fn check_for_update(&mut self, manifest_url: Option<String>, cx: &mut Context<Self>) {
        let rpc = self.store.check_for_update(manifest_url);
        self.run_update_receipt("check for update", rpc, cx);
    }

    pub fn stage_update(&mut self, version: &str, cx: &mut Context<Self>) {
        let rpc = self.store.stage_update(version);
        self.run_update_receipt("stage update", rpc, cx);
    }

    pub fn apply_update(
        &mut self,
        version: &str,
        apply_target: Option<v1::UpdateApplyTarget>,
        drain_mode: Option<v1::UpdateDrainMode>,
        grace_secs: Option<u32>,
        cx: &mut Context<Self>,
    ) {
        let rpc = self
            .store
            .apply_update(version, apply_target, drain_mode, grace_secs);
        self.run_update_receipt("apply update", rpc, cx);
    }

    pub fn cancel_update(&mut self, version: Option<String>, cx: &mut Context<Self>) {
        let rpc = self.store.cancel_update(version);
        self.run_update_receipt("cancel update", rpc, cx);
    }

    pub fn set_update_policy(&mut self, policy: v1::UpdatePolicy, cx: &mut Context<Self>) {
        let rpc = self.store.set_update_policy(policy);
        self.run_update_receipt("update policy", rpc, cx);
    }

    // ---- Wave 4 PR guides ------------------------------------------------

    pub fn refresh_pr_guide(&mut self, pr_id: &str, cx: &mut Context<Self>) {
        let rpc = self.store.review_guide(pr_id);
        self.run("refresh PR guide", rpc, cx, |_, _, _| {});
    }

    pub fn generate_pr_guide(&mut self, pr_id: &str, head_sha: &str, cx: &mut Context<Self>) {
        let rpc = self.store.generate_guide(pr_id, head_sha);
        let pr_id = pr_id.to_owned();
        self.run_receipt("generate PR guide", rpc, cx, move |s, _, cx| {
            s.refresh_pr_guide(&pr_id, cx)
        });
    }

    // ---- Remediation PR details & markers --------------------------------

    pub fn refresh_pr_checks(&mut self, pr_id: &str, cx: &mut Context<Self>) {
        let rpc = self.store.pr_checks(pr_id);
        self.run("refresh PR checks", rpc, cx, |_, _, _| {});
    }

    pub fn refresh_pr_checks_from(
        &mut self,
        pr_id: &str,
        page_token: &str,
        cx: &mut Context<Self>,
    ) {
        let rpc = self.store.pr_checks_from(pr_id, page_token);
        self.run("refresh PR checks", rpc, cx, |_, _, _| {});
    }

    pub fn refresh_pr_threads(&mut self, pr_id: &str, cx: &mut Context<Self>) {
        let rpc = self.store.pr_threads(pr_id);
        self.run("refresh PR threads", rpc, cx, |_, _, _| {});
    }

    pub fn refresh_pr_threads_from(
        &mut self,
        pr_id: &str,
        page_token: &str,
        cx: &mut Context<Self>,
    ) {
        let rpc = self.store.pr_threads_from(pr_id, page_token);
        self.run("refresh PR threads", rpc, cx, |_, _, _| {});
    }

    pub fn refresh_pr_changes(&mut self, pr_id: &str, cx: &mut Context<Self>) {
        let rpc = self.store.pr_changes(pr_id);
        self.run("refresh PR changes", rpc, cx, |_, _, _| {});
    }

    pub fn refresh_pr_changes_from(
        &mut self,
        pr_id: &str,
        page_token: &str,
        cx: &mut Context<Self>,
    ) {
        let rpc = self.store.pr_changes_from(pr_id, page_token);
        self.run("refresh PR changes", rpc, cx, |_, _, _| {});
    }

    pub fn refresh_pr_hunks(&mut self, file_id: &str, cx: &mut Context<Self>) {
        let rpc = self.store.pr_hunks(file_id);
        self.run("refresh PR hunks", rpc, cx, |_, _, _| {});
    }

    pub fn refresh_pr_hunks_from(
        &mut self,
        file_id: &str,
        page_token: &str,
        cx: &mut Context<Self>,
    ) {
        let rpc = self.store.pr_hunks_from(file_id, page_token);
        self.run("refresh PR hunks", rpc, cx, |_, _, _| {});
    }

    pub fn refresh_markers(&mut self, thread_id: &str, cx: &mut Context<Self>) {
        let rpc = self.store.markers(thread_id);
        self.run("refresh markers", rpc, cx, |_, _, _| {});
    }

    pub fn refresh_markers_from(
        &mut self,
        thread_id: &str,
        page_token: &str,
        cx: &mut Context<Self>,
    ) {
        let rpc = self.store.markers_from(thread_id, page_token);
        self.run("refresh markers", rpc, cx, |_, _, _| {});
    }

    // ---- Remediation DocsService -----------------------------------------

    pub fn docs_index(
        &self,
        project_id: &str,
        kind: Option<v1::DocKind>,
        page: v1::PageRequest,
    ) -> Rpc<v1::DocsIndexResponse> {
        self.store.docs_index(project_id, kind, page)
    }

    pub fn docs_for_files(
        &self,
        project_id: &str,
        paths: Vec<String>,
    ) -> Rpc<v1::DocsForFilesResponse> {
        self.store.docs_for_files(project_id, paths)
    }

    pub fn docs_search(
        &self,
        project_id: &str,
        query: &str,
        kind: Option<v1::DocKind>,
        page: v1::PageRequest,
    ) -> Rpc<v1::DocsSearchResponse> {
        self.store.docs_search(project_id, query, kind, page)
    }

    pub fn docs_read(
        &self,
        project_id: &str,
        doc_id: &str,
        toc_only: bool,
        section: Option<String>,
    ) -> Rpc<v1::DocsReadResponse> {
        self.store.docs_read(project_id, doc_id, toc_only, section)
    }

    pub fn docs_list_stale(
        &self,
        project_id: &str,
        page: v1::PageRequest,
    ) -> Rpc<v1::DocsListStaleResponse> {
        self.store.docs_list_stale(project_id, page)
    }

    pub fn docs_upsert(
        &mut self,
        project_id: &str,
        rel_path: &str,
        body: Vec<u8>,
        expected_revision: u64,
        cx: &mut Context<Self>,
    ) {
        let rpc = self
            .store
            .docs_upsert(project_id, rel_path, body, expected_revision);
        self.run_receipt("upsert doc", rpc, cx, |_, _, _| {});
    }

    pub fn docs_mark_verified(
        &mut self,
        project_id: &str,
        doc_id: &str,
        commit: &str,
        cx: &mut Context<Self>,
    ) {
        let rpc = self.store.docs_mark_verified(project_id, doc_id, commit);
        self.run_receipt("verify doc", rpc, cx, |_, _, _| {});
    }

    pub fn docs_rebuild_index(&mut self, project_id: &str, cx: &mut Context<Self>) {
        let rpc = self.store.docs_rebuild_index(project_id);
        self.run_receipt("rebuild docs index", rpc, cx, |_, _, _| {});
    }

    pub fn set_project_repo(&mut self, project_id: &str, repo_root: &str, cx: &mut Context<Self>) {
        let pid = project_id.to_owned();
        let rpc = self.store.set_project_repo(project_id, repo_root);
        self.run_receipt("set project repo", rpc, cx, move |session, _, cx| {
            cx.default_global::<crate::favicon_cache::FaviconCache>()
                .invalidate(&pid);
            session.apply_store_snapshot(session.store.snapshot(), cx);
            session.refresh_projects(cx);
        });
    }

    // ---- Remediation artifact upload & rich send -------------------------

    /// Uploads raw artifact bytes for a view to attach; upload responses never enter the snapshot.
    pub fn upload_artifact(
        &self,
        media_type: &str,
        filename: &str,
        data: Vec<u8>,
        thread_id: Option<String>,
        mission_id: Option<String>,
    ) -> Rpc<v1::UploadArtifactResponse> {
        self.store
            .upload_artifact(media_type, filename, data, thread_id, mission_id)
    }

    pub fn send_with_attachments(
        &mut self,
        thread_id: &str,
        message_ref: v1::Ref,
        attachment_refs: Vec<v1::Ref>,
        cx: &mut Context<Self>,
    ) {
        let rpc = self
            .store
            .send_with_attachments(thread_id, message_ref, attachment_refs);
        self.run_receipt("send with attachments", rpc, cx, |_, _, _| {});
    }

    pub fn send_message_with_attachments(
        &mut self,
        thread_id: &str,
        text: &str,
        attachment_refs: Vec<v1::Ref>,
        cx: &mut Context<Self>,
    ) {
        let trimmed = text.trim().to_owned();
        if trimmed.is_empty() && attachment_refs.is_empty() {
            return;
        }
        let thread = thread_id.to_owned();
        let expected_draft = self.expected_draft_snapshot(thread_id, text);
        if let Some(agent_id) = self.agent_id_for_thread(thread_id)
            && let Some(handoff) = self.take_local_staged_handoff(&agent_id)
        {
            let thread_for_rpc = thread.clone();
            let text_for_rpc = trimmed;
            self.dispatch_send_with_staged_handoff(
                StagedSendRequest {
                    label: "send with attachments",
                    agent_id,
                    thread_id: thread,
                    expected_draft,
                    handoff,
                },
                move |store| {
                    store.send_message_with_attachments(
                        &thread_for_rpc,
                        &text_for_rpc,
                        attachment_refs,
                    )
                },
                cx,
            );
            return;
        }
        let rpc = self
            .store
            .send_message_with_attachments(thread_id, &trimmed, attachment_refs);
        self.run_receipt("send with attachments", rpc, cx, move |session, _, cx| {
            session.clear_thread_draft_if_unchanged(&thread, &expected_draft, cx);
        });
    }
}

/// Store is live and the environment-wide interest has applied its snapshot.
pub fn settled(snapshot: &StoreSnapshot) -> bool {
    snapshot.connection == akort_client::ConnectionState::Live
        && interest_live(snapshot, "environment")
}

fn interest_live(snapshot: &StoreSnapshot, interest_id: &str) -> bool {
    interest_live_at_least(snapshot, interest_id, 0)
}

fn interest_live_at_least(snapshot: &StoreSnapshot, interest_id: &str, min_gen: u64) -> bool {
    snapshot.interest(interest_id).is_some_and(|i| {
        i.generation >= min_gen
            && i.phase == akort_client::InterestPhase::Live
            && i.applied_cursor.is_some()
    })
}

fn open_mission_tree_interest(store: &AkortStore, mission_id: &str, root_id: &str) {
    use akort_client::{Collection, InterestSpec};
    store.open_interest(InterestSpec {
        interest_id: "tree".to_owned(),
        collection: Collection::Agents,
        target: v1::Target {
            mission_id: Some(mission_id.to_owned()),
            entity_id: Some(root_id.to_owned()),
            ..Default::default()
        },
        filter: String::new(),
        page_size: 200,
    });
}

fn open_coordinator_thread_interests(store: &AkortStore, thread_id: &str) {
    use akort_client::{Collection, InterestSpec};
    for (interest_id, collection) in [
        ("coordinator-queue", Collection::Queue),
        ("coordinator-transcript", Collection::Transcript),
    ] {
        store.open_interest(InterestSpec {
            interest_id: interest_id.to_owned(),
            collection,
            target: v1::Target {
                thread_id: Some(thread_id.to_owned()),
                ..Default::default()
            },
            filter: String::new(),
            page_size: 200,
        });
    }
}

/// Opens fresh `tree`, `coordinator-queue` and `coordinator-transcript` interests for `mission_id` and waits until live.
pub async fn sync_mission_interests(
    store: &AkortStore,
    mission_id: &str,
) -> Result<(), akort_client::ClientError> {
    let snapshot = store.snapshot();
    let Some(mission) = snapshot.missions.get(mission_id).cloned() else {
        return Ok(());
    };
    open_mission_tree_interest(store, mission_id, &mission.root_id);
    let tree_gen = store
        .snapshot()
        .interest("tree")
        .map_or(0, |i| i.generation);
    let root_id = mission.root_id.clone();
    let snapshot = store
        .wait_for(move |s| {
            interest_live_at_least(s, "tree", tree_gen) && s.agents.contains_key(&root_id)
        })
        .await?;
    let Some(thread_id) = snapshot
        .agents
        .get(&mission.root_id)
        .map(|a| a.thread_id.clone())
    else {
        return Ok(());
    };
    open_coordinator_thread_interests(store, &thread_id);
    let snap = store.snapshot();
    let q_gen = snap
        .interest("coordinator-queue")
        .map_or(0, |i| i.generation);
    let t_gen = snap
        .interest("coordinator-transcript")
        .map_or(0, |i| i.generation);
    store
        .wait_for(move |s| {
            interest_live_at_least(s, "coordinator-queue", q_gen)
                && interest_live_at_least(s, "coordinator-transcript", t_gen)
        })
        .await?;
    Ok(())
}

/// Starts the store and opens the main window's interests in dependency order: environment, the
/// mission tree, then the Coordinator queue and transcript. Returns the active mission ID (empty when none).
pub async fn bootstrap_store(store: &AkortStore) -> Result<String, akort_client::ClientError> {
    store.open_environment_interest();
    store.start();
    let snapshot = store.wait_for(settled).await?;
    let Some(mission) = snapshot
        .missions
        .get(MISSION_LIVE)
        .or_else(|| snapshot.missions.values().next())
        .cloned()
    else {
        return Ok(String::new());
    };
    let mission_id = mission
        .r#ref
        .as_ref()
        .map_or(String::new(), |r| r.id.clone());
    sync_mission_interests(store, &mission_id).await?;
    Ok(mission_id)
}

fn require_completed_receipt(label: &str, receipt: &v1::Receipt) -> Result<(), String> {
    match classify_receipt(label, receipt) {
        ReceiptOutcome::Completed => Ok(()),
        ReceiptOutcome::Accepted => Err(format!("{label}: receipt accepted without completion")),
        ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => Err(message),
    }
}

fn manifest_ref_from_receipt(
    label: &str,
    step: &str,
    receipt: &v1::Receipt,
    fallback: Option<&v1::Ref>,
) -> Result<v1::Ref, String> {
    if let Some(mut r) = receipt
        .result
        .clone()
        .filter(|r| r.kind == "imports" && !r.id.is_empty())
    {
        if r.revision == 0 && receipt.revision > 0 {
            r.revision = receipt.revision;
        }
        return Ok(r);
    }
    if let Some(prev) = fallback {
        let next_rev = if receipt.revision > 0 {
            receipt.revision
        } else {
            prev.revision.saturating_add(1)
        };
        return Ok(v1::Ref {
            revision: next_rev,
            ..prev.clone()
        });
    }
    Err(format!(
        "{label}: {step} receipt did not return a manifest ref"
    ))
}

async fn cancel_temp_import(
    store: &AkortStore,
    label: &str,
    temp_ref: v1::Ref,
    touched: &mut Vec<v1::Ref>,
) {
    match store.cancel_import(temp_ref.clone()).await {
        Ok(receipt) => match require_completed_receipt(label, &receipt) {
            Ok(()) => {
                if let Ok(r) = manifest_ref_from_receipt(label, "cancel", &receipt, Some(&temp_ref))
                {
                    touched.push(r);
                }
            }
            Err(reason) => {
                tracing::warn!(%label, manifest_id = %temp_ref.id, %reason, "cleanup cancel of temporary import manifest did not complete");
            }
        },
        Err(error) => {
            tracing::warn!(%label, manifest_id = %temp_ref.id, %error, "cleanup cancel of temporary import manifest failed");
        }
    }
}

async fn execute_workspace_import_op(
    store: &AkortStore,
    env_id: &str,
    op: WorkspaceImportOp,
    touched: &mut Vec<v1::Ref>,
) -> Result<(), String> {
    match op {
        WorkspaceImportOp::StageAndCommit {
            label,
            manifest_ref,
            selected_item_ids,
            policy,
        } => {
            let staged = store
                .stage_import_selected(manifest_ref.clone(), policy, selected_item_ids)
                .await
                .map_err(|e| format!("{label}: {e}"))?;
            require_completed_receipt(&label, &staged)?;
            let staged_ref =
                manifest_ref_from_receipt(&label, "stage", &staged, Some(&manifest_ref))?;
            touched.push(staged_ref.clone());
            let committed = store
                .commit_import(staged_ref.clone())
                .await
                .map_err(|e| format!("{label}: {e}"))?;
            require_completed_receipt(&label, &committed)?;
            touched.push(manifest_ref_from_receipt(
                &label,
                "commit",
                &committed,
                Some(&staged_ref),
            )?);
            Ok(())
        }
        WorkspaceImportOp::CommitStaged {
            label,
            manifest_ref,
        } => {
            let committed = store
                .commit_import(manifest_ref.clone())
                .await
                .map_err(|e| format!("{label}: {e}"))?;
            require_completed_receipt(&label, &committed)?;
            touched.push(manifest_ref_from_receipt(
                &label,
                "commit",
                &committed,
                Some(&manifest_ref),
            )?);
            Ok(())
        }
        WorkspaceImportOp::RestageAndCommit {
            label,
            manifest_ref,
            source_ref,
            selected_source_paths,
            policy,
        } => {
            let expected_paths: std::collections::BTreeSet<&str> = selected_source_paths
                .iter()
                .map(String::as_str)
                .filter(|p| !p.is_empty())
                .collect();
            if expected_paths.is_empty() {
                return Err(format!("{label}: no selected source paths to restage"));
            }
            let previewed = store
                .preview_import(source_ref)
                .await
                .map_err(|e| format!("{label}: {e}"))?;
            require_completed_receipt(&label, &previewed)?;
            let new_manifest_ref = manifest_ref_from_receipt(&label, "preview", &previewed, None)?;
            touched.push(new_manifest_ref.clone());
            let listed = match store.import_items(new_manifest_ref.clone()).await {
                Ok(listed) => listed,
                Err(e) => {
                    cancel_temp_import(store, &label, new_manifest_ref, touched).await;
                    return Err(format!("{label}: {e}"));
                }
            };
            let mut matched_ids = Vec::new();
            let mut seen_ids = HashSet::new();
            let mut matched_paths = std::collections::BTreeSet::new();
            for item in &listed.rows {
                if item.disposition == Some(v1::ImportItemDisposition::Skipped as i32) {
                    continue;
                }
                if expected_paths.contains(item.source_path.as_str())
                    && let Some(id) = item
                        .r#ref
                        .as_ref()
                        .map(|r| r.id.as_str())
                        .filter(|id| !id.is_empty())
                {
                    matched_paths.insert(item.source_path.as_str());
                    if seen_ids.insert(id.to_owned()) {
                        matched_ids.push(id.to_owned());
                    }
                }
            }
            if matched_paths.len() < expected_paths.len() {
                let missing = expected_paths.len() - matched_paths.len();
                cancel_temp_import(store, &label, new_manifest_ref, touched).await;
                return Err(format!(
                    "{label}: Refreshed source is missing {missing} selected item(s); original staged import was preserved"
                ));
            }
            let staged = match store
                .stage_import_selected(new_manifest_ref.clone(), policy, matched_ids)
                .await
            {
                Ok(receipt) => match require_completed_receipt(&label, &receipt) {
                    Ok(()) => receipt,
                    Err(err) => {
                        cancel_temp_import(store, &label, new_manifest_ref, touched).await;
                        return Err(err);
                    }
                },
                Err(e) => {
                    cancel_temp_import(store, &label, new_manifest_ref, touched).await;
                    return Err(format!("{label}: {e}"));
                }
            };
            let staged_ref =
                manifest_ref_from_receipt(&label, "stage", &staged, Some(&new_manifest_ref))?;
            touched.push(staged_ref.clone());
            let committed = match store.commit_import(staged_ref.clone()).await {
                Ok(receipt) => match require_completed_receipt(&label, &receipt) {
                    Ok(()) => receipt,
                    Err(err) => {
                        cancel_temp_import(store, &label, staged_ref, touched).await;
                        return Err(err);
                    }
                },
                Err(e) => {
                    cancel_temp_import(store, &label, staged_ref, touched).await;
                    return Err(format!("{label}: {e}"));
                }
            };
            let committed_ref =
                manifest_ref_from_receipt(&label, "commit", &committed, Some(&staged_ref))?;
            touched.push(committed_ref.clone());
            let committed_items = store
                .import_items(committed_ref.clone())
                .await
                .map_err(|e| {
                    format!(
                        "{label}: failed to verify committed items ({e}); original staged import was preserved"
                    )
                })?;
            if !committed_items.complete {
                return Err(format!(
                    "{label}: committed item list was truncated; original staged import was preserved"
                ));
            }
            let confirmed_paths: std::collections::BTreeSet<&str> = committed_items
                .rows
                .iter()
                .filter(|item| {
                    item.selected != Some(false)
                        && match item
                            .disposition
                            .and_then(|raw| v1::ImportItemDisposition::try_from(raw).ok())
                        {
                            Some(
                                v1::ImportItemDisposition::Imported
                                | v1::ImportItemDisposition::Duplicate,
                            ) => true,
                            Some(v1::ImportItemDisposition::Skipped) => {
                                item.verified_existing_copy == Some(true)
                            }
                            _ => false,
                        }
                })
                .map(|item| item.source_path.as_str())
                .collect();
            let unconfirmed = expected_paths
                .iter()
                .filter(|p| !confirmed_paths.contains(*p))
                .count();
            if unconfirmed > 0 {
                return Err(format!(
                    "{label}: committed replacement skipped or omitted {unconfirmed} selected item(s); original staged import was preserved"
                ));
            }
            let cancelled = store
                .cancel_import(manifest_ref.clone())
                .await
                .map_err(|e| format!("{label}: {e}"))?;
            require_completed_receipt(&label, &cancelled)?;
            touched.push(manifest_ref_from_receipt(
                &label,
                "cancel",
                &cancelled,
                Some(&manifest_ref),
            )?);
            Ok(())
        }
        WorkspaceImportOp::ImportLocalRepo {
            label,
            canonical_path,
        } => {
            let source_kind = if std::path::Path::new(&canonical_path).join(".git").exists() {
                "repo"
            } else {
                "dir"
            };
            let source_ref = v1::Ref {
                kind: source_kind.to_owned(),
                id: canonical_path,
                revision: 0,
                environment_id: env_id.to_owned(),
            };
            let previewed = store
                .preview_import(source_ref)
                .await
                .map_err(|e| format!("{label}: {e}"))?;
            require_completed_receipt(&label, &previewed)?;
            let manifest_ref = manifest_ref_from_receipt(&label, "preview", &previewed, None)?;
            touched.push(manifest_ref.clone());
            let staged = store
                .stage_import(manifest_ref.clone(), v1::DuplicatePolicy::Skip)
                .await
                .map_err(|e| format!("{label}: {e}"))?;
            require_completed_receipt(&label, &staged)?;
            let staged_ref =
                manifest_ref_from_receipt(&label, "stage", &staged, Some(&manifest_ref))?;
            touched.push(staged_ref.clone());
            let committed = store
                .commit_import(staged_ref.clone())
                .await
                .map_err(|e| format!("{label}: {e}"))?;
            require_completed_receipt(&label, &committed)?;
            touched.push(manifest_ref_from_receipt(
                &label,
                "commit",
                &committed,
                Some(&staged_ref),
            )?);
            Ok(())
        }
        WorkspaceImportOp::CancelUnselectedManifest {
            label,
            manifest_ref,
        } => {
            let cancelled = store
                .cancel_import(manifest_ref.clone())
                .await
                .map_err(|e| format!("{label}: {e}"))?;
            require_completed_receipt(&label, &cancelled)?;
            touched.push(manifest_ref_from_receipt(
                &label,
                "cancel",
                &cancelled,
                Some(&manifest_ref),
            )?);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(mission_id: &str, surface: PopoutSurface, target_id: &str) -> WindowKey {
        WindowKey {
            mission_id: mission_id.to_owned(),
            surface,
            target_id: target_id.to_owned(),
        }
    }

    #[test]
    fn interest_suffix_is_stable_sanitized_and_unique_per_key() {
        let tree = key(
            "mission-live-courier",
            PopoutSurface::Tree,
            "mission-live-courier",
        );
        assert_eq!(
            tree.interest_suffix(),
            "mission-live-courier-tree-mission-live-courier"
        );
        let agent = key(
            "mission-live-courier",
            PopoutSurface::Agent,
            "agent/Map view",
        );
        assert_eq!(
            agent.interest_suffix(),
            "mission-live-courier-agent-agent-map-view"
        );
        assert_ne!(
            tree.interest_suffix(),
            key("mission-search", PopoutSurface::Tree, "mission-search").interest_suffix()
        );
    }

    #[tokio::test]
    async fn coordinator_thread_and_quote_target_detached_mission_after_switch() {
        use akort_client::shadow::atlas::{ENV_LOCAL, MISSION_SEARCH};
        use akort_client::{BackendMode, Collection, DeviceScope, InterestSpec, connect};

        let connected = connect(BackendMode::Shadow)
            .await
            .expect("shadow backend connects");
        let store = AkortStore::new(
            connected.client,
            DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-local".to_owned(),
            },
        );
        let live_mission = bootstrap_store(&store).await.expect("store bootstraps");
        assert_eq!(live_mission, MISSION_LIVE);

        let live_root = store
            .snapshot()
            .missions
            .get(MISSION_LIVE)
            .expect("live mission present")
            .root_id
            .clone();
        store.open_interest(InterestSpec {
            interest_id: "popout-live-prs-tree".to_owned(),
            collection: Collection::Agents,
            target: v1::Target {
                mission_id: Some(MISSION_LIVE.to_owned()),
                entity_id: Some(live_root),
                ..Default::default()
            },
            filter: String::new(),
            page_size: 200,
        });

        sync_mission_interests(&store, MISSION_SEARCH)
            .await
            .expect("switch to search mission");
        let snapshot = store.snapshot();

        let live_thread = coordinator_thread_id_in_snapshot(&snapshot, MISSION_LIVE)
            .expect("detached live mission resolves its coordinator thread");
        let search_thread = coordinator_thread_id_in_snapshot(&snapshot, MISSION_SEARCH)
            .expect("active search mission resolves its coordinator thread");
        assert_ne!(live_thread, search_thread);

        let mut composer_draft = "search draft".to_owned();
        apply_quote_for_mission(
            &store,
            &snapshot,
            MISSION_SEARCH,
            &mut composer_draft,
            MISSION_LIVE,
            "[quote a]",
        );
        assert_eq!(composer_draft, "search draft");
        assert_eq!(
            store
                .snapshot()
                .drafts
                .get(&live_thread)
                .map(String::as_str),
            Some("[quote a]")
        );

        apply_quote_for_mission(
            &store,
            &snapshot,
            MISSION_SEARCH,
            &mut composer_draft,
            MISSION_LIVE,
            "[quote b]",
        );
        assert_eq!(composer_draft, "search draft");
        assert_eq!(
            store
                .snapshot()
                .drafts
                .get(&live_thread)
                .map(String::as_str),
            Some("[quote a] [quote b]")
        );

        apply_quote_for_mission(
            &store,
            &snapshot,
            MISSION_SEARCH,
            &mut composer_draft,
            MISSION_SEARCH,
            "[quote c]",
        );
        assert_eq!(composer_draft, "search draft [quote c]");
        assert_eq!(
            store
                .snapshot()
                .drafts
                .get(&search_thread)
                .map(String::as_str),
            Some("search draft [quote c]")
        );
    }

    #[tokio::test]
    async fn inline_and_popout_interests_are_independent_across_open_close_and_mission_switch() {
        use akort_client::shadow::atlas::{ENV_LOCAL, MISSION_SEARCH};
        use akort_client::{BackendMode, DeviceScope, connect};
        use std::time::Duration;

        let connected = connect(BackendMode::Shadow)
            .await
            .expect("shadow backend connects");
        let store = AkortStore::new(
            connected.client,
            DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-local".to_owned(),
            },
        );
        let live_mission = bootstrap_store(&store).await.expect("store bootstraps");
        assert_eq!(live_mission, MISSION_LIVE);

        let mut gen_counter = 0u64;
        let mut inline_t = None;
        let mut inline_q = None;

        let (t1, q1) = open_inline_interest_pair(
            &store,
            &mut gen_counter,
            &mut inline_t,
            &mut inline_q,
            MISSION_LIVE,
            THREAD_MAP_VIEW,
        );
        assert_eq!(
            (t1.as_str(), q1.as_str()),
            ("inline-transcript-1", "inline-queue-1")
        );

        let (pop_t, pop_q) =
            open_thread_interest_pair(&store, "popout-win-1", MISSION_LIVE, THREAD_MAP_VIEW);
        assert_eq!(
            (pop_t.as_str(), pop_q.as_str()),
            ("popout-win-1-transcript", "popout-win-1-queue")
        );

        let (t1_w, q1_w, pt_w, pq_w) = (t1.clone(), q1.clone(), pop_t.clone(), pop_q.clone());
        let snap = tokio::time::timeout(
            Duration::from_secs(5),
            store.wait_for(move |s| {
                thread_interests_live(s, &t1_w, &q1_w) && thread_interests_live(s, &pt_w, &pq_w)
            }),
        )
        .await
        .expect("interests live in time")
        .expect("store stream alive");
        assert!(
            snap.transcript
                .values()
                .any(|item| item.thread_id == THREAD_MAP_VIEW),
            "inline transcript snapshot loaded for Map view"
        );

        let (t2, q2) = open_inline_interest_pair(
            &store,
            &mut gen_counter,
            &mut inline_t,
            &mut inline_q,
            MISSION_LIVE,
            "thread-events",
        );
        assert_eq!(
            (t2.as_str(), q2.as_str()),
            ("inline-transcript-2", "inline-queue-2")
        );
        let after_switch = store.snapshot();
        assert!(
            after_switch.interest(&t1).is_none(),
            "old inline transcript closed"
        );
        assert!(
            after_switch.interest(&q1).is_none(),
            "old inline queue closed"
        );
        assert!(
            thread_interests_live(&after_switch, &pop_t, &pop_q),
            "detached pop-out interests stay live when inline switches"
        );

        close_inline_interest_pair(&store, &mut inline_t, &mut inline_q);
        sync_mission_interests(&store, MISSION_SEARCH)
            .await
            .expect("mission switch succeeds");
        let after_mission = store.snapshot();
        assert!(inline_t.is_none() && inline_q.is_none());
        assert!(after_mission.interest(&t2).is_none());
        assert!(after_mission.interest(&q2).is_none());
        assert!(
            thread_interests_live(&after_mission, &pop_t, &pop_q),
            "detached pop-out interests stay live across back_to_tree and mission switch"
        );

        close_thread_interest_pair(&store, &pop_t, &pop_q);
        let after_popout_close = store.snapshot();
        assert!(after_popout_close.interest(&pop_t).is_none());
        assert!(after_popout_close.interest(&pop_q).is_none());
        store.close();
    }

    #[tokio::test]
    async fn receipt_outcome_preserves_draft_on_reject_or_fail_and_clears_only_unchanged_thread_draft()
     {
        use akort_client::shadow::atlas::{ENV_LOCAL, THREAD_COORDINATOR};
        use akort_client::{BackendMode, DeviceScope, connect};

        let connected = connect(BackendMode::Shadow)
            .await
            .expect("shadow backend connects");
        let store = AkortStore::new(
            connected.client,
            DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-local".to_owned(),
            },
        );
        bootstrap_store(&store).await.expect("store bootstraps");

        let mut composer_draft = "Keep coordinator draft".to_owned();
        store.set_draft(THREAD_COORDINATOR, &composer_draft);
        store.set_draft(THREAD_MAP_VIEW, "Check marker clamp");

        let mut last_error = None;
        let mut status_notice = Some("prior notice".to_owned());

        let rejected = store
            .steer_agent(
                AGENT_MAP_VIEW,
                "turn-stale",
                v1::SteerMethod::SendNow,
                Some("Check marker clamp".to_owned()),
                None,
            )
            .await
            .expect("steer rpc returns receipt");
        let ok = apply_receipt_outcome(
            &store,
            "steer",
            &rejected,
            Some((THREAD_MAP_VIEW, "Check marker clamp")),
            Some(THREAD_COORDINATOR),
            &mut composer_draft,
            &mut last_error,
            &mut status_notice,
        );
        assert!(!ok);
        assert!(
            last_error
                .as_deref()
                .is_some_and(|e| e.contains("stale turn")),
            "expected stale turn issue, got {last_error:?}"
        );
        assert!(status_notice.is_none());
        assert_eq!(
            store
                .snapshot()
                .drafts
                .get(THREAD_MAP_VIEW)
                .map(String::as_str),
            Some("Check marker clamp"),
            "rejected receipt must preserve submitted thread draft"
        );
        assert_eq!(composer_draft, "Keep coordinator draft");

        let failed = v1::Receipt {
            client_request_id: "req-fail".to_owned(),
            phase: Some(v1::ReceiptPhase::Failed as i32),
            issue: Some(v1::Issue {
                code: Some(v1::IssueCode::ProviderFailure as i32),
                provider: Some(v1::ProviderError {
                    reason_code: "quota_exhausted".to_owned(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let ok = apply_receipt_outcome(
            &store,
            "queue",
            &failed,
            Some((THREAD_MAP_VIEW, "Check marker clamp")),
            Some(THREAD_COORDINATOR),
            &mut composer_draft,
            &mut last_error,
            &mut status_notice,
        );
        assert!(!ok);
        assert!(
            last_error
                .as_deref()
                .is_some_and(|e| e.contains("quota_exhausted")),
            "failed receipt surfaces provider issue: {last_error:?}"
        );
        assert_eq!(
            store
                .snapshot()
                .drafts
                .get(THREAD_MAP_VIEW)
                .map(String::as_str),
            Some("Check marker clamp"),
            "failed receipt must preserve submitted thread draft"
        );

        let completed = store
            .enter_message(THREAD_MAP_VIEW, "Check marker clamp")
            .await
            .expect("enter_message succeeds");
        store.set_draft(THREAD_MAP_VIEW, "Check marker clamp + follow-up");
        let ok = apply_receipt_outcome(
            &store,
            "queue",
            &completed,
            Some((THREAD_MAP_VIEW, "Check marker clamp")),
            Some(THREAD_COORDINATOR),
            &mut composer_draft,
            &mut last_error,
            &mut status_notice,
        );
        assert!(ok);
        assert!(last_error.is_none());
        assert_eq!(
            store
                .snapshot()
                .drafts
                .get(THREAD_MAP_VIEW)
                .map(String::as_str),
            Some("Check marker clamp + follow-up"),
            "newer edits must not be clobbered on late receipt"
        );
        assert_eq!(composer_draft, "Keep coordinator draft");

        store.set_draft(THREAD_MAP_VIEW, "Check marker clamp");
        let ok = apply_receipt_outcome(
            &store,
            "queue",
            &completed,
            Some((THREAD_MAP_VIEW, "Check marker clamp")),
            Some(THREAD_COORDINATOR),
            &mut composer_draft,
            &mut last_error,
            &mut status_notice,
        );
        assert!(ok);
        assert!(
            store.snapshot().drafts.get(THREAD_MAP_VIEW).is_none(),
            "unchanged draft clears on completed receipt"
        );
        assert_eq!(
            composer_draft, "Keep coordinator draft",
            "other thread draft remains isolated"
        );
        assert_eq!(
            store
                .snapshot()
                .drafts
                .get(THREAD_COORDINATOR)
                .map(String::as_str),
            Some("Keep coordinator draft")
        );
        store.close();
    }

    #[test]
    fn grid_pin_cap_rejects_fifth_and_toggles_existing_pin() {
        let mut pins = vec![
            AGENT_LOCATION_STREAM.to_owned(),
            AGENT_MAP_VIEW.to_owned(),
            AGENT_CLIENT.to_owned(),
            AGENT_EVENTS.to_owned(),
        ];
        assert_eq!(
            pin_or_toggle_grid_agent(&mut pins, "agent-quality"),
            PinGridOutcome::AtLimit
        );
        assert_eq!(pins.len(), MAX_GRID_PINS);
        assert!(!pins.iter().any(|id| id == "agent-quality"));

        assert_eq!(
            pin_or_toggle_grid_agent(&mut pins, AGENT_EVENTS),
            PinGridOutcome::Unpinned
        );
        assert_eq!(pins.len(), 3);

        assert_eq!(
            pin_or_toggle_grid_agent(&mut pins, "agent-quality"),
            PinGridOutcome::Pinned
        );
        assert_eq!(pins.len(), MAX_GRID_PINS);
        assert!(pins.iter().any(|id| id == "agent-quality"));
    }

    #[tokio::test]
    async fn operational_stop_and_restart_dispatch_real_rpcs() {
        use akort_client::shadow::atlas::{AGENT_ANDROID_TESTS, AGENT_PR_WATCH, ENV_LOCAL};
        use akort_client::{BackendMode, DeviceScope, connect};

        let connected = connect(BackendMode::Shadow)
            .await
            .expect("shadow backend connects");
        let store = AkortStore::new(
            connected.client,
            DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-local".to_owned(),
            },
        );
        bootstrap_store(&store).await.expect("store bootstraps");
        let snap = store.snapshot();

        assert_eq!(
            operational_stop_kind(snap.agents.get(AGENT_PR_WATCH)),
            OperationalStopKind::Watcher
        );
        assert_eq!(
            operational_stop_kind(snap.agents.get(AGENT_MAP_VIEW)),
            OperationalStopKind::Subtree
        );
        assert_eq!(
            operational_stop_kind(snap.agents.get(AGENT_ANDROID_TESTS)),
            OperationalStopKind::SingleAgent
        );

        let watcher_target = AgentTarget {
            mission_id: MISSION_LIVE.to_owned(),
            agent_id: AGENT_PR_WATCH.to_owned(),
            thread_id: snap.agents[AGENT_PR_WATCH].thread_id.clone(),
        };
        let watcher_receipt = agent::set_watcher_enabled_rpc(&store, &watcher_target, false)
            .await
            .expect("set_watcher returns receipt");
        assert_eq!(
            classify_receipt("stop watcher", &watcher_receipt),
            ReceiptOutcome::Completed
        );

        let map_target = AgentTarget {
            mission_id: MISSION_LIVE.to_owned(),
            agent_id: AGENT_MAP_VIEW.to_owned(),
            thread_id: THREAD_MAP_VIEW.to_owned(),
        };
        let restart_req = agent::build_restart_agent_request(&store, &map_target);
        let restart_receipt = store
            .submit(Command::RestartAgent(restart_req))
            .await
            .expect("restart_agent returns receipt");
        assert_eq!(
            classify_receipt("restart agent", &restart_receipt),
            ReceiptOutcome::Accepted
        );

        let stop_req = agent::build_stop_subtree_request(
            &store,
            &map_target,
            snap.agents
                .get(AGENT_MAP_VIEW)
                .and_then(|a| a.r#ref.clone()),
        );
        let stop_receipt = store
            .submit(Command::StopSubtree(stop_req))
            .await
            .expect("stop_subtree returns receipt");
        assert_eq!(
            classify_receipt("stop subtree", &stop_receipt),
            ReceiptOutcome::Completed
        );
        store.close();
    }

    #[test]
    fn canonical_thread_link_and_view_stem_contracts() {
        let target = AgentTarget {
            mission_id: MISSION_LIVE.to_owned(),
            agent_id: AGENT_MAP_VIEW.to_owned(),
            thread_id: THREAD_MAP_VIEW.to_owned(),
        };
        assert_eq!(
            target.canonical_thread_link(),
            "akort://mission/mission-live-courier/agent/agent-map-view/thread/thread-map-view"
        );
        assert_eq!(AgentAction::ALL.len(), 10);
        assert_eq!(VIEW_STEMS.len(), 47);
        assert!(VIEW_STEMS.contains(&"imports"));
        assert!(VIEW_STEMS.contains(&"131-inline-agent-chat"));
        assert!(VIEW_STEMS.contains(&"102-veteran"));
        assert!(VIEW_STEMS.contains(&"130-agent-menu"));
        assert!(VIEW_STEMS.contains(&"w2-tree"));
        assert!(VIEW_STEMS.contains(&"w2-new-thread-popover"));
        assert!(VIEW_STEMS.contains(&"w2-context-handoff"));
        assert!(VIEW_STEMS.contains(&"w2-account-popover"));
        assert!(VIEW_STEMS.contains(&"w2-environments-3mode"));
        assert!(VIEW_STEMS.contains(&"w2-portrait"));
        assert!(VIEW_STEMS.contains(&"w2-4k"));
        assert!(VIEW_STEMS.contains(&"w2-onboarding-connect"));
        assert!(VIEW_STEMS.contains(&"w2-onboarding-project"));
        assert!(VIEW_STEMS.contains(&"w2-onboarding-stages"));
        assert!(VIEW_STEMS.contains(&"w2-onboarding-launch"));
    }

    #[test]
    fn active_popout_key_only_allows_detachable_surfaces() {
        let inline = AgentTarget {
            mission_id: MISSION_LIVE.to_owned(),
            agent_id: AGENT_MAP_VIEW.to_owned(),
            thread_id: THREAD_MAP_VIEW.to_owned(),
        };
        assert_eq!(
            agent::resolve_active_popout_key(
                false,
                false,
                Some(&inline),
                PanelTab::Tree,
                MISSION_LIVE,
                None,
                None,
                PR_248,
            ),
            Some(WindowKey::agent(MISSION_LIVE, AGENT_MAP_VIEW))
        );
        assert_eq!(
            agent::resolve_active_popout_key(
                false,
                false,
                None,
                PanelTab::Tree,
                MISSION_LIVE,
                Some(AGENT_MAP_VIEW),
                Some(MISSION_LIVE),
                PR_248,
            ),
            Some(WindowKey::agent(MISSION_LIVE, AGENT_MAP_VIEW))
        );
        assert_eq!(
            agent::resolve_active_popout_key(
                false,
                false,
                None,
                PanelTab::Grid,
                MISSION_LIVE,
                None,
                None,
                PR_248,
            ),
            Some(WindowKey::grid(MISSION_LIVE))
        );
        assert_eq!(
            agent::resolve_active_popout_key(
                false,
                false,
                None,
                PanelTab::Plan,
                MISSION_LIVE,
                None,
                None,
                PR_248,
            ),
            Some(WindowKey::plan(MISSION_LIVE))
        );
        assert_eq!(
            agent::resolve_active_popout_key(
                false,
                false,
                None,
                PanelTab::Prs,
                MISSION_LIVE,
                None,
                None,
                PR_248,
            ),
            Some(WindowKey::prs(MISSION_LIVE, PR_248))
        );
        assert_eq!(
            agent::resolve_active_popout_key(
                false,
                false,
                None,
                PanelTab::NeedsYou,
                MISSION_LIVE,
                Some(AGENT_MAP_VIEW),
                Some(MISSION_LIVE),
                PR_248,
            ),
            None
        );
        assert_eq!(
            agent::resolve_active_popout_key(
                false,
                false,
                None,
                PanelTab::Details,
                MISSION_LIVE,
                Some(AGENT_MAP_VIEW),
                Some(MISSION_LIVE),
                PR_248,
            ),
            None
        );
        assert_eq!(
            agent::resolve_active_popout_key(
                true,
                false,
                Some(&inline),
                PanelTab::Tree,
                MISSION_LIVE,
                Some(AGENT_MAP_VIEW),
                Some(MISSION_LIVE),
                PR_248,
            ),
            None
        );
        assert_eq!(
            agent::resolve_active_popout_key(
                false,
                true,
                None,
                PanelTab::Grid,
                MISSION_LIVE,
                None,
                None,
                PR_248,
            ),
            None
        );
    }

    #[gpui::test]
    fn wave2_view_stems_toasts_and_staged_handoff_lifecycle(cx: &mut gpui::TestAppContext) {
        use akort_client::shadow::atlas::{
            ACCOUNT_CLAUDE_MAX, AGENT_PR_WATCH, ENV_LOCAL, HARNESS_CLAUDE, MODEL_CLAUDE_OPUS,
            POOL_CLAUDE,
        };
        use akort_client::{BackendMode, DeviceScope, connect};

        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
        );
        let (store, shadow, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow)
                .await
                .expect("shadow backend connects");
            let store = AkortStore::new(
                connected.client,
                DeviceScope {
                    environment_id: ENV_LOCAL.to_owned(),
                    principal_id: "owner-test".to_owned(),
                    device_id: "desktop-local".to_owned(),
                },
            );
            let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
            (store, connected.shadow, mission_id)
        });

        let session = cx.new(|cx| {
            DesktopSession::new(
                rt.clone(),
                store.clone(),
                shadow,
                "Shadow",
                mission_id,
                false,
                cx,
            )
        });

        session.update(cx, |s, cx| {
            s.apply_initial_view("w2-new-thread-popover").unwrap();
            assert!(s.new_thread_popover_open);
            assert!(!s.dev_mode);

            s.apply_initial_view("w2-context-handoff").unwrap();
            assert!(s.route_picker_open);
            assert_eq!(s.route_picker_target_agent.as_deref(), Some(AGENT_MAP_VIEW));
            assert_eq!(
                s.inline_agent.as_ref().map(|t| t.agent_id.as_str()),
                Some(AGENT_MAP_VIEW)
            );

            s.apply_initial_view("w2-account-popover").unwrap();
            assert!(s.account_popover_open);

            s.apply_initial_view("w2-environments-3mode").unwrap();
            assert_eq!(
                s.active_management,
                Some(ManagementView::Environments(EnvTab::Connect))
            );
            assert_eq!(s.remote_connect_mode, RemoteConnectMode::TailscalePairing);

            s.apply_initial_view("w2-portrait").unwrap();
            assert!((s.portrait_fraction - 0.45).abs() < f32::EPSILON);

            s.apply_initial_view("w2-tree").unwrap();
            assert_eq!(s.active_tab, PanelTab::Tree);
            assert!(s.active_management.is_none());

            // PR watch is Waiting (not Running), so AfterCurrentTurn stages locally + pushes Undo toast.
            let staged = StagedHandoff {
                target_route: v1::RouteTarget {
                    environment_id: ENV_LOCAL.to_owned(),
                    harness_key: HARNESS_CLAUDE.to_owned(),
                    model_key: MODEL_CLAUDE_OPUS.to_owned(),
                    pool_key: POOL_CLAUDE.to_owned(),
                    effort_key: None,
                    execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
                },
                account_key: ACCOUNT_CLAUDE_MAX.to_owned(),
                display_label: "Claude Opus · Max".to_owned(),
                context_mode: HandoffContextMode::SmartSummary,
                timing: HandoffTiming::AfterCurrentTurn,
            };
            s.handoff_agent_route(AGENT_PR_WATCH, staged, cx);
            assert!(s.staged_handoffs.contains_key(AGENT_PR_WATCH));
            assert_eq!(s.toasts.len(), 1);
            assert_eq!(s.toasts[0].kind, ToastKind::Undo);

            let toast_id = s.toasts[0].id;
            s.set_toast_hovered(toast_id, true, cx);
            assert!(s.toasts[0].hovered);
            s.trigger_toast_action(toast_id, cx);
            assert!(!s.staged_handoffs.contains_key(AGENT_PR_WATCH));
            assert!(s.toasts.is_empty());

            s.toggle_tree_deck("deck-a", cx);
            assert!(s.tree_expanded_decks.contains("deck-a"));
            s.collapse_all_tree_decks(cx);
            assert!(s.tree_expanded_decks.is_empty());

            s.request_reveal_agent(AGENT_MAP_VIEW.to_owned(), cx);
            assert_eq!(
                s.take_pending_reveal_agent().as_deref(),
                Some(AGENT_MAP_VIEW)
            );
            assert_eq!(s.take_pending_reveal_agent(), None);
        });

        store.close();
    }

    #[gpui::test]
    fn wave2_mutations_dispatch_real_seam_a_rpcs_against_shadow(cx: &mut gpui::TestAppContext) {
        use akort_client::shadow::atlas::{
            ACCOUNT_CLAUDE_MAX, AGENT_COORDINATOR, ENV_LOCAL, HARNESS_CLAUDE, HEAD_248,
            MODEL_CLAUDE_OPUS, POOL_CLAUDE, PROJECT_ATLAS,
        };
        use akort_client::{BackendMode, DeviceScope, connect};

        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
        );
        let (store, shadow, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow)
                .await
                .expect("shadow backend connects");
            let store = AkortStore::new(
                connected.client,
                DeviceScope {
                    environment_id: ENV_LOCAL.to_owned(),
                    principal_id: "owner-test".to_owned(),
                    device_id: "desktop-local".to_owned(),
                },
            );
            let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
            (store, connected.shadow, mission_id)
        });

        let session = cx.new(|cx| {
            DesktopSession::new(
                rt.clone(),
                store.clone(),
                shadow,
                "Shadow",
                mission_id,
                false,
                cx,
            )
        });

        let watched_before = store.snapshot().prs.get(PR_248).is_some_and(|p| p.watched);
        session.update(cx, |s, cx| {
            s.toggle_watch_pr(PR_248, cx);
            s.approve_pr(PR_248, HEAD_248, cx);
            s.handoff_agent_route(
                AGENT_COORDINATOR,
                StagedHandoff {
                    target_route: v1::RouteTarget {
                        environment_id: ENV_LOCAL.to_owned(),
                        harness_key: HARNESS_CLAUDE.to_owned(),
                        model_key: MODEL_CLAUDE_OPUS.to_owned(),
                        pool_key: POOL_CLAUDE.to_owned(),
                        effort_key: None,
                        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
                    },
                    account_key: ACCOUNT_CLAUDE_MAX.to_owned(),
                    display_label: "Claude Opus · Max".to_owned(),
                    context_mode: HandoffContextMode::FullContext,
                    timing: HandoffTiming::Immediate,
                },
                cx,
            );
            s.create_thread(
                PROJECT_ATLAS.to_owned(),
                v1::WorktreePolicy::SharedCheckout,
                ENV_LOCAL.to_owned(),
                "Verify wave 2 thread creation".to_owned(),
                None,
                cx,
            );
        });

        rt.block_on(async {
            tokio::time::timeout(
                Duration::from_secs(5),
                store.wait_for(move |snap| {
                    snap.prs.get(PR_248).is_some_and(|p| {
                        p.watched != watched_before
                            && p.approved_head_sha.as_deref() == Some(HEAD_248)
                    }) && snap
                        .pins
                        .get(AGENT_COORDINATOR)
                        .is_some_and(|p| p.account_key == ACCOUNT_CLAUDE_MAX)
                        && snap
                            .missions
                            .values()
                            .any(|m| m.title.contains("Verify wave 2 thread creation"))
                }),
            )
            .await
            .expect("mutations committed in shadow store")
            .expect("store stream alive");
        });

        cx.run_until_parked();
        session.read_with(cx, |s, _| {
            assert_eq!(s.last_error, None);
            assert!(
                s.toasts
                    .iter()
                    .any(|t| t.title.as_ref() == "PR watch preference saved locally"),
                "expected honest local PR watch toast, got {:?}",
                s.toasts
            );
            assert!(
                s.toasts
                    .iter()
                    .any(|t| t.title.as_ref() == "PR approval recorded locally"),
                "expected honest local PR approval toast, got {:?}",
                s.toasts
            );
            assert!(
                s.toasts
                    .iter()
                    .any(|t| t.title.as_ref() == "Thread created"),
                "expected Thread created toast, got {:?}",
                s.toasts
            );
        });

        store.close();
    }

    #[gpui::test]
    fn deferred_after_turn_handoff_separates_local_undo_from_backend_queued_info(
        cx: &mut gpui::TestAppContext,
    ) {
        use akort_client::shadow::atlas::{
            ACCOUNT_CLAUDE_MAX, AGENT_PR_WATCH, ENV_LOCAL, HARNESS_CLAUDE, MODEL_CLAUDE_OPUS,
            POOL_CLAUDE,
        };
        use akort_client::{BackendMode, DeviceScope, connect};

        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
        );
        let (store, shadow, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow)
                .await
                .expect("shadow backend connects");
            let store = AkortStore::new(
                connected.client,
                DeviceScope {
                    environment_id: ENV_LOCAL.to_owned(),
                    principal_id: "owner-test".to_owned(),
                    device_id: "desktop-local".to_owned(),
                },
            );
            let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
            (store, connected.shadow, mission_id)
        });

        let session = cx.new(|cx| {
            DesktopSession::new(
                rt.clone(),
                store.clone(),
                shadow,
                "Shadow",
                mission_id,
                false,
                cx,
            )
        });

        let next_turn_handoff = StagedHandoff {
            target_route: v1::RouteTarget {
                environment_id: ENV_LOCAL.to_owned(),
                harness_key: HARNESS_CLAUDE.to_owned(),
                model_key: MODEL_CLAUDE_OPUS.to_owned(),
                pool_key: POOL_CLAUDE.to_owned(),
                effort_key: None,
                execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
            },
            account_key: ACCOUNT_CLAUDE_MAX.to_owned(),
            display_label: "Claude Opus · Max".to_owned(),
            context_mode: HandoffContextMode::SmartSummary,
            timing: HandoffTiming::AfterCurrentTurn,
        };

        // Client-side staged handoff (non-running agent) supports Undo and cancels cleanly.
        let local_undo_toast_id = session.update(cx, |s, cx| {
            assert_ne!(
                s.agent(AGENT_PR_WATCH)
                    .and_then(DesktopSession::agent_state),
                Some(AgentState::Running)
            );
            s.handoff_agent_route(AGENT_PR_WATCH, next_turn_handoff.clone(), cx);
            assert!(s.staged_handoffs.contains_key(AGENT_PR_WATCH));
            assert!(!s.is_handoff_backend_queued(AGENT_PR_WATCH));
            let toast = s
                .toasts
                .iter()
                .find(|t| t.kind == ToastKind::Undo)
                .expect("client-side staged handoff must push an Undo toast");
            assert_eq!(
                toast.undo,
                Some(ToastUndoAction::CancelStagedHandoff {
                    agent_id: AGENT_PR_WATCH.to_owned(),
                })
            );
            toast.id
        });
        session.update(cx, |s, cx| {
            s.trigger_toast_action(local_undo_toast_id, cx);
        });
        session.read_with(cx, |s, _| {
            assert!(!s.staged_handoffs.contains_key(AGENT_PR_WATCH));
            assert!(!s.is_handoff_backend_queued(AGENT_PR_WATCH));
        });

        // Backend-accepted NextTurn switch (running agent) pushes a non-undoable Info toast.
        let pin_gen_before = store
            .snapshot()
            .pins
            .get(AGENT_MAP_VIEW)
            .map_or(0, |p| p.generation);
        session.update(cx, |s, cx| {
            assert_eq!(
                s.agent(AGENT_MAP_VIEW)
                    .and_then(DesktopSession::agent_state),
                Some(AgentState::Running)
            );
            s.handoff_agent_route(AGENT_MAP_VIEW, next_turn_handoff.clone(), cx);
        });

        rt.block_on(async {
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
        });
        cx.run_until_parked();

        session.read_with(cx, |s, _| {
            assert!(
                s.staged_handoffs.contains_key(AGENT_MAP_VIEW),
                "deferred Accepted receipt must keep queued handoff entry visible"
            );
            assert!(
                s.is_handoff_backend_queued(AGENT_MAP_VIEW),
                "deferred Accepted receipt must mark entry as backend-queued"
            );
            assert!(
                !s.toasts
                    .iter()
                    .any(|t| t.title.as_ref().contains("Switched route")),
                "deferred Accepted receipt must never claim Switched route: {:?}",
                s.toasts
            );
            let toast = s
                .toasts
                .iter()
                .find(|t| t.title.as_ref() == "Route switch queued for next turn")
                .expect("expected deferred handoff info toast");
            assert_eq!(toast.kind, ToastKind::Info);
            assert_eq!(toast.undo, None);
            assert_eq!(toast.action_label, None);
        });

        // Local cancel must not clear a backend-queued switch; only a terminal receipt clears it.
        let queued_cmd_id = session.read_with(cx, |s, _| {
            s.backend_queued_command_id(AGENT_MAP_VIEW)
                .expect("backend-queued switch must track command_id")
                .to_owned()
        });
        session.update(cx, |s, cx| {
            s.cancel_staged_handoff(AGENT_MAP_VIEW, cx);
        });
        session.read_with(cx, |s, _| {
            assert!(s.staged_handoffs.contains_key(AGENT_MAP_VIEW));
            assert!(s.is_handoff_backend_queued(AGENT_MAP_VIEW));
        });

        rt.block_on(async {
            store
                .set_agent_route(
                    AGENT_MAP_VIEW,
                    next_turn_handoff.target_route.clone(),
                    v1::ContextPolicy::Compact,
                    v1::RouteApplyTiming::Immediate,
                    Some(ACCOUNT_CLAUDE_MAX.to_owned()),
                )
                .await
                .expect("pin advancing switch succeeds");
            tokio::time::timeout(
                Duration::from_secs(5),
                store.wait_for(move |snap| {
                    snap.pins
                        .get(AGENT_MAP_VIEW)
                        .is_some_and(|p| p.generation > pin_gen_before)
                        && snap
                            .receipts
                            .get(&queued_cmd_id)
                            .is_some_and(|r| r.phase == Some(v1::ReceiptPhase::Rejected as i32))
                }),
            )
            .await
            .expect("superseded receipt settles")
            .expect("store stream alive");
        });
        cx.run_until_parked();
        session.read_with(cx, |s, _| {
            assert!(!s.staged_handoffs.contains_key(AGENT_MAP_VIEW));
            assert!(!s.is_handoff_backend_queued(AGENT_MAP_VIEW));
        });

        session.update(cx, |s, cx| {
            s.open_new_thread_popover(cx);
            s.create_thread(
                "proj-nonexistent".to_owned(),
                v1::WorktreePolicy::IsolatedPerLane,
                ENV_LOCAL.to_owned(),
                "Should preserve popover on error".to_owned(),
                None,
                cx,
            );
        });
        rt.block_on(async {
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
        });
        cx.run_until_parked();
        session.read_with(cx, |s, _| {
            assert!(
                s.new_thread_popover_open,
                "rejected CreateMission must keep popover open"
            );
            assert!(!s.new_thread_submitting);
            assert!(
                s.toasts.iter().any(|t| t.kind == ToastKind::Error),
                "rejected CreateMission must push an Error toast"
            );
        });

        store.close();
    }

    #[gpui::test]
    fn new_thread_submission_fencing_protects_reopened_popover_and_newer_draft(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::atomic::{AtomicBool, Ordering};

        use akort_client::shadow::atlas::{ENV_LOCAL, PROJECT_ATLAS};
        use akort_client::{BackendMode, DeviceScope, connect};
        use parking_lot::Mutex;

        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
        );
        let (store, shadow, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow)
                .await
                .expect("shadow backend connects");
            let store = AkortStore::new(
                connected.client,
                DeviceScope {
                    environment_id: ENV_LOCAL.to_owned(),
                    principal_id: "owner-test".to_owned(),
                    device_id: "desktop-local".to_owned(),
                },
            );
            let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
            (store, connected.shadow, mission_id)
        });

        let session = cx.new(|cx| {
            DesktopSession::new(
                rt.clone(),
                store.clone(),
                shadow,
                "Shadow",
                mission_id,
                false,
                cx,
            )
        });

        let initial_missions = store.snapshot().missions.len();
        let prompt_draft = Arc::new(Mutex::new("First thread draft".to_owned()));
        let first_cb_accepted = Arc::new(AtomicBool::new(false));
        let second_cb_accepted = Arc::new(AtomicBool::new(true));

        let prompt_for_cb = prompt_draft.clone();
        let first_flag = first_cb_accepted.clone();
        let second_flag = second_cb_accepted.clone();
        session.update(cx, |s, cx| {
            s.open_new_thread_popover(cx);
            let submitted_prompt = prompt_draft.lock().clone();
            s.create_thread_with_callback(
                PROJECT_ATLAS.to_owned(),
                v1::WorktreePolicy::IsolatedPerLane,
                ENV_LOCAL.to_owned(),
                submitted_prompt.clone(),
                None,
                cx,
                move |accepted, _| {
                    first_flag.store(accepted, Ordering::SeqCst);
                    if !accepted {
                        return false;
                    }
                    let mut draft = prompt_for_cb.lock();
                    if *draft == submitted_prompt {
                        draft.clear();
                        true
                    } else {
                        false
                    }
                },
            );
            assert!(s.new_thread_submitting);
            assert_eq!(s.new_thread_submit_seq, 1);

            // Second concurrent submission is blocked while the first is in flight.
            s.create_thread_with_callback(
                PROJECT_ATLAS.to_owned(),
                v1::WorktreePolicy::IsolatedPerLane,
                ENV_LOCAL.to_owned(),
                "Blocked concurrent draft".to_owned(),
                None,
                cx,
                move |accepted, _| {
                    second_flag.store(accepted, Ordering::SeqCst);
                    accepted
                },
            );
            assert_eq!(s.new_thread_submit_seq, 1);

            // Closing and reopening does not clear new_thread_submitting.
            s.close_new_thread_popover(cx);
            assert!(!s.new_thread_popover_open);
            assert!(s.new_thread_submitting);

            s.open_new_thread_popover(cx);
            assert!(s.new_thread_popover_open);
            assert!(s.new_thread_submitting);
            *prompt_draft.lock() = "Newer reopened draft".to_owned();
        });

        assert!(!second_cb_accepted.load(Ordering::SeqCst));

        rt.block_on(async {
            tokio::time::timeout(
                Duration::from_secs(5),
                store.wait_for(|snap| {
                    snap.missions
                        .values()
                        .any(|m| m.title.contains("First thread draft"))
                }),
            )
            .await
            .expect("first submission arrives in store")
            .expect("store stream alive");
        });
        cx.run_until_parked();

        session.read_with(cx, |s, _| {
            assert!(
                s.new_thread_popover_open,
                "delayed completion from an earlier submission must not close a reopened popover"
            );
            assert!(!s.new_thread_submitting);
            assert_eq!(s.snapshot.missions.len(), initial_missions + 1);
        });
        assert!(!first_cb_accepted.load(Ordering::SeqCst));
        assert_eq!(*prompt_draft.lock(), "Newer reopened draft");

        store.close();
    }

    #[gpui::test]
    fn deferred_next_turn_receipt_clears_on_rejection_without_pin_bump_and_ignores_unrelated_rollover(
        cx: &mut gpui::TestAppContext,
    ) {
        use akort_client::shadow::atlas::{
            ACCOUNT_CLAUDE_MAX, ACCOUNT_NORTH, ENV_LOCAL, HARNESS_CLAUDE, MODEL_CLAUDE_OPUS,
            POOL_CLAUDE,
        };
        use akort_client::{BackendMode, DeviceScope, connect};

        let claude_next_turn = StagedHandoff {
            target_route: v1::RouteTarget {
                environment_id: ENV_LOCAL.to_owned(),
                harness_key: HARNESS_CLAUDE.to_owned(),
                model_key: MODEL_CLAUDE_OPUS.to_owned(),
                pool_key: POOL_CLAUDE.to_owned(),
                effort_key: None,
                execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
            },
            account_key: ACCOUNT_CLAUDE_MAX.to_owned(),
            display_label: "Claude Opus · Max".to_owned(),
            context_mode: HandoffContextMode::SmartSummary,
            timing: HandoffTiming::AfterCurrentTurn,
        };

        // (a) Terminal Rejected receipt with unchanged pin.generation clears queued pill + pushes Error toast.
        {
            let rt = Arc::new(
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("tokio runtime"),
            );
            let (store, shadow, mission_id) = rt.block_on(async {
                let connected = connect(BackendMode::Shadow)
                    .await
                    .expect("shadow backend connects");
                let store = AkortStore::new(
                    connected.client,
                    DeviceScope {
                        environment_id: ENV_LOCAL.to_owned(),
                        principal_id: "owner-test".to_owned(),
                        device_id: "desktop-local".to_owned(),
                    },
                );
                let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
                (store, connected.shadow, mission_id)
            });
            let shadow_ctl = shadow.clone().expect("shadow controls");
            let session = cx.new(|cx| {
                DesktopSession::new(
                    rt.clone(),
                    store.clone(),
                    shadow,
                    "Shadow",
                    mission_id,
                    false,
                    cx,
                )
            });

            let pin_gen_before = store
                .snapshot()
                .pins
                .get(AGENT_MAP_VIEW)
                .map_or(0, |p| p.generation);
            session.update(cx, |s, cx| {
                s.handoff_agent_route(AGENT_MAP_VIEW, claude_next_turn.clone(), cx);
            });
            rt.block_on(async {
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
            });
            cx.run_until_parked();

            let cmd_id = session.read_with(cx, |s, _| {
                assert!(s.staged_handoffs.contains_key(AGENT_MAP_VIEW));
                assert!(s.is_handoff_backend_queued(AGENT_MAP_VIEW));
                s.backend_queued_command_id(AGENT_MAP_VIEW)
                    .expect("queued handoff must track command_id")
                    .to_owned()
            });

            let wait_cmd_id = cmd_id.clone();
            rt.block_on(async {
                shadow_ctl
                    .inject(ScenarioInput::MacroQuotaExhausted {
                        account_key: ACCOUNT_CLAUDE_MAX.to_owned(),
                    })
                    .await
                    .expect("exhaust target account");
                shadow_ctl
                    .inject(ScenarioInput::TurnBoundary {
                        agent_id: AGENT_MAP_VIEW.to_owned(),
                    })
                    .await
                    .expect("advance turn boundary");
                tokio::time::timeout(
                    Duration::from_secs(5),
                    store.wait_for(move |snap| {
                        snap.receipts
                            .get(&wait_cmd_id)
                            .is_some_and(|r| r.phase == Some(v1::ReceiptPhase::Rejected as i32))
                    }),
                )
                .await
                .expect("terminal Rejected receipt arrives")
                .expect("store stream alive");
            });
            cx.run_until_parked();

            session.read_with(cx, |s, _| {
                assert_eq!(
                    s.snapshot
                        .pins
                        .get(AGENT_MAP_VIEW)
                        .map_or(0, |p| p.generation),
                    pin_gen_before,
                    "pin.generation must remain unchanged when target account is blocked"
                );
                assert!(!s.staged_handoffs.contains_key(AGENT_MAP_VIEW));
                assert!(!s.is_handoff_backend_queued(AGENT_MAP_VIEW));
                assert!(
                    s.toasts.iter().any(|t| {
                        t.kind == ToastKind::Error && t.title.as_ref().contains("blocked")
                    }),
                    "expected Error toast with rejection detail, got {:?}",
                    s.toasts
                );
                assert!(
                    !s.toasts
                        .iter()
                        .any(|t| t.title.as_ref().contains("Switched route")),
                    "rejected deferred switch must never announce Switched route: {:?}",
                    s.toasts
                );
            });
            store.close();
        }

        // (b) Unrelated rollover pin bump while command receipt is still Accepted must not falsely announce Switched route.
        {
            let rt = Arc::new(
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("tokio runtime"),
            );
            let (store, shadow, mission_id) = rt.block_on(async {
                let connected = connect(BackendMode::Shadow)
                    .await
                    .expect("shadow backend connects");
                let store = AkortStore::new(
                    connected.client,
                    DeviceScope {
                        environment_id: ENV_LOCAL.to_owned(),
                        principal_id: "owner-test".to_owned(),
                        device_id: "desktop-local".to_owned(),
                    },
                );
                let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
                (store, connected.shadow, mission_id)
            });
            let shadow_ctl = shadow.clone().expect("shadow controls");
            let session = cx.new(|cx| {
                DesktopSession::new(
                    rt.clone(),
                    store.clone(),
                    shadow,
                    "Shadow",
                    mission_id,
                    false,
                    cx,
                )
            });

            let pin_gen_before = store
                .snapshot()
                .pins
                .get(AGENT_MAP_VIEW)
                .map_or(0, |p| p.generation);
            session.update(cx, |s, cx| {
                s.handoff_agent_route(AGENT_MAP_VIEW, claude_next_turn.clone(), cx);
            });
            rt.block_on(async {
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
            });
            cx.run_until_parked();

            let cmd_id = session.read_with(cx, |s, _| {
                s.backend_queued_command_id(AGENT_MAP_VIEW)
                    .expect("queued handoff must track command_id")
                    .to_owned()
            });

            rt.block_on(async {
                shadow_ctl
                    .inject(ScenarioInput::MacroQuotaExhausted {
                        account_key: ACCOUNT_NORTH.to_owned(),
                    })
                    .await
                    .expect("exhaust current account to trigger rollover");
                tokio::time::timeout(
                    Duration::from_secs(5),
                    store.wait_for(move |snap| {
                        snap.pins
                            .get(AGENT_MAP_VIEW)
                            .is_some_and(|p| p.generation > pin_gen_before)
                    }),
                )
                .await
                .expect("unrelated rollover bumps pin.generation")
                .expect("store stream alive");
            });
            cx.run_until_parked();

            session.read_with(cx, |s, _| {
                assert_eq!(
                    s.snapshot.receipts.get(&cmd_id).and_then(|r| r.phase),
                    Some(v1::ReceiptPhase::Accepted as i32),
                    "command receipt must still be Accepted after unrelated rollover"
                );
                assert!(
                    s.staged_handoffs.contains_key(AGENT_MAP_VIEW)
                        && s.is_handoff_backend_queued(AGENT_MAP_VIEW),
                    "unrelated rollover pin bump must not prematurely clear queued handoff"
                );
                assert!(
                    !s.toasts
                        .iter()
                        .any(|t| t.title.as_ref().contains("Switched route")),
                    "unrelated rollover pin bump must never announce Switched route: {:?}",
                    s.toasts
                );
            });

            let wait_cmd_id = cmd_id.clone();
            rt.block_on(async {
                shadow_ctl
                    .inject(ScenarioInput::TurnBoundary {
                        agent_id: AGENT_MAP_VIEW.to_owned(),
                    })
                    .await
                    .expect("advance turn boundary");
                tokio::time::timeout(
                    Duration::from_secs(5),
                    store.wait_for(move |snap| {
                        snap.receipts
                            .get(&wait_cmd_id)
                            .is_some_and(|r| r.phase == Some(v1::ReceiptPhase::Rejected as i32))
                    }),
                )
                .await
                .expect("stale pending switch settles as Rejected")
                .expect("store stream alive");
            });
            cx.run_until_parked();

            session.read_with(cx, |s, _| {
                assert!(!s.staged_handoffs.contains_key(AGENT_MAP_VIEW));
                assert!(!s.is_handoff_backend_queued(AGENT_MAP_VIEW));
                assert!(
                    s.toasts.iter().any(|t| {
                        t.kind == ToastKind::Error && t.title.as_ref().contains("revision conflict")
                    }),
                    "expected revision conflict Error toast after rollover, got {:?}",
                    s.toasts
                );
                assert!(
                    !s.toasts
                        .iter()
                        .any(|t| t.title.as_ref().contains("Switched route")),
                    "rejected switch after rollover must never announce Switched route: {:?}",
                    s.toasts
                );
            });
            store.close();
        }

        // (c) Terminal Completed receipt at TurnBoundary clears queued pill and pushes Switched route toast.
        {
            let rt = Arc::new(
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("tokio runtime"),
            );
            let (store, shadow, mission_id) = rt.block_on(async {
                let connected = connect(BackendMode::Shadow)
                    .await
                    .expect("shadow backend connects");
                let store = AkortStore::new(
                    connected.client,
                    DeviceScope {
                        environment_id: ENV_LOCAL.to_owned(),
                        principal_id: "owner-test".to_owned(),
                        device_id: "desktop-local".to_owned(),
                    },
                );
                let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
                (store, connected.shadow, mission_id)
            });
            let shadow_ctl = shadow.clone().expect("shadow controls");
            let session = cx.new(|cx| {
                DesktopSession::new(
                    rt.clone(),
                    store.clone(),
                    shadow,
                    "Shadow",
                    mission_id,
                    false,
                    cx,
                )
            });

            session.update(cx, |s, cx| {
                s.handoff_agent_route(AGENT_MAP_VIEW, claude_next_turn.clone(), cx);
            });
            rt.block_on(async {
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
            });
            cx.run_until_parked();

            let cmd_id = session.read_with(cx, |s, _| {
                s.backend_queued_command_id(AGENT_MAP_VIEW)
                    .expect("queued handoff must track command_id")
                    .to_owned()
            });

            let wait_cmd_id = cmd_id.clone();
            rt.block_on(async {
                shadow_ctl
                    .inject(ScenarioInput::TurnBoundary {
                        agent_id: AGENT_MAP_VIEW.to_owned(),
                    })
                    .await
                    .expect("advance turn boundary");
                tokio::time::timeout(
                    Duration::from_secs(5),
                    store.wait_for(move |snap| {
                        snap.receipts
                            .get(&wait_cmd_id)
                            .is_some_and(|r| r.phase == Some(v1::ReceiptPhase::Completed as i32))
                    }),
                )
                .await
                .expect("terminal Completed receipt arrives")
                .expect("store stream alive");
            });
            cx.run_until_parked();

            session.read_with(cx, |s, _| {
                assert!(!s.staged_handoffs.contains_key(AGENT_MAP_VIEW));
                assert!(!s.is_handoff_backend_queued(AGENT_MAP_VIEW));
                assert!(
                    s.toasts.iter().any(|t| {
                        t.kind == ToastKind::Info && t.title.as_ref().contains("Switched route")
                    }),
                    "expected Switched route Info toast on Completed receipt, got {:?}",
                    s.toasts
                );
            });
            store.close();
        }

        // (d) A rejected second handoff for the same agent must NOT clear an earlier accepted NextTurn command.
        {
            let rt = Arc::new(
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("tokio runtime"),
            );
            let (store, shadow, mission_id) = rt.block_on(async {
                let connected = connect(BackendMode::Shadow)
                    .await
                    .expect("shadow backend connects");
                let store = AkortStore::new(
                    connected.client,
                    DeviceScope {
                        environment_id: ENV_LOCAL.to_owned(),
                        principal_id: "owner-test".to_owned(),
                        device_id: "desktop-local".to_owned(),
                    },
                );
                let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
                (store, connected.shadow, mission_id)
            });
            let shadow_ctl = shadow.clone().expect("shadow controls");
            let session = cx.new(|cx| {
                DesktopSession::new(
                    rt.clone(),
                    store.clone(),
                    shadow,
                    "Shadow",
                    mission_id,
                    false,
                    cx,
                )
            });

            // First handoff is accepted and queued for next turn.
            session.update(cx, |s, cx| {
                s.handoff_agent_route(AGENT_MAP_VIEW, claude_next_turn.clone(), cx);
            });
            rt.block_on(async {
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
            });
            cx.run_until_parked();

            let first_cmd_id = session.read_with(cx, |s, _| {
                s.backend_queued_command_id(AGENT_MAP_VIEW)
                    .expect("first queued handoff must track command_id")
                    .to_owned()
            });

            // Second handoff for the same agent targets a nonexistent model and is rejected.
            let bad_handoff = StagedHandoff {
                target_route: v1::RouteTarget {
                    environment_id: ENV_LOCAL.to_owned(),
                    harness_key: "claude".to_owned(),
                    model_key: "model-does-not-exist".to_owned(),
                    pool_key: "claude-max".to_owned(),
                    effort_key: None,
                    execution_mode: None,
                },
                account_key: String::new(),
                display_label: "Missing model".to_owned(),
                context_mode: HandoffContextMode::SmartSummary,
                timing: HandoffTiming::AfterCurrentTurn,
            };
            session.update(cx, |s, cx| {
                s.handoff_agent_route(AGENT_MAP_VIEW, bad_handoff, cx);
            });
            rt.block_on(async {
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
            });
            cx.run_until_parked();

            // Earlier accepted NextTurn handoff must remain intact while the rejection surfaces an error toast.
            session.read_with(cx, |s, _| {
                assert_eq!(
                    s.backend_queued_command_id(AGENT_MAP_VIEW),
                    Some(first_cmd_id.as_str()),
                    "rejected second handoff must not clear an earlier accepted command"
                );
                assert_eq!(
                    s.staged_handoffs
                        .get(AGENT_MAP_VIEW)
                        .map(|h| h.display_label.as_str()),
                    Some("Claude Opus · Max"),
                    "earlier accepted staged handoff label must remain visible"
                );
                assert!(
                    s.toasts.iter().any(|t| t.kind == ToastKind::Error),
                    "rejected second handoff must still surface an error toast"
                );
            });

            // Advancing TurnBoundary still settles the first accepted handoff cleanly.
            let wait_cmd_id = first_cmd_id.clone();
            rt.block_on(async {
                shadow_ctl
                    .inject(ScenarioInput::TurnBoundary {
                        agent_id: AGENT_MAP_VIEW.to_owned(),
                    })
                    .await
                    .expect("advance turn boundary");
                tokio::time::timeout(
                    Duration::from_secs(5),
                    store.wait_for(move |snap| {
                        snap.receipts
                            .get(&wait_cmd_id)
                            .is_some_and(|r| r.phase == Some(v1::ReceiptPhase::Completed as i32))
                    }),
                )
                .await
                .expect("first command settles Completed at turn boundary")
                .expect("store stream alive");
            });
            cx.run_until_parked();

            session.read_with(cx, |s, _| {
                assert!(!s.staged_handoffs.contains_key(AGENT_MAP_VIEW));
                assert!(!s.is_handoff_backend_queued(AGENT_MAP_VIEW));
            });
            store.close();
        }
    }

    #[gpui::test]
    fn wave4_seam_hydrates_and_dispatches_against_shadow(cx: &mut gpui::TestAppContext) {
        use akort_client::shadow::atlas::{AGENT_PR_WATCH, ENV_LOCAL, NODE_MAP_VIEW};
        use akort_client::{BackendMode, DeviceScope, connect};

        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
        );
        let (store, shadow, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow)
                .await
                .expect("shadow backend connects");
            let store = AkortStore::new(
                connected.client,
                DeviceScope {
                    environment_id: ENV_LOCAL.to_owned(),
                    principal_id: "owner-test".to_owned(),
                    device_id: "desktop-local".to_owned(),
                },
            );
            let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
            (store, connected.shadow, mission_id)
        });
        let session = cx.new(|cx| {
            DesktopSession::new(
                rt.clone(),
                store.clone(),
                shadow,
                "Shadow",
                mission_id.clone(),
                false,
                cx,
            )
        });
        // Waits for the store, then lets the session fold the outcome (and spawn any follow-up refresh).
        let settle =
            |cx: &mut gpui::TestAppContext,
             what: &str,
             cond: Box<dyn Fn(&StoreSnapshot) -> bool + Send + Sync>| {
                rt.block_on(async {
                    tokio::time::timeout(Duration::from_secs(5), store.wait_for(cond))
                        .await
                        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
                        .expect("store stream alive");
                });
                cx.run_until_parked();
            };
        let receipts = |s: &StoreSnapshot| s.receipts.len();

        session.read_with(cx, |s, _| {
            assert!(s.is_settled());
            assert!(s.account_sources().is_empty());
            assert!(s.import_manifests().is_empty());
            assert!(s.thread_read_grants().is_empty());
            assert!(s.plan_adoptions().is_empty());
            assert!(s.model_approval_policies().is_empty());
            assert_eq!(s.update_phase(), Some(v1::UpdatePhase::Idle));
            assert!(!s.has_available_update() && !s.has_staged_update());
            assert!(s.pr_guide(PR_248).is_empty());
        });

        let source = v1::AccountSource {
            r#ref: Some(v1::Ref {
                kind: "account_sources".to_owned(),
                id: "src-seam".to_owned(),
                ..Default::default()
            }),
            kind: Some(v1::AccountSourceKind::Custom as i32),
            harness_key: "claude".to_owned(),
            label: "Seam proxy".to_owned(),
            priority: 3,
            enabled: true,
            base_url: Some("https://proxy.example:8443".to_owned()),
            upstream_identity: "seam@example".to_owned(),
            refresh_owner: Some(v1::AccountRefreshOwner::None as i32),
            generation: 1,
            ..Default::default()
        };
        let before = receipts(&store.snapshot());
        session.update(cx, |s, cx| {
            s.add_account_source(source, cx);
            s.create_thread_read_grant(
                THREAD_MAP_VIEW,
                AGENT_PR_WATCH,
                v1::ThreadReadGranteeKind::Agent,
                cx,
            );
        });
        settle(
            cx,
            "account source + grant receipts",
            Box::new(move |s| receipts(s) >= before + 2),
        );
        settle(
            cx,
            "account source + grant refreshes",
            Box::new(|s| {
                s.account_sources.contains_key("src-seam")
                    && s.thread_read_grants
                        .values()
                        .any(|g| g.grantee_id == AGENT_PR_WATCH)
            }),
        );
        session.read_with(cx, |s, _| {
            assert_eq!(s.last_error, None);
            let ids: Vec<&str> = s
                .account_sources_for_harness("claude")
                .into_iter()
                .filter_map(|src| src.r#ref.as_ref().map(|r| r.id.as_str()))
                .collect();
            assert_eq!(ids, ["src-seam"]);
            assert!(s.account_source_status("src-seam").is_some());
            let grants = s.active_thread_read_grants(THREAD_MAP_VIEW);
            assert_eq!(grants.len(), 1);
            assert_eq!(grants[0].mission_id, mission_id);
            assert_eq!(s.thread_read_grants_for_grantee(AGENT_PR_WATCH).len(), 1);
        });

        let structural = session.read_with(cx, |s, _| {
            s.snapshot
                .plan_nodes
                .get(NODE_MAP_VIEW)
                .expect("map view node")
                .structural_revision
        });
        let before = receipts(&store.snapshot());
        session.update(cx, |s, cx| {
            s.waive_design(NODE_MAP_VIEW, structural, "owner accepts the map", cx)
        });
        settle(
            cx,
            "waiver receipt",
            Box::new(move |s| receipts(s) > before),
        );
        let waived = Some(v1::DesignGateState::Waived as i32);
        settle(
            cx,
            "waived gate refresh",
            Box::new(move |s| {
                s.design_gate(NODE_MAP_VIEW)
                    .is_some_and(|g| g.state == waived)
            }),
        );
        let waiver_revision = session.read_with(cx, |s, _| {
            assert_eq!(s.last_error, None);
            let gate = s.design_gate(NODE_MAP_VIEW).expect("cached gate");
            assert!(
                s.design_artifacts_for_node(NODE_MAP_VIEW).is_empty(),
                "a sourceless waiver carrier is never cached as an artifact"
            );
            let target = build_design_artifact_target(
                &s.snapshot,
                ENV_LOCAL,
                "mission-fallback",
                NODE_MAP_VIEW,
            );
            assert_eq!(
                target.mission_id,
                gate.target.as_ref().and_then(|t| t.mission_id.clone())
            );
            assert_eq!(target.mission_id.as_deref(), Some(MISSION_LIVE));
            gate.artifact.as_ref().expect("waiver carrier").revision
        });

        let before = receipts(&store.snapshot());
        session.update(cx, |s, cx| {
            s.revoke_design_waiver(
                NODE_MAP_VIEW,
                structural,
                waiver_revision,
                "owner revokes the waiver",
                cx,
            )
        });
        settle(
            cx,
            "revocation receipt",
            Box::new(move |s| receipts(s) > before),
        );
        settle(
            cx,
            "revoked gate refresh",
            Box::new(move |s| {
                s.design_gate(NODE_MAP_VIEW)
                    .is_some_and(|g| g.state != waived)
            }),
        );
        session.read_with(cx, |s, _| assert_eq!(s.last_error, None));

        let before = receipts(&store.snapshot());
        session.update(cx, |s, cx| s.check_for_update(None, cx));
        settle(
            cx,
            "update check receipt",
            Box::new(move |s| receipts(s) > before),
        );
        session.read_with(cx, |s, _| {
            assert_eq!(s.last_error.as_deref(), Some("check for update: blocked"));
        });

        let before = receipts(&store.snapshot());
        session.update(cx, |s, cx| {
            s.adopt_agent("node-missing", AGENT_PR_WATCH, cx)
        });
        settle(cx, "adopt receipt", Box::new(move |s| receipts(s) > before));
        session.read_with(cx, |s, _| {
            assert_eq!(
                s.last_error.as_deref(),
                Some("adopt agent: target not found")
            );
            assert!(s.plan_adoption("node-missing").is_none());
        });

        store.close();
    }

    #[gpui::test]
    fn remediation_seam_hydrates_pr_details_and_markers_against_shadow(
        cx: &mut gpui::TestAppContext,
    ) {
        use akort_client::shadow::atlas::{ENV_LOCAL, THREAD_COORDINATOR};
        use akort_client::{BackendMode, DeviceScope, connect};

        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
        );
        let (store, shadow, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow)
                .await
                .expect("shadow backend connects");
            let store = AkortStore::new(
                connected.client,
                DeviceScope {
                    environment_id: ENV_LOCAL.to_owned(),
                    principal_id: "owner-test".to_owned(),
                    device_id: "desktop-local".to_owned(),
                },
            );
            let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
            (store, connected.shadow, mission_id)
        });
        let session = cx.new(|cx| {
            DesktopSession::new(
                rt.clone(),
                store.clone(),
                shadow,
                "Shadow",
                mission_id,
                false,
                cx,
            )
        });
        let settle =
            |cx: &mut gpui::TestAppContext,
             what: &str,
             cond: Box<dyn Fn(&StoreSnapshot) -> bool + Send + Sync>| {
                rt.block_on(async {
                    tokio::time::timeout(Duration::from_secs(5), store.wait_for(cond))
                        .await
                        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
                        .expect("store stream alive");
                });
                cx.run_until_parked();
            };
        let drain = |cx: &mut gpui::TestAppContext| {
            rt.block_on(async {
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
            });
            cx.run_until_parked();
        };

        session.read_with(cx, |s, _| {
            assert!(s.pr_checks(PR_248).is_empty());
            assert!(s.pr_threads(PR_248).is_empty());
            assert!(s.pr_changes(PR_248).is_empty());
            assert!(s.pr_hunks("change-248-map").is_empty());
            assert!(s.thread_markers(THREAD_COORDINATOR).is_empty());
        });

        session.update(cx, |s, cx| {
            s.refresh_pr_checks(PR_248, cx);
            s.refresh_pr_threads(PR_248, cx);
            s.refresh_pr_changes(PR_248, cx);
            s.refresh_pr_hunks("change-248-map", cx);
            s.refresh_markers(THREAD_COORDINATOR, cx);
        });
        settle(
            cx,
            "PR details and markers hydration",
            Box::new(|s| {
                !s.pr_checks(PR_248).is_empty()
                    && !s.pr_threads(PR_248).is_empty()
                    && !s.pr_changes(PR_248).is_empty()
                    && !s.pr_hunks("change-248-map").is_empty()
                    && !s.thread_markers(THREAD_COORDINATOR).is_empty()
            }),
        );
        session.read_with(cx, |s, _| {
            assert_eq!(s.last_error, None);
            assert!(!s.pr_checks(PR_248).is_empty());
            assert!(!s.pr_threads(PR_248).is_empty());
            assert!(!s.pr_changes(PR_248).is_empty());
            assert!(!s.pr_hunks("change-248-map").is_empty());
            assert!(!s.thread_markers(THREAD_COORDINATOR).is_empty());
        });

        session.update(cx, |s, cx| {
            s.refresh_pr_checks_from(PR_248, "", cx);
            s.refresh_pr_threads_from(PR_248, "", cx);
            s.refresh_pr_changes_from(PR_248, "", cx);
            s.refresh_pr_hunks_from("change-248-map", "", cx);
            s.refresh_markers_from(THREAD_COORDINATOR, "", cx);
        });
        drain(cx);
        session.read_with(cx, |s, _| {
            assert_eq!(s.last_error, None);
            assert!(!s.pr_checks(PR_248).is_empty());
            assert!(!s.pr_threads(PR_248).is_empty());
            assert!(!s.pr_changes(PR_248).is_empty());
            assert!(!s.pr_hunks("change-248-map").is_empty());
            assert!(!s.thread_markers(THREAD_COORDINATOR).is_empty());
        });

        session.update(cx, |s, cx| s.refresh_pr_checks("", cx));
        drain(cx);
        session.read_with(cx, |s, _| {
            assert!(
                s.last_error
                    .as_deref()
                    .is_some_and(|e| e.starts_with("refresh PR checks:")),
                "unexpected error: {:?}",
                s.last_error
            );
        });

        store.close();
    }

    #[gpui::test]
    fn remediation_seam_routes_docs_upload_bridge_and_login_accessors(
        cx: &mut gpui::TestAppContext,
    ) {
        use akort_client::shadow::atlas::{ENV_LOCAL, THREAD_COORDINATOR};
        use akort_client::{BackendMode, ClientError, DeviceScope, connect};

        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
        );
        let (store, shadow, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow)
                .await
                .expect("shadow backend connects");
            let store = AkortStore::new(
                connected.client,
                DeviceScope {
                    environment_id: ENV_LOCAL.to_owned(),
                    principal_id: "owner-test".to_owned(),
                    device_id: "desktop-local".to_owned(),
                },
            );
            let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
            (store, connected.shadow, mission_id)
        });
        let session = cx.new(|cx| {
            DesktopSession::new(
                rt.clone(),
                store.clone(),
                shadow,
                "Shadow",
                mission_id.clone(),
                false,
                cx,
            )
        });
        let drain = |cx: &mut gpui::TestAppContext| {
            rt.block_on(async {
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
            });
            cx.run_until_parked();
        };

        // Direct Rpc<T> accessors validate client-side and route valid calls to the backend.
        let (
            bad_files,
            bad_search,
            bad_read,
            bad_upload,
            bad_mint,
            ok_index,
            ok_files,
            ok_search,
            ok_read,
            ok_stale,
            ok_upload,
            ok_mint,
        ) = session.read_with(cx, |s, _| {
            (
                s.docs_for_files("proj-1", vec![" ".into()]),
                s.docs_search("proj-1", " ", None, v1::PageRequest::default()),
                s.docs_read("proj-1", "", false, None),
                s.upload_artifact("invalid", "shot.png", vec![1], None, None),
                s.mint_bridge_token("bad:profile", Some(60)),
                s.docs_index("proj-1", None, v1::PageRequest::default()),
                s.docs_for_files("proj-1", vec!["src/lib.rs".into()]),
                s.docs_search(
                    "proj-1",
                    "atlas",
                    Some(v1::DocKind::Domain),
                    v1::PageRequest::default(),
                ),
                s.docs_read("proj-1", "doc-1", true, None),
                s.docs_list_stale("proj-1", v1::PageRequest::default()),
                s.upload_artifact(
                    "image/png",
                    "shot.png",
                    vec![1, 2, 3],
                    Some(THREAD_COORDINATOR.to_owned()),
                    Some(mission_id.clone()),
                ),
                s.mint_bridge_token("profile-1", Some(60)),
            )
        });
        rt.block_on(async {
            assert!(matches!(
                bad_files.await,
                Err(ClientError::InvalidArgument(_))
            ));
            assert!(matches!(
                bad_search.await,
                Err(ClientError::InvalidArgument(_))
            ));
            assert!(matches!(
                bad_read.await,
                Err(ClientError::InvalidArgument(_))
            ));
            assert!(matches!(
                bad_upload.await,
                Err(ClientError::InvalidArgument(_))
            ));
            assert!(matches!(
                bad_mint.await,
                Err(ClientError::InvalidArgument(_))
            ));

            assert!(!matches!(
                ok_index.await,
                Err(ClientError::InvalidArgument(_))
            ));
            assert!(!matches!(
                ok_files.await,
                Err(ClientError::InvalidArgument(_))
            ));
            assert!(!matches!(
                ok_search.await,
                Err(ClientError::InvalidArgument(_))
            ));
            assert!(!matches!(
                ok_read.await,
                Err(ClientError::InvalidArgument(_))
            ));
            assert!(!matches!(
                ok_stale.await,
                Err(ClientError::InvalidArgument(_))
            ));
            assert!(!matches!(
                ok_upload.await,
                Err(ClientError::InvalidArgument(_))
            ));
            assert!(!matches!(
                ok_mint.await,
                Err(ClientError::InvalidArgument(_))
            ));
        });

        // Receipt-dispatched mutations route errors cleanly and preserve drafts on failure.
        session.update(cx, |s, cx| {
            s.docs_upsert("proj-1", "../bad.md", b"hi".to_vec(), 0, cx)
        });
        drain(cx);
        session.read_with(cx, |s, _| {
            assert!(
                s.last_error
                    .as_deref()
                    .is_some_and(|e| e.starts_with("upsert doc:")),
                "unexpected error: {:?}",
                s.last_error
            );
        });

        session.update(cx, |s, cx| {
            s.docs_mark_verified("proj-1", "doc-1", "abc", cx)
        });
        drain(cx);
        session.read_with(cx, |s, _| {
            assert!(
                s.last_error
                    .as_deref()
                    .is_some_and(|e| e.starts_with("verify doc:")),
                "unexpected error: {:?}",
                s.last_error
            );
        });

        session.update(cx, |s, cx| s.docs_rebuild_index("proj-1", cx));
        drain(cx);

        session.update(cx, |s, cx| s.set_project_repo("proj-1", "", cx));
        drain(cx);
        session.read_with(cx, |s, _| {
            assert!(
                s.last_error
                    .as_deref()
                    .is_some_and(|e| e.starts_with("set project repo:")),
                "unexpected error: {:?}",
                s.last_error
            );
        });

        session.update(cx, |s, cx| {
            s.send_with_attachments("", v1::Ref::default(), vec![], cx)
        });
        drain(cx);
        session.read_with(cx, |s, _| {
            assert!(
                s.last_error
                    .as_deref()
                    .is_some_and(|e| e.starts_with("send with attachments:")),
                "unexpected error: {:?}",
                s.last_error
            );
        });

        let invalid_attachment = v1::Ref {
            kind: "imports".to_owned(),
            id: "imp-1".to_owned(),
            ..Default::default()
        };
        session.update(cx, |s, cx| {
            s.set_thread_draft(THREAD_COORDINATOR, "keep draft".to_owned(), cx);
            s.send_message_with_attachments(
                THREAD_COORDINATOR,
                "keep draft",
                vec![invalid_attachment],
                cx,
            );
        });
        drain(cx);
        session.read_with(cx, |s, _| {
            assert!(
                s.last_error
                    .as_deref()
                    .is_some_and(|e| e.starts_with("send with attachments:")),
                "unexpected error: {:?}",
                s.last_error
            );
            assert_eq!(s.thread_draft(THREAD_COORDINATOR), "keep draft");
        });

        session.update(cx, |s, cx| {
            s.launch_local_account_login("", "", None, None, cx)
        });
        drain(cx);
        session.read_with(cx, |s, _| {
            assert!(
                s.last_error
                    .as_deref()
                    .is_some_and(|e| e.starts_with("launch local account login:")),
                "unexpected error: {:?}",
                s.last_error
            );
        });

        store.close();
    }
}
