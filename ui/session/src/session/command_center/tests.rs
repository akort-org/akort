use std::sync::Arc;

use akort_client::shadow::atlas::{AGENT_CLIENT, ENV_LOCAL, MISSION_LIVE, MISSION_SEARCH, PR_248};
use akort_client::{
    AkortClient, AkortStore, BackendMode, ClientError, DeviceScope, Inbound, Rpc, ScenarioInput,
    StoreSnapshot, connect,
};
use akort_client_core::{for_each_extended_unary_rpc, for_each_unary_rpc};
use akort_ui_kit::shortcuts::DismissTarget;
use gpui::{AppContext as _, Entity, TestAppContext};
use parking_lot::Mutex;
use tokio_stream::wrappers::ReceiverStream;

use crate::command_center::{Action, Jump};
use crate::session::{
    CommandCenterView, DesktopSession, ManagementView, PanelTab, SettingsAnchor, SettingsPage,
    StopTarget, bootstrap_store,
};
use crate::test_support::{test_runtime, test_session};
use crate::v1;

mod gone;
mod jumps;

#[derive(Default)]
struct RecordedRpc {
    mission_calls: Mutex<Vec<(&'static str, String)>>,
    empty_leads_on_missing: bool,
    /// Lists of recovery batches the host still answers; `None` answers all.
    batch_lists_left: Mutex<Option<usize>>,
}

struct RecordingClient {
    inner: Arc<dyn AkortClient>,
    rec: Arc<RecordedRpc>,
}

fn total_failures(s: &DesktopSession) -> u32 {
    s.center.log.iter().map(|entry| entry.times).sum()
}

/// Runs both executors until nothing is left to do; the shadow host answers without waiting.
fn settle(cx: &mut TestAppContext, rt: &tokio::runtime::Runtime) {
    for _ in 0..32 {
        rt.block_on(async {
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
        });
        cx.run_until_parked();
    }
}

fn make_agent(id: &str, thread_id: &str) -> v1::Agent {
    v1::Agent {
        r#ref: Some(v1::Ref {
            id: id.to_owned(),
            ..Default::default()
        }),
        thread_id: thread_id.to_owned(),
        ..Default::default()
    }
}

macro_rules! forward_extended {
    ($( $module:ident :: $client:ident { $( $method:ident => $rpc:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        $($(
            fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                self.inner.$method(request)
            }
        )*)*
    };
}

macro_rules! forward_unary {
    ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        impl AkortClient for RecordingClient {
            $($(
                forward_unary!(@one $method, $req, $resp);
            )*)*

            for_each_extended_unary_rpc!(forward_extended);

            fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                self.inner.sync_events(outbound)
            }
        }
    };
    (@one pause_tree, $req:ident, $resp:ident) => {
        fn pause_tree(&self, request: v1::$req) -> Rpc<v1::$resp> {
            let id = request.meta.as_ref().and_then(|m| m.target.as_ref()).and_then(|t| t.mission_id.clone()).unwrap_or_default();
            self.rec.mission_calls.lock().push(("pause_tree", id));
            self.inner.pause_tree(request)
        }
    };
    (@one resume_tree, $req:ident, $resp:ident) => {
        fn resume_tree(&self, request: v1::$req) -> Rpc<v1::$resp> {
            let id = request.meta.as_ref().and_then(|m| m.target.as_ref()).and_then(|t| t.mission_id.clone()).unwrap_or_default();
            self.rec.mission_calls.lock().push(("resume_tree", id));
            self.inner.resume_tree(request)
        }
    };
    (@one stop_all, $req:ident, $resp:ident) => {
        fn stop_all(&self, request: v1::$req) -> Rpc<v1::$resp> {
            let id = request.scope_ref.as_ref().map(|scope| scope.id.clone()).unwrap_or_default();
            self.rec.mission_calls.lock().push(("stop_all", id));
            self.inner.stop_all(request)
        }
    };
    (@one list_recovery_batches, $req:ident, $resp:ident) => {
        fn list_recovery_batches(&self, request: v1::$req) -> Rpc<v1::$resp> {
            if let Some(left) = &mut *self.rec.batch_lists_left.lock() {
                if *left == 0 {
                    return Box::pin(async { Err(ClientError::InvalidPageCut("expired".into())) });
                }
                *left -= 1;
            }
            self.inner.list_recovery_batches(request)
        }
    };
    (@one list_recovery_leads, $req:ident, $resp:ident) => {
        fn list_recovery_leads(&self, request: v1::$req) -> Rpc<v1::$resp> {
            if self.rec.empty_leads_on_missing {
                return Box::pin(async move {
                    Ok(v1::ListRecoveryLeadsResponse {
                        leads: Vec::new(),
                        page_info: Some(v1::PageInfo::default()),
                    })
                });
            }
            self.inner.list_recovery_leads(request)
        }
    };
    (@one $method:ident, $req:ident, $resp:ident) => {
        fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
            self.inner.$method(request)
        }
    };
}
for_each_unary_rpc!(forward_unary);

fn setup_recording(
    cx: &mut TestAppContext,
    empty_leads_on_missing: bool,
) -> (
    Arc<tokio::runtime::Runtime>,
    Entity<DesktopSession>,
    Arc<RecordedRpc>,
    AkortStore,
) {
    let rt = test_runtime();
    let rec = Arc::new(RecordedRpc {
        empty_leads_on_missing,
        ..Default::default()
    });
    let (store, shadow, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow)
            .await
            .expect("shadow backend connects");
        let client: Arc<dyn AkortClient> = Arc::new(RecordingClient {
            inner: connected.client,
            rec: rec.clone(),
        });
        let store = AkortStore::new(
            client,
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
    (rt, session, rec, store)
}

#[gpui::test]
fn drawer_toggle_navigation_and_import_modal(cx: &mut TestAppContext) {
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
        assert!(!s.account_popover_open && !s.new_thread_popover_open && !s.route_picker_open);
        assert!(!s.command_palette_open && s.command_palette_query.is_empty() && !s.drawer_open);

        s.set_tab(PanelTab::Plan, cx);
        assert!(!s.center.drawer_open);

        s.toggle_command_center(cx);
        s.open_import_modal(cx);
        assert!(!s.center.drawer_open && s.import_modal_open);
        s.close_import_modal(cx);

        s.toggle_command_center(cx);
        s.close_command_center(cx);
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
fn schedule_jump_while_schedules_page_is_open_closes_drawer(cx: &mut TestAppContext) {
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
            },
            cx,
        );
        s.open_schedules(cx);
        s.toggle_command_center(cx);
        assert!(s.center.drawer_open);

        s.jump(Jump::Schedule("sched-1".to_owned()), cx);
        assert_eq!(s.active_management, Some(ManagementView::Schedules));
        assert_eq!(s.selected_schedule_id.as_deref(), Some("sched-1"));
        assert!(!s.center.drawer_open);
    });
}

#[gpui::test]
fn jump_opens_valid_targets_and_reports_a_new_failure_for_each_missing_one(
    cx: &mut TestAppContext,
) {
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
            },
            cx,
        );

        // Its tree is loaded, so that this one fails at once.
        let missing_agent = Jump::Agent {
            mission_id: MISSION_LIVE.to_owned(),
            agent_id: "missing-agent".to_owned(),
        };
        s.jump(missing_agent, cx);
        assert_eq!(total_failures(s), 1);

        s.jump(Jump::Thread(MISSION_SEARCH.to_owned()), cx);
        assert_eq!(s.active_mission_id, MISSION_SEARCH);

        s.jump(
            Jump::Pr {
                mission_id: MISSION_LIVE.to_owned(),
                pr_id: PR_248.to_owned(),
            },
            cx,
        );
        assert_eq!(s.active_tab, PanelTab::Prs);
        assert_eq!(s.selected_pr_id, PR_248);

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
            Jump::Pr {
                mission_id: MISSION_LIVE.to_owned(),
                pr_id: "missing-pr".to_owned(),
            },
            Jump::Schedule("missing-sched".to_owned()),
            Jump::Request("missing-req".to_owned()),
            Jump::Recovery("missing-rec".to_owned()),
        ] {
            let before = total_failures(s);
            s.jump(missing, cx);
            assert_eq!(total_failures(s), before + 1);
        }
    });
}

#[gpui::test]
fn recovery_jump_opens_named_batch_even_when_finished_and_newer_exists(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    session.update(cx, |s, cx| {
        s.detach_store_feed();
        s.publish_edit_for_test(
            |next| {
                let mut batches = (*next.recovery_batches).clone();
                batches.insert(
                    "rec-finished".to_owned(),
                    v1::RecoveryBatch {
                        recovery_id: "rec-finished".to_owned(),
                        unresolved_count: 0,
                        total_leads: 2,
                        ..Default::default()
                    },
                );
                batches.insert(
                    "rec-newer".to_owned(),
                    v1::RecoveryBatch {
                        recovery_id: "rec-newer".to_owned(),
                        unresolved_count: 3,
                        total_leads: 3,
                        ..Default::default()
                    },
                );
                next.recovery_batches = Arc::new(batches);
            },
            cx,
        );

        s.jump(Jump::Recovery("rec-finished".to_owned()), cx);
        assert_eq!(s.open_recovery_drawer_id(), Some("rec-finished"));
        let banner = s.active_recovery_banner().expect("named batch drawn");
        assert_eq!(banner.recovery_id, "rec-finished");
        assert_eq!(banner.unresolved_count, 0);
    });
}

#[gpui::test]
fn escape_closes_only_a_recovery_drawer_that_is_drawn(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    session.update(cx, |s, cx| {
        s.detach_store_feed();
        let show = |next: &mut StoreSnapshot| {
            let batch = v1::RecoveryBatch {
                recovery_id: "rec-a".to_owned(),
                unresolved_count: 1,
                ..Default::default()
            };
            Arc::make_mut(&mut next.recovery_batches).insert("rec-a".to_owned(), batch);
        };
        s.publish_edit_for_test(show, cx);
        s.jump(Jump::Recovery("rec-a".to_owned()), cx);
        let top = s.top_dismiss_target(false);
        assert_eq!(top, Some(DismissTarget::RecoveryDrawer));

        s.publish_edit_for_test(|next| next.recovery_batches = Arc::default(), cx);
        assert_eq!(s.open_recovery_drawer_id(), None);
        let top = s.top_dismiss_target(false);
        assert_ne!(top, Some(DismissTarget::RecoveryDrawer));

        s.publish_edit_for_test(show, cx);
        s.dismiss_layer(DismissTarget::RecoveryDrawer, cx);
        assert!(!s.recovery_drawer_open);
        assert_eq!(s.center.recovery_drawer_batch, None);
    });
}

#[gpui::test]
fn noop_import_actions_and_missing_recovery_retry_report_failures(cx: &mut TestAppContext) {
    let (rt, session, _rec, store) = setup_recording(cx, true);
    session.update(cx, |s, cx| {
        let before = total_failures(s);
        s.run_action(Action::CancelImport("missing-import".to_owned()), cx);
        assert_eq!(total_failures(s), before + 1);
        s.run_action(
            Action::RetryImport(crate::command_center::ImportKey {
                manifest_id: "missing-import".to_owned(),
                instance: 1,
            }),
            cx,
        );
        assert_eq!(total_failures(s), before + 2);
    });

    // Even when list_recovery_leads returns empty (like the daemon), a missing batch errors.
    let err = rt
        .block_on(store.retry_unresolved("missing-batch"))
        .expect_err("missing recovery batch must fail");
    assert!(matches!(err, ClientError::NotFound(_)), "got {err:?}");
    store.close();
}

#[gpui::test]
fn a_resume_whose_refresh_fails_keeps_its_result_and_reports_the_refresh(cx: &mut TestAppContext) {
    let (rt, session, rec, store) = setup_recording(cx, false);
    session.update(cx, |s, cx| {
        let recovery_paused = vec![AGENT_CLIENT.to_owned()];
        s.inject_scenario(ScenarioInput::LinkUp { recovery_paused }, cx);
    });
    settle(cx, &rt);
    let recovery_id = session.read_with(cx, |s, _| {
        assert_eq!(total_failures(s), 0);
        s.snapshot.recovery_batches.keys().next().cloned()
    });

    *rec.batch_lists_left.lock() = Some(1);
    session.update(cx, |s, cx| {
        s.run_action(Action::ResumeRecovery(recovery_id.unwrap()), cx);
    });
    settle(cx, &rt);
    session.read_with(cx, |s, _| {
        assert_eq!(s.snapshot.recovery_outcomes.len(), 1);
        assert_eq!(total_failures(s), 1);
        let shown = s.last_error.as_deref().unwrap();
        assert!(shown.starts_with("refresh recovery"), "{shown}");
    });
    store.close();
}

#[gpui::test]
fn thread_pause_resume_and_stop_target_named_mission_without_switching(cx: &mut TestAppContext) {
    let (rt, session, rec, store) = setup_recording(cx, false);
    session.update(cx, |s, cx| {
        assert_eq!(s.active_mission_id, MISSION_LIVE);
        s.run_action(Action::Pause(MISSION_SEARCH.to_owned()), cx);
        s.run_action(Action::Resume(MISSION_SEARCH.to_owned()), cx);
        let now = cx.background_executor().now();
        let target = StopTarget::arm(MISSION_SEARCH, &s.snapshot, now).expect("it is loaded");
        s.stop_mission(target, cx);
    });
    settle(cx, &rt);
    assert_eq!(
        session.read_with(cx, |s, _| s.active_mission_id.clone()),
        MISSION_LIVE
    );
    let expected = ["pause_tree", "resume_tree", "stop_all"]
        .map(|verb| (verb, MISSION_SEARCH.to_owned()))
        .to_vec();
    assert_eq!(*rec.mission_calls.lock(), expected);
    store.close();
}

#[tokio::test]
async fn bootstrap_store_opens_activity_interest() {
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
    let _ = bootstrap_store(&store).await.expect("store bootstraps");
    assert!(
        store.snapshot().interest("activity").is_some(),
        "bootstrap_store must open the activity interest"
    );
    store.close();
}
