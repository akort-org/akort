//! The default workflow, and the mode each new thread starts in.

use std::any::Any;
use std::sync::Arc;

use akort_client::shadow::atlas::{ENV_LOCAL, PROJECT_ATLAS};
use akort_client::{AkortClient, AkortStore, BackendMode, DeviceScope, Inbound, Rpc, connect};
use akort_client_core::{for_each_extended_unary_rpc, for_each_unary_rpc};
use gpui::{AppContext as _, TestAppContext};
use parking_lot::Mutex;
use tokio_stream::wrappers::ReceiverStream;

use crate::session::{DesktopSession, WORKFLOW_STAGES, bootstrap_store, default_workflow_stages};
use crate::test_support::{test_session, wait_until};
use crate::v1::{self, InteractionMode};

const ALL_STAGES: &str = "workflow:research,spec,build,review,verify,ship";

fn plan_ref(session: &DesktopSession) -> String {
    let stages = session.workflow_stages_ref(InteractionMode::Plan);
    stages.expect("a workflow has stages").id
}

fn names(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

#[gpui::test]
fn a_fresh_session_is_workflow_first_with_every_stage(cx: &mut TestAppContext) {
    test_session(cx, false).read_with(cx, |s, _| {
        assert_eq!(s.default_interaction_mode, InteractionMode::Plan);
        assert_eq!(
            s.default_workflow_stages,
            ["Research", "Spec", "Build", "Review", "Verify", "Ship"]
        );
        assert!(s.opted_out_workflow_stages().is_empty());
        assert_eq!(plan_ref(s), ALL_STAGES);
        assert_eq!(s.workflow_stages_ref(InteractionMode::Default), None);
    });
}

#[gpui::test]
fn stages_keep_their_order_through_opting_out_and_back_in(cx: &mut TestAppContext) {
    test_session(cx, false).update(cx, |s, cx| {
        s.set_workflow_stage_enabled("Review", false, cx);
        s.set_workflow_stage_enabled("Spec", false, cx);
        assert!(!s.workflow_stage_enabled("Spec"));
        assert_eq!(s.opted_out_workflow_stages(), ["Spec", "Review"]);
        assert_eq!(plan_ref(s), "workflow:research,build,verify,ship");
        s.set_workflow_stage_enabled("Review", true, cx);
        s.set_workflow_stage_enabled("Spec", true, cx);
        assert_eq!(plan_ref(s), ALL_STAGES);
        s.set_workflow_stage_enabled("Deploy", true, cx);
        s.set_workflow_stage_enabled("Deploy", false, cx);
        assert_eq!(s.default_workflow_stages, default_workflow_stages());
    });
}

#[gpui::test]
fn the_last_stage_stays_on_until_all_are_restored(cx: &mut TestAppContext) {
    test_session(cx, false).update(cx, |s, cx| {
        s.set_default_workflow(InteractionMode::Default, default_workflow_stages(), cx);
        for stage in &WORKFLOW_STAGES {
            s.set_workflow_stage_enabled(stage.name, false, cx);
        }
        assert_eq!(s.default_workflow_stages, ["Ship"]);
        s.restore_default_workflow_stages(cx);
        assert_eq!(s.default_workflow_stages, default_workflow_stages());
        assert_eq!(s.default_interaction_mode, InteractionMode::Default);
    });
}

#[gpui::test]
fn a_saved_opt_out_skips_unknown_names_and_never_empties_the_workflow(cx: &mut TestAppContext) {
    test_session(cx, false).update(cx, |s, cx| {
        s.opt_out_workflow_stages(&names(&["Verify", "Deploy", "Research"]), cx);
        assert_eq!(s.opted_out_workflow_stages(), ["Research", "Verify"]);
        s.opt_out_workflow_stages(&names(&["Spec"]), cx);
        assert_eq!(s.opted_out_workflow_stages(), ["Spec"]);
        s.opt_out_workflow_stages(&default_workflow_stages(), cx);
        assert_eq!(s.default_workflow_stages, default_workflow_stages());
    });
}

#[gpui::test]
fn the_mode_of_one_open_does_not_reach_the_next(cx: &mut TestAppContext) {
    test_session(cx, false).update(cx, |s, cx| {
        let direct = InteractionMode::Default;
        s.open_new_thread_popover_with_mode(direct, cx);
        assert!(s.new_thread_popover_open);
        assert_eq!(s.new_thread_open_mode, direct);
        s.close_new_thread_popover(cx);
        s.open_new_thread_popover(cx);
        assert_eq!(s.new_thread_open_mode, InteractionMode::Plan);

        s.open_new_thread_popover_with_mode(direct, cx);
        assert_eq!(s.new_thread_open_mode, direct);
        s.open_new_thread_popover_for(Some(PROJECT_ATLAS.to_owned()), cx);
        assert_eq!(s.new_thread_open_mode, InteractionMode::Plan);

        s.open_new_thread_popover_with_mode(direct, cx);
        s.apply_initial_view("w2-new-thread-popover").unwrap();
        assert_eq!(s.new_thread_open_mode, InteractionMode::Plan);

        s.set_default_workflow(direct, default_workflow_stages(), cx);
        s.open_new_thread_popover(cx);
        assert_eq!(s.new_thread_open_mode, direct);
    });
}

/// The shadow host drops the interaction mode, so the requests themselves are kept.
struct RecordingClient {
    inner: Arc<dyn AkortClient>,
    created: Arc<Mutex<Vec<v1::CreateMissionRequest>>>,
}

impl RecordingClient {
    fn record(&self, request: &dyn Any) {
        if let Some(request) = request.downcast_ref::<v1::CreateMissionRequest>() {
            self.created.lock().push(request.clone());
        }
    }
}

macro_rules! impl_extended {
    ($( $module:ident :: $client:ident { $( $method:ident => $rpc:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        $($(
            fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                self.inner.$method(request)
            }
        )*)*
    };
}

macro_rules! impl_recording_client {
    ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        impl AkortClient for RecordingClient {
            $($(
                fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                    self.record(&request);
                    self.inner.$method(request)
                }
            )*)*

            for_each_extended_unary_rpc!(impl_extended);

            fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                self.inner.sync_events(outbound)
            }
        }
    };
}
for_each_unary_rpc!(impl_recording_client);

#[gpui::test]
fn each_thread_starts_in_the_mode_of_its_launch(cx: &mut TestAppContext) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let created = Arc::new(Mutex::new(Vec::new()));
    let (store, shadow, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let client = Arc::new(RecordingClient {
            inner: connected.client,
            created: created.clone(),
        });
        let scope = DeviceScope {
            environment_id: ENV_LOCAL.to_owned(),
            principal_id: "owner-test".to_owned(),
            device_id: "desktop-local".to_owned(),
        };
        let store = AkortStore::new(client, scope);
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

    for (title, mode, workflow) in [
        ("Workflow thread", InteractionMode::Plan, Some(ALL_STAGES)),
        ("Direct thread", InteractionMode::Default, None),
    ] {
        session.update(cx, |s, cx| {
            s.create_thread(
                PROJECT_ATLAS.to_owned(),
                v1::WorktreePolicy::SharedCheckout,
                mode,
                ENV_LOCAL.to_owned(),
                title.to_owned(),
                None,
                cx,
            );
        });
        wait_until(cx, &rt, &session, |s| {
            !s.new_thread_submitting && s.snapshot.missions.values().any(|m| m.title == title)
        });
        let request = created.lock().pop().expect("one request per launch");
        assert_eq!(request.interaction_mode, Some(mode as i32));
        assert_eq!(request.stages_ref.map(|r| r.id).as_deref(), workflow);
        session.read_with(cx, |s, _| {
            let mut missions = s.snapshot.missions.values();
            let mission = missions.find(|m| m.title == title).expect("the thread");
            let stage = mission.stage_ref.as_ref().map(|r| r.id.as_str());
            assert_eq!(stage.filter(|id| id.starts_with("workflow:")), workflow);
        });
    }
    assert!(created.lock().is_empty());
    store.close();
}
