//! Deterministic boards the capture harness opens by view stem.

use std::sync::Arc;
use std::time::Duration;

use akort_client::shadow::atlas::{
    AGENT_MAP_VIEW, HARNESS_ANTIGRAVITY, HARNESS_CODEX, MISSION_LIVE, MISSION_USAGE, PR_248,
    PROJECT_ATLAS, PROJECT_BEACON, THREAD_MAP_VIEW,
};
use akort_client::{ClientError, StoreSnapshot};

use super::{
    AgentTarget, CommandCenterView, ContextMenuState, DesktopSession, DetailsSubView,
    HistoryImportPhase, ManagementView, OnboardingStep, PanelTab, PlanSubView, PrSubTab,
    SettingsAnchor, SettingsPage, VIEW_STEMS,
};
use crate::v1;

/// The import and the journal rows that only the drawer's board shows.
const CAPTURED: &str = "captured-command-center";
/// How long a board waits for its events; the simulated host sends them at once.
const EVENTS_DEADLINE: Duration = Duration::from_secs(5);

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
        self.reset_command_center(view_stem);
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
            "109-needs-you" => tab = PanelTab::NeedsYou,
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
            "w2-home" => {
                self.dev_mode = false;
                self.seed_command_center(view_stem, false, home_events());
                management = Some(ManagementView::Home);
            }
            "w2-command-center-drawer" => {
                self.dev_mode = false;
                if self.shadow.is_some() {
                    self.active_mission_id = MISSION_LIVE.to_owned();
                } else {
                    tracing::warn!(
                        stem = view_stem,
                        "keeping the current thread; the Atlas thread exists only on the simulated host"
                    );
                }
                self.seed_command_center(view_stem, true, drawer_events());
                self.center.drawer_open = true;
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
            "w2-onboarding-launch" => {
                self.dev_mode = false;
                self.active_mission_id.clear();
                management = Some(Onboarding(OnboardingStep::Launch));
            }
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
                    self.dev_mode = false;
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

fn captured_row(
    kind: v1::ActivityKind,
    severity: v1::ActivitySeverity,
    detail: &str,
) -> v1::ActivityEvent {
    v1::ActivityEvent {
        kind: Some(kind as i32),
        severity: Some(severity as i32),
        audience: Some(v1::ActivityAudience::HostReaders as i32),
        subject: Some(v1::Ref {
            kind: "capture".to_owned(),
            id: CAPTURED.to_owned(),
            ..Default::default()
        }),
        detail: detail.to_owned(),
        ..Default::default()
    }
}

fn atlas_failure(agent: &str) -> v1::ActivityEvent {
    v1::ActivityEvent {
        agent_title: agent.to_owned(),
        project_id: Some(PROJECT_ATLAS.to_owned()),
        project_name: "Atlas".to_owned(),
        ..captured_row(
            v1::ActivityKind::AgentFailed,
            v1::ActivitySeverity::Error,
            "connection reset",
        )
    }
}

/// The three events of the home page's design, oldest first, by their age in minutes.
fn home_events() -> Vec<(i64, v1::ActivityEvent)> {
    use v1::{ActivityKind as Kind, ActivitySeverity as Severity};
    vec![
        (
            18,
            v1::ActivityEvent {
                mission_id: Some(MISSION_USAGE.to_owned()),
                mission_title: "Usage export".to_owned(),
                project_id: Some(PROJECT_BEACON.to_owned()),
                project_name: "Beacon".to_owned(),
                ..captured_row(Kind::WaveFinished, Severity::Success, "6 of 6 done")
            },
        ),
        (
            9,
            v1::ActivityEvent {
                agent_title: "Map view".to_owned(),
                subject_title: "Codex".to_owned(),
                ..captured_row(
                    Kind::RouteRollover,
                    Severity::Warning,
                    "Live courier tracking",
                )
            },
        ),
        (2, atlas_failure("Address import")),
    ]
}

/// The events of the drawer's design, oldest first, by their age in minutes.
fn drawer_events() -> Vec<(i64, v1::ActivityEvent)> {
    let mut events = vec![
        (55, atlas_failure("Tile cache")),
        (41, atlas_failure("Geocoder")),
        (26, atlas_failure("Replay tests")),
    ];
    events.extend(home_events());
    events
}

impl DesktopSession {
    /// Closes the drawer and takes back what an earlier board put into it.
    fn reset_command_center(&mut self, stem: &str) {
        self.center.drawer_open = false;
        self.center.view = CommandCenterView::default();
        self.center.project = None;
        self.center.inbox_filter = Default::default();
        self.center.reveal_request = None;
        self.history_import.remove(CAPTURED);
        let ids = std::mem::take(&mut self.center.captured_events);
        if ids.is_empty() {
            return;
        }
        if let Some(shadow) = self.shadow.clone() {
            for id in &ids {
                shadow.delete_activity(id);
            }
            let gone = ids.clone();
            self.wait_for_events(stem, move |snapshot| {
                gone.iter()
                    .all(|id| !snapshot.activity.rows.contains_key(id))
            });
        } else {
            tracing::warn!(
                stem,
                count = ids.len(),
                "cannot remove seeded drawer events without the simulated host"
            );
        }
        let has_mark = ids
            .iter()
            .any(|id| self.center.marks.is_read(id) || self.center.marks.is_dismissed(id));
        if has_mark {
            let marks = Arc::make_mut(&mut self.center.marks);
            for id in &ids {
                marks.read.remove(id);
                marks.dismissed.remove(id);
            }
        }
    }

    fn seed_command_center(
        &mut self,
        stem: &str,
        with_import: bool,
        events: Vec<(i64, v1::ActivityEvent)>,
    ) {
        let Some(shadow) = self.shadow.clone() else {
            tracing::warn!(
                stem,
                "this board is only filled in on the simulated host; recent events stay as they are"
            );
            return;
        };
        if with_import {
            self.history_import
                .put_staged(CAPTURED, "Codex", HistoryImportPhase::Running);
        }
        let now = chrono::Utc::now();
        let ids: Vec<String> = events
            .into_iter()
            .map(|(minutes, mut event)| {
                // Half a minute more, so that the age still reads the same when the board is drawn.
                let at = now - chrono::Duration::seconds(minutes * 60 + 30);
                event.occurred_at = Some(akort_proto::utc_to_timestamp(at));
                shadow.record_activity(event)
            })
            .collect();
        self.center.captured_events.extend(ids.iter().cloned());
        self.wait_for_events(stem, move |snapshot| {
            ids.iter().all(|id| snapshot.activity.rows.contains_key(id))
        });
    }

    fn wait_for_events(
        &mut self,
        stem: &str,
        is_there: impl Fn(&StoreSnapshot) -> bool + Send + 'static,
    ) {
        self.read_from_host(stem, async move |store| {
            let arrived = tokio::time::timeout(EVENTS_DEADLINE, store.wait_for(is_there)).await;
            arrived.map_err(|_| ClientError::Transport("the events did not arrive".to_owned()))?
        });
    }
}

/// The Settings page a stem captures.
fn settings_stem(stem: &str) -> Option<SettingsPage> {
    Some(match stem {
        "settings-accounts" => SettingsPage::Accounts,
        "settings-provider" => SettingsPage::Provider(HARNESS_CODEX.to_owned()),
        "settings-add-account" | "settings-add-account-held" | "settings-add-account-pending" => {
            SettingsPage::AddAccount(Some(HARNESS_CODEX.to_owned()))
        }
        "settings-add-account-paste-code" => {
            SettingsPage::AddAccount(Some(HARNESS_ANTIGRAVITY.to_owned()))
        }
        "settings-renew-paste-code" => SettingsPage::Provider(HARNESS_ANTIGRAVITY.to_owned()),
        "settings-compare-providers" => SettingsPage::CompareProviders,
        "settings-other-providers" => SettingsPage::OtherProviders,
        "settings-app" => SettingsPage::App,
        "settings-keyboard" => SettingsPage::Keyboard,
        "settings-tools" => SettingsPage::Tools,
        "settings-machines" => SettingsPage::Machines,
        "settings-project" => SettingsPage::Project(PROJECT_ATLAS.to_owned()),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use akort_client::shadow::atlas::MISSION_LIVE;
    use gpui::TestAppContext;

    use super::CAPTURED;
    use crate::command_center::{EventKey, RecentQuery, ongoing, pulse, recent};
    use crate::test_support::test_session;
    use crate::v1;

    #[gpui::test]
    fn the_drawer_board_shows_its_events_and_leaves_none_behind(cx: &mut TestAppContext) {
        let session = test_session(cx, false);
        session.update(cx, |s, _| {
            let before = (
                pulse(s),
                recent::items(s, &RecentQuery::default()).len(),
                (*s.center.marks).clone(),
            );
            s.apply_initial_view("w2-onboarding-connect").unwrap();
            assert!(s.active_mission_id.is_empty());

            for _ in 0..2 {
                s.apply_initial_view("w2-command-center-drawer").unwrap();
                assert_eq!(s.active_mission_id, MISSION_LIVE);
                assert!(s.center.drawer_open && s.active_management.is_none());
                assert_eq!(ongoing::jobs(s)[0].title, "Importing Codex");
                assert_eq!(pulse(s).unread_failures, before.0.unread_failures + 4);
                let shown = recent::items(s, &RecentQuery::default());
                let titles: Vec<_> = shown.iter().map(|item| item.title.as_str()).collect();
                let newest = [
                    "Address import failed",
                    "Map view moved to Codex",
                    "Usage export wave finished",
                ];
                assert_eq!(titles[..3], newest);
                assert_eq!(titles.len(), before.1 + 6);
                let marks = Arc::make_mut(&mut s.center.marks);
                for key in shown[0].keys.iter() {
                    if let EventKey::Host(id) = key {
                        marks.read.insert(id.clone());
                    }
                }
            }
            s.apply_initial_view("w2-tree").unwrap();
            assert!(!s.center.drawer_open);
            assert_eq!(s.active_mission_id, MISSION_LIVE);
            let after = (
                pulse(s),
                recent::items(s, &RecentQuery::default()).len(),
                (*s.center.marks).clone(),
            );
            assert_eq!(after, before);
        });
    }

    #[gpui::test]
    fn the_home_board_shows_three_events_without_import_and_leaves_none_behind(
        cx: &mut TestAppContext,
    ) {
        let session = test_session(cx, false);
        session.update(cx, |s, _| {
            let before = (
                pulse(s),
                recent::items(s, &RecentQuery::default()).len(),
                (*s.center.marks).clone(),
            );
            for _ in 0..2 {
                s.apply_initial_view("w2-home").unwrap();
                assert_eq!(
                    s.active_management,
                    Some(crate::session::ManagementView::Home)
                );
                assert!(!s.center.drawer_open);
                assert!(ongoing::jobs(s).is_empty());
                assert_eq!(pulse(s).unread_failures, before.0.unread_failures + 1);
                assert_eq!(pulse(s).job, None);
                let shown = recent::items(s, &RecentQuery::default());
                let titles: Vec<_> = shown.iter().map(|item| item.title.as_str()).collect();
                assert_eq!(
                    titles[..3],
                    [
                        "Address import failed",
                        "Map view moved to Codex",
                        "Usage export wave finished",
                    ]
                );
                assert_eq!(titles.len(), before.1 + 3);
                let marks = Arc::make_mut(&mut s.center.marks);
                for key in shown[0].keys.iter() {
                    if let EventKey::Host(id) = key {
                        marks.read.insert(id.clone());
                    }
                }
            }
            s.apply_initial_view("w2-home-zero").unwrap();
            assert_eq!(
                s.active_management,
                Some(crate::session::ManagementView::Home)
            );
            assert!(s.owner_requests().is_empty());
            assert!(ongoing::jobs(s).is_empty());
            assert_eq!(pulse(s).unread_failures, before.0.unread_failures);
            assert_eq!(recent::items(s, &RecentQuery::default()).len(), before.1);
            assert_eq!((*s.center.marks), before.2);

            s.apply_initial_view("w2-tree").unwrap();
            let after = (
                pulse(s),
                recent::items(s, &RecentQuery::default()).len(),
                (*s.center.marks).clone(),
            );
            assert_eq!(after, before);
        });
    }

    #[gpui::test]
    fn a_second_session_reset_leaves_rows_it_did_not_seed_alone(cx: &mut TestAppContext) {
        let first = test_session(cx, false);
        first.update(cx, |s, _| {
            s.apply_initial_view("w2-command-center-drawer").unwrap();
            assert_eq!(s.center.captured_events.len(), 6);
        });
        drop(first);

        let second = test_session(cx, false);
        second.update(cx, |s, _| {
            let shadow = s.shadow.clone().expect("test session uses shadow");
            let unseeded = shadow.record_activity(v1::ActivityEvent {
                kind: Some(v1::ActivityKind::AgentFailed as i32),
                severity: Some(v1::ActivitySeverity::Error as i32),
                audience: Some(v1::ActivityAudience::HostReaders as i32),
                subject: Some(v1::Ref {
                    kind: "capture".to_owned(),
                    id: CAPTURED.to_owned(),
                    ..Default::default()
                }),
                detail: "left by another caller".to_owned(),
                ..Default::default()
            });
            let wanted = unseeded.clone();
            s.wait_for_events("test", move |snapshot| {
                snapshot.activity.rows.contains_key(&wanted)
            });

            s.apply_initial_view("w2-tree").unwrap();
            assert!(s.snapshot.activity.rows.contains_key(&unseeded));
        });
    }

    #[gpui::test]
    fn without_a_shadow_the_drawer_board_keeps_the_current_thread(cx: &mut TestAppContext) {
        let session = test_session(cx, false);
        session.update(cx, |s, _| {
            s.shadow = None;
            s.active_mission_id = "real-daemon-thread".to_owned();
            s.apply_initial_view("w2-command-center-drawer").unwrap();
            assert_eq!(s.active_mission_id, "real-daemon-thread");
            assert!(s.center.drawer_open);
            assert!(s.center.captured_events.is_empty());
        });
    }

    #[gpui::test]
    fn switching_boards_after_a_partial_arrival_deletes_all_seeded_rows_and_marks(
        cx: &mut TestAppContext,
    ) {
        let session = test_session(cx, false);
        session.update(cx, |s, _| {
            let shadow = s.shadow.clone().expect("test session uses shadow");
            let seeded_ids = {
                // Entering the runtime makes `read_from_host` skip waiting, leaving arrival partial.
                let _guard = s.rt.enter();
                s.apply_initial_view("w2-command-center-drawer").unwrap();
                s.center.captured_events.clone()
            };
            assert_eq!(seeded_ids.len(), 6);
            // Wait for at least two rows so the snapshot holds a partial subset before switching.
            let subset = [seeded_ids[0].clone(), seeded_ids[1].clone()];
            s.wait_for_events("partial", move |snapshot| {
                subset
                    .iter()
                    .all(|id| snapshot.activity.rows.contains_key(id))
            });
            let mut partial = (*s.snapshot).clone();
            for id in &seeded_ids[2..] {
                Arc::make_mut(&mut partial.activity).rows.remove(id);
            }
            s.snapshot = Arc::new(partial);
            let marks = Arc::make_mut(&mut s.center.marks);
            for id in &seeded_ids[..3] {
                marks.read.insert(id.clone());
            }
            for id in &seeded_ids[3..] {
                marks.dismissed.insert(id.clone());
            }

            s.apply_initial_view("w2-tree").unwrap();
            for id in &seeded_ids {
                assert!(
                    !shadow.delete_activity(id),
                    "seeded row {id} should already be gone from the host journal"
                );
                assert!(!s.snapshot.activity.rows.contains_key(id));
                assert!(!s.center.marks.is_read(id));
                assert!(!s.center.marks.is_dismissed(id));
            }
        });
    }
}
