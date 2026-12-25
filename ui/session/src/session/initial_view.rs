//! Deterministic boards the capture harness opens by view stem.

use akort_client::shadow::atlas::{
    AGENT_MAP_VIEW, HARNESS_ANTIGRAVITY, HARNESS_CODEX, PR_248, PROJECT_ATLAS, THREAD_MAP_VIEW,
};

use super::{
    AgentTarget, ContextMenuState, DesktopSession, DetailsSubView, ManagementView, OnboardingStep,
    PanelTab, PlanSubView, PrSubTab, SettingsAnchor, SettingsPage, VIEW_STEMS,
};

impl DesktopSession {
    // ---- deterministic boards -------------------------------------------

    /// Configures the exact board state for a capture stem; unknown stems are rejected.
    pub fn apply_initial_view(&mut self, view_stem: &str) -> Result<(), String> {
        if !VIEW_STEMS.contains(&view_stem) {
            return Err(format!("unknown view `{view_stem}`"));
        }
        use ManagementView::Onboarding;
        let mut tab = PanelTab::Tree;
        let mut management = None;
        self.release_inline_agent();
        self.leave_settings();
        self.release_held_provider(view_stem);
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
        self.capture_onboarding(view_stem);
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
            "118-launch" => management = Some(Onboarding(OnboardingStep::Launch)),
            "123-findings" => {
                tab = PanelTab::Plan;
                self.plan_sub_view = PlanSubView::Findings;
            }
            "125-route-picker" => {
                self.selected_agent_id = Some(AGENT_MAP_VIEW.to_owned());
                self.route_picker_open = true;
            }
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
            "w2-portrait" => {
                self.dev_mode = false;
                tab = PanelTab::Tree;
                self.portrait_fraction = 0.45;
            }
            stem if stem.starts_with("w2-onboarding-connect") => {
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
            "128-usage" => management = Some(ManagementView::Usage),
            "usage" => {
                self.dev_mode = false;
                management = Some(ManagementView::Usage);
            }
            "settings-models" => {
                self.dev_mode = false;
                self.capture_settings(SettingsPage::Models, "");
                self.seed_shadow_role_rules();
                self.settings_anchor = Some(SettingsAnchor::Role("implementer".to_owned()));
            }
            "settings-search" => {
                self.dev_mode = false;
                self.capture_settings(SettingsPage::Accounts, "quota");
                self.seed_shadow_role_rules();
            }
            _ => match settings_stem(view_stem) {
                Some(page) => {
                    self.dev_mode &= view_stem.starts_with('1');
                    self.capture_settings(page, "");
                    self.seed_settings_capture(view_stem);
                }
                None => (tab, management) = self.apply_page_stem(view_stem),
            },
        }
        self.previous_tab = PanelTab::Tree;
        self.active_tab = tab;
        self.active_management = management;
        Ok(())
    }
}

/// The Settings page a stem captures; the older stems open what replaced their page.
fn settings_stem(stem: &str) -> Option<SettingsPage> {
    Some(match stem {
        "settings-accounts" => SettingsPage::Accounts,
        "settings-provider" | "105-pools" => SettingsPage::Provider(HARNESS_CODEX.to_owned()),
        "settings-add-account" | "settings-add-account-held" | "settings-add-account-pending" => {
            SettingsPage::AddAccount(Some(HARNESS_CODEX.to_owned()))
        }
        "settings-add-account-paste-code" => {
            SettingsPage::AddAccount(Some(HARNESS_ANTIGRAVITY.to_owned()))
        }
        "settings-renew-paste-code" => SettingsPage::Provider(HARNESS_ANTIGRAVITY.to_owned()),
        "106-matrix" => SettingsPage::CompareProviders,
        "124-registry" => SettingsPage::OtherProviders,
        "126-role-routing" => SettingsPage::Models,
        "settings-app" | "w2-settings" => SettingsPage::App,
        "settings-keyboard" => SettingsPage::Keyboard,
        "settings-tools" | "116-mcp" => SettingsPage::Tools,
        "settings-machines" | "117-machines" | "127-connect" | "w2-environments-3mode" => {
            SettingsPage::Machines
        }
        "settings-project" => SettingsPage::Project(PROJECT_ATLAS.to_owned()),
        _ => return None,
    })
}
