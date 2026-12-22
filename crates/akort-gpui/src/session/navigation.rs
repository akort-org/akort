//! Moving the main window: tabs, sidebar, drawer, settings, management pages, inline agents and mission switches.

use gpui::Context;

use super::{
    AgentTarget, COORDINATOR_TRANSCRIPT, DesktopSession, ManagementView, PanelTab, SettingsTab,
    close_inline_interest_pair, interest_live_at_least, open_coordinator_thread_interests,
    open_inline_interest_pair, open_mission_tree_interest,
};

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
        let same_target = self.inline_agent.as_ref() == Some(&target)
            && self.inline_transcript_interest.is_some()
            && self.inline_queue_interest.is_some();
        if !same_target {
            self.release_inline_agent();
            let (transcript_id, _) = open_inline_interest_pair(
                &self.store,
                &mut self.inline_interest_gen,
                &mut self.inline_transcript_interest,
                &mut self.inline_queue_interest,
                &target.mission_id,
                &target.thread_id,
            );
            self.turns
                .cover(&self.store.snapshot(), &transcript_id, &target.thread_id);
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
                self.note_navigation();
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
            self.note_navigation();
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
        self.note_navigation();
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
            self.follow_coordinator_thread(&thread_id);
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

    fn follow_coordinator_thread(&self, thread_id: &str) {
        open_coordinator_thread_interests(&self.store, thread_id);
        self.turns
            .cover(&self.store.snapshot(), COORDINATOR_TRANSCRIPT, thread_id);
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
        self.follow_coordinator_thread(thread_id);
        self.composer_draft = draft;
        cx.notify();
    }

    pub fn open_management(&mut self, view: Option<ManagementView>, cx: &mut Context<Self>) {
        self.note_navigation();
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

    pub fn select_agent(&mut self, agent_id: Option<String>, cx: &mut Context<Self>) {
        self.selected_agent_id = agent_id;
        self.clear_main_window_context_menu();
        cx.notify();
    }
}
