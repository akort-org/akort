//! Building the session from a bootstrapped store and folding each store revision into it.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use akort_client::shadow::atlas::{
    AGENT_CLIENT, AGENT_EVENTS, AGENT_LOCATION_STREAM, AGENT_MAP_VIEW, PR_248,
};
use akort_client::{AkortStore, ShadowControls, StoreSnapshot};
use gpui::{App, Context};

use super::{
    AccountsBatch, COORDINATOR_TRANSCRIPT, CommandCenter, DesktopSession, DetailsSubView,
    HistoryImportState, LastError, OnboardingBatchState, PanelTab, PlanSubView, PrSubTab,
    SchedulesUi, SessionEvent, SettingsPage, Toasts, WindowSlot, chat_ux, default_workflow_stages,
    history_import::HistoryRunner, interests::COORDINATOR_QUEUE, pr_guides, resource_usage,
};
use crate::composer::attachments::ComposerAttachmentsState;
use crate::composer::citations::ComposerCitationsState;
use crate::composer::inputs;
use crate::v1;

impl DesktopSession {
    /// Builds the session from a bootstrapped store and folds in every revision `store.changes()` announces.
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
                    session.receive_store_snapshot(next, cx);
                });
                if alive.is_err() {
                    break;
                }
            }
        });
        let mut not_saved = store.drafts_not_saved();
        let draft_listener = cx.spawn(async move |this, cx| {
            while not_saved.changed().await.is_ok() {
                let reason = not_saved.borrow_and_update().clone();
                let alive = this.update(cx, |session, cx| {
                    session.drafts_not_saved = reason;
                    cx.notify();
                });
                if alive.is_err() {
                    break;
                }
            }
        });
        let app_quit = cx.on_app_quit(|session, _| {
            let flushed = session.store.flush_drafts();
            async move {
                if let Err(error) = flushed.await {
                    tracing::warn!(code = "drafts_not_saved", %error, "the last changes of drafts are lost");
                }
            }
        });
        let window_closed = cx.on_window_closed({
            let this = cx.weak_entity();
            move |cx: &mut App, window_id| {
                inputs::forget_window(window_id, cx);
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
        let mut session = Self {
            entity_id: cx.entity_id(),
            rt,
            store,
            shadow,
            snapshot,
            backend_label: backend_label.into(),
            dev_mode,
            background: None,
            worker_containment: None,
            worker_choice_problem: None,
            app_version: None,
            sidebar_collapsed: false,
            panel_collapsed: false,
            threadless_tab_open: false,
            active_mission_id,
            active_tab: PanelTab::Tree,
            previous_tab: PanelTab::Tree,
            active_details: DetailsSubView::Resources,
            active_management: None,
            onboarding_accounts_batch: AccountsBatch::default(),
            onboarding_capture: None,
            onboarding_workspaces_batch: OnboardingBatchState::default(),
            history_import: HistoryImportState::default(),
            history_runner: HistoryRunner::default(),
            followed_journal: None,
            open_previews: HashMap::new(),
            onboarding_accounts_batch_seq: 0,
            named_sign_ins: Vec::new(),
            renewals: Vec::new(),
            named_sign_in_seq: 0,
            onboarding_workspaces_batch_seq: 0,
            default_interaction_mode: v1::InteractionMode::Plan,
            onboarding_start_mode: v1::InteractionMode::Plan,
            default_workflow_stages: default_workflow_stages(),
            selected_schedule_id: None,
            schedule_form_open: false,
            schedule_form_draft: crate::schedule_form::ScheduleFormDraft::default(),
            schedule_form_draft_gen: 0,
            schedule_form_error: None,
            schedule_busy_ids: HashSet::new(),
            schedules_ui: SchedulesUi::default(),
            pr_guide_fetches: pr_guides::GuideFetches::default(),
            selected_agent_id: None,
            inline_agent: None,
            chat_back: Default::default(),
            popout_targets: Default::default(),
            inline_transcript_interest: None,
            inline_queue_interest: None,
            inline_interest_gen: 0,
            portrait_fraction: akort_ui_kit::layout::PORTRAIT_TOP_FRACTION,
            drawer_open: false,
            settings_open: false,
            settings_page: SettingsPage::default(),
            settings_anchor: None,
            settings_query: String::new(),
            settings_menu: None,
            settings_return: None,
            settings_visit_seq: 0,
            new_thread_popover_open: false,
            new_thread_initial_project_id: None,
            new_thread_submitting: false,
            new_thread_submit_seq: 0,
            new_thread_open_seq: 0,
            new_thread_open_mode: v1::InteractionMode::Plan,
            account_popover_open: false,
            route_picker_target_agent: None,
            staged_handoffs: HashMap::new(),
            backend_queued_handoffs: HashMap::new(),
            turns: chat_ux::turns::ThreadTurns::default(),
            grid_turns: chat_ux::grid_turns::GridTurns::default(),
            outgoing: chat_ux::outgoing::OutgoingMessages::default(),
            older: super::older_pages::OlderPages::default(),
            tree_expanded_decks: HashSet::new(),
            pending_reveal_agent: None,
            recovery_drawer_open: false,
            queue_editor_open: false,
            toasts: Toasts::new(),
            next_toast_id: 0,
            toast_timers: Default::default(),
            capture_hover_agent: None,
            capture_menu_agent: None,
            capture_settings_state: None,
            capture_home_zero: false,
            capture_design_inspector: false,
            pinned_grid_ids,
            selected_pr_id,
            pr_diff_open: false,
            pr_sub_tab: PrSubTab::Overview,
            plan_sub_view: PlanSubView::Canvas,
            composer_draft: String::new(),
            draft_book: Default::default(),
            comment_inputs: HashMap::new(),
            drafts_not_saved: None,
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
            projects_loaded: false,
            projects_fetch_in_flight: false,
            unknown_projects: Default::default(),
            projects_error: None,
            fresh_onboarding_dismissed: false,
            import_modal_open: false,
            route_picker_open: false,
            context_menu: None,
            center: CommandCenter::default(),
            resource_usage: resource_usage::ResourceUsageState::default(),
            tree_zoom: 1.0,
            tree_pan: (0.0, 0.0),
            tree_camera_custom: false,
            tree_outline_mode: false,
            tree_focused_subtree: None,
            window_registry: HashMap::new(),
            popout_opener: None,
            main_window_id: None,
            watcher_enabled_overrides: HashMap::new(),
            mission_switch_seq: 0,
            unfinished_switch: None,
            navigation_gen: 0,
            request_answers: Default::default(),
            dismissed_action_prompt_overlays: HashSet::new(),
            last_error: LastError::none(),
            status_notice: None,
            _store_listener: store_listener,
            _window_closed: window_closed,
            _draft_listener: draft_listener,
            _app_quit: app_quit,
        };
        if let Some(thread) = session.coordinator_thread_id() {
            session.turns.cover_chat(
                &session.store,
                COORDINATOR_TRANSCRIPT,
                COORDINATOR_QUEUE,
                &thread,
            );
        }
        session.composer_draft = session
            .coordinator_thread_id()
            .and_then(|thread| session.store.snapshot().drafts.get(&thread).cloned())
            .unwrap_or_default();
        session.restore_drafts(cx);
        cx.observe_global::<ComposerCitationsState>(Self::note_extras)
            .detach();
        cx.observe_global::<ComposerAttachmentsState>(Self::note_extras)
            .detach();
        session.load_setup_choice(cx);
        session.take_restored_marks(cx);
        cx.observe_self(|session, cx| {
            session.drop_left_reveal();
            session.sync_resource_usage_visibility(cx);
        })
        .detach();
        session
    }

    pub fn set_dev_mode(&mut self, dev: bool, cx: &mut Context<Self>) {
        if self.dev_mode != dev {
            self.dev_mode = dev;
            cx.notify();
        }
    }

    /// Folds a published store revision in and emits `StoreChanged`, unless it changes nothing.
    pub(crate) fn receive_store_snapshot(
        &mut self,
        next: Arc<StoreSnapshot>,
        cx: &mut Context<Self>,
    ) {
        if self.apply_store_snapshot(next, cx) {
            cx.emit(SessionEvent::StoreChanged);
        }
    }

    /// Stops following the store, so a test's snapshots are not replaced by the store's own.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn detach_store_feed(&mut self) {
        self._store_listener = gpui::Task::ready(());
    }

    /// Notifies by itself only for state outside the snapshot, which `StoreChanged` does not cover.
    pub(super) fn apply_store_snapshot(
        &mut self,
        next: Arc<StoreSnapshot>,
        cx: &mut Context<Self>,
    ) -> bool {
        if next.revision == self.snapshot.revision {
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
        if !advanced_local.is_empty() {
            cx.notify();
        }
        for agent_id in advanced_local {
            self.staged_handoffs.remove(&agent_id);
        }
        let seen_connections = self.snapshot.live_connections;
        let previous = std::mem::replace(&mut self.snapshot, next);
        self.drop_gone_drafts(&previous, cx);
        self.center
            .seen_recoveries
            .retain(|id| self.snapshot.recovery_batches.contains_key(id));
        if self.advance_mission_switch(cx) {
            cx.notify();
        }
        self.reconcile_delivery_selections(cx);
        self.settle_resolved_answers(cx);
        self.reconcile_backend_queued_handoffs(cx);
        self.sync_update_status_on_snapshot(seen_connections, cx);
        self.sync_resource_usage_on_snapshot(seen_connections, cx);
        self.follow_activity(cx);
        self.follow_import_journal(cx);
        self.sync_unknown_mission_projects(cx);
        self.restore_arrived_targets();
        self.settle_pending_agent_jump(cx);
        self.drop_left_reveal();
        true
    }
}
