//! Intercepting client for `sites.rs` so tests prove calls reached the client and can inject host failures.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{
    AkortClient, AkortStore, BackendMode, ClientError, DeviceScope, Inbound, Rpc, connect,
};
use akort_client_core::{for_each_extended_unary_rpc, for_each_unary_rpc};
use gpui::{AppContext as _, Entity, TestAppContext};
use parking_lot::Mutex;
use tokio::runtime::Runtime;
use tokio::sync::oneshot;
use tokio_stream::wrappers::ReceiverStream;

use crate::session::{DesktopSession, bootstrap_store};
use crate::test_support::test_runtime;
use crate::v1;

pub(super) type ScheduleReply =
    oneshot::Receiver<Result<v1::ListScheduledTasksResponse, ClientError>>;

#[derive(Default)]
pub(super) struct SiteFaults {
    pub(super) stage_calls: AtomicUsize,
    pub(super) edit_queue_calls: AtomicUsize,
    pub(super) guide_calls: AtomicUsize,
    pub(super) refuse_edit_queue: AtomicBool,
    pub(super) fail_guide: AtomicBool,
    pub(super) schedule_replies: Mutex<VecDeque<ScheduleReply>>,
}

struct InterceptingClient {
    inner: Arc<dyn AkortClient>,
    faults: Arc<SiteFaults>,
}

macro_rules! forward_extended {
    ($( $module:ident :: $client:ident { $( $method:ident => $rpc:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        $($(
            forward!($method, $req, $resp);
        )*)*
    };
}

macro_rules! forward {
    (stage_batch, $req:ident, $resp:ident) => {
        fn stage_batch(&self, request: v1::$req) -> Rpc<v1::$resp> {
            self.faults.stage_calls.fetch_add(1, Ordering::SeqCst);
            self.inner.stage_batch(request)
        }
    };
    (edit_queue, $req:ident, $resp:ident) => {
        fn edit_queue(&self, request: v1::$req) -> Rpc<v1::$resp> {
            self.faults.edit_queue_calls.fetch_add(1, Ordering::SeqCst);
            if self.faults.refuse_edit_queue.load(Ordering::SeqCst) {
                let id = request
                    .meta
                    .as_ref()
                    .map(|m| m.client_request_id.clone())
                    .unwrap_or_default();
                return Box::pin(async move {
                    Ok(v1::Receipt {
                        client_request_id: id,
                        phase: Some(v1::ReceiptPhase::Rejected as i32),
                        issue: Some(v1::Issue {
                            code: Some(v1::IssueCode::InvalidArgument as i32),
                            ..Default::default()
                        }),
                        ..Default::default()
                    })
                });
            }
            self.inner.edit_queue(request)
        }
    };
    (list_review_guide, $req:ident, $resp:ident) => {
        fn list_review_guide(&self, request: v1::$req) -> Rpc<v1::$resp> {
            self.faults.guide_calls.fetch_add(1, Ordering::SeqCst);
            if self.faults.fail_guide.load(Ordering::SeqCst) {
                return Box::pin(async { Err(ClientError::Transport("offline".into())) });
            }
            self.inner.list_review_guide(request)
        }
    };
    (list_scheduled_tasks, $req:ident, $resp:ident) => {
        fn list_scheduled_tasks(&self, request: v1::$req) -> Rpc<v1::$resp> {
            if let Some(rx) = self.faults.schedule_replies.lock().pop_front() {
                return Box::pin(async move {
                    rx.await
                        .unwrap_or_else(|_| Err(ClientError::Transport("dropped".into())))
                });
            }
            self.inner.list_scheduled_tasks(request)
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

pub(super) struct InterceptedSession {
    /// Runs store sync independently from `session_rt` so tests can advance the store before a spawned session task polls.
    pub(super) sync_rt: Arc<Runtime>,
    pub(super) session_rt: Arc<Runtime>,
    pub(super) store: AkortStore,
    pub(super) faults: Arc<SiteFaults>,
    pub(super) session: Entity<DesktopSession>,
}

pub(super) fn intercepted_session(cx: &mut TestAppContext) -> InterceptedSession {
    let sync_rt = test_runtime();
    let session_rt = test_runtime();
    let faults = Arc::new(SiteFaults::default());
    let (store, shadow, mission_id) = sync_rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let client: Arc<dyn AkortClient> = Arc::new(InterceptingClient {
            inner: connected.client,
            faults: faults.clone(),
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
            session_rt.clone(),
            store.clone(),
            shadow,
            "intercepted",
            mission_id,
            false,
            cx,
        )
    });
    InterceptedSession {
        sync_rt,
        session_rt,
        store,
        faults,
        session,
    }
}
