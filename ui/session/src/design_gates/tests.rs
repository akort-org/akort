use std::sync::Arc;
use std::time::Duration;

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{
    AkortClient, AkortStore, BackendMode, DesignGateNeed, DeviceScope, Inbound, Rpc, connect,
};
use akort_client_core::{for_each_extended_unary_rpc, for_each_unary_rpc};
use gpui::{AppContext as _, Entity, TestAppContext};
use parking_lot::Mutex;
use tokio_stream::wrappers::ReceiverStream;

use super::*;
use crate::session::bootstrap_store;
use crate::test_support::test_runtime;

const MISSION: &str = "gates-mission";

#[derive(Default)]
struct Control {
    calls: Mutex<usize>,
    error: Mutex<Option<ClientError>>,
    /// Refuses the second page of every read, as while the gates keep changing.
    is_restless: Mutex<bool>,
}

struct GateClient {
    inner: Arc<dyn AkortClient>,
    control: Arc<Control>,
}

macro_rules! forward {
    (list_design_gates, $req:ident, $resp:ident) => {
        fn list_design_gates(&self, request: v1::$req) -> Rpc<v1::$resp> {
            let page = request.window.and_then(|window| window.page);
            let is_first = page.is_none_or(|page| page.page_token.is_empty());
            let is_restless = *self.control.is_restless.lock();
            if is_first {
                *self.control.calls.lock() += 1;
            }
            let error = self.control.error.lock().clone();
            Box::pin(async move {
                if let Some(error) = error {
                    return Err(error);
                }
                if !is_first {
                    return Err(ClientError::InvalidArgument("another query".into()));
                }
                Ok(v1::ListDesignGatesResponse {
                    page: Some(v1::PageInfo {
                        next_page_token: if is_restless { "t" } else { "" }.into(),
                        has_more: is_restless,
                        total_count_hint: None,
                    }),
                    ..Default::default()
                })
            })
        }
    };
    ($method:ident, $req:ident, $resp:ident) => {
        fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
            self.inner.$method(request)
        }
    };
}

macro_rules! forward_extended {
    ($( $module:ident :: $client:ident { $( $method:ident => $rpc:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        $($(
            forward!($method, $req, $resp);
        )*)*
    };
}

macro_rules! impl_gate_client {
    ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        impl AkortClient for GateClient {
            $($(
                forward!($method, $req, $resp);
            )*)*

            for_each_extended_unary_rpc!(forward_extended);

            fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                self.inner.sync_events(outbound)
            }
        }
    };
}
for_each_unary_rpc!(impl_gate_client);

struct Desk {
    rt: Arc<tokio::runtime::Runtime>,
    store: AkortStore,
    session: Entity<DesktopSession>,
    control: Arc<Control>,
}

impl Desk {
    fn open(cx: &mut TestAppContext) -> Self {
        let rt = test_runtime();
        let control = Arc::new(Control::default());
        let (store, shadow, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let client = GateClient {
                inner: connected.client,
                control: control.clone(),
            };
            let scope = DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-local".to_owned(),
            };
            let store = AkortStore::new(Arc::new(client), scope);
            let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
            (store, connected.shadow, mission_id)
        });
        let session = cx.new(|cx| {
            let (rt, store) = (rt.clone(), store.clone());
            DesktopSession::new(rt, store, shadow, "Shadow", mission_id, false, cx)
        });
        session.update(cx, |session, _| session.detach_store_feed());
        let desk = Self {
            rt,
            store,
            session,
            control,
        };
        desk.settle(cx);
        desk
    }

    fn settle(&self, cx: &mut TestAppContext) {
        for _ in 0..32 {
            self.rt.block_on(async {
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
            });
            cx.run_until_parked();
        }
    }

    /// Draws one frame and lets the read it may start end.
    fn draw(&self, cx: &mut TestAppContext) -> GateList {
        let list = self
            .session
            .update(cx, |session, cx| watch(session, MISSION, cx));
        self.settle(cx);
        list
    }

    fn pass(&self, cx: &mut TestAppContext, time: Duration) {
        cx.background_executor.advance_clock(time);
        self.settle(cx);
    }

    fn raise(&self, cx: &mut TestAppContext) {
        self.session.update(cx, |session, cx| {
            session.publish_edit_for_test(|next| next.design_gate_epoch += 1, cx);
        });
    }

    fn calls(&self) -> usize {
        *self.control.calls.lock()
    }
}

const GAP: Duration = Duration::from_secs(2);

#[gpui::test]
fn a_change_is_read_after_the_gap_and_other_frames_read_nothing(cx: &mut TestAppContext) {
    let desk = Desk::open(cx);
    assert_eq!(desk.draw(cx).load, GateLoad::Loading);
    let current = GateList {
        load: GateLoad::Loaded,
        cut: false,
        stale: false,
    };
    assert_eq!(desk.draw(cx), current);
    desk.pass(cx, GAP * 3);
    desk.session.update(cx, |session, cx| {
        session.publish_edit_for_test(|_| {}, cx);
    });
    assert_eq!(desk.draw(cx), current);
    assert_eq!(desk.calls(), 1);

    desk.raise(cx);
    assert!(desk.draw(cx).stale);
    assert_eq!(desk.calls(), 2);
    assert_eq!(desk.draw(cx), current);

    desk.raise(cx);
    desk.raise(cx);
    assert!(desk.draw(cx).stale);
    assert_eq!(desk.calls(), 2, "the gap is not over");
    desk.pass(cx, GAP);
    desk.draw(cx);
    assert_eq!(desk.calls(), 3);
    assert_eq!(desk.draw(cx), current);
    desk.store.close();
}

#[gpui::test]
fn a_read_that_never_settles_is_stale_and_tried_again(cx: &mut TestAppContext) {
    let desk = Desk::open(cx);
    *desk.control.is_restless.lock() = true;
    desk.draw(cx);
    let list = desk.draw(cx);
    assert_eq!(list.load, GateLoad::Loading, "no list was ever in");
    assert!(list.stale);
    let calls = desk.calls();

    *desk.control.is_restless.lock() = false;
    desk.pass(cx, GAP);
    desk.draw(cx);
    assert_eq!(desk.calls(), calls + 1);
    let list = desk.draw(cx);
    assert_eq!((list.load, list.stale), (GateLoad::Loaded, false));
    desk.store.close();
}

#[gpui::test]
fn a_failed_read_says_why_and_reload_asks_at_once(cx: &mut TestAppContext) {
    let desk = Desk::open(cx);
    *desk.control.error.lock() = Some(ClientError::OwnerOnly("no".into()));
    desk.draw(cx);
    assert!(matches!(desk.draw(cx).load, GateLoad::Failed(_)));
    desk.pass(cx, GAP * 3);
    desk.draw(cx);
    assert_eq!(desk.calls(), 1, "the host would answer the same");

    *desk.control.error.lock() = None;
    desk.session.update(cx, |_, cx| reload(MISSION, cx));
    desk.draw(cx);
    assert_eq!(desk.calls(), 2);
    assert_eq!(desk.draw(cx).load, GateLoad::Loaded);
    desk.store.close();
}

#[test]
fn blocked_steps_come_in_plan_order_and_open_ones_are_left_out() {
    let need = |mission: &str, block| DesignGateNeed {
        mission_id: mission.into(),
        required: true,
        block,
        unverified: false,
        ui_scopes: Vec::new(),
        step_changed: false,
    };
    let no_design = Some(v1::DesignGateBlock::NoDesign);
    let node = |id: &str| v1::PlanNode {
        id: id.into(),
        title: (id == "z").then(|| "Map".into()),
        ..Default::default()
    };
    let edge = |from: &str, to: &str| v1::Edge {
        prerequisite_id: from.into(),
        dependent_id: to.into(),
        ..Default::default()
    };
    let snapshot = StoreSnapshot {
        design_gate_needs: Arc::new(BTreeMap::from([
            ("a".into(), need("m", no_design)),
            ("b".into(), need("m", None)),
            ("c".into(), need("m", no_design)),
            ("other".into(), need("m2", no_design)),
            ("z".into(), need("m", no_design)),
        ])),
        plan_nodes: Arc::new(BTreeMap::from(
            ["a", "b", "c", "z"].map(|id| (id.to_owned(), node(id))),
        )),
        plan_edges: Arc::new(BTreeMap::from([
            ("e1".into(), edge("z", "b")),
            ("e2".into(), edge("b", "a")),
        ])),
        ..Default::default()
    };
    let steps = blocked(&snapshot, "m");
    let ids: Vec<&str> = steps.iter().map(|step| step.node_id.as_str()).collect();
    assert_eq!(ids, ["c", "z", "a"]);
    assert_eq!(
        (steps[0].title.as_str(), steps[1].title.as_str()),
        ("c", "Map")
    );
}
