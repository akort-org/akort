//! The in-memory host with import commits a test can hold or refuse.

use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{
    AkortClient, AkortStore, BackendMode, ClientError, DeviceScope, Inbound, Rpc, ScenarioInput,
    ShadowControls, connect,
};
use akort_client_core::{for_each_extended_unary_rpc, for_each_unary_rpc};
use gpui::{AppContext as _, Entity, TestAppContext};
use parking_lot::Mutex;
use tokio::sync::oneshot;
use tokio_stream::wrappers::ReceiverStream;

use crate::session::{DesktopSession, HistoryImportPhase, ToastKind, bootstrap_store};
use crate::test_support::{test_runtime, wait_until};
use crate::v1;

#[derive(Default)]
struct Script {
    /// Every stage, commit and cancel, as `stage <manifest id>`.
    calls: Mutex<Vec<String>>,
    /// The next commit of a manifest waits until the sender is used or dropped.
    held: Mutex<HashMap<String, oneshot::Receiver<()>>>,
    /// The next such call is refused.
    refused: Mutex<HashSet<String>>,
    projects_fail: Mutex<bool>,
}

#[derive(Default)]
struct Verdict {
    held: Option<oneshot::Receiver<()>>,
    refusal: Option<v1::Receipt>,
    is_down: bool,
}

impl Script {
    fn judge(&self, request: &dyn Any) -> Verdict {
        if request.is::<v1::ListProjectRecordsRequest>() {
            return Verdict {
                is_down: *self.projects_fail.lock(),
                ..Default::default()
            };
        }
        let (verb, manifest, meta) =
            if let Some(call) = request.downcast_ref::<v1::StageImportRequest>() {
                ("stage", &call.manifest_ref, &call.meta)
            } else if let Some(call) = request.downcast_ref::<v1::CommitImportRequest>() {
                ("commit", &call.manifest_ref, &call.meta)
            } else if let Some(call) = request.downcast_ref::<v1::CancelImportRequest>() {
                ("cancel", &call.manifest_ref, &call.meta)
            } else {
                return Verdict::default();
            };
        let id = &manifest.as_ref().expect("a manifest").id;
        let call = format!("{verb} {id}");
        let refusal = self.refused.lock().remove(&call).then(|| v1::Receipt {
            client_request_id: meta.as_ref().expect("meta").client_request_id.clone(),
            phase: Some(v1::ReceiptPhase::Rejected as i32),
            issue: Some(v1::Issue {
                code: Some(v1::IssueCode::GateBlocked as i32),
                ..Default::default()
            }),
            ..Default::default()
        });
        let held = self.held.lock().remove(&call);
        self.calls.lock().push(call);
        Verdict {
            held,
            refusal,
            is_down: false,
        }
    }
}

fn as_answer<R: 'static>(value: impl Any) -> Option<R> {
    let value: Box<dyn Any> = Box::new(value);
    value.downcast().ok().map(|value| *value)
}

struct ScriptedClient {
    inner: Arc<dyn AkortClient>,
    script: Arc<Script>,
}

impl ScriptedClient {
    fn answer<Q: Send + 'static, R: Send + 'static>(
        &self,
        request: Q,
        ask: impl FnOnce(&dyn AkortClient, Q) -> Rpc<R> + Send + 'static,
    ) -> Rpc<R> {
        let verdict = self.script.judge(&request);
        let inner = self.inner.clone();
        Box::pin(async move {
            if let Some(held) = verdict.held {
                // A dropped sender lets the call go as well.
                held.await.ok();
            }
            if verdict.is_down {
                return Err(ClientError::Transport("host down".into()));
            }
            match verdict.refusal {
                Some(refusal) => Ok(as_answer(refusal).expect("a receipt")),
                None => ask(inner.as_ref(), request).await,
            }
        })
    }
}

macro_rules! impl_extended {
    ($( $module:ident :: $client:ident { $( $method:ident => $rpc:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        $($(
            fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                self.answer(request, |inner, request| inner.$method(request))
            }
        )*)*
    };
}

macro_rules! impl_scripted_client {
    ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        impl AkortClient for ScriptedClient {
            $($(
                fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                    self.answer(request, |inner, request| inner.$method(request))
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

pub(super) struct Setup {
    pub(super) session: Entity<DesktopSession>,
    script: Arc<Script>,
    controls: ShadowControls,
    store: AkortStore,
    rt: Arc<tokio::runtime::Runtime>,
}

impl Setup {
    /// A session that lists the three demo histories, all previewed.
    pub(super) fn open(cx: &mut TestAppContext) -> Self {
        let rt = test_runtime();
        let script = Arc::new(Script::default());
        let (store, controls, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let client = ScriptedClient {
                inner: connected.client,
                script: script.clone(),
            };
            let scope = DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-local".to_owned(),
            };
            let store = AkortStore::new(Arc::new(client), scope);
            let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
            let controls = connected.shadow.expect("shadow controls");
            controls.seed_onboarding_imports();
            store.refresh_imports().await.expect("imports are listed");
            (store, controls, mission_id)
        });
        let session = cx.new(|cx| {
            let shadow = Some(controls.clone());
            DesktopSession::new(
                rt.clone(),
                store.clone(),
                shadow,
                "test",
                mission_id,
                false,
                cx,
            )
        });
        Self {
            session,
            script,
            controls,
            store,
            rt,
        }
    }

    /// Makes the host accept `path` as a plain folder.
    pub(super) fn seed_folder(&self, path: &str) {
        let source = ScenarioInput::SeedImportSource {
            kind: "dir".into(),
            path: path.into(),
            fingerprint: format!("fp-{path}"),
            title: String::new(),
            item_ids: Vec::new(),
        };
        self.rt
            .block_on(self.controls.inject(source))
            .expect("folder is seeded");
    }

    /// Cancels a manifest behind the session's back.
    pub(super) fn cancel_on_host(&self, id: &str) {
        let manifest_ref = self.manifest_ref(id);
        self.rt
            .block_on(self.store.cancel_import(manifest_ref))
            .expect("the host answers");
    }

    pub(super) fn hold_commit(&self, id: &str) -> oneshot::Sender<()> {
        let (release, held) = oneshot::channel();
        self.script.held.lock().insert(format!("commit {id}"), held);
        release
    }

    /// Refuses the next such call, for example `commit <manifest id>`.
    pub(super) fn refuse_next(&self, call: &str) {
        self.script.refused.lock().insert(call.to_owned());
    }

    pub(super) fn fail_project_reads(&self) {
        *self.script.projects_fail.lock() = true;
    }

    pub(super) fn calls(&self) -> Vec<String> {
        self.script.calls.lock().clone()
    }

    pub(super) fn count(&self, call: &str) -> usize {
        self.calls().iter().filter(|made| *made == call).count()
    }

    pub(super) fn manifest_ref(&self, id: &str) -> v1::Ref {
        let snapshot = self.store.snapshot();
        let manifest = snapshot.import_manifests.get(id).expect("a manifest");
        manifest.r#ref.clone().expect("a ref")
    }

    pub(super) fn until(&self, cx: &mut TestAppContext, pred: impl Fn(&DesktopSession) -> bool) {
        wait_until(cx, &self.rt, &self.session, pred);
    }

    /// Waits until no source is queued or running and the end of the run was handled.
    pub(super) fn finish(&self, cx: &mut TestAppContext) {
        self.until(cx, |s| !s.is_workspace_import_busy());
        self.settle(cx);
    }

    /// Lets every request made so far finish.
    pub(super) fn settle(&self, cx: &mut TestAppContext) {
        for _ in 0..20 {
            self.rt.block_on(async {
                for _ in 0..20 {
                    tokio::task::yield_now().await;
                }
            });
            cx.run_until_parked();
        }
    }

    pub(super) fn phases(&self, cx: &TestAppContext) -> Vec<(String, HistoryImportPhase)> {
        self.session.read_with(cx, |s, _| {
            let sources = s.history_import.sources().iter();
            sources.map(|s| (s.id.clone(), s.phase)).collect()
        })
    }

    pub(super) fn toasts(&self, cx: &TestAppContext, kind: ToastKind) -> Vec<String> {
        self.session.read_with(cx, |s, _| {
            let shown = s.toasts.iter().filter(|toast| toast.kind == kind);
            shown.map(|toast| toast.title.to_string()).collect()
        })
    }
}
