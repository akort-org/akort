use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{
    AkortClient, AkortStore, BackendMode, ClientError, ConnectionState, DeviceScope, Inbound, Rpc,
    connect,
};
use akort_client_core::{for_each_extended_unary_rpc, for_each_unary_rpc};
use gpui::{AppContext as _, Entity, TestAppContext};
use parking_lot::Mutex;
use tokio::sync::oneshot;
use tokio_stream::wrappers::ReceiverStream;

use crate::session::{DesktopSession, bootstrap_store};
use crate::test_support::{test_runtime, wait_until};
use crate::v1;

#[derive(Default)]
struct UpdateControl {
    calls: AtomicUsize,
    held: Mutex<VecDeque<oneshot::Receiver<()>>>,
    next_error: Mutex<Option<ClientError>>,
    next_phase: Mutex<Option<v1::UpdatePhase>>,
}

struct InterceptingClient {
    inner: Arc<dyn AkortClient>,
    control: Arc<UpdateControl>,
}

macro_rules! forward_extended_except_update {
    ($( $module:ident :: $client:ident { $( $method:ident => $rpc:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        $($(
            forward_extended_except_update!(@one $method, $req, $resp);
        )*)*
    };
    (@one get_update_status, $req:ident, $resp:ident) => {
        fn get_update_status(&self, request: v1::$req) -> Rpc<v1::$resp> {
            let control = self.control.clone();
            let inner = self.inner.clone();
            control.calls.fetch_add(1, Ordering::SeqCst);
            let held = control.held.lock().pop_front();
            let forced_err = control.next_error.lock().clone();
            let forced_phase = *control.next_phase.lock();
            Box::pin(async move {
                if let Some(rx) = held {
                    let _ = rx.await;
                }
                if let Some(err) = forced_err {
                    return Err(err);
                }
                let mut status = inner.get_update_status(request).await?;
                if let Some(phase) = forced_phase {
                    status.phase = Some(phase as i32);
                }
                Ok(status)
            })
        }
    };
    (@one $method:ident, $req:ident, $resp:ident) => {
        fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
            self.inner.$method(request)
        }
    };
}

macro_rules! impl_intercepting_client {
    ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        impl AkortClient for InterceptingClient {
            $($(
                fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                    self.inner.$method(request)
                }
            )*)*

            for_each_extended_unary_rpc!(forward_extended_except_update);

            fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                self.inner.sync_events(outbound)
            }
        }
    };
}
for_each_unary_rpc!(impl_intercepting_client);

fn setup(
    cx: &mut TestAppContext,
) -> (
    Arc<tokio::runtime::Runtime>,
    Entity<DesktopSession>,
    Arc<UpdateControl>,
    AkortStore,
) {
    let rt = test_runtime();
    let control = Arc::new(UpdateControl::default());
    let (store, shadow, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow)
            .await
            .expect("shadow backend connects");
        let client: Arc<dyn AkortClient> = Arc::new(InterceptingClient {
            inner: connected.client,
            control: control.clone(),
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
    session.update(cx, |s, _| s.detach_store_feed());
    control.calls.store(0, Ordering::SeqCst);
    (rt, session, control, store)
}

#[gpui::test]
fn two_signals_during_one_read_cause_one_more_read(cx: &mut TestAppContext) {
    let (rt, session, control, store) = setup(cx);
    let (tx, rx) = oneshot::channel();
    control.held.lock().push_back(rx);

    session.update(cx, |s, cx| {
        s.refresh_update_status(cx);
    });
    wait_until(cx, &rt, &session, |_| {
        control.calls.load(Ordering::SeqCst) == 1
    });

    session.update(cx, |s, cx| {
        s.publish_edit_for_test(|next| next.update_status_invalidations = 1, cx);
        s.publish_edit_for_test(|next| next.update_status_invalidations = 2, cx);
    });
    assert_eq!(control.calls.load(Ordering::SeqCst), 1);

    let _ = tx.send(());
    wait_until(cx, &rt, &session, |s| {
        control.calls.load(Ordering::SeqCst) == 2 && !s.center.update_refresh.in_flight
    });
    cx.run_until_parked();
    assert_eq!(control.calls.load(Ordering::SeqCst), 2);
    store.close();
}

#[gpui::test]
fn reconnect_causes_one_read(cx: &mut TestAppContext) {
    let (rt, session, control, store) = setup(cx);

    session.update(cx, |s, cx| {
        s.publish_edit_for_test(
            |next| next.connection = ConnectionState::Reconnecting { attempt: 1 },
            cx,
        );
    });
    cx.run_until_parked();
    assert_eq!(control.calls.load(Ordering::SeqCst), 0);

    session.update(cx, |s, cx| {
        s.publish_edit_for_test(|next| next.connection = ConnectionState::Live, cx);
    });
    wait_until(cx, &rt, &session, |s| {
        control.calls.load(Ordering::SeqCst) == 1 && !s.center.update_refresh.in_flight
    });

    session.update(cx, |s, cx| {
        s.publish_edit_for_test(|_| {}, cx);
    });
    cx.run_until_parked();
    assert_eq!(control.calls.load(Ordering::SeqCst), 1);
    store.close();
}

#[gpui::test]
fn paired_device_refusal_is_not_a_failure(cx: &mut TestAppContext) {
    let (rt, session, control, store) = setup(cx);
    *control.next_error.lock() = Some(ClientError::Unauthorized("owner only".into()));

    session.update(cx, |s, cx| s.refresh_update_status(cx));
    wait_until(cx, &rt, &session, |s| s.update_status_unavailable());
    session.read_with(cx, |s, _| {
        assert!(s.update_status_unavailable());
        assert_eq!(s.last_error, None);
        assert!(s.center.log.is_empty());
        assert!(s.toasts.is_empty());
    });
    store.close();
}

#[gpui::test]
fn staging_phase_polls_once_a_second_until_phase_leaves_staging(cx: &mut TestAppContext) {
    let (rt, session, control, store) = setup(cx);
    *control.next_phase.lock() = Some(v1::UpdatePhase::Staging);

    session.update(cx, |s, cx| {
        s.publish_edit_for_test(
            |next| {
                next.update_status = Some(Arc::new(v1::UpdateStatus {
                    phase: Some(v1::UpdatePhase::Staging as i32),
                    ..Default::default()
                }));
            },
            cx,
        );
    });
    assert!(session.read_with(cx, |s, _| s.center.update_refresh.staging_poll_active));

    cx.background_executor.advance_clock(Duration::from_secs(1));
    wait_until(cx, &rt, &session, |_| {
        control.calls.load(Ordering::SeqCst) >= 1
    });

    *control.next_phase.lock() = Some(v1::UpdatePhase::Staged);
    session.update(cx, |s, cx| {
        s.publish_edit_for_test(
            |next| {
                next.update_status = Some(Arc::new(v1::UpdateStatus {
                    phase: Some(v1::UpdatePhase::Staged as i32),
                    ..Default::default()
                }));
            },
            cx,
        );
    });
    assert!(!session.read_with(cx, |s, _| s.center.update_refresh.staging_poll_active));
    store.close();
}
