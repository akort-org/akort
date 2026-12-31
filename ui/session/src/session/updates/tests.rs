use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{
    AkortClient, AkortStore, BackendMode, ClientError, ConnectionState, DeviceScope, Inbound, Rpc,
    StoreSnapshot, connect,
};
use akort_client_core::{for_each_extended_unary_rpc, for_each_unary_rpc};
use gpui::{AppContext as _, Entity, TestAppContext};
use parking_lot::Mutex;
use tokio::sync::oneshot;
use tokio_stream::wrappers::ReceiverStream;

use crate::session::{DesktopSession, bootstrap_store};
use crate::test_support::test_runtime;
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

macro_rules! forward_extended {
    ($( $module:ident :: $client:ident { $( $method:ident => $rpc:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        $($(
            forward!($method, $req, $resp);
        )*)*
    };
}

macro_rules! forward {
    (get_update_status, $req:ident, $resp:ident) => {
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
    ($method:ident, $req:ident, $resp:ident) => {
        fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
            self.inner.$method(request)
        }
    };
}

macro_rules! impl_intercepting_client {
    ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        impl AkortClient for InterceptingClient {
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
    settle(cx, &rt);
    control.calls.store(0, Ordering::SeqCst);
    (rt, session, control, store)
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

/// Lets one second pass, in which exactly `reads` reads start, all of them at its end.
fn pass_second(
    cx: &mut TestAppContext,
    rt: &tokio::runtime::Runtime,
    control: &UpdateControl,
    reads: usize,
) {
    let before = control.calls();
    cx.background_executor
        .advance_clock(Duration::from_millis(999));
    settle(cx, rt);
    assert_eq!(control.calls(), before, "a read before the second was over");
    cx.background_executor
        .advance_clock(Duration::from_millis(1));
    settle(cx, rt);
    assert_eq!(control.calls(), before + reads);
}

fn hold_next_read(control: &UpdateControl) -> oneshot::Sender<()> {
    let (release, held) = oneshot::channel();
    control.held.lock().push_back(held);
    release
}

impl UpdateControl {
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

fn publish(
    cx: &mut TestAppContext,
    session: &Entity<DesktopSession>,
    edit: impl FnOnce(&mut StoreSnapshot),
) {
    session.update(cx, |s, cx| s.publish_edit_for_test(edit, cx));
}

/// Reads the phase `Staging` from the host once, so that the poll runs, and counts from there.
fn start_staging(
    cx: &mut TestAppContext,
    rt: &tokio::runtime::Runtime,
    session: &Entity<DesktopSession>,
    control: &UpdateControl,
) {
    *control.next_phase.lock() = Some(v1::UpdatePhase::Staging);
    session.update(cx, |s, cx| s.refresh_update_status(cx));
    settle(cx, rt);
    let phase = session.read_with(cx, |s, _| s.update_phase());
    assert_eq!(phase, Some(v1::UpdatePhase::Staging));
    assert_eq!(control.calls(), 1);
    control.calls.store(0, Ordering::SeqCst);
}

#[gpui::test]
fn two_signals_during_one_read_cause_one_more_read(cx: &mut TestAppContext) {
    let (rt, session, control, store) = setup(cx);
    let release = hold_next_read(&control);
    session.update(cx, |s, cx| s.refresh_update_status(cx));
    settle(cx, &rt);
    assert_eq!(control.calls(), 1);

    publish(cx, &session, |next| next.update_status_invalidations += 1);
    publish(cx, &session, |next| next.update_status_invalidations += 1);
    settle(cx, &rt);
    assert_eq!(control.calls(), 1);

    release.send(()).unwrap();
    settle(cx, &rt);
    assert_eq!(control.calls(), 2);
    store.close();
}

#[gpui::test]
fn a_reconnect_that_arrives_as_one_live_snapshot_causes_one_read(cx: &mut TestAppContext) {
    let (rt, session, control, store) = setup(cx);
    publish(cx, &session, |next| {
        assert_eq!(next.connection, ConnectionState::Live);
        next.live_connections += 1;
    });
    settle(cx, &rt);
    assert_eq!(control.calls(), 1);

    publish(cx, &session, |_| {});
    settle(cx, &rt);
    assert_eq!(control.calls(), 1);
    store.close();
}

#[gpui::test]
fn a_connection_that_is_gone_again_is_read_once_the_next_one_is_live(cx: &mut TestAppContext) {
    let (rt, session, control, store) = setup(cx);
    publish(cx, &session, |next| {
        next.connection = ConnectionState::Reconnecting { attempt: 1 };
        next.live_connections += 1;
        next.update_status_invalidations += 1;
    });
    settle(cx, &rt);
    assert_eq!(control.calls(), 0);

    publish(cx, &session, |next| {
        next.connection = ConnectionState::Live;
        next.live_connections += 1;
    });
    settle(cx, &rt);
    assert_eq!(control.calls(), 1);
    store.close();
}

#[gpui::test]
fn a_reconnect_during_a_read_causes_one_more_read(cx: &mut TestAppContext) {
    let (rt, session, control, store) = setup(cx);
    let release = hold_next_read(&control);
    session.update(cx, |s, cx| s.refresh_update_status(cx));
    publish(cx, &session, |next| next.live_connections += 1);
    settle(cx, &rt);
    assert_eq!(control.calls(), 1);

    release.send(()).unwrap();
    settle(cx, &rt);
    assert_eq!(control.calls(), 2);
    store.close();
}

#[gpui::test]
fn paired_device_refusal_is_not_a_failure(cx: &mut TestAppContext) {
    let (rt, session, control, store) = setup(cx);
    *control.next_error.lock() = Some(ClientError::OwnerOnly("denied".into()));

    session.update(cx, |s, cx| s.refresh_update_status(cx));
    settle(cx, &rt);
    session.read_with(cx, |s, _| {
        assert!(s.update_status_unavailable());
        assert_eq!(s.last_error, None);
        assert!(s.center.log.is_empty());
        assert!(s.toasts.is_empty());
    });

    publish(cx, &session, |next| next.update_status_invalidations += 1);
    settle(cx, &rt);
    assert_eq!(control.calls(), 1);
    store.close();
}

#[gpui::test]
fn a_revoked_owner_credential_is_a_failure(cx: &mut TestAppContext) {
    let (rt, session, control, store) = setup(cx);
    *control.next_error.lock() = Some(ClientError::Unauthorized("device revoked".into()));

    session.update(cx, |s, cx| s.refresh_update_status(cx));
    settle(cx, &rt);
    session.read_with(cx, |s, _| {
        assert!(!s.update_status_unavailable());
        let shown = s.last_error.as_deref().expect("shown");
        assert!(shown.contains("device revoked"), "{shown}");
        assert_eq!(s.center.log.len(), 1);
        assert!(s.toasts.is_empty());
    });
    assert_eq!(control.calls(), 1);
    store.close();
}

#[gpui::test]
fn a_refusal_from_before_a_reconnect_does_not_stop_the_read_after_it(cx: &mut TestAppContext) {
    let (rt, session, control, store) = setup(cx);
    *control.next_error.lock() = Some(ClientError::OwnerOnly("denied".into()));
    let release = hold_next_read(&control);
    session.update(cx, |s, cx| s.refresh_update_status(cx));
    settle(cx, &rt);
    assert_eq!(control.calls(), 1);

    *control.next_error.lock() = None;
    publish(cx, &session, |next| next.live_connections += 1);
    release.send(()).unwrap();
    settle(cx, &rt);
    assert_eq!(control.calls(), 2);
    session.read_with(cx, |s, _| {
        assert!(!s.update_status_unavailable());
        assert!(s.update_status().is_some());
        assert_eq!(s.last_error, None);
    });
    store.close();
}

#[gpui::test]
fn staging_polls_once_a_second_and_never_queues_behind_a_read(cx: &mut TestAppContext) {
    let (rt, session, control, store) = setup(cx);
    start_staging(cx, &rt, &session, &control);
    for _ in 0..3 {
        pass_second(cx, &rt, &control, 1);
    }

    let release = hold_next_read(&control);
    pass_second(cx, &rt, &control, 1);
    pass_second(cx, &rt, &control, 0);
    pass_second(cx, &rt, &control, 0);
    release.send(()).unwrap();
    settle(cx, &rt);
    assert_eq!(control.calls(), 4, "a skipped tick asks for no read");
    pass_second(cx, &rt, &control, 1);
    store.close();
}

#[gpui::test]
fn the_poll_ends_with_the_staging_phase(cx: &mut TestAppContext) {
    let (rt, session, control, store) = setup(cx);
    start_staging(cx, &rt, &session, &control);

    *control.next_phase.lock() = Some(v1::UpdatePhase::Staged);
    pass_second(cx, &rt, &control, 1);
    for _ in 0..3 {
        pass_second(cx, &rt, &control, 0);
    }
    store.close();
}

#[gpui::test]
fn the_poll_pauses_while_disconnected(cx: &mut TestAppContext) {
    let (rt, session, control, store) = setup(cx);
    start_staging(cx, &rt, &session, &control);
    let lose = |next: &mut StoreSnapshot| {
        next.connection = ConnectionState::Reconnecting { attempt: 1 };
    };
    let restore = |next: &mut StoreSnapshot| {
        next.connection = ConnectionState::Live;
        next.live_connections += 1;
    };

    publish(cx, &session, lose);
    for _ in 0..3 {
        pass_second(cx, &rt, &control, 0);
    }

    publish(cx, &session, restore);
    settle(cx, &rt);
    assert_eq!(control.calls(), 1);
    pass_second(cx, &rt, &control, 1);

    publish(cx, &session, lose);
    publish(cx, &session, restore);
    settle(cx, &rt);
    assert_eq!(control.calls(), 3);
    pass_second(cx, &rt, &control, 1);
    store.close();
}

#[gpui::test]
fn the_poll_ends_with_the_session(cx: &mut TestAppContext) {
    let (rt, session, control, store) = setup(cx);
    start_staging(cx, &rt, &session, &control);
    let release = hold_next_read(&control);
    pass_second(cx, &rt, &control, 1);

    let weak = session.downgrade();
    drop(session);
    settle(cx, &rt);
    assert!(weak.upgrade().is_none(), "nothing else holds the session");
    release.send(()).unwrap();
    for _ in 0..3 {
        pass_second(cx, &rt, &control, 0);
    }
    store.close();
}

#[gpui::test]
fn a_read_that_changes_nothing_keeps_other_errors_and_does_not_notify(cx: &mut TestAppContext) {
    let (rt, session, control, store) = setup(cx);
    session.update(cx, |s, cx| s.refresh_update_status(cx));
    settle(cx, &rt);
    session.update(cx, |s, _| {
        s.set_last_error_for_test(Some("send: offline".into()));
    });
    let notified = Arc::new(AtomicUsize::new(0));
    let seen = notified.clone();
    let _watch = cx.update(|cx| {
        cx.observe(&session, move |_, _| {
            seen.fetch_add(1, Ordering::SeqCst);
        })
    });

    session.update(cx, |s, cx| s.refresh_update_status(cx));
    settle(cx, &rt);
    assert_eq!(control.calls(), 2);
    assert_eq!(notified.load(Ordering::SeqCst), 0);
    let shown = session.read_with(cx, |s, _| s.last_error.clone());
    assert_eq!(shown.as_deref(), Some("send: offline"));
    store.close();
}

#[gpui::test]
fn a_read_clears_the_error_of_the_read_before(cx: &mut TestAppContext) {
    let (rt, session, control, store) = setup(cx);
    *control.next_error.lock() = Some(ClientError::Transport("offline".into()));
    session.update(cx, |s, cx| s.refresh_update_status(cx));
    settle(cx, &rt);
    session.read_with(cx, |s, _| {
        assert!(s.last_error.is_some());
        assert_eq!(s.center.log.len(), 1);
    });

    *control.next_error.lock() = None;
    session.update(cx, |s, cx| s.refresh_update_status(cx));
    settle(cx, &rt);
    assert_eq!(session.read_with(cx, |s, _| s.last_error.clone()), None);
    store.close();
}
