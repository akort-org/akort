//! A live session over the in-memory host, whose searches for logins a test scripts.

use std::any::Any;
use std::collections::VecDeque;
use std::sync::Arc;

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{
    AkortClient, AkortStore, BackendMode, ClientError, DeviceScope, Inbound, Rpc, connect, v1,
};
use akort_client_core::{for_each_extended_unary_rpc, for_each_unary_rpc};
use akort_ui_session::session::{DesktopSession, ManagementView, OnboardingStep, bootstrap_store};
use gpui::{AppContext as _, Context, Entity, TestAppContext};
use parking_lot::Mutex;
use tokio_stream::wrappers::ReceiverStream;

use super::copy::StepView;
use super::state::{check_again, step_view};

pub(super) enum Answer {
    Scan(v1::LocalLoginScan),
    /// The host lists its providers but did not search.
    NoScan,
    /// The host lists no providers and did not search.
    Empty,
    Denied,
    Down,
}

#[derive(Default)]
pub(super) struct Host {
    /// Answers to the next searches; without one the demo host answers.
    pub(super) answers: Mutex<VecDeque<Answer>>,
    pub(super) searches: Mutex<usize>,
    /// Lists these providers instead of the demo's.
    pub(super) providers: Mutex<Option<Vec<v1::ProviderDescriptor>>>,
}

impl Host {
    fn answer<R: Send + 'static>(
        self: &Arc<Self>,
        request: &dyn Any,
        ask: impl FnOnce() -> Rpc<R>,
    ) -> Rpc<R> {
        let Some(list) = request.downcast_ref::<v1::ListAccountSourcesRequest>() else {
            return ask();
        };
        let mut answer = None;
        if list.scan_local_logins {
            *self.searches.lock() += 1;
            answer = self.answers.lock().pop_front();
        }
        let (listed, providers) = (ask(), self.providers.lock().clone());
        Box::pin(async move {
            let mut page = listed.await?;
            let any: &mut dyn Any = &mut page;
            let page_of: &mut v1::ListAccountSourcesResponse =
                any.downcast_mut().expect("a listing");
            if let Some(providers) = providers {
                page_of.providers = providers;
            }
            match answer {
                None => {}
                Some(Answer::Scan(scan)) => page_of.local_logins = Some(scan),
                Some(Answer::NoScan) => page_of.local_logins = None,
                Some(Answer::Empty) => {
                    page_of.providers.clear();
                    page_of.local_logins = None;
                }
                Some(Answer::Denied) => return Err(ClientError::Unauthorized("no".into())),
                Some(Answer::Down) => return Err(ClientError::Transport("host down".into())),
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
    rt: Arc<tokio::runtime::Runtime>,
}

impl Page {
    /// Step 01 is the page, but it is not drawn yet, so nothing was searched.
    pub(super) fn open(cx: &mut TestAppContext, host: Host) -> Self {
        // Single-threaded: GPUI's test scheduler rejects wakes from other threads.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        let rt = Arc::new(rt);
        let host = Arc::new(host);
        let (store, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let shadow = connected.shadow.as_ref().expect("the demo host");
            assert!(
                shadow.list_seeded_sources(false),
                "a first run has no accounts"
            );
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
        let session = cx
            .new(|cx| DesktopSession::new(rt.clone(), store, None, "test", mission_id, false, cx));
        let page = Self { host, session, rt };
        page.settle(cx);
        page.go(cx, Some(OnboardingStep::Connect));
        page
    }

    /// Opens a step of setup, or leaves setup.
    pub(super) fn go(&self, cx: &mut TestAppContext, step: Option<OnboardingStep>) {
        let view = step.map(ManagementView::Onboarding);
        self.update(cx, |s, cx| s.open_management(view, cx));
        cx.run_until_parked();
    }

    pub(super) fn answers(&self, answers: impl IntoIterator<Item = Answer>) {
        self.host.answers.lock().extend(answers);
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

    pub(super) fn update<R>(
        &self,
        cx: &mut TestAppContext,
        edit: impl FnOnce(&mut DesktopSession, &mut Context<DesktopSession>) -> R,
    ) -> R {
        self.session.update(cx, edit)
    }

    pub(super) fn view(&self, cx: &mut TestAppContext) -> StepView {
        self.update(cx, |s, cx| step_view(s, cx))
    }

    /// The step after its running search has ended.
    pub(super) fn searched(&self, cx: &mut TestAppContext) -> StepView {
        self.view(cx);
        self.settle(cx);
        self.view(cx)
    }

    pub(super) fn check_again(&self, cx: &mut TestAppContext) -> StepView {
        self.update(cx, |s, cx| check_again(s, cx));
        self.searched(cx)
    }
}
