//! A live session over the in-memory host, whose answers about sign-ins a test scripts.

use std::any::Any;
use std::collections::VecDeque;
use std::sync::Arc;

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{
    AkortClient, AkortStore, BackendMode, ClientError, DeviceScope, Inbound, Rpc, StoreSnapshot,
    connect,
};
use akort_client_core::{for_each_extended_unary_rpc, for_each_unary_rpc};
use gpui::{AppContext as _, Entity, TestAppContext};
use parking_lot::Mutex;
use tokio::sync::oneshot;
use tokio_stream::wrappers::ReceiverStream;

use crate::session::{DesktopSession, NamedSignInPhase, bootstrap_store};
use crate::test_support::wait_until;
use crate::v1;

/// How the host settles a command: the phase of its receipt, and its issue.
pub(super) type Ended = (v1::ReceiptPhase, Option<v1::IssueCode>);

pub(super) const OPENED: Ended = (v1::ReceiptPhase::Accepted, None);

pub(super) fn refused(code: v1::IssueCode) -> Ended {
    (v1::ReceiptPhase::Rejected, Some(code))
}

fn receipt(request_id: &str, (phase, code): Ended) -> v1::Receipt {
    v1::Receipt {
        client_request_id: request_id.to_owned(),
        phase: Some(phase as i32),
        issue: code.map(|code| v1::Issue {
            code: Some(code as i32),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// What the host says about a running sign-in: its state and its link.
pub(super) type Told = Result<(v1::AccountLoginState, String), ClientError>;

#[derive(Default)]
pub(super) struct Host {
    /// Answers about a running sign-in; without one it is still starting.
    pub(super) told: Mutex<VecDeque<Told>>,
    /// The codes of those calls; `None` only asks.
    pub(super) codes: Mutex<Vec<Option<String>>>,
    /// Answers to the next sign-ins; without one the demo host answers.
    pub(super) answers: Mutex<VecDeque<Ended>>,
    /// The next sign-in's answer waits until the sender is used.
    held_answer: Mutex<Option<oneshot::Receiver<()>>>,
    /// Request ids of the sign-ins asked for.
    asked: Mutex<Vec<String>>,
    /// The `login_blocker` of every provider.
    pub(super) blocker: Mutex<&'static str>,
    pub(super) listing_fails: Mutex<bool>,
    /// The next listing waits until the sender is used.
    held: Mutex<Option<oneshot::Receiver<()>>>,
    pub(super) listings: Mutex<usize>,
    /// Receipt of an earlier command, for the next query that names it.
    late: Mutex<Option<v1::Receipt>>,
}

fn as_answer<R: Send + 'static>(value: impl Any) -> Option<R> {
    let value: Box<dyn Any> = Box::new(value);
    value.downcast().ok().map(|value| *value)
}

impl Host {
    fn answer<R: Send + 'static>(
        self: &Arc<Self>,
        request: &dyn Any,
        ask: impl FnOnce() -> Rpc<R>,
    ) -> Rpc<R> {
        if let Some(call) = request.downcast_ref::<v1::ContinueAccountLoginRequest>() {
            assert_eq!(Some(&call.client_request_id), self.asked.lock().last());
            self.codes.lock().push(call.code.clone());
            let told = self.told.lock().pop_front();
            let told = told.unwrap_or(Ok((v1::AccountLoginState::Starting, String::new())));
            let told = told.map(|(state, sign_in_url)| v1::ContinueAccountLoginResponse {
                state: Some(state as i32),
                sign_in_url,
            });
            return Box::pin(async { told.map(|told| as_answer(told).expect("a state")) });
        }
        if let Some(query) = request.downcast_ref::<v1::ReceiptQuery>() {
            let asked = |late: &mut v1::Receipt| late.client_request_id == query.client_request_id;
            if let Some(late) = self.late.lock().take_if(asked) {
                let lookup = Some(v1::receipt_lookup::Lookup::Receipt(late));
                let found = as_answer(v1::ReceiptLookup { lookup }).expect("a receipt lookup");
                return Box::pin(async { Ok(found) });
            }
        }
        if let Some(sign_in) = request.downcast_ref::<v1::LaunchLocalAccountLoginRequest>() {
            let meta = sign_in.meta.as_ref().expect("a bound command");
            self.asked.lock().push(meta.client_request_id.clone());
            if let Some(settled) = self.answers.lock().pop_front() {
                let answer = as_answer(receipt(&meta.client_request_id, settled)).expect("receipt");
                let held = self.held_answer.lock().take();
                return Box::pin(async move {
                    if let Some(held) = held {
                        held.await.expect("the test lets the answer go");
                    }
                    Ok(answer)
                });
            }
        }
        if !request.is::<v1::ListAccountSourcesRequest>() {
            return ask();
        }
        *self.listings.lock() += 1;
        if *self.listing_fails.lock() {
            return Box::pin(async { Err(ClientError::Transport("host down".into())) });
        }
        let (held, blocker, listed) = (self.held.lock().take(), *self.blocker.lock(), ask());
        Box::pin(async move {
            if let Some(held) = held {
                held.await.expect("the test lets the listing go");
            }
            let mut page = listed.await?;
            let listed: &mut dyn Any = &mut page;
            let listed: &mut v1::ListAccountSourcesResponse =
                listed.downcast_mut().expect("a listing");
            for provider in &mut listed.providers {
                provider.login_blocker = blocker.to_owned();
            }
            Ok(page)
        })
    }
}

struct ScriptedClient {
    inner: Arc<dyn AkortClient>,
    host: Arc<Host>,
}

macro_rules! impl_extended {
    ($( $module:ident :: $client:ident { $( $method:ident => $rpc:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        $($(
            fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                let asked = request.clone();
                self.host.answer(&asked, || self.inner.$method(request))
            }
        )*)*
    };
}

macro_rules! impl_scripted_client {
    ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        impl AkortClient for ScriptedClient {
            $($(
                fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                    let asked = request.clone();
                    self.host.answer(&asked, || self.inner.$method(request))
                }
            )*)*

            for_each_extended_unary_rpc!(impl_extended);

            fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                self.inner.sync_events(outbound)
            }
        }
    };
}
for_each_unary_rpc!(impl_scripted_client);

pub(super) struct Page {
    pub(super) host: Arc<Host>,
    pub(super) session: Entity<DesktopSession>,
    store: AkortStore,
    rt: Arc<tokio::runtime::Runtime>,
}

impl Page {
    pub(super) fn open(cx: &mut TestAppContext) -> Self {
        // Single-threaded: GPUI's test scheduler rejects wakes from other threads.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let rt = Arc::new(rt);
        let host = Arc::new(Host::default());
        let (store, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let client = ScriptedClient {
                inner: connected.client,
                host: host.clone(),
            };
            let scope = DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-local".to_owned(),
            };
            let store = AkortStore::new(Arc::new(client), scope);
            let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
            (store, mission_id)
        });
        let session = cx.new(|cx| {
            DesktopSession::new(
                rt.clone(),
                store.clone(),
                None,
                "test",
                mission_id,
                false,
                cx,
            )
        });
        let page = Self {
            host,
            session,
            store,
            rt,
        };
        page.until(cx, |s| !s.snapshot.provider_listing.providers().is_empty());
        page.settle(cx);
        page
    }

    pub(super) fn until(&self, cx: &mut TestAppContext, pred: impl Fn(&DesktopSession) -> bool) {
        wait_until(cx, &self.rt, &self.session, pred);
    }

    /// Lets every request made so far finish and its answer reach the session.
    pub(super) fn settle(&self, cx: &mut TestAppContext) {
        for _ in 0..4 {
            self.rt.block_on(async {
                for _ in 0..50 {
                    tokio::task::yield_now().await;
                }
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            });
            cx.run_until_parked();
        }
    }

    pub(super) fn start(&self, cx: &mut TestAppContext, provider: &str, answer: Ended) {
        self.host.answers.lock().push_back(answer);
        self.session.update(cx, |s, cx| {
            s.start_named_sign_in(provider, "Work", cx);
        });
    }

    pub(super) fn hold_answer(&self, held: oneshot::Receiver<()>) {
        *self.host.held_answer.lock() = Some(held);
    }

    /// Starts a sign-in whose answer waits for the sender.
    pub(super) fn start_held(
        &self,
        cx: &mut TestAppContext,
        provider: &str,
        answer: Ended,
    ) -> oneshot::Sender<()> {
        let (release, held) = oneshot::channel();
        self.hold_answer(held);
        self.start(cx, provider, answer);
        self.settle(cx);
        release
    }

    /// The request id of the sign-in the host was asked for as the `index`th.
    pub(super) fn request_id(&self, index: usize) -> String {
        self.host.asked.lock()[index].clone()
    }

    /// The host settles the sign-in it was asked for as the `index`th.
    pub(super) fn end(&self, cx: &mut TestAppContext, index: usize, settled: Ended) {
        let late = receipt(&self.host.asked.lock()[index], settled);
        self.deliver(cx, late);
    }

    /// The store asks for the receipt of the command that `late` settles, and gets it.
    pub(super) fn deliver(&self, cx: &mut TestAppContext, late: v1::Receipt) {
        let request_id = late.client_request_id.clone();
        *self.host.late.lock() = Some(late);
        self.rt
            .block_on(self.store.reconcile_request(&request_id))
            .expect("settled");
        cx.run_until_parked();
    }

    pub(super) fn hold_listing(&self) -> oneshot::Sender<()> {
        let (release, held) = oneshot::channel();
        *self.host.held.lock() = Some(held);
        release
    }

    pub(super) fn listings(&self) -> usize {
        *self.host.listings.lock()
    }

    pub(super) fn phase(&self, cx: &TestAppContext) -> NamedSignInPhase {
        self.session.read_with(cx, |s, _| {
            let [sign_in] = s.named_sign_ins() else {
                panic!("one sign-in, not {:?}", s.named_sign_ins());
            };
            s.named_sign_in_phase(sign_in)
        })
    }

    /// Changes what the session sees; it stops following the store.
    pub(super) fn edit(&self, cx: &mut TestAppContext, edit: impl FnOnce(&mut StoreSnapshot)) {
        self.session.update(cx, |s, _| s.detach_store_feed());
        self.session
            .update(cx, |s, cx| s.publish_edit_for_test(edit, cx));
    }
}
