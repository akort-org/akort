//! `DesktopSession`: the one shared entity every window observes. It bridges store revisions into GPUI and owns device-local view state.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use akort_client::{AkortStore, ShadowControls, StoreSnapshot};
use gpui::{Context, Task};

mod account_keys;
mod accounts;
mod action_prompt;
mod agent;
mod agent_actions;
mod app_version;
mod background;
mod capture_design;
mod capture_models;
mod capture_onboarding;
mod capture_settings;
mod chat_navigation;
mod chat_ux;
mod command_center;
mod design;
mod doc_library;
mod docs;
mod draft_book;
mod drafts;
mod events;
mod exposure;
mod failures;
mod grants;
mod history_import;
mod history_reconcile;
mod home;
mod import_ops;
mod import_plan;
#[cfg(test)]
mod import_settle_tests;
mod imports;
mod initial_view;
mod interests;
mod layers;
mod lifecycle;
mod named_sign_in;
mod navigation;
mod notice_log;
#[doc(hidden)]
pub mod older_pages;
mod palette;
mod popouts;
mod popovers;
mod pr_guides;
mod project_list;
mod projects;
mod prs;
mod receipts;
mod reply_notice;
mod request_answers;
mod resource_usage;
mod route_handoffs;
mod schedules;
mod send;
mod settings_nav;
mod stop;
mod targets;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
#[cfg(test)]
mod tests;
mod thread_actions;
mod thread_launch;
mod threads;
mod toasts;
mod types;
mod updates;
mod window_keys;
mod worker_containment;
mod workflow;

pub use account_keys::AccountKey;
pub use action_prompt::{ActionPromptRouteTarget, parse_action_prompt_route};
pub use agent::{
    AgentAction, AgentPresentation, AgentRouteView, AgentTarget, GRID_PIN_LIMIT_ERROR,
    HandoffContextMode, HandoffTiming, MAX_GRID_PINS, MenuAnchor, OperationalStopKind,
    PinGridOutcome, ReceiptOutcome, StagedHandoff, build_design_artifact_target, classify_receipt,
    close_inline_interest_pair, close_thread_interest_pair, default_context_mode,
    design_node_mission_id, format_receipt_issue, is_watcher_paused, open_inline_interest_pair,
    open_thread_interest_pair, operational_stop_kind, pin_or_toggle_grid_agent,
    resolve_agent_route_view, sorted_account_sources, sorted_import_manifests,
    sorted_model_approval_policies, sorted_thread_read_grants, thread_interests_live,
    to_proto_apply_timing, to_proto_context_policy, transcript_attachments_for_thread,
};
pub use background::{BackgroundHost, BackgroundMode, TrayIcon};
#[doc(hidden)]
pub use capture_onboarding::{CAPTURED_NAME, OnboardingCapture, found_row_id};
#[doc(hidden)]
pub use capture_settings::CaptureSettings;
pub(crate) use chat_ux::ComposerSubmission;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use chat_ux::turns::TURN_ITEMS_READ;
#[doc(hidden)]
pub use chat_ux::{Followed, QueueItemBase, Retry, SubmissionStatus};
pub use chat_ux::{OutgoingMessage, OutgoingPhase};
pub use command_center::{
    ActivityMarks, CommandCenter, CommandCenterView, DeviceLogEntry, ExposedRows,
};
pub(crate) use draft_book::{DraftFile, FileUpload};
use drafts::coordinator_thread_id_in_snapshot;
pub use events::SessionEvent;
pub use exposure::{
    ExposureState, RecentOnScreen, RecentSurface, UnseenFailures, is_row_on_screen,
};
pub use failures::{ErrorOwner, Failure, FailureToast, LastError};
pub use history_import::{
    HistoryImportPhase, HistoryImportSource, HistoryImportState, HistoryImportSummary,
    WorkspaceImportPlan,
};
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use home::OWNER_REQUEST_READS;
use import_ops::execute_workspace_import_op;
pub use imports::PreviewEnd;
use interests::{
    COORDINATOR_TRANSCRIPT, close_coordinator_thread_interests, interest_live_at_least,
    open_coordinator_thread_interests, open_mission_tree_interest,
};
pub use interests::{bootstrap_store, settled, sync_mission_interests};
pub use named_sign_in::{NamedSignIn, NamedSignInPhase, RefusedAt, turned_off};
pub use pr_guides::GuideLoad;
#[doc(hidden)]
pub use request_answers::AnswerNotice;
pub use resource_usage::{RESOURCE_USAGE_POLL_INTERVAL, ResourceUsageView};
pub use schedules::SchedulesUi;
pub use settings_nav::{SettingsAnchor, SettingsPage};
pub use stop::{STOP_WAITS, StopRefused, StopTarget};
pub use thread_launch::ThreadLaunch;
pub use toasts::Toasts;
pub use types::{
    AccountCopy, AccountCopyFailure, AccountCopyRequest, AccountCopyState, AccountsBatch,
    ContextMenuState, DetailsSubView, ManagementView, OnboardingBatchPhase, OnboardingBatchState,
    OnboardingStep, PanelTab, PlanSubView, PrSubTab, SCHEDULE_CREATE_BUSY_KEY, ToastItem,
    ToastKind, ToastUndoAction, WorkspaceImportOp,
};
pub use window_keys::{PopoutSurface, VIEW_STEMS, WindowKey, WindowSlot};
pub use worker_containment::WorkerContainment;
pub use workflow::{
    DIRECT_LABEL, WORKFLOW_FIRST_LABEL, WORKFLOW_STAGES, WorkflowStage, default_workflow_stages,
};

use crate::v1;

pub struct DesktopSession {
    /// Its own entity, for view state kept per session outside it.
    #[doc(hidden)]
    pub entity_id: gpui::EntityId,
    pub rt: Arc<tokio::runtime::Runtime>,
    pub store: AkortStore,
    pub shadow: Option<ShadowControls>,
    pub snapshot: Arc<StoreSnapshot>,
    pub backend_label: String,

    pub dev_mode: bool,
    /// `None` without a local akortd to keep running: remote, Shadow and captures.
    pub background: Option<BackgroundMode>,
    /// `None` where agents have a sandbox or no local host is attached.
    pub worker_containment: Option<WorkerContainment>,
    worker_choice_problem: Option<gpui::SharedString>,
    /// `None` without a local host whose version could differ.
    app_version: Option<app_version::AppVersion>,
    pub sidebar_collapsed: bool,
    pub panel_collapsed: bool,
    threadless_tab_open: bool,
    pub active_mission_id: String,
    pub active_tab: PanelTab,
    pub previous_tab: PanelTab,
    pub active_details: DetailsSubView,
    pub active_management: Option<ManagementView>,
    pub onboarding_accounts_batch: AccountsBatch,
    onboarding_capture: Option<OnboardingCapture>,
    /// Opening the workspaces picked in setup.
    pub onboarding_workspaces_batch: OnboardingBatchState,
    /// Their history, imported in the background; it outlives setup.
    pub history_import: HistoryImportState,
    history_runner: history_import::HistoryRunner,
    /// The journal last searched for commits; holding it keeps its address from being reused.
    followed_journal: Option<Arc<akort_client::ActivityFeed>>,
    /// Previews sent and not answered yet, by request id.
    open_previews: HashMap<String, v1::Ref>,
    onboarding_accounts_batch_seq: u64,
    named_sign_ins: Vec<NamedSignIn>,
    /// New sign-ins to accounts that are there already.
    renewals: Vec<NamedSignIn>,
    named_sign_in_seq: u64,
    onboarding_workspaces_batch_seq: u64,
    pub default_interaction_mode: v1::InteractionMode,
    /// The mode picked on setup's Start step; every new visit to setup starts from the default.
    pub onboarding_start_mode: v1::InteractionMode,
    pub default_workflow_stages: Vec<String>,
    pub selected_schedule_id: Option<String>,
    pub schedule_form_open: bool,
    pub schedule_form_draft: crate::schedule_form::ScheduleFormDraft,
    pub schedule_form_draft_gen: u64,
    pub schedule_form_error: Option<String>,
    pub schedule_busy_ids: HashSet<String>,
    pub schedules_ui: SchedulesUi,
    pr_guide_fetches: pr_guides::GuideFetches,
    pub selected_agent_id: Option<String>,
    pub inline_agent: Option<AgentTarget>,
    /// The agent chats the main window showed before.
    chat_back: crate::chat_back::BackList,
    popout_targets: crate::popout_targets::PopoutTargets,
    pub inline_transcript_interest: Option<String>,
    pub inline_queue_interest: Option<String>,
    inline_interest_gen: u64,
    pub portrait_fraction: f32,
    pub drawer_open: bool,
    pub settings_open: bool,
    pub settings_page: SettingsPage,
    pub settings_anchor: Option<SettingsAnchor>,
    /// Non-empty: search results replace the page body.
    pub settings_query: String,
    /// The open menu of a Settings page, by its control's id.
    pub settings_menu: Option<gpui::SharedString>,
    /// The full page Settings was opened from; `None` returns to the thread, or Home without one.
    settings_return: Option<ManagementView>,
    settings_visit_seq: u64,
    pub new_thread_popover_open: bool,
    pub new_thread_initial_project_id: Option<String>,
    pub new_thread_submitting: bool,
    pub new_thread_submit_seq: u64,
    new_thread_open_seq: u64,
    /// The mode the New Thread popover opened with.
    pub new_thread_open_mode: v1::InteractionMode,
    pub account_popover_open: bool,
    pub route_picker_target_agent: Option<String>,
    pub staged_handoffs: HashMap<String, StagedHandoff>,
    backend_queued_handoffs: HashMap<String, String>,
    turns: chat_ux::turns::ThreadTurns,
    grid_turns: chat_ux::grid_turns::GridTurns,
    outgoing: chat_ux::outgoing::OutgoingMessages,
    older: older_pages::OlderPages,
    pub tree_expanded_decks: HashSet<String>,
    pub pending_reveal_agent: Option<String>,
    pub recovery_drawer_open: bool,
    pub queue_editor_open: bool,
    pub toasts: Toasts,
    next_toast_id: u64,
    toast_timers: toasts::ToastTimers,
    pub capture_hover_agent: Option<String>,
    pub capture_menu_agent: Option<String>,
    #[doc(hidden)]
    pub capture_settings_state: Option<CaptureSettings>,
    pub capture_home_zero: bool,
    pub capture_design_inspector: bool,
    pub pinned_grid_ids: Vec<String>,
    pub selected_pr_id: String,
    pub pr_diff_open: bool,
    pub pr_sub_tab: PrSubTab,
    pub plan_sub_view: PlanSubView,
    pub composer_draft: String,
    draft_book: draft_book::DraftBook,
    /// Follows what is typed into the comments of quotes.
    comment_inputs: HashMap<gpui::EntityId, gpui::Subscription>,
    /// Why the device refuses to save drafts, once that has lasted.
    drafts_not_saved: Option<Arc<str>>,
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
    pub projects_loaded: bool,
    projects_fetch_in_flight: bool,
    unknown_projects: project_list::UnknownProjects,
    /// Why no project list has arrived yet; cleared while a new read runs.
    pub projects_error: Option<String>,
    pub fresh_onboarding_dismissed: bool,
    pub import_modal_open: bool,
    pub route_picker_open: bool,
    pub context_menu: Option<ContextMenuState>,
    pub center: CommandCenter,
    resource_usage: resource_usage::ResourceUsageState,
    pub tree_zoom: f32,
    pub tree_pan: (f32, f32),
    pub tree_camera_custom: bool,
    pub tree_outline_mode: bool,
    pub tree_focused_subtree: Option<String>,
    pub window_registry: HashMap<WindowKey, WindowSlot>,
    popout_opener: Option<popouts::OpenPopout>,
    pub main_window_id: Option<gpui::WindowId>,
    pub watcher_enabled_overrides: HashMap<String, bool>,
    /// Bumped on every mission switch; views reset what they keep per mission when it changes.
    pub mission_switch_seq: u64,
    unfinished_switch: Option<navigation::UnfinishedSwitch>,
    /// Bumped whenever the main window moves to another page, tab, thread or inline chat.
    navigation_gen: u64,
    request_answers: request_answers::Counted<request_answers::RequestAnswers>,
    /// Requests whose banner or modal was closed here; they stay open in Needs you.
    dismissed_action_prompt_overlays: HashSet<String>,
    /// Last failed mutation or window open, shown until the next success.
    pub last_error: LastError,
    pub status_notice: Option<String>,

    _store_listener: Task<()>,
    _window_closed: gpui::Subscription,
    _draft_listener: Task<()>,
    _app_quit: gpui::Subscription,
}

impl DesktopSession {
    /// Must stay unreachable from the UI until the daemon has a production `confirm_transfer` caller.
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
}
