//! Moving the main window: tabs, sidebar, drawer, settings, management pages, inline agents and mission switches.

use gpui::{AppContext as _, Context};

use super::{
    AgentTarget, COORDINATOR_TRANSCRIPT, DesktopSession, ManagementView, OnboardingStep, PanelTab,
    close_coordinator_thread_interests, close_inline_interest_pair, drafts::join_drafts,
    failures::Failure, interests::COORDINATOR_QUEUE, open_coordinator_thread_interests,
    open_inline_interest_pair, open_mission_tree_interest,
};

/// What a mission switch still waits for a snapshot to name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum UnfinishedSwitch {
    Mission,
    Coordinator,
}

impl DesktopSession {
    // ---- local view state -------------------------------------------------

    pub(super) fn release_inline_agent(&mut self) {
        self.inline_agent = None;
        if let Some(id) = &self.inline_transcript_interest {
            self.turns.uncover(id);
        }
        close_inline_interest_pair(
            &self.store,
            &mut self.inline_transcript_interest,
            &mut self.inline_queue_interest,
        );
    }

    pub(super) fn open_agent_inline_headless(&mut self, target: AgentTarget) {
        self.note_navigation();
        if self.active_tab != PanelTab::Tree {
            self.previous_tab = self.active_tab;
            self.active_tab = PanelTab::Tree;
        }
        self.active_management = None;
        self.leave_settings();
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
        let same_target = self.inline_agent.as_ref() == Some(&target)
            && self.inline_transcript_interest.is_some()
            && self.inline_queue_interest.is_some();
        if !same_target {
            let left = self.inline_transcript_interest.clone();
            let (transcript_id, queue_id) = open_inline_interest_pair(
                &self.store,
                &mut self.inline_interest_gen,
                &mut self.inline_transcript_interest,
                &mut self.inline_queue_interest,
                &target.mission_id,
                &target.thread_id,
            );
            self.turns
                .cover_chat(&self.store, &transcript_id, &queue_id, &target.thread_id);
            if let Some(left) = left {
                self.turns.uncover(&left);
            }
            self.chat_back.remember(self.inline_agent.as_ref());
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
        self.note_navigation();
        self.chat_back.remember(self.inline_agent.as_ref());
        self.release_inline_agent();
        self.active_tab = PanelTab::Tree;
        self.threadless_tab_open = false;
        self.active_management = None;
        self.leave_settings();
        self.clear_main_window_context_menu();
        cx.notify();
    }

    pub fn set_portrait_fraction(&mut self, fraction: f32, cx: &mut Context<Self>) {
        let clamped = akort_ui_kit::layout::clamp_portrait_fraction(fraction);
        if (self.portrait_fraction - clamped).abs() > f32::EPSILON {
            self.portrait_fraction = clamped;
            cx.notify();
        }
    }

    pub fn set_drawer_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.drawer_open != open {
            self.drawer_open = open;
            if open {
                self.note_navigation();
                self.clear_main_window_context_menu();
            }
            cx.notify();
        }
    }

    pub fn toggle_drawer(&mut self, cx: &mut Context<Self>) {
        self.set_drawer_open(!self.drawer_open, cx);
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

    pub fn clear_status_notice(&mut self, cx: &mut Context<Self>) {
        if self.status_notice.take().is_some() {
            cx.notify();
        }
    }

    pub fn set_tab(&mut self, tab: PanelTab, cx: &mut Context<Self>) {
        self.note_navigation();
        self.chat_back.remember(self.inline_agent.as_ref());
        self.release_inline_agent();
        if self.active_tab != tab {
            self.previous_tab = self.active_tab;
            self.active_tab = tab;
        }
        self.threadless_tab_open = tab != PanelTab::Tree && self.active_mission().is_none();
        self.panel_collapsed = false;
        self.active_management = None;
        self.leave_settings();
        self.drawer_open = false;
        cx.notify();
    }

    pub fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.sidebar_collapsed = !self.sidebar_collapsed;
        cx.notify();
    }

    /// Switches active mission and opens fresh tree, queue and transcript interests on the store.
    pub fn select_mission(&mut self, mission_id: String, cx: &mut Context<Self>) {
        self.note_navigation();
        self.mission_switch_seq += 1;
        self.release_inline_agent();
        self.chat_back.clear();
        let is_reselected =
            self.unfinished_switch.is_some() && self.active_mission_id == mission_id;
        self.active_mission_id = mission_id;
        self.threadless_tab_open = false;
        self.active_management = None;
        self.leave_settings();
        self.drawer_open = false;
        self.set_new_thread_popover_open(false);
        self.new_thread_initial_project_id = None;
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

        // Text written while this mission still loads has no thread to be saved under yet.
        if !is_reselected {
            self.composer_draft.clear();
        }
        self.unfinished_switch = Some(UnfinishedSwitch::Mission);
        self.advance_mission_switch(cx);
        if self.unfinished_switch.is_some() {
            self.leave_coordinator_thread();
        }
        cx.notify();
    }

    /// Opens what the snapshot names of the mission switched to; returns whether its thread was opened now.
    pub(super) fn advance_mission_switch(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(step) = self.unfinished_switch else {
            return false;
        };
        let Some(root_id) = self.coordinator_agent_id() else {
            return false;
        };
        if step == UnfinishedSwitch::Mission {
            open_mission_tree_interest(&self.store, &self.active_mission_id, &root_id);
            self.unfinished_switch = Some(UnfinishedSwitch::Coordinator);
        }
        let Some(thread_id) = self.coordinator_thread_id() else {
            return false;
        };
        self.unfinished_switch = None;
        open_coordinator_thread_interests(&self.store, &thread_id);
        self.turns.cover_chat(
            &self.store,
            COORDINATOR_TRANSCRIPT,
            COORDINATOR_QUEUE,
            &thread_id,
        );
        let latest = self.store.snapshot();
        let saved = latest.drafts.get(&thread_id).cloned().unwrap_or_default();
        let typed = std::mem::take(&mut self.composer_draft);
        let has_typed = !typed.is_empty();
        self.composer_draft = join_drafts(saved, typed);
        if has_typed {
            self.store.set_draft(&thread_id, &self.composer_draft);
            self.note_draft(&thread_id, cx);
        }
        true
    }

    fn leave_coordinator_thread(&self) {
        self.turns.uncover(COORDINATOR_TRANSCRIPT);
        close_coordinator_thread_interests(&self.store);
    }

    pub fn open_management(&mut self, view: Option<ManagementView>, cx: &mut Context<Self>) {
        self.note_navigation();
        if view.is_none() && matches!(self.active_management, Some(ManagementView::Onboarding(_))) {
            self.fresh_onboarding_dismissed = true;
        }
        let in_setup = |view| matches!(view, Some(ManagementView::Onboarding(_)));
        if in_setup(view) && !in_setup(self.active_management) {
            self.onboarding_start_mode = self.default_interaction_mode;
        }
        self.active_management = view;
        self.settings_menu = None;
        self.threadless_tab_open = false;
        if view.is_some() {
            self.leave_settings();
            self.drawer_open = false;
        }
        cx.notify();
    }

    pub fn open_create_project_flow(&mut self, cx: &mut Context<Self>) {
        self.open_management(
            Some(ManagementView::Onboarding(OnboardingStep::Project)),
            cx,
        );
    }

    /// Leaves setup for good: it no longer opens by itself on this device.
    pub fn skip_setup(&mut self, cx: &mut Context<Self>) {
        self.save_setup_skipped(true, cx);
        self.open_management(None, cx);
    }

    /// Opens Step 01 on request and takes an earlier skip back.
    pub fn set_up_akort(&mut self, cx: &mut Context<Self>) {
        self.save_setup_skipped(false, cx);
        self.open_management(
            Some(ManagementView::Onboarding(OnboardingStep::Connect)),
            cx,
        );
    }

    fn save_setup_skipped(&mut self, skipped: bool, cx: &mut Context<Self>) {
        let saved = cx.background_spawn(self.store.set_setup_skipped(skipped));
        cx.spawn(async move |this, cx| {
            if let Err(error) = saved.await {
                tracing::warn!(%error, skipped, "the setup choice was not saved");
                this.update(cx, |session, cx| {
                    session.report_failure(
                        Failure::action(format!("Couldn't save your setup choice: {error}"), None)
                            .keep_status_notice(),
                        cx,
                    );
                })
                .ok();
            }
        })
        .detach();
    }

    /// Reads the stored choice off the UI thread; until it is known, setup does not open by itself.
    pub(super) fn load_setup_choice(&self, cx: &mut Context<Self>) {
        if self.store.setup_skipped().is_some() {
            return;
        }
        let loaded = cx.background_spawn(self.store.load_setup_skipped());
        cx.spawn(async move |this, cx| {
            let outcome = loaded.await;
            this.update(cx, |session, cx| {
                if let Err(error) = outcome {
                    tracing::warn!(%error, "the setup choice is unreadable; setup stays closed");
                    session.report_failure(
                        Failure::action(format!("Couldn't read your setup choice: {error}"), None)
                            .keep_status_notice(),
                        cx,
                    );
                } else {
                    cx.notify();
                }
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
}
