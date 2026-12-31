use std::sync::Arc;

use akort_client::shadow::atlas::{AGENT_MAP_VIEW, MISSION_LIVE, MISSION_SEARCH, PR_248};
use akort_client::{AkortStore, BackendMode, DeviceScope, connect};
use gpui::{Entity, TestAppContext};

use crate::command_center::{Action, Jump};
use crate::session::{
    CommandCenterView, DesktopSession, ManagementView, PanelTab, SettingsAnchor, SettingsPage,
    bootstrap_store,
};
use crate::test_support::test_session;
use crate::v1;

#[gpui::test]
fn toggle_drawer_closes_popovers_and_returns_to_thread_from_page(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    session.update(cx, |s, cx| {
        s.detach_store_feed();
        s.account_popover_open = true;
        s.set_new_thread_popover_open(true);
        s.route_picker_open = true;
        s.command_palette_open = true;
        s.command_palette_query = "hello".to_owned();
        s.drawer_open = true;

        s.toggle_command_center(cx);
        assert!(s.center.drawer_open);
        assert!(!s.account_popover_open);
        assert!(!s.new_thread_popover_open);
        assert!(!s.route_picker_open);
        assert!(!s.command_palette_open);
        assert!(s.command_palette_query.is_empty());
        assert!(!s.drawer_open);

        s.toggle_command_center(cx);
        assert!(!s.center.drawer_open);

        s.open_command_center(CommandCenterView::Ongoing, cx);
        assert_eq!(s.active_management, Some(ManagementView::Home));
        assert_eq!(s.center.view, CommandCenterView::Ongoing);
        assert!(!s.center.drawer_open);

        s.toggle_command_center(cx);
        assert_eq!(s.active_management, None);
        assert!(!s.center.drawer_open);
    });
}

#[gpui::test]
fn navigation_and_import_modal_close_the_drawer(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    session.update(cx, |s, cx| {
        s.detach_store_feed();
        s.toggle_command_center(cx);
        assert!(s.center.drawer_open);

        s.set_tab(PanelTab::Plan, cx);
        assert!(!s.center.drawer_open);

        s.toggle_command_center(cx);
        assert!(s.center.drawer_open);
        s.open_import_modal(cx);
        assert!(!s.center.drawer_open);
        assert!(s.import_modal_open);

        s.close_import_modal(cx);
        s.toggle_command_center(cx);
        assert!(s.center.drawer_open);
        s.close_command_center(cx);
        assert!(!s.center.drawer_open);
    });
}

#[gpui::test]
fn run_action_open_updates_opens_settings_at_updates(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    session.update(cx, |s, cx| {
        s.detach_store_feed();
        s.toggle_command_center(cx);
        s.run_action(Action::OpenUpdates, cx);
        assert!(s.settings_open);
        assert_eq!(s.settings_page, SettingsPage::App);
        assert_eq!(s.settings_anchor, Some(SettingsAnchor::Section("updates")));
        assert!(!s.center.drawer_open);
    });
}

#[gpui::test]
fn jump_opens_valid_targets_and_reports_missing_ones(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    session.update(cx, |s, cx| {
        s.detach_store_feed();
        s.publish_edit_for_test(
            |next| {
                let mut tasks = (*next.scheduled_tasks).clone();
                tasks.insert(
                    "sched-1".to_owned(),
                    v1::ScheduledTask {
                        id: "sched-1".to_owned(),
                        title: "Nightly".to_owned(),
                        ..Default::default()
                    },
                );
                next.scheduled_tasks = Arc::new(tasks);
                let mut batches = (*next.recovery_batches).clone();
                batches.insert(
                    "rec-1".to_owned(),
                    v1::RecoveryBatch {
                        unresolved_count: 2,
                        ..Default::default()
                    },
                );
                next.recovery_batches = Arc::new(batches);
            },
            cx,
        );

        s.jump(Jump::Thread(MISSION_SEARCH.to_owned()), cx);
        assert_eq!(s.active_mission_id, MISSION_SEARCH);

        s.jump(
            Jump::Agent {
                mission_id: MISSION_LIVE.to_owned(),
                agent_id: AGENT_MAP_VIEW.to_owned(),
            },
            cx,
        );
        assert_eq!(s.active_mission_id, MISSION_LIVE);

        s.jump(
            Jump::Pr {
                mission_id: MISSION_LIVE.to_owned(),
                pr_id: PR_248.to_owned(),
            },
            cx,
        );
        assert_eq!(s.active_tab, PanelTab::Prs);
        assert_eq!(s.selected_pr_id, PR_248);

        s.jump(Jump::Schedule("sched-1".to_owned()), cx);
        assert_eq!(s.active_management, Some(ManagementView::Schedules));
        assert_eq!(s.selected_schedule_id.as_deref(), Some("sched-1"));

        s.jump(Jump::Recovery("rec-1".to_owned()), cx);
        assert!(s.recovery_drawer_open);

        s.jump(Jump::Imports, cx);
        assert!(s.import_modal_open);
        s.close_import_modal(cx);

        s.jump(Jump::Updates, cx);
        assert_eq!(s.settings_page, SettingsPage::App);
        assert_eq!(s.settings_anchor, Some(SettingsAnchor::Section("updates")));

        s.jump(Jump::Accounts, cx);
        assert_eq!(s.settings_page, SettingsPage::Accounts);

        for missing in [
            Jump::Thread("missing-mission".to_owned()),
            Jump::Agent {
                mission_id: MISSION_LIVE.to_owned(),
                agent_id: "missing-agent".to_owned(),
            },
            Jump::Pr {
                mission_id: MISSION_LIVE.to_owned(),
                pr_id: "missing-pr".to_owned(),
            },
            Jump::Schedule("missing-sched".to_owned()),
            Jump::Request("missing-req".to_owned()),
            Jump::Recovery("missing-rec".to_owned()),
        ] {
            let before = s.center.log.len();
            s.jump(missing, cx);
            assert!(
                s.last_error.is_some() || s.center.log.len() > before,
                "missing jump target must report a failure"
            );
        }
    });
}

#[tokio::test]
async fn bootstrap_store_opens_activity_interest() {
    let connected = connect(BackendMode::Shadow)
        .await
        .expect("shadow backend connects");
    let store = AkortStore::new(
        connected.client,
        DeviceScope {
            environment_id: akort_client::shadow::atlas::ENV_LOCAL.to_owned(),
            principal_id: "owner-test".to_owned(),
            device_id: "desktop-local".to_owned(),
        },
    );
    let _ = bootstrap_store(&store).await.expect("store bootstraps");
    assert!(
        store.snapshot().interest("activity").is_some(),
        "bootstrap_store must open the activity interest"
    );
    store.close();
}

#[gpui::test]
fn thread_pause_resume_and_stop_target_named_mission(cx: &mut TestAppContext) {
    let session: Entity<DesktopSession> = test_session(cx, false);
    session.update(cx, |s, cx| {
        s.run_action(Action::Pause(MISSION_SEARCH.to_owned()), cx);
        s.run_action(Action::Resume(MISSION_SEARCH.to_owned()), cx);
        s.run_action(Action::Stop(MISSION_SEARCH.to_owned()), cx);
    });
    cx.run_until_parked();
}
