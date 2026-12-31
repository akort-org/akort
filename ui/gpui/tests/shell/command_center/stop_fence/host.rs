//! The shadow host, which notes every stop it gets and can refuse them because of newer work.

use std::sync::Arc;

use akort_client::{AkortClient, AkortStore, Inbound, MemoryDeviceStorage, Rpc, v1};
use akort_client_core::{for_each_extended_unary_rpc, for_each_unary_rpc};
use akort_gpui::session::{DesktopSession, bootstrap_store};
use parking_lot::Mutex;
use tokio_stream::wrappers::ReceiverStream;

/// One stop as the host got it: its method, whom it stops, and the revision it was sent for.
pub(super) type Sent = (&'static str, String, u64);

#[derive(Default)]
pub(super) struct Stops {
    sent: Mutex<Vec<Sent>>,
    /// The revision a refusal names; `None` accepts.
    newer_work: Mutex<Option<u64>>,
}

impl Stops {
    pub(super) fn sent(&self) -> Vec<Sent> {
        self.sent.lock().clone()
    }

    pub(super) fn refuse_with(&self, revision: Option<u64>) {
        *self.newer_work.lock() = revision;
    }

    /// Notes the stop and answers it, unless the shadow host should.
    fn take(
        &self,
        method: &'static str,
        id: String,
        meta: Option<&v1::CommandMeta>,
    ) -> Option<v1::Receipt> {
        let meta = meta.cloned().unwrap_or_default();
        self.sent.lock().push((method, id, meta.expected_revision));
        let current = (*self.newer_work.lock())?;
        Some(v1::Receipt {
            client_request_id: meta.client_request_id,
            target: meta.target,
            phase: Some(v1::ReceiptPhase::Rejected as i32),
            revision: current,
            issue: Some(v1::Issue {
                code: Some(v1::IssueCode::RevisionConflict as i32),
                current_revision: Some(current),
                ..Default::default()
            }),
            ..Default::default()
        })
    }
}

struct StopHost {
    inner: Arc<dyn AkortClient>,
    stops: Arc<Stops>,
}

fn entity(meta: Option<&v1::CommandMeta>) -> String {
    let target = meta.and_then(|meta| meta.target.as_ref());
    target
        .and_then(|target| target.entity_id.clone())
        .unwrap_or_default()
}

fn scope(scope: Option<&v1::Ref>) -> String {
    scope.map(|scope| scope.id.clone()).unwrap_or_default()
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
        impl AkortClient for StopHost {
            $($(
                forward_unary!(@one $method, $req, $resp);
            )*)*

            for_each_extended_unary_rpc!(forward_extended);

            fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                self.inner.sync_events(outbound)
            }
        }
    };
    (@one stop_all, $req:ident, $resp:ident) => {
        fn stop_all(&self, request: v1::$req) -> Rpc<v1::$resp> {
            let id = scope(request.scope_ref.as_ref());
            match self.stops.take("stop_all", id, request.meta.as_ref()) {
                Some(refusal) => Box::pin(async move { Ok(refusal) }),
                None => self.inner.stop_all(request),
            }
        }
    };
    (@one stop_subtree, $req:ident, $resp:ident) => {
        fn stop_subtree(&self, request: v1::$req) -> Rpc<v1::$resp> {
            let id = scope(request.scope_ref.as_ref());
            match self.stops.take("stop_subtree", id, request.meta.as_ref()) {
                Some(refusal) => Box::pin(async move { Ok(refusal) }),
                None => self.inner.stop_subtree(request),
            }
        }
    };
    (@one stop_agent, $req:ident, $resp:ident) => {
        fn stop_agent(&self, request: v1::$req) -> Rpc<v1::$resp> {
            let id = entity(request.meta.as_ref());
            match self.stops.take("stop_agent", id, request.meta.as_ref()) {
                Some(refusal) => Box::pin(async move { Ok(refusal) }),
                None => self.inner.stop_agent(request),
            }
        }
    };
    (@one $method:ident, $req:ident, $resp:ident) => {
        fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
            self.inner.$method(request)
        }
    };
}
for_each_unary_rpc!(forward_unary);

/// Puts a host that notes stops between `session` and its shadow host, over a store of its own.
pub(super) fn note_stops(session: &mut DesktopSession) -> Arc<Stops> {
    let stops = Arc::new(Stops::default());
    let client = Arc::new(StopHost {
        inner: session.store.client(),
        stops: stops.clone(),
    });
    let scope = session.store.scope().clone();
    let store = AkortStore::with_storage(client, scope, Arc::new(MemoryDeviceStorage::new()));
    let rt = session.rt.clone();
    rt.block_on(bootstrap_store(&store)).expect("bootstraps");
    session.detach_store_feed();
    session.store = store;
    stops
}
