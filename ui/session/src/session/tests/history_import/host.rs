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
use tokio_stream::StreamExt as _;
use tokio_stream::wrappers::ReceiverStream;

use crate::session::{DesktopSession, HistoryImportPhase, ToastKind, bootstrap_store};
use crate::test_support::{test_runtime, wait_until};
use crate::v1;

struct PartialPlan {
    landed_path: String,
    source_ref: v1::Ref,
}

#[derive(Default)]
struct Script {
    /// Every preview, stage, commit and cancel, as `preview <path>` or `stage <manifest id>`.
    calls: Mutex<Vec<String>>,
    /// The next such call waits until the sender is used or dropped.
    held: Mutex<HashMap<String, oneshot::Receiver<()>>>,
    /// The next such call is refused.
    refused: Mutex<HashSet<String>>,
    /// Next commit fails midway while leaving the manifest Staged.
    partial_next: Mutex<Option<PartialPlan>>,
    /// Staged manifests whose commit failed midway; a cancel settles them as Committed with what landed.
    partial_staged: Mutex<HashMap<String, PartialPlan>>,
    /// Manifests settled as Committed by cancelling a partly written commit.
    settled_partial: Mutex<HashMap<String, String>>,
    projects_fail: Mutex<bool>,
    projects_end_early: Mutex<bool>,
    items_end_early: Mutex<bool>,
    /// The host makes these commits, and their answer is lost when the sender is used or dropped.
    lost: Mutex<HashMap<String, oneshot::Receiver<()>>>,
    /// Requests whose answer is lost on the event stream too, unless `stream_answers`.
    untold: Mutex<HashSet<String>>,
    stream_answers: Mutex<bool>,
    /// The next look for a receipt fails; the store follows a lost answer with one.
    receipt_is_lost: Mutex<bool>,
}

#[derive(Default)]
struct Verdict {
    held: Option<oneshot::Receiver<()>>,
    refusal: Option<v1::Receipt>,
    is_down: bool,
    is_cut_short: bool,
    lost: Option<oneshot::Receiver<()>>,
    settle_partial: Option<(String, PartialPlan)>,
}

impl Script {
    fn judge(&self, request: &dyn Any) -> Verdict {
        if request.is::<v1::ReceiptQuery>() {
            return Verdict {
                is_down: std::mem::take(&mut *self.receipt_is_lost.lock()),
                ..Default::default()
            };
        }
        if request.is::<v1::ListProjectRecordsRequest>() {
            return Verdict {
                is_down: *self.projects_fail.lock(),
                is_cut_short: *self.projects_end_early.lock(),
                ..Default::default()
            };
        }
        if request.is::<v1::ListImportItemsRequest>() {
            return Verdict {
                is_cut_short: *self.items_end_early.lock(),
                ..Default::default()
            };
        }
        let (verb, subject, meta) =
            if let Some(call) = request.downcast_ref::<v1::PreviewImportRequest>() {
                ("preview", &call.source_ref, &call.meta)
            } else if let Some(call) = request.downcast_ref::<v1::StageImportRequest>() {
                ("stage", &call.manifest_ref, &call.meta)
            } else if let Some(call) = request.downcast_ref::<v1::CommitImportRequest>() {
                ("commit", &call.manifest_ref, &call.meta)
            } else if let Some(call) = request.downcast_ref::<v1::CancelImportRequest>() {
                ("cancel", &call.manifest_ref, &call.meta)
            } else {
                return Verdict::default();
            };
        let id = &subject.as_ref().expect("a subject").id;
        let call = format!("{verb} {id}");
        let partial_refusal = if verb == "commit"
            && let Some(plan) = self.partial_next.lock().take()
        {
            self.partial_staged.lock().insert(id.clone(), plan);
            true
        } else {
            false
        };
        let mut refused = self.refused.lock();
        let is_refused =
            partial_refusal || refused.remove(&call) || refused.remove(&format!("{verb} *"));
        drop(refused);
        let settle_partial = if verb == "cancel" && !is_refused {
            self.partial_staged
                .lock()
                .remove(id)
                .map(|plan| (id.clone(), plan))
        } else {
            None
        };
        let refusal = is_refused.then(|| v1::Receipt {
            client_request_id: meta.as_ref().expect("meta").client_request_id.clone(),
            phase: Some(v1::ReceiptPhase::Rejected as i32),
            issue: Some(v1::Issue {
                code: Some(v1::IssueCode::GateBlocked as i32),
                ..Default::default()
            }),
            ..Default::default()
        });
        let held = self.held.lock().remove(&call);
        let mut lost_map = self.lost.lock();
        let lost = lost_map
            .remove(&call)
            .or_else(|| lost_map.remove(&format!("{verb} *")));
        drop(lost_map);
        if lost.is_some() && !*self.stream_answers.lock() {
            let id = &meta.as_ref().expect("meta").client_request_id;
            self.untold.lock().insert(id.clone());
        }
        self.calls.lock().push(call);
        Verdict {
            held,
            refusal,
            lost,
            settle_partial,
            ..Default::default()
        }
    }
}

impl Script {
    fn censor(&self, mut frame: v1::ServerFrame) -> v1::ServerFrame {
        if let Some(v1::server_frame::Frame::Delta(delta)) = &mut frame.frame
            && let Some(event) = &mut delta.event
            && let Some(v1::event::Change::Receipt(receipt)) = &event.change
            && self.untold.lock().contains(&receipt.client_request_id)
        {
            event.change = None;
        }
        frame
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
        let script = self.script.clone();
        Box::pin(async move {
            if let Some(held) = verdict.held {
                // A dropped sender lets the call go as well.
                held.await.ok();
            }
            if verdict.is_down {
                return Err(ClientError::Transport("host down".into()));
            }
            if let Some(refusal) = verdict.refusal {
                return Ok(as_answer(refusal).expect("a receipt"));
            }
            let mut answer = ask(inner.as_ref(), request).await?;
            if let Some((manifest_id, plan)) = verdict.settle_partial {
                land_one_thread(inner.clone(), plan.source_ref, &plan.landed_path).await;
                script
                    .settled_partial
                    .lock()
                    .insert(manifest_id, plan.landed_path);
            }
            if let Some(lost) = verdict.lost {
                lost.await.ok();
                *script.receipt_is_lost.lock() = true;
                return Err(ClientError::Transport("answer lost".into()));
            }
            let listed = &mut answer as &mut dyn Any;
            if let Some(list) = listed.downcast_mut::<v1::ListImportsResponse>() {
                let settled = script.settled_partial.lock();
                for manifest in &mut list.rows {
                    if manifest
                        .r#ref
                        .as_ref()
                        .is_some_and(|r| settled.contains_key(&r.id))
                    {
                        manifest.status = Some(v1::ImportStatus::Committed as i32);
                    }
                }
            } else if let Some(list) = listed.downcast_mut::<v1::ListImportItemsResponse>() {
                let settled = script.settled_partial.lock();
                for item in &mut list.rows {
                    if let Some(landed_path) = settled.get(&item.manifest_id) {
                        if item.source_path == *landed_path {
                            item.disposition = Some(v1::ImportItemDisposition::Imported as i32);
                            item.selected = Some(true);
                        } else {
                            item.disposition = Some(v1::ImportItemDisposition::Skipped as i32);
                            item.verified_existing_copy = None;
                        }
                    }
                }
            }
            let page = if let Some(list) = listed.downcast_mut::<v1::ListProjectRecordsResponse>() {
                Some(&mut list.page)
            } else {
                let list = listed.downcast_mut::<v1::ListImportItemsResponse>();
                list.map(|list| &mut list.page)
            };
            if let Some(page) = page.filter(|_| verdict.is_cut_short) {
                page.get_or_insert_default().has_more = true;
            }
            Ok(answer)
        })
    }
}

async fn land_one_thread(inner: Arc<dyn AkortClient>, source_ref: v1::Ref, landed_path: &str) {
    let scope = DeviceScope {
        environment_id: ENV_LOCAL.to_owned(),
        principal_id: "owner-test".to_owned(),
        device_id: "desktop-local".to_owned(),
    };
    let raw = AkortStore::new(inner, scope);
    let previewed = raw
        .preview_import(source_ref)
        .await
        .expect("partial preview");
    let manifest_ref = previewed.result.expect("partial manifest ref");
    let items = raw
        .import_items(manifest_ref.clone())
        .await
        .expect("partial items")
        .rows;
    let id = items
        .iter()
        .find(|item| item.source_path == landed_path)
        .and_then(|item| item.r#ref.as_ref())
        .map(|r| r.id.clone())
        .expect("landed item");
    let staged = raw
        .stage_import_selected(manifest_ref, v1::DuplicatePolicy::Skip, vec![id])
        .await
        .expect("partial stage");
    let staged_ref = staged.result.expect("partial staged ref");
    raw.commit_import(staged_ref).await.expect("partial commit");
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
                let (opening, script) = (self.inner.sync_events(outbound), self.script.clone());
                Box::pin(async move {
                    let frames = opening.await?.map(move |frame| {
                        frame.map(|frame| script.censor(frame))
                    });
                    Ok(Box::pin(frames) as Inbound)
                })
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
        self.hold(&format!("commit {id}"))
    }

    pub(super) fn hold(&self, call: &str) -> oneshot::Sender<()> {
        let (release, held) = oneshot::channel();
        self.script.held.lock().insert(call.to_owned(), held);
        release
    }

    /// The host makes the next commit of `id`; its answer is lost when the sender is used or dropped.
    pub(super) fn lose_commit(&self, id: &str) -> oneshot::Sender<()> {
        let (lose, lost) = oneshot::channel();
        let call = format!("commit {id}");
        self.script.lost.lock().insert(call, lost);
        lose
    }

    /// Receipts of lost answers still come on the event stream.
    pub(super) fn let_the_stream_answer(&self) {
        *self.script.stream_answers.lock() = true;
    }

    /// The host handles the next matching call (e.g. `cancel *`), then its reply is lost immediately.
    pub(super) fn lose_next(&self, call: &str) {
        let (lose, lost) = oneshot::channel();
        drop(lose);
        self.script.lost.lock().insert(call.to_owned(), lost);
    }

    /// Writes the journal's row about a commit, and waits until the session has it.
    pub(super) fn record_commit(&self, cx: &mut TestAppContext, manifest_id: &str) {
        let id = self.controls.record_activity(v1::ActivityEvent {
            kind: Some(v1::ActivityKind::ImportCommitted as i32),
            severity: Some(v1::ActivitySeverity::Success as i32),
            audience: Some(v1::ActivityAudience::HostReaders as i32),
            subject: Some(v1::Ref {
                kind: "imports".to_owned(),
                id: manifest_id.to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        });
        self.until(cx, |s| s.snapshot.activity.rows.contains_key(&id));
    }

    pub(super) fn end_project_lists_early(&self) {
        *self.script.projects_end_early.lock() = true;
    }

    pub(super) fn end_item_lists_early(&self) {
        *self.script.items_end_early.lock() = true;
    }

    /// Previews a Codex folder with these threads and returns the new manifest's id.
    pub(super) fn preview_threads(&self, path: &str, threads: &[&str]) -> String {
        let item = |thread: &&str| {
            format!(r#"{{"source_path":"{thread}","turns":[{{"assistant":false,"text":"hi"}}]}}"#)
        };
        let source = ScenarioInput::SeedImportSource {
            kind: "codex".into(),
            path: path.into(),
            fingerprint: "fp".into(),
            title: String::new(),
            item_ids: threads.iter().map(item).collect(),
        };
        let source_ref = v1::Ref {
            kind: "codex".into(),
            id: path.into(),
            environment_id: ENV_LOCAL.to_owned(),
            ..Default::default()
        };
        let receipt = self.rt.block_on(async {
            self.controls.inject(source).await.expect("seeded");
            self.store.preview_import(source_ref).await
        });
        let id = receipt.expect("previewed").result.expect("a manifest").id;
        self.read_import(&id);
        id
    }

    /// Reads the manifests and the items of `id` into the store.
    pub(super) fn read_import(&self, id: &str) -> Vec<v1::ImportItem> {
        self.rt.block_on(async {
            self.store.refresh_imports().await.expect("listed");
            let listed = self.store.import_items(self.manifest_ref(id)).await;
            listed.expect("items are listed").rows
        })
    }

    /// Stages a manifest behind the session's back; no `ids` means every item.
    pub(super) fn stage_on_host(&self, id: &str, ids: Vec<String>) {
        let skip = v1::DuplicatePolicy::Skip;
        let stage = self
            .store
            .stage_import_selected(self.manifest_ref(id), skip, ids);
        self.rt.block_on(stage).expect("the host answers");
        self.read_import(id);
    }

    pub(super) fn commit_on_host(&self, id: &str) {
        let commit = self.store.commit_import(self.manifest_ref(id));
        self.rt.block_on(commit).expect("the host answers");
        self.read_import(id);
    }

    pub(super) fn source_ref(&self, id: &str) -> v1::Ref {
        let snapshot = self.store.snapshot();
        let source_ref = snapshot.import_manifests[id].source_ref.clone();
        source_ref.expect("a source")
    }

    pub(super) fn status(&self, id: &str) -> v1::ImportStatus {
        self.read_import(id);
        self.store.snapshot().import_manifests[id].status()
    }

    /// Refuses the next such call, for example `commit <manifest id>`, or `commit *` for any manifest.
    pub(super) fn refuse_next(&self, call: &str) {
        self.script.refused.lock().insert(call.to_owned());
    }

    /// Fails the next commit midway with `landed_path` already written while leaving the manifest Staged.
    pub(super) fn fail_commit_midway(&self, landed_path: &str, source_ref: v1::Ref) {
        *self.script.partial_next.lock() = Some(PartialPlan {
            landed_path: landed_path.to_owned(),
            source_ref,
        });
    }

    pub(super) fn fail_project_reads(&self) {
        *self.script.projects_fail.lock() = true;
    }

    pub(super) fn calls(&self) -> Vec<String> {
        self.script.calls.lock().clone()
    }

    /// How many calls of this kind the host got.
    pub(super) fn count_all(&self, verb: &str) -> usize {
        let calls = self.calls();
        calls
            .iter()
            .filter(|c| c.split(' ').next() == Some(verb))
            .count()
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
